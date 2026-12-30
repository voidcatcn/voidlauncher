use std::collections::HashMap;
use std::future::Future;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Utc};
use launcher_platform::{ArchKind, PlatformInfo, write_atomic};
use serde::{Deserialize, Serialize};

use crate::download::{
    DownloadControl, DownloadEvent, DownloadManager, DownloadOptions, DownloadRequest,
};
use crate::error::{CoreError, Result};
use crate::model::*;
use crate::network::{NetworkService, hex_digest};
use crate::rules::{RuleContext, default_features};

const MANIFEST_CACHE_TTL: Duration = Duration::from_secs(15 * 60);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ContentLayout {
    content_root: PathBuf,
    game_dir: PathBuf,
}

impl ContentLayout {
    pub fn isolated(content_root: impl Into<PathBuf>, game_dir: impl Into<PathBuf>) -> Self {
        Self {
            content_root: content_root.into(),
            game_dir: game_dir.into(),
        }
    }

    pub fn shared(game_dir: impl Into<PathBuf>) -> Self {
        let game_dir = game_dir.into();
        Self {
            content_root: game_dir.clone(),
            game_dir,
        }
    }

    pub fn content_root(&self) -> &Path {
        &self.content_root
    }
    pub fn game_dir(&self) -> &Path {
        &self.game_dir
    }
    pub fn libraries_dir(&self) -> PathBuf {
        self.content_root.join("libraries")
    }
    pub fn assets_dir(&self) -> PathBuf {
        self.content_root.join("assets")
    }
    pub fn assets_indexes_dir(&self) -> PathBuf {
        self.assets_dir().join("indexes")
    }
    pub fn virtual_assets_dir(&self, asset_index_id: &str) -> PathBuf {
        self.assets_dir()
            .join("virtual")
            .join(safe_segment(asset_index_id))
    }
    pub fn resources_dir(&self) -> PathBuf {
        self.game_dir.join("resources")
    }
    pub fn assets_objects_dir(&self) -> PathBuf {
        self.assets_dir().join("objects")
    }
    pub fn versions_dir(&self) -> PathBuf {
        self.content_root.join("versions")
    }
    pub fn runtimes_dir(&self) -> PathBuf {
        self.content_root.join("runtimes")
    }
    pub fn authlib_dir(&self) -> PathBuf {
        self.content_root.join("authlib-injector")
    }

    pub fn version_dir(&self, version_id: &str) -> PathBuf {
        self.versions_dir().join(safe_segment(version_id))
    }
    pub fn version_json(&self, version_id: &str) -> PathBuf {
        self.version_dir(version_id)
            .join(format!("{}.json", safe_segment(version_id)))
    }
    pub fn client_jar(&self, version_id: &str) -> PathBuf {
        self.version_dir(version_id)
            .join(format!("{}.jar", safe_segment(version_id)))
    }
    pub fn natives_dir(&self, version_id: &str) -> PathBuf {
        self.version_dir(version_id).join("natives")
    }
    pub fn resolved_natives_dir(&self, version_id: &str) -> PathBuf {
        let canonical = self.natives_dir(version_id);
        if canonical.is_dir() {
            return canonical;
        }
        let version_segment = safe_segment(version_id);
        let legacy = self
            .versions_dir()
            .join(&version_segment)
            .join(format!("{version_segment}-natives"));
        if legacy.is_dir() { legacy } else { canonical }
    }
    pub fn logging_file(&self, version_id: &str) -> PathBuf {
        self.version_dir(version_id).join("logging.xml")
    }
    pub fn installation_marker(&self, version_id: &str) -> PathBuf {
        self.version_dir(version_id).join("void-installation.json")
    }
    pub fn asset_index_file(&self, asset_index_id: &str) -> PathBuf {
        self.assets_indexes_dir()
            .join(format!("{}.json", safe_segment(asset_index_id)))
    }
    pub fn asset_object_path(&self, hash: &str) -> PathBuf {
        let prefix = hash.get(..2).unwrap_or("__");
        self.assets_objects_dir().join(prefix).join(hash)
    }
    pub fn runtime_dir(&self, component: &str, version: &str) -> PathBuf {
        self.runtimes_dir()
            .join(safe_segment(component))
            .join(safe_segment(version))
    }
    pub fn authlib_injector_jar(&self) -> PathBuf {
        self.authlib_dir().join("authlib-injector.jar")
    }
}

