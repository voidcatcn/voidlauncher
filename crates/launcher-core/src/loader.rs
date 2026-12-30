use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use chrono::Utc;
use futures_util::future::try_join_all;
use launcher_platform::{
    InstanceLock, InstanceLockError, ManagedProcess, PlatformInfo, ProcessOutput, SpawnRequest,
    discover_java, write_atomic,
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::download::{
    DownloadControl, DownloadEvent, DownloadManager, DownloadOptions, DownloadRequest,
};
use crate::error::{CoreError, Result};
use crate::install::{
    ContentLayout, DownloadPlan, InstalledVersion, ResolvedLibrary, resolve_libraries,
};
use crate::launch::{read_log_tail, select_discovered_java};
use crate::model::{Checksum, DownloadCategory, VersionMetadata};
use crate::network::NetworkService;
use crate::rules::default_features;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum LoaderKind {
    #[default]
    Fabric,
    Forge,
    NeoForge,
}

impl LoaderKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Fabric => "Fabric",
            Self::Forge => "Forge",
            Self::NeoForge => "NeoForge",
        }
    }

    fn id(self) -> &'static str {
        match self {
            Self::Fabric => "fabric",
            Self::Forge => "forge",
            Self::NeoForge => "neoforge",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoaderVersion {
    pub kind: LoaderKind,
    pub minecraft_version: String,
    /// Official Maven/installer version. Forge and legacy NeoForge include
    /// the Minecraft version prefix (for example `1.20.1-47.4.5`).
    pub version: String,
    pub display_name: String,
    pub stable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoaderInstallRequest {
    pub kind: LoaderKind,
    pub minecraft_version: String,
    pub loader_version: Option<String>,
    pub layout: ContentLayout,
    pub cache_dir: PathBuf,
    pub java_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstalledLoader {
    pub kind: LoaderKind,
    pub minecraft_version: String,
    pub loader_version: String,
    pub version_id: String,
    pub version_json: PathBuf,
}

#[derive(Debug, Clone)]
pub struct LoaderInstaller {
    network: NetworkService,
    download_options: DownloadOptions,
}

impl LoaderInstaller {
    pub fn new(network: NetworkService, download_options: DownloadOptions) -> Self {
        Self {
            network,
            download_options,
        }
    }

    pub fn network(&self) -> &NetworkService {
        &self.network
    }

    pub async fn list_versions(
        &self,
        kind: LoaderKind,
        minecraft_version: &str,
        control: DownloadControl,
    ) -> Result<Vec<LoaderVersion>> {
        validate_version_segment(minecraft_version, "Minecraft")?;
        control.wait_active().await?;
        let mut versions = match kind {
            LoaderKind::Fabric => {
                self.list_fabric_versions(minecraft_version, &control)
                    .await?
            }
            LoaderKind::Forge => {
                self.list_forge_versions(minecraft_version, &control)
                    .await?
            }
            LoaderKind::NeoForge => {
                self.list_neoforge_versions(minecraft_version, &control)
                    .await?
            }
        };
        sort_loader_versions(&mut versions);
        Ok(versions)
    }

    pub async fn install(
        &self,
        request: LoaderInstallRequest,
        control: DownloadControl,
        events: Option<mpsc::UnboundedSender<DownloadEvent>>,
    ) -> Result<InstalledLoader> {
        validate_version_segment(&request.minecraft_version, "Minecraft")?;
        control.wait_active().await?;
        std::fs::create_dir_all(request.layout.content_root())?;
        let _lock = acquire_instance_lock(&request.layout)?;
        let base_metadata = load_base_metadata(&request.layout, &request.minecraft_version)?;
        let versions = self
            .list_versions(request.kind, &request.minecraft_version, control.clone())
            .await?;
        let selected = select_loader_version(
            versions,
            request.kind,
            &request.minecraft_version,
            request.loader_version.as_deref(),
        )?;

        match request.kind {
            LoaderKind::Fabric => {
                self.install_fabric(request, selected, control, events)
                    .await
            }
            LoaderKind::Forge | LoaderKind::NeoForge => {
                self.install_forge_family(
                    request,
                    selected,
                    base_metadata.required_java_major(),
                    control,
                    events,
                )
                .await
            }
        }
    }

    async fn list_fabric_versions(
        &self,
        minecraft_version: &str,
        control: &DownloadControl,
    ) -> Result<Vec<LoaderVersion>> {
        let url = format!(
            "{}/v2/versions/loader/{}?limit=1000",
            self.network
                .endpoints()
                .fabric_meta_base
                .trim_end_matches('/'),
            minecraft_version
        );
        let bytes = fetch_controlled(&self.network, &url, control).await?;
        let entries: Vec<FabricVersionEntry> = serde_json::from_slice(&bytes)?;
        Ok(entries
            .into_iter()
            .filter_map(|entry| {
                let version = entry.loader.version.trim();
                if version.is_empty() {
                    return None;
                }
                Some(LoaderVersion {
                    kind: LoaderKind::Fabric,
                    minecraft_version: minecraft_version.to_owned(),
                    version: version.to_owned(),
                    display_name: format!("Fabric {version}"),
                    stable: entry.loader.stable,
                })
            })
            .collect())
    }

    async fn list_forge_versions(
        &self,
        minecraft_version: &str,
        control: &DownloadControl,
    ) -> Result<Vec<LoaderVersion>> {
        let url = format!(
            "{}/net/minecraftforge/forge/maven-metadata.xml",
            self.network
                .endpoints()
                .forge_maven_base
                .trim_end_matches('/')
        );
        let bytes = fetch_controlled(&self.network, &url, control).await?;
        let versions = parse_maven_versions(&bytes);
        Ok(forge_versions_for_minecraft(
            LoaderKind::Forge,
            minecraft_version,
            versions,
        ))
    }

    async fn list_neoforge_versions(
        &self,
        minecraft_version: &str,
        control: &DownloadControl,
    ) -> Result<Vec<LoaderVersion>> {
        let base = self
            .network
            .endpoints()
            .neoforge_maven_base
            .trim_end_matches('/');
        if is_legacy_neoforge(minecraft_version) {
            let url = format!("{base}/net/neoforged/forge/maven-metadata.xml");
            let bytes = fetch_controlled(&self.network, &url, control).await?;
            return Ok(forge_versions_for_minecraft(
                LoaderKind::NeoForge,
                minecraft_version,
                parse_maven_versions(&bytes),
            ));
        }

        let prefix = neoforge_version_prefix(minecraft_version).ok_or_else(|| {
            CoreError::UnsupportedMetadata(format!(
                "NeoForge 暂不支持 Minecraft {minecraft_version}"
            ))
        })?;
        let url = format!("{base}/net/neoforged/neoforge/maven-metadata.xml");
        let bytes = fetch_controlled(&self.network, &url, control).await?;
        Ok(parse_maven_versions(&bytes)
            .into_iter()
            .filter_map(|version| {
                let suffix = version.strip_prefix(&prefix)?;
                if !suffix.as_bytes().first().is_some_and(u8::is_ascii_digit) {
                    return None;
                }
                Some(LoaderVersion {
                    kind: LoaderKind::NeoForge,
                    minecraft_version: minecraft_version.to_owned(),
                    display_name: format!("NeoForge {version}"),
                    stable: !is_prerelease(&version),
                    version,
                })
            })
            .collect())
    }
}

fn append_resolved_library(output: &mut Vec<PendingArtifact>, library: ResolvedLibrary) {
    let ResolvedLibrary {
        name,
        artifact,
        native_jar,
    } = library;
    if let Some(artifact) = artifact {
        output.push(PendingArtifact {
            id: format!("library:{name}"),
            path: artifact.path,
            url: artifact.url,
            sha1: artifact.sha1,
            size: artifact.size,
            category: DownloadCategory::Library,
        });
    }
    if let Some(native) = native_jar {
        output.push(PendingArtifact {
            id: format!("natives:{name}"),
            path: native.path,
            url: native.url,
            sha1: native.sha1,
            size: native.size,
            category: DownloadCategory::Natives,
        });
    }
}

async fn populate_missing_sha1(
    artifacts: &mut [PendingArtifact],
    network: &NetworkService,
    control: &DownloadControl,
) -> Result<()> {
    let sidecar_urls = artifacts
        .iter()
        .enumerate()
        .filter(|(_, artifact)| {
            artifact
                .sha1
                .as_deref()
                .map(str::trim)
                .is_none_or(str::is_empty)
        })
        .map(|(index, artifact)| (index, format!("{}.sha1", artifact.url)))
        .collect::<Vec<_>>();
    let futures = sidecar_urls.into_iter().map(|(index, url)| {
        let network = network.clone();
        let control = control.clone();
        async move {
            let bytes = fetch_controlled(&network, &url, &control).await?;
            Ok::<_, CoreError>((index, parse_sha1_sidecar(&bytes, &url)?))
        }
    });
    let digests = try_join_all(futures).await?;
    for (index, digest) in digests {
        artifacts[index].sha1 = Some(digest);
    }
    for artifact in artifacts {
        if let Some(sha1) = artifact.sha1.as_deref() {
            artifact.sha1 = Some(normalize_sha1(sha1, &artifact.url)?);
        }
    }
    Ok(())
}

async fn fetch_controlled(
    network: &NetworkService,
    url: &str,
    control: &DownloadControl,
) -> Result<Vec<u8>> {
    control.wait_active().await?;
    let cancellation = control.cancellation_token();
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err(CoreError::Cancelled),
        result = network.fetch_bytes(url) => result,
    }
}

async fn resolve_installer_java(explicit: Option<&Path>, required_major: u32) -> Result<PathBuf> {
    if let Some(path) = explicit {
        if !path.is_file() {
            return Err(CoreError::LaunchArgument(format!(
                "指定的 Java 不存在：{}",
                path.display()
            )));
        }
        return Ok(path.to_path_buf());
    }
    let installations = discover_java(None).await;
    let selected =
        select_discovered_java(&installations, required_major).ok_or(CoreError::JavaNotFound {
            required: required_major,
        })?;
    if required_major == 17 && selected.major_version == Some(21) {
        tracing::warn!(
            java = %selected.path.display(),
            "Java 17 was not found; falling back to Java 21 for loader installer"
        );
    }
    Ok(selected.path.clone())
}

fn select_loader_version(
    versions: Vec<LoaderVersion>,
    kind: LoaderKind,
    minecraft_version: &str,
    requested: Option<&str>,
) -> Result<LoaderVersion> {
    let requested = requested.map(str::trim).filter(|value| !value.is_empty());
    if let Some(requested) = requested {
        validate_version_segment(requested, kind.label())?;
        let mc_prefix = format!("{minecraft_version}-");
        let matching = versions.into_iter().find(|candidate| {
            candidate.version == requested
                || (matches!(kind, LoaderKind::Forge | LoaderKind::NeoForge)
                    && candidate.version.strip_prefix(&mc_prefix) == Some(requested))
        });
        return matching.ok_or_else(|| {
            CoreError::UnsupportedMetadata(format!(
                "未找到适用于 Minecraft {minecraft_version} 的 {} {}",
                kind.label(),
                requested
            ))
        });
    }
    versions.into_iter().next().ok_or_else(|| {
        CoreError::UnsupportedMetadata(format!(
            "未找到适用于 Minecraft {minecraft_version} 的 {} 版本",
            kind.label()
        ))
    })
}

fn validate_fabric_profile(metadata: &VersionMetadata, minecraft_version: &str) -> Result<()> {
    validate_version_segment(&metadata.id, "Fabric 版本 ID")?;
    if metadata.inherits_from.as_deref() != Some(minecraft_version) {
        return Err(CoreError::UnsupportedMetadata(format!(
            "Fabric profile 声明继承 {}，但请求的是 {minecraft_version}",
            metadata.inherits_from.as_deref().unwrap_or("未知版本")
        )));
    }
    if metadata.main_class.trim().is_empty() {
        return Err(CoreError::UnsupportedMetadata(
            "Fabric profile 缺少 mainClass".into(),
        ));
    }
    Ok(())
}

fn load_base_metadata(layout: &ContentLayout, minecraft_version: &str) -> Result<VersionMetadata> {
    let path = layout.version_json(minecraft_version);
    if !path.is_file() {
        return Err(CoreError::Other(format!(
            "请先安装 Minecraft {minecraft_version} 原版版本"
        )));
    }
    Ok(serde_json::from_slice(&std::fs::read(path)?)?)
}

fn acquire_instance_lock(layout: &ContentLayout) -> Result<InstanceLock> {
    let lock_path = layout.game_dir().join(".void-launcher.lock");
    InstanceLock::try_acquire(&lock_path).map_err(|error| match error {
        InstanceLockError::AlreadyLocked { .. } => {
            CoreError::GameDirectoryLocked(layout.game_dir().to_path_buf())
        }
        InstanceLockError::Io { source, .. } => CoreError::Io(source),
    })
}

fn installer_artifact(
    kind: LoaderKind,
    minecraft_version: &str,
    version: &str,
    network: &NetworkService,
) -> Result<InstallerArtifact> {
    validate_version_segment(version, kind.label())?;
    let artifact = match kind {
        LoaderKind::Fabric => {
            return Err(CoreError::UnsupportedMetadata(
                "Fabric 不使用安装器 JAR".into(),
            ));
        }
        LoaderKind::Forge => {
            let file_name = format!("forge-{version}-installer.jar");
            let url = format!(
                "{}/net/minecraftforge/forge/{version}/{file_name}",
                network.endpoints().forge_maven_base.trim_end_matches('/')
            );
            InstallerArtifact { url, file_name }
        }
        LoaderKind::NeoForge if is_legacy_neoforge(minecraft_version) => {
            let file_name = format!("forge-{version}-installer.jar");
            let url = format!(
                "{}/net/neoforged/forge/{version}/{file_name}",
                network
                    .endpoints()
                    .neoforge_maven_base
                    .trim_end_matches('/')
            );
            InstallerArtifact { url, file_name }
        }
        LoaderKind::NeoForge => {
            let file_name = format!("neoforge-{version}-installer.jar");
            let url = format!(
                "{}/net/neoforged/neoforge/{version}/{file_name}",
                network
                    .endpoints()
                    .neoforge_maven_base
                    .trim_end_matches('/')
            );
            InstallerArtifact { url, file_name }
        }
    };
    Ok(artifact)
}

fn installer_cache_path(
    cache_dir: &Path,
    kind: LoaderKind,
    minecraft_version: &str,
    version: &str,
    file_name: &str,
) -> PathBuf {
    cache_dir
        .join("loaders")
        .join("installers")
        .join(kind.id())
        .join(minecraft_version)
        .join(version)
        .join(file_name)
}

fn installer_log_path(
    cache_dir: &Path,
    kind: LoaderKind,
    minecraft_version: &str,
    version: &str,
) -> PathBuf {
    let timestamp = Utc::now().format("%Y%m%d-%H%M%S");
    cache_dir.join("loaders").join("logs").join(format!(
        "{}-{}-{}-{timestamp}.log",
        kind.id(),
        minecraft_version,
        version
    ))
}

fn installer_log_tail(path: &Path) -> String {
    let tail = read_log_tail(path, 16 * 1024).unwrap_or_default();
    let trimmed = tail.trim();
    if trimmed.is_empty() {
        return "安装器没有输出日志".into();
    }
    let output = trimmed.chars().rev().take(2400).collect::<String>();
    output.chars().rev().collect()
}

fn emit_stage(events: Option<&mpsc::UnboundedSender<DownloadEvent>>, label: String) {
    if let Some(sender) = events {
        let _ = sender.send(DownloadEvent::Stage { label });
    }
}

fn import_installer_stage(
    layout: &ContentLayout,
    stage: &Path,
    minecraft_version: &str,
) -> Result<(String, VersionMetadata)> {
    let versions_dir = stage.join("versions");
    let entries = std::fs::read_dir(&versions_dir).map_err(|error| {
        CoreError::Other(format!(
            "{} 安装器没有生成 versions 目录：{error}",
            versions_dir.display()
        ))
    })?;
    let mut candidates = Vec::<(PathBuf, VersionMetadata)>::new();
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|file_type| file_type.is_dir()) {
            continue;
        }
        let directory = entry.path();
        let version_id = entry.file_name().to_string_lossy().into_owned();
        let metadata_path = directory.join(format!("{version_id}.json"));
        let Ok(bytes) = std::fs::read(&metadata_path) else {
            continue;
        };
        let Ok(metadata) = serde_json::from_slice::<VersionMetadata>(&bytes) else {
            continue;
        };
        if metadata.id == version_id {
            candidates.push((directory, metadata));
        }
    }

    let mut matching = candidates
        .iter()
        .filter(|(_, metadata)| metadata.inherits_from.as_deref() == Some(minecraft_version))
        .cloned()
        .collect::<Vec<_>>();
    if matching.is_empty() {
        matching = candidates
            .into_iter()
            .filter(|(_, metadata)| {
                metadata.id != minecraft_version
                    && metadata.main_class != "net.minecraft.client.main.Main"
            })
            .collect();
    }
    if matching.len() != 1 {
        return Err(CoreError::UnsupportedMetadata(format!(
            "安装器生成了 {} 个候选加载器版本，无法确定要导入的版本",
            matching.len()
        )));
    }
    let (source_dir, metadata) = matching.remove(0);
    let version_id = metadata.id.clone();
    if metadata.main_class.trim().is_empty() {
        return Err(CoreError::UnsupportedMetadata(
            "安装器生成的版本元数据缺少 mainClass".into(),
        ));
    }
    if metadata.inherits_from.as_deref() != Some(minecraft_version)
        && metadata.downloads.client.is_none()
    {
        return Err(CoreError::UnsupportedMetadata(
            "安装器生成的版本元数据既没有继承关系，也没有客户端下载信息".into(),
        ));
    }

    copy_tree_contents(&source_dir, &layout.version_dir(&version_id))?;
    let stage_libraries = stage.join("libraries");
    if stage_libraries.is_dir() {
        copy_tree_contents(&stage_libraries, &layout.libraries_dir())?;
    }
    inherit_installation_marker(layout, minecraft_version, &version_id)?;
    Ok((version_id, metadata))
}

