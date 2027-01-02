use std::path::Path;

use sqlx::{ConnectOptions, SqliteConnection, sqlite::SqliteConnectOptions};

use super::*;
use crate::Store;

async fn connect(path: &Path) -> SqliteConnection {
    SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .foreign_keys(false)
        .connect()
        .await
        .expect("connect")
}

/// Brings the database to the state right after migration `last`.
async fn migrate_through(connection: &mut SqliteConnection, last: &str) {
    let position = MIGRATIONS
        .iter()
        .position(|migration| migration.id == last)
        .expect("known migration");
    upgrade(connection, &MIGRATIONS[..=position])
        .await
        .expect("migrations apply");
}

async fn execute(connection: &mut SqliteConnection, sql: &'static str) {
    sqlx::raw_sql(sql)
        .execute(connection)
        .await
        .expect("sql runs");
}

async fn history(connection: &mut SqliteConnection) -> Vec<(String, String)> {
    sqlx::query_as(
        r#"SELECT "MigrationId", "ProductVersion" FROM "__EFMigrationsHistory" ORDER BY 1"#,
    )
    .fetch_all(connection)
    .await
    .expect("history")
}

async fn columns(connection: &mut SqliteConnection, table: &str) -> Vec<String> {
    sqlx::query_scalar("SELECT name FROM pragma_table_info(?) ORDER BY name")
        .bind(table)
        .fetch_all(connection)
        .await
        .expect("table info")
}

async fn reopen(path: &Path) -> Result<()> {
    Store::open(path).await?.close().await;
    Ok(())
}

#[tokio::test]
async fn empty_database_records_every_migration() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("rd-client.db");
    reopen(&path).await.expect("open");
    let expected: Vec<(String, String)> = MIGRATIONS
        .iter()
        .map(|migration| (migration.id.to_owned(), PRODUCT_VERSION.to_owned()))
        .collect();
    assert_eq!(history(&mut connect(&path).await).await, expected);
}

#[tokio::test]
async fn reopening_applies_nothing_twice() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("rd-client.db");
    reopen(&path).await.expect("first open");
    reopen(&path).await.expect("second open");
    assert_eq!(
        history(&mut connect(&path).await).await.len(),
        MIGRATIONS.len()
    );
}

#[tokio::test]
async fn tables_without_history_are_refused() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("rd-client.db");
    execute(&mut connect(&path).await, "CREATE TABLE Other (Id INTEGER)").await;
    let error = reopen(&path).await.expect_err("refused");
    assert!(
        matches!(error, StoreError::UnversionedDatabase),
        "{error:?}"
    );
}

#[tokio::test]
async fn unknown_migrations_are_refused() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("rd-client.db");
    reopen(&path).await.expect("open");
    execute(
        &mut connect(&path).await,
        r#"INSERT INTO "__EFMigrationsHistory" VALUES ('29990101000000_Future', '99.0.0')"#,
    )
    .await;
    let error = reopen(&path).await.expect_err("refused");
    assert!(
        matches!(&error, StoreError::NewerDatabase { migration } if migration == "29990101000000_Future"),
        "{error:?}"
    );
}

#[tokio::test]
async fn a_failed_migration_keeps_the_previous_state() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("rd-client.db");
    let mut connection = connect(&path).await;
    migrate_through(&mut connection, "20210110025102_Initial").await;
    execute(
        &mut connection,
        r#"ALTER TABLE "Downloads" ADD "Path" TEXT NULL"#,
    )
    .await;

    let error = reopen(&path).await.expect_err("migration fails");
    assert!(
        matches!(
            error,
            StoreError::Migration {
                migration: "20210311002748_Downloads_Add_Path",
                ..
            }
        ),
        "{error:?}"
    );
    let ids: Vec<String> = history(&mut connection)
        .await
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    assert_eq!(ids, ["20210110025102_Initial"]);
}

