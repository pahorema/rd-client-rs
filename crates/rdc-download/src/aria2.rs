//! The aria2 engine: hands a download to an aria2 daemon and follows it over JSON-RPC.

use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use rdc_aria2::{AddUriOptions, Client, DownloadState, DownloadStatus, Error};
use tokio::sync::watch;
use tokio::time::Instant;

use crate::engine::{Completion, DownloadEngine, Progress, StartError};
use crate::remote::{
    Halt, Link, Look, Polled, START_LIMIT, Signals, Timing, remote_parent, remote_path,
    spawn_polling, wait_for_file, without_user_info,
};

/// Timeout of each aria2 request.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// Transport retries of each aria2 request.
const TRANSPORT_RETRIES: u32 = 1;
/// Retries of the add-and-verify sequence before the start fails.
const START_RETRIES: u32 = 5;
/// Retries of the sequence while aria2 cannot be reached, to outlast its restart.
const UNREACHABLE_RETRIES: u32 = 10;

/// Where the aria2 daemon is and where it saves files.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Aria2Config {
    /// JSON-RPC URL, ending with `/jsonrpc`.
    pub url: String,
    /// RPC secret; blank means aria2 runs without one.
    pub secret: Option<String>,
    /// Root folder on the aria2 host; blank means aria2 sees the same paths as rd-client.
    /// In that case the native local directory is preserved, including Windows separators.
    pub download_path: Option<String>,
}

impl fmt::Debug for Aria2Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Aria2Config")
            .field("url", &without_user_info(&self.url))
            .field("secret", &self.secret.as_ref().map(|_| "<redacted>"))
            .field("download_path", &self.download_path)
            .finish()
    }
}

/// What to download and where.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Aria2Request {
    /// Link aria2 downloads.
    pub url: String,
    /// Local path of the finished file; only checked for existence, never written.
    pub file_path: PathBuf,
    /// Path of the file below the download folder (`<torrent>/<sub dirs>/<file>`).
    pub relative_path: String,
    /// Category folder between the root and the relative path.
    pub category: Option<String>,
    /// GID of an earlier start; an aria2 download with this GID is adopted.
    pub gid: Option<String>,
}

impl fmt::Debug for Aria2Request {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Aria2Request")
            .field("url", &Link(&self.url))
            .field("file_path", &self.file_path)
            .field("relative_path", &self.relative_path)
            .field("category", &self.category)
            .field("gid", &self.gid)
            .finish()
    }
}

/// Downloads a file with aria2.
///
/// [`start`](DownloadEngine::start) adopts the download of [`Aria2Request::gid`] when aria2
/// still knows it. Otherwise it looks the link up in aria2 before every add: a link aria2
/// already downloads is refused, unless an earlier start or attempt of this download may have
/// added it, in which case that download is adopted. Downloads that were removed before their
/// last byte do not count in either case. The add-and-verify sequence is tried up to six times,
/// or eleven times while aria2 cannot be reached, but not again after a minute or when aria2
/// refuses the RPC secret. A start that fails or is cancelled removes what it added. It returns
/// the GID.
///
/// The engine then asks aria2 about the download every second (less often while aria2 does not
/// answer): an error removes it and fails, a download removed before its last byte fails, a
/// completed download (or one removed after its last byte) succeeds as soon as the local
/// file exists (looked for ten times, about 45 s) and is then removed from aria2, and an
/// unknown GID fails.
/// Pausing and resuming pause and unpause the aria2 download; cancelling removes it, detaching
/// leaves it running for a later start to adopt.
#[derive(Debug)]
pub struct Aria2Download {
    shared: Arc<Shared>,
}

#[derive(Debug)]
struct Shared {
    request: Aria2Request,
    config: Aria2Config,
    remote_path: String,
    timing: Timing,
    signals: Signals,
    gid: Mutex<Option<String>>,
    /// Set by the start.
    client: OnceLock<Client>,
}

/// What a start knows about the download aria2 may hold for it.
#[derive(Debug)]
struct Claim {
    /// GID of the download, once known.
    gid: Option<String>,
    /// Whether an earlier start or attempt may have added the link, so that a download of it
    /// is this one's.
    ours: bool,
    /// Whether this start asked aria2 to add the link.
    sent: bool,
}

