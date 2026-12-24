//! Authenticated server-sent updates for the web client.

use std::{
    collections::HashMap,
    convert::Infallible,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

use axum::{
    Extension, Router,
    extract::{RawQuery, State},
    http::HeaderMap,
    response::{
        IntoResponse,
        sse::{Event, KeepAlive, Sse},
    },
    routing::get,
};
use rdc_engine::{DownloadStats, Engine, EngineEvent};
use rdc_model::Torrent;
use rdc_store::Store;
use tokio::{
    sync::{mpsc, watch},
    task::AbortHandle,
    time::MissedTickBehavior,
};
use tokio_stream::wrappers::ReceiverStream;
use uuid::Uuid;

use crate::{
    app::AppState,
    auth::RequestUser,
    dto::{TorrentDto, Variant},
};

/// Literal routes used for case-insensitive matching.
pub(crate) const PATHS: &[&str] = &["/api/events"];

/// Register the event stream.
pub(crate) fn routes() -> Router<AppState> {
    Router::new().route(PATHS[0], get(stream))
}

/// Only the current list and its last transition are retained. The full JSON
/// is built lazily, once per revision, for new, lagging or legacy clients.
#[derive(Debug, Default)]
struct Snapshot {
    revision: u64,
    rows: Vec<TorrentDto>,
    full: OnceLock<String>,
    patch: Option<String>,
    stats: HashMap<Uuid, DownloadStats>,
}

impl Snapshot {
    fn refresh(&mut self, persisted: Option<Vec<Torrent>>, stats: HashMap<Uuid, DownloadStats>) {
        let sample = |id| stats.get(&id).copied().unwrap_or_default();
        let mut changed = Vec::new();
        let structural = if let Some(torrents) = persisted {
            let structural = self.revision == 0
                || !self
                    .rows
                    .iter()
                    .map(|t| t.torrent_id)
                    .eq(torrents.iter().map(|t| t.torrent_id));
            if structural {
                self.rows.clear();
                self.rows.extend(
                    torrents
                        .into_iter()
                        .map(|t| TorrentDto::with_stats(t, Variant::Update, sample)),
                );
            } else {
                for (row, t) in self.rows.iter_mut().zip(torrents) {
                    let next = TorrentDto::with_stats(t, Variant::Update, sample);
                    if *row != next {
                        *row = next;
                        changed.push(&*row);
                    }
                }
            }
            structural
        } else {
            if self.stats == stats {
                return;
            }
            for row in &mut self.rows {
                if row.refresh_stats(sample) {
                    changed.push(&*row);
                }
            }
            false
        };
        self.stats = stats;
        if !structural && changed.is_empty() {
            return;
        }
        self.revision += 1;
        self.full.take();
        self.patch = (!structural)
            .then(|| serde_json::to_string(&changed).expect("serializable torrent rows"));
    }

    fn message(&self, last: &mut u64, delta: bool) -> Option<(&'static str, &str)> {
        if self.revision == 0 || (delta && self.revision == *last) {
            return None;
        }
        let previous = std::mem::replace(last, self.revision);
        if delta
            && previous != 0
            && previous + 1 == self.revision
            && let Some(data) = &self.patch
        {
            return Some(("patch", data));
        }
        let data = self
            .full
            .get_or_init(|| serde_json::to_string(&self.rows).expect("serializable torrent rows"));
        Some(("update", data))
    }
}

/// Torrent list updates shared by every open event stream: one task reads the torrents
/// once a second while at least one stream is open, and every stream sends its result.
#[derive(Clone, Debug)]
pub(crate) struct Updates(Arc<Mutex<Hub>>);

#[derive(Debug)]
struct Hub {
    streams: usize,
    snapshots: watch::Sender<Snapshot>,
    producer: Option<AbortHandle>,
}

impl Default for Updates {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(Hub {
            streams: 0,
            snapshots: watch::Sender::new(Snapshot::default()),
            producer: None,
        })))
    }
}

impl Updates {
    /// Registers a stream, starting the shared reader for the first one.
    fn connect(&self, engine: &Engine, store: &Store) -> (Connected, watch::Receiver<Snapshot>) {
        let mut hub = self.0.lock().expect("event connection lock poisoned");
        hub.streams += 1;
        if hub.producer.is_none() {
            engine.set_ui_connected(true);
            let producer = tokio::spawn(produce(
                engine.clone(),
                store.clone(),
                hub.snapshots.clone(),
            ));
            hub.producer = Some(producer.abort_handle());
        }
        let mut snapshots = hub.snapshots.subscribe();
        // Send the latest list right away when the reader already runs.
        snapshots.mark_changed();
        (
            Connected {
                updates: self.clone(),
                engine: engine.clone(),
            },
            snapshots,
        )
    }
}