fn safe_segment(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    for ch in value.chars() {
        let invalid = matches!(ch, '/' | '\\' | '\0')
            || ch.is_control()
            || (cfg!(windows) && matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*'));
        output.push(if invalid { '_' } else { ch });
    }
    if output.is_empty() || output == "." || output == ".." {
        return "_".into();
    }
    #[cfg(windows)]
    {
        while output.ends_with([' ', '.']) {
            output.pop();
        }
        if output.is_empty() {
            return "_".into();
        }
    }
    output
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstallRequest {
    pub version_id: String,
    pub layout: ContentLayout,
    pub cache_dir: PathBuf,
    pub force_metadata_refresh: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstalledVersion {
    pub version_id: String,
    pub layout: ContentLayout,
    pub client_jar: PathBuf,
    pub natives_dir: PathBuf,
    pub asset_index_id: Option<String>,
    pub logging_file: Option<PathBuf>,
    pub runtime_java: Option<PathBuf>,
    pub installed_at: DateTime<Utc>,
}

impl InstalledVersion {
    pub fn classpath_entry(&self, library_path: PathBuf) -> PathBuf {
        self.layout.libraries_dir().join(library_path)
    }
}

#[derive(Debug, Clone)]
pub struct Installer {
    network: NetworkService,
    download_options: DownloadOptions,
}

impl Installer {
    pub fn new(network: NetworkService, download_options: DownloadOptions) -> Self {
        Self {
            network,
            download_options,
        }
    }

    pub fn network(&self) -> &NetworkService {
        &self.network
    }

    pub async fn fetch_manifest(
        &self,
        cache_dir: &Path,
        force_refresh: bool,
    ) -> Result<VersionManifest> {
        let cache_path = cache_dir.join("mojang").join("version_manifest_v2.json");
        if !force_refresh && is_recent(&cache_path, MANIFEST_CACHE_TTL) {
            if let Ok(bytes) = std::fs::read(&cache_path) {
                if let Ok(manifest) = serde_json::from_slice(&bytes) {
                    return Ok(manifest);
                }
            }
        }

        let url = &self.network.endpoints().version_manifest_url;
        match self.network.fetch_bytes(url).await {
            Ok(bytes) => {
                let manifest: VersionManifest = serde_json::from_slice(&bytes)?;
                let _ = write_atomic(&cache_path, &bytes);
                Ok(manifest)
            }
            Err(network_error) => match std::fs::read(&cache_path) {
                Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
                Err(_) => Err(network_error),
            },
        }
    }

    pub async fn resolve_version(
        &self,
        version_id: &str,
        cache_dir: &Path,
        force_refresh: bool,
    ) -> Result<(VersionSummary, VersionMetadata)> {
        let manifest = self.fetch_manifest(cache_dir, force_refresh).await?;
        let summary = manifest
            .versions
            .into_iter()
            .find(|version| version.id == version_id)
            .ok_or_else(|| CoreError::VersionNotFound(version_id.to_owned()))?;
        let metadata = self
            .fetch_version_metadata(&summary, cache_dir, force_refresh)
            .await?;
        Ok((summary, metadata))
    }

    pub async fn fetch_version_metadata(
        &self,
        summary: &VersionSummary,
        cache_dir: &Path,
        force_refresh: bool,
    ) -> Result<VersionMetadata> {
        let cache_path = cache_dir
            .join("mojang")
            .join("versions")
            .join(format!("{}.json", safe_segment(&summary.id)));
        if !force_refresh {
            if let Ok(bytes) = std::fs::read(&cache_path) {
                let checksum = Checksum::Sha1(summary.sha1.clone());
                let actual = hex_digest(&bytes, &checksum);
                if actual.eq_ignore_ascii_case(&summary.sha1) {
                    if let Ok(metadata) = serde_json::from_slice(&bytes) {
                        return Ok(metadata);
                    }
                }
            }
        }

        let checksum = Checksum::Sha1(summary.sha1.clone());
        let bytes = self
            .network
            .fetch_verified(&summary.url, &checksum, None)
            .await?;
        let metadata: VersionMetadata = serde_json::from_slice(&bytes)?;
        let _ = write_atomic(&cache_path, &bytes);
        Ok(metadata)
    }

    pub fn filtered_versions<'a>(
        manifest: &'a VersionManifest,
        include_snapshots: bool,
    ) -> Vec<&'a VersionSummary> {
        manifest
            .versions
            .iter()
            .filter(|version| {
                version.version_type == "release"
                    || (include_snapshots && version.version_type == "snapshot")
            })
            .collect()
    }

    pub async fn install_version(
        &self,
        request: InstallRequest,
        control: DownloadControl,
        events: Option<tokio::sync::mpsc::UnboundedSender<DownloadEvent>>,
    ) -> Result<InstalledVersion> {
        request.layout_game_dirs()?;
        control.wait_active().await?;
        let (summary, metadata) = cancellable(
            &control,
            self.resolve_version(
                &request.version_id,
                &request.cache_dir,
                request.force_metadata_refresh,
            ),
        )
        .await?;
        control.wait_active().await?;
        if summary.id != metadata.id {
            return Err(CoreError::UnsupportedMetadata(format!(
                "manifest id {} does not match metadata id {}",
                summary.id, metadata.id
            )));
        }

        let platform = PlatformInfo::current();
        let version_json_path = request.layout.version_json(&metadata.id);
        write_atomic(&version_json_path, &serde_json::to_vec_pretty(&metadata)?)
            .map_err(launcher_platform::PlatformError::from)?;

        let features = default_features();
        let resolved_libraries = resolve_libraries(
            &metadata,
            &platform,
            &features,
            &self.network.endpoints().libraries_base_url,
        );
        let mut plan = DownloadPlan::default();
        let client_jar = request.layout.client_jar(&metadata.id);
        if let Some(client) = metadata.downloads.client.as_ref() {
            plan.push_artifact(
                &self.network,
                "client:".to_owned(),
                &client.url,
                &client.sha1,
                client.size,
                client_jar.clone(),
                DownloadCategory::ClientJar,
            )?;
        } else {
            return Err(CoreError::UnsupportedMetadata(
                "version metadata has no client download".into(),
            ));
        }

        for library in &resolved_libraries {
            if let Some(artifact) = &library.artifact {
                let destination = request.layout.libraries_dir().join(&artifact.path);
                plan.push_artifact(
                    &self.network,
                    format!("library:{}", library.name),
                    &artifact.url,
                    &artifact.sha1,
                    artifact.size,
                    destination,
                    DownloadCategory::Library,
                )?;
            }
            if let Some(native) = &library.native_jar {
                let destination = request.layout.libraries_dir().join(&native.path);
                plan.push_artifact(
                    &self.network,
                    format!("natives:{}", library.name),
                    &native.url,
                    &native.sha1,
                    native.size,
                    destination,
                    DownloadCategory::Natives,
                )?;
            }
        }

        let asset_index_path = if let Some(index) = &metadata.asset_index {
            let destination = request.layout.asset_index_file(&index.id);
            plan.push_artifact(
                &self.network,
                format!("asset-index:{}", index.id),
                &index.url,
                &Some(index.sha1.clone()),
                index.size,
                destination.clone(),
                DownloadCategory::AssetIndex,
            )?;
            Some(destination)
        } else {
            None
        };

        let logging_file =
            if let Some(client) = metadata.logging.as_ref().and_then(|l| l.client.as_ref()) {
                let destination = request.layout.logging_file(&metadata.id);
                plan.push_artifact(
                    &self.network,
                    format!("logging:{}", metadata.id),
                    &client.file.url,
                    &client.file.sha1,
                    client.file.size,
                    destination.clone(),
                    DownloadCategory::Logging,
                )?;
                Some(destination)
            } else {
                None
            };

        let runtime_plan = cancellable(
            &control,
            self.prepare_runtime(&metadata, &request.layout, &platform, &mut plan, &control),
        )
        .await?;

        let manager = DownloadManager::new(self.network.clone(), self.download_options.clone());
        if !plan.requests.is_empty() {
            manager
                .download_all(plan.requests, control.clone(), events.clone())
                .await?;
        }

        let mut asset_requests = Vec::new();
        let mut legacy_asset_index = None;
        if let (Some(asset_index_meta), Some(asset_index_path)) =
            (metadata.asset_index.as_ref(), asset_index_path.as_ref())
        {
            let bytes = tokio::fs::read(asset_index_path).await?;
            let index: AssetIndex = serde_json::from_slice(&bytes)?;
            let mut asset_plan = DownloadPlan::default();
            for object in index.objects.values() {
                if object.hash.len() != 40
                    || !object.hash.bytes().all(|byte| byte.is_ascii_hexdigit())
                {
                    return Err(CoreError::UnsupportedMetadata(format!(
                        "asset {} has an invalid SHA-1 object name",
                        object.hash
                    )));
                }
                let destination = request.layout.asset_object_path(&object.hash);
                let prefix = object.hash.get(..2).unwrap_or("__");
                let url = format!(
                    "{}/{}/{}",
                    self.network
                        .endpoints()
                        .resources_base_url
                        .trim_end_matches('/'),
                    prefix,
                    object.hash
                );
                asset_plan.push_artifact(
                    &self.network,
                    format!("asset:{}", object.hash),
                    &url,
                    &Some(object.hash.clone()),
                    Some(object.size),
                    destination,
                    DownloadCategory::Asset,
                )?;
            }
            if index.is_virtual || index.map_to_resources {
                legacy_asset_index = Some((index.clone(), asset_index_meta.id.clone()));
            }
            asset_requests = asset_plan.requests;
        }

        if !asset_requests.is_empty() {
            manager
                .download_all(asset_requests, control.clone(), events)
                .await?;
        }
        if let Some((index, asset_index_id)) = legacy_asset_index {
            materialize_legacy_assets(&index, &asset_index_id, &request.layout)?;
        }

        let natives_dir = request.layout.natives_dir(&metadata.id);
        extract_natives(&resolved_libraries, &natives_dir, &request.layout)?;
        apply_runtime_permissions(&runtime_plan)?;

        let installed = InstalledVersion {
            version_id: metadata.id.clone(),
            layout: request.layout.clone(),
            client_jar,
            natives_dir,
            asset_index_id: metadata.asset_index.as_ref().map(|index| index.id.clone()),
            logging_file,
            runtime_java: runtime_plan.java_executable(),
            installed_at: Utc::now(),
        };
        let marker_bytes = serde_json::to_vec_pretty(&installed)?;
        write_atomic(
            &request.layout.installation_marker(&metadata.id),
            &marker_bytes,
        )
        .map_err(launcher_platform::PlatformError::from)?;
        Ok(installed)
    }

    pub async fn ensure_authlib_injector(
        &self,
        layout: &ContentLayout,
        control: DownloadControl,
        events: Option<tokio::sync::mpsc::UnboundedSender<DownloadEvent>>,
    ) -> Result<PathBuf> {
        let destination = layout.authlib_injector_jar();
        let checksum = Checksum::Sha256(self.network.endpoints().authlib_injector_sha256.clone());
        let urls = self
            .network
            .artifact_urls(&self.network.endpoints().authlib_injector_url, true);
        let request = DownloadRequest {
            id: "authlib-injector".into(),
            urls,
            destination: destination.clone(),
            checksum,
            size: None,
            category: DownloadCategory::AuthlibInjector,
        };
        DownloadManager::new(self.network.clone(), self.download_options.clone())
            .download_all(vec![request], control, events)
            .await?;
        Ok(destination)
    }
}

impl InstallRequest {
    fn layout_game_dirs(&self) -> Result<()> {
        for path in [&self.layout.content_root, &self.layout.game_dir] {
            std::fs::create_dir_all(path)?;
        }
        Ok(())
    }
}

#[derive(Debug, Default)]
pub(crate) struct DownloadPlan {
    pub(crate) requests: Vec<DownloadRequest>,
    seen: HashMap<PathBuf, Checksum>,
}

impl DownloadPlan {
    pub(crate) fn push_artifact(
        &mut self,
        network: &NetworkService,
        id: String,
        official_url: &str,
        sha1: &Option<String>,
        size: Option<u64>,
        destination: PathBuf,
        category: DownloadCategory,
    ) -> Result<()> {
        let Some(sha1) = sha1.as_ref().filter(|value| !value.is_empty()) else {
            return Err(CoreError::UnsupportedMetadata(format!(
                "artifact {id} has no SHA-1 in trusted metadata"
            )));
        };
        let checksum = Checksum::Sha1(sha1.clone());
        if let Some(existing) = self.seen.get(&destination) {
            if existing == &checksum {
                return Ok(());
            }
            return Err(CoreError::UnsupportedMetadata(format!(
                "conflicting checksums planned for {}",
                destination.display()
            )));
        }
        self.seen.insert(destination.clone(), checksum.clone());
        let urls = network.artifact_urls(official_url, true);
        self.requests.push(DownloadRequest {
            id,
            urls,
            destination,
            checksum,
            size,
            category,
        });
        Ok(())
    }
}

async fn cancellable<T>(
    control: &DownloadControl,
    future: impl Future<Output = Result<T>>,
) -> Result<T> {
    let token = control.cancellation_token();
    tokio::select! {
        biased;
        _ = token.cancelled() => Err(CoreError::Cancelled),
        result = future => result,
    }
}
fn is_recent(path: &Path, ttl: Duration) -> bool {
    std::fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| SystemTime::now().duration_since(modified).ok())
        .is_some_and(|age| age < ttl)
}

