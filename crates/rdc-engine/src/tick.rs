//! Ordered torrent lifecycle phases, serialized across manual and background ticks.

use crate::{
    DeleteOptions, Engine, EngineError, operations::is_queued, registry::ActiveDownload,
    startup::Stall,
};
use jiff::{SignedDuration, Timestamp};
use rdc_download::Outcome;
use rdc_model::{
    Download, DownloadClient, Torrent, TorrentHostDownloadAction, TorrentStatus, paths,
};
use rdc_store::{AddResult, RetryOnError};
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::time::Instant;
use uuid::Uuid;

/// Wait before asking a provider again that had no files or links ready; doubles every time.
const FIRST_WAIT: Duration = Duration::from_secs(2);
/// Longest wait between two such questions.
const LONGEST_WAIT: Duration = Duration::from_secs(30);

/// How long a tick waits for a download client to accept a transfer before moving on.
const START_PATIENCE: Duration = Duration::from_secs(2);

/// What the lifecycle remembers between ticks.
#[derive(Debug, Default)]
pub(crate) struct TickState {
    /// Torrents whose file list or links the provider did not have ready yet.
    unready: HashMap<Uuid, Unready>,
}

#[derive(Debug, Clone, Copy)]
struct Unready {
    wait: Duration,
    until: Instant,
}

impl TickState {
    fn may_ask(&self, torrent_id: Uuid, now: Instant) -> bool {
        self.unready
            .get(&torrent_id)
            .is_none_or(|unready| unready.until <= now)
    }

    fn answered(&mut self, torrent_id: Uuid, ready: bool, now: Instant) {
        if ready {
            self.unready.remove(&torrent_id);
            return;
        }
        let wait = self
            .unready
            .get(&torrent_id)
            .map_or(FIRST_WAIT, |unready| (unready.wait * 2).min(LONGEST_WAIT));
        let until = now + wait;
        self.unready.insert(torrent_id, Unready { wait, until });
    }

    /// Drops the waits of torrents that are no longer incomplete.
    fn retain(&mut self, torrents: &[Torrent]) {
        if self.unready.is_empty() {
            return;
        }
        let ids: HashSet<_> = torrents.iter().map(|torrent| torrent.torrent_id).collect();
        self.unready.retain(|id, _| ids.contains(id));
    }
}

/// Transfer starts that stay blocked for the rest of a tick.
#[derive(Debug, Default)]
struct Blocked {
    /// The provider refused a link, which every client needs.
    provider: bool,
    /// Every transfer slot is taken; symlinks need none.
    slots: bool,
}

impl Blocked {
    fn applies_to(&self, client: DownloadClient) -> bool {
        self.provider || (self.slots && client != DownloadClient::Symlink)
    }
}

impl Engine {
    /// Advances torrent lifecycle work once, without overlapping another manual or background tick.
    ///
    /// Provider and host limits pause only new starts; selection, extraction, error handling
    /// and completion continue. A started tick runs on when its caller goes away. Shutdown
    /// ends it after the step in progress and makes later calls inert.
    ///
    /// # Errors
    /// Returns persistence errors, after advancing the remaining torrents where possible, and
    /// failures outside an individual torrent's lifecycle phases.
    pub async fn tick_once(&self) -> Result<(), EngineError> {
        // Waiting happens out here so that a caller that goes away leaves no tick behind.
        let mut state = tokio::select! {
            biased;
            () = self.inner.cancel.cancelled() => return Ok(()),
            state = self.inner.tick_lock.clone().lock_owned() => state,
        };
        let engine = self.clone();
        self.uninterrupted(async move { engine.tick_inner(&mut state).await })
            .await
    }

