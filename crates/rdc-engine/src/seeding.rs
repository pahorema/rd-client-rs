//! Pin completed local files before import. All network I/O runs independently of the
//! provider lock, the lifecycle tick and the lifetime of the original torrent row.

mod api;
mod links;
#[cfg(test)]
mod tests;

use crate::{Engine, EngineError};
use api::{Client, Info};
use rdc_model::{DownloadClient, Torrent, settings::SeedingSettings as Config};
use serde::Deserialize;
use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    task::spawn_blocking,
    time::{Instant, sleep},
};
use uuid::Uuid;

fn accepts(config: &Config, torrent: &Torrent) -> bool {
    config.enabled
        && torrent.download_client != DownloadClient::Symlink
        && torrent.error.is_none()
        && !torrent.downloads.is_empty()
        && torrent.downloads.iter().all(|d| d.error.is_none())
        && torrent
            .category
            .as_ref()
            .is_some_and(|s| config.categories().any(|name| name == s))
}

#[derive(Debug, Deserialize)]
struct File {
    name: String,
    size: u64,
}

fn stage(root: &Path, torrent: &Torrent, dir: &Path) -> io::Result<()> {
    let parent = dir.parent().expect("dedicated seed folder");
    if !fs::symlink_metadata(parent)?.is_dir() {
        return Err(io::Error::other("seed root is not a directory"));
    }
    fs::create_dir(dir)?;
    if let Err(error) = links::snapshot(root, torrent, &dir.join("source"))
        .and_then(|()| fs::create_dir(dir.join("data")))
    {
        let _ = fs::remove_dir_all(dir);
        return Err(error);
    }
    Ok(())
}

impl Engine {
    fn record_seed_result(&self, message: String) {
        *self.inner.seed_result.write().expect("seed status lock") = Some(message);
    }

    /// Queued handoffs and most recent result, without any torrent payloads.
    pub async fn seeding_status(&self) -> Result<(usize, Option<String>), EngineError> {
        let pending = self.inner.store.torrents().pending_seeds().await?.len();
        let latest = self
            .inner
            .seed_result
            .read()
            .expect("seed status lock")
            .clone();
        Ok((pending, latest))
    }

    /// Check the proposed configuration without saving it or adding a torrent.
    pub async fn test_seeding(
        &self,
        values: &[(String, Option<String>)],
    ) -> Result<(), EngineError> {
        let current = self.settings();
        let mut settings = (*current).clone();
        for (key, value) in values {
            if key.starts_with("Seeding:") || key == "DownloadClient:DownloadPath" {
                settings.apply(key, value.as_deref())?;
            }
        }
        let config = &settings.seeding;
        config
            .validate(&current.seeding, true)
            .map_err(|msg| EngineError::Message(msg.into()))?;
        Client::connect(config).await?.test().await?;
        spawn_blocking(move || {
            let name = format!(".rdc-test-{}", Uuid::new_v4());
            let file = Path::new(&settings.download_client.download_path).join(&name);
            let dir = Path::new(&settings.seeding.root);
            if !fs::symlink_metadata(dir)?.is_dir() {
                return Err(io::Error::other("Seeding path must be a directory"));
            }
            let target = dir.join(name);
            fs::File::create_new(&file)?;
            let result = fs::hard_link(&file, &target).and_then(|()| fs::remove_file(&target));
            fs::remove_file(file)?;
            result
        })
        .await
        .map_err(io::Error::other)?
        .map_err(|e| {
            EngineError::Message(format!(
                "Cannot hardlink from the download path to the seeding directory: {e}"
            ))
        })?;
        Ok(())
    }

    pub(crate) async fn queue_seed(
        &self,
        torrent: Torrent,
    ) -> Result<(Torrent, bool), EngineError> {
        let settings = self.settings();
        let config = &settings.seeding;
        if !accepts(config, &torrent) {
            return Ok((torrent, false));
        }
        let job = Uuid::new_v4();
        let dir = Path::new(&config.root).join(job.to_string());
        let root = PathBuf::from(&settings.download_client.download_path);
        let (torrent, dir, staged) = spawn_blocking(move || {
            let staged = stage(&root, &torrent, &dir);
            (torrent, dir, staged)
        })
        .await
        .expect("hardlink worker panicked");
        if let Err(error) = staged {
            tracing::error!(%error, id = %torrent.torrent_id, "cannot stage qBittorrent seed; continuing import");
            self.record_seed_result(format!("Hardlink staging failed: {error}"));
            return Ok((torrent, false));
        }
        let result = self
            .inner
            .store
            .torrents()
            .complete_and_queue_seed(torrent.torrent_id, job)
            .await;
        if matches!(result, Ok(true)) {
            self.inner.seed_ready.notify_one();
        } else if let Err(error) = tokio::fs::remove_dir_all(dir).await {
            tracing::error!(%job, %error, "cannot remove unused seed staging directory");
        }
        Ok((torrent, result?))
    }
}

