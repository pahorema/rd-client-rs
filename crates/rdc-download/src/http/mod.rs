//! The internal multi-connection HTTP engine.
//!
//! A download first probes the link with a `Range: bytes=0-0` request (following redirects)
//! to learn the file size and whether the server serves byte ranges. It then writes into
//! `<file>.download`, split into chunks fetched over up to
//! [`InternalConfig::parallel_connections`] connections, and on success flushes it to disk and
//! renames it to `<file>`, replacing an existing file.
//!
//! # Continuing an interrupted download
//!
//! When the server serves ranges of a file of known size, checkpoints are saved in the partial
//! file while it is written, never counting data that was not flushed to disk. The partial file
//! outlives a crash, [`detach`](DownloadEngine::detach) and failures that say nothing about the
//! data in it (the server or the network failed, or refused the link). The next download to the
//! same file continues it if the size and the strong `ETag` are the same and the last bytes
//! written match what the server sends for them; without a strong `ETag` the `Last-Modified`
//! and the link must be the same too. Otherwise it starts over. Cancelling and other failures
//! remove the partial file.
//!
//! The partial file is locked while a download uses it, and only that download removes it or
//! moves it into place; a second download to the same file fails.
//!
//! # Failures
//!
//! Each read waits at most the configured timeout. When the server serves ranges, a chunk that
//! fails with a passing error resumes from where it stopped, up to five times in a row that
//! bring less than 1 MiB each, after a random exponential backoff of at most 10 s (or the
//! server's `Retry-After`, up to a minute); its read timeout grows after each retry. A chunk that keeps failing while
//! others advance waits for one of their connections instead, as some servers limit those. A
//! multi-connection download that fails before any byte arrived is retried once over a single
//! connection. When the address behind a redirect refuses a request, the link is followed again.
//!
//! Ranged requests carry the validator as `If-Range`, and their answers must start at the
//! requested offset of a file of the probed size: a file that changed on the server or a range
//! served from the wrong place fails the download instead of corrupting it.
//!
//! # Progress
//!
//! Progress reports bytes received, the expected size (`0` while unknown) and the speed averaged
//! over the last two seconds; a continued download starts at the bytes it already has. An
//! optional speed limit is shared by all connections of a download. Pausing stops reading;
//! connections are closed and reopened at the right offset on resume when the server serves
//! ranges, otherwise they are kept open.

mod checkpoint;
mod config;
mod connection;
mod error;
mod partial;
mod plan;
mod probe;
mod rate;
mod transfer;
mod writer;

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use reqwest::Url;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

pub use self::config::InternalConfig;
use self::connection::Context;
use self::error::TransferError;
use self::partial::{Partial, partial_path};
use self::rate::SpeedMeter;
use crate::engine::{
    CANCELLED_MESSAGE, Completion, CompletionSender, DownloadEngine, Outcome, Progress,
    STOPPED_UNEXPECTEDLY_MESSAGE, StartError, completion_channel,
};

/// How often progress is published while a download runs.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(250);
/// How long [`detach`](DownloadEngine::detach) waits for a last checkpoint. The process is about
/// to exit; on a disk this slow the checkpoint before it has to do.
const DETACH_LIMIT: Duration = Duration::from_secs(2);

/// Nobody asked the download to stop.
const RUNNING: u8 = 0;
/// The download was asked to stop and keep what a later run can continue.
const DETACHED: u8 = 1;
/// The download was asked to stop and remove its partial file. The highest request wins.
const CANCELLED: u8 = 2;

/// Downloads one HTTP(S) link to a local file with the internal engine.
///
/// [`start`](DownloadEngine::start) returns a random UUID as remote id and runs the transfer
/// in the background on the current Tokio runtime. Cancelling completes the download with
/// [`CANCELLED_MESSAGE`] after the partial file was removed; so does detaching, but it keeps a
/// partial file that the next download to the same path can continue.
pub struct HttpDownload {
    shared: Arc<Shared>,
}

/// Leaves out the link, which usually carries an access token.
impl fmt::Debug for HttpDownload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpDownload")
            .field("file_path", &self.shared.file_path)
            .field("progress", &*self.shared.progress.borrow())
            .field("outcome", &self.completion().outcome())
            .finish_non_exhaustive()
    }
}