    async fn tick_inner(&self, state: &mut TickState) -> Result<(), EngineError> {
        let settings = self.settings();
        if settings.provider.api_key.trim().is_empty()
            || settings.download_client.download_path.trim().is_empty()
        {
            return Ok(());
        }
        // Remote download engines own their asynchronous status polling.
        self.collect_completed_downloads().await?;
        self.collect_completed_unpacks().await?;
        let due = self.inner.store.torrents().list_due().await?;
        self.process_retries(&due).await?;
        self.process_retention(&due).await?;
        // The phases above never change a completed torrent without an error, the only ones
        // a finished action handles; a vanished torrent is skipped by its deletion.
        self.process_finished_actions(&due).await?;
        let mut torrents = self.inner.store.torrents().list_incomplete().await?;
        if torrents.iter().any(is_queued) {
            self.dispatch_queued().await?;
            torrents = self.inner.store.torrents().list_incomplete().await?;
        }
        self.remove_stale_work(&torrents).await?;
        state.retain(&torrents);
        let download_limit = usize::try_from(settings.general.download_limit.max(1)).unwrap_or(1);
        let unpack_limit = usize::try_from(settings.general.unpack_limit.max(0)).unwrap_or(0);
        let mut blocked = Blocked::default();
        let mut store_failure = None;
        for torrent in &torrents {
            if self.stopping() {
                return Ok(());
            }
            match self
                .advance_torrent(torrent, download_limit, unpack_limit, &mut blocked, state)
                .await
            {
                Ok(()) => {}
                // The recorded cooldown pauses provider work of the remaining torrents too.
                Err(EngineError::Provider(error)) if error.retry_after().is_some() => {
                    tracing::debug!(torrent_id = %torrent.torrent_id, %error, "provider cooldown");
                }
                // A busy or full database says nothing about the torrent; failing it would
                // discard its files. The step is repeated by a later tick.
                Err(EngineError::Store(error)) => {
                    tracing::warn!(torrent_id = %torrent.torrent_id, %error, "torrent state not stored");
                    store_failure.get_or_insert(error);
                }
                Err(error) => {
                    let message = format!("Runner error: {error}");
                    self.inner
                        .store
                        .torrents()
                        .update_complete(
                            torrent.torrent_id,
                            Some(&message),
                            Some(Timestamp::now()),
                            RetryOnError::Schedule,
                        )
                        .await?;
                    tracing::error!(torrent_id = %torrent.torrent_id, %error, "torrent processing failed");
                }
            }
        }
        store_failure.map_or(Ok(()), |error| Err(error.into()))
    }

    async fn advance_torrent(
        &self,
        torrent: &Torrent,
        download_limit: usize,
        unpack_limit: usize,
        blocked: &mut Blocked,
        state: &mut TickState,
    ) -> Result<(), EngineError> {
        if torrent.downloads.is_empty()
            && !matches!(
                torrent.rd_status,
                Some(
                    TorrentStatus::WaitingForFileSelection
                        | TorrentStatus::Finished
                        | TorrentStatus::Error
                )
            )
        {
            // Only the provider can advance it.
            return Ok(());
        }
        let id = torrent.torrent_id;
        let torrents = self.inner.store.torrents();
        let mut changed = self.repair_stalled(torrent).await?;
        changed |= self
            .start_queued_downloads(torrent, download_limit, blocked)
            .await?;
        changed |= self.start_unpacks(torrent, unpack_limit).await?;
        if torrent.rd_status == Some(TorrentStatus::Error) {
            let message = format!(
                "Debrid error: {}.",
                torrent.rd_status_raw.as_deref().unwrap_or_default()
            );
            torrents
                .update_complete(
                    id,
                    Some(&message),
                    Some(Timestamp::now()),
                    RetryOnError::Schedule,
                )
                .await?;
            return Ok(());
        }
        // Provider steps wait for a cooldown; a rate limit is not a torrent failure.
        let may_ask = |state: &TickState| {
            state.may_ask(id, Instant::now())
                && self.inner.coordinator.max_next_allowed_at().is_none()
        };
        if matches!(
            torrent.rd_status,
            Some(TorrentStatus::WaitingForFileSelection | TorrentStatus::Finished)
        ) && torrent.files_selected.is_none()
            && torrent.downloads.is_empty()
            && may_ask(state)
        {
            let ready = self.select_torrent_files(id).await?;
            state.answered(id, ready, Instant::now());
            changed = true;
        }
        let mut current = Cow::Borrowed(torrent);
        if changed {
            let Some(reloaded) = torrents.get_without_payload(id).await? else {
                return Ok(());
            };
            current = Cow::Owned(reloaded);
        }
        if current.completed.is_some() {
            return Ok(());
        }
        if current.rd_status == Some(TorrentStatus::Finished)
            && current.downloads.is_empty()
            && current.files_selected.is_some()
            && current.host_download_action == TorrentHostDownloadAction::DownloadAll
            && may_ask(state)
        {
            let ready = self.create_torrent_downloads(&current).await?;
            state.answered(id, ready, Instant::now());
            // Created downloads are visible to completion in the same tick.
            let Some(created) = torrents.get_without_payload(id).await? else {
                return Ok(());
            };
            current = Cow::Owned(created);
        }
        self.complete_if_ready(&current).await
    }

