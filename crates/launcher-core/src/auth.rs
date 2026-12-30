use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use chrono::{DateTime, Utc};
use launcher_platform::{CredentialStore, open_url};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::Digest as _;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use url::Url;

use crate::error::{CoreError, Result};
use crate::network::{NetworkService, validate_remote_url};
use crate::storage::AccountKind;
use crate::storage::AccountRecord;

const MICROSOFT_SCOPE: &str = "XboxLive.signin offline_access";
/// Temporary compatibility default from PrismLauncher/PrismLauncher.
/// Source: https://github.com/PrismLauncher/PrismLauncher/blob/develop/CMakeLists.txt
/// Microsoft login will display Prism Launcher until Void Launcher has its own app registration.
pub const DEFAULT_MICROSOFT_CLIENT_ID: &str = "c36a9fb6-4f2a-41ff-90bd-ae7cc92031eb";

pub fn effective_microsoft_client_id(configured: Option<&str>) -> String {
    configured
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(DEFAULT_MICROSOFT_CLIENT_ID)
        .to_owned()
}

#[derive(Debug, Clone)]
pub struct AuthSession {
    pub account_id: String,
    pub username: String,
    pub uuid: String,
    pub access_token: String,
    pub user_type: String,
    pub xuid: Option<String>,
    pub client_id: Option<String>,
    pub authlib_server: Option<String>,
    pub expires_at: Option<DateTime<Utc>>,
    pub persisted: bool,
}

pub struct AuthService {
    network: NetworkService,
    credentials: Arc<dyn CredentialStore>,
    session_secrets: Mutex<HashMap<String, String>>,
}

impl AuthService {
    pub fn new(network: NetworkService, credentials: Arc<dyn CredentialStore>) -> Self {
        Self {
            network,
            credentials,
            session_secrets: Mutex::new(HashMap::new()),
        }
    }

    pub fn login_offline(&self, username: &str) -> Result<(AccountRecord, AuthSession)> {
        let username = username.trim();
        if !(3..=16).contains(&username.len())
            || !username
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        {
            return Err(CoreError::Authentication(
                "离线用户名必须为 3–16 位字母、数字或下划线".into(),
            ));
        }
        let uuid = offline_uuid(username);
        let account_id = format!("offline-{}", uuid.replace('-', ""));
        let now = Utc::now();
        let record = AccountRecord {
            id: account_id.clone(),
            kind: AccountKind::Offline,
            username: username.to_owned(),
            uuid: uuid.clone(),
            server_url: None,
            server_name: None,
            created_at: now,
            last_used_at: Some(now),
            skin_path: None,
        };
        let session = AuthSession {
            account_id,
            username: username.to_owned(),
            uuid,
            access_token: "0".into(),
            user_type: "legacy".into(),
            xuid: None,
            client_id: None,
            authlib_server: None,
            expires_at: None,
            persisted: true,
        };
        Ok((record, session))
    }

    pub async fn login_yggdrasil(
        &self,
        server_input: &str,
        username: &str,
        password: &str,
    ) -> Result<(AccountRecord, AuthSession)> {
        if username.trim().is_empty() || password.is_empty() {
            return Err(CoreError::Authentication(
                "Yggdrasil 用户名和密码不能为空".into(),
            ));
        }
        let (api_root, server_name) = self.discover_yggdrasil(server_input).await?;
        let response: YggdrasilAuthResponse = post_json(
            self.network.client(),
            &format!("{api_root}/authenticate"),
            &serde_json::json!({
                "agent": { "name": "Minecraft", "version": 1 },
                "username": username,
                "password": password,
                "requestUser": true
            }),
        )
        .await?;
        let profile = response
            .selected_profile
            .clone()
            .or_else(|| {
                response
                    .available_profiles
                    .as_ref()
                    .and_then(|profiles| profiles.first().cloned())
            })
            .ok_or_else(|| CoreError::Authentication("Yggdrasil 响应中没有可用角色".into()))?;
        let client_token = response.client_token.clone().unwrap_or_else(random_token);
        let account_id = deterministic_id("ygg", &format!("{api_root}|{}", profile.id));
        let secret = YggdrasilSecret {
            access_token: response.access_token.clone(),
            client_token: client_token.clone(),
            server_url: api_root.clone(),
        };
        let persisted = self.store_secret(
            &secret_key(&account_id, AccountKind::Yggdrasil),
            &serde_json::to_string(&secret)?,
        );
        let now = Utc::now();
        let record = AccountRecord {
            id: account_id.clone(),
            kind: AccountKind::Yggdrasil,
            username: profile.name.clone(),
            uuid: profile.id.clone(),
            server_url: Some(api_root.clone()),
            server_name,
            created_at: now,
            last_used_at: Some(now),
            skin_path: None,
        };
        let session = AuthSession {
            account_id,
            username: profile.name,
            uuid: profile.id,
            access_token: response.access_token,
            user_type: "mojang".into(),
            xuid: None,
            client_id: Some(client_token),
            authlib_server: Some(api_root),
            expires_at: None,
            persisted,
        };
        Ok((record, session))
    }

