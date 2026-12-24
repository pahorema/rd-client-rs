//! Pieces shared by the engines that drive a remote downloader (aria2, Download Station).

use std::fmt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::engine::{
    CANCELLED_MESSAGE, CompletionSender, DETACHED_MESSAGE, Outcome, Progress,
    STOPPED_UNEXPECTEDLY_MESSAGE, StartError, completion_channel,
};

/// How often a remote engine asks its backend about the transfer.
const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(1);
/// Default wait unit between retries; retry `n` waits `n` units.
const DEFAULT_RETRY_STEP: Duration = Duration::from_secs(1);
/// How often the local file is looked for after the backend reported completion.
const FILE_CHECKS: u32 = 10;
/// Longest wait between two looks at a backend that does not answer, unless the poll interval
/// is longer.
const MAX_UNANSWERED_WAIT: Duration = Duration::from_secs(15);

/// After how long a start that keeps failing makes no further attempt; the caller waits for
/// it, so an unreachable backend must not hold it for long.
pub(crate) const START_LIMIT: Duration = Duration::from_secs(60);

/// Timing of a remote engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Timing {
    /// Wait between two looks at the backend.
    pub(crate) poll_interval: Duration,
    /// Wait unit of the retry loops: retry `n` waits `n` units.
    pub(crate) retry_step: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            poll_interval: DEFAULT_POLL_INTERVAL,
            retry_step: DEFAULT_RETRY_STEP,
        }
    }
}

/// Why a start ended without a job.
#[derive(Debug)]
pub(crate) enum Halt {
    /// The transfer was cancelled or detached.
    Stopped,
    /// It failed for good with this user-visible message.
    Failed(String),
}

/// Progress, outcome and cancellation of one remote transfer.
#[derive(Debug)]
pub(crate) struct Signals {
    pub(crate) progress: watch::Sender<Progress>,
    pub(crate) completion: CompletionSender,
    /// Stops polling and the start's retries, on a cancel and on a detach.
    pub(crate) cancel: CancellationToken,
    /// Whether the stop was a detach, which leaves the backend's job alone.
    detached: AtomicBool,
    started: AtomicBool,
}

impl Signals {
    pub(crate) fn new() -> Self {
        let (completion, _) = completion_channel();
        Self {
            progress: watch::Sender::new(Progress::default()),
            completion,
            cancel: CancellationToken::new(),
            detached: AtomicBool::new(false),
            started: AtomicBool::new(false),
        }
    }

    /// Marks the transfer as started; fails when it already was or was stopped.
    pub(crate) fn begin(&self) -> Result<(), StartError> {
        if self.started.swap(true, Ordering::SeqCst) {
            return Err(StartError::new("The download was already started"));
        }
        if self.cancel.is_cancelled() {
            return Err(self.fail(self.stop_message().to_owned()));
        }
        Ok(())
    }

    /// Completes the transfer with `message` and returns it as a start error.
    pub(crate) fn fail(&self, message: String) -> StartError {
        self.completion.complete(Err(message.clone()));
        StartError::new(message)
    }

    /// Stops polling and completes the transfer as cancelled.
    pub(crate) fn cancel(&self) {
        self.cancel.cancel();
        self.completion.complete(Err(CANCELLED_MESSAGE.to_owned()));
    }

    /// Stops polling and completes the transfer as detached; the backend's job must be left
    /// alone from now on (see [`Signals::is_detached`]).
    pub(crate) fn detach(&self) {
        self.detached.store(true, Ordering::SeqCst);
        self.cancel.cancel();
        self.completion.complete(Err(DETACHED_MESSAGE.to_owned()));
    }

    /// Whether the transfer was detached, so nothing may remove the backend's job.
    pub(crate) fn is_detached(&self) -> bool {
        self.detached.load(Ordering::SeqCst)
    }

    /// The start error of `halt`; a failure also completes the transfer.
    pub(crate) fn halted(&self, halt: Halt) -> StartError {
        match halt {
            Halt::Stopped => StartError::new(self.stop_message()),
            Halt::Failed(message) => self.fail(message),
        }
    }

    /// Runs `work` until it finishes or the transfer is stopped. Dropping `work` halfway must
    /// be harmless, so a request that creates a job does not belong here: its answer would be
    /// lost, and the job with it.
    pub(crate) async fn unless_stopped<T>(&self, work: impl Future<Output = T>) -> Result<T, Halt> {
        tokio::select! {
            biased;
            () = self.cancel.cancelled() => Err(Halt::Stopped),
            result = work => Ok(result),
        }
    }

    fn stop_message(&self) -> &'static str {
        if self.is_detached() {
            DETACHED_MESSAGE
        } else {
            CANCELLED_MESSAGE
        }
    }

    pub(crate) fn report(&self, progress: Progress) {
        self.progress.send_replace(progress);
    }

    /// Sleeps for `duration`; `Halt::Stopped` when the transfer was stopped meanwhile.
    pub(crate) async fn sleep(&self, duration: Duration) -> Result<(), Halt> {
        self.unless_stopped(tokio::time::sleep(duration)).await
    }
}

