use std::collections::HashMap;
use std::io::{Cursor, Write as _};
use std::sync::Arc;

use launcher_core::{
    ContentInstallRequest, ContentKind, ContentLayout, ContentSource, CurseForgeService,
    DownloadControl, DownloadOptions, Endpoints, NetworkService,
};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};

async fn serve(
    mut stream: TcpStream,
    routes: Arc<HashMap<String, Vec<u8>>>,
    expected_key: Arc<String>,
) {
    let mut request = Vec::new();
    let mut buffer = [0u8; 4096];
    let header_end = loop {
        let Ok(read) = stream.read(&mut buffer).await else {
            return;
        };
        if read == 0 {
            return;
        }
        request.extend_from_slice(&buffer[..read]);
        if let Some(index) = request.windows(4).position(|window| window == b"\r\n\r\n") {
            break index + 4;
        }
    };
    let headers_text = String::from_utf8_lossy(&request[..header_end]).to_ascii_lowercase();
    let content_length = headers_text
        .lines()
        .find_map(|line| line.strip_prefix("content-length:"))
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    while request.len() < header_end + content_length {
        let Ok(read) = stream.read(&mut buffer).await else {
            return;
        };
        if read == 0 {
            break;
        }
        request.extend_from_slice(&buffer[..read]);
    }

    let request_text = String::from_utf8_lossy(&request[..header_end]);
    let path = request_text
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|path| path.split('?').next())
        .unwrap_or("/");
    if path.starts_with("/v1/")
        && !headers_text.contains(&format!("x-api-key: {}", expected_key.as_str()))
    {
        let _ = stream
            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await;
        return;
    }
    if !path.starts_with("/v1/") && headers_text.contains("x-api-key:") {
        let _ = stream
            .write_all(
                b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await;
        return;
    }
    let Some(body) = routes.get(path) else {
        let _ = stream
            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await;
        return;
    };
    let response = format!(
        "HTTP/1.1 200 OK\r\nETag: \"test\"\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.write_all(body).await;
}

fn sha1_hex(bytes: &[u8]) -> String {
    use sha1::Digest as _;
    let mut hasher = sha1::Sha1::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn file_json(
    id: u64,
    mod_id: u64,
    name: &str,
    filename: &str,
    bytes: &[u8],
    download_url: String,
) -> serde_json::Value {
    serde_json::json!({
        "id": id,
        "modId": mod_id,
        "displayName": name,
        "fileName": filename,
        "releaseType": 1,
        "isAvailable": true,
        "hashes": [{ "value": sha1_hex(bytes), "algo": 1 }],
        "fileLength": bytes.len(),
        "downloadUrl": download_url,
        "gameVersions": ["1.20.1", "Fabric"]
    })
}

fn build_pack() -> Vec<u8> {
    let manifest = serde_json::json!({
        "minecraft": {
            "version": "1.20.1",
            "modLoaders": [{ "id": "fabric-0.15.11", "primary": true }]
        },
        "manifestType": "minecraftModpack",
        "manifestVersion": 1,
        "name": "Test CurseForge Pack",
        "version": "1.0.0",
        "author": "Tester",
        "files": [
            { "projectID": 789, "fileID": 3001, "required": true },
            { "projectID": 790, "fileID": 3002, "required": false }
        ],
        "overrides": "overrides"
    });
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default();
    writer
        .start_file("manifest.json", options)
        .expect("manifest");
    writer
        .write_all(serde_json::to_vec(&manifest).expect("json").as_slice())
        .expect("write manifest");
    writer
        .start_file("overrides/config/curseforge-test.txt", options)
        .expect("override");
    writer
        .write_all(b"curseforge override")
        .expect("write override");
    writer.finish().expect("finish").into_inner()
}

#[tokio::test]
async fn searches_and_installs_curseforge_mods_and_modpacks() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("address");
    let base_url = format!("http://{address}");
    let mod_bytes = b"curseforge mod bytes".to_vec();
    let pack_mod_bytes = b"curseforge pack mod bytes".to_vec();
    let pack_bytes = build_pack();
    let mut routes = HashMap::new();
    routes.insert(
        "/v1/mods/search".into(),
        serde_json::to_vec(&serde_json::json!({
            "data": [{
                "id": 123,
                "name": "Test CurseForge Mod",
                "summary": "A test mod",
                "downloadCount": 12345,
                "allowModDistribution": true,
                "authors": [{ "name": "Tester" }],
                "categories": [{ "name": "Optimization" }],
                "latestFilesIndexes": [{ "gameVersion": "1.20.1", "modLoader": 4 }],
                "links": {
                    "sourceUrl": "https://github.com/example/test-mod",
                    "websiteUrl": "https://discord.gg/TestServer"
                }
            }],
            "pagination": { "index": 0, "pageSize": 20, "resultCount": 1, "totalCount": 1 }
        }))
        .expect("search json"),
    );
    routes.insert("/files/testmod.jar".into(), mod_bytes.clone());
    routes.insert("/files/packmod.jar".into(), pack_mod_bytes.clone());
    routes.insert("/files/testpack.zip".into(), pack_bytes.clone());
    routes.insert(
        "/v1/mods/123/files".into(),
        serde_json::to_vec(&serde_json::json!({
            "data": [file_json(
                1001,
                123,
                "Test Mod 1.0",
                "testmod.jar",
                &mod_bytes,
                format!("{base_url}/files/testmod.jar")
            )]
        }))
        .expect("mod files"),
    );
    routes.insert(
        "/v1/mods/456/files".into(),
        serde_json::to_vec(&serde_json::json!({
            "data": [file_json(
                2001,
                456,
                "Test Pack 1.0",
                "testpack.zip",
                &pack_bytes,
                format!("{base_url}/files/testpack.zip")
            )]
        }))
        .expect("pack files"),
    );
    routes.insert(
        "/v1/mods/files".into(),
        serde_json::to_vec(&serde_json::json!({
            "data": [file_json(
                3001,
                789,
                "Pack Mod 1.0",
                "packmod.jar",
                &pack_mod_bytes,
                format!("{base_url}/files/packmod.jar")
            )]
        }))
        .expect("batch files"),
    );

    let routes = Arc::new(routes);
    let expected_key = Arc::new("test-key".to_owned());
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let routes = routes.clone();
            let expected_key = expected_key.clone();
            tokio::spawn(async move {
                serve(stream, routes, expected_key).await;
            });
        }
    });

    let network = NetworkService::new(
        Endpoints {
            curseforge_api_base: base_url,
            ..Default::default()
        },
        false,
    )
    .expect("network");
    let service = CurseForgeService::new(
        network.clone(),
        DownloadOptions::default(),
        Some("test-key".into()),
    );
    let search = service
        .search("test", ContentKind::Mod, Some("1.20.1"), Some("Fabric"))
        .await
        .expect("search");
    assert_eq!(search.total_hits, 1);
    assert_eq!(search.hits[0].source, ContentSource::CurseForge);
    assert_eq!(
        search.hits[0].source_url.as_deref(),
        Some("https://github.com/example/test-mod")
    );
    assert_eq!(
        search.hits[0].discord_url.as_deref(),
        Some("https://discord.gg/TestServer")
    );

    let temp = tempfile::tempdir().expect("tempdir");
    let mod_layout = ContentLayout::isolated(
        temp.path().join("mod-content"),
        temp.path().join("mod-instance"),
    );
    service
        .install_mod(
            ContentInstallRequest {
                project_id: "123".into(),
                project_title: "Test CurseForge Mod".into(),
                layout: mod_layout.clone(),
                minecraft_version: "1.20.1".into(),
                loader: "Fabric".into(),
            },
            DownloadControl::new(),
            None,
        )
        .await
        .expect("install mod");
    assert_eq!(
        std::fs::read(mod_layout.game_dir().join("mods/testmod.jar")).expect("mod"),
        mod_bytes
    );
    assert!(mod_layout.game_dir().join(".void-mods.json").is_file());
    let mod_marker: serde_json::Value = serde_json::from_slice(
        &std::fs::read(mod_layout.game_dir().join(".void-mods.json")).expect("mod marker"),
    )
    .expect("mod marker json");
    assert_eq!(mod_marker["mods"][0]["source"], "curseforge");

    let pack_layout = ContentLayout::isolated(
        temp.path().join("pack-content"),
        temp.path().join("pack-instance"),
    );
    service
        .install_modpack(
            ContentInstallRequest {
                project_id: "456".into(),
                project_title: "Test CurseForge Pack".into(),
                layout: pack_layout.clone(),
                minecraft_version: "1.20.1".into(),
                loader: "Fabric".into(),
            },
            DownloadControl::new(),
            None,
        )
        .await
        .expect("install modpack");
    assert_eq!(
        std::fs::read(pack_layout.game_dir().join("mods/packmod.jar")).expect("pack mod"),
        pack_mod_bytes
    );
    assert_eq!(
        std::fs::read_to_string(pack_layout.game_dir().join("config/curseforge-test.txt"))
            .expect("override"),
        "curseforge override"
    );
    assert!(pack_layout.game_dir().join(".void-modpack.json").is_file());
    let pack_marker: serde_json::Value = serde_json::from_slice(
        &std::fs::read(pack_layout.game_dir().join(".void-modpack.json")).expect("pack marker"),
    )
    .expect("pack marker json");
    assert_eq!(pack_marker["source"], "curseforge");

    let missing_key = CurseForgeService::new(network, DownloadOptions::default(), None);
    assert!(matches!(
        missing_key
            .search("test", ContentKind::Mod, None, None)
            .await,
        Err(launcher_core::CoreError::MissingCurseForgeApiKey)
    ));
}
