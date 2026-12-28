use std::collections::HashMap;
use std::io::{Cursor, Write};
use std::sync::{Arc, Mutex};

use launcher_core::{
    ContentLayout, DownloadControl, DownloadOptions, Endpoints, InstallRequest, Installer,
    NetworkService,
};
use launcher_platform::PlatformInfo;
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

    fn put(&self, path: &str, bytes: Vec<u8>) -> (String, String, u64) {
        let sha1 = hex_sha1(&bytes);
        let size = bytes.len() as u64;
        self.files
            .lock()
            .expect("files")
            .insert(path.to_owned(), bytes);
        (format!("{}{}", self.base_url, path), sha1, size)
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
    let mut lines = text.lines();
    let request_line = lines.next().unwrap_or_default();
    let path = request_line
        .split_whitespace()
        .nth(1)
        .unwrap_or("/")
        .split('?')
        .next()
        .unwrap_or("/");
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    let body = files.lock().expect("files").get(path).cloned();
    let Some(body) = body else {
        let _ = stream
            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await;
        return;
    };
    let etag = format!("\"etag-{}\"", hex_sha1(path.as_bytes()));
    if let Some(range) = headers
        .get("range")
        .and_then(|value| parse_range(value, body.len()))
    {
        let (start, end) = range;
        let slice = &body[start as usize..=end as usize];
        let response = format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nAccept-Ranges: bytes\r\nETag: {etag}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len(),
            slice.len()
        );
        let _ = stream.write_all(response.as_bytes()).await;
        let _ = stream.write_all(slice).await;
        return;
    }
    let response = format!(
        "HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nETag: {etag}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.write_all(&body).await;
}

fn parse_range(value: &str, total: usize) -> Option<(u64, u64)> {
    let value = value.trim().strip_prefix("bytes=")?;
    let (start, end) = value.split_once('-')?;
    let start: u64 = start.parse().ok()?;
    let end = if end.is_empty() {
        total as u64 - 1
    } else {
        end.parse().ok()?
    };
    if start > end || end >= total as u64 {
        return None;
    }
    Some((start, end))
}

