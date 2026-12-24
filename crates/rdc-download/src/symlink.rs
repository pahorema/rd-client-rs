//! The symlink engine: links a file of a mounted provider drive into the download folder.

use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::engine::{
    CANCELLED_MESSAGE, Completion, CompletionSender, DownloadEngine, Progress,
    STOPPED_UNEXPECTEDLY_MESSAGE, StartError, completion_channel,
};

/// Search rounds before giving up.
const MAX_ATTEMPTS: u64 = 10;
/// Extensions the engine refuses: archives have to be downloaded and unpacked.
const COMPRESSED_EXTENSIONS: [&str; 3] = ["zip", "rar", "tar"];
/// Default wait unit between search rounds; round `n` waits `n` units.
const DEFAULT_RETRY_STEP: Duration = Duration::from_secs(1);

/// How the source file is located on the mount.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum SourceLookup {
    /// Search the candidate directories of the mount.
    #[default]
    Search,
    /// Try `<mount>/<relative path>` first, then search; for providers whose mount layout
    /// matches the relative path exactly.
    DirectThenSearch,
}

/// What to link and where.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymlinkRequest {
    /// Directory the provider drive is mounted at. A trailing `*` also searches its direct
    /// subdirectories.
    pub mount_path: String,
    /// Path of the file relative to the mount (usually `<torrent>/<sub dirs>/<file>`).
    pub relative_path: String,
    /// The link to create; an existing file or link there is replaced.
    pub destination: PathBuf,
    /// How the source file is located.
    pub lookup: SourceLookup,
}

/// Why linking failed; the message is shown to the user.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SymlinkError {
    /// The mount directory does not exist.
    #[error("Mount path {mount} does not exist!")]
    MountMissing {
        /// The mount directory, without trailing separators or `*`.
        mount: String,
    },
    /// The file is an archive.
    #[error("Cant handle compressed files with symlink downloader")]
    Compressed,
    /// The file was not found on the mount, or the link could not be created.
    #[error("Could not find file from rclone mount!")]
    NotFound,
    /// The engine was cancelled while searching.
    #[error("{CANCELLED_MESSAGE}")]
    Cancelled,
}

/// Links the file of a mounted provider drive to the download path.
///
/// [`start`](DownloadEngine::start) does the whole job: it searches the mount for the file
/// (up to ten rounds, round `n` waiting `n` seconds first, about 45 s in total), creates the
/// link and returns the source path as remote id. Progress reports the round as
/// `{bytes_done: round, bytes_total: 10, speed: 1}`. Pausing does nothing; cancelling stops the
/// search.
#[derive(Debug)]
pub struct SymlinkDownload {
    request: SymlinkRequest,
    retry_step: Duration,
    progress: watch::Sender<Progress>,
    completion: CompletionSender,
    cancel: CancellationToken,
    started: AtomicBool,
}

impl SymlinkDownload {
    /// Prepares linking as described by `request`.
    pub fn new(request: SymlinkRequest) -> Self {
        let (completion, _) = completion_channel();
        Self {
            request,
            retry_step: DEFAULT_RETRY_STEP,
            progress: watch::Sender::new(Progress::default()),
            completion,
            cancel: CancellationToken::new(),
            started: AtomicBool::new(false),
        }
    }

    /// Replaces the wait unit between search rounds (one second by default).
    #[must_use]
    pub fn with_retry_step(mut self, step: Duration) -> Self {
        self.retry_step = step;
        self
    }

    async fn link(&self) -> Result<PathBuf, SymlinkError> {
        let (mount, search_subdirectories) = parse_mount_path(&self.request.mount_path);
        if !is_dir(&mount).await {
            return Err(SymlinkError::MountMissing {
                mount: mount.display().to_string(),
            });
        }
        let relative = self.request.relative_path.as_str();
        let path = Path::new(relative);
        if path
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
        {
            return Err(SymlinkError::NotFound);
        }
        let file_name = path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or(SymlinkError::NotFound)?;
        if let Some(ext) = path.extension().and_then(|s| s.to_str())
            && COMPRESSED_EXTENSIONS
                .iter()
                .any(|suffix| ext.eq_ignore_ascii_case(suffix))
        {
            return Err(SymlinkError::Compressed);
        }
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(file_name);
        self.progress.send_replace(Progress::default());

        let mut found = None;
        if self.request.lookup == SourceLookup::DirectThenSearch {
            let direct = mount.join(relative);
            if is_file(&direct).await {
                tracing::debug!("Found {relative} at {}", direct.display());
                found = Some(direct);
            } else {
                tracing::warn!(
                    "Expected {relative} at {}, but it is not there; searching the mount",
                    direct.display()
                );
            }
        }
        if found.is_none() {
            let candidates =
                candidate_directories(path.parent().unwrap_or(Path::new("")), file_name, stem);
            found = self
                .search(&mount, search_subdirectories, &candidates, file_name)
                .await?;
        }
        let Some(source) = found else {
            tracing::debug!(mount = %mount.display(), attempts = MAX_ATTEMPTS, "Mount search exhausted");
            return Err(SymlinkError::NotFound);
        };
        tracing::debug!(
            "Linking {} to {}",
            self.request.destination.display(),
            source.display()
        );
        if self.cancel.is_cancelled() {
            return Err(SymlinkError::Cancelled);
        }
        match create_link(&source, &self.request.destination).await {
            Ok(()) => {
                tracing::info!(
                    "Created symbolic link from {} to {}",
                    source.display(),
                    self.request.destination.display()
                );
                Ok(source)
            }
            Err(error) => {
                tracing::error!(
                    "Error creating symbolic link from {} to {}: {error}",
                    source.display(),
                    self.request.destination.display()
                );
                Err(SymlinkError::NotFound)
            }
        }
    }

