use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use launcher_core::download::{
    DownloadControl, DownloadEvent, DownloadManager, DownloadOptions, DownloadRequest,
};
use launcher_core::model::{Checksum, DownloadCategory};
use launcher_core::network::{Endpoints, NetworkService};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[derive(Clone)]
struct TestServer {
    base_url: String,
    requests: Arc<AtomicUsize>,
    ranges: Arc<std::sync::Mutex<Vec<(u64, u64)>>>,
    state: Arc<ServerState>,
}

struct ServerState {
    body: Vec<u8>,
    etag: String,
    support_ranges: bool,
    failures_remaining: AtomicUsize,
    failure_status: u16,
    stall_body: AtomicBool,
}

impl TestServer {
    async fn start(body: Vec<u8>, support_ranges: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let address = listener.local_addr().expect("addr");
        let state = Arc::new(ServerState {
            body,
            etag: "\"test-etag\"".into(),
            support_ranges,
            failures_remaining: AtomicUsize::new(0),
            failure_status: 429,
            stall_body: AtomicBool::new(false),
        });
        let requests = Arc::new(AtomicUsize::new(0));
        let ranges = Arc::new(std::sync::Mutex::new(Vec::new()));
        let state_for_task = state.clone();
        let requests_for_task = requests.clone();
        let ranges_for_task = ranges.clone();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let state = state_for_task.clone();
                let requests = requests_for_task.clone();
                let ranges = ranges_for_task.clone();
                tokio::spawn(async move {
                    handle_connection(stream, state, requests, ranges).await;
                });
            }
        });
        Self {
            base_url: format!("http://{address}/file.bin"),
            requests,
            ranges,
            state,
        }
    }

    fn fail_first(&self, count: usize, status: u16) {
        self.state.failures_remaining.store(count, Ordering::SeqCst);
        let _ = status;
    }

    fn stall_body_after_first_chunk(&self) {
        self.state.stall_body.store(true, Ordering::SeqCst);
    }
}

async fn handle_connection(
    mut stream: TcpStream,
    state: Arc<ServerState>,
    requests: Arc<AtomicUsize>,
    ranges: Arc<std::sync::Mutex<Vec<(u64, u64)>>>,
) {
    let mut buffer = Vec::new();
    let mut temp = [0u8; 1024];
    loop {
        let Ok(read) = stream.read(&mut temp).await else {
            return;
        };
        if read == 0 {
            return;
        }
        buffer.extend_from_slice(&temp[..read]);
        if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
        if buffer.len() > 32 * 1024 {
            return;
        }
    }
    requests.fetch_add(1, Ordering::SeqCst);
    let request = String::from_utf8_lossy(&buffer);
    let mut lines = request.lines();
    let _request_line = lines.next().unwrap_or_default();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }

    let remaining = state.failures_remaining.load(Ordering::SeqCst);
    if remaining > 0 {
        state.failures_remaining.fetch_sub(1, Ordering::SeqCst);
        let response = format!(
            "HTTP/1.1 {} Retry\r\nRetry-After: 0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            state.failure_status
        );
        let _ = stream.write_all(response.as_bytes()).await;
        return;
    }

    let full_length = state.body.len();
    let range_header = headers.get("range");
    if state.support_ranges {
        if let Some(range) = range_header.and_then(|value| parse_range(value, full_length)) {
            ranges.lock().expect("ranges").push(range);
            let (start, end) = range;
            let body = &state.body[start as usize..=end as usize];
            let response = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{full_length}\r\nAccept-Ranges: bytes\r\nETag: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                state.etag,
                body.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.write_all(body).await;
            return;
        }
    }

    let response = format!(
        "HTTP/1.1 200 OK\r\nETag: {}\r\nAccept-Ranges: {}\r\nContent-Length: {full_length}\r\nConnection: close\r\n\r\n",
        state.etag,
        if state.support_ranges {
            "bytes"
        } else {
            "none"
        }
    );
    let _ = stream.write_all(response.as_bytes()).await;
    if state.stall_body.load(Ordering::SeqCst) {
        let split = state.body.len().min(64 * 1024);
        let _ = stream.write_all(&state.body[..split]).await;
        let _ = stream.flush().await;
        tokio::time::sleep(Duration::from_secs(5)).await;
        let _ = stream.write_all(&state.body[split..]).await;
    } else {
        let _ = stream.write_all(&state.body).await;
    }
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

