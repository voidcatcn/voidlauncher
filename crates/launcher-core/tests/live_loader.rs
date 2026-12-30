use launcher_core::{
    ContentLayout, DownloadControl, DownloadOptions, Endpoints, Installer, LaunchService,
    LoaderInstallRequest, LoaderInstaller, LoaderKind, NetworkService,
};

async fn write_base_metadata(
    installer: &Installer,
    layout: &ContentLayout,
    cache_dir: &std::path::Path,
    minecraft_version: &str,
) {
    let (_, metadata) = installer
        .resolve_version(minecraft_version, cache_dir, true)
        .await
        .expect("resolve vanilla metadata");
    std::fs::create_dir_all(layout.version_dir(minecraft_version)).expect("base version dir");
    std::fs::write(
        layout.version_json(minecraft_version),
        serde_json::to_vec_pretty(&metadata).expect("metadata json"),
    )
    .expect("write base metadata");
}

#[tokio::test]
#[ignore = "requires live official loader endpoints and a local Java runtime"]
async fn installs_forge_from_official_sources() {
    let temp = tempfile::tempdir().expect("tempdir");
    let cache_dir = temp.path().join("cache");
    let layout = ContentLayout::isolated(temp.path().join("content"), temp.path().join("instance"));
    let network = NetworkService::new(Endpoints::default(), false).expect("network");
    let installer = Installer::new(network.clone(), DownloadOptions::default());
    write_base_metadata(&installer, &layout, &cache_dir, "1.20.1").await;

    let installed = LoaderInstaller::new(network, DownloadOptions::default())
        .install(
            LoaderInstallRequest {
                kind: LoaderKind::Forge,
                minecraft_version: "1.20.1".into(),
                loader_version: None,
                layout: layout.clone(),
                cache_dir,
                java_path: None,
            },
            DownloadControl::new(),
            None,
        )
        .await
        .expect("install forge");

    assert_eq!(installed.kind, LoaderKind::Forge);
    assert!(installed.version_id.contains("forge"));
    let metadata = LaunchService::load_installed_metadata(&layout, &installed.version_id)
        .expect("merged metadata");
    assert_eq!(
        metadata.main_class,
        "cpw.mods.bootstraplauncher.BootstrapLauncher"
    );
    assert!(!metadata.libraries.is_empty());
}

#[tokio::test]
#[ignore = "requires live official loader endpoints and Java 21"]
async fn installs_neoforge_from_official_sources() {
    let temp = tempfile::tempdir().expect("tempdir");
    let cache_dir = temp.path().join("cache");
    let layout = ContentLayout::isolated(temp.path().join("content"), temp.path().join("instance"));
    let network = NetworkService::new(Endpoints::default(), false).expect("network");
    let installer = Installer::new(network.clone(), DownloadOptions::default());
    write_base_metadata(&installer, &layout, &cache_dir, "1.21.1").await;

    let installed = LoaderInstaller::new(network, DownloadOptions::default())
        .install(
            LoaderInstallRequest {
                kind: LoaderKind::NeoForge,
                minecraft_version: "1.21.1".into(),
                loader_version: None,
                layout: layout.clone(),
                cache_dir,
                java_path: None,
            },
            DownloadControl::new(),
            None,
        )
        .await
        .expect("install neoforge");

    assert_eq!(installed.kind, LoaderKind::NeoForge);
    assert!(installed.version_id.starts_with("neoforge-"));
    let metadata = LaunchService::load_installed_metadata(&layout, &installed.version_id)
        .expect("merged metadata");
    assert_eq!(
        metadata.main_class,
        "cpw.mods.bootstraplauncher.BootstrapLauncher"
    );
    assert!(!metadata.libraries.is_empty());
}
