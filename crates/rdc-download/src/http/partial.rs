//! The file a download is written to until it completes.
//!
//! A download that a later run could continue saves a [`Checkpoint`] behind the data of its
//! partial file while it runs. The data a checkpoint counts is flushed to disk before the
//! checkpoint is written, so whatever survives a crash or a power loss never claims bytes that
//! did not.
//!
//! All reads and writes go through one handle, on the blocking pool. A download claims the file
//! before it asks the server anything: the handle holds an advisory lock until the download
//! ends, so two downloads (of this or another process) never write to the same one. The file is
//! only removed or moved while its name still leads to the locked one.

use std::ffi::OsString;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use super::checkpoint::{Checkpoint, FOOTER_LEN, Identity, SLOT_LEN, footer_start};
use super::error::TransferError;
use super::plan::{ChunkRange, plan_chunks};
use super::probe::RemoteFile;

/// Suffix of the file a download is written to until it completes.
const PARTIAL_SUFFIX: &str = ".download";
/// How often claiming a file is tried again because it was finished, removed or replaced between
/// opening and locking it.
const CLAIM_ATTEMPTS: u32 = 10;
/// Shortest wait between two checkpoints: what a crash costs at most on a fast disk.
const MIN_SAVE_INTERVAL: Duration = Duration::from_secs(1);
/// Longest wait between two checkpoints.
const MAX_SAVE_INTERVAL: Duration = Duration::from_secs(30);
/// A checkpoint is followed by a wait this many times as long as saving it took, so a slow disk
/// spends its time on the download.
const SAVE_INTERVAL_FACTOR: u32 = 10;

/// The file a download of `target` is written to until it completes: `<target>.download`.
pub(crate) fn partial_path(target: &Path) -> PathBuf {
    let mut name = OsString::from(target.as_os_str());
    name.push(PARTIAL_SUFFIX);
    PathBuf::from(name)
}

/// An open partial file and how much of each chunk it holds.
#[derive(Debug)]
pub(crate) struct Partial {
    path: PathBuf,
    file: Arc<File>,
    plan: Vec<ChunkRange>,
    /// Bytes of each chunk that were written, from its start.
    written: Vec<AtomicU64>,
    /// `None` when no later run could continue this download.
    identity: Option<Identity>,
    saved: Mutex<Saved>,
}

/// The newest checkpoint in the file.
#[derive(Debug)]
struct Saved {
    generation: u64,
    positions: Vec<u64>,
    /// The file was finished or started over: these positions must not be saved any more.
    closed: bool,
}

impl Partial {
    /// Claims the partial file at `path` for one download, creating it if missing. Fails when
    /// another download is using it.
    ///
    /// The result holds what an earlier download left, or no data at all when nothing there
    /// can be continued.
    pub(crate) async fn claim(path: &Path) -> Result<Self, TransferError> {
        let owned = path.to_owned();
        blocking(path, move || {
            for _ in 0..CLAIM_ATTEMPTS {
                let Some(file) = open_or_create(&owned)? else {
                    continue;
                };
                lock(&file)?;
                // Whoever used the file until now may have moved or removed it just before.
                if is_at(&file, &owned) {
                    return Ok(Self::load(owned, file));
                }
            }
            Err(io::Error::other(
                "it is not a regular file, or is being replaced",
            ))
        })
        .await
    }

    /// Reads the newest intact checkpoint of the claimed `file`.
    fn load(path: PathBuf, file: File) -> Self {
        let checkpoint = read_checkpoint(&file)
            .and_then(|checkpoint| checkpoint.plan().map(|plan| (checkpoint, plan)));
        let file = Arc::new(file);
        match checkpoint {
            Some((checkpoint, plan)) => Self {
                path,
                file,
                plan,
                written: checkpoint
                    .positions
                    .iter()
                    .copied()
                    .map(AtomicU64::new)
                    .collect(),
                identity: Some(checkpoint.identity),
                saved: Mutex::new(Saved {
                    generation: checkpoint.generation,
                    positions: checkpoint.positions,
                    closed: false,
                }),
            },
            None => Self::empty(path, file, Vec::new(), None),
        }
    }

