use std::time::Duration;

use reqwest::header::ACCEPT;
use reqwest::{Client, redirect::Policy};
use serde::Serialize;
use serde::de::DeserializeOwned;
use url::Url;

use crate::error::{CoreError, Result};
use crate::model::Checksum;

pub const DEFAULT_USER_AGENT: &str =
    "VoidLauncher/0.1.0 (+https://github.com/voidcatcn/voidlauncher)";

#[derive(Debug, Clone)]
pub struct Endpoints {
    pub version_manifest_url: String,
    pub java_runtime_all_url: String,
    pub authlib_injector_url: String,
    pub authlib_injector_sha256: String,
    pub bmclapi_base: String,
    pub resources_base_url: String,
    pub libraries_base_url: String,
    pub msa_authorize_url: String,
    pub msa_token_url: String,
    pub xbox_user_auth_url: String,
    pub xbox_xsts_url: String,
    pub minecraft_login_url: String,
    pub minecraft_profile_url: String,
    pub modrinth_api_base: String,
    pub curseforge_api_base: String,
    pub fabric_meta_base: String,
    pub forge_maven_base: String,
    pub neoforge_maven_base: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        Self {
            version_manifest_url:
                "https://piston-meta.mojang.com/mc/game/version_manifest_v2.json".into(),
            java_runtime_all_url:
                "https://launchermeta.mojang.com/v1/products/java-runtime/2ec0cc96c44e5a76b9c8b7c39df7210883d12871/all.json"
                    .into(),
            authlib_injector_url:
                "https://github.com/yushijinhun/authlib-injector/releases/download/v1.2.8/authlib-injector-1.2.8.jar"
                    .into(),
            authlib_injector_sha256:
                "9c7f4343e6c82034958ffb48c14a2cb0c85928be7283103ce17da00c6d5a7b10".into(),
            bmclapi_base: "https://bmclapi2.bangbang93.com".into(),
            resources_base_url: "https://resources.download.minecraft.net".into(),
            libraries_base_url: "https://libraries.minecraft.net".into(),
            msa_authorize_url:
                "https://login.microsoftonline.com/consumers/oauth2/v2.0/authorize".into(),
            msa_token_url:
                "https://login.microsoftonline.com/consumers/oauth2/v2.0/token".into(),
            xbox_user_auth_url: "https://user.auth.xboxlive.com/user/authenticate".into(),
            xbox_xsts_url: "https://xsts.auth.xboxlive.com/xsts/authorize".into(),
            minecraft_login_url:
                "https://api.minecraftservices.com/authentication/login_with_xbox".into(),
            minecraft_profile_url: "https://api.minecraftservices.com/minecraft/profile".into(),
            modrinth_api_base: "https://api.modrinth.com".into(),
            curseforge_api_base: "https://api.curseforge.com".into(),
            fabric_meta_base: "https://meta.fabricmc.net".into(),
            forge_maven_base: "https://maven.minecraftforge.net".into(),
            neoforge_maven_base: "https://maven.neoforged.net/releases".into(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct NetworkService {
    client: Client,
    endpoints: Endpoints,
    use_bmclapi: bool,
}

impl NetworkService {
    pub fn new(endpoints: Endpoints, use_bmclapi: bool) -> Result<Self> {
        let client = Client::builder()
            .user_agent(DEFAULT_USER_AGENT)
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(Duration::from_secs(30))
            .redirect(Policy::limited(5))
            .http2_adaptive_window(true)
            .build()?;

        Ok(Self {
            client,
            endpoints,
            use_bmclapi,
        })
    }

    pub fn client(&self) -> &Client {
        &self.client
    }

    pub fn endpoints(&self) -> &Endpoints {
        &self.endpoints
    }

    pub fn use_bmclapi(&self) -> bool {
        self.use_bmclapi
    }

    pub async fn fetch_bytes(&self, url: &str) -> Result<Vec<u8>> {
        validate_remote_url(url)?;
        let response = self
            .client
            .get(url)
            .header(
                ACCEPT,
                "application/octet-stream, application/json;q=0.9, */*;q=0.8",
            )
            .send()
            .await?;

        if !response.status().is_success() {
            let status = response.status().as_u16();
            let body = response.text().await.unwrap_or_default();
            return Err(CoreError::HttpStatus {
                status,
                url: url.to_owned(),
                body: truncate(&body, 512),
            });
        }

        Ok(response.bytes().await?.to_vec())
    }

    pub async fn fetch_json<T: DeserializeOwned>(&self, url: &str) -> Result<T> {
        let bytes = self.fetch_bytes(url).await?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    pub async fn fetch_json_with_headers<T: DeserializeOwned>(
        &self,
        url: &str,
        headers: &[(&'static str, &str)],
    ) -> Result<T> {
        validate_remote_url(url)?;
        let mut request = self.client.get(url).header(ACCEPT, "application/json");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let response = request.send().await?;
        let bytes = response_bytes(response, url).await?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    pub async fn post_json_with_headers<B: Serialize, T: DeserializeOwned>(
        &self,
        url: &str,
        body: &B,
        headers: &[(&'static str, &str)],
    ) -> Result<T> {
        validate_remote_url(url)?;
        let mut request = self
            .client
            .post(url)
            .header(ACCEPT, "application/json")
            .json(body);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let response = request.send().await?;
        let bytes = response_bytes(response, url).await?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    pub async fn fetch_verified(
        &self,
        url: &str,
        checksum: &Checksum,
        expected_size: Option<u64>,
    ) -> Result<Vec<u8>> {
        let bytes = self.fetch_bytes(url).await?;
        if let Some(expected) = expected_size {
            if bytes.len() as u64 != expected {
                return Err(CoreError::SizeMismatch {
                    path: std::path::PathBuf::from(url),
                    expected,
                    actual: bytes.len() as u64,
                });
            }
        }

        let actual = hex_digest(&bytes, checksum);
        if !actual.eq_ignore_ascii_case(checksum.expected_hex()) {
            return Err(CoreError::ChecksumMismatch {
                path: std::path::PathBuf::from(url),
                expected: checksum.expected_hex().to_owned(),
                actual,
            });
        }
        Ok(bytes)
    }

    /// Returns primary URL followed by fallback URLs. Mirrors are only allowed
    /// for artifacts that carry a trusted checksum from official metadata.
    pub fn artifact_urls(&self, official_url: &str, has_trusted_checksum: bool) -> Vec<String> {
        if !self.use_bmclapi || !has_trusted_checksum {
            return vec![official_url.to_owned()];
        }

        if let Some(rewritten) = rewrite_to_bmclapi(official_url, &self.endpoints.bmclapi_base) {
            if rewritten != official_url {
                return vec![rewritten, official_url.to_owned()];
            }
        }
        vec![official_url.to_owned()]
    }
}

async fn response_bytes(response: reqwest::Response, url: &str) -> Result<Vec<u8>> {
    if !response.status().is_success() {
        let status = response.status().as_u16();
        let body = response.text().await.unwrap_or_default();
        return Err(CoreError::HttpStatus {
            status,
            url: url.to_owned(),
            body: truncate(&body, 512),
        });
    }
    Ok(response.bytes().await?.to_vec())
}

pub fn validate_remote_url(value: &str) -> Result<Url> {
    let parsed = Url::parse(value).map_err(|error| CoreError::InvalidUrl(error.to_string()))?;
    let host = parsed.host_str().unwrap_or_default();
    let is_local = matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]");
    match parsed.scheme() {
        "https" => Ok(parsed),
        "http" if is_local => Ok(parsed),
        "http" => Err(CoreError::InsecureUrl(value.to_owned())),
        scheme => Err(CoreError::InvalidUrl(format!(
            "unsupported URL scheme {scheme:?}"
        ))),
    }
}

fn rewrite_to_bmclapi(official_url: &str, mirror_base: &str) -> Option<String> {
    let base = mirror_base.trim_end_matches('/');
    if let Some(path) = official_url.strip_prefix("https://libraries.minecraft.net") {
        return Some(format!("{base}/maven{path}"));
    }
    if let Some(path) = official_url.strip_prefix("https://resources.download.minecraft.net") {
        return Some(format!("{base}/assets{path}"));
    }
    for origin in [
        "https://launchermeta.mojang.com",
        "https://piston-meta.mojang.com",
        "https://piston-data.mojang.com",
    ] {
        if let Some(path) = official_url.strip_prefix(origin) {
            return Some(format!("{base}{path}"));
        }
    }
    None
}

pub fn hex_digest(bytes: &[u8], checksum: &Checksum) -> String {
    use sha1::Digest as _;
    match checksum {
        Checksum::Md5(_) => hex::encode(md5::compute(bytes).0),
        Checksum::Sha1(_) => {
            let mut hasher = sha1::Sha1::new();
            hasher.update(bytes);
            hex::encode(hasher.finalize())
        }
        Checksum::Sha256(_) => {
            let mut hasher = sha2::Sha256::new();
            hasher.update(bytes);
            hex::encode(hasher.finalize())
        }
        Checksum::Sha512(_) => {
            let mut hasher = sha2::Sha512::new();
            hasher.update(bytes);
            hex::encode(hasher.finalize())
        }
    }
}

fn truncate(value: &str, max: usize) -> String {
    let mut output = value.chars().take(max).collect::<String>();
    if value.chars().count() > max {
        output.push('…');
    }
    output
}

mod hex {
    pub fn encode(bytes: impl AsRef<[u8]>) -> String {
        let mut output = String::with_capacity(bytes.as_ref().len() * 2);
        for byte in bytes.as_ref() {
            use std::fmt::Write as _;
            let _ = write!(&mut output, "{byte:02x}");
        }
        output
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mirror_rewrites_known_hosts_only() {
        assert_eq!(
            rewrite_to_bmclapi(
                "https://libraries.minecraft.net/org/example/lib.jar",
                "https://mirror.example"
            )
            .as_deref(),
            Some("https://mirror.example/maven/org/example/lib.jar")
        );
        assert_eq!(
            rewrite_to_bmclapi("https://example.com/file", "https://mirror.example"),
            None
        );
    }

    #[test]
    fn rejects_insecure_remote_urls_but_allows_localhost() {
        assert!(validate_remote_url("http://example.com/file").is_err());
        assert!(validate_remote_url("http://127.0.0.1:8080/file").is_ok());
        assert!(validate_remote_url("https://example.com/file").is_ok());
    }
}