/// Unregisters a stream when dropped, stopping the shared reader after the last one.
struct Connected {
    updates: Updates,
    engine: Engine,
}

impl Drop for Connected {
    fn drop(&mut self) {
        let mut hub = self
            .updates
            .0
            .lock()
            .expect("event connection lock poisoned");
        hub.streams -= 1;
        if hub.streams == 0 {
            if let Some(producer) = hub.producer.take() {
                producer.abort();
            }
            // Drop the cached list and isolate any final publish by the aborted task.
            hub.snapshots = watch::Sender::new(Snapshot::default());
            self.engine.set_ui_connected(false);
        }
    }
}

async fn produce(engine: Engine, store: Store, snapshots: watch::Sender<Snapshot>) {
    let mut ticker = tokio::time::interval(Duration::from_secs(1));
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut reader = None;
    loop {
        ticker.tick().await;
        let result = async {
            if reader.is_none() {
                reader = Some(store.torrents().reader().await?);
            }
            reader.as_mut().expect("reader initialized").poll().await
        }
        .await;
        match result {
            Ok(rows) => {
                let stats = engine.active_stats();
                // Notify legacy clients each second, even for an unchanged list.
                snapshots.send_modify(|current| current.refresh(rows, stats));
            }
            Err(error) => {
                reader = None;
                tracing::warn!(%error, "Cannot prepare torrent update");
            }
        }
    }
}

async fn stream(
    State(state): State<AppState>,
    Extension(user): Extension<RequestUser>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> impl IntoResponse {
    let anonymous = user == RequestUser::AuthenticationDisabled;
    let delta = query.is_some_and(|q| {
        url::form_urlencoded::parse(q.as_bytes()).any(|(key, value)| key == "delta" && value == "1")
    });
    let mut events = state.engine.subscribe();
    let (connected, mut snapshots) = state.updates.connect(&state.engine, &state.store);
    // Backpressure coalesces updates in the watch channel rather than queuing
    // many megabytes of outdated lists per slow client.
    let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(1);
    let shutdown = state.shutdown;
    tokio::spawn(async move {
        let _connected = connected;
        let mut last = 0;
        loop {
            let event = tokio::select! {
                () = tx.closed() => break,
                () = shutdown.cancelled() => break,
                changed = snapshots.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    // A long-lived stream must not outlive logout, credential
                    // rotation, cookie expiry or an authentication mode change.
                    if state.policy.is_disabled() != anonymous
                        || (!anonymous && !state.sessions.is_authenticated(&headers).await)
                    {
                        break;
                    }
                    let snapshot = snapshots.borrow_and_update();
                    let Some((name, data)) = snapshot.message(&mut last, delta) else { continue };
                    Event::default().event(name).data(data)
                }
                result = events.recv() => {
                    let event = match result {
                        Ok(EngineEvent::DiskSpaceStatus(status)) => Event::default().event("diskSpaceStatus").json_data(status),
                        Ok(EngineEvent::RateLimitStatus(status)) => Event::default().event("rateLimitStatus").json_data(status),
                        Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    };
                    match event {
                        Ok(event) => event,
                        Err(error) => {
                            tracing::warn!(%error, "Cannot serialize event");
                            continue;
                        }
                    }
                }
            };
            // A client that stopped reading fills the channel; shutdown must still end it.
            tokio::select! {
                sent = tx.send(Ok(event)) => if sent.is_err() { break },
                () = shutdown.cancelled() => break,
            }
        }
    });
    Sse::new(ReceiverStream::new(rx)).keep_alive(KeepAlive::default())
}

#[cfg(test)]
mod benchmark;

#[cfg(test)]
mod tests {
    use super::*;
    use rdc_engine::testing::TestEngine;

