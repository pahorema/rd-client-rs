//! Throughput of the internal HTTP engine against a local server.
//!
//! Ignored by default; run it in release mode, on its own:
//!
//! ```sh
//! cargo test --release -p rdc-download --test http_throughput -- --ignored --nocapture
//! ```
//!
//! `RDC_BENCH_MIB` sets the size of the large file (default 512), `RDC_BENCH_RUNS` the measured
//! runs per scenario (default 5) and `RDC_BENCH_DIR` the folder downloaded to (default: the
//! system's temporary folder; name one on a real disk to include its flushes). The test uses
//! only the public API and its own server, so the same file measures any version of the engine.

use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rdc_download::{DownloadEngine, HttpDownload, InternalConfig};
use tokio::sync::watch;

const KIB: u64 = 1024;
const MIB: u64 = 1024 * KIB;
/// A prime, so that bytes written to the wrong offset never look right.
const PATTERN_LEN: u32 = 1_048_573;

struct Scenario {
    name: &'static str,
    file_size: u64,
    files: u32,
    connections: i32,
    chunks: i32,
    buffer_size: i32,
    /// Bytes the server hands to the socket at once.
    write_size: usize,
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "a benchmark, only meaningful in release mode"]
async fn http_throughput() {
    let large = setting("RDC_BENCH_MIB", 512) * MIB;
    let runs = usize::try_from(setting("RDC_BENCH_RUNS", 5).max(1)).expect("run count");
    let root = std::env::var_os("RDC_BENCH_DIR").map_or_else(std::env::temp_dir, PathBuf::from);
    let bulk = Scenario {
        name: "1 connection, 64 KiB buffer",
        file_size: large,
        files: 1,
        connections: 1,
        chunks: 1,
        buffer_size: 0,
        write_size: 1024 * 1024,
    };
    let scenarios = [
        Scenario {
            name: "default settings (8 connections, 4 MiB buffer)",
            connections: 8,
            chunks: 0,
            buffer_size: 4 * 1024 * 1024,
            ..bulk
        },
        Scenario {
            name: "8 connections, 64 KiB buffer",
            connections: 8,
            chunks: 8,
            ..bulk
        },
        Scenario {
            name: "8 connections, 4 MiB buffer, 16 KiB records",
            connections: 8,
            chunks: 0,
            buffer_size: 4 * 1024 * 1024,
            write_size: 16 * 1024,
            ..bulk
        },
        Scenario {
            name: "64 chunks over 8 connections, 4 MiB buffer",
            connections: 8,
            chunks: 64,
            buffer_size: 4 * 1024 * 1024,
            ..bulk
        },
        Scenario {
            name: "100 files of 256 KiB, default settings",
            file_size: 256 * KIB,
            files: 100,
            connections: 8,
            chunks: 0,
            buffer_size: 4 * 1024 * 1024,
            ..bulk
        },
        bulk,
    ];
    println!("downloading to {}, {runs} runs each", root.display());
    for scenario in &scenarios {
        let server = serve(scenario.file_size, scenario.write_size);
        // The first run warms up and checks the content.
        run(scenario, server, &root, true).await;
        let cpu_before = cpu_time();
        let mut times = Vec::with_capacity(runs);
        for _ in 0..runs {
            times.push(run(scenario, server, &root, false).await);
        }
        let cpu = cpu_time().zip(cpu_before).map(|(after, before)| {
            after.saturating_sub(before).as_secs_f64()
                / f64::from(u32::try_from(runs).expect("run count"))
        });
        report(scenario, &mut times, cpu);
    }
    if let Some(peak) = peak_memory() {
        println!("peak memory of client and server: {peak}");
    }
}

fn setting(name: &str, default: u64) -> u64 {
    std::env::var(name).map_or(default, |value| {
        value
            .parse()
            .unwrap_or_else(|_| panic!("{name}={value} is not a number"))
    })
}

/// Downloads the files of `scenario` one after the other and returns the time that took.
async fn run(scenario: &Scenario, server: SocketAddr, root: &Path, check: bool) -> Duration {
    let dir = tempfile::tempdir_in(root).expect("benchmark folder");
    let (_config, config) = watch::channel(InternalConfig {
        parallel_connections: scenario.connections,
        chunk_count: scenario.chunks,
        buffer_size: scenario.buffer_size,
        timeout_ms: 30_000,
        ..InternalConfig::new()
    });
    let targets: Vec<_> = (0..scenario.files)
        .map(|index| dir.path().join(format!("file{index}.bin")))
        .collect();
    let started = Instant::now();
    for target in &targets {
        let download = HttpDownload::new(format!("http://{server}/file"), target, config.clone());
        download.start().await.expect("start");
        let outcome = download.completion().wait().await;
        assert_eq!(outcome, Ok(()), "{}", scenario.name);
    }
    let elapsed = started.elapsed();
    if check {
        for target in &targets {
            check_content(target, scenario.file_size);
        }
    }
    elapsed
}

