use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};

use image::imageops::{self, FilterType};
use image::{DynamicImage, GenericImageView, ImageFormat, RgbaImage};

use crate::error::{CoreError, Result};

pub const SKIN_PACK_FILE_NAME: &str = "void-launcher-skin.zip";
pub const SKIN_PACK_ID: &str = "file/void-launcher-skin.zip";

const MODERN_SKIN_NAMES: [&str; 9] = [
    "steve", "alex", "ari", "efe", "kai", "makena", "noor", "sunny", "zuri",
];
const LEGACY_SKIN_NAMES: [&str; 2] = ["steve", "alex"];

/// Returns the generated square face preview associated with a normalized skin.
pub fn avatar_preview_path(skin_path: &Path) -> PathBuf {
    let stem = skin_path
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("skin");
    let parent = skin_path.parent().unwrap_or_else(|| Path::new("."));
    parent.join(format!("{stem}.avatar.png"))
}

/// Validates a Minecraft skin, stores a normalized 64x64 PNG, and writes a face preview.
pub fn prepare_offline_skin(source: &Path, normalized_destination: &Path) -> Result<PathBuf> {
    let skin = load_normalized_skin(source)?;
    let avatar = crop_avatar(&skin);

    if let Some(parent) = normalized_destination.parent() {
        std::fs::create_dir_all(parent)?;
    }

    write_png_atomic(normalized_destination, &DynamicImage::ImageRgba8(skin))?;
    let avatar_path = avatar_preview_path(normalized_destination);
    write_png_atomic(&avatar_path, &DynamicImage::ImageRgba8(avatar))?;
    Ok(avatar_path)
}

/// Synchronizes the launcher-owned player skin resource pack for one game directory.
///
/// When `skin_path` is present, the pack is rebuilt and enabled. When it is absent,
/// the launcher-owned pack and its entries are removed without disturbing other packs.
pub fn sync_skin_resource_pack(
    game_dir: &Path,
    version_id: &str,
    skin_path: Option<&Path>,
) -> Result<()> {
    let pack_path = game_dir.join("resourcepacks").join(SKIN_PACK_FILE_NAME);

    if let Some(skin_path) = skin_path {
        let skin = load_normalized_skin(skin_path)?;
        let pack = build_resource_pack(&skin, version_id)?;
        if let Some(parent) = pack_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        launcher_platform::write_atomic(&pack_path, &pack)
            .map_err(launcher_platform::PlatformError::from)?;
        update_resource_pack_options(game_dir, true)?;
    } else {
        if pack_path.is_file() {
            std::fs::remove_file(&pack_path)?;
        }
        update_resource_pack_options(game_dir, false)?;
    }
    Ok(())
}

fn load_normalized_skin(source: &Path) -> Result<RgbaImage> {
    let reader = image::ImageReader::open(source)
        .map_err(|error| CoreError::Other(format!("无法读取皮肤文件：{error}")))?;
    let image = reader
        .with_guessed_format()
        .map_err(|error| CoreError::Other(format!("无法识别皮肤文件格式：{error}")))?
        .decode()
        .map_err(|error| CoreError::Other(format!("无法解析 PNG 皮肤：{error}")))?;
    let (width, height) = image.dimensions();
    if width != 64 || !matches!(height, 32 | 64) {
        return Err(CoreError::Other(format!(
            "皮肤图片必须为 64×64 或 64×32 像素，当前为 {width}×{height}"
        )));
    }

    let raw = image.to_rgba8();
    if height == 64 {
        return Ok(raw);
    }

    let mut normalized = RgbaImage::new(64, 64);
    imageops::overlay(&mut normalized, &raw, 0, 0);
    for region in [
        LegacyCopy::new(4, 16, 4, 4, 20, 48),
        LegacyCopy::new(8, 16, 4, 4, 24, 48),
        LegacyCopy::new(0, 20, 4, 12, 24, 52),
        LegacyCopy::new(4, 20, 4, 12, 20, 52),
        LegacyCopy::new(8, 20, 4, 12, 16, 52),
        LegacyCopy::new(12, 20, 4, 12, 28, 52),
        LegacyCopy::new(44, 16, 4, 4, 36, 48),
        LegacyCopy::new(48, 16, 4, 4, 40, 48),
        LegacyCopy::new(40, 20, 4, 12, 40, 52),
        LegacyCopy::new(44, 20, 4, 12, 36, 52),
        LegacyCopy::new(48, 20, 4, 12, 32, 52),
        LegacyCopy::new(52, 20, 4, 12, 44, 52),
    ] {
        region.copy_flipped(&raw, &mut normalized);
    }
    Ok(normalized)
}

