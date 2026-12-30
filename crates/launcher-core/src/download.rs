use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use futures_util::future::try_join_all;
use futures_util::{StreamExt, stream};
use reqwest::StatusCode;
use reqwest::header::{CONTENT_RANGE, ETAG, IF_RANGE, LAST_MODIFIED, RANGE, RETRY_AFTER};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio_util::sync::CancellationToken;

use crate::error::{CoreError, Result};
use crate::model::{Checksum, DownloadCategory};
use crate::network::{NetworkService, validate_remote_url};

const RANGE_STATE_VERSION: u32 = 1;
const PROGRESS_INTERVAL_MS: u64 = 100;

#[derive(Debug, Clone)]
pub struct DownloadOptions {
    pub concurrency: usize,
    pub range_threshold: u64,
    pub chunk_size: u64,
    pub max_chunks_per_file: usize,
    pub max_attempts: u32,
    pub retry_base_delay: Duration,
    pub retry_max_delay: Duration,
    pub job_buffer: usize,
}

impl Default for DownloadOptions {
    fn default() -> Self {
        Self {
            concurrency: 8,
            range_threshold: 16 * 1024 * 1024,
            chunk_size: 8 * 1024 * 1024,
            max_chunks_per_file: 4,
            max_attempts: 4,
            retry_base_delay: Duration::from_millis(300),
            retry_max_delay: Duration::from_secs(8),
            job_buffer: 32,
        }
    }
}

impl DownloadOptions {
    pub fn with_concurrency(mut self, concurrency: usize) -> Self {
        self.concurrency = concurrency.clamp(1, 32);
        self
    }

    fn normalized(&self) -> Self {
        Self {
            concurrency: self.concurrency.clamp(1, 32),
            range_threshold: self.range_threshold.max(1),
            chunk_size: self.chunk_size.max(1),
            max_chunks_per_file: self.max_chunks_per_file.clamp(1, 8),
            max_attempts: self.max_attempts.clamp(1, 10),
            retry_base_delay: self.retry_base_delay.max(Duration::from_millis(1)),
            retry_max_delay: self.retry_max_delay.max(self.retry_base_delay),
            job_buffer: self.job_buffer.clamp(1, 128),
        }
    }
}

#[derive(Debug, Clone)]
pub struct DownloadRequest {
    pub id: String,
    pub urls: Vec<String>,
    pub destination: PathBuf,
    pub checksum: Checksum,
    pub size: Option<u64>,
    pub category: DownloadCategory,
}

#[derive(Debug, Clone)]
pub enum DownloadEvent {
    TaskQueued {
        id: String,
        category: DownloadCategory,
        total: Option<u64>,
    },
    TaskStarted {
        id: String,
    },
    TaskProgress {
        id: String,
        downloaded: u64,
        total: Option<u64>,
        speed_bps: u64,
    },
    TaskCompleted {
        id: String,
        reused: bool,
    },
    TaskRetrying {
        id: String,
        attempt: u32,
        message: String,
        delay_ms: u64,
    },
    /// A non-download installation stage, such as running an official Forge
    /// or NeoForge installer after its verified archive has been downloaded.
    Stage {
        label: String,
    },
    /// The primary mirror attempt failed and the next attempt uses the
    /// official fallback URL. Consumers must surface this visibly.
    OfficialFallback {
        id: String,
    },
    Overall(DownloadProgress),
}

#[derive(Debug, Clone, Copy, Default)]
pub struct DownloadProgress {
    pub completed_files: usize,
    pub total_files: usize,
    pub bytes_downloaded: u64,
    pub bytes_total: u64,
    pub speed_bps: u64,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct DownloadSummary {
    pub total_files: usize,
    pub downloaded_bytes: u64,
    pub reused_files: usize,
}

#[derive(Debug, Clone)]
pub struct DownloadControl {
    inner: Arc<DownloadControlInner>,
}

#[derive(Debug)]
struct DownloadControlInner {
    cancelled: CancellationToken,
    paused: AtomicBool,
    notify: tokio::sync::Notify,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ControlSignal {
    Paused,
    Cancelled,
}

enum SendOutcome {
    Response(reqwest::Response),
    Paused,
    Cancelled,
}

impl Default for DownloadControl {
    fn default() -> Self {
        Self::new()
    }
}

impl DownloadControl {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(DownloadControlInner {
                cancelled: CancellationToken::new(),
                paused: AtomicBool::new(false),
                notify: tokio::sync::Notify::new(),
            }),
        }
    }

    pub fn pause(&self) {
        self.inner.paused.store(true, Ordering::SeqCst);
        self.inner.notify.notify_waiters();
    }

    pub fn resume(&self) {
        self.inner.paused.store(false, Ordering::SeqCst);
        self.inner.notify.notify_waiters();
    }

    pub fn cancel(&self) {
        self.inner.cancelled.cancel();
        self.inner.notify.notify_waiters();
    }

    pub fn is_paused(&self) -> bool {
        self.inner.paused.load(Ordering::SeqCst)
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.is_cancelled()
    }

    pub fn cancellation_token(&self) -> CancellationToken {
        self.inner.cancelled.clone()
    }

    pub(crate) async fn wait_active(&self) -> Result<(), CoreError> {
        loop {
            let notified = self.inner.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            if !self.is_paused() {
                return Ok(());
            }
            notified.await;
        }
    }

    async fn wait_for_stop(&self) -> ControlSignal {
        loop {
            let notified = self.inner.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_cancelled() {
                return ControlSignal::Cancelled;
            }
            if self.is_paused() {
                return ControlSignal::Paused;
            }
            notified.await;
        }
    }
}

async fn send_with_control(
    builder: reqwest::RequestBuilder,
    control: &DownloadControl,
) -> std::result::Result<SendOutcome, reqwest::Error> {
    let stop = control.wait_for_stop();
    tokio::pin!(stop);
    tokio::select! {
        biased;
        signal = &mut stop => Ok(match signal {
            ControlSignal::Paused => SendOutcome::Paused,
            ControlSignal::Cancelled => SendOutcome::Cancelled,
        }),
        response = builder.send() => Ok(SendOutcome::Response(response?)),
    }
}

#[derive(Clone)]
pub struct DownloadManager {
    network: NetworkService,
    options: DownloadOptions,
}

impl DownloadManager {
    pub fn new(network: NetworkService, options: DownloadOptions) -> Self {
        Self {
            network,
            options: options.normalized(),
        }
    }

