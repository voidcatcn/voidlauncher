use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use flate2::read::GzDecoder;
use futures_util::StreamExt as _;
use reqwest::header::ACCEPT;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt as _;
use tokio::sync::mpsc;

use launcher_platform::{
    ArchKind, JavaInstallation, JavaSource, OsKind, PlatformInfo, inspect_java,
};

use crate::error::{CoreError, Result};
use crate::network::{NetworkService, validate_remote_url};

const GRAALVM_RELEASES_URL: &str =
    "https://api.github.com/repos/graalvm/graalvm-ce-builds/releases?per_page=100";
const ZULU_PACKAGES_URL: &str = "https://api.azul.com/metadata/v1/zulu/packages/";
const ADOPTIUM_LATEST_URL: &str = "https://api.adoptium.net/v3/assets/latest";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JavaDownloadSource {
    GraalVm,
    Zulu,
    OpenJdk,
}

impl JavaDownloadSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::GraalVm => "GraalVM",
            Self::Zulu => "Zulu",
            Self::OpenJdk => "OpenJDK（Temurin）",
        }
    }

    fn slug(self) -> &'static str {
        match self {
            Self::GraalVm => "graalvm",
            Self::Zulu => "zulu",
            Self::OpenJdk => "temurin",
        }
    }
}

#[derive(Debug, Clone)]
pub enum JavaDownloadEvent {
    Attempting {
        major: u32,
        source: JavaDownloadSource,
    },
    Fallback {
        major: u32,
        from: JavaDownloadSource,
        to: JavaDownloadSource,
        reason: String,
    },
    Progress {
        major: u32,
        source: JavaDownloadSource,
        downloaded: u64,
        total: Option<u64>,
    },
    Verifying {
        major: u32,
        source: JavaDownloadSource,
    },
    Extracting {
        major: u32,
        source: JavaDownloadSource,
    },
}

#[derive(Debug, Clone)]
pub struct DownloadedJava {
    pub source: JavaDownloadSource,
    pub installation: JavaInstallation,
}

#[derive(Debug, Clone)]
struct JavaArchive {
    source: JavaDownloadSource,
    url: String,
    sha256: Option<String>,
    extension: String,
}

#[derive(Debug, Deserialize)]
struct GitHubRelease {
    tag_name: String,
    #[serde(default)]
    assets: Vec<GitHubAsset>,
}

#[derive(Debug, Deserialize)]
struct GitHubAsset {
    name: String,
    browser_download_url: String,
}

#[derive(Debug, Clone, Deserialize)]
struct ZuluPackage {
    download_url: String,
    name: String,
}

#[derive(Debug, Deserialize)]
struct AdoptiumAsset {
    binary: AdoptiumBinary,
}

#[derive(Debug, Deserialize)]
struct AdoptiumBinary {
    package: AdoptiumPackage,
}

#[derive(Debug, Deserialize)]
struct AdoptiumPackage {
    link: String,
    #[serde(default)]
    checksum: Option<String>,
}

#[derive(Debug, Clone)]
pub struct JavaDownloader {
    network: NetworkService,
}

impl JavaDownloader {
    pub fn new(network: NetworkService) -> Self {
        Self { network }
    }