#[tokio::test]
async fn rebuilt_tables_keep_their_rows() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("rd-client.db");
    let mut connection = connect(&path).await;
    migrate_through(&mut connection, "20210110025102_Initial").await;
    execute(
        &mut connection,
        r#"INSERT INTO "Torrents" ("TorrentId", "Hash", "Added", "AutoDownload", "AutoUnpack",
               "AutoDelete", "RdSize", "RdSplit", "RdProgress", "RdStatus", "RdAdded", "RdName")
           VALUES ('0A5B6F4C-58E1-4D47-9D6F-3C6D7C8E9F10', 'abc', '2021-01-10 02:51:02+00:00',
               1, 1, 1, 10, 2, 100, 4, '2021-01-10 02:51:02+00:00', 'Name');
           INSERT INTO "Downloads" ("DownloadId", "TorrentId", "Link", "Added")
           VALUES ('1A5B6F4C-58E1-4D47-9D6F-3C6D7C8E9F10', '0A5B6F4C-58E1-4D47-9D6F-3C6D7C8E9F10',
               'https://host/file', '2021-01-10 02:51:03+00:00');"#,
    )
    .await;

    reopen(&path).await.expect("upgrade");

    let torrent_columns = columns(&mut connection, "Torrents").await;
    for dropped in ["AutoDownload", "AutoUnpack", "AutoDelete"] {
        assert!(
            !torrent_columns.iter().any(|column| column == dropped),
            "{dropped} dropped"
        );
    }
    let row: (String, String, i64, i64, i64) = sqlx::query_as(
        r#"SELECT "Hash", "RdName", "IsFile", "DownloadAction", "RetryCount" FROM "Torrents""#,
    )
    .fetch_one(&mut connection)
    .await
    .expect("torrent survives");
    assert_eq!(row, ("abc".to_owned(), "Name".to_owned(), 0, 0, 0));
    let download: (String, i64) = sqlx::query_as(r#"SELECT "Link", "RetryCount" FROM "Downloads""#)
        .fetch_one(&mut connection)
        .await
        .expect("download survives");
    assert_eq!(download, ("https://host/file".to_owned(), 0));
}

async fn settings(connection: &mut SqliteConnection) -> Vec<(String, Option<String>)> {
    sqlx::query_as(r#"SELECT "SettingId", "Value" FROM "Settings" ORDER BY 1"#)
        .fetch_all(connection)
        .await
        .expect("settings")
}

#[tokio::test]
async fn setting_keys_are_grouped_and_booleans_spelled_out() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("rd-client.db");
    let mut connection = connect(&path).await;
    migrate_through(&mut connection, "20210110025102_Initial").await;
    execute(
        &mut connection,
        r#"INSERT INTO "Settings" ("SettingId", "Value", "Type") VALUES
               ('DownloadPath', '/downloads', 'String'),
               ('RealDebridApiKey', 'KEY', 'String'),
               ('ProviderAutoImport', '1', 'Boolean'),
               ('ProviderAutoDelete', '0', 'Boolean'),
               ('OnlyDownloadAvailableFiles', 'True', 'Boolean'),
               ('ProviderAutoImportCategory', NULL, 'String'),
               ('TempPath', '/tmp', 'String'),
               ('Unrelated', 'x', NULL)"#,
    )
    .await;

    reopen(&path).await.expect("upgrade");

    assert_eq!(
        columns(&mut connection, "Settings").await,
        ["SettingId", "Value"]
    );
    let expected = [
        ("DownloadClient:DownloadPath", Some("/downloads")),
        ("DownloadClient:TempPath", Some("/tmp")),
        ("Provider:ApiKey", Some("KEY")),
        ("Provider:AutoDelete", Some("False")),
        ("Provider:AutoImport", Some("True")),
        ("Provider:Default:Category", None),
        ("Provider:Default:OnlyDownloadAvailableFiles", Some("True")),
        ("Unrelated", Some("x")),
    ]
    .map(|(key, value)| (key.to_owned(), value.map(str::to_owned)));
    assert_eq!(settings(&mut connection).await, expected);
}

