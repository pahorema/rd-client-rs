//! Wire models of torrents, categories and transfer state.

use std::{
    cell::LazyCell,
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
};

use rdc_engine::{DownloadStats, Engine};
use rdc_model::{Torrent, TorrentStatus, paths, settings::Settings};
use serde::Serialize;
use serde_json::{Value, json};

use super::locations::{Locations, Root, file_path};

/// The ETA qBittorrent reports when it has no estimate; media managers show it as unknown.
const UNKNOWN_ETA: i64 = 8_640_000;

/// Selection, order and page of `torrents/info`.
#[derive(Default)]
pub(super) struct Query {
    /// Exact category; an empty one selects torrents without a category.
    pub(super) category: Option<String>,
    /// Lower-case hashes; empty for every torrent.
    pub(super) hashes: BTreeSet<String>,
    /// Global positions and category names when storage already filtered by hash.
    pub(super) queue: Option<rdc_store::QueueContext>,
    /// Lower-case state filter; empty for every state.
    pub(super) filter: String,
    /// Response field to order by instead of the queue order.
    pub(super) sort: Option<String>,
    pub(super) reverse: bool,
    /// Largest number of torrents; zero or less is unlimited.
    pub(super) limit: i32,
    /// Torrents to skip, counted from the end when negative.
    pub(super) offset: i32,
}

fn unix(timestamp: jiff::Timestamp) -> i64 {
    timestamp.as_second()
}

fn now() -> i64 {
    unix(jiff::Timestamp::now())
}

/// State of a torrent whose files can be imported: complete and not seeding.
const FINISHED: &str = "pausedUP";
const FAILED: &str = "error";
const STALLED: &str = "stalledDL";

/// State and transfer of a torrent, without anything read from disk.
struct Status {
    state: &'static str,
    /// Below 1 until the files can be imported.
    progress: f64,
    speed: i64,
}

impl Status {
    fn of(torrent: &Torrent, engine: &Engine) -> Self {
        let failed = torrent
            .error
            .as_deref()
            .is_some_and(|error| !error.trim().is_empty());
        if torrent.completed.is_some() && !failed {
            return Self {
                state: FINISHED,
                progress: 1.0,
                speed: 0,
            };
        }
        let percent = torrent.rd_progress.unwrap_or_default().clamp(0, 100);
        let provider = f64::from(i32::try_from(percent).unwrap_or(100)) / 100.0;
        let (progress, speed) = if torrent.downloads.is_empty() {
            (provider, torrent.rd_speed.unwrap_or_default().max(0))
        } else {
            let host = HostTransfer::of(torrent, engine);
            (provider.midpoint(host.progress()), host.speed)
        };
        let state = if failed {
            FAILED
        } else if torrent.rd_status == Some(TorrentStatus::Downloading)
            && torrent.rd_seeders.is_some_and(|seeders| seeders < 1)
        {
            STALLED
        } else if torrent.downloads.is_empty()
            && matches!(
                torrent.rd_status,
                None | Some(TorrentStatus::Queued | TorrentStatus::Processing)
            )
        {
            "queuedDL"
        } else {
            "downloading"
        };
        Self {
            state,
            progress: progress.min(0.99),
            speed,
        }
    }

    fn finished(&self) -> bool {
        self.state == FINISHED
    }

    /// Whether the torrent passes a lower-case `filter` of `torrents/info`.
    fn matches(&self, filter: &str) -> bool {
        match filter {
            "" | "all" => true,
            "downloading" | "resumed" => !self.finished() && self.state != FAILED,
            "completed" | "paused" => self.finished(),
            "active" => self.speed > 0,
            "inactive" => self.speed <= 0,
            "stalled" | "stalled_downloading" => self.state == STALLED,
            "stalled_uploading" => false,
            "errored" => self.state == FAILED,
            _ => self.state.eq_ignore_ascii_case(filter),
        }
    }