fn copy_tree_contents(source: &Path, destination: &Path) -> Result<()> {
    std::fs::create_dir_all(destination)?;
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            continue;
        }
        let target = destination.join(entry.file_name());
        if file_type.is_dir() {
            copy_tree_contents(&entry.path(), &target)?;
        } else if file_type.is_file() {
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

fn inherit_installation_marker(
    layout: &ContentLayout,
    base_version_id: &str,
    loader_version_id: &str,
) -> Result<()> {
    let base_marker = layout.installation_marker(base_version_id);
    if !base_marker.is_file() {
        return Ok(());
    }
    let bytes = std::fs::read(base_marker)?;
    let Ok(mut installed) = serde_json::from_slice::<InstalledVersion>(&bytes) else {
        return Ok(());
    };
    installed.version_id = loader_version_id.to_owned();
    installed.layout = layout.clone();
    installed.natives_dir = layout.natives_dir(loader_version_id);
    installed.installed_at = Utc::now();
    write_atomic(
        layout.installation_marker(loader_version_id),
        &serde_json::to_vec_pretty(&installed)?,
    )
    .map_err(launcher_platform::PlatformError::from)?;
    Ok(())
}

fn parse_maven_versions(bytes: &[u8]) -> Vec<String> {
    static VERSION_RE: OnceLock<Regex> = OnceLock::new();
    let regex =
        VERSION_RE.get_or_init(|| Regex::new(r"<version>\s*([^<]+?)\s*</version>").expect("regex"));
    let text = String::from_utf8_lossy(bytes);
    let mut seen = HashSet::new();
    regex
        .captures_iter(&text)
        .filter_map(|captures| captures.get(1).map(|value| decode_xml_text(value.as_str())))
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty() && seen.insert(value.clone()))
        .collect()
}

