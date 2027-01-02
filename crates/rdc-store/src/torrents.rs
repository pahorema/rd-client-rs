//! Torrent rows with their downloads and payloads.
//!
//! Only torrent rows (`Type = 0`) are visible; other row types of the
//! existing database layout are ignored by every operation.

#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};

use rdc_model::{Download, Torrent};
use sqlx::{
    Connection, Row as _, Sqlite, SqliteConnection, SqlitePool, pool::PoolConnection,
    sqlite::SqliteRow,
};
use uuid::Uuid;

use crate::{
    codec,
    downloads::{self, download_columns},
    error::Result,
    row,
};

/// Every column of `Torrents` but `Type`, in [`from_row`] order.
macro_rules! torrent_columns {
    () => {
        r#""TorrentId", "Hash", "Category", "DownloadAction", "FinishedAction",
        "FinishedActionDelay", "HostDownloadAction", "DownloadMinSize", "IncludeRegex",
        "ExcludeRegex", "DownloadManualFiles", "DownloadClient", "Added", "FilesSelected",
        "Completed", "Retry", "IsFile", "Priority", "RetryCount", "DownloadRetryAttempts",
        "TorrentRetryAttempts", "DeleteOnError", "Lifetime", "Error", "ClientKind", "RdId",
        "RdName", "RdSize", "RdHost", "RdSplit", "RdProgress", "RdStatus", "RdStatusRaw",
        "RdAdded", "RdEnded", "RdSpeed", "RdSeeders", "RdFiles""#
    };
}

mod seeding;
mod writes;

pub use self::writes::{NewTorrent, RetryOnError};

const ALL_ROWS: &str = concat!(
    "SELECT ",
    torrent_columns!(),
    r#" FROM "Torrents" WHERE "Type" = 0 ORDER BY rowid"#
);

const ALL_DOWNLOADS: &str = concat!(
    "SELECT ",
    download_columns!(),
    r#" FROM "Downloads" WHERE "TorrentId" IN
        (SELECT "TorrentId" FROM "Torrents" WHERE "Type" = 0) ORDER BY rowid"#
);

/// Change-aware reader for one shared live feed. Holds one pooled connection
/// but no transaction between polls, so it never pins the WAL while idle.
#[derive(Debug)]
pub struct TorrentReader {
    connection: PoolConnection<Sqlite>,
    version: Option<i64>,
}

impl TorrentReader {
    /// Returns the full list initially and after a database commit. A commit
    /// unrelated to torrents may also cause a refresh.
    pub async fn poll(&mut self) -> Result<Option<Vec<Torrent>>> {
        // data_version is local to this connection and only changes on writes
        // by *other* connections. Sample before reading: a racing commit can
        // cause an extra refresh but cannot be lost, even on a failed read.
        let version = sqlx::query_scalar("PRAGMA data_version")
            .fetch_one(&mut *self.connection)
            .await?;
        if self.version == Some(version) {
            return Ok(None);
        }
        let rows = list_matching(&mut self.connection, ALL_ROWS, ALL_DOWNLOADS).await?;
        self.version = Some(version);
        Ok(Some(rows))
    }
}

fn decode_rows(rows: Vec<SqliteRow>) -> Result<Vec<Torrent>> {
    let mut torrents = Vec::with_capacity(rows.len());
    for row in rows {
        torrents.push(from_row(&row)?);
    }
    // Timestamps may have different offsets; SQL text ordering is not chronological.
    torrents.sort_by_key(|torrent| (torrent.priority.unwrap_or(NO_PRIORITY), torrent.added));
    Ok(torrents)
}

/// Global queue context for a filtered torrent list.
#[derive(Debug, Default)]
pub struct QueueContext {
    /// One-based positions in the unfiltered list, in the order of the returned rows.
    pub positions: Vec<usize>,
    /// Category directories that a filtered result must not mistake for content.
    pub categories: HashSet<String>,
}

/// Sort key of torrents without a priority.
const NO_PRIORITY: i32 = 9999;

/// Torrent operations; obtained from [`Store::torrents`](crate::Store::torrents).
#[derive(Debug, Clone, Copy)]
pub struct Torrents<'store> {
    pool: &'store SqlitePool,
}

impl<'store> Torrents<'store> {
    pub(crate) fn new(pool: &'store SqlitePool) -> Self {
        Self { pool }
    }