    pub async fn refresh(
        &self,
        account: &AccountRecord,
        msa_client_id: Option<&str>,
    ) -> Result<AuthSession> {
        match account.kind {
            AccountKind::Offline => {
                let session = AuthSession {
                    account_id: account.id.clone(),
                    username: account.username.clone(),
                    uuid: account.uuid.clone(),
                    access_token: "0".into(),
                    user_type: "legacy".into(),
                    xuid: None,
                    client_id: None,
                    authlib_server: None,
                    expires_at: None,
                    persisted: true,
                };
                Ok(session)
            }
            AccountKind::Yggdrasil => self.refresh_yggdrasil(account).await,
            AccountKind::Microsoft => {
                let client_id = effective_microsoft_client_id(msa_client_id);
                self.refresh_microsoft(account, &client_id).await
            }
        }
    }

    async fn refresh_yggdrasil(&self, account: &AccountRecord) -> Result<AuthSession> {
        let key = secret_key(&account.id, AccountKind::Yggdrasil);
        let secret_json = self.load_secret(&key).ok_or_else(|| {
            CoreError::ReauthenticationRequired("未找到 Yggdrasil 会话令牌".into())
        })?;
        let secret: YggdrasilSecret = serde_json::from_str(&secret_json)?;
        let response: YggdrasilAuthResponse = post_json(
            self.network.client(),
            &format!("{}/refresh", secret.server_url.trim_end_matches('/')),
            &serde_json::json!({
                "accessToken": secret.access_token,
                "clientToken": secret.client_token,
                "requestUser": true
            }),
        )
        .await
        .map_err(|error| CoreError::ReauthenticationRequired(error.to_string()))?;
        let profile = response
            .selected_profile
            .clone()
            .or_else(|| {
                response
                    .available_profiles
                    .as_ref()
                    .and_then(|profiles| profiles.first().cloned())
            })
            .ok_or_else(|| {
                CoreError::ReauthenticationRequired("Yggdrasil 刷新后没有角色".into())
            })?;
        let client_token = response.client_token.clone().unwrap_or(secret.client_token);
        let updated = YggdrasilSecret {
            access_token: response.access_token.clone(),
            client_token: client_token.clone(),
            server_url: secret.server_url.clone(),
        };
        let persisted = self.store_secret(&key, &serde_json::to_string(&updated)?);
        Ok(AuthSession {
            account_id: account.id.clone(),
            username: profile.name,
            uuid: profile.id,
            access_token: response.access_token,
            user_type: "mojang".into(),
            xuid: None,
            client_id: Some(client_token),
            authlib_server: Some(secret.server_url),
            expires_at: None,
            persisted,
        })
    }

    async fn discover_yggdrasil(&self, input: &str) -> Result<(String, Option<String>)> {
        let input = input.trim().trim_end_matches('/');
        let parsed = validate_remote_url(input)?;
        let mut api_root = None;
        let mut server_name = None;

        if let Ok(response) = self.network.client().get(input).send().await {
            if let Some(location) = response
                .headers()
                .get("x-authlib-injector-api-location")
                .and_then(|value| value.to_str().ok())
            {
                if let Ok(base) = parsed.join(location) {
                    api_root = Some(base.to_string().trim_end_matches('/').to_owned());
                }
            }
            if let Ok(bytes) = response.bytes().await {
                if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) {
                    server_name = value
                        .pointer("/meta/serverName")
                        .and_then(serde_json::Value::as_str)
                        .map(ToOwned::to_owned);
                }
            }
        }