fn sha1_hex(bytes: &[u8]) -> String {
    use sha1::Digest as _;
    let mut hasher = sha1::Sha1::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn sha512_hex(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    let mut hasher = sha2::Sha512::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn md5_hex(bytes: &[u8]) -> String {
    md5::compute(bytes)
        .0
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn network() -> NetworkService {
    NetworkService::new(Endpoints::default(), false).expect("network")
}

#[tokio::test]
async fn downloads_small_file_and_verifies_checksum() {
    let body = b"hello minecraft launcher".to_vec();
    let server = TestServer::start(body.clone(), true).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let destination = dir.path().join("file.bin");
    let manager = DownloadManager::new(network(), DownloadOptions::default());
    let request = DownloadRequest {
        id: "file".into(),
        urls: vec![server.base_url.clone()],
        destination: destination.clone(),
        checksum: Checksum::Sha1(sha1_hex(&body)),
        size: Some(body.len() as u64),
        category: DownloadCategory::Other,
    };
    let summary = manager
        .download_all(vec![request], DownloadControl::new(), None)
        .await
        .expect("download");
    assert_eq!(summary.total_files, 1);
    assert_eq!(tokio::fs::read(&destination).await.expect("read"), body);
}

#[tokio::test]
async fn downloads_small_file_with_sha512_checksum() {
    let body = b"modrinth sha512 verification".to_vec();
    let server = TestServer::start(body.clone(), true).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let destination = dir.path().join("file.bin");
    let manager = DownloadManager::new(network(), DownloadOptions::default());
    let request = DownloadRequest {
        id: "sha512".into(),
        urls: vec![server.base_url.clone()],
        destination: destination.clone(),
        checksum: Checksum::Sha512(sha512_hex(&body)),
        size: Some(body.len() as u64),
        category: DownloadCategory::Mod,
    };
    manager
        .download_all(vec![request], DownloadControl::new(), None)
        .await
        .expect("download");
    assert_eq!(tokio::fs::read(&destination).await.expect("read"), body);
}

#[tokio::test]
async fn downloads_small_file_with_md5_fallback_checksum() {
    let body = b"curseforge md5 verification".to_vec();
    let server = TestServer::start(body.clone(), true).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let destination = dir.path().join("file.bin");
    let manager = DownloadManager::new(network(), DownloadOptions::default());
    let request = DownloadRequest {
        id: "md5".into(),
        urls: vec![server.base_url.clone()],
        destination: destination.clone(),
        checksum: Checksum::Md5(md5_hex(&body)),
        size: Some(body.len() as u64),
        category: DownloadCategory::Mod,
    };
    manager
        .download_all(vec![request], DownloadControl::new(), None)
        .await
        .expect("download");
    assert_eq!(tokio::fs::read(&destination).await.expect("read"), body);
}

#[tokio::test]
async fn splits_large_file_across_range_chunks() {
    let body: Vec<u8> = (0..3000u32).map(|value| (value % 251) as u8).collect();
    let server = TestServer::start(body.clone(), true).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let destination = dir.path().join("large.bin");
    let options = DownloadOptions {
        concurrency: 4,
        range_threshold: 1024,
        chunk_size: 768,
        max_chunks_per_file: 4,
        retry_base_delay: std::time::Duration::from_millis(1),
        retry_max_delay: std::time::Duration::from_millis(4),
        ..Default::default()
    };
    let manager = DownloadManager::new(network(), options);
    let request = DownloadRequest {
        id: "large".into(),
        urls: vec![server.base_url.clone()],
        destination: destination.clone(),
        checksum: Checksum::Sha1(sha1_hex(&body)),
        size: Some(body.len() as u64),
        category: DownloadCategory::Other,
    };
    let summary = manager
        .download_all(vec![request], DownloadControl::new(), None)
        .await
        .expect("download");
    assert_eq!(summary.downloaded_bytes, body.len() as u64);
    assert_eq!(tokio::fs::read(&destination).await.expect("read"), body);
    let ranges = server.ranges.lock().expect("ranges").clone();
    assert!(
        ranges.iter().any(|(start, end)| *start == 0 && *end == 0),
        "probe missing: {ranges:?}"
    );
    assert!(
        ranges.len() >= 5,
        "expected probe plus chunks, got {ranges:?}"
    );
}

#[tokio::test]
async fn falls_back_to_single_stream_when_range_is_ignored() {
    let body: Vec<u8> = (0..3000u32).map(|value| (value % 239) as u8).collect();
    let server = TestServer::start(body.clone(), false).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let destination = dir.path().join("fallback.bin");
    let options = DownloadOptions {
        concurrency: 2,
        range_threshold: 1024,
        chunk_size: 768,
        retry_base_delay: std::time::Duration::from_millis(1),
        retry_max_delay: std::time::Duration::from_millis(4),
        ..Default::default()
    };
    let manager = DownloadManager::new(network(), options);
    let request = DownloadRequest {
        id: "fallback".into(),
        urls: vec![server.base_url.clone()],
        destination: destination.clone(),
        checksum: Checksum::Sha1(sha1_hex(&body)),
        size: Some(body.len() as u64),
        category: DownloadCategory::Other,
    };
    manager
        .download_all(vec![request], DownloadControl::new(), None)
        .await
        .expect("download");
    assert_eq!(tokio::fs::read(&destination).await.expect("read"), body);
    assert!(server.requests.load(Ordering::SeqCst) >= 2);
}

#[tokio::test]
async fn retries_rate_limited_request() {
    let body = b"retry me".to_vec();
    let server = TestServer::start(body.clone(), true).await;
    server.fail_first(1, 429);
    let dir = tempfile::tempdir().expect("tempdir");
    let destination = dir.path().join("retry.bin");
    let options = DownloadOptions {
        max_attempts: 3,
        retry_base_delay: std::time::Duration::from_millis(1),
        retry_max_delay: std::time::Duration::from_millis(4),
        ..Default::default()
    };
    let manager = DownloadManager::new(network(), options);
    let request = DownloadRequest {
        id: "retry".into(),
        urls: vec![server.base_url.clone()],
        destination: destination.clone(),
        checksum: Checksum::Sha1(sha1_hex(&body)),
        size: Some(body.len() as u64),
        category: DownloadCategory::Other,
    };
    manager
        .download_all(vec![request], DownloadControl::new(), None)
        .await
        .expect("download");
    assert_eq!(tokio::fs::read(&destination).await.expect("read"), body);
    assert!(server.requests.load(Ordering::SeqCst) >= 2);
}

#[tokio::test]
async fn resumes_single_stream_from_sidecar_validator() {
    let body: Vec<u8> = (0..4096u32).map(|value| (value % 233) as u8).collect();
    let server = TestServer::start(body.clone(), true).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let destination = dir.path().join("resume.bin");
    let part = dir.path().join("resume.bin.part");
    let state = dir.path().join("resume.bin.part.json");
    tokio::fs::write(&part, &body[..1000])
        .await
        .expect("partial");
    let sidecar = serde_json::json!({
        "version": 1,
        "total": body.len(),
        "etag": "\"test-etag\"",
        "last_modified": null,
        "chunk_size": 0,
        "chunk_count": 0
    });
    tokio::fs::write(&state, serde_json::to_vec(&sidecar).expect("json"))
        .await
        .expect("state");

    let options = DownloadOptions {
        max_attempts: 2,
        retry_base_delay: std::time::Duration::from_millis(1),
        retry_max_delay: std::time::Duration::from_millis(4),
        ..Default::default()
    };
    let manager = DownloadManager::new(network(), options);
    let request = DownloadRequest {
        id: "resume".into(),
        urls: vec![server.base_url.clone()],
        destination: destination.clone(),
        checksum: Checksum::Sha1(sha1_hex(&body)),
        size: Some(body.len() as u64),
        category: DownloadCategory::Other,
    };
    manager
        .download_all(vec![request], DownloadControl::new(), None)
        .await
        .expect("download");
    assert_eq!(tokio::fs::read(&destination).await.expect("read"), body);
    let ranges = server.ranges.lock().expect("ranges").clone();
    assert_eq!(ranges, vec![(1000, 4095)]);
}

#[tokio::test]
async fn reports_checksum_mismatch() {
    let body = b"corrupt".to_vec();
    let server = TestServer::start(body.clone(), true).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let destination = dir.path().join("bad.bin");
    let options = DownloadOptions {
        max_attempts: 1,
        ..Default::default()
    };
    let manager = DownloadManager::new(network(), options);
    let request = DownloadRequest {
        id: "bad".into(),
        urls: vec![server.base_url.clone()],
        destination: destination.clone(),
        checksum: Checksum::Sha1("0000000000000000000000000000000000000000".into()),
        size: Some(body.len() as u64),
        category: DownloadCategory::Other,
    };
    let error = manager
        .download_all(vec![request], DownloadControl::new(), None)
        .await
        .expect_err("must fail");
    assert!(matches!(
        error,
        launcher_core::CoreError::ChecksumMismatch { .. }
    ));
    assert!(!destination.exists());
}

#[tokio::test]
async fn paused_download_waits_until_resumed_and_can_be_cancelled() {
    let body = vec![7u8; 4096];
    let server = TestServer::start(body.clone(), true).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let destination = dir.path().join("paused.bin");
    let manager = DownloadManager::new(network(), DownloadOptions::default());
    let control = DownloadControl::new();
    control.pause();
    let request = DownloadRequest {
        id: "paused".into(),
        urls: vec![server.base_url.clone()],
        destination: destination.clone(),
        checksum: Checksum::Sha1(sha1_hex(&body)),
        size: Some(body.len() as u64),
        category: DownloadCategory::Other,
    };
    let download_control = control.clone();
    let task = tokio::spawn(async move {
        manager
            .download_all(vec![request], download_control, None)
            .await
    });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(!destination.exists());
    assert_eq!(server.requests.load(Ordering::SeqCst), 0);
    control.resume();
    task.await.expect("join").expect("download");
    assert_eq!(tokio::fs::read(&destination).await.expect("read"), body);

    let cancelled = DownloadControl::new();
    cancelled.cancel();
    let manager = DownloadManager::new(network(), DownloadOptions::default());
    let request = DownloadRequest {
        id: "cancelled".into(),
        urls: vec![server.base_url.clone()],
        destination: dir.path().join("cancelled.bin"),
        checksum: Checksum::Sha1(sha1_hex(&body)),
        size: Some(body.len() as u64),
        category: DownloadCategory::Other,
    };
    let error = manager
        .download_all(vec![request], cancelled, None)
        .await
        .expect_err("must cancel");
    assert!(matches!(error, launcher_core::CoreError::Cancelled));
}

#[tokio::test]
async fn cancellation_interrupts_a_stalled_response_promptly() {
    let body = vec![9u8; 256 * 1024];
    let server = TestServer::start(body.clone(), false).await;
    server.stall_body_after_first_chunk();
    let dir = tempfile::tempdir().expect("tempdir");
    let destination = dir.path().join("stalled.bin");
    let part = dir.path().join("stalled.bin.part");
    let manager = DownloadManager::new(network(), DownloadOptions::default());
    let control = DownloadControl::new();
    let download_control = control.clone();
    let request = DownloadRequest {
        id: "stalled".into(),
        urls: vec![server.base_url.clone()],
        destination,
        checksum: Checksum::Sha1(sha1_hex(&body)),
        size: Some(body.len() as u64),
        category: DownloadCategory::Other,
    };
    let task = tokio::spawn(async move {
        manager
            .download_all(vec![request], download_control, None)
            .await
    });

    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let started = tokio::fs::metadata(&part)
            .await
            .map(|metadata| metadata.len() > 0)
            .unwrap_or(false);
        if started {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "stalled response did not begin streaming"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let cancel_started = Instant::now();
    control.cancel();
    let result = tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .expect("cancellation must interrupt the stalled stream")
        .expect("join download task");
    assert!(matches!(result, Err(launcher_core::CoreError::Cancelled)));
    assert!(cancel_started.elapsed() < Duration::from_secs(1));
}

#[tokio::test]
async fn emits_visible_event_when_switching_to_official_fallback() {
    let body = b"mirror failed then official succeeded".to_vec();
    let primary = TestServer::start(body.clone(), true).await;
    primary.fail_first(1, 503);
    let fallback = TestServer::start(body.clone(), true).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let destination = dir.path().join("fallback-source.bin");
    let options = DownloadOptions {
        max_attempts: 2,
        retry_base_delay: Duration::from_millis(1),
        retry_max_delay: Duration::from_millis(2),
        ..Default::default()
    };
    let manager = DownloadManager::new(network(), options);
    let (events_tx, mut events_rx) = tokio::sync::mpsc::unbounded_channel();
    let request = DownloadRequest {
        id: "fallback".into(),
        urls: vec![primary.base_url.clone(), fallback.base_url.clone()],
        destination: destination.clone(),
        checksum: Checksum::Sha1(sha1_hex(&body)),
        size: Some(body.len() as u64),
        category: DownloadCategory::Other,
    };
    manager
        .download_all(vec![request], DownloadControl::new(), Some(events_tx))
        .await
        .expect("fallback download");
    assert_eq!(tokio::fs::read(&destination).await.expect("read"), body);

    let mut events = Vec::new();
    while let Ok(event) = events_rx.try_recv() {
        events.push(event);
    }
    assert!(events.iter().any(|event| matches!(
        event,
        DownloadEvent::OfficialFallback { id } if id == "fallback"
    )));
    assert!(primary.requests.load(Ordering::SeqCst) >= 1);
    assert!(fallback.requests.load(Ordering::SeqCst) >= 1);
}
