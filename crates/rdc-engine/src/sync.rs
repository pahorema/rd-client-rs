//! Provider state refresh, account imports and provider-id reconciliation.

use std::collections::{HashMap, HashSet, VecDeque};

use jiff::Timestamp;
use rdc_debrid::{RemoteTorrent, is_spool_id};
use rdc_model::{Provider, Torrent, TorrentStatus, settings::Settings};
use rdc_store::NewTorrent;

use crate::{DeleteOptions, Engine, EngineError, TorrentTemplate};

impl Engine {
    /// Refreshes the provider mirror without acquiring the provider mutation lock.
    ///
    /// Callers already holding that lock can refresh after adding or deleting a
    /// torrent. Ordinary provider failures leave the stored mirror untouched;
    /// rate limits reach the coordinator and the caller.
    pub(crate) async fn refresh_torrent(
        &self,
        torrent: &mut Torrent,
        remote: Option<&RemoteTorrent>,
    ) -> Result<(), EngineError> {
        if torrent.rd_id.is_none() {
            return Ok(());
        }
        let before = ProviderState::from(&*torrent);
        if let Err(error) = self.provider().refresh(torrent, remote).await {
            if error.retry_after().is_some() {
                self.record_provider_error(&error);
                return Err(error.into());
            }
            tracing::warn!(torrent_id = %torrent.torrent_id, %error, "provider refresh failed");
            return Ok(());
        }
        if !before.matches(torrent) {
            self.inner.store.torrents().update_rd_data(torrent).await?;
        }
        Ok(())
    }

    /// Synchronizes provider mirrors, imports account torrents and removes missing torrents.
    ///
    /// Imports use the current provider defaults and do not contain a retry
    /// payload. Queued and provider-finished torrents are never auto-deleted.
    /// Shutdown ends the synchronization between two torrents.
    ///
    /// # Errors
    ///
    /// Returns listing, persistence and deletion errors. Refresh errors are
    /// logged and ignored unless they request a provider cooldown; so are local
    /// files of a removed torrent that cannot be deleted.
    pub async fn sync_provider(&self) -> Result<(), EngineError> {
        let _guard = self.inner.provider_lock.lock().await;
        let settings = self.settings();
        let provider = self.provider();
        let mut torrents = self.inner.store.torrents().list_rows().await?;
        // Nothing has to be stored after a listing, so shutdown does not wait for one.
        let remote_torrents = tokio::select! {
            biased;
            () = self.inner.cancel.cancelled() => return Ok(()),
            listing = provider.list_torrents() => {
                listing.inspect_err(|error| self.record_provider_error(error))?
            }
        };

        let known = locate(&torrents, &remote_torrents);
        let mut unknown = Vec::new();
        for (remote, index) in remote_torrents.iter().zip(known) {
            if self.stopping() {
                return Ok(());
            }
            match index {
                Some(index) => {
                    self.refresh_torrent(&mut torrents[index], Some(remote))
                        .await?;
                }
                // Without an id an entry could never be recognized again.
                None if remote.id.trim().is_empty() => {}
                None => unknown.push(remote),
            }
        }
        if !unknown.is_empty() {
            self.adopt_unknown(&settings, provider.kind(), &mut torrents, unknown)
                .await?;
        }

        if settings.provider.auto_delete {
            self.delete_missing(&torrents, &remote_torrents).await?;
        }
        Ok(())
    }

    /// Links listed torrents no local torrent has the id of to the ones they replace, or
    /// imports them when enabled.
    async fn adopt_unknown(
        &self,
        settings: &Settings,
        kind: Provider,
        torrents: &mut Vec<Torrent>,
        unknown: Vec<&RemoteTorrent>,
    ) -> Result<(), EngineError> {
        let mut provisional = Provisional::index(torrents, kind);
        let template = settings.provider.auto_import.then(|| {
            TorrentTemplate::from_defaults(
                &settings.provider.default,
                settings.download_client.client,
            )
            .into_torrent()
        });
        // A provider may list an id twice.
        let mut adopted: HashMap<&str, usize> = HashMap::new();
        for remote in unknown {
            if self.stopping() {
                return Ok(());
            }
            let index = if let Some(&index) = adopted.get(remote.id.as_str()) {
                index
            } else if let Some(index) = provisional.take(torrents, remote) {
                let torrent = &mut torrents[index];
                self.inner
                    .store
                    .torrents()
                    .update_rd_id(torrent.torrent_id, &remote.id)
                    .await?;
                torrent.rd_id = Some(remote.id.clone());
                torrent.client_kind = Some(kind);
                self.inner.store.torrents().update_rd_data(torrent).await?;
                tracing::info!(
                    torrent_id = %torrent.torrent_id,
                    provider_id = %remote.id,
                    provider = ?kind,
                    "reconciled provider torrent id"
                );
                index
            } else if let Some(template) = &template {
                let torrent = self
                    .inner
                    .store
                    .torrents()
                    .add(&NewTorrent {
                        rd_id: Some(&remote.id),
                        hash: &remote.hash,
                        payload: None,
                        is_file: false,
                        download_client: settings.download_client.client,
                        template,
                    })
                    .await?;
                torrents.push(torrent);
                torrents.len() - 1
            } else {
                continue;
            };
            adopted.insert(&remote.id, index);
            self.refresh_torrent(&mut torrents[index], Some(remote))
                .await?;
        }
        Ok(())
    }

