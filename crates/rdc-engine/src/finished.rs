//! Torrent completion notification and delayed provider/client cleanup.

use crate::{
    DeleteOptions, Engine, EngineError,
    completion::{self, CompletionSettings},
    tick::minutes_elapsed,
};
use rdc_model::{
    DownloadClient, Torrent, TorrentFinishedAction, TorrentHostDownloadAction, TorrentStatus,
};
use rdc_store::RetryOnError;

impl Engine {
    pub(crate) async fn complete_if_ready(&self, torrent: &Torrent) -> Result<(), EngineError> {
        if !is_complete(torrent) {
            return Ok(());
        }
        let torrents = self.inner.store.torrents();
        let torrent = {
            let _guard = self.inner.provider_lock.lock().await;
            // A download retried since the torrent was read has reopened it.
            let Some(torrent) = torrents.get_without_payload(torrent.torrent_id).await? else {
                return Ok(());
            };
            if !is_complete(&torrent) {
                return Ok(());
            }
            // The very first completed response can trigger an import and a
            // deleteFiles request. Pin the files before publishing that state.
            let (torrent, queued) = self.queue_seed(torrent).await?;
            if !queued {
                torrents
                    .update_complete(
                        torrent.torrent_id,
                        None,
                        Some(jiff::Timestamp::now()),
                        RetryOnError::Schedule,
                    )
                    .await?;
            }
            torrent
        };
        let settings = self.settings();
        let program = CompletionSettings {
            program: settings.general.run_on_torrent_complete_file_name.clone(),
            arguments: settings.general.run_on_torrent_complete_arguments.clone(),
            download_path: settings.download_client.download_path.clone().into(),
        };
        if let Some(job) =
            completion::run_torrent_complete(&program, &torrent, torrent.downloads.len())
        {
            let mut jobs = self
                .inner
                .completion_jobs
                .lock()
                .expect("completion jobs lock poisoned");
            jobs.retain(|job| !job.is_finished());
            jobs.push(job);
        }
        Ok(())
    }

    pub(crate) async fn process_finished_actions(
        &self,
        torrents: &[Torrent],
    ) -> Result<(), EngineError> {
        for torrent in torrents {
            if self.stopping() {
                break;
            }
            if torrent.error.is_some()
                || !torrent
                    .completed
                    .is_some_and(|at| minutes_elapsed(at, torrent.finished_action_delay))
            {
                continue;
            }
            let action = match (torrent.download_client, torrent.finished_action) {
                (DownloadClient::Symlink, TorrentFinishedAction::RemoveAllTorrents) => {
                    TorrentFinishedAction::RemoveClient
                }
                (DownloadClient::Symlink, TorrentFinishedAction::RemoveProvider) => {
                    TorrentFinishedAction::None
                }
                (_, action) => action,
            };
            let options = match action {
                TorrentFinishedAction::None => continue,
                TorrentFinishedAction::RemoveAllTorrents => DeleteOptions {
                    data: true,
                    provider: true,
                    local_files: false,
                },
                // A kept row without provider id has had its provider torrent removed.
                TorrentFinishedAction::RemoveProvider if torrent.rd_id.is_none() => continue,
                TorrentFinishedAction::RemoveProvider => DeleteOptions {
                    data: false,
                    provider: true,
                    local_files: false,
                },
                TorrentFinishedAction::RemoveClient => DeleteOptions {
                    data: true,
                    provider: false,
                    local_files: false,
                },
            };
            // Provider removal waits for a cooldown instead of failing and orphaning the torrent.
            if options.provider && self.provider_removal_blocked(torrent) {
                continue;
            }
            self.clean_up(torrent, options).await?;
        }
        Ok(())
    }

    /// Deletes a completed torrent listed for cleanup, unless it was reopened, retried or
    /// failed since. Local files that cannot be removed are logged: the rows are gone by
    /// then, and other torrents must not wait for them.
    pub(crate) async fn clean_up(
        &self,
        torrent: &Torrent,
        options: DeleteOptions,
    ) -> Result<(), EngineError> {
        let id = torrent.torrent_id;
        let _guard = self.inner.provider_lock.lock().await;
        let unchanged = self
            .inner
            .store
            .torrents()
            .get_row(id)
            .await?
            .is_some_and(|current| {
                current.completed == torrent.completed && current.error == torrent.error
            });
        if !unchanged {
            return Ok(());
        }
        match self.delete_locked(id, options).await {
            Err(EngineError::Io(error)) => {
                tracing::warn!(torrent_id = %id, %error, "unable to remove the files of a deleted torrent");
                Ok(())
            }
            result => result,
        }
    }
}

/// Whether nothing is left to do for an incomplete torrent.
fn is_complete(torrent: &Torrent) -> bool {
    if torrent.completed.is_some() {
        return false;
    }
    if torrent.downloads.is_empty() {
        return torrent.rd_status == Some(TorrentStatus::Finished)
            && torrent.host_download_action == TorrentHostDownloadAction::DownloadNone;
    }
    torrent
        .downloads
        .iter()
        .all(|download| download.completed.is_some())
}