/// Only durable source data and links are necessary for recovery. Rediscover an
/// existing addition by both its hash and unique path, never by its name alone.
#[derive(Default)]
enum Phase {
    #[default]
    New,
    Metadata(Instant),
    Checking {
        requested: Instant,
        observed: bool,
    },
    Starting(Instant),
}

enum Outcome {
    Pending,
    Seeding,
    Stopped(&'static str),
    Foreign,
}

fn stopped(info: &Info) -> bool {
    matches!(
        info.state.as_str(),
        "stoppedDL" | "stoppedUP" | "pausedDL" | "pausedUP"
    )
}

fn verified(info: &Info) -> bool {
    info.progress >= 1.0
        && info.amount_left == 0
        && info.total_size > 0
        && info.completed >= info.total_size
        && matches!(
            info.state.as_str(),
            "stoppedUP" | "pausedUP" | "uploading" | "stalledUP" | "queuedUP" | "forcedUP"
        )
}

async fn advance(
    engine: &Engine,
    client: &Client,
    config: &Config,
    job: Uuid,
    hash: &str,
    phase: &mut Phase,
) -> io::Result<Outcome> {
    let dir = Path::new(&config.root).join(job.to_string());
    let data = dir.join("data");
    if matches!(phase, Phase::New) && !tokio::fs::symlink_metadata(&dir).await?.is_dir() {
        return Err(io::Error::other("invalid seed workspace"));
    }
    let Some(info) = client.info(hash).await? else {
        match phase {
            Phase::New => {
                if !tokio::fs::symlink_metadata(dir.join("source"))
                    .await?
                    .is_dir()
                {
                    return Err(io::Error::other("missing seed snapshot"));
                }
                let (payload, is_file) = engine
                    .inner
                    .store
                    .torrents()
                    .seed_source(job)
                    .await
                    .map_err(io::Error::other)?;
                client
                    .add(
                        &payload,
                        is_file,
                        data.to_str().expect("validated UTF-8 seed path"),
                        &config.category,
                    )
                    .await?;
                *phase = Phase::Metadata(Instant::now());
            }
            Phase::Metadata(added) if added.elapsed() < Duration::from_secs(30) => {}
            _ => {
                return Ok(Outcome::Stopped(
                    "torrent removed or not accepted by qBittorrent",
                ));
            }
        }
        return Ok(Outcome::Pending);
    };
    if info.category != config.category || Path::new(&info.save_path) != data {
        return Ok(Outcome::Foreign);
    }
    if verified(&info) && !stopped(&info) {
        return Ok(Outcome::Seeding);
    }
    if matches!(info.state.as_str(), "error" | "missingFiles") {
        return Ok(Outcome::Stopped(
            "qBittorrent reported missing files or a disk error",
        ));
    }
    if info.state.starts_with("checking") || info.state == "moving" {
        if let Phase::Checking { observed, .. } = phase {
            *observed = true;
        }
        return Ok(Outcome::Pending);
    }
    if info.state == "metaDL" || info.state == "forcedMetaDL" {
        let since = if let Phase::Metadata(at) = phase {
            *at
        } else {
            let at = Instant::now();
            *phase = Phase::Metadata(at);
            at
        };
        if since.elapsed() >= Duration::from_mins(10) {
            client.stop(&info.hash).await?;
            return Ok(Outcome::Stopped("magnet metadata timed out"));
        }
        return Ok(Outcome::Pending);
    }
    if !stopped(&info) {
        client.stop(&info.hash).await?;
        return Ok(Outcome::Stopped("unexpected unverified transfer state"));
    }
    match phase {
        Phase::New | Phase::Metadata(_) => {
            let files = client.files(&info.hash).await?;
            if files.is_empty() {
                return Ok(Outcome::Stopped("no file metadata"));
            }
            let count = match spawn_blocking(move || {
                links::materialize(&dir.join("source"), &files, &data)
            })
            .await
            .map_err(io::Error::other)?
            {
                Ok(n) => n,
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::AlreadyExists | io::ErrorKind::InvalidData
                    ) =>
                {
                    return Ok(Outcome::Stopped("unsafe or conflicting torrent layout"));
                }
                Err(error) => return Err(error),
            };
            if count == 0 {
                return Ok(Outcome::Stopped("no matching local files"));
            }
            client.recheck(&info.hash).await?;
            *phase = Phase::Checking {
                requested: Instant::now(),
                observed: false,
            };
        }
        Phase::Checking {
            requested,
            observed,
        } => {
            if verified(&info) {
                client.start(&info.hash).await?;
                *phase = Phase::Starting(Instant::now());
            } else if *observed || requested.elapsed() >= Duration::from_secs(15) {
                return Ok(Outcome::Stopped("hash check did not reach 100%"));
            }
        }
        Phase::Starting(at) => {
            if at.elapsed() >= Duration::from_secs(30) {
                return Ok(Outcome::Stopped("qBittorrent did not start seeding"));
            }
        }
    }
    Ok(Outcome::Pending)
}