struct Shared {
    url: String,
    file_path: PathBuf,
    expected_size: Option<u64>,
    config: watch::Receiver<InternalConfig>,
    progress: watch::Sender<Progress>,
    /// Bytes an earlier run had downloaded; set before progress counts them.
    resumed: AtomicU64,
    completion: CompletionSender,
    cancel: CancellationToken,
    /// What to do with the partial file once cancelled.
    stop: AtomicU8,
    /// Whether the download ended and left its partial file behind.
    left_partial: AtomicBool,
    paused: watch::Sender<bool>,
    started: AtomicBool,
}

impl HttpDownload {
    /// Prepares a download of `url` to `file_path` using the live `config`.
    pub fn new(
        url: impl Into<String>,
        file_path: impl Into<PathBuf>,
        config: watch::Receiver<InternalConfig>,
    ) -> Self {
        Self::with_expected_size(url, file_path, config, None)
    }

    /// Check the provider's expected size before publishing a replacement file.
    pub fn with_expected_size(
        url: impl Into<String>,
        file_path: impl Into<PathBuf>,
        config: watch::Receiver<InternalConfig>,
        expected_size: Option<u64>,
    ) -> Self {
        let (completion, _) = completion_channel();
        Self {
            shared: Arc::new(Shared {
                url: url.into(),
                file_path: file_path.into(),
                expected_size,
                config,
                progress: watch::Sender::new(Progress::default()),
                resumed: AtomicU64::new(0),
                completion,
                cancel: CancellationToken::new(),
                stop: AtomicU8::new(RUNNING),
                left_partial: AtomicBool::new(false),
                paused: watch::Sender::new(false),
                started: AtomicBool::new(false),
            }),
        }
    }

    fn fail_start(&self, message: String) -> StartError {
        self.shared.completion.complete(Err(message.clone()));
        StartError::new(message)
    }

    /// Stops the transfer as `request` says and waits for its end.
    async fn stop(&self, request: u8) {
        self.shared.stop.fetch_max(request, Ordering::SeqCst);
        self.shared.cancel.cancel();
        if !self.shared.started.load(Ordering::SeqCst) {
            self.shared
                .completion
                .complete(Err(CANCELLED_MESSAGE.to_owned()));
        }
        self.completion().wait().await.ok();
    }
}

#[async_trait]
impl DownloadEngine for HttpDownload {
    async fn start(&self) -> Result<String, StartError> {
        if self.shared.started.swap(true, Ordering::SeqCst) {
            return Err(StartError::new("The download was already started"));
        }
        if self.shared.cancel.is_cancelled() {
            return Err(self.fail_start(CANCELLED_MESSAGE.to_owned()));
        }
        let url = match Url::parse(self.shared.url.trim()) {
            Ok(url) if matches!(url.scheme(), "http" | "https") => url,
            _ => return Err(self.fail_start("Invalid download link".to_owned())),
        };
        let task = tokio::spawn(run(Arc::clone(&self.shared), url));
        let shared = Arc::clone(&self.shared);
        tokio::spawn(async move {
            if let Err(error) = task.await {
                tracing::error!(
                    "The download of {} stopped unexpectedly: {error}",
                    shared.file_path.display()
                );
                shared
                    .completion
                    .complete(Err(STOPPED_UNEXPECTEDLY_MESSAGE.to_owned()));
            }
        });
        Ok(uuid::Uuid::new_v4().to_string())
    }

    fn progress(&self) -> watch::Receiver<Progress> {
        self.shared.progress.subscribe()
    }

    fn resumed_bytes(&self) -> u64 {
        self.shared.resumed.load(Ordering::SeqCst)
    }

    fn completion(&self) -> Completion {
        self.shared.completion.subscribe()
    }

    /// Stops the download and returns once its partial file was removed, also when it had
    /// failed or was detached before.
    async fn cancel(&self) {
        self.stop(CANCELLED).await;
        if !self.shared.left_partial.swap(false, Ordering::SeqCst) {
            return;
        }
        // A download started since then may be continuing the file; claiming it fails then.
        if let Ok(partial) = Partial::claim(&partial_path(&self.shared.file_path)).await {
            Arc::new(partial).release(false).await;
        }
    }

    /// Stops the download but keeps its partial file if a later run can continue it.
    async fn detach(&self) {
        self.stop(DETACHED).await;
    }