    pub async fn download(
        &self,
        major: u32,
        destination_root: &Path,
        cancel: Arc<AtomicBool>,
        events: mpsc::UnboundedSender<JavaDownloadEvent>,
    ) -> Result<DownloadedJava> {
        let sources = [
            JavaDownloadSource::GraalVm,
            JavaDownloadSource::Zulu,
            JavaDownloadSource::OpenJdk,
        ];
        let mut previous_failure: Option<(JavaDownloadSource, String)> = None;
        let mut failures = Vec::new();

        for (index, source) in sources.into_iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                return Err(CoreError::Cancelled);
            }
            if let Some((from, reason)) = previous_failure.take() {
                let _ = events.send(JavaDownloadEvent::Fallback {
                    major,
                    from,
                    to: source,
                    reason: reason.clone(),
                });
            }
            let _ = events.send(JavaDownloadEvent::Attempting { major, source });
            match self
                .download_source(major, source, destination_root, &cancel, &events)
                .await
            {
                Ok(installation) => {
                    return Ok(DownloadedJava {
                        source,
                        installation,
                    });
                }
                Err(CoreError::Cancelled) => return Err(CoreError::Cancelled),
                Err(error) => {
                    let reason = match error {
                        CoreError::Other(message) => message,
                        other => other.to_string(),
                    };
                    failures.push(format!("{}: {reason}", source.label()));
                    if index + 1 < sources.len() {
                        previous_failure = Some((source, reason));
                    }
                }
            }
        }

        Err(CoreError::Other(format!(
            "所有 Java 下载源均失败：{}",
            failures.join("；")
        )))
    }

    async fn download_source(
        &self,
        major: u32,
        source: JavaDownloadSource,
        destination_root: &Path,
        cancel: &AtomicBool,
        events: &mpsc::UnboundedSender<JavaDownloadEvent>,
    ) -> Result<JavaInstallation> {
        let platform = PlatformInfo::current();
        let archive = match source {
            JavaDownloadSource::GraalVm => self.resolve_graalvm(major, &platform).await?,
            JavaDownloadSource::Zulu => self.resolve_zulu(major, &platform).await?,
            JavaDownloadSource::OpenJdk => self.resolve_openjdk(major, &platform).await?,
        };

        fs::create_dir_all(destination_root)?;
        let temp = tempfile::Builder::new()
            .prefix(".java-download-")
            .tempdir_in(destination_root)?;
        let archive_path = temp.path().join(format!("archive.{}", archive.extension));
        let actual_sha256 = self
            .download_archive(major, &archive, &archive_path, cancel, events)
            .await?;

        let _ = events.send(JavaDownloadEvent::Verifying { major, source });
        if let Some(expected) = &archive.sha256 {
            if !actual_sha256.eq_ignore_ascii_case(expected) {
                return Err(CoreError::ChecksumMismatch {
                    path: archive_path,
                    expected: expected.clone(),
                    actual: actual_sha256,
                });
            }
        }

        let _ = events.send(JavaDownloadEvent::Extracting { major, source });
        let archive_path_clone = archive_path.clone();
        let destination = destination_root.to_path_buf();
        let extension = archive.extension.clone();
        let java_executable = platform.java_executable_name().to_owned();
        let source_slug = source.slug().to_owned();
        let executable = tokio::task::spawn_blocking(move || {
            extract_java_archive(
                &archive_path_clone,
                &destination,
                &extension,
                &source_slug,
                major,
                &java_executable,
            )
        })
        .await??;

        let installation = inspect_java(executable.clone(), JavaSource::Downloaded)
            .await
            .ok_or_else(|| {
                CoreError::Other(format!("下载完成但无法运行 Java：{}", executable.display()))
            })?;
        if installation.major_version != Some(major) {
            return Err(CoreError::Other(format!(
                "下载的 Java 版本不匹配：期望 Java {major}，实际为 {}",
                installation
                    .major_version
                    .map(|value| format!("Java {value}"))
                    .unwrap_or_else(|| "未知版本".into())
            )));
        }
        Ok(installation)
    }

    async fn download_archive(
        &self,
        major: u32,
        archive: &JavaArchive,
        destination: &Path,
        cancel: &AtomicBool,
        events: &mpsc::UnboundedSender<JavaDownloadEvent>,
    ) -> Result<String> {
        validate_remote_url(&archive.url)?;
        let response = self
            .network
            .client()
            .get(&archive.url)
            .header(ACCEPT, "application/octet-stream")
            .send()
            .await?;
        if !response.status().is_success() {
            let status = response.status().as_u16();
            let body = response.text().await.unwrap_or_default();
            return Err(CoreError::HttpStatus {
                status,
                url: archive.url.clone(),
                body: body.chars().take(300).collect(),
            });
        }
        let total = response.content_length();
        let mut file = tokio::fs::File::create(destination).await?;
        let mut stream = response.bytes_stream();
        let mut downloaded = 0u64;
        let mut hasher = Sha256::new();
        let mut last_emit: Option<Instant> = None;
        while let Some(chunk) = stream.next().await {
            if cancel.load(Ordering::Relaxed) {
                return Err(CoreError::Cancelled);
            }
            let chunk = chunk?;
            hasher.update(&chunk);
            file.write_all(&chunk).await?;
            downloaded += chunk.len() as u64;
            let should_emit = last_emit
                .map(|instant| instant.elapsed() >= Duration::from_millis(120))
                .unwrap_or(true);
            if should_emit {
                last_emit = Some(Instant::now());
                let _ = events.send(JavaDownloadEvent::Progress {
                    major,
                    source: archive.source,
                    downloaded,
                    total,
                });
            }
        }
        file.flush().await?;
        let _ = events.send(JavaDownloadEvent::Progress {
            major,
            source: archive.source,
            downloaded,
            total,
        });
        if let Some(expected) = total {
            if downloaded != expected {
                return Err(CoreError::SizeMismatch {
                    path: destination.to_path_buf(),
                    expected,
                    actual: downloaded,
                });
            }
        }
        Ok(hex_encode(hasher.finalize()))
    }

    async fn resolve_graalvm(&self, major: u32, platform: &PlatformInfo) -> Result<JavaArchive> {
        if major < 17 {
            return Err(CoreError::Other(format!(
                "GraalVM Community 未提供 Java {major} 的当前构建"
            )));
        }
        let assets_key = graalvm_asset_key(platform)
            .ok_or_else(|| CoreError::Other("GraalVM 不支持当前平台架构".into()))?;
        let extension = archive_extension(platform);
        let releases: Vec<GitHubRelease> = self.network.fetch_json(GRAALVM_RELEASES_URL).await?;
        let prefix = format!("jdk-{major}.");
        let release = releases
            .into_iter()
            .find(|release| release.tag_name.starts_with(&prefix))
            .ok_or_else(|| {
                CoreError::Other(format!("没有找到 GraalVM 的 Java {major} 发布版本"))
            })?;
        let asset = release
            .assets
            .iter()
            .find(|asset| {
                !asset.name.ends_with(".sha256")
                    && asset.name.contains(assets_key)
                    && asset.name.ends_with(&format!(".{extension}"))
            })
            .ok_or_else(|| {
                CoreError::Other(format!(
                    "GraalVM {} 没有适用于当前平台的压缩包",
                    release.tag_name
                ))
            })?;
        let checksum_name = format!("{}.sha256", asset.name);
        let sha256 = if let Some(checksum_asset) = release
            .assets
            .iter()
            .find(|candidate| candidate.name == checksum_name)
        {
            let bytes = self
                .network
                .fetch_bytes(&checksum_asset.browser_download_url)
                .await?;
            parse_sha256_text(&String::from_utf8_lossy(&bytes))
        } else {
            None
        };

        Ok(JavaArchive {
            source: JavaDownloadSource::GraalVm,
            url: asset.browser_download_url.clone(),
            sha256,
            extension,
        })
    }

    async fn resolve_zulu(&self, major: u32, platform: &PlatformInfo) -> Result<JavaArchive> {
        let os = zulu_os(platform.os)
            .ok_or_else(|| CoreError::Other("Zulu 不支持当前操作系统".into()))?;
        let arch = download_arch(platform.arch)
            .ok_or_else(|| CoreError::Other("Zulu 不支持当前平台架构".into()))?;
        let extension = archive_extension(platform);
        let mut url = url::Url::parse(ZULU_PACKAGES_URL)
            .map_err(|error| CoreError::InvalidUrl(error.to_string()))?;
        url.query_pairs_mut()
            .append_pair("java_version", &major.to_string())
            .append_pair("os", os)
            .append_pair("arch", arch)
            .append_pair("archive_type", &extension)
            .append_pair("java_package_type", "jdk")
            .append_pair("latest", "true")
            .append_pair("release_status", "ga")
            .append_pair("availability_types", "CA")
            .append_pair("certifications", "tck")
            .append_pair("page_size", "20");
        let packages: Vec<ZuluPackage> = self.network.fetch_json(url.as_str()).await?;
        let selected = select_zulu_package(&packages)
            .ok_or_else(|| CoreError::Other(format!("没有找到 Zulu Java {major} 的可用构建")))?;
        Ok(JavaArchive {
            source: JavaDownloadSource::Zulu,
            url: selected.download_url.clone(),
            sha256: None,
            extension,
        })
    }

    async fn resolve_openjdk(&self, major: u32, platform: &PlatformInfo) -> Result<JavaArchive> {
        let os = adoptium_os(platform.os)
            .ok_or_else(|| CoreError::Other("OpenJDK 不支持当前操作系统".into()))?;
        let arch = download_arch(platform.arch)
            .ok_or_else(|| CoreError::Other("OpenJDK 不支持当前平台架构".into()))?;
        let extension = archive_extension(platform);
        let url = format!(
            "{ADOPTIUM_LATEST_URL}/{major}/hotspot?architecture={arch}&image_type=jdk&os={os}&vendor=eclipse"
        );
        let assets: Vec<AdoptiumAsset> = self.network.fetch_json(&url).await?;
        let package = assets
            .into_iter()
            .next()
            .ok_or_else(|| CoreError::Other(format!("没有找到 OpenJDK {major} 的可用构建")))?
            .binary
            .package;
        Ok(JavaArchive {
            source: JavaDownloadSource::OpenJdk,
            url: package.link,
            sha256: package.checksum,
            extension,
        })
    }
}

