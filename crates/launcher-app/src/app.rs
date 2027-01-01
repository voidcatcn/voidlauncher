use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use chrono::{Local, Utc};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::progress::ProgressCircle;
use gpui_kit::component::radio::{Radio, RadioGroup};
use gpui_kit::component::*;
use gpui_kit::component::{
    ActiveTheme, Disableable, IconName, Theme, ThemeMode,
    button::{Button, ButtonVariants},
    sidebar::{
        Sidebar, SidebarCollapsible, SidebarFooter, SidebarGroup, SidebarHeader, SidebarMenu,
        SidebarMenuItem,
    },
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use launcher_core::{
    AccountKind, AccountRecord, AccountsFile, AuthSession, ContentInstallOutcome,
    ContentInstallRequest, ContentKind, ContentLayout, ContentProject, ContentSearchResult,
    ContentSource, CoreError, DownloadControl, DownloadEvent, DownloadProgress, DownloadedJava,
    GameDirectoryMode, GameStatus, InstallRequest, InstalledLoader, InstalledVersion,
    InstanceRecord, InstanceSource, InstancesFile, JavaDownloadEvent, JavaDownloadSource,
    JavaDownloader, LaunchOptions, LaunchService, LauncherServices, LoaderInstallRequest,
    LoaderKind, LocalVersion, RunningGame, ShaderLoaderRequirement, ThemePreference,
    VersionManifest, VersionSummary, discover_local_versions, download_optifine_jar,
    effective_microsoft_client_id, inspect_shader_loader, normalize_modrinth_loader,
    resolve_instance_minecraft_version, save_accounts, save_instances, save_settings, skin,
    split_arguments,
};
use launcher_platform::{
    AppPaths, ArchKind, CredentialStore, InstanceLock, JavaInstallation, JavaScanProgress,
    JavaSource, OsKind, PlatformInfo, discover_java, fixed_disk_roots, inspect_java,
    normalize_local_path_input, scan_java_candidates,
};
use tokio::runtime::Handle as TokioHandle;
use tokio::sync::mpsc;

pub struct AppBootstrap {
    pub runtime: TokioHandle,
    pub paths: AppPaths,
    pub platform: PlatformInfo,
    pub credentials: Arc<dyn CredentialStore>,
    pub settings: launcher_core::LauncherSettings,
    pub accounts: AccountsFile,
    pub instances: InstancesFile,
    pub services: LauncherServices,
    pub app_lock: Option<InstanceLock>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Home,
    Instances,
    Versions,
    Content,
    Tasks,
    Accounts,
    Settings,
}

impl Page {
    fn title(self) -> &'static str {
        match self {
            Self::Home => "主页",
            Self::Instances => "实例",
            Self::Versions => "版本安装",
            Self::Content => "模组与整合包",
            Self::Tasks => "任务中心",
            Self::Accounts => "账户",
            Self::Settings => "设置",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NoticeKind {
    Info,
    Success,
    Warning,
    Error,
}

#[derive(Debug, Clone)]
struct Notice {
    kind: NoticeKind,
    text: String,
}

struct FormInputs {
    instance_name: Entity<InputState>,
    version_id: Entity<InputState>,
    version_search: Entity<InputState>,
    content_search: Entity<InputState>,
    minecraft_root: Entity<InputState>,
    java_path: Entity<InputState>,
    memory: Entity<InputState>,
    jvm_args: Entity<InputState>,
    instance_loader_version: Entity<InputState>,
    loader_version: Entity<InputState>,
    offline_name: Entity<InputState>,
    ygg_server: Entity<InputState>,
    ygg_username: Entity<InputState>,
    ygg_password: Entity<InputState>,
    msa_client_id: Entity<InputState>,
    concurrency: Entity<InputState>,
}

trait AppButtonSize {
    fn hero_action(self) -> Self;
    fn icon_action(self) -> Self;
    fn header_action(self) -> Self;
    fn toolbar_action(self) -> Self;
    fn form_action(self) -> Self;
    fn compact_action(self) -> Self;
    fn dialog_action(self) -> Self;
    fn inline_action(self) -> Self;
    fn inline_toolbar_action(self) -> Self;
}

impl AppButtonSize for Button {
    fn hero_action(self) -> Self {
        self.h(px(56.)).w(px(224.))
    }

    fn icon_action(self) -> Self {
        self.h(px(30.)).w(px(34.))
    }

    fn header_action(self) -> Self {
        self.h(px(32.)).w(px(96.))
    }

    fn toolbar_action(self) -> Self {
        self.h(px(34.)).w(px(112.))
    }

    fn form_action(self) -> Self {
        self.h(px(34.)).w(px(128.))
    }

    fn compact_action(self) -> Self {
        self.h(px(30.)).w(px(96.))
    }

    fn dialog_action(self) -> Self {
        self.h(px(34.)).w(px(176.))
    }

    fn inline_action(self) -> Self {
        self.h(px(30.)).w(px(72.))
    }

    fn inline_toolbar_action(self) -> Self {
        self.h(px(34.)).w(px(76.))
    }
}

const JAVA_DOWNLOAD_MAJORS: [u32; 4] = [8, 17, 21, 25];

#[derive(Default)]
struct JavaDownloadUi {
    active: bool,
    major: Option<u32>,
    source: Option<JavaDownloadSource>,
    stage: String,
    downloaded: u64,
    total: Option<u64>,
    recent: Vec<String>,
    cancel: Option<Arc<AtomicBool>>,
}

#[derive(Default)]
struct DownloadUi {
    active: bool,
    paused: bool,
    cancelling: bool,
    control: Option<DownloadControl>,
    progress: DownloadProgress,
    stage: Option<String>,
    task_label: String,
    recent: Vec<String>,
    last_progress_notify: Option<Instant>,
}

#[derive(Clone)]
struct PendingShaderInstall {
    project: ContentProject,
    instance_id: String,
    instance_name: String,
    minecraft_version: String,
    requirement: ShaderLoaderRequirement,
}

enum TaskError {
    Cancelled,
    Message(String),
}

struct RunningView {
    game: RunningGame,
    status: GameStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TaskCategory {
    Download,
    Launch,
    Java,
    Scan,
}

impl TaskCategory {
    fn label(self) -> &'static str {
        match self {
            Self::Download => "下载安装",
            Self::Launch => "游戏启动",
            Self::Java => "Java 下载",
            Self::Scan => "Java 扫描",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TaskOutcome {
    Completed,
    Cancelled,
    Failed,
}

impl TaskOutcome {
    fn label(self) -> &'static str {
        match self {
            Self::Completed => "已完成",
            Self::Cancelled => "已取消",
            Self::Failed => "失败",
        }
    }
}

struct RecentTask {
    category: TaskCategory,
    title: String,
    detail: String,
    outcome: TaskOutcome,
    finished_at: chrono::DateTime<Local>,
}

#[derive(Debug, Clone, Copy, Default)]
struct TaskCenterProgress {
    bytes_downloaded: u64,
    bytes_total: u64,
    files_completed: usize,
    files_total: usize,
}

impl TaskCenterProgress {
    fn is_quantifiable(self) -> bool {
        self.bytes_total > 0 || self.files_total > 0
    }

    fn fraction(self) -> f32 {
        if self.bytes_total > 0 {
            (self.bytes_downloaded as f32 / self.bytes_total as f32).clamp(0.0, 1.0)
        } else if self.files_total > 0 {
            (self.files_completed as f32 / self.files_total as f32).clamp(0.0, 1.0)
        } else {
            0.0
        }
    }
}

struct LoaderInstallSelection {
    kind: LoaderKind,
    version: Option<String>,
}

struct InstanceInstallOutcome {
    installed: InstalledVersion,
    loader: Option<InstalledLoader>,
}

enum UiEvent {
    VersionsLoaded(std::result::Result<VersionManifest, String>),
    VersionsWarmed(VersionManifest),
    Download(DownloadEvent),
    InstallFinished {
        instance_id: String,
        result: std::result::Result<InstanceInstallOutcome, TaskError>,
    },
    LoaderInstallFinished {
        instance_id: String,
        result: std::result::Result<InstalledLoader, TaskError>,
    },
    ContentSearchFinished {
        request_id: u64,
        kind: ContentKind,
        result: std::result::Result<ContentSearchResult, TaskError>,
    },
    ContentInstallFinished {
        project_id: String,
        result: std::result::Result<ContentInstallOutcome, TaskError>,
    },
    AuthSucceeded {
        record: AccountRecord,
        session: AuthSession,
    },
    AuthFailed(String),
    GameStarted {
        instance_id: String,
        result: std::result::Result<RunningGame, String>,
    },
    GameStatus {
        instance_id: String,
        status: GameStatus,
    },
    MinecraftFolderPicked(PathBuf),
    JavaFilePicked(PathBuf),
    SkinFilePicked {
        account_id: Option<String>,
        path: PathBuf,
    },
    JavaDiscovered(Vec<JavaInstallation>),
    JavaDiskScanProgress(JavaScanProgress),
    JavaDiskScanFinished {
        installations: Vec<JavaInstallation>,
        scanned_directories: u64,
        cancelled: bool,
        error: Option<String>,
    },
    JavaDownload(JavaDownloadEvent),
    JavaDownloadFinished {
        major: u32,
        result: std::result::Result<DownloadedJava, TaskError>,
    },
}

pub struct LauncherApp {
    runtime: TokioHandle,
    paths: AppPaths,
    platform: PlatformInfo,
    credentials: Arc<dyn CredentialStore>,
    services: LauncherServices,
    settings: launcher_core::LauncherSettings,
    accounts: AccountsFile,
    instances: InstancesFile,
    sessions: HashMap<String, AuthSession>,
    page: Page,
    onboarding_open: bool,
    inputs: FormInputs,
    // UI state
    versions: Vec<VersionSummary>,
    versions_loaded: bool,
    versions_loading: bool,
    show_snapshots: bool,
    content_kind: ContentKind,
    content_results: Vec<ContentProject>,
    content_warnings: Vec<String>,
    content_total_hits: usize,
    content_loaded: bool,
    content_loading: bool,
    content_search_request: u64,
    content_install_project: Option<String>,
    instance_isolated: bool,
    instance_loader_kind: Option<LoaderKind>,
    loader_kind: LoaderKind,
    selected_instance_id: Option<String>,
    launching: HashMap<String, String>,
    running: HashMap<String, RunningView>,
    recent_tasks: Vec<RecentTask>,
    download: DownloadUi,
    notice: Option<Notice>,
    pending_account_removal: Option<String>,
    pending_minecraft_root: Option<PathBuf>,
    pending_java_path: Option<PathBuf>,
    pending_offline_skin: Option<PathBuf>,
    pending_shader_install: Option<PendingShaderInstall>,
    java_installations: Vec<JavaInstallation>,
    java_scan_running: bool,
    java_scan_completed: bool,
    java_disk_scan_running: bool,
    java_disk_scan_inspecting: bool,
    java_disk_scan_current: Option<PathBuf>,
    java_disk_scan_directories: u64,
    java_disk_scan_candidates: usize,
    java_disk_scan_cancel: Option<Arc<AtomicBool>>,
    java_download: JavaDownloadUi,
    java_download_major: u32,
    event_tx: mpsc::UnboundedSender<UiEvent>,
    _event_task: Task<()>,
    _version_search_subscription: Subscription,
    _content_search_subscription: Subscription,
    _minecraft_root_subscription: Subscription,
    _java_path_subscription: Subscription,
    _app_lock: Option<InstanceLock>,
}

impl LauncherApp {
    pub fn new(bootstrap: AppBootstrap, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let AppBootstrap {
            runtime,
            paths,
            platform,
            credentials,
            mut settings,
            accounts,
            mut instances,
            services,
            app_lock,
        } = bootstrap;
        let (event_tx, mut event_rx) = mpsc::unbounded_channel::<UiEvent>();
        let event_task = cx.spawn(async move |this, cx| {
            while let Some(event) = event_rx.recv().await {
                if this
                    .update(cx, |app, cx| app.handle_event(event, cx))
                    .is_err()
                {
                    break;
                }
            }
        });

        let current_root = settings.effective_minecraft_root(&paths);
        let needs_local_metadata_refresh = instances.instances.iter().any(|instance| {
            instance.source == InstanceSource::Local && instance.minecraft_version.is_none()
        });
        if settings.onboarding_completed
            && (settings.last_local_scan_root.as_deref() != Some(current_root.as_path())
                || needs_local_metadata_refresh)
        {
            let (total, added) =
                merge_discovered_instances(&mut instances, &current_root, &settings);
            settings.last_local_scan_root = Some(current_root.clone());
            if let Err(error) = save_instances(paths.instances_file(), &instances) {
                tracing::warn!(%error, "failed to save discovered local instances");
            }
            if let Err(error) = save_settings(paths.settings_file(), &settings) {
                tracing::warn!(%error, "failed to persist local instance scan marker");
            }
            tracing::info!(total, added, root = %current_root.display(), "scanned local Minecraft versions");
        }

        let initial_minecraft_root = settings.effective_minecraft_root(&paths);
        let initial_minecraft_root = initial_minecraft_root.to_string_lossy().into_owned();
        let version_search = text_input(window, cx, "搜索版本 ID，例如 1.21.4", "");
        let version_search_subscription = cx.subscribe_in(
            &version_search,
            window,
            |_this, _, event: &InputEvent, _: &mut Window, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            },
        );
        let content_search = text_input(window, cx, "搜索 Modrinth 内容", "");
        let content_search_subscription = cx.subscribe_in(
            &content_search,
            window,
            |_this, _, event: &InputEvent, _: &mut Window, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            },
        );
        let minecraft_root = text_input(
            window,
            cx,
            "例如：D:/Minecraft/.minecraft",
            &initial_minecraft_root,
        );
        let minecraft_root_subscription = cx.subscribe_in(
            &minecraft_root,
            window,
            |_this, _, event: &InputEvent, _: &mut Window, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            },
        );
        let initial_java_path = settings
            .default_java_path
            .as_ref()
            .map(|path| normalize_local_path_input(&path.to_string_lossy()))
            .unwrap_or_default();
        let java_path = text_input(
            window,
            cx,
            "留空自动探测，或填写 Java 主目录 / java.exe",
            &initial_java_path,
        );
        let java_path_subscription = cx.subscribe_in(
            &java_path,
            window,
            |_this, _, event: &InputEvent, _: &mut Window, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            },
        );
        let inputs = FormInputs {
            instance_name: text_input(window, cx, "例如：原版生存", ""),
            version_id: text_input(window, cx, "例如：1.21.4 或快照 ID", ""),
            version_search,
            content_search,
            minecraft_root,
            java_path,
            memory: text_input(
                window,
                cx,
                "最大内存（MiB）",
                &settings.default_max_memory_mb.to_string(),
            ),
            jvm_args: text_input(window, cx, "附加 JVM 参数（可选）", ""),
            instance_loader_version: text_input(window, cx, "留空使用最新稳定版", ""),
            loader_version: text_input(window, cx, "留空安装最新稳定版", ""),
            offline_name: text_input(window, cx, "3–16 位字母、数字或下划线", ""),
            ygg_server: text_input(window, cx, "https://example.com/api/yggdrasil", ""),
            ygg_username: text_input(window, cx, "邮箱或用户名", ""),
            ygg_password: password_input(window, cx, "密码"),
            msa_client_id: text_input(
                window,
                cx,
                "可选：自定义 Azure 应用客户端 ID",
                settings.msa_client_id.as_deref().unwrap_or(""),
            ),
            concurrency: text_input(
                window,
                cx,
                "1–32，默认 8",
                &settings.download_concurrency.to_string(),
            ),
        };
        let selected_instance_id = instances
            .instances
            .first()
            .map(|instance| instance.id.clone());
        let theme = settings.theme;
        let onboarding_open = !settings.onboarding_completed;
        apply_theme(theme, Some(window), cx);
        let warmup_services = services.clone();
        let warmup_tx = event_tx.clone();
        runtime.spawn(async move {
            if let Ok(manifest) = warmup_services.fetch_manifest(false).await {
                let _ = warmup_tx.send(UiEvent::VersionsWarmed(manifest));
            }
        });
        let java_tx = event_tx.clone();
        runtime.spawn(async move {
            let installations = discover_java(None).await;
            let _ = java_tx.send(UiEvent::JavaDiscovered(installations));
        });

        Self {
            runtime,
            paths,
            platform,
            credentials,
            services,
            settings,
            accounts,
            instances,
            sessions: HashMap::new(),
            page: Page::Home,
            onboarding_open,
            inputs,
            versions: Vec::new(),
            versions_loaded: false,
            versions_loading: false,
            show_snapshots: false,
            content_kind: ContentKind::Mod,
            content_results: Vec::new(),
            content_warnings: Vec::new(),
            content_total_hits: 0,
            content_loaded: false,
            content_loading: false,
            content_search_request: 0,
            content_install_project: None,
            instance_isolated: true,
            instance_loader_kind: None,
            loader_kind: LoaderKind::Fabric,
            selected_instance_id,
            launching: HashMap::new(),
            running: HashMap::new(),
            recent_tasks: Vec::new(),
            download: DownloadUi::default(),
            notice: None,
            pending_account_removal: None,
            pending_minecraft_root: None,
            pending_java_path: None,
            pending_offline_skin: None,
            pending_shader_install: None,
            java_installations: Vec::new(),
            java_scan_running: true,
            java_scan_completed: false,
            java_disk_scan_running: false,
            java_disk_scan_inspecting: false,
            java_disk_scan_current: None,
            java_disk_scan_directories: 0,
            java_disk_scan_candidates: 0,
            java_disk_scan_cancel: None,
            java_download: JavaDownloadUi::default(),
            java_download_major: 21,
            event_tx,
            _event_task: event_task,
            _version_search_subscription: version_search_subscription,
            _content_search_subscription: content_search_subscription,
            _minecraft_root_subscription: minecraft_root_subscription,
            _java_path_subscription: java_path_subscription,
            _app_lock: app_lock,
        }
    }

    fn set_notice(&mut self, kind: NoticeKind, text: impl Into<String>) {
        self.notice = Some(Notice {
            kind,
            text: text.into(),
        });
    }

    fn active_task_count(&self) -> usize {
        usize::from(self.download.active)
            + usize::from(self.java_download.active)
            + usize::from(self.java_disk_scan_running)
            + self.launching.len()
            + self
                .running
                .values()
                .filter(|view| view.status == GameStatus::Running)
                .count()
    }

    fn task_center_progress(&self) -> TaskCenterProgress {
        let mut progress = TaskCenterProgress::default();
        if self.download.active && self.download.stage.is_none() {
            let download = self.download.progress;
            if download.bytes_total > 0 {
                progress.bytes_downloaded = progress
                    .bytes_downloaded
                    .saturating_add(download.bytes_downloaded.min(download.bytes_total));
                progress.bytes_total = progress.bytes_total.saturating_add(download.bytes_total);
            } else if download.total_files > 0 {
                progress.files_completed = progress
                    .files_completed
                    .saturating_add(download.completed_files.min(download.total_files));
                progress.files_total = progress.files_total.saturating_add(download.total_files);
            }
        }
        if self.java_download.active
            && let Some(total) = self.java_download.total.filter(|total| *total > 0)
        {
            progress.bytes_downloaded = progress
                .bytes_downloaded
                .saturating_add(self.java_download.downloaded.min(total));
            progress.bytes_total = progress.bytes_total.saturating_add(total);
        }
        progress
    }

    fn task_progress_ring(
        id: &'static str,
        progress: TaskCenterProgress,
        active_count: usize,
        color: Hsla,
        size: f32,
        show_idle: bool,
    ) -> Option<AnyElement> {
        let percent = progress.fraction() * 100.0;
        let mut label = if size >= 70. {
            div().text_sm().font_bold()
        } else {
            div().text_xs().font_bold()
        };
        if progress.is_quantifiable() {
            label = label.child(format!("{percent:.0}%"));
            Some(
                ProgressCircle::new(id)
                    .value(percent)
                    .color(color)
                    .size(px(size))
                    .accessibility_label("任务总进度")
                    .child(label)
                    .into_any_element(),
            )
        } else if active_count > 0 {
            label = label.child("—");
            Some(
                ProgressCircle::new(id)
                    .loading(true)
                    .color(color)
                    .size(px(size))
                    .accessibility_label("任务总进度计算中")
                    .child(label)
                    .into_any_element(),
            )
        } else if show_idle {
            label = label.child("0%");
            Some(
                ProgressCircle::new(id)
                    .value(0.0)
                    .color(color)
                    .size(px(size))
                    .accessibility_label("任务总进度")
                    .child(label)
                    .into_any_element(),
            )
        } else {
            None
        }
    }

    fn record_recent_task(
        &mut self,
        category: TaskCategory,
        title: impl Into<String>,
        detail: impl Into<String>,
        outcome: TaskOutcome,
    ) {
        self.recent_tasks.insert(
            0,
            RecentTask {
                category,
                title: title.into(),
                detail: detail.into(),
                outcome,
                finished_at: Local::now(),
            },
        );
        self.recent_tasks.truncate(40);
    }

    fn handle_event(&mut self, event: UiEvent, cx: &mut Context<Self>) {
        match event {
            UiEvent::VersionsLoaded(result) => {
                self.versions_loading = false;
                match result {
                    Ok(manifest) => {
                        let count = manifest.versions.len();
                        self.versions = manifest.versions;
                        self.versions_loaded = true;
                        self.set_notice(
                            NoticeKind::Success,
                            format!("已载入 {count} 个 Minecraft 版本"),
                        );
                    }
                    Err(error) => {
                        self.set_notice(NoticeKind::Error, format!("版本列表加载失败：{error}"))
                    }
                }
            }
            UiEvent::VersionsWarmed(manifest) => {
                if !self.versions_loaded {
                    self.versions = manifest.versions;
                    self.versions_loaded = true;
                }
            }
            UiEvent::Download(event) => {
                if self.apply_download_event(event) {
                    cx.notify();
                }
                return;
            }
            UiEvent::InstallFinished {
                instance_id,
                result,
            } => {
                let task_label = self.download.task_label.clone();
                self.download.active = false;
                self.download.paused = false;
                self.download.cancelling = false;
                self.download.control = None;
                self.download.stage = None;
                self.download.last_progress_notify = None;
                match result {
                    Ok(InstanceInstallOutcome { installed, loader }) => {
                        if let Some(loader) = loader {
                            let detail = format!(
                                "{} {} 安装完成",
                                loader.kind.label(),
                                loader.loader_version
                            );
                            match self.apply_installed_loader(&instance_id, loader) {
                                Ok(notice) => {
                                    self.record_recent_task(
                                        TaskCategory::Download,
                                        task_label,
                                        detail,
                                        TaskOutcome::Completed,
                                    );
                                    self.set_notice(NoticeKind::Success, notice);
                                }
                                Err(error) => {
                                    self.record_recent_task(
                                        TaskCategory::Download,
                                        task_label,
                                        error.clone(),
                                        TaskOutcome::Failed,
                                    );
                                    self.set_notice(NoticeKind::Error, error);
                                }
                            }
                        } else {
                            let detail = format!("{} 安装完成", installed.version_id);
                            self.selected_instance_id = Some(instance_id);
                            self.record_recent_task(
                                TaskCategory::Download,
                                task_label,
                                detail,
                                TaskOutcome::Completed,
                            );
                            self.set_notice(
                                NoticeKind::Success,
                                format!("{} 安装完成，可以启动", installed.version_id),
                            );
                        }
                    }
                    Err(TaskError::Cancelled) => {
                        self.record_recent_task(
                            TaskCategory::Download,
                            task_label,
                            "下载已取消，已保留临时分片以便续传",
                            TaskOutcome::Cancelled,
                        );
                        self.set_notice(NoticeKind::Info, "下载已取消，已保留临时分片以便下次续传")
                    }
                    Err(TaskError::Message(error)) => {
                        let detail = format!("安装失败：{error}");
                        self.record_recent_task(
                            TaskCategory::Download,
                            task_label,
                            detail.clone(),
                            TaskOutcome::Failed,
                        );
                        self.set_notice(NoticeKind::Error, detail)
                    }
                }
            }
            UiEvent::LoaderInstallFinished {
                instance_id,
                result,
            } => {
                let task_label = self.download.task_label.clone();
                self.download.active = false;
                self.download.paused = false;
                self.download.cancelling = false;
                self.download.control = None;
                self.download.stage = None;
                self.download.last_progress_notify = None;
                match result {
                    Ok(installed) => {
                        let detail = format!(
                            "{} {} 安装完成",
                            installed.kind.label(),
                            installed.loader_version
                        );
                        match self.apply_installed_loader(&instance_id, installed) {
                            Ok(notice) => {
                                self.record_recent_task(
                                    TaskCategory::Download,
                                    task_label,
                                    detail,
                                    TaskOutcome::Completed,
                                );
                                self.set_notice(NoticeKind::Success, notice);
                            }
                            Err(error) => {
                                self.record_recent_task(
                                    TaskCategory::Download,
                                    task_label,
                                    error.clone(),
                                    TaskOutcome::Failed,
                                );
                                self.set_notice(NoticeKind::Error, error);
                            }
                        }
                    }
                    Err(TaskError::Cancelled) => {
                        self.record_recent_task(
                            TaskCategory::Download,
                            task_label,
                            "加载器安装已取消",
                            TaskOutcome::Cancelled,
                        );
                        self.set_notice(NoticeKind::Info, "加载器安装已取消，原实例版本保持不变");
                    }
                    Err(TaskError::Message(error)) => {
                        let detail = format!("加载器安装失败：{error}");
                        self.record_recent_task(
                            TaskCategory::Download,
                            task_label,
                            detail.clone(),
                            TaskOutcome::Failed,
                        );
                        self.set_notice(NoticeKind::Error, detail);
                    }
                }
            }
            UiEvent::ContentSearchFinished {
                request_id,
                kind,
                result,
            } => {
                if request_id == self.content_search_request && kind == self.content_kind {
                    self.content_loading = false;
                    match result {
                        Ok(search) => {
                            let ContentSearchResult {
                                hits,
                                total_hits,
                                warnings,
                            } = search;
                            self.content_results = hits;
                            self.content_total_hits = total_hits;
                            self.content_warnings = warnings;
                            self.content_loaded = true;
                        }
                        Err(TaskError::Cancelled) => {
                            self.content_warnings.clear();
                            self.set_notice(NoticeKind::Info, "Modrinth 搜索已取消");
                        }
                        Err(TaskError::Message(error)) => {
                            self.content_loaded = false;
                            self.content_warnings.clear();
                            self.set_notice(
                                NoticeKind::Error,
                                format!("Modrinth 搜索失败：{error}"),
                            );
                        }
                    }
                }
            }
            UiEvent::ContentInstallFinished { project_id, result } => {
                let task_label = self.download.task_label.clone();
                self.download.active = false;
                self.download.paused = false;
                self.download.cancelling = false;
                self.download.control = None;
                self.download.stage = None;
                self.download.last_progress_notify = None;
                if self.content_install_project.as_deref() == Some(project_id.as_str()) {
                    self.content_install_project = None;
                }
                match result {
                    Ok(outcome) => {
                        let detail = if outcome.extracted_overrides > 0 {
                            format!(
                                "{} {} 安装完成：下载 {} 个文件，解压 {} 个覆盖文件",
                                outcome.project_title,
                                outcome.version_name,
                                outcome.downloaded_files,
                                outcome.extracted_overrides
                            )
                        } else {
                            format!(
                                "{} {} 安装完成：下载 {} 个文件",
                                outcome.project_title,
                                outcome.version_name,
                                outcome.downloaded_files
                            )
                        };
                        self.record_recent_task(
                            TaskCategory::Download,
                            task_label,
                            detail.clone(),
                            TaskOutcome::Completed,
                        );
                        self.set_notice(NoticeKind::Success, detail);
                    }
                    Err(TaskError::Cancelled) => {
                        self.record_recent_task(
                            TaskCategory::Download,
                            task_label,
                            "内容下载已取消，已保留临时分片以便续传",
                            TaskOutcome::Cancelled,
                        );
                        self.set_notice(
                            NoticeKind::Info,
                            "内容下载已取消，已保留临时分片以便下次续传",
                        );
                    }
                    Err(TaskError::Message(error)) => {
                        let detail = format!("内容安装失败：{error}");
                        self.record_recent_task(
                            TaskCategory::Download,
                            task_label,
                            detail.clone(),
                            TaskOutcome::Failed,
                        );
                        self.set_notice(NoticeKind::Error, detail);
                    }
                }
            }
            UiEvent::AuthSucceeded { record, session } => {
                let name = record.username.clone();
                let persisted = session.persisted;
                self.sessions.insert(record.id.clone(), session);
                self.accounts.upsert(record.clone());
                self.accounts.active_account_id = Some(record.id);
                if let Err(error) = save_accounts(self.paths.accounts_file(), &self.accounts) {
                    self.set_notice(NoticeKind::Error, format!("账户已登录但保存失败：{error}"));
                } else if persisted {
                    self.set_notice(
                        NoticeKind::Success,
                        format!("账户 {name} 已登录并设为当前账户"),
                    );
                } else {
                    self.set_notice(
                        NoticeKind::Info,
                        format!("账户 {name} 已登录；系统凭据库不可用，令牌仅在本次会话保存"),
                    );
                }
            }
            UiEvent::AuthFailed(error) => {
                self.set_notice(NoticeKind::Error, format!("登录失败：{error}"))
            }
            UiEvent::GameStarted {
                instance_id,
                result,
            } => {
                self.launching.remove(&instance_id);
                let instance_name = self
                    .instances
                    .get(&instance_id)
                    .map(|instance| instance.name.clone())
                    .unwrap_or_else(|| instance_id.clone());
                match result {
                    Ok(game) => {
                        let pid = game.pid;
                        self.running.insert(
                            instance_id.clone(),
                            RunningView {
                                game,
                                status: GameStatus::Running,
                            },
                        );
                        self.selected_instance_id = Some(instance_id.clone());
                        if let Some(record) = self
                            .instances
                            .instances
                            .iter_mut()
                            .find(|instance| instance.id == instance_id)
                        {
                            record.last_played_at = Some(Utc::now());
                        }
                        if let Err(error) =
                            save_instances(self.paths.instances_file(), &self.instances)
                        {
                            tracing::warn!(%error, "failed to persist last played instance");
                        }
                        let detail = pid.map_or_else(
                            || "游戏进程已启动".to_owned(),
                            |pid| format!("游戏进程已启动（PID {pid}）"),
                        );
                        self.record_recent_task(
                            TaskCategory::Launch,
                            format!("启动 {instance_name}"),
                            detail,
                            TaskOutcome::Completed,
                        );
                        self.set_notice(NoticeKind::Success, "Minecraft 已启动");
                    }
                    Err(error) => {
                        let detail = format!("启动失败：{error}");
                        self.record_recent_task(
                            TaskCategory::Launch,
                            format!("启动 {instance_name}"),
                            detail.clone(),
                            TaskOutcome::Failed,
                        );
                        self.set_notice(NoticeKind::Error, detail);
                    }
                }
            }
            UiEvent::GameStatus {
                instance_id,
                status,
            } => {
                let was_running = self
                    .running
                    .get(&instance_id)
                    .is_some_and(|view| view.status == GameStatus::Running);
                if let Some(view) = self.running.get_mut(&instance_id) {
                    view.status = status.clone();
                }
                let instance_name = self
                    .instances
                    .get(&instance_id)
                    .map(|instance| instance.name.clone())
                    .unwrap_or(instance_id);
                match status {
                    GameStatus::Exited { code, success } => {
                        let code_text =
                            code.map_or_else(|| "未知".to_owned(), |value| value.to_string());
                        let detail = if success {
                            format!("游戏已退出（退出码 {code_text}）")
                        } else {
                            format!("游戏异常退出（退出码 {code_text}）")
                        };
                        if was_running {
                            self.record_recent_task(
                                TaskCategory::Launch,
                                format!("运行 {instance_name}"),
                                detail,
                                if success {
                                    TaskOutcome::Completed
                                } else {
                                    TaskOutcome::Failed
                                },
                            );
                        }
                        if success {
                            self.set_notice(NoticeKind::Info, "游戏已正常退出");
                        } else {
                            self.set_notice(
                                NoticeKind::Error,
                                format!("游戏异常退出，退出码：{code_text}"),
                            );
                        }
                    }
                    GameStatus::Failed(error) => {
                        let detail = format!("游戏进程失败：{error}");
                        if was_running {
                            self.record_recent_task(
                                TaskCategory::Launch,
                                format!("运行 {instance_name}"),
                                detail.clone(),
                                TaskOutcome::Failed,
                            );
                        }
                        self.set_notice(NoticeKind::Error, detail);
                    }
                    GameStatus::Running => {}
                }
            }
            UiEvent::MinecraftFolderPicked(path) => {
                self.pending_minecraft_root = Some(path);
                self.notice = None;
            }
            UiEvent::JavaFilePicked(path) => {
                self.pending_java_path = Some(path);
                self.notice = None;
            }
            UiEvent::SkinFilePicked { account_id, path } => {
                self.handle_skin_file_picked(account_id, path);
            }
            UiEvent::JavaDiscovered(installations) => {
                self.merge_java_installations(installations);
                self.java_scan_running = false;
                self.java_scan_completed = true;
            }
            UiEvent::JavaDiskScanProgress(progress) => {
                self.java_disk_scan_inspecting = progress.root.as_os_str().is_empty();
                self.java_disk_scan_current = Some(progress.current);
                self.java_disk_scan_directories = progress.scanned_directories;
                self.java_disk_scan_candidates = progress.candidate_count;
            }
            UiEvent::JavaDiskScanFinished {
                installations,
                scanned_directories,
                cancelled,
                error,
            } => {
                let found = installations.len();
                self.merge_java_installations(installations);
                self.java_disk_scan_running = false;
                self.java_disk_scan_inspecting = false;
                self.java_disk_scan_current = None;
                self.java_disk_scan_cancel = None;
                if let Some(error) = error {
                    let detail = format!("扫描失败：{error}");
                    self.record_recent_task(
                        TaskCategory::Scan,
                        "全盘 Java 扫描",
                        detail,
                        TaskOutcome::Failed,
                    );
                    self.set_notice(NoticeKind::Error, format!("全盘 Java 扫描失败：{error}"));
                } else if cancelled {
                    let detail = format!("扫描已取消，已检查 {scanned_directories} 个目录");
                    self.record_recent_task(
                        TaskCategory::Scan,
                        "全盘 Java 扫描",
                        detail,
                        TaskOutcome::Cancelled,
                    );
                    self.set_notice(
                        NoticeKind::Info,
                        format!("全盘扫描已取消，已检查 {scanned_directories} 个目录"),
                    );
                } else {
                    let detail = format!("检查 {scanned_directories} 个目录，识别 {found} 个 Java");
                    self.record_recent_task(
                        TaskCategory::Scan,
                        "全盘 Java 扫描",
                        detail,
                        TaskOutcome::Completed,
                    );
                    self.set_notice(
                        NoticeKind::Success,
                        format!(
                            "全盘扫描完成：检查 {scanned_directories} 个目录，识别 {found} 个 Java"
                        ),
                    );
                }
            }
            UiEvent::JavaDownload(event) => {
                self.apply_java_download_event(event);
            }
            UiEvent::JavaDownloadFinished { major, result } => {
                let task_title = format!("Java {major} 下载");
                self.java_download.active = false;
                self.java_download.cancel = None;
                match result {
                    Ok(downloaded) => {
                        let source = downloaded.source.label();
                        let path = downloaded.installation.path.clone();
                        self.merge_java_installations(vec![downloaded.installation]);
                        self.settings.default_java_path = Some(path.clone());
                        self.pending_java_path = Some(path);
                        self.java_download.stage = format!("Java {major} 下载完成（{source}）");
                        self.java_download
                            .recent
                            .push(format!("下载完成：Java {major}（{source}）"));
                        if let Err(error) =
                            save_settings(self.paths.settings_file(), &self.settings)
                        {
                            let detail = format!(
                                "Java {major} 下载完成（{source}），但默认 Java 保存失败：{error}"
                            );
                            self.record_recent_task(
                                TaskCategory::Java,
                                task_title,
                                detail,
                                TaskOutcome::Completed,
                            );
                            self.set_notice(
                                NoticeKind::Error,
                                format!("Java 已下载，但默认 Java 保存失败：{error}"),
                            );
                        } else {
                            let detail =
                                format!("Java {major} 下载完成（{source}），已设为默认 Java");
                            self.record_recent_task(
                                TaskCategory::Java,
                                task_title,
                                detail,
                                TaskOutcome::Completed,
                            );
                            self.set_notice(
                                NoticeKind::Success,
                                format!("Java {major} 下载完成（{source}），已设为默认 Java"),
                            );
                        }
                    }
                    Err(TaskError::Cancelled) => {
                        self.java_download.stage = "下载已取消".into();
                        self.java_download.recent.push("下载已取消".into());
                        self.record_recent_task(
                            TaskCategory::Java,
                            task_title,
                            "Java 下载已取消",
                            TaskOutcome::Cancelled,
                        );
                        self.set_notice(NoticeKind::Info, "Java 下载已取消");
                    }
                    Err(TaskError::Message(error)) => {
                        self.java_download.stage = "下载失败".into();
                        self.java_download.recent.push(format!("下载失败：{error}"));
                        self.record_recent_task(
                            TaskCategory::Java,
                            task_title,
                            format!("Java 下载失败：{error}"),
                            TaskOutcome::Failed,
                        );
                        self.set_notice(NoticeKind::Error, format!("Java 下载失败：{error}"));
                    }
                }
            }
        }
        cx.notify();
    }

    fn apply_download_event(&mut self, event: DownloadEvent) -> bool {
        match event {
            DownloadEvent::TaskQueued { .. }
            | DownloadEvent::TaskStarted { .. }
            | DownloadEvent::TaskProgress { .. } => false,
            DownloadEvent::OfficialFallback { id } => {
                self.download
                    .recent
                    .push(format!("下载源回退：{id} → Mojang 官方源"));
                self.trim_recent_downloads();
                self.notice = Some(Notice {
                    kind: NoticeKind::Warning,
                    text: "镜像源下载失败，已切换到 Mojang 官方源继续下载。".into(),
                });
                true
            }
            DownloadEvent::TaskCompleted { id, reused } => {
                self.download.recent.push(if reused {
                    format!("已复用 {id}")
                } else {
                    format!("已完成 {id}")
                });
                self.trim_recent_downloads();
                true
            }
            DownloadEvent::TaskRetrying {
                id,
                attempt,
                message,
                delay_ms,
            } => {
                self.download.recent.push(format!(
                    "重试 {id} 第 {attempt} 次，{}ms 后继续：{message}",
                    delay_ms
                ));
                self.trim_recent_downloads();
                true
            }
            DownloadEvent::Stage { label } => {
                self.download.stage = Some(label);
                true
            }
            DownloadEvent::Overall(progress) => {
                self.download.progress = progress;
                let now = Instant::now();
                let should_notify = self
                    .download
                    .last_progress_notify
                    .is_none_or(|last| now.duration_since(last) >= Duration::from_millis(100));
                if should_notify {
                    self.download.last_progress_notify = Some(now);
                }
                should_notify
            }
        }
    }

    fn trim_recent_downloads(&mut self) {
        if self.download.recent.len() > 8 {
            let remove = self.download.recent.len() - 8;
            self.download.recent.drain(0..remove);
        }
    }
}

fn text_input(
    window: &mut Window,
    cx: &mut Context<LauncherApp>,
    placeholder: &'static str,
    initial: &str,
) -> Entity<InputState> {
    let state = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
    if !initial.is_empty() {
        state.update(cx, |state, cx| state.set_value(initial, window, cx));
    }
    state
}

fn password_input(
    window: &mut Window,
    cx: &mut Context<LauncherApp>,
    placeholder: &'static str,
) -> Entity<InputState> {
    let state = text_input(window, cx, placeholder, "");
    state.update(cx, |state, cx| state.set_masked(true, window, cx));
    state
}

fn brand_color(hex: u32) -> Hsla {
    rgb(hex).into()
}

fn apply_light_md3_palette(theme: &mut Theme) {
    theme.background = brand_color(0xFEF7FF);
    theme.foreground = brand_color(0x1D1B20);
    theme.popover = brand_color(0xF7F2FA);
    theme.popover_foreground = theme.foreground;
    theme.muted = brand_color(0xF3EDF7);
    theme.muted_foreground = brand_color(0x49454F);
    theme.border = brand_color(0xCAC4D0);
    theme.input = brand_color(0xE7E0EC);
    theme.ring = brand_color(0x6750A4);
    theme.caret = brand_color(0x6750A4);
    theme.selection = brand_color(0xEADDFF);
    theme.progress_bar = brand_color(0x6750A4);

    theme.primary = brand_color(0x6750A4);
    theme.primary_hover = brand_color(0x7761B2);
    theme.primary_active = brand_color(0x5B468E);
    theme.primary_foreground = brand_color(0xFFFFFF);
    theme.button_primary = theme.primary;
    theme.button_primary_hover = theme.primary_hover;
    theme.button_primary_active = theme.primary_active;
    theme.button_primary_foreground = theme.primary_foreground;

    theme.secondary = brand_color(0xE8DEF8);
    theme.secondary_hover = brand_color(0xDED2F2);
    theme.secondary_active = brand_color(0xD2C3E8);
    theme.secondary_foreground = brand_color(0x1D192B);
    theme.button = theme.secondary;
    theme.button_hover = theme.secondary_hover;
    theme.button_active = theme.secondary_active;
    theme.button_foreground = theme.secondary_foreground;
    theme.button_secondary = theme.secondary;
    theme.button_secondary_hover = theme.secondary_hover;
    theme.button_secondary_active = theme.secondary_active;
    theme.button_secondary_foreground = theme.secondary_foreground;

    theme.accent = brand_color(0xE8DEF8);
    theme.accent_foreground = brand_color(0x1D192B);
    theme.list_hover = brand_color(0xF3EDF7);
    theme.list_active = brand_color(0xEADDFF);

    theme.sidebar = brand_color(0xF3EDF7);
    theme.sidebar_foreground = brand_color(0x1D1B20);
    theme.sidebar_border = brand_color(0xCAC4D0);
    theme.sidebar_accent = brand_color(0xE8DEF8);
    theme.sidebar_accent_foreground = brand_color(0x1D192B);
    theme.sidebar_primary = brand_color(0x6750A4);
    theme.sidebar_primary_foreground = brand_color(0xFFFFFF);

    theme.success = brand_color(0x386A20);
    theme.success_hover = brand_color(0x2F5A1B);
    theme.success_active = brand_color(0x254815);
    theme.success_foreground = brand_color(0xFFFFFF);
    theme.button_success = theme.success;
    theme.button_success_hover = theme.success_hover;
    theme.button_success_active = theme.success_active;
    theme.button_success_foreground = theme.success_foreground;

    theme.danger = brand_color(0xB3261E);
    theme.danger_hover = brand_color(0x9A1F18);
    theme.danger_active = brand_color(0x7F1913);
    theme.danger_foreground = brand_color(0xFFFFFF);
    theme.button_danger = theme.danger;
    theme.button_danger_hover = theme.danger_hover;
    theme.button_danger_active = theme.danger_active;
    theme.button_danger_foreground = theme.danger_foreground;

    theme.warning = brand_color(0x7D5700);
    theme.warning_foreground = brand_color(0xFFFFFF);
    theme.scrollbar = theme.background;
    theme.scrollbar_thumb = brand_color(0xCAC4D0);
    theme.scrollbar_thumb_hover = brand_color(0x938F99);
    theme.switch = theme.primary;
    theme.switch_thumb = brand_color(0xFFFFFF);
}

fn apply_dark_md3_palette(theme: &mut Theme) {
    theme.background = brand_color(0x141218);
    theme.foreground = brand_color(0xE6E0E9);
    theme.popover = brand_color(0x211F26);
    theme.popover_foreground = theme.foreground;
    theme.muted = brand_color(0x2B2930);
    theme.muted_foreground = brand_color(0xCAC4D0);
    theme.border = brand_color(0x49454F);
    theme.input = brand_color(0x49454F);
    theme.ring = brand_color(0xD0BCFF);
    theme.caret = brand_color(0xD0BCFF);
    theme.selection = brand_color(0x4F378B);
    theme.progress_bar = brand_color(0xD0BCFF);

    theme.primary = brand_color(0xD0BCFF);
    theme.primary_hover = brand_color(0xDCCBFF);
    theme.primary_active = brand_color(0xC4AEF5);
    theme.primary_foreground = brand_color(0x381E72);
    theme.button_primary = theme.primary;
    theme.button_primary_hover = theme.primary_hover;
    theme.button_primary_active = theme.primary_active;
    theme.button_primary_foreground = theme.primary_foreground;

    theme.secondary = brand_color(0x4A4458);
    theme.secondary_hover = brand_color(0x564F64);
    theme.secondary_active = brand_color(0x625B71);
    theme.secondary_foreground = brand_color(0xE8DEF8);
    theme.button = theme.secondary;
    theme.button_hover = theme.secondary_hover;
    theme.button_active = theme.secondary_active;
    theme.button_foreground = theme.secondary_foreground;
    theme.button_secondary = theme.secondary;
    theme.button_secondary_hover = theme.secondary_hover;
    theme.button_secondary_active = theme.secondary_active;
    theme.button_secondary_foreground = theme.secondary_foreground;

    theme.accent = brand_color(0x4A4458);
    theme.accent_foreground = brand_color(0xE8DEF8);
    theme.list_hover = brand_color(0x2B2930);
    theme.list_active = brand_color(0x4F378B);

    theme.sidebar = brand_color(0x1D1B20);
    theme.sidebar_foreground = brand_color(0xE6E0E9);
    theme.sidebar_border = brand_color(0x49454F);
    theme.sidebar_accent = brand_color(0x4A4458);
    theme.sidebar_accent_foreground = brand_color(0xE8DEF8);
    theme.sidebar_primary = brand_color(0xD0BCFF);
    theme.sidebar_primary_foreground = brand_color(0x381E72);

    theme.success = brand_color(0x8FD18B);
    theme.success_hover = brand_color(0xA0DDA0);
    theme.success_active = brand_color(0x74BD70);
    theme.success_foreground = brand_color(0x073100);
    theme.button_success = theme.success;
    theme.button_success_hover = theme.success_hover;
    theme.button_success_active = theme.success_active;
    theme.button_success_foreground = theme.success_foreground;

    theme.danger = brand_color(0xF2B8B5);
    theme.danger_hover = brand_color(0xF7C6C3);
    theme.danger_active = brand_color(0xE5A29F);
    theme.danger_foreground = brand_color(0x601410);
    theme.button_danger = theme.danger;
    theme.button_danger_hover = theme.danger_hover;
    theme.button_danger_active = theme.danger_active;
    theme.button_danger_foreground = theme.danger_foreground;

    theme.warning = brand_color(0xFFB951);
    theme.warning_foreground = brand_color(0x402D00);
    theme.scrollbar = theme.background;
    theme.scrollbar_thumb = brand_color(0x49454F);
    theme.scrollbar_thumb_hover = brand_color(0x938F99);
    theme.switch = theme.primary;
    theme.switch_thumb = brand_color(0xE6E0E9);
}

fn apply_md3_accent_aliases(theme: &mut Theme) {
    theme.link = theme.primary;
    theme.link_hover = theme.primary_hover;
    theme.link_active = theme.primary_active;
    theme.info = theme.primary;
    theme.info_hover = theme.primary_hover;
    theme.info_active = theme.primary_active;
    theme.info_foreground = theme.primary_foreground;
    theme.button_info = theme.primary;
    theme.button_info_hover = theme.primary_hover;
    theme.button_info_active = theme.primary_active;
    theme.button_info_foreground = theme.primary_foreground;
    theme.list_active_border = theme.primary;
    theme.slider_bar = theme.primary;
    theme.slider_thumb = theme.primary_foreground;
}

fn apply_md3_palette(theme: &mut Theme) {
    if theme.is_dark() {
        apply_dark_md3_palette(theme);
    } else {
        apply_light_md3_palette(theme);
    }
    apply_md3_accent_aliases(theme);
    theme.radius = px(10.);
    theme.radius_lg = px(16.);
    theme.font_size = px(15.);
}

fn apply_theme(theme: ThemePreference, window: Option<&mut Window>, cx: &mut Context<LauncherApp>) {
    let mode = match theme {
        ThemePreference::Light => ThemeMode::Light,
        ThemePreference::Dark => ThemeMode::Dark,
        ThemePreference::System => window
            .as_ref()
            .map(|window| ThemeMode::from(window.appearance()))
            .unwrap_or(ThemeMode::Light),
    };
    Theme::change(mode, window, cx);
    Theme::update(cx, apply_md3_palette);
}

fn input_value(input: &Entity<InputState>, cx: &Context<LauncherApp>) -> String {
    input.read(cx).value().trim().to_owned()
}

impl LauncherApp {
    fn refresh_versions(&mut self, cx: &mut Context<Self>) {
        if self.versions_loading {
            return;
        }
        self.versions_loading = true;
        self.set_notice(NoticeKind::Info, "正在从 Mojang 获取版本列表…");
        let services = self.services.clone();
        let tx = self.event_tx.clone();
        self.runtime.spawn(async move {
            let result = services
                .fetch_manifest(true)
                .await
                .map_err(|error| error.to_string());
            let _ = tx.send(UiEvent::VersionsLoaded(result));
        });
        cx.notify();
    }

    fn selected_content_target(
        &self,
        kind: ContentKind,
    ) -> Option<(InstanceRecord, String, Option<String>)> {
        let record = self
            .selected_instance_id
            .as_deref()
            .and_then(|id| self.instances.get(id))
            .cloned()?;
        let layout = ContentLayout::isolated(record.content_root.clone(), record.game_dir.clone());
        let minecraft_version = record
            .minecraft_version
            .clone()
            .or_else(|| resolve_instance_minecraft_version(&layout, &record.version_id))?;
        let loader = if kind.requires_loader() {
            Some(normalize_modrinth_loader(record.loader.as_deref()?)?.to_owned())
        } else {
            None
        };
        Some((record, minecraft_version, loader))
    }

    fn invalidate_content_search(&mut self) {
        self.content_search_request = self.content_search_request.wrapping_add(1);
        self.content_results.clear();
        self.content_total_hits = 0;
        self.content_warnings.clear();
        self.content_loaded = false;
        self.content_loading = false;
    }

    fn search_content(&mut self, cx: &mut Context<Self>) {
        if self.content_loading {
            return;
        }
        let query = input_value(&self.inputs.content_search, cx);
        let kind = self.content_kind;
        let target = self.selected_content_target(kind);
        let minecraft_version = target.as_ref().map(|(_, version, _)| version.clone());
        let loader = target.as_ref().and_then(|(_, _, loader)| loader.clone());
        self.content_search_request = self.content_search_request.wrapping_add(1);
        let request_id = self.content_search_request;
        self.content_loading = true;
        self.content_loaded = false;
        self.content_results.clear();
        self.content_total_hits = 0;
        self.content_warnings.clear();
        self.notice = None;
        let services = self.services.clone();
        let tx = self.event_tx.clone();
        self.runtime.spawn(async move {
            let result = services
                .modrinth()
                .search(
                    &query,
                    kind,
                    minecraft_version.as_deref(),
                    loader.as_deref(),
                )
                .await
                .map_err(|error| TaskError::Message(error.to_string()));
            let _ = tx.send(UiEvent::ContentSearchFinished {
                request_id,
                kind,
                result,
            });
        });
        cx.notify();
    }

    fn set_content_kind(&mut self, kind: ContentKind, cx: &mut Context<Self>) {
        if self.content_kind == kind {
            return;
        }
        self.content_kind = kind;
        self.content_results.clear();
        self.content_total_hits = 0;
        self.content_warnings.clear();
        self.content_loaded = false;
        self.content_search_request = self.content_search_request.wrapping_add(1);
        self.search_content(cx);
    }

    fn install_content_project(&mut self, project: ContentProject, cx: &mut Context<Self>) {
        self.install_content_project_with_options(project, false, cx);
    }

    fn install_content_project_with_options(
        &mut self,
        project: ContentProject,
        bypass_shader_loader_check: bool,
        cx: &mut Context<Self>,
    ) {
        if self.download.active {
            self.set_notice(
                NoticeKind::Error,
                "已有下载任务正在进行，请先等待、暂停或取消",
            );
            cx.notify();
            return;
        }
        if !project.downloadable {
            self.set_notice(
                NoticeKind::Error,
                "该内容当前不可直接下载，启动器不会绕过作者的分发许可",
            );
            cx.notify();
            return;
        }
        let source = project.source;
        let kind = self.content_kind;
        let Some((record, minecraft_version, loader)) = self.selected_content_target(kind) else {
            let message = match self
                .selected_instance_id
                .as_deref()
                .and_then(|id| self.instances.get(id))
            {
                None => "请先选择一个实例",
                Some(instance)
                    if kind.requires_loader()
                        && normalize_modrinth_loader(
                            instance.loader.as_deref().unwrap_or_default(),
                        )
                        .is_none() =>
                {
                    "当前实例没有 Fabric、Forge、NeoForge 或 Quilt 加载器，请先切换到带加载器的实例"
                }
                Some(_) => "无法识别当前实例的 Minecraft 版本，请在实例页重新扫描本机实例",
            };
            self.set_notice(NoticeKind::Error, message);
            cx.notify();
            return;
        };
        if self
            .running
            .get(&record.id)
            .is_some_and(|view| view.status == GameStatus::Running)
        {
            self.set_notice(
                NoticeKind::Error,
                "当前实例正在运行，请先退出游戏再安装内容",
            );
            cx.notify();
            return;
        }
        if kind == ContentKind::Shader
            && !bypass_shader_loader_check
            && !record.skip_shader_loader_check
        {
            let layout =
                ContentLayout::isolated(record.content_root.clone(), record.game_dir.clone());
            let inspection = inspect_shader_loader(&layout, &minecraft_version, &record.version_id);
            if !inspection.has_loader() {
                self.pending_shader_install = Some(PendingShaderInstall {
                    project,
                    instance_id: record.id,
                    instance_name: record.name,
                    minecraft_version,
                    requirement: inspection.requirement,
                });
                self.notice = None;
                cx.notify();
                return;
            }
        }

        let project_id = project.id.clone();
        let project_title = project.title.clone();
        let control = DownloadControl::new();
        self.content_install_project = Some(project_id.clone());
        self.download = DownloadUi {
            active: true,
            paused: false,
            cancelling: false,
            control: Some(control.clone()),
            progress: DownloadProgress::default(),
            stage: None,
            task_label: format!("{} {} · {}", source.label(), kind.label(), project_title),
            recent: Vec::new(),
            last_progress_notify: None,
        };
        self.set_notice(
            NoticeKind::Info,
            format!(
                "正在准备将 {}（{}）安装到实例 {}…",
                project_title,
                source.label(),
                record.name
            ),
        );
        let services = self.services.clone();
        let tx = self.event_tx.clone();
        let request = ContentInstallRequest {
            project_id: project_id.clone(),
            project_title,
            layout: ContentLayout::isolated(record.content_root, record.game_dir),
            minecraft_version,
            loader: loader.unwrap_or_default(),
        };
        self.runtime.spawn(async move {
            let (download_tx, mut download_rx) = mpsc::unbounded_channel::<DownloadEvent>();
            let forward_tx = tx.clone();
            let forward = tokio::spawn(async move {
                while let Some(event) = download_rx.recv().await {
                    let _ = forward_tx.send(UiEvent::Download(event));
                }
            });
            let result = match (source, kind) {
                (ContentSource::Modrinth, ContentKind::Mod) => {
                    services
                        .modrinth()
                        .install_mod(request, control, Some(download_tx))
                        .await
                }
                (ContentSource::Modrinth, ContentKind::Modpack) => {
                    services
                        .modrinth()
                        .install_modpack(request, control, Some(download_tx))
                        .await
                }
                (ContentSource::Modrinth, ContentKind::ResourcePack) => {
                    services
                        .modrinth()
                        .install_resource_pack(request, control, Some(download_tx))
                        .await
                }
                (ContentSource::Modrinth, ContentKind::Shader) => {
                    services
                        .modrinth()
                        .install_shader(request, control, Some(download_tx))
                        .await
                }
                (ContentSource::CurseForge, ContentKind::Mod) => {
                    services
                        .curseforge()
                        .install_mod(request, control, Some(download_tx))
                        .await
                }
                (ContentSource::CurseForge, ContentKind::Modpack) => {
                    services
                        .curseforge()
                        .install_modpack(request, control, Some(download_tx))
                        .await
                }
                (ContentSource::CurseForge, ContentKind::ResourcePack | ContentKind::Shader) => {
                    Err(CoreError::Other(
                        "CurseForge 资源包与光影当前暂时未开放".into(),
                    ))
                }
            }
            .map_err(|error| match error {
                CoreError::Cancelled => TaskError::Cancelled,
                other => TaskError::Message(other.to_string()),
            });
            forward.abort();
            let _ = tx.send(UiEvent::ContentInstallFinished { project_id, result });
        });
        cx.notify();
    }

    fn confirm_pending_shader_install(
        &mut self,
        remember_unknown_loader: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(pending) = self.pending_shader_install.take() else {
            return;
        };
        if remember_unknown_loader {
            let Some(index) = self
                .instances
                .instances
                .iter()
                .position(|instance| instance.id == pending.instance_id)
            else {
                self.set_notice(NoticeKind::Error, "找不到要安装光影的实例");
                cx.notify();
                return;
            };
            let previous = self.instances.instances[index].skip_shader_loader_check;
            self.instances.instances[index].skip_shader_loader_check = true;
            if let Err(error) = save_instances(self.paths.instances_file(), &self.instances) {
                self.instances.instances[index].skip_shader_loader_check = previous;
                self.pending_shader_install = Some(pending);
                self.set_notice(NoticeKind::Error, format!("保存实例设置失败：{error}"));
                cx.notify();
                return;
            }
        }
        self.install_content_project_with_options(pending.project, true, cx);
    }

    fn install_pending_shader_loader(&mut self, cx: &mut Context<Self>) {
        let Some(pending) = self.pending_shader_install.take() else {
            return;
        };
        if self.download.active {
            self.pending_shader_install = Some(pending);
            self.set_notice(
                NoticeKind::Error,
                "已有下载任务正在进行，请先等待、暂停或取消",
            );
            cx.notify();
            return;
        }
        let Some(record) = self.instances.get(&pending.instance_id).cloned() else {
            self.set_notice(NoticeKind::Error, "找不到要安装光影的实例");
            cx.notify();
            return;
        };
        let instance_loader = record
            .loader
            .as_deref()
            .and_then(normalize_modrinth_loader)
            .map(ToOwned::to_owned);
        let requires_forge = pending.requirement == ShaderLoaderRequirement::OptiFine;
        if requires_forge && instance_loader.as_deref() != Some("forge") {
            self.set_notice(
                NoticeKind::Error,
                "Minecraft 1.14 以下自动安装 OptiFine 需要 Forge 实例，请先安装 Forge 后重试",
            );
            cx.notify();
            return;
        }
        if !requires_forge && instance_loader.is_none() {
            self.set_notice(
                NoticeKind::Error,
                "当前实例没有 Fabric、Forge、NeoForge 或 Quilt 加载器，无法自动安装 Sodium + Iris",
            );
            cx.notify();
            return;
        }

        let request_loader = instance_loader.unwrap_or_default();
        let project_id = pending.project.id.clone();
        let project_title = pending.project.title.clone();
        let loader_label = pending.requirement.label();
        let control = DownloadControl::new();
        self.content_install_project = Some(project_id.clone());
        self.download = DownloadUi {
            active: true,
            paused: false,
            cancelling: false,
            control: Some(control.clone()),
            progress: DownloadProgress::default(),
            stage: None,
            task_label: format!("光影加载器与光影 · {project_title}"),
            recent: Vec::new(),
            last_progress_notify: None,
        };
        self.set_notice(
            NoticeKind::Info,
            format!("正在安装 {loader_label} 并准备安装光影…"),
        );
        let services = self.services.clone();
        let tx = self.event_tx.clone();
        let layout = ContentLayout::isolated(record.content_root, record.game_dir);
        self.runtime.spawn(async move {
            let (download_tx, mut download_rx) = mpsc::unbounded_channel::<DownloadEvent>();
            let forward_tx = tx.clone();
            let forward = tokio::spawn(async move {
                while let Some(event) = download_rx.recv().await {
                    let _ = forward_tx.send(UiEvent::Download(event));
                }
            });
            let result = async {
                let loader_files = match pending.requirement {
                    ShaderLoaderRequirement::SodiumIris => {
                        services
                            .modrinth()
                            .install_mod(
                                ContentInstallRequest {
                                    project_id: "AANobbMI".into(),
                                    project_title: "Sodium".into(),
                                    layout: layout.clone(),
                                    minecraft_version: pending.minecraft_version.clone(),
                                    loader: request_loader.clone(),
                                },
                                control.clone(),
                                Some(download_tx.clone()),
                            )
                            .await?;
                        services
                            .modrinth()
                            .install_mod(
                                ContentInstallRequest {
                                    project_id: "YL57xq9U".into(),
                                    project_title: "Iris Shaders".into(),
                                    layout: layout.clone(),
                                    minecraft_version: pending.minecraft_version.clone(),
                                    loader: request_loader.clone(),
                                },
                                control.clone(),
                                Some(download_tx.clone()),
                            )
                            .await?;
                        2usize
                    }
                    ShaderLoaderRequirement::OptiFine => {
                        download_optifine_jar(
                            services.network(),
                            &layout,
                            &pending.minecraft_version,
                            control.clone(),
                            Some(download_tx.clone()),
                        )
                        .await?;
                        1usize
                    }
                };

                let mut outcome = services
                    .modrinth()
                    .install_shader(
                        ContentInstallRequest {
                            project_id: pending.project.id,
                            project_title: pending.project.title,
                            layout,
                            minecraft_version: pending.minecraft_version,
                            loader: request_loader,
                        },
                        control,
                        Some(download_tx),
                    )
                    .await?;
                outcome.downloaded_files = outcome.downloaded_files.saturating_add(loader_files);
                Ok::<ContentInstallOutcome, CoreError>(outcome)
            }
            .await
            .map_err(|error| match error {
                CoreError::Cancelled => TaskError::Cancelled,
                other => TaskError::Message(other.to_string()),
            });
            forward.abort();
            let _ = tx.send(UiEvent::ContentInstallFinished { project_id, result });
        });
        cx.notify();
    }

    fn render_shader_loader_dialog(
        &self,
        pending: &PendingShaderInstall,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let border = cx.theme().border;
        let muted = cx.theme().muted;
        let muted_fg = cx.theme().muted_foreground;
        let warning = cx.theme().warning;
        let project_title = pending.project.title.clone();
        let instance_name = pending.instance_name.clone();
        let minecraft_version = pending.minecraft_version.clone();
        let required_loader = pending.requirement.label();

        div()
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .p_8()
            .bg(gpui::black().opacity(0.38))
            .occlude()
            .child(
                Self::panel(cx)
                    .id("shader-loader-dialog")
                    .w(px(680.))
                    .gap_5()
                    .p_6()
                    .child(
                        h_flex()
                            .gap_4()
                            .items_center()
                            .child(
                                div()
                                    .size(px(44.))
                                    .flex_shrink_0()
                                    .rounded(px(12.))
                                    .bg(warning.opacity(0.12))
                                    .border_1()
                                    .border_color(warning.opacity(0.35))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_lg()
                                    .font_bold()
                                    .text_color(warning)
                                    .child("!"),
                            )
                            .child(
                                v_flex()
                                    .gap_1()
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_xl()
                                            .font_bold()
                                            .child("未检测到光影加载器"),
                                    )
                                    .child(
                                        div()
                                            .text_sm()
                                            .text_color(muted_fg)
                                            .child(format!("即将安装：{project_title}")),
                                    ),
                            ),
                    )
                    .child(
                        v_flex()
                            .gap_3()
                            .child(
                                div().text_sm().child(format!(
                                    "实例“{instance_name}”没有检测到可用的光影加载器。光影包需要加载器才能正常加载。",
                                )),
                            )
                            .child(
                                div()
                                    .rounded(px(12.))
                                    .border_1()
                                    .border_color(border)
                                    .bg(muted)
                                    .px_4()
                                    .py_3()
                                    .child(
                                        v_flex()
                                            .gap_1()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(muted_fg)
                                                    .child("当前版本推荐"),
                                            )
                                            .child(
                                                div().text_sm().font_bold().child(format!(
                                                    "Minecraft {minecraft_version} · {required_loader}"
                                                )),
                                            ),
                                    ),
                            )
                            .child(
                                div().text_xs().text_color(muted_fg).child(
                                    "会识别 Sodium + Iris、Embeddium + Oculus、Rubidium + Oculus，以及旧版本的 OptiFine 与 ShadersMod。",
                                ),
                            )
                            .child(
                                div().text_xs().text_color(muted_fg).child(
                                    "现在安装会自动获取推荐加载器并继续安装光影；若实例缺少兼容的模组加载器，会提示先安装。",
                                ),
                            )
                            .child(
                                div().text_xs().text_color(muted_fg).child(
                                    "“我有未知的光影加载器”会记住到当前实例，之后不再提示；“仍要安装”只继续本次，下次仍会提示。",
                                ),
                            ),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .gap_3()
                            .justify_end()
                            .flex_wrap()
                            .child(
                                Button::new("shader-loader-install-anyway")
                                    .dialog_action()
                                    .ghost()
                                    .label("仍要安装")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.confirm_pending_shader_install(false, cx)
                                    })),
                            )
                            .child(
                                Button::new("shader-loader-unknown")
                                    .dialog_action()
                                    .secondary()
                                    .label("我有未知的光影加载器")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.confirm_pending_shader_install(true, cx)
                                    })),
                            )
                            .child(
                                Button::new("shader-loader-install-now")
                                    .dialog_action()
                                    .primary()
                                    .label("现在安装")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.install_pending_shader_loader(cx)
                                    })),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn create_and_install(&mut self, cx: &mut Context<Self>) {
        let version_id = input_value(&self.inputs.version_id, cx);
        if version_id.is_empty() {
            self.set_notice(NoticeKind::Error, "请填写要安装的 Minecraft 版本 ID");
            cx.notify();
            return;
        }
        let max_memory_mb = match input_value(&self.inputs.memory, cx).parse::<u32>() {
            Ok(value) if value >= 256 => value,
            _ => {
                self.set_notice(
                    NoticeKind::Error,
                    "最大内存必须是大于等于 256 的整数（MiB）",
                );
                cx.notify();
                return;
            }
        };
        let min_memory_mb = 512.min(max_memory_mb);
        let mut name = input_value(&self.inputs.instance_name, cx);
        if name.is_empty() {
            name = version_id.clone();
        }
        let id = format!(
            "instance-{}-{}",
            Utc::now().timestamp_millis(),
            self.instances.instances.len()
        );
        let game_base = self.settings.effective_minecraft_root(&self.paths);
        let (mode, content_root, game_dir) = if self.instance_isolated {
            (
                GameDirectoryMode::Isolated,
                self.paths.data_dir().join("content"),
                game_base.join("instances").join(&id),
            )
        } else {
            (GameDirectoryMode::Shared, game_base.clone(), game_base)
        };
        let jvm_args = split_arguments(&input_value(&self.inputs.jvm_args, cx));
        let minecraft_version = Some(version_id.clone());
        let record = InstanceRecord {
            id,
            name,
            version_id,
            minecraft_version,
            mode,
            game_dir,
            content_root,
            java_path: None,
            min_memory_mb: Some(min_memory_mb),
            max_memory_mb: Some(max_memory_mb),
            jvm_args,
            created_at: Utc::now(),
            last_played_at: None,
            source: InstanceSource::Managed,
            loader: None,
            favorite: false,
            skip_shader_loader_check: false,
        };
        let loader = self.instance_loader_kind.map(|kind| {
            let version = input_value(&self.inputs.instance_loader_version, cx);
            LoaderInstallSelection {
                kind,
                version: (!version.is_empty()).then_some(version),
            }
        });
        self.start_install(record, loader, cx);
    }

    fn install_existing(&mut self, instance_id: &str, cx: &mut Context<Self>) {
        let Some(record) = self.instances.get(instance_id).cloned() else {
            self.set_notice(NoticeKind::Error, "找不到要安装的实例");
            cx.notify();
            return;
        };
        self.start_install(record, None, cx);
    }

    fn start_install(
        &mut self,
        mut record: InstanceRecord,
        loader: Option<LoaderInstallSelection>,
        cx: &mut Context<Self>,
    ) {
        if self.download.active {
            self.set_notice(
                NoticeKind::Error,
                "已有下载任务正在进行，请先等待、暂停或取消",
            );
            cx.notify();
            return;
        }
        if record.minecraft_version.is_none() {
            let layout =
                ContentLayout::isolated(record.content_root.clone(), record.game_dir.clone());
            record.minecraft_version =
                resolve_instance_minecraft_version(&layout, &record.version_id);
        }
        self.instances.upsert(record.clone());
        if let Err(error) = save_instances(self.paths.instances_file(), &self.instances) {
            self.set_notice(NoticeKind::Error, format!("实例保存失败：{error}"));
            cx.notify();
            return;
        }
        self.selected_instance_id = Some(record.id.clone());
        self.invalidate_content_search();
        let control = DownloadControl::new();
        let task_label = match loader.as_ref().map(|selection| selection.kind) {
            Some(kind) => format!("Minecraft {} · {}", record.version_id, kind.label()),
            None => format!("Minecraft {}", record.version_id),
        };
        self.download = DownloadUi {
            active: true,
            paused: false,
            cancelling: false,
            control: Some(control.clone()),
            progress: DownloadProgress::default(),
            stage: None,
            task_label,
            recent: Vec::new(),
            last_progress_notify: None,
        };
        self.notice = None;

        let services = self.services.clone();
        let tx = self.event_tx.clone();
        let cache_dir = self.paths.cache_dir().to_path_buf();
        let instance_id = record.id.clone();
        let java_path = record
            .java_path
            .clone()
            .or_else(|| self.settings.default_java_path.clone());
        let minecraft_version = record.version_id.clone();
        let layout = ContentLayout::isolated(record.content_root, record.game_dir);
        let request = InstallRequest {
            version_id: minecraft_version.clone(),
            layout: layout.clone(),
            cache_dir: cache_dir.clone(),
            force_metadata_refresh: true,
        };
        self.runtime.spawn(async move {
            let (download_tx, mut download_rx) = mpsc::unbounded_channel::<DownloadEvent>();
            let forward_tx = tx.clone();
            let forward = tokio::spawn(async move {
                while let Some(event) = download_rx.recv().await {
                    let _ = forward_tx.send(UiEvent::Download(event));
                }
            });
            let result = async {
                let installed = services
                    .installer()
                    .install_version(request, control.clone(), Some(download_tx.clone()))
                    .await?;
                let loader = if let Some(selection) = loader {
                    match services
                        .loader()
                        .install(
                            LoaderInstallRequest {
                                kind: selection.kind,
                                minecraft_version,
                                loader_version: selection.version,
                                layout,
                                cache_dir,
                                java_path,
                            },
                            control,
                            Some(download_tx),
                        )
                        .await
                    {
                        Ok(loader) => Some(loader),
                        Err(CoreError::Cancelled) => return Err(CoreError::Cancelled),
                        Err(error) => {
                            return Err(CoreError::Other(format!(
                                "Minecraft 已安装，但加载器安装失败：{error}"
                            )));
                        }
                    }
                } else {
                    None
                };
                Ok::<_, CoreError>(InstanceInstallOutcome { installed, loader })
            }
            .await
            .map_err(|error| match error {
                CoreError::Cancelled => TaskError::Cancelled,
                other => TaskError::Message(other.to_string()),
            });
            forward.abort();
            let _ = tx.send(UiEvent::InstallFinished {
                instance_id,
                result,
            });
        });
        cx.notify();
    }

    fn apply_installed_loader(
        &mut self,
        instance_id: &str,
        installed: InstalledLoader,
    ) -> std::result::Result<String, String> {
        let label = installed.kind.label();
        let notice = format!(
            "{} {} 已安装，实例版本已切换为 {}",
            label, installed.loader_version, installed.version_id
        );
        {
            let Some(record) = self
                .instances
                .instances
                .iter_mut()
                .find(|instance| instance.id == instance_id)
            else {
                return Err("加载器文件已安装，但找不到对应的实例记录".into());
            };
            record.version_id = installed.version_id;
            record.minecraft_version = Some(installed.minecraft_version);
            record.loader = Some(label.to_owned());
        }
        self.selected_instance_id = Some(instance_id.to_owned());
        self.invalidate_content_search();
        save_instances(self.paths.instances_file(), &self.instances)
            .map_err(|error| format!("加载器已安装，但实例保存失败：{error}"))?;
        Ok(notice)
    }

    fn install_loader(&mut self, cx: &mut Context<Self>) {
        if self.download.active {
            self.set_notice(
                NoticeKind::Error,
                "已有下载或安装任务正在进行，请先等待或取消",
            );
            cx.notify();
            return;
        }
        let Some(instance) = self
            .selected_instance_id
            .as_deref()
            .and_then(|id| self.instances.get(id))
            .cloned()
        else {
            self.set_notice(NoticeKind::Error, "请先选择要安装加载器的实例");
            cx.notify();
            return;
        };
        if self
            .running
            .get(&instance.id)
            .is_some_and(|view| view.status == GameStatus::Running)
        {
            self.set_notice(
                NoticeKind::Error,
                "运行中的实例不能安装加载器，请先停止游戏",
            );
            cx.notify();
            return;
        }
        let layout =
            ContentLayout::isolated(instance.content_root.clone(), instance.game_dir.clone());
        let Some(minecraft_version) = instance
            .minecraft_version
            .clone()
            .or_else(|| resolve_instance_minecraft_version(&layout, &instance.version_id))
        else {
            self.set_notice(
                NoticeKind::Error,
                "无法确定该实例的 Minecraft 版本，请先修复原版版本元数据",
            );
            cx.notify();
            return;
        };

        let kind = self.loader_kind;
        let requested = input_value(&self.inputs.loader_version, cx);
        let loader_version = (!requested.is_empty()).then_some(requested);
        let java_path = instance
            .java_path
            .clone()
            .or_else(|| self.settings.default_java_path.clone());
        let control = DownloadControl::new();
        self.download = DownloadUi {
            active: true,
            paused: false,
            cancelling: false,
            control: Some(control.clone()),
            progress: DownloadProgress::default(),
            stage: None,
            task_label: format!("{}（Minecraft {}）", kind.label(), minecraft_version),
            recent: Vec::new(),
            last_progress_notify: None,
        };
        self.notice = None;

        let services = self.services.clone();
        let tx = self.event_tx.clone();
        let cache_dir = self.paths.cache_dir().to_path_buf();
        let instance_id = instance.id.clone();
        self.runtime.spawn(async move {
            let (download_tx, mut download_rx) = mpsc::unbounded_channel::<DownloadEvent>();
            let forward_tx = tx.clone();
            let forward = tokio::spawn(async move {
                while let Some(event) = download_rx.recv().await {
                    let _ = forward_tx.send(UiEvent::Download(event));
                }
            });
            let result = async {
                let base_installed = layout.version_json(&minecraft_version).is_file()
                    && layout.client_jar(&minecraft_version).is_file();
                if !base_installed {
                    services
                        .installer()
                        .install_version(
                            InstallRequest {
                                version_id: minecraft_version.clone(),
                                layout: layout.clone(),
                                cache_dir: cache_dir.clone(),
                                force_metadata_refresh: false,
                            },
                            control.clone(),
                            Some(download_tx.clone()),
                        )
                        .await?;
                }
                services
                    .loader()
                    .install(
                        LoaderInstallRequest {
                            kind,
                            minecraft_version,
                            loader_version,
                            layout,
                            cache_dir,
                            java_path,
                        },
                        control,
                        Some(download_tx),
                    )
                    .await
            }
            .await
            .map_err(|error| match error {
                CoreError::Cancelled => TaskError::Cancelled,
                other => TaskError::Message(other.to_string()),
            });
            forward.abort();
            let _ = tx.send(UiEvent::LoaderInstallFinished {
                instance_id,
                result,
            });
        });
        cx.notify();
    }

    fn launch_instance(&mut self, instance_id: &str, cx: &mut Context<Self>) {
        let Some(instance) = self.instances.get(instance_id).cloned() else {
            self.set_notice(NoticeKind::Error, "找不到要启动的实例");
            cx.notify();
            return;
        };
        let Some(account) = self.accounts.active().cloned() else {
            self.set_notice(NoticeKind::Error, "请先在账户页添加并选择一个账户");
            cx.notify();
            return;
        };
        if self
            .running
            .get(instance_id)
            .is_some_and(|view| view.status == GameStatus::Running)
        {
            self.set_notice(NoticeKind::Info, "该实例已经在运行");
            cx.notify();
            return;
        }
        if self.launching.contains_key(instance_id) {
            self.set_notice(NoticeKind::Info, "该实例正在启动");
            cx.notify();
            return;
        }

        self.launching
            .insert(instance_id.to_owned(), instance.name.clone());
        self.set_notice(NoticeKind::Info, "正在准备认证与启动参数…");
        let services = self.services.clone();
        let settings = self.settings.clone();
        let tx = self.event_tx.clone();
        let instance_id_for_task = instance_id.to_owned();
        self.runtime.spawn(async move {
            let result = async {
                let layout = ContentLayout::isolated(
                    instance.content_root.clone(),
                    instance.game_dir.clone(),
                );
                let session = match account.kind {
                    AccountKind::Offline => services
                        .auth()
                        .login_offline(&account.username)
                        .map(|(_, session)| session)
                        .map_err(|error| error.to_string())?,
                    AccountKind::Microsoft | AccountKind::Yggdrasil => services
                        .auth()
                        .refresh(&account, settings.msa_client_id.as_deref())
                        .await
                        .map_err(|error| error.to_string())?,
                };
                let installed = LaunchService::load_installed(&layout, &instance.version_id).ok();
                let metadata = LaunchService::load_installed_metadata(
                    &layout,
                    &instance.version_id,
                )
                .map_err(|error| {
                    if installed.is_none() && !layout.version_json(&instance.version_id).is_file() {
                        "实例尚未安装，请先准备运行环境".to_owned()
                    } else {
                        format!("版本元数据损坏：{error}")
                    }
                })?;
                let injector = if account.kind == AccountKind::Yggdrasil {
                    Some(
                        services
                            .installer()
                            .ensure_authlib_injector(&layout, DownloadControl::new(), None)
                            .await
                            .map_err(|error| format!("authlib-injector 准备失败：{error}"))?,
                    )
                } else {
                    None
                };
                let options = LaunchOptions {
                    java_path: instance
                        .java_path
                        .clone()
                        .or_else(|| settings.default_java_path.clone()),
                    min_memory_mb: instance
                        .min_memory_mb
                        .unwrap_or(settings.default_min_memory_mb),
                    max_memory_mb: instance
                        .max_memory_mb
                        .unwrap_or(settings.default_max_memory_mb),
                    jvm_args: instance.jvm_args.clone(),
                    resolution: None,
                    fullscreen: false,
                    quick_play_multiplayer: None,
                    launcher_name: "Void Launcher".into(),
                    launcher_version: env!("CARGO_PKG_VERSION").into(),
                    skin_path: (account.kind == AccountKind::Offline)
                        .then(|| account.skin_path.clone())
                        .flatten(),
                };
                let game = services
                    .launch()
                    .launch(
                        &metadata,
                        &layout,
                        &session,
                        &options,
                        installed
                            .as_ref()
                            .and_then(|installed| installed.runtime_java.as_deref()),
                        injector.as_deref(),
                    )
                    .await
                    .map_err(|error| error.to_string())?;
                let mut status = game.subscribe();
                let status_tx = tx.clone();
                let status_instance = instance_id_for_task.clone();
                tokio::spawn(async move {
                    while status.changed().await.is_ok() {
                        let value = status.borrow().clone();
                        let finished =
                            matches!(value, GameStatus::Exited { .. } | GameStatus::Failed(_));
                        let _ = status_tx.send(UiEvent::GameStatus {
                            instance_id: status_instance.clone(),
                            status: value,
                        });
                        if finished {
                            break;
                        }
                    }
                });
                Ok::<RunningGame, String>(game)
            }
            .await;
            let _ = tx.send(UiEvent::GameStarted {
                instance_id: instance_id_for_task,
                result,
            });
        });
        cx.notify();
    }

    fn stop_instance(&mut self, instance_id: &str, cx: &mut Context<Self>) {
        let Some(view) = self.running.get(instance_id) else {
            self.set_notice(NoticeKind::Info, "该实例当前没有运行中的进程");
            cx.notify();
            return;
        };
        match view.game.stop() {
            Ok(()) => self.set_notice(NoticeKind::Info, "已请求停止游戏进程树"),
            Err(error) => self.set_notice(NoticeKind::Error, format!("停止失败：{error}")),
        }
        cx.notify();
    }

    fn add_offline_account(&mut self, cx: &mut Context<Self>) {
        let name = input_value(&self.inputs.offline_name, cx);
        match self.services.auth().login_offline(&name) {
            Ok((mut record, session)) => {
                let has_skin = self.pending_offline_skin.is_some();
                if let Some(pending_skin) = self.pending_offline_skin.clone() {
                    let destination = self.offline_skin_destination(&record.id);
                    if let Err(error) = skin::prepare_offline_skin(&pending_skin, &destination) {
                        self.set_notice(NoticeKind::Error, format!("离线皮肤准备失败：{error}"));
                        cx.notify();
                        return;
                    }
                    record.skin_path = Some(destination);
                }
                let id = record.id.clone();
                self.accounts.upsert(record);
                self.accounts.active_account_id = Some(id.clone());
                self.sessions.insert(id, session);
                self.pending_offline_skin = None;
                match save_accounts(self.paths.accounts_file(), &self.accounts) {
                    Ok(()) => {
                        let suffix = if has_skin {
                            "，皮肤已绑定资源包"
                        } else {
                            ""
                        };
                        self.set_notice(
                            NoticeKind::Success,
                            format!("离线账户 {name} 已添加{suffix}"),
                        )
                    }
                    Err(error) => {
                        self.set_notice(NoticeKind::Error, format!("账户保存失败：{error}"))
                    }
                }
            }
            Err(error) => self.set_notice(NoticeKind::Error, error.to_string()),
        }
        cx.notify();
    }

    fn handle_skin_file_picked(&mut self, account_id: Option<String>, source: PathBuf) {
        let destination = self.offline_skin_destination(account_id.as_deref().unwrap_or("pending"));
        if let Err(error) = skin::prepare_offline_skin(&source, &destination) {
            self.set_notice(NoticeKind::Error, format!("皮肤设置失败：{error}"));
            return;
        }

        let Some(account_id) = account_id else {
            self.pending_offline_skin = Some(destination);
            self.set_notice(
                NoticeKind::Success,
                "皮肤已准备，添加离线账户后会通过资源包生效",
            );
            return;
        };
        let Some(index) = self
            .accounts
            .accounts
            .iter()
            .position(|account| account.id == account_id)
        else {
            self.set_notice(NoticeKind::Error, "找不到要设置皮肤的离线账户");
            return;
        };
        if self.accounts.accounts[index].kind != AccountKind::Offline {
            self.set_notice(NoticeKind::Error, "只有离线账户支持本地皮肤设置");
            return;
        }
        self.accounts.accounts[index].skin_path = Some(destination);
        match save_accounts(self.paths.accounts_file(), &self.accounts) {
            Ok(()) => self.set_notice(NoticeKind::Success, "离线皮肤已更新，启动时会同步资源包"),
            Err(error) => self.set_notice(NoticeKind::Error, format!("皮肤保存失败：{error}")),
        }
    }

    fn clear_offline_account_skin(&mut self, account_id: &str) {
        let Some(index) = self
            .accounts
            .accounts
            .iter()
            .position(|account| account.id == account_id)
        else {
            self.set_notice(NoticeKind::Error, "找不到要清除皮肤的离线账户");
            return;
        };
        if self.accounts.accounts[index].kind != AccountKind::Offline {
            self.set_notice(NoticeKind::Error, "只有离线账户支持本地皮肤设置");
            return;
        }
        self.accounts.accounts[index].skin_path = None;
        match save_accounts(self.paths.accounts_file(), &self.accounts) {
            Ok(()) => self.set_notice(NoticeKind::Success, "离线皮肤已清除，下次启动会移除资源包"),
            Err(error) => self.set_notice(NoticeKind::Error, format!("皮肤状态保存失败：{error}")),
        }
    }

    fn offline_skin_destination(&self, account_id: &str) -> PathBuf {
        let safe_id = account_id
            .chars()
            .map(|character| {
                if character.is_ascii_alphanumeric() || character == '-' {
                    character
                } else {
                    '_'
                }
            })
            .collect::<String>();
        self.paths
            .data_dir()
            .join("skins")
            .join(format!("{safe_id}-{}.png", Utc::now().timestamp_millis()))
    }

    fn start_yggdrasil_login(&mut self, cx: &mut Context<Self>) {
        let server = input_value(&self.inputs.ygg_server, cx);
        let username = input_value(&self.inputs.ygg_username, cx);
        let password = input_value(&self.inputs.ygg_password, cx);
        if server.is_empty() || username.is_empty() || password.is_empty() {
            self.set_notice(
                NoticeKind::Error,
                "Yggdrasil 服务器、用户名和密码都不能为空",
            );
            cx.notify();
            return;
        }
        let auth = self.services.auth().clone();
        let tx = self.event_tx.clone();
        self.set_notice(NoticeKind::Info, "正在登录 Yggdrasil 认证服务器…");
        self.runtime.spawn(async move {
            match auth.login_yggdrasil(&server, &username, &password).await {
                Ok((record, session)) => {
                    let _ = tx.send(UiEvent::AuthSucceeded { record, session });
                }
                Err(error) => {
                    let _ = tx.send(UiEvent::AuthFailed(error.to_string()));
                }
            }
        });
        cx.notify();
    }

    fn start_microsoft_login(&mut self, cx: &mut Context<Self>) {
        let configured_client_id = {
            let entered = input_value(&self.inputs.msa_client_id, cx);
            if entered.is_empty() {
                self.settings.msa_client_id.clone()
            } else {
                Some(entered)
            }
        };
        let auth = self.services.auth().clone();
        let tx = self.event_tx.clone();
        self.set_notice(
            NoticeKind::Info,
            "已打开系统浏览器，请完成 Microsoft 登录；临时兼容模式下登录页可能显示 Prism Launcher…",
        );
        self.runtime.spawn(async move {
            match auth.login_microsoft(configured_client_id.as_deref()).await {
                Ok((record, session)) => {
                    let _ = tx.send(UiEvent::AuthSucceeded { record, session });
                }
                Err(error) => {
                    let _ = tx.send(UiEvent::AuthFailed(error.to_string()));
                }
            }
        });
        cx.notify();
    }

    fn activate_account(&mut self, account_id: &str, cx: &mut Context<Self>) {
        self.pending_account_removal = None;
        if self.accounts.set_active(account_id) {
            if let Err(error) = save_accounts(self.paths.accounts_file(), &self.accounts) {
                self.set_notice(NoticeKind::Error, format!("账户切换保存失败：{error}"));
            } else {
                self.set_notice(NoticeKind::Success, "已切换当前账户");
            }
        }
        cx.notify();
    }

    fn remove_account(&mut self, account_id: &str, cx: &mut Context<Self>) {
        if self.pending_account_removal.as_deref() != Some(account_id) {
            self.pending_account_removal = Some(account_id.to_owned());
            self.set_notice(
                NoticeKind::Info,
                "再次点击“确认移除”将删除该账户以及本机保存的令牌",
            );
            cx.notify();
            return;
        }

        let Some(account) = self
            .accounts
            .accounts
            .iter()
            .find(|account| account.id == account_id)
            .cloned()
        else {
            self.pending_account_removal = None;
            self.set_notice(NoticeKind::Error, "找不到要移除的账户");
            cx.notify();
            return;
        };

        let mut updated = self.accounts.clone();
        if !updated.remove(account_id) {
            self.pending_account_removal = None;
            self.set_notice(NoticeKind::Error, "账户已经不存在");
            cx.notify();
            return;
        }

        match save_accounts(self.paths.accounts_file(), &updated) {
            Ok(()) => {
                self.services.auth().forget_secret(account_id, account.kind);
                self.sessions.remove(account_id);
                self.accounts = updated;
                self.pending_account_removal = None;
                self.set_notice(
                    NoticeKind::Success,
                    format!("已移除账户 {}", account.username),
                );
            }
            Err(error) => {
                self.set_notice(NoticeKind::Error, format!("账户移除保存失败：{error}"));
            }
        }
        cx.notify();
    }
    fn select_instance(&mut self, instance_id: &str, cx: &mut Context<Self>) {
        if self.instances.get(instance_id).is_some()
            && self.selected_instance_id.as_deref() != Some(instance_id)
        {
            self.invalidate_content_search();
            self.selected_instance_id = Some(instance_id.to_owned());
        }
        cx.notify();
    }

    fn toggle_instance_favorite(&mut self, instance_id: &str, cx: &mut Context<Self>) {
        let Some(index) = self
            .instances
            .instances
            .iter()
            .position(|instance| instance.id == instance_id)
        else {
            self.set_notice(NoticeKind::Error, "找不到要收藏的实例");
            cx.notify();
            return;
        };
        let previous = self.instances.instances[index].favorite;
        self.instances.instances[index].favorite = !previous;
        match save_instances(self.paths.instances_file(), &self.instances) {
            Ok(()) => self.set_notice(
                NoticeKind::Success,
                if previous {
                    "已取消收藏该实例"
                } else {
                    "已收藏该实例，将显示在主页常用实例中"
                },
            ),
            Err(error) => {
                self.instances.instances[index].favorite = previous;
                self.set_notice(NoticeKind::Error, format!("收藏状态保存失败：{error}"));
            }
        }
        cx.notify();
    }

    fn remove_instance_record(&mut self, instance_id: &str, cx: &mut Context<Self>) {
        if self
            .running
            .get(instance_id)
            .is_some_and(|view| view.status == GameStatus::Running)
        {
            self.set_notice(NoticeKind::Error, "运行中的实例不能移除记录，请先停止游戏");
            cx.notify();
            return;
        }
        if self.instances.remove(instance_id).is_some() {
            if self.selected_instance_id.as_deref() == Some(instance_id) {
                self.selected_instance_id =
                    self.instances.instances.first().map(|item| item.id.clone());
                self.invalidate_content_search();
            }
            let _ = save_instances(self.paths.instances_file(), &self.instances);
            self.set_notice(NoticeKind::Info, "已移除实例记录，磁盘文件保持不变");
        }
        cx.notify();
    }

    fn save_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let previous_root = self.settings.effective_minecraft_root(&self.paths);
        let concurrency = match input_value(&self.inputs.concurrency, cx).parse::<usize>() {
            Ok(value) if (1..=32).contains(&value) => value,
            _ => {
                self.set_notice(NoticeKind::Error, "下载并发必须是 1–32 的整数");
                cx.notify();
                return;
            }
        };
        let root = match normalize_minecraft_root(&input_value(&self.inputs.minecraft_root, cx)) {
            Ok(root) => root,
            Err(error) => {
                self.set_notice(NoticeKind::Error, error);
                cx.notify();
                return;
            }
        };
        let java_path = match resolve_java_path(
            &input_value(&self.inputs.java_path, cx),
            self.platform.java_executable_name(),
        ) {
            Ok(path) => path,
            Err(error) => {
                self.set_notice(NoticeKind::Error, error);
                cx.notify();
                return;
            }
        };
        let client_id = input_value(&self.inputs.msa_client_id, cx);
        self.settings.download_concurrency = concurrency;
        self.settings.minecraft_root = Some(root.clone());
        self.settings.default_java_path = java_path.clone();
        self.settings.msa_client_id = (!client_id.is_empty()).then_some(client_id);
        let needs_local_scan = previous_root != root
            || self.settings.last_local_scan_root.as_deref() != Some(root.as_path());
        let mut discovered = 0usize;
        if needs_local_scan {
            let (total, _) = merge_discovered_instances(&mut self.instances, &root, &self.settings);
            discovered = total;
            self.settings.last_local_scan_root = Some(root.clone());
            if let Err(error) = save_instances(self.paths.instances_file(), &self.instances) {
                self.set_notice(NoticeKind::Error, format!("本机实例保存失败：{error}"));
                cx.notify();
                return;
            }
            if self.selected_instance_id.is_none() {
                self.selected_instance_id = self
                    .instances
                    .instances
                    .first()
                    .map(|instance| instance.id.clone());
            }
        }
        if let Err(error) = save_settings(self.paths.settings_file(), &self.settings) {
            self.set_notice(NoticeKind::Error, format!("设置保存失败：{error}"));
            cx.notify();
            return;
        }
        let root_text = root.to_string_lossy().into_owned();
        self.inputs.minecraft_root.update(cx, |state, cx| {
            state.set_value(root_text, window, cx);
        });
        let java_text = java_path
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default();
        self.inputs.java_path.update(cx, |state, cx| {
            state.set_value(java_text, window, cx);
        });
        match LauncherServices::new(self.paths.clone(), self.credentials.clone(), &self.settings) {
            Ok(services) => {
                self.services = services;
                self.invalidate_content_search();
                if needs_local_scan {
                    self.set_notice(
                        NoticeKind::Success,
                        format!("设置已保存并应用；已识别 {discovered} 个本机实例"),
                    );
                } else {
                    self.set_notice(NoticeKind::Success, "设置已保存并应用");
                }
            }
            Err(error) => self.set_notice(NoticeKind::Error, format!("服务重建失败：{error}")),
        }
        cx.notify();
    }

    fn finish_onboarding(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let root = match normalize_minecraft_root(&input_value(&self.inputs.minecraft_root, cx)) {
            Ok(root) => root,
            Err(error) => {
                self.set_notice(NoticeKind::Error, error);
                cx.notify();
                return;
            }
        };
        let mut updated = self.settings.clone();
        updated.minecraft_root = Some(root.clone());
        updated.onboarding_completed = true;
        let mut updated_instances = self.instances.clone();
        let (discovered, _) = merge_discovered_instances(&mut updated_instances, &root, &updated);
        updated.last_local_scan_root = Some(root.clone());
        if let Err(error) = save_instances(self.paths.instances_file(), &updated_instances) {
            self.set_notice(NoticeKind::Error, format!("本机实例保存失败：{error}"));
            cx.notify();
            return;
        }
        if let Err(error) = save_settings(self.paths.settings_file(), &updated) {
            self.set_notice(NoticeKind::Error, format!("首次设置保存失败：{error}"));
            cx.notify();
            return;
        }
        self.settings = updated;
        self.instances = updated_instances;
        if self.selected_instance_id.is_none() {
            self.selected_instance_id = self
                .instances
                .instances
                .first()
                .map(|instance| instance.id.clone());
        }
        let root_text = root.to_string_lossy().into_owned();
        self.inputs.minecraft_root.update(cx, |state, cx| {
            state.set_value(root_text, window, cx);
        });
        self.onboarding_open = false;
        self.notice = if discovered > 0 {
            Some(Notice {
                kind: NoticeKind::Success,
                text: format!("已识别 {discovered} 个本机 Minecraft 实例"),
            })
        } else {
            None
        };
        cx.notify();
    }

    fn rescan_local_instances(&mut self, cx: &mut Context<Self>) {
        let root = self.settings.effective_minecraft_root(&self.paths);
        let (total, added) = merge_discovered_instances(&mut self.instances, &root, &self.settings);
        self.settings.last_local_scan_root = Some(root);
        if let Err(error) = save_instances(self.paths.instances_file(), &self.instances) {
            self.set_notice(NoticeKind::Error, format!("本机实例保存失败：{error}"));
            cx.notify();
            return;
        }
        if let Err(error) = save_settings(self.paths.settings_file(), &self.settings) {
            self.set_notice(NoticeKind::Error, format!("扫描标记保存失败：{error}"));
            cx.notify();
            return;
        }
        if self.selected_instance_id.is_none() {
            self.selected_instance_id = self
                .instances
                .instances
                .first()
                .map(|instance| instance.id.clone());
        }
        self.invalidate_content_search();
        self.set_notice(
            NoticeKind::Success,
            format!("已识别 {total} 个本机实例，其中新增 {added} 个"),
        );
        cx.notify();
    }

    fn set_theme(&mut self, theme: ThemePreference, window: &mut Window, cx: &mut Context<Self>) {
        self.settings.theme = theme;
        let _ = save_settings(self.paths.settings_file(), &self.settings);
        apply_theme(theme, Some(window), cx);
        cx.notify();
    }

    fn toggle_download_pause(&mut self, cx: &mut Context<Self>) {
        if self.download.cancelling || self.download.stage.is_some() {
            return;
        }
        let Some(control) = &self.download.control else {
            return;
        };
        if self.download.paused {
            control.resume();
            self.download.paused = false;
            self.set_notice(NoticeKind::Info, "下载已继续");
        } else {
            control.pause();
            self.download.paused = true;
            self.set_notice(NoticeKind::Info, "下载已暂停，临时分片会保留");
        }
        cx.notify();
    }

    fn cancel_download(&mut self, cx: &mut Context<Self>) {
        if self.download.cancelling {
            return;
        }
        if let Some(control) = &self.download.control {
            control.cancel();
            self.download.cancelling = true;
            self.download.paused = false;
            self.set_notice(
                NoticeKind::Info,
                if self.download.stage.is_some() {
                    "正在取消加载器安装，将终止安装器进程…"
                } else {
                    "正在取消下载，已下载分片会保留以便续传…"
                },
            );
        }
        cx.notify();
    }

    fn pick_minecraft_folder(&mut self, cx: &mut Context<Self>) {
        let current = normalize_local_path_input(&input_value(&self.inputs.minecraft_root, cx));
        let start = (!current.is_empty())
            .then(|| PathBuf::from(current))
            .filter(|path| path.is_dir());
        let tx = self.event_tx.clone();
        self.runtime.spawn(async move {
            if let Some(path) =
                launcher_platform::pick_directory("选择 Minecraft 文件夹", start.as_deref()).await
            {
                let _ = tx.send(UiEvent::MinecraftFolderPicked(path));
            }
        });
        cx.notify();
    }
    fn merge_java_installations(&mut self, installations: Vec<JavaInstallation>) {
        for mut installation in installations {
            let normalized = normalize_local_path_input(&installation.path.to_string_lossy());
            installation.path = PathBuf::from(normalized);
            let key = java_path_key(&installation.path);
            if let Some(existing) = self
                .java_installations
                .iter_mut()
                .find(|candidate| java_path_key(&candidate.path) == key)
            {
                *existing = installation;
            } else {
                self.java_installations.push(installation);
            }
        }
        self.java_installations.sort_by(|left, right| {
            right
                .major_version
                .cmp(&left.major_version)
                .then_with(|| left.path.cmp(&right.path))
        });
    }

    fn toggle_full_disk_java_scan(&mut self, cx: &mut Context<Self>) {
        if self.java_disk_scan_running {
            if let Some(cancel) = &self.java_disk_scan_cancel {
                cancel.store(true, Ordering::Relaxed);
            }
            self.set_notice(NoticeKind::Info, "正在停止全盘 Java 扫描…");
            cx.notify();
            return;
        }
        let roots = fixed_disk_roots();
        if roots.is_empty() {
            self.set_notice(NoticeKind::Error, "没有找到可扫描的本地固定磁盘");
            cx.notify();
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.java_disk_scan_running = true;
        self.java_disk_scan_inspecting = false;
        self.java_disk_scan_current = None;
        self.java_disk_scan_directories = 0;
        self.java_disk_scan_candidates = 0;
        self.java_disk_scan_cancel = Some(cancel.clone());
        self.set_notice(NoticeKind::Info, "开始全盘扫描 Java…");
        let tx = self.event_tx.clone();
        self.runtime.spawn(async move {
            let scan_cancel = cancel.clone();
            let progress_tx = tx.clone();
            let result = tokio::task::spawn_blocking(move || {
                scan_java_candidates(&roots, &scan_cancel, move |progress| {
                    let _ = progress_tx.send(UiEvent::JavaDiskScanProgress(progress));
                })
            })
            .await;
            let result = match result {
                Ok(result) => result,
                Err(error) => {
                    let _ = tx.send(UiEvent::JavaDiskScanFinished {
                        installations: Vec::new(),
                        scanned_directories: 0,
                        cancelled: false,
                        error: Some(error.to_string()),
                    });
                    return;
                }
            };
            let scanned_directories = result.scanned_directories;
            let candidate_count = result.candidates.len();
            if result.cancelled {
                let _ = tx.send(UiEvent::JavaDiskScanFinished {
                    installations: Vec::new(),
                    scanned_directories,
                    cancelled: true,
                    error: None,
                });
                return;
            }

            let mut installations = Vec::new();
            let mut cancelled = false;
            for candidate in result.candidates {
                if cancel.load(Ordering::Relaxed) {
                    cancelled = true;
                    break;
                }
                let _ = tx.send(UiEvent::JavaDiskScanProgress(JavaScanProgress {
                    root: PathBuf::new(),
                    current: candidate.clone(),
                    scanned_directories,
                    candidate_count,
                }));
                if let Some(installation) = inspect_java(candidate, JavaSource::DiskScan).await {
                    installations.push(installation);
                }
            }
            let _ = tx.send(UiEvent::JavaDiskScanFinished {
                installations,
                scanned_directories,
                cancelled,
                error: None,
            });
        });
        cx.notify();
    }

    fn start_java_download(&mut self, major: u32, cx: &mut Context<Self>) {
        if self.java_download.active {
            self.set_notice(NoticeKind::Error, "已有 Java 下载任务正在进行");
            cx.notify();
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.java_download = JavaDownloadUi {
            active: true,
            major: Some(major),
            source: None,
            stage: "正在解析 Java 下载源…".into(),
            downloaded: 0,
            total: None,
            recent: Vec::new(),
            cancel: Some(cancel.clone()),
        };
        let downloader = JavaDownloader::new(self.services.network().clone());
        let destination_root = self.paths.data_dir().join("java");
        let tx = self.event_tx.clone();
        self.runtime.spawn(async move {
            let (download_tx, mut download_rx) = mpsc::unbounded_channel::<JavaDownloadEvent>();
            let forward_tx = tx.clone();
            let forward = tokio::spawn(async move {
                while let Some(event) = download_rx.recv().await {
                    let _ = forward_tx.send(UiEvent::JavaDownload(event));
                }
            });
            let result = downloader
                .download(major, &destination_root, cancel, download_tx)
                .await
                .map_err(|error| match error {
                    CoreError::Cancelled => TaskError::Cancelled,
                    other => TaskError::Message(other.to_string()),
                });
            forward.abort();
            let _ = tx.send(UiEvent::JavaDownloadFinished { major, result });
        });
        cx.notify();
    }

    fn cancel_java_download(&mut self, cx: &mut Context<Self>) {
        if let Some(cancel) = &self.java_download.cancel {
            cancel.store(true, Ordering::Relaxed);
            self.java_download.stage = "正在取消下载…".into();
            self.set_notice(NoticeKind::Info, "正在取消 Java 下载…");
        }
        cx.notify();
    }

    fn apply_java_download_event(&mut self, event: JavaDownloadEvent) {
        match event {
            JavaDownloadEvent::Attempting { major, source } => {
                self.java_download.major = Some(major);
                self.java_download.source = Some(source);
                self.java_download.stage = format!("正在连接 {}…", source.label());
                self.java_download
                    .recent
                    .push(format!("尝试 {} 下载 Java {major}", source.label()));
            }
            JavaDownloadEvent::Fallback {
                major,
                from,
                to,
                reason,
            } => {
                self.java_download.major = Some(major);
                self.java_download.source = Some(to);
                self.java_download.stage =
                    format!("{} 不可用，回退到 {}", from.label(), to.label());
                let line = format!(
                    "{} 不可用，回退到 {}：{}",
                    from.label(),
                    to.label(),
                    truncate_chars(&reason, 180)
                );
                self.java_download.recent.push(line.clone());
                self.set_notice(NoticeKind::Warning, format!("Java 下载源回退：{line}"));
            }
            JavaDownloadEvent::Progress {
                major,
                source,
                downloaded,
                total,
            } => {
                self.java_download.major = Some(major);
                self.java_download.source = Some(source);
                self.java_download.downloaded = downloaded;
                self.java_download.total = total;
                self.java_download.stage = format!("正在下载 Java {major}（{}）", source.label());
            }
            JavaDownloadEvent::Verifying { major, .. } => {
                self.java_download.stage = format!("正在校验 Java {major} 下载文件…");
            }
            JavaDownloadEvent::Extracting { major, .. } => {
                self.java_download.stage = format!("正在解压并准备 Java {major}…");
            }
        }
        if self.java_download.recent.len() > 8 {
            let remove = self.java_download.recent.len() - 8;
            self.java_download.recent.drain(0..remove);
        }
    }

    fn pick_java_file(&mut self, cx: &mut Context<Self>) {
        let current = input_value(&self.inputs.java_path, cx);
        let start = java_picker_start(&current, self.platform.java_executable_name());
        let extensions: &'static [&'static str] = if self.platform.os == OsKind::Windows {
            &["exe"]
        } else {
            &[]
        };
        let tx = self.event_tx.clone();
        self.runtime.spawn(async move {
            if let Some(path) =
                launcher_platform::pick_file("选择 Java 可执行文件", start.as_deref(), extensions)
                    .await
            {
                let _ = tx.send(UiEvent::JavaFilePicked(path));
            }
        });
        cx.notify();
    }

    fn pick_skin_file(&mut self, account_id: Option<String>, cx: &mut Context<Self>) {
        let tx = self.event_tx.clone();
        self.runtime.spawn(async move {
            if let Some(path) = launcher_platform::pick_file_with_filter(
                "选择 Minecraft 皮肤",
                None,
                "PNG 皮肤",
                &["png"],
            )
            .await
            {
                let _ = tx.send(UiEvent::SkinFilePicked { account_id, path });
            }
        });
        cx.notify();
    }

    fn detect_java(&mut self, cx: &mut Context<Self>) {
        if self.java_scan_running {
            cx.notify();
            return;
        }
        self.java_scan_running = true;
        let tx = self.event_tx.clone();
        self.runtime.spawn(async move {
            let installations = discover_java(None).await;
            let _ = tx.send(UiEvent::JavaDiscovered(installations));
        });
        cx.notify();
    }
}

