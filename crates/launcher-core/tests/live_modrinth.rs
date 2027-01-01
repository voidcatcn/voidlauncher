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
#[ignore = "requires live access to Modrinth API"]
async fn searches_resource_packs_and_shaders_from_modrinth() {
    let network = NetworkService::new(Endpoints::default(), false).expect("network");
    let service = ModrinthService::new(network, DownloadOptions::default());

    let resource_packs = service
        .search(
            "fresh animations",
            ContentKind::ResourcePack,
            Some("1.20.1"),
            None,
        )
        .await
        .expect("resource pack search");
    assert!(!resource_packs.hits.is_empty());
    assert!(
        resource_packs
            .hits
            .iter()
            .any(|project| project.icon_url.is_some())
    );

    let shaders = service
        .search("complementary", ContentKind::Shader, Some("1.20.1"), None)
        .await
        .expect("shader search");
    assert!(!shaders.hits.is_empty());
    assert!(
        shaders
            .hits
            .iter()
            .any(|project| project.icon_url.is_some())
    );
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

#[tokio::test]
#[ignore = "requires live access to Modrinth API and downloads one resource pack and shader"]
async fn downloads_resource_pack_and_shader_into_temp_instance() {
    let network = NetworkService::new(Endpoints::default(), false).expect("network");
    let service = ModrinthService::new(network, DownloadOptions::default());
    let temp = tempfile::tempdir().expect("tempdir");
    let content_root = temp.path().join("content");
    let game_dir = temp.path().join("instance");

    service
        .install_resource_pack(
            ContentInstallRequest {
                project_id: "50dA9Sha".into(),
                project_title: "Fresh Animations".into(),
                layout: ContentLayout::isolated(&content_root, &game_dir),
                minecraft_version: "1.20.1".into(),
                loader: String::new(),
            },
            DownloadControl::new(),
            None,
        )
        .await
        .expect("install resource pack");
    let resource_packs = std::fs::read_dir(game_dir.join("resourcepacks"))
        .expect("resourcepacks dir")
        .filter_map(Result::ok)
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "zip"))
        .count();
    assert_eq!(resource_packs, 1);

    service
        .install_shader(
            ContentInstallRequest {
                project_id: "HVnmMxH1".into(),
                project_title: "Complementary Reimagined".into(),
                layout: ContentLayout::isolated(&content_root, &game_dir),
                minecraft_version: "1.20.1".into(),
                loader: String::new(),
            },
            DownloadControl::new(),
            None,
        )
        .await
        .expect("install shader");
    let shaders = std::fs::read_dir(game_dir.join("shaderpacks"))
        .expect("shaderpacks dir")
        .filter_map(Result::ok)
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "zip"))
        .count();
    assert_eq!(shaders, 1);
    assert!(game_dir.join(".void-content-assets.json").is_file());
}