fn hex_sha1(bytes: &[u8]) -> String {
    let mut hasher = Sha1::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn native_jar() -> Vec<u8> {
    let cursor = Cursor::new(Vec::new());
    let mut writer = zip::ZipWriter::new(cursor);
    let options = zip::write::SimpleFileOptions::default().unix_permissions(0o644);
    writer
        .start_file("META-INF/MANIFEST.MF", options)
        .expect("manifest entry");
    writer
        .write_all(b"Manifest-Version: 1.0\n")
        .expect("write manifest");
    writer
        .start_file("libtest.dll", options)
        .expect("native entry");
    writer
        .write_all(b"fake native library")
        .expect("write native");
    writer.finish().expect("finish zip").into_inner()
}

#[tokio::test]
async fn installs_vanilla_version_from_official_style_metadata() {
    let server = FileServer::start().await;

    let asset_body = b"asset payload".to_vec();
    let asset_hash = hex_sha1(&asset_body);
    let asset_prefix = &asset_hash[..2];
    let asset_path = format!("/assets/{asset_prefix}/{asset_hash}");
    let (asset_url, _, asset_size) = server.put(&asset_path, asset_body.clone());
    let asset_index = serde_json::json!({
        "objects": {
            "minecraft/sounds/test.ogg": {
                "hash": asset_hash,
                "size": asset_size
            }
        }
    });
    let asset_index_bytes = serde_json::to_vec(&asset_index).expect("index json");
    let (asset_index_url, asset_index_sha1, asset_index_size) =
        server.put("/assets/indexes/test.json", asset_index_bytes);

    let client_jar = b"fake client jar".to_vec();
    let (client_url, client_sha1, client_size) = server.put("/client.jar", client_jar);
    let library_jar = b"fake library jar".to_vec();
    let (library_url, library_sha1, library_size) = server.put("/org/example/lib.jar", library_jar);
    let natives = native_jar();
    let (native_url, native_sha1, native_size) = server.put("/org/example/native.jar", natives);

    let logging = b"<Configuration/>".to_vec();
    let (logging_url, logging_sha1, logging_size) = server.put("/logging.xml", logging);

    let java_path = format!("bin/{}", PlatformInfo::current().java_executable_name());
    let java_bytes = b"fake managed java binary".to_vec();
    let (java_url, java_sha1, java_size) = server.put(
        &format!("/java/{}", java_path.replace('\\', "/")),
        java_bytes,
    );
    let runtime_manifest = serde_json::json!({
        "files": {
            java_path.clone(): {
                "type": "file",
                "executable": true,
                "downloads": {
                    "raw": {
                        "sha1": java_sha1,
                        "size": java_size,
                        "url": java_url
                    }
                }
            }
        }
    });
    let runtime_manifest_bytes = serde_json::to_vec(&runtime_manifest).expect("runtime manifest");
    let (runtime_manifest_url, runtime_manifest_sha1, runtime_manifest_size) =
        server.put("/java/runtime.json", runtime_manifest_bytes);
    let platform_key = PlatformInfo::current()
        .java_runtime_platform()
        .expect("supported runtime platform");
    let mut all_platforms = serde_json::Map::new();
    all_platforms.insert(
        platform_key,
        serde_json::json!({
            "java-runtime-test": [{
                "manifest": {
                    "sha1": runtime_manifest_sha1,
                    "size": runtime_manifest_size,
                    "url": runtime_manifest_url
                },
                "version": { "name": "21-test" }
            }]
        }),
    );
    let runtime_all_url = server
        .put(
            "/java/all.json",
            serde_json::to_vec(&serde_json::Value::Object(all_platforms)).expect("all json"),
        )
        .0;

    let native_classifiers = serde_json::json!({
        "natives-windows": {
            "path": "org/example/native/1.0/native-1.0-natives-windows.jar",
            "sha1": native_sha1,
            "size": native_size,
            "url": native_url
        },
        "natives-osx": {
            "path": "org/example/native/1.0/native-1.0-natives-osx.jar",
            "sha1": native_sha1,
            "size": native_size,
            "url": native_url
        },
        "natives-linux": {
            "path": "org/example/native/1.0/native-1.0-natives-linux.jar",
            "sha1": native_sha1,
            "size": native_size,
            "url": native_url
        }
    });

    let metadata = serde_json::json!({
        "id": "test-version",
        "type": "release",
        "mainClass": "net.minecraft.client.main.Main",
        "assets": "test",
        "javaVersion": { "component": "java-runtime-test", "majorVersion": 21 },
        "assetIndex": {
            "id": "test",
            "sha1": asset_index_sha1,
            "size": asset_index_size,
            "totalSize": asset_size,
            "url": asset_index_url
        },
        "downloads": {
            "client": { "sha1": client_sha1, "size": client_size, "url": client_url }
        },
        "libraries": [
            {
                "name": "org.example:lib:1.0",
                "downloads": {
                    "artifact": {
                        "path": "org/example/lib/1.0/lib-1.0.jar",
                        "sha1": library_sha1,
                        "size": library_size,
                        "url": library_url
                    }
                }
            },
            {
                "name": "org.example:native:1.0",
                "downloads": { "classifiers": native_classifiers },
                "natives": {
                    "windows": "natives-windows",
                    "osx": "natives-osx",
                    "linux": "natives-linux"
                },
                "extract": { "exclude": ["META-INF/"] }
            }
        ],
        "logging": {
            "client": {
                "argument": "-Dlog4j.configurationFile=${path}",
                "type": "log4j2-xml",
                "file": {
                    "id": "logging.xml",
                    "sha1": logging_sha1,
                    "size": logging_size,
                    "url": logging_url
                }
            }
        },
        "arguments": {
            "game": ["--username", "${auth_player_name}"],
            "jvm": ["-cp", "${classpath}"]
        }
    });
    let metadata_bytes = serde_json::to_vec(&metadata).expect("metadata json");
    let (version_url, version_sha1, _) = server.put("/versions/test-version.json", metadata_bytes);
    let manifest = serde_json::json!({
        "latest": { "release": "test-version", "snapshot": "test-version" },
        "versions": [{
            "id": "test-version",
            "type": "release",
            "url": version_url,
            "time": "2026-01-01T00:00:00+00:00",
            "releaseTime": "2026-01-01T00:00:00+00:00",
            "sha1": version_sha1
        }]
    });
    server.put(
        "/manifest.json",
        serde_json::to_vec(&manifest).expect("manifest"),
    );

    let endpoints = Endpoints {
        version_manifest_url: server.url("/manifest.json"),
        resources_base_url: server.url("/assets"),
        libraries_base_url: server.url("/libraries"),
        java_runtime_all_url: runtime_all_url,
        authlib_injector_url: server.url("/authlib-injector.jar"),
        ..Default::default()
    };
    let network = NetworkService::new(endpoints, false).expect("network");
    let options = DownloadOptions {
        concurrency: 4,
        range_threshold: 1024 * 1024,
        retry_base_delay: std::time::Duration::from_millis(1),
        retry_max_delay: std::time::Duration::from_millis(4),
        ..Default::default()
    };
    let installer = Installer::new(network, options);
    let temp = tempfile::tempdir().expect("tempdir");
    let content_root = temp.path().join("content");
    let game_dir = temp.path().join("instance");
    let cache_dir = temp.path().join("cache");
    assert_eq!(asset_url, format!("{}{}", server.base_url, asset_path));

    let installed = installer
        .install_version(
            InstallRequest {
                version_id: "test-version".into(),
                layout: ContentLayout::isolated(&content_root, &game_dir),
                cache_dir,
                force_metadata_refresh: true,
            },
            DownloadControl::new(),
            None,
        )
        .await
        .expect("install");

    assert!(installed.client_jar.is_file());
    assert!(installed.natives_dir.join("libtest.dll").is_file());
    assert!(!installed.natives_dir.join("META-INF").exists());
    assert!(
        content_root
            .join("assets/objects")
            .join(&asset_hash[..2])
            .join(&asset_hash)
            .is_file()
    );
    assert!(
        content_root
            .join("libraries/org/example/lib/1.0/lib-1.0.jar")
            .is_file()
    );
    assert!(
        installed
            .logging_file
            .as_ref()
            .is_some_and(|path| path.is_file())
    );
    assert!(
        installed
            .layout
            .installation_marker("test-version")
            .is_file()
    );
    assert!(
        installed
            .runtime_java
            .as_ref()
            .is_some_and(|path| path.is_file())
    );
    assert!(
        content_root
            .join("runtimes/java-runtime-test/.current.json")
            .is_file()
    );
}
