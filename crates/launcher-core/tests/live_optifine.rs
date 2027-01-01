use launcher_core::{
    ContentLayout, DownloadControl, Endpoints, NetworkService, download_optifine_jar,
};

#[tokio::test]
#[ignore = "requires live access to the official OptiFine download site"]
async fn downloads_official_optifine_jar_into_mods() {
    let network = NetworkService::new(Endpoints::default(), false).expect("network");
    let temp = tempfile::tempdir().expect("tempdir");
    let layout = ContentLayout::isolated(temp.path().join("content"), temp.path().join("instance"));

    let path = download_optifine_jar(&network, &layout, "1.13.2", DownloadControl::new(), None)
        .await
        .expect("download OptiFine");
    assert_eq!(
        path.parent(),
        Some(layout.game_dir().join("mods").as_path())
    );
    assert!(
        path.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.to_ascii_lowercase().contains("optifine"))
    );
    assert!(
        std::fs::read(&path)
            .expect("jar")
            .starts_with(b"PK\x03\x04")
    );
}