        let api_root = api_root.unwrap_or_else(|| {
            let path = parsed.path().trim_end_matches('/');
            if path.ends_with("/api/yggdrasil") || path.ends_with("/authserver") {
                input.to_owned()
            } else {
                format!("{}/api/yggdrasil", input.trim_end_matches('/'))
            }
        });
        validate_remote_url(&api_root)?;

        if server_name.is_none() {
            if let Ok(response) = self.network.client().get(&api_root).send().await {
                if let Ok(value) = response.json::<serde_json::Value>().await {
                    server_name = value
                        .pointer("/meta/serverName")
                        .and_then(serde_json::Value::as_str)
                        .map(ToOwned::to_owned);
                }
            }
        }
        Ok((api_root, server_name))
    }

    fn store_secret(&self, key: &str, value: &str) -> bool {
        if self.credentials.set(key, value).is_ok() {
            if let Ok(mut session) = self.session_secrets.lock() {
                session.remove(key);
            }
            true
        } else {
            if let Ok(mut session) = self.session_secrets.lock() {
                session.insert(key.to_owned(), value.to_owned());
            }
            false
        }
    }

    fn load_secret(&self, key: &str) -> Option<String> {
        if let Ok(Some(value)) = self.credentials.get(key) {
            return Some(value);
        }
        self.session_secrets
            .lock()
            .ok()
            .and_then(|session| session.get(key).cloned())
    }

    pub fn forget_secret(&self, account_id: &str, kind: AccountKind) {
        let key = secret_key(account_id, kind);
        let _ = self.credentials.delete(&key);
        if let Ok(mut session) = self.session_secrets.lock() {
            session.remove(&key);
        }
    }
}

impl AuthService {
    pub async fn login_microsoft(
        &self,
        configured_client_id: Option<&str>,
    ) -> Result<(AccountRecord, AuthSession)> {
        let client_id = effective_microsoft_client_id(configured_client_id);
        let flow = PkceFlow::new();
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let redirect_uri = format!("http://localhost:{port}/callback");
        let authorize_url = build_microsoft_authorize_url(
            &self.network.endpoints().msa_authorize_url,
            &client_id,
            &redirect_uri,
            &flow,
        )?;
        open_url(authorize_url.as_str())?;
        let code = wait_for_microsoft_callback(listener, &flow.state).await?;

        let tokens = exchange_microsoft_code(
            self.network.client(),
            &self.network.endpoints().msa_token_url,
            &client_id,
            &code,
            &redirect_uri,
            &flow.verifier,
        )
        .await?;
        let chain = self.complete_microsoft_chain(&tokens.access_token).await?;
        let account_id = deterministic_id("msa", &chain.profile.id);
        let secret = MsaSecret {
            refresh_token: tokens.refresh_token.clone(),
        };
        let persisted = self.store_secret(
            &secret_key(&account_id, AccountKind::Microsoft),
            &serde_json::to_string(&secret)?,
        );
        let now = Utc::now();
        let record = AccountRecord {
            id: account_id.clone(),
            kind: AccountKind::Microsoft,
            username: chain.profile.name.clone(),
            uuid: chain.profile.id.clone(),
            server_url: None,
            server_name: None,
            created_at: now,
            last_used_at: Some(now),
            skin_path: None,
        };
        let session = AuthSession {
            account_id,
            username: chain.profile.name,
            uuid: chain.profile.id,
            access_token: chain.minecraft_access_token,
            user_type: "msa".into(),
            xuid: chain.xuid,
            client_id: Some(client_id),
            authlib_server: None,
            expires_at: Some(Utc::now() + chrono::Duration::seconds(chain.expires_in as i64)),
            persisted,
        };
        Ok((record, session))
    }