    async fn pause(&self) {
        self.shared.paused.send_replace(true);
    }

    async fn resume(&self) {
        self.shared.paused.send_replace(false);
    }
}

/// Runs the whole download and reports its outcome.
async fn run(shared: Arc<Shared>, url: Url) {
    let context = Arc::new(Context::new(
        shared.config.clone(),
        shared.cancel.clone(),
        shared.paused.subscribe(),
    ));
    let mut partial = None;
    let outcome: Outcome = match download(&context, &shared, &url, &mut partial).await {
        Ok(total) => {
            shared.progress.send_replace(Progress {
                bytes_done: total,
                bytes_total: total,
                speed: 0,
            });
            tracing::debug!("Downloaded {}", shared.file_path.display());
            Ok(())
        }
        Err(error) => {
            if let Some(partial) = partial {
                let left = release(&partial, shared.stop.load(Ordering::SeqCst), &error).await;
                shared.left_partial.store(left, Ordering::SeqCst);
            }
            shared.progress.send_modify(|progress| progress.speed = 0);
            let error = if shared.cancel.is_cancelled() {
                TransferError::Cancelled
            } else {
                error
            };
            tracing::debug!("Download of {} failed: {error}", shared.file_path.display());
            Err(error.to_string())
        }
    };
    shared.completion.complete(outcome);
}

/// Keeps or removes the partial file of a download that ended with `error`, or that was
/// stopped as `stop` says. Returns whether the file was kept.
async fn release(partial: &Arc<Partial>, stop: u8, error: &TransferError) -> bool {
    if stop == CANCELLED || !error.spares_data() {
        return partial.release(false).await;
    }
    let kept = partial.release(true);
    if stop == DETACHED {
        return tokio::time::timeout(DETACH_LIMIT, kept)
            .await
            .unwrap_or(true);
    }
    kept.await
}

/// Fetches the file while publishing progress and moves it into place; returns its size.
///
/// `slot` holds the partial file once it was claimed, for the caller to release when the
/// download fails. It is claimed before the server is asked anything: a second download to the
/// same file fails at once instead of finding out after the first one wrote to it.
async fn download(
    context: &Arc<Context>,
    shared: &Shared,
    url: &Url,
    slot: &mut Option<Arc<Partial>>,
) -> Result<u64, TransferError> {
    let claimed = Partial::claim(&partial_path(&shared.file_path)).await?;
    let partial = slot.insert(Arc::new(claimed));
    let remote = probe::probe(context, url).await?;
    if let (Some(expected), Some(actual)) = (shared.expected_size, remote.size) {
        crate::verify::check_size(actual, expected)?;
    }
    if !transfer::can_continue(context, &remote, partial).await? {
        let chunk_count = context.config().effective_chunk_count();
        *partial = Arc::new(partial.start_over(&remote, chunk_count).await?);
    }
    let resumed = partial.received();
    context.set_received(resumed);
    shared.resumed.store(resumed, Ordering::SeqCst);
    tracing::debug!(
        "Downloading {} ({:?} bytes, {resumed} present, ranges: {}) in {} chunk(s)",
        shared.file_path.display(),
        remote.size,
        remote.supports_ranges,
        partial.chunks().len()
    );
    let progress = &shared.progress;
    let total = remote.size.unwrap_or(0);
    progress.send_replace(Progress {
        bytes_done: resumed,
        bytes_total: total,
        speed: 0,
    });
    let size = {
        let fetch = transfer::fetch_file(context, &remote, partial);
        tokio::pin!(fetch);
        let mut meter = SpeedMeter::new();
        let mut ticker = tokio::time::interval(PROGRESS_INTERVAL);
        loop {
            tokio::select! {
                result = &mut fetch => break result?,
                _ = ticker.tick() => {
                    let done = context.received();
                    progress.send_replace(Progress {
                        bytes_done: done,
                        bytes_total: total,
                        speed: meter.record(Instant::now(), done),
                    });
                }
            }
        }
    };
    if context.cancel.is_cancelled() {
        return Err(TransferError::Cancelled);
    }
    if let Some(expected) = shared.expected_size {
        crate::verify::check_size(size, expected)?;
    }
    partial.move_into_place(&shared.file_path).await?;
    Ok(size)
}
