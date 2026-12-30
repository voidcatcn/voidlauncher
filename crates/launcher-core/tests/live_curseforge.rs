use launcher_core::{ContentKind, CurseForgeService, DownloadOptions, Endpoints, NetworkService};

#[tokio::test]
#[ignore = "requires CURSEFORGE_API_KEY for the official CurseForge API"]
async fn searches_mods_and_modpacks_from_curseforge() {
    let api_key = std::env::var("CURSEFORGE_API_KEY")
        .expect("set CURSEFORGE_API_KEY before running this live test");
    let network = NetworkService::new(Endpoints::default(), false).expect("network");
    let service = CurseForgeService::new(network, DownloadOptions::default(), Some(api_key));

    let mods = service
        .search("jei", ContentKind::Mod, Some("1.20.1"), Some("Forge"))
        .await
        .expect("mod search");
    assert!(!mods.hits.is_empty());

    let modpacks = service
        .search(
            "all the mods",
            ContentKind::Modpack,
            Some("1.20.1"),
            Some("Forge"),
        )
        .await
        .expect("modpack search");
    assert!(!modpacks.hits.is_empty());
}
