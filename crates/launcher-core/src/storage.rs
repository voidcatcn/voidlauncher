use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use launcher_platform::{AppPaths, PlatformInfo};
use serde::{Deserialize, Serialize};

use crate::error::{CoreError, Result};

pub const CURRENT_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ThemePreference {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LauncherSettings {
    pub schema_version: u32,
    pub download_concurrency: usize,
    pub use_bmclapi: bool,
    pub default_java_path: Option<PathBuf>,
    pub default_min_memory_mb: u32,
    pub default_max_memory_mb: u32,
    pub language: String,
    pub theme: ThemePreference,
    pub msa_client_id: Option<String>,
    #[serde(default)]
    pub minecraft_root: Option<PathBuf>,
    #[serde(default)]
    pub onboarding_completed: bool,
    #[serde(default)]
    pub last_local_scan_root: Option<PathBuf>,
}

impl Default for LauncherSettings {
    fn default() -> Self {
        Self {
            schema_version: CURRENT_SCHEMA_VERSION,
            download_concurrency: 8,
            use_bmclapi: false,
            default_java_path: None,
            default_min_memory_mb: 512,
            default_max_memory_mb: 2048,
            language: "zh-CN".into(),
            theme: ThemePreference::System,
            msa_client_id: None,
            minecraft_root: None,
            onboarding_completed: false,
            last_local_scan_root: None,
        }
    }
}

impl LauncherSettings {
    pub fn default_for(platform: &PlatformInfo) -> Self {
        let mut settings = Self::default();
        if platform.total_memory_bytes > 0 {
            let quarter_mb = (platform.total_memory_bytes / 4 / (1024 * 1024)) as u32;
            settings.default_max_memory_mb = quarter_mb.clamp(1024, 4096);
            settings.default_min_memory_mb = 512.min(settings.default_max_memory_mb);
        }
        settings
    }

    pub fn effective_minecraft_root(&self, paths: &AppPaths) -> PathBuf {
        self.minecraft_root
            .clone()
            .unwrap_or_else(|| paths.default_game_root())
    }
}

pub fn load_settings(path: impl AsRef<Path>, platform: &PlatformInfo) -> Result<LauncherSettings> {
    let path = path.as_ref();
    if !path.exists() {
        return Ok(LauncherSettings::default_for(platform));
    }
    let bytes = std::fs::read(path)?;
    let value: serde_json::Value = serde_json::from_slice(&bytes)?;
    let schema = value
        .get("schema_version")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0) as u32;
    if schema == 0 || schema > CURRENT_SCHEMA_VERSION {
        return Err(CoreError::Other(format!(
            "unsupported settings schema version {schema}"
        )));
    }
    let settings: LauncherSettings = serde_json::from_value(value)?;
    Ok(settings)
}