#[tokio::test]
async fn missing_hashes_and_paths_become_empty_and_provider_fields_nullable() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("rd-client.db");
    let mut connection = connect(&path).await;
    migrate_through(&mut connection, "20220513175547_Settings_Migrate").await;
    execute(
        &mut connection,
        r#"INSERT INTO "Torrents" ("TorrentId", "Added", "DownloadAction", "DownloadMinSize",
               "FinishedAction", "IsFile", "RdAdded", "RdProgress", "RdSize", "RdSplit", "RdStatus")
           VALUES ('0A5B6F4C-58E1-4D47-9D6F-3C6D7C8E9F10', '2022-05-14 01:05:31+00:00', 2, 5, 1, 0,
               '2022-05-14 01:05:31+00:00', 100, 10, 2, 4);
           INSERT INTO "Downloads" ("DownloadId", "TorrentId", "Added")
           VALUES ('1A5B6F4C-58E1-4D47-9D6F-3C6D7C8E9F10', '0A5B6F4C-58E1-4D47-9D6F-3C6D7C8E9F10',
               '2022-05-14 01:05:32+00:00');"#,
    )
    .await;

    reopen(&path).await.expect("upgrade");

    let torrent: (String, i64, i64, i64, i64, i64, i64) = sqlx::query_as(
        r#"SELECT "Hash", "DownloadAction", "DownloadMinSize", "HostDownloadAction",
               "DownloadClient", "FinishedActionDelay", "Type" FROM "Torrents""#,
    )
    .fetch_one(&mut connection)
    .await
    .expect("torrent survives");
    assert_eq!(torrent, (String::new(), 2, 5, 0, 0, 0, 0));
    let download: (String, Option<String>) =
        sqlx::query_as(r#"SELECT "Path", "FileName" FROM "Downloads""#)
            .fetch_one(&mut connection)
            .await
            .expect("download survives");
    assert_eq!(download, (String::new(), None));
    execute(
        &mut connection,
        r#"UPDATE "Torrents" SET "RdAdded" = NULL, "RdProgress" = NULL, "RdSize" = NULL,
               "RdSplit" = NULL, "RdStatus" = NULL"#,
    )
    .await;
}

#[tokio::test]
async fn stored_enum_numbers_follow_the_renumbered_values() {
    let cases = [
        ("0", "0", "1"),
        ("1", "0", "3"),
        ("2", "0", "4"),
        ("3", "2", "0"),
        ("4", "3", "0"),
        ("Bezzad", "Bezzad", "Error"),
    ];
    for (client, expected_client, log_level) in cases {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("rd-client.db");
        let mut connection = connect(&path).await;
        migrate_through(&mut connection, "20220513175547_Settings_Migrate").await;
        sqlx::query(
            r#"INSERT INTO "Settings" VALUES ('DownloadClient:Client', ?), ('General:LogLevel', ?)"#,
        )
        .bind(client)
        .bind(log_level)
        .execute(&mut connection)
        .await
        .expect("insert settings");

        reopen(&path).await.expect("upgrade");

        let expected_log_level = if log_level == "0" { "1" } else { log_level };
        let expected = [
            ("DownloadClient:Client", expected_client),
            ("General:LogLevel", expected_log_level),
        ]
        .map(|(key, value)| (key.to_owned(), Some(value.to_owned())));
        assert_eq!(settings(&mut connection).await, expected, "client {client}");
    }
}