    async fn refresh_microsoft(
        &self,
        account: &AccountRecord,
        client_id: &str,
    ) -> Result<AuthSession> {
        let key = secret_key(&account.id, AccountKind::Microsoft);
        let secret_json = self.load_secret(&key).ok_or_else(|| {
            CoreError::ReauthenticationRequired("未找到 Microsoft 刷新令牌".into())
        })?;
        let secret: MsaSecret = serde_json::from_str(&secret_json)?;
        let tokens = refresh_microsoft_token(
            self.network.client(),
            &self.network.endpoints().msa_token_url,
            client_id,
            &secret.refresh_token,
        )
        .await
        .map_err(|error| CoreError::ReauthenticationRequired(error.to_string()))?;
        let chain = self
            .complete_microsoft_chain(&tokens.access_token)
            .await
            .map_err(|error| CoreError::ReauthenticationRequired(error.to_string()))?;
        let updated = MsaSecret {
            refresh_token: tokens.refresh_token.unwrap_or(secret.refresh_token),
        };
        let persisted = self.store_secret(&key, &serde_json::to_string(&updated)?);
        Ok(AuthSession {
            account_id: account.id.clone(),
            username: chain.profile.name,
            uuid: chain.profile.id,
            access_token: chain.minecraft_access_token,
            user_type: "msa".into(),
            xuid: chain.xuid,
            client_id: Some(client_id.to_owned()),
            authlib_server: None,
            expires_at: Some(Utc::now() + chrono::Duration::seconds(chain.expires_in as i64)),
            persisted,
        })
    }

    async fn complete_microsoft_chain(&self, msa_access_token: &str) -> Result<MicrosoftChain> {
        let endpoints = self.network.endpoints().clone();
        let user_response: XboxAuthResponse = post_json(
            self.network.client(),
            &endpoints.xbox_user_auth_url,
            &serde_json::json!({
                "Properties": {
                    "AuthMethod": "RPS",
                    "SiteName": "user.auth.xboxlive.com",
                    "RpsTicket": format!("d={msa_access_token}")
                },
                "RelyingParty": "http://auth.xboxlive.com",
                "TokenType": "JWT"
            }),
        )
        .await?;
        let uhs = user_response
            .display_claims
            .xui
            .first()
            .and_then(|claim| claim.uhs.clone())
            .ok_or_else(|| CoreError::Authentication("Xbox Live 响应缺少 UHS".into()))?;

        let xsts_response: XboxAuthResponse = post_json(
            self.network.client(),
            &endpoints.xbox_xsts_url,
            &serde_json::json!({
                "Properties": {
                    "SandboxId": "RETAIL",
                    "UserTokens": [user_response.token]
                },
                "RelyingParty": "rp://api.minecraftservices.com/",
                "TokenType": "JWT"
            }),
        )
        .await
        .map_err(map_xsts_error)?;
        let xuid = xsts_response
            .display_claims
            .xui
            .first()
            .and_then(|claim| claim.xid.clone());

        let minecraft: MinecraftLoginResponse = post_json(
            self.network.client(),
            &endpoints.minecraft_login_url,
            &serde_json::json!({
                "identityToken": format!("XBL3.0 x={uhs};{}", xsts_response.token)
            }),
        )
        .await?;

        let profile_response = self
            .network
            .client()
            .get(&endpoints.minecraft_profile_url)
            .bearer_auth(&minecraft.access_token)
            .send()
            .await?;
        if profile_response.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(CoreError::Authentication(
                "该 Microsoft 账户未拥有 Minecraft Java Edition".into(),
            ));
        }
        if !profile_response.status().is_success() {
            let status = profile_response.status().as_u16();
            let body = profile_response.text().await.unwrap_or_default();
            return Err(CoreError::Authentication(format!(
                "Minecraft 资料请求失败（HTTP {status}）：{}",
                body.chars().take(300).collect::<String>()
            )));
        }
        let profile: MinecraftProfile = profile_response.json().await?;
        Ok(MicrosoftChain {
            minecraft_access_token: minecraft.access_token,
            expires_in: minecraft.expires_in,
            xuid,
            profile,
        })
    }
}

#[derive(Debug)]
struct MicrosoftChain {
    minecraft_access_token: String,
    expires_in: u64,
    xuid: Option<String>,
    profile: MinecraftProfile,
}

#[derive(Debug)]
struct PkceFlow {
    verifier: String,
    challenge: String,
    state: String,
}

