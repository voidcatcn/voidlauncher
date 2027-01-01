use std::fs::{self, File};
use std::io::Read as _;
use std::path::Path;

use serde_json::Value;
use zip::ZipArchive;

use crate::install::ContentLayout;

const MAX_METADATA_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShaderLoaderRequirement {
    SodiumIris,
    OptiFine,
}

impl ShaderLoaderRequirement {
    pub fn label(self) -> &'static str {
        match self {
            Self::SodiumIris => "Sodium + Iris",
            Self::OptiFine => "OptiFine",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetectedShaderLoader {
    SodiumIris,
    EmbeddiumOculus,
    RubidiumOculus,
    OptiFine,
    ShadersMod,
}

impl DetectedShaderLoader {
    pub fn label(self) -> &'static str {
        match self {
            Self::SodiumIris => "Sodium + Iris",
            Self::EmbeddiumOculus => "Embeddium + Oculus",
            Self::RubidiumOculus => "Rubidium + Oculus",
            Self::OptiFine => "OptiFine",
            Self::ShadersMod => "ShadersMod",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShaderLoaderInspection {
    pub requirement: ShaderLoaderRequirement,
    pub detected: Option<DetectedShaderLoader>,
}

impl ShaderLoaderInspection {
    pub fn has_loader(self) -> bool {
        self.detected.is_some()
    }
}

pub fn required_shader_loader(minecraft_version: &str) -> ShaderLoaderRequirement {
    if minecraft_version_is_1_14_or_newer(minecraft_version) {
        ShaderLoaderRequirement::SodiumIris
    } else {
        ShaderLoaderRequirement::OptiFine
    }
}

pub fn inspect_shader_loader(
    layout: &ContentLayout,
    minecraft_version: &str,
    version_id: &str,
) -> ShaderLoaderInspection {
    let requirement = required_shader_loader(minecraft_version);
    let installed = scan_installed_loaders(layout.game_dir());
    let detected = match requirement {
        ShaderLoaderRequirement::SodiumIris => {
            if installed.sodium && installed.iris {
                Some(DetectedShaderLoader::SodiumIris)
            } else if installed.embeddium && installed.oculus {
                Some(DetectedShaderLoader::EmbeddiumOculus)
            } else if installed.rubidium && installed.oculus {
                Some(DetectedShaderLoader::RubidiumOculus)
            } else {
                None
            }
        }
        ShaderLoaderRequirement::OptiFine => {
            if installed.optifine || version_metadata_mentions_optifine(layout, version_id) {
                Some(DetectedShaderLoader::OptiFine)
            } else if installed.shaders_mod {
                Some(DetectedShaderLoader::ShadersMod)
            } else {
                None
            }
        }
    };
    ShaderLoaderInspection {
        requirement,
        detected,
    }
}

#[derive(Debug, Default)]
struct InstalledShaderLoaders {
    sodium: bool,
    iris: bool,
    embeddium: bool,
    oculus: bool,
    rubidium: bool,
    optifine: bool,
    shaders_mod: bool,
}

impl InstalledShaderLoaders {
    fn record_id(&mut self, mod_id: &str) {
        match mod_id.trim().to_ascii_lowercase().as_str() {
            "sodium" => self.sodium = true,
            "iris" => self.iris = true,
            "embeddium" => self.embeddium = true,
            "oculus" => self.oculus = true,
            "rubidium" => self.rubidium = true,
            "optifine" => self.optifine = true,
            "shadersmod" | "shadersmodcore" => self.shaders_mod = true,
            _ => {}
        }
    }
}

fn scan_installed_loaders(game_dir: &Path) -> InstalledShaderLoaders {
    let mut installed = InstalledShaderLoaders::default();
    let Ok(entries) = fs::read_dir(game_dir.join("mods")) else {
        return installed;
    };
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        if !path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case("jar"))
        {
            continue;
        }
        inspect_mod_jar(&path, &mut installed);
    }
    installed
}

fn inspect_mod_jar(path: &Path, installed: &mut InstalledShaderLoaders) {
    let filename = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if filename.contains("optifine") {
        installed.optifine = true;
    }
    if filename.contains("shadersmod") {
        installed.shaders_mod = true;
    }

    let Ok(file) = File::open(path) else {
        return;
    };
    let Ok(mut archive) = ZipArchive::new(file) else {
        return;
    };
    let entry_names = archive
        .file_names()
        .map(|name| name.replace('\\', "/"))
        .collect::<Vec<_>>();
    if entry_names
        .iter()
        .any(|name| name.to_ascii_lowercase().starts_with("optifine/"))
    {
        installed.optifine = true;
    }

    for name in entry_names {
        let lower = name.to_ascii_lowercase();
        let Some(text) = read_entry_text(&mut archive, &name) else {
            continue;
        };
        match lower.as_str() {
            "fabric.mod.json" => {
                if let Ok(value) = serde_json::from_str::<Value>(&text)
                    && let Some(id) = value.get("id").and_then(Value::as_str)
                {
                    installed.record_id(id);
                }
            }
            "quilt.mod.json" => {
                if let Ok(value) = serde_json::from_str::<Value>(&text)
                    && let Some(id) = value.pointer("/quilt_loader/id").and_then(Value::as_str)
                {
                    installed.record_id(id);
                }
            }
            "meta-inf/mods.toml" | "meta-inf/neoforge.mods.toml" => {
                for id in toml_mod_ids(&text) {
                    installed.record_id(&id);
                }
            }
            _ => {}
        }
    }
}

fn read_entry_text(archive: &mut ZipArchive<File>, name: &str) -> Option<String> {
    let entry = archive.by_name(name).ok()?;
    let mut text = String::new();
    entry
        .take(MAX_METADATA_BYTES)
        .read_to_string(&mut text)
        .ok()?;
    Some(text)
}

fn toml_mod_ids(text: &str) -> Vec<String> {
    let mut ids = Vec::new();
    let mut in_mods_section = false;
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or_default().trim();
        if line.starts_with('[') && line.ends_with(']') {
            in_mods_section = line
                .trim_matches(|character| character == '[' || character == ']')
                .trim()
                == "mods";
            continue;
        }
        if !in_mods_section {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if !key.trim().eq_ignore_ascii_case("modId") {
            continue;
        }
        let id = value
            .trim()
            .trim_matches(|character| character == '"' || character == '\'')
            .trim();
        if !id.is_empty() {
            ids.push(id.to_owned());
        }
    }
    ids
}

fn version_metadata_mentions_optifine(layout: &ContentLayout, version_id: &str) -> bool {
    if version_id.to_ascii_lowercase().contains("optifine") {
        return true;
    }
    let path = layout
        .versions_dir()
        .join(version_id)
        .join(format!("{version_id}.json"));
    let Ok(bytes) = fs::read(path) else {
        return false;
    };
    String::from_utf8_lossy(&bytes)
        .to_ascii_lowercase()
        .contains("optifine")
}

fn minecraft_version_is_1_14_or_newer(version: &str) -> bool {
    let version = version.trim();
    let leading_digits = version
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>();
    if leading_digits.len() >= 2
        && version[leading_digits.len()..]
            .chars()
            .next()
            .is_some_and(|character| matches!(character, 'w' | 'W'))
    {
        return leading_digits.parse::<u32>().is_ok_and(|year| year >= 18);
    }

    let numeric = version.split(['-', '_', ' ']).next().unwrap_or(version);
    let mut parts = numeric.split('.');
    let major = parts.next().and_then(|value| value.parse::<u32>().ok());
    let minor = parts
        .next()
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(0);
    match major {
        Some(major) if major > 1 => true,
        Some(1) => minor >= 14,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;
    use zip::write::SimpleFileOptions;

    #[test]
    fn chooses_required_loader_by_minecraft_version() {
        assert_eq!(
            required_shader_loader("1.13.2"),
            ShaderLoaderRequirement::OptiFine
        );
        assert_eq!(
            required_shader_loader("1.14"),
            ShaderLoaderRequirement::SodiumIris
        );
        assert_eq!(
            required_shader_loader("1.20.1"),
            ShaderLoaderRequirement::SodiumIris
        );
        assert_eq!(
            required_shader_loader("26.4.1"),
            ShaderLoaderRequirement::SodiumIris
        );
        assert_eq!(
            required_shader_loader("18w43a"),
            ShaderLoaderRequirement::SodiumIris
        );
        assert_eq!(
            required_shader_loader("17w47a"),
            ShaderLoaderRequirement::OptiFine
        );
    }

    #[test]
    fn detects_sodium_iris_from_fabric_metadata() {
        let temp = tempfile::tempdir().expect("tempdir");
        let layout = ContentLayout::isolated(temp.path().join("content"), temp.path().join("game"));
        let mods = layout.game_dir().join("mods");
        fs::create_dir_all(&mods).expect("mods");
        assert!(!inspect_shader_loader(&layout, "1.20.1", "1.20.1").has_loader());
        write_jar(
            &mods.join("sodium.jar"),
            &[("fabric.mod.json", r#"{"id":"sodium"}"#)],
        );
        write_jar(
            &mods.join("iris.jar"),
            &[("fabric.mod.json", r#"{"id":"iris"}"#)],
        );

        let inspection = inspect_shader_loader(&layout, "1.20.1", "1.20.1");
        assert_eq!(inspection.detected, Some(DetectedShaderLoader::SodiumIris));
    }

    #[test]
    fn detects_alternative_forge_and_legacy_loaders() {
        let modern = tempfile::tempdir().expect("tempdir");
        let modern_layout =
            ContentLayout::isolated(modern.path().join("content"), modern.path().join("game"));
        let modern_mods = modern_layout.game_dir().join("mods");
        fs::create_dir_all(&modern_mods).expect("mods");
        write_jar(
            &modern_mods.join("oculus.jar"),
            &[(
                "META-INF/mods.toml",
                "[[mods]]\nmodId=\"oculus\"\n[[dependencies.oculus]]\nmodId=\"embeddium\"",
            )],
        );
        assert!(
            !inspect_shader_loader(&modern_layout, "1.20.1", "1.20.1").has_loader(),
            "dependency declarations must not count as installed renderer jars"
        );
        write_jar(
            &modern_mods.join("embeddium.jar"),
            &[(
                "META-INF/neoforge.mods.toml",
                "[[mods]]\nmodId=\"embeddium\"\n[[dependencies.embeddium]]\nmodId=\"neoforge\"",
            )],
        );
        assert_eq!(
            inspect_shader_loader(&modern_layout, "1.20.1", "1.20.1").detected,
            Some(DetectedShaderLoader::EmbeddiumOculus)
        );

        let rubidium = tempfile::tempdir().expect("tempdir");
        let rubidium_layout = ContentLayout::isolated(
            rubidium.path().join("content"),
            rubidium.path().join("game"),
        );
        let rubidium_mods = rubidium_layout.game_dir().join("mods");
        fs::create_dir_all(&rubidium_mods).expect("mods");
        write_jar(
            &rubidium_mods.join("rubidium.jar"),
            &[("META-INF/mods.toml", "[[mods]]\nmodId=\"rubidium\"")],
        );
        write_jar(
            &rubidium_mods.join("oculus.jar"),
            &[("META-INF/mods.toml", "[[mods]]\nmodId=\"oculus\"")],
        );
        assert_eq!(
            inspect_shader_loader(&rubidium_layout, "1.16.5", "1.16.5").detected,
            Some(DetectedShaderLoader::RubidiumOculus)
        );

        let legacy = tempfile::tempdir().expect("tempdir");
        let legacy_layout =
            ContentLayout::isolated(legacy.path().join("content"), legacy.path().join("game"));
        let legacy_mods = legacy_layout.game_dir().join("mods");
        fs::create_dir_all(&legacy_mods).expect("mods");
        write_jar(&legacy_mods.join("OptiFine_1.12.2_HD_U_G5.jar"), &[]);
        assert_eq!(
            inspect_shader_loader(&legacy_layout, "1.12.2", "1.12.2").detected,
            Some(DetectedShaderLoader::OptiFine)
        );

        let shaders_mod = tempfile::tempdir().expect("tempdir");
        let shaders_mod_layout = ContentLayout::isolated(
            shaders_mod.path().join("content"),
            shaders_mod.path().join("game"),
        );
        let shaders_mod_dir = shaders_mod_layout.game_dir().join("mods");
        fs::create_dir_all(&shaders_mod_dir).expect("mods");
        write_jar(
            &shaders_mod_dir.join("ShadersModCore-v2.3.1-mc1.7.10.jar"),
            &[],
        );
        assert_eq!(
            inspect_shader_loader(&shaders_mod_layout, "1.7.10", "1.7.10").detected,
            Some(DetectedShaderLoader::ShadersMod)
        );
    }

    #[test]
    fn detects_optifine_version_metadata_without_a_mod_jar() {
        let temp = tempfile::tempdir().expect("tempdir");
        let layout = ContentLayout::isolated(temp.path().join("content"), temp.path().join("game"));
        let version_dir = layout.versions_dir().join("custom-1.12.2");
        fs::create_dir_all(&version_dir).expect("version dir");
        fs::write(
            version_dir.join("custom-1.12.2.json"),
            r#"{"id":"custom-1.12.2","libraries":[{"name":"optifine:OptiFine:1.12.2"}]}"#,
        )
        .expect("version json");

        assert_eq!(
            inspect_shader_loader(&layout, "1.12.2", "custom-1.12.2").detected,
            Some(DetectedShaderLoader::OptiFine)
        );
    }

    fn write_jar(path: &Path, entries: &[(&str, &str)]) {
        let file = File::create(path).expect("jar file");
        let mut writer = zip::ZipWriter::new(file);
        let options = SimpleFileOptions::default();
        for (name, content) in entries {
            writer.start_file(name, options).expect("jar entry");
            writer.write_all(content.as_bytes()).expect("jar content");
        }
        writer.finish().expect("finish jar");
    }
}
