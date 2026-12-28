use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use directories::ProjectDirs;
use tempfile::NamedTempFile;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("could not determine the operating system application directories")]
    ProjectDirectoriesUnavailable,
    #[error("filesystem operation failed at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

#[derive(Debug, Clone)]
pub struct AppPaths {
    config_dir: PathBuf,
    data_dir: PathBuf,
    cache_dir: PathBuf,
}

impl AppPaths {
    pub fn discover() -> Result<Self, StorageError> {
        let project = ProjectDirs::from("dev", "VoidLauncher", "Void Launcher")
            .ok_or(StorageError::ProjectDirectoriesUnavailable)?;
        Ok(Self {
            config_dir: project.config_dir().to_path_buf(),
            data_dir: project.data_dir().to_path_buf(),
            cache_dir: project.cache_dir().to_path_buf(),
        })
    }

    pub fn from_root(root: impl AsRef<Path>) -> Self {
        let root = root.as_ref().to_path_buf();
        Self {
            config_dir: root.join("config"),
            data_dir: root.join("data"),
            cache_dir: root.join("cache"),
        }
    }

    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn cache_dir(&self) -> &Path {
        &self.cache_dir
    }

    pub fn settings_file(&self) -> PathBuf {
        self.config_dir.join("settings.json")
    }

    pub fn accounts_file(&self) -> PathBuf {
        self.config_dir.join("accounts.json")
    }

    pub fn instances_file(&self) -> PathBuf {
        self.config_dir.join("instances.json")
    }

    pub fn default_game_root(&self) -> PathBuf {
        self.data_dir.join("minecraft")
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.data_dir.join("logs")
    }

    pub fn ensure(&self) -> Result<(), StorageError> {
        for path in [
            &self.config_dir,
            &self.data_dir,
            &self.cache_dir,
            &self.logs_dir(),
        ] {
            fs::create_dir_all(path).map_err(|source| StorageError::Io {
                path: path.clone(),
                source,
            })?;
        }
        Ok(())
    }
}

/// Write bytes to a sibling temporary file, flush them, and atomically replace
/// the target where the platform supports replacement rename semantics.
pub fn write_atomic(path: impl AsRef<Path>, bytes: &[u8]) -> Result<(), StorageError> {
    let path = path.as_ref();
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|source| StorageError::Io {
        path: parent.to_path_buf(),
        source,
    })?;

    let mut temp = NamedTempFile::new_in(parent).map_err(|source| StorageError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    temp.write_all(bytes).map_err(|source| StorageError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    temp.as_file()
        .sync_all()
        .map_err(|source| StorageError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    for attempt in 0..6 {
        match temp.persist(path) {
            Ok(_) => return Ok(()),
            Err(error) => {
                let retryable = cfg!(windows)
                    && error.error.kind() == std::io::ErrorKind::PermissionDenied
                    && attempt < 5;
                let source = error.error;
                let file = error.file;
                if !retryable {
                    return Err(StorageError::Io {
                        path: path.to_path_buf(),
                        source,
                    });
                }
                temp = file;
                std::thread::sleep(Duration::from_millis(15 * (attempt + 1) as u64));
            }
        }
    }
    unreachable!("atomic write retry loop always returns")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_write_replaces_existing_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("nested").join("file.txt");
        for index in 0..20 {
            write_atomic(&path, format!("value-{index}").as_bytes()).expect("atomic write");
        }
        assert_eq!(fs::read(&path).expect("read"), b"value-19");
    }
}