    /// Repeats the steps of downloads whose rows wait for work that nothing performs, as a
    /// failed database write leaves them. Returns whether a row changed.
    async fn repair_stalled(&self, torrent: &Torrent) -> Result<bool, EngineError> {
        let mut repaired = false;
        for download in &torrent.downloads {
            let id = download.download_id;
            if Stall::of(download).is_none() || self.inner.registry.is_active(id) {
                continue;
            }
            // Cancellations hold this lock until the row is reset, so look again.
            let _guard = self.inner.provider_lock.lock().await;
            let Some(record) = self.inner.store.downloads().get(id).await? else {
                continue;
            };
            if let Some(stall) = Stall::of(&record.download)
                && !self.inner.registry.is_active(id)
            {
                tracing::warn!(download_id = %id, ?stall, "repeating an interrupted download step");
                stall.repair(&self.inner.store, &record.download).await?;
                repaired = true;
            }
        }
        Ok(repaired)
    }

    /// Selects the torrent's files; `false` when the provider does not list them yet.
    async fn select_torrent_files(&self, id: Uuid) -> Result<bool, EngineError> {
        let Some(torrent) = self.torrent(id).await? else {
            return Ok(true);
        };
        let selected = self
            .provider()
            .select_files(&torrent)
            .await
            .inspect_err(|error| self.record_provider_error(error))?;
        match selected {
            None => {
                tracing::warn!(torrent_id = %id, "file list not yet available from provider");
                return Ok(false);
            }
            Some(0) => self.mark_all_files_excluded(&torrent).await?,
            Some(_) => {
                self.inner
                    .store
                    .torrents()
                    .update_files_selected(id, Timestamp::now())
                    .await?;
            }
        }
        Ok(true)
    }

    /// Creates the torrent's downloads; `false` when the provider has no links yet.
    async fn create_torrent_downloads(&self, torrent: &Torrent) -> Result<bool, EngineError> {
        let Some(infos) = self
            .provider()
            .download_infos(torrent)
            .await
            .inspect_err(|error| self.record_provider_error(error))?
        else {
            return Ok(false);
        };
        if infos.is_empty() {
            self.mark_all_files_excluded(torrent).await?;
            return Ok(true);
        }
        let mut created = false;
        for info in &infos {
            match self
                .inner
                .store
                .downloads()
                .try_add(torrent.torrent_id, info)
                .await?
            {
                AddResult::Added | AddResult::AlreadyExists => created = true,
                AddResult::InvalidInput => {}
                AddResult::TorrentMissing => return Ok(true),
            }
        }
        Ok(created)
    }

    async fn mark_all_files_excluded(&self, torrent: &Torrent) -> Result<(), EngineError> {
        self.inner
            .store
            .torrents()
            .update_retry(torrent.torrent_id, None, torrent.torrent_retry_attempts)
            .await?;
        self.inner
            .store
            .torrents()
            .update_complete(
                torrent.torrent_id,
                Some("All files excluded"),
                Some(Timestamp::now()),
                RetryOnError::Skip,
            )
            .await?;
        Ok(())
    }