    #[expect(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        reason = "byte counts and seconds are estimates derived from a ratio"
    )]
    fn downloaded(&self, size: i64) -> i64 {
        (size as f64 * self.progress).round() as i64
    }

    /// Seconds left at the average pace since the torrent was started `elapsed` seconds ago.
    #[expect(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        reason = "byte counts and seconds are estimates derived from a ratio"
    )]
    fn eta(&self, elapsed: i64) -> i64 {
        if self.finished() {
            0
        } else if self.progress > 0.0 && self.state != FAILED {
            let elapsed = elapsed as f64;
            ((elapsed / self.progress - elapsed) as i64).min(UNKNOWN_ETA)
        } else {
            UNKNOWN_ETA
        }
    }
}

/// Combined transfer of a torrent's files from the provider to the host.
struct HostTransfer {
    done: i64,
    total: i64,
    speed: i64,
    /// Whether every file arrived; decides the progress of files of unknown size.
    finished: bool,
}

impl HostTransfer {
    fn of(torrent: &Torrent, engine: &Engine) -> Self {
        let files = LazyCell::new(|| torrent.files());
        let sizes = LazyCell::new(|| paths::FileSizes::new(&files, torrent.downloads.len()));
        let mut transfer = Self {
            done: 0,
            total: 0,
            speed: 0,
            finished: true,
        };
        for download in &torrent.downloads {
            let finished = download.download_finished.is_some() || download.completed.is_some();
            // After the transfer the counters describe the extraction, in percent.
            let stats = if finished {
                DownloadStats::default()
            } else {
                engine.download_stats(download.download_id)
            };
            let total = match i64::try_from(stats.bytes_total).unwrap_or(i64::MAX) {
                0 => sizes.get(download).unwrap_or(0),
                total => total,
            };
            let done = if finished {
                total
            } else {
                i64::try_from(stats.bytes_done).unwrap_or(i64::MAX)
            };
            transfer.done = transfer.done.saturating_add(done);
            transfer.total = transfer.total.saturating_add(total);
            transfer.speed = transfer
                .speed
                .saturating_add(i64::try_from(stats.speed).unwrap_or(i64::MAX));
            transfer.finished &= finished;
        }
        transfer
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "a ratio does not need every digit of the byte counts"
    )]
    fn progress(&self) -> f64 {
        if self.total > 0 {
            (self.done as f64 / self.total as f64).clamp(0.0, 1.0)
        } else if self.finished {
            1.0
        } else {
            0.0
        }
    }
}

/// An element of `torrents/info`, and of the torrents of `sync/maindata`.
#[derive(Serialize)]
struct Info<'a> {
    added_on: i64,
    amount_left: i64,
    auto_tmm: bool,
    availability: i32,
    category: &'a str,
    completed: i64,
    completion_on: i64,
    content_path: String,
    dl_limit: i32,
    dlspeed: i64,
    downloaded: i64,
    downloaded_session: i64,
    eta: i64,
    f_l_piece_prio: bool,
    force_start: bool,
    hash: &'a str,
    last_activity: i64,
    magnet_uri: &'static str,
    max_ratio: i32,
    max_seeding_time: i32,
    name: &'a str,
    num_complete: i32,
    num_incomplete: i32,
    num_leechs: i32,
    num_seeds: i64,
    priority: usize,
    progress: f32,
    ratio: i32,
    ratio_limit: i32,
    save_path: &'a str,
    seeding_time_limit: i32,
    seen_complete: i64,
    seq_dl: bool,
    size: i64,
    state: &'static str,
    super_seeding: bool,
    tags: &'static str,
    time_active: i64,
    total_size: i64,
    tracker: &'static str,
    up_limit: i32,
    uploaded: i64,
    uploaded_session: i64,
    upspeed: i32,
}