impl Aria2Download {
    /// Prepares the download described by `request` on the aria2 daemon of `config`.
    pub fn new(request: Aria2Request, config: Aria2Config) -> Self {
        let remote_path = match config.download_path.as_deref() {
            Some(root) if !root.trim().is_empty() => {
                remote_path(root, request.category.as_deref(), &request.relative_path)
            }
            _ => request.file_path.to_string_lossy().into_owned(),
        };
        Self {
            shared: Arc::new(Shared {
                request,
                config,
                remote_path,
                timing: Timing::default(),
                signals: Signals::new(),
                gid: Mutex::new(None),
                client: OnceLock::new(),
            }),
        }
    }

    /// Replaces the wait between two looks at aria2 (one second by default).
    #[must_use]
    pub fn with_poll_interval(mut self, interval: Duration) -> Self {
        self.shared_mut().timing.poll_interval = interval;
        self
    }

    /// Replaces the wait unit of the retry loops (one second by default): retry `n` of the
    /// start and check `n` for the local file wait `n` units.
    #[must_use]
    pub fn with_retry_step(mut self, step: Duration) -> Self {
        self.shared_mut().timing.retry_step = step;
        self
    }

    fn shared_mut(&mut self) -> &mut Shared {
        Arc::get_mut(&mut self.shared).expect("configured before it is shared")
    }
}

impl Shared {
    fn connect(&self) -> Result<Client, Error> {
        let mut builder = Client::builder(self.config.url.clone())
            .timeout(REQUEST_TIMEOUT)
            .retry_count(TRANSPORT_RETRIES)
            .retry_delay(self.timing.retry_step);
        if let Some(secret) = &self.config.secret {
            builder = builder.secret(secret.clone());
        }
        builder.build()
    }

    fn gid(&self) -> Option<String> {
        self.gid.lock().expect("gid lock poisoned").clone()
    }