    /// Starts the torrent's queued transfers while slots are free; returns whether any row
    /// may have changed.
    async fn start_queued_downloads(
        &self,
        torrent: &Torrent,
        limit: usize,
        blocked: &mut Blocked,
    ) -> Result<bool, EngineError> {
        let client = torrent.download_client;
        if blocked.applies_to(client) {
            return Ok(false);
        }
        let now = Timestamp::now();
        let mut queued: Vec<_> = torrent
            .downloads
            .iter()
            .filter(|download| {
                download.completed.is_none()
                    && download.error.is_none()
                    && download.download_started.is_none()
                    && download.download_queued.is_some_and(|at| at <= now)
            })
            .collect();
        queued.sort_by_key(|download| download.download_queued);
        let mut changed = false;
        for original in queued {
            {
                let active = self
                    .inner
                    .registry
                    .downloads
                    .lock()
                    .expect("download registry lock poisoned");
                if active.contains_key(&original.download_id) {
                    continue;
                }
                blocked.slots |= client != DownloadClient::Symlink && active.len() >= limit;
            }
            if blocked.applies_to(client)
                || (client == DownloadClient::Internal
                    && self.inner.low_disk.load(Ordering::Relaxed))
                || self.stopping()
            {
                break;
            }
            changed = true;
            let mut download = original.clone();
            if let Err(error) = self.resolve_download(torrent, &mut download).await {
                blocked.provider = true;
                // Storing the link failed, not the link: the next tick asks for it again.
                if matches!(error, EngineError::Store(_)) {
                    return Err(error);
                }
                self.unrestrict_failed(torrent, &download, &error).await?;
                break;
            }
            let engine = match self.prepare_download(torrent, &download).await {
                Ok(engine) => engine,
                Err(error) => {
                    self.finish_download(download.download_id, None, Err(error.to_string()))
                        .await?;
                    continue;
                }
            };
            let active = Arc::new(ActiveDownload {
                torrent_id: torrent.torrent_id,
                kind: torrent.download_client,
                engine,
                last_bytes: AtomicU64::new(0),
            });
            {
                let _guard = self.inner.provider_lock.lock().await;
                let Some(current) = self
                    .inner
                    .store
                    .downloads()
                    .get(download.download_id)
                    .await?
                else {
                    continue;
                };
                if current.torrent.completed.is_some() || current.download != download {
                    continue;
                }
                self.inner
                    .store
                    .downloads()
                    .update_download_started(download.download_id, Some(Timestamp::now()))
                    .await?;
                self.inner
                    .registry
                    .downloads
                    .lock()
                    .expect("download registry lock poisoned")
                    .insert(download.download_id, active.clone());
            }
            let id = download.download_id;
            let engine = self.clone();
            let start = async move { engine.begin_transfer(id, active).await };
            if client == DownloadClient::Symlink {
                // Waits for the file to appear on the mount and leaves nothing behind when it
                // is dropped, so neither the tick nor shutdown waits for it.
                tokio::spawn(start);
                continue;
            }
            // An unreachable download client answers only after many retries; its transfer
            // keeps the slot while the other torrents go on.
            match tokio::time::timeout(START_PATIENCE, self.uninterrupted(start)).await {
                Ok(started) => started?,
                Err(_) => {
                    tracing::debug!(download_id = %id, "the download client is slow to start");
                }
            }
        }
        Ok(changed)
    }

    /// Starts a registered transfer and stores its remote id, or the failure of its start.
    async fn begin_transfer(
        &self,
        id: Uuid,
        active: Arc<ActiveDownload>,
    ) -> Result<(), EngineError> {
        let remote_id = match active.engine.start().await {
            Ok(remote_id) => remote_id,
            // Shutdown stops starts without failing them; the next run queues them again.
            Err(_) if self.stopping() => return Ok(()),
            Err(error) => {
                return self
                    .finish_download(id, Some(&active), Err(error.to_string()))
                    .await;
            }
        };
        if let Err(error) = self.store_remote_id(id, &active, &remote_id).await {
            // Without its id a later run could not adopt the transfer. It stays registered and
            // ends as cancelled, so a tick retries it once the database accepts writes again.
            tracing::warn!(download_id = %id, %error, "storing the transfer id failed");
            active.engine.cancel().await;
            return Err(error);
        }
        if active.kind == DownloadClient::Internal && self.inner.low_disk.load(Ordering::Relaxed) {
            active.engine.pause().await;
            // A resume that ran while pausing could not resume this transfer.
            if !self.inner.low_disk.load(Ordering::Relaxed) {
                active.engine.resume().await;
            }
        }
        Ok(())
    }

    /// Stores the remote id unless the transfer was cancelled or replaced meanwhile.
    async fn store_remote_id(
        &self,
        id: Uuid,
        active: &Arc<ActiveDownload>,
        remote_id: &str,
    ) -> Result<(), EngineError> {
        let _guard = self.inner.provider_lock.lock().await;
        if self.inner.registry.is_current(id, active) {
            self.inner
                .store
                .downloads()
                .update_remote_id(id, remote_id)
                .await?;
        }
        Ok(())
    }

    async fn resolve_download(
        &self,
        torrent: &Torrent,
        download: &mut Download,
    ) -> Result<(), EngineError> {
        if download.link.is_some() {
            return Ok(());
        }
        let provider = self.provider();
        if download.retry_count > 0
            && let Some(infos) = provider
                .download_infos(torrent)
                .await
                .inspect_err(|error| self.record_provider_error(error))?
            && let Some(info) = paths::match_download_info(&infos, download)
            && info.restricted_link != download.path
            // A link that already belongs to a sibling download is not taken over.
            && self
                .inner
                .store
                .downloads()
                .update_path(download.download_id, &info.restricted_link)
                .await?
        {
            download.path.clone_from(&info.restricted_link);
        }
        let link = provider
            .unrestrict(torrent, &download.path)
            .await
            .inspect_err(|error| self.record_provider_error(error))?;
        self.inner
            .store
            .downloads()
            .update_link(download.download_id, &link)
            .await?;
        download.link = Some(link);
        if download.file_name.is_none() {
            let name = provider
                .file_name(download)
                .await
                .inspect_err(|error| self.record_provider_error(error))?;
            self.inner
                .store
                .downloads()
                .update_file_name(download.download_id, &name)
                .await?;
            download.file_name = Some(name);
        }
        Ok(())
    }