impl LauncherApp {
    fn panel(cx: &Context<Self>) -> Div {
        let border = cx.theme().border;
        let popover = cx.theme().popover;

        v_flex()
            .p_5()
            .gap_5()
            .rounded(px(14.))
            .border_1()
            .border_color(border)
            .bg(popover)
    }

    fn card(cx: &Context<Self>) -> Div {
        Self::panel(cx).w_full()
    }

    fn render_sidebar(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let sidebar_bg = cx.theme().sidebar;
        let border = cx.theme().sidebar_border;
        let sidebar_muted = cx.theme().sidebar_foreground.opacity(0.68);
        let sidebar_foreground = cx.theme().sidebar_foreground;
        let sidebar_accent = cx.theme().sidebar_accent;
        let sidebar_accent_foreground = cx.theme().sidebar_accent_foreground;
        let primary = cx.theme().primary;
        let popover = cx.theme().popover;
        let task_selected = self.page == Page::Tasks;
        let active_tasks = self.active_task_count();
        let overall_progress = self.task_center_progress();
        let task_progress_ring = Self::task_progress_ring(
            "sidebar-task-progress",
            overall_progress,
            active_tasks,
            if task_selected {
                sidebar_accent_foreground
            } else {
                primary
            },
            58.0,
            true,
        );
        let task_label_color = if task_selected {
            sidebar_accent_foreground
        } else {
            sidebar_muted
        };
        let task_count_color = if task_selected {
            sidebar_accent_foreground
        } else {
            sidebar_foreground
        };
        let mut task_card_row = h_flex().gap_4().items_center();
        if let Some(ring) = task_progress_ring {
            task_card_row = task_card_row.child(ring);
        }
        task_card_row = task_card_row.child(
            v_flex()
                .gap_1()
                .min_w_0()
                .flex_1()
                .child(div().text_xs().text_color(task_label_color).child("任务"))
                .child(
                    div()
                        .text_lg()
                        .font_bold()
                        .text_color(task_count_color)
                        .child(format!("{active_tasks} 个进行中")),
                ),
        );
        let task_summary_card = v_flex()
            .id("sidebar-task-summary")
            .w_full()
            .p_4()
            .rounded(px(14.))
            .border_1()
            .border_color(if task_selected {
                sidebar_accent
            } else if active_tasks > 0 {
                primary.opacity(0.45)
            } else {
                border
            })
            .bg(if task_selected {
                sidebar_accent
            } else if active_tasks > 0 {
                primary.opacity(0.08)
            } else {
                popover
            })
            .cursor_pointer()
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                this.page = Page::Tasks;
                this.notice = None;
                cx.notify();
            }))
            .child(task_card_row);

        let item = |label: &'static str,
                    icon: IconName,
                    page: Page,
                    current: Page,
                    cx: &mut Context<Self>| {
            SidebarMenuItem::new(label)
                .icon(icon)
                .active(current == page)
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    this.page = page;
                    this.notice = None;
                    this.pending_account_removal = None;
                    if page == Page::Content && !this.content_loaded && !this.content_loading {
                        this.search_content(cx);
                    }
                    cx.notify();
                }))
        };

        let sidebar = Sidebar::new("void-launcher-sidebar")
            .collapsible(SidebarCollapsible::None)
            .w(px(236.))
            .h_full()
            .bg(sidebar_bg)
            .border_r_1()
            .border_color(border)
            .header(
                SidebarHeader::new().child(
                    h_flex()
                        .gap_4()
                        .items_center()
                        .child(
                            div()
                                .size(px(40.))
                                .rounded(px(12.))
                                .bg(cx.theme().primary)
                                .text_color(cx.theme().primary_foreground)
                                .flex()
                                .items_center()
                                .justify_center()
                                .font_bold()
                                .child("V"),
                        )
                        .child(
                            v_flex()
                                .gap_1()
                                .child(div().text_lg().font_bold().child("Void Launcher"))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(sidebar_muted)
                                        .child("Minecraft · Rust"),
                                ),
                        ),
                ),
            )
            .child(
                SidebarGroup::new("导航").child(SidebarMenu::new().children([
                    item("主页", IconName::LayoutDashboard, Page::Home, self.page, cx),
                    item("实例", IconName::Folder, Page::Instances, self.page, cx),
                    item("版本安装", IconName::Inbox, Page::Versions, self.page, cx),
                    item(
                        "模组与整合包",
                        IconName::Globe,
                        Page::Content,
                        self.page,
                        cx,
                    ),
                    item("账户", IconName::CircleUser, Page::Accounts, self.page, cx),
                    item("设置", IconName::Settings, Page::Settings, self.page, cx),
                ])),
            )
            .footer(SidebarFooter::new().child(task_summary_card));
        div()
            .relative()
            .w(px(236.))
            .h_full()
            .flex_shrink_0()
            .child(sidebar)
            .with_animation(
                "sidebar-enter",
                Animation::new(Duration::from_millis(220)).with_easing(ease_out_quint()),
                |this, delta| this.opacity(delta).top(px((1.0 - delta) * 8.)),
            )
            .into_any_element()
    }

    fn render_header(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let border = cx.theme().border;
        let muted_fg = cx.theme().muted_foreground;
        let title = self.page.title();
        let platform_text = format!(
            "{} · {} · {}",
            os_label(self.platform.os),
            arch_label(self.platform.arch),
            format_bytes(self.platform.total_memory_bytes)
        );
        let show_refresh = matches!(self.page, Page::Home | Page::Instances | Page::Versions);
        h_flex()
            .h(px(72.))
            .flex_shrink_0()
            .items_center()
            .justify_between()
            .px_6()
            .border_b_1()
            .border_color(border)
            .child(
                v_flex()
                    .relative()
                    .gap_1()
                    .child(div().text_xl().font_bold().child(title))
                    .child(div().text_xs().text_color(muted_fg).child(platform_text))
                    .with_animation(
                        format!("header-{title}"),
                        Animation::new(Duration::from_millis(180)).with_easing(ease_out_quint()),
                        |this, delta| this.opacity(delta).top(px((1.0 - delta) * 4.)),
                    ),
            )
            .child(
                h_flex()
                    .gap_4()
                    .items_center()
                    .flex_shrink_0()
                    .when(show_refresh, |row| {
                        row.child(
                            Button::new("header-refresh-versions")
                                .header_action()
                                .secondary()
                                .label("刷新版本")
                                .disabled(self.versions_loading)
                                .on_click(cx.listener(|this, _, _, cx| this.refresh_versions(cx))),
                        )
                    })
                    .when(self.page != Page::Settings, |row| {
                        row.child(
                            Button::new("header-open-settings")
                                .header_action()
                                .ghost()
                                .label("设置")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.page = Page::Settings;
                                    this.notice = None;
                                    this.pending_account_removal = None;
                                    cx.notify();
                                })),
                        )
                    }),
            )
            .into_any_element()
    }

    fn render_notice(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let notice = self.notice.as_ref()?;
        let color = match notice.kind {
            NoticeKind::Info => cx.theme().primary,
            NoticeKind::Success => cx.theme().success,
            NoticeKind::Warning => cx.theme().warning,
            NoticeKind::Error => cx.theme().danger,
        };
        Some(
            div()
                .relative()
                .mx_6()
                .mt_4()
                .px_4()
                .py_3()
                .rounded(px(12.))
                .border_1()
                .border_color(color.opacity(0.32))
                .bg(color.opacity(0.10))
                .child(
                    h_flex()
                        .gap_3()
                        .items_center()
                        .child(div().size(px(8.)).rounded_full().bg(color))
                        .child(
                            div()
                                .text_sm()
                                .text_color(cx.theme().foreground)
                                .child(notice.text.clone()),
                        ),
                )
                .with_animation(
                    format!("notice-{}", truncate_chars(&notice.text, 24)),
                    Animation::new(Duration::from_millis(180)).with_easing(ease_out_quint()),
                    |this, delta| this.opacity(delta).top(px((1.0 - delta) * 6.)),
                )
                .into_any_element(),
        )
    }

    fn render_download_card(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.download.active {
            return None;
        }
        let muted_fg = cx.theme().muted_foreground;
        let track = cx.theme().border;
        let primary = cx.theme().primary;
        let progress = self.download.progress;
        let fraction = if progress.bytes_total == 0 {
            0.0
        } else {
            (progress.bytes_downloaded as f32 / progress.bytes_total as f32).clamp(0.0, 1.0)
        };
        let visual_fraction = if progress.bytes_downloaded > 0 {
            fraction.max(0.004)
        } else {
            0.0
        };
        let percentage = fraction * 100.0;
        let has_progress = progress.total_files > 0;
        let task_label = self.download.task_label.as_str();
        let stage = self.download.stage.as_deref();
        let title = if self.download.cancelling {
            "正在取消安装任务…".to_owned()
        } else if let Some(stage) = stage {
            stage.to_owned()
        } else if self.download.paused {
            "下载任务（已暂停）".to_owned()
        } else if !has_progress {
            if task_label.is_empty() {
                "准备安装…".to_owned()
            } else {
                format!("准备安装 {task_label}…")
            }
        } else {
            if task_label.is_empty() {
                "下载任务".to_owned()
            } else {
                format!("正在下载 {task_label}")
            }
        };
        let subtitle = if self.download.cancelling {
            "正在终止下载与安装进程…".into()
        } else if stage.is_some() {
            "安装器正在处理版本与依赖，取消会终止安装器进程。".into()
        } else if has_progress {
            format!(
                "{} / {} 个文件 · {} / {} · {:.1}% · {}",
                progress.completed_files,
                progress.total_files,
                format_bytes(progress.bytes_downloaded),
                format_bytes(progress.bytes_total),
                percentage,
                format_speed(progress.speed_bps)
            )
        } else if self.download.paused {
            "准备阶段已暂停，点击继续后恢复。".into()
        } else if !task_label.is_empty() {
            format!("正在解析 {task_label} 的文件清单与校验信息…")
        } else {
            "正在解析版本、Java Runtime 与下载清单…".into()
        };

        let mut card = Self::card(cx).child(
            h_flex()
                .justify_between()
                .items_center()
                .gap_4()
                .flex_wrap()
                .child(
                    v_flex()
                        .gap_1()
                        .min_w_0()
                        .flex_1()
                        .child(div().font_bold().child(title))
                        .child(div().text_sm().text_color(muted_fg).child(subtitle)),
                )
                .child(
                    h_flex()
                        .gap_3()
                        .items_center()
                        .child(
                            Button::new("download-toggle")
                                .toolbar_action()
                                .secondary()
                                .label(if self.download.paused {
                                    "继续"
                                } else {
                                    "暂停"
                                })
                                .disabled(self.download.cancelling || self.download.stage.is_some())
                                .on_click(
                                    cx.listener(|this, _, _, cx| this.toggle_download_pause(cx)),
                                ),
                        )
                        .child(
                            Button::new("download-cancel")
                                .toolbar_action()
                                .danger()
                                .label("取消")
                                .disabled(self.download.cancelling)
                                .on_click(cx.listener(|this, _, _, cx| this.cancel_download(cx))),
                        ),
                ),
        );
        if self.download.stage.is_none() {
            card = card.child(
                div()
                    .w_full()
                    .h(px(8.))
                    .rounded_full()
                    .bg(track)
                    .overflow_hidden()
                    .child(
                        div()
                            .w(relative(visual_fraction))
                            .h_full()
                            .rounded_full()
                            .bg(primary),
                    ),
            );
        }
        if !self.download.recent.is_empty() {
            card = card.child(
                v_flex().gap_3().children(
                    self.download
                        .recent
                        .iter()
                        .rev()
                        .take(4)
                        .rev()
                        .map(|line| div().text_xs().text_color(muted_fg).child(line.clone())),
                ),
            );
        }
        Some(
            card.relative()
                .with_animation(
                    "download-card",
                    Animation::new(Duration::from_millis(220)).with_easing(ease_out_quint()),
                    |this, delta| this.opacity(delta).top(px((1.0 - delta) * 8.)),
                )
                .into_any_element(),
        )
    }

    fn render_java_download_task(&self, cx: &mut Context<Self>) -> AnyElement {
        let muted_fg = cx.theme().muted_foreground;
        let border = cx.theme().border;
        let primary = cx.theme().primary;
        let major = self.java_download.major.unwrap_or(self.java_download_major);
        let cancelling = self.java_download.stage.starts_with("正在取消");
        let title = if cancelling {
            format!("正在取消 Java {major} 下载…")
        } else {
            format!("Java {major} 下载")
        };
        let mut subtitle = self.java_download.stage.clone();
        if let Some(source) = self.java_download.source {
            subtitle.push_str(&format!(" · {}", source.label()));
        }
        if self.java_download.downloaded > 0 {
            subtitle.push_str(&format!(
                " · {}",
                format_bytes(self.java_download.downloaded)
            ));
            if let Some(total) = self.java_download.total.filter(|total| *total > 0) {
                subtitle.push_str(&format!(" / {}", format_bytes(total)));
            }
        }
        let fraction = self
            .java_download
            .total
            .filter(|total| *total > 0)
            .map(|total| (self.java_download.downloaded as f32 / total as f32).clamp(0.0, 1.0))
            .map(|fraction| {
                if self.java_download.downloaded > 0 {
                    fraction.max(0.004)
                } else {
                    0.0
                }
            });
        let mut card = Self::card(cx).child(
            h_flex()
                .justify_between()
                .items_center()
                .gap_4()
                .flex_wrap()
                .child(
                    v_flex()
                        .gap_1()
                        .min_w_0()
                        .flex_1()
                        .child(div().font_bold().child(title))
                        .child(div().text_sm().text_color(muted_fg).child(subtitle)),
                )
                .child(
                    Button::new("tasks-cancel-java-download")
                        .toolbar_action()
                        .danger()
                        .label("取消")
                        .disabled(cancelling)
                        .on_click(cx.listener(|this, _, _, cx| this.cancel_java_download(cx))),
                ),
        );
        if let Some(fraction) = fraction.filter(|_| !cancelling) {
            card = card.child(
                div()
                    .w_full()
                    .h(px(8.))
                    .rounded_full()
                    .bg(border)
                    .overflow_hidden()
                    .child(
                        div()
                            .w(relative(fraction))
                            .h_full()
                            .rounded_full()
                            .bg(primary),
                    ),
            );
        }
        card.into_any_element()
    }

    fn render_java_scan_task(&self, cx: &mut Context<Self>) -> AnyElement {
        let muted_fg = cx.theme().muted_foreground;
        let cancelling = self
            .java_disk_scan_cancel
            .as_ref()
            .is_some_and(|cancel| cancel.load(Ordering::Relaxed));
        let title = if cancelling {
            "正在停止全盘 Java 扫描…"
        } else if self.java_disk_scan_inspecting {
            "正在验证候选 Java"
        } else {
            "正在全盘扫描 Java"
        };
        let mut detail = format!(
            "已检查 {} 个目录 · 候选 {} 个",
            self.java_disk_scan_directories, self.java_disk_scan_candidates
        );
        if let Some(current) = self.java_disk_scan_current.as_deref() {
            let current = shorten_path(current);
            if !current.is_empty() {
                detail.push_str(&format!(" · {current}"));
            }
        }
        Self::card(cx)
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .gap_4()
                    .flex_wrap()
                    .child(
                        v_flex()
                            .gap_1()
                            .min_w_0()
                            .flex_1()
                            .child(div().font_bold().child(title))
                            .child(div().text_sm().text_color(muted_fg).child(detail)),
                    )
                    .child(
                        Button::new("tasks-cancel-java-scan")
                            .toolbar_action()
                            .danger()
                            .label("停止扫描")
                            .disabled(cancelling)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.toggle_full_disk_java_scan(cx);
                            })),
                    ),
            )
            .into_any_element()
    }

    fn render_tasks(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let muted_fg = cx.theme().muted_foreground;
        let muted = cx.theme().muted;
        let border = cx.theme().border;
        let primary = cx.theme().primary;
        let success = cx.theme().success;
        let danger = cx.theme().danger;
        let active_count = self.active_task_count();
        let recent_count = self.recent_tasks.len();
        let overall_progress = self.task_center_progress();
        let overall_percent = overall_progress.fraction() * 100.0;
        let progress_summary = if overall_progress.is_quantifiable() {
            if overall_progress.bytes_total > 0 {
                format!(
                    "总进度 {:.1}% · {} / {}",
                    overall_percent,
                    format_bytes(overall_progress.bytes_downloaded),
                    format_bytes(overall_progress.bytes_total)
                )
            } else {
                format!(
                    "总进度 {:.1}% · {}/{} 个文件",
                    overall_percent, overall_progress.files_completed, overall_progress.files_total
                )
            }
        } else if active_count > 0 {
            "总进度 —".to_owned()
        } else {
            "总进度 0%".to_owned()
        };

        let progress_ring = Self::task_progress_ring(
            "tasks-overall-progress",
            overall_progress,
            active_count,
            primary,
            76.0,
            true,
        );
        let mut header_row = h_flex().w_full().gap_4().items_center();
        if let Some(ring) = progress_ring {
            header_row = header_row.child(ring);
        }
        header_row = header_row.child(
            v_flex()
                .gap_1()
                .min_w_0()
                .flex_1()
                .child(div().text_lg().font_bold().child("任务概览"))
                .child(
                    div()
                        .text_sm()
                        .font_bold()
                        .text_color(primary)
                        .child(progress_summary),
                )
                .child(div().text_xs().text_color(muted_fg).child(format!(
                    "进行中 {active_count} 项 · 最近记录 {recent_count} 项"
                ))),
        );
        let header = Self::card(cx).child(header_row);
        let mut page = v_flex()
            .w_full()
            .gap_5()
            .child(reveal("tasks-header", 20, header));
        let mut active_cards = Vec::<AnyElement>::new();
        if let Some(download_card) = self.render_download_card(cx) {
            active_cards.push(download_card);
        }
        if self.java_download.active {
            let card = self.render_java_download_task(cx);
            active_cards.push(reveal("task-active-java-download", 50, card));
        }
        if self.java_disk_scan_running {
            let card = self.render_java_scan_task(cx);
            active_cards.push(reveal("task-active-java-scan", 60, card));
        }

        let mut launching = self
            .launching
            .iter()
            .map(|(instance_id, name)| (instance_id.clone(), name.clone()))
            .collect::<Vec<_>>();
        launching.sort_by(|left, right| left.1.cmp(&right.1).then_with(|| left.0.cmp(&right.0)));
        for (index, (instance_id, name)) in launching.into_iter().enumerate() {
            let card = Self::card(cx).child(
                h_flex()
                    .gap_4()
                    .items_center()
                    .child(div().size(px(10.)).rounded_full().bg(primary))
                    .child(
                        v_flex()
                            .gap_1()
                            .min_w_0()
                            .flex_1()
                            .child(div().font_bold().child(format!("{name} 启动中")))
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(muted_fg)
                                    .child("正在准备认证、版本元数据与启动参数…"),
                            ),
                    ),
            );
            active_cards.push(reveal(
                format!("task-launching-{instance_id}"),
                70 + (index as u64 * 10).min(50),
                card,
            ));
        }

        let mut running_games = self
            .running
            .iter()
            .filter(|(_, view)| view.status == GameStatus::Running)
            .map(|(instance_id, view)| {
                (
                    instance_id.clone(),
                    view.game.pid,
                    view.game.version_id.clone(),
                )
            })
            .collect::<Vec<_>>();
        running_games.sort_by(|left, right| left.0.cmp(&right.0));
        for (index, (instance_id, pid, version_id)) in running_games.into_iter().enumerate() {
            let name = self
                .instances
                .get(&instance_id)
                .map(|instance| instance.name.clone())
                .unwrap_or_else(|| instance_id.clone());
            let pid_text = pid.map_or_else(|| "PID 未知".to_owned(), |pid| format!("PID {pid}"));
            let detail = format!("{version_id} · {pid_text}");
            let stop_id = instance_id.clone();
            let card = Self::card(cx).child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .gap_4()
                    .flex_wrap()
                    .child(
                        h_flex()
                            .gap_4()
                            .items_center()
                            .min_w_0()
                            .flex_1()
                            .child(div().size(px(10.)).rounded_full().bg(success))
                            .child(
                                v_flex()
                                    .gap_1()
                                    .min_w_0()
                                    .child(div().font_bold().child(format!("{name} 运行中")))
                                    .child(div().text_sm().text_color(muted_fg).child(detail)),
                            ),
                    )
                    .child(
                        Button::new(format!("task-stop-game-{instance_id}"))
                            .toolbar_action()
                            .danger()
                            .label("停止")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.stop_instance(&stop_id, cx);
                            })),
                    ),
            );
            active_cards.push(reveal(
                format!("task-running-{instance_id}"),
                80 + (index as u64 * 10).min(40),
                card,
            ));
        }

        if active_cards.is_empty() {
            page = page.child(reveal(
                "tasks-active-empty",
                40,
                Self::card(cx).child(
                    v_flex()
                        .gap_1()
                        .child(div().font_bold().child("当前没有进行中的任务"))
                        .child(div().text_sm().text_color(muted_fg).child(
                            "开始下载、安装加载器、下载 Java、全盘扫描 Java 或启动游戏后，任务会出现在这里。",
                        )),
                ),
            ));
        } else {
            page = page.child(
                v_flex()
                    .w_full()
                    .gap_4()
                    .child(
                        div()
                            .text_sm()
                            .font_bold()
                            .text_color(muted_fg)
                            .child("进行中"),
                    )
                    .children(active_cards),
            );
        }

        if !self.recent_tasks.is_empty() {
            let display_count = self.recent_tasks.len();
            let rows = self
                .recent_tasks
                .iter()
                .map(|task| {
                    let outcome_color = match task.outcome {
                        TaskOutcome::Completed => success,
                        TaskOutcome::Cancelled => muted_fg,
                        TaskOutcome::Failed => danger,
                    };
                    h_flex()
                        .w_full()
                        .items_start()
                        .justify_between()
                        .gap_4()
                        .p_4()
                        .rounded(px(12.))
                        .border_1()
                        .border_color(border)
                        .bg(muted)
                        .child(
                            v_flex()
                                .gap_2()
                                .min_w_0()
                                .flex_1()
                                .child(
                                    h_flex()
                                        .gap_3()
                                        .items_center()
                                        .flex_wrap()
                                        .child(div().font_bold().child(task.title.clone()))
                                        .child(status_badge(task.outcome.label(), outcome_color)),
                                )
                                .child(div().text_sm().text_color(muted_fg).child(format!(
                                    "{} · {}",
                                    task.category.label(),
                                    task.detail
                                ))),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(muted_fg)
                                .flex_shrink_0()
                                .child(task.finished_at.format("%m-%d %H:%M:%S").to_string()),
                        )
                        .into_any_element()
                })
                .collect::<Vec<_>>();
            page = page.child(reveal(
                "tasks-recent",
                130,
                Self::card(cx)
                    .child(
                        v_flex()
                            .gap_1()
                            .child(div().text_lg().font_bold().child("最近任务"))
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(muted_fg)
                                    .child(format!("本次会话最近 {display_count} 项任务记录")),
                            ),
                    )
                    .child(v_flex().gap_3().children(rows)),
            ));
        }

        v_flex()
            .id("tasks-scroll")
            .size_full()
            .overflow_y_scroll()
            .p_6()
            .gap_5()
            .child(page)
            .into_any_element()
    }

    fn render_page(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let page_key = self.page.title();
        let is_home = self.page == Page::Home;
        let page = match self.page {
            Page::Home => self.render_home(cx),
            Page::Instances => self.render_instances(cx),
            Page::Versions => self.render_versions(cx),
            Page::Content => self.render_content(cx),
            Page::Tasks => self.render_tasks(cx),
            Page::Accounts => self.render_accounts(cx),
            Page::Settings => self.render_settings(cx),
        };
        div()
            .size_full()
            .relative()
            .child(page)
            .with_animation(
                format!("page-{page_key}"),
                Animation::new(Duration::from_millis(if is_home { 160 } else { 220 }))
                    .with_easing(ease_out_quint()),
                move |this, delta| {
                    let this = this.opacity(delta);
                    if is_home {
                        this
                    } else {
                        this.top(px((1.0 - delta) * 8.))
                    }
                },
            )
            .into_any_element()
    }

    fn render_home(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let background = cx.theme().background;
        let border = cx.theme().border;
        let muted = cx.theme().muted;
        let muted_fg = cx.theme().muted_foreground;
        let primary = cx.theme().primary;
        let selected_id = self.selected_instance_id.clone();
        let active_account = self.accounts.active().cloned();
        let running = selected_id
            .as_deref()
            .and_then(|id| self.running.get(id))
            .map(|view| view.status.clone());
        let selected_running = running == Some(GameStatus::Running);
        let selected_launching = selected_id
            .as_deref()
            .is_some_and(|id| self.launching.contains_key(id));
        let has_account = active_account.is_some();
        let has_instance = selected_id.is_some();
        let can_launch = has_account && has_instance && !selected_running && !selected_launching;
        let account_name = active_account
            .as_ref()
            .map(|account| account.username.clone())
            .unwrap_or_else(|| "未登录".into());
        let account_key = active_account
            .as_ref()
            .map(|account| account.id.clone())
            .unwrap_or_else(|| "none".into());
        let account_skin = active_account
            .as_ref()
            .and_then(|account| account.skin_path.as_deref());

        let avatar_frame = div()
            .relative()
            .size(px(124.))
            .flex()
            .items_center()
            .justify_center()
            .child(skin_avatar(account_skin, &account_name, 124., 62., cx))
            .with_animation(
                "home-avatar-enter",
                Animation::new(Duration::from_millis(360)).with_easing(ease_out_quint()),
                |this, delta| this.opacity(delta).top(px((1.0 - delta) * 8.)),
            );

        let name = div()
            .text_xl()
            .font_bold()
            .child(account_name)
            .with_animation(
                format!("home-name-{account_key}"),
                Animation::new(Duration::from_millis(220)).with_easing(ease_out_quint()),
                |this, delta| this.opacity(delta),
            );

        let profile = v_flex()
            .items_center()
            .gap(px(20.))
            .child(avatar_frame)
            .child(name);

        let selected_instance_name = selected_id
            .as_deref()
            .and_then(|id| self.instances.get(id))
            .map(|instance| instance.name.clone())
            .unwrap_or_else(|| "未选择实例".into());
        let mut favorite_instances = self
            .instances
            .instances
            .iter()
            .filter(|instance| instance.favorite)
            .cloned()
            .collect::<Vec<_>>();
        favorite_instances.sort_by(|left, right| {
            let left_current = selected_id.as_deref() == Some(left.id.as_str());
            let right_current = selected_id.as_deref() == Some(right.id.as_str());
            right_current
                .cmp(&left_current)
                .then_with(|| right.last_played_at.cmp(&left.last_played_at))
                .then_with(|| right.created_at.cmp(&left.created_at))
        });

        let favorite_row = if favorite_instances.is_empty() {
            div()
                .w_full()
                .py_4()
                .rounded(px(10.))
                .bg(muted)
                .flex()
                .items_center()
                .justify_center()
                .text_sm()
                .text_color(muted_fg)
                .child("没有常用实例")
                .into_any_element()
        } else {
            h_flex()
                .id("home-favorite-scroll")
                .w_full()
                .gap_4()
                .overflow_x_scroll()
                .children(favorite_instances.into_iter().map(|instance| {
                    let option_id = instance.id.clone();
                    let select_id = instance.id.clone();
                    let is_current = selected_id.as_deref() == Some(instance.id.as_str());
                    let is_launching = self.launching.contains_key(&instance.id);
                    let detail = format!(
                        "Minecraft {} · {}",
                        instance.version_id,
                        instance.loader.as_deref().unwrap_or("标准安装")
                    );
                    v_flex()
                        .id(format!("home-favorite-option-{option_id}"))
                        .w(px(176.))
                        .flex_shrink_0()
                        .gap_2()
                        .p_3()
                        .rounded(px(12.))
                        .border_1()
                        .border_color(if is_current { primary } else { border })
                        .bg(if is_current {
                            primary.opacity(0.10)
                        } else {
                            muted
                        })
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            this.select_instance(&select_id, cx);
                            this.notice = None;
                            cx.notify();
                        }))
                        .child(
                            h_flex()
                                .w_full()
                                .justify_between()
                                .items_center()
                                .gap_2()
                                .child(div().min_w_0().flex_1().font_bold().child(instance.name))
                                .when(is_current, |row| row.child(status_badge("当前", primary)))
                                .when(is_launching, |row| {
                                    row.child(status_badge("启动中", primary))
                                }),
                        )
                        .child(div().text_xs().text_color(muted_fg).child(detail))
                        .into_any_element()
                }))
                .into_any_element()
        };
        let instance_panel = Self::panel(cx)
            .w_full()
            .child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .items_center()
                    .gap_4()
                    .child(
                        v_flex()
                            .gap_1()
                            .min_w_0()
                            .flex_1()
                            .child(div().text_xs().text_color(muted_fg).child("当前实例"))
                            .child(
                                div()
                                    .text_lg()
                                    .font_bold()
                                    .child(selected_instance_name)
                                    .with_animation(
                                        format!(
                                            "home-instance-name-{}",
                                            selected_id.as_deref().unwrap_or("none")
                                        ),
                                        Animation::new(Duration::from_millis(180))
                                            .with_easing(ease_out_quint()),
                                        |this, delta| this.opacity(delta),
                                    ),
                            ),
                    )
                    .child(
                        Button::new("home-browse-instances")
                            .compact_action()
                            .secondary()
                            .label("浏览实例")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.page = Page::Instances;
                                this.notice = None;
                                this.pending_account_removal = None;
                                cx.notify();
                            })),
                    ),
            )
            .child(favorite_row);

        let launch_button = Button::new("home-primary")
            .hero_action()
            .primary()
            .text_lg()
            .rounded(px(28.))
            .label("启动")
            .disabled(!can_launch)
            .on_click(cx.listener(|this, _, _, cx| {
                if let Some(id) = this.selected_instance_id.clone() {
                    this.launch_instance(&id, cx);
                }
            }));
        let controls = v_flex()
            .relative()
            .w_full()
            .items_center()
            .gap(px(32.))
            .child(instance_panel)
            .child(launch_button)
            .with_animation(
                "home-controls-enter",
                Animation::new(Duration::from_millis(320)).with_easing(ease_out_quint()),
                |this, delta| this.opacity(delta).top(px((1.0 - delta) * 10.)),
            );

        let content = v_flex()
            .w_full()
            .max_w(px(680.))
            .items_center()
            .gap(px(32.))
            .child(profile)
            .child(controls);

        let download_card = self.render_download_card(cx);
        let mut page = v_flex()
            .id("home-scroll")
            .size_full()
            .overflow_y_scroll()
            .bg(background)
            .p_8()
            .items_center();
        page = page.child(content);
        if let Some(download_card) = download_card {
            page = page.child(div().w_full().max_w(px(520.)).mt_5().child(download_card));
        }
        page.into_any_element()
    }
}