    pub fn options(&self) -> &DownloadOptions {
        &self.options
    }

    pub async fn download_all(
        &self,
        mut requests: Vec<DownloadRequest>,
        control: DownloadControl,
        events: Option<mpsc::UnboundedSender<DownloadEvent>>,
    ) -> Result<DownloadSummary> {
        if requests.is_empty() {
            return Ok(DownloadSummary::default());
        }
        control.wait_active().await?;
        requests.retain(|request| !request.destination.as_os_str().is_empty());
        requests.sort_by_key(|request| request.category.priority());

        let total_files = requests.len();
        let bytes_total = requests.iter().filter_map(|request| request.size).sum();
        let tracker = Arc::new(OverallTracker::new(
            total_files,
            bytes_total,
            events.clone(),
        ));
        if let Some(sender) = &events {
            for request in &requests {
                let _ = sender.send(DownloadEvent::TaskQueued {
                    id: request.id.clone(),
                    category: request.category,
                    total: request.size,
                });
            }
        }
        tracker.emit_overall();

        let semaphore = Arc::new(Semaphore::new(self.options.concurrency));
        let mut summary = DownloadSummary {
            total_files,
            ..Default::default()
        };
        let mut index = 0;
        while index < requests.len() {
            control.wait_active().await?;
            let priority = requests[index].category.priority();
            let end = requests[index..]
                .iter()
                .position(|request| request.category.priority() != priority)
                .map(|offset| index + offset)
                .unwrap_or(requests.len());
            let group = requests[index..end].to_vec();
            index = end;

            let network_for_jobs = self.network.clone();
            let options_for_jobs = self.options.clone();
            let control_for_jobs = control.clone();
            let tracker_for_jobs = tracker.clone();
            let semaphore_for_jobs = semaphore.clone();
            let jobs =
                stream::iter(group.into_iter().map(move |request| {
                    let network = network_for_jobs.clone();
                    let options = options_for_jobs.clone();
                    let control = control_for_jobs.clone();
                    let tracker = tracker_for_jobs.clone();
                    let semaphore = semaphore_for_jobs.clone();
                    async move {
                        download_job(network, options, request, control, semaphore, tracker).await
                    }
                }))
                .buffer_unordered(self.options.job_buffer);

            let mut jobs = std::pin::pin!(jobs);
            while let Some(result) = jobs.next().await {
                let outcome = result?;
                summary.downloaded_bytes = summary
                    .downloaded_bytes
                    .saturating_add(outcome.transferred_bytes);
                if outcome.reused {
                    summary.reused_files += 1;
                }
            }
        }
        tracker.emit_overall();
        Ok(summary)
    }
}

struct JobOutcome {
    reused: bool,
    transferred_bytes: u64,
}

async fn download_job(
    network: NetworkService,
    options: DownloadOptions,
    request: DownloadRequest,
    control: DownloadControl,
    semaphore: Arc<Semaphore>,
    overall: Arc<OverallTracker>,
) -> Result<JobOutcome> {
    validate_request(&request)?;
    let task = Arc::new(TaskTracker::new(request.clone(), overall.clone()));

    if destination_matches(&request).await? {
        task.update_absolute(request.size.unwrap_or_default());
        overall.complete_file(true);
        task.emit_completed(true);
        return Ok(JobOutcome {
            reused: true,
            transferred_bytes: 0,
        });
    }

    task.emit_started();
    let bytes = if options
        .range_threshold
        .gt(&request.size.unwrap_or_default())
    {
        download_single(
            &network,
            &options,
            &request,
            &control,
            semaphore,
            task.clone(),
        )
        .await?
    } else {
        match download_ranged(
            &network,
            &options,
            &request,
            &control,
            semaphore.clone(),
            task.clone(),
        )
        .await?
        {
            RangeOutcome::Completed(bytes) => bytes,
            RangeOutcome::FallbackToSingle => {
                cleanup_split_files(&part_path(&request.destination)).await;
                download_single(
                    &network,
                    &options,
                    &request,
                    &control,
                    semaphore,
                    task.clone(),
                )
                .await?
            }
        }
    };

    overall.complete_file(false);
    task.emit_completed(false);
    Ok(JobOutcome {
        reused: false,
        transferred_bytes: bytes,
    })
}

fn validate_request(request: &DownloadRequest) -> Result<()> {
    if request.urls.is_empty() {
        return Err(CoreError::InvalidUrl(format!(
            "download {} has no source URLs",
            request.id
        )));
    }
    for url in &request.urls {
        validate_remote_url(url)?;
    }
    if request.checksum.expected_hex().len() != request.checksum.hex_length() {
        return Err(CoreError::UnsupportedMetadata(format!(
            "download {} has an invalid {} checksum",
            request.id,
            request.checksum.algorithm_name()
        )));
    }
    Ok(())
}

async fn destination_matches(request: &DownloadRequest) -> Result<bool> {
    let Ok(metadata) = tokio::fs::metadata(&request.destination).await else {
        return Ok(false);
    };
    if !metadata.is_file() {
        return Ok(false);
    }
    if let Some(expected) = request.size {
        if metadata.len() != expected {
            let _ = tokio::fs::remove_file(&request.destination).await;
            return Ok(false);
        }
    }
    let destination = request.destination.clone();
    let checksum = request.checksum.clone();
    let actual = hash_file(destination.clone(), checksum.clone()).await?;
    if actual.eq_ignore_ascii_case(checksum.expected_hex()) {
        Ok(true)
    } else {
        let _ = tokio::fs::remove_file(destination).await;
        Ok(false)
    }
}

