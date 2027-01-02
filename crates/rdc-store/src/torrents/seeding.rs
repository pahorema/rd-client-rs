//! The import and the independent seed job must become visible in the same commit.

use super::Torrents;
use crate::{
    Result,
    codec::{now, parse_uuid, timestamp_text, uuid_text},
};
use uuid::Uuid;

impl Torrents<'_> {
    /// Publish an error-free completion together with its already staged hardlinks.
    /// Returns false for a provider import without a source or a stale completion.
    pub async fn complete_and_queue_seed(&self, torrent: Uuid, job: Uuid) -> Result<bool> {
        let id = uuid_text(torrent);
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let inserted = sqlx::query(
            r#"INSERT INTO "SeedJobs" ("JobId", "Hash", "IsFile", "Content")
               SELECT ?, t."Hash", t."IsFile", p."Content" FROM "Torrents" t
               JOIN "TorrentPayloads" p USING ("TorrentId")
               WHERE t."TorrentId" = ? AND t."Type" = 0 AND t."Completed" IS NULL
                 AND t."Error" IS NULL AND NOT EXISTS (
                     SELECT 1 FROM "Downloads" d WHERE d."TorrentId" = t."TorrentId"
                     AND (d."Completed" IS NULL OR d."Error" IS NOT NULL))"#,
        )
        .bind(uuid_text(job))
        .bind(&id)
        .execute(&mut *tx)
        .await?;
        if inserted.rows_affected() == 0 {
            return Ok(false);
        }
        sqlx::query(r#"UPDATE "Torrents" SET "Completed" = ? WHERE "TorrentId" = ?"#)
            .bind(timestamp_text(now()))
            .bind(id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Recover pending jobs in FIFO order without loading potentially large torrent files.
    pub async fn pending_seeds(&self) -> Result<Vec<(Uuid, String)>> {
        let rows: Vec<(String, String)> =
            sqlx::query_as(r#"SELECT "JobId", "Hash" FROM "SeedJobs" ORDER BY rowid"#)
                .fetch_all(self.pool)
                .await?;
        rows.into_iter()
            .map(|(id, hash)| Ok((parse_uuid("JobId", &id)?, hash)))
            .collect()
    }

    /// Original magnet or base64 torrent plus the file flag, needed only on submission.
    pub async fn seed_source(&self, job: Uuid) -> Result<(String, bool)> {
        Ok(
            sqlx::query_as(r#"SELECT "Content", "IsFile" FROM "SeedJobs" WHERE "JobId" = ?"#)
                .bind(uuid_text(job))
                .fetch_one(self.pool)
                .await?,
        )
    }

    /// Forget a handoff after its final result, independent of media-manager cleanup.
    pub async fn finish_seed(&self, job: Uuid) -> Result<()> {
        sqlx::query(r#"DELETE FROM "SeedJobs" WHERE "JobId" = ?"#)
            .bind(uuid_text(job))
            .execute(self.pool)
            .await?;
        Ok(())
    }
}