    /// Every torrent with its downloads but without its payload, ordered by
    /// priority (lower first, none last) and then by when it was added.
    ///
    /// # Errors
    ///
    /// Fails on database errors and undecodable rows.
    pub async fn list(&self) -> Result<Vec<Torrent>> {
        list_matching(&mut *self.pool.acquire().await?, ALL_ROWS, ALL_DOWNLOADS).await
    }

    /// Starts a live reader. Drop it when the last subscriber disconnects.
    pub async fn reader(&self) -> Result<TorrentReader> {
        Ok(TorrentReader {
            connection: self.pool.acquire().await?,
            version: None,
        })
    }

    /// Distinct category names without loading any provider metadata or downloads.
    pub async fn categories(&self) -> Result<Vec<String>> {
        Ok(sqlx::query_scalar(
            r#"SELECT DISTINCT "Category" FROM "Torrents" WHERE "Type" = 0 AND "Category" IS NOT NULL"#,
        )
        .fetch_all(self.pool)
        .await?)
    }

    /// All visible rows in queue order, without downloads or payloads.
    pub async fn list_rows(&self) -> Result<Vec<Torrent>> {
        decode_rows(sqlx::query(ALL_ROWS).fetch_all(self.pool).await?)
    }

    /// Candidates for retry, expiry or delayed cleanup, without downloads or payloads.
    /// The engine evaluates deadlines against the decoded instants. Provider-only
    /// cleanup (action 2) is done once the remote id has been cleared.
    pub async fn list_due(&self) -> Result<Vec<Torrent>> {
        let rows = sqlx::query(concat!(
            "SELECT ",
            torrent_columns!(),
            r#" FROM "Torrents" AS t WHERE t."Type" = 0 AND (
                t."Retry" IS NOT NULL
                OR (t."Completed" IS NOT NULL AND t."Error" IS NOT NULL AND t."DeleteOnError" > 0)
                OR (t."Completed" IS NOT NULL AND t."Error" IS NULL AND t."FinishedAction" <> 0
                    AND NOT (t."FinishedAction" = 2 AND t."RdId" IS NULL))
                OR (t."Completed" IS NULL AND t."Lifetime" > 0 AND NOT EXISTS (
                    SELECT 1 FROM "Downloads" AS d WHERE d."TorrentId" = t."TorrentId"))
            ) ORDER BY t.rowid"#
        ))
        .fetch_all(self.pool)
        .await?;
        decode_rows(rows)
    }

    /// Whether there is a visible torrent to follow, without decoding the queue.
    pub async fn has_incomplete(&self) -> Result<bool> {
        Ok(sqlx::query_scalar(
            r#"SELECT EXISTS(SELECT 1 FROM "Torrents" WHERE "Type" = 0 AND "Completed" IS NULL)"#,
        )
        .fetch_one(self.pool)
        .await?)
    }

    /// Like [`list`](Self::list), restricted to torrents that are not
    /// completed.
    ///
    /// # Errors
    ///
    /// Fails on database errors and undecodable rows.
    pub async fn list_incomplete(&self) -> Result<Vec<Torrent>> {
        list_matching(
            &mut *self.pool.acquire().await?,
            concat!(
                "SELECT ",
                torrent_columns!(),
                r#" FROM "Torrents" WHERE "Type" = 0 AND "Completed" IS NULL ORDER BY rowid"#
            ),
            concat!(
                "SELECT ",
                download_columns!(),
                r#" FROM "Downloads" WHERE "TorrentId" IN
                    (SELECT "TorrentId" FROM "Torrents" WHERE "Type" = 0 AND "Completed" IS NULL)
                    ORDER BY rowid"#
            ),
        )
        .await
    }

    /// The torrent with this id, with its downloads and payload.
    ///
    /// # Errors
    ///
    /// Fails on database errors and undecodable rows.
    pub async fn get(&self, torrent_id: Uuid) -> Result<Option<Torrent>> {
        let Some(mut torrent) = self.get_without_payload(torrent_id).await? else {
            return Ok(None);
        };
        torrent.payload = self.payload(torrent_id).await?;
        Ok(Some(torrent))
    }

    /// The torrent with this id and its downloads, without its payload.
    ///
    /// # Errors
    ///
    /// Fails on database errors and undecodable rows.
    pub async fn get_without_payload(&self, torrent_id: Uuid) -> Result<Option<Torrent>> {
        let Some(mut torrent) = row_by_id(self.pool, torrent_id).await? else {
            return Ok(None);
        };
        torrent.downloads = self.downloads_of(torrent_id).await?;
        Ok(Some(torrent))
    }

    /// The torrent with this id alone, without its downloads and payload.
    ///
    /// # Errors
    ///
    /// Fails on database errors and undecodable rows.
    pub async fn get_row(&self, torrent_id: Uuid) -> Result<Option<Torrent>> {
        row_by_id(self.pool, torrent_id).await
    }

    /// Rows of one hash and their original queue positions. Only sort keys
    /// and categories are read for unrelated torrents, never files or links.
    /// Legacy rows may differ in hash case or have more than one match.
    pub async fn list_by_hash(&self, hash: &str) -> Result<(Vec<Torrent>, QueueContext)> {
        let mut tx = self.pool.begin().await?;
        let rows = sqlx::query(concat!(
            "SELECT ",
            torrent_columns!(),
            r#" FROM "Torrents" WHERE "Type" = 0 AND "Hash" = ? COLLATE NOCASE ORDER BY rowid"#
        ))
        .bind(hash)
        .fetch_all(&mut *tx)
        .await?;
        let mut torrents = decode_rows(rows)?;
        let mut context = QueueContext::default();
        if !torrents.is_empty() {
            let keys = sqlx::query(
                r#"SELECT "Priority", "Added", "Category", "Hash" = ? COLLATE NOCASE AS "Matched"
                   FROM "Torrents" WHERE "Type" = 0 ORDER BY rowid"#,
            )
            .bind(hash)
            .fetch_all(&mut *tx)
            .await?;
            let mut queue = Vec::with_capacity(keys.len());
            for key in keys {
                let priority = row::optional_int(&key, "Priority")?.unwrap_or(NO_PRIORITY);
                queue.push((
                    priority,
                    row::timestamp(&key, "Added")?,
                    row::flag(&key, "Matched")?,
                ));
                if let Some(name) = key.try_get::<Option<&str>, _>("Category")?
                    && !context.categories.contains(name)
                {
                    context.categories.insert(name.to_owned());
                }
            }
            queue.sort_by_key(|&(priority, added, _)| (priority, added));
            context.positions = queue
                .into_iter()
                .enumerate()
                .filter_map(|(i, (_, _, matched))| matched.then_some(i + 1))
                .collect();
            let files = sqlx::query(concat!(
                "SELECT ", download_columns!(),
                r#" FROM "Downloads" WHERE "TorrentId" IN
                    (SELECT "TorrentId" FROM "Torrents" WHERE "Type" = 0 AND "Hash" = ? COLLATE NOCASE)
                    ORDER BY rowid"#
            ))
            .bind(hash)
            .fetch_all(&mut *tx)
            .await?;
            attach_downloads(files, &mut torrents)?;
        }
        tx.commit().await?;
        Ok((torrents, context))
    }

    /// The first torrent whose hash equals `hash` lower-cased, with its
    /// downloads but without its payload.
    ///
    /// Hashes are stored lower-case and compared exactly.
    ///
    /// # Errors
    ///
    /// Fails on database errors and undecodable rows.
    pub async fn find_by_hash(&self, hash: &str) -> Result<Option<Torrent>> {
        let row = sqlx::query(concat!(
            "SELECT ",
            torrent_columns!(),
            r#" FROM "Torrents" WHERE "Hash" = ? AND "Type" = 0 ORDER BY rowid LIMIT 1"#
        ))
        .bind(hash.to_lowercase())
        .fetch_optional(self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let mut torrent = from_row(&row)?;
        torrent.downloads = self.downloads_of(torrent.torrent_id).await?;
        Ok(Some(torrent))
    }

    /// The payload of a torrent: its magnet link, or the base64 `.torrent`
    /// file when [`Torrent::is_file`] is set.
    ///
    /// # Errors
    ///
    /// Fails on database errors.
    pub async fn payload(&self, torrent_id: Uuid) -> Result<Option<String>> {
        let content = sqlx::query_scalar(
            r#"SELECT p."Content" FROM "TorrentPayloads" AS p
               JOIN "Torrents" AS t ON t."TorrentId" = p."TorrentId"
               WHERE p."TorrentId" = ? AND t."Type" = 0 LIMIT 1"#,
        )
        .bind(codec::uuid_text(torrent_id))
        .fetch_optional(self.pool)
        .await?;
        Ok(content)
    }

    async fn downloads_of(&self, torrent_id: Uuid) -> Result<Vec<Download>> {
        let rows = sqlx::query(concat!(
            "SELECT ",
            download_columns!(),
            r#" FROM "Downloads" WHERE "TorrentId" = ? ORDER BY rowid"#
        ))
        .bind(codec::uuid_text(torrent_id))
        .fetch_all(self.pool)
        .await?;
        rows.iter().map(downloads::from_row).collect()
    }
}