    fn empty(
        path: PathBuf,
        file: Arc<File>,
        plan: Vec<ChunkRange>,
        identity: Option<Identity>,
    ) -> Self {
        Self {
            path,
            file,
            written: plan.iter().map(|_| AtomicU64::new(0)).collect(),
            identity,
            saved: Mutex::new(Saved {
                generation: 0,
                positions: vec![0; plan.len()],
                closed: false,
            }),
            plan,
        }
    }

    /// Drops the data in the claimed file and prepares it for a download of `remote` in up to
    /// `chunk_count` chunks, reserving its size when known. `self` must not be used for
    /// writing any more.
    pub(crate) async fn start_over(
        self: &Arc<Self>,
        remote: &RemoteFile,
        chunk_count: u64,
    ) -> Result<Self, TransferError> {
        let plan = plan_chunks(remote.size, remote.supports_ranges, chunk_count);
        let identity = Identity::of(remote);
        let size = remote.size;
        self.blocking(move |old| {
            let mut saved = old.lock_saved();
            saved.closed = true;
            old.file.set_len(0)?;
            if saved.generation > 0 {
                // The old checkpoint must be gone for good before other data is written.
                old.file.sync_all()?;
            }
            let mut partial = Self::empty(old.path.clone(), Arc::clone(&old.file), plan, identity);
            partial.reserve(size)?;
            Ok(partial)
        })
        .await
    }

    /// Sets the length of the emptied file.
    fn reserve(&mut self, size: Option<u64>) -> io::Result<()> {
        let with_checkpoints = self
            .identity
            .and_then(|identity| footer_start(identity.size))
            .map(|start| start + FOOTER_LEN);
        if with_checkpoints.is_some_and(|len| self.file.set_len(len).is_ok()) {
            return Ok(());
        }
        // Without room for checkpoints the file may still fit, as on FAT just below 4 GiB.
        self.identity = None;
        size.map_or(Ok(()), |size| self.file.set_len(size))
    }

    /// The remote file this one can be continued from; `None` when it cannot.
    pub(crate) fn identity(&self) -> Option<&Identity> {
        self.identity.as_ref()
    }

    /// Every chunk with the number of bytes written of it.
    pub(crate) fn chunks(&self) -> impl ExactSizeIterator<Item = (ChunkRange, u64)> {
        self.plan
            .iter()
            .zip(&self.written)
            .map(|(range, written)| (*range, written.load(Ordering::Acquire)))
    }

    /// Bytes written in all chunks.
    pub(crate) fn received(&self) -> u64 {
        self.chunks().map(|(_, written)| written).sum()
    }

    /// Writes `bytes` of chunk `index` at `position` from its start. Blocks.
    ///
    /// The bytes of a chunk are written in order, one call at a time.
    pub(crate) fn write_chunk(&self, index: usize, position: u64, bytes: &[u8]) -> io::Result<()> {
        write_all_at(&self.file, bytes, self.plan[index].start + position)?;
        self.written[index].store(position + bytes.len() as u64, Ordering::Release);
        Ok(())
    }

    /// Reads back `len` bytes from `offset`. Must not run while chunks are written.
    pub(crate) async fn read(
        self: &Arc<Self>,
        offset: u64,
        len: usize,
    ) -> Result<Vec<u8>, TransferError> {
        self.blocking(move |partial| {
            let mut bytes = vec![0; len];
            read_exact_at(&partial.file, &mut bytes, offset)?;
            Ok(bytes)
        })
        .await
    }

    /// Saves checkpoints while the download runs; returns only when that fails.
    ///
    /// Such a failure ends the download: the system reports data it could not write to disk
    /// once, so a later flush would succeed over a damaged file.
    pub(crate) async fn keep_saving(self: &Arc<Self>) -> TransferError {
        if self.identity.is_none() {
            return std::future::pending().await;
        }
        let mut interval = MIN_SAVE_INTERVAL;
        loop {
            tokio::time::sleep(interval).await;
            let started = Instant::now();
            if let Err(error) = self.blocking(Self::save).await {
                return error;
            }
            interval = (started.elapsed() * SAVE_INTERVAL_FACTOR)
                .clamp(MIN_SAVE_INTERVAL, MAX_SAVE_INTERVAL);
        }
    }