    async fn search(
        &self,
        mount: &Path,
        search_subdirectories: bool,
        candidates: &[PathBuf],
        file_name: &str,
    ) -> Result<Option<PathBuf>, SymlinkError> {
        for attempt in 0..MAX_ATTEMPTS {
            if self.cancel.is_cancelled() {
                return Err(SymlinkError::Cancelled);
            }
            self.progress.send_replace(Progress {
                bytes_done: attempt,
                bytes_total: MAX_ATTEMPTS,
                speed: 1,
            });
            tracing::debug!(
                "Searching {} for {file_name} (attempt #{attempt})",
                mount.display()
            );
            if let Some(file) = find_file(mount, candidates, file_name).await {
                return Ok(Some(file));
            }
            if search_subdirectories {
                for subdirectory in subdirectories(mount).await {
                    if let Some(file) = find_file(&subdirectory, candidates, file_name).await {
                        return Ok(Some(file));
                    }
                }
            }
            let delay = self
                .retry_step
                .saturating_mul(u32::try_from(attempt).unwrap_or(u32::MAX));
            tokio::select! {
                () = self.cancel.cancelled() => return Err(SymlinkError::Cancelled),
                () = tokio::time::sleep(delay) => {}
            }
        }
        Ok(None)
    }
}

#[async_trait]
impl DownloadEngine for SymlinkDownload {
    /// Finds the source file, links it and returns its path.
    async fn start(&self) -> Result<String, StartError> {
        if self.started.swap(true, Ordering::SeqCst) {
            return Err(StartError::new("The download was already started"));
        }
        let _guard = CompleteOnDrop(&self.completion);
        if self.cancel.is_cancelled() {
            self.completion.complete(Err(CANCELLED_MESSAGE.to_owned()));
            return Err(StartError::new(CANCELLED_MESSAGE));
        }
        tracing::debug!(
            "Resolving symlink source of {} for {}",
            self.request.relative_path,
            self.request.destination.display()
        );
        match self.link().await {
            Ok(source) => {
                self.completion.complete(Ok(()));
                Ok(source.to_string_lossy().into_owned())
            }
            Err(error) => {
                let message = error.to_string();
                self.completion.complete(Err(message.clone()));
                Err(StartError::new(message))
            }
        }
    }

    fn progress(&self) -> watch::Receiver<Progress> {
        self.progress.subscribe()
    }

    fn completion(&self) -> Completion {
        self.completion.subscribe()
    }

    /// Stops a running search and returns once `start` gave up.
    async fn cancel(&self) {
        self.cancel.cancel();
        if !self.started.load(Ordering::SeqCst) {
            self.completion.complete(Err(CANCELLED_MESSAGE.to_owned()));
        }
        self.completion().wait().await.ok();
    }

    async fn pause(&self) {}

    async fn resume(&self) {}
}

/// Reports an unexpected stop when `start` is abandoned before it finished.
struct CompleteOnDrop<'sender>(&'sender CompletionSender);

impl Drop for CompleteOnDrop<'_> {
    fn drop(&mut self) {
        self.0
            .complete(Err(STOPPED_UNEXPECTEDLY_MESSAGE.to_owned()));
    }
}

/// Splits the configured mount path into the directory and whether to search one level of
/// subdirectories (trailing `*`).
fn parse_mount_path(configured: &str) -> (PathBuf, bool) {
    let trimmed = configured.trim_end_matches(['\\', '/']);
    let search_subdirectories = trimmed.ends_with('*');
    let mount = trimmed.trim_end_matches('*').trim_end_matches(['\\', '/']);
    (PathBuf::from(mount), search_subdirectories)
}

/// Relative candidates in search order. In wildcard mode the entire expected
/// path must be tried below each mount child, not just its individual parts.
fn candidate_directories(parent: &Path, file_name: &str, stem: &str) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    for path in std::iter::once(parent)
        .chain(parent.iter().rev().map(Path::new))
        .chain([Path::new(file_name), Path::new(stem), Path::new("")])
    {
        if path.components().all(|c| matches!(c, Component::Normal(_)))
            && !candidates.iter().any(|candidate| candidate == path)
        {
            candidates.push(path.to_owned());
        }
    }
    candidates
}

