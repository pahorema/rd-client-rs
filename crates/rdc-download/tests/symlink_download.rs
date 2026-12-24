//! Behaviour of the symlink engine against temporary mount directories.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use rdc_download::{
    CANCELLED_MESSAGE, DownloadEngine, Progress, SourceLookup, SymlinkDownload, SymlinkRequest,
};

struct Layout {
    _root: tempfile::TempDir,
    mount: PathBuf,
    downloads: PathBuf,
}

impl Layout {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("temp dir");
        let mount = root.path().join("mount");
        let downloads = root.path().join("downloads");
        std::fs::create_dir_all(&mount).expect("mount");
        std::fs::create_dir_all(&downloads).expect("downloads");
        Self {
            _root: root,
            mount,
            downloads,
        }
    }

    /// Creates a file below the mount and returns its path.
    fn mount_file(&self, relative: &str) -> PathBuf {
        let path = self.mount.join(relative);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
        std::fs::write(&path, relative.as_bytes()).expect("file");
        path
    }

    fn request(&self, relative: &str) -> SymlinkRequest {
        SymlinkRequest {
            mount_path: format!("{}/", self.mount.display()),
            relative_path: relative.to_owned(),
            destination: self.downloads.join(file_name(relative)),
            lookup: SourceLookup::Search,
        }
    }
}

fn file_name(relative: &str) -> &str {
    relative.rsplit('/').next().expect("file name")
}

fn engine(request: SymlinkRequest) -> SymlinkDownload {
    SymlinkDownload::new(request).with_retry_step(Duration::from_millis(1))
}

async fn link(request: SymlinkRequest) -> (Result<String, String>, PathBuf) {
    let destination = request.destination.clone();
    let engine = engine(request);
    let result = engine
        .start()
        .await
        .map_err(|error| error.message().to_owned());
    assert_eq!(
        engine.completion().outcome(),
        Some(result.clone().map(|_| ())),
        "completion matches start"
    );
    (result, destination)
}

fn assert_links_to(link: &Path, source: &Path) {
    assert_eq!(std::fs::read_link(link).expect("is a link"), source);
    assert_eq!(
        std::fs::read(link).expect("link resolves"),
        std::fs::read(source).expect("source")
    );
}

#[tokio::test]
async fn links_the_file_found_at_the_expected_path() {
    let layout = Layout::new();
    let source = layout.mount_file("Movie/Movie.mkv");
    let (result, destination) = link(layout.request("Movie/Movie.mkv")).await;
    assert_eq!(result, Ok(source.display().to_string()));
    assert_links_to(&destination, &source);
}

#[tokio::test]
async fn files_without_extension_are_linked() {
    let layout = Layout::new();
    let source = layout.mount_file("Show.S01/S01");
    let (result, destination) = link(layout.request("Show.S01/S01")).await;
    assert_eq!(result, Ok(source.display().to_string()));
    assert_links_to(&destination, &source);
}

#[tokio::test]
async fn missing_mount_is_reported() {
    let layout = Layout::new();
    let mut request = layout.request("Movie/Movie.mkv");
    request.mount_path = format!("{}/absent/", layout.mount.display());
    let (result, _) = link(request).await;
    assert_eq!(
        result,
        Err(format!(
            "Mount path {}/absent does not exist!",
            layout.mount.display()
        ))
    );
}

#[tokio::test]
async fn subdirectories_are_not_searched_without_trailing_star() {
    let layout = Layout::new();
    layout.mount_file("torrents/Movie/Movie.mkv");
    let (result, destination) = link(layout.request("Movie/Movie.mkv")).await;
    assert_eq!(
        result,
        Err("Could not find file from rclone mount!".to_owned())
    );
    assert!(std::fs::symlink_metadata(destination).is_err());
}

#[tokio::test]
async fn cancel_before_start_completes_the_engine() {
    let layout = Layout::new();
    let engine = engine(layout.request("Movie/Movie.mkv"));
    engine.cancel().await;
    assert_eq!(
        engine.completion().outcome(),
        Some(Err(CANCELLED_MESSAGE.to_owned()))
    );
    let error = engine.start().await.expect_err("cancelled");
    assert_eq!(error.message(), CANCELLED_MESSAGE);
}

#[tokio::test]
async fn compressed_files_are_refused() {
    let layout = Layout::new();
    for name in [
        "Movie/archive.zip",
        "Movie/archive.rar",
        "Movie/archive.tar",
        "Movie/archive.RAR",
    ] {
        layout.mount_file(name);
        let (result, _) = link(layout.request(name)).await;
        assert_eq!(
            result,
            Err("Cant handle compressed files with symlink downloader".to_owned()),
            "file {name}"
        );
    }
}

#[tokio::test]
async fn not_found_after_all_attempts_reports_progress_of_each() {
    let layout = Layout::new();
    let engine = engine(layout.request("Movie/Movie.mkv"));
    let mut progress = engine.progress();
    let error = engine.start().await.expect_err("not found");
    assert_eq!(error.message(), "Could not find file from rclone mount!");
    assert_eq!(
        *progress.borrow_and_update(),
        Progress {
            bytes_done: 9,
            bytes_total: 10,
            speed: 1
        }
    );
}