fn download_arch(arch: ArchKind) -> Option<&'static str> {
    match arch {
        ArchKind::X86 => Some("x32"),
        ArchKind::X86_64 => Some("x64"),
        ArchKind::Arm64 => Some("aarch64"),
        ArchKind::Other => None,
    }
}

fn zulu_os(os: OsKind) -> Option<&'static str> {
    match os {
        OsKind::Windows => Some("windows"),
        OsKind::MacOs => Some("macos"),
        OsKind::Linux => Some("linux"),
        OsKind::Other => None,
    }
}

fn adoptium_os(os: OsKind) -> Option<&'static str> {
    match os {
        OsKind::Windows => Some("windows"),
        OsKind::MacOs => Some("mac"),
        OsKind::Linux => Some("linux"),
        OsKind::Other => None,
    }
}

fn archive_extension(platform: &PlatformInfo) -> String {
    if platform.os == OsKind::Windows {
        "zip".into()
    } else {
        "tar.gz".into()
    }
}

fn graalvm_asset_key(platform: &PlatformInfo) -> Option<&'static str> {
    match (platform.os, platform.arch) {
        (OsKind::Windows, ArchKind::X86_64) => Some("windows-x64"),
        (OsKind::Windows, ArchKind::Arm64) => Some("windows-aarch64"),
        (OsKind::MacOs, ArchKind::X86_64) => Some("macos-x64"),
        (OsKind::MacOs, ArchKind::Arm64) => Some("macos-aarch64"),
        (OsKind::Linux, ArchKind::X86_64) => Some("linux-x64"),
        (OsKind::Linux, ArchKind::Arm64) => Some("linux-aarch64"),
        _ => None,
    }
}