#[tokio::test]
async fn duplicate_downloads_keep_the_oldest_row_and_become_unique() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("rd-client.db");
    let mut connection = connect(&path).await;
    migrate_through(&mut connection, "20251224022148_AddDownloadTypeToTorrent").await;
    execute(
        &mut connection,
        r#"INSERT INTO "Torrents" ("TorrentId", "Hash", "Added", "DeleteOnError", "DownloadAction",
               "DownloadClient", "DownloadMinSize", "DownloadRetryAttempts", "FinishedAction",
               "FinishedActionDelay", "HostDownloadAction", "IsFile", "Lifetime", "RetryCount",
               "TorrentRetryAttempts", "Type")
           VALUES ('0A5B6F4C-58E1-4D47-9D6F-3C6D7C8E9F10', 'abc', '2026-04-23 03:17:19+00:00',
               0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0);
           INSERT INTO "Downloads" ("DownloadId", "TorrentId", "Path", "Added", "RetryCount") VALUES
               ('00000000-0000-0000-0000-00000000000C', '0A5B6F4C-58E1-4D47-9D6F-3C6D7C8E9F10',
                   'https://host/a', '2026-04-23 03:17:19+00:00', 1),
               ('00000000-0000-0000-0000-00000000000B', '0A5B6F4C-58E1-4D47-9D6F-3C6D7C8E9F10',
                   'https://host/a', '2026-04-23 03:17:20+00:00', 2),
               ('00000000-0000-0000-0000-00000000000A', '0A5B6F4C-58E1-4D47-9D6F-3C6D7C8E9F10',
                   'https://host/b', '2026-04-23 03:17:21+00:00', 3);"#,
    )
    .await;

    reopen(&path).await.expect("upgrade");

    let kept: Vec<(String, i64)> =
        sqlx::query_as(r#"SELECT "Path", "RetryCount" FROM "Downloads" ORDER BY "Path""#)
            .fetch_all(&mut connection)
            .await
            .expect("downloads");
    assert_eq!(
        kept,
        [
            ("https://host/a".to_owned(), 1),
            ("https://host/b".to_owned(), 3)
        ]
    );
    let indexes: Vec<(String, i64)> = sqlx::query_as(
        r#"SELECT name, "unique" FROM pragma_index_list('Downloads') WHERE origin = 'c'"#,
    )
    .fetch_all(&mut connection)
    .await
    .expect("indexes");
    assert_eq!(indexes, [("IX_Downloads_TorrentId_Path".to_owned(), 1)]);
}

#[tokio::test]
async fn sources_move_to_the_payload_table() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("rd-client.db");
    let mut connection = connect(&path).await;
    migrate_through(
        &mut connection,
        "20260423031719_Downloads_Add_TorrentIdPath_Unique",
    )
    .await;
    for (id, source) in [
        (
            "0A5B6F4C-58E1-4D47-9D6F-3C6D7C8E9F10",
            Some("magnet:?xt=urn:btih:legacy-hash"),
        ),
        ("1A5B6F4C-58E1-4D47-9D6F-3C6D7C8E9F10", Some("")),
        ("2A5B6F4C-58E1-4D47-9D6F-3C6D7C8E9F10", None),
    ] {
        sqlx::query(
            r#"INSERT INTO "Torrents" ("TorrentId", "Hash", "DownloadAction", "FinishedAction",
                   "FinishedActionDelay", "HostDownloadAction", "DownloadMinSize", "DownloadClient",
                   "Added", "Type", "FileOrMagnet", "IsFile", "RetryCount", "DownloadRetryAttempts",
                   "TorrentRetryAttempts", "DeleteOnError", "Lifetime", "RdName")
               VALUES (?, 'legacy-hash', 0, 0, 0, 0, 0, 0, '2026-05-28 16:30:00+00:00', 0, ?, 0,
                   0, 0, 0, 0, 0, 'Legacy')"#,
        )
        .bind(id)
        .bind(source)
        .execute(&mut connection)
        .await
        .expect("insert torrent");
    }

    reopen(&path).await.expect("upgrade");

    let payloads: Vec<(String, String)> =
        sqlx::query_as(r#"SELECT "TorrentId", "Content" FROM "TorrentPayloads" ORDER BY 1"#)
            .fetch_all(&mut connection)
            .await
            .expect("payloads");
    let expected = [
        (
            "0A5B6F4C-58E1-4D47-9D6F-3C6D7C8E9F10",
            "magnet:?xt=urn:btih:legacy-hash",
        ),
        ("1A5B6F4C-58E1-4D47-9D6F-3C6D7C8E9F10", ""),
    ]
    .map(|(id, content)| (id.to_owned(), content.to_owned()));
    assert_eq!(payloads, expected);
    let torrent_columns = columns(&mut connection, "Torrents").await;
    assert!(
        !torrent_columns
            .iter()
            .any(|column| column == "FileOrMagnet")
    );
    assert_eq!(torrent_columns.len(), 39);
    let references: Vec<(String, String)> = sqlx::query_as(
        r#"SELECT "table", on_delete FROM pragma_foreign_key_list('Downloads')
           UNION ALL SELECT "table", on_delete FROM pragma_foreign_key_list('TorrentPayloads')"#,
    )
    .fetch_all(&mut connection)
    .await
    .expect("foreign keys");
    let expected = [("Torrents", "RESTRICT"), ("Torrents", "NO ACTION")]
        .map(|(table, action)| (table.to_owned(), action.to_owned()));
    assert_eq!(references, expected);
}