impl<'a> Info<'a> {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "the progress ratio does not need double precision"
    )]
    fn new(
        torrent: &'a Torrent,
        status: &Status,
        locations: &'a Locations<'_>,
        priority: usize,
    ) -> Self {
        let size = torrent.rd_size.unwrap_or_default();
        let done = status.downloaded(size);
        let current = now();
        let start = torrent
            .retry
            .filter(|retry| *retry > torrent.added)
            .unwrap_or(torrent.added);
        let elapsed = current.saturating_sub(unix(start)).max(0);
        Self {
            added_on: unix(torrent.added),
            amount_left: size.saturating_sub(done),
            auto_tmm: false,
            availability: 2,
            category: torrent.category.as_deref().unwrap_or_default(),
            completed: done,
            completion_on: torrent
                .completed
                .filter(|_| status.finished())
                .map_or(-1, unix),
            content_path: locations.content_path(torrent),
            dl_limit: -1,
            dlspeed: status.speed,
            downloaded: done,
            downloaded_session: done,
            eta: status.eta(elapsed),
            f_l_piece_prio: false,
            force_start: false,
            hash: &torrent.hash,
            last_activity: current,
            magnet_uri: "",
            max_ratio: -1,
            max_seeding_time: -1,
            // Like qBittorrent, a magnet without a name is called by its hash.
            name: torrent
                .rd_name
                .as_deref()
                .filter(|name| !name.trim().is_empty())
                .unwrap_or(&torrent.hash),
            num_complete: 10,
            num_incomplete: 0,
            num_leechs: 1,
            num_seeds: torrent.rd_seeders.unwrap_or(1),
            priority,
            progress: status.progress as f32,
            // Media managers remove a finished torrent once its ratio reaches the limit.
            ratio: 1,
            ratio_limit: 1,
            save_path: locations.save_path(torrent),
            seeding_time_limit: 1,
            seen_complete: current,
            seq_dl: false,
            size,
            state: status.state,
            super_seeding: false,
            tags: "",
            time_active: elapsed,
            total_size: size,
            tracker: "udp://tracker.opentrackr.org:1337",
            up_limit: -1,
            uploaded: done,
            uploaded_session: done,
            upspeed: 0,
        }
    }
}

/// Encodes the torrents selected by `query`. Looks at the download directory.
pub(super) fn list(
    torrents: &[Torrent],
    engine: &Engine,
    query: &Query,
) -> serde_json::Result<Vec<u8>> {
    let mut locations = Locations::new(&engine.settings(), torrents);
    if let Some(queue) = &query.queue {
        locations.exclude_categories(&queue.categories);
    }
    let mut selected: Vec<_> =
        torrents
            .iter()
            .enumerate()
            .filter(|(_, torrent)| {
                query.category.as_deref().is_none_or(|category| {
                    torrent.category.as_deref().unwrap_or_default() == category
                }) && (query.hashes.is_empty()
                    || query.hashes.contains(&torrent.hash.to_ascii_lowercase()))
            })
            .map(|(index, torrent)| (index, torrent, Status::of(torrent, engine)))
            .filter(|(_, _, status)| status.matches(&query.filter))
            .collect();
    if query.sort.is_none() {
        page(&mut selected, query);
    }
    let mut infos: Vec<_> = selected
        .iter()
        .map(|(index, torrent, status)| {
            let priority = query
                .queue
                .as_ref()
                .map_or(index + 1, |queue| queue.positions[*index]);
            Info::new(torrent, status, &locations, priority)
        })
        .collect();
    if let Some(field) = &query.sort {
        infos = sorted(infos, field, query.reverse)?;
        page(&mut infos, query);
    }
    serde_json::to_vec(&infos)
}

/// Number of torrents passing a lower-case state filter.
pub(super) fn count(torrents: &[Torrent], engine: &Engine, filter: &str) -> usize {
    if matches!(filter, "" | "all") {
        return torrents.len();
    }
    torrents
        .iter()
        .filter(|torrent| Status::of(torrent, engine).matches(filter))
        .count()
}