fn select_zulu_package(packages: &[ZuluPackage]) -> Option<&ZuluPackage> {
    let standard = |package: &&ZuluPackage| {
        package.name.contains("-ca-jdk")
            && !package.name.contains("-crac-")
            && !package.name.contains("_musl_")
            && !package.name.contains("-fx-")
    };
    packages
        .iter()
        .find(standard)
        .or_else(|| {
            packages.iter().find(|package| {
                !package.name.contains("-crac-")
                    && !package.name.contains("_musl_")
                    && !package.name.contains("-fx-")
            })
        })
        .or_else(|| packages.first())
}

fn parse_sha256_text(text: &str) -> Option<String> {
    let token = text.split_whitespace().next()?;
    (token.len() == 64 && token.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| token.to_ascii_lowercase())
}

fn hex_encode(bytes: impl AsRef<[u8]>) -> String {
    let bytes = bytes.as_ref();
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut output, "{byte:02x}");
    }
    output
}

fn extract_java_archive(
    archive_path: &Path,
    java_root: &Path,
    extension: &str,
    source_slug: &str,
    major: u32,
    java_executable_name: &str,
) -> Result<PathBuf> {
    fs::create_dir_all(java_root)?;
    let temp = tempfile::Builder::new()
        .prefix(".java-extract-")
        .tempdir_in(java_root)?;
    let extract_dir = temp.path().join("extract");
    fs::create_dir_all(&extract_dir)?;
    match extension {
        "zip" => extract_zip(archive_path, &extract_dir)?,
        "tar.gz" => extract_tar_gz(archive_path, &extract_dir)?,
        other => {
            return Err(CoreError::UnsupportedMetadata(format!(
                "不支持的 Java 压缩格式：{other}"
            )));
        }
    }

    let java_home = find_java_home(&extract_dir, java_executable_name)
        .ok_or_else(|| CoreError::Other(format!("压缩包中未找到 bin/{java_executable_name}")))?;
    let target = java_root.join(format!("{source_slug}-{major}"));
    if target.starts_with(java_root) && target != java_root && target.exists() {
        fs::remove_dir_all(&target)?;
    }
    fs::rename(&java_home, &target)?;
    let executable = target.join("bin").join(java_executable_name);
    if !executable.is_file() {
        return Err(CoreError::Other(format!(
            "解压后的 Java 可执行文件不存在：{}",
            executable.display()
        )));
    }
    ensure_executable(&executable)?;
    Ok(executable)
}

