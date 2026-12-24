//! Failures, races and interruptions the lifecycle has to recover from.

use super::lifecycle_tests::{
    backdate_added, mark_completed, minutes_ago, provider_deletes, torrent_folder,
};
use super::tests::{HASH, HASH_TWO, add, current, finish, fixture, template};
use super::*;
use crate::{
    TorrentTemplate,
    testing::{
        FakeDebridProvider, ProviderCall, TestEngine,
        downloads::{FakeDownloadEngine, FakeDownloadFactory},
    },
};
use rdc_debrid::DebridError;
use rdc_model::{DownloadInfo, TorrentFinishedAction, settings::Settings};
use sqlx::{Connection, sqlite::SqliteConnectOptions};
use tokio::fs;

/// Runs SQL behind the store's back.
async fn execute(test: &TestEngine, sql: &'static str) {
    let options = SqliteConnectOptions::new().filename(test.tempdir.path().join("rd-client.db"));
    let mut connection = sqlx::SqliteConnection::connect_with(&options)
        .await
        .expect("database connection");
    sqlx::raw_sql(sql)
        .execute(&mut connection)
        .await
        .expect("statement");
}

async fn eventually<F: AsyncFn() -> bool>(condition: F) {
    tokio::time::timeout(Duration::from_secs(20), async {
        while !condition().await {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("condition reached in time");
}

fn no_host_downloads() -> TorrentTemplate {
    TorrentTemplate {
        host_download_action: TorrentHostDownloadAction::DownloadNone,
        ..template()
    }
}

fn start_cooldown(test: &TestEngine, retry_after: Duration) {
    test.engine
        .record_provider_error(&DebridError::RateLimited {
            message: "slow down".to_owned(),
            retry_after,
        });
}

#[test]
fn an_unready_provider_is_asked_less_and_less_often() {
    let id = Uuid::new_v4();
    let mut state = TickState::default();
    let mut now = Instant::now();
    assert!(state.may_ask(id, now));
    for seconds in [2, 4, 8, 16, 30, 30] {
        state.answered(id, false, now);
        now += Duration::from_millis(seconds * 1000 - 1);
        assert!(!state.may_ask(id, now), "{seconds}");
        now += Duration::from_millis(1);
        assert!(state.may_ask(id, now), "{seconds}");
    }
    state.answered(id, true, now);
    state.answered(id, false, now);
    assert!(state.may_ask(id, now + FIRST_WAIT), "waits start over");
    state.retain(&[]);
    assert!(state.may_ask(id, now), "finished torrents are forgotten");
}

#[tokio::test]
async fn ticks_do_not_repeat_questions_the_provider_cannot_answer_yet() {
    let (test, _) = fixture().await;
    let torrent = add(&test, HASH, "one", &["a.bin"], template()).await;
    test.fake.set_download_infos("one".to_owned(), None);
    for _ in 0..5 {
        test.engine.tick_once().await.expect("tick");
    }
    let questions = test
        .fake
        .calls()
        .iter()
        .filter(|call| matches!(call, ProviderCall::DownloadInfos(_)))
        .count();
    assert_eq!(questions, 1);
    let torrent = current(&test, torrent.torrent_id).await;
    assert_eq!(torrent.error, None);
    assert!(torrent.completed.is_none());
    test.engine.shutdown().await;
}

#[tokio::test]
async fn a_tick_whose_caller_goes_away_still_finishes_a_transfer_start() {
    let (test, factory) = fixture().await;
    let held = FakeDownloadEngine::new();
    held.set_start_result(Ok("remote-1".to_owned()));
    held.block_start();
    factory.push(held.clone());
    let torrent = add(&test, HASH, "one", &["a.bin"], template()).await;
    test.engine.tick_once().await.expect("create");
    let engine = test.engine.clone();
    let caller = tokio::spawn(async move { engine.tick_once().await });
    eventually(async || held.started() == 1).await;
    caller.abort();
    assert!(caller.await.expect_err("aborted").is_cancelled());
    held.release_start();
    eventually(async || {
        current(&test, torrent.torrent_id).await.downloads[0]
            .remote_id
            .is_some()
    })
    .await;
    finish(&test, &factory, 0, b"complete").await;
    test.engine.tick_once().await.expect("complete");
    assert!(current(&test, torrent.torrent_id).await.completed.is_some());
    test.engine.shutdown().await;
}

#[tokio::test]
async fn an_unresponsive_download_client_does_not_hold_up_other_torrents() {
    let (test, factory) = fixture().await;
    let slow = FakeDownloadEngine::new();
    slow.set_start_result(Err("unreachable".to_owned()));
    slow.block_start();
    factory.push(slow.clone());
    let first = add(
        &test,
        HASH,
        "one",
        &["a.bin"],
        TorrentTemplate {
            download_client: DownloadClient::Aria2c,
            download_retry_attempts: 0,
            torrent_retry_attempts: 0,
            ..template()
        },
    )
    .await;
    test.engine.tick_once().await.expect("create");
    let second = add(&test, HASH_TWO, "two", &["b.bin"], no_host_downloads()).await;
    tokio::time::timeout(START_PATIENCE * 4, test.engine.tick_once())
        .await
        .expect("the tick moves on")
        .expect("tick");
    assert!(current(&test, second.torrent_id).await.completed.is_some());
    let download = current(&test, first.torrent_id).await.downloads[0].clone();
    assert!(download.download_started.is_some());
    assert!(test.engine.inner.registry.is_active(download.download_id));
    // The late failure of the start is stored without another tick waiting for it.
    slow.release_start();
    eventually(async || {
        current(&test, first.torrent_id).await.downloads[0]
            .error
            .as_deref()
            == Some("unreachable")
    })
    .await;
    test.engine.tick_once().await.expect("aggregate error");
    assert!(current(&test, first.torrent_id).await.completed.is_some());
    test.engine.shutdown().await;
}

#[tokio::test]
async fn full_slots_and_low_disk_space_only_hold_back_the_clients_they_concern() {
    let client = |download_client| TorrentTemplate {
        download_client,
        ..template()
    };
    let started = async |test: &TestEngine, torrent: &Torrent| {
        current(test, torrent.torrent_id).await.downloads[0]
            .download_started
            .is_some()
    };
    let (test, _) = fixture().await;
    let internal = add(&test, HASH, "one", &["a.bin", "b.bin"], template()).await;
    let symlink = add(
        &test,
        HASH_TWO,
        "two",
        &["c.bin"],
        client(DownloadClient::Symlink),
    )
    .await;
    test.engine.tick_once().await.expect("create");
    test.engine.tick_once().await.expect("start");
    assert!(started(&test, &internal).await);
    assert!(started(&test, &symlink).await, "symlinks need no slot");
    test.engine.shutdown().await;

    let (test, _) = fixture().await;
    test.engine.inner.low_disk.store(true, Ordering::Relaxed);
    let internal = add(&test, HASH, "one", &["a.bin"], template()).await;
    let remote = add(
        &test,
        HASH_TWO,
        "two",
        &["b.bin"],
        client(DownloadClient::Aria2c),
    )
    .await;
    test.engine.tick_once().await.expect("create");
    test.engine.tick_once().await.expect("start");
    assert!(!started(&test, &internal).await);
    assert!(started(&test, &remote).await, "aria2 has its own disk");
    test.engine.shutdown().await;
}

#[tokio::test]
async fn rows_waiting_for_work_nobody_performs_are_queued_again() {
    let (test, factory) = fixture().await;
    let torrent = add(&test, HASH, "one", &["a.bin"], template()).await;
    test.engine.tick_once().await.expect("create");
    let id = current(&test, torrent.torrent_id).await.downloads[0].download_id;
    test.store
        .downloads()
        .update_download_started(id, Some(Timestamp::now()))
        .await
        .expect("orphaned start");
    test.engine.tick_once().await.expect("requeue");
    test.engine.tick_once().await.expect("start");
    assert_eq!(factory.engines().len(), 1);
    // A running transfer is left alone.
    test.engine.tick_once().await.expect("running");
    assert_eq!(factory.engines().len(), 1);
    assert!(
        current(&test, torrent.torrent_id).await.downloads[0]
            .download_started
            .is_some()
    );
    test.engine.shutdown().await;
}

#[tokio::test]
async fn database_failures_postpone_torrents_instead_of_failing_them() {
    let (test, factory) = fixture().await;
    let torrent = add(&test, HASH, "one", &["a.bin"], template()).await;
    let other = add(&test, HASH_TWO, "two", &["b.bin"], no_host_downloads()).await;
    execute(
        &test,
        r#"CREATE TRIGGER broken BEFORE INSERT ON "Downloads"
           BEGIN SELECT RAISE(ABORT, 'database or disk is full'); END"#,
    )
    .await;
    let error = test.engine.tick_once().await.expect_err("store failure");
    assert!(matches!(error, EngineError::Store(_)), "{error:?}");
    let postponed = current(&test, torrent.torrent_id).await;
    assert_eq!(postponed.error, None);
    assert_eq!(postponed.completed, None);
    assert_eq!(postponed.retry, None);
    assert!(
        current(&test, other.torrent_id).await.completed.is_some(),
        "the other torrent advances"
    );
    execute(
        &test,
        r#"DROP TRIGGER broken;
           CREATE TRIGGER broken BEFORE UPDATE OF "RemoteId" ON "Downloads"
           BEGIN SELECT RAISE(ABORT, 'database or disk is full'); END"#,
    )
    .await;
    test.engine.tick_once().await.expect("created");
    test.engine.tick_once().await.expect_err("id not stored");
    assert_eq!(factory.engines()[0].cancelled(), 1, "nothing left behind");
    assert_eq!(current(&test, torrent.torrent_id).await.error, None);
    execute(&test, "DROP TRIGGER broken").await;
    test.engine.tick_once().await.expect("retried");
    assert_eq!(factory.engines().len(), 2);
    finish(&test, &factory, 1, b"complete").await;
    test.engine.tick_once().await.expect("complete");
    let complete = current(&test, torrent.torrent_id).await;
    assert!(complete.completed.is_some());
    assert_eq!(complete.error, None);
    test.engine.shutdown().await;
}

#[tokio::test]
async fn provider_cooldowns_defer_retries_and_error_cleanup() {
    let (test, _) = fixture().await;
    let retried = add(&test, HASH, "one", &["a.bin"], template()).await;
    let removed = add(
        &test,
        HASH_TWO,
        "two",
        &["b.bin"],
        TorrentTemplate {
            delete_on_error: 1,
            ..template()
        },
    )
    .await;
    test.store
        .torrents()
        .update_complete(
            retried.torrent_id,
            Some("failed"),
            Some(Timestamp::now()),
            RetryOnError::Schedule,
        )
        .await
        .expect("failure");
    mark_completed(&test, removed.torrent_id, Some("failed"), minutes_ago(2)).await;
    let cooldown = Duration::from_millis(300);
    start_cooldown(&test, cooldown);
    test.engine.tick_once().await.expect("cooldown");
    assert_eq!(test.engine.torrents().await.expect("list").len(), 2);
    assert!(current(&test, retried.torrent_id).await.retry.is_some());
    assert_eq!(provider_deletes(&test), 0);
    tokio::time::sleep(cooldown).await;
    test.engine.tick_once().await.expect("after the cooldown");
    let torrents = test.engine.torrents().await.expect("list");
    assert_eq!(torrents.len(), 1);
    assert_eq!(torrents[0].hash, HASH);
    assert_ne!(torrents[0].torrent_id, retried.torrent_id);
    assert_eq!(provider_deletes(&test), 2);
    test.engine.shutdown().await;
}

#[tokio::test]
async fn a_failed_retry_does_not_expire_a_torrent_with_downloads() {
    let (test, _) = fixture().await;
    let torrent = test
        .store
        .torrents()
        .add(&rdc_store::NewTorrent {
            rd_id: Some("one"),
            hash: HASH,
            payload: None,
            is_file: false,
            download_client: DownloadClient::Internal,
            template: &Torrent {
                lifetime: 5,
                torrent_retry_attempts: 2,
                ..Torrent::default()
            },
        })
        .await
        .expect("import");
    let id = torrent.torrent_id;
    test.store
        .downloads()
        .try_add(
            id,
            &DownloadInfo {
                file_name: Some("a.bin".to_owned()),
                restricted_link: "https://example.invalid/a.bin".to_owned(),
            },
        )
        .await
        .expect("download");
    // Keeps the download from starting, which a torrent without a name cannot do.
    test.store
        .downloads()
        .reset(
            current(&test, id).await.downloads[0].download_id,
            Some(add_duration(Timestamp::now(), Duration::from_secs(60))),
            0,
        )
        .await
        .expect("queued later");
    backdate_added(&test, id, minutes_ago(6)).await;
    test.store
        .torrents()
        .update_retry(id, Some(Timestamp::now()), 0)
        .await
        .expect("retry");
    test.engine.tick_once().await.expect("tick");
    let kept = current(&test, id).await;
    assert_eq!(kept.retry, None);
    assert!(kept.completed.is_none(), "{:?}", kept.error);
    assert_eq!(kept.downloads.len(), 1);
    test.engine.shutdown().await;
}

#[tokio::test]
async fn a_torrent_reopened_during_a_tick_is_neither_completed_nor_cleaned_up() {
    let (test, factory) = fixture().await;
    let torrent = add(
        &test,
        HASH,
        "one",
        &["a.bin"],
        TorrentTemplate {
            finished_action: TorrentFinishedAction::RemoveAllTorrents,
            ..template()
        },
    )
    .await;
    test.engine.tick_once().await.expect("create");
    test.engine.tick_once().await.expect("start");
    finish(&test, &factory, 0, b"complete").await;
    test.engine.tick_once().await.expect("complete");
    // What a tick read before the user retried the download.
    let finished = current(&test, torrent.torrent_id).await;
    let mut unfinished = finished.clone();
    unfinished.completed = None;
    test.engine
        .retry_download(finished.downloads[0].download_id)
        .await
        .expect("retry");
    test.engine
        .complete_if_ready(&unfinished)
        .await
        .expect("completion");
    test.engine
        .process_finished_actions(&[finished])
        .await
        .expect("cleanup");
    let reopened = current(&test, torrent.torrent_id).await;
    assert!(reopened.completed.is_none());
    assert!(reopened.downloads[0].completed.is_none());
    assert_eq!(provider_deletes(&test), 0);
    test.engine.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn files_that_cannot_be_removed_neither_stop_a_tick_nor_lose_a_retried_torrent() {
    let (test, _) = fixture().await;
    let root = torrent_folder(&test)
        .parent()
        .expect("download directory")
        .to_owned();
    // Local cleanup refuses to follow a category that is a symlink.
    std::os::unix::fs::symlink(test.tempdir.path(), root.join("linked")).expect("category");
    let linked = TorrentTemplate {
        category: Some("linked".to_owned()),
        delete_on_error: 1,
        ..template()
    };
    let removed = add(&test, HASH, "one", &["a.bin"], linked.clone()).await;
    mark_completed(&test, removed.torrent_id, Some("failed"), minutes_ago(2)).await;
    let retried = add(
        &test,
        HASH_TWO,
        "two",
        &["b.bin"],
        TorrentTemplate {
            delete_on_error: 0,
            ..linked
        },
    )
    .await;
    test.store
        .torrents()
        .update_complete(
            retried.torrent_id,
            Some("failed"),
            Some(Timestamp::now()),
            RetryOnError::Schedule,
        )
        .await
        .expect("failure");
    test.engine.tick_once().await.expect("tick");
    let torrents = test.engine.torrents().await.expect("list");
    assert_eq!(torrents.len(), 1);
    let kept = current(&test, retried.torrent_id).await;
    assert_eq!(kept.retry, None);
    assert_eq!(kept.rd_id.as_deref(), Some("two"));
    assert!(kept.payload.is_some());
    assert_eq!(
        kept.error.as_deref(),
        Some("local cleanup parent is a symlink")
    );
    assert_eq!(provider_deletes(&test), 1, "only the deleted torrent");
    // A manual retry reports the reason and is not repeated by the next tick.
    let error = test.engine.retry(retried.torrent_id).await.expect_err("io");
    assert!(matches!(error, EngineError::Io(_)), "{error:?}");
    assert_eq!(current(&test, retried.torrent_id).await.retry, None);
    fs::remove_file(root.join("linked")).await.expect("repair");
    test.engine.retry(retried.torrent_id).await.expect("retry");
    let torrents = test.engine.torrents().await.expect("list");
    assert_eq!(torrents.len(), 1);
    assert_eq!(torrents[0].hash, HASH_TWO);
    assert_ne!(torrents[0].torrent_id, retried.torrent_id);
    test.engine.shutdown().await;
}

/// Ticks, provider syncs, deletions and download retries run against each other while
/// transfers finish at any moment. Every remaining torrent must still complete, without
/// exceeding the slots, losing a download or leaving work behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_operations_converge_to_completed_torrents() {
    const TORRENTS: usize = 30;
    const SLOTS: usize = 5;
    let fake = FakeDebridProvider::default();
    let factory = FakeDownloadFactory::new();
    let mut options = fake.options();
    options.download_factory = Some(Arc::new(factory.clone()));
    let mut settings = Settings::default();
    settings.provider.api_key = "fake-key".to_owned();
    settings.general.download_limit = i32::try_from(SLOTS).expect("slots");
    let test = TestEngine::with_options(settings, fake, options)
        .await
        .expect("engine");
    let mut ids = Vec::new();
    for index in 0..TORRENTS {
        let torrent = add(
            &test,
            &format!("{index:040}"),
            &format!("remote-{index}"),
            &["a.bin", "b.bin", "c.bin"],
            TorrentTemplate {
                category: Some(format!("category-{index}")),
                download_client: DownloadClient::Aria2c,
                ..template()
            },
        )
        .await;
        ids.push(torrent.torrent_id);
    }
    let stop = tokio_util::sync::CancellationToken::new();
    let mut workers = tokio::task::JoinSet::new();
    for worker in 0..4 {
        let (engine, stop) = (test.engine.clone(), stop.clone());
        workers.spawn(async move {
            while !stop.is_cancelled() {
                if worker == 0 {
                    engine.sync_provider().await.expect("sync");
                } else {
                    engine.tick_once().await.expect("tick");
                }
                tokio::task::yield_now().await;
            }
        });
    }
    {
        let (engine, factory, stop) = (test.engine.clone(), factory.clone(), stop.clone());
        workers.spawn(async move {
            while !stop.is_cancelled() {
                let active = engine
                    .inner
                    .registry
                    .downloads
                    .lock()
                    .expect("registry")
                    .len();
                assert!(active <= SLOTS, "{active} transfers");
                for transfer in factory.engines() {
                    transfer.complete(Ok(()));
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        });
    }
    for round in 0..3 {
        for (index, &id) in ids.iter().enumerate() {
            match index % 5 {
                0 if round == 1 => {
                    test.engine
                        .delete(
                            id,
                            DeleteOptions {
                                data: true,
                                provider: true,
                                local_files: true,
                            },
                        )
                        .await
                        .expect("delete");
                }
                1 => {
                    for download in test
                        .store
                        .downloads()
                        .for_torrent(id)
                        .await
                        .expect("downloads")
                    {
                        test.engine
                            .retry_download(download.download_id)
                            .await
                            .expect("retry");
                    }
                }
                _ => {}
            }
        }
    }
    eventually(async || {
        test.engine
            .torrents()
            .await
            .expect("list")
            .iter()
            .all(|torrent| torrent.completed.is_some())
    })
    .await;
    stop.cancel();
    while let Some(worker) = workers.join_next().await {
        worker.expect("worker");
    }
    let torrents = test.engine.torrents().await.expect("list");
    assert_eq!(torrents.len(), TORRENTS - TORRENTS / 5);
    for torrent in torrents {
        assert_eq!(torrent.error, None);
        assert_eq!(torrent.downloads.len(), 3);
        for download in torrent.downloads {
            assert!(download.completed.is_some());
            assert_eq!(download.error, None);
        }
    }
    assert!(test.engine.inner.registry.active_ids().is_empty());
    assert_eq!(test.fake.torrents().len(), TORRENTS - TORRENTS / 5);
    test.engine.shutdown().await;
}