    #[test]
    fn delta_requires_an_exact_predecessor_and_restores_order_on_structural_changes() {
        let mut snapshot = Snapshot::default();
        let first = Torrent {
            torrent_id: Uuid::from_u128(1),
            ..Torrent::default()
        };
        let mut second = Torrent {
            torrent_id: Uuid::from_u128(2),
            ..Torrent::default()
        };
        let mut last = 0;
        let mut lagging = 0;
        snapshot.refresh(Some(vec![first.clone(), second.clone()]), HashMap::new());
        assert_eq!(snapshot.message(&mut last, true).unwrap().0, "update");
        assert_eq!(snapshot.message(&mut lagging, true).unwrap().0, "update");
        assert_eq!(snapshot.message(&mut last, true), None);
        second.category = Some("films".into());
        snapshot.refresh(Some(vec![first.clone(), second.clone()]), HashMap::new());
        let (name, data) = snapshot.message(&mut last, true).unwrap();
        assert_eq!(name, "patch");
        let patch: Vec<serde_json::Value> = serde_json::from_str(data).unwrap();
        assert_eq!(patch.len(), 1);
        assert_eq!(patch[0]["category"], "films");
        let (_, full) = snapshot.message(&mut 0, true).unwrap();
        let rows: Vec<serde_json::Value> = serde_json::from_str(full).unwrap();
        assert_eq!(rows[1], patch[0]);
        second.category = None;
        snapshot.refresh(Some(vec![first.clone(), second.clone()]), HashMap::new());
        assert_eq!(snapshot.message(&mut lagging, true).unwrap().0, "update");
        assert_eq!(snapshot.message(&mut last, true).unwrap().0, "patch");
        snapshot.refresh(Some(vec![second.clone(), first]), HashMap::new());
        let (name, data) = snapshot.message(&mut last, true).unwrap();
        assert_eq!(name, "update");
        let rows: Vec<serde_json::Value> = serde_json::from_str(data).unwrap();
        assert_eq!(rows[0]["torrentId"], second.torrent_id.to_string());
        snapshot.refresh(Some(vec![second]), HashMap::new());
        assert_eq!(snapshot.message(&mut last, true).unwrap().0, "update");
        assert_eq!(snapshot.message(&mut last, false).unwrap().0, "update");
        snapshot.refresh(Some(vec![]), HashMap::new());
        assert_eq!(snapshot.message(&mut last, true), Some(("update", "[]")));
    }

    #[test]
    fn progress_only_changes_update_counters_and_status_even_without_database_writes() {
        let mut snapshot = Snapshot::default();
        let id = Uuid::from_u128(7);
        let t = Torrent {
            downloads: vec![rdc_model::Download {
                download_id: id,
                download_started: Some(jiff::Timestamp::now()),
                ..rdc_model::Download::default()
            }],
            ..Torrent::default()
        };
        let mut last = 0;
        snapshot.refresh(Some(vec![t]), HashMap::new());
        snapshot.message(&mut last, true).unwrap();
        let stats = DownloadStats {
            bytes_total: 100,
            bytes_done: 25,
            speed: 512,
        };
        snapshot.refresh(None, HashMap::from([(id, stats)]));
        let (name, data) = snapshot.message(&mut last, true).unwrap();
        assert_eq!(name, "patch");
        let patch: serde_json::Value = serde_json::from_str(data).unwrap();
        assert_eq!(patch[0]["downloads"][0]["bytesDone"], 25);
        assert!(patch[0]["statusText"].as_str().unwrap().contains("25.00%"));
        snapshot.refresh(None, HashMap::from([(id, stats)]));
        assert_eq!(snapshot.message(&mut last, true), None);
        snapshot.refresh(None, HashMap::new());
        let (_, data) = snapshot.message(&mut last, true).unwrap();
        let patch: serde_json::Value = serde_json::from_str(data).unwrap();
        assert_eq!(patch[0]["downloads"][0]["bytesDone"], 0);
    }

    #[tokio::test]
    async fn streams_share_one_reader_that_stops_with_the_last_stream() {
        let fixture = TestEngine::new().await.unwrap();
        let updates = Updates::default();
        let (first, mut first_rx) = updates.connect(&fixture.engine, &fixture.store);
        let (second, mut second_rx) = updates.connect(&fixture.engine, &fixture.store);
        let producer = updates.0.lock().unwrap().producer.clone().unwrap();
        for receiver in [&mut first_rx, &mut second_rx] {
            let snapshot = receiver.wait_for(|s| s.revision > 0).await.unwrap();
            assert_eq!(snapshot.message(&mut 0, true), Some(("update", "[]")));
        }
        drop(first);
        assert!(!producer.is_finished());
        drop(second);
        tokio::time::timeout(Duration::from_secs(5), async {
            while !producer.is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(updates.0.lock().unwrap().producer.is_none());
    }
}