enum RangeOutcome {
    Completed(u64),
    FallbackToSingle,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PartState {
    version: u32,
    total: Option<u64>,
    etag: Option<String>,
    last_modified: Option<String>,
    chunk_size: u64,
    chunk_count: u32,
}

impl PartState {
    fn validator(&self) -> Option<String> {
        strong_validator(self.etag.as_deref(), self.last_modified.as_deref())
    }
}

struct RangeProbe {
    total: u64,
    etag: Option<String>,
    last_modified: Option<String>,
}

enum ProbeOutcome {
    Supported(RangeProbe),
    Unsupported,
}

async fn download_ranged(
    network: &NetworkService,
    options: &DownloadOptions,
    request: &DownloadRequest,
    control: &DownloadControl,
    semaphore: Arc<Semaphore>,
    task: Arc<TaskTracker>,
) -> Result<RangeOutcome> {
    let probe = match probe_range_with_retries(
        network,
        options,
        request,
        control,
        semaphore.clone(),
        &task,
    )
    .await?
    {
        ProbeOutcome::Unsupported => return Ok(RangeOutcome::FallbackToSingle),
        ProbeOutcome::Supported(probe) => probe,
    };

    if let Some(expected) = request.size {
        if probe.total != expected {
            return Err(CoreError::SizeMismatch {
                path: request.destination.clone(),
                expected,
                actual: probe.total,
            });
        }
    }
    if probe.total < options.range_threshold || probe.total == 0 {
        return Ok(RangeOutcome::FallbackToSingle);
    }

    let mut chunk_count =
        div_ceil(probe.total, options.chunk_size).min(options.max_chunks_per_file as u64) as u32;
    chunk_count = chunk_count.max(1);
    let chunk_size = div_ceil(probe.total, chunk_count as u64);

    let part = part_path(&request.destination);
    let state_path = state_path(&part);
    let existing_state = read_state(&state_path).await;
    let probe_etag = probe.etag.clone();
    let probe_last_modified = probe.last_modified.clone();
    let probe_validator = strong_validator(probe_etag.as_deref(), probe_last_modified.as_deref());

    let resumable = existing_state.as_ref().is_some_and(|state| {
        state.version == RANGE_STATE_VERSION
            && state.total == Some(probe.total)
            && state.chunk_size == chunk_size
            && state.chunk_count == chunk_count
            && probe_validator.is_some()
            && state.validator() == probe_validator
    });

    if !resumable {
        cleanup_split_files(&part).await;
    }

    let state = PartState {
        version: RANGE_STATE_VERSION,
        total: Some(probe.total),
        etag: probe_etag,
        last_modified: probe_last_modified,
        chunk_size,
        chunk_count,
    };
    write_state(&state_path, &state).await?;

    let mut existing_total = 0u64;
    if resumable {
        for index in 0..chunk_count {
            let path = chunk_path(&part, index);
            if let Ok(metadata) = tokio::fs::metadata(&path).await {
                let expected = chunk_length(probe.total, chunk_size, chunk_count, index);
                existing_total = existing_total.saturating_add(metadata.len().min(expected));
            }
        }
    }
    task.update_absolute(existing_total);

    let validator = state.validator();
    let mut futures = Vec::with_capacity(chunk_count as usize);
    for index in 0..chunk_count {
        let network = network.clone();
        let options = options.clone();
        let request = request.clone();
        let control = control.clone();
        let semaphore = semaphore.clone();
        let task = task.clone();
        let validator = validator.clone();
        let part = part.clone();
        futures.push(async move {
            download_chunk(
                network,
                options,
                request,
                control,
                semaphore,
                task,
                part,
                index,
                probe.total,
                chunk_size,
                chunk_count,
                resumable,
                validator,
            )
            .await
        });
    }

    match try_join_all(futures).await {
        Ok(_) => {}
        Err(ChunkError::RangeUnsupported) => {
            cleanup_split_files(&part).await;
            return Ok(RangeOutcome::FallbackToSingle);
        }
        Err(ChunkError::Cancelled) => return Err(CoreError::Cancelled),
        Err(ChunkError::Core(error)) => return Err(error),
    }

    if !assemble_chunks(&part, chunk_count).await? {
        cleanup_split_files(&part).await;
        return Ok(RangeOutcome::FallbackToSingle);
    }

    let checksum = request.checksum.clone();
    let actual = hash_file(part.clone(), checksum.clone()).await?;
    if !actual.eq_ignore_ascii_case(checksum.expected_hex()) {
        cleanup_split_files(&part).await;
        return Ok(RangeOutcome::FallbackToSingle);
    }
    if let Some(expected) = request.size {
        let metadata = tokio::fs::metadata(&part).await?;
        if metadata.len() != expected {
            cleanup_split_files(&part).await;
            return Ok(RangeOutcome::FallbackToSingle);
        }
    }

    finalize_part(&part, &request.destination).await?;
    cleanup_split_files(&part).await;
    task.update_absolute(probe.total);
    Ok(RangeOutcome::Completed(probe.total))
}

async fn probe_range_with_retries(
    network: &NetworkService,
    options: &DownloadOptions,
    request: &DownloadRequest,
    control: &DownloadControl,
    semaphore: Arc<Semaphore>,
    task: &Arc<TaskTracker>,
) -> Result<ProbeOutcome> {
    let mut last_error = None;
    for attempt in 0..options.max_attempts {
        control.wait_active().await?;
        let url_index = attempt as usize % request.urls.len();
        let url = &request.urls[url_index];
        if attempt > 0 && url_index > 0 {
            task.emit_official_fallback();
        }
        let permit = acquire_permit(&semaphore, control).await?;
        let result = probe_range(network, url, control).await;
        drop(permit);

        match result {
            Ok(outcome) => return Ok(outcome),
            Err(ProbeFailure::Cancelled) => return Err(CoreError::Cancelled),
            Err(ProbeFailure::Paused) => {
                control.wait_active().await?;
                continue;
            }
            Err(ProbeFailure::Error(failure)) => {
                let should_retry = failure.retryable || request.urls.len() > 1;
                last_error = Some(failure.error);
                if !should_retry || attempt + 1 >= options.max_attempts {
                    break;
                }
                let delay = retry_delay(options, attempt, failure.retry_after);
                task.emit_retrying(attempt + 1, last_error.as_ref(), delay);
                sleep_with_control(delay, control).await?;
            }
        }
    }
    Err(last_error.unwrap_or_else(|| CoreError::Download {
        url: request.urls[0].clone(),
        message: "range probe failed".into(),
    }))
}

enum ProbeFailure {
    Cancelled,
    Paused,
    Error(Failure),
}

impl From<Failure> for ProbeFailure {
    fn from(value: Failure) -> Self {
        if value.is_cancelled {
            Self::Cancelled
        } else if value.is_paused {
            Self::Paused
        } else {
            Self::Error(value)
        }
    }
}

async fn probe_range(
    network: &NetworkService,
    url: &str,
    control: &DownloadControl,
) -> std::result::Result<ProbeOutcome, ProbeFailure> {
    if control.is_cancelled() {
        return Err(ProbeFailure::Cancelled);
    }
    if control.is_paused() {
        return Err(ProbeFailure::Paused);
    }
    let builder = network.client().get(url).header(RANGE, "bytes=0-0");
    let response = match send_with_control(builder, control).await {
        Ok(SendOutcome::Response(response)) => response,
        Ok(SendOutcome::Paused) => return Err(ProbeFailure::Paused),
        Ok(SendOutcome::Cancelled) => return Err(ProbeFailure::Cancelled),
        Err(error) => {
            return Err(ProbeFailure::Error(Failure::from_core(CoreError::Http(
                error,
            ))));
        }
    };

    match response.status() {
        StatusCode::PARTIAL_CONTENT => {
            let content_range = response
                .headers()
                .get(CONTENT_RANGE)
                .and_then(|value| value.to_str().ok())
                .and_then(parse_content_range)
                .ok_or_else(|| {
                    ProbeFailure::Error(Failure::non_retryable(CoreError::Download {
                        url: url.to_owned(),
                        message: "206 response did not contain a valid Content-Range".into(),
                    }))
                })?;
            let total = content_range.2.ok_or_else(|| {
                ProbeFailure::Error(Failure::non_retryable(CoreError::Download {
                    url: url.to_owned(),
                    message: "206 response did not include a total size".into(),
                }))
            })?;
            Ok(ProbeOutcome::Supported(RangeProbe {
                total,
                etag: header_string(response.headers().get(ETAG)),
                last_modified: header_string(response.headers().get(LAST_MODIFIED)),
            }))
        }
        StatusCode::OK | StatusCode::RANGE_NOT_SATISFIABLE => Ok(ProbeOutcome::Unsupported),
        status => Err(ProbeFailure::Error(
            Failure::from_response(status, response, url).await,
        )),
    }
}

#[allow(clippy::too_many_arguments)]
async fn download_chunk(
    network: NetworkService,
    options: DownloadOptions,
    request: DownloadRequest,
    control: DownloadControl,
    semaphore: Arc<Semaphore>,
    task: Arc<TaskTracker>,
    part: PathBuf,
    index: u32,
    total: u64,
    chunk_size: u64,
    _chunk_count: u32,
    resumable: bool,
    validator: Option<String>,
) -> std::result::Result<(), ChunkError> {
    let start = u64::from(index) * chunk_size;
    let end = (start + chunk_size).min(total) - 1;
    let expected_len = end - start + 1;
    let path = chunk_path(&part, index);
    let mut last_error = None;

    for attempt in 0..options.max_attempts {
        control.wait_active().await.map_err(ChunkError::core)?;
        let url_index = attempt as usize % request.urls.len();
        let url = &request.urls[url_index];
        if attempt > 0 && url_index > 0 {
            task.emit_official_fallback();
        }
        let permit = acquire_permit(&semaphore, &control)
            .await
            .map_err(ChunkError::core)?;
        let result = stream_chunk_once(
            &network,
            url,
            &path,
            start,
            end,
            expected_len,
            resumable,
            validator.as_deref(),
            &control,
            &task,
        )
        .await;
        drop(permit);

        match result {
            Ok(()) => return Ok(()),
            Err(ChunkStreamFailure::ControlPaused) => {
                control.wait_active().await.map_err(ChunkError::core)?;
                continue;
            }
            Err(ChunkStreamFailure::ControlCancelled) => return Err(ChunkError::Cancelled),
            Err(ChunkStreamFailure::RangeUnsupported) => return Err(ChunkError::RangeUnsupported),
            Err(ChunkStreamFailure::Failure(failure)) => {
                let should_retry = failure.retryable || request.urls.len() > 1;
                last_error = Some(failure.error);
                if !should_retry || attempt + 1 >= options.max_attempts {
                    break;
                }
                let delay = retry_delay(&options, attempt, failure.retry_after);
                task.emit_retrying(attempt + 1, last_error.as_ref(), delay);
                sleep_with_control(delay, &control)
                    .await
                    .map_err(ChunkError::core)?;
            }
        }
    }
    Err(ChunkError::Core(last_error.unwrap_or_else(|| {
        CoreError::Download {
            url: request.urls[0].clone(),
            message: format!("chunk {index} failed"),
        }
    })))
}

enum ChunkError {
    Core(CoreError),
    Cancelled,
    RangeUnsupported,
}

impl ChunkError {
    fn core(error: CoreError) -> Self {
        if matches!(error, CoreError::Cancelled) {
            Self::Cancelled
        } else {
            Self::Core(error)
        }
    }
}

enum ChunkStreamFailure {
    ControlPaused,
    ControlCancelled,
    RangeUnsupported,
    Failure(Failure),
}

impl From<CoreError> for ChunkStreamFailure {
    fn from(error: CoreError) -> Self {
        Self::Failure(Failure::from_core(error))
    }
}

impl From<std::io::Error> for ChunkStreamFailure {
    fn from(error: std::io::Error) -> Self {
        Self::Failure(Failure::from_core(CoreError::Io(error)))
    }
}

#[allow(clippy::too_many_arguments)]
async fn stream_chunk_once(
    network: &NetworkService,
    url: &str,
    path: &Path,
    start: u64,
    end: u64,
    expected_len: u64,
    resumable: bool,
    validator: Option<&str>,
    control: &DownloadControl,
    task: &TaskTracker,
) -> std::result::Result<(), ChunkStreamFailure> {
    if control.is_cancelled() {
        return Err(ChunkStreamFailure::ControlCancelled);
    }
    if control.is_paused() {
        return Err(ChunkStreamFailure::ControlPaused);
    }
    ensure_parent(path).await?;

    let mut existing = tokio::fs::metadata(path)
        .await
        .map(|m| m.len())
        .unwrap_or(0);
    if existing > expected_len || (!resumable && existing > 0) {
        truncate_file(path).await?;
        existing = 0;
    }
    if existing == expected_len {
        return Ok(());
    }

    let mut builder = network.client().get(url);
    if existing > 0 {
        if let Some(validator) = validator {
            builder = builder
                .header(RANGE, format!("bytes={}-{end}", start + existing))
                .header(IF_RANGE, validator);
        } else {
            truncate_file(path).await?;
            existing = 0;
            builder = builder.header(RANGE, format!("bytes={start}-{end}"));
        }
    } else {
        builder = builder.header(RANGE, format!("bytes={start}-{end}"));
    }

    let response = match send_with_control(builder, control).await {
        Ok(SendOutcome::Response(response)) => response,
        Ok(SendOutcome::Paused) => return Err(ChunkStreamFailure::ControlPaused),
        Ok(SendOutcome::Cancelled) => return Err(ChunkStreamFailure::ControlCancelled),
        Err(error) => {
            return Err(ChunkStreamFailure::Failure(Failure::from_core(
                CoreError::Http(error),
            )));
        }
    };

    match response.status() {
        StatusCode::PARTIAL_CONTENT => {
            let Some((response_start, _, _)) = response
                .headers()
                .get(CONTENT_RANGE)
                .and_then(|value| value.to_str().ok())
                .and_then(parse_content_range)
            else {
                return Err(ChunkStreamFailure::Failure(Failure::non_retryable(
                    CoreError::Download {
                        url: url.to_owned(),
                        message: "chunk response had no Content-Range".into(),
                    },
                )));
            };
            if response_start != start + existing {
                return Err(ChunkStreamFailure::Failure(Failure::retryable(
                    CoreError::Download {
                        url: url.to_owned(),
                        message: format!(
                            "chunk response started at {response_start}, expected {}",
                            start + existing
                        ),
                    },
                )));
            }
        }
        StatusCode::OK => return Err(ChunkStreamFailure::RangeUnsupported),
        StatusCode::RANGE_NOT_SATISFIABLE if existing == expected_len => return Ok(()),
        StatusCode::RANGE_NOT_SATISFIABLE => {
            truncate_file(path).await?;
            return Err(ChunkStreamFailure::Failure(Failure::retryable(
                CoreError::Download {
                    url: url.to_owned(),
                    message: "range not satisfiable for partial chunk".into(),
                },
            )));
        }
        status => {
            return Err(ChunkStreamFailure::Failure(
                Failure::from_response(status, response, url).await,
            ));
        }
    }

    let mut file = if existing > 0 {
        tokio::fs::OpenOptions::new()
            .append(true)
            .open(path)
            .await?
    } else {
        tokio::fs::File::create(path).await?
    };

    let mut stream = response.bytes_stream();
    let stop = control.wait_for_stop();
    tokio::pin!(stop);
    loop {
        tokio::select! {
            biased;
            signal = &mut stop => {
                file.flush().await?;
                return Err(match signal {
                    ControlSignal::Paused => ChunkStreamFailure::ControlPaused,
                    ControlSignal::Cancelled => ChunkStreamFailure::ControlCancelled,
                });
            }
            chunk = stream.next() => {
                let Some(chunk) = chunk else { break; };
                let bytes = chunk.map_err(|error| {
                    ChunkStreamFailure::Failure(Failure::from_core(CoreError::Http(error)))
                })?;
                file.write_all(&bytes).await?;
                task.add_bytes(bytes.len() as u64);
            }
        }
    }
    file.flush().await?;
    file.sync_all().await?;

    let actual = tokio::fs::metadata(path).await?.len();
    if actual != expected_len {
        return Err(ChunkStreamFailure::Failure(Failure::retryable(
            CoreError::SizeMismatch {
                path: path.to_path_buf(),
                expected: expected_len,
                actual,
            },
        )));
    }
    Ok(())
}

async fn download_single(
    network: &NetworkService,
    options: &DownloadOptions,
    request: &DownloadRequest,
    control: &DownloadControl,
    semaphore: Arc<Semaphore>,
    task: Arc<TaskTracker>,
) -> Result<u64> {
    let part = part_path(&request.destination);
    let state = state_path(&part);
    let mut last_error = None;

    for attempt in 0..options.max_attempts {
        control.wait_active().await?;
        let url_index = attempt as usize % request.urls.len();
        let url = &request.urls[url_index];
        if attempt > 0 && url_index > 0 {
            task.emit_official_fallback();
        }
        let permit = acquire_permit(&semaphore, control).await?;
        let result =
            stream_single_once(network, url, &part, &state, request.size, control, &task).await;
        drop(permit);

        match result {
            Ok(()) => {
                let checksum = request.checksum.clone();
                let actual = hash_file(part.clone(), checksum.clone()).await?;
                if !actual.eq_ignore_ascii_case(checksum.expected_hex()) {
                    let _ = tokio::fs::remove_file(&part).await;
                    let _ = tokio::fs::remove_file(&state).await;
                    last_error = Some(CoreError::ChecksumMismatch {
                        path: request.destination.clone(),
                        expected: checksum.expected_hex().to_owned(),
                        actual,
                    });
                } else if let Some(expected) = request.size {
                    let actual_size = tokio::fs::metadata(&part).await?.len();
                    if actual_size != expected {
                        last_error = Some(CoreError::SizeMismatch {
                            path: request.destination.clone(),
                            expected,
                            actual: actual_size,
                        });
                    } else {
                        finalize_part(&part, &request.destination).await?;
                        let _ = tokio::fs::remove_file(&state).await;
                        return Ok(expected);
                    }
                } else {
                    let size = tokio::fs::metadata(&part).await?.len();
                    finalize_part(&part, &request.destination).await?;
                    let _ = tokio::fs::remove_file(&state).await;
                    return Ok(size);
                }
            }
            Err(SingleStreamFailure::ControlPaused) => {
                control.wait_active().await?;
                continue;
            }
            Err(SingleStreamFailure::ControlCancelled) => return Err(CoreError::Cancelled),
            Err(SingleStreamFailure::Failure(failure)) => {
                let should_retry = failure.retryable || request.urls.len() > 1;
                if !should_retry {
                    return Err(failure.error);
                }
                last_error = Some(failure.error);
                if attempt + 1 >= options.max_attempts {
                    break;
                }
                let delay = retry_delay(options, attempt, failure.retry_after);
                if let Some(error) = &last_error {
                    task.emit_retrying(attempt + 1, Some(error), delay);
                }
                sleep_with_control(delay, control).await?;
                continue;
            }
        }

        if attempt + 1 < options.max_attempts {
            let delay = retry_delay(options, attempt, None);
            if let Some(error) = &last_error {
                task.emit_retrying(attempt + 1, Some(error), delay);
            }
            sleep_with_control(delay, control).await?;
        }
    }

    Err(last_error.unwrap_or_else(|| CoreError::Download {
        url: request.urls[0].clone(),
        message: "single stream failed".into(),
    }))
}

enum SingleStreamFailure {
    ControlPaused,
    ControlCancelled,
    Failure(Failure),
}

impl From<CoreError> for SingleStreamFailure {
    fn from(error: CoreError) -> Self {
        Self::Failure(Failure::from_core(error))
    }
}

impl From<std::io::Error> for SingleStreamFailure {
    fn from(error: std::io::Error) -> Self {
        Self::Failure(Failure::from_core(CoreError::Io(error)))
    }
}

async fn stream_single_once(
    network: &NetworkService,
    url: &str,
    part: &Path,
    state_path: &Path,
    expected_size: Option<u64>,
    control: &DownloadControl,
    task: &TaskTracker,
) -> std::result::Result<(), SingleStreamFailure> {
    if control.is_cancelled() {
        return Err(SingleStreamFailure::ControlCancelled);
    }
    if control.is_paused() {
        return Err(SingleStreamFailure::ControlPaused);
    }
    ensure_parent(part).await?;

    let previous_state = read_state(state_path).await;
    let mut existing = tokio::fs::metadata(part)
        .await
        .map(|m| m.len())
        .unwrap_or(0);
    if let Some(expected) = expected_size {
        if existing == expected {
            task.update_absolute(existing);
            return Ok(());
        }
        if existing > expected {
            truncate_file(part).await?;
            existing = 0;
        }
    }

    let existing_validator = previous_state.as_ref().and_then(PartState::validator);
    let can_resume = existing > 0 && existing_validator.is_some();
    if existing > 0 && !can_resume {
        truncate_file(part).await?;
        existing = 0;
    }

    let mut builder = network.client().get(url);
    if existing > 0 {
        builder = builder
            .header(RANGE, format!("bytes={existing}-"))
            .header(IF_RANGE, existing_validator.as_deref().unwrap_or_default());
    }

    let response = match send_with_control(builder, control).await {
        Ok(SendOutcome::Response(response)) => response,
        Ok(SendOutcome::Paused) => return Err(SingleStreamFailure::ControlPaused),
        Ok(SendOutcome::Cancelled) => return Err(SingleStreamFailure::ControlCancelled),
        Err(error) => {
            return Err(SingleStreamFailure::Failure(Failure::from_core(
                CoreError::Http(error),
            )));
        }
    };

    let append;
    let response_total;
    let etag;
    let last_modified;

    match response.status() {
        StatusCode::PARTIAL_CONTENT => {
            let Some((start, _, total)) = response
                .headers()
                .get(CONTENT_RANGE)
                .and_then(|value| value.to_str().ok())
                .and_then(parse_content_range)
            else {
                return Err(SingleStreamFailure::Failure(Failure::non_retryable(
                    CoreError::Download {
                        url: url.to_owned(),
                        message: "206 response had no valid Content-Range".into(),
                    },
                )));
            };
            if start != existing {
                return Err(SingleStreamFailure::Failure(Failure::retryable(
                    CoreError::Download {
                        url: url.to_owned(),
                        message: format!("server resumed at {start}, expected {existing}"),
                    },
                )));
            }
            append = true;
            response_total = total;
            etag = header_string(response.headers().get(ETAG));
            last_modified = header_string(response.headers().get(LAST_MODIFIED));
        }
        StatusCode::OK => {
            truncate_file(part).await?;
            existing = 0;
            append = false;
            response_total = response
                .headers()
                .get(reqwest::header::CONTENT_LENGTH)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse::<u64>().ok())
                .or(expected_size);
            etag = header_string(response.headers().get(ETAG));
            last_modified = header_string(response.headers().get(LAST_MODIFIED));
        }
        StatusCode::RANGE_NOT_SATISFIABLE if expected_size == Some(existing) => {
            task.update_absolute(existing);
            return Ok(());
        }
        status => {
            return Err(SingleStreamFailure::Failure(
                Failure::from_response(status, response, url).await,
            ));
        }
    }