fn build_microsoft_authorize_url(
    endpoint: &str,
    client_id: &str,
    redirect_uri: &str,
    flow: &PkceFlow,
) -> Result<Url> {
    let mut url = Url::parse(endpoint).map_err(|error| CoreError::InvalidUrl(error.to_string()))?;
    url.query_pairs_mut()
        .append_pair("client_id", client_id)
        .append_pair("response_type", "code")
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("response_mode", "query")
        .append_pair("scope", MICROSOFT_SCOPE)
        .append_pair("state", &flow.state)
        .append_pair("code_challenge", &flow.challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("prompt", "select_account");
    Ok(url)
}

impl PkceFlow {
    fn new() -> Self {
        let verifier = random_token();
        let challenge = base64_url(&sha2::Sha256::digest(verifier.as_bytes()));
        Self {
            verifier,
            challenge,
            state: random_token(),
        }
    }
}

async fn wait_for_microsoft_callback(
    listener: TcpListener,
    expected_state: &str,
) -> Result<String> {
    let future = async move {
        loop {
            let (mut stream, _) = listener.accept().await?;
            let mut request = Vec::new();
            let mut buffer = [0u8; 2048];
            loop {
                let read = stream.read(&mut buffer).await?;
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n")
                    || request.len() > 32 * 1024
                {
                    break;
                }
            }
            let text = String::from_utf8_lossy(&request);
            let target = text
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .unwrap_or("/");
            let parsed = Url::parse(&format!("http://127.0.0.1{target}")).ok();
            let Some(parsed) = parsed else {
                let _ = write_http_response(&mut stream, 400, "请求无效").await;
                continue;
            };
            if parsed.path() != "/callback" {
                let _ = write_http_response(&mut stream, 404, "Not Found").await;
                continue;
            }

            let params: HashMap<String, String> = parsed.query_pairs().into_owned().collect();
            if let Some(error) = params.get("error") {
                let description = params.get("error_description").cloned().unwrap_or_default();
                let _ = write_http_response(&mut stream, 400, "登录已取消或失败，可以关闭此页面。")
                    .await;
                return Err(CoreError::Authentication(format!(
                    "Microsoft 登录失败：{error} {description}"
                )));
            }
            if params.get("state").map(String::as_str) != Some(expected_state) {
                let _ = write_http_response(&mut stream, 400, "登录状态校验失败").await;
                return Err(CoreError::Authentication(
                    "Microsoft 登录 state 校验失败".into(),
                ));
            }
            let Some(code) = params.get("code").cloned() else {
                let _ = write_http_response(&mut stream, 400, "登录回调缺少授权码").await;
                return Err(CoreError::Authentication(
                    "Microsoft 登录回调缺少 code".into(),
                ));
            };
            let _ = write_http_response(
                &mut stream,
                200,
                "登录完成，可以关闭此页面并返回 Void Launcher。",
            )
            .await;
            return Ok(code);
        }
    };

    tokio::time::timeout(Duration::from_secs(300), future)
        .await
        .map_err(|_| CoreError::Authentication("Microsoft 登录等待超时".into()))?
}

async fn write_http_response(
    stream: &mut tokio::net::TcpStream,
    status: u16,
    message: &str,
) -> std::io::Result<()> {
    let body = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>Void Launcher</title></head><body style=\"font-family:sans-serif;padding:2rem\"><h2>{message}</h2></body></html>"
    );
    let reason = if status == 200 { "OK" } else { "Bad Request" };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await
}

async fn exchange_microsoft_code(
    client: &reqwest::Client,
    token_url: &str,
    client_id: &str,
    code: &str,
    redirect_uri: &str,
    verifier: &str,
) -> Result<MsaTokenResponse> {
    let response = client
        .post(token_url)
        .form(&[
            ("client_id", client_id),
            ("code", code),
            ("redirect_uri", redirect_uri),
            ("grant_type", "authorization_code"),
            ("scope", MICROSOFT_SCOPE),
            ("code_verifier", verifier),
        ])
        .send()
        .await?;
    parse_auth_json(response, "Microsoft 令牌交换").await
}