#[tokio::test]
async fn file_appearing_during_the_search_is_found() {
    let layout = Layout::new();
    let engine = SymlinkDownload::new(layout.request("Movie/Movie.mkv"))
        .with_retry_step(Duration::from_millis(40));
    let source = layout.mount.join("Movie/Movie.mkv");
    let creator = {
        let source = source.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            std::fs::create_dir_all(source.parent().expect("parent")).expect("dir");
            std::fs::write(&source, b"late").expect("file");
        })
    };
    let result = engine.start().await.expect("found");
    creator.await.expect("creator");
    assert_eq!(result, source.display().to_string());
    assert!(engine.progress().borrow().bytes_done > 0);
}

#[tokio::test]
async fn trailing_star_searches_the_mount_subdirectories() {
    let layout = Layout::new();
    let source = layout.mount_file("torrents/Movie/Movie.mkv");
    let mut request = layout.request("Movie/Movie.mkv");
    request.mount_path = format!("{}/*", layout.mount.display());
    let (result, destination) = link(request).await;
    assert_eq!(result, Ok(source.display().to_string()));
    assert_links_to(&destination, &source);
}

#[tokio::test]
async fn direct_lookup_uses_the_exact_relative_path() {
    let layout = Layout::new();
    let source = layout.mount_file("magnets/Movie/sub/Movie.mkv");
    let mut request = layout.request("magnets/Movie/sub/Movie.mkv");
    request.lookup = SourceLookup::DirectThenSearch;
    let (result, destination) = link(request).await;
    assert_eq!(result, Ok(source.display().to_string()));
    assert_links_to(&destination, &source);
}

#[tokio::test]
async fn direct_lookup_falls_back_to_searching() {
    let layout = Layout::new();
    let source = layout.mount_file("Movie.mkv");
    let mut request = layout.request("magnets/Movie/Movie.mkv");
    request.lookup = SourceLookup::DirectThenSearch;
    let (result, _) = link(request).await;
    assert_eq!(result, Ok(source.display().to_string()));
}

#[tokio::test]
async fn existing_file_or_link_at_the_destination_is_replaced() {
    let layout = Layout::new();
    let source = layout.mount_file("Movie/Movie.mkv");
    let request = layout.request("Movie/Movie.mkv");
    std::fs::write(&request.destination, b"old").expect("old file");
    let (result, destination) = link(request.clone()).await;
    assert!(result.is_ok(), "{result:?}");
    assert_links_to(&destination, &source);
    let (again, destination) = link(request).await;
    assert!(again.is_ok(), "{again:?}");
    assert_links_to(&destination, &source);
}

#[tokio::test]
async fn wildcard_mount_finds_nested_paths_and_prefers_them_to_a_basename_match() {
    let layout = Layout::new();
    let source = layout.mount_file("provider/Show/Season 1/episode.mkv");
    layout.mount_file("provider/Season 1/episode.mkv");
    let mut request = layout.request("Show/Season 1/episode.mkv");
    request.mount_path.push('*');
    let (result, destination) = link(request).await;
    assert_eq!(result, Ok(source.display().to_string()));
    assert_links_to(&destination, &source);
}

#[tokio::test]
async fn a_failed_link_never_removes_the_source_or_existing_destination() {
    let layout = Layout::new();
    let source = layout.mount_file("Movie.mkv");
    let mut request = layout.request("Movie.mkv");
    request.destination.clone_from(&source);
    let (result, _) = link(request).await;
    assert!(result.is_err());
    assert_eq!(std::fs::read(&source).unwrap(), b"Movie.mkv");

    let request = layout.request("Movie.mkv");
    std::fs::create_dir(&request.destination).unwrap();
    let (result, destination) = link(request).await;
    assert!(result.is_err());
    assert!(destination.is_dir());
    assert_eq!(std::fs::read_dir(&layout.downloads).unwrap().count(), 1);
}

#[tokio::test]
async fn lookup_never_uses_parent_components_or_a_parent_like_stem() {
    let layout = Layout::new();
    layout.mount_file("../outside.mkv");
    layout.mount_file("../...mkv");
    for relative in ["../outside.mkv", "...mkv"] {
        let (result, path) = link(layout.request(relative)).await;
        assert!(result.is_err());
        assert!(!path.exists());
    }
}

#[tokio::test]
async fn cancel_stops_the_search() {
    let layout = Layout::new();
    let engine = std::sync::Arc::new(
        SymlinkDownload::new(layout.request("Movie/Movie.mkv"))
            .with_retry_step(Duration::from_secs(5)),
    );
    let running = {
        let engine = std::sync::Arc::clone(&engine);
        tokio::spawn(async move { engine.start().await })
    };
    let mut progress = engine.progress();
    progress
        .wait_for(|progress| progress.bytes_done >= 1)
        .await
        .expect("searching");
    tokio::time::timeout(Duration::from_secs(2), engine.cancel())
        .await
        .expect("cancel returns");
    let error = running.await.expect("task").expect_err("cancelled");
    assert_eq!(error.message(), CANCELLED_MESSAGE);
    assert_eq!(
        engine.completion().outcome(),
        Some(Err(CANCELLED_MESSAGE.to_owned()))
    );
    engine.pause().await;
    engine.resume().await;
    engine.cancel().await;
}
