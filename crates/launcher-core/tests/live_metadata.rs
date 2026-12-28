use launcher_core::{DownloadOptions, Endpoints, Installer, NetworkService};

#[tokio::test]
#[ignore = "requires live access to official Mojang endpoints"]
async fn latest_official_metadata_parses() {
    let network = NetworkService::new(Endpoints::default(), false).expect("network");
    let installer = Installer::new(network, DownloadOptions::default());
    let cache = tempfile::tempdir().expect("tempdir");
    let manifest = installer
        .fetch_manifest(cache.path(), true)
        .await
        .expect("manifest");
    let latest = manifest.latest.release;
    let (summary, metadata) = installer
        .resolve_version(&latest, cache.path(), true)
        .await
        .expect("metadata");
    assert_eq!(summary.id, latest);
    assert_eq!(metadata.id, latest);
    assert!(metadata.downloads.client.is_some());
    assert!(metadata.required_java_major() >= 8);
}
