mod credentials;
mod java;
mod lock;
mod paths;
mod process;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub use credentials::{
    CredentialError, CredentialStore, KeyringCredentialStore, MemoryCredentialStore,
};
pub use java::{ArchKind, OsKind};
pub use java::{
    JavaInstallation, JavaSource, PlatformInfo, discover_java, inspect_java,
    parse_java_version_output,
};
pub use lock::{InstanceLock, InstanceLockError};
pub use paths::{AppPaths, StorageError, write_atomic};
pub use process::{ManagedProcess, ProcessControl};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProcessOutput {
    Piped,
    Null,
    CombinedFile(PathBuf),
}

#[derive(Debug, Clone)]
pub struct SpawnRequest {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub working_directory: PathBuf,
    pub env: BTreeMap<OsString, OsString>,
    pub output: ProcessOutput,
}

#[derive(Debug, Error)]
pub enum ProcessError {
    #[error("failed to spawn process: {source}")]
    Spawn {
        #[source]
        source: std::io::Error,
    },
    #[error("failed while waiting for process: {source}")]
    Wait {
        #[source]
        source: std::io::Error,
    },
    #[error("failed to terminate process tree: {source}")]
    Terminate {
        #[source]
        source: std::io::Error,
    },
}

/// Open an HTTPS URL in the user's default browser.
pub fn open_url(url: &str) -> Result<(), PlatformError> {
    open::that(url).map_err(|source| PlatformError::OpenUrl { source })
}

#[derive(Debug, Error)]
pub enum PlatformError {
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error("failed to open URL in browser: {source}")]
    OpenUrl {
        #[source]
        source: std::io::Error,
    },
}