fn decode_xml_text(value: &str) -> String {
    value
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

fn forge_versions_for_minecraft(
    kind: LoaderKind,
    minecraft_version: &str,
    versions: Vec<String>,
) -> Vec<LoaderVersion> {
    let prefix = format!("{minecraft_version}-");
    versions
        .into_iter()
        .filter_map(|version| {
            let logical = version.strip_prefix(&prefix)?;
            if logical.is_empty() {
                return None;
            }
            Some(LoaderVersion {
                kind,
                minecraft_version: minecraft_version.to_owned(),
                display_name: format!("{} {logical}", kind.label()),
                stable: !is_prerelease(logical),
                version,
            })
        })
        .collect()
}

fn sort_loader_versions(versions: &mut [LoaderVersion]) {
    versions.sort_by(|left, right| {
        (!left.stable)
            .cmp(&!right.stable)
            .then_with(|| {
                numeric_version_tokens(&right.version).cmp(&numeric_version_tokens(&left.version))
            })
            .then_with(|| right.version.cmp(&left.version))
    });
}

fn numeric_version_tokens(value: &str) -> Vec<u64> {
    value
        .split(|character: char| !character.is_ascii_digit())
        .filter(|token| !token.is_empty())
        .filter_map(|token| token.parse::<u64>().ok())
        .collect()
}

fn is_prerelease(value: &str) -> bool {
    value
        .split(|character: char| !character.is_ascii_alphanumeric())
        .any(|token| {
            matches!(
                token.to_ascii_lowercase().as_str(),
                "alpha" | "beta" | "snapshot" | "pre" | "preview" | "rc"
            )
        })
}

fn neoforge_version_prefix(minecraft_version: &str) -> Option<String> {
    let rest = minecraft_version.strip_prefix("1.")?;
    let mut parts = rest.split('.');
    let major = parts.next()?;
    if major.is_empty() || !major.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let minor = parts.next().unwrap_or("0");
    if minor.is_empty() || !minor.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some(format!("{major}.{minor}."))
}

fn is_legacy_neoforge(minecraft_version: &str) -> bool {
    minecraft_version == "1.20.1"
}

fn logical_loader_version(
    kind: LoaderKind,
    minecraft_version: &str,
    artifact_version: &str,
) -> String {
    match kind {
        LoaderKind::Fabric => artifact_version.to_owned(),
        LoaderKind::Forge => artifact_version
            .strip_prefix(&format!("{minecraft_version}-"))
            .unwrap_or(artifact_version)
            .to_owned(),
        LoaderKind::NeoForge if is_legacy_neoforge(minecraft_version) => artifact_version
            .strip_prefix(&format!("{minecraft_version}-"))
            .unwrap_or(artifact_version)
            .to_owned(),
        LoaderKind::NeoForge => artifact_version.to_owned(),
    }
}

fn parse_sha1_sidecar(bytes: &[u8], url: &str) -> Result<String> {
    let text = String::from_utf8_lossy(bytes);
    let token = text.split_whitespace().next().unwrap_or_default();
    normalize_sha1(token, url)
        .map_err(|_| CoreError::UnsupportedMetadata(format!("{url} 没有有效的 SHA-1 校验值")))
}

fn normalize_sha1(value: &str, context: &str) -> Result<String> {
    let value = value.trim();
    if value.len() != 40 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(CoreError::UnsupportedMetadata(format!(
            "{context} 的 SHA-1 校验值无效"
        )));
    }
    Ok(value.to_ascii_lowercase())
}