#[derive(Clone, Copy)]
struct LegacyCopy {
    source_x: u32,
    source_y: u32,
    width: u32,
    height: u32,
    destination_x: u32,
    destination_y: u32,
}

impl LegacyCopy {
    const fn new(
        source_x: u32,
        source_y: u32,
        width: u32,
        height: u32,
        destination_x: u32,
        destination_y: u32,
    ) -> Self {
        Self {
            source_x,
            source_y,
            width,
            height,
            destination_x,
            destination_y,
        }
    }

    fn copy_flipped(self, source: &RgbaImage, destination: &mut RgbaImage) {
        for y in 0..self.height {
            for x in 0..self.width {
                let pixel = *source.get_pixel(self.source_x + x, self.source_y + y);
                destination.put_pixel(
                    self.destination_x + (self.width - 1 - x),
                    self.destination_y + y,
                    pixel,
                );
            }
        }
    }
}

fn crop_avatar(skin: &RgbaImage) -> RgbaImage {
    let mut face = imageops::crop_imm(skin, 8, 8, 8, 8).to_image();
    let hat = imageops::crop_imm(skin, 40, 8, 8, 8).to_image();
    imageops::overlay(&mut face, &hat, 0, 0);
    imageops::resize(&face, 64, 64, FilterType::Nearest)
}

fn write_png_atomic(path: &Path, image: &DynamicImage) -> Result<()> {
    let mut bytes = Vec::new();
    let mut cursor = Cursor::new(&mut bytes);
    image
        .write_to(&mut cursor, ImageFormat::Png)
        .map_err(|error| CoreError::Other(format!("无法编码 PNG：{error}")))?;
    launcher_platform::write_atomic(path, &bytes)
        .map_err(launcher_platform::PlatformError::from)?;
    Ok(())
}

fn build_resource_pack(skin: &RgbaImage, version_id: &str) -> Result<Vec<u8>> {
    let mut skin_bytes = Vec::new();
    let mut cursor = Cursor::new(&mut skin_bytes);
    DynamicImage::ImageRgba8(skin.clone())
        .write_to(&mut cursor, ImageFormat::Png)
        .map_err(|error| CoreError::Other(format!("无法编码资源包皮肤：{error}")))?;

    let pack_meta = serde_json::json!({
        "pack": {
            "pack_format": pack_format_for_version(version_id),
            "description": "Void Launcher 离线账户皮肤"
        }
    });
    let pack_meta = serde_json::to_vec(&pack_meta)?;

    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .unix_permissions(0o644);

    zip.start_file("pack.mcmeta", options).map_err(zip_error)?;
    zip.write_all(&pack_meta)?;

    for directory in ["wide", "slim"] {
        for name in MODERN_SKIN_NAMES {
            let path = format!("assets/minecraft/textures/entity/player/{directory}/{name}.png");
            zip.start_file(path, options).map_err(zip_error)?;
            zip.write_all(&skin_bytes)?;
        }
    }
    for name in LEGACY_SKIN_NAMES {
        let path = format!("assets/minecraft/textures/entity/{name}.png");
        zip.start_file(path, options).map_err(zip_error)?;
        zip.write_all(&skin_bytes)?;
    }

    Ok(zip.finish().map_err(zip_error)?.into_inner())
}

fn zip_error(error: zip::result::ZipError) -> CoreError {
    CoreError::Other(format!("皮肤资源包写入失败：{error}"))
}