/// Looks for the local file at `path` up to ten times, check `n` waiting `n` units of `step`
/// after a miss.
pub(crate) async fn wait_for_file(path: &Path, step: Duration) -> bool {
    for attempt in 0..FILE_CHECKS {
        if tokio::fs::try_exists(path).await.unwrap_or(false) {
            return true;
        }
        tokio::time::sleep(step.saturating_mul(attempt)).await;
    }
    false
}

/// What one look at the backend found.
#[derive(Debug)]
pub(crate) enum Look {
    /// The job is not done yet.
    Running,
    /// The backend gave no usable answer, for the reason described; it is asked again.
    Unanswered(String),
    /// The transfer is over.
    Ended(Outcome),
}

/// A remote transfer that is watched by polling its backend.
#[async_trait]
pub(crate) trait Polled: Send + Sync + 'static {
    fn signals(&self) -> &Signals;

    /// One look at the backend; dropped halfway when the transfer is stopped.
    async fn poll(&self) -> Look;
}

/// Polls `transfer` every `interval` until it ends or is stopped.
///
/// A backend that does not answer is asked less and less often, down to every 15 seconds, and
/// reported in the log once. The transfer waits for it without a speed.
async fn follow(transfer: &impl Polled, interval: Duration) -> Result<(), Halt> {
    let signals = transfer.signals();
    let mut wait = interval;
    let mut answered = true;
    loop {
        signals.sleep(wait).await?;
        match signals.unless_stopped(transfer.poll()).await? {
            Look::Running => {
                if !answered {
                    tracing::info!("The download client answers again");
                }
                answered = true;
                wait = interval;
            }
            Look::Unanswered(reason) => {
                if answered {
                    tracing::warn!("{reason}; asking again until it answers");
                    signals.progress.send_modify(|progress| progress.speed = 0);
                } else {
                    tracing::debug!("{reason}");
                }
                answered = false;
                wait = wait
                    .saturating_mul(2)
                    .min(MAX_UNANSWERED_WAIT.max(interval));
            }
            Look::Ended(outcome) => {
                signals.completion.complete(outcome);
                return Ok(());
            }
        }
    }
}

/// Follows `transfer` in the background, see [`follow`].
pub(crate) fn spawn_polling(transfer: Arc<impl Polled>, interval: Duration) {
    let watched = Arc::clone(&transfer);
    let task = tokio::spawn(async move {
        // A stop has completed the transfer already.
        let _ = follow(&*transfer, interval).await;
    });
    tokio::spawn(async move {
        if let Err(error) = task.await {
            tracing::error!("Polling a remote download stopped unexpectedly: {error}");
            watched
                .signals()
                .completion
                .complete(Err(STOPPED_UNEXPECTEDLY_MESSAGE.to_owned()));
        }
    });
}

/// A provider link as shown in logs and debug output: only its origin, because whoever has
/// the whole link can download the file.
pub(crate) struct Link<'a>(pub(crate) &'a str);

impl fmt::Display for Link<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match reqwest::Url::parse(self.0) {
            Ok(url) => write!(f, "{}/…", url.origin().ascii_serialization()),
            Err(_) => f.write_str("an invalid link"),
        }
    }
}

impl fmt::Debug for Link<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "\"{self}\"")
    }
}

/// The address of a backend without the credentials a reverse proxy may need in it, for debug
/// output.
pub(crate) fn without_user_info(url: &str) -> String {
    let Ok(mut url) = reqwest::Url::parse(url) else {
        return "<invalid URL>".to_owned();
    };
    // Both only fail for URLs without a host, which cannot hold credentials.
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.into()
}

/// `root/[category/]relative` as the remote host sees it: an absolute part replaces what
/// came before it, and backslashes become slashes.
pub(crate) fn remote_path(root: &str, category: Option<&str>, relative: &str) -> String {
    let mut path = root.to_owned();
    let category = category.filter(|category| !category.trim().is_empty());
    for part in category.into_iter().chain([relative]) {
        if part.starts_with('/') || path.is_empty() {
            part.clone_into(&mut path);
        } else if !part.is_empty() {
            if !path.ends_with('/') {
                path.push('/');
            }
            path.push_str(part);
        }
    }
    path.replace('\\', "/")
}