#[derive(Debug, Default)]
struct RuntimeInstallPlan {
    root: Option<PathBuf>,
    component: Option<String>,
    version: Option<String>,
    executable_files: Vec<PathBuf>,
    directories: Vec<PathBuf>,
    symlinks: Vec<(PathBuf, String)>,
}

impl RuntimeInstallPlan {
    fn java_executable(&self) -> Option<PathBuf> {
        self.root
            .as_ref()
            .and_then(|root| locate_runtime_java(root))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RuntimeMarker {
    component: String,
    version: String,
    root: PathBuf,
    java_executable: PathBuf,
}

#[derive(Debug, Deserialize)]
struct RuntimeIndexEntry {
    manifest: RuntimeManifestRef,
    version: RuntimeVersionName,
}

#[derive(Debug, Deserialize)]
struct RuntimeManifestRef {
    sha1: String,
    size: Option<u64>,
    url: String,
}

#[derive(Debug, Deserialize)]
struct RuntimeVersionName {
    name: String,
}

#[derive(Debug, Deserialize)]
struct RuntimeManifest {
    #[serde(default)]
    files: HashMap<String, RuntimeFileEntry>,
}

#[derive(Debug, Deserialize)]
struct RuntimeFileEntry {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    executable: bool,
    #[serde(default)]
    target: Option<String>,
    #[serde(default)]
    downloads: Option<RuntimeFileDownloads>,
}

#[derive(Debug, Deserialize)]
struct RuntimeFileDownloads {
    #[serde(default)]
    raw: Option<RuntimeDownload>,
}

#[derive(Debug, Deserialize)]
struct RuntimeDownload {
    sha1: String,
    size: Option<u64>,
    url: String,
}

impl Installer {
    async fn prepare_runtime(
        &self,
        metadata: &VersionMetadata,
        layout: &ContentLayout,
        platform: &PlatformInfo,
        plan: &mut DownloadPlan,
        control: &DownloadControl,
    ) -> Result<RuntimeInstallPlan> {
        let Some(java) = metadata.java_version.as_ref() else {
            return Ok(RuntimeInstallPlan::default());
        };
        let Some(platform_key) = platform.java_runtime_platform() else {
            return Ok(RuntimeInstallPlan::default());
        };
        if java.component.trim().is_empty() {
            return Ok(RuntimeInstallPlan::default());
        }

        let current_marker = layout
            .runtimes_dir()
            .join(safe_segment(&java.component))
            .join(".current.json");
        if let Ok(bytes) = tokio::fs::read(&current_marker).await {
            if let Ok(marker) = serde_json::from_slice::<RuntimeMarker>(&bytes) {
                if marker.java_executable.is_file() {
                    return Ok(RuntimeInstallPlan {
                        root: Some(marker.root),
                        component: Some(marker.component),
                        version: Some(marker.version),
                        ..Default::default()
                    });
                }
            }
        }

        control.wait_active().await?;
        let all_url = &self.network.endpoints().java_runtime_all_url;
        let index: HashMap<String, HashMap<String, Vec<RuntimeIndexEntry>>> =
            cancellable(control, self.network.fetch_json(all_url)).await?;
        let Some(entry) = index
            .get(&platform_key)
            .and_then(|components| components.get(&java.component))
            .and_then(|entries| entries.first())
        else {
            tracing::warn!(
                component = %java.component,
                platform = %platform_key,
                "managed Java component is unavailable for this platform"
            );
            return Ok(RuntimeInstallPlan::default());
        };

        control.wait_active().await?;
        let manifest_checksum = Checksum::Sha1(entry.manifest.sha1.clone());
        let manifest_bytes = cancellable(
            control,
            self.network.fetch_verified(
                &entry.manifest.url,
                &manifest_checksum,
                entry.manifest.size,
            ),
        )
        .await?;
        let manifest: RuntimeManifest = serde_json::from_slice(&manifest_bytes)?;
        let runtime_root = layout.runtime_dir(&java.component, &entry.version.name);
        std::fs::create_dir_all(&runtime_root)?;

        let mut runtime_plan = RuntimeInstallPlan {
            root: Some(runtime_root.clone()),
            component: Some(java.component.clone()),
            version: Some(entry.version.name.clone()),
            ..Default::default()
        };

        for (relative, file) in &manifest.files {
            let relative = safe_relative_path(relative)?;
            let destination = runtime_root.join(&relative);
            if !destination.starts_with(&runtime_root) {
                return Err(CoreError::UnsafeArchiveEntry(
                    relative.display().to_string(),
                ));
            }
            match file.kind.as_str() {
                "directory" => runtime_plan.directories.push(destination),
                "file" => {
                    let Some(raw) = file
                        .downloads
                        .as_ref()
                        .and_then(|downloads| downloads.raw.as_ref())
                    else {
                        return Err(CoreError::UnsupportedMetadata(format!(
                            "runtime file {} has no raw download",
                            relative.display()
                        )));
                    };
                    plan.push_artifact(
                        &self.network,
                        format!("runtime:{}", relative.display()),
                        &raw.url,
                        &Some(raw.sha1.clone()),
                        raw.size,
                        destination.clone(),
                        DownloadCategory::Runtime,
                    )?;
                    if file.executable {
                        runtime_plan.executable_files.push(destination);
                    }
                }
                "link" => {
                    let Some(target) = &file.target else {
                        continue;
                    };
                    if symlink_target_is_safe(&relative, target) {
                        runtime_plan.symlinks.push((destination, target.clone()));
                    }
                }
                _ => {}
            }
        }

        Ok(runtime_plan)
    }
}

fn apply_runtime_permissions(plan: &RuntimeInstallPlan) -> Result<()> {
    for directory in &plan.directories {
        std::fs::create_dir_all(directory)?;
    }
    for path in &plan.executable_files {
        set_executable(path)?;
    }
    #[cfg(unix)]
    for (link, target) in &plan.symlinks {
        if let Some(parent) = link.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if std::fs::symlink_metadata(link).is_ok() {
            std::fs::remove_file(link)?;
        }
        std::os::unix::fs::symlink(target, link)?;
    }
    #[cfg(not(unix))]
    let _ = &plan.symlinks;

    if let (Some(component), Some(version), Some(root)) =
        (&plan.component, &plan.version, &plan.root)
    {
        let Some(java_executable) = locate_runtime_java(root) else {
            return Err(CoreError::UnsupportedMetadata(format!(
                "managed Java runtime {component} {version} did not produce a java executable"
            )));
        };
        let marker = RuntimeMarker {
            component: component.clone(),
            version: version.clone(),
            root: root.clone(),
            java_executable: java_executable.clone(),
        };
        let marker_path = root.parent().unwrap_or(root).join(".current.json");
        write_atomic(&marker_path, &serde_json::to_vec_pretty(&marker)?)
            .map_err(launcher_platform::PlatformError::from)?;
    }
    Ok(())
}

fn locate_runtime_java(root: &Path) -> Option<PathBuf> {
    let candidates = if cfg!(target_os = "windows") {
        vec![root.join("bin").join("java.exe")]
    } else if cfg!(target_os = "macos") {
        vec![
            root.join("jre.bundle/Contents/Home/bin/java"),
            root.join("Contents/Home/bin/java"),
            root.join("bin").join("java"),
        ]
    } else {
        vec![root.join("bin").join("java")]
    };
    candidates.into_iter().find(|path| path.is_file())
}

#[cfg(unix)]
fn set_executable(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let mut permissions = std::fs::metadata(path)?.permissions();
    permissions.set_mode(permissions.mode() | 0o111);
    std::fs::set_permissions(path, permissions)?;
    Ok(())
}

#[cfg(not(unix))]
fn set_executable(_path: &Path) -> Result<()> {
    Ok(())
}

fn safe_relative_path(value: &str) -> Result<PathBuf> {
    let path = PathBuf::from(value.replace('\\', "/"));
    if path.is_absolute() {
        return Err(CoreError::UnsafeArchiveEntry(value.to_owned()));
    }
    for component in path.components() {
        match component {
            Component::Normal(_) => {}
            Component::CurDir => {}
            _ => return Err(CoreError::UnsafeArchiveEntry(value.to_owned())),
        }
    }
    if path.as_os_str().is_empty() {
        return Err(CoreError::UnsafeArchiveEntry(value.to_owned()));
    }
    Ok(path)
}

fn symlink_target_is_safe(relative: &Path, target: &str) -> bool {
    let target = Path::new(target);
    if target.is_absolute() {
        return false;
    }
    let Some(parent) = relative.parent() else {
        return false;
    };
    let mut normalized = parent.to_path_buf();
    for component in target.components() {
        match component {
            Component::Normal(part) => normalized.push(part),
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    return false;
                }
            }
            _ => return false,
        }
    }
    !normalized.as_os_str().is_empty()
}