fn report(scenario: &Scenario, times: &mut [Duration], cpu: Option<f64>) {
    times.sort_unstable();
    let bytes = scenario.file_size * u64::from(scenario.files);
    let mib = f64::from(u32::try_from(bytes / MIB).expect("size in MiB"));
    let rate = |time: Duration| mib / time.as_secs_f64();
    let mut line = format!(
        "{:<48} median {:>7.0} MiB/s  (worst {:>7.0}, best {:>7.0})",
        scenario.name,
        rate(times[times.len() / 2]),
        rate(times[times.len() - 1]),
        rate(times[0]),
    );
    if let Some(cpu) = cpu {
        let _ = write!(line, "  cpu {:.2} s/GiB", cpu * 1024.0 / mib);
    }
    println!("{line}");
}

fn check_content(path: &Path, size: u64) {
    let pattern = pattern();
    let mut file = BufReader::with_capacity(
        pattern.len(),
        std::fs::File::open(path).expect("downloaded file"),
    );
    let mut block = vec![0; pattern.len()];
    let mut left = usize::try_from(size).expect("size fits");
    assert_eq!(file.get_ref().metadata().expect("metadata").len(), size);
    while left > 0 {
        let len = left.min(block.len());
        file.read_exact(&mut block[..len]).expect("read back");
        assert!(block[..len] == pattern[..len], "content differs");
        left -= len;
    }
}

/// The served file repeats this block.
fn pattern() -> Vec<u8> {
    let mut state = 1_u32;
    (0..PATTERN_LEN)
        .map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            state.to_be_bytes()[0]
        })
        .collect()
}

/// Serves a file of `size` bytes on every path, on threads of its own.
fn serve(size: u64, write_size: usize) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let address = listener.local_addr().expect("address");
    let pattern: Arc<[u8]> = pattern().into();
    std::thread::spawn(move || {
        for stream in listener.incoming().map_while(Result::ok) {
            let pattern = Arc::clone(&pattern);
            // A client closing its connection ends the thread with an error.
            std::thread::spawn(move || answer(&stream, &pattern, size, write_size).ok());
        }
    });
    address
}

/// Answers the requests of one connection until the client closes it.
fn answer(stream: &TcpStream, pattern: &[u8], size: u64, write_size: usize) -> std::io::Result<()> {
    stream.set_nodelay(true)?;
    let mut reader = BufReader::new(stream);
    let mut writer = stream;
    loop {
        let mut range = None;
        let mut line = String::new();
        loop {
            line.clear();
            if reader.read_line(&mut line)? == 0 {
                return Ok(());
            }
            let header = line.trim_end().to_ascii_lowercase();
            if header.is_empty() {
                break;
            }
            if let Some(spec) = header.strip_prefix("range: bytes=")
                && let Some((start, end)) = spec.split_once('-')
            {
                let start: u64 = start.parse().expect("range start");
                range = Some((start, end.parse().unwrap_or(size - 1).min(size - 1)));
            }
        }
        let (start, end) = range.unwrap_or((0, size - 1));
        let mut head = String::from(if range.is_some() {
            "HTTP/1.1 206 Partial Content\r\n"
        } else {
            "HTTP/1.1 200 OK\r\n"
        });
        if range.is_some() {
            let _ = write!(head, "Content-Range: bytes {start}-{end}/{size}\r\n");
        }
        let _ = write!(
            head,
            "Accept-Ranges: bytes\r\nETag: \"benchmark\"\r\nContent-Length: {}\r\n\r\n",
            end - start + 1
        );
        writer.write_all(head.as_bytes())?;
        let mut position = start;
        while position <= end {
            let from = usize::try_from(position % u64::from(PATTERN_LEN)).expect("offset fits");
            let left = usize::try_from(end - position + 1).unwrap_or(usize::MAX);
            let len = left.min(write_size).min(pattern.len() - from);
            writer.write_all(&pattern[from..from + len])?;
            position += u64::try_from(len).expect("length fits");
        }
    }
}

/// Processor time used by this process, server included; `None` where `/proc` is missing.
fn cpu_time() -> Option<Duration> {
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    let (_, fields) = stat.rsplit_once(')')?;
    // User and system time, in the hundredths of a second Linux reports them in.
    let ticks: u64 = fields
        .split_whitespace()
        .skip(11)
        .take(2)
        .filter_map(|field| field.parse::<u64>().ok())
        .sum();
    Some(Duration::from_millis(ticks * 10))
}

fn peak_memory() -> Option<String> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let peak = status
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))?;
    Some(peak.trim().to_owned())
}