// Both queries must see the same commit, even if a writer completes or
// deletes a torrent between them. Never hold a write lock for this read.
async fn list_matching(
    connection: &mut SqliteConnection,
    torrents_sql: &'static str,
    downloads_sql: &'static str,
) -> Result<Vec<Torrent>> {
    let mut tx = connection.begin().await?;
    let mut torrents = decode_rows(sqlx::query(torrents_sql).fetch_all(&mut *tx).await?)?;
    if !torrents.is_empty() {
        let rows = sqlx::query(downloads_sql).fetch_all(&mut *tx).await?;
        attach_downloads(rows, &mut torrents)?;
    }
    tx.commit().await?;
    Ok(torrents)
}

fn attach_downloads(rows: Vec<SqliteRow>, torrents: &mut [Torrent]) -> Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    let mut by_id: HashMap<_, _> = torrents
        .iter_mut()
        .map(|t| (t.torrent_id, &mut t.downloads))
        .collect();
    for row in rows {
        let download = downloads::from_row(&row)?;
        if let Some(files) = by_id.get_mut(&download.torrent_id) {
            files.push(download);
        }
    }
    Ok(())
}

/// The visible torrent row with this id, without downloads and payload.
pub(crate) async fn row_by_id(pool: &SqlitePool, torrent_id: Uuid) -> Result<Option<Torrent>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        torrent_columns!(),
        r#" FROM "Torrents" WHERE "TorrentId" = ? AND "Type" = 0"#
    ))
    .bind(codec::uuid_text(torrent_id))
    .fetch_optional(pool)
    .await?;
    row.as_ref().map(from_row).transpose()
}

