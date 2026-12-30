use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write as _};
use std::path::{Component, Path, PathBuf};

use chrono::Utc;
use launcher_platform::{InstanceLock, write_atomic};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;
use tokio::sync::mpsc;
use url::Url;
use zip::ZipArchive;

use crate::discovery::resolve_minecraft_version;
use crate::download::{
    DownloadControl, DownloadEvent, DownloadManager, DownloadOptions, DownloadRequest,
};
use crate::error::{CoreError, Result};
use crate::install::ContentLayout;
use crate::model::{Checksum, DownloadCategory};
use crate::network::NetworkService;

const MODS_MARKER: &str = ".void-mods.json";
const MODPACK_MARKER: &str = ".void-modpack.json";
const MODRINTH_INDEX: &str = "modrinth.index.json";
const MAX_INDEX_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContentKind {
    Mod,
    Modpack,
}

impl ContentKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Mod => "mod",
            Self::Modpack => "modpack",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Mod => "模组",
            Self::Modpack => "整合包",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ModrinthProject {
    pub id: String,
    pub title: String,
    pub description: String,
    pub author: String,
    pub categories: Vec<String>,
    pub versions: Vec<String>,
    pub downloads: u64,
}

#[derive(Debug, Clone, Default)]
pub struct ModrinthSearchResult {
    pub hits: Vec<ModrinthProject>,
    pub total_hits: usize,
}

#[derive(Debug, Clone)]
pub struct ContentInstallRequest {
    pub project_id: String,
    pub project_title: String,
    pub layout: ContentLayout,
    pub minecraft_version: String,
    pub loader: String,
}

#[derive(Debug, Clone)]
pub struct ContentInstallOutcome {
    pub project_id: String,
    pub project_title: String,
    pub version_id: String,
    pub version_name: String,
    pub downloaded_files: usize,
    pub extracted_overrides: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstalledModRecord {
    pub project_id: String,
    pub project_title: String,
    pub version_id: String,
    pub version_name: String,
    pub version_number: String,
    pub filename: String,
    pub minecraft_version: String,
    pub loader: String,
    pub installed_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstalledModpackRecord {
    pub project_id: String,
    pub project_title: String,
    pub version_id: String,
    pub version_name: String,
    pub version_number: String,
    pub pack_name: String,
    pub minecraft_version: String,
    pub loader: String,
    pub files: Vec<String>,
    pub installed_at: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct ModsManifest {
    #[serde(default = "manifest_schema_version")]
    schema_version: u32,
    #[serde(default)]
    mods: Vec<InstalledModRecord>,
}

#[derive(Debug, Serialize, Deserialize)]
struct ModpackManifest {
    schema_version: u32,
    #[serde(flatten)]
    pack: InstalledModpackRecord,
}

fn manifest_schema_version() -> u32 {
    1
}

pub fn normalize_modrinth_loader(value: &str) -> Option<&'static str> {
    match value.trim().to_ascii_lowercase().as_str() {
        "fabric" | "fabric-loader" => Some("fabric"),
        "forge" => Some("forge"),
        "neoforge" | "neoforge-loader" => Some("neoforge"),
        "quilt" | "quilt-loader" => Some("quilt"),
        _ => None,
    }
}

pub fn resolve_instance_minecraft_version(
    layout: &ContentLayout,
    version_id: &str,
) -> Option<String> {
    resolve_minecraft_version(&layout.versions_dir(), version_id)
}

fn lock_game_directory(layout: &ContentLayout) -> Result<InstanceLock> {
    fs::create_dir_all(layout.game_dir())?;
    let lock_path = layout.game_dir().join(".void-launcher.lock");
    InstanceLock::try_acquire(&lock_path).map_err(|error| match error {
        launcher_platform::InstanceLockError::AlreadyLocked { .. } => {
            CoreError::GameDirectoryLocked(layout.game_dir().to_path_buf())
        }
        launcher_platform::InstanceLockError::Io { source, .. } => CoreError::Io(source),
    })
}

fn fallback_title(title: &str, fallback: &str) -> String {
    let title = title.trim();
    if title.is_empty() {
        fallback.to_owned()
    } else {
        title.to_owned()
    }
}

fn select_compatible_version<'a>(
    versions: &'a [ApiVersion],
    minecraft_version: &str,
    loader: &str,
) -> Option<&'a ApiVersion> {
    let loader = normalize_modrinth_loader(loader)?;
    let matches = |version: &&ApiVersion| {
        version
            .game_versions
            .iter()
            .any(|value| value == minecraft_version)
            && version.loaders.iter().any(|value| value == loader)
            && !version.files.is_empty()
    };
    versions
        .iter()
        .filter(matches)
        .find(|version| version.version_type == "release")
        .or_else(|| {
            versions
                .iter()
                .filter(matches)
                .find(|version| version.version_type == "beta")
        })
        .or_else(|| {
            versions
                .iter()
                .filter(matches)
                .find(|version| version.version_type == "alpha")
        })
        .or_else(|| versions.iter().find(matches))
}