    async fn unrestrict_failed(
        &self,
        torrent: &Torrent,
        download: &Download,
        error: &EngineError,
    ) -> Result<(), EngineError> {
        let _guard = self.inner.provider_lock.lock().await;
        // A retry or deletion that happened while the provider answered has the last word.
        let Some(current) = self
            .inner
            .store
            .downloads()
            .get(download.download_id)
            .await?
        else {
            return Ok(());
        };
        if current.torrent.completed.is_some()
            || current.download.download_queued != download.download_queued
        {
            return Ok(());
        }
        if let EngineError::Provider(error) = error
            && let Some(delay) = error.retry_after()
        {
            let retry_at = self
                .inner
                .coordinator
                .max_next_allowed_at()
                .unwrap_or_else(|| add_duration(Timestamp::now(), delay));
            self.inner
                .store
                .downloads()
                .reset(download.download_id, Some(retry_at), download.retry_count)
                .await?;
            return Ok(());
        }
        if download.retry_count < torrent.download_retry_attempts {
            let count = download.retry_count.saturating_add(1);
            let seconds = match count {
                i32::MIN..=1 => 15,
                2 => 30,
                3 => 60,
                _ => 120,
            };
            self.inner
                .store
                .downloads()
                .reset(
                    download.download_id,
                    Some(add_duration(Timestamp::now(), Duration::from_secs(seconds))),
                    count,
                )
                .await?;
        } else {
            self.inner
                .store
                .downloads()
                .mark_failed(download.download_id, &error.to_string(), Timestamp::now())
                .await?;
        }
        Ok(())
    }

    async fn collect_completed_downloads(&self) -> Result<(), EngineError> {
        let finished: Vec<_> = self
            .inner
            .registry
            .downloads
            .lock()
            .expect("download registry lock poisoned")
            .iter()
            .filter_map(|(id, active)| {
                active
                    .engine
                    .completion()
                    .outcome()
                    .map(|outcome| (*id, active.clone(), outcome))
            })
            .collect();
        for (id, active, outcome) in finished {
            self.finish_download(id, Some(&active), outcome).await?;
        }
        Ok(())
    }

    /// Stores the outcome of a transfer. An outcome of a registered transfer is dropped when
    /// that transfer was cancelled or replaced meanwhile, so it never reaches a reset row.
    async fn finish_download(
        &self,
        id: Uuid,
        active: Option<&Arc<ActiveDownload>>,
        outcome: Outcome,
    ) -> Result<(), EngineError> {
        let _guard = self.inner.provider_lock.lock().await;
        if let Some(active) = active {
            if !self.inner.registry.is_current(id, active) {
                return Ok(());
            }
            self.inner.registry.stats(id);
        }
        if let Some(record) = self.inner.store.downloads().get(id).await? {
            match outcome {
                Ok(()) => {
                    self.inner
                        .store
                        .downloads()
                        .mark_downloaded(id, Timestamp::now())
                        .await?;
                }
                Err(error)
                    if record.download.retry_count < record.torrent.download_retry_attempts =>
                {
                    self.inner
                        .store
                        .downloads()
                        .reset(id, None, record.download.retry_count.saturating_add(1))
                        .await?;
                    tracing::debug!(download_id = %id, %error, "retrying host transfer");
                }
                Err(error) => {
                    self.inner
                        .store
                        .downloads()
                        .mark_failed(id, &error, Timestamp::now())
                        .await?;
                }
            }
        }
        if let Some(active) = active {
            let mut downloads = self
                .inner
                .registry
                .downloads
                .lock()
                .expect("download registry lock poisoned");
            if downloads
                .get(&id)
                .is_some_and(|current| Arc::ptr_eq(current, active))
            {
                downloads.remove(&id);
            }
        }
        Ok(())
    }