#[derive(Debug, Clone)]
pub(crate) struct ResolvedLibrary {
    pub(crate) name: String,
    pub(crate) artifact: Option<ResolvedArtifact>,
    pub(crate) native_jar: Option<ResolvedNative>,
}

#[derive(Debug, Clone)]
pub(crate) struct ResolvedArtifact {
    pub(crate) path: PathBuf,
    pub(crate) url: String,
    pub(crate) sha1: Option<String>,
    pub(crate) size: Option<u64>,
}

#[derive(Debug, Clone)]
pub(crate) struct ResolvedNative {
    pub(crate) path: PathBuf,
    pub(crate) url: String,
    pub(crate) sha1: Option<String>,
    pub(crate) size: Option<u64>,
    pub(crate) exclude: Vec<String>,
}

pub(crate) fn resolve_libraries(
    metadata: &VersionMetadata,
    platform: &PlatformInfo,
    features: &HashMap<String, bool>,
    libraries_base_url: &str,
) -> Vec<ResolvedLibrary> {
    let context = RuleContext::new(platform, features);
    let mut resolved = Vec::new();

    for library in &metadata.libraries {
        if !context.matches(&library.rules) {
            continue;
        }

        let artifact = resolve_regular_artifact(library, libraries_base_url);
        let native_jar = resolve_native_jar(library, platform, libraries_base_url);

        if artifact.is_some() || native_jar.is_some() {
            resolved.push(ResolvedLibrary {
                name: library.name.clone(),
                artifact,
                native_jar,
            });
        }
    }
    resolved
}