    if let Some(expected) = expected_size {
        if let Some(total) = response_total {
            if total != expected {
                return Err(SingleStreamFailure::Failure(Failure::retryable(
                    CoreError::SizeMismatch {
                        path: part.to_path_buf(),
                        expected,
                        actual: total,
                    },
                )));
            }
        }
    }

    let state = PartState {
        version: RANGE_STATE_VERSION,
        total: response_total.or(expected_size),
        etag: etag.or_else(|| previous_state.as_ref().and_then(|state| state.etag.clone())),
        last_modified: last_modified.or_else(|| {
            previous_state
                .as_ref()
                .and_then(|state| state.last_modified.clone())
        }),
        chunk_size: 0,
        chunk_count: 0,
    };
    write_state(state_path, &state).await?;

    task.update_absolute(existing);
    let mut file = if append {
        tokio::fs::OpenOptions::new()
            .append(true)
            .open(part)
            .await?
    } else {
        tokio::fs::File::create(part).await?
    };

    let mut received = 0u64;
    let mut stream = response.bytes_stream();
    let stop = control.wait_for_stop();
    tokio::pin!(stop);
    loop {
        tokio::select! {
            biased;
            signal = &mut stop => {
                file.flush().await?;
                return Err(match signal {
                    ControlSignal::Paused => SingleStreamFailure::ControlPaused,
                    ControlSignal::Cancelled => SingleStreamFailure::ControlCancelled,
                });
            }
            chunk = stream.next() => {
                let Some(chunk) = chunk else { break; };
                let bytes = chunk.map_err(|error| {
                    SingleStreamFailure::Failure(Failure::from_core(CoreError::Http(error)))
                })?;
                file.write_all(&bytes).await?;
                received += bytes.len() as u64;
                task.update_absolute(existing + received);
            }
        }
    }
    file.flush().await?;
    file.sync_all().await?;