    /// Saves a checkpoint if anything was written since the last one. Blocks.
    fn save(&self) -> io::Result<()> {
        let Some(identity) = self.identity else {
            return Ok(());
        };
        let Some(footer) = footer_start(identity.size) else {
            return Ok(());
        };
        let mut saved = self.lock_saved();
        let positions: Vec<u64> = self.chunks().map(|(_, written)| written).collect();
        if saved.closed || positions == saved.positions {
            return Ok(());
        }
        // Flushes the data counted above, and with it the previous checkpoint: the older slot,
        // overwritten next, is no longer needed.
        self.file.sync_data()?;
        let checkpoint = Checkpoint {
            generation: saved.generation + 1,
            identity,
            positions,
        };
        let slot = footer + (checkpoint.generation % 2) * SLOT_LEN as u64;
        write_all_at(&self.file, &checkpoint.encode(), slot)?;
        saved.generation = checkpoint.generation;
        saved.positions = checkpoint.positions;
        tracing::trace!(generation = saved.generation, "HTTP checkpoint saved");
        Ok(())
    }

    /// Cuts the finished file to its `size` and flushes it to disk.
    pub(crate) async fn finish(self: &Arc<Self>, size: u64) -> Result<(), TransferError> {
        self.blocking(move |partial| {
            // A long download flushes its data while the checkpoints still stand, so a crash
            // during that costs nothing; a short one never had a checkpoint.
            let has_checkpoint = partial.lock_saved().generation > 0;
            if has_checkpoint {
                partial.save()?;
            }
            partial.lock_saved().closed = true;
            partial.file.set_len(size)?;
            // The file was pre-sized: regions still in the page cache would read back as zeros
            // after a power loss, once the file is in place and recorded as complete.
            partial.file.sync_all()
        })
        .await
    }

    /// Moves the finished file to `target`, then flushes the new directory entry to disk on
    /// Unix (Windows cannot open a directory to flush it; NTFS journals the rename).
    pub(crate) async fn move_into_place(
        self: &Arc<Self>,
        target: &Path,
    ) -> Result<(), TransferError> {
        let partial = Arc::clone(self);
        let owned = target.to_owned();
        blocking(target, move || {
            if !is_at(&partial.file, &partial.path) {
                return Err(io::Error::other("the partial file was replaced"));
            }
            std::fs::rename(&partial.path, &owned)?;
            partial.unlock();
            #[cfg(unix)]
            if let Some(directory) = owned.parent()
                && let Err(error) = File::open(directory).and_then(|directory| directory.sync_all())
            {
                tracing::warn!(
                    "Unable to flush the new entry of {} to disk: {error}",
                    owned.display()
                );
            }
            Ok(())
        })
        .await
    }

    /// Ends a download that did not finish. Returns whether the file stays for a later run:
    /// only when `keep` is set, something was written, and a checkpoint of it could be saved.
    pub(crate) async fn release(self: &Arc<Self>, keep: bool) -> bool {
        let released = self
            .blocking(move |partial| {
                let closed = partial.lock_saved().closed;
                if keep && !closed && partial.identity.is_some() && partial.received() > 0 {
                    match partial.save() {
                        Ok(()) => {
                            partial.unlock();
                            return Ok(true);
                        }
                        Err(error) => tracing::warn!(
                            "Unable to keep {} for a later run: {error}",
                            partial.path.display()
                        ),
                    }
                }
                // A file that took its place belongs to someone else.
                let removed = if is_at(&partial.file, &partial.path) {
                    std::fs::remove_file(&partial.path)
                } else {
                    Ok(())
                };
                partial.unlock();
                removed.map(|()| false)
            })
            .await;
        released.unwrap_or_else(|error| {
            tracing::warn!("{error}");
            false
        })
    }

    fn lock_saved(&self) -> MutexGuard<'_, Saved> {
        self.saved.lock().expect("checkpoint lock poisoned")
    }

    /// Gives up the lock although a save still running may hold on to the handle.
    fn unlock(&self) {
        if let Err(error) = self.file.unlock() {
            // Expected where the filesystem has no locks.
            tracing::debug!("Unable to unlock {}: {error}", self.path.display());
        }
    }

    async fn blocking<T: Send + 'static>(
        self: &Arc<Self>,
        work: impl FnOnce(&Self) -> io::Result<T> + Send + 'static,
    ) -> Result<T, TransferError> {
        let partial = Arc::clone(self);
        blocking(&self.path, move || work(&partial)).await
    }

    /// A failure to write this file.
    pub(crate) fn error(&self, source: io::Error) -> TransferError {
        TransferError::io(&self.path, source)
    }
}

