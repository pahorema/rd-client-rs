//! Run with `cargo test --release -p rdc-server --lib library_updates -- --ignored --nocapture`.

use std::time::{Duration, Instant};

use rdc_engine::testing::TestEngine;
use rdc_model::{DownloadInfo, Torrent};
use rdc_store::{NewTorrent, RetryOnError};

/// Time the shared producer, not Tokio's one-second timer or HTTP transport.
/// Leave setup and the single simulated provider write outside each sample.
#[tokio::test]
#[ignore = "local SQLite and SSE microbenchmark"]
async fn library_updates() {
    const ROWS: usize = 2_000;
    const SAMPLES: usize = 15;
    let fixture = TestEngine::new().await.unwrap();
    let torrents = fixture.store.torrents();
    let template = Torrent {
        category: Some("movies".into()),
        rd_name: Some("Example movie (2026)".into()),
        ..Torrent::default()
    };
    for i in 0..ROWS {
        let t = torrents
            .add(&NewTorrent {
                hash: &format!("{i:040x}"),
                rd_id: None,
                payload: None,
                is_file: false,
                download_client: template.download_client,
                template: &template,
            })
            .await
            .unwrap();
        if i % 4 == 0 {
            fixture
                .store
                .downloads()
                .try_add(
                    t.torrent_id,
                    &DownloadInfo {
                        restricted_link: format!("https://example.test/{i}"),
                        file_name: None,
                    },
                )
                .await
                .unwrap();
        }
        if i >= 20 {
            torrents
                .update_complete(t.torrent_id, None, Some(t.added), RetryOnError::Skip)
                .await
                .unwrap();
        }
    }
    let rows = torrents.list_incomplete().await.unwrap();
    assert_eq!(rows.len(), 20);
    let id = rows[0].torrent_id;
    let mut reader = torrents.reader().await.unwrap();
    let mut snapshot = super::Snapshot::default();
    let mut last = 0;
    snapshot.refresh(reader.poll().await.unwrap(), fixture.engine.active_stats());
    let (_, full) = snapshot.message(&mut last, true).unwrap();
    assert_eq!(
        serde_json::from_str::<Vec<serde_json::Value>>(full)
            .unwrap()
            .len(),
        ROWS
    );
    for mode in ["incomplete", "idle", "one_change"] {
        let mut times = [Duration::ZERO; SAMPLES];
        let mut bytes = 0;
        for (i, sample) in times.iter_mut().enumerate() {
            if mode == "one_change" {
                torrents
                    .update_category(id, Some(if i % 2 == 0 { "series" } else { "movies" }))
                    .await
                    .unwrap();
            }
            let start = Instant::now();
            if mode == "incomplete" {
                std::hint::black_box(torrents.list_incomplete().await.unwrap());
            } else {
                snapshot.refresh(reader.poll().await.unwrap(), fixture.engine.active_stats());
                if let Some((kind, data)) = snapshot.message(&mut last, true) {
                    assert_eq!(kind, "patch");
                    bytes += data.len();
                }
            }
            *sample = start.elapsed();
        }
        assert_eq!(bytes > 0, mode == "one_change");
        times.sort_unstable();
        println!(
            "{mode}: median={:?}, mean JSON bytes/poll={}",
            times[SAMPLES / 2],
            bytes / SAMPLES
        );
    }
}