async fn refresh_microsoft_token(
    client: &reqwest::Client,
    token_url: &str,
    client_id: &str,
    refresh_token: &str,
) -> Result<MsaRefreshResponse> {
    let response = client
        .post(token_url)
        .form(&[
            ("client_id", client_id),
            ("refresh_token", refresh_token),
            ("grant_type", "refresh_token"),
            ("scope", MICROSOFT_SCOPE),
        ])
        .send()
        .await?;
    parse_auth_json(response, "Microsoft 令牌刷新").await
}

async fn parse_auth_json<T: for<'de> Deserialize<'de>>(
    response: reqwest::Response,
    context: &str,
) -> Result<T> {
    let status = response.status();
    let bytes = response.bytes().await?;
    if !status.is_success() {
        return Err(CoreError::Authentication(format!(
            "{context}失败（HTTP {}）：{}",
            status.as_u16(),
            String::from_utf8_lossy(&bytes)
                .chars()
                .take(400)
                .collect::<String>()
        )));
    }
    Ok(serde_json::from_slice(&bytes)?)
}

async fn post_json<T: for<'de> Deserialize<'de>>(
    client: &reqwest::Client,
    url: &str,
    body: &serde_json::Value,
) -> Result<T> {
    let response = client.post(url).json(body).send().await?;
    parse_auth_json(response, url).await
}

fn map_xsts_error(error: CoreError) -> CoreError {
    let text = error.to_string();
    if text.contains("2148916233") {
        CoreError::Authentication("该 Microsoft 账户没有 Xbox 账户，请先创建 Xbox 档案".into())
    } else if text.contains("2148916238") {
        CoreError::Authentication("儿童账户需要由家庭管理员批准后才能登录".into())
    } else {
        error
    }
}

pub fn offline_uuid(username: &str) -> String {
    let digest = md5::compute(format!("OfflinePlayer:{username}").as_bytes());
    let mut bytes = digest.0;
    bytes[6] = (bytes[6] & 0x0f) | 0x30;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15]
    )
}

fn random_token() -> String {
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    base64_url(&bytes)
}