impl LauncherApp {
    fn render_instances(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let border = cx.theme().border;
        let popover = cx.theme().popover;
        let muted = cx.theme().muted;
        let muted_fg = cx.theme().muted_foreground;
        let primary = cx.theme().primary;
        let success = cx.theme().success;
        let danger = cx.theme().danger;
        let root = self.settings.effective_minecraft_root(&self.paths);
        let local_count = self
            .instances
            .instances
            .iter()
            .filter(|instance| instance.source == InstanceSource::Local)
            .count();
        let local_card = Self::card(cx).child(
            h_flex()
                .justify_between()
                .items_center()
                .gap_4()
                .flex_wrap()
                .child(
                    v_flex()
                        .gap_2()
                        .min_w_0()
                        .child(div().text_lg().font_bold().child("本机已有实例"))
                        .child(div().text_sm().text_color(muted_fg).child(format!(
                            "扫描 {} 下的 versions 目录，已识别 {} 个本机版本",
                            shorten_path(&root),
                            local_count
                        ))),
                )
                .child(
                    Button::new("instances-rescan-local")
                        .toolbar_action()
                        .secondary()
                        .label("重新扫描")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.rescan_local_instances(cx);
                        })),
                ),
        );

        let instance_loader_index = match self.instance_loader_kind {
            None => 0usize,
            Some(LoaderKind::Fabric) => 1usize,
            Some(LoaderKind::Forge) => 2usize,
            Some(LoaderKind::NeoForge) => 3usize,
        };
        let instance_loader_choices = RadioGroup::horizontal("instance-loader-kind")
            .gap_4()
            .selected_index(Some(instance_loader_index))
            .disabled(self.download.active)
            .on_click(cx.listener(|this, index: &usize, _, cx| {
                this.instance_loader_kind = match index {
                    0 => None,
                    1 => Some(LoaderKind::Fabric),
                    2 => Some(LoaderKind::Forge),
                    _ => Some(LoaderKind::NeoForge),
                };
                cx.notify();
            }))
            .children([
                Radio::new("instance-loader-vanilla").label("原版"),
                Radio::new("instance-loader-fabric").label("Fabric"),
                Radio::new("instance-loader-forge").label("Forge"),
                Radio::new("instance-loader-neoforge").label("NeoForge"),
            ]);
        let mut instance_loader_row = h_flex().gap_4().flex_wrap().items_end().child(
            v_flex()
                .gap_2()
                .child(div().text_xs().text_color(muted_fg).child("加载器"))
                .child(instance_loader_choices),
        );
        if self.instance_loader_kind.is_some() {
            instance_loader_row = instance_loader_row.child(labeled_input(
                "加载器版本（可选）",
                &self.inputs.instance_loader_version,
                220.,
            ));
        }
        instance_loader_row = instance_loader_row
            .child(
                Checkbox::new("instance-isolated")
                    .label("实例隔离（推荐）")
                    .checked(self.instance_isolated)
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.instance_isolated = *checked;
                        cx.notify();
                    })),
            )
            .child(
                Button::new("instance-create-install")
                    .form_action()
                    .primary()
                    .label("创建并安装")
                    .disabled(self.download.active)
                    .on_click(cx.listener(|this, _, _, cx| this.create_and_install(cx))),
            );

        let form = Self::card(cx)
            .child(
                v_flex()
                    .gap_1()
                    .child(div().text_lg().font_bold().child("创建并安装实例"))
                    .child(div().text_sm().text_color(muted_fg).child(
                        "可在创建时一并安装 Fabric / Forge / NeoForge；版本与加载器元数据只从各自官方来源读取。",
                    )),
            )
            .child(
                h_flex()
                    .gap_4()
                    .flex_wrap()
                    .items_end()
                    .child(labeled_input("实例名称", &self.inputs.instance_name, 200.))
                    .child(labeled_input(
                        "Minecraft 版本 ID",
                        &self.inputs.version_id,
                        190.,
                    ))
                    .child(labeled_input("最大内存 (MiB)", &self.inputs.memory, 150.))
                    .child(labeled_input("附加 JVM 参数", &self.inputs.jvm_args, 280.)),
            )
            .child(instance_loader_row);

        let selected_loader_instance = self
            .selected_instance_id
            .as_deref()
            .and_then(|id| self.instances.get(id))
            .cloned();
        let loader_running = selected_loader_instance.as_ref().is_some_and(|instance| {
            self.running
                .get(&instance.id)
                .is_some_and(|view| view.status == GameStatus::Running)
        });
        let can_install_loader =
            selected_loader_instance.is_some() && !self.download.active && !loader_running;
        let loader_index = match self.loader_kind {
            LoaderKind::Fabric => 0usize,
            LoaderKind::Forge => 1usize,
            LoaderKind::NeoForge => 2usize,
        };
        let loader_target = if let Some(instance) = &selected_loader_instance {
            v_flex()
                .gap_1()
                .min_w(px(240.))
                .child(div().text_xs().text_color(muted_fg).child("目标实例"))
                .child(div().font_bold().child(instance.name.clone()))
                .child(div().text_xs().text_color(muted_fg).child(format!(
                    "Minecraft {} · 当前 {}",
                    instance
                        .minecraft_version
                        .as_deref()
                        .unwrap_or(&instance.version_id),
                    instance.loader.as_deref().unwrap_or("原版")
                )))
                .into_any_element()
        } else {
            v_flex()
                .gap_1()
                .min_w(px(240.))
                .child(div().text_xs().text_color(muted_fg).child("目标实例"))
                .child(div().font_bold().child("请先选择实例"))
                .child(
                    div()
                        .text_xs()
                        .text_color(muted_fg)
                        .child("在实例列表选择一个实例"),
                )
                .into_any_element()
        };
        let loader_choices = RadioGroup::horizontal("loader-kind")
            .gap_4()
            .selected_index(Some(loader_index))
            .disabled(self.download.active)
            .on_click(cx.listener(|this, index: &usize, _, cx| {
                this.loader_kind = match index {
                    0 => LoaderKind::Fabric,
                    1 => LoaderKind::Forge,
                    _ => LoaderKind::NeoForge,
                };
                cx.notify();
            }))
            .children([
                Radio::new("loader-kind-fabric").label("Fabric"),
                Radio::new("loader-kind-forge").label("Forge"),
                Radio::new("loader-kind-neoforge").label("NeoForge"),
            ]);
        let loader_card = Self::card(cx)
            .child(
                v_flex()
                    .gap_1()
                    .child(div().text_lg().font_bold().child("安装模组加载器"))
                    .child(div().text_sm().text_color(muted_fg).child(
                        "使用官方元数据安装 Fabric、Forge 或 NeoForge，并将当前选中实例切换到新加载器版本。",
                    )),
            )
            .child(
                h_flex()
                    .gap_4()
                    .flex_wrap()
                    .items_end()
                    .child(loader_target)
                    .child(
                        v_flex()
                            .gap_2()
                            .child(div().text_xs().text_color(muted_fg).child("加载器"))
                            .child(loader_choices),
                    )
                    .child(labeled_input(
                        "加载器版本（可选）",
                        &self.inputs.loader_version,
                        220.,
                    ))
                    .child(
                        Button::new("loader-install")
                            .form_action()
                            .primary()
                            .label("安装加载器")
                            .disabled(!can_install_loader)
                            .on_click(cx.listener(|this, _, _, cx| this.install_loader(cx))),
                    ),
            );

        let download_card = self.render_download_card(cx);
        let mut page = v_flex().w_full().gap_5();
        if let Some(download_card) = download_card {
            page = page.child(download_card);
        }
        page = page.child(reveal("instances-local-card", 30, local_card));

        let mut recent_versions_card = None;
        if self.versions_loaded {
            let latest: Vec<VersionSummary> = self
                .versions
                .iter()
                .filter(|version| version.version_type == "release")
                .take(8)
                .cloned()
                .collect();
            let choices = h_flex()
                .gap_4()
                .flex_wrap()
                .children(latest.into_iter().map(|version| {
                    let id = version.id.clone();
                    let button_id = version.id.clone();
                    let release_date = version.release_time.chars().take(10).collect::<String>();
                    h_flex()
                        .w(px(300.))
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .px_4()
                        .py_3()
                        .rounded(px(12.))
                        .border_1()
                        .border_color(border)
                        .bg(muted)
                        .child(
                            v_flex()
                                .gap_1()
                                .min_w_0()
                                .child(div().font_bold().child(version.id))
                                .child(div().text_xs().text_color(muted_fg).child(release_date)),
                        )
                        .child(
                            Button::new(format!("instance-pick-{button_id}"))
                                .inline_action()
                                .secondary()
                                .label("选用")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    let value = id.clone();
                                    this.inputs.version_id.update(cx, |state, cx| {
                                        state.set_value(value, window, cx);
                                    });
                                    this.set_notice(NoticeKind::Info, format!("已填入版本 {}", id));
                                    cx.notify();
                                })),
                        )
                }));
            recent_versions_card = Some(reveal(
                "instances-recent-versions",
                115,
                Self::card(cx)
                    .child(div().text_lg().font_bold().child("最近正式版"))
                    .child(choices),
            ));
        }

        let mut instance_list = Vec::<AnyElement>::new();
        if self.instances.instances.is_empty() {
            instance_list.push(reveal(
                "instances-empty",
                50,
                Self::card(cx).child(
                    v_flex()
                        .gap_1()
                        .child(div().text_lg().font_bold().child("还没有实例"))
                        .child(div().text_sm().text_color(muted_fg).child(
                            "填写版本 ID 后点击“创建并安装”，或先在设置中选择已有的 .minecraft 目录并扫描本机实例。",
                        )),
                ),
            ));
        }

        let instances = self.instances.instances.clone();
        for (index, instance) in instances.into_iter().enumerate() {
            let row_id = instance.id.clone();
            let is_local = instance.source == InstanceSource::Local;
            let selected = self.selected_instance_id.as_deref() == Some(instance.id.as_str());
            let status = self
                .running
                .get(&instance.id)
                .map(|view| view.status.clone());
            let is_running = status == Some(GameStatus::Running);
            let is_launching = self.launching.contains_key(&instance.id);
            let remove_id = instance.id.clone();
            let select_id = instance.id.clone();
            let install_id = instance.id.clone();
            let launch_id = instance.id.clone();
            let stop_id = instance.id.clone();
            let favorite_id = instance.id.clone();
            let is_favorite = instance.favorite;
            let memory_text = format!(
                "{} / {} MiB",
                instance
                    .min_memory_mb
                    .unwrap_or(self.settings.default_min_memory_mb),
                instance
                    .max_memory_mb
                    .unwrap_or(self.settings.default_max_memory_mb)
            );

            let row = div()
                .w_full()
                .p_4()
                .rounded(px(12.))
                .border_1()
                .border_color(if selected { primary } else { border })
                .bg(if selected {
                    primary.opacity(0.08)
                } else {
                    popover
                })
                .child(
                    h_flex()
                        .justify_between()
                        .items_start()
                        .gap_4()
                        .flex_wrap()
                        .child(
                            v_flex()
                                .gap_2()
                                .flex_1()
                                .min_w(px(260.))
                                .child(
                                    h_flex()
                                        .gap_3()
                                        .items_center()
                                        .child(div().font_bold().child(instance.name.clone()))
                                        .child(
                                            Button::new(format!("instance-favorite-{favorite_id}"))
                                                .icon_action()
                                                .ghost()
                                                .icon(if is_favorite {
                                                    IconName::StarFill
                                                } else {
                                                    IconName::Star
                                                })
                                                .text_color(if is_favorite {
                                                    primary
                                                } else {
                                                    muted_fg
                                                })
                                                .tooltip(if is_favorite {
                                                    "取消收藏"
                                                } else {
                                                    "收藏"
                                                })
                                                .accessibility_label(if is_favorite {
                                                    "取消收藏实例"
                                                } else {
                                                    "收藏实例"
                                                })
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.toggle_instance_favorite(&favorite_id, cx);
                                                })),
                                        )
                                        .when(selected, |row| {
                                            row.child(status_badge("当前", primary))
                                        })
                                        .when(is_local, |row| {
                                            row.child(status_badge("本机", success))
                                        })
                                        .when(is_launching, |row| {
                                            row.child(status_badge("启动中", primary))
                                        })
                                        .when_some(status.clone(), |row, status| {
                                            let (text, color) = match status {
                                                GameStatus::Running => ("运行中", success),
                                                GameStatus::Exited { success: true, .. } => {
                                                    ("已退出", muted_fg)
                                                }
                                                GameStatus::Exited { success: false, .. } => {
                                                    ("异常退出", danger)
                                                }
                                                GameStatus::Failed(_) => ("失败", danger),
                                            };
                                            row.child(status_badge(text, color))
                                        }),
                                )
                                .child(div().text_sm().child(format!(
                                    "Minecraft {} · {} · {} · 内存 {}",
                                    instance.version_id,
                                    instance.loader.as_deref().unwrap_or("标准安装"),
                                    match (is_local, instance.mode) {
                                        (true, GameDirectoryMode::Isolated) => "本机隔离",
                                        (true, GameDirectoryMode::Shared) => "共享 .minecraft",
                                        (false, GameDirectoryMode::Isolated) => "实例隔离",
                                        (false, GameDirectoryMode::Shared) => "共享 .minecraft",
                                    },
                                    memory_text
                                )))
                                .child(
                                    div().text_xs().text_color(muted_fg).child(format!(
                                        "游戏目录：{}",
                                        instance.game_dir.display()
                                    )),
                                ),
                        )
                        .child(
                            h_flex()
                                .gap_4()
                                .flex_wrap()
                                .justify_end()
                                .child(
                                    Button::new(format!("instance-select-{select_id}"))
                                        .compact_action()
                                        .secondary()
                                        .label("选择")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.select_instance(&select_id, cx);
                                        })),
                                )
                                .when(!is_local, |buttons| {
                                    buttons.child(
                                        Button::new(format!("instance-install-{install_id}"))
                                            .compact_action()
                                            .secondary()
                                            .label("安装 / 修复")
                                            .disabled(self.download.active)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.install_existing(&install_id, cx);
                                            })),
                                    )
                                })
                                .child(
                                    Button::new(format!("instance-launch-{launch_id}"))
                                        .compact_action()
                                        .primary()
                                        .label("启动")
                                        .disabled(is_running || is_launching)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.launch_instance(&launch_id, cx);
                                        })),
                                )
                                .when(is_running, |buttons| {
                                    buttons.child(
                                        Button::new(format!("instance-stop-{stop_id}"))
                                            .compact_action()
                                            .danger()
                                            .label("停止")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.stop_instance(&stop_id, cx);
                                            })),
                                    )
                                })
                                .child(
                                    Button::new(format!("instance-remove-{remove_id}"))
                                        .compact_action()
                                        .ghost()
                                        .label("移除")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.remove_instance_record(&remove_id, cx);
                                        })),
                                ),
                        ),
                );
            instance_list.push(reveal(
                format!("instance-row-{row_id}"),
                50 + (index as u64 * 10).min(60),
                row,
            ));
        }

        if !instance_list.is_empty() {
            page = page.child(v_flex().w_full().gap_4().children(instance_list));
        }
        page = page
            .child(reveal("instances-form-card", 90, form))
            .child(reveal("instances-loader-card", 105, loader_card));
        if let Some(recent_versions_card) = recent_versions_card {
            page = page.child(recent_versions_card);
        }

        v_flex()
            .id("instances-scroll")
            .size_full()
            .overflow_y_scroll()
            .p_6()
            .gap_5()
            .child(page)
            .into_any_element()
    }

    fn render_versions(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted;
        let muted_fg = cx.theme().muted_foreground;
        let primary = cx.theme().primary;
        let border = cx.theme().border;
        let query = input_value(&self.inputs.version_search, cx);
        let query_lower = query.to_lowercase();
        let query_active = !query_lower.is_empty();
        let matches_filter = |version: &VersionSummary| {
            (version.version_type == "release"
                || (self.show_snapshots && version.version_type == "snapshot"))
                && (!query_active || version.id.to_lowercase().contains(&query_lower))
        };
        let matching_count = self
            .versions
            .iter()
            .filter(|version| matches_filter(version))
            .count();
        let filtered: Vec<VersionSummary> = self
            .versions
            .iter()
            .filter(|version| matches_filter(version))
            .take(120)
            .cloned()
            .collect();
        let scope_label = if query_active {
            format!("搜索“{}”", truncate_chars(&query, 24))
        } else if self.show_snapshots {
            "正式版与快照版".into()
        } else {
            "仅正式版".into()
        };
        let summary = if self.versions_loaded {
            if matching_count > filtered.len() {
                format!(
                    "Mojang 官方清单 · {scope_label} · 共 {matching_count} 项，显示前 {} 项",
                    filtered.len()
                )
            } else {
                format!("Mojang 官方清单 · {scope_label} · {matching_count} 项")
            }
        } else {
            "从 Mojang 官方清单读取版本；成功后缓存到本地".into()
        };

        let header = Self::card(cx).child(
            h_flex()
                .justify_between()
                .items_end()
                .gap_4()
                .flex_wrap()
                .child(
                    v_flex()
                        .gap_2()
                        .child(div().text_lg().font_bold().child("Minecraft 版本"))
                        .child(div().text_sm().text_color(muted_fg).child(summary)),
                )
                .child(
                    h_flex()
                        .gap_4()
                        .items_end()
                        .flex_wrap()
                        .child(
                            v_flex()
                                .w(px(250.))
                                .gap_2()
                                .child(div().text_xs().child("筛选版本"))
                                .child(
                                    Input::new(&self.inputs.version_search)
                                        .aria_label("搜索版本")
                                        .cleanable(true)
                                        .disabled(!self.versions_loaded),
                                ),
                        )
                        .child(
                            h_flex().h(px(38.)).items_center().child(
                                Checkbox::new("show-snapshots")
                                    .label("显示快照版")
                                    .checked(self.show_snapshots)
                                    .disabled(!self.versions_loaded)
                                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                        this.show_snapshots = *checked;
                                        cx.notify();
                                    })),
                            ),
                        ),
                ),
        );

        let mut page = v_flex()
            .w_full()
            .gap_5()
            .child(reveal("versions-header", 0, header));
        if !self.versions_loaded {
            page = page.child(
                reveal(
                    "versions-not-loaded",
                    40,
                    Self::card(cx)
                        .child(
                            v_flex()
                                .gap_1()
                                .child(div().text_lg().font_bold().child("尚未载入版本列表"))
                                .child(div().text_sm().text_color(muted_fg).child(
                                    "点击右上角“刷新版本”从 Mojang 获取清单；成功后缓存到本地，断网时继续使用缓存。",
                                )),
                        )
                        .child(
                            h_flex().pt_1().child(
                                Button::new("versions-inline-refresh").toolbar_action()
                                    .primary()
                                    .label("载入版本列表")
                                    .disabled(self.versions_loading)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.refresh_versions(cx);
                                    })),
                            ),
                        ),
                ),
            );
        } else if filtered.is_empty() {
            let empty_title = if query_active {
                "没有匹配的版本"
            } else {
                "当前筛选无结果"
            };
            let empty_message = if query_active {
                format!(
                    "没有匹配“{}”的版本；请调整关键词或筛选条件。",
                    truncate_chars(&query, 32)
                )
            } else {
                "当前筛选条件下没有版本。".into()
            };
            page = page.child(reveal(
                "versions-empty",
                40,
                Self::card(cx).child(
                    v_flex()
                        .gap_1()
                        .child(div().text_lg().font_bold().child(empty_title))
                        .child(div().text_sm().text_color(muted_fg).child(empty_message)),
                ),
            ));
        } else {
            let rows = filtered.into_iter().map(|version| {
                let id = version.id.clone();
                let button_id = id.clone();
                let badge_color = if version.version_type == "release" {
                    primary
                } else {
                    muted_fg
                };
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap_4()
                    .px_4()
                    .py_3()
                    .rounded(px(10.))
                    .border_1()
                    .border_color(border)
                    .bg(muted)
                    .child(
                        h_flex()
                            .gap_4()
                            .flex_wrap()
                            .items_center()
                            .child(div().font_bold().child(version.id.clone()))
                            .child(status_badge(
                                if version.version_type == "release" {
                                    "正式版"
                                } else {
                                    "快照"
                                },
                                badge_color,
                            ))
                            .child(
                                div().text_xs().text_color(muted_fg).child(
                                    version.release_time.chars().take(10).collect::<String>(),
                                ),
                            ),
                    )
                    .child(
                        Button::new(format!("version-use-{button_id}"))
                            .compact_action()
                            .secondary()
                            .label("用于安装")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                let value = id.clone();
                                this.inputs.version_id.update(cx, |state, cx| {
                                    state.set_value(value, window, cx);
                                });
                                this.instance_isolated = true;
                                this.page = Page::Instances;
                                this.set_notice(
                                    NoticeKind::Info,
                                    format!("已选择 Minecraft {}，请设置实例名称和内存后安装", id),
                                );
                                cx.notify();
                            })),
                    )
            });
            page = page.child(reveal(
                "versions-list",
                40,
                v_flex().w_full().gap_4().children(rows),
            ));
        }

        v_flex()
            .id("versions-scroll")
            .size_full()
            .overflow_y_scroll()
            .p_6()
            .gap_5()
            .child(page)
            .into_any_element()
    }
}