fn pack_format_for_version(version_id: &str) -> u32 {
    let core = version_id
        .trim_start_matches('v')
        .split('-')
        .next()
        .unwrap_or(version_id);
    let mut parts = core.split('.').filter_map(|part| part.parse::<u32>().ok());
    let (Some(major), Some(minor), Some(patch)) = (parts.next(), parts.next(), parts.next()) else {
        return 34;
    };
    if major != 1 {
        return 34;
    }
    match (minor, patch) {
        (21, patch) if patch >= 4 => 46,
        (21, patch) if patch >= 2 => 42,
        (21, _) => 34,
        (20, patch) if patch >= 5 => 32,
        (20, patch) if patch >= 3 => 22,
        (20, 2) => 18,
        (20, _) => 15,
        (19, patch) if patch >= 4 => 13,
        (19, 3) => 12,
        (19, _) => 9,
        (18, _) => 8,
        (17, _) => 7,
        (16, patch) if patch >= 2 => 6,
        (15 | 16, _) => 5,
        (13 | 14, _) => 4,
        (11 | 12, _) => 3,
        (9 | 10, _) => 2,
        (6..=8, _) => 1,
        _ => 34,
    }
}

fn update_resource_pack_options(game_dir: &Path, enabled: bool) -> Result<()> {
    let options_path = game_dir.join("options.txt");
    if !enabled && !options_path.is_file() {
        return Ok(());
    }

    let original = if options_path.is_file() {
        std::fs::read_to_string(&options_path)?
    } else {
        String::new()
    };
    let newline = if original.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut lines = original.lines().map(ToOwned::to_owned).collect::<Vec<_>>();

    let resource_changed = update_pack_line(&mut lines, "resourcePacks", enabled, true)?;
    let incompatible_changed =
        update_pack_line(&mut lines, "incompatibleResourcePacks", enabled, false)?;
    if !resource_changed && !incompatible_changed {
        return Ok(());
    }

    let mut content = lines.join(newline);
    if !content.is_empty() {
        content.push_str(newline);
    }
    std::fs::create_dir_all(game_dir)?;
    launcher_platform::write_atomic(&options_path, content.as_bytes())
        .map_err(launcher_platform::PlatformError::from)?;
    Ok(())
}