    if let Some(expected) = expected_size {
        let actual = tokio::fs::metadata(part).await?.len();
        if actual != expected {
            return Err(SingleStreamFailure::Failure(Failure::retryable(
                CoreError::SizeMismatch {
                    path: part.to_path_buf(),
                    expected,
                    actual,
                },
            )));
        }
    }
    Ok(())
}

struct Failure {
    error: CoreError,
    retryable: bool,
    retry_after: Option<Duration>,
    is_cancelled: bool,
    is_paused: bool,
}

impl Failure {
    fn from_core(error: CoreError) -> Self {
        let retryable = matches!(
            error,
            CoreError::Http(_)
                | CoreError::Io(_)
                | CoreError::ChecksumMismatch { .. }
                | CoreError::SizeMismatch { .. }
                | CoreError::Download { .. }
        );
        Self {
            error,
            retryable,
            retry_after: None,
            is_cancelled: false,
            is_paused: false,
        }
    }

    fn retryable(error: CoreError) -> Self {
        Self {
            error,
            retryable: true,
            retry_after: None,
            is_cancelled: false,
            is_paused: false,
        }
    }

    fn non_retryable(error: CoreError) -> Self {
        Self {
            error,
            retryable: false,
            retry_after: None,
            is_cancelled: false,
            is_paused: false,
        }
    }