impl LauncherApp {
    fn render_content(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted;
        let muted_fg = cx.theme().muted_foreground;
        let primary = cx.theme().primary;
        let success = cx.theme().success;
        let warning = cx.theme().warning;
        let border = cx.theme().border;
        let target = self.selected_content_target(self.content_kind);
        let selected_instance = self
            .selected_instance_id
            .as_deref()
            .and_then(|id| self.instances.get(id));

        let kind_index = match self.content_kind {
            ContentKind::Mod => 0usize,
            ContentKind::Modpack => 1usize,
            ContentKind::ResourcePack => 2usize,
            ContentKind::Shader => 3usize,
        };
        let kind_choices = RadioGroup::horizontal("content-kind")
            .gap_4()
            .selected_index(Some(kind_index))
            .disabled(self.content_loading || self.download.active)
            .on_click(cx.listener(|this, index: &usize, _, cx| {
                this.set_content_kind(
                    match *index {
                        0 => ContentKind::Mod,
                        1 => ContentKind::Modpack,
                        2 => ContentKind::ResourcePack,
                        _ => ContentKind::Shader,
                    },
                    cx,
                );
            }))
            .children([
                Radio::new("content-kind-mod").label("模组"),
                Radio::new("content-kind-modpack").label("整合包"),
                Radio::new("content-kind-resourcepack").label("资源包"),
                Radio::new("content-kind-shader").label("光影"),
            ]);

        let search_summary = if self.content_loading {
            format!("正在从 Modrinth 获取{}…", self.content_kind.label())
        } else if self.content_loaded {
            format!(
                "Modrinth 返回 {} 项，当前显示前 {} 项",
                self.content_total_hits,
                self.content_results.len()
            )
        } else {
            if self.content_kind.requires_loader() {
                "从 Modrinth 搜索并按当前实例的 Minecraft 版本与加载器筛选".into()
            } else {
                "从 Modrinth 搜索并按当前实例的 Minecraft 版本筛选".into()
            }
        };
        let search_summary_color = if self.content_loading {
            primary
        } else {
            muted_fg
        };
        let search_card = Self::card(cx)
            .child(
                v_flex()
                    .gap_1()
                    .child(div().text_lg().font_bold().child("Modrinth 内容"))
                    .child(
                        div()
                            .text_sm()
                            .text_color(search_summary_color)
                            .child(search_summary),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .gap_4()
                    .items_end()
                    .flex_wrap()
                    .child(
                        v_flex()
                            .gap_2()
                            .child(div().text_xs().child("内容类型"))
                            .child(kind_choices),
                    )
                    .child(
                        v_flex()
                            .w(px(300.))
                            .gap_2()
                            .child(div().text_xs().child("搜索内容"))
                            .child(
                                Input::new(&self.inputs.content_search)
                                    .aria_label("搜索内容")
                                    .cleanable(true)
                                    .disabled(self.content_loading),
                            ),
                    )
                    .child(
                        Button::new("content-search")
                            .toolbar_action()
                            .primary()
                            .label("搜索")
                            .disabled(self.content_loading)
                            .on_click(cx.listener(|this, _, _, cx| this.search_content(cx))),
                    ),
            );

        let (target_detail, target_badge, badge_color) = match target.as_ref() {
            Some((record, minecraft_version, loader)) => {
                let detail = match loader.as_deref() {
                    Some(loader) => format!(
                        "{} · Minecraft {} · {}",
                        record.name,
                        minecraft_version,
                        loader_label(loader)
                    ),
                    None => format!("{} · Minecraft {}", record.name, minecraft_version),
                };
                (detail, "可安装", success)
            }
            None => match selected_instance {
                None => ("尚未选择实例".to_owned(), "未选择", muted_fg),
                Some(instance)
                    if self.content_kind.requires_loader()
                        && normalize_modrinth_loader(
                            instance.loader.as_deref().unwrap_or_default(),
                        )
                        .is_none() =>
                {
                    (
                        format!("{} · 当前实例没有受支持的加载器", instance.name),
                        "需要加载器",
                        warning,
                    )
                }
                Some(instance) => (
                    format!("{} · 无法识别 Minecraft 版本", instance.name),
                    "版本未知",
                    warning,
                ),
            },
        };
        let target_note = match self.content_kind {
            ContentKind::ResourcePack => {
                "资源包将写入当前实例的 resourcepacks 目录，可在游戏内资源包菜单启用。"
            }
            ContentKind::Shader => {
                "光影将写入当前实例的 shaderpacks 目录，需要实例已安装 Iris 或 OptiFine。"
            }
            ContentKind::Mod | ContentKind::Modpack => {
                "内容只会写入当前实例的游戏目录；实例运行时不会写入。"
            }
        };
        let target_card = Self::card(cx).child(
            h_flex()
                .w_full()
                .justify_between()
                .items_center()
                .gap_4()
                .flex_wrap()
                .child(
                    v_flex()
                        .gap_2()
                        .min_w_0()
                        .flex_1()
                        .child(
                            h_flex()
                                .gap_3()
                                .items_center()
                                .child(div().text_lg().font_bold().child("安装目标"))
                                .child(status_badge(target_badge, badge_color)),
                        )
                        .child(div().text_sm().text_color(muted_fg).child(target_detail))
                        .child(div().text_xs().text_color(muted_fg).child(target_note)),
                )
                .child(
                    Button::new("content-browse-instances")
                        .compact_action()
                        .secondary()
                        .label("浏览实例")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.page = Page::Instances;
                            this.notice = None;
                            cx.notify();
                        })),
                ),
        );

        let mut page = v_flex()
            .id("content-scroll")
            .size_full()
            .overflow_y_scroll()
            .p_6()
            .gap_5()
            .child(reveal("content-search-card", 0, search_card))
            .child(reveal("content-target-card", 30, target_card));
        if let Some(download_card) = self.render_download_card(cx) {
            page = page.child(download_card);
        }
        if !self.content_warnings.is_empty() {
            page = page.child(reveal(
                "content-source-warnings",
                40,
                div()
                    .w_full()
                    .rounded(px(12.))
                    .border_1()
                    .border_color(warning.opacity(0.35))
                    .bg(warning.opacity(0.10))
                    .px_4()
                    .py_3()
                    .child(
                        v_flex()
                            .gap_2()
                            .child(div().text_sm().font_bold().child("内容源提示"))
                            .children(self.content_warnings.iter().map(|warning| {
                                div().text_xs().text_color(muted_fg).child(warning.clone())
                            })),
                    ),
            ));
        }

        if !self.content_loading && !self.content_loaded {
            page = page.child(reveal(
                "content-empty",
                50,
                Self::card(cx).child(
                    v_flex()
                        .gap_2()
                        .child(div().font_bold().child("还没有搜索结果"))
                        .child(
                            div()
                                .text_sm()
                                .text_color(muted_fg)
                                .child("填写关键词后点击“搜索”，也可以直接搜索热门内容。"),
                        ),
                ),
            ));
        } else if !self.content_loading && self.content_results.is_empty() {
            let no_results_hint = if self.content_kind.requires_loader() {
                "尝试更换关键词，或检查当前实例的版本与加载器。"
            } else {
                "尝试更换关键词，或检查当前实例的 Minecraft 版本。"
            };
            page = page.child(reveal(
                "content-no-results",
                50,
                Self::card(cx).child(
                    v_flex()
                        .gap_2()
                        .child(div().font_bold().child("没有找到可安装的内容"))
                        .child(div().text_sm().text_color(muted_fg).child(no_results_hint)),
                ),
            ));
        } else if !self.content_loading {
            let can_install = target.is_some() && !self.download.active;
            let target_version = target.as_ref().map(|(_, version, _)| version.clone());
            let cards = self
                .content_results
                .iter()
                .cloned()
                .enumerate()
                .map(|(index, project)| {
                    let installing =
                        self.content_install_project.as_deref() == Some(project.id.as_str());
                    let compatible = target_version.as_ref().is_some_and(|version| {
                        project
                            .versions
                            .iter()
                            .any(|candidate| candidate == version)
                    });
                    let avatar = first_visible_char(&project.title);
                    let icon_url = project
                        .icon_url
                        .clone()
                        .filter(|url| !url.trim().is_empty());
                    let description = if project.description.trim().is_empty() {
                        "没有提供简介".to_owned()
                    } else {
                        truncate_chars(project.description.trim(), 140)
                    };
                    let author = if project.author.trim().is_empty() {
                        project.source.label().to_owned()
                    } else {
                        project.author.clone()
                    };
                    let category_badges = project
                        .categories
                        .iter()
                        .take(4)
                        .map(|category| status_badge(category_label(category), muted_fg))
                        .collect::<Vec<_>>();
                    let project_id = project.id.clone();
                    let install_project = project.clone();
                    let mut project_icon = div()
                        .relative()
                        .size(px(56.))
                        .flex_shrink_0()
                        .rounded(px(12.))
                        .overflow_hidden()
                        .bg(muted)
                        .child(
                            div()
                                .absolute()
                                .size_full()
                                .rounded(px(12.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_lg()
                                .font_bold()
                                .child(avatar),
                        );
                    if let Some(icon_url) = icon_url {
                        project_icon = project_icon.child(
                            img(icon_url)
                                .absolute()
                                .size_full()
                                .rounded(px(12.))
                                .object_fit(ObjectFit::Cover),
                        );
                    }
                    let project_icon = project_icon.child(
                        div()
                            .absolute()
                            .size_full()
                            .rounded(px(12.))
                            .border_1()
                            .border_color(border),
                    );
                    let card = Self::card(cx).child(
                        h_flex()
                            .w_full()
                            .items_start()
                            .gap_4()
                            .child(project_icon)
                            .child(
                                v_flex()
                                    .min_w_0()
                                    .flex_1()
                                    .gap_3()
                                    .child(
                                        h_flex()
                                            .gap_3()
                                            .items_center()
                                            .flex_wrap()
                                            .child(
                                                div()
                                                    .text_lg()
                                                    .font_bold()
                                                    .child(project.title.clone()),
                                            )
                                            .when(installing, |row| {
                                                row.child(status_badge("安装中", primary))
                                            })
                                            .when(!installing && compatible, |row| {
                                                row.child(status_badge("适配当前实例", success))
                                            })
                                            .when(!project.downloadable, |row| {
                                                row.child(status_badge("不可直接下载", warning))
                                            }),
                                    )
                                    .child(div().text_sm().text_color(muted_fg).child(description))
                                    .child(
                                        h_flex()
                                            .gap_2()
                                            .flex_wrap()
                                            .items_center()
                                            .children(category_badges),
                                    )
                                    .child(div().text_xs().text_color(muted_fg).child(format!(
                                        "{author} · {} 次下载 · {}",
                                        format_download_count(project.downloads),
                                        project.source.label()
                                    ))),
                            )
                            .child(
                                Button::new(format!("content-install-{project_id}"))
                                    .toolbar_action()
                                    .primary()
                                    .label("安装")
                                    .disabled(!can_install || installing || !project.downloadable)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.install_content_project(install_project.clone(), cx)
                                    })),
                            ),
                    );
                    reveal(
                        format!("content-result-{}-{}", project.source.as_str(), project.id),
                        (index as u64 * 18).min(108),
                        card,
                    )
                })
                .collect::<Vec<_>>();
            page = page.child(v_flex().w_full().gap_4().children(cards));
        }

        page.into_any_element()
    }

    fn render_accounts(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let border = cx.theme().border;
        let muted = cx.theme().muted;
        let muted_fg = cx.theme().muted_foreground;
        let primary = cx.theme().primary;
        let success = cx.theme().success;
        let warning = cx.theme().warning;
        let danger = cx.theme().danger;

        let mut page = v_flex().w_full().gap_5().child(
            div().text_sm().text_color(muted_fg).child(
                "支持 Microsoft 正版、离线账户和 Yggdrasil / authlib-injector。令牌只写入系统凭据库；不可用时仅保留当前会话。",
            ),
        );

        if self.accounts.accounts.is_empty() {
            page = page.child(reveal(
                "accounts-empty",
                40,
                Self::card(cx).child(
                    v_flex()
                        .gap_1()
                        .child(div().text_lg().font_bold().child("还没有账户"))
                        .child(
                            div()
                                .text_sm()
                                .text_color(muted_fg)
                                .child("请在下方添加 Microsoft、离线或 Yggdrasil 账户。"),
                        ),
                ),
            ));
        } else {
            let active_id = self.accounts.active_account_id.clone();
            let pending_removal = self.pending_account_removal.clone();
            let rows =
                self.accounts
                    .accounts
                    .clone()
                    .into_iter()
                    .enumerate()
                    .map(|(index, account)| {
                        let row_key = account.id.clone();
                        let activate_id = account.id.clone();
                        let activate_button_id = account.id.clone();
                        let skin_id = account.id.clone();
                        let skin_button_id = account.id.clone();
                        let clear_skin_id = account.id.clone();
                        let clear_skin_button_id = account.id.clone();
                        let remove_id = account.id.clone();
                        let remove_button_id = account.id.clone();
                        let is_active = active_id.as_deref() == Some(account.id.as_str());
                        let is_offline = account.kind == AccountKind::Offline;
                        let has_skin = account.skin_path.is_some();
                        let confirming_removal =
                            pending_removal.as_deref() == Some(account.id.as_str());
                        let kind_color = match account.kind {
                            AccountKind::Microsoft => primary,
                            AccountKind::Offline => muted_fg,
                            AccountKind::Yggdrasil => success,
                        };
                        let remove_button =
                            Button::new(format!("account-remove-{remove_button_id}"))
                                .compact_action()
                                .label("移除");
                        let remove_button = if confirming_removal {
                            remove_button.danger()
                        } else {
                            remove_button.ghost()
                        };
                        let row = h_flex()
                            .w_full()
                            .items_center()
                            .justify_between()
                            .gap_4()
                            .flex_wrap()
                            .p_4()
                            .rounded(px(12.))
                            .border_1()
                            .border_color(if is_active { primary } else { border })
                            .bg(if is_active {
                                primary.opacity(0.08)
                            } else {
                                muted
                            })
                            .child(
                                h_flex()
                                    .gap_3()
                                    .items_center()
                                    .flex_1()
                                    .min_w(px(260.))
                                    .child(skin_avatar(
                                        account.skin_path.as_deref(),
                                        &account.username,
                                        40.,
                                        10.,
                                        cx,
                                    ))
                                    .child(
                                        v_flex()
                                            .gap_2()
                                            .min_w_0()
                                            .flex_1()
                                            .child(
                                                h_flex()
                                                    .gap_3()
                                                    .items_center()
                                                    .child(
                                                        div()
                                                            .font_bold()
                                                            .child(account.username.clone()),
                                                    )
                                                    .child(status_badge(
                                                        account_kind_label(account.kind),
                                                        kind_color,
                                                    ))
                                                    .when(is_active, |row| {
                                                        row.child(status_badge("当前账户", primary))
                                                    }),
                                            )
                                            .child(div().text_xs().text_color(muted_fg).child(
                                                format!(
                                        "UUID {} · {}",
                                        account.uuid,
                                        account.server_url.as_deref().unwrap_or("本地 / Microsoft")
                                    ),
                                            )),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap_4()
                                    .items_center()
                                    .justify_end()
                                    .flex_wrap()
                                    .when(!is_active, |row| {
                                        row.child(
                                            Button::new(format!(
                                                "account-activate-{activate_button_id}"
                                            ))
                                            .compact_action()
                                            .secondary()
                                            .label("设为当前")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.activate_account(&activate_id, cx);
                                            })),
                                        )
                                    })
                                    .when(is_offline, |row| {
                                        row.child(
                                            Button::new(format!("account-skin-{skin_button_id}"))
                                                .compact_action()
                                                .secondary()
                                                .label("设置皮肤")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.pick_skin_file(Some(skin_id.clone()), cx);
                                                })),
                                        )
                                    })
                                    .when(is_offline && has_skin, |row| {
                                        row.child(
                                            Button::new(format!(
                                                "account-skin-clear-{clear_skin_button_id}"
                                            ))
                                            .inline_action()
                                            .ghost()
                                            .label("清除")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.clear_offline_account_skin(&clear_skin_id);
                                                cx.notify();
                                            })),
                                        )
                                    })
                                    .when(confirming_removal, |row| {
                                        row.child(
                                            div()
                                                .text_xs()
                                                .text_color(danger)
                                                .child("再次点击即移除"),
                                        )
                                    })
                                    .child(remove_button.on_click(cx.listener(
                                        move |this, _, _, cx| {
                                            this.remove_account(&remove_id, cx);
                                        },
                                    ))),
                            );
                        reveal(
                            format!("account-row-{row_key}"),
                            (index as u64 * 25).min(120),
                            row,
                        )
                    });
            page = page.child(v_flex().w_full().gap_4().children(rows));
        }

        let pending_offline_skin = self.pending_offline_skin.clone();
        let offline_input_name = input_value(&self.inputs.offline_name, cx);
        let offline_avatar_name = if offline_input_name.is_empty() {
            "Player"
        } else {
            offline_input_name.as_str()
        };
        let offline_skin_detail = pending_offline_skin
            .as_ref()
            .map(|_| "皮肤已准备 · 启动时通过本地资源包应用".to_owned())
            .unwrap_or_else(|| {
                "选择 64×64 或 64×32 PNG 皮肤；启动时通过资源包应用，不上传文件".into()
            });
        let offline = Self::card(cx)
            .child(
                v_flex()
                    .gap_1()
                    .child(div().text_lg().font_bold().child("离线账户"))
                    .child(div().text_sm().text_color(muted_fg).child(
                        "离线 UUID 使用 Java 的 OfflinePlayer 算法生成；适合本地测试，不提供正版所有权验证。",
                    )),
            )
            .child(
                h_flex()
                    .w_full()
                    .gap_4()
                    .items_center()
                    .flex_wrap()
                    .child(skin_avatar(
                        pending_offline_skin.as_deref(),
                        offline_avatar_name,
                        52.,
                        12.,
                        cx,
                    ))
                    .child(
                        v_flex()
                            .gap_1()
                            .min_w(px(220.))
                            .flex_1()
                            .child(div().text_sm().font_bold().child("离线皮肤"))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted_fg)
                                    .child(offline_skin_detail),
                            ),
                    )
                    .child(
                        Button::new("account-skin-pick")
                            .toolbar_action()
                            .secondary()
                            .label("选择皮肤")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.pick_skin_file(None, cx);
                            })),
                    )
                    .when(pending_offline_skin.is_some(), |row| {
                        row.child(
                            Button::new("account-skin-clear-pending")
                                .inline_toolbar_action()
                                .ghost()
                                .label("清除")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.pending_offline_skin = None;
                                    cx.notify();
                                })),
                        )
                    }),
            )
            .child(
                h_flex().gap_4().items_end().flex_wrap()
                    .child(labeled_input("玩家名", &self.inputs.offline_name, 240.))
                    .child(
                        Button::new("account-add-offline").form_action()
                            .primary()
                            .label("添加离线账户")
                            .on_click(cx.listener(|this, _, _, cx| this.add_offline_account(cx))),
                    ),
            );

        let yggdrasil = Self::card(cx)
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .text_lg()
                            .font_bold()
                            .child("Yggdrasil / authlib-injector"),
                    )
                    .child(div().text_sm().text_color(muted_fg).child(
                        "输入认证服务器地址；如果只填站点根地址，启动器会尝试读取 X-Authlib-Injector-API-Location 或使用 /api/yggdrasil。",
                    )),
            )
            .child(
                v_flex().gap_4()
                    .child(labeled_input("服务器地址", &self.inputs.ygg_server, 460.))
                    .child(
                        h_flex().gap_4().items_end().flex_wrap()
                            .child(labeled_input("登录名（通常为邮箱）", &self.inputs.ygg_username, 250.))
                            .child(labeled_password_input("密码", &self.inputs.ygg_password, 250.))
                            .child(
                                Button::new("account-login-yggdrasil").form_action()
                                    .primary()
                                    .label("登录 Yggdrasil")
                                    .on_click(cx.listener(|this, _, _, cx| this.start_yggdrasil_login(cx))),
                            ),
                    ),
            );

        let has_custom_client_id = self
            .settings
            .msa_client_id
            .as_ref()
            .is_some_and(|value| !value.trim().is_empty());
        let has_client_id =
            !effective_microsoft_client_id(self.settings.msa_client_id.as_deref()).is_empty();
        let microsoft = Self::card(cx)
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        h_flex()
                            .gap_3()
                            .items_center()
                            .flex_wrap()
                            .child(div().text_lg().font_bold().child("Microsoft 正版账户"))
                            .child(status_badge(
                                if has_custom_client_id {
                                    "自定义客户端"
                                } else {
                                    "临时兼容"
                                },
                                if has_custom_client_id { success } else { warning },
                            )),
                    )
                    .child(div().text_sm().text_color(muted_fg).child(
                        "使用系统浏览器 + OAuth 2.0 Authorization Code + PKCE；启动器不接触 Microsoft 密码。",
                    )),
            )
            .when(!has_custom_client_id, |card| {
                card.child(
                    div()
                        .rounded(px(12.))
                        .border_1()
                        .border_color(warning.opacity(0.35))
                        .bg(warning.opacity(0.10))
                        .px_4()
                        .py_3()
                        .child(
                            v_flex()
                                .gap_1()
                                .child(
                                    div()
                                        .text_sm()
                                        .font_bold()
                                        .child("临时使用 Prism Launcher 公共客户端"),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(muted_fg)
                                        .child("Microsoft 登录页显示 Prism Launcher 属于正常情况；可在设置页填写自己的 Azure Client ID 覆盖。"),
                                ),
                        ),
                )
            })
            .child(
                h_flex().gap_4().items_center().flex_wrap()
                    .child(
                        Button::new("account-login-microsoft").form_action()
                            .primary()
                            .label("登录 Microsoft")
                            .disabled(!has_client_id)
                            .on_click(cx.listener(|this, _, _, cx| this.start_microsoft_login(cx))),
                    )
                    .child(
                        Button::new("account-go-settings").toolbar_action()
                            .secondary()
                            .label("前往设置")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.page = Page::Settings;
                                this.notice = None;
                    this.pending_account_removal = None;
                                cx.notify();
                            })),
                    ),
            );

        page = page
            .child(reveal("account-offline-card", 60, offline))
            .child(reveal("account-yggdrasil-card", 80, yggdrasil))
            .child(reveal("account-microsoft-card", 100, microsoft));

        v_flex()
            .id("accounts-scroll")
            .size_full()
            .overflow_y_scroll()
            .p_6()
            .gap_5()
            .child(page)
            .into_any_element()
    }

    fn render_settings(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let muted_fg = cx.theme().muted_foreground;
        let primary = cx.theme().primary;
        let success = cx.theme().success;
        let danger = cx.theme().danger;
        let border = cx.theme().border;
        let muted = cx.theme().muted;
        let minecraft_root_hint = render_minecraft_root_hint(
            &input_value(&self.inputs.minecraft_root, cx),
            muted_fg,
            success,
            danger,
        );
        let java_input = input_value(&self.inputs.java_path, cx);
        let java_hint = render_java_path_hint(
            &java_input,
            self.platform.java_executable_name(),
            muted_fg,
            success,
            danger,
        );
        let has_java_input = !normalize_local_path_input(&java_input).is_empty();
        let java_installations = self.java_installations.clone();
        let java_scan_running = self.java_scan_running;
        let java_scan_completed = self.java_scan_completed;
        let mut detected_java = v_flex().gap_4();
        if java_scan_running {
            detected_java = detected_java.child(
                div()
                    .text_xs()
                    .text_color(muted_fg)
                    .child("正在检测本机 Java…"),
            );
        } else if !java_installations.is_empty() {
            detected_java = detected_java.child(
                div()
                    .text_sm()
                    .font_bold()
                    .child(format!("检测到 {} 个本机 Java", java_installations.len())),
            );
            for (index, installation) in java_installations.iter().take(12).cloned().enumerate() {
                let path_text = installation.path.to_string_lossy().into_owned();
                let fill_path = path_text.clone();
                let version = installation
                    .major_version
                    .map(|major| format!("Java {major}"))
                    .unwrap_or_else(|| "Java（版本未知）".into());
                let vendor = installation.vendor.unwrap_or_else(|| "未知发行版".into());
                detected_java = detected_java.child(
                    h_flex()
                        .w_full()
                        .gap_4()
                        .justify_between()
                        .items_center()
                        .px_4()
                        .py_3()
                        .rounded(px(12.))
                        .border_1()
                        .border_color(border)
                        .bg(muted)
                        .child(
                            v_flex()
                                .gap_1()
                                .min_w_0()
                                .flex_1()
                                .child(
                                    h_flex()
                                        .gap_3()
                                        .items_center()
                                        .child(div().font_bold().child(version))
                                        .child(div().text_xs().text_color(muted_fg).child(vendor)),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(muted_fg)
                                        .min_w_0()
                                        .child(path_text),
                                ),
                        )
                        .child(
                            Button::new(format!("settings-use-java-{index}"))
                                .inline_action()
                                .secondary()
                                .label("填入")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    let value = fill_path.clone();
                                    this.inputs.java_path.update(cx, |state, cx| {
                                        state.set_value(value, window, cx);
                                    });
                                    this.set_notice(
                                        NoticeKind::Info,
                                        "已填入 Java 路径，点击“保存并应用”生效",
                                    );
                                    cx.notify();
                                })),
                        ),
                );
            }
        } else if java_scan_completed {
            detected_java = detected_java.child(
                div()
                    .text_xs()
                    .text_color(muted_fg)
                    .child("未自动检测到系统 Java，可手动选择 java.exe 或填写 Java 主目录。"),
            );
        } else {
            detected_java = detected_java.child(
                div()
                    .text_xs()
                    .text_color(muted_fg)
                    .child("启动器会自动检测系统 Java，也可以手动指定路径。"),
            );
        }
        let detected_java = detected_java.into_any_element();
        let java_disk_scan_running = self.java_disk_scan_running;
        let java_disk_scan_inspecting = self.java_disk_scan_inspecting;
        let java_disk_scan_current = self.java_disk_scan_current.clone();
        let java_disk_scan_directories = self.java_disk_scan_directories;
        let java_disk_scan_candidates = self.java_disk_scan_candidates;
        let full_disk_progress = java_disk_scan_running.then(|| {
            let current = java_disk_scan_current
                .as_ref()
                .map(|path| shorten_path(path))
                .unwrap_or_default();
            let text = if java_disk_scan_inspecting {
                format!(
                    "正在验证候选 Java：{current} · 已检查 {java_disk_scan_directories} 个目录 · 候选 {java_disk_scan_candidates} 个"
                )
            } else {
                format!(
                    "正在全盘扫描：已检查 {java_disk_scan_directories} 个目录 · 候选 {java_disk_scan_candidates} 个 · {current}"
                )
            };
            div()
                .w_full()
                .px_4()
                .py_3()
                .rounded(px(12.))
                .border_1()
                .border_color(border)
                .bg(muted)
                .child(div().text_xs().text_color(primary).child(text))
                .into_any_element()
        });
        let java_disk_button = if java_disk_scan_running {
            Button::new("settings-scan-java-disks")
                .toolbar_action()
                .danger()
                .label("停止扫描")
                .on_click(cx.listener(|this, _, _, cx| {
                    this.toggle_full_disk_java_scan(cx);
                }))
        } else {
            Button::new("settings-scan-java-disks")
                .toolbar_action()
                .secondary()
                .label("全盘扫描")
                .on_click(cx.listener(|this, _, _, cx| {
                    this.toggle_full_disk_java_scan(cx);
                }))
        };

        let java_download_active = self.java_download.active;
        let java_major_index = JAVA_DOWNLOAD_MAJORS
            .iter()
            .position(|major| *major == self.java_download_major)
            .unwrap_or(2);
        let java_version_choices = RadioGroup::horizontal("java-download-version")
            .gap_4()
            .selected_index(Some(java_major_index))
            .disabled(java_download_active)
            .on_click(cx.listener(|this, index: &usize, _, cx| {
                if let Some(major) = JAVA_DOWNLOAD_MAJORS.get(*index) {
                    this.java_download_major = *major;
                    cx.notify();
                }
            }))
            .children(JAVA_DOWNLOAD_MAJORS.into_iter().map(|major| {
                Radio::new(format!("java-version-{major}")).label(format!("Java {major}"))
            }));
        let java_download_controls = v_flex()
            .gap_2()
            .child(div().text_xs().text_color(muted_fg).child("目标版本"))
            .child(
                h_flex()
                    .gap_4()
                    .items_center()
                    .flex_wrap()
                    .child(java_version_choices)
                    .child(
                        Button::new("settings-download-java")
                            .form_action()
                            .primary()
                            .label("下载 Java")
                            .disabled(java_download_active)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.start_java_download(this.java_download_major, cx);
                            })),
                    ),
            );
        let java_download_panel = (self.java_download.active
            || !self.java_download.recent.is_empty())
        .then(|| {
            let active = self.java_download.active;
            let major = self.java_download.major.unwrap_or_default();
            let title = if active {
                format!("正在下载 Java {major}")
            } else {
                "Java 下载记录".into()
            };
            let source = self
                .java_download
                .source
                .map(|source| format!(" · {}", source.label()))
                .unwrap_or_default();
            let mut subtitle = format!("{}{source}", self.java_download.stage);
            if active && self.java_download.downloaded > 0 {
                subtitle.push_str(&format!(
                    " · {}",
                    format_bytes(self.java_download.downloaded)
                ));
                if let Some(total) = self.java_download.total.filter(|total| *total > 0) {
                    subtitle.push_str(&format!(" / {}", format_bytes(total)));
                }
            }
            let fraction = self
                .java_download
                .total
                .filter(|total| *total > 0)
                .map(|total| (self.java_download.downloaded as f32 / total as f32).clamp(0.0, 1.0));
            let mut panel = v_flex()
                .w_full()
                .gap_3()
                .rounded(px(12.))
                .border_1()
                .border_color(border)
                .bg(muted)
                .px_4()
                .py_4()
                .child(
                    h_flex()
                        .justify_between()
                        .items_center()
                        .gap_4()
                        .flex_wrap()
                        .child(
                            v_flex()
                                .gap_2()
                                .min_w_0()
                                .flex_1()
                                .child(div().font_bold().child(title))
                                .child(div().text_sm().text_color(muted_fg).child(subtitle)),
                        )
                        .when(active, |row| {
                            row.child(
                                Button::new("settings-cancel-java-download")
                                    .toolbar_action()
                                    .danger()
                                    .label("取消下载")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.cancel_java_download(cx);
                                    })),
                            )
                        }),
                );
            if active && let Some(fraction) = fraction {
                panel = panel.child(
                    div()
                        .w_full()
                        .h(px(8.))
                        .rounded_full()
                        .bg(border)
                        .overflow_hidden()
                        .child(
                            div()
                                .w(relative(fraction))
                                .h_full()
                                .rounded_full()
                                .bg(primary),
                        ),
                );
            }
            if !self.java_download.recent.is_empty() {
                panel = panel.child(
                    v_flex().gap_2().children(
                        self.java_download
                            .recent
                            .iter()
                            .rev()
                            .take(4)
                            .rev()
                            .map(|line| div().text_xs().text_color(muted_fg).child(line.clone())),
                    ),
                );
            }
            panel.into_any_element()
        });

        let theme_index = match self.settings.theme {
            ThemePreference::System => 0,
            ThemePreference::Light => 1,
            ThemePreference::Dark => 2,
        };
        let theme_choices = RadioGroup::horizontal("theme-choice")
            .gap_4()
            .selected_index(Some(theme_index))
            .on_click(cx.listener(|this, index: &usize, window, cx| {
                let theme = match index {
                    0 => ThemePreference::System,
                    1 => ThemePreference::Light,
                    _ => ThemePreference::Dark,
                };
                this.set_theme(theme, window, cx);
            }))
            .child(Radio::new("theme-system").label("跟随系统"))
            .child(Radio::new("theme-light").label("亮色"))
            .child(Radio::new("theme-dark").label("暗色"));

        let settings_card = Self::card(cx)
            .child(div().text_lg().font_bold().child("启动器设置"))
            .child(
                v_flex()
                    .gap_4()
                    .child(
                        h_flex().gap_4().items_end().flex_wrap()
                            .child(labeled_input(
                                "全局连接数（1–32）",
                                &self.inputs.concurrency,
                                190.,
                            ))
                            .child(
                                Checkbox::new("settings-bmclapi")
                                    .label("启用 BMCLAPI 文件镜像")
                                    .checked(self.settings.use_bmclapi)
                                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                        this.settings.use_bmclapi = *checked;
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(div().text_xs().text_color(muted_fg).child(
                        "镜像只用于具有可信校验和的文件；失败切回官方源时会显式告警。认证与修改类请求永不经过镜像。",
                    )),
            )
            .child(
                v_flex().gap_3()
                    .child(div().text_sm().font_bold().child("主题"))
                    .child(theme_choices),
            )
            .child(
                v_flex()
                    .gap_3()
                    .child(
                        h_flex()
                            .gap_4()
                            .items_end()
                            .flex_wrap()
                            .child(labeled_input(
                                "Minecraft 位置",
                                &self.inputs.minecraft_root,
                                430.,
                            ))
                            .child(
                                Button::new("settings-browse-root").toolbar_action()
                                    .secondary()
                                    .label("选择文件夹")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.pick_minecraft_folder(cx);
                                    })),
                            ),
                    )
                    .child(minecraft_root_hint)
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted_fg)
                            .child("仅影响之后创建的实例；已有实例目录不会移动。"),
                    ),
            )
            .child(
                v_flex()
                    .gap_3()
                    .child(div().text_sm().font_bold().child("Java 运行环境"))
                    .child(
                        h_flex()
                            .gap_4()
                            .items_end()
                            .flex_wrap()
                            .child(labeled_input(
                                "Java 可执行文件或主目录",
                                &self.inputs.java_path,
                                360.,
                            ))
                            .child(
                                Button::new("settings-browse-java").toolbar_action()
                                    .secondary()
                                    .label("选择 Java")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.pick_java_file(cx);
                                    })),
                            )
                            .child(
                                Button::new("settings-detect-java").toolbar_action()
                                    .secondary()
                                    .label("检测 Java")
                                    .disabled(java_scan_running)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.detect_java(cx);
                                    })),
                            )
                            .child(java_disk_button)
                            .when(has_java_input, |row| {
                                row.child(
                                    Button::new("settings-clear-java").inline_toolbar_action()
                                        .ghost()
                                        .label("清空")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.inputs.java_path.update(cx, |state, cx| {
                                                state.set_value("", window, cx);
                                            });
                                            this.notice = None;
                                            cx.notify();
                                        })),
                                )
                            }),
                    )
                    .child(java_hint)
                    .when_some(full_disk_progress, |column, progress| {
                        column.child(reveal("java-disk-scan-progress", 0, progress))
                    })
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted_fg)
                            .child("本机已有实例同样使用此设置；Java 17 缺失时回退 Java 21。"),
                    ),
            )
            .child(
                v_flex()
                    .gap_2()
                    .child(labeled_input(
                        "Microsoft OAuth 客户端 ID（可选覆盖）",
                        &self.inputs.msa_client_id,
                        520.,
                    ))
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted_fg)
                            .child("留空时临时使用 Prism Launcher 的公开 Azure 客户端 ID；登录页显示 Prism Launcher 属于正常情况。"),
                    ),
            )
            .child(
                h_flex().gap_4().child(
                    Button::new("settings-save")
                        .form_action()
                        .primary()
                        .label("保存并应用")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.save_settings(window, cx)
                        })),
                ),
            );

        let java_tools_card = Self::card(cx)
            .child(
                v_flex()
                    .gap_1()
                    .child(div().text_lg().font_bold().child("Java 下载与本机检测"))
                    .child(div().text_sm().text_color(muted_fg).child(
                        "下载源严格按 GraalVM → Zulu → OpenJDK（Temurin）顺序尝试；不可用时会显式提示回退。",
                    )),
            )
            .child(java_download_controls)
            .when_some(java_download_panel, |card, panel| {
                card.child(reveal("java-download-panel", 0, panel))
            })
            .child(reveal("detected-java-list", 40, detected_java));

        let info_card = Self::card(cx)
            .child(div().text_lg().font_bold().child("运行信息"))
            .child(v_flex().gap_4().children([
                info_row(
                    "配置目录",
                    self.paths.config_dir().display().to_string(),
                    border,
                    muted,
                ),
                info_row(
                    "数据目录",
                    self.paths.data_dir().display().to_string(),
                    border,
                    muted,
                ),
                info_row(
                    "缓存目录",
                    self.paths.cache_dir().display().to_string(),
                    border,
                    muted,
                ),
                info_row(
                    "平台",
                    format!(
                        "{} · {} · {} 内存",
                        os_label(self.platform.os),
                        arch_label(self.platform.arch),
                        format_bytes(self.platform.total_memory_bytes)
                    ),
                    border,
                    muted,
                ),
                info_row(
                    "下载默认值",
                    "8 连接 · 16 MiB 起分片 · 8 MiB/片 · 单文件最多 4 片".into(),
                    border,
                    muted,
                ),
            ]))
            .child(
                div()
                    .text_xs()
                    .text_color(muted_fg)
                    .child("本地日志不会记录访问令牌；遥测默认关闭。当前版本不包含启动器自更新。"),
            );

        v_flex()
            .id("settings-scroll")
            .size_full()
            .overflow_y_scroll()
            .p_6()
            .gap_5()
            .child(
                v_flex()
                    .w_full()
                    .gap_5()
                    .child(reveal("settings-main-card", 0, settings_card))
                    .child(reveal("settings-java-card", 40, java_tools_card))
                    .child(reveal("settings-info-card", 60, info_card)),
            )
            .into_any_element()
    }
}