    /// Cancels transfers and extractions whose download no longer exists.
    async fn remove_stale_work(&self, incomplete: &[Torrent]) -> Result<(), EngineError> {
        let mut ids = self.inner.registry.active_ids();
        if ids.is_empty() {
            return Ok(());
        }
        for download in incomplete.iter().flat_map(|torrent| &torrent.downloads) {
            ids.remove(&download.download_id);
        }
        // What is left belongs to a completed torrent or to none.
        for id in ids {
            if self.inner.store.downloads().get(id).await?.is_none() {
                self.inner.registry.cancel(id).await;
            }
        }
        Ok(())
    }

    /// Whether removing the torrent from its provider has to wait for a cooldown: trying
    /// anyway would fail and leave it behind there.
    pub(crate) fn provider_removal_blocked(&self, torrent: &Torrent) -> bool {
        torrent.rd_id.is_some() && self.inner.coordinator.max_next_allowed_at().is_some()
    }

    async fn process_retries(&self, due: &[Torrent]) -> Result<(), EngineError> {
        for torrent in due.iter().filter(|torrent| torrent.retry.is_some()) {
            if self.stopping() {
                break;
            }
            let id = torrent.torrent_id;
            if torrent.retry_count > torrent.torrent_retry_attempts {
                self.inner
                    .store
                    .torrents()
                    .update_retry(id, None, torrent.retry_count)
                    .await?;
                continue;
            }
            if self.provider_removal_blocked(torrent) {
                continue;
            }
            match self.retry_torrent(id, torrent.retry_count).await {
                Ok(()) => {}
                // The retry stays requested until the database accepts writes again.
                Err(error @ EngineError::Store(_)) => return Err(error),
                Err(error) => {
                    tracing::warn!(torrent_id = %id, %error, "torrent retry failed");
                    self.inner
                        .store
                        .torrents()
                        .update_retry(id, None, torrent.retry_count)
                        .await?;
                    self.inner
                        .store
                        .torrents()
                        .update_error(id, &error.to_string())
                        .await?;
                }
            }
        }
        Ok(())
    }

    async fn process_retention(&self, due: &[Torrent]) -> Result<(), EngineError> {
        for torrent in due {
            if self.stopping() {
                break;
            }
            if torrent.error.is_some()
                && torrent.delete_on_error > 0
                && torrent
                    .completed
                    .is_some_and(|at| minutes_elapsed(at, torrent.delete_on_error))
                && !self.provider_removal_blocked(torrent)
            {
                self.clean_up(
                    torrent,
                    DeleteOptions {
                        data: true,
                        provider: true,
                        local_files: true,
                    },
                )
                .await?;
            }
        }
        for torrent in due {
            if torrent.completed.is_none()
                && torrent.lifetime > 0
                && minutes_elapsed(torrent.added, torrent.lifetime)
            {
                self.expire(torrent).await?;
            }
        }
        Ok(())
    }

    /// Fails a torrent that reached its lifetime without getting any download.
    async fn expire(&self, torrent: &Torrent) -> Result<(), EngineError> {
        let torrents = self.inner.store.torrents();
        let _guard = self.inner.provider_lock.lock().await;
        // Due torrents are listed without their downloads, and one listed for its retry may
        // have some or may have been replaced by now.
        let Some(current) = torrents.get_without_payload(torrent.torrent_id).await? else {
            return Ok(());
        };
        if current.completed.is_some() || !current.downloads.is_empty() {
            return Ok(());
        }
        torrents
            .update_retry(torrent.torrent_id, None, torrent.torrent_retry_attempts)
            .await?;
        torrents
            .update_complete(
                torrent.torrent_id,
                Some(&format!(
                    "Torrent lifetime of {} minutes reached",
                    torrent.lifetime
                )),
                Some(Timestamp::now()),
                RetryOnError::Skip,
            )
            .await?;
        Ok(())
    }
}

fn add_duration(at: Timestamp, duration: Duration) -> Timestamp {
    at.checked_add(SignedDuration::try_from(duration).unwrap_or(SignedDuration::MAX))
        .unwrap_or(Timestamp::MAX)
}
pub(crate) fn minutes_elapsed(at: Timestamp, minutes: i32) -> bool {
    Timestamp::now()
        >= at
            .checked_add(SignedDuration::from_secs(i64::from(minutes) * 60))
            .unwrap_or(Timestamp::MAX)
}

#[cfg(test)]
#[path = "tick_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "tick_lifecycle_tests.rs"]
mod lifecycle_tests;

#[cfg(test)]
#[path = "tick_recovery_tests.rs"]
mod recovery_tests;