fn select_primary_file(files: &[ApiFile], prefer_pack: bool) -> Result<&ApiFile> {
    let matches_extension = |file: &&ApiFile| {
        let name = file.filename.to_ascii_lowercase();
        if prefer_pack {
            name.ends_with(".mrpack")
        } else {
            !name.ends_with(".mrpack")
        }
    };
    files
        .iter()
        .find(|file| file.primary && matches_extension(file))
        .or_else(|| files.iter().find(matches_extension))
        .or_else(|| files.iter().find(|file| file.primary))
        .or_else(|| files.first())
        .ok_or_else(|| CoreError::UnsupportedMetadata("Modrinth 版本没有可下载文件".into()))
}

fn api_file_request(
    id: String,
    file: &ApiFile,
    destination: PathBuf,
    category: DownloadCategory,
) -> Result<DownloadRequest> {
    Ok(DownloadRequest {
        id,
        urls: vec![file.url.clone()],
        destination,
        checksum: checksum_from_hashes(&file.hashes)?,
        size: file.size,
        category,
    })
}

fn checksum_from_hashes(hashes: &HashMap<String, String>) -> Result<Checksum> {
    for (key, constructor) in [
        (
            "sha512",
            (|value| Checksum::Sha512(value)) as fn(String) -> Checksum,
        ),
        (
            "sha1",
            (|value| Checksum::Sha1(value)) as fn(String) -> Checksum,
        ),
        (
            "sha256",
            (|value| Checksum::Sha256(value)) as fn(String) -> Checksum,
        ),
    ] {
        if let Some(value) = hashes
            .get(key)
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
        {
            let checksum = constructor(value.to_owned());
            if value.len() != checksum.hex_length() {
                return Err(CoreError::UnsupportedMetadata(format!(
                    "Modrinth 文件 {key} 校验值长度错误"
                )));
            }
            return Ok(checksum);
        }
    }
    Err(CoreError::UnsupportedMetadata(
        "Modrinth 文件缺少可用校验值".into(),
    ))
}

