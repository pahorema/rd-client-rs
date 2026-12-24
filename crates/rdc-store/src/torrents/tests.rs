use jiff::Timestamp;
use rdc_model::{
    DownloadClient, Provider, TorrentDownloadAction, TorrentFinishedAction,
    TorrentHostDownloadAction, TorrentStatus,
};

use super::*;
use crate::{
    StoreError,
    test_support::{execute, insert_download_row, insert_torrent_row, temp_store},
};

const FIRST: &str = "0A5B6F4C-58E1-4D47-9D6F-3C6D7C8E9F10";
const SECOND: &str = "1A5B6F4C-58E1-4D47-9D6F-3C6D7C8E9F10";
const THIRD: &str = "2A5B6F4C-58E1-4D47-9D6F-3C6D7C8E9F10";
const FOURTH: &str = "3A5B6F4C-58E1-4D47-9D6F-3C6D7C8E9F10";

fn id(text: &str) -> Uuid {
    Uuid::parse_str(text).expect("valid uuid")
}

fn instant(text: &str) -> Timestamp {
    text.parse().expect("valid instant")
}

#[tokio::test]
async fn live_reader_tracks_commits_not_uncommitted_writes_or_failed_reads() {
    let (_dir, store) = temp_store().await;
    let mut reader = store.torrents().reader().await.unwrap();
    assert_eq!(reader.poll().await.unwrap(), Some(vec![]));
    assert_eq!(reader.poll().await.unwrap(), None);

    insert_torrent_row(&store.pool, FIRST, "a", "2026-01-01 10:00:00+00:00", 0).await;
    assert_eq!(reader.poll().await.unwrap().unwrap()[0].hash, "a");
    let mut tx = store.pool.begin().await.unwrap();
    sqlx::query(r#"UPDATE "Torrents" SET "RdStatus" = 42"#)
        .execute(&mut *tx)
        .await
        .unwrap();
    assert_eq!(reader.poll().await.unwrap(), None);
    tx.commit().await.unwrap();
    for _ in 0..2 {
        assert!(reader.poll().await.is_err());
    }
    execute(&store.pool, r#"UPDATE "Torrents" SET "RdStatus" = NULL"#).await;
    assert!(reader.poll().await.unwrap().is_some());
    insert_download_row(&store.pool, SECOND, FIRST, "https://host/1").await;
    assert_eq!(
        reader.poll().await.unwrap().unwrap()[0].downloads[0].download_id,
        id(SECOND)
    );
    assert_eq!(reader.poll().await.unwrap(), None);
    store.torrents().delete(id(FIRST)).await.unwrap();
    assert_eq!(reader.poll().await.unwrap(), Some(vec![]));
}

#[tokio::test]
async fn categories_preserve_case_and_ignore_hidden_rows() {
    let (_dir, store) = temp_store().await;
    for (key, category, kind) in [
        (FIRST, "TV", 0),
        (SECOND, "tv", 0),
        (THIRD, "tv", 0),
        (FOURTH, "hidden", 1),
    ] {
        insert_torrent_row(&store.pool, key, key, "2026-01-01 10:00:00+00:00", kind).await;
        sqlx::query(r#"UPDATE "Torrents" SET "Category" = ? WHERE "TorrentId" = ?"#)
            .bind(category)
            .bind(key)
            .execute(&store.pool)
            .await
            .unwrap();
    }
    let mut names = store.torrents().categories().await.unwrap();
    names.sort();
    assert_eq!(names, ["TV", "tv"]);
}

#[tokio::test]
async fn list_orders_by_priority_then_added_instant() {
    let (_dir, store) = temp_store().await;
    let pool = &store.pool;
    insert_torrent_row(pool, FIRST, "a", "2026-01-01 10:00:00+00:00", 0).await;
    insert_torrent_row(pool, SECOND, "b", "2026-01-01 11:00:00+02:00", 0).await;
    insert_torrent_row(pool, THIRD, "c", "2026-01-01 09:30:00+00:00", 0).await;
    insert_torrent_row(pool, FOURTH, "d", "2026-01-01 08:00:00+00:00", 0).await;
    execute(
        pool,
        r#"UPDATE "Torrents" SET "Priority" = 1
           WHERE "TorrentId" IN ('1A5B6F4C-58E1-4D47-9D6F-3C6D7C8E9F10',
                                 '2A5B6F4C-58E1-4D47-9D6F-3C6D7C8E9F10')"#,
    )
    .await;

    let hashes: Vec<String> = store
        .torrents()
        .list()
        .await
        .expect("list")
        .into_iter()
        .map(|torrent| torrent.hash)
        .collect();
    // 11:00+02:00 is 09:00 UTC, before 09:30 UTC; torrents without a
    // priority come last.
    assert_eq!(hashes, ["b", "c", "d", "a"]);
}

#[tokio::test]
async fn single_hash_preserves_duplicate_rows_global_positions_and_categories() {
    let (_dir, store) = temp_store().await;
    let pool = &store.pool;
    insert_torrent_row(pool, FIRST, "ABC", "2026-01-01 10:00:00+00:00", 0).await;
    insert_torrent_row(pool, SECOND, "other", "2026-01-01 11:00:00+02:00", 0).await;
    insert_torrent_row(pool, THIRD, "abc", "2026-01-01 10:00:00+00:00", 0).await;
    insert_torrent_row(pool, FOURTH, "abc", "2026-01-01 08:00:00+00:00", 1).await;
    insert_download_row(pool, THIRD, THIRD, "https://host/3").await;
    store
        .torrents()
        .update_category(id(SECOND), Some("Films"))
        .await
        .unwrap();
    let (selected, queue) = store.torrents().list_by_hash("Abc").await.unwrap();
    assert_eq!(queue.positions, [2, 3]);
    assert!(queue.categories.contains("Films"));
    assert_eq!(selected[0].torrent_id, id(FIRST));
    assert_eq!(selected[1].downloads[0].path, "https://host/3");
    assert_eq!(
        store.torrents().list_by_hash("missing").await.unwrap().0,
        []
    );
}

#[tokio::test]
async fn list_groups_downloads_and_ignores_other_row_types() {
    let (_dir, store) = temp_store().await;
    let pool = &store.pool;
    insert_torrent_row(pool, FIRST, "a", "2026-01-01 10:00:00+00:00", 0).await;
    insert_torrent_row(pool, SECOND, "b", "2026-01-01 11:00:00+00:00", 1).await;
    insert_download_row(pool, THIRD, FIRST, "https://host/1").await;
    insert_download_row(pool, FOURTH, SECOND, "https://host/2").await;
    execute(
        pool,
        r#"INSERT INTO "TorrentPayloads" VALUES ('0A5B6F4C-58E1-4D47-9D6F-3C6D7C8E9F10', 'magnet')"#,
    )
    .await;

    let torrents = store.torrents().list().await.expect("list");
    assert_eq!(torrents.len(), 1);
    assert_eq!(torrents[0].torrent_id, id(FIRST));
    assert_eq!(torrents[0].payload, None);
    let paths: Vec<&str> = torrents[0]
        .downloads
        .iter()
        .map(|d| d.path.as_str())
        .collect();
    assert_eq!(paths, ["https://host/1"]);
    assert_eq!(store.torrents().get(id(SECOND)).await.expect("get"), None);
    assert_eq!(
        store.torrents().payload(id(SECOND)).await.expect("payload"),
        None
    );
}

#[tokio::test]
async fn incomplete_listing_and_payloadless_get_skip_what_they_do_not_need() {
    let (_dir, store) = temp_store().await;
    let pool = &store.pool;
    insert_torrent_row(pool, FIRST, "a", "2026-01-01 10:00:00+00:00", 0).await;
    insert_torrent_row(pool, SECOND, "b", "2026-01-01 11:00:00+00:00", 0).await;
    insert_download_row(pool, THIRD, FIRST, "https://host/1").await;
    insert_download_row(pool, FOURTH, SECOND, "https://host/2").await;
    execute(
        pool,
        r#"UPDATE "Torrents" SET "Completed" = '2026-01-02 10:00:00+00:00'
           WHERE "TorrentId" = '0A5B6F4C-58E1-4D47-9D6F-3C6D7C8E9F10';
           INSERT INTO "TorrentPayloads" VALUES ('1A5B6F4C-58E1-4D47-9D6F-3C6D7C8E9F10', 'magnet')"#,
    )
    .await;

    let torrents = store.torrents().list_incomplete().await.expect("list");
    assert_eq!(torrents.len(), 1);
    assert_eq!(torrents[0].torrent_id, id(SECOND));
    assert_eq!(torrents[0].downloads.len(), 1);
    assert_eq!(torrents[0].downloads[0].path, "https://host/2");
    let state = store
        .torrents()
        .get_without_payload(id(SECOND))
        .await
        .expect("get")
        .expect("torrent");
    assert_eq!(state.payload, None);
    assert_eq!(state.downloads, torrents[0].downloads);
    let row = store
        .torrents()
        .get_row(id(SECOND))
        .await
        .expect("get row")
        .expect("torrent");
    assert_eq!(row.downloads, []);
    assert_eq!(
        Torrent {
            downloads: state.downloads.clone(),
            ..row
        },
        state
    );
}

#[tokio::test]
async fn lifecycle_queries_skip_inert_rows_but_retain_retry_and_cleanup_candidates() {
    let (_dir, store) = temp_store().await;
    let pool = &store.pool;
    for (key, hash) in [(FIRST, "a"), (SECOND, "b"), (THIRD, "c"), (FOURTH, "d")] {
        insert_torrent_row(pool, key, hash, "2026-01-01 10:00:00+00:00", 0).await;
    }
    insert_download_row(pool, FIRST, FIRST, "https://host/1").await;
    execute(pool, r#"
        UPDATE "Torrents" SET "Lifetime" = 10 WHERE "Hash" IN ('a', 'b');
        UPDATE "Torrents" SET "Completed" = "Added", "FinishedAction" = 2 WHERE "Hash" IN ('c', 'd');
        UPDATE "Torrents" SET "RdId" = 'remote', "Priority" = 1 WHERE "Hash" = 'c';
    "#).await;
    let rows = store.torrents();
    let hashes = |items: Vec<Torrent>| {
        assert!(
            items
                .iter()
                .all(|t| t.downloads.is_empty() && t.payload.is_none())
        );
        items.into_iter().map(|t| t.hash).collect::<Vec<_>>()
    };
    assert_eq!(
        hashes(rows.list_rows().await.unwrap()),
        ["c", "a", "b", "d"]
    );
    assert_eq!(hashes(rows.list_due().await.unwrap()), ["c", "b"]);
    execute(
        pool,
        r#"
        UPDATE "Torrents" SET "Retry" = "Added" WHERE "Hash" = 'a';
        UPDATE "Torrents" SET "Error" = 'failed' WHERE "Hash" IN ('c', 'd');
        UPDATE "Torrents" SET "DeleteOnError" = 1 WHERE "Hash" = 'd';
    "#,
    )
    .await;
    assert_eq!(hashes(rows.list_due().await.unwrap()), ["a", "b", "d"]);
}

#[tokio::test]
async fn get_decodes_every_column_with_downloads_and_payload() {
    let (_dir, store) = temp_store().await;
    let pool = &store.pool;
    insert_torrent_row(pool, FIRST, "abc", "2026-05-28 16:30:00.1234567+00:00", 0).await;
    execute(
        pool,
        r#"UPDATE "Torrents" SET "Category" = 'tv', "DownloadAction" = 2, "FinishedAction" = 3,
               "FinishedActionDelay" = 4, "HostDownloadAction" = 1, "DownloadMinSize" = 5,
               "IncludeRegex" = 'inc', "ExcludeRegex" = 'exc', "DownloadManualFiles" = 'a,b',
               "DownloadClient" = 3, "FilesSelected" = '2026-05-28T17:00:00',
               "Completed" = '2026-05-28 19:00:00+02:00', "Retry" = '2026-05-28 17:30:00+00:00',
               "IsFile" = 1, "Priority" = 7, "RetryCount" = 1, "DownloadRetryAttempts" = 3,
               "TorrentRetryAttempts" = 2, "DeleteOnError" = 6, "Lifetime" = 8, "Error" = 'oops',
               "ClientKind" = 3, "RdId" = 'rd1', "RdName" = 'Name', "RdSize" = 9000000000,
               "RdHost" = 'host', "RdSplit" = 10, "RdProgress" = 100, "RdStatus" = 99,
               "RdStatusRaw" = 'error', "RdAdded" = '2026-05-28 16:31:00+00:00',
               "RdEnded" = '2026-05-28 16:32:00+00:00', "RdSpeed" = 11, "RdSeeders" = 12,
               "RdFiles" = '[]';
           INSERT INTO "TorrentPayloads" VALUES ('0A5B6F4C-58E1-4D47-9D6F-3C6D7C8E9F10', 'BASE64');"#,
    )
    .await;
    insert_download_row(pool, SECOND, FIRST, "https://host/1").await;

    let torrent = store
        .torrents()
        .get(id(FIRST))
        .await
        .expect("get")
        .expect("found");
    let expected = Torrent {
        torrent_id: id(FIRST),
        hash: "abc".to_owned(),
        category: Some("tv".to_owned()),
        download_action: TorrentDownloadAction::DownloadManual,
        finished_action: TorrentFinishedAction::RemoveClient,
        finished_action_delay: 4,
        host_download_action: TorrentHostDownloadAction::DownloadNone,
        download_min_size: 5,
        include_regex: Some("inc".to_owned()),
        exclude_regex: Some("exc".to_owned()),
        download_manual_files: Some("a,b".to_owned()),
        download_client: DownloadClient::DownloadStation,
        added: instant("2026-05-28T16:30:00.1234567Z"),
        files_selected: Some(instant("2026-05-28T17:00:00Z")),
        completed: Some(instant("2026-05-28T17:00:00Z")),
        retry: Some(instant("2026-05-28T17:30:00Z")),
        is_file: true,
        priority: Some(7),
        retry_count: 1,
        download_retry_attempts: 3,
        torrent_retry_attempts: 2,
        delete_on_error: 6,
        lifetime: 8,
        error: Some("oops".to_owned()),
        client_kind: Some(Provider::TorBox),
        rd_id: Some("rd1".to_owned()),
        rd_name: Some("Name".to_owned()),
        rd_size: Some(9_000_000_000),
        rd_host: Some("host".to_owned()),
        rd_split: Some(10),
        rd_progress: Some(100),
        rd_status: Some(TorrentStatus::Error),
        rd_status_raw: Some("error".to_owned()),
        rd_added: Some(instant("2026-05-28T16:31:00Z")),
        rd_ended: Some(instant("2026-05-28T16:32:00Z")),
        rd_speed: Some(11),
        rd_seeders: Some(12),
        rd_files: Some("[]".to_owned()),
        downloads: Vec::new(),
        payload: Some("BASE64".to_owned()),
    };
    assert_eq!(
        Torrent {
            downloads: Vec::new(),
            ..torrent.clone()
        },
        expected
    );
    assert_eq!(torrent.downloads.len(), 1);
    assert_eq!(torrent.downloads[0].download_id, id(SECOND));
    assert_eq!(torrent.downloads[0].torrent_id, id(FIRST));
    assert_eq!(
        store.torrents().get(id(THIRD)).await.expect("get missing"),
        None
    );
}

#[tokio::test]
async fn find_by_hash_lowercases_the_input_and_skips_the_payload() {
    let (_dir, store) = temp_store().await;
    let pool = &store.pool;
    insert_torrent_row(pool, FIRST, "abcdef", "2026-01-01 10:00:00+00:00", 0).await;
    insert_torrent_row(pool, SECOND, "UPPER", "2026-01-01 10:00:00+00:00", 0).await;
    insert_download_row(pool, THIRD, FIRST, "https://host/1").await;
    execute(
        pool,
        r#"INSERT INTO "TorrentPayloads" VALUES ('0A5B6F4C-58E1-4D47-9D6F-3C6D7C8E9F10', 'magnet')"#,
    )
    .await;

    let torrents = store.torrents();
    let found = torrents
        .find_by_hash("ABCdef")
        .await
        .expect("find")
        .expect("found");
    assert_eq!(found.torrent_id, id(FIRST));
    assert_eq!(found.downloads.len(), 1);
    assert_eq!(found.payload, None);
    assert_eq!(torrents.find_by_hash("UPPER").await.expect("find"), None);
    assert_eq!(torrents.find_by_hash("missing").await.expect("find"), None);
    assert_eq!(
        torrents
            .payload(id(FIRST))
            .await
            .expect("payload")
            .as_deref(),
        Some("magnet")
    );
}

#[tokio::test]
async fn undecodable_values_are_reported() {
    let (_dir, store) = temp_store().await;
    insert_torrent_row(&store.pool, FIRST, "a", "2026-01-01 10:00:00+00:00", 0).await;
    execute(&store.pool, r#"UPDATE "Torrents" SET "RdStatus" = 42"#).await;
    let error = store.torrents().list().await.expect_err("invalid status");
    assert!(
        matches!(&error, StoreError::InvalidValue { column: "RdStatus", value } if value == "42"),
        "{error:?}"
    );
    execute(
        &store.pool,
        r#"UPDATE "Torrents" SET "RdStatus" = NULL, "Added" = 'yesterday'"#,
    )
    .await;
    let error = store
        .torrents()
        .list()
        .await
        .expect_err("invalid timestamp");
    assert!(
        matches!(
            error,
            StoreError::InvalidValue {
                column: "Added",
                ..
            }
        ),
        "{error:?}"
    );
}