impl LauncherApp {
    fn render_main(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let background = cx.theme().background;
        let foreground = cx.theme().foreground;
        let notice = self.render_notice(cx);
        let sidebar = self.render_sidebar(cx);
        let header = self.render_header(cx);
        let page = self.render_page(cx);
        let mut root = div().relative().size_full().child(
            h_flex()
                .size_full()
                .bg(background)
                .text_color(foreground)
                .child(sidebar)
                .child(
                    v_flex()
                        .h_full()
                        .flex_1()
                        .min_w_0()
                        .child(header)
                        .when_some(notice, |column, notice| column.child(notice))
                        .child(div().flex_1().min_h_0().child(page)),
                ),
        );
        if let Some(pending) = self.pending_shader_install.clone() {
            root = root.child(self.render_shader_loader_dialog(&pending, cx));
        }
        root.into_any_element()
    }

    fn render_onboarding(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let background = cx.theme().background;
        let foreground = cx.theme().foreground;
        let muted_fg = cx.theme().muted_foreground;
        let primary = cx.theme().primary;
        let primary_foreground = cx.theme().primary_foreground;
        let success = cx.theme().success;
        let danger = cx.theme().danger;
        let minecraft_root_hint = render_minecraft_root_hint(
            &input_value(&self.inputs.minecraft_root, cx),
            muted_fg,
            success,
            danger,
        );
        let default_root = self
            .paths
            .default_game_root()
            .to_string_lossy()
            .into_owned();

        let mut card = Self::card(cx)
            .max_w(px(720.))
            .p_6()
            .child(
                h_flex()
                    .gap_4()
                    .items_center()
                    .child(
                        div()
                            .w(px(48.))
                            .h(px(48.))
                            .rounded(px(14.))
                            .bg(primary)
                            .text_color(primary_foreground)
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_xl()
                            .font_bold()
                            .child("V"),
                    )
                    .child(
                        v_flex()
                            .gap_1()
                            .child(
                                div()
                                    .text_2xl()
                                    .font_bold()
                                    .child("欢迎使用 Void Launcher"),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(muted_fg)
                                    .child("先设置 Minecraft 文件位置，只需这一步即可开始。"),
                            ),
                    ),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(muted_fg)
                    .child(
                        "共享 .minecraft 模式会直接使用此目录；实例隔离模式会在其下创建 instances/<实例 ID>。已有文件不会被移动。",
                    ),
            )
            .child(labeled_input(
                "Minecraft 位置",
                &self.inputs.minecraft_root,
                620.,
            ))
            .child(minecraft_root_hint);

        if let Some(notice) = &self.notice
            && notice.kind == NoticeKind::Error
        {
            card = card.child(
                div()
                    .rounded(px(12.))
                    .border_1()
                    .border_color(danger.opacity(0.35))
                    .bg(danger.opacity(0.10))
                    .px_4()
                    .py_3()
                    .text_sm()
                    .text_color(foreground)
                    .child(notice.text.clone()),
            );
        }

        let card = card.child(
            h_flex()
                .gap_4()
                .pt_4()
                .items_center()
                .flex_wrap()
                .child(
                    Button::new("onboarding-default-root")
                        .toolbar_action()
                        .secondary()
                        .label("使用默认位置")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            let value = default_root.clone();
                            this.inputs.minecraft_root.update(cx, |state, cx| {
                                state.set_value(value, window, cx);
                            });
                            this.notice = None;
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("onboarding-browse-root")
                        .toolbar_action()
                        .secondary()
                        .label("选择文件夹")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.pick_minecraft_folder(cx);
                        })),
                )
                .child(
                    Button::new("onboarding-complete")
                        .form_action()
                        .primary()
                        .label("进入启动器")
                        .on_click(
                            cx.listener(|this, _, window, cx| this.finish_onboarding(window, cx)),
                        ),
                ),
        );
        let card = card.relative().with_animation(
            "onboarding-card",
            Animation::new(Duration::from_millis(260)).with_easing(ease_out_quint()),
            |this, delta| this.opacity(delta).top(px((1.0 - delta) * 10.)),
        );

        v_flex()
            .size_full()
            .bg(background)
            .text_color(foreground)
            .items_center()
            .justify_center()
            .p_8()
            .child(card)
            .into_any_element()
    }
}

