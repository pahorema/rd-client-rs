//! Run with `cargo test --release -p rdc-server --lib large_file_set -- --ignored --nocapture`.

use std::time::{Duration, Instant};

use rdc_engine::testing::TestEngine;
use rdc_model::{Download, RemoteFile, Torrent};

use super::{TorrentDto, Variant};

#[tokio::test]
#[ignore = "large torrent DTO microbenchmark"]
async fn large_file_set() {
    let fixture = TestEngine::new().await.unwrap();
    let mut torrent = Torrent::default();
    let files: Vec<_> = (0..4096)
        .map(|i| RemoteFile {
            path: format!("/Show/Episode-{i:04}.mkv"),
            bytes: i + 1,
            ..RemoteFile::default()
        })
        .collect();
    torrent.set_files(&files);
    torrent.downloads = (0..files.len())
        .map(|i| Download {
            link: Some(format!("https://example.test/Episode-{i:04}.mkv")),
            ..Download::default()
        })
        .collect();
    let mut times = [Duration::ZERO; 7];
    for elapsed in &mut times {
        let input = torrent.clone();
        let start = Instant::now();
        let dto = TorrentDto::new(&fixture.engine, input, Variant::Update);
        *elapsed = start.elapsed();
        assert_eq!(dto.downloads.len(), files.len());
        for (d, f) in dto.downloads.iter().zip(&files) {
            assert_eq!(d.size, Some(f.bytes));
        }
    }
    times.sort_unstable();
    println!("4096 files: median {:?}", times[times.len() / 2]);
}