/// Inserts a torrent with only the columns every layout since
/// `20250706204358_AddFinishedActionDelay` requires, setting `Type` once the
/// payload migration made it mandatory.
async fn insert_torrent_with_client(connection: &mut SqliteConnection, id: &str, client: i64) {
    let typed = columns(connection, "Torrents")
        .await
        .iter()
        .all(|column| column != "FileOrMagnet");
    let sql = if typed {
        r#"INSERT INTO "Torrents" ("TorrentId", "Hash", "DownloadAction", "FinishedAction",
               "FinishedActionDelay", "HostDownloadAction", "DownloadMinSize", "DownloadClient",
               "Added", "IsFile", "RetryCount", "DownloadRetryAttempts",
               "TorrentRetryAttempts", "DeleteOnError", "Lifetime", "Type")
           VALUES (?, ?, 0, 0, 0, 0, 0, ?, '2025-01-01 00:00:00+00:00', 0, 0, 0, 0, 0, 0, 0)"#
    } else {
        r#"INSERT INTO "Torrents" ("TorrentId", "Hash", "DownloadAction", "FinishedAction",
               "FinishedActionDelay", "HostDownloadAction", "DownloadMinSize", "DownloadClient",
               "Added", "IsFile", "RetryCount", "DownloadRetryAttempts",
               "TorrentRetryAttempts", "DeleteOnError", "Lifetime")
           VALUES (?, ?, 0, 0, 0, 0, 0, ?, '2025-01-01 00:00:00+00:00', 0, 0, 0, 0, 0, 0)"#
    };
    sqlx::query(sql)
        .bind(id)
        .bind(id)
        .bind(client)
        .execute(connection)
        .await
        .expect("insert torrent");
}