    async fn from_response(status: StatusCode, response: reqwest::Response, url: &str) -> Self {
        let retry_after = response
            .headers()
            .get(RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<u64>().ok())
            .map(Duration::from_secs);
        let body = response.text().await.unwrap_or_default();
        let retryable = status == StatusCode::REQUEST_TIMEOUT
            || status == StatusCode::TOO_EARLY
            || status == StatusCode::TOO_MANY_REQUESTS
            || status.is_server_error();
        Self {
            error: CoreError::HttpStatus {
                status: status.as_u16(),
                url: url.to_owned(),
                body: body.chars().take(512).collect(),
            },
            retryable,
            retry_after,
            is_cancelled: false,
            is_paused: false,
        }
    }
}

async fn acquire_permit(
    semaphore: &Arc<Semaphore>,
    control: &DownloadControl,
) -> Result<OwnedSemaphorePermit> {
    control.wait_active().await?;
    let token = control.cancellation_token();
    tokio::select! {
        permit = semaphore.clone().acquire_owned() => {
            let permit = permit.map_err(|_| CoreError::Other("download semaphore closed".into()))?;
            if control.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            Ok(permit)
        }
        _ = token.cancelled() => Err(CoreError::Cancelled),
    }
}

async fn sleep_with_control(delay: Duration, control: &DownloadControl) -> Result<()> {
    let token = control.cancellation_token();
    tokio::select! {
        _ = tokio::time::sleep(delay) => {}
        _ = token.cancelled() => return Err(CoreError::Cancelled),
    }
    control.wait_active().await
}

