mod credentials;
mod java;
mod lock;
mod paths;
mod process;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub use credentials::{
    CredentialError, CredentialStore, KeyringCredentialStore, MemoryCredentialStore,
};
pub use java::{ArchKind, OsKind};
pub use java::{
    JavaInstallation, JavaScanProgress, JavaScanResult, JavaSource, PlatformInfo, discover_java,
    fixed_disk_roots, inspect_java, parse_java_version_output, scan_java_candidates,
};
pub use lock::{InstanceLock, InstanceLockError};
pub use paths::{AppPaths, StorageError, normalize_local_path_input, write_atomic};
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

/// Open the native cross-platform folder picker. Returns `None` when the
/// user cancels the dialog.
pub async fn pick_directory(title: &str, start: Option<&Path>) -> Option<PathBuf> {
    let mut dialog = rfd::AsyncFileDialog::new().set_title(title);
    if let Some(start) = start.filter(|path| path.is_dir()) {
        dialog = dialog.set_directory(start);
    }
    dialog
        .pick_folder()
        .await
        .map(|handle| handle.path().to_path_buf())
}
/// Open the native cross-platform file picker. Returns `None` when the user
/// cancels the dialog.
pub async fn pick_file(title: &str, start: Option<&Path>, extensions: &[&str]) -> Option<PathBuf> {
    pick_file_with_filter(title, start, "可执行文件", extensions).await
}

/// Open the native cross-platform file picker with an explicit filter label.
pub async fn pick_file_with_filter(
    title: &str,
    start: Option<&Path>,
    filter_name: &str,
    extensions: &[&str],
) -> Option<PathBuf> {
    let mut dialog = rfd::AsyncFileDialog::new().set_title(title);
    if let Some(start) = start.filter(|path| path.is_dir()) {
        dialog = dialog.set_directory(start);
    }
    if !extensions.is_empty() {
        dialog = dialog.add_filter(filter_name, extensions);
    }
    dialog
        .pick_file()
        .await
        .map(|handle| handle.path().to_path_buf())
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