async fn stored_clients(connection: &mut SqliteConnection) -> Vec<(String, i64)> {
    sqlx::query_as(r#"SELECT "TorrentId", "DownloadClient" FROM "Torrents" ORDER BY 1"#)
        .fetch_all(connection)
        .await
        .expect("clients")
}

#[tokio::test]
async fn legacy_download_clients_follow_the_renumbered_values_and_load() {
    use rdc_model::DownloadClient;

    // Upgraded from before the renumbering: every old value shifts down.
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("rd-client.db");
    let mut connection = connect(&path).await;
    migrate_through(&mut connection, "20250706204358_AddFinishedActionDelay").await;
    for (id, client) in [("a", 0), ("b", 1), ("c", 2), ("d", 3), ("e", 4)] {
        insert_torrent_with_client(&mut connection, id, client).await;
    }
    reopen(&path).await.expect("upgrade");
    let expected = [("a", 0), ("b", 0), ("c", 1), ("d", 2), ("e", 3)]
        .map(|(id, client)| (id.to_owned(), client));
    assert_eq!(stored_clients(&mut connection).await, expected);

    // Already renumbered by the original application: only Download Station
    // keeps a value that no longer exists, and it can only mean Download Station.
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("rd-client.db");
    let mut connection = connect(&path).await;
    migrate_through(
        &mut connection,
        "20260528163000_MoveSourcePayloadToPayloadTable",
    )
    .await;
    insert_torrent_with_client(&mut connection, "0A5B6F4C-58E1-4D47-9D6F-3C6D7C8E9F10", 4).await;
    let store = Store::open(&path).await.expect("upgrade");
    let torrents = store.torrents().list().await.expect("list");
    assert_eq!(torrents.len(), 1);
    assert_eq!(torrents[0].download_client, DownloadClient::DownloadStation);
    store.close().await;
}

#[tokio::test]
async fn unknown_download_clients_load_as_the_internal_downloader() {
    use rdc_model::DownloadClient;

    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("rd-client.db");
    reopen(&path).await.expect("create");
    let mut connection = connect(&path).await;
    insert_torrent_with_client(&mut connection, "0A5B6F4C-58E1-4D47-9D6F-3C6D7C8E9F10", 9).await;
    let store = Store::open(&path).await.expect("open");
    let torrents = store.torrents().list().await.expect("list");
    assert_eq!(torrents[0].download_client, DownloadClient::Internal);
    store.close().await;
}

async fn layout(
    connection: &mut SqliteConnection,
) -> Vec<(String, String, String, Option<String>)> {
    sqlx::query_as("SELECT type, name, tbl_name, sql FROM sqlite_master ORDER BY type, name")
        .fetch_all(connection)
        .await
        .expect("schema")
}

#[tokio::test]
async fn new_databases_get_the_layout_left_by_every_migration() {
    let dir = tempfile::tempdir().expect("temp dir");
    let created = dir.path().join("created.db");
    let replayed = dir.path().join("replayed.db");
    reopen(&created).await.expect("create");
    let mut replayed = connect(&replayed).await;
    upgrade(&mut replayed, MIGRATIONS).await.expect("replay");

    let mut created = connect(&created).await;
    assert_eq!(layout(&mut created).await, layout(&mut replayed).await);
    assert_eq!(history(&mut created).await, history(&mut replayed).await);
}

#[tokio::test]
async fn new_databases_have_the_expected_tables_and_indexes() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("rd-client.db");
    reopen(&path).await.expect("create");
    let names: Vec<(String, String)> = sqlx::query_as(
        "SELECT type, name FROM sqlite_master WHERE name NOT LIKE 'sqlite%' ORDER BY type, name",
    )
    .fetch_all(&mut connect(&path).await)
    .await
    .expect("names");
    let expected = [
        ("index", "EmailIndex"),
        ("index", "IX_AspNetRoleClaims_RoleId"),
        ("index", "IX_AspNetUserClaims_UserId"),
        ("index", "IX_AspNetUserLogins_UserId"),
        ("index", "IX_AspNetUserRoles_RoleId"),
        ("index", "IX_Downloads_TorrentId_Path"),
        ("index", "IX_Torrents_Hash"),
        ("index", "IX_Torrents_Incomplete"),
        ("index", "RoleNameIndex"),
        ("index", "UserNameIndex"),
        ("table", "AspNetRoleClaims"),
        ("table", "AspNetRoles"),
        ("table", "AspNetUserClaims"),
        ("table", "AspNetUserLogins"),
        ("table", "AspNetUserRoles"),
        ("table", "AspNetUserTokens"),
        ("table", "AspNetUsers"),
        ("table", "Downloads"),
        ("table", "SeedJobs"),
        ("table", "Settings"),
        ("table", "TorrentPayloads"),
        ("table", "Torrents"),
        ("table", "__EFMigrationsHistory"),
    ]
    .map(|(kind, name)| (kind.to_owned(), name.to_owned()));
    assert_eq!(names, expected);
}

