use std::sync::Arc;

use launcher_platform::{AppPaths, CredentialStore, PlatformInfo};

use crate::auth::AuthService;
use crate::download::DownloadOptions;
use crate::error::Result;
use crate::install::Installer;
use crate::launch::LaunchService;
use crate::model::VersionManifest;
use crate::modrinth::ModrinthService;
use crate::network::{Endpoints, NetworkService};
use crate::storage::LauncherSettings;

/// Shared, immutable service graph used by the UI. User preferences that
/// change network behavior are applied by rebuilding this bundle.
#[derive(Clone)]
pub struct LauncherServices {
    paths: AppPaths,
    platform: PlatformInfo,
    credentials: Arc<dyn CredentialStore>,
    network: NetworkService,
    installer: Arc<Installer>,
    modrinth: Arc<ModrinthService>,
    auth: Arc<AuthService>,
    launch: Arc<LaunchService>,
}

impl LauncherServices {
    pub fn new(
        paths: AppPaths,
        credentials: Arc<dyn CredentialStore>,
        settings: &LauncherSettings,
    ) -> Result<Self> {
        let platform = PlatformInfo::current();
        let network = NetworkService::new(Endpoints::default(), settings.use_bmclapi)?;
        let options = DownloadOptions::default().with_concurrency(settings.download_concurrency);
        let modrinth = Arc::new(ModrinthService::new(network.clone(), options.clone()));
        let installer = Arc::new(Installer::new(network.clone(), options));
        let auth = Arc::new(AuthService::new(network.clone(), credentials.clone()));
        let launch = Arc::new(LaunchService::new(platform.clone()));
        Ok(Self {
            paths,
            platform,
            credentials,
            network,
            installer,
            modrinth,
            auth,
            launch,
        })
    }

    pub fn paths(&self) -> &AppPaths {
        &self.paths
    }
    pub fn platform(&self) -> &PlatformInfo {
        &self.platform
    }
    pub fn credentials(&self) -> &Arc<dyn CredentialStore> {
        &self.credentials
    }
    pub fn network(&self) -> &NetworkService {
        &self.network
    }
    pub fn installer(&self) -> &Arc<Installer> {
        &self.installer
    }
    pub fn modrinth(&self) -> &Arc<ModrinthService> {
        &self.modrinth
    }
    pub fn auth(&self) -> &Arc<AuthService> {
        &self.auth
    }
    pub fn launch(&self) -> &Arc<LaunchService> {
        &self.launch
    }

    pub async fn fetch_manifest(&self, force_refresh: bool) -> Result<VersionManifest> {
        self.installer
            .fetch_manifest(self.paths.cache_dir(), force_refresh)
            .await
    }
}
