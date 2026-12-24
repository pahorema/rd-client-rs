//! Continuing interrupted HTTP downloads: what outlives a stop, a crash or a failure, and what
//! is started over instead.

pub mod support;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rdc_download::{CANCELLED_MESSAGE, DownloadEngine, HttpDownload, InternalConfig, Outcome};
use support::{FileOptions, Reply, Request, TestServer, file_reply};
use tokio::sync::watch;

const WAIT_LIMIT: Duration = Duration::from_secs(20);
const KIB: u64 = 1024;
const SIZE: u64 = 4096 * KIB;
/// What a continued download fetches again to compare it.
const SAMPLE: u64 = 64 * KIB;

/// The file the server has at the moment.
#[derive(Debug, Clone)]
struct Remote {
    data: Vec<u8>,
    etag: Option<&'static str>,
    last_modified: Option<&'static str>,
    /// Sends at most 1.6 MB/s per connection.
    slow: bool,
    /// How long a probe waits for its answer.
    probe_delay: Duration,
    /// Answers requests other than probes with this status.
    failing: Option<u16>,
    /// Answers every request for this path with 404.
    gone: Option<&'static str>,
}

#[derive(Debug)]
struct Site {
    server: TestServer,
    remote: Arc<Mutex<Remote>>,
    dir: tempfile::TempDir,
}

impl Site {
    async fn start(size: u64, etag: Option<&'static str>) -> Self {
        let remote = Arc::new(Mutex::new(Remote {
            data: random_data(1, size),
            etag,
            last_modified: None,
            slow: true,
            probe_delay: Duration::ZERO,
            failing: None,
            gone: None,
        }));
        let current = Arc::clone(&remote);
        let server =
            TestServer::start(move |request| current.lock().expect("remote").answer(request)).await;
        Self {
            server,
            remote,
            dir: tempfile::tempdir().expect("temp dir"),
        }
    }

    fn change(&self, change: impl FnOnce(&mut Remote)) {
        change(&mut self.remote.lock().expect("remote"));
    }

    fn data(&self) -> Vec<u8> {
        self.remote.lock().expect("remote").data.clone()
    }

    fn target(&self) -> PathBuf {
        self.dir.path().join("file.bin")
    }

    fn partial(&self) -> PathBuf {
        self.dir.path().join("file.bin.download")
    }

    async fn download(&self, path: &str, config: InternalConfig) -> HttpDownload {
        start(&self.server.url(path), &self.target(), config).await
    }

    /// Starts a download of `/file` and detaches it once a quarter of the file arrived.
    async fn interrupt(&self) {
        let _ = std::fs::remove_file(self.target());
        let download = self.download("/file", four_chunks()).await;
        wait_for_bytes(&download, SIZE / 4).await;
        download.detach().await;
        assert_eq!(
            download.completion().outcome(),
            Some(Err(CANCELLED_MESSAGE.to_owned()))
        );
        assert!(self.partial().exists(), "the partial file was kept");
        assert!(!self.target().exists());
        self.change(|remote| remote.slow = false);
    }

    fn assert_downloaded(&self) {
        assert!(
            std::fs::read(self.target()).expect("target") == self.data(),
            "content differs"
        );
        assert!(!self.partial().exists(), "nothing is left behind");
    }

    /// Runs a download of `path` to its end; returns the bytes it asked the server for, not
    /// counting the probe.
    async fn complete(&self, path: &str, config: InternalConfig) -> u64 {
        let before = self.server.transfer_requests().len();
        let download = self.download(path, config).await;
        assert_eq!(finish(&download).await, Ok(()));
        self.assert_downloaded();
        self.server.transfer_requests()[before..]
            .iter()
            .map(|request| match request.range() {
                Some((start, end)) => end.expect("bounded range") - start + 1,
                None => self.data().len() as u64,
            })
            .sum()
    }
}

impl Remote {
    fn answer(&self, request: &Request) -> Reply {
        if self.gone.is_some_and(|gone| gone == request.path()) {
            return Reply::status(404);
        }
        let is_probe = request.range() == Some((0, Some(0)));
        if let Some(status) = self.failing
            && !is_probe
        {
            return Reply::status(status);
        }
        let mut request = request.clone();
        if request
            .header("if-range")
            .is_some_and(|known| Some(known) != self.etag.or(self.last_modified))
        {
            request.headers.retain(|(name, _)| name != "range");
        }
        let mut options = FileOptions::default();
        if self.slow {
            options.write_delay = Duration::from_millis(10);
        }
        let mut reply = file_reply(&self.data, &request, &options);
        for (name, value) in [("ETag", self.etag), ("Last-Modified", self.last_modified)] {
            if let Some(value) = value {
                reply = reply.header(name, value);
            }
        }
        if is_probe {
            reply.write_delay = self.probe_delay;
        }
        reply
    }
}

