use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read as _;
use std::path::Path;

use chrono::Utc;
use serde::Deserialize;
use tokio::sync::mpsc;
use url::Url;
use zip::ZipArchive;

use crate::content::{
    ContentInstallOutcome, ContentInstallRequest, ContentKind, ContentProject, ContentSearchResult,
    ContentSource, InstalledModRecord, InstalledModpackRecord, extract_archive_overrides,
    fallback_title, lock_game_directory, normalize_discord_server, normalize_github_repo,
    replace_mod_record, safe_cache_segment, safe_filename, safe_relative_path, validated_checksum,
    write_modpack_record,
};
use crate::download::{
    DownloadControl, DownloadEvent, DownloadManager, DownloadOptions, DownloadRequest,
};
use crate::error::{CoreError, Result};
use crate::model::{Checksum, DownloadCategory};
use crate::modrinth::normalize_modrinth_loader;
use crate::network::NetworkService;

const MINECRAFT_GAME_ID: &str = "432";
const MOD_CLASS_ID: &str = "6";
const RESOURCE_PACK_CLASS_ID: &str = "12";
const MODPACK_CLASS_ID: &str = "4471";
const SHADER_CLASS_ID: &str = "6552";
const MOD_MANIFEST_FILE: &str = "manifest.json";
const MAX_MANIFEST_BYTES: u64 = 8 * 1024 * 1024;
const BATCH_FILE_LIMIT: usize = 50;

#[derive(Clone)]
pub struct CurseForgeService {
    network: NetworkService,
    downloader: DownloadManager,
    api_key: Option<String>,
}

fn curseforge_loader_type(loader: &str) -> Option<u32> {
    match normalize_modrinth_loader(loader)? {
        "forge" => Some(1),
        "fabric" => Some(4),
        "quilt" => Some(5),
        "neoforge" => Some(6),
        _ => None,
    }
}

fn curseforge_loader_label(loader: &str) -> Option<&'static str> {
    match normalize_modrinth_loader(loader)? {
        "forge" => Some("Forge"),
        "fabric" => Some("Fabric"),
        "quilt" => Some("Quilt"),
        "neoforge" => Some("NeoForge"),
        _ => None,
    }
}

fn curseforge_loader_family(value: &str) -> Option<&'static str> {
    let value = value.trim().to_ascii_lowercase();
    if value == "fabric" || value.starts_with("fabric-") {
        Some("fabric")
    } else if value == "quilt" || value.starts_with("quilt-") {
        Some("quilt")
    } else if value == "neoforge" || value.starts_with("neoforge-") {
        Some("neoforge")
    } else if value == "forge" || value.starts_with("forge-") {
        Some("forge")
    } else {
        None
    }
}

fn best_github_url(links: &CfModLinks) -> Option<String> {
    [
        links.source_url.as_deref(),
        links.website_url.as_deref(),
        links.issues_url.as_deref(),
    ]
    .into_iter()
    .flatten()
    .find(|url| normalize_github_repo(url).is_some())
    .map(ToOwned::to_owned)
}

fn best_discord_url(links: &CfModLinks) -> Option<String> {
    [
        links.discord_url.as_deref(),
        links.website_url.as_deref(),
        links.source_url.as_deref(),
    ]
    .into_iter()
    .flatten()
    .find(|url| normalize_discord_server(url).is_some())
    .map(ToOwned::to_owned)
}

fn unique_versions(values: impl Iterator<Item = String>) -> Vec<String> {
    let mut seen = HashSet::new();
    values
        .filter(|value| !value.trim().is_empty() && seen.insert(value.clone()))
        .collect()
}