pub fn save_settings(path: impl AsRef<Path>, settings: &LauncherSettings) -> Result<()> {
    write_json_atomic(path, settings)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountKind {
    Microsoft,
    Offline,
    Yggdrasil,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountRecord {
    pub id: String,
    pub kind: AccountKind,
    pub username: String,
    pub uuid: String,
    #[serde(default)]
    pub server_url: Option<String>,
    #[serde(default)]
    pub server_name: Option<String>,
    pub created_at: DateTime<Utc>,
    #[serde(default)]
    pub last_used_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub skin_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountsFile {
    pub schema_version: u32,
    #[serde(default)]
    pub active_account_id: Option<String>,
    #[serde(default)]
    pub accounts: Vec<AccountRecord>,
}

impl Default for AccountsFile {
    fn default() -> Self {
        Self {
            schema_version: CURRENT_SCHEMA_VERSION,
            active_account_id: None,
            accounts: Vec::new(),
        }
    }
}

impl AccountsFile {
    pub fn active(&self) -> Option<&AccountRecord> {
        let id = self.active_account_id.as_deref()?;
        self.accounts.iter().find(|account| account.id == id)
    }

    pub fn upsert(&mut self, account: AccountRecord) {
        if let Some(existing) = self.accounts.iter_mut().find(|item| item.id == account.id) {
            *existing = account;
        } else {
            self.accounts.push(account);
        }
    }

    pub fn set_active(&mut self, account_id: &str) -> bool {
        if self.accounts.iter().any(|account| account.id == account_id) {
            self.active_account_id = Some(account_id.to_owned());
            true
        } else {
            false
        }
    }

    pub fn remove(&mut self, account_id: &str) -> bool {
        let before = self.accounts.len();
        self.accounts.retain(|account| account.id != account_id);
        let removed = self.accounts.len() != before;
        if removed && self.active_account_id.as_deref() == Some(account_id) {
            self.active_account_id = self.accounts.first().map(|account| account.id.clone());
        }
        removed
    }
}

pub fn load_accounts(path: impl AsRef<Path>) -> Result<AccountsFile> {
    load_optional_json(path, AccountsFile::default)
}

pub fn save_accounts(path: impl AsRef<Path>, accounts: &AccountsFile) -> Result<()> {
    write_json_atomic(path, accounts)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GameDirectoryMode {
    Isolated,
    Shared,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum InstanceSource {
    #[default]
    Managed,
    Local,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstanceRecord {
    pub id: String,
    pub name: String,
    pub version_id: String,
    #[serde(default)]
    pub minecraft_version: Option<String>,
    pub mode: GameDirectoryMode,
    pub game_dir: PathBuf,
    pub content_root: PathBuf,
    #[serde(default)]
    pub java_path: Option<PathBuf>,
    #[serde(default)]
    pub min_memory_mb: Option<u32>,
    #[serde(default)]
    pub max_memory_mb: Option<u32>,
    #[serde(default)]
    pub jvm_args: Vec<String>,
    pub created_at: DateTime<Utc>,
    #[serde(default)]
    pub last_played_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub source: InstanceSource,
    #[serde(default)]
    pub loader: Option<String>,
    #[serde(default)]
    pub favorite: bool,
    #[serde(default)]
    pub skip_shader_loader_check: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstancesFile {
    pub schema_version: u32,
    #[serde(default)]
    pub instances: Vec<InstanceRecord>,
}

impl Default for InstancesFile {
    fn default() -> Self {
        Self {
            schema_version: CURRENT_SCHEMA_VERSION,
            instances: Vec::new(),
        }
    }
}

impl InstancesFile {
    pub fn get(&self, id: &str) -> Option<&InstanceRecord> {
        self.instances.iter().find(|instance| instance.id == id)
    }

    pub fn upsert(&mut self, instance: InstanceRecord) {
        if let Some(existing) = self
            .instances
            .iter_mut()
            .find(|item| item.id == instance.id)
        {
            *existing = instance;
        } else {
            self.instances.push(instance);
        }
    }

    pub fn remove(&mut self, id: &str) -> Option<InstanceRecord> {
        let index = self
            .instances
            .iter()
            .position(|instance| instance.id == id)?;
        Some(self.instances.remove(index))
    }
}

pub fn load_instances(path: impl AsRef<Path>) -> Result<InstancesFile> {
    load_optional_json(path, InstancesFile::default)
}

pub fn save_instances(path: impl AsRef<Path>, instances: &InstancesFile) -> Result<()> {
    write_json_atomic(path, instances)
}

fn load_optional_json<T: for<'de> Deserialize<'de>>(
    path: impl AsRef<Path>,
    default: impl FnOnce() -> T,
) -> Result<T> {
    let path = path.as_ref();
    if !path.exists() {
        return Ok(default());
    }
    let bytes = std::fs::read(path)?;
    Ok(serde_json::from_slice(&bytes)?)
}

fn write_json_atomic<T: Serialize>(path: impl AsRef<Path>, value: &T) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(value)?;
    launcher_platform::write_atomic(path, &bytes)
        .map_err(launcher_platform::PlatformError::from)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_settings_without_oobe_fields_require_first_run_setup() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("settings.json");
        std::fs::write(
            &path,
            r#"{
                "schema_version": 1,
                "download_concurrency": 8,
                "use_bmclapi": false,
                "default_java_path": null,
                "default_min_memory_mb": 512,
                "default_max_memory_mb": 2048,
                "language": "zh-CN",
                "theme": "system",
                "msa_client_id": null
            }"#,
        )
        .expect("write legacy settings");
        let platform = PlatformInfo {
            os: launcher_platform::OsKind::Linux,
            arch: launcher_platform::ArchKind::X86_64,
            os_version: None,
            total_memory_bytes: 0,
        };
        let loaded = load_settings(&path, &platform).expect("load legacy settings");
        assert!(loaded.minecraft_root.is_none());
        assert!(!loaded.onboarding_completed);
        assert!(loaded.last_local_scan_root.is_none());
    }
    #[test]
    fn settings_round_trip_and_accounts_follow_active_rules() {
        let dir = tempfile::tempdir().expect("tempdir");
        let settings_path = dir.path().join("settings.json");
        let platform = PlatformInfo {
            os: launcher_platform::OsKind::Linux,
            arch: launcher_platform::ArchKind::X86_64,
            os_version: None,
            total_memory_bytes: 8 * 1024 * 1024 * 1024,
        };
        let mut settings = LauncherSettings::default_for(&platform);
        assert_eq!(settings.default_max_memory_mb, 2048);
        settings.download_concurrency = 12;
        settings.minecraft_root = Some(dir.path().join("custom-minecraft"));
        settings.onboarding_completed = true;
        settings.last_local_scan_root = settings.minecraft_root.clone();
        save_settings(&settings_path, &settings).expect("save");
        let loaded = load_settings(&settings_path, &platform).expect("load");
        assert_eq!(loaded.download_concurrency, 12);
        assert_eq!(loaded.minecraft_root, settings.minecraft_root);
        assert!(loaded.onboarding_completed);
        assert_eq!(loaded.last_local_scan_root, settings.last_local_scan_root);

        let mut accounts = AccountsFile::default();
        let account = AccountRecord {
            id: "one".into(),
            kind: AccountKind::Offline,
            username: "Player".into(),
            uuid: "00000000-0000-0000-0000-000000000000".into(),
            server_url: None,
            server_name: None,
            created_at: Utc::now(),
            last_used_at: None,
            skin_path: None,
        };
        accounts.upsert(account);
        assert!(accounts.set_active("one"));
        assert!(accounts.active().is_some());
        assert!(accounts.remove("one"));
        assert!(accounts.active().is_none());
    }

    #[test]
    fn instances_default_favorite_and_round_trip() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("instances.json");
        std::fs::write(
            &path,
            r#"{"schema_version":1,"instances":[{"id":"local","name":"Test","version_id":"1.20.1","mode":"shared","game_dir":"C:/mc","content_root":"C:/mc","created_at":"2026-01-01T00:00:00Z"}]}"#,
        )
        .expect("write legacy instances");
        let mut instances = load_instances(&path).expect("load legacy instances");
        assert!(!instances.instances[0].favorite);
        assert!(!instances.instances[0].skip_shader_loader_check);

        instances.instances[0].favorite = true;
        instances.instances[0].skip_shader_loader_check = true;
        save_instances(&path, &instances).expect("save favorite");
        let reloaded = load_instances(&path).expect("reload instances");
        assert!(reloaded.instances[0].favorite);
        assert!(reloaded.instances[0].skip_shader_loader_check);
    }
}