fn retry_delay(options: &DownloadOptions, attempt: u32, retry_after: Option<Duration>) -> Duration {
    if let Some(delay) = retry_after {
        return delay.min(Duration::from_secs(30));
    }
    let base_ms = options.retry_base_delay.as_millis() as u64;
    let max_ms = options.retry_max_delay.as_millis() as u64;
    let exponential = base_ms.saturating_mul(1u64 << attempt.min(6)).min(max_ms);
    let jitter = fastrand_u64() % (exponential / 4).max(1);
    Duration::from_millis(exponential.saturating_add(jitter).min(max_ms))
}

fn fastrand_u64() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u64(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos() as u64)
            .unwrap_or_default(),
    );
    hasher.finish()
}

async fn hash_file(path: PathBuf, checksum: Checksum) -> Result<String> {
    tokio::task::spawn_blocking(move || -> Result<String> {
        use sha1::Digest as _;
        use std::io::Read as _;
        let mut file = std::fs::File::open(&path)?;
        let mut buffer = [0u8; 128 * 1024];
        match checksum {
            Checksum::Md5(_) => {
                let mut hasher = md5::Context::new();
                loop {
                    let read = file.read(&mut buffer)?;
                    if read == 0 {
                        break;
                    }
                    hasher.consume(&buffer[..read]);
                }
                Ok(bytes_to_hex(&hasher.compute().0))
            }
            Checksum::Sha1(_) => {
                let mut hasher = sha1::Sha1::new();
                loop {
                    let read = file.read(&mut buffer)?;
                    if read == 0 {
                        break;
                    }
                    hasher.update(&buffer[..read]);
                }
                Ok(bytes_to_hex(&hasher.finalize()))
            }
            Checksum::Sha256(_) => {
                let mut hasher = sha2::Sha256::new();
                loop {
                    let read = file.read(&mut buffer)?;
                    if read == 0 {
                        break;
                    }
                    hasher.update(&buffer[..read]);
                }
                Ok(bytes_to_hex(&hasher.finalize()))
            }
            Checksum::Sha512(_) => {
                let mut hasher = sha2::Sha512::new();
                loop {
                    let read = file.read(&mut buffer)?;
                    if read == 0 {
                        break;
                    }
                    hasher.update(&buffer[..read]);
                }
                Ok(bytes_to_hex(&hasher.finalize()))
            }
        }
    })
    .await?
}

fn bytes_to_hex(bytes: &[u8]) -> String {
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut output, "{byte:02x}");
    }
    output
}

async fn assemble_chunks(part: &Path, chunk_count: u32) -> Result<bool> {
    ensure_parent(part).await?;
    let mut output = tokio::fs::File::create(part).await?;
    for index in 0..chunk_count {
        let chunk = chunk_path(part, index);
        let Ok(mut input) = tokio::fs::File::open(&chunk).await else {
            return Ok(false);
        };
        let mut buffer = vec![0u8; 256 * 1024];
        loop {
            let read = input.read(&mut buffer).await?;
            if read == 0 {
                break;
            }
            output.write_all(&buffer[..read]).await?;
        }
    }
    output.flush().await?;
    output.sync_all().await?;
    Ok(true)
}

async fn finalize_part(part: &Path, destination: &Path) -> Result<()> {
    ensure_parent(destination).await?;
    if tokio::fs::try_exists(destination).await.unwrap_or(false) {
        tokio::fs::remove_file(destination).await?;
    }
    tokio::fs::rename(part, destination).await?;
    Ok(())
}

async fn cleanup_split_files(part: &Path) {
    let _ = tokio::fs::remove_file(part).await;
    let state_path = state_path(part);
    let count = read_state(&state_path)
        .await
        .map(|state| state.chunk_count)
        .unwrap_or(0);
    let _ = tokio::fs::remove_file(&state_path).await;
    for index in 0..count.max(8) {
        let _ = tokio::fs::remove_file(chunk_path(part, index)).await;
    }
}

async fn truncate_file(path: &Path) -> Result<()> {
    ensure_parent(path).await?;
    tokio::fs::File::create(path).await?.sync_all().await?;
    Ok(())
}

async fn ensure_parent(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    Ok(())
}

fn part_path(destination: &Path) -> PathBuf {
    let mut name = destination.as_os_str().to_os_string();
    name.push(".part");
    PathBuf::from(name)
}

fn state_path(part: &Path) -> PathBuf {
    let mut name = part.as_os_str().to_os_string();
    name.push(".json");
    PathBuf::from(name)
}