fn select_mod_file<'a>(
    files: &'a [CfFile],
    prefer_pack: bool,
    minecraft_version: &str,
    loader: &str,
) -> Option<&'a CfFile> {
    let matches = |file: &&CfFile| {
        file.is_available
            && !file.is_server_pack
            && file_supports_environment(file, minecraft_version, loader)
            && file_matches_extension(file, prefer_pack)
    };
    files
        .iter()
        .filter(matches)
        .find(|file| file.release_type == 1)
        .or_else(|| {
            files
                .iter()
                .filter(matches)
                .find(|file| file.release_type == 2)
        })
        .or_else(|| {
            files
                .iter()
                .filter(matches)
                .find(|file| file.release_type == 3)
        })
        .or_else(|| files.iter().find(matches))
}

fn file_matches_extension(file: &CfFile, prefer_pack: bool) -> bool {
    let name = file.file_name.to_ascii_lowercase();
    let is_pack = name.ends_with(".zip") || name.ends_with(".mrpack");
    if prefer_pack { is_pack } else { !is_pack }
}

fn file_supports_environment(file: &CfFile, minecraft_version: &str, loader: &str) -> bool {
    if !file.game_versions.is_empty()
        && !file
            .game_versions
            .iter()
            .any(|version| version.eq_ignore_ascii_case(minecraft_version))
    {
        return false;
    }
    let Some(expected_loader) = normalize_modrinth_loader(loader) else {
        return false;
    };
    let declared_loaders = file
        .game_versions
        .iter()
        .filter_map(|value| normalize_modrinth_loader(value))
        .collect::<Vec<_>>();
    declared_loaders.is_empty() || declared_loaders.contains(&expected_loader)
}

fn checksum_from_file(file: &CfFile) -> Result<Checksum> {
    for (algo, algorithm) in [(1u32, "sha1"), (2u32, "md5")] {
        if let Some(hash) = file.hashes.iter().find(|hash| hash.algo == algo) {
            return validated_checksum(algorithm, &hash.value);
        }
    }
    Err(CoreError::UnsupportedMetadata(format!(
        "CurseForge 文件 {} 缺少可用校验值",
        file.file_name
    )))
}

fn read_curseforge_manifest(path: &Path) -> Result<CurseForgePackManifest> {
    let file = fs::File::open(path)?;
    let mut archive = ZipArchive::new(file).map_err(|error| {
        CoreError::UnsupportedMetadata(format!("无法读取 CurseForge 整合包：{error}"))
    })?;
    let entry = archive.by_name(MOD_MANIFEST_FILE).map_err(|error| {
        CoreError::UnsupportedMetadata(format!(
            "CurseForge 整合包缺少 {MOD_MANIFEST_FILE}：{error}"
        ))
    })?;
    if entry.size() > MAX_MANIFEST_BYTES {
        return Err(CoreError::UnsupportedMetadata(format!(
            "{MOD_MANIFEST_FILE} 超过大小限制"
        )));
    }
    let mut bytes = Vec::with_capacity(entry.size() as usize);
    entry.take(MAX_MANIFEST_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(CoreError::UnsupportedMetadata(format!(
            "{MOD_MANIFEST_FILE} 超过大小限制"
        )));
    }
    Ok(serde_json::from_slice(&bytes)?)
}

fn validate_curseforge_pack_dependencies(
    manifest: &CurseForgePackManifest,
    minecraft_version: &str,
    loader: &str,
) -> Result<()> {
    if manifest.minecraft.version != minecraft_version {
        return Err(CoreError::Other(format!(
            "整合包需要 Minecraft {}，当前实例是 {minecraft_version}",
            manifest.minecraft.version
        )));
    }
    let declared_loader = manifest
        .minecraft
        .mod_loaders
        .iter()
        .find(|loader| loader.primary)
        .or_else(|| manifest.minecraft.mod_loaders.first())
        .ok_or_else(|| CoreError::UnsupportedMetadata("整合包未声明加载器".into()))?;
    let pack_loader = curseforge_loader_family(&declared_loader.id).ok_or_else(|| {
        CoreError::UnsupportedMetadata(format!(
            "不支持的 CurseForge 加载器：{}",
            declared_loader.id
        ))
    })?;
    let actual_loader = normalize_modrinth_loader(loader)
        .ok_or_else(|| CoreError::Other(format!("当前实例加载器不受支持：{loader}")))?;
    if pack_loader != actual_loader {
        return Err(CoreError::Other(format!(
            "整合包需要 {} 加载器（{}），当前实例为 {}",
            curseforge_loader_label(pack_loader).unwrap_or(pack_loader),
            declared_loader.id,
            loader
        )));
    }
    Ok(())
}

