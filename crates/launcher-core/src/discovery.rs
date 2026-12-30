use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;
use sha1::{Digest, Sha1};

use crate::model::VersionMetadata;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalLoader {
    Vanilla,
    Fabric,
    Forge,
    NeoForge,
    Quilt,
    Unknown,
}

impl LocalLoader {
    pub fn label(self) -> &'static str {
        match self {
            Self::Vanilla => "原版",
            Self::Fabric => "Fabric",
            Self::Forge => "Forge",
            Self::NeoForge => "NeoForge",
            Self::Quilt => "Quilt",
            Self::Unknown => "未知加载器",
        }
    }
}

#[derive(Debug, Clone)]
pub struct LocalVersion {
    pub record_id: String,
    pub version_id: String,
    pub minecraft_version: Option<String>,
    pub directory: PathBuf,
    pub metadata_path: PathBuf,
    pub loader: LocalLoader,
    pub isolated: bool,
    pub has_client_jar: bool,
    pub metadata_valid: bool,
    pub inherits_from: Option<String>,
}

/// Discover existing Minecraft versions under `<root>/versions`.
///
/// A version directory is recognized when it contains a JSON file named after
/// the directory. Invalid or incomplete directories are skipped rather than
/// producing broken instance records.
pub fn discover_local_versions(root: &Path) -> Vec<LocalVersion> {
    let versions_dir = root.join("versions");
    let Ok(entries) = fs::read_dir(&versions_dir) else {
        return Vec::new();
    };

    let mut versions = Vec::new();
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let directory = entry.path();
        let version_id = entry.file_name().to_string_lossy().into_owned();
        if version_id.is_empty() {
            continue;
        }
        let metadata_path = directory.join(format!("{version_id}.json"));
        if !metadata_path.is_file() {
            continue;
        }
        let Ok(bytes) = fs::read(&metadata_path) else {
            continue;
        };
        let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        if !value.is_object() {
            continue;
        }

        let metadata_valid = serde_json::from_value::<VersionMetadata>(value.clone()).is_ok();
        let loader = detect_loader(&value);
        let minecraft_version =
            resolve_minecraft_version_from_value(&versions_dir, &version_id, &value, 0);
        let isolated = has_isolated_game_data(&directory);
        let has_client_jar = directory.join(format!("{version_id}.jar")).is_file();
        let inherits_from = value
            .get("inheritsFrom")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned);

        versions.push(LocalVersion {
            record_id: stable_record_id(&directory),
            version_id,
            minecraft_version,
            directory,
            metadata_path,
            loader,
            isolated,
            has_client_jar,
            metadata_valid,
            inherits_from,
        });
    }

    versions.sort_by(|left, right| {
        left.version_id
            .to_lowercase()
            .cmp(&right.version_id.to_lowercase())
            .then_with(|| left.version_id.cmp(&right.version_id))
    });
    versions
}

pub fn resolve_minecraft_version(versions_dir: &Path, version_id: &str) -> Option<String> {
    let path = versions_dir
        .join(version_id)
        .join(format!("{version_id}.json"));
    let bytes = fs::read(path).ok()?;
    let value = serde_json::from_slice::<Value>(&bytes).ok()?;
    resolve_minecraft_version_from_value(versions_dir, version_id, &value, 0)
}

fn resolve_minecraft_version_from_value(
    versions_dir: &Path,
    version_id: &str,
    value: &Value,
    depth: u8,
) -> Option<String> {
    if depth >= 8 {
        return None;
    }
    if let Some(parent) = value
        .get("inheritsFrom")
        .and_then(Value::as_str)
        .filter(|parent| !parent.is_empty() && *parent != version_id)
    {
        let parent_path = versions_dir.join(parent).join(format!("{parent}.json"));
        if let Ok(bytes) = fs::read(parent_path)
            && let Ok(parent_value) = serde_json::from_slice::<Value>(&bytes)
        {
            return resolve_minecraft_version_from_value(
                versions_dir,
                parent,
                &parent_value,
                depth + 1,
            )
            .or_else(|| Some(parent.to_owned()));
        }
        return Some(parent.to_owned());
    }
    let id = value
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or(version_id);
    looks_like_minecraft_version(id).then(|| id.to_owned())
}