fn extract_zip(archive_path: &Path, destination: &Path) -> Result<()> {
    let file = fs::File::open(archive_path)?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|error| CoreError::UnsupportedMetadata(format!("无效 ZIP 压缩包：{error}")))?;
    for index in 0..archive.len() {
        let mut entry = archive
            .by_index(index)
            .map_err(|error| CoreError::UnsupportedMetadata(format!("读取 ZIP 失败：{error}")))?;
        if entry.unix_mode().is_some_and(is_symlink_mode) {
            return Err(CoreError::UnsafeArchiveEntry(entry.name().to_owned()));
        }
        let Some(enclosed) = entry.enclosed_name() else {
            return Err(CoreError::UnsafeArchiveEntry(entry.name().to_owned()));
        };
        let relative = safe_archive_path(&enclosed)?;
        let output = destination.join(relative);
        if entry.is_dir() {
            fs::create_dir_all(&output)?;
            continue;
        }
        if let Some(parent) = output.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut file = fs::File::create(&output)?;
        io::copy(&mut entry, &mut file)?;
        drop(file);
        if let Some(mode) = entry.unix_mode() {
            set_unix_mode(&output, mode);
        }
    }
    Ok(())
}

fn extract_tar_gz(archive_path: &Path, destination: &Path) -> Result<()> {
    let file = fs::File::open(archive_path)?;
    let decoder = GzDecoder::new(file);
    let mut archive = tar::Archive::new(decoder);
    for entry in archive
        .entries()
        .map_err(|error| CoreError::UnsupportedMetadata(format!("读取 TAR 失败：{error}")))?
    {
        let mut entry = entry.map_err(|error| {
            CoreError::UnsupportedMetadata(format!("读取 TAR 条目失败：{error}"))
        })?;
        let entry_type = entry.header().entry_type();
        if entry_type.is_symlink() || entry_type.is_hard_link() {
            return Err(CoreError::UnsafeArchiveEntry(
                entry.path()?.display().to_string(),
            ));
        }
        let path = entry.path()?.to_path_buf();
        let relative = safe_archive_path(&path)?;
        let output = destination.join(relative);
        if entry_type.is_dir() {
            fs::create_dir_all(&output)?;
            continue;
        }
        if !entry_type.is_file() {
            continue;
        }
        if let Some(parent) = output.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut file = fs::File::create(&output)?;
        io::copy(&mut entry, &mut file)?;
        drop(file);
        if let Ok(mode) = entry.header().mode() {
            set_unix_mode(&output, mode);
        }
    }
    Ok(())
}

fn safe_archive_path(path: &Path) -> Result<PathBuf> {
    let mut output = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => output.push(part),
            _ => return Err(CoreError::UnsafeArchiveEntry(path.display().to_string())),
        }
    }
    if output.as_os_str().is_empty() {
        return Err(CoreError::UnsafeArchiveEntry(path.display().to_string()));
    }
    Ok(output)
}