fn validate_version_segment(value: &str, label: &str) -> Result<()> {
    if value.is_empty()
        || matches!(value, "." | "..")
        || value.chars().any(|character| {
            character.is_control()
                || matches!(
                    character,
                    '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'
                )
        })
    {
        return Err(CoreError::UnsupportedMetadata(format!(
            "{label} 版本标识无效：{value:?}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn version(kind: LoaderKind, value: &str, stable: bool) -> LoaderVersion {
        LoaderVersion {
            kind,
            minecraft_version: "1.21.1".into(),
            version: value.into(),
            display_name: format!("{} {value}", kind.label()),
            stable,
        }
    }

    #[test]
    fn parses_and_sorts_forge_versions_for_the_requested_minecraft_version() {
        let xml = br#"
            <metadata><versioning><versions>
              <version>1.20.1-47.4.4</version>
              <version>1.21.1-52.1.0</version>
              <version>1.20.1-47.4.5</version>
              <version>1.20.10-1.0.0</version>
            </versions></versioning></metadata>
        "#;
        let mut versions =
            forge_versions_for_minecraft(LoaderKind::Forge, "1.20.1", parse_maven_versions(xml));
        sort_loader_versions(&mut versions);
        assert_eq!(versions.len(), 2);
        assert_eq!(versions[0].version, "1.20.1-47.4.5");
        assert_eq!(versions[0].display_name, "Forge 47.4.5");
    }

    #[test]
    fn maps_neoforge_versions_and_builds_official_installer_urls() {
        assert_eq!(neoforge_version_prefix("1.21.1").as_deref(), Some("21.1."));
        assert_eq!(neoforge_version_prefix("1.21").as_deref(), Some("21.0."));
        assert_eq!(neoforge_version_prefix("1.20.4").as_deref(), Some("20.4."));
        assert!(is_legacy_neoforge("1.20.1"));

        let network =
            NetworkService::new(crate::network::Endpoints::default(), false).expect("network");
        let modern = installer_artifact(LoaderKind::NeoForge, "1.21.1", "21.1.269", &network)
            .expect("modern artifact");
        assert_eq!(
            modern.url,
            "https://maven.neoforged.net/releases/net/neoforged/neoforge/21.1.269/neoforge-21.1.269-installer.jar"
        );
        let legacy =
            installer_artifact(LoaderKind::NeoForge, "1.20.1", "1.20.1-47.1.106", &network)
                .expect("legacy artifact");
        assert_eq!(
            legacy.url,
            "https://maven.neoforged.net/releases/net/neoforged/forge/1.20.1-47.1.106/forge-1.20.1-47.1.106-installer.jar"
        );
    }

    #[test]
    fn selects_latest_stable_fabric_and_accepts_requested_alias() {
        let mut versions = vec![
            version(LoaderKind::Fabric, "0.20.0", false),
            version(LoaderKind::Fabric, "0.20.1", true),
            version(LoaderKind::Fabric, "0.19.5", false),
        ];
        sort_loader_versions(&mut versions);
        assert_eq!(versions[0].version, "0.20.1");

        let forge_versions = vec![
            version(LoaderKind::Forge, "1.21.1-52.1.0", true),
            version(LoaderKind::Forge, "1.21.1-52.1.1", true),
        ];
        let selected =
            select_loader_version(forge_versions, LoaderKind::Forge, "1.21.1", Some("52.1.1"))
                .expect("alias");
        assert_eq!(selected.version, "1.21.1-52.1.1");
    }

    #[test]
    fn validates_sha1_sidecars() {
        let digest = "0123456789abcdef0123456789abcdef01234567";
        assert_eq!(
            parse_sha1_sidecar(format!("{digest}  file.jar\n").as_bytes(), "test").expect("sha1"),
            digest
        );
        assert!(parse_sha1_sidecar(b"not-a-sha1", "test").is_err());
    }

    #[test]
    fn imports_only_the_loader_version_and_libraries_from_an_installer_stage() {
        let temp = tempfile::tempdir().expect("tempdir");
        let layout = ContentLayout::isolated(temp.path().join("content"), temp.path().join("game"));
        std::fs::create_dir_all(layout.version_dir("1.21.1")).expect("base dir");
        std::fs::write(
            layout.version_json("1.21.1"),
            serde_json::to_vec(&json!({
                "id": "1.21.1",
                "type": "release",
                "mainClass": "base-version-marker"
            }))
            .expect("json"),
        )
        .expect("base json");
        let base_marker = InstalledVersion {
            version_id: "1.21.1".into(),
            layout: layout.clone(),
            client_jar: layout.client_jar("1.21.1"),
            natives_dir: layout.natives_dir("1.21.1"),
            asset_index_id: Some("17".into()),
            logging_file: None,
            runtime_java: Some(temp.path().join("runtime/bin/java")),
            installed_at: Utc::now(),
        };
        std::fs::write(
            layout.installation_marker("1.21.1"),
            serde_json::to_vec(&base_marker).expect("marker"),
        )
        .expect("write marker");

        let stage = temp.path().join("stage");
        std::fs::create_dir_all(stage.join("versions/1.21.1")).expect("vanilla dir");
        std::fs::write(
            stage.join("versions/1.21.1/1.21.1.json"),
            br#"{"id":"1.21.1","mainClass":"net.minecraft.client.main.Main"}"#,
        )
        .expect("vanilla json");
        std::fs::create_dir_all(stage.join("versions/neoforge-21.1.269")).expect("loader dir");
        std::fs::write(
            stage.join("versions/neoforge-21.1.269/neoforge-21.1.269.json"),
            serde_json::to_vec(&json!({
                "id": "neoforge-21.1.269",
                "inheritsFrom": "1.21.1",
                "mainClass": "cpw.mods.bootstraplauncher.BootstrapLauncher",
                "arguments": {"game": ["--launchTarget", "forgeclient"], "jvm": []}
            }))
            .expect("loader json"),
        )
        .expect("loader json");
        std::fs::create_dir_all(stage.join("libraries/example/lib")).expect("libs dir");
        std::fs::write(stage.join("libraries/example/lib/lib.jar"), b"library").expect("library");
        std::fs::write(stage.join("launcher_profiles.json"), b"{\"profiles\":{}}")
            .expect("profiles");

        let (version_id, metadata) =
            import_installer_stage(&layout, &stage, "1.21.1").expect("import");
        assert_eq!(version_id, "neoforge-21.1.269");
        assert_eq!(metadata.inherits_from.as_deref(), Some("1.21.1"));
        assert!(layout.version_json("neoforge-21.1.269").is_file());
        let base_metadata: VersionMetadata =
            serde_json::from_slice(&std::fs::read(layout.version_json("1.21.1")).expect("base"))
                .expect("base metadata");
        assert_eq!(base_metadata.main_class, "base-version-marker");
        assert_eq!(
            std::fs::read(layout.libraries_dir().join("example/lib/lib.jar")).expect("copied"),
            b"library"
        );
        assert!(
            !layout
                .content_root()
                .join("launcher_profiles.json")
                .exists()
        );

        let marker = serde_json::from_slice::<InstalledVersion>(
            &std::fs::read(layout.installation_marker("neoforge-21.1.269")).expect("marker"),
        )
        .expect("marker json");
        assert_eq!(marker.version_id, "neoforge-21.1.269");
        assert!(marker.runtime_java.is_some());
    }
}

#[derive(Debug, Deserialize)]
struct FabricVersionEntry {
    loader: FabricLoaderInfo,
}

#[derive(Debug, Deserialize)]
struct FabricLoaderInfo {
    version: String,
    #[serde(default)]
    stable: bool,
}

#[derive(Debug, Clone)]
struct PendingArtifact {
    id: String,
    path: PathBuf,
    url: String,
    sha1: Option<String>,
    size: Option<u64>,
    category: DownloadCategory,
}

#[derive(Debug)]
struct InstallerArtifact {
    url: String,
    file_name: String,
}

impl LoaderInstaller {
    async fn install_fabric(
        &self,
        request: LoaderInstallRequest,
        selected: LoaderVersion,
        control: DownloadControl,
        events: Option<mpsc::UnboundedSender<DownloadEvent>>,
    ) -> Result<InstalledLoader> {
        validate_version_segment(&selected.version, "Fabric Loader")?;
        let url = format!(
            "{}/v2/versions/loader/{}/{}/profile/json",
            self.network
                .endpoints()
                .fabric_meta_base
                .trim_end_matches('/'),
            request.minecraft_version,
            selected.version
        );
        let profile_bytes = fetch_controlled(&self.network, &url, &control).await?;
        let metadata: VersionMetadata = serde_json::from_slice(&profile_bytes)?;
        validate_fabric_profile(&metadata, &request.minecraft_version)?;

        let platform = PlatformInfo::current();
        let resolved = resolve_libraries(
            &metadata,
            &platform,
            &default_features(),
            &self.network.endpoints().libraries_base_url,
        );
        let mut artifacts = Vec::<PendingArtifact>::new();
        for library in resolved {
            append_resolved_library(&mut artifacts, library);
        }
        populate_missing_sha1(&mut artifacts, &self.network, &control).await?;

        let mut plan = DownloadPlan::default();
        for artifact in artifacts {
            let sha1 =
                Some(artifact.sha1.ok_or_else(|| {
                    CoreError::UnsupportedMetadata("Fabric 依赖缺少 SHA-1".into())
                })?);
            plan.push_artifact(
                &self.network,
                artifact.id,
                &artifact.url,
                &sha1,
                artifact.size,
                request.layout.libraries_dir().join(artifact.path),
                artifact.category,
            )?;
        }
        if !plan.requests.is_empty() {
            DownloadManager::new(self.network.clone(), self.download_options.clone())
                .download_all(plan.requests, control.clone(), events)
                .await?;
        }
        control.wait_active().await?;

        let version_json = request.layout.version_json(&metadata.id);
        write_atomic(&version_json, &profile_bytes)
            .map_err(launcher_platform::PlatformError::from)?;
        inherit_installation_marker(&request.layout, &request.minecraft_version, &metadata.id)?;

        Ok(InstalledLoader {
            kind: LoaderKind::Fabric,
            minecraft_version: request.minecraft_version,
            loader_version: selected.version,
            version_id: metadata.id,
            version_json,
        })
    }

    async fn install_forge_family(
        &self,
        request: LoaderInstallRequest,
        selected: LoaderVersion,
        required_java_major: u32,
        control: DownloadControl,
        events: Option<mpsc::UnboundedSender<DownloadEvent>>,
    ) -> Result<InstalledLoader> {
        let artifact = installer_artifact(
            request.kind,
            &request.minecraft_version,
            &selected.version,
            &self.network,
        )?;
        let checksum_url = format!("{}.sha1", artifact.url);
        let checksum_bytes = fetch_controlled(&self.network, &checksum_url, &control).await?;
        let installer_sha1 = parse_sha1_sidecar(&checksum_bytes, &checksum_url)?;
        let installer_path = installer_cache_path(
            &request.cache_dir,
            request.kind,
            &request.minecraft_version,
            &selected.version,
            &artifact.file_name,
        );
        let download_request = DownloadRequest {
            id: format!(
                "loader-installer:{}:{}",
                request.kind.id(),
                selected.version
            ),
            urls: vec![artifact.url],
            destination: installer_path.clone(),
            checksum: Checksum::Sha1(installer_sha1),
            size: None,
            category: DownloadCategory::Loader,
        };
        DownloadManager::new(self.network.clone(), self.download_options.clone())
            .download_all(vec![download_request], control.clone(), events.clone())
            .await?;
        control.wait_active().await?;

        let java =
            resolve_installer_java(request.java_path.as_deref(), required_java_major).await?;
        emit_stage(
            events.as_ref(),
            format!("正在运行 {} 安装器…", request.kind.label()),
        );
        let stage_root = request.cache_dir.join("loaders").join("stages");
        std::fs::create_dir_all(&stage_root)?;
        let stage = tempfile::Builder::new()
            .prefix(&format!("{}-", request.kind.id()))
            .tempdir_in(&stage_root)?;
        write_atomic(
            stage.path().join("launcher_profiles.json"),
            br#"{"profiles":{}}"#,
        )
        .map_err(launcher_platform::PlatformError::from)?;
        let log_file = installer_log_path(
            &request.cache_dir,
            request.kind,
            &request.minecraft_version,
            &selected.version,
        );
        let args = vec![
            OsString::from("-jar"),
            installer_path.as_os_str().to_owned(),
            OsString::from("--installClient"),
            stage.path().as_os_str().to_owned(),
        ];
        let mut process = ManagedProcess::spawn(SpawnRequest {
            program: java,
            args,
            working_directory: stage.path().to_path_buf(),
            env: BTreeMap::new(),
            output: ProcessOutput::CombinedFile(log_file.clone()),
        })?;
        let process_control = process.control();
        let cancellation = control.cancellation_token();
        let status = tokio::select! {
            biased;
            _ = cancellation.cancelled() => {
                let _ = process_control.terminate();
                let _ = process.wait().await;
                return Err(CoreError::Cancelled);
            }
            status = process.wait() => status?,
        };
        if control.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        if !status.success() {
            return Err(CoreError::Other(format!(
                "{} 安装器退出失败（{}）：{}",
                request.kind.label(),
                status
                    .code()
                    .map_or_else(|| "无退出码".into(), |code| code.to_string()),
                installer_log_tail(&log_file)
            )));
        }

        control.wait_active().await?;
        emit_stage(
            events.as_ref(),
            format!("正在导入 {} 版本与依赖库…", request.kind.label()),
        );
        let layout = request.layout.clone();
        let stage_path = stage.path().to_path_buf();
        let minecraft_version = request.minecraft_version.clone();
        let (version_id, _metadata) = tokio::task::spawn_blocking(move || {
            import_installer_stage(&layout, &stage_path, &minecraft_version)
        })
        .await??;
        if control.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        let version_json = request.layout.version_json(&version_id);
        if !version_json.is_file() {
            return Err(CoreError::UnsupportedMetadata(format!(
                "{} 安装器没有生成可用的版本元数据",
                request.kind.label()
            )));
        }

        Ok(InstalledLoader {
            kind: request.kind,
            loader_version: logical_loader_version(
                request.kind,
                &request.minecraft_version,
                &selected.version,
            ),
            minecraft_version: request.minecraft_version,
            version_id,
            version_json,
        })
    }
}
