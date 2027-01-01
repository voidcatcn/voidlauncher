use std::collections::HashSet;
use std::fs;
use std::io::{Read, Write as _};
use std::path::{Component, Path, PathBuf};

use launcher_platform::{InstanceLock, write_atomic};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;
use url::Url;
use zip::ZipArchive;

use crate::download::DownloadControl;
use crate::error::{CoreError, Result};
use crate::install::ContentLayout;
use crate::model::Checksum;

pub const CURSEFORGE_API_KEY_ENTRY: &str = "content.curseforge.api-key";
const MODS_MARKER: &str = ".void-mods.json";
const MODPACK_MARKER: &str = ".void-modpack.json";
const CONTENT_ASSETS_MARKER: &str = ".void-content-assets.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ContentSource {
    #[default]
    Modrinth,
    CurseForge,
}

impl ContentSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Modrinth => "modrinth",
            Self::CurseForge => "curseforge",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Modrinth => "Modrinth",
            Self::CurseForge => "CurseForge",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ContentSearchMode {
    #[default]
    Merged,
    Modrinth,
    CurseForge,
}

impl ContentSearchMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Merged => "merged",
            Self::Modrinth => "modrinth",
            Self::CurseForge => "curseforge",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Merged => "自动合并",
            Self::Modrinth => "Modrinth",
            Self::CurseForge => "CurseForge",
        }
    }

    pub fn heading(self) -> &'static str {
        match self {
            Self::Merged => "自动合并内容",
            Self::Modrinth => "Modrinth 内容",
            Self::CurseForge => "CurseForge 内容",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContentKind {
    Mod,
    Modpack,
    ResourcePack,
    Shader,
}

impl ContentKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Mod => "mod",
            Self::Modpack => "modpack",
            Self::ResourcePack => "resourcepack",
            Self::Shader => "shader",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Mod => "模组",
            Self::Modpack => "整合包",
            Self::ResourcePack => "资源包",
            Self::Shader => "光影",
        }
    }

    pub fn requires_loader(self) -> bool {
        matches!(self, Self::Mod | Self::Modpack)
    }

    pub fn install_directory(self) -> Option<&'static str> {
        match self {
            Self::ResourcePack => Some("resourcepacks"),
            Self::Shader => Some("shaderpacks"),
            Self::Mod | Self::Modpack => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ContentProject {
    pub id: String,
    pub source: ContentSource,
    pub title: String,
    pub icon_url: Option<String>,
    pub description: String,
    pub author: String,
    pub authors: Vec<String>,
    pub source_url: Option<String>,
    pub discord_url: Option<String>,
    pub categories: Vec<String>,
    pub versions: Vec<String>,
    pub downloads: u64,
    pub downloadable: bool,
    pub alternate_sources: Vec<ContentSource>,
}

#[derive(Debug, Clone, Default)]
pub struct ContentSearchResult {
    pub hits: Vec<ContentProject>,
    pub total_hits: usize,
    pub warnings: Vec<String>,
}

pub fn merge_content_results(
    modrinth: ContentSearchResult,
    curseforge: Option<ContentSearchResult>,
    additional_warnings: Vec<String>,
) -> ContentSearchResult {
    let ContentSearchResult {
        mut hits,
        total_hits: modrinth_total,
        mut warnings,
    } = modrinth;
    warnings.extend(additional_warnings);
    let Some(curseforge) = curseforge else {
        return ContentSearchResult {
            hits,
            total_hits: modrinth_total,
            warnings,
        };
    };
    let ContentSearchResult {
        hits: curseforge_hits,
        total_hits: curseforge_total,
        warnings: curseforge_warnings,
    } = curseforge;
    warnings.extend(curseforge_warnings);
    let mut merged_count = 0usize;
    for candidate in curseforge_hits {
        if let Some(existing) = hits.iter_mut().find(|project| {
            project.source == ContentSource::Modrinth && projects_match(project, &candidate)
        }) {
            if !existing.alternate_sources.contains(&candidate.source) {
                existing.alternate_sources.push(candidate.source);
            }
            merged_count += 1;
        } else {
            hits.push(candidate);
        }
    }
    ContentSearchResult {
        hits,
        total_hits: modrinth_total
            .saturating_add(curseforge_total)
            .saturating_sub(merged_count),
        warnings,
    }
}

fn projects_match(modrinth: &ContentProject, curseforge: &ContentProject) -> bool {
    strict_text_key(&modrinth.title) == strict_text_key(&curseforge.title)
        && authors_strictly_match(modrinth, curseforge)
        && links_match(modrinth, curseforge)
}

fn strict_text_key(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn authors_strictly_match(left: &ContentProject, right: &ContentProject) -> bool {
    let left_keys = author_keys(left);
    let right_keys = author_keys(right);
    !left_keys.is_empty() && !left_keys.is_disjoint(&right_keys)
}

fn author_keys(project: &ContentProject) -> HashSet<String> {
    let mut keys = project
        .authors
        .iter()
        .map(|author| strict_text_key(author))
        .filter(|author| !author.is_empty())
        .collect::<HashSet<_>>();
    if keys.is_empty() {
        let author = strict_text_key(&project.author);
        if !author.is_empty() {
            keys.insert(author);
        }
    }
    keys
}

fn links_match(left: &ContentProject, right: &ContentProject) -> bool {
    let github_match = match (
        left.source_url.as_deref().and_then(normalize_github_repo),
        right.source_url.as_deref().and_then(normalize_github_repo),
    ) {
        (Some(left), Some(right)) => left == right,
        _ => false,
    };
    let discord_match = match (
        left.discord_url
            .as_deref()
            .and_then(normalize_discord_server),
        right
            .discord_url
            .as_deref()
            .and_then(normalize_discord_server),
    ) {
        (Some(left), Some(right)) => left == right,
        _ => false,
    };
    github_match || discord_match
}

pub(crate) fn normalize_github_repo(value: &str) -> Option<String> {
    let value = value.trim();
    if let Some(repository) = value.strip_prefix("git@github.com:") {
        let repository = repository.trim_end_matches('/').trim_end_matches(".git");
        let mut parts = repository.split('/');
        let owner = parts.next()?.trim();
        let name = parts.next()?.trim();
        if owner.is_empty() || name.is_empty() {
            return None;
        }
        return Some(format!("{}/{}", owner.to_lowercase(), name.to_lowercase()));
    }
    let url = Url::parse(value).ok()?;
    let host = url.host_str()?.to_ascii_lowercase();
    if !matches!(host.as_str(), "github.com" | "www.github.com") {
        return None;
    }
    let segments = url
        .path_segments()?
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>();
    let owner = segments.first()?.trim();
    let name = segments.get(1)?.trim_end_matches(".git").trim();
    if owner.is_empty() || name.is_empty() {
        return None;
    }
    Some(format!("{}/{}", owner.to_lowercase(), name.to_lowercase()))
}

pub(crate) fn normalize_discord_server(value: &str) -> Option<String> {
    let url = Url::parse(value.trim()).ok()?;
    let host = url.host_str()?.to_ascii_lowercase();
    let segments = url
        .path_segments()?
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>();
    match host.as_str() {
        "discord.gg" | "www.discord.gg" => {
            if segments.first().copied() == Some("invite") {
                segments.get(1).map(|code| format!("invite:{code}"))
            } else {
                segments.first().map(|code| format!("invite:{code}"))
            }
        }
        "discord.com" | "www.discord.com" | "discordapp.com" | "www.discordapp.com" => {
            match segments.first().copied() {
                Some("invite") => segments.get(1).map(|code| format!("invite:{code}")),
                Some("channels") => segments.get(1).map(|guild| format!("guild:{guild}")),
                _ => None,
            }
        }
        _ => None,
    }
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
    pub source: ContentSource,
    pub project_id: String,
    pub project_title: String,
    pub version_id: String,
    pub version_name: String,
    pub downloaded_files: usize,
    pub extracted_overrides: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstalledModRecord {
    #[serde(default)]
    pub source: ContentSource,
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
    #[serde(default)]
    pub source: ContentSource,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstalledContentAssetRecord {
    #[serde(default)]
    pub source: ContentSource,
    pub kind: ContentKind,
    pub project_id: String,
    pub project_title: String,
    pub version_id: String,
    pub version_name: String,
    pub version_number: String,
    pub filename: String,
    pub minecraft_version: String,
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

#[derive(Debug, Default, Serialize, Deserialize)]
struct ContentAssetsManifest {
    #[serde(default = "manifest_schema_version")]
    schema_version: u32,
    #[serde(default)]
    assets: Vec<InstalledContentAssetRecord>,
}

fn manifest_schema_version() -> u32 {
    1
}

pub(crate) fn fallback_title(title: &str, fallback: &str) -> String {
    let title = title.trim();
    if title.is_empty() {
        fallback.to_owned()
    } else {
        title.to_owned()
    }
}

pub(crate) fn lock_game_directory(layout: &ContentLayout) -> Result<InstanceLock> {
    fs::create_dir_all(layout.game_dir())?;
    let lock_path = layout.game_dir().join(".void-launcher.lock");
    InstanceLock::try_acquire(&lock_path).map_err(|error| match error {
        launcher_platform::InstanceLockError::AlreadyLocked { .. } => {
            CoreError::GameDirectoryLocked(layout.game_dir().to_path_buf())
        }
        launcher_platform::InstanceLockError::Io { source, .. } => CoreError::Io(source),
    })
}

pub(crate) fn replace_mod_record(
    layout: &ContentLayout,
    record: InstalledModRecord,
) -> Result<Option<String>> {
    let marker_path = layout.game_dir().join(MODS_MARKER);
    let mut manifest = load_manifest::<ModsManifest>(&marker_path).unwrap_or_default();
    manifest.schema_version = manifest_schema_version();
    let previous = manifest
        .mods
        .iter()
        .find(|item| item.source == record.source && item.project_id == record.project_id)
        .map(|item| item.filename.clone());
    manifest
        .mods
        .retain(|item| !(item.source == record.source && item.project_id == record.project_id));
    manifest.mods.push(record);
    manifest.mods.sort_by(|left, right| {
        left.source
            .as_str()
            .cmp(right.source.as_str())
            .then_with(|| left.project_id.cmp(&right.project_id))
    });
    write_atomic(&marker_path, &serde_json::to_vec_pretty(&manifest)?)
        .map_err(|error| CoreError::Other(format!("保存模组记录失败：{error}")))?;
    Ok(previous)
}

pub(crate) fn write_modpack_record(
    layout: &ContentLayout,
    record: InstalledModpackRecord,
) -> Result<()> {
    let manifest = ModpackManifest {
        schema_version: manifest_schema_version(),
        pack: record,
    };
    write_atomic(
        layout.game_dir().join(MODPACK_MARKER),
        &serde_json::to_vec_pretty(&manifest)?,
    )
    .map_err(|error| CoreError::Other(format!("保存整合包记录失败：{error}")))
}

pub(crate) fn replace_content_asset_record(
    layout: &ContentLayout,
    record: InstalledContentAssetRecord,
) -> Result<Option<String>> {
    let marker_path = layout.game_dir().join(CONTENT_ASSETS_MARKER);
    let mut manifest = load_manifest::<ContentAssetsManifest>(&marker_path).unwrap_or_default();
    manifest.schema_version = manifest_schema_version();
    let previous = manifest
        .assets
        .iter()
        .find(|item| {
            item.source == record.source
                && item.kind == record.kind
                && item.project_id == record.project_id
        })
        .map(|item| item.filename.clone());
    manifest.assets.retain(|item| {
        !(item.source == record.source
            && item.kind == record.kind
            && item.project_id == record.project_id)
    });
    manifest.assets.push(record);
    manifest.assets.sort_by(|left, right| {
        left.kind
            .as_str()
            .cmp(right.kind.as_str())
            .then_with(|| left.source.as_str().cmp(right.source.as_str()))
            .then_with(|| left.project_id.cmp(&right.project_id))
    });
    write_atomic(&marker_path, &serde_json::to_vec_pretty(&manifest)?)
        .map_err(|error| CoreError::Other(format!("保存内容资源记录失败：{error}")))?;
    Ok(previous)
}

pub(crate) fn validated_checksum(algorithm: &str, value: &str) -> Result<Checksum> {
    let value = value.trim();
    let checksum = match algorithm.to_ascii_lowercase().as_str() {
        "sha1" => Checksum::Sha1(value.to_owned()),
        "sha256" => Checksum::Sha256(value.to_owned()),
        "sha512" => Checksum::Sha512(value.to_owned()),
        "md5" => Checksum::Md5(value.to_owned()),
        other => {
            return Err(CoreError::UnsupportedMetadata(format!(
                "不支持的校验算法：{other}"
            )));
        }
    };
    if value.len() != checksum.hex_length() {
        return Err(CoreError::UnsupportedMetadata(format!(
            "{algorithm} 校验值长度错误"
        )));
    }
    Ok(checksum)
}

pub(crate) fn safe_relative_path(value: &str) -> Result<PathBuf> {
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

pub(crate) fn safe_filename(value: &str) -> Result<String> {
    let value = value.trim();
    if value.is_empty() || value == "." || value == ".." || !safe_segment(value) {
        return Err(CoreError::UnsafeArchiveEntry(value.to_owned()));
    }
    Ok(value.to_owned())
}

pub(crate) fn safe_cache_segment(value: &str) -> String {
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

pub(crate) fn is_protected_content_path(path: &Path) -> bool {
    path == Path::new(MODS_MARKER)
        || path == Path::new(MODPACK_MARKER)
        || path == Path::new(CONTENT_ASSETS_MARKER)
        || path == Path::new(".void-launcher.lock")
}

pub(crate) fn extract_archive_overrides(
    archive_path: &Path,
    game_dir: &Path,
    prefixes: &[String],
    control: &DownloadControl,
) -> Result<usize> {
    let file = fs::File::open(archive_path)?;
    let mut archive = ZipArchive::new(file).map_err(|error| {
        CoreError::UnsupportedMetadata(format!("无法读取整合包覆盖文件：{error}"))
    })?;
    let mut extracted = 0usize;
    for prefix in prefixes {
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
            let Some(relative_name) = name.strip_prefix(prefix.as_str()) else {
                continue;
            };
            if entry.unix_mode().is_some_and(is_symlink_mode) {
                return Err(CoreError::UnsafeArchiveEntry(entry.name().to_owned()));
            }
            let relative = safe_relative_path(relative_name)?;
            if is_protected_content_path(&relative) {
                return Err(CoreError::UnsafeArchiveEntry(entry.name().to_owned()));
            }
            write_archive_entry(&game_dir.join(&relative), &mut entry)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_duplicate_projects_and_prefers_modrinth() {
        let modrinth = test_project(
            ContentSource::Modrinth,
            "Sodium",
            &["jellysquid3"],
            Some("https://github.com/CaffeineMC/sodium"),
            None,
        );
        let curseforge = test_project(
            ContentSource::CurseForge,
            " sodium ",
            &["CaffeineMC", "jellysquid3"],
            Some("https://www.github.com/CaffeineMC/sodium.git/"),
            None,
        );
        let merged = merge_content_results(
            ContentSearchResult {
                hits: vec![modrinth],
                total_hits: 1,
                warnings: Vec::new(),
            },
            Some(ContentSearchResult {
                hits: vec![curseforge],
                total_hits: 1,
                warnings: Vec::new(),
            }),
            Vec::new(),
        );
        assert_eq!(merged.hits.len(), 1);
        assert_eq!(merged.hits[0].source, ContentSource::Modrinth);
        assert_eq!(
            merged.hits[0].alternate_sources,
            vec![ContentSource::CurseForge]
        );
        assert_eq!(merged.total_hits, 1);
    }

    #[test]
    fn does_not_merge_without_strict_identity_and_matching_link() {
        let modrinth = test_project(
            ContentSource::Modrinth,
            "Sodium",
            &["jellysquid3"],
            Some("https://github.com/CaffeineMC/sodium"),
            None,
        );
        let no_link = test_project(
            ContentSource::CurseForge,
            "Sodium",
            &["jellysquid3"],
            None,
            None,
        );
        let wrong_author = test_project(
            ContentSource::CurseForge,
            "Sodium",
            &["someone-else"],
            Some("https://github.com/CaffeineMC/sodium"),
            None,
        );
        let wrong_title = test_project(
            ContentSource::CurseForge,
            "Sodium Extra",
            &["jellysquid3"],
            Some("https://github.com/CaffeineMC/sodium"),
            None,
        );
        let merged = merge_content_results(
            ContentSearchResult {
                hits: vec![modrinth],
                total_hits: 1,
                warnings: Vec::new(),
            },
            Some(ContentSearchResult {
                hits: vec![no_link, wrong_author, wrong_title],
                total_hits: 3,
                warnings: Vec::new(),
            }),
            Vec::new(),
        );
        assert_eq!(merged.hits.len(), 4);
        assert!(merged.hits[0].alternate_sources.is_empty());
        assert_eq!(merged.total_hits, 4);
    }

    #[test]
    fn merges_by_matching_discord_server_when_github_is_absent() {
        let modrinth = test_project(
            ContentSource::Modrinth,
            "Example Mod",
            &["Author"],
            None,
            Some("https://discord.gg/AbC123"),
        );
        let curseforge = test_project(
            ContentSource::CurseForge,
            "example mod",
            &["Author"],
            None,
            Some("https://discord.com/invite/AbC123"),
        );
        let merged = merge_content_results(
            ContentSearchResult {
                hits: vec![modrinth],
                total_hits: 1,
                warnings: Vec::new(),
            },
            Some(ContentSearchResult {
                hits: vec![curseforge],
                total_hits: 1,
                warnings: Vec::new(),
            }),
            Vec::new(),
        );
        assert_eq!(merged.hits.len(), 1);
        assert_eq!(merged.hits[0].source, ContentSource::Modrinth);
        assert_eq!(
            merged.hits[0].alternate_sources,
            vec![ContentSource::CurseForge]
        );
    }

    #[test]
    fn normalizes_github_repositories_and_discord_servers() {
        assert_eq!(
            normalize_github_repo("https://github.com/Owner/Repo.git/"),
            Some("owner/repo".into())
        );
        assert_eq!(
            normalize_github_repo("git@github.com:Owner/Repo.git"),
            Some("owner/repo".into())
        );
        assert_eq!(
            normalize_discord_server("https://discord.gg/AbC123"),
            Some("invite:AbC123".into())
        );
        assert_eq!(
            normalize_discord_server("https://discord.com/invite/AbC123"),
            Some("invite:AbC123".into())
        );
        assert_eq!(
            normalize_discord_server("https://discord.com/channels/123/456"),
            Some("guild:123".into())
        );
    }

    #[test]
    fn replaces_asset_records_per_kind_and_project() {
        let temp = tempfile::tempdir().expect("tempdir");
        let layout =
            ContentLayout::isolated(temp.path().join("content"), temp.path().join("instance"));
        let record =
            |kind: ContentKind, project_id: &str, filename: &str| InstalledContentAssetRecord {
                source: ContentSource::Modrinth,
                kind,
                project_id: project_id.into(),
                project_title: project_id.into(),
                version_id: "version".into(),
                version_name: "Version".into(),
                version_number: "1.0".into(),
                filename: filename.into(),
                minecraft_version: "1.20.1".into(),
                installed_at: "2026-01-01T00:00:00Z".into(),
            };

        replace_content_asset_record(
            &layout,
            record(ContentKind::ResourcePack, "pack", "old.zip"),
        )
        .expect("insert resource pack");
        replace_content_asset_record(&layout, record(ContentKind::Shader, "shader", "shader.zip"))
            .expect("insert shader");
        let previous = replace_content_asset_record(
            &layout,
            record(ContentKind::ResourcePack, "pack", "new.zip"),
        )
        .expect("replace resource pack");
        assert_eq!(previous.as_deref(), Some("old.zip"));

        let manifest =
            load_manifest::<ContentAssetsManifest>(&layout.game_dir().join(CONTENT_ASSETS_MARKER))
                .expect("asset manifest");
        assert_eq!(manifest.assets.len(), 2);
        assert!(manifest.assets.iter().any(|asset| {
            asset.kind == ContentKind::ResourcePack && asset.filename == "new.zip"
        }));
        assert!(
            manifest.assets.iter().any(|asset| {
                asset.kind == ContentKind::Shader && asset.filename == "shader.zip"
            })
        );
    }

    fn test_project(
        source: ContentSource,
        title: &str,
        authors: &[&str],
        source_url: Option<&str>,
        discord_url: Option<&str>,
    ) -> ContentProject {
        ContentProject {
            id: format!("{}-{title}", source.as_str()),
            source,
            title: title.into(),
            icon_url: None,
            description: String::new(),
            author: authors.first().copied().unwrap_or_default().into(),
            authors: authors.iter().map(|author| (*author).into()).collect(),
            source_url: source_url.map(ToOwned::to_owned),
            discord_url: discord_url.map(ToOwned::to_owned),
            categories: Vec::new(),
            versions: Vec::new(),
            downloads: 0,
            downloadable: true,
            alternate_sources: Vec::new(),
        }
    }

    #[test]
    fn legacy_markers_without_source_default_to_modrinth() {
        let module: InstalledModRecord = serde_json::from_value(serde_json::json!({
            "project_id": "mod",
            "project_title": "Mod",
            "version_id": "version",
            "version_name": "Version",
            "version_number": "1.0",
            "filename": "mod.jar",
            "minecraft_version": "1.20.1",
            "loader": "Fabric",
            "installed_at": "2026-01-01T00:00:00Z"
        }))
        .expect("legacy mod marker");
        assert_eq!(module.source, ContentSource::Modrinth);

        let pack: InstalledModpackRecord = serde_json::from_value(serde_json::json!({
            "project_id": "pack",
            "project_title": "Pack",
            "version_id": "version",
            "version_name": "Version",
            "version_number": "1.0",
            "pack_name": "Pack",
            "minecraft_version": "1.20.1",
            "loader": "Fabric",
            "files": ["mods/mod.jar"],
            "installed_at": "2026-01-01T00:00:00Z"
        }))
        .expect("legacy modpack marker");
        assert_eq!(pack.source, ContentSource::Modrinth);
    }
}