fn resolve_regular_artifact(
    library: &Library,
    libraries_base_url: &str,
) -> Option<ResolvedArtifact> {
    if let Some(artifact) = library
        .downloads
        .as_ref()
        .and_then(|downloads| downloads.artifact.as_ref())
    {
        let path = artifact
            .path
            .as_deref()
            .and_then(|path| safe_relative_path(path).ok())
            .unwrap_or_else(|| {
                derive_maven_path(&library.name, None)
                    .unwrap_or_else(|_| PathBuf::from(library.name.replace(':', "_")))
            });
        return Some(ResolvedArtifact {
            path,
            url: artifact.url.clone(),
            sha1: artifact.sha1.clone(),
            size: artifact.size,
        });
    }

    if library.downloads.is_none() || library.sha1.is_some() || library.url.is_some() {
        if library.natives.is_some() && library.url.is_none() && library.sha1.is_none() {
            return None;
        }
        let path = derive_maven_path(&library.name, None).ok()?;
        let base = library
            .url
            .as_deref()
            .unwrap_or(libraries_base_url)
            .trim_end_matches('/');
        let url_path = path.to_string_lossy().replace('\\', "/");
        return Some(ResolvedArtifact {
            path,
            url: format!("{base}/{url_path}"),
            sha1: library.sha1.clone(),
            size: library.size,
        });
    }

    None
}

