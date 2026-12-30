use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::ExitStatus;

use chrono::Utc;
use launcher_platform::{
    InstanceLock, JavaInstallation, ManagedProcess, OsKind, PlatformInfo, ProcessControl,
    ProcessOutput, SpawnRequest, discover_java,
};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::auth::AuthSession;
use crate::error::{CoreError, Result};
use crate::install::{
    ContentLayout, InstalledVersion, classpath_library_paths, ensure_natives_from_libraries,
};
use crate::model::*;
use crate::rules::{RuleContext, default_features};
use crate::skin::sync_skin_resource_pack;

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
    #[serde(default)]
    pub skin_path: Option<PathBuf>,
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
            skin_path: None,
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
        load_metadata_recursive(layout, version_id, 0)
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
        let installation = select_discovered_java(&installations, required_major).ok_or(
            CoreError::JavaNotFound {
                required: required_major,
            },
        )?;
        if required_major == 17 && installation.major_version == Some(21) {
            tracing::warn!(
                java = %installation.path.display(),
                "Java 17 was not found; falling back to Java 21"
            );
        }
        Ok(installation.path.clone())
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

        sync_skin_resource_pack(
            layout.game_dir(),
            &metadata.id,
            options.skin_path.as_deref(),
        )?;
        resolve_authlib_injector(layout, session, authlib_injector)?;
        let java = self
            .resolve_java(options, managed_java, metadata.required_java_major())
            .await?;
        let client_jar = resolved_client_jar(layout, metadata);
        if !client_jar.is_file() {
            return Err(CoreError::LaunchArgument(format!(
                "客户端 JAR 不存在，请先安装版本：{}",
                client_jar.display()
            )));
        }
        if !directory_has_entries(&layout.resolved_natives_dir(&metadata.id)) {
            ensure_natives_from_libraries(metadata, &self.platform, layout)?;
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

fn directory_has_entries(path: &Path) -> bool {
    path.is_dir()
        && std::fs::read_dir(path)
            .map(|mut entries| entries.next().is_some())
            .unwrap_or(false)
}

pub(crate) fn select_discovered_java(
    installations: &[JavaInstallation],
    required_major: u32,
) -> Option<&JavaInstallation> {
    if required_major == 17 {
        installations
            .iter()
            .find(|installation| installation.major_version == Some(17))
            .or_else(|| {
                installations
                    .iter()
                    .find(|installation| installation.major_version == Some(21))
            })
    } else {
        installations
            .iter()
            .find(|installation| installation.major_version == Some(required_major))
    }
}

fn resolved_client_jar(layout: &ContentLayout, metadata: &VersionMetadata) -> PathBuf {
    let jar_id = metadata.jar.as_deref().unwrap_or(&metadata.id);
    layout.client_jar(jar_id)
}

fn load_metadata_recursive(
    layout: &ContentLayout,
    version_id: &str,
    depth: u8,
) -> Result<VersionMetadata> {
    if depth >= 8 {
        return Err(CoreError::Other("版本继承层级超过 8 层".into()));
    }
    let bytes = std::fs::read(layout.version_json(version_id))?;
    let child: VersionMetadata = serde_json::from_slice(&bytes)?;
    let Some(parent_id) = child
        .inherits_from
        .as_deref()
        .filter(|parent| *parent != version_id)
    else {
        return Ok(child);
    };

    let parent = load_metadata_recursive(layout, parent_id, depth + 1)?;
    let explicit_jar = child.jar.clone();
    let own_jar = layout
        .client_jar(version_id)
        .is_file()
        .then(|| version_id.to_owned());
    let parent_jar = parent.jar.clone().unwrap_or_else(|| parent.id.clone());
    let mut merged = merge_version_metadata(parent, child);
    merged.jar = explicit_jar.or(own_jar).or(Some(parent_jar));
    merged.inherits_from = None;
    Ok(merged)
}

fn merge_version_metadata(parent: VersionMetadata, child: VersionMetadata) -> VersionMetadata {
    let mut merged = parent.clone();
    merged.id = child.id.clone();
    if !child.version_type.is_empty() {
        merged.version_type = child.version_type.clone();
    }
    if !child.main_class.is_empty() {
        merged.main_class = child.main_class.clone();
    }
    merged.inherits_from = None;
    merged.jar = child.jar.clone();
    merged.minecraft_arguments = child.minecraft_arguments.or(parent.minecraft_arguments);
    merged.arguments = merge_arguments(parent.arguments.as_ref(), child.arguments.as_ref());
    merged.libraries = merge_libraries(&parent.libraries, child.libraries.clone());
    merged.asset_index = child.asset_index.or(parent.asset_index);
    merged.assets = child.assets.or(parent.assets);
    merged.downloads = if child.downloads.client.is_some() || child.downloads.server.is_some() {
        child.downloads
    } else {
        parent.downloads
    };
    merged.java_version = child.java_version.or(parent.java_version);
    merged.logging = child.logging.or(parent.logging);
    merged.compliance_level = child.compliance_level.or(parent.compliance_level);
    merged.minimum_launcher_version = child
        .minimum_launcher_version
        .or(parent.minimum_launcher_version);
    merged.release_time = child.release_time.or(parent.release_time);
    merged.time = child.time.or(parent.time);
    merged
}

fn merge_arguments(
    parent: Option<&VersionArguments>,
    child: Option<&VersionArguments>,
) -> Option<VersionArguments> {
    if parent.is_none() && child.is_none() {
        return None;
    }
    let mut merged = parent.cloned().unwrap_or_default();
    if let Some(child) = child {
        merged.game.extend(child.game.clone());
        merged.jvm.extend(child.jvm.clone());
        merged
            .default_user_jvm
            .extend(child.default_user_jvm.clone());
    }
    if merged.game.is_empty() && merged.jvm.is_empty() && merged.default_user_jvm.is_empty() {
        None
    } else {
        Some(merged)
    }
}

fn merge_libraries(parent: &[Library], child: Vec<Library>) -> Vec<Library> {
    let mut merged = parent.to_vec();
    for library in child {
        let key = library_identity(&library.name);
        if let Some(index) = merged
            .iter()
            .position(|existing| library_identity(&existing.name) == key)
        {
            merged[index] = library;
        } else {
            merged.push(library);
        }
    }
    merged
}

fn library_identity(name: &str) -> String {
    let mut parts = name.split(':');
    let group = parts.next().unwrap_or_default();
    let artifact = parts.next().unwrap_or_default();
    let classifier = parts.nth(1).unwrap_or_default();
    format!("{group}:{artifact}:{classifier}")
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
    let client_jar = resolved_client_jar(layout, metadata)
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
    let natives_dir = layout.resolved_natives_dir(&metadata.id);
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
        let own_logging = layout.logging_file(&metadata.id);
        let logging_path = own_logging.is_file().then_some(own_logging).or_else(|| {
            metadata
                .jar
                .as_deref()
                .map(|jar_id| layout.logging_file(jar_id))
                .filter(|path| path.is_file())
        });
        if let Some(logging_path) = logging_path {
            let logging_arg = logging
                .argument
                .replace("${path}", &logging_path.to_string_lossy());
            jvm_args.push(substitute_string(&logging_arg, &placeholders)?);
        }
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
    fn java_17_versions_prefer_17_and_fall_back_to_21() {
        let installation = |major: u32, name: &str| JavaInstallation {
            path: PathBuf::from(name),
            major_version: Some(major),
            vendor: Some("test".into()),
            source: launcher_platform::JavaSource::SystemDirectory,
        };

        let with_17 = vec![
            installation(21, "java-21"),
            installation(17, "java-17"),
            installation(8, "java-8"),
        ];
        assert_eq!(
            select_discovered_java(&with_17, 17).expect("java 17").path,
            PathBuf::from("java-17")
        );

        let without_17 = vec![installation(21, "java-21"), installation(8, "java-8")];
        assert_eq!(
            select_discovered_java(&without_17, 17)
                .expect("java 21 fallback")
                .path,
            PathBuf::from("java-21")
        );

        assert!(select_discovered_java(&[installation(21, "java-21")], 8).is_none());
        assert_eq!(
            select_discovered_java(&[installation(21, "java-21")], 21)
                .expect("java 21")
                .path,
            PathBuf::from("java-21")
        );
    }

    #[test]
    fn parses_quoted_jvm_arguments() {
        assert_eq!(
            split_arguments("-Dfoo=\"hello world\" -XX:+UseG1GC 'two words'"),
            vec!["-Dfoo=hello world", "-XX:+UseG1GC", "two words"]
        );
    }
    #[test]
    fn resolves_inherited_metadata_and_parent_jar_fallback() {
        let temp = tempfile::tempdir().expect("tempdir");
        let layout = ContentLayout::isolated(temp.path(), temp.path().join("game"));
        let parent_dir = layout.version_dir("1.20.1");
        let child_dir = layout.version_dir("Modded Pack");
        std::fs::create_dir_all(&parent_dir).expect("parent dir");
        std::fs::create_dir_all(&child_dir).expect("child dir");
        std::fs::write(
            parent_dir.join("1.20.1.json"),
            serde_json::to_vec(&serde_json::json!({
                "id": "1.20.1",
                "type": "release",
                "mainClass": "net.minecraft.client.main.Main",
                "assetIndex": {
                    "id": "5",
                    "sha1": "0000000000000000000000000000000000000000",
                    "url": "https://example.invalid/index.json"
                },
                "arguments": {
                    "game": ["--username", "${auth_player_name}"],
                    "jvm": ["-cp", "${classpath}"]
                },
                "libraries": [{ "name": "org.example:parent:1.0" }]
            }))
            .expect("parent json"),
        )
        .expect("write parent json");
        std::fs::write(
            child_dir.join("Modded Pack.json"),
            serde_json::to_vec(&serde_json::json!({
                "id": "Modded Pack",
                "type": "release",
                "mainClass": "cpw.mods.bootstraplauncher.BootstrapLauncher",
                "inheritsFrom": "1.20.1",
                "libraries": [
                    { "name": "org.example:parent:1.0" },
                    { "name": "net.fabricmc:fabric-loader:0.16.0" }
                ]
            }))
            .expect("child json"),
        )
        .expect("write child json");

        let metadata = LaunchService::load_installed_metadata(&layout, "Modded Pack")
            .expect("resolve metadata");
        assert_eq!(metadata.id, "Modded Pack");
        assert_eq!(metadata.jar.as_deref(), Some("1.20.1"));
        assert_eq!(metadata.asset_index.expect("asset index").id, "5");
        assert!(metadata.arguments.expect("arguments").game.len() >= 2);
        assert_eq!(metadata.libraries.len(), 2);
    }

    #[test]
    fn resolves_forge_placeholders_and_merged_launch_arguments() {
        let temp = tempfile::tempdir().expect("tempdir");
        let layout = ContentLayout::isolated(temp.path(), temp.path().join("game"));
        let parent_dir = layout.version_dir("1.20.1");
        let child_dir = layout.version_dir("1.20.1-forge-47.4.5");
        std::fs::create_dir_all(&parent_dir).expect("parent dir");
        std::fs::create_dir_all(&child_dir).expect("child dir");
        std::fs::write(
            parent_dir.join("1.20.1.json"),
            serde_json::to_vec(&serde_json::json!({
                "id": "1.20.1",
                "type": "release",
                "mainClass": "net.minecraft.client.main.Main",
                "assetIndex": {
                    "id": "5",
                    "sha1": "0000000000000000000000000000000000000000",
                    "url": "https://example.invalid/index.json"
                },
                "arguments": {
                    "game": ["--username", "${auth_player_name}"],
                    "jvm": [
                        "-Djava.library.path=${natives_directory}",
                        "-cp",
                        "${classpath}"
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
                },
                "libraries": [{ "name": "org.example:parent:1.0" }]
            }))
            .expect("parent json"),
        )
        .expect("write parent json");
        std::fs::write(layout.logging_file("1.20.1"), b"<log4j/>").expect("write logging config");
        std::fs::write(
            child_dir.join("1.20.1-forge-47.4.5.json"),
            serde_json::to_vec(&serde_json::json!({
                "id": "1.20.1-forge-47.4.5",
                "type": "release",
                "mainClass": "cpw.mods.bootstraplauncher.BootstrapLauncher",
                "inheritsFrom": "1.20.1",
                "arguments": {
                    "game": ["--launchTarget", "forgeclient"],
                    "jvm": [
                        "-DlibraryDirectory=${library_directory}",
                        "-DignoreList=${version_name}.jar",
                        "-p",
                        "${library_directory}/cpw/mods/bootstraplauncher/1.1.2/bootstraplauncher-1.1.2.jar${classpath_separator}${library_directory}/cpw/mods/securejarhandler/2.1.10/securejarhandler-2.1.10.jar"
                    ]
                },
                "libraries": [{ "name": "org.example:parent:2.0" }]
            }))
            .expect("child json"),
        )
        .expect("write child json");

        let metadata = LaunchService::load_installed_metadata(&layout, "1.20.1-forge-47.4.5")
            .expect("resolve metadata");
        let session = AuthSession {
            account_id: "test".into(),
            username: "Player".into(),
            uuid: "01234567-89ab-cdef-0123-456789abcdef".into(),
            access_token: "token".into(),
            user_type: "msa".into(),
            xuid: None,
            client_id: None,
            authlib_server: None,
            expires_at: None,
            persisted: true,
        };
        let plan = build_launch_plan(
            &metadata,
            &layout,
            &session,
            &LaunchOptions::default(),
            Path::new("/usr/bin/java"),
            &platform(),
            None,
            temp.path().join("launch.log"),
        )
        .expect("forge plan");

        let library_directory = layout.libraries_dir().to_string_lossy().into_owned();
        assert!(
            plan.args
                .iter()
                .any(|arg| arg == &format!("-DlibraryDirectory={library_directory}"))
        );
        assert!(
            plan.args
                .iter()
                .any(|arg| arg.contains("bootstraplauncher-1.1.2.jar")
                    && arg.contains("securejarhandler-2.1.10.jar")
                    && arg.contains(':'))
        );
        assert!(
            plan.args
                .windows(2)
                .any(|pair| pair == ["--launchTarget", "forgeclient"])
        );
        assert!(
            plan.args
                .iter()
                .any(|arg| arg == "-DignoreList=1.20.1-forge-47.4.5.jar")
        );
        let expected_logging = format!(
            "-Dlog4j.configurationFile={}",
            layout.logging_file("1.20.1").to_string_lossy()
        );
        assert!(plan.args.iter().any(|arg| arg == &expected_logging));
        assert!(plan.args.iter().all(|arg| !arg.contains("${")));
        assert!(
            plan.args
                .iter()
                .any(|arg| { arg.contains("org/example/parent/2.0/parent-2.0.jar") })
        );
    }
}
