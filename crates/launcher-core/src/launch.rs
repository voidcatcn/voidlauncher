use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::ExitStatus;

use chrono::Utc;
use launcher_platform::{
    InstanceLock, ManagedProcess, OsKind, PlatformInfo, ProcessControl, ProcessOutput,
    SpawnRequest, discover_java,
};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::auth::AuthSession;
use crate::error::{CoreError, Result};
use crate::install::{ContentLayout, InstalledVersion, classpath_library_paths};
use crate::model::*;
use crate::rules::{RuleContext, default_features};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LaunchOptions {
    pub java_path: Option<PathBuf>,
    pub min_memory_mb: u32,
    pub max_memory_mb: u32,
    pub jvm_args: Vec<String>,
    pub resolution: Option<(u32, u32)>,
    pub fullscreen: bool,
    pub quick_play_multiplayer: Option<String>,
    pub launcher_name: String,
    pub launcher_version: String,
}

impl Default for LaunchOptions {
    fn default() -> Self {
        Self {
            java_path: None,
            min_memory_mb: 512,
            max_memory_mb: 2048,
            jvm_args: Vec::new(),
            resolution: None,
            fullscreen: false,
            quick_play_multiplayer: None,
            launcher_name: "Void Launcher".into(),
            launcher_version: env!("CARGO_PKG_VERSION").into(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct LaunchPlan {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub redacted_args: Vec<String>,
    pub working_directory: PathBuf,
    pub log_file: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GameStatus {
    Running,
    Exited { code: Option<i32>, success: bool },
    Failed(String),
}

pub struct RunningGame {
    pub pid: Option<u32>,
    pub version_id: String,
    pub log_file: PathBuf,
    control: ProcessControl,
    status: watch::Receiver<GameStatus>,
    _lock: Option<InstanceLock>,
}

impl std::fmt::Debug for RunningGame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunningGame")
            .field("pid", &self.pid)
            .field("version_id", &self.version_id)
            .field("log_file", &self.log_file)
            .finish()
    }
}

impl RunningGame {
    pub fn status(&self) -> GameStatus {
        self.status.borrow().clone()
    }

    pub fn subscribe(&self) -> watch::Receiver<GameStatus> {
        self.status.clone()
    }

    pub fn stop(&self) -> Result<()> {
        self.control.terminate().map_err(CoreError::Io)
    }
}

#[derive(Debug, Clone)]
pub struct LaunchService {
    platform: PlatformInfo,
}

impl LaunchService {
    pub fn new(platform: PlatformInfo) -> Self {
        Self { platform }
    }

    pub fn current() -> Self {
        Self::new(PlatformInfo::current())
    }

    pub fn platform(&self) -> &PlatformInfo {
        &self.platform
    }

    pub fn load_installed(layout: &ContentLayout, version_id: &str) -> Result<InstalledVersion> {
        let bytes = std::fs::read(layout.installation_marker(version_id))?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    pub fn load_installed_metadata(
        layout: &ContentLayout,
        version_id: &str,
    ) -> Result<VersionMetadata> {
        let bytes = std::fs::read(layout.version_json(version_id))?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    pub async fn resolve_java(
        &self,
        options: &LaunchOptions,
        managed_java: Option<&Path>,
        required_major: u32,
    ) -> Result<PathBuf> {
        if let Some(explicit) = &options.java_path {
            if !explicit.is_file() {
                return Err(CoreError::LaunchArgument(format!(
                    "指定的 Java 不存在：{}",
                    explicit.display()
                )));
            }
            return Ok(explicit.clone());
        }
        if let Some(managed) = managed_java {
            if managed.is_file() {
                return Ok(managed.to_path_buf());
            }
        }

        let installations = discover_java(None).await;
        installations
            .iter()
            .find(|installation| installation.major_version == Some(required_major))
            .map(|installation| installation.path.clone())
            .ok_or(CoreError::JavaNotFound {
                required: required_major,
            })
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn launch(
        &self,
        metadata: &VersionMetadata,
        layout: &ContentLayout,
        session: &AuthSession,
        options: &LaunchOptions,
        managed_java: Option<&Path>,
        authlib_injector: Option<&Path>,
    ) -> Result<RunningGame> {
        std::fs::create_dir_all(layout.game_dir())?;
        let lock_path = layout.game_dir().join(".void-launcher.lock");
        let lock = InstanceLock::try_acquire(&lock_path).map_err(|error| match error {
            launcher_platform::InstanceLockError::AlreadyLocked { .. } => {
                CoreError::GameDirectoryLocked(layout.game_dir().to_path_buf())
            }
            launcher_platform::InstanceLockError::Io { source, .. } => CoreError::Io(source),
        })?;

        resolve_authlib_injector(layout, session, authlib_injector)?;
        let java = self
            .resolve_java(options, managed_java, metadata.required_java_major())
            .await?;
        if !layout.client_jar(&metadata.id).is_file() {
            return Err(CoreError::LaunchArgument(format!(
                "客户端 JAR 不存在，请先安装版本：{}",
                layout.client_jar(&metadata.id).display()
            )));
        }
        if !layout.natives_dir(&metadata.id).is_dir() {
            return Err(CoreError::LaunchArgument(format!(
                "natives 目录不存在，请重新安装版本：{}",
                layout.natives_dir(&metadata.id).display()
            )));
        }

        let log_file = new_log_file(layout.game_dir());
        let plan = build_launch_plan(
            metadata,
            layout,
            session,
            options,
            &java,
            &self.platform,
            authlib_injector,
            log_file.clone(),
        )?;
        tracing::info!(
            version = %metadata.id,
            java = %plan.program.display(),
            args = ?plan.redacted_args,
            "launching Minecraft"
        );

        let mut process = ManagedProcess::spawn(SpawnRequest {
            program: plan.program,
            args: plan.args.into_iter().map(Into::into).collect(),
            working_directory: plan.working_directory,
            env: BTreeMap::new(),
            output: ProcessOutput::CombinedFile(plan.log_file.clone()),
        })?;
        let pid = process.id();
        let control = process.control();
        let (status_tx, status_rx) = watch::channel(GameStatus::Running);
        tokio::spawn(async move {
            let status = match process.wait().await {
                Ok(exit) => game_status_from_exit(exit),
                Err(error) => GameStatus::Failed(error.to_string()),
            };
            let _ = status_tx.send(status);
        });

        Ok(RunningGame {
            pid,
            version_id: metadata.id.clone(),
            log_file: plan.log_file,
            control,
            status: status_rx,
            _lock: Some(lock),
        })
    }
}

fn game_status_from_exit(status: ExitStatus) -> GameStatus {
    GameStatus::Exited {
        code: status.code(),
        success: status.success(),
    }
}

fn resolve_authlib_injector(
    layout: &ContentLayout,
    session: &AuthSession,
    provided: Option<&Path>,
) -> Result<Option<PathBuf>> {
    if session.authlib_server.is_none() {
        return Ok(None);
    }
    let candidate = provided
        .map(Path::to_path_buf)
        .unwrap_or_else(|| layout.authlib_injector_jar());
    if !candidate.is_file() {
        return Err(CoreError::LaunchArgument(format!(
            "Yggdrasil 启动需要 authlib-injector：{}",
            candidate.display()
        )));
    }
    Ok(Some(candidate))
}

fn new_log_file(game_dir: &Path) -> PathBuf {
    let logs = game_dir.join("logs");
    let _ = std::fs::create_dir_all(&logs);
    let timestamp = Utc::now().format("%Y%m%d-%H%M%S");
    let mut suffix = [0u8; 2];
    use rand::RngCore as _;
    rand::rngs::OsRng.fill_bytes(&mut suffix);
    logs.join(format!(
        "void-launcher-{timestamp}-{:02x}{:02x}.log",
        suffix[0], suffix[1]
    ))
}

#[allow(clippy::too_many_arguments)]
pub fn build_launch_plan(
    metadata: &VersionMetadata,
    layout: &ContentLayout,
    session: &AuthSession,
    options: &LaunchOptions,
    java: &Path,
    platform: &PlatformInfo,
    authlib_injector: Option<&Path>,
    log_file: PathBuf,
) -> Result<LaunchPlan> {
    validate_memory(options, platform)?;
    let mut features = default_features();
    if let Some((width, height)) = options.resolution {
        if width == 0 || height == 0 {
            return Err(CoreError::LaunchArgument("窗口分辨率必须大于 0".into()));
        }
        features.insert("has_custom_resolution".into(), true);
    }
    if options.quick_play_multiplayer.is_some() {
        if !metadata_supports_feature(metadata, "is_quick_play_multiplayer") {
            return Err(CoreError::LaunchArgument(
                "当前版本不支持快速加入多人服务器".into(),
            ));
        }
        features.insert("has_quick_plays_support".into(), true);
        features.insert("is_quick_play_multiplayer".into(), true);
    }

    let context = RuleContext::new(platform, &features);
    let library_paths = classpath_library_paths(metadata, platform, &features, "");
    let mut classpath_entries = Vec::new();
    let mut seen = HashSet::new();
    for relative in library_paths {
        let absolute = layout.libraries_dir().join(relative);
        let value = absolute.to_string_lossy().into_owned();
        if seen.insert(value.clone()) {
            classpath_entries.push(value);
        }
    }
    let client_jar = layout
        .client_jar(&metadata.id)
        .to_string_lossy()
        .into_owned();
    if seen.insert(client_jar.clone()) {
        classpath_entries.push(client_jar);
    }

    let classpath_separator = if platform.os == OsKind::Windows {
        ";"
    } else {
        ":"
    };
    let classpath = classpath_entries.join(classpath_separator);
    let natives_dir = layout.natives_dir(&metadata.id);
    let asset_index_name = metadata
        .asset_index
        .as_ref()
        .map(|index| index.id.clone())
        .or_else(|| metadata.assets.clone())
        .unwrap_or_else(|| "legacy".into());
    let resolution = options.resolution.unwrap_or((854, 480));
    let quick_play_path = layout.game_dir().join("logs").join("quick-play.json");
    let injector_path = authlib_injector.map(Path::to_path_buf).or_else(|| {
        let candidate = layout.authlib_injector_jar();
        candidate.is_file().then_some(candidate)
    });

    let mut placeholders = HashMap::<&'static str, String>::new();
    placeholders.insert("auth_player_name", session.username.clone());
    placeholders.insert("version_name", metadata.id.clone());
    placeholders.insert(
        "game_directory",
        layout.game_dir().to_string_lossy().into_owned(),
    );
    placeholders.insert(
        "assets_root",
        layout.assets_dir().to_string_lossy().into_owned(),
    );
    placeholders.insert(
        "game_assets",
        layout.assets_dir().to_string_lossy().into_owned(),
    );
    placeholders.insert("assets_index_name", asset_index_name.clone());
    placeholders.insert("assetIndex", asset_index_name);
    placeholders.insert("auth_uuid", session.uuid.replace('-', ""));
    placeholders.insert("auth_access_token", session.access_token.clone());
    placeholders.insert("auth_session", session.access_token.clone());
    placeholders.insert("clientid", session.client_id.clone().unwrap_or_default());
    placeholders.insert("auth_xuid", session.xuid.clone().unwrap_or_default());
    placeholders.insert("user_type", session.user_type.clone());
    placeholders.insert("version_type", metadata.version_type.clone());
    placeholders.insert(
        "natives_directory",
        natives_dir.to_string_lossy().into_owned(),
    );
    placeholders.insert("launcher_name", options.launcher_name.clone());
    placeholders.insert("launcher_version", options.launcher_version.clone());
    placeholders.insert("classpath", classpath.clone());
    placeholders.insert("classpath_separator", classpath_separator.to_owned());
    placeholders.insert(
        "library_directory",
        layout.libraries_dir().to_string_lossy().into_owned(),
    );
    placeholders.insert("resolution_width", resolution.0.to_string());
    placeholders.insert("resolution_height", resolution.1.to_string());
    placeholders.insert(
        "quickPlayMultiplayer",
        options.quick_play_multiplayer.clone().unwrap_or_default(),
    );
    placeholders.insert(
        "quickPlayPath",
        quick_play_path.to_string_lossy().into_owned(),
    );
    placeholders.insert("user_properties", "{}".into());

    let mut jvm_args = Vec::new();
    if let Some(arguments) = &metadata.arguments {
        jvm_args.extend(evaluate_argument_entries(
            &arguments.default_user_jvm,
            &context,
        ));
        jvm_args.extend(evaluate_argument_entries(&arguments.jvm, &context));
    }
    let mut jvm_args = substitute_arguments(jvm_args, &placeholders)?;
    for arg in &jvm_args {
        if arg.contains("${natives_directory}") || arg.contains("${classpath}") {
            return Err(CoreError::LaunchArgument(format!(
                "未展开的 JVM 参数占位符：{arg}"
            )));
        }
    }

    jvm_args.push(format!("-Xms{}m", options.min_memory_mb));
    jvm_args.push(format!("-Xmx{}m", options.max_memory_mb));

    if let Some(logging) = metadata
        .logging
        .as_ref()
        .and_then(|config| config.client.as_ref())
    {
        let logging_path = layout.logging_file(&metadata.id);
        let logging_arg = logging
            .argument
            .replace("${path}", &logging_path.to_string_lossy());
        jvm_args.push(substitute_string(&logging_arg, &placeholders)?);
    }

    if let Some(server) = &session.authlib_server {
        let Some(injector) = &injector_path else {
            return Err(CoreError::LaunchArgument(
                "Yggdrasil 账户缺少 authlib-injector".into(),
            ));
        };
        jvm_args.push(format!(
            "-javaagent:{}={}",
            injector.to_string_lossy(),
            server
        ));
    }

    for arg in &options.jvm_args {
        let trimmed = arg.trim();
        if !trimmed.is_empty() {
            jvm_args.push(trimmed.to_owned());
        }
    }

    let has_native_path = jvm_args
        .iter()
        .any(|arg| arg.starts_with("-Djava.library.path="));
    if !has_native_path {
        jvm_args.push(format!(
            "-Djava.library.path={}",
            natives_dir.to_string_lossy()
        ));
    }
    let has_classpath = jvm_args
        .iter()
        .any(|arg| arg == "-cp" || arg == "-classpath");
    if !has_classpath {
        jvm_args.push("-cp".into());
        jvm_args.push(classpath);
    }

    let mut game_args = if metadata
        .arguments
        .as_ref()
        .is_some_and(|arguments| !arguments.game.is_empty())
    {
        evaluate_argument_entries(
            &metadata.arguments.as_ref().expect("checked").game,
            &context,
        )
    } else if let Some(legacy) = &metadata.minecraft_arguments {
        legacy.split_whitespace().map(ToOwned::to_owned).collect()
    } else {
        Vec::new()
    };
    game_args = substitute_arguments(game_args, &placeholders)?;

    if options.resolution.is_some() && !game_args.iter().any(|arg| arg == "--width") {
        game_args.push("--width".into());
        game_args.push(resolution.0.to_string());
        game_args.push("--height".into());
        game_args.push(resolution.1.to_string());
    }
    if options.fullscreen && !game_args.iter().any(|arg| arg == "--fullscreen") {
        game_args.push("--fullscreen".into());
    }
    if options.quick_play_multiplayer.is_some()
        && !game_args.iter().any(|arg| arg == "--quickPlayMultiplayer")
    {
        return Err(CoreError::LaunchArgument(
            "快速加入参数未生成，版本元数据可能不兼容".into(),
        ));
    }

    let mut args = jvm_args;
    args.push(metadata.main_class.clone());
    args.extend(game_args);
    let redacted_args = redact_arguments(&args, session);

    Ok(LaunchPlan {
        program: java.to_path_buf(),
        args,
        redacted_args,
        working_directory: layout.game_dir().to_path_buf(),
        log_file,
    })
}

fn validate_memory(options: &LaunchOptions, platform: &PlatformInfo) -> Result<()> {
    if options.max_memory_mb < 256 {
        return Err(CoreError::LaunchArgument("最大内存不能低于 256 MiB".into()));
    }
    if options.min_memory_mb > options.max_memory_mb {
        return Err(CoreError::LaunchArgument("最小内存不能大于最大内存".into()));
    }
    if platform.total_memory_bytes > 0 {
        let total_mb = platform.total_memory_bytes / (1024 * 1024);
        if u64::from(options.max_memory_mb) >= total_mb {
            return Err(CoreError::LaunchArgument(format!(
                "最大内存 {} MiB 必须小于系统物理内存 {} MiB",
                options.max_memory_mb, total_mb
            )));
        }
    }
    Ok(())
}

fn evaluate_argument_entries(entries: &[ArgumentEntry], context: &RuleContext<'_>) -> Vec<String> {
    let mut output = Vec::new();
    for entry in entries {
        match entry {
            ArgumentEntry::Plain(value) => output.push(value.clone()),
            ArgumentEntry::Conditional { rules, value } => {
                if context.matches(rules) {
                    value.clone().push_into(&mut output);
                }
            }
        }
    }
    output
}

fn metadata_supports_feature(metadata: &VersionMetadata, feature: &str) -> bool {
    let Some(arguments) = &metadata.arguments else {
        return false;
    };
    arguments.game.iter().any(|entry| match entry {
        ArgumentEntry::Plain(_) => false,
        ArgumentEntry::Conditional { rules, .. } => rules.iter().any(|rule| {
            rule.features
                .as_ref()
                .is_some_and(|features| features.contains_key(feature))
        }),
    })
}

fn substitute_arguments(
    arguments: Vec<String>,
    placeholders: &HashMap<&'static str, String>,
) -> Result<Vec<String>> {
    arguments
        .into_iter()
        .map(|argument| substitute_string(&argument, placeholders))
        .collect()
}

fn substitute_string(value: &str, placeholders: &HashMap<&'static str, String>) -> Result<String> {
    let mut output = value.to_owned();
    for (key, replacement) in placeholders {
        output = output.replace(&format!("${{{key}}}"), replacement);
    }
    if let Some(start) = output.find("${") {
        let rest = &output[start..];
        if let Some(end) = rest.find('}') {
            return Err(CoreError::LaunchArgument(format!(
                "未知启动占位符：{}",
                &rest[..=end]
            )));
        }
    }
    Ok(output)
}

fn redact_arguments(arguments: &[String], session: &AuthSession) -> Vec<String> {
    let secret = &session.access_token;
    arguments
        .iter()
        .map(|argument| {
            if secret.len() >= 8 {
                if argument == secret {
                    "<redacted>".into()
                } else {
                    argument.replace(secret, "<redacted>")
                }
            } else {
                argument.clone()
            }
        })
        .collect()
}

pub fn split_arguments(input: &str) -> Vec<String> {
    let mut result = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for ch in input.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' && quote != Some('\'') {
            escaped = true;
            continue;
        }
        if let Some(active) = quote {
            if ch == active {
                quote = None;
            } else {
                current.push(ch);
            }
            continue;
        }
        match ch {
            '"' | '\'' => quote = Some(ch),
            c if c.is_whitespace() => {
                if !current.is_empty() {
                    result.push(std::mem::take(&mut current));
                }
            }
            c => current.push(c),
        }
    }
    if escaped {
        current.push('\\');
    }
    if !current.is_empty() {
        result.push(current);
    }
    result
}

pub fn read_log_tail(path: &Path, max_bytes: usize) -> Result<String> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let length = file.metadata()?.len();
    let start = length.saturating_sub(max_bytes as u64);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::with_capacity((length - start) as usize);
    file.read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use launcher_platform::{ArchKind, OsKind};

    fn platform() -> PlatformInfo {
        PlatformInfo {
            os: OsKind::Linux,
            arch: ArchKind::X86_64,
            os_version: Some("6.8".into()),
            total_memory_bytes: 16 * 1024 * 1024 * 1024,
        }
    }

    fn metadata() -> VersionMetadata {
        serde_json::from_value(serde_json::json!({
            "id": "1.21-test",
            "type": "release",
            "mainClass": "net.minecraft.client.main.Main",
            "assetIndex": {
                "id": "17",
                "sha1": "0000000000000000000000000000000000000000",
                "size": 1,
                "url": "https://example.invalid/index.json"
            },
            "downloads": {
                "client": {
                    "sha1": "0000000000000000000000000000000000000000",
                    "size": 1,
                    "url": "https://example.invalid/client.jar"
                }
            },
            "libraries": [{
                "name": "org.example:lib:1.0",
                "downloads": {
                    "artifact": {
                        "path": "org/example/lib/1.0/lib-1.0.jar",
                        "sha1": "0000000000000000000000000000000000000000",
                        "size": 1,
                        "url": "https://example.invalid/lib.jar"
                    }
                }
            }],
            "arguments": {
                "default-user-jvm": [{ "value": ["-XX:+UseZGC"] }],
                "jvm": [
                    "-Djava.library.path=${natives_directory}",
                    "-cp",
                    "${classpath}"
                ],
                "game": [
                    "--username", "${auth_player_name}",
                    "--uuid", "${auth_uuid}",
                    "--accessToken", "${auth_access_token}",
                    {
                        "rules": [{ "action": "allow", "features": { "has_custom_resolution": true } }],
                        "value": ["--width", "${resolution_width}", "--height", "${resolution_height}"]
                    },
                    {
                        "rules": [{ "action": "allow", "features": { "has_quick_plays_support": true } }],
                        "value": ["--quickPlayPath", "${quickPlayPath}"]
                    },
                    {
                        "rules": [{ "action": "allow", "features": { "is_quick_play_multiplayer": true } }],
                        "value": ["--quickPlayMultiplayer", "${quickPlayMultiplayer}"]
                    }
                ]
            },
            "logging": {
                "client": {
                    "argument": "-Dlog4j.configurationFile=${path}",
                    "file": {
                        "id": "logging.xml",
                        "sha1": "0000000000000000000000000000000000000000",
                        "size": 1,
                        "url": "https://example.invalid/logging.xml"
                    }
                }
            }
        }))
        .expect("metadata")
    }

    #[test]
    fn builds_cross_platform_launch_arguments_and_redacts_token() {
        let temp = tempfile::tempdir().expect("tempdir");
        let layout = ContentLayout::isolated(temp.path().join("content"), temp.path().join("game"));
        let session = AuthSession {
            account_id: "test".into(),
            username: "Player".into(),
            uuid: "01234567-89ab-cdef-0123-456789abcdef".into(),
            access_token: "secret-token-1234567890".into(),
            user_type: "msa".into(),
            xuid: Some("123456789".into()),
            client_id: Some("client-id".into()),
            authlib_server: Some("https://auth.example.invalid/api/yggdrasil".into()),
            expires_at: None,
            persisted: true,
        };
        let injector = temp.path().join("authlib-injector.jar");
        let options = LaunchOptions {
            min_memory_mb: 512,
            max_memory_mb: 2048,
            jvm_args: vec!["-Duser.language=zh".into()],
            resolution: Some((1280, 720)),
            fullscreen: true,
            quick_play_multiplayer: Some("mc.example.invalid".into()),
            ..Default::default()
        };
        let plan = build_launch_plan(
            &metadata(),
            &layout,
            &session,
            &options,
            Path::new("/usr/bin/java"),
            &platform(),
            Some(&injector),
            temp.path().join("launch.log"),
        )
        .expect("plan");

        assert_eq!(plan.program, PathBuf::from("/usr/bin/java"));
        let zgc = plan
            .args
            .iter()
            .position(|arg| arg == "-XX:+UseZGC")
            .expect("zgc");
        let xmx = plan
            .args
            .iter()
            .position(|arg| arg == "-Xmx2048m")
            .expect("xmx");
        assert!(
            xmx > zgc,
            "explicit memory must come after default-user-jvm"
        );
        assert!(plan.args.iter().any(|arg| arg == "-Duser.language=zh"));
        assert!(
            plan.args
                .iter()
                .any(|arg| arg.contains("-javaagent:") && arg.contains("authlib-injector.jar"))
        );
        let expected_library = layout
            .libraries_dir()
            .join("org/example/lib/1.0/lib-1.0.jar");
        let classpath = plan
            .args
            .iter()
            .find(|arg| arg.contains("lib-1.0.jar"))
            .expect("classpath arg");
        assert!(classpath.contains(&expected_library.to_string_lossy().to_string()));
        assert!(classpath.contains(&layout.client_jar("1.21-test").to_string_lossy().to_string()));
        assert!(classpath.contains(':'));
        assert!(
            plan.args
                .windows(2)
                .any(|pair| pair == ["--username", "Player"])
        );
        assert!(
            plan.args
                .iter()
                .any(|arg| arg == "0123456789abcdef0123456789abcdef")
        );
        assert!(
            plan.args
                .windows(2)
                .any(|pair| pair == ["--accessToken", "secret-token-1234567890"])
        );
        assert!(plan.args.windows(2).any(|pair| pair == ["--width", "1280"]));
        assert!(
            plan.args
                .windows(2)
                .any(|pair| pair == ["--quickPlayMultiplayer", "mc.example.invalid"])
        );
        assert!(plan.args.iter().any(|arg| arg == "--fullscreen"));
        assert!(plan.redacted_args.iter().any(|arg| arg == "<redacted>"));
        assert!(
            !plan
                .redacted_args
                .iter()
                .any(|arg| arg.contains("secret-token-1234567890"))
        );
    }

    #[test]
    fn rejects_unknown_placeholders_and_unsupported_quick_play() {
        let temp = tempfile::tempdir().expect("tempdir");
        let layout = ContentLayout::shared(temp.path().join("game"));
        let session = AuthSession {
            account_id: "test".into(),
            username: "Player".into(),
            uuid: "01234567-89ab-cdef-0123-456789abcdef".into(),
            access_token: "0".into(),
            user_type: "legacy".into(),
            xuid: None,
            client_id: None,
            authlib_server: None,
            expires_at: None,
            persisted: true,
        };
        let mut unsupported = metadata();
        unsupported.arguments.as_mut().expect("arguments").game =
            vec![ArgumentEntry::Plain("--username".into())];
        let options = LaunchOptions {
            quick_play_multiplayer: Some("mc.example.invalid".into()),
            ..Default::default()
        };
        let error = build_launch_plan(
            &unsupported,
            &layout,
            &session,
            &options,
            Path::new("java"),
            &platform(),
            None,
            temp.path().join("launch.log"),
        )
        .expect_err("quick play must fail");
        assert!(matches!(error, CoreError::LaunchArgument(_)));

        unsupported.arguments.as_mut().expect("arguments").game =
            vec![ArgumentEntry::Plain("${unknown}".into())];
        let error = build_launch_plan(
            &unsupported,
            &layout,
            &session,
            &LaunchOptions::default(),
            Path::new("java"),
            &platform(),
            None,
            temp.path().join("launch.log"),
        )
        .expect_err("placeholder must fail");
        assert!(matches!(error, CoreError::LaunchArgument(_)));
    }

    #[test]
    fn parses_quoted_jvm_arguments() {
        assert_eq!(
            split_arguments("-Dfoo=\"hello world\" -XX:+UseG1GC 'two words'"),
            vec!["-Dfoo=hello world", "-XX:+UseG1GC", "two words"]
        );
    }
}