    async fn start(&self) -> Result<String, StartError> {
        let fail = |message: String| self.signals.fail(message);
        let client = self.connect().map_err(|error| fail(error.to_string()))?;
        let client = self.client.get_or_init(|| client);
        let file_path = &self.request.file_path;
        let dir = if self
            .config
            .download_path
            .as_deref()
            .is_some_and(|root| !root.trim().is_empty())
        {
            remote_parent(&self.remote_path).map(std::borrow::Cow::Borrowed)
        } else {
            file_path.parent().map(|parent| parent.to_string_lossy())
        };
        let Some(dir) = dir else {
            return Err(fail(format!("Invalid file path {}", file_path.display())));
        };
        let options = AddUriOptions {
            dir: Some(dir.into_owned()),
            out: file_path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned()),
        };
        tracing::debug!(
            "Starting aria2 download of {} to {} (on aria2 {})",
            Link(&self.request.url),
            file_path.display(),
            self.remote_path
        );
        let gid = self
            .request
            .gid
            .clone()
            .filter(|gid| !gid.trim().is_empty());
        let mut claim = Claim {
            ours: gid.is_some(),
            gid,
            sent: false,
        };
        let halt = match self.add_with_retries(client, &mut claim, &options).await {
            Ok(gid) => {
                *self.gid.lock().expect("gid lock poisoned") = Some(gid.clone());
                if !self.signals.cancel.is_cancelled() {
                    return Ok(gid);
                }
                Halt::Stopped
            }
            Err(halt) => halt,
        };
        // A failure keeps the download of an earlier start, which a later one can still adopt.
        if claim.sent || matches!(halt, Halt::Stopped) {
            self.withdraw(client, claim).await;
        }
        Err(self.signals.halted(halt))
    }

    async fn add_with_retries(
        &self,
        client: &Client,
        claim: &mut Claim,
        options: &AddUriOptions,
    ) -> Result<String, Halt> {
        let started = Instant::now();
        let mut retry = 0;
        loop {
            let error = match self.add_or_adopt(client, claim, options).await? {
                Ok(gid) => return Ok(gid),
                Err(error) => error,
            };
            let retries = if matches!(error, Error::Transport(_)) {
                UNREACHABLE_RETRIES
            } else {
                START_RETRIES
            };
            if retry >= retries || error.is_unauthorized() || started.elapsed() >= START_LIMIT {
                return Err(Halt::Failed(error.to_string()));
            }
            tracing::debug!("Error starting aria2 download: {error}, retry {retry}");
            self.signals
                .sleep(self.timing.retry_step.saturating_mul(retry))
                .await?;
            retry += 1;
        }
    }

    /// One attempt to get a verified download; its failure may be retried.
    ///
    /// Adopts the claimed GID when aria2 knows it. Otherwise looks the link up: a download of
    /// it is adopted when it is ours and refused when not; only a link aria2 does not hold is
    /// added, and the new download is verified.
    ///
    /// Looking up before every add matters because a failed attempt may have added the
    /// download without returning its GID (a lost `addUri` response).
    async fn add_or_adopt(
        &self,
        client: &Client,
        claim: &mut Claim,
        options: &AddUriOptions,
    ) -> Result<Result<String, Error>, Halt> {
        let signals = &self.signals;
        let url = self.request.url.as_str();
        if let Some(gid) = &claim.gid {
            match signals.unless_stopped(client.tell_status(gid)).await? {
                Ok(status) if !is_abandoned(&status) => return Ok(Ok(gid.clone())),
                Ok(_) => tracing::debug!("aria2 download {gid} was removed, adding it again"),
                Err(error @ Error::Rpc { .. }) if !error.is_unauthorized() => {
                    tracing::debug!("aria2 does not know the download {gid}: {error}");
                }
                // Whether aria2 still has it is unknown; adding it now could be a duplicate.
                Err(error) => return Ok(Err(error)),
            }
            claim.gid = None;
        }
        let downloads = match signals.unless_stopped(client.tell_all()).await? {
            Ok(downloads) => downloads,
            Err(error) => return Ok(Err(error)),
        };
        if let Some(existing) = find_download(downloads, url) {
            if !claim.ours {
                return Err(Halt::Failed(format!(
                    "The download link {url} has already been added to Aria2"
                )));
            }
            tracing::debug!("Adopting aria2 download {} of {}", existing.gid, Link(url));
            return Ok(Ok(claim.gid.insert(existing.gid).clone()));
        }
        // Set before sending: aria2 may add the link even when the response is lost.
        claim.ours = true;
        claim.sent = true;
        let gid = match client.add_uri(&[url], options).await {
            Ok(gid) => claim.gid.insert(gid).clone(),
            Err(error) => return Ok(Err(error)),
        };
        tracing::debug!("Added {} to aria2 as {gid}", Link(url));
        let verified = signals.unless_stopped(client.tell_status(&gid)).await?;
        Ok(verified.map(|_| gid))
    }

    /// Removes the download of a start that ended without one, looking the link up when its
    /// GID is unknown; a detached transfer leaves it in place.
    async fn withdraw(&self, client: &Client, claim: Claim) {
        if self.signals.is_detached() {
            return;
        }
        let gid = match claim.gid {
            Some(gid) => Some(gid),
            None if claim.ours => match client.tell_all().await {
                Ok(downloads) => {
                    find_download(downloads, &self.request.url).map(|download| download.gid)
                }
                Err(error) => {
                    tracing::debug!("Unable to look for a leftover aria2 download: {error}");
                    None
                }
            },
            None => None,
        };
        if let Some(gid) = gid {
            remove_from_aria2(client, &gid).await;
        }
    }

    /// Removes the download from aria2; a detached transfer leaves it in place.
    async fn remove(&self) {
        if self.signals.is_detached() {
            return;
        }
        if let (Some(gid), Some(client)) = (self.gid(), self.client.get()) {
            remove_from_aria2(client, &gid).await;
        }
    }

    fn report(&self, status: &DownloadStatus) {
        self.signals.report(Progress {
            bytes_done: status.completed_length,
            bytes_total: status.total_length,
            speed: status.download_speed,
        });
    }
}

/// Whether the download was removed before its last byte. aria2 keeps such downloads in its
/// list, and their partial files on disk.
fn is_abandoned(status: &DownloadStatus) -> bool {
    status.status == DownloadState::Removed
        && (status.total_length == 0 || status.completed_length != status.total_length)
}