fn update_pack_line(
    lines: &mut Vec<String>,
    key: &str,
    enabled: bool,
    include_vanilla_when_created: bool,
) -> Result<bool> {
    let prefix = format!("{key}:");
    let Some(index) = lines.iter().position(|line| line.starts_with(&prefix)) else {
        if !enabled {
            return Ok(false);
        }
        let packs = if include_vanilla_when_created {
            vec!["vanilla".to_owned(), SKIN_PACK_ID.to_owned()]
        } else {
            vec![SKIN_PACK_ID.to_owned()]
        };
        lines.push(format!("{key}:{}", serde_json::to_string(&packs)?));
        return Ok(true);
    };

    let value = lines[index]
        .strip_prefix(&prefix)
        .unwrap_or_default()
        .trim();
    let mut packs = match serde_json::from_str::<Vec<String>>(value) {
        Ok(packs) => packs,
        Err(_) if !enabled && !value.contains(SKIN_PACK_ID) => return Ok(false),
        Err(error) => {
            return Err(CoreError::Other(format!(
                "无法解析 options.txt 中的 {key}：{error}"
            )));
        }
    };
    let before = packs.clone();
    if enabled {
        if include_vanilla_when_created && packs.is_empty() {
            packs.push("vanilla".to_owned());
        }
        if !packs.iter().any(|pack| pack == SKIN_PACK_ID) {
            packs.push(SKIN_PACK_ID.to_owned());
        }
    } else {
        packs.retain(|pack| pack != SKIN_PACK_ID);
    }
    if packs == before {
        return Ok(false);
    }
    lines[index] = format!("{key}:{}", serde_json::to_string(&packs)?);
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgba, RgbaImage};
    use std::io::Read;
    use tempfile::tempdir;

    fn write_test_skin(path: &Path) {
        let mut skin = RgbaImage::from_pixel(64, 64, Rgba([30, 80, 120, 255]));
        for y in 8..16 {
            for x in 8..16 {
                skin.put_pixel(x, y, Rgba([220, 60, 70, 255]));
            }
        }
        DynamicImage::ImageRgba8(skin)
            .save(path)
            .expect("write test skin");
    }

    #[test]
    fn prepares_normalized_skin_and_avatar() {
        let temp = tempdir().expect("tempdir");
        let source = temp.path().join("source.png");
        let normalized = temp.path().join("skins").join("player.png");
        write_test_skin(&source);

        let avatar = prepare_offline_skin(&source, &normalized).expect("prepare skin");
        assert!(normalized.is_file());
        assert!(avatar.is_file());
        assert_eq!(
            image::open(&normalized).expect("normalized").dimensions(),
            (64, 64)
        );
        assert_eq!(image::open(&avatar).expect("avatar").dimensions(), (64, 64));
    }

    #[test]
    fn converts_legacy_64x32_skin_to_modern_layout() {
        let temp = tempdir().expect("tempdir");
        let source = temp.path().join("legacy.png");
        let normalized = temp.path().join("legacy-normalized.png");
        let mut legacy = RgbaImage::new(64, 32);
        let leg_color = Rgba([12, 34, 56, 255]);
        for y in 20..32 {
            for x in 0..4 {
                legacy.put_pixel(x, y, leg_color);
            }
        }
        DynamicImage::ImageRgba8(legacy)
            .save(&source)
            .expect("write legacy skin");

        prepare_offline_skin(&source, &normalized).expect("convert legacy skin");
        let normalized = image::open(&normalized).expect("normalized").to_rgba8();
        assert_eq!(normalized.dimensions(), (64, 64));
        assert_eq!(*normalized.get_pixel(24, 52), leg_color);
    }

    #[test]
    fn resource_pack_is_enabled_and_removed_without_touching_other_options() {
        let temp = tempdir().expect("tempdir");
        let game_dir = temp.path().join("game");
        std::fs::create_dir_all(&game_dir).expect("game dir");
        std::fs::write(
            game_dir.join("options.txt"),
            "resourcePacks:[\"vanilla\",\"file/keep.zip\"]\nlang:zh_cn\n",
        )
        .expect("options");
        let source = temp.path().join("skin.png");
        let normalized = temp.path().join("managed-skin.png");
        write_test_skin(&source);
        prepare_offline_skin(&source, &normalized).expect("prepare skin");

        sync_skin_resource_pack(&game_dir, "1.21.4", Some(&normalized)).expect("enable pack");
        let pack_path = game_dir.join("resourcepacks").join(SKIN_PACK_FILE_NAME);
        assert!(pack_path.is_file());

        let options = std::fs::read_to_string(game_dir.join("options.txt")).expect("options");
        assert!(options.contains(SKIN_PACK_ID));
        assert!(options.contains("file/keep.zip"));
        assert!(options.contains("lang:zh_cn"));

        let mut archive =
            zip::ZipArchive::new(std::fs::File::open(&pack_path).expect("zip")).expect("archive");
        assert!(archive.by_name("pack.mcmeta").is_ok());
        assert!(
            archive
                .by_name("assets/minecraft/textures/entity/player/wide/steve.png")
                .is_ok()
        );
        let mut meta = String::new();
        archive
            .by_name("pack.mcmeta")
            .expect("meta")
            .read_to_string(&mut meta)
            .expect("read meta");
        assert!(meta.contains("\"pack_format\":46"));

        sync_skin_resource_pack(&game_dir, "1.21.4", None).expect("disable pack");
        assert!(!pack_path.exists());
        let options = std::fs::read_to_string(game_dir.join("options.txt")).expect("options");
        assert!(!options.contains(SKIN_PACK_ID));
        assert!(options.contains("file/keep.zip"));
        assert!(options.contains("lang:zh_cn"));
    }
}