impl Render for LauncherApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(path) = self.pending_minecraft_root.take() {
            let value = path.to_string_lossy().into_owned();
            self.inputs.minecraft_root.update(cx, |state, cx| {
                state.set_value(value, window, cx);
            });
        }
        if let Some(path) = self.pending_java_path.take() {
            let value = path.to_string_lossy().into_owned();
            self.inputs.java_path.update(cx, |state, cx| {
                state.set_value(value, window, cx);
            });
        }
        if self.onboarding_open {
            self.render_onboarding(cx)
        } else {
            self.render_main(cx)
        }
    }
}

fn labeled_input(label: &'static str, input: &Entity<InputState>, width: f32) -> AnyElement {
    v_flex()
        .w(px(width))
        .gap_2()
        .child(div().text_xs().child(label))
        .child(Input::new(input).aria_label(label))
        .into_any_element()
}

fn labeled_password_input(
    label: &'static str,
    input: &Entity<InputState>,
    width: f32,
) -> AnyElement {
    v_flex()
        .w(px(width))
        .gap_2()
        .child(div().text_xs().child(label))
        .child(Input::new(input).aria_label(label).mask_toggle())
        .into_any_element()
}

fn skin_avatar(
    skin_path: Option<&Path>,
    fallback_name: &str,
    size: f32,
    radius: f32,
    cx: &Context<LauncherApp>,
) -> AnyElement {
    if let Some(avatar_path) = skin_path
        .map(skin::avatar_preview_path)
        .filter(|path| path.is_file())
    {
        return div()
            .size(px(size))
            .flex_shrink_0()
            .rounded(px(radius))
            .overflow_hidden()
            .border_1()
            .border_color(cx.theme().border)
            .child(img(avatar_path).size_full())
            .into_any_element();
    }
    let initial = fallback_name
        .chars()
        .find(|character| !character.is_whitespace())
        .map(|character| character.to_uppercase().collect::<String>())
        .unwrap_or_else(|| "?".to_owned());
    div()
        .size(px(size))
        .flex_shrink_0()
        .rounded(px(radius))
        .border_1()
        .border_color(cx.theme().border)
        .bg(cx.theme().muted)
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(size * 0.36))
        .font_bold()
        .text_color(cx.theme().foreground)
        .child(initial)
        .into_any_element()
}

