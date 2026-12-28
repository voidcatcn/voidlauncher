use std::sync::Arc;

use launcher_core::auth::{AuthService, offline_uuid};
use launcher_core::network::{Endpoints, NetworkService};
use launcher_platform::MemoryCredentialStore;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[tokio::test]
async fn yggdrasil_login_discovers_server_and_refreshes_from_session_store() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(handle(stream));
        }
    });

    let network = NetworkService::new(Endpoints::default(), false).expect("network");
    let credentials = Arc::new(MemoryCredentialStore::default());
    let service = AuthService::new(network, credentials.clone());
    let server_url = format!("http://{address}");
    let (record, session) = service
        .login_yggdrasil(&server_url, "user@example.invalid", "password")
        .await
        .expect("login");

    assert_eq!(record.username, "YggPlayer");
    assert_eq!(record.uuid, "11111111-2222-3333-4444-555555555555");
    assert_eq!(record.server_name.as_deref(), Some("Test Yggdrasil"));
    assert_eq!(
        record.server_url.as_deref(),
        Some(format!("http://{address}/api/yggdrasil").as_str())
    );
    assert_eq!(session.access_token, "token-1");
    assert_eq!(session.user_type, "mojang");
    assert!(session.persisted);
    assert_eq!(
        session.authlib_server.as_deref(),
        Some(format!("http://{address}/api/yggdrasil").as_str())
    );

    let refreshed = service.refresh(&record, None).await.expect("refresh");
    assert_eq!(refreshed.access_token, "token-2");
    assert_eq!(refreshed.username, "YggPlayerRenamed");
    assert!(refreshed.persisted);
}

#[tokio::test]
async fn offline_login_validates_name_and_uses_java_uuid() {
    let network = NetworkService::new(Endpoints::default(), false).expect("network");
    let service = AuthService::new(network, Arc::new(MemoryCredentialStore::default()));
    let (record, session) = service.login_offline("Steve").expect("offline login");
    assert_eq!(record.uuid, offline_uuid("Steve"));
    assert_eq!(session.access_token, "0");
    assert_eq!(session.user_type, "legacy");
    assert!(service.login_offline("a").is_err());
    assert!(service.login_offline("bad name").is_err());
}

async fn handle(mut stream: TcpStream) {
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
    let method = request_line.split_whitespace().next().unwrap_or_default();
    let path = request_line.split_whitespace().nth(1).unwrap_or("/");

    if method == "GET" && path == "/" {
        let body = r#"{"meta":{"serverName":"Test Yggdrasil","implementationName":"Mock"}}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nX-Authlib-Injector-API-Location: /api/yggdrasil\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(response.as_bytes()).await;
        return;
    }
    if method == "GET" && path == "/api/yggdrasil" {
        let body = r#"{"meta":{"serverName":"Test Yggdrasil"}}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(response.as_bytes()).await;
        return;
    }
    let body = match (method, path) {
        ("POST", "/api/yggdrasil/authenticate") => {
            r#"{
            "accessToken":"token-1",
            "clientToken":"client-1",
            "availableProfiles":[{"id":"11111111-2222-3333-4444-555555555555","name":"YggPlayer"}],
            "selectedProfile":{"id":"11111111-2222-3333-4444-555555555555","name":"YggPlayer"}
        }"#
        }
        ("POST", "/api/yggdrasil/refresh") => {
            r#"{
            "accessToken":"token-2",
            "clientToken":"client-1",
            "selectedProfile":{"id":"11111111-2222-3333-4444-555555555555","name":"YggPlayerRenamed"}
        }"#
        }
        _ => {
            let _ = stream
                .write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await;
            return;
        }
    };
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
}