/// The download aria2 holds of `url`, if any.
fn find_download(downloads: Vec<DownloadStatus>, url: &str) -> Option<DownloadStatus> {
    downloads
        .into_iter()
        .find(|download| download.has_uri(url) && !is_abandoned(download))
}

/// Removes the download `gid` and its result from aria2, ignoring failures.
async fn remove_from_aria2(client: &Client, gid: &str) {
    if let Err(error) = client.force_remove(gid).await {
        tracing::debug!("Ignoring failed aria2 removal of {gid}: {error}");
        if matches!(error, Error::Transport(_)) {
            // aria2 cannot be reached; the second request would only take as long again.
            return;
        }
    }
    if let Err(error) = client.remove_download_result(gid).await {
        tracing::debug!("Ignoring failed aria2 result removal of {gid}: {error}");
    }
}

#[async_trait]
impl Polled for Shared {
    fn signals(&self) -> &Signals {
        &self.signals
    }

    async fn poll(&self) -> Look {
        let (Some(gid), Some(client)) = (self.gid(), self.client.get()) else {
            return Look::Running;
        };
        let status = match client.tell_status(&gid).await {
            Ok(status) => status,
            Err(error) if error.is_unauthorized() => return Look::Ended(Err(error.to_string())),
            Err(Error::Rpc { .. }) => {
                return Look::Ended(Err("Download was not found in Aria2".to_owned()));
            }
            Err(error) => {
                return Look::Unanswered(format!(
                    "Unable to get the aria2 status of {gid}: {error}"
                ));
            }
        };
        let message = status.error_message.as_deref().unwrap_or_default();
        if !message.trim().is_empty() || status.status == DownloadState::Error {
            self.remove().await;
            let code = status.error_code.as_deref().unwrap_or_default();
            return Look::Ended(Err(format!("{code}: {message}")));
        }
        self.report(&status);
        if is_abandoned(&status) {
            self.remove().await;
            return Look::Ended(Err(format!(
                "Download was removed from Aria2 after {} of {} bytes",
                status.completed_length, status.total_length
            )));
        }
        if !matches!(
            status.status,
            DownloadState::Complete | DownloadState::Removed
        ) {
            return Look::Running;
        }
        tracing::debug!("aria2 download {gid} finished");
        let file_path = &self.request.file_path;
        let found = wait_for_file(file_path, self.timing.retry_step).await;
        // Only now: until the outcome is known, a restarted rd-client must find the download.
        self.remove().await;
        Look::Ended(if found {
            Ok(())
        } else {
            Err(format!(
                "File not found at {} (on aria2 {})",
                file_path.display(),
                self.remote_path
            ))
        })
    }
}

#[async_trait]
impl DownloadEngine for Aria2Download {
    async fn start(&self) -> Result<String, StartError> {
        self.shared.signals.begin()?;
        let gid = self.shared.start().await?;
        spawn_polling(Arc::clone(&self.shared), self.shared.timing.poll_interval);
        Ok(gid)
    }

    fn progress(&self) -> watch::Receiver<Progress> {
        self.shared.signals.progress.subscribe()
    }

    fn completion(&self) -> Completion {
        self.shared.signals.completion.subscribe()
    }

    /// Stops following the download and removes it from aria2.
    async fn cancel(&self) {
        self.shared.signals.cancel();
        self.shared.remove().await;
    }

    /// Stops following the download and leaves it running in aria2.
    async fn detach(&self) {
        self.shared.signals.detach();
    }

    async fn pause(&self) {
        let (Some(gid), Some(client)) = (self.shared.gid(), self.shared.client.get()) else {
            return;
        };
        if let Err(error) = client.pause(&gid).await {
            tracing::debug!("Ignoring failed aria2 pause of {gid}: {error}");
        }
    }

    async fn resume(&self) {
        let (Some(gid), Some(client)) = (self.shared.gid(), self.shared.client.get()) else {
            return;
        };
        if let Err(error) = client.unpause(&gid).await {
            tracing::debug!("Ignoring failed aria2 unpause of {gid}: {error}");
        }
    }
}