/// Keeps the page of `query`; like in qBittorrent, an offset outside the list is ignored.
fn page<T>(items: &mut Vec<T>, query: &Query) {
    let distance = usize::try_from(query.offset.unsigned_abs()).unwrap_or(usize::MAX);
    let offset = if query.offset < 0 {
        items.len().checked_sub(distance)
    } else {
        Some(distance)
    };
    if let Some(offset) = offset.filter(|offset| *offset < items.len()) {
        items.drain(..offset);
    }
    if let Some(limit) = usize::try_from(query.limit).ok().filter(|limit| *limit > 0) {
        items.truncate(limit);
    }
}

/// Orders by a response field; an unknown one keeps the queue order.
fn sorted<'a>(
    infos: Vec<Info<'a>>,
    field: &str,
    reverse: bool,
) -> serde_json::Result<Vec<Info<'a>>> {
    let mut keyed = infos
        .into_iter()
        .map(|info| {
            let mut key = serde_json::to_value(&info)?[field].take();
            if let Value::String(text) = &mut key {
                *text = text.to_lowercase();
            }
            Ok((key, info))
        })
        .collect::<serde_json::Result<Vec<_>>>()?;
    keyed.sort_by(|(left, _), (right, _)| {
        let order = match (left, right) {
            (Value::String(left), Value::String(right)) => left.cmp(right),
            (Value::Bool(left), Value::Bool(right)) => left.cmp(right),
            _ => left
                .as_f64()
                .partial_cmp(&right.as_f64())
                .unwrap_or(Ordering::Equal),
        };
        if reverse { order.reverse() } else { order }
    });
    Ok(keyed.into_iter().map(|(_, info)| info).collect())
}

pub(super) fn files(torrent: &Torrent) -> Value {
    let finished =
        torrent.completed.is_some() || torrent.rd_status == Some(TorrentStatus::Finished);
    torrent
        .files()
        .iter()
        .enumerate()
        .map(|(index, file)| {
            json!({
                "index": index,
                "name": file_path(torrent, &file.path),
                "size": file.bytes,
                "progress": if file.selected && finished { 1.0 } else { 0.0 },
                "priority": i32::from(file.selected),
                "is_seed": false,
            })
        })
        .collect()
}

pub(super) fn properties(torrent: &Torrent, engine: &Engine, settings: &Settings) -> Value {
    let status = Status::of(torrent, engine);
    let (done, total) = if torrent.downloads.is_empty() {
        let size = torrent.rd_size.unwrap_or_default();
        (status.downloaded(size), size)
    } else {
        let host = HostTransfer::of(torrent, engine);
        (host.done, host.total)
    };
    let current = now();
    let added = unix(torrent.added);
    let elapsed = current.saturating_sub(added).max(0);
    json!({
        "addition_date": added,
        "comment": "rd-client",
        "completion_date": torrent.completed.filter(|_| status.finished()).map_or(-1, unix),
        "created_by": "rd-client",
        "creation_date": added,
        "dl_limit": -1,
        "dl_speed": status.speed,
        "dl_speed_avg": status.speed,
        "eta": status.eta(elapsed),
        "is_private": false,
        "last_seen": current,
        "nb_connections": 0,
        "nb_connections_limit": 100,
        "peers": 0,
        "peers_total": 2,
        "piece_size": total,
        "pieces_have": torrent.downloads.iter().filter(|d| d.completed.is_some()).count(),
        "pieces_num": torrent.downloads.len(),
        "reannounce": 0,
        "save_path": Locations::new(settings, std::slice::from_ref(torrent)).save_path(torrent),
        "seeding_time": 1,
        "seeds": 100,
        "seeds_total": 100,
        "share_ratio": 9999,
        "time_elapsed": elapsed,
        "total_downloaded": done,
        "total_downloaded_session": done,
        "total_size": total,
        "total_uploaded": done,
        "total_uploaded_session": done,
        "total_wasted": 0,
        "up_limit": -1,
        "up_speed": 0,
        "up_speed_avg": 0,
    })
}