/// The queue is single-consumer. Advance one step per job so a slow magnet or
/// a large recheck does not hold up the rest. Never retry a negative hash check.
pub(crate) async fn run(engine: &Engine) {
    let store = engine.inner.store.torrents();
    let mut phases = HashMap::new();
    let mut connection = None;
    let mut previous = engine.settings();
    loop {
        let settings = engine.settings();
        let config = &settings.seeding;
        if previous.seeding != *config {
            connection = None;
            previous = settings.clone();
        }
        if !config.enabled {
            engine.inner.seed_ready.notified().await;
            continue;
        }
        let jobs = match store.pending_seeds().await {
            Ok(jobs) => jobs,
            Err(error) => {
                tracing::error!(%error, "cannot read qBittorrent queue");
                sleep(Duration::from_secs(15)).await;
                continue;
            }
        };
        if jobs.is_empty() {
            engine.inner.seed_ready.notified().await;
            continue;
        }
        if connection.is_none() {
            match Client::connect(config).await {
                Ok(client) => connection = Some(client),
                Err(error) => {
                    tracing::error!(%error, "qBittorrent unavailable, keeping staged files");
                    engine.record_seed_result(format!("Waiting for qBittorrent: {error}"));
                    tokio::select! {
                        () = engine.inner.seed_ready.notified() => {},
                        () = sleep(Duration::from_secs(60)) => {},
                    }
                    continue;
                }
            }
        }
        let client = connection.as_ref().expect("connected");
        let mut failed = false;
        for (job, hash) in jobs {
            let phase = phases.entry(job).or_default();
            let outcome = match advance(engine, client, config, job, &hash, phase).await {
                Ok(Outcome::Pending) => continue,
                Ok(outcome) => outcome,
                Err(error) => {
                    tracing::error!(%job, %error, "qBittorrent handoff failed, retaining job for retry");
                    engine.record_seed_result(format!("Retry pending: {error}"));
                    failed = true;
                    continue;
                }
            };
            let result = match outcome {
                Outcome::Seeding => {
                    tracing::info!(%job, %hash, "qBittorrent is seeding verified files");
                    "Verified and seeding"
                }
                Outcome::Stopped(reason) => {
                    tracing::error!(%job, %hash, %reason, "qBittorrent seeding skipped");
                    reason
                }
                Outcome::Foreign => {
                    tracing::warn!(%job, %hash, "leaving existing qBittorrent torrent unchanged");
                    "Existing torrent left unchanged"
                }
                Outcome::Pending => unreachable!(),
            };
            engine.record_seed_result(format!("{result} · {hash}"));
            if let Err(error) = store.finish_seed(job).await {
                tracing::error!(%job, %error, "cannot retire seed job");
                continue;
            }
            phases.remove(&job);
            let dir = Path::new(&config.root).join(job.to_string());
            if let Err(error) = tokio::fs::remove_dir_all(dir.join("source")).await {
                tracing::error!(%job, %error, "cannot release staging links");
            }
            // Remove empty containers only. Never remove qBittorrent's payload.
            if tokio::fs::remove_dir(dir.join("data")).await.is_ok() {
                let _ = tokio::fs::remove_dir(dir).await;
            }
        }
        if failed {
            connection = None;
        }
        tokio::select! {
            () = engine.inner.seed_ready.notified() => {},
            () = sleep(Duration::from_secs(if failed { 30 } else { 2 })) => {},
        }
    }
}