fn read_pack_index(path: &Path) -> Result<PackIndex> {
    let file = fs::File::open(path)?;
    let mut archive = ZipArchive::new(file).map_err(|error| {
        CoreError::UnsupportedMetadata(format!("无法读取整合包 {}：{error}", path.display()))
    })?;
    let entry = archive.by_name(MODRINTH_INDEX).map_err(|error| {
        CoreError::UnsupportedMetadata(format!("整合包缺少 {MODRINTH_INDEX}：{error}"))
    })?;
    if entry.size() > MAX_INDEX_BYTES {
        return Err(CoreError::UnsupportedMetadata(format!(
            "{MODRINTH_INDEX} 超过大小限制"
        )));
    }
    let mut bytes = Vec::with_capacity(entry.size() as usize);
    entry.take(MAX_INDEX_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_INDEX_BYTES {
        return Err(CoreError::UnsupportedMetadata(format!(
            "{MODRINTH_INDEX} 超过大小限制"
        )));
    }
    Ok(serde_json::from_slice(&bytes)?)
}

fn validate_pack_dependencies(
    index: &PackIndex,
    minecraft_version: &str,
    loader: &str,
) -> Result<()> {
    if let Some(required) = index
        .dependencies
        .get("minecraft")
        .filter(|value| !value.trim().is_empty())
        && required != minecraft_version
    {
        return Err(CoreError::Other(format!(
            "整合包需要 Minecraft {required}，当前实例是 {minecraft_version}"
        )));
    }
    let actual_loader = normalize_modrinth_loader(loader);
    for key in ["fabric-loader", "quilt-loader", "forge", "neoforge"] {
        if let Some(required) = index
            .dependencies
            .get(key)
            .filter(|value| !value.trim().is_empty())
        {
            let required_loader = normalize_modrinth_loader(key);
            if actual_loader != required_loader {
                return Err(CoreError::Other(format!(
                    "整合包需要 {} 加载器（{required}），当前实例为 {}",
                    required_loader.unwrap_or(key),
                    loader
                )));
            }
        }
    }
    Ok(())
}

fn safe_relative_path(value: &str) -> Result<PathBuf> {
    if value.trim().is_empty() || value.contains('\0') {
        return Err(CoreError::UnsafeArchiveEntry(value.to_owned()));
    }
    let normalized = value.replace('\\', "/");
    if normalized.starts_with('/') || normalized.starts_with("//") {
        return Err(CoreError::UnsafeArchiveEntry(value.to_owned()));
    }
    let path = Path::new(&normalized);
    if path.is_absolute() {
        return Err(CoreError::UnsafeArchiveEntry(value.to_owned()));
    }
    let mut output = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => {
                let part = part.to_string_lossy();
                if !safe_segment(&part) {
                    return Err(CoreError::UnsafeArchiveEntry(value.to_owned()));
                }
                output.push(part.as_ref());
            }
            _ => return Err(CoreError::UnsafeArchiveEntry(value.to_owned())),
        }
    }
    if output.as_os_str().is_empty() {
        return Err(CoreError::UnsafeArchiveEntry(value.to_owned()));
    }
    Ok(output)
}

