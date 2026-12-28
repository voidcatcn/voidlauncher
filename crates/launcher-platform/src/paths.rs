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

/// Normalize user-entered local directory text without touching the filesystem.
///
/// Windows accepts both slash styles, and full-width punctuation is easy to
/// produce when a Chinese IME is active. Returning one native representation
/// keeps validation, display and persisted settings consistent.
pub fn normalize_local_path_input(raw: &str) -> String {
    let cleaned = raw
        .trim()
        .trim_matches('"')
        .trim_matches('\'')
        .trim()
        .chars()
        .filter(|character| {
            !matches!(
                character,
                '\u{200b}' | '\u{200c}' | '\u{200d}' | '\u{2060}' | '\u{feff}'
            )
        })
        .collect::<String>();
    let cleaned = cleaned
        .trim()
        .trim_matches('"')
        .trim_matches('\'')
        .trim()
        .to_owned();

    #[cfg(target_os = "windows")]
    {
        let mut windows_path = cleaned
            .chars()
            .map(|character| match character {
                '\u{3000}' => ' ',
                '\u{3002}' => '.',
                '\u{ff01}'..='\u{ff5e}' => {
                    char::from_u32(character as u32 - 0xfee0).unwrap_or(character)
                }
                _ => character,
            })
            .collect::<String>()
            .replace('/', "\\");
        if windows_path.starts_with(r"\\?\UNC\") {
            windows_path = format!(r"\\{}", &windows_path[8..]);
        } else if windows_path.starts_with(r"\\?\")
            && windows_path
                .as_bytes()
                .get(4)
                .is_some_and(|byte| byte.is_ascii_alphabetic())
            && windows_path.as_bytes().get(5) == Some(&b':')
        {
            windows_path = windows_path[4..].to_owned();
        }
        if windows_path.as_bytes().first() == Some(&b'\\')
            && windows_path.as_bytes().get(2) == Some(&b':')
            && windows_path
                .as_bytes()
                .get(1)
                .is_some_and(|byte| byte.is_ascii_alphabetic())
        {
            windows_path.remove(0);
        }
        if windows_path.len() >= 2
            && windows_path.as_bytes()[1] == b':'
            && windows_path.as_bytes()[0].is_ascii_lowercase()
        {
            let drive = (windows_path.as_bytes()[0] as char).to_ascii_uppercase();
            windows_path.replace_range(0..1, &drive.to_string());
        }
        windows_path
    }

    #[cfg(not(target_os = "windows"))]
    {
        cleaned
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

    #[test]
    fn normalizes_windows_forward_slashes_and_full_width_path_input() {
        let raw = "  \"ｄ：／ａｌｉ／。minecraft\"\u{200b}  ";
        let normalized = normalize_local_path_input(raw);
        #[cfg(target_os = "windows")]
        assert_eq!(normalized, r"D:\ali\.minecraft");
        #[cfg(not(target_os = "windows"))]
        assert_eq!(normalized, "ｄ：／ａｌｉ／。minecraft");
    }

    #[test]
    fn keeps_normalized_native_path_unchanged() {
        let raw = "  'D:\\Ali\\.minecraft'  ";
        assert_eq!(normalize_local_path_input(raw), r"D:\Ali\.minecraft");
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn strips_windows_verbatim_prefix() {
        assert_eq!(
            normalize_local_path_input(r"\\?\C:\Program Files\Java\jdk-25\bin\java.exe"),
            r"C:\Program Files\Java\jdk-25\bin\java.exe"
        );
        assert_eq!(
            normalize_local_path_input(r"\\?\UNC\server\share\java.exe"),
            r"\\server\share\java.exe"
        );
    }
}