fn reveal(
    id: impl Into<ElementId>,
    delay_ms: u64,
    element: impl IntoElement + 'static,
) -> AnyElement {
    const TOTAL_MS: u64 = 260;
    let delay_ratio = delay_ms.min(160) as f32 / TOTAL_MS as f32;
    let easing = move |delta: f32| {
        if delta <= delay_ratio {
            0.0
        } else {
            let value = ((delta - delay_ratio) / (1.0 - delay_ratio)).clamp(0.0, 1.0);
            1.0 - (1.0 - value).powi(5)
        }
    };
    div()
        .relative()
        .w_full()
        .child(element)
        .with_animation(
            id,
            Animation::new(Duration::from_millis(TOTAL_MS)).with_easing(easing),
            |this, delta| this.opacity(delta).top(px((1.0 - delta) * 10.)),
        )
        .into_any_element()
}

fn status_badge(label: impl Into<SharedString>, color: Hsla) -> AnyElement {
    div()
        .px(px(10.))
        .py(px(3.))
        .rounded(px(999.))
        .border_1()
        .border_color(color.opacity(0.45))
        .bg(color.opacity(0.12))
        .text_color(color)
        .text_xs()
        .child(label.into())
        .into_any_element()
}

fn info_row(label: &'static str, value: String, border: Hsla, background: Hsla) -> AnyElement {
    h_flex()
        .w_full()
        .items_center()
        .gap_4()
        .px_4()
        .py_3()
        .rounded(px(12.))
        .border_1()
        .border_color(border)
        .bg(background)
        .child(div().w(px(112.)).flex_shrink_0().font_bold().child(label))
        .child(div().text_xs().min_w_0().child(value))
        .into_any_element()
}

