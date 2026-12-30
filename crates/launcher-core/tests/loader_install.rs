use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use launcher_core::{
    ContentLayout, DownloadControl, DownloadOptions, Endpoints, LoaderInstallRequest,
    LoaderInstaller, LoaderKind, NetworkService,
};
use serde_json::json;
use sha1::{Digest as _, Sha1};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[derive(Clone)]
struct FileServer {
    base_url: String,
    files: Arc<Mutex<HashMap<String, Vec<u8>>>>,
}

impl FileServer {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let address = listener.local_addr().expect("addr");
        let files = Arc::new(Mutex::new(HashMap::new()));
        let files_for_task = files.clone();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let files = files_for_task.clone();
                tokio::spawn(async move {
                    handle(stream, files).await;
                });
            }
        });
        Self {
            base_url: format!("http://{address}"),
            files,
        }
    }

    fn put(&self, path: &str, bytes: impl Into<Vec<u8>>) {
        self.files
            .lock()
            .expect("files")
            .insert(path.to_owned(), bytes.into());
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }
}

async fn handle(mut stream: TcpStream, files: Arc<Mutex<HashMap<String, Vec<u8>>>>) {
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
        if request.len() > 64 * 1024 {
            return;
        }
    }
    let text = String::from_utf8_lossy(&request);
    let request_line = text.lines().next().unwrap_or_default();
    let path = request_line
        .split_whitespace()
        .nth(1)
        .unwrap_or("/")
        .split('?')
        .next()
        .unwrap_or("/");
    let body = files.lock().expect("files").get(path).cloned();
    let Some(body) = body else {
        let _ = stream
            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await;
        return;
    };
    let response = format!(
        "HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.write_all(&body).await;
}

fn hex_sha1(bytes: &[u8]) -> String {
    let digest = Sha1::digest(bytes);
    let mut output = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut output, "{byte:02x}");
    }
    output
}

#[tokio::test]
async fn installs_fabric_profile_and_verifies_sidecar_library_checksum() {
    let server = FileServer::start().await;
    let library_path = "/maven/net/fabricmc/fabric-loader/0.16.0/fabric-loader-0.16.0.jar";
    let library_bytes = b"fabric-loader-jar".to_vec();
    let library_sha1 = hex_sha1(&library_bytes);
    server.put(
        "/v2/versions/loader/1.20.1",
        serde_json::to_vec(&json!([
            {"loader": {"version": "0.15.0", "stable": false}},
            {"loader": {"version": "0.16.0", "stable": true}}
        ]))
        .expect("list json"),
    );
    server.put(
        "/v2/versions/loader/1.20.1/0.16.0/profile/json",
        serde_json::to_vec(&json!({
            "id": "fabric-loader-0.16.0-1.20.1",
            "inheritsFrom": "1.20.1",
            "type": "release",
            "mainClass": "net.fabricmc.loader.impl.launch.knot.KnotClient",
            "arguments": {
                "game": [],
                "jvm": ["-DFabricMcEmu= net.minecraft.client.main.Main "]
            },
            "libraries": [{
                "name": "net.fabricmc:fabric-loader:0.16.0",
                "url": server.url("/maven/"),
                "size": library_bytes.len()
            }]
        }))
        .expect("profile json"),
    );
    server.put(library_path, library_bytes.clone());
    server.put(
        &format!("{library_path}.sha1"),
        format!("{library_sha1}  fabric-loader-0.16.0.jar\n"),
    );

    let temp = tempfile::tempdir().expect("tempdir");
    let content_root = temp.path().join("content");
    let game_dir = temp.path().join("instance");
    let layout = ContentLayout::isolated(&content_root, &game_dir);
    std::fs::create_dir_all(layout.version_dir("1.20.1")).expect("base dir");
    std::fs::write(
        layout.version_json("1.20.1"),
        br#"{"id":"1.20.1","type":"release","mainClass":"net.minecraft.client.main.Main"}"#,
    )
    .expect("base json");

    let network = NetworkService::new(
        Endpoints {
            fabric_meta_base: server.base_url.clone(),
            ..Default::default()
        },
        false,
    )
    .expect("network");
    let installer = LoaderInstaller::new(network, DownloadOptions::default());
    let installed = installer
        .install(
            LoaderInstallRequest {
                kind: LoaderKind::Fabric,
                minecraft_version: "1.20.1".into(),
                loader_version: None,
                layout: layout.clone(),
                cache_dir: temp.path().join("cache"),
                java_path: None,
            },
            DownloadControl::new(),
            None,
        )
        .await
        .expect("install fabric");

    assert_eq!(installed.loader_version, "0.16.0");
    assert_eq!(installed.version_id, "fabric-loader-0.16.0-1.20.1");
    assert!(installed.version_json.is_file());
    assert_eq!(
        std::fs::read(
            layout
                .libraries_dir()
                .join("net/fabricmc/fabric-loader/0.16.0/fabric-loader-0.16.0.jar")
        )
        .expect("library"),
        library_bytes
    );
}
