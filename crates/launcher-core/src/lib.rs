pub mod auth;
pub mod content;
pub mod curseforge;
pub mod discovery;
pub mod download;
pub mod error;
pub mod extensions;
pub mod install;
pub mod java_runtime;
pub mod launch;
pub mod loader;
pub mod model;
pub mod modrinth;
pub mod network;
pub mod optifine;
pub mod rules;
pub mod services;
pub mod shader_loader;
pub mod skin;
pub mod storage;

pub use auth::{
    AuthService, AuthSession, DEFAULT_MICROSOFT_CLIENT_ID, effective_microsoft_client_id,
    offline_uuid,
};
pub use content::{
    CURSEFORGE_API_KEY_ENTRY, ContentInstallOutcome, ContentInstallRequest, ContentKind,
    ContentProject, ContentSearchMode, ContentSearchResult, ContentSource, InstalledModRecord,
    InstalledModpackRecord, merge_content_results,
};
pub use curseforge::CurseForgeService;
pub use discovery::{LocalLoader, LocalVersion, discover_local_versions};
pub use download::{
    DownloadControl, DownloadEvent, DownloadManager, DownloadOptions, DownloadProgress,
    DownloadRequest, DownloadSummary,
};
pub use error::{CoreError, Result};
pub use extensions::{ArtifactSource, AuthProvider, JavaProvider, LaunchHook, VersionResolver};
pub use install::{ContentLayout, InstallRequest, InstalledVersion, Installer};
pub use java_runtime::{DownloadedJava, JavaDownloadEvent, JavaDownloadSource, JavaDownloader};
pub use launch::{
    GameStatus, LaunchOptions, LaunchPlan, LaunchService, RunningGame, read_log_tail,
    split_arguments,
};
pub use loader::{
    InstalledLoader, LoaderInstallRequest, LoaderInstaller, LoaderKind, LoaderVersion,
};
pub use model::*;
pub use modrinth::{
    ModrinthService, normalize_modrinth_loader, resolve_instance_minecraft_version,
};
pub use network::{Endpoints, NetworkService};
pub use optifine::download_optifine_jar;
pub use services::LauncherServices;
pub use shader_loader::{
    DetectedShaderLoader, ShaderLoaderInspection, ShaderLoaderRequirement, inspect_shader_loader,
    required_shader_loader,
};
pub use storage::{
    AccountKind, AccountRecord, AccountsFile, GameDirectoryMode, InstanceRecord, InstanceSource,
    InstancesFile, LauncherSettings, ThemePreference, load_accounts, load_instances, load_settings,
    save_accounts, save_instances, save_settings,
};
