use std::sync::Arc;

use launcher_platform::{AppPaths, CredentialStore, PlatformInfo};

use crate::auth::AuthService;
use crate::content::CURSEFORGE_API_KEY_ENTRY;
use crate::curseforge::CurseForgeService;
use crate::download::DownloadOptions;
use crate::error::Result;
use crate::install::Installer;
use crate::launch::LaunchService;
use crate::loader::LoaderInstaller;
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
    loader: Arc<LoaderInstaller>,
    modrinth: Arc<ModrinthService>,
    curseforge: Arc<CurseForgeService>,
    auth: Arc<AuthService>,
    launch: Arc<LaunchService>,
}

impl LauncherServices {
    pub fn new(
        paths: AppPaths,
        credentials: Arc<dyn CredentialStore>,
        settings: &LauncherSettings,
    ) -> Result<Self> {
        Self::new_with_curseforge_api_key(paths, credentials, settings, None)
    }

    pub fn new_with_curseforge_api_key(
        paths: AppPaths,
        credentials: Arc<dyn CredentialStore>,
        settings: &LauncherSettings,
        session_curseforge_api_key: Option<&str>,
    ) -> Result<Self> {
        let platform = PlatformInfo::current();
        let network = NetworkService::new(Endpoints::default(), settings.use_bmclapi)?;
        let options = DownloadOptions::default().with_concurrency(settings.download_concurrency);
        let modrinth = Arc::new(ModrinthService::new(network.clone(), options.clone()));
        let curseforge_api_key = session_curseforge_api_key
            .map(str::trim)
            .filter(|key| !key.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| match credentials.get(CURSEFORGE_API_KEY_ENTRY) {
                Ok(key) => key,
                Err(error) => {
                    tracing::warn!(%error, "failed to read CurseForge API key from credential store");
                    None
                }
            })
            .or_else(|| std::env::var("CURSEFORGE_API_KEY").ok());
        let curseforge = Arc::new(CurseForgeService::new(
            network.clone(),
            options.clone(),
            curseforge_api_key,
        ));
        let loader = Arc::new(LoaderInstaller::new(network.clone(), options.clone()));
        let installer = Arc::new(Installer::new(network.clone(), options));
        let auth = Arc::new(AuthService::new(network.clone(), credentials.clone()));
        let launch = Arc::new(LaunchService::new(platform.clone()));
        Ok(Self {
            paths,
            platform,
            credentials,
            network,
            installer,
            loader,
            modrinth,
            curseforge,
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
    pub fn loader(&self) -> &Arc<LoaderInstaller> {
        &self.loader
    }
    pub fn modrinth(&self) -> &Arc<ModrinthService> {
        &self.modrinth
    }
    pub fn curseforge(&self) -> &Arc<CurseForgeService> {
        &self.curseforge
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