#[tokio::test]
async fn replaying_every_migration_keeps_existing_data() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("rd-client.db");
    let mut connection = connect(&path).await;
    migrate_through(&mut connection, "20210110025102_Initial").await;
    execute(
        &mut connection,
        r#"INSERT INTO "Torrents" ("TorrentId", "Hash", "Category", "Added", "Completed",
               "AutoDownload", "AutoUnpack", "AutoDelete", "RdId", "RdName", "RdSize", "RdHost",
               "RdSplit", "RdProgress", "RdStatus", "RdStatusRaw", "RdAdded", "RdEnded", "RdSpeed",
               "RdSeeders", "RdFiles")
           VALUES ('0A5B6F4C-58E1-4D47-9D6F-3C6D7C8E9F10', 'abc', 'tv', '2021-01-10 02:51:02+00:00',
               '2021-01-11 02:51:02+00:00', 1, 0, 1, 'RD1', 'Name', 10, 'host', 2, 100, 4,
               'downloaded', '2021-01-10 02:51:02+00:00', '2021-01-10 03:51:02+00:00', 5, 6, '[]');
           INSERT INTO "Downloads" ("DownloadId", "TorrentId", "Link", "Added", "Completed", "Error")
           VALUES ('1A5B6F4C-58E1-4D47-9D6F-3C6D7C8E9F10', '0A5B6F4C-58E1-4D47-9D6F-3C6D7C8E9F10',
               'https://host/file', '2021-01-10 02:51:03+00:00', '2021-01-10 04:51:03+00:00', 'boom');
           INSERT INTO "Settings" ("SettingId", "Value", "Type") VALUES ('LogLevel', '0', 'Enum');
           INSERT INTO "AspNetUsers" ("Id", "UserName", "NormalizedUserName", "EmailConfirmed",
               "PasswordHash", "SecurityStamp", "PhoneNumberConfirmed", "TwoFactorEnabled",
               "LockoutEnabled", "AccessFailedCount")
           VALUES ('c0ffee00-0000-0000-0000-000000000000', 'admin', 'ADMIN', 0, 'HASH', 'STAMP', 0,
               0, 1, 0);"#,
    )
    .await;

    reopen(&path).await.expect("upgrade");

    let torrent: (String, String, String, String, String, i64, i64, String) = sqlx::query_as(
        r#"SELECT "Hash", "Category", "Completed", "RdId", "RdName", "RdSize", "RdStatus", "RdFiles"
           FROM "Torrents""#,
    )
    .fetch_one(&mut connection)
    .await
    .expect("torrent survives");
    assert_eq!(
        torrent,
        (
            "abc".to_owned(),
            "tv".to_owned(),
            "2021-01-11 02:51:02+00:00".to_owned(),
            "RD1".to_owned(),
            "Name".to_owned(),
            10,
            4,
            "[]".to_owned()
        )
    );
    let download: (String, String, String, String) =
        sqlx::query_as(r#"SELECT "TorrentId", "Path", "Link", "Error" FROM "Downloads""#)
            .fetch_one(&mut connection)
            .await
            .expect("download survives");
    assert_eq!(
        download,
        (
            "0A5B6F4C-58E1-4D47-9D6F-3C6D7C8E9F10".to_owned(),
            String::new(),
            "https://host/file".to_owned(),
            "boom".to_owned()
        )
    );
    assert_eq!(
        settings(&mut connection).await,
        [("General:LogLevel".to_owned(), Some("1".to_owned()))]
    );
    let user: (String, String) =
        sqlx::query_as(r#"SELECT "NormalizedUserName", "PasswordHash" FROM "AspNetUsers""#)
            .fetch_one(&mut connection)
            .await
            .expect("user survives");
    assert_eq!(user, ("ADMIN".to_owned(), "HASH".to_owned()));
    let payloads: i64 = sqlx::query_scalar(r#"SELECT COUNT(*) FROM "TorrentPayloads""#)
        .fetch_one(&mut connection)
        .await
        .expect("payload count");
    assert_eq!(payloads, 0);
    assert_eq!(history(&mut connection).await.len(), MIGRATIONS.len());
}