fn chunk_path(part: &Path, index: u32) -> PathBuf {
    let mut name = part.as_os_str().to_os_string();
    name.push(format!(".chunk-{index:02}"));
    PathBuf::from(name)
}

fn chunk_length(total: u64, chunk_size: u64, chunk_count: u32, index: u32) -> u64 {
    if index + 1 == chunk_count {
        total.saturating_sub(u64::from(index) * chunk_size)
    } else {
        chunk_size.min(total.saturating_sub(u64::from(index) * chunk_size))
    }
}

fn div_ceil(value: u64, divisor: u64) -> u64 {
    value.saturating_add(divisor - 1) / divisor
}

async fn read_state(path: &Path) -> Option<PartState> {
    let bytes = tokio::fs::read(path).await.ok()?;
    serde_json::from_slice(&bytes).ok()
}

async fn write_state(path: &Path, state: &PartState) -> Result<()> {
    let bytes = serde_json::to_vec(state)?;
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || launcher_platform::write_atomic(&path, &bytes))
        .await?
        .map_err(launcher_platform::PlatformError::from)?;
    Ok(())
}

fn header_string(value: Option<&reqwest::header::HeaderValue>) -> Option<String> {
    value
        .and_then(|value| value.to_str().ok())
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn strong_validator(etag: Option<&str>, last_modified: Option<&str>) -> Option<String> {
    if let Some(etag) = etag {
        if !etag.starts_with("W/") {
            return Some(etag.to_owned());
        }
    }
    last_modified.map(ToOwned::to_owned)
}

fn parse_content_range(value: &str) -> Option<(u64, u64, Option<u64>)> {
    let value = value.trim().strip_prefix("bytes ")?;
    let (range, total) = value.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let start = start.parse().ok()?;
    let end = end.parse().ok()?;
    let total = if total == "*" {
        None
    } else {
        Some(total.parse().ok()?)
    };
    Some((start, end, total))
}

struct OverallTracker {
    total_files: usize,
    completed_files: AtomicUsize,
    bytes_total: u64,
    bytes_downloaded: AtomicU64,
    started: Instant,
    events: Option<mpsc::UnboundedSender<DownloadEvent>>,
}

impl OverallTracker {
    fn new(
        total_files: usize,
        bytes_total: u64,
        events: Option<mpsc::UnboundedSender<DownloadEvent>>,
    ) -> Self {
        Self {
            total_files,
            completed_files: AtomicUsize::new(0),
            bytes_total,
            bytes_downloaded: AtomicU64::new(0),
            started: Instant::now(),
            events,
        }
    }

    fn add_bytes(&self, delta: u64) {
        if delta > 0 {
            self.bytes_downloaded.fetch_add(delta, Ordering::Relaxed);
        }
    }

    fn complete_file(&self, _reused: bool) {
        self.completed_files.fetch_add(1, Ordering::Relaxed);
        self.emit_overall();
    }

    fn snapshot(&self) -> DownloadProgress {
        let elapsed = self.started.elapsed().as_secs_f64().max(0.001);
        let downloaded = self.bytes_downloaded.load(Ordering::Relaxed);
        DownloadProgress {
            completed_files: self.completed_files.load(Ordering::Relaxed),
            total_files: self.total_files,
            bytes_downloaded: downloaded,
            bytes_total: self.bytes_total.max(downloaded),
            speed_bps: (downloaded as f64 / elapsed) as u64,
        }
    }

    fn emit_overall(&self) {
        if let Some(sender) = &self.events {
            let _ = sender.send(DownloadEvent::Overall(self.snapshot()));
        }
    }
}

struct TaskTracker {
    request: DownloadRequest,
    current: AtomicU64,
    last_emit_ms: AtomicU64,
    overall: Arc<OverallTracker>,
}

impl TaskTracker {
    fn new(request: DownloadRequest, overall: Arc<OverallTracker>) -> Self {
        Self {
            request,
            current: AtomicU64::new(0),
            last_emit_ms: AtomicU64::new(0),
            overall,
        }
    }

    fn update_absolute(&self, value: u64) {
        let mut previous = self.current.load(Ordering::Relaxed);
        while value > previous {
            match self.current.compare_exchange_weak(
                previous,
                value,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    self.overall.add_bytes(value - previous);
                    self.emit_progress_throttled();
                    return;
                }
                Err(actual) => previous = actual,
            }
        }
    }

    fn add_bytes(&self, delta: u64) {
        if delta > 0 {
            self.current.fetch_add(delta, Ordering::Relaxed);
            self.overall.add_bytes(delta);
            self.emit_progress_throttled();
        }
    }

    fn emit_started(&self) {
        if let Some(sender) = &self.overall.events {
            let _ = sender.send(DownloadEvent::TaskStarted {
                id: self.request.id.clone(),
            });
        }
    }

    fn emit_completed(&self, reused: bool) {
        if let Some(sender) = &self.overall.events {
            let _ = sender.send(DownloadEvent::TaskCompleted {
                id: self.request.id.clone(),
                reused,
            });
        }
    }

    fn emit_official_fallback(&self) {
        if let Some(sender) = &self.overall.events {
            let _ = sender.send(DownloadEvent::OfficialFallback {
                id: self.request.id.clone(),
            });
        }
    }
    fn emit_retrying(&self, attempt: u32, error: Option<&CoreError>, delay: Duration) {
        if let Some(sender) = &self.overall.events {
            let _ = sender.send(DownloadEvent::TaskRetrying {
                id: self.request.id.clone(),
                attempt,
                message: error.map(ToString::to_string).unwrap_or_default(),
                delay_ms: delay.as_millis() as u64,
            });
        }
    }

    fn emit_progress_throttled(&self) {
        let now = self.overall.started.elapsed().as_millis() as u64;
        let last = self.last_emit_ms.load(Ordering::Relaxed);
        if now.saturating_sub(last) < PROGRESS_INTERVAL_MS {
            return;
        }
        if self
            .last_emit_ms
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
        {
            return;
        }
        let downloaded = self.current.load(Ordering::Relaxed);
        let snapshot = self.overall.snapshot();
        if let Some(sender) = &self.overall.events {
            let _ = sender.send(DownloadEvent::TaskProgress {
                id: self.request.id.clone(),
                downloaded,
                total: self.request.size,
                speed_bps: snapshot.speed_bps,
            });
        }
        self.overall.emit_overall();
    }
}