/// The directory part of a remote path: `""` for a bare name, `None` for an empty path or
/// the root itself.
pub(crate) fn remote_parent(path: &str) -> Option<&str> {
    match path.rfind('/') {
        _ if path.is_empty() || path == "/" => None,
        None => Some(""),
        Some(0) => Some("/"),
        Some(index) => Some(&path[..index]),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use tokio::time::Instant;

    use super::*;

    #[test]
    fn remote_path_joins_root_category_and_relative_path() {
        assert_eq!(
            remote_path("/downloads", Some("movies"), "Movie/file.mkv"),
            "/downloads/movies/Movie/file.mkv"
        );
        assert_eq!(
            remote_path("/downloads/", None, "Movie/file.mkv"),
            "/downloads/Movie/file.mkv"
        );
        assert_eq!(
            remote_path("/downloads", Some("  "), "Movie\\file.mkv"),
            "/downloads/Movie/file.mkv"
        );
    }

    #[test]
    fn absolute_parts_replace_the_root() {
        assert_eq!(
            remote_path("/downloads", Some("/other"), "Movie/file.mkv"),
            "/other/Movie/file.mkv"
        );
        assert_eq!(remote_path("", None, "Movie/file.mkv"), "Movie/file.mkv");
    }

    #[test]
    fn parent_of_remote_paths() {
        assert_eq!(remote_parent("/a/b/file.mkv"), Some("/a/b"));
        assert_eq!(remote_parent("/file.mkv"), Some("/"));
        assert_eq!(remote_parent("file.mkv"), Some(""));
        assert_eq!(remote_parent(""), None);
        assert_eq!(remote_parent("/"), None);
    }

    #[tokio::test]
    async fn begin_succeeds_once() {
        let signals = Signals::new();
        assert!(signals.begin().is_ok());
        let again = signals.begin().expect_err("second start");
        assert_eq!(again.message(), "The download was already started");
    }

    #[tokio::test]
    async fn begin_after_cancel_fails_with_the_cancelled_message() {
        let signals = Signals::new();
        signals.cancel();
        let error = signals.begin().expect_err("cancelled");
        assert_eq!(error.message(), CANCELLED_MESSAGE);
        assert_eq!(
            signals.completion.subscribe().outcome(),
            Some(Err(CANCELLED_MESSAGE.to_owned()))
        );
    }

    #[tokio::test]
    async fn waiting_for_a_file_finds_it_or_gives_up() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("file.mkv");
        assert!(!wait_for_file(&path, Duration::ZERO).await);
        std::fs::write(&path, b"x").expect("file");
        assert!(wait_for_file(&path, Duration::ZERO).await);
    }

    /// Answers each poll with the next scripted look, then never again.
    struct Scripted {
        signals: Signals,
        looks: Mutex<VecDeque<Look>>,
        polled_at: Mutex<Vec<Duration>>,
        started: Instant,
    }

    impl Scripted {
        fn new(looks: impl IntoIterator<Item = Look>) -> Self {
            Self {
                signals: Signals::new(),
                looks: Mutex::new(looks.into_iter().collect()),
                polled_at: Mutex::default(),
                started: Instant::now(),
            }
        }
    }

    #[async_trait]
    impl Polled for Scripted {
        fn signals(&self) -> &Signals {
            &self.signals
        }

        async fn poll(&self) -> Look {
            let at = self.started.elapsed();
            self.polled_at.lock().expect("times").push(at);
            let look = self.looks.lock().expect("looks").pop_front();
            match look {
                Some(look) => look,
                None => std::future::pending().await,
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_backend_is_asked_less_often_until_it_answers() {
        let silent = || Look::Unanswered("no answer".to_owned());
        let transfer = Scripted::new([
            silent(),
            silent(),
            silent(),
            silent(),
            silent(),
            Look::Running,
            Look::Ended(Ok(())),
        ]);
        transfer.signals.report(Progress {
            bytes_done: 5,
            bytes_total: 10,
            speed: 3,
        });

        follow(&transfer, Duration::from_secs(1))
            .await
            .expect("not stopped");

        let polled_at: Vec<u64> = transfer
            .polled_at
            .lock()
            .expect("times")
            .iter()
            .map(Duration::as_secs)
            .collect();
        // Waits of 1, 2, 4, 8, 15 and 15 seconds, then 1 again after an answer.
        assert_eq!(polled_at, [1, 3, 7, 15, 30, 45, 46]);
        assert_eq!(
            *transfer.signals.progress.borrow(),
            Progress {
                bytes_done: 5,
                bytes_total: 10,
                speed: 0
            }
        );
        assert_eq!(
            transfer.signals.completion.subscribe().outcome(),
            Some(Ok(()))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_stop_ends_a_poll_the_backend_does_not_answer() {
        let transfer = Arc::new(Scripted::new([]));
        let followed = Arc::clone(&transfer);
        let following =
            tokio::spawn(async move { follow(&*followed, Duration::from_secs(1)).await });
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(transfer.polled_at.lock().expect("times").len(), 1);

        transfer.signals.cancel();

        let ended = following.await.expect("task");
        assert!(matches!(ended, Err(Halt::Stopped)), "{ended:?}");
    }

    #[test]
    fn logged_links_name_only_the_origin() {
        let link = Link("https://user:pass@dl.example:8443/d/SECRET/file.mkv?token=SECRET");
        assert_eq!(link.to_string(), "https://dl.example:8443/…");
        assert_eq!(Link("not a link").to_string(), "an invalid link");
    }

    #[test]
    fn backend_addresses_lose_their_credentials() {
        assert_eq!(
            without_user_info("http://user:pass@aria2:6800/jsonrpc"),
            "http://aria2:6800/jsonrpc"
        );
    }
}