async fn find_file(root: &Path, candidates: &[PathBuf], file_name: &str) -> Option<PathBuf> {
    for candidate in candidates {
        let path = root.join(candidate).join(file_name);
        tracing::trace!("Searching {}", path.display());
        if is_file(&path).await {
            return Some(path);
        }
    }
    None
}

/// Direct subdirectories of `directory`, sorted.
async fn subdirectories(directory: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let Ok(mut entries) = tokio::fs::read_dir(directory).await else {
        return found;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        if is_dir(&path).await {
            found.push(path);
        }
    }
    found.sort();
    found
}

/// Stage next to the destination, so a failed symlink or rename leaves the
/// original file intact. Run the entire replace in one blocking operation:
/// dropping the async caller between syscalls must not leak a temporary link.
async fn create_link(source: &Path, link: &Path) -> io::Result<()> {
    let source = std::path::absolute(source)?;
    let link = link.to_owned();
    tokio::task::spawn_blocking(move || {
        use std::fs;

        let parent = link
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let target = fs::canonicalize(parent)?.join(
            link.file_name()
                .ok_or_else(|| io::Error::other("missing link name"))?,
        );
        if target == fs::canonicalize(&source)? || target == source {
            return Err(io::Error::other("source and destination coincide"));
        }
        let staged = parent.join(format!(".rdc-{}.tmp", uuid::Uuid::new_v4()));
        #[cfg(unix)]
        std::os::unix::fs::symlink(&source, &staged)?;
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(&source, &staged)?;
        let result = fs::metadata(&staged).and_then(|_| fs::rename(&staged, &link));
        if result.is_err() {
            let _ = fs::remove_file(staged);
        }
        result
    })
    .await?
}

async fn is_file(path: &Path) -> bool {
    tokio::fs::metadata(path)
        .await
        .is_ok_and(|metadata| metadata.is_file())
}

async fn is_dir(path: &Path) -> bool {
    tokio::fs::metadata(path)
        .await
        .is_ok_and(|metadata| metadata.is_dir())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mount_path_drops_trailing_separators() {
        assert_eq!(
            parse_mount_path("/mnt/rd/"),
            (PathBuf::from("/mnt/rd"), false)
        );
        assert_eq!(
            parse_mount_path("/mnt/rd"),
            (PathBuf::from("/mnt/rd"), false)
        );
    }

    #[test]
    fn trailing_star_enables_subdirectory_search() {
        assert_eq!(
            parse_mount_path("/mnt/rd/*"),
            (PathBuf::from("/mnt/rd"), true)
        );
        assert_eq!(
            parse_mount_path("/mnt/rd*/"),
            (PathBuf::from("/mnt/rd"), true)
        );
    }

    #[test]
    fn candidates_cover_expected_dir_ancestors_names_and_root() {
        let candidates =
            candidate_directories(Path::new("Show/Season 1"), "episode.mkv", "episode");
        assert_eq!(
            candidates,
            vec![
                PathBuf::from("Show/Season 1"),
                PathBuf::from("Season 1"),
                PathBuf::from("Show"),
                PathBuf::from("episode.mkv"),
                PathBuf::from("episode"),
                PathBuf::new(),
            ]
        );
    }

    #[test]
    fn candidates_are_distinct() {
        let candidates = candidate_directories(Path::new("file"), "file", "file");
        assert_eq!(candidates, vec![PathBuf::from("file"), PathBuf::new()]);
    }

    fn touch(path: &Path) {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
        std::fs::write(path, b"x").expect("file");
    }

    #[tokio::test]
    async fn file_is_found_in_the_first_matching_candidate() {
        let root = tempfile::tempdir().expect("temp dir");
        let mount = root.path();
        let candidates = candidate_directories(Path::new("Show/Season 1"), "e.mkv", "e");
        assert_eq!(find_file(mount, &candidates, "e.mkv").await, None);
        touch(&mount.join("e.mkv"));
        assert_eq!(
            find_file(mount, &candidates, "e.mkv").await,
            Some(mount.join("e.mkv"))
        );
        touch(&mount.join("e/e.mkv"));
        assert_eq!(
            find_file(mount, &candidates, "e.mkv").await,
            Some(mount.join("e/e.mkv"))
        );
        touch(&mount.join("Show/e.mkv"));
        assert_eq!(
            find_file(mount, &candidates, "e.mkv").await,
            Some(mount.join("Show/e.mkv"))
        );
        touch(&mount.join("Show/Season 1/e.mkv"));
        assert_eq!(
            find_file(mount, &candidates, "e.mkv").await,
            Some(mount.join("Show/Season 1/e.mkv"))
        );
    }

    #[tokio::test]
    async fn directories_are_not_files() {
        let root = tempfile::tempdir().expect("temp dir");
        std::fs::create_dir(root.path().join("e.mkv")).expect("dir");
        assert!(!is_file(&root.path().join("e.mkv")).await);
        assert!(is_dir(&root.path().join("e.mkv")).await);
    }
}
