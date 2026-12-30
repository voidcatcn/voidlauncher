use launcher_core::{
    ContentInstallRequest, ContentKind, ContentLayout, DownloadControl, DownloadOptions, Endpoints,
    ModrinthService, NetworkService,
};

#[tokio::test]
#[ignore = "requires live access to Modrinth API"]
async fn searches_mods_and_modpacks_from_modrinth() {
    let network = NetworkService::new(Endpoints::default(), false).expect("network");
    let service = ModrinthService::new(network, DownloadOptions::default());

    let mods = service
        .search("sodium", ContentKind::Mod, Some("1.20.1"), Some("fabric"))
        .await
        .expect("mod search");
    assert!(!mods.hits.is_empty());
    assert!(mods.total_hits > 0);
    assert!(mods.hits.iter().any(|project| {
        project
            .source_url
            .as_deref()
            .is_some_and(|url| url.contains("github.com"))
    }));

    let modpacks = service
        .search(
            "fabulously optimized",
            ContentKind::Modpack,
            Some("1.20.1"),
            Some("fabric"),
        )
        .await
        .expect("modpack search");
    assert!(!modpacks.hits.is_empty());
}

#[tokio::test]
#[ignore = "requires live access to Modrinth API and downloads one mod file"]
async fn downloads_compatible_mod_into_instance() {
    let network = NetworkService::new(Endpoints::default(), false).expect("network");
    let service = ModrinthService::new(network, DownloadOptions::default());
    let temp = tempfile::tempdir().expect("tempdir");
    let content_root = temp.path().join("content");
    let game_dir = temp.path().join("instance");
    service
        .install_mod(
            ContentInstallRequest {
                project_id: "AANobbMI".into(),
                project_title: "Sodium".into(),
                layout: ContentLayout::isolated(&content_root, &game_dir),
                minecraft_version: "1.20.1".into(),
                loader: "Fabric".into(),
            },
            DownloadControl::new(),
            None,
        )
        .await
        .expect("install mod");
    assert!(game_dir.join(".void-mods.json").is_file());
    let mods = std::fs::read_dir(game_dir.join("mods"))
        .expect("mods dir")
        .filter_map(Result::ok)
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "jar"))
        .count();
    assert_eq!(mods, 1);
}