fn safe_segment(value: &str) -> bool {
    if value.is_empty() || value == "." || value == ".." {
        return false;
    }
    if value
        .chars()
        .any(|ch| ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*' | '/'))
    {
        return false;
    }
    let trimmed = value.trim_end_matches([' ', '.']);
    if trimmed.is_empty() {
        return false;
    }
    let base = trimmed
        .split('.')
        .next()
        .unwrap_or(trimmed)
        .to_ascii_uppercase();
    !matches!(
        base.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn safe_filename(value: &str) -> Result<String> {
    let value = value.trim();
    if value.is_empty() || value == "." || value == ".." || !safe_segment(value) {
        return Err(CoreError::UnsafeArchiveEntry(value.to_owned()));
    }
    Ok(value.to_owned())
}

fn safe_cache_segment(value: &str) -> String {
    let mut output = String::with_capacity(value.len().min(64));
    for ch in value.chars().take(64) {
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
            output.push(ch);
        } else {
            output.push('_');
        }
    }
    if output.is_empty() {
        "item".into()
    } else {
        output
    }
}

fn is_protected_content_path(path: &Path) -> bool {
    path == Path::new(MODS_MARKER)
        || path == Path::new(MODPACK_MARKER)
        || path == Path::new(".void-launcher.lock")
}

fn extract_overrides(
    archive_path: &Path,
    game_dir: &Path,
    control: &DownloadControl,
) -> Result<usize> {
    let file = fs::File::open(archive_path)?;
    let mut archive = ZipArchive::new(file).map_err(|error| {
        CoreError::UnsupportedMetadata(format!("无法读取整合包覆盖文件：{error}"))
    })?;
    let mut extracted = 0usize;
    for prefix in ["overrides/", "client-overrides/"] {
        for index in 0..archive.len() {
            if control.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            let mut entry = archive.by_index(index).map_err(|error| {
                CoreError::UnsupportedMetadata(format!("无法读取整合包条目：{error}"))
            })?;
            if entry.is_dir() {
                continue;
            }
            let name = entry.name().replace('\\', "/");
            let Some(relative_name) = name.strip_prefix(prefix) else {
                continue;
            };
            if entry.unix_mode().is_some_and(is_symlink_mode) {
                return Err(CoreError::UnsafeArchiveEntry(entry.name().to_owned()));
            }
            let relative = safe_relative_path(relative_name)?;
            if is_protected_content_path(&relative) {
                return Err(CoreError::UnsafeArchiveEntry(entry.name().to_owned()));
            }
            let destination = game_dir.join(&relative);
            write_archive_entry(&destination, &mut entry)?;
            extracted += 1;
        }
    }
    Ok(extracted)
}

fn is_symlink_mode(mode: u32) -> bool {
    mode & 0o170000 == 0o120000
}

fn write_archive_entry(destination: &Path, entry: &mut impl Read) -> Result<()> {
    let parent = destination.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let mut temp = NamedTempFile::new_in(parent)?;
    std::io::copy(entry, temp.as_file_mut())?;
    temp.as_file_mut().flush()?;
    temp.as_file().sync_all()?;
    for attempt in 0..6 {
        match temp.persist(destination) {
            Ok(_) => return Ok(()),
            Err(error) => {
                let retryable = cfg!(windows)
                    && error.error.kind() == std::io::ErrorKind::PermissionDenied
                    && attempt < 5;
                let source = error.error;
                let file = error.file;
                if !retryable {
                    return Err(CoreError::Io(source));
                }
                temp = file;
                std::thread::sleep(std::time::Duration::from_millis(15 * (attempt + 1) as u64));
            }
        }
    }
    unreachable!("atomic persist retry loop always returns")
}

fn load_manifest<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<T> {
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

#[derive(Debug, Deserialize)]
struct ApiSearchResponse {
    #[serde(default)]
    hits: Vec<ApiSearchHit>,
    #[serde(default)]
    total_hits: usize,
}

#[derive(Debug, Deserialize)]
struct ApiSearchHit {
    project_id: String,
    title: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    author: String,
    #[serde(default)]
    categories: Vec<String>,
    #[serde(default)]
    versions: Vec<String>,
    #[serde(default)]
    downloads: u64,
}

impl From<ApiSearchHit> for ModrinthProject {
    fn from(hit: ApiSearchHit) -> Self {
        Self {
            id: hit.project_id,
            title: hit.title,
            description: hit.description,
            author: hit.author,
            categories: hit.categories,
            versions: hit.versions,
            downloads: hit.downloads,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
struct ApiVersion {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    version_number: String,
    #[serde(default)]
    version_type: String,
    #[serde(default)]
    game_versions: Vec<String>,
    #[serde(default)]
    loaders: Vec<String>,
    #[serde(default)]
    files: Vec<ApiFile>,
}

#[derive(Debug, Clone, Deserialize)]
struct ApiFile {
    #[serde(default)]
    hashes: HashMap<String, String>,
    url: String,
    #[serde(default)]
    filename: String,
    #[serde(default)]
    primary: bool,
    #[serde(default)]
    size: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PackIndex {
    format_version: u32,
    #[serde(default)]
    game: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    files: Vec<PackFile>,
    #[serde(default)]
    dependencies: HashMap<String, String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PackFile {
    path: String,
    #[serde(default)]
    hashes: HashMap<String, String>,
    #[serde(default)]
    env: Option<PackEnvironment>,
    #[serde(default)]
    downloads: Vec<String>,
    #[serde(default)]
    file_size: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct PackEnvironment {
    #[serde(default)]
    client: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use zip::write::SimpleFileOptions;

    #[test]
    fn normalizes_modrinth_loader_names() {
        assert_eq!(normalize_modrinth_loader("Fabric"), Some("fabric"));
        assert_eq!(normalize_modrinth_loader("fabric-loader"), Some("fabric"));
        assert_eq!(normalize_modrinth_loader("NeoForge"), Some("neoforge"));
        assert_eq!(normalize_modrinth_loader("原版"), None);
    }

    #[test]
    fn prefers_sha512_when_modrinth_supplies_multiple_hashes() {
        let hashes = HashMap::from([
            ("sha1".into(), "a".repeat(40)),
            ("sha512".into(), "b".repeat(128)),
        ]);
        let checksum = checksum_from_hashes(&hashes).expect("checksum");
        assert!(matches!(checksum, Checksum::Sha512(value) if value.len() == 128));
    }

    #[test]
    fn rejects_traversal_and_windows_reserved_paths() {
        assert!(safe_relative_path("mods/example.jar").is_ok());
        assert!(safe_relative_path("../outside.jar").is_err());
        assert!(safe_relative_path("mods/../../outside.jar").is_err());
        assert!(safe_relative_path("/absolute.jar").is_err());
        assert!(safe_relative_path("C:/absolute.jar").is_err());
        assert!(safe_relative_path("mods/CON.jar").is_err());
    }

    #[test]
    fn prefers_release_version_and_primary_pack_file() {
        let versions = vec![
            ApiVersion {
                id: "beta".into(),
                name: "Beta".into(),
                version_number: "1".into(),
                version_type: "beta".into(),
                game_versions: vec!["1.20.1".into()],
                loaders: vec!["fabric".into()],
                files: vec![test_file("pack-beta.mrpack", true)],
            },
            ApiVersion {
                id: "release".into(),
                name: "Release".into(),
                version_number: "2".into(),
                version_type: "release".into(),
                game_versions: vec!["1.20.1".into()],
                loaders: vec!["fabric".into()],
                files: vec![
                    test_file("notes.txt", true),
                    test_file("pack-release.mrpack", false),
                ],
            },
        ];
        let selected =
            select_compatible_version(&versions, "1.20.1", "Fabric").expect("compatible version");
        assert_eq!(selected.id, "release");
        let file = select_primary_file(&selected.files, true).expect("pack file");
        assert_eq!(file.filename, "pack-release.mrpack");
    }

    #[test]
    fn extracts_client_overrides_after_common_overrides() {
        let temp = tempfile::tempdir().expect("tempdir");
        let archive_path = temp.path().join("pack.mrpack");
        let file = fs::File::create(&archive_path).expect("archive");
        let mut zip = zip::ZipWriter::new(file);
        let options = SimpleFileOptions::default();
        zip.start_file("overrides/config/test.txt", options)
            .expect("common override");
        zip.write_all(b"common").expect("write common");
        zip.start_file("client-overrides/config/test.txt", options)
            .expect("client override");
        zip.write_all(b"client").expect("write client");
        zip.finish().expect("finish zip");

        let game_dir = temp.path().join("game");
        let count =
            extract_overrides(&archive_path, &game_dir, &DownloadControl::new()).expect("extract");
        assert_eq!(count, 2);
        assert_eq!(
            fs::read_to_string(game_dir.join("config/test.txt")).expect("read"),
            "client"
        );
    }

    fn test_file(name: &str, primary: bool) -> ApiFile {
        ApiFile {
            hashes: HashMap::from([("sha1".into(), "a".repeat(40))]),
            url: "https://example.invalid/test".into(),
            filename: name.into(),
            primary,
            size: None,
        }
    }
}

#[derive(Clone)]
pub struct ModrinthService {
    network: NetworkService,
    downloader: DownloadManager,
}

impl ModrinthService {
    pub fn new(network: NetworkService, options: DownloadOptions) -> Self {
        let downloader = DownloadManager::new(network.clone(), options);
        Self {
            network,
            downloader,
        }
    }

    pub async fn search(
        &self,
        query: &str,
        kind: ContentKind,
        minecraft_version: Option<&str>,
        loader: Option<&str>,
    ) -> Result<ModrinthSearchResult> {
        let mut facets = vec![format!("project_type:{}", kind.as_str())];
        if let Some(version) = minecraft_version.filter(|value| !value.trim().is_empty()) {
            facets.push(format!("versions:{}", version.trim()));
        }
        if let Some(loader) = loader.and_then(normalize_modrinth_loader) {
            facets.push(format!("categories:{loader}"));
        }
        let facets_json = serde_json::to_string(
            &facets
                .into_iter()
                .map(|facet| vec![facet])
                .collect::<Vec<_>>(),
        )?;
        let mut url = self.api_url(&["v2", "search"])?;
        url.query_pairs_mut()
            .append_pair("query", query.trim())
            .append_pair("limit", "20")
            .append_pair("index", "relevance")
            .append_pair("facets", &facets_json);
        let response: ApiSearchResponse = self.network.fetch_json(url.as_str()).await?;
        Ok(ModrinthSearchResult {
            hits: response.hits.into_iter().map(Into::into).collect(),
            total_hits: response.total_hits,
        })
    }

    pub async fn install_mod(
        &self,
        request: ContentInstallRequest,
        control: DownloadControl,
        events: Option<mpsc::UnboundedSender<DownloadEvent>>,
    ) -> Result<ContentInstallOutcome> {
        let _lock = lock_game_directory(&request.layout)?;
        control.wait_active().await?;
        let versions = self.fetch_versions(&request.project_id).await?;
        control.wait_active().await?;
        let selected =
            select_compatible_version(&versions, &request.minecraft_version, &request.loader)
                .ok_or_else(|| {
                    CoreError::Other(format!(
                        "Modrinth 没有找到适配 Minecraft {} / {} 的版本",
                        request.minecraft_version, request.loader
                    ))
                })?;
        let file = select_primary_file(&selected.files, false).cloned()?;
        let fallback = format!(
            "{}-{}.jar",
            safe_cache_segment(&request.project_id),
            safe_cache_segment(&selected.id)
        );
        let filename = safe_filename(&file.filename).unwrap_or(fallback);
        let mods_dir = request.layout.game_dir().join("mods");
        let destination = mods_dir.join(&filename);
        let download = api_file_request(
            format!("mod:{}:{}", request.project_id, selected.id),
            &file,
            destination,
            DownloadCategory::Mod,
        )?;
        let version_id = selected.id.clone();
        let version_name = selected.name.clone();
        let version_number = selected.version_number.clone();

        self.downloader
            .download_all(vec![download], control.clone(), events)
            .await?;
        control.wait_active().await?;

        let previous = self.replace_mod_record(
            &request.layout,
            InstalledModRecord {
                project_id: request.project_id.clone(),
                project_title: fallback_title(&request.project_title, &request.project_id),
                version_id: version_id.clone(),
                version_name: version_name.clone(),
                version_number,
                filename,
                minecraft_version: request.minecraft_version,
                loader: request.loader,
                installed_at: Utc::now().to_rfc3339(),
            },
        )?;
        if let Some(previous) = previous
            && let Ok(previous_name) = safe_filename(&previous)
        {
            let old_path = mods_dir.join(previous_name);
            if old_path.is_file() {
                let _ = fs::remove_file(old_path);
            }
        }

        Ok(ContentInstallOutcome {
            project_id: request.project_id,
            project_title: fallback_title(&request.project_title, "Modrinth 模组"),
            version_id,
            version_name,
            downloaded_files: 1,
            extracted_overrides: 0,
        })
    }

    pub async fn install_modpack(
        &self,
        request: ContentInstallRequest,
        control: DownloadControl,
        events: Option<mpsc::UnboundedSender<DownloadEvent>>,
    ) -> Result<ContentInstallOutcome> {
        let _lock = lock_game_directory(&request.layout)?;
        control.wait_active().await?;
        let versions = self.fetch_versions(&request.project_id).await?;
        control.wait_active().await?;
        let selected =
            select_compatible_version(&versions, &request.minecraft_version, &request.loader)
                .ok_or_else(|| {
                    CoreError::Other(format!(
                        "Modrinth 没有找到适配 Minecraft {} / {} 的整合包版本",
                        request.minecraft_version, request.loader
                    ))
                })?;
        let pack_file = select_primary_file(&selected.files, true).cloned()?;
        let version_id = selected.id.clone();
        let version_name = selected.name.clone();
        let version_number = selected.version_number.clone();
        let cache_dir = request.layout.content_root().join("cache").join("modpacks");
        let pack_path = cache_dir.join(format!(
            "{}-{}.mrpack",
            safe_cache_segment(&request.project_id),
            safe_cache_segment(&version_id)
        ));
        let pack_request = api_file_request(
            format!("modpack:{}:{}", request.project_id, version_id),
            &pack_file,
            pack_path.clone(),
            DownloadCategory::Modpack,
        )?;
        self.downloader
            .download_all(vec![pack_request], control.clone(), events.clone())
            .await?;
        control.wait_active().await?;

        let index = read_pack_index(&pack_path)?;
        control.wait_active().await?;
        if index.game != "minecraft" {
            return Err(CoreError::UnsupportedMetadata(format!(
                "不支持的整合包游戏类型：{}",
                index.game
            )));
        }
        if index.format_version != 1 {
            return Err(CoreError::UnsupportedMetadata(format!(
                "不支持的 Modrinth 整合包格式版本：{}",
                index.format_version
            )));
        }
        validate_pack_dependencies(&index, &request.minecraft_version, &request.loader)?;

        let mut downloads = Vec::new();
        let mut planned_files = Vec::new();
        for file in &index.files {
            if file
                .env
                .as_ref()
                .and_then(|env| env.client.as_deref())
                .is_some_and(|side| side.eq_ignore_ascii_case("unsupported"))
            {
                continue;
            }
            let relative = safe_relative_path(&file.path)?;
            if is_protected_content_path(&relative) {
                return Err(CoreError::UnsafeArchiveEntry(file.path.clone()));
            }
            if file.downloads.is_empty() {
                return Err(CoreError::UnsupportedMetadata(format!(
                    "整合包文件 {} 没有下载地址",
                    file.path
                )));
            }
            let checksum = checksum_from_hashes(&file.hashes)?;
            let destination = request.layout.game_dir().join(&relative);
            let category = if relative.starts_with("mods") {
                DownloadCategory::Mod
            } else {
                DownloadCategory::Modpack
            };
            downloads.push(DownloadRequest {
                id: format!("modpack:{}:{}", request.project_id, file.path),
                urls: file.downloads.clone(),
                destination,
                checksum,
                size: file.file_size,
                category,
            });
            planned_files.push(file.path.replace('\\', "/"));
        }

        if !downloads.is_empty() {
            self.downloader
                .download_all(downloads, control.clone(), events)
                .await?;
        }
        control.wait_active().await?;
        let extracted_overrides =
            extract_overrides(&pack_path, request.layout.game_dir(), &control)?;
        control.wait_active().await?;
        let downloaded_files = planned_files.len();

        let manifest = ModpackManifest {
            schema_version: 1,
            pack: InstalledModpackRecord {
                project_id: request.project_id.clone(),
                project_title: fallback_title(&request.project_title, &request.project_id),
                version_id: version_id.clone(),
                version_name: version_name.clone(),
                version_number,
                pack_name: if index.name.trim().is_empty() {
                    request.project_title.clone()
                } else {
                    index.name
                },
                minecraft_version: request.minecraft_version,
                loader: request.loader,
                files: planned_files,
                installed_at: Utc::now().to_rfc3339(),
            },
        };
        write_atomic(
            request.layout.game_dir().join(MODPACK_MARKER),
            &serde_json::to_vec_pretty(&manifest)?,
        )
        .map_err(|error| CoreError::Other(format!("保存整合包记录失败：{error}")))?;

        Ok(ContentInstallOutcome {
            project_id: request.project_id,
            project_title: fallback_title(&request.project_title, "Modrinth 整合包"),
            version_id,
            version_name,
            downloaded_files,
            extracted_overrides,
        })
    }

    async fn fetch_versions(&self, project_id: &str) -> Result<Vec<ApiVersion>> {
        let url = self.api_url(&["v2", "project", project_id, "version"])?;
        self.network.fetch_json(url.as_str()).await
    }

    fn api_url(&self, segments: &[&str]) -> Result<Url> {
        let base = format!(
            "{}/",
            self.network
                .endpoints()
                .modrinth_api_base
                .trim_end_matches('/')
        );
        let mut url =
            Url::parse(&base).map_err(|error| CoreError::InvalidUrl(error.to_string()))?;
        let mut path = url
            .path_segments_mut()
            .map_err(|_| CoreError::InvalidUrl(base.clone()))?;
        path.pop_if_empty();
        for segment in segments {
            path.push(segment);
        }
        drop(path);
        Ok(url)
    }

    fn replace_mod_record(
        &self,
        layout: &ContentLayout,
        record: InstalledModRecord,
    ) -> Result<Option<String>> {
        let marker_path = layout.game_dir().join(MODS_MARKER);
        let mut manifest = load_manifest::<ModsManifest>(&marker_path).unwrap_or_default();
        manifest.schema_version = manifest_schema_version();
        let previous = manifest
            .mods
            .iter()
            .find(|item| item.project_id == record.project_id)
            .map(|item| item.filename.clone());
        manifest
            .mods
            .retain(|item| item.project_id != record.project_id);
        manifest.mods.push(record);
        manifest
            .mods
            .sort_by(|left, right| left.project_id.cmp(&right.project_id));
        write_atomic(&marker_path, &serde_json::to_vec_pretty(&manifest)?)
            .map_err(|error| CoreError::Other(format!("保存模组记录失败：{error}")))?;
        Ok(previous)
    }
}