fn map_curseforge_error(error: CoreError) -> CoreError {
    match error {
        CoreError::HttpStatus { status, .. } if matches!(status, 401 | 403) => CoreError::Other(
            format!("CurseForge 拒绝了 API Key（HTTP {status}），请在设置页检查密钥是否有效"),
        ),
        other => other,
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize)]
struct CfEnvelope<T> {
    data: T,
    #[serde(default)]
    pagination: Option<CfPagination>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CfPagination {
    #[serde(default)]
    total_count: u64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CfMod {
    id: u64,
    name: String,
    #[serde(default)]
    logo: Option<CfModLogo>,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    download_count: u64,
    #[serde(default)]
    allow_mod_distribution: Option<bool>,
    #[serde(default)]
    authors: Vec<CfAuthor>,
    #[serde(default)]
    categories: Vec<CfCategory>,
    #[serde(default)]
    latest_files_indexes: Vec<CfFileIndex>,
    #[serde(default)]
    links: CfModLinks,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CfModLogo {
    #[serde(default)]
    thumbnail_url: Option<String>,
    #[serde(default)]
    url: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CfModLinks {
    #[serde(default)]
    website_url: Option<String>,
    #[serde(default)]
    source_url: Option<String>,
    #[serde(default)]
    issues_url: Option<String>,
    #[serde(default)]
    discord_url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CfAuthor {
    #[serde(default)]
    name: String,
}

#[derive(Debug, Deserialize)]
struct CfCategory {
    #[serde(default)]
    name: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CfFileIndex {
    #[serde(default)]
    game_version: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CfFile {
    id: u64,
    mod_id: u64,
    #[serde(default)]
    display_name: String,
    #[serde(default)]
    file_name: String,
    #[serde(default)]
    release_type: u32,
    #[serde(default = "default_true")]
    is_available: bool,
    #[serde(default)]
    is_server_pack: bool,
    #[serde(default)]
    hashes: Vec<CfHash>,
    #[serde(default)]
    file_length: u64,
    #[serde(default)]
    download_url: Option<String>,
    #[serde(default)]
    game_versions: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct CfHash {
    value: String,
    algo: u32,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CurseForgePackManifest {
    minecraft: CfPackMinecraft,
    manifest_type: String,
    manifest_version: u32,
    #[serde(default)]
    name: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    files: Vec<CfManifestFile>,
    #[serde(default)]
    overrides: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CfPackMinecraft {
    version: String,
    #[serde(default)]
    mod_loaders: Vec<CfPackLoader>,
}

#[derive(Debug, Deserialize)]
struct CfPackLoader {
    id: String,
    #[serde(default)]
    primary: bool,
}

#[derive(Debug, Deserialize)]
struct CfManifestFile {
    #[serde(rename = "projectID")]
    project_id: u64,
    #[serde(rename = "fileID")]
    file_id: u64,
    #[serde(default = "default_true")]
    required: bool,
}

impl CurseForgeService {
    pub fn new(network: NetworkService, options: DownloadOptions, api_key: Option<String>) -> Self {
        let api_key = api_key
            .map(|key| key.trim().to_owned())
            .filter(|key| !key.is_empty());
        let downloader = DownloadManager::new(network.clone(), options);
        Self {
            network,
            downloader,
            api_key,
        }
    }

    pub fn has_api_key(&self) -> bool {
        self.api_key.is_some()
    }

    pub async fn search(
        &self,
        query: &str,
        kind: ContentKind,
        minecraft_version: Option<&str>,
        loader: Option<&str>,
    ) -> Result<ContentSearchResult> {
        let mut url = self.api_url(&["v1", "mods", "search"])?;
        let class_id = match kind {
            ContentKind::Mod => MOD_CLASS_ID,
            ContentKind::Modpack => MODPACK_CLASS_ID,
            ContentKind::ResourcePack => RESOURCE_PACK_CLASS_ID,
            ContentKind::Shader => SHADER_CLASS_ID,
        };
        {
            let mut pairs = url.query_pairs_mut();
            pairs
                .append_pair("gameId", MINECRAFT_GAME_ID)
                .append_pair("classId", class_id)
                .append_pair("index", "0")
                .append_pair("pageSize", "20")
                .append_pair("sortField", "2")
                .append_pair("sortOrder", "desc");
            if !query.trim().is_empty() {
                pairs.append_pair("searchFilter", query.trim());
            }
            if let Some(version) = minecraft_version.filter(|value| !value.trim().is_empty()) {
                pairs.append_pair("gameVersion", version.trim());
                if kind.requires_loader()
                    && let Some(loader_type) = loader.and_then(curseforge_loader_type)
                {
                    pairs.append_pair("modLoaderType", &loader_type.to_string());
                }
            }
        }
        let response: CfEnvelope<Vec<CfMod>> = self.fetch_api(&url).await?;
        let total_hits = response
            .pagination
            .map(|pagination| pagination.total_count as usize)
            .unwrap_or(response.data.len());
        let hits = response
            .data
            .into_iter()
            .map(|project| {
                let versions = unique_versions(
                    project
                        .latest_files_indexes
                        .iter()
                        .map(|index| index.game_version.clone()),
                );
                let author_names = project
                    .authors
                    .iter()
                    .map(|author| author.name.trim().to_owned())
                    .filter(|name| !name.trim().is_empty())
                    .collect::<Vec<_>>();
                let author = author_names
                    .iter()
                    .take(2)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ");
                let categories = project
                    .categories
                    .iter()
                    .map(|category| category.name.clone())
                    .collect();
                ContentProject {
                    id: project.id.to_string(),
                    source: ContentSource::CurseForge,
                    title: project.name,
                    icon_url: project
                        .logo
                        .and_then(|logo| logo.thumbnail_url.or(logo.url))
                        .filter(|value| !value.trim().is_empty()),
                    description: project.summary.unwrap_or_default(),
                    author,
                    authors: author_names,
                    source_url: best_github_url(&project.links),
                    discord_url: best_discord_url(&project.links),
                    categories,
                    versions,
                    downloads: project.download_count,
                    downloadable: project.allow_mod_distribution != Some(false),
                    alternate_sources: Vec::new(),
                }
            })
            .collect();
        Ok(ContentSearchResult {
            hits,
            total_hits,
            warnings: Vec::new(),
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
        let files = self
            .fetch_mod_files(
                &request.project_id,
                &request.minecraft_version,
                &request.loader,
            )
            .await?;
        control.wait_active().await?;
        let file = select_mod_file(&files, false, &request.minecraft_version, &request.loader)
            .ok_or_else(|| {
                CoreError::Other(format!(
                    "CurseForge 没有找到适配 Minecraft {} / {} 的文件",
                    request.minecraft_version, request.loader
                ))
            })?;
        let download_url = file.download_url.as_deref().ok_or_else(|| {
            CoreError::Other(format!(
                "CurseForge 文件“{}”（项目 {}，文件 {}）未开放第三方分发；请在 CurseForge 页面手动下载或联系作者",
                file.display_name, file.mod_id, file.id
            ))
        })?;
        let fallback = format!("curseforge-{}-{}.jar", file.mod_id, file.id);
        let filename = safe_filename(&file.file_name).unwrap_or(fallback);
        let mods_dir = request.layout.game_dir().join("mods");
        let destination = mods_dir.join(&filename);
        let download = DownloadRequest {
            id: format!("curseforge:mod:{}:{}", file.mod_id, file.id),
            urls: vec![download_url.to_owned()],
            destination,
            checksum: checksum_from_file(file)?,
            size: (file.file_length > 0).then_some(file.file_length),
            category: DownloadCategory::Mod,
        };
        let version_id = file.id.to_string();
        let version_name = if file.display_name.trim().is_empty() {
            file.file_name.clone()
        } else {
            file.display_name.clone()
        };
        let version_number = version_name.clone();

        self.downloader
            .download_all(vec![download], control.clone(), events)
            .await?;
        control.wait_active().await?;
        let previous = replace_mod_record(
            &request.layout,
            InstalledModRecord {
                source: ContentSource::CurseForge,
                project_id: request.project_id.clone(),
                project_title: fallback_title(&request.project_title, &request.project_id),
                version_id: version_id.clone(),
                version_name: version_name.clone(),
                version_number,
                filename: filename.clone(),
                minecraft_version: request.minecraft_version,
                loader: request.loader,
                installed_at: Utc::now().to_rfc3339(),
            },
        )?;
        if let Some(previous) = previous
            && previous != filename
            && let Ok(previous_name) = safe_filename(&previous)
        {
            let old_path = mods_dir.join(previous_name);
            if old_path.is_file() {
                let _ = fs::remove_file(old_path);
            }
        }

        Ok(ContentInstallOutcome {
            source: ContentSource::CurseForge,
            project_id: request.project_id,
            project_title: fallback_title(&request.project_title, "CurseForge 模组"),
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
        let files = self
            .fetch_mod_files(
                &request.project_id,
                &request.minecraft_version,
                &request.loader,
            )
            .await?;
        control.wait_active().await?;
        let pack_file = select_mod_file(&files, true, &request.minecraft_version, &request.loader)
            .ok_or_else(|| {
                CoreError::Other(format!(
                    "CurseForge 没有找到适配 Minecraft {} / {} 的整合包文件",
                    request.minecraft_version, request.loader
                ))
            })?;
        let download_url = pack_file.download_url.as_deref().ok_or_else(|| {
            CoreError::Other(format!(
                "CurseForge 整合包“{}”（项目 {}，文件 {}）未开放第三方分发；请使用 CurseForge 客户端安装或选择其他版本",
                pack_file.display_name, pack_file.mod_id, pack_file.id
            ))
        })?;
        let cache_dir = request.layout.content_root().join("cache").join("modpacks");
        let pack_path = cache_dir.join(format!(
            "curseforge-{}-{}.zip",
            safe_cache_segment(&request.project_id),
            pack_file.id
        ));
        let pack_request = DownloadRequest {
            id: format!("curseforge:modpack:{}:{}", pack_file.mod_id, pack_file.id),
            urls: vec![download_url.to_owned()],
            destination: pack_path.clone(),
            checksum: checksum_from_file(pack_file)?,
            size: (pack_file.file_length > 0).then_some(pack_file.file_length),
            category: DownloadCategory::Modpack,
        };
        self.downloader
            .download_all(vec![pack_request], control.clone(), events.clone())
            .await?;
        control.wait_active().await?;

        let manifest = read_curseforge_manifest(&pack_path)?;
        if manifest.manifest_type != "minecraftModpack" {
            return Err(CoreError::UnsupportedMetadata(format!(
                "不支持的 CurseForge 整合包类型：{}",
                manifest.manifest_type
            )));
        }
        if manifest.manifest_version != 1 {
            return Err(CoreError::UnsupportedMetadata(format!(
                "不支持的 CurseForge 整合包清单版本：{}",
                manifest.manifest_version
            )));
        }
        validate_curseforge_pack_dependencies(
            &manifest,
            &request.minecraft_version,
            &request.loader,
        )?;
        control.wait_active().await?;

        let required_file_ids = manifest
            .files
            .iter()
            .filter(|file| file.required)
            .map(|file| file.file_id)
            .collect::<Vec<_>>();
        let resolved = self.fetch_files_by_ids(&required_file_ids).await?;
        control.wait_active().await?;
        let mut downloads = Vec::new();
        let mut planned_files = Vec::new();
        let mut destinations = HashSet::new();
        for entry in manifest.files.iter().filter(|file| file.required) {
            let file = resolved.get(&entry.file_id).ok_or_else(|| {
                CoreError::Other(format!(
                    "CurseForge 没有返回整合包文件 {}（项目 {}）的元数据",
                    entry.file_id, entry.project_id
                ))
            })?;
            if file.mod_id != entry.project_id {
                return Err(CoreError::UnsupportedMetadata(format!(
                    "整合包清单中的项目 {} 与文件 {} 不匹配",
                    entry.project_id, entry.file_id
                )));
            }
            let download_url = file.download_url.as_deref().ok_or_else(|| {
                CoreError::Other(format!(
                    "CurseForge 整合包文件“{}”（项目 {}，文件 {}）未开放第三方分发；请使用 CurseForge 客户端安装该整合包",
                    file.display_name, entry.project_id, entry.file_id
                ))
            })?;
            let fallback = format!("curseforge-{}-{}.jar", entry.project_id, entry.file_id);
            let filename = safe_filename(&file.file_name).unwrap_or(fallback);
            let normalized = filename.to_ascii_lowercase();
            if !destinations.insert(normalized) {
                return Err(CoreError::UnsupportedMetadata(format!(
                    "CurseForge 整合包含有重复的模组文件名：{filename}"
                )));
            }
            let destination = request.layout.game_dir().join("mods").join(&filename);
            let file_size = (file.file_length > 0).then_some(file.file_length);
            downloads.push(DownloadRequest {
                id: format!("curseforge:modpack:{}:{}", entry.project_id, entry.file_id),
                urls: vec![download_url.to_owned()],
                destination,
                checksum: checksum_from_file(file)?,
                size: file_size,
                category: DownloadCategory::Mod,
            });
            planned_files.push(format!("mods/{filename}"));
        }

        if !downloads.is_empty() {
            self.downloader
                .download_all(downloads, control.clone(), events)
                .await?;
        }
        control.wait_active().await?;
        let prefixes = manifest
            .overrides
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|value| {
                safe_relative_path(value).map(|path| {
                    format!(
                        "{}/",
                        path.to_string_lossy()
                            .replace('\\', "/")
                            .trim_end_matches('/')
                    )
                })
            })
            .transpose()?
            .into_iter()
            .collect::<Vec<_>>();
        let extracted_overrides = if prefixes.is_empty() {
            0
        } else {
            extract_archive_overrides(&pack_path, request.layout.game_dir(), &prefixes, &control)?
        };
        control.wait_active().await?;

        let downloaded_files = planned_files.len();
        let pack_name = if manifest.name.trim().is_empty() {
            request.project_title.clone()
        } else {
            manifest.name.clone()
        };
        let version_name = pack_name.clone();
        let version_number = manifest.version.clone();
        write_modpack_record(
            &request.layout,
            InstalledModpackRecord {
                source: ContentSource::CurseForge,
                project_id: request.project_id.clone(),
                project_title: fallback_title(&request.project_title, &request.project_id),
                version_id: pack_file.id.to_string(),
                version_name: version_name.clone(),
                version_number,
                pack_name,
                minecraft_version: request.minecraft_version,
                loader: request.loader,
                files: planned_files,
                installed_at: Utc::now().to_rfc3339(),
            },
        )?;

        Ok(ContentInstallOutcome {
            source: ContentSource::CurseForge,
            project_id: request.project_id,
            project_title: fallback_title(&request.project_title, "CurseForge 整合包"),
            version_id: pack_file.id.to_string(),
            version_name,
            downloaded_files,
            extracted_overrides,
        })
    }

    async fn fetch_mod_files(
        &self,
        project_id: &str,
        minecraft_version: &str,
        loader: &str,
    ) -> Result<Vec<CfFile>> {
        let mut url = self.api_url(&["v1", "mods", project_id, "files"])?;
        {
            let mut pairs = url.query_pairs_mut();
            pairs
                .append_pair("index", "0")
                .append_pair("pageSize", "50")
                .append_pair("gameVersion", minecraft_version);
            if let Some(loader_type) = curseforge_loader_type(loader) {
                pairs.append_pair("modLoaderType", &loader_type.to_string());
            }
        }
        let response: CfEnvelope<Vec<CfFile>> = self.fetch_api(&url).await?;
        Ok(response.data)
    }

    async fn fetch_files_by_ids(&self, file_ids: &[u64]) -> Result<HashMap<u64, CfFile>> {
        let mut resolved = HashMap::new();
        for chunk in file_ids.chunks(BATCH_FILE_LIMIT) {
            let url = self.api_url(&["v1", "mods", "files"])?;
            let body = serde_json::json!({ "fileIds": chunk });
            let response: CfEnvelope<Vec<CfFile>> = self.post_api(&url, &body).await?;
            resolved.extend(response.data.into_iter().map(|file| (file.id, file)));
        }
        Ok(resolved)
    }

    async fn fetch_api<T: for<'de> Deserialize<'de>>(&self, url: &Url) -> Result<T> {
        let api_key = self.api_key()?;
        self.network
            .fetch_json_with_headers(url.as_str(), &[("x-api-key", api_key)])
            .await
            .map_err(map_curseforge_error)
    }

    async fn post_api<B: serde::Serialize, T: for<'de> Deserialize<'de>>(
        &self,
        url: &Url,
        body: &B,
    ) -> Result<T> {
        let api_key = self.api_key()?;
        self.network
            .post_json_with_headers(url.as_str(), body, &[("x-api-key", api_key)])
            .await
            .map_err(map_curseforge_error)
    }

    fn api_key(&self) -> Result<&str> {
        self.api_key
            .as_deref()
            .ok_or(CoreError::MissingCurseForgeApiKey)
    }

    fn api_url(&self, segments: &[&str]) -> Result<Url> {
        let base = format!(
            "{}/",
            self.network
                .endpoints()
                .curseforge_api_base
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_curseforge_loaders_and_pack_dependencies() {
        assert_eq!(curseforge_loader_type("Fabric"), Some(4));
        assert_eq!(curseforge_loader_type("Forge"), Some(1));
        assert_eq!(curseforge_loader_type("NeoForge"), Some(6));
        assert_eq!(curseforge_loader_type("Quilt"), Some(5));
        assert_eq!(curseforge_loader_family("fabric-0.15.11"), Some("fabric"));
        assert_eq!(
            curseforge_loader_family("neoforge-21.1.0"),
            Some("neoforge")
        );
    }

    #[test]
    fn prefers_release_and_falls_back_to_md5_when_needed() {
        let files = vec![test_file(1, 2, "beta.jar"), test_file(2, 1, "release.jar")];
        let selected = select_mod_file(&files, false, "1.20.1", "Fabric").expect("file");
        assert_eq!(selected.id, 2);
        let checksum = checksum_from_file(&CfFile {
            hashes: vec![CfHash {
                value: "a".repeat(32),
                algo: 2,
            }],
            ..selected.clone()
        })
        .expect("md5");
        assert!(matches!(checksum, Checksum::Md5(_)));
    }

    fn test_file(id: u64, release_type: u32, name: &str) -> CfFile {
        CfFile {
            id,
            mod_id: 42,
            display_name: name.into(),
            file_name: name.into(),
            release_type,
            is_available: true,
            is_server_pack: false,
            hashes: vec![CfHash {
                value: "a".repeat(40),
                algo: 1,
            }],
            file_length: 1,
            download_url: Some("https://example.invalid/file".into()),
            game_versions: vec!["1.20.1".into(), "Fabric".into()],
        }
    }
}