fn resolve_native_jar(
    library: &Library,
    platform: &PlatformInfo,
    libraries_base_url: &str,
) -> Option<ResolvedNative> {
    let template = library
        .natives
        .as_ref()?
        .get(platform.os.minecraft_name())?;
    let classifier = template.replace("${arch}", native_arch(platform.arch));

    let classifier_artifact = library
        .downloads
        .as_ref()
        .and_then(|downloads| downloads.classifiers.as_ref())
        .and_then(|classifiers| classifiers.get(&classifier));

    let (path, url) = if let Some(artifact) = classifier_artifact {
        let path = artifact
            .path
            .as_deref()
            .and_then(|path| safe_relative_path(path).ok())
            .unwrap_or_else(|| {
                derive_maven_path(&library.name, Some(&classifier)).unwrap_or_else(|_| {
                    PathBuf::from(format!("{}.jar", library.name.replace(':', "_")))
                })
            });
        (path, artifact.url.clone())
    } else {
        let path = derive_maven_path(&library.name, Some(&classifier)).ok()?;
        let base = library
            .url
            .as_deref()
            .unwrap_or(libraries_base_url)
            .trim_end_matches('/');
        let url_path = path.to_string_lossy().replace('\\', "/");
        (path, format!("{base}/{url_path}"))
    };

    Some(ResolvedNative {
        path,
        url,
        sha1: classifier_artifact
            .and_then(|artifact| artifact.sha1.clone())
            .or_else(|| library.sha1.clone()),
        size: classifier_artifact
            .and_then(|artifact| artifact.size)
            .or(library.size),
        exclude: library
            .extract
            .as_ref()
            .map(|extract| extract.exclude.clone())
            .unwrap_or_default(),
    })
}