fn random_data(seed: u64, size: u64) -> Vec<u8> {
    let mut data = vec![0; usize::try_from(size).expect("size fits")];
    fastrand::Rng::with_seed(seed).fill(&mut data);
    data
}

fn four_chunks() -> InternalConfig {
    InternalConfig {
        chunk_count: 4,
        parallel_connections: 2,
        timeout_ms: 5000,
        ..InternalConfig::new()
    }
}

async fn start(url: &str, target: &Path, config: InternalConfig) -> HttpDownload {
    // The settings stay as they are; a closed channel means just that.
    let download = HttpDownload::new(url, target, watch::channel(config).1);
    download.start().await.expect("start");
    download
}

async fn finish(download: &HttpDownload) -> Outcome {
    tokio::time::timeout(WAIT_LIMIT, download.completion().wait())
        .await
        .expect("download finishes in time")
}

async fn wait_for_bytes(download: &HttpDownload, at_least: u64) {
    let mut progress = download.progress();
    tokio::time::timeout(
        WAIT_LIMIT,
        progress.wait_for(|progress| progress.bytes_done >= at_least),
    )
    .await
    .expect("progress in time")
    .expect("progress channel open");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_detached_download_continues_where_it_stopped() {
    let site = Site::start(SIZE, Some("\"v1\"")).await;
    site.interrupt().await;

    // The chunks stay as they were planned, whatever the settings say now.
    let other_settings = InternalConfig {
        chunk_count: 7,
        ..four_chunks()
    };
    let asked = site.complete("/file", other_settings).await;
    assert!(
        asked <= SIZE - SIZE / 4 + SAMPLE,
        "asked for {asked} bytes although a quarter was there"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_continued_download_counts_the_bytes_it_has() {
    let site = Site::start(SIZE, Some("\"v1\"")).await;
    site.interrupt().await;
    site.change(|remote| remote.slow = true);

    let download = site.download("/file", four_chunks()).await;
    let mut progress = download.progress();
    let first = *tokio::time::timeout(
        WAIT_LIMIT,
        progress.wait_for(|progress| progress.bytes_total > 0),
    )
    .await
    .expect("progress in time")
    .expect("progress channel open");
    assert!(first.bytes_done >= SIZE / 4, "{first:?}");
    assert!(
        (SIZE / 4..=first.bytes_done).contains(&download.resumed_bytes()),
        "{} of {first:?}",
        download.resumed_bytes()
    );
    // The bytes of the earlier run are no speed of this one.
    let moving =
        *tokio::time::timeout(WAIT_LIMIT, progress.wait_for(|progress| progress.speed > 0))
            .await
            .expect("speed in time")
            .expect("progress channel open");
    let gained = moving.bytes_done - download.resumed_bytes();
    assert!(moving.speed <= gained * 1000 / 200, "{first:?} {moving:?}");
    download.cancel().await;
}

const KILLED_URL: &str = "RDC_TEST_KILLED_URL";
const KILLED_TARGET: &str = "RDC_TEST_KILLED_TARGET";

/// Not a test of its own: the process that `a_killed_download_continues_from_its_last_checkpoint`
/// starts and kills.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "started by another test"]
async fn download_until_killed() {
    let (Ok(url), Ok(target)) = (std::env::var(KILLED_URL), std::env::var(KILLED_TARGET)) else {
        return;
    };
    // Runs only in the child. Windows enforces the exclusive file lock on
    // readers too, so signal the parent over a pipe after the first save.
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_max_level(tracing::Level::TRACE)
        .finish();
    tracing::subscriber::set_global_default(subscriber).expect("child subscriber");
    let download = start(&url, Path::new(&target), four_chunks()).await;
    let outcome = download.completion().wait().await;
    panic!("ended before it was killed: {outcome:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_killed_download_continues_from_its_last_checkpoint() {
    let file_size = 32 * 1024 * KIB;
    let site = Site::start(file_size, Some("\"v1\"")).await;
    let mut process = tokio::process::Command::new(std::env::current_exe().expect("test binary"))
        .args([
            "--ignored",
            "--nocapture",
            "--exact",
            "download_until_killed",
        ])
        .env(KILLED_URL, site.server.url("/file"))
        .env(KILLED_TARGET, site.target())
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("start process");
    let output = process.stdout.take().expect("child stdout");
    tokio::time::timeout(WAIT_LIMIT, async {
        use tokio::io::{AsyncBufReadExt as _, BufReader};
        let mut lines = BufReader::new(output).lines();
        while let Some(line) = lines.next_line().await.expect("child output") {
            if line.contains("HTTP checkpoint saved") {
                process.kill().await.expect("kill and reap downloader");
                return;
            }
        }
        panic!("child exited before its first checkpoint");
    })
    .await
    .expect("checkpoint in time");
    assert!(site.partial().exists());
    assert!(!site.target().exists());

    site.change(|remote| remote.slow = false);
    let asked = site.complete("/file", four_chunks()).await;
    assert!(asked < file_size, "asked for {asked} bytes");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_that_changed_in_between_starts_over() {
    let site = Site::start(SIZE, Some("\"v1\"")).await;
    site.interrupt().await;
    site.change(|remote| {
        remote.data = random_data(2, SIZE);
        remote.etag = Some("\"v2\"");
    });
    assert_eq!(site.complete("/file", four_chunks()).await, SIZE);

    // A new size alone is enough, even when the server keeps the tag.
    site.change(|remote| remote.slow = true);
    site.interrupt().await;
    site.change(|remote| remote.data = random_data(2, SIZE + 1));
    assert_eq!(site.complete("/file", four_chunks()).await, SIZE + 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn data_the_server_no_longer_sends_starts_over() {
    // Neither the size nor a validator tells these versions apart.
    for etag in [None, Some("\"always the same\"")] {
        let site = Site::start(SIZE, etag).await;
        site.interrupt().await;
        site.change(|remote| remote.data = random_data(2, SIZE));
        let asked = site.complete("/file", four_chunks()).await;
        assert_eq!(asked, SIZE + SAMPLE, "etag {etag:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_link_continues_only_a_file_with_a_strong_tag() {
    let tagged = Site::start(SIZE, Some("\"v1\"")).await;
    tagged.interrupt().await;
    let asked = tagged.complete("/new-link", four_chunks()).await;
    assert!(asked < SIZE, "asked for {asked} bytes");

    // Files of one set often share their size and date.
    let untagged = Site::start(SIZE, None).await;
    untagged.change(|remote| remote.last_modified = Some("Mon, 07 Dec 2026 10:00:00 GMT"));
    untagged.interrupt().await;
    assert_eq!(untagged.complete("/new-link", four_chunks()).await, SIZE);

    untagged.change(|remote| remote.slow = true);
    untagged.interrupt().await;
    let asked = untagged.complete("/file", four_chunks()).await;
    assert!(asked < SIZE, "asked for {asked} bytes");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failing_server_costs_no_data() {
    let site = Site::start(SIZE, Some("\"v1\"")).await;
    let fast_failure = InternalConfig {
        timeout_ms: 100,
        ..four_chunks()
    };
    let download = site.download("/file", fast_failure).await;
    wait_for_bytes(&download, SIZE / 4).await;
    // The responses under way still arrive; the chunks after them get nothing.
    site.change(|remote| remote.failing = Some(503));
    let error = finish(&download).await.expect_err("server fails");
    assert!(error.contains("503"), "{error}");
    assert!(site.partial().exists());

    site.change(|remote| {
        remote.failing = None;
        remote.slow = false;
    });
    let asked = site.complete("/new-link", four_chunks()).await;
    assert!(
        asked <= SIZE - SIZE / 4 + SAMPLE,
        "asked for {asked} bytes although a quarter was there"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_expired_link_costs_no_data() {
    let site = Site::start(SIZE, Some("\"v1\"")).await;
    site.interrupt().await;
    site.change(|remote| remote.gone = Some("/file"));
    let download = site.download("/file", four_chunks()).await;
    let error = finish(&download).await.expect_err("link is gone");
    assert!(error.contains("404"), "{error}");
    assert!(site.partial().exists());
    let asked = site.complete("/new-link", four_chunks()).await;
    assert!(asked < SIZE, "asked for {asked} bytes");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelling_removes_what_a_stop_or_a_failure_left() {
    let site = Site::start(SIZE, Some("\"v1\"")).await;
    let detached = site.download("/file", four_chunks()).await;
    wait_for_bytes(&detached, SIZE / 4).await;
    detached.detach().await;
    assert!(site.partial().exists());
    detached.cancel().await;
    assert!(!site.partial().exists());

    site.interrupt().await;
    site.change(|remote| remote.gone = Some("/file"));
    let failed = site.download("/file", four_chunks()).await;
    finish(&failed).await.expect_err("link is gone");
    assert!(site.partial().exists());
    failed.cancel().await;
    assert!(!site.partial().exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_download_without_ranges_leaves_nothing_when_detached() {
    let data = Arc::new(random_data(1, SIZE));
    let options = FileOptions {
        ranges: false,
        write_delay: Duration::from_millis(5),
        ..FileOptions::default()
    };
    let server = TestServer::file(data, options).await;
    let dir = tempfile::tempdir().expect("temp dir");
    let target = dir.path().join("file.bin");
    let download = start(&server.url("/file"), &target, four_chunks()).await;
    wait_for_bytes(&download, SIZE / 4).await;
    download.detach().await;
    let left = std::fs::read_dir(dir.path()).expect("folder").count();
    assert_eq!(left, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_downloads_never_write_to_one_file() {
    let site = Site::start(SIZE, Some("\"v1\"")).await;
    let first = site.download("/file", four_chunks()).await;
    wait_for_bytes(&first, 1).await;
    let second = site.download("/file", four_chunks()).await;
    let error = finish(&second).await.expect_err("file in use");
    assert!(
        error.ends_with("another download is writing to it"),
        "{error}"
    );
    second.cancel().await;
    assert!(site.partial().exists(), "the first download still has it");
    assert_eq!(finish(&first).await, Ok(()));
    site.assert_downloaded();
}

/// Both downloads find no partial file and wait for their probes before writing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn downloads_started_together_do_not_take_the_file_from_each_other() {
    let site = Site::start(SIZE, Some("\"v1\"")).await;
    site.change(|remote| {
        remote.slow = false;
        remote.probe_delay = Duration::from_millis(300);
    });
    let (first, second) = tokio::join!(
        site.download("/file", four_chunks()),
        site.download("/file", four_chunks())
    );
    let mut outcomes = [finish(&first).await, finish(&second).await];
    outcomes.sort_by_key(Result::is_err);
    assert_eq!(outcomes[0], Ok(()));
    let error = outcomes[1].as_ref().expect_err("one of them loses");
    assert!(
        error.ends_with("another download is writing to it"),
        "{error}"
    );
    site.assert_downloaded();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn data_that_could_come_from_any_file_starts_over() {
    let site = Site::start(SIZE, Some("\"v1\"")).await;
    site.change(|remote| remote.data.fill(0));
    site.interrupt().await;
    assert_eq!(site.complete("/new-link", four_chunks()).await, SIZE);
}

/// Downloads stopped again and again at random moments, over a server that also drops
/// connections, always end with the right content.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn repeated_interruptions_never_damage_the_file() {
    for seed in 0..12 {
        let mut random = fastrand::Rng::with_seed(seed);
        let size = random.u64(1..1024 * KIB);
        let data = Arc::new(random_data(seed + 100, size));
        let server = {
            let data = Arc::clone(&data);
            let drops = Mutex::new(random.fork());
            TestServer::start(move |request| {
                let options = FileOptions {
                    write_size: 8 * 1024,
                    write_delay: Duration::from_millis(1),
                    ..FileOptions::default()
                };
                let mut reply = file_reply(&data, request, &options).header("ETag", "\"v1\"");
                let mut drops = drops.lock().expect("drops");
                if drops.u8(0..4) == 0 {
                    reply.abort_after = Some(drops.usize(1..200_000));
                }
                reply
            })
            .await
        };
        let dir = tempfile::tempdir().expect("temp dir");
        let target = dir.path().join("file.bin");
        let mut stops = 0;
        loop {
            let config = InternalConfig {
                chunk_count: random.i32(1..40),
                parallel_connections: random.i32(1..9),
                buffer_size: random.i32(4096..512 * 1024),
                timeout_ms: 100,
                ..InternalConfig::new()
            };
            let download = start(&server.url("/file"), &target, config).await;
            let stopped = stops < 15;
            if stopped {
                tokio::time::sleep(Duration::from_millis(random.u64(1..60))).await;
                download.detach().await;
                stops += 1;
            }
            match finish(&download).await {
                Ok(()) => break,
                Err(error) => assert!(
                    stopped || error != CANCELLED_MESSAGE,
                    "seed {seed}: {error}"
                ),
            }
        }
        assert!(
            std::fs::read(&target).expect("target") == *data,
            "seed {seed}: content differs"
        );
        let left = std::fs::read_dir(dir.path()).expect("folder").count();
        assert_eq!(left, 1, "seed {seed}: only the file is left");
    }
}
