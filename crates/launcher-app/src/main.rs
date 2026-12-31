extern crate gpui_kit as gpui;

mod app;
mod remote_http;

use std::sync::Arc;

use app::{AppBootstrap, LauncherApp};
use gpui_kit::assets::Assets;
use gpui_kit::*;
use launcher_core::{
    LauncherServices, LauncherSettings, load_accounts, load_instances, load_settings,
};
use launcher_platform::{
    AppPaths, CredentialStore, InstanceLock, KeyringCredentialStore, PlatformInfo,
};

fn main() {
    let paths = AppPaths::discover().expect("failed to resolve application directories");
    paths
        .ensure()
        .expect("failed to create application directories");

    let file_appender = tracing_appender::rolling::daily(paths.logs_dir(), "void-launcher.log");
    let (non_blocking, _log_guard) = tracing_appender::non_blocking(file_appender);
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "void_launcher=info,launcher_core=info".into()),
        )
        .with_writer(non_blocking)
        .with_ansi(false)
        .with_target(false)
        .init();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("void-launcher-worker")
        .build()
        .expect("failed to create Tokio runtime");

    let paths = AppPaths::discover().expect("failed to resolve application directories");
    paths
        .ensure()
        .expect("failed to create application directories");
    let app_lock_path = paths.data_dir().join("launcher.lock");
    let app_lock = match InstanceLock::try_acquire(&app_lock_path) {
        Ok(lock) => Some(lock),
        Err(launcher_platform::InstanceLockError::AlreadyLocked { .. }) => {
            eprintln!("Void Launcher 已经在运行，请切换到已打开的窗口。");
            return;
        }
        Err(error) => {
            eprintln!("无法创建启动器单实例锁：{error}");
            return;
        }
    };

    let platform = PlatformInfo::current();
    let settings = load_settings(paths.settings_file(), &platform).unwrap_or_else(|error| {
        eprintln!("读取设置失败，将使用默认设置：{error}");
        LauncherSettings::default_for(&platform)
    });
    let accounts = load_accounts(paths.accounts_file()).unwrap_or_else(|error| {
        eprintln!("读取账户元数据失败：{error}");
        Default::default()
    });
    let instances = load_instances(paths.instances_file()).unwrap_or_else(|error| {
        eprintln!("读取实例元数据失败：{error}");
        Default::default()
    });
    let credentials: Arc<dyn CredentialStore> = Arc::new(KeyringCredentialStore::default());
    let services = LauncherServices::new(paths.clone(), credentials.clone(), &settings)
        .expect("failed to initialize launcher services");
    let bootstrap = AppBootstrap {
        runtime: runtime.handle().clone(),
        paths,
        platform,
        credentials,
        settings,
        accounts,
        instances,
        services,
        app_lock,
    };

    let http_client = remote_http::new_client(runtime.handle().clone())
        .expect("failed to initialize remote HTTP client");
    gpui_kit::application()
        .with_assets(Assets)
        .with_http_client(http_client)
        .run(move |cx| {
            gpui_kit::init(cx);
            let window_options = WindowOptions {
                window_bounds: Some(WindowBounds::centered(None, size(px(1240.), px(820.)), cx)),
                ..Default::default()
            };
            gpui_kit::open_window(window_options, cx, move |window, cx| {
                cx.new(|cx| LauncherApp::new(bootstrap, window, cx))
            })
            .detach_and_log_err(cx);
        });
}