pub(crate) fn ensure_natives_from_libraries(
    metadata: &VersionMetadata,
    platform: &PlatformInfo,
    layout: &ContentLayout,
) -> Result<PathBuf> {
    let resolved = resolve_libraries(metadata, platform, &default_features(), "");
    let natives_dir = layout.natives_dir(&metadata.id);
    extract_natives(&resolved, &natives_dir, layout)?;
    Ok(natives_dir)
}

fn native_arch(arch: ArchKind) -> &'static str {
    match arch {
        ArchKind::X86 => "32",
        ArchKind::X86_64 => "64",
        ArchKind::Arm64 => "arm64",
        ArchKind::Other => "64",
    }
}

fn derive_maven_path(name: &str, classifier_override: Option<&str>) -> Result<PathBuf> {
    let (coordinates, extension) = name
        .split_once('@')
        .map(|(coord, ext)| (coord, ext))
        .unwrap_or((name, "jar"));
    let parts: Vec<&str> = coordinates.split(':').collect();
    if parts.len() < 3 || parts.len() > 4 {
        return Err(CoreError::UnsupportedMetadata(format!(
            "invalid Maven coordinate: {name}"
        )));
    }
    let group = parts[0].replace('.', "/");
    let artifact = parts[1];
    let version = parts[2];
    let classifier = classifier_override.or_else(|| parts.get(3).copied());
    let classifier_part = classifier
        .filter(|value| !value.is_empty())
        .map(|value| format!("-{value}"))
        .unwrap_or_default();
    Ok(PathBuf::from(format!(
        "{group}/{artifact}/{version}/{artifact}-{version}{classifier_part}.{extension}"
    )))
}

fn extract_natives(
    libraries: &[ResolvedLibrary],
    natives_dir: &Path,
    layout: &ContentLayout,
) -> Result<()> {
    reset_managed_directory(natives_dir, layout.content_root())?;

    for library in libraries {
        let Some(native) = &library.native_jar else {
            continue;
        };
        let archive_path = layout.libraries_dir().join(&native.path);
        let file = std::fs::File::open(&archive_path).map_err(|source| {
            CoreError::Other(format!(
                "failed to open native library {} at {}: {source}",
                library.name,
                archive_path.display()
            ))
        })?;
        let mut archive = zip::ZipArchive::new(file).map_err(|error| {
            CoreError::UnsupportedMetadata(format!(
                "invalid native archive {}: {error}",
                library.name
            ))
        })?;

        for index in 0..archive.len() {
            let mut entry = archive.by_index(index).map_err(|error| {
                CoreError::UnsupportedMetadata(format!(
                    "failed to read native archive {}: {error}",
                    library.name
                ))
            })?;
            if entry.is_dir() {
                continue;
            }
            if entry.unix_mode().is_some_and(is_symlink_mode) {
                return Err(CoreError::UnsafeArchiveEntry(entry.name().to_owned()));
            }
            let Some(enclosed) = entry.enclosed_name().map(PathBuf::from) else {
                return Err(CoreError::UnsafeArchiveEntry(entry.name().to_owned()));
            };
            let relative = safe_relative_path(&enclosed.to_string_lossy())?;
            let normalized = relative.to_string_lossy().replace('\\', "/");
            if native
                .exclude
                .iter()
                .any(|prefix| normalized.starts_with(prefix))
            {
                continue;
            }
            let destination = natives_dir.join(&relative);
            if !destination.starts_with(natives_dir) {
                return Err(CoreError::UnsafeArchiveEntry(entry.name().to_owned()));
            }
            if let Some(parent) = destination.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut output = std::fs::File::create(&destination)?;
            std::io::copy(&mut entry, &mut output)?;
            drop(output);
            if let Some(mode) = entry.unix_mode() {
                apply_zip_mode(&destination, mode)?;
            }
        }
    }
    Ok(())
}

