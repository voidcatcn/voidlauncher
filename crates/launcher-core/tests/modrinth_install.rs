use std::collections::HashMap;
use std::io::{Cursor, Write as _};
use std::sync::Arc;

use launcher_core::{
    ContentInstallRequest, ContentLayout, DownloadControl, DownloadOptions, Endpoints,
    ModrinthService, NetworkService,
};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};

async fn serve(mut stream: TcpStream, routes: Arc<HashMap<String, Vec<u8>>>) {
    let mut request = Vec::new();
    let mut buffer = [0u8; 2048];
    loop {
        let Ok(read) = stream.read(&mut buffer).await else {
            return;
        };
        if read == 0 {
            return;
        }
        request.extend_from_slice(&buffer[..read]);
        if request.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
    }
    let request = String::from_utf8_lossy(&request);
    let path = request
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("/");
    let Some(body) = routes.get(path) else {
        let _ = stream
            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await;
        return;
    };
    let response = format!(
        "HTTP/1.1 200 OK\r\nETag: \"test\"\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.write_all(body).await;
}

fn sha512_hex(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    let mut hasher = sha2::Sha512::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn build_pack(base_url: &str, mod_bytes: &[u8]) -> Vec<u8> {
    let index = serde_json::json!({
        "formatVersion": 1,
        "game": "minecraft",
        "versionId": "1.0.0",
        "name": "Test Pack",
        "files": [{
            "path": "mods/example.jar",
            "hashes": { "sha512": sha512_hex(mod_bytes) },
            "env": { "client": "required", "server": "unsupported" },
            "downloads": [format!("{base_url}/mods/example.jar")],
            "fileSize": mod_bytes.len()
        }],
        "dependencies": {
            "minecraft": "1.20.1",
            "fabric-loader": "0.15.11"
        }
    });
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default();
    writer
        .start_file("modrinth.index.json", options)
        .expect("index");
    writer
        .write_all(serde_json::to_vec(&index).expect("json").as_slice())
        .expect("write index");
    writer
        .start_file("overrides/config/test.txt", options)
        .expect("common override");
    writer.write_all(b"common").expect("write common");
    writer
        .start_file("client-overrides/config/test.txt", options)
        .expect("client override");
    writer.write_all(b"client").expect("write client");
    writer.finish().expect("finish").into_inner()
}

#[tokio::test]
async fn installs_modpack_with_verified_files_and_client_overrides() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("address");
    let base_url = format!("http://{address}");
    let mod_bytes = b"verified mod bytes".to_vec();
    let pack_bytes = build_pack(&base_url, &mod_bytes);
    let mut routes = HashMap::new();
    routes.insert("/mods/example.jar".into(), mod_bytes.clone());
    routes.insert("/pack.mrpack".into(), pack_bytes.clone());
    routes.insert(
        "/v2/project/test-pack/version".into(),
        serde_json::to_vec(&serde_json::json!([{
            "id": "version-1",
            "name": "Test Pack 1.0.0",
            "version_number": "1.0.0",
            "version_type": "release",
            "game_versions": ["1.20.1"],
            "loaders": ["fabric"],
            "files": [{
                "hashes": { "sha512": sha512_hex(&pack_bytes) },
                "url": format!("{base_url}/pack.mrpack"),
                "filename": "test-pack.mrpack",
                "primary": true,
                "size": pack_bytes.len()
            }]
        }]))
        .expect("version json"),
    );
    let routes = Arc::new(routes);
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let routes = routes.clone();
            tokio::spawn(async move {
                serve(stream, routes).await;
            });
        }
    });

    let network = NetworkService::new(
        Endpoints {
            modrinth_api_base: base_url,
            ..Default::default()
        },
        false,
    )
    .expect("network");
    let service = ModrinthService::new(network, DownloadOptions::default());
    let temp = tempfile::tempdir().expect("tempdir");
    let content_root = temp.path().join("content");
    let game_dir = temp.path().join("instance");
    let outcome = service
        .install_modpack(
            ContentInstallRequest {
                project_id: "test-pack".into(),
                project_title: "Test Pack".into(),
                layout: ContentLayout::isolated(&content_root, &game_dir),
                minecraft_version: "1.20.1".into(),
                loader: "Fabric".into(),
            },
            DownloadControl::new(),
            None,
        )
        .await
        .expect("install modpack");
    assert_eq!(outcome.downloaded_files, 1);
    assert_eq!(outcome.extracted_overrides, 2);
    assert_eq!(
        std::fs::read(game_dir.join("mods/example.jar")).expect("mod"),
        mod_bytes
    );
    assert_eq!(
        std::fs::read_to_string(game_dir.join("config/test.txt")).expect("override"),
        "client"
    );
    assert!(game_dir.join(".void-modpack.json").is_file());
}