/// Runs `work` on the blocking pool; its failures concern `path`.
async fn blocking<T: Send + 'static>(
    path: &Path,
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> Result<T, TransferError> {
    match tokio::task::spawn_blocking(work).await {
        Ok(result) => result.map_err(|error| TransferError::io(path, error)),
        Err(error) => Err(TransferError::Interrupted(error.to_string())),
    }
}

/// Opens the file at `path`, creating it if missing; `None` when it changed meanwhile.
fn open_or_create(path: &Path) -> io::Result<Option<File>> {
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    // Create exclusively. For a restart, refuse aliases and special files
    // before opening, then check the locked handle again in `is_at`.
    match options.clone().create_new(true).open(path) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        created => return created.map(Some),
    }
    match std::fs::symlink_metadata(path) {
        Ok(entry) if !entry.is_file() => {
            return Err(io::Error::other("the partial path is not a regular file"));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    }
    match options.open(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            // Left by another user: it cannot be continued, but replaced unless it is in use.
            let file = File::open(path)?;
            lock(&file)?;
            if is_at(&file, path) {
                std::fs::remove_file(path)?;
            }
            Ok(None)
        }
        opened => opened.map(Some),
    }
}

/// Reads the newest intact checkpoint of `file`.
fn read_checkpoint(file: &File) -> Option<Checkpoint> {
    let footer = file.metadata().ok()?.len().checked_sub(FOOTER_LEN)?;
    let mut slots = vec![0; 2 * SLOT_LEN];
    read_exact_at(file, &mut slots, footer).ok()?;
    slots
        .as_chunks::<SLOT_LEN>()
        .0
        .iter()
        .filter_map(|slot| Checkpoint::decode(slot))
        .max_by_key(|checkpoint| checkpoint.generation)
        .filter(|checkpoint| footer_start(checkpoint.identity.size) == Some(footer))
}

/// Locks `file` against other downloads; a filesystem without locks leaves it unguarded.
fn lock(file: &File) -> io::Result<()> {
    match file.try_lock() {
        Err(TryLockError::WouldBlock) => Err(io::Error::new(
            io::ErrorKind::ResourceBusy,
            "another download is writing to it",
        )),
        Err(TryLockError::Error(error)) if error.kind() == io::ErrorKind::Unsupported => {
            tracing::warn!(%error, "Filesystem does not support locking partial downloads");
            Ok(())
        }
        Err(TryLockError::Error(error)) => Err(error),
        Ok(()) => Ok(()),
    }
}

/// Whether `path` leads to the open `file`, and not through a symlink.
fn is_at(file: &File, path: &Path) -> bool {
    match (std::fs::symlink_metadata(path), file.metadata()) {
        (Ok(entry), Ok(open)) => entry.is_file() && is_same_file(&entry, &open),
        _ => false,
    }
}

#[cfg(unix)]
fn is_same_file(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    // Reinitializing this inode truncates every other hard link to it too.
    b.nlink() == 1 && (a.dev(), a.ino()) == (b.dev(), b.ino())
}

/// Windows has no stable way to compare file ids; the lock, which it enforces, keeps others off.
#[cfg(not(unix))]
fn is_same_file(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    a.len() == b.len() && a.created().ok() == b.created().ok()
}

/// Moves the cursor of `file`, which nothing else relies on.
fn read_exact_at(mut file: &File, bytes: &mut [u8], offset: u64) -> io::Result<()> {
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(bytes)
}

