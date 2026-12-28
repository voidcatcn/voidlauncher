use std::collections::HashSet;
use std::env;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};

use crate::paths::normalize_local_path_input;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OsKind {
    Windows,
    MacOs,
    Linux,
    Other,
}

impl OsKind {
    pub fn current() -> Self {
        if cfg!(target_os = "windows") {
            Self::Windows
        } else if cfg!(target_os = "macos") {
            Self::MacOs
        } else if cfg!(target_os = "linux") {
            Self::Linux
        } else {
            Self::Other
        }
    }

    pub fn minecraft_name(self) -> &'static str {
        match self {
            Self::Windows => "windows",
            Self::MacOs => "osx",
            Self::Linux => "linux",
            Self::Other => "unknown",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArchKind {
    X86,
    X86_64,
    Arm64,
    Other,
}

impl ArchKind {
    pub fn current() -> Self {
        match env::consts::ARCH {
            "x86" => Self::X86,
            "x86_64" => Self::X86_64,
            "aarch64" => Self::Arm64,
            _ => Self::Other,
        }
    }

    pub fn java_runtime_suffix(self) -> &'static str {
        match self {
            Self::X86 => "x86",
            Self::X86_64 => "x64",
            Self::Arm64 => "arm64",
            Self::Other => "unknown",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlatformInfo {
    pub os: OsKind,
    pub arch: ArchKind,
    pub os_version: Option<String>,
    pub total_memory_bytes: u64,
}

impl PlatformInfo {
    pub fn current() -> Self {
        Self {
            os: OsKind::current(),
            arch: ArchKind::current(),
            os_version: os_version(),
            total_memory_bytes: total_memory_bytes(),
        }
    }

    /// Mojang `java-runtime` platform key.
    pub fn java_runtime_platform(&self) -> Option<String> {
        match (self.os, self.arch) {
            (OsKind::Windows, ArchKind::X86_64) => Some("windows-x64".into()),
            (OsKind::Windows, ArchKind::X86) => Some("windows-x86".into()),
            (OsKind::Windows, ArchKind::Arm64) => Some("windows-arm64".into()),
            (OsKind::MacOs, ArchKind::X86_64) => Some("mac-os".into()),
            (OsKind::MacOs, ArchKind::Arm64) => Some("mac-os-arm64".into()),
            (OsKind::Linux, ArchKind::X86_64) => Some("linux".into()),
            (OsKind::Linux, ArchKind::X86) => Some("linux-i386".into()),
            _ => None,
        }
    }

    pub fn java_executable_name(&self) -> &'static str {
        match self.os {
            OsKind::Windows => "java.exe",
            _ => "java",
        }
    }
}

pub fn os_version() -> Option<String> {
    sysinfo::System::new()
        .ok()
        .and_then(|_| sysinfo::System::os_version().ok())
}

pub fn total_memory_bytes() -> u64 {
    match sysinfo::System::new() {
        Ok(mut system) => {
            system.refresh_memory();
            system.total_memory()
        }
        Err(_) => 0,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum JavaSource {
    Explicit,
    JavaHome,
    Path,
    SystemDirectory,
    DiskScan,
    Downloaded,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JavaInstallation {
    pub path: PathBuf,
    pub major_version: Option<u32>,
    pub vendor: Option<String>,
    pub source: JavaSource,
}

impl JavaInstallation {
    pub fn matches_major(&self, required: u32) -> bool {
        self.major_version == Some(required)
    }
}

/// Discover Java executables without elevating privileges or mutating the host.
pub async fn discover_java(explicit: Option<&Path>) -> Vec<JavaInstallation> {
    let mut candidates = Vec::<(PathBuf, JavaSource)>::new();

    if let Some(path) = explicit {
        candidates.push((path.to_path_buf(), JavaSource::Explicit));
    }

    if let Some(java_home) = env::var_os("JAVA_HOME") {
        candidates.push((
            PathBuf::from(java_home)
                .join("bin")
                .join(java_executable_name()),
            JavaSource::JavaHome,
        ));
    }

    if let Ok(path) = which::which(java_executable_name()) {
        candidates.push((path, JavaSource::Path));
    }

    for path in system_java_candidates() {
        candidates.push((path, JavaSource::SystemDirectory));
    }

    let mut seen = HashSet::new();
    let mut installations = Vec::new();
    for (path, source) in candidates {
        let normalized = std::fs::canonicalize(&path).unwrap_or(path);
        if !normalized.is_file() || !seen.insert(normalized.clone()) {
            continue;
        }
        if let Some(mut installation) = inspect_java(normalized, source).await {
            installation.path = dedup_path(&installation.path);
            installations.push(installation);
        }
    }

    installations.sort_by(|a, b| {
        b.major_version
            .cmp(&a.major_version)
            .then_with(|| a.path.cmp(&b.path))
    });
    installations
}

#[derive(Debug, Clone)]
pub struct JavaScanProgress {
    pub root: PathBuf,
    pub current: PathBuf,
    pub scanned_directories: u64,
    pub candidate_count: usize,
}

#[derive(Debug, Clone, Default)]
pub struct JavaScanResult {
    pub candidates: Vec<PathBuf>,
    pub scanned_directories: u64,
    pub cancelled: bool,
}

/// Enumerate local fixed-disk roots without including removable media.
pub fn fixed_disk_roots() -> Vec<PathBuf> {
    #[cfg(windows)]
    {
        let mut roots = Vec::new();
        if let Ok(disks) = sysinfo::Disks::new_with_refreshed_list() {
            for disk in &disks {
                if disk.is_removable() || disk.total_space() == 0 {
                    continue;
                }
                let mount_point = disk.mount_point().to_path_buf();
                if mount_point.is_dir() {
                    roots.push(mount_point);
                }
            }
        }
        if roots.is_empty() {
            for letter in b'C'..=b'Z' {
                let root = PathBuf::from(format!("{}:\\", letter as char));
                if root.is_dir() {
                    roots.push(root);
                }
            }
        }
        roots.sort();
        roots.dedup();
        roots
    }

    #[cfg(not(windows))]
    {
        vec![PathBuf::from("/")]
    }
}

/// Walk all configured roots and collect plausible Java executables.
///
/// The walker does not follow symlinks or Windows reparse points, skips
/// virtual filesystems and noisy dependency directories, and reports
/// cancellation through the returned flag.
pub fn scan_java_candidates(
    roots: &[PathBuf],
    cancel: &AtomicBool,
    mut progress: impl FnMut(JavaScanProgress),
) -> JavaScanResult {
    let executable_name = java_executable_name();
    let executable_name = executable_name.to_string_lossy();
    let mut result = JavaScanResult::default();
    let mut candidates = Vec::new();
    let mut stack = Vec::<(PathBuf, u16)>::new();

    for root in roots {
        if cancel.load(Ordering::Relaxed) {
            result.cancelled = true;
            break;
        }
        stack.push((root.clone(), 0));
    }

    while let Some((directory, depth)) = stack.pop() {
        if cancel.load(Ordering::Relaxed) {
            result.cancelled = true;
            break;
        }
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        result.scanned_directories += 1;
        if result.scanned_directories == 1 || result.scanned_directories % 256 == 0 {
            progress(JavaScanProgress {
                root: roots.first().cloned().unwrap_or_default(),
                current: directory.clone(),
                scanned_directories: result.scanned_directories,
                candidate_count: candidates.len(),
            });
        }

        for entry in entries.flatten() {
            if cancel.load(Ordering::Relaxed) {
                result.cancelled = true;
                break;
            }
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if file_type.is_file() {
                let parent_is_bin = path
                    .parent()
                    .and_then(Path::file_name)
                    .and_then(|parent| parent.to_str())
                    .is_some_and(|parent| parent.eq_ignore_ascii_case("bin"));
                if parent_is_bin && name.eq_ignore_ascii_case(&executable_name) {
                    candidates.push(dedup_path(&path));
                }
                continue;
            }
            if !file_type.is_dir()
                || depth >= 32
                || should_skip_scan_directory(&path, &name)
                || is_reparse_point(&entry)
            {
                continue;
            }
            stack.push((path, depth + 1));
        }
    }

    let mut seen = HashSet::new();
    candidates.retain(|path| seen.insert(path.clone()));
    candidates.sort();
    result.candidates = candidates;
    result
}

fn should_skip_scan_directory(_path: &Path, name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let noisy = matches!(
        lower.as_str(),
        "node_modules" | ".git" | "$recycle.bin" | "system volume information" | "winsxs"
    );
    #[cfg(not(windows))]
    {
        noisy || matches!(_path.to_str(), Some("/proc" | "/sys" | "/dev" | "/run"))
    }
    #[cfg(windows)]
    {
        noisy
    }
}

fn is_reparse_point(entry: &std::fs::DirEntry) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        entry
            .metadata()
            .map(|metadata| metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0)
            .unwrap_or(true)
    }
    #[cfg(not(windows))]
    {
        entry
            .file_type()
            .map(|file_type| file_type.is_symlink())
            .unwrap_or(true)
    }
}

fn dedup_path(path: &Path) -> PathBuf {
    let normalized = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    PathBuf::from(normalize_local_path_input(&normalized.to_string_lossy()))
}

pub async fn inspect_java(path: PathBuf, source: JavaSource) -> Option<JavaInstallation> {
    if !path.is_file() {
        return None;
    }

    let output = tokio::process::Command::new(&path)
        .arg("-version")
        .output()
        .await
        .ok()?;
    let mut text = String::from_utf8_lossy(&output.stderr).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stdout));
    let (vendor, major_version) = parse_java_version_output(&text);
    Some(JavaInstallation {
        path,
        major_version,
        vendor,
        source,
    })
}

pub fn parse_java_version_output(output: &str) -> (Option<String>, Option<u32>) {
    let first_line = output.lines().next().unwrap_or_default();
    let vendor = first_line
        .find(" version ")
        .map(|index| first_line[..index].trim().to_owned())
        .filter(|value| !value.is_empty());

    let version = output.lines().find_map(|line| {
        line.find("version \"").map(|index| {
            let rest = &line[index + "version \"".len()..];
            rest.split('"').next().unwrap_or_default()
        })
    });

    let major = version.and_then(|version| {
        let mut parts = version.split('.');
        let first = parts
            .next()?
            .chars()
            .take_while(char::is_ascii_digit)
            .collect::<String>();
        if first == "1" {
            parts
                .next()?
                .chars()
                .take_while(char::is_ascii_digit)
                .collect::<String>()
                .parse::<u32>()
                .ok()
        } else {
            first.parse::<u32>().ok()
        }
    });

    (vendor, major)
}

fn java_executable_name() -> OsString {
    if cfg!(target_os = "windows") {
        OsString::from("java.exe")
    } else {
        OsString::from("java")
    }
}

fn system_java_candidates() -> Vec<PathBuf> {
    let mut roots = Vec::<PathBuf>::new();

    #[cfg(target_os = "windows")]
    {
        for variable in ["ProgramFiles", "ProgramFiles(x86)"] {
            if let Some(root) = env::var_os(variable) {
                let root = PathBuf::from(root);
                roots.push(root.join("Java"));
                roots.push(root.join("Eclipse Adoptium"));
                roots.push(root.join("Microsoft"));
                roots.push(root.join("Amazon Corretto"));
                roots.push(root.join("Zulu"));
            }
        }
        if let Some(local) = env::var_os("LOCALAPPDATA") {
            roots.push(
                PathBuf::from(local)
                    .join("Programs")
                    .join("Eclipse Adoptium"),
            );
        }
        if let Some(home) = env::var_os("USERPROFILE") {
            roots.push(PathBuf::from(home).join(".jdks"));
        }
    }

    #[cfg(target_os = "macos")]
    {
        roots.push(PathBuf::from("/Library/Java/JavaVirtualMachines"));
        roots.push(PathBuf::from("/System/Library/Java/JavaVirtualMachines"));
        if let Some(home) = env::var_os("HOME") {
            roots.push(PathBuf::from(home).join("Library/Java/JavaVirtualMachines"));
        }
    }

    #[cfg(target_os = "linux")]
    {
        roots.push(PathBuf::from("/usr/lib/jvm"));
        roots.push(PathBuf::from("/usr/java"));
        roots.push(PathBuf::from("/opt"));
        if let Some(home) = env::var_os("HOME") {
            roots.push(PathBuf::from(home).join(".sdkman/candidates/java"));
        }
    }

    let mut candidates = Vec::new();
    for root in roots {
        collect_java_from_root(&root, &mut candidates, 0);
    }
    candidates
}

fn collect_java_from_root(root: &Path, output: &mut Vec<PathBuf>, depth: u8) {
    if depth > 3 || !root.is_dir() {
        return;
    }

    #[cfg(target_os = "macos")]
    {
        let mac_java = root.join("Contents/Home/bin/java");
        if mac_java.is_file() {
            output.push(mac_java);
        }
    }

    let direct = root.join("bin").join(java_executable_name());
    if direct.is_file() {
        output.push(direct);
    }

    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_java_from_root(&path, output, depth + 1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_modern_and_legacy_java_versions() {
        let (vendor, major) = parse_java_version_output(
            "openjdk version \"25.0.5\" 2026-10-20\nOpenJDK Runtime Environment",
        );
        assert_eq!(vendor.as_deref(), Some("openjdk"));
        assert_eq!(major, Some(25));

        let (_, major) = parse_java_version_output("java version \"1.8.0_51\"");
        assert_eq!(major, Some(8));
    }

    #[test]
    fn maps_runtime_platforms() {
        let info = PlatformInfo {
            os: OsKind::MacOs,
            arch: ArchKind::Arm64,
            os_version: None,
            total_memory_bytes: 0,
        };
        assert_eq!(
            info.java_runtime_platform().as_deref(),
            Some("mac-os-arm64")
        );
    }

    #[test]
    fn scans_bin_java_and_skips_dependency_directories() {
        let temp = tempfile::tempdir().expect("tempdir");
        let executable = if cfg!(windows) { "java.exe" } else { "java" };
        let valid = temp.path().join("jdk-21/bin").join(executable);
        std::fs::create_dir_all(valid.parent().expect("parent")).expect("jdk bin");
        std::fs::write(&valid, b"stub").expect("java stub");
        let skipped = temp.path().join("node_modules/pkg/bin").join(executable);
        std::fs::create_dir_all(skipped.parent().expect("parent")).expect("node bin");
        std::fs::write(&skipped, b"stub").expect("skipped java stub");
        let not_bin = temp.path().join("docs").join(executable);
        std::fs::create_dir_all(not_bin.parent().expect("parent")).expect("docs");
        std::fs::write(&not_bin, b"stub").expect("not-bin java stub");

        let result = scan_java_candidates(
            &[temp.path().to_path_buf()],
            &AtomicBool::new(false),
            |_| {},
        );
        assert!(!result.cancelled);
        assert_eq!(result.candidates, vec![dedup_path(&valid)]);
        assert!(result.scanned_directories > 0);
    }

    #[test]
    fn scan_java_candidates_honors_cancellation() {
        let temp = tempfile::tempdir().expect("tempdir");
        let result =
            scan_java_candidates(&[temp.path().to_path_buf()], &AtomicBool::new(true), |_| {});
        assert!(result.cancelled);
        assert!(result.candidates.is_empty());
    }
}