/// Decodes a row selected with [`torrent_columns`]; downloads and payload
/// are left empty.
fn from_row(row: &SqliteRow) -> Result<Torrent> {
    Ok(Torrent {
        torrent_id: row::uuid(row, "TorrentId")?,
        hash: row::text(row, "Hash")?,
        category: row::optional_text(row, "Category")?,
        download_action: row::enumeration(row, "DownloadAction")?,
        finished_action: row::enumeration(row, "FinishedAction")?,
        finished_action_delay: row::int(row, "FinishedActionDelay")?,
        host_download_action: row::enumeration(row, "HostDownloadAction")?,
        download_min_size: row::int(row, "DownloadMinSize")?,
        include_regex: row::optional_text(row, "IncludeRegex")?,
        exclude_regex: row::optional_text(row, "ExcludeRegex")?,
        download_manual_files: row::optional_text(row, "DownloadManualFiles")?,
        download_client: row::enumeration_or_default(row, "DownloadClient")?,
        added: row::timestamp(row, "Added")?,
        files_selected: row::optional_timestamp(row, "FilesSelected")?,
        completed: row::optional_timestamp(row, "Completed")?,
        retry: row::optional_timestamp(row, "Retry")?,
        is_file: row::flag(row, "IsFile")?,
        priority: row::optional_int(row, "Priority")?,
        retry_count: row::int(row, "RetryCount")?,
        download_retry_attempts: row::int(row, "DownloadRetryAttempts")?,
        torrent_retry_attempts: row::int(row, "TorrentRetryAttempts")?,
        delete_on_error: row::int(row, "DeleteOnError")?,
        lifetime: row::int(row, "Lifetime")?,
        error: row::optional_text(row, "Error")?,
        client_kind: row::optional_enumeration(row, "ClientKind")?,
        rd_id: row::optional_text(row, "RdId")?,
        rd_name: row::optional_text(row, "RdName")?,
        rd_size: row::optional_long(row, "RdSize")?,
        rd_host: row::optional_text(row, "RdHost")?,
        rd_split: row::optional_long(row, "RdSplit")?,
        rd_progress: row::optional_long(row, "RdProgress")?,
        rd_status: row::optional_enumeration(row, "RdStatus")?,
        rd_status_raw: row::optional_text(row, "RdStatusRaw")?,
        rd_added: row::optional_timestamp(row, "RdAdded")?,
        rd_ended: row::optional_timestamp(row, "RdEnded")?,
        rd_speed: row::optional_long(row, "RdSpeed")?,
        rd_seeders: row::optional_long(row, "RdSeeders")?,
        rd_files: row::optional_text(row, "RdFiles")?,
        downloads: Vec::new(),
        payload: None,
    })
}
