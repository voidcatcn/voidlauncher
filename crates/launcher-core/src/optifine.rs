use std::io::Cursor;
use std::path::PathBuf;

use launcher_platform::write_atomic;
use regex::Regex;
use reqwest::header::REFERER;
use tokio::sync::mpsc;
use url::Url;
use zip::ZipArchive;

use crate::content::{lock_game_directory, safe_filename};
use crate::download::{DownloadControl, DownloadEvent};
use crate::error::{CoreError, Result};
use crate::install::ContentLayout;
use crate::network::{NetworkService, validate_remote_url};

const DOWNLOADS_URL: &str = "https://optifine.net/downloads";
const SITE_BASE: &str = "https://optifine.net/";
const MAX_OPTIFINE_BYTES: usize = 32 * 1024 * 1024;

/// Downloads the latest stable OptiFine patch JAR for the requested Minecraft
/// version from the official OptiFine site and places it in the Forge mods folder.
pub async fn download_optifine_jar(
    network: &NetworkService,
    layout: &ContentLayout,
    minecraft_version: &str,
    control: DownloadControl,
    events: Option<mpsc::UnboundedSender<DownloadEvent>>,
) -> Result<PathBuf> {
    let _lock = lock_game_directory(layout)?;
    control.wait_active().await?;
    emit_stage(
        &events,
        format!("正在获取 OptiFine {minecraft_version} 下载信息…"),
    );

    let downloads = network.fetch_bytes(DOWNLOADS_URL).await?;
    let downloads = String::from_utf8_lossy(&downloads);
    let filename =
        parse_optifine_download_filename(&downloads, minecraft_version).ok_or_else(|| {
            CoreError::Other(format!(
                "OptiFine 官方下载页没有找到适配 Minecraft {minecraft_version} 的稳定版本"
            ))
        })?;
    validate_remote_url(DOWNLOADS_URL)?;

    let adload_url = format!("https://optifine.net/adloadx?f={filename}");
    validate_remote_url(&adload_url)?;
    let adload = network.fetch_bytes(&adload_url).await?;
    let adload = String::from_utf8_lossy(&adload);
    let download_path = parse_optifine_download_path(&adload, &filename)
        .ok_or_else(|| CoreError::Other("OptiFine 官方下载页没有返回有效的下载链接".into()))?;
    let download_url = Url::parse(SITE_BASE)
        .map_err(|error| CoreError::InvalidUrl(error.to_string()))?
        .join(&download_path)
        .map_err(|error| CoreError::InvalidUrl(error.to_string()))?
        .to_string();
    validate_remote_url(&download_url)?;

    control.wait_active().await?;
    emit_stage(&events, "正在从 OptiFine 官方源下载…");
    let response = network
        .client()
        .get(&download_url)
        .header(REFERER, &adload_url)
        .send()
        .await?;
    if !response.status().is_success() {
        let status = response.status().as_u16();
        let body = response.text().await.unwrap_or_default();
        return Err(CoreError::HttpStatus {
            status,
            url: download_url,
            body: body.chars().take(512).collect(),
        });
    }
    if let Some(length) = response.content_length()
        && length > MAX_OPTIFINE_BYTES as u64
    {
        return Err(CoreError::Other(format!(
            "OptiFine 安装包超过 {} MiB 安全限制",
            MAX_OPTIFINE_BYTES / (1024 * 1024)
        )));
    }
    let bytes = response.bytes().await?;
    if bytes.len() > MAX_OPTIFINE_BYTES {
        return Err(CoreError::Other(format!(
            "OptiFine 安装包超过 {} MiB 安全限制",
            MAX_OPTIFINE_BYTES / (1024 * 1024)
        )));
    }
    control.wait_active().await?;
    if !bytes.starts_with(b"PK\x03\x04") {
        return Err(CoreError::UnsupportedMetadata(
            "OptiFine 官方下载内容不是有效的 JAR 文件".into(),
        ));
    }
    ZipArchive::new(Cursor::new(bytes.as_ref())).map_err(|error| {
        CoreError::UnsupportedMetadata(format!("OptiFine JAR 校验失败：{error}"))
    })?;

    let filename = safe_filename(&filename)?;
    let destination = layout.game_dir().join("mods").join(filename);
    emit_stage(&events, "正在写入 OptiFine 加载器…");
    write_atomic(&destination, &bytes)
        .map_err(|error| CoreError::Other(format!("写入 OptiFine 失败：{error}")))?;
    Ok(destination)
}

fn emit_stage(events: &Option<mpsc::UnboundedSender<DownloadEvent>>, label: impl Into<String>) {
    if let Some(events) = events
        && let Err(error) = events.send(DownloadEvent::Stage {
            label: label.into(),
        })
    {
        tracing::debug!(%error, "failed to forward OptiFine download stage");
    }
}

fn parse_optifine_download_filename(page: &str, minecraft_version: &str) -> Option<String> {
    let start = page
        .find(&format!("<h2>Minecraft {minecraft_version}</h2>"))
        .or_else(|| page.find(&format!("Minecraft {minecraft_version}")))?;
    let section_start = start;
    let after_heading = start
        + page[start..]
            .find('>')
            .map(|offset| offset + 1)
            .unwrap_or(0);
    let section_end = page[after_heading..]
        .find("<h2>Minecraft ")
        .map(|offset| after_heading + offset)
        .unwrap_or(page.len());
    let section = &page[section_start..section_end];
    let pattern = Regex::new(r#"adloadx\?f=([^"'&<>\s]+\.jar)"#).expect("valid OptiFine regex");
    let mut preview = None;
    for capture in pattern.captures_iter(section) {
        let filename = capture[1].to_owned();
        if filename.to_ascii_lowercase().starts_with("preview_") {
            if preview.is_none() {
                preview = Some(filename);
            }
        } else {
            return Some(filename);
        }
    }
    preview
}

fn parse_optifine_download_path(page: &str, filename: &str) -> Option<String> {
    let pattern = format!(
        r#"downloadx\?f={}&(?:amp;)?x=[0-9a-fA-F]+"#,
        regex::escape(filename)
    );
    let regex = Regex::new(&pattern).ok()?;
    regex.find(page).map(|matched| matched.as_str().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_first_stable_optifine_file_for_version() {
        let page = r#"
            <h2>Minecraft 1.12.2</h2>
            <a href="http://optifine.net/adloadx?f=preview_OptiFine_1.12.2_HD_U_G6_pre1.jar">Download</a>
            <a href="http://optifine.net/adloadx?f=OptiFine_1.12.2_HD_U_G5.jar">Download</a>
            <a href="http://optifine.net/adloadx?f=OptiFine_1.12.2_HD_U_F5.jar">Download</a>
            <h2>Minecraft 1.11.2</h2>
            <a href="http://optifine.net/adloadx?f=OptiFine_1.11.2_HD_U_G5.jar">Download</a>
        "#;
        assert_eq!(
            parse_optifine_download_filename(page, "1.12.2").as_deref(),
            Some("OptiFine_1.12.2_HD_U_G5.jar")
        );
    }

    #[test]
    fn extracts_signed_download_path() {
        let page = r#"<a href='downloadx?f=OptiFine_1.12.2_HD_U_G5.jar&x=42c654d3bae88c62f52b6887d826f5c4'>Download</a>"#;
        assert_eq!(
            parse_optifine_download_path(page, "OptiFine_1.12.2_HD_U_G5.jar").as_deref(),
            Some("downloadx?f=OptiFine_1.12.2_HD_U_G5.jar&x=42c654d3bae88c62f52b6887d826f5c4")
        );
    }
}