    /// Deletes the torrents the provider no longer lists; the caller holds the provider lock.
    async fn delete_missing(
        &self,
        torrents: &[Torrent],
        remote_torrents: &[RemoteTorrent],
    ) -> Result<(), EngineError> {
        let listed: HashSet<&str> = remote_torrents
            .iter()
            .map(|remote| remote.id.as_str())
            .collect();
        for torrent in torrents {
            if self.stopping() {
                return Ok(());
            }
            if matches!(
                torrent.rd_status,
                Some(TorrentStatus::Queued | TorrentStatus::Finished)
            ) || torrent
                .rd_id
                .as_deref()
                .is_some_and(|id| listed.contains(id))
            {
                continue;
            }
            let options = DeleteOptions {
                data: true,
                provider: false,
                local_files: true,
            };
            match self.delete_locked(torrent.torrent_id, options).await {
                Ok(()) => {}
                // The rows are gone by then, so this torrent is not tried again.
                Err(EngineError::Io(error)) => {
                    tracing::warn!(
                        torrent_id = %torrent.torrent_id,
                        %error,
                        "unable to remove the files of a torrent missing at the provider"
                    );
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

/// The index of the local torrent with the id of each listed torrent; the last one wins.
fn locate(torrents: &[Torrent], remote_torrents: &[RemoteTorrent]) -> Vec<Option<usize>> {
    let by_id: HashMap<&str, usize> = torrents
        .iter()
        .enumerate()
        .filter_map(|(index, torrent)| {
            let id = torrent.rd_id.as_deref()?;
            (!id.trim().is_empty()).then_some((id, index))
        })
        .collect();
    remote_torrents
        .iter()
        .map(|remote| by_id.get(remote.id.as_str()).copied())
        .collect()
}

/// Local torrents stored with a provisional provider id that their listing entry replaces.
///
/// `TorBox` torrents added by hash are recognized by that hash. HIGHWAY transfers added with a
/// spool id are recognized by their name, compared without regard to case.
struct Provisional {
    kind: Provider,
    /// Torrent indices in queue order, by hash or name in one case.
    by_key: HashMap<String, VecDeque<usize>>,
}

impl Provisional {
    fn index(torrents: &[Torrent], kind: Provider) -> Self {
        let mut by_key: HashMap<String, VecDeque<usize>> = HashMap::new();
        for (index, torrent) in torrents.iter().enumerate() {
            if let Some(key) = Self::key(torrent, kind) {
                by_key.entry(key).or_default().push_back(index);
            }
        }
        Self { kind, by_key }
    }

    /// The key of a torrent of `kind` with a provisional id.
    fn key(torrent: &Torrent, kind: Provider) -> Option<String> {
        if torrent.client_kind.is_some_and(|owner| owner != kind) {
            return None;
        }
        let id = torrent.rd_id.as_deref()?;
        match kind {
            Provider::TorBox => (!id.trim().is_empty() && id.eq_ignore_ascii_case(&torrent.hash))
                .then(|| id.to_ascii_lowercase()),
            Provider::Highway if is_spool_id(id) => torrent.rd_name.as_deref().map(upper_case),
            _ => None,
        }
    }

    /// Takes the first torrent `remote` is the final entry of.
    fn take(&mut self, torrents: &[Torrent], remote: &RemoteTorrent) -> Option<usize> {
        if self.by_key.is_empty() {
            return None;
        }
        match self.kind {
            Provider::TorBox if !remote.id.trim().is_empty() => self
                .by_key
                .get_mut(&remote.hash.to_ascii_lowercase())?
                .pop_front(),
            Provider::Highway
                if remote.id.trim().parse::<i64>().is_ok()
                    && !remote.filename.trim().is_empty() =>
            {
                let candidates = self.by_key.get_mut(&upper_case(&remote.filename))?;
                // Different names can share their upper case, such as `ß` and `ss`.
                let position = candidates.iter().position(|&index| {
                    torrents[index]
                        .rd_name
                        .as_deref()
                        .is_some_and(|name| same_name(name, &remote.filename))
                })?;
                candidates.remove(position)
            }
            _ => None,
        }
    }
}

fn upper_case(name: &str) -> String {
    name.chars().flat_map(char::to_uppercase).collect()
}

/// Whether the names are equal character by character, ignoring case.
fn same_name(left: &str, right: &str) -> bool {
    let mut right = right.chars();
    left.chars().all(|left| {
        right
            .next()
            .is_some_and(|right| left == right || left.to_uppercase().eq(right.to_uppercase()))
    }) && right.next().is_none()
}

// Snapshot only persisted provider columns, not payloads or download collections.
struct ProviderState {
    kind: Option<Provider>,
    name: Option<String>,
    size: Option<i64>,
    host: Option<String>,
    split: Option<i64>,
    progress: Option<i64>,
    status: Option<TorrentStatus>,
    status_raw: Option<String>,
    added: Option<Timestamp>,
    ended: Option<Timestamp>,
    speed: Option<i64>,
    seeders: Option<i64>,
    files: Option<String>,
}

impl From<&Torrent> for ProviderState {
    fn from(torrent: &Torrent) -> Self {
        Self {
            kind: torrent.client_kind,
            name: torrent.rd_name.clone(),
            size: torrent.rd_size,
            host: torrent.rd_host.clone(),
            split: torrent.rd_split,
            progress: torrent.rd_progress,
            status: torrent.rd_status,
            status_raw: torrent.rd_status_raw.clone(),
            added: torrent.rd_added,
            ended: torrent.rd_ended,
            speed: torrent.rd_speed,
            seeders: torrent.rd_seeders,
            files: torrent.rd_files.clone(),
        }
    }
}

impl ProviderState {
    fn matches(&self, torrent: &Torrent) -> bool {
        self.kind == torrent.client_kind
            && self.name == torrent.rd_name
            && self.size == torrent.rd_size
            && self.host == torrent.rd_host
            && self.split == torrent.rd_split
            && self.progress == torrent.rd_progress
            && self.status == torrent.rd_status
            && self.status_raw == torrent.rd_status_raw
            && self.added == torrent.rd_added
            && self.ended == torrent.rd_ended
            && self.speed == torrent.rd_speed
            && self.seeders == torrent.rd_seeders
            && self.files == torrent.rd_files
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use rdc_debrid::DebridError;
    use rdc_model::{
        DownloadClient, RemoteFile, TorrentDownloadAction, TorrentFinishedAction,
        TorrentHostDownloadAction,
    };

    use super::*;
    use crate::testing::{FakeDebridProvider, ProviderCall, ProviderOperation, TestEngine};

    fn remote(id: &str) -> RemoteTorrent {
        RemoteTorrent {
            id: id.to_owned(),
            filename: "Example".to_owned(),
            hash: "abcdef0123456789abcdef0123456789abcdef01".to_owned(),
            bytes: 8 * 1024 * 1024 * 1024,
            original_bytes: 9 * 1024 * 1024 * 1024,
            host: Some("provider-host".to_owned()),
            split: 17,
            progress: 53,
            status: Some("downloading".to_owned()),
            added: Some(Timestamp::from_second(1_700_000_000).expect("valid timestamp")),
            ended: Some(Timestamp::from_second(1_700_000_100).expect("valid timestamp")),
            speed: Some(1234),
            seeders: Some(12),
            files: Some(vec![RemoteFile {
                id: 7,
                path: "Example/video.mkv".to_owned(),
                bytes: 8 * 1024 * 1024 * 1024,
                selected: true,
                download_link: Some("https://example.test/video.mkv".to_owned()),
            }]),
            ..RemoteTorrent::default()
        }
    }

    async fn insert(
        fixture: &TestEngine,
        id: Option<&str>,
        hash: &str,
        template: &Torrent,
    ) -> Torrent {
        fixture
            .store
            .torrents()
            .add(&NewTorrent {
                rd_id: id,
                hash,
                payload: None,
                is_file: false,
                download_client: template.download_client,
                template,
            })
            .await
            .expect("insert torrent")
    }

    async fn stored(fixture: &TestEngine, torrent: &Torrent) -> Torrent {
        fixture
            .store
            .torrents()
            .get(torrent.torrent_id)
            .await
            .expect("query torrent")
            .expect("torrent exists")
    }

    #[tokio::test]
    async fn refresh_persists_every_provider_column_and_preserves_local_options() {
        let fixture = TestEngine::new().await.expect("test engine");
        let remote = remote("42");
        let mut torrent = insert(
            &fixture,
            Some(&remote.id),
            &remote.hash,
            &Torrent {
                category: Some("series".to_owned()),
                priority: Some(3),
                ..Torrent::default()
            },
        )
        .await;
        fixture
            .engine
            .refresh_torrent(&mut torrent, Some(&remote))
            .await
            .expect("refresh torrent");

        let persisted = stored(&fixture, &torrent).await;
        assert!(ProviderState::from(&torrent).matches(&persisted));
        assert_eq!(persisted.rd_name.as_deref(), Some("Example"));
        assert_eq!(persisted.rd_size, Some(remote.bytes));
        assert_eq!(persisted.rd_host, remote.host);
        assert_eq!(persisted.rd_split, Some(remote.split));
        assert_eq!(persisted.rd_progress, Some(remote.progress));
        assert_eq!(persisted.rd_added, remote.added);
        assert_eq!(persisted.rd_ended, remote.ended);
        assert_eq!(persisted.rd_speed, remote.speed);
        assert_eq!(persisted.rd_seeders, remote.seeders);
        assert_eq!(persisted.files(), remote.files.expect("remote files"));
        assert_eq!(persisted.category.as_deref(), Some("series"));
        assert_eq!(persisted.priority, Some(3));
    }

    #[tokio::test]
    async fn refresh_persists_a_provider_kind_only_change() {
        let fixture = TestEngine::new().await.expect("test engine");
        let remote = remote("42");
        let mut torrent = insert(&fixture, Some("42"), &remote.hash, &Torrent::default()).await;
        fixture
            .engine
            .refresh_torrent(&mut torrent, Some(&remote))
            .await
            .expect("initial refresh");
        let kind = torrent.client_kind.expect("fake assigns provider kind");
        torrent.client_kind = None;
        fixture
            .store
            .torrents()
            .update_rd_data(&torrent)
            .await
            .expect("clear kind");

        fixture
            .engine
            .refresh_torrent(&mut torrent, Some(&remote))
            .await
            .expect("refresh identical mirror");
        assert_eq!(stored(&fixture, &torrent).await.client_kind, Some(kind));
    }

    #[tokio::test]
    async fn ordinary_refresh_errors_are_swallowed_without_changing_persistence() {
        let fixture = TestEngine::new().await.expect("test engine");
        let mut torrent = insert(&fixture, Some("42"), "hash", &Torrent::default()).await;
        let before = torrent.clone();
        fixture.fake.queue_failure(
            ProviderOperation::Refresh,
            DebridError::Provider("temporary provider failure".to_owned()),
        );
        fixture
            .engine
            .refresh_torrent(&mut torrent, None)
            .await
            .expect("ordinary error swallowed");
        assert_eq!(stored(&fixture, &torrent).await, before);
    }

    #[tokio::test]
    async fn refresh_rate_limits_propagate_and_leave_the_mirror_untouched() {
        let fixture = TestEngine::new().await.expect("test engine");
        let mut events = fixture.engine.subscribe();
        let mut torrent = insert(&fixture, Some("42"), "hash", &Torrent::default()).await;
        let before = torrent.clone();
        fixture.fake.queue_failure(
            ProviderOperation::Refresh,
            DebridError::RateLimited {
                message: "slow down".to_owned(),
                retry_after: Duration::from_secs(30),
            },
        );
        let error = fixture
            .engine
            .refresh_torrent(&mut torrent, None)
            .await
            .expect_err("rate limit");
        assert!(matches!(
            error,
            EngineError::Provider(DebridError::RateLimited { .. })
        ));
        assert_eq!(stored(&fixture, &torrent).await, before);
        let status = fixture.engine.rate_limit_status();
        assert!(status.next_dequeue_time.is_some());
        assert!(status.seconds_remaining > 0.0 && status.seconds_remaining <= 30.0);
        assert!(matches!(
            events.try_recv().expect("cooldown event"),
            crate::EngineEvent::RateLimitStatus(event) if event.next_dequeue_time == status.next_dequeue_time
        ));
    }

    #[tokio::test]
    async fn refresh_without_a_listing_persists_deleted_provider_state() {
        let fixture = TestEngine::new().await.expect("test engine");
        let mut torrent = insert(&fixture, Some("missing"), "hash", &Torrent::default()).await;
        fixture
            .engine
            .refresh_torrent(&mut torrent, None)
            .await
            .expect("refresh deleted torrent");
        assert_eq!(
            stored(&fixture, &torrent).await.rd_status_raw.as_deref(),
            Some("deleted")
        );
        assert!(fixture.fake.calls().iter().any(|call| matches!(
            call,
            ProviderCall::Refresh { torrent_id, remote: None } if *torrent_id == torrent.torrent_id
        )));
    }

    #[tokio::test]
    async fn sync_migrates_torbox_hash_ids_without_importing_duplicates() {
        let fake = FakeDebridProvider::new(Provider::TorBox);
        let remote = remote("42");
        fake.set_torrents(vec![remote.clone()]);
        let mut settings = Settings::default();
        settings.provider.auto_import = true;
        let fixture = TestEngine::with_provider(settings, fake)
            .await
            .expect("test engine");
        let torrent = insert(
            &fixture,
            Some(&remote.hash.to_uppercase()),
            &remote.hash,
            &Torrent::default(),
        )
        .await;
        fixture.engine.sync_provider().await.expect("sync provider");
        let persisted = stored(&fixture, &torrent).await;
        assert_eq!(persisted.rd_id.as_deref(), Some("42"));
        assert_eq!(persisted.client_kind, Some(Provider::TorBox));
        assert_eq!(
            fixture.store.torrents().list().await.expect("list").len(),
            1
        );
    }

    #[tokio::test]
    async fn sync_promotes_highway_spool_ids_by_case_insensitive_name() {
        let fake = FakeDebridProvider::new(Provider::Highway);
        let mut remote = remote("42");
        remote.filename = "Éxample".to_owned();
        fake.set_torrents(vec![remote]);
        let fixture = TestEngine::with_provider(Settings::default(), fake)
            .await
            .expect("test engine");
        let torrent = insert(
            &fixture,
            Some("0123456789abcdef0123456789abcdef"),
            "hash",
            &Torrent {
                rd_name: Some("éXAMPLE".to_owned()),
                ..Torrent::default()
            },
        )
        .await;
        fixture.engine.sync_provider().await.expect("sync provider");
        let persisted = stored(&fixture, &torrent).await;
        assert_eq!(persisted.rd_id.as_deref(), Some("42"));
        assert_eq!(persisted.client_kind, Some(Provider::Highway));
        assert_eq!(
            fixture.store.torrents().list().await.expect("list").len(),
            1
        );
    }

    #[test]
    fn id_migrations_reject_other_provider_ownership_and_invalid_spool_ids() {
        let candidate = |torrent: &Torrent, remote: &RemoteTorrent, kind| {
            let torrents = std::slice::from_ref(torrent);
            Provisional::index(torrents, kind).take(torrents, remote)
        };
        let remote = remote("42");
        let mut torrent = Torrent {
            hash: remote.hash.clone(),
            rd_id: Some(remote.hash.clone()),
            client_kind: Some(Provider::RealDebrid),
            ..Torrent::default()
        };
        assert_eq!(candidate(&torrent, &remote, Provider::TorBox), None);
        torrent.client_kind = Some(Provider::TorBox);
        assert_eq!(candidate(&torrent, &remote, Provider::TorBox), Some(0));
        assert_eq!(candidate(&torrent, &remote, Provider::RealDebrid), None);
        torrent.client_kind = None;
        torrent.rd_name = Some(remote.filename.clone());
        torrent.rd_id = Some("g123456789abcdef0123456789abcdef".to_owned());
        assert_eq!(candidate(&torrent, &remote, Provider::Highway), None);
        torrent.rd_id = Some("0123456789abcdef0123456789abcdef".to_owned());
        assert_eq!(candidate(&torrent, &remote, Provider::Highway), Some(0));
        let mut non_numeric = remote;
        non_numeric.id = "not-a-transfer-id".to_owned();
        assert_eq!(candidate(&torrent, &non_numeric, Provider::Highway), None);
    }

    #[test]
    fn highway_names_match_by_character_and_each_transfer_is_promoted_once() {
        let spooled = |digit: char, name: &str| Torrent {
            rd_id: Some(digit.to_string().repeat(32)),
            rd_name: Some(name.to_owned()),
            ..Torrent::default()
        };
        // All but the last name share one upper case.
        let torrents = [
            spooled('1', "straßes"),
            spooled('2', "strasses"),
            spooled('3', "STRAßES"),
            spooled('4', "other"),
        ];
        let mut provisional = Provisional::index(&torrents, Provider::Highway);
        let mut take = |name: &str| {
            let listed = RemoteTorrent {
                filename: name.to_owned(),
                ..remote("42")
            };
            provisional.take(&torrents, &listed)
        };
        assert_eq!(take("Straßes"), Some(0));
        assert_eq!(take("Straßes"), Some(2));
        assert_eq!(take("Straßes"), None);
        assert_eq!(take("Strasses"), Some(1));
        assert_eq!(take("Other"), Some(3));
    }

    #[tokio::test]
    async fn blank_ids_are_never_imported() {
        let mut settings = Settings::default();
        settings.provider.auto_import = true;
        let fixture = TestEngine::with_settings(settings)
            .await
            .expect("test engine");
        fixture
            .fake
            .set_torrents(vec![remote(""), remote(" "), remote("42")]);
        for _ in 0..2 {
            fixture.engine.sync_provider().await.expect("sync");
        }
        let torrents = fixture.store.torrents().list().await.expect("list");
        assert_eq!(torrents.len(), 1);
        assert_eq!(torrents[0].rd_id.as_deref(), Some("42"));
    }

    #[tokio::test]
    async fn an_id_listed_twice_is_imported_once_with_its_last_state() {
        let mut settings = Settings::default();
        settings.provider.auto_import = true;
        let fixture = TestEngine::with_settings(settings.clone())
            .await
            .expect("test engine");
        let mut latest = remote("42");
        latest.progress = 90;
        let mut torrents = Vec::new();
        fixture
            .engine
            .adopt_unknown(
                &settings,
                Provider::TorBox,
                &mut torrents,
                vec![&remote("42"), &remote("43"), &latest],
            )
            .await
            .expect("import");
        let stored = fixture.store.torrents().list().await.expect("list");
        assert_eq!(stored.len(), 2);
        assert_eq!(torrents.len(), 2);
        assert_eq!(stored[0].rd_id.as_deref(), Some("42"));
        assert_eq!(stored[0].rd_progress, Some(90));
    }

    #[test]
    fn every_torrent_of_a_large_account_is_matched_to_its_own_entry() {
        const COUNT: usize = 20_000;
        let hash = |index: usize| format!("{index:040x}");
        let torrents: Vec<_> = (0..COUNT)
            .map(|index| Torrent {
                hash: hash(index),
                // Every other torrent still has its hash as its id.
                rd_id: Some(if index % 2 == 0 {
                    hash(index).to_uppercase()
                } else {
                    index.to_string()
                }),
                ..Torrent::default()
            })
            .collect();
        // Listed in reverse, after as many torrents nobody knows.
        let remotes: Vec<_> = (0..2 * COUNT)
            .rev()
            .map(|index| RemoteTorrent {
                id: index.to_string(),
                hash: hash(index),
                ..RemoteTorrent::default()
            })
            .collect();
        let known = locate(&torrents, &remotes);
        let mut provisional = Provisional::index(&torrents, Provider::TorBox);
        for (position, (remote, known)) in remotes.iter().zip(known).enumerate() {
            let index = 2 * COUNT - 1 - position;
            assert_eq!(
                known.or_else(|| provisional.take(&torrents, remote)),
                (index < COUNT).then_some(index)
            );
        }
    }

    #[tokio::test]
    async fn one_undeletable_directory_does_not_keep_other_missing_torrents() {
        let mut settings = Settings::default();
        settings.provider.auto_delete = true;
        let fixture = TestEngine::with_settings(settings)
            .await
            .expect("test engine");
        let root =
            std::path::PathBuf::from(&fixture.engine.settings().download_client.download_path);
        // A category that is a symlink is refused by the local cleanup.
        #[cfg(unix)]
        std::os::unix::fs::symlink(fixture.tempdir.path(), root.join("linked"))
            .expect("linked category");
        tokio::fs::create_dir_all(root.join("Example"))
            .await
            .expect("directory");
        for (id, category) in [("first", Some("linked")), ("second", None)] {
            insert(
                &fixture,
                Some(id),
                id,
                &Torrent {
                    category: category.map(str::to_owned),
                    rd_name: Some("Example".to_owned()),
                    rd_status: Some(TorrentStatus::Downloading),
                    ..Torrent::default()
                },
            )
            .await;
        }
        fixture.engine.sync_provider().await.expect("sync");
        assert_eq!(
            fixture.store.torrents().list().await.expect("list"),
            Vec::new()
        );
        assert!(!root.join("Example").exists());
    }

    #[tokio::test]
    async fn an_unchanged_listing_writes_nothing() {
        let fixture = TestEngine::new().await.expect("test engine");
        let listed: Vec<_> = (0..20).map(|id| remote(&id.to_string())).collect();
        fixture.fake.set_torrents(listed.clone());
        for remote in &listed {
            insert(
                &fixture,
                Some(&remote.id),
                &remote.hash,
                &Torrent::default(),
            )
            .await;
        }
        let mut reader = fixture.store.torrents().reader().await.expect("reader");
        assert!(reader.poll().await.expect("read").is_some());
        fixture.engine.sync_provider().await.expect("first sync");
        assert!(
            reader.poll().await.expect("read").is_some(),
            "the mirror was stored"
        );
        fixture.engine.sync_provider().await.expect("second sync");
        assert!(
            reader.poll().await.expect("read").is_none(),
            "nothing changed"
        );
    }

    #[tokio::test]
    async fn auto_import_copies_provider_defaults_without_creating_a_retry_payload() {
        let fake = FakeDebridProvider::new(Provider::TorBox);
        fake.set_torrents(vec![remote("42")]);
        let mut settings = Settings::default();
        settings.download_client.client = DownloadClient::Aria2c;
        settings.provider.auto_import = true;
        let defaults = &mut settings.provider.default;
        defaults.category = Some("series".to_owned());
        defaults.host_download_action = TorrentHostDownloadAction::DownloadNone;
        defaults.finished_action = TorrentFinishedAction::RemoveProvider;
        defaults.finished_action_delay = 7;
        defaults.only_download_available_files = false;
        defaults.min_file_size = 123;
        defaults.include_regex = Some("include".to_owned());
        defaults.exclude_regex = Some("exclude".to_owned());
        defaults.torrent_retry_attempts = 5;
        defaults.download_retry_attempts = 6;
        defaults.delete_on_error = 8;
        defaults.torrent_lifetime = 9;
        defaults.priority = 10;
        let fixture = TestEngine::with_provider(settings, fake)
            .await
            .expect("test engine");
        fixture.engine.sync_provider().await.expect("sync import");
        fixture
            .engine
            .sync_provider()
            .await
            .expect("sync does not duplicate import");
        let torrents = fixture
            .store
            .torrents()
            .list()
            .await
            .expect("list torrents");
        assert_eq!(torrents.len(), 1);
        let torrent = stored(&fixture, &torrents[0]).await;
        assert_eq!(torrent.rd_id.as_deref(), Some("42"));
        assert_eq!(torrent.download_client, DownloadClient::Aria2c);
        assert_eq!(torrent.category.as_deref(), Some("series"));
        assert_eq!(
            torrent.host_download_action,
            TorrentHostDownloadAction::DownloadNone
        );
        assert_eq!(
            torrent.finished_action,
            TorrentFinishedAction::RemoveProvider
        );
        assert_eq!(torrent.finished_action_delay, 7);
        assert_eq!(torrent.download_action, TorrentDownloadAction::DownloadAll);
        assert_eq!(torrent.download_min_size, 123);
        assert_eq!(torrent.include_regex.as_deref(), Some("include"));
        assert_eq!(torrent.exclude_regex.as_deref(), Some("exclude"));
        assert_eq!(torrent.torrent_retry_attempts, 5);
        assert_eq!(torrent.download_retry_attempts, 6);
        assert_eq!(torrent.delete_on_error, 8);
        assert_eq!(torrent.lifetime, 9);
        assert_eq!(torrent.priority, Some(10));
        assert!(!torrent.is_file);
        assert!(torrent.payload.is_none());
    }

    #[tokio::test]
    async fn disabled_auto_import_leaves_unknown_provider_torrents_untracked() {
        let fixture = TestEngine::new().await.expect("test engine");
        fixture.fake.set_torrents(vec![remote("42")]);
        fixture.engine.sync_provider().await.expect("sync provider");
        assert_eq!(
            fixture.store.torrents().list().await.expect("list"),
            Vec::new()
        );
    }

    #[tokio::test]
    async fn auto_delete_removes_only_missing_nonqueued_unfinished_torrents() {
        let mut settings = Settings::default();
        settings.provider.auto_delete = true;
        let fixture = TestEngine::with_settings(settings)
            .await
            .expect("test engine");
        let mut retained = Vec::new();
        for (id, status) in [
            ("queued", Some(TorrentStatus::Queued)),
            ("finished", Some(TorrentStatus::Finished)),
            ("processing", Some(TorrentStatus::Processing)),
            ("unknown", None),
        ] {
            let torrent = insert(
                &fixture,
                Some(id),
                id,
                &Torrent {
                    rd_status: status,
                    ..Torrent::default()
                },
            )
            .await;
            if matches!(
                status,
                Some(TorrentStatus::Queued | TorrentStatus::Finished)
            ) {
                retained.push(torrent.torrent_id);
            }
        }
        insert(&fixture, None, "no-provider-id", &Torrent::default()).await;
        tokio::time::timeout(Duration::from_secs(5), fixture.engine.sync_provider())
            .await
            .expect("sync must not deadlock during deletion")
            .expect("sync auto deletion");
        let torrents = fixture.store.torrents().list().await.expect("list");
        assert_eq!(torrents.len(), retained.len());
        assert!(
            torrents
                .iter()
                .all(|torrent| retained.contains(&torrent.torrent_id))
        );
        assert!(
            !fixture
                .fake
                .calls()
                .iter()
                .any(|call| matches!(call, ProviderCall::Delete { .. }))
        );
    }

    #[tokio::test]
    async fn listing_failures_release_the_provider_lock_for_the_next_sync() {
        let fixture = TestEngine::new().await.expect("test engine");
        fixture.fake.queue_failure(
            ProviderOperation::ListTorrents,
            DebridError::Provider("listing unavailable".to_owned()),
        );
        assert!(fixture.engine.sync_provider().await.is_err());
        tokio::time::timeout(Duration::from_secs(5), fixture.engine.sync_provider())
            .await
            .expect("provider lock released after failure")
            .expect("next sync succeeds");
    }
    #[tokio::test]
    async fn sync_waits_for_the_provider_mutation_lock() {
        let fixture = TestEngine::new().await.expect("test engine");
        let guard = fixture.engine.inner.provider_lock.lock().await;
        assert!(
            tokio::time::timeout(Duration::from_millis(10), fixture.engine.sync_provider())
                .await
                .is_err()
        );
        assert_eq!(fixture.fake.calls(), Vec::new());
        drop(guard);
        fixture
            .engine
            .sync_provider()
            .await
            .expect("sync after mutation");
    }

    #[tokio::test]
    async fn auto_delete_removes_local_files_but_never_provider_content() {
        let mut settings = Settings::default();
        settings.provider.auto_delete = true;
        let fixture = TestEngine::with_settings(settings)
            .await
            .expect("test engine");
        let root = fixture
            .engine
            .settings()
            .download_client
            .download_path
            .clone();
        let directory = std::path::Path::new(&root).join("series").join("Example");
        tokio::fs::create_dir_all(&directory)
            .await
            .expect("create torrent directory");
        tokio::fs::write(directory.join("video.mkv"), b"downloaded data")
            .await
            .expect("write local file");
        let torrent = insert(
            &fixture,
            Some("removed"),
            "hash",
            &Torrent {
                category: Some("series".to_owned()),
                rd_name: Some("Example".to_owned()),
                rd_status: Some(TorrentStatus::Downloading),
                ..Torrent::default()
            },
        )
        .await;

        fixture.engine.sync_provider().await.expect("auto delete");

        assert!(!directory.exists());
        assert!(
            fixture
                .store
                .torrents()
                .get(torrent.torrent_id)
                .await
                .expect("query")
                .is_none()
        );
        assert!(
            !fixture
                .fake
                .calls()
                .iter()
                .any(|call| matches!(call, ProviderCall::Delete { .. }))
        );
    }

    #[tokio::test]
    async fn refresh_rate_limit_stops_sync_before_auto_delete_and_releases_the_lock() {
        let mut settings = Settings::default();
        settings.provider.auto_delete = true;
        let fixture = TestEngine::with_settings(settings)
            .await
            .expect("test engine");
        let remote = remote("42");
        fixture.fake.set_torrents(vec![remote.clone()]);
        let present = insert(&fixture, Some("42"), &remote.hash, &Torrent::default()).await;
        let missing = insert(&fixture, Some("missing"), "other-hash", &Torrent::default()).await;
        fixture
            .fake
            .queue_rate_limit(ProviderOperation::Refresh, Duration::from_secs(30));
        assert!(matches!(
            fixture
                .engine
                .sync_provider()
                .await
                .expect_err("refresh rate limit"),
            EngineError::Provider(DebridError::RateLimited { .. })
        ));
        assert_eq!(
            stored(&fixture, &missing).await.torrent_id,
            missing.torrent_id
        );
        assert_eq!(stored(&fixture, &present).await.rd_name, None);
        assert!(
            fixture
                .engine
                .rate_limit_status()
                .next_dequeue_time
                .is_some()
        );
        tokio::time::timeout(Duration::from_secs(5), fixture.engine.sync_provider())
            .await
            .expect("lock released after refresh error")
            .expect("second sync");
        assert!(
            fixture
                .store
                .torrents()
                .get(missing.torrent_id)
                .await
                .expect("query")
                .is_none()
        );
    }

    #[tokio::test]
    async fn listing_rate_limits_record_the_engine_cooldown() {
        let fixture = TestEngine::new().await.expect("test engine");
        fixture
            .fake
            .queue_rate_limit(ProviderOperation::ListTorrents, Duration::from_secs(20));
        assert!(matches!(
            fixture
                .engine
                .sync_provider()
                .await
                .expect_err("listing rate limit"),
            EngineError::Provider(DebridError::RateLimited { .. })
        ));
        let status = fixture.engine.rate_limit_status();
        assert!(status.next_dequeue_time.is_some());
        assert!(status.seconds_remaining > 0.0 && status.seconds_remaining <= 20.0);
    }

    #[tokio::test]
    async fn refresh_without_a_provider_id_preserves_the_queued_torrent() {
        let fixture = TestEngine::new().await.expect("test engine");
        let mut torrent = insert(
            &fixture,
            None,
            "queued-hash",
            &Torrent {
                rd_status: Some(TorrentStatus::Queued),
                ..Torrent::default()
            },
        )
        .await;
        let before = torrent.clone();
        let _ = fixture.fake.take_calls();

        fixture
            .engine
            .refresh_torrent(&mut torrent, None)
            .await
            .expect("queued refresh");

        assert_eq!(torrent, before);
        assert_eq!(stored(&fixture, &torrent).await, before);
        assert_eq!(fixture.fake.calls(), Vec::new());
    }
}