/// A stand-in tracker naming the provider's host, contacted and working (status 2).
pub(super) fn trackers(torrent: &Torrent) -> Value {
    let kind = torrent
        .client_kind
        .map_or_else(String::new, |kind| kind.to_string());
    let host = torrent.rd_host.as_deref().unwrap_or(&kind);
    let seeds = torrent.rd_seeders.unwrap_or(1);
    json!([{
        "url": format!("http://{host}/**").to_lowercase(),
        "tier": 0,
        "status": 2,
        "num_peers": seeds,
        "num_seeds": seeds,
        "num_leeches": 0,
        "num_downloaded": 0,
        "msg": format!("Fake Tracker for {kind}"),
    }])
}

/// Category names of the settings, which store them separated by commas.
pub(super) fn configured_categories(settings: &Settings) -> impl Iterator<Item = &str> {
    settings
        .general
        .categories
        .as_deref()
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
}

/// Configured categories and those of torrents, by their exact name: media managers look
/// theirs up case-sensitively, and the engine writes to a directory of that name.
pub(super) fn categories<'a>(
    used: impl Iterator<Item = &'a str>,
    settings: &'a Settings,
) -> BTreeMap<String, Value> {
    let root = Root::new(settings);
    let names: BTreeSet<&str> = used
        .filter(|name| !name.trim().is_empty())
        .chain(configured_categories(settings))
        .collect();
    names
        .into_iter()
        .map(|name| {
            let category = json!({"name": name, "savePath": root.category(name)});
            (name.to_owned(), category)
        })
        .collect()
}

/// The configured limit in bytes per second; the setting is in MiB per second.
fn download_limit(settings: &Settings) -> i64 {
    i64::from(settings.download_client.max_speed.max(0)) * 1024 * 1024
}

pub(super) fn transfer(engine: &Engine) -> Value {
    json!({
        "connection_status": "connected",
        "dht_nodes": 0,
        "dl_info_data": engine.session_downloaded_bytes(),
        "dl_info_speed": engine.active_download_speed_sum(),
        "dl_rate_limit": download_limit(&engine.settings()),
        "up_info_data": 0,
        "up_info_speed": 0,
        "up_rate_limit": 0,
    })
}

/// Response of `sync/maindata`, always a full update.
#[derive(Serialize)]
struct MainData<'a> {
    categories: BTreeMap<String, Value>,
    full_update: bool,
    rid: i32,
    server_state: Value,
    tags: [&'static str; 0],
    torrents: BTreeMap<&'a str, Info<'a>>,
    trackers: BTreeMap<&'static str, Value>,
}