fn looks_like_minecraft_version(value: &str) -> bool {
    let mut saw_digit = false;
    for ch in value.chars() {
        if ch.is_ascii_digit() {
            saw_digit = true;
            continue;
        }
        if matches!(
            ch,
            '.' | '-'
                | 'w'
                | 'W'
                | 'a'
                | 'A'
                | 'b'
                | 'B'
                | 'c'
                | 'C'
                | 'r'
                | 'R'
                | 'p'
                | 'P'
                | 'e'
                | 'E'
        ) {
            continue;
        }
        return false;
    }
    saw_digit && (value.contains('.') || value.contains('w') || value.contains('W'))
}

fn stable_record_id(version_directory: &Path) -> String {
    let key =
        fs::canonicalize(version_directory).unwrap_or_else(|_| version_directory.to_path_buf());
    let mut hasher = Sha1::new();
    hasher.update(key.to_string_lossy().as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(20);
    for byte in &digest[..10] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    format!("local-{hex}")
}

fn detect_loader(value: &Value) -> LocalLoader {
    let main_class = value
        .get("mainClass")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let libraries = value
        .get("libraries")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|library| library.get("name").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    let haystack = format!("{main_class} {libraries}");

    if haystack.contains("quiltmc") {
        LocalLoader::Quilt
    } else if haystack.contains("fabricmc") || haystack.contains("fabric-loader") {
        LocalLoader::Fabric
    } else if haystack.contains("neoforge") || haystack.contains("neoforged") {
        LocalLoader::NeoForge
    } else if haystack.contains("minecraftforge")
        || haystack.contains("cpw.mods.modlauncher")
        || haystack.contains("bootstraplauncher")
        || haystack.contains("forge")
    {
        LocalLoader::Forge
    } else if main_class == "net.minecraft.client.main.main" {
        LocalLoader::Vanilla
    } else {
        LocalLoader::Unknown
    }
}

fn has_isolated_game_data(version_directory: &Path) -> bool {
    const MARKERS: [&str; 6] = [
        "saves",
        "mods",
        "config",
        "resourcepacks",
        "shaderpacks",
        "options.txt",
    ];
    MARKERS
        .iter()
        .any(|marker| version_directory.join(marker).exists())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_version(root: &Path, id: &str, metadata: &str) {
        let directory = root.join("versions").join(id);
        fs::create_dir_all(&directory).expect("create version dir");
        fs::write(directory.join(format!("{id}.json")), metadata).expect("write metadata");
    }

    #[test]
    fn discovers_vanilla_and_loader_versions_with_stable_ids() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        write_version(
            root,
            "1.20.1",
            r#"{
                "id": "1.20.1",
                "type": "release",
                "mainClass": "net.minecraft.client.main.Main"
            }"#,
        );
        fs::write(root.join("versions/1.20.1/options.txt"), "lang:zh_cn").expect("write marker");
        write_version(
            root,
            "Fabric Pack",
            r#"{
                "id": "Fabric Pack",
                "type": "release",
                "mainClass": "net.fabricmc.loader.impl.launch.knot.KnotClient",
                "libraries": [{"name": "net.fabricmc:fabric-loader:0.16.0"}]
            }"#,
        );
        write_version(
            root,
            "Forge Pack",
            r#"{
                "id": "Forge Pack",
                "type": "release",
                "mainClass": "cpw.mods.bootstraplauncher.BootstrapLauncher",
                "libraries": [{"name": "net.neoforged:neoforge:21.1.0"}]
            }"#,
        );
        fs::create_dir_all(root.join("versions/Incomplete")).expect("create incomplete dir");

        let versions = discover_local_versions(root);
        assert_eq!(versions.len(), 3);
        assert!(
            versions
                .iter()
                .all(|version| version.record_id.starts_with("local-"))
        );

        let vanilla = versions
            .iter()
            .find(|version| version.version_id == "1.20.1")
            .expect("vanilla");
        assert_eq!(vanilla.loader, LocalLoader::Vanilla);
        assert!(vanilla.isolated);
        assert!(vanilla.metadata_valid);

        let fabric = versions
            .iter()
            .find(|version| version.version_id == "Fabric Pack")
            .expect("fabric");
        assert_eq!(fabric.loader, LocalLoader::Fabric);
        assert!(!fabric.isolated);

        let forge = versions
            .iter()
            .find(|version| version.version_id == "Forge Pack")
            .expect("forge");
        assert_eq!(forge.loader, LocalLoader::NeoForge);

        let again = discover_local_versions(root);
        assert_eq!(
            versions
                .iter()
                .map(|version| version.record_id.clone())
                .collect::<Vec<_>>(),
            again
                .iter()
                .map(|version| version.record_id.clone())
                .collect::<Vec<_>>()
        );
    }
}