fn reset_managed_directory(path: &Path, allowed_root: &Path) -> Result<()> {
    if !path.starts_with(allowed_root) {
        return Err(CoreError::UnsafeArchiveEntry(path.display().to_string()));
    }
    if path.exists() {
        std::fs::remove_dir_all(path)?;
    }
    std::fs::create_dir_all(path)?;
    Ok(())
}

fn is_symlink_mode(mode: u32) -> bool {
    mode & 0o170000 == 0o120000
}

#[cfg(unix)]
fn apply_zip_mode(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let permissions_bits = mode & 0o777;
    if permissions_bits != 0 {
        let permissions = std::fs::Permissions::from_mode(permissions_bits);
        std::fs::set_permissions(path, permissions)?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn apply_zip_mode(_path: &Path, _mode: u32) -> Result<()> {
    Ok(())
}

pub(crate) fn classpath_library_paths(
    metadata: &VersionMetadata,
    platform: &PlatformInfo,
    features: &HashMap<String, bool>,
    libraries_base_url: &str,
) -> Vec<PathBuf> {
    resolve_libraries(metadata, platform, features, libraries_base_url)
        .into_iter()
        .filter_map(|library| library.artifact.map(|artifact| artifact.path))
        .collect()
}

fn materialize_legacy_assets(
    index: &AssetIndex,
    asset_index_id: &str,
    layout: &ContentLayout,
) -> Result<()> {
    let virtual_root = layout.virtual_assets_dir(asset_index_id);
    let resources_root = layout.resources_dir();
    for (name, object) in &index.objects {
        let relative = safe_relative_path(name)?;
        let source = layout.asset_object_path(&object.hash);
        if !source.is_file() {
            return Err(CoreError::Other(format!(
                "asset object is missing after download: {}",
                source.display()
            )));
        }
        if index.is_virtual {
            copy_legacy_asset(&source, &virtual_root.join(&relative))?;
        }
        if index.map_to_resources {
            copy_legacy_asset(&source, &resources_root.join(&relative))?;
        }
    }
    Ok(())
}

fn copy_legacy_asset(source: &Path, destination: &Path) -> Result<()> {
    if destination.is_file()
        && std::fs::metadata(destination)?.len() == std::fs::metadata(source)?.len()
    {
        return Ok(());
    }
    if let Some(parent) = destination.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::copy(source, destination)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_segment_preserves_existing_local_version_names() {
        assert_eq!(
            safe_segment("[UO] Ultramodern optimization"),
            "[UO] Ultramodern optimization"
        );
        assert_eq!(safe_segment("我的世界 整合包"), "我的世界 整合包");
        assert_eq!(safe_segment("../escape"), ".._escape");
        assert_eq!(safe_segment(".."), "_");
    }

    #[test]
    fn resolved_natives_dir_accepts_hmcl_legacy_layout() {
        let temp = tempfile::tempdir().expect("tempdir");
        let layout = ContentLayout::shared(temp.path());
        let legacy = layout
            .versions_dir()
            .join("[UO] Pack")
            .join("[UO] Pack-natives");
        std::fs::create_dir_all(&legacy).expect("create legacy natives");
        assert_eq!(layout.resolved_natives_dir("[UO] Pack"), legacy);
    }

    #[test]
    fn extracts_natives_from_existing_library_archives() {
        use std::io::{Cursor, Write as _};

        let temp = tempfile::tempdir().expect("tempdir");
        let layout = ContentLayout::isolated(temp.path(), temp.path().join("game"));
        let native_path = "org/example/native/1.0/native-1.0-natives-windows.jar";
        let archive_path = layout.libraries_dir().join(native_path);
        std::fs::create_dir_all(archive_path.parent().expect("parent")).expect("libraries dir");

        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default().unix_permissions(0o644);
        zip.start_file("lwjgl.dll", options).expect("start file");
        zip.write_all(b"native").expect("write native");
        let bytes = zip.finish().expect("finish zip").into_inner();
        std::fs::write(&archive_path, bytes).expect("write native archive");

        let metadata: VersionMetadata = serde_json::from_value(serde_json::json!({
            "id": "local-pack",
            "type": "release",
            "mainClass": "net.minecraft.client.main.Main",
            "libraries": [{
                "name": "org.example:native:1.0",
                "natives": { "windows": "natives-windows" },
                "downloads": {
                    "classifiers": {
                        "natives-windows": {
                            "path": native_path,
                            "url": "https://example.invalid/unused.jar"
                        }
                    }
                }
            }]
        }))
        .expect("metadata");
        let platform = PlatformInfo {
            os: launcher_platform::OsKind::Windows,
            arch: ArchKind::X86_64,
            os_version: None,
            total_memory_bytes: 0,
        };

        let natives =
            ensure_natives_from_libraries(&metadata, &platform, &layout).expect("extract natives");
        assert!(natives.join("lwjgl.dll").is_file());
    }
}