fn loader_label(loader: &str) -> String {
    match normalize_modrinth_loader(loader) {
        Some("fabric") => "Fabric".into(),
        Some("forge") => "Forge".into(),
        Some("neoforge") => "NeoForge".into(),
        Some("quilt") => "Quilt".into(),
        _ => loader.to_owned(),
    }
}

fn category_label(category: &str) -> String {
    match category.to_ascii_lowercase().as_str() {
        "fabric" => "Fabric".into(),
        "forge" => "Forge".into(),
        "neoforge" => "NeoForge".into(),
        "quilt" => "Quilt".into(),
        "iris" => "Iris".into(),
        "optifine" => "OptiFine".into(),
        "vanilla" => "原版".into(),
        "minecraft" => "Minecraft".into(),
        "modded" => "含模组".into(),
        "locale" => "语言".into(),
        "tweaks" => "调整".into(),
        "optimization" => "优化".into(),
        "utility" => "实用".into(),
        "library" => "前置库".into(),
        "adventure" => "冒险".into(),
        "decoration" => "装饰".into(),
        "worldgen" => "世界生成".into(),
        "technology" => "科技".into(),
        "magic" => "魔法".into(),
        "multiplayer" => "多人".into(),
        "management" => "管理".into(),
        "equipment" => "装备".into(),
        "mobs" => "生物".into(),
        "minigame" => "小游戏".into(),
        "food" => "食物".into(),
        "game-mechanics" => "机制".into(),
        "transportation" => "交通".into(),
        "storage" => "存储".into(),
        "lightweight" => "轻量".into(),
        _ => category.to_owned(),
    }
}

fn first_visible_char(value: &str) -> String {
    value
        .chars()
        .find(|character| !character.is_whitespace())
        .map(|character| character.to_uppercase().collect::<String>())
        .unwrap_or_else(|| "?".into())
}

fn format_download_count(value: u64) -> String {
    const TEN_THOUSAND: f64 = 10_000.0;
    const HUNDRED_MILLION: f64 = 100_000_000.0;
    let numeric = value as f64;
    if numeric >= HUNDRED_MILLION {
        format!("{:.2} 亿", numeric / HUNDRED_MILLION)
    } else if numeric >= TEN_THOUSAND {
        format!("{:.1} 万", numeric / TEN_THOUSAND)
    } else {
        value.to_string()
    }
}

fn account_kind_label(kind: AccountKind) -> &'static str {
    match kind {
        AccountKind::Microsoft => "Microsoft 正版",
        AccountKind::Offline => "离线账户",
        AccountKind::Yggdrasil => "Yggdrasil",
    }
}

fn os_label(os: OsKind) -> &'static str {
    match os {
        OsKind::Windows => "Windows",
        OsKind::MacOs => "macOS",
        OsKind::Linux => "Linux",
        OsKind::Other => "其他系统",
    }
}

fn arch_label(arch: ArchKind) -> &'static str {
    match arch {
        ArchKind::X86 => "x86",
        ArchKind::X86_64 => "x64",
        ArchKind::Arm64 => "ARM64",
        ArchKind::Other => "其他架构",
    }
}

fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    let value = bytes as f64;
    if value >= GIB {
        format!("{:.2} GiB", value / GIB)
    } else if value >= MIB {
        format!("{:.1} MiB", value / MIB)
    } else if value >= KIB {
        format!("{:.1} KiB", value / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn format_speed(bytes_per_second: u64) -> String {
    format!("{}/s", format_bytes(bytes_per_second))
}

fn merge_discovered_instances(
    instances: &mut InstancesFile,
    root: &Path,
    settings: &launcher_core::LauncherSettings,
) -> (usize, usize) {
    let discovered = discover_local_versions(root);
    let total = discovered.len();
    let mut added = 0usize;
    let now = Utc::now();

    for local in discovered {
        let LocalVersion {
            record_id,
            version_id,
            minecraft_version,
            directory,
            loader,
            isolated,
            ..
        } = local;
        let mode = if isolated {
            GameDirectoryMode::Isolated
        } else {
            GameDirectoryMode::Shared
        };
        let game_dir = if isolated {
            directory
        } else {
            root.to_path_buf()
        };
        let loader = Some(loader.label().to_owned());

        if let Some(existing) = instances
            .instances
            .iter_mut()
            .find(|instance| instance.id == record_id)
        {
            existing.version_id = version_id;
            existing.minecraft_version = minecraft_version;
            existing.mode = mode;
            existing.game_dir = game_dir;
            existing.content_root = root.to_path_buf();
            existing.source = InstanceSource::Local;
            existing.loader = loader;
            continue;
        }

        added += 1;
        instances.instances.push(InstanceRecord {
            id: record_id,
            name: version_id.clone(),
            version_id,
            minecraft_version,
            mode,
            game_dir,
            content_root: root.to_path_buf(),
            java_path: None,
            min_memory_mb: Some(settings.default_min_memory_mb),
            max_memory_mb: Some(settings.default_max_memory_mb),
            jvm_args: Vec::new(),
            created_at: now,
            last_played_at: None,
            source: InstanceSource::Local,
            loader,
            favorite: false,
            skip_shader_loader_check: false,
        });
    }

    (total, added)
}

fn java_path_key(path: &Path) -> String {
    let normalized = normalize_local_path_input(&path.to_string_lossy());
    if cfg!(windows) {
        normalized.to_ascii_lowercase()
    } else {
        normalized
    }
}

fn resolve_java_path(
    raw: &str,
    executable_name: &str,
) -> std::result::Result<Option<PathBuf>, String> {
    let normalized = normalize_local_path_input(raw);
    if normalized.is_empty() {
        return Ok(None);
    }
    let absolute = std::path::absolute(Path::new(&normalized))
        .map_err(|error| format!("无法解析 Java 路径：{error}"))?;
    if absolute.is_file() {
        return Ok(Some(absolute));
    }
    if absolute.is_dir() {
        let nested = absolute.join("bin").join(executable_name);
        if nested.is_file() {
            return Ok(Some(nested));
        }
        let direct = absolute.join(executable_name);
        if direct.is_file() {
            return Ok(Some(direct));
        }
        return Err(format!(
            "目录中未找到 Java 可执行文件：{}",
            nested.display()
        ));
    }
    Err(format!("Java 路径不存在：{}", absolute.display()))
}

fn java_picker_start(raw: &str, executable_name: &str) -> Option<PathBuf> {
    let normalized = normalize_local_path_input(raw);
    if normalized.is_empty() {
        return None;
    }
    if let Ok(Some(path)) = resolve_java_path(&normalized, executable_name) {
        return path.parent().map(Path::to_path_buf);
    }
    let path = std::path::absolute(Path::new(&normalized)).ok()?;
    if path.is_dir() {
        Some(path)
    } else {
        path.parent()
            .filter(|parent| parent.is_dir())
            .map(Path::to_path_buf)
    }
}

fn render_java_path_hint(
    raw: &str,
    executable_name: &str,
    muted: Hsla,
    success: Hsla,
    danger: Hsla,
) -> AnyElement {
    let (text, color) = match resolve_java_path(raw, executable_name) {
        Ok(Some(path)) => (format!("已指定 Java：{}", shorten_path(&path)), success),
        Ok(None) => (
            "留空时将按版本要求自动发现 Java 或使用 Mojang Runtime。".into(),
            muted,
        ),
        Err(error) => (error, danger),
    };
    div()
        .text_xs()
        .text_color(color)
        .child(text)
        .into_any_element()
}

fn normalize_minecraft_root(raw: &str) -> std::result::Result<PathBuf, String> {
    let normalized = normalize_local_path_input(raw);
    if normalized.is_empty() {
        return Err("Minecraft 位置不能为空。".into());
    }
    let path = PathBuf::from(normalized);
    let absolute =
        std::path::absolute(&path).map_err(|error| format!("无法解析 Minecraft 位置：{error}"))?;
    std::fs::create_dir_all(&absolute)
        .map_err(|error| format!("无法创建目录 {}：{error}", absolute.display()))?;
    if !absolute.is_dir() {
        return Err(format!("{} 不是目录。", absolute.display()));
    }
    Ok(absolute)
}

#[derive(Debug, Clone)]
enum MinecraftRootPreview {
    Empty,
    MinecraftDirectory(PathBuf),
    Directory(PathBuf),
    Missing(PathBuf),
    Invalid(String),
}

fn inspect_minecraft_root(raw: &str) -> MinecraftRootPreview {
    let normalized = normalize_local_path_input(raw);
    if normalized.is_empty() {
        return MinecraftRootPreview::Empty;
    }
    let absolute = match std::path::absolute(Path::new(&normalized)) {
        Ok(path) => path,
        Err(error) => return MinecraftRootPreview::Invalid(error.to_string()),
    };
    if !absolute.is_dir() {
        return MinecraftRootPreview::Missing(absolute);
    }
    const MARKERS: [&str; 3] = ["versions", "libraries", "assets"];
    if MARKERS.iter().any(|name| absolute.join(name).is_dir()) {
        MinecraftRootPreview::MinecraftDirectory(absolute)
    } else {
        MinecraftRootPreview::Directory(absolute)
    }
}

fn render_minecraft_root_hint(raw: &str, muted: Hsla, success: Hsla, danger: Hsla) -> AnyElement {
    let (text, color) = match inspect_minecraft_root(raw) {
        MinecraftRootPreview::Empty => (
            "支持 D:/Ali/.minecraft 或 D:\\Ali\\.minecraft 格式，也可点击“选择文件夹…”。"
                .to_owned(),
            muted,
        ),
        MinecraftRootPreview::MinecraftDirectory(path) => (
            format!("已识别本机 Minecraft 目录：{}", shorten_path(&path)),
            success,
        ),
        MinecraftRootPreview::Directory(path) if path.join(".minecraft").is_dir() => (
            format!(
                "已识别本机目录：{}（直接使用当前目录，不会自动追加 .minecraft）",
                shorten_path(&path)
            ),
            success,
        ),
        MinecraftRootPreview::Directory(path) => {
            (format!("已识别本机目录：{}", shorten_path(&path)), success)
        }
        MinecraftRootPreview::Missing(path) => (
            format!("目录尚不存在，保存时将创建：{}", shorten_path(&path)),
            muted,
        ),
        MinecraftRootPreview::Invalid(error) => (format!("无法识别该路径：{error}"), danger),
    };
    div()
        .text_xs()
        .text_color(color)
        .child(text)
        .into_any_element()
}

fn truncate_chars(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        return value.to_owned();
    }
    let mut output: String = value.chars().take(max_chars.saturating_sub(1)).collect();
    output.push('…');
    output
}

fn shorten_path(path: &Path) -> String {
    let text = path.display().to_string();
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= 42 {
        return text;
    }
    let head: String = chars.iter().take(18).collect();
    let tail: String = chars.iter().skip(chars.len() - 23).collect();
    format!("{head}…{tail}")
}