/// Encodes the whole state. Looks at the download directory.
pub(super) fn sync(torrents: &[Torrent], engine: &Engine) -> serde_json::Result<Vec<u8>> {
    let settings = engine.settings();
    let locations = Locations::new(&settings, torrents);
    let downloaded = engine.session_downloaded_bytes();
    serde_json::to_vec(&MainData {
        categories: categories(
            torrents.iter().filter_map(|t| t.category.as_deref()),
            &settings,
        ),
        full_update: true,
        rid: 0,
        server_state: json!({
            "alltime_dl": downloaded,
            "alltime_ul": 0,
            "average_time_queue": 0,
            "connection_status": "connected",
            "dht_nodes": 0,
            "dl_info_data": downloaded,
            "dl_info_speed": engine.active_download_speed_sum(),
            "dl_rate_limit": download_limit(&settings),
            "free_space_on_disk": null,
            "global_ratio": "0.00",
            "queued_io_jobs": 0,
            "queueing": true,
            "read_cache_hits": "0",
            "read_cache_overload": "0",
            "refresh_interval": 1500,
            "total_buffers_size": 0,
            "total_peer_connections": 0,
            "total_queued_size": 0,
            "total_wasted_session": 0,
            "up_info_data": 0,
            "up_info_speed": 0,
            "up_rate_limit": 0,
            "use_alt_speed_limits": false,
            "write_cache_overload": "0",
        }),
        tags: [],
        torrents: torrents
            .iter()
            .enumerate()
            .map(|(index, torrent)| {
                let status = Status::of(torrent, engine);
                let info = Info::new(torrent, &status, &locations, index + 1);
                (torrent.hash.as_str(), info)
            })
            .collect(),
        trackers: BTreeMap::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdc_engine::testing::TestEngine;
    use rdc_model::{Download, Provider, RemoteFile};

    const SEP: char = std::path::MAIN_SEPARATOR;

    fn info(torrent: &Torrent, engine: &Engine) -> Value {
        let list = list(std::slice::from_ref(torrent), engine, &Query::default()).unwrap();
        serde_json::from_slice::<Value>(&list).unwrap()[0].take()
    }

    fn file(id: i64, path: &str, bytes: i64, selected: bool) -> RemoteFile {
        RemoteFile {
            id,
            path: path.to_owned(),
            bytes,
            selected,
            download_link: None,
        }
    }

    fn download(name: &str, finished: bool) -> Download {
        let finished = finished.then(jiff::Timestamp::now);
        Download {
            file_name: Some(name.to_owned()),
            link: Some(format!("https://example.com/{name}")),
            download_finished: finished,
            ..Download::default()
        }
    }

    #[tokio::test]
    async fn torrent_models_report_completion_and_selected_file_paths() {
        let fixture = TestEngine::new().await.unwrap();
        let settings = fixture.engine.settings();
        let root = Root::new(&settings);
        let mut torrent = Torrent {
            hash: "abc".to_owned(),
            rd_name: Some("Film".to_owned()),
            rd_size: Some(1000),
            rd_progress: Some(100),
            added: jiff::Timestamp::now(),
            ..Torrent::default()
        };
        torrent.set_files(&[
            file(45, "/Film.mkv", 1000, true),
            file(46, "/Film.nfo", 2, false),
        ]);
        let pending = info(&torrent, &fixture.engine);
        assert!(pending["progress"].as_f64().unwrap() < 1.0);
        assert_eq!(pending["completion_on"], -1);
        assert_eq!(
            pending["content_path"],
            format!("{}Film.mkv{SEP}", root.path())
        );
        assert_eq!(files(&torrent)[0]["index"], 0);
        assert_eq!(files(&torrent)[0]["priority"], 1);
        assert_eq!(files(&torrent)[1]["priority"], 0);
        torrent.rd_progress = Some(42);
        assert_eq!(info(&torrent, &fixture.engine)["amount_left"], 580);
        assert_eq!(
            properties(&torrent, &fixture.engine, &settings)["total_downloaded"],
            420
        );
        torrent.rd_progress = Some(100);
        torrent.completed = Some(jiff::Timestamp::now());
        let finished = info(&torrent, &fixture.engine);
        assert_eq!(finished["state"], "pausedUP");
        assert_eq!(finished["progress"], 1.0);
        assert_eq!(finished["amount_left"], 0);
        assert_eq!(files(&torrent)[0]["progress"], 1.0);
        torrent.downloads.push(Download {
            completed: Some(jiff::Timestamp::now()),
            ..download("Film.mkv", true)
        });
        assert_eq!(
            properties(&torrent, &fixture.engine, &settings)["total_downloaded"],
            1000
        );
        torrent.client_kind = Some(Provider::TorBox);
        assert_eq!(
            info(&torrent, &fixture.engine)["content_path"],
            format!("{}Film{SEP}", root.path())
        );
    }

    #[tokio::test]
    async fn states_tell_waiting_failed_and_finished_torrents_apart() {
        let fixture = TestEngine::new().await.unwrap();
        let engine = &fixture.engine;
        let queued = Torrent {
            hash: "abc".to_owned(),
            rd_status: Some(TorrentStatus::Queued),
            added: jiff::Timestamp::now(),
            ..Torrent::default()
        };
        let waiting = info(&queued, engine);
        assert_eq!(waiting["state"], "queuedDL");
        assert_eq!(waiting["eta"], UNKNOWN_ETA);
        assert_eq!(waiting["name"], "abc", "a magnet without a name");

        let downloading = Torrent {
            rd_status: Some(TorrentStatus::Downloading),
            rd_progress: Some(50),
            rd_seeders: Some(3),
            rd_speed: Some(7),
            ..queued.clone()
        };
        let stalled = Torrent {
            rd_seeders: Some(0),
            rd_speed: None,
            ..downloading.clone()
        };
        let failed = Torrent {
            rd_progress: Some(100),
            error: Some("Could not add to provider".to_owned()),
            completed: Some(jiff::Timestamp::now()),
            ..queued.clone()
        };
        let finished = Torrent {
            completed: Some(jiff::Timestamp::now()),
            ..queued.clone()
        };
        let failure = info(&failed, engine);
        assert_eq!(failure["state"], "error");
        assert_eq!(failure["completion_on"], -1);
        assert!(failure["progress"].as_f64().unwrap() < 1.0);

        let all = [queued, downloading, stalled, failed, finished];
        for (filter, expected) in [
            ("", &[0, 1, 2, 3, 4][..]),
            ("downloading", &[0, 1, 2]),
            ("completed", &[4]),
            ("paused", &[4]),
            ("resumed", &[0, 1, 2]),
            ("active", &[1]),
            ("inactive", &[0, 2, 3, 4]),
            ("stalled", &[2]),
            ("stalled_uploading", &[]),
            ("errored", &[3]),
            ("queueddl", &[0]),
        ] {
            let matching: Vec<_> = (0..all.len())
                .filter(|index| Status::of(&all[*index], engine).matches(filter))
                .collect();
            assert_eq!(matching, expected, "{filter}");
            assert_eq!(count(&all, engine, filter), expected.len(), "{filter}");
        }
    }

    #[tokio::test]
    async fn host_progress_weighs_files_by_size_while_they_are_unpacked() {
        let fixture = TestEngine::new().await.unwrap();
        let mut torrent = Torrent {
            rd_progress: Some(100),
            rd_status: Some(TorrentStatus::Finished),
            ..Torrent::default()
        };
        torrent.set_files(&[file(1, "a.rar", 300, true), file(2, "b.rar", 100, true)]);
        torrent.downloads = vec![download("a.rar", true), download("b.rar", false)];
        let status = Status::of(&torrent, &fixture.engine);
        assert!((status.progress - 0.875).abs() < 1e-9);

        // Sizes are unknown, but everything arrived.
        torrent.rd_files = None;
        torrent.downloads = vec![download("a.rar", true)];
        let status = Status::of(&torrent, &fixture.engine);
        assert_eq!(status.state, "downloading");
        assert!((status.progress - 0.99).abs() < 1e-9);
    }

    #[test]
    fn pages_follow_qbittorrent_rules() {
        for (offset, limit, expected) in [
            (0, 0, &[1, 2, 3, 4][..]),
            (1, 2, &[2, 3]),
            (-1, 0, &[4]),
            (-9, 1, &[1]),
            (4, 0, &[1, 2, 3, 4]),
            (0, -1, &[1, 2, 3, 4]),
        ] {
            let mut items = vec![1, 2, 3, 4];
            let query = Query {
                limit,
                offset,
                ..Query::default()
            };
            page(&mut items, &query);
            assert_eq!(items, expected, "offset {offset}, limit {limit}");
        }
    }

    #[test]
    fn categories_keep_their_exact_names_and_directories() {
        let mut settings = Settings::default();
        settings.download_client.mapped_path = "/media".to_owned();
        settings.general.categories = Some("tv, Movies,,a/b".to_owned());
        let torrent = |category: &str| Torrent {
            category: Some(category.to_owned()),
            ..Torrent::default()
        };
        let torrents = [torrent("Movies"), torrent("TV"), torrent(" ")];
        assert_eq!(
            json!(categories(
                torrents.iter().filter_map(|t| t.category.as_deref()),
                &settings
            )),
            json!({
                "Movies": {"name": "Movies", "savePath": "/media/Movies"},
                "TV": {"name": "TV", "savePath": "/media/TV"},
                "a/b": {"name": "a/b", "savePath": "/media/ab"},
                "tv": {"name": "tv", "savePath": "/media/tv"},
            })
        );
    }
}