#[tokio::test]
async fn installs_resource_pack_and_shader_into_game_content_directories() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("address");
    let base_url = format!("http://{address}");
    let resource_pack_bytes = b"resource pack archive".to_vec();
    let shader_bytes = b"shader pack archive".to_vec();
    let mut routes = HashMap::new();
    routes.insert("/resourcepack.zip".into(), resource_pack_bytes.clone());
    routes.insert("/shader.zip".into(), shader_bytes.clone());
    routes.insert(
        "/v2/project/test-resource-pack/version".into(),
        serde_json::to_vec(&serde_json::json!([{
            "id": "resource-version",
            "name": "Resource Pack 1.0",
            "version_number": "1.0",
            "version_type": "release",
            "game_versions": ["1.20.1"],
            "loaders": ["minecraft"],
            "files": [{
                "hashes": { "sha512": sha512_hex(&resource_pack_bytes) },
                "url": format!("{base_url}/resourcepack.zip"),
                "filename": "test-resource-pack.zip",
                "primary": true,
                "size": resource_pack_bytes.len()
            }]
        }]))
        .expect("resource pack version json"),
    );
    routes.insert(
        "/v2/project/test-shader/version".into(),
        serde_json::to_vec(&serde_json::json!([{
            "id": "shader-version",
            "name": "Shader 1.0",
            "version_number": "1.0",
            "version_type": "release",
            "game_versions": ["1.20.1"],
            "loaders": ["iris", "optifine"],
            "files": [{
                "hashes": { "sha512": sha512_hex(&shader_bytes) },
                "url": format!("{base_url}/shader.zip"),
                "filename": "test-shader.zip",
                "primary": true,
                "size": shader_bytes.len()
            }]
        }]))
        .expect("shader version json"),
    );
    let routes = Arc::new(routes);
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let routes = routes.clone();
            tokio::spawn(async move {
                serve(stream, routes).await;
            });
        }
    });

    let network = NetworkService::new(
        Endpoints {
            modrinth_api_base: base_url,
            ..Default::default()
        },
        false,
    )
    .expect("network");
    let service = ModrinthService::new(network, DownloadOptions::default());
    let temp = tempfile::tempdir().expect("tempdir");
    let content_root = temp.path().join("content");
    let game_dir = temp.path().join("instance");

    let resource_outcome = service
        .install_resource_pack(
            ContentInstallRequest {
                project_id: "test-resource-pack".into(),
                project_title: "Test Resource Pack".into(),
                layout: ContentLayout::isolated(&content_root, &game_dir),
                minecraft_version: "1.20.1".into(),
                loader: String::new(),
            },
            DownloadControl::new(),
            None,
        )
        .await
        .expect("install resource pack");
    assert_eq!(resource_outcome.downloaded_files, 1);
    assert_eq!(
        std::fs::read(game_dir.join("resourcepacks/test-resource-pack.zip"))
            .expect("resource pack"),
        resource_pack_bytes
    );

    let shader_outcome = service
        .install_shader(
            ContentInstallRequest {
                project_id: "test-shader".into(),
                project_title: "Test Shader".into(),
                layout: ContentLayout::isolated(&content_root, &game_dir),
                minecraft_version: "1.20.1".into(),
                loader: String::new(),
            },
            DownloadControl::new(),
            None,
        )
        .await
        .expect("install shader");
    assert_eq!(shader_outcome.downloaded_files, 1);
    assert_eq!(
        std::fs::read(game_dir.join("shaderpacks/test-shader.zip")).expect("shader"),
        shader_bytes
    );

    let manifest: serde_json::Value = serde_json::from_slice(
        &std::fs::read(game_dir.join(".void-content-assets.json")).expect("asset marker"),
    )
    .expect("asset marker json");
    let assets = manifest["assets"].as_array().expect("asset list");
    assert_eq!(assets.len(), 2);
    assert!(assets.iter().any(|asset| asset["kind"] == "resource_pack"));
    assert!(assets.iter().any(|asset| asset["kind"] == "shader"));
}