fn find_java_home(root: &Path, executable_name: &str) -> Option<PathBuf> {
    let mut stack = vec![(root.to_path_buf(), 0u8)];
    while let Some((directory, depth)) = stack.pop() {
        if directory.join("bin").join(executable_name).is_file() {
            return Some(directory);
        }
        if depth >= 6 {
            continue;
        }
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            if entry
                .file_type()
                .map(|file_type| file_type.is_dir() && !file_type.is_symlink())
                .unwrap_or(false)
            {
                stack.push((entry.path(), depth + 1));
            }
        }
    }
    None
}

fn is_symlink_mode(mode: u32) -> bool {
    mode & 0o170000 == 0o120000
}

#[cfg(unix)]
fn set_unix_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt as _;
    let permissions = mode & 0o777;
    if permissions != 0 {
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(permissions));
    }
}

#[cfg(not(unix))]
fn set_unix_mode(_path: &Path, _mode: u32) {}

#[cfg(unix)]
fn ensure_executable(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let metadata = fs::metadata(path)?;
    let mut permissions = metadata.permissions();
    permissions.set_mode(permissions.mode() | 0o111);
    fs::set_permissions(path, permissions)?;
    Ok(())
}

#[cfg(not(unix))]
fn ensure_executable(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn archive_with_java(extension: &str) -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join(format!("archive.{extension}"));
        if extension == "zip" {
            let mut writer = zip::ZipWriter::new(fs::File::create(&path).expect("zip file"));
            let options = zip::write::SimpleFileOptions::default().unix_permissions(0o755);
            writer.add_directory("jdk-21/", options).expect("zip dir");
            writer
                .add_directory("jdk-21/bin/", options)
                .expect("zip bin");
            writer
                .start_file("jdk-21/bin/java.exe", options)
                .expect("zip file entry");
            use std::io::Write as _;
            writer.write_all(b"stub").expect("write stub");
            writer.finish().expect("finish zip");
        } else {
            let file = fs::File::create(&path).expect("tar file");
            let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::default());
            let mut builder = tar::Builder::new(encoder);
            let mut header = tar::Header::new_gnu();
            header.set_size(4);
            header.set_mode(0o755);
            header.set_cksum();
            builder
                .append_data(&mut header, "jdk-21/bin/java", io::Cursor::new(b"stub"))
                .expect("append tar entry");
            builder.finish().expect("finish tar");
        }
        (temp, path)
    }

    #[test]
    fn extracts_zip_and_tar_gz_java_archives() {
        for (extension, executable) in [("zip", "java.exe"), ("tar.gz", "java")] {
            let (temp, archive) = archive_with_java(extension);
            let destination = temp.path().join("java-root");
            let result =
                extract_java_archive(&archive, &destination, extension, "graalvm", 21, executable)
                    .expect("extract archive");
            assert!(result.is_file());
            assert!(result.ends_with(Path::new("graalvm-21").join("bin").join(executable)));
        }
    }

    #[test]
    fn selects_standard_zulu_package_before_crac_or_musl() {
        let packages = vec![
            ZuluPackage {
                name: "zulu21-ca-crac-jdk21-linux_musl_x64.tar.gz".into(),
                download_url: "https://example.invalid/crac".into(),
            },
            ZuluPackage {
                name: "zulu21-ca-fx-jdk21-win_x64.zip".into(),
                download_url: "https://example.invalid/fx".into(),
            },
            ZuluPackage {
                name: "zulu21-ca-jdk21-win_x64.zip".into(),
                download_url: "https://example.invalid/standard".into(),
            },
        ];
        assert_eq!(
            select_zulu_package(&packages)
                .expect("package")
                .download_url,
            "https://example.invalid/standard"
        );
    }

    #[test]
    fn parses_sha256_checksum_files() {
        let value =
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef  archive.zip\n";
        assert_eq!(parse_sha256_text(value).as_deref(), Some(&value[..64]));
        assert!(parse_sha256_text("not-a-checksum").is_none());
    }
}