#[cfg(unix)]
fn write_all_at(file: &File, bytes: &[u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(file, bytes, offset)
}

#[cfg(windows)]
fn write_all_at(file: &File, mut bytes: &[u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt as _;
    while !bytes.is_empty() {
        match file.seek_write(bytes, offset) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(written) => {
                bytes = &bytes[written..];
                offset += written as u64;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use reqwest::Url;
    use reqwest::header::HeaderValue;

    use super::*;

    const SIZE: u64 = 10_000;

    fn remote() -> RemoteFile {
        let link = Url::parse("https://host/file").expect("link");
        RemoteFile {
            url: link.clone(),
            link,
            size: Some(SIZE),
            supports_ranges: true,
            etag: Some(HeaderValue::from_static("\"v1\"")),
            last_modified: None,
        }
    }

    async fn claim(path: &Path) -> Arc<Partial> {
        Arc::new(Partial::claim(path).await.expect("claim"))
    }

    async fn create(path: &Path) -> Arc<Partial> {
        let claimed = claim(path).await;
        Arc::new(claimed.start_over(&remote(), 4).await.expect("start"))
    }

    /// The file at `path` if it can be continued.
    async fn open(path: &Path) -> Option<Arc<Partial>> {
        Some(claim(path).await).filter(|partial| partial.identity().is_some())
    }

    fn positions(partial: &Partial) -> Vec<u64> {
        partial.chunks().map(|(_, written)| written).collect()
    }

    /// Changes one byte of the file, `back` bytes before its end.
    fn damage(path: &Path, back: u64) {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .expect("open");
        let offset = file.metadata().expect("metadata").len() - back;
        write_all_at(&file, &[0xAA], offset).expect("damage");
    }

    #[test]
    fn partial_file_appends_download_suffix() {
        assert_eq!(
            partial_path(Path::new("/data/Movie/file.mkv")),
            PathBuf::from("/data/Movie/file.mkv.download")
        );
        assert_eq!(
            partial_path(Path::new("noext")),
            PathBuf::from("noext.download")
        );
    }

    #[tokio::test]
    async fn a_kept_file_is_continued_where_it_stopped() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("file.download");
        let partial = create(&path).await;
        partial.write_chunk(1, 0, &[7; 300]).expect("write");
        partial.write_chunk(3, 0, &[9; 2500]).expect("write");
        assert!(partial.release(true).await);
        drop(partial);

        let reopened = open(&path).await.expect("continued");
        assert_eq!(positions(&reopened), [0, 300, 0, 2500]);
        assert_eq!(reopened.received(), 2800);
        assert_eq!(reopened.read(2700, 100).await.expect("read"), [7; 100]);
    }

    #[tokio::test]
    async fn a_damaged_checkpoint_falls_back_to_the_one_before() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("file.download");
        let partial = create(&path).await;
        // Odd generations go to the second slot, even ones to the first.
        partial.write_chunk(0, 0, &[1; 100]).expect("write");
        partial.save().expect("first checkpoint");
        partial.write_chunk(0, 100, &[1; 100]).expect("write");
        assert!(partial.release(true).await);
        drop(partial);

        damage(&path, 2 * SLOT_LEN as u64);
        let reopened = open(&path).await.expect("first checkpoint");
        assert_eq!(positions(&reopened), [100, 0, 0, 0]);
        // The next checkpoint replaces the damaged one, not the one in use.
        reopened.write_chunk(0, 100, &[2; 50]).expect("write");
        assert!(reopened.release(true).await);
        drop(reopened);
        let reopened = open(&path).await.expect("second checkpoint");
        assert_eq!(positions(&reopened), [150, 0, 0, 0]);
        assert!(reopened.release(true).await);
        drop(reopened);

        damage(&path, 2 * SLOT_LEN as u64);
        damage(&path, SLOT_LEN as u64);
        assert!(open(&path).await.is_none());
    }

    #[tokio::test]
    async fn files_without_a_usable_checkpoint_hold_nothing_to_continue() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("file.download");
        for content in [vec![], vec![7; 100], vec![7; 100_000]] {
            std::fs::write(&path, content).expect("stale file");
            let claimed = claim(&path).await;
            assert_eq!((claimed.identity(), claimed.received()), (None, 0));
            // Released before anything was downloaded, a stale file goes too.
            assert!(!claimed.release(true).await);
            assert!(!path.exists());
        }
        let partial = create(&path).await;
        partial.write_chunk(0, 0, &[1; 100]).expect("write");
        assert!(partial.release(true).await);
        let longer = std::fs::metadata(&path).expect("metadata").len() + 4096;
        partial.file.set_len(longer).expect("resize");
        drop(partial);
        assert!(open(&path).await.is_none());
    }

    #[tokio::test]
    async fn starting_over_drops_the_data_and_its_checkpoint() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("file.download");
        let old = create(&path).await;
        old.write_chunk(0, 0, &[1; 100]).expect("write");
        old.save().expect("checkpoint");
        let new = old.start_over(&remote(), 4).await.expect("start over");
        // A save of the old download that comes late changes nothing.
        old.write_chunk(1, 0, &[1; 100]).expect("late write");
        old.save().expect("late save");
        drop((old, new));
        assert!(open(&path).await.is_none());
    }

    #[tokio::test]
    async fn only_files_worth_continuing_are_kept() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("file.download");
        let untouched = create(&path).await;
        assert!(!untouched.release(true).await);
        assert!(!path.exists());

        let unwanted = create(&path).await;
        unwanted.write_chunk(0, 0, &[1; 100]).expect("write");
        assert!(!unwanted.release(false).await);
        assert!(!path.exists());

        let unranged = RemoteFile {
            supports_ranges: false,
            ..remote()
        };
        let claimed = claim(&path).await;
        let partial = claimed.start_over(&unranged, 4).await.expect("start");
        assert_eq!(std::fs::metadata(&path).expect("metadata").len(), SIZE);
        partial.write_chunk(0, 0, &[1; 100]).expect("write");
        assert!(!Arc::new(partial).release(true).await);
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn a_file_in_use_is_refused_and_left_alone() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("file.download");
        let partial = create(&path).await;
        let error = Partial::claim(&path).await.expect_err("in use");
        assert!(
            error
                .to_string()
                .ends_with("another download is writing to it"),
            "{error}"
        );
        assert!(path.exists());
        // Released, it is free at once, even while something still holds the handle.
        partial.write_chunk(0, 0, &[1; 100]).expect("write");
        assert!(partial.release(true).await);
        assert!(open(&path).await.is_some());
    }

    #[tokio::test]
    async fn a_finished_file_holds_the_data_only() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("file.download");
        let target = dir.path().join("file");
        let partial = create(&path).await;
        for index in 0..4 {
            partial.write_chunk(index, 0, &[3; 2500]).expect("write");
            partial.save().expect("checkpoint");
        }
        partial.finish(SIZE).await.expect("finish");
        partial.save().expect("late checkpoint");
        partial.move_into_place(&target).await.expect("move");
        assert_eq!(std::fs::read(&target).expect("target"), vec![3; 10_000]);
        assert!(!path.exists());
    }

    /// A filesystem without locks lets another download replace the file.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_file_that_took_its_place_is_neither_removed_nor_moved() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("file.download");
        let target = dir.path().join("file");
        let partial = create(&path).await;
        partial.write_chunk(0, 0, &[1; 100]).expect("write");
        std::fs::remove_file(&path).expect("remove");
        std::fs::write(&path, b"someone else's").expect("replace");

        partial.finish(SIZE).await.expect("finish");
        partial
            .move_into_place(&target)
            .await
            .expect_err("not this download's file");
        assert!(!partial.release(false).await);
        assert!(!target.exists());
        assert_eq!(std::fs::read(&path).expect("content"), b"someone else's");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_hard_link_cannot_be_reinitialized_as_a_partial_download() {
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("library.mkv");
        let path = dir.path().join("file.download");
        std::fs::write(&original, b"keep").unwrap();
        std::fs::hard_link(&original, &path).unwrap();
        Partial::claim(&path)
            .await
            .expect_err("another link to the same file");
        assert_eq!(std::fs::read(&original).unwrap(), b"keep");
        assert_eq!(std::fs::read(&path).unwrap(), b"keep");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlinks_are_refused_not_followed() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("file.download");
        let elsewhere = dir.path().join("elsewhere");
        std::os::unix::fs::symlink(&elsewhere, &path).expect("symlink");
        Partial::claim(&path).await.expect_err("dangling symlink");
        assert!(!elsewhere.exists());

        let partial = create(&elsewhere).await;
        partial.write_chunk(0, 0, &[1; 100]).expect("write");
        assert!(partial.release(true).await);
        let before = std::fs::read(&elsewhere).expect("content");
        Partial::claim(&path).await.expect_err("symlink");
        assert_eq!(std::fs::read(&elsewhere).expect("content"), before);
    }
}