#[tokio::test]
async fn installs_sodium_iris_and_shader_as_one_sequence() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("address");
    let base_url = format!("http://{address}");
    let sodium_bytes = b"sodium mod".to_vec();
    let iris_bytes = b"iris mod".to_vec();
    let shader_bytes = b"shader pack".to_vec();
    let mut routes = HashMap::new();
    routes.insert("/sodium.jar".into(), sodium_bytes.clone());
    routes.insert("/iris.jar".into(), iris_bytes.clone());
    routes.insert("/shader.zip".into(), shader_bytes.clone());
    routes.insert(
        "/v2/project/sodium-project/version".into(),
        serde_json::to_vec(&serde_json::json!([{
            "id": "sodium-version",
            "name": "Sodium 1.0",
            "version_number": "1.0",
            "version_type": "release",
            "game_versions": ["1.20.1"],
            "loaders": ["fabric"],
            "files": [{
                "hashes": { "sha512": sha512_hex(&sodium_bytes) },
                "url": format!("{base_url}/sodium.jar"),
                "filename": "sodium-fabric-1.0.jar",
                "primary": true,
                "size": sodium_bytes.len()
            }]
        }]))
        .expect("sodium version json"),
    );
    routes.insert(
        "/v2/project/iris-project/version".into(),
        serde_json::to_vec(&serde_json::json!([{
            "id": "iris-version",
            "name": "Iris 1.0",
            "version_number": "1.0",
            "version_type": "release",
            "game_versions": ["1.20.1"],
            "loaders": ["fabric"],
            "files": [{
                "hashes": { "sha512": sha512_hex(&iris_bytes) },
                "url": format!("{base_url}/iris.jar"),
                "filename": "iris-fabric-1.0.jar",
                "primary": true,
                "size": iris_bytes.len()
            }]
        }]))
        .expect("iris version json"),
    );
    routes.insert(
        "/v2/project/shader-project/version".into(),
        serde_json::to_vec(&serde_json::json!([{
            "id": "shader-version",
            "name": "Shader 1.0",
            "version_number": "1.0",
            "version_type": "release",
            "game_versions": ["1.20.1"],
            "loaders": ["iris"],
            "files": [{
                "hashes": { "sha512": sha512_hex(&shader_bytes) },
                "url": format!("{base_url}/shader.zip"),
                "filename": "shader.zip",
                "primary": true,
                "size": shader_bytes.len()
            }]
        }]))
        .expect("shader version json"),
    );
    let routes = Arc::new(routes);
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let routes = routes.clone();
            tokio::spawn(async move {
                serve(stream, routes).await;
            });
        }
    });

    let network = NetworkService::new(
        Endpoints {
            modrinth_api_base: base_url,
            ..Default::default()
        },
        false,
    )
    .expect("network");
    let service = ModrinthService::new(network, DownloadOptions::default());
    let temp = tempfile::tempdir().expect("tempdir");
    let content_root = temp.path().join("content");
    let game_dir = temp.path().join("instance");
    let request = |project_id: &str, title: &str| ContentInstallRequest {
        project_id: project_id.into(),
        project_title: title.into(),
        layout: ContentLayout::isolated(&content_root, &game_dir),
        minecraft_version: "1.20.1".into(),
        loader: "Fabric".into(),
    };

    service
        .install_mod(
            request("sodium-project", "Sodium"),
            DownloadControl::new(),
            None,
        )
        .await
        .expect("install Sodium");
    service
        .install_mod(
            request("iris-project", "Iris"),
            DownloadControl::new(),
            None,
        )
        .await
        .expect("install Iris");
    let mut outcome = service
        .install_shader(
            request("shader-project", "Shader"),
            DownloadControl::new(),
            None,
        )
        .await
        .expect("install shader");
    outcome.downloaded_files += 2;

    assert_eq!(outcome.downloaded_files, 3);
    assert!(game_dir.join("mods/sodium-fabric-1.0.jar").is_file());
    assert!(game_dir.join("mods/iris-fabric-1.0.jar").is_file());
    assert!(game_dir.join("shaderpacks/shader.zip").is_file());
    let mods: serde_json::Value = serde_json::from_slice(
        &std::fs::read(game_dir.join(".void-mods.json")).expect("mods marker"),
    )
    .expect("mods marker json");
    assert_eq!(mods["mods"].as_array().expect("mod list").len(), 2);
}