fn base64_url(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn deterministic_id(prefix: &str, value: &str) -> String {
    use sha2::Digest as _;
    let digest = sha2::Sha256::digest(value.as_bytes());
    let hex = digest
        .iter()
        .take(12)
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    format!("{prefix}-{hex}")
}

fn secret_key(account_id: &str, kind: AccountKind) -> String {
    let suffix = match kind {
        AccountKind::Microsoft => "microsoft",
        AccountKind::Offline => "offline",
        AccountKind::Yggdrasil => "yggdrasil",
    };
    format!("account:{account_id}:{suffix}")
}

#[derive(Debug, Serialize, Deserialize)]
struct MsaSecret {
    refresh_token: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MsaTokenResponse {
    access_token: String,
    refresh_token: String,
}

#[derive(Debug, Deserialize)]
struct MsaRefreshResponse {
    access_token: String,
    refresh_token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct XboxAuthResponse {
    #[serde(rename = "Token")]
    token: String,
    #[serde(rename = "DisplayClaims")]
    display_claims: XboxDisplayClaims,
}

#[derive(Debug, Deserialize)]
struct XboxDisplayClaims {
    #[serde(default)]
    xui: Vec<XboxUserClaim>,
}

#[derive(Debug, Deserialize)]
struct XboxUserClaim {
    #[serde(default)]
    uhs: Option<String>,
    #[serde(default)]
    xid: Option<String>,
}

#[derive(Debug, Deserialize)]
struct MinecraftLoginResponse {
    access_token: String,
    expires_in: u64,
}

#[derive(Debug, Clone, Deserialize)]
struct MinecraftProfile {
    id: String,
    name: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct YggdrasilSecret {
    access_token: String,
    client_token: String,
    server_url: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct YggdrasilAuthResponse {
    access_token: String,
    #[serde(default)]
    client_token: Option<String>,
    #[serde(default)]
    selected_profile: Option<YggdrasilProfile>,
    #[serde(default)]
    available_profiles: Option<Vec<YggdrasilProfile>>,
}

#[derive(Debug, Clone, Deserialize)]
struct YggdrasilProfile {
    id: String,
    name: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn microsoft_client_id_uses_override_or_temporary_default() {
        assert_eq!(
            effective_microsoft_client_id(None),
            DEFAULT_MICROSOFT_CLIENT_ID
        );
        assert_eq!(
            effective_microsoft_client_id(Some("   ")),
            DEFAULT_MICROSOFT_CLIENT_ID
        );
        assert_eq!(
            effective_microsoft_client_id(Some(" custom-id ")),
            "custom-id"
        );
    }

    #[test]
    fn offline_uuid_matches_java_name_uuid_algorithm() {
        assert_eq!(
            offline_uuid("Notch"),
            "b50ad385-829d-3141-a216-7e7d7539ba7f"
        );
    }

    #[test]
    fn pkce_challenge_uses_s256_base64url_without_padding() {
        let flow = PkceFlow::new();
        assert!(flow.verifier.len() >= 43);
        assert!(!flow.challenge.contains('='));
        assert!(!flow.challenge.contains('+'));
        assert!(!flow.challenge.contains('/'));
    }

    #[tokio::test]
    async fn microsoft_refresh_walks_xbox_xsts_and_profile_chain() {
        use crate::network::Endpoints;
        use crate::storage::AccountRecord;
        use launcher_platform::MemoryCredentialStore;
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let address = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut buffer = [0u8; 2048];
                    loop {
                        let Ok(read) = stream.read(&mut buffer).await else {
                            return;
                        };
                        if read == 0 {
                            return;
                        }
                        request.extend_from_slice(&buffer[..read]);
                        if request.windows(4).any(|window| window == b"\r\n\r\n") {
                            break;
                        }
                    }
                    let text = String::from_utf8_lossy(&request);
                    let request_line = text.lines().next().unwrap_or_default();
                    let path = request_line.split_whitespace().nth(1).unwrap_or("/");
                    let body = match path {
                        "/token" => {
                            r#"{"access_token":"msa-access","refresh_token":"refresh-2","expires_in":3600}"#
                        }
                        "/user" => {
                            r#"{"Token":"xbl-token","DisplayClaims":{"xui":[{"uhs":"userhash","xid":"12345"}]}}"#
                        }
                        "/xsts" => {
                            r#"{"Token":"xsts-token","DisplayClaims":{"xui":[{"uhs":"userhash","xid":"12345"}]}}"#
                        }
                        "/login" => r#"{"access_token":"mc-access","expires_in":3600}"#,
                        "/profile" => {
                            r#"{"id":"11111111222233334444555555555555","name":"MsaPlayer"}"#
                        }
                        _ => {
                            let _ = stream
                                .write_all(
                                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                )
                                .await;
                            return;
                        }
                    };
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                });
            }
        });

        let base = format!("http://{address}");
        let network = NetworkService::new(
            Endpoints {
                msa_token_url: format!("{base}/token"),
                xbox_user_auth_url: format!("{base}/user"),
                xbox_xsts_url: format!("{base}/xsts"),
                minecraft_login_url: format!("{base}/login"),
                minecraft_profile_url: format!("{base}/profile"),
                ..Default::default()
            },
            false,
        )
        .expect("network");
        let credentials = Arc::new(MemoryCredentialStore::default());
        let key = secret_key("msa-account", AccountKind::Microsoft);
        credentials
            .set(
                &key,
                &serde_json::to_string(&MsaSecret {
                    refresh_token: "refresh-1".into(),
                })
                .expect("secret"),
            )
            .expect("store");
        let service = AuthService::new(network, credentials.clone());
        let account = AccountRecord {
            id: "msa-account".into(),
            kind: AccountKind::Microsoft,
            username: "OldName".into(),
            uuid: "11111111222233334444555555555555".into(),
            server_url: None,
            server_name: None,
            created_at: Utc::now(),
            last_used_at: None,
            skin_path: None,
        };
        let session = service
            .refresh(&account, Some("client-id"))
            .await
            .expect("refresh");
        assert_eq!(session.access_token, "mc-access");
        assert_eq!(session.username, "MsaPlayer");
        assert_eq!(session.xuid.as_deref(), Some("12345"));
        assert_eq!(session.user_type, "msa");
        assert!(session.persisted);
        assert!(session.expires_at.is_some());

        let stored: MsaSecret =
            serde_json::from_str(&credentials.get(&key).expect("get").expect("stored secret"))
                .expect("parse secret");
        assert_eq!(stored.refresh_token, "refresh-2");
    }
}
