use std::path::PathBuf;

use thiserror::Error;

pub type Result<T, E = CoreError> = std::result::Result<T, E>;

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("filesystem operation failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON processing failed: {0}")]
    Json(#[from] serde_json::Error),
    #[error("platform operation failed: {0}")]
    Platform(#[from] launcher_platform::PlatformError),
    #[error("process operation failed: {0}")]
    Process(#[from] launcher_platform::ProcessError),
    #[error("invalid URL: {0}")]
    InvalidUrl(String),
    #[error("refusing insecure remote URL: {0}")]
    InsecureUrl(String),
    #[error("unexpected HTTP status {status} for {url}: {body}")]
    HttpStatus {
        status: u16,
        url: String,
        body: String,
    },
    #[error("version {0} was not found in the Mojang manifest")]
    VersionNotFound(String),
    #[error("unsupported Minecraft metadata: {0}")]
    UnsupportedMetadata(String),
    #[error("checksum mismatch for {path}: expected {expected}, got {actual}")]
    ChecksumMismatch {
        path: PathBuf,
        expected: String,
        actual: String,
    },
    #[error("size mismatch for {path}: expected {expected} bytes, got {actual}")]
    SizeMismatch {
        path: PathBuf,
        expected: u64,
        actual: u64,
    },
    #[error("download was cancelled")]
    Cancelled,
    #[error("download failed for {url}: {message}")]
    Download { url: String, message: String },
    #[error("authentication requires sign-in again: {0}")]
    ReauthenticationRequired(String),
    #[error("authentication failed: {0}")]
    Authentication(String),
    #[error("Microsoft login requires a configured OAuth client id")]
    MissingMicrosoftClientId,
    #[error("CurseForge API Key 尚未配置，请在设置页填写")]
    MissingCurseForgeApiKey,
    #[error("unsafe archive entry: {0}")]
    UnsafeArchiveEntry(String),
    #[error("instance directory is already in use: {0}")]
    GameDirectoryLocked(PathBuf),
    #[error("no compatible Java runtime was found (required major version: {required})")]
    JavaNotFound { required: u32 },
    #[error("launch argument error: {0}")]
    LaunchArgument(String),
    #[error("background task failed: {0}")]
    Join(#[from] tokio::task::JoinError),
    #[error("operation failed: {0}")]
    Other(String),
}
