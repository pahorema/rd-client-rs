//! Preserve only completed downloads, then link them under the names qBittorrent reports.

use super::File;
use crate::download_runtime::output_location;
use rdc_model::Torrent;
use std::{
    collections::{BTreeMap, HashMap},
    fs, io,
    path::{Component, Path, PathBuf},
};

/// Pin the actual output files before a media manager can move them. The category belongs
/// to the local download root, not to the torrent's relative layout.
pub(super) fn snapshot(root: &Path, torrent: &Torrent, dest: &Path) -> io::Result<()> {
    directory(dest.parent().ok_or_else(unsafe_path)?)?;
    directory(root)?;
    fs::create_dir(dest)?;
    let files = torrent.files();
    let mut linked = false;
    for download in &torrent.downloads {
        if download.completed.is_none() || download.error.is_some() {
            continue;
        }
        let (_, local, relative) =
            output_location(root, torrent, &files, download).map_err(|_| unsafe_path())?;
        let relative = Path::new(&relative);
        check_relative(relative)?;
        let parent = local.parent().ok_or_else(unsafe_path)?;
        let mut current = root.to_path_buf();
        for part in parent
            .strip_prefix(root)
            .map_err(|_| unsafe_path())?
            .components()
        {
            let Component::Normal(name) = part else {
                return Err(unsafe_path());
            };
            current.push(name);
            directory(&current)?;
        }
        if !inspect(&local)?.is_file() {
            return Err(unsafe_path());
        }
        link(&local, dest, relative)?;
        linked = true;
    }
    if !linked {
        return Err(io::Error::other("no completed downloads to seed"));
    }
    Ok(())
}

/// Both trees are private to the job. A retry may find a partially linked layout, but
/// every existing file must already be a hard link to the intended snapshot file.
pub(super) fn materialize(source: &Path, files: &[File], dest: &Path) -> io::Result<usize> {
    let workspace = source.parent().ok_or_else(unsafe_path)?;
    if dest.parent() != Some(workspace) {
        return Err(unsafe_path());
    }
    directory(workspace)?;
    directory(source)?;
    let staged = inventory(source)?;
    let mut links = match_files(&staged, files)?;
    let count = links.len();
    match directory(dest) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => fs::create_dir(dest)?,
        result => result?,
    }
    for (name, _) in inventory(dest)? {
        let conflict = || io::Error::new(io::ErrorKind::AlreadyExists, "conflicting seed file");
        let from = links.remove(name.as_path()).ok_or_else(conflict)?;
        if !same_file::is_same_file(source.join(from), dest.join(&name))? {
            return Err(conflict());
        }
    }
    for (to, from) in links {
        link(&source.join(from), dest, to)?;
    }
    Ok(count)
}

fn unsafe_path() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "unsafe seeding path")
}

fn check_relative(path: &Path) -> io::Result<()> {
    let name = path.to_str().ok_or_else(unsafe_path)?;
    // Check both separator conventions before Path can normalize away any components.
    for part in name.split(['/', '\\']) {
        if part.is_empty() || part.ends_with(['.', ' ']) || part.contains(['\0', ':']) {
            return Err(unsafe_path());
        }
        #[cfg(windows)]
        {
            let stem = part.split('.').next().unwrap_or_default().trim_end();
            if ["NUL", "CON", "PRN", "AUX", "CONIN$", "CONOUT$"]
                .iter()
                .any(|device| stem.eq_ignore_ascii_case(device))
                || stem
                    .strip_suffix([
                        '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', '¹', '²', '³',
                    ])
                    .is_some_and(|s| s.eq_ignore_ascii_case("COM") || s.eq_ignore_ascii_case("LPT"))
            {
                return Err(unsafe_path());
            }
        }
    }
    Ok(())
}

fn inspect(path: &Path) -> io::Result<fs::Metadata> {
    let metadata = fs::symlink_metadata(path)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(unsafe_path());
        }
    }
    if !metadata.is_file() && !metadata.is_dir() {
        return Err(unsafe_path());
    }
    Ok(metadata)
}

/// Trust ancestors above configured roots (e.g. /var -> /private/var on macOS),
/// but not symlinks at the root itself or anywhere in the downloaded tree.
fn directory(path: &Path) -> io::Result<()> {
    if !inspect(path)?.is_dir() {
        return Err(unsafe_path());
    }
    Ok(())
}

fn link(source: &Path, dest: &Path, name: &Path) -> io::Result<()> {
    let target = dest.join(name);
    // The destination is newly owned or has been checked in full by inventory.
    fs::create_dir_all(target.parent().ok_or_else(unsafe_path)?)?;
    fs::hard_link(source, target)
}

/// Only walk private trees, never the download directory shared with other torrents.
fn inventory(root: &Path) -> io::Result<Vec<(PathBuf, u64)>> {
    let mut pending = vec![PathBuf::new()];
    let mut files = Vec::new();
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(root.join(&dir))? {
            let entry = entry?;
            let name = entry.file_name();
            check_relative(Path::new(&name))?;
            let relative = dir.join(name);
            let metadata = inspect(&entry.path())?;
            if metadata.is_dir() {
                pending.push(relative);
            } else {
                files.push((relative, metadata.len()));
            }
        }
    }
    Ok(files)
}

#[derive(Default)]
struct Candidates<'a> {
    source: Option<&'a Path>,
    target: Option<&'a Path>,
    ambiguous: bool,
}

impl Candidates<'_> {
    fn merge(&mut self, other: &Self) {
        self.ambiguous |= other.ambiguous
            || (self.source.is_some() && other.source.is_some())
            || (self.target.is_some() && other.target.is_some());
        self.source = self.source.or(other.source);
        self.target = self.target.or(other.target);
    }
}

/// Match exact paths first. Then group the remaining files by size and longest common
/// path suffix, shortening unmatched groups one component at a time. At depth zero this
/// permits a provider rename only if exactly one file of that size remains on each side.
fn match_files<'a>(
    staged: &'a [(PathBuf, u64)],
    files: &'a [File],
) -> io::Result<HashMap<&'a Path, &'a Path>> {
    let mut wanted = HashMap::with_capacity(files.len());
    for file in files {
        let path = Path::new(&file.name);
        check_relative(path)?;
        if wanted.insert(path, file.size).is_some() {
            return Err(unsafe_path());
        }
    }
    for path in wanted.keys() {
        if path.ancestors().skip(1).any(|p| wanted.contains_key(p)) {
            return Err(unsafe_path());
        }
    }

    let mut links = HashMap::new();
    let mut groups = BTreeMap::<_, Candidates<'_>>::new();
    let key = |path: &'a Path, size| (path.components().count(), size, path);
    for (name, size) in staged {
        let path = name.as_path();
        if wanted.get(path) == Some(size) {
            wanted.remove(path);
            links.insert(path, path);
        } else {
            groups.entry(key(path, *size)).or_default().source = Some(path);
        }
    }
    for (path, size) in wanted {
        groups.entry(key(path, size)).or_default().target = Some(path);
    }
    while let Some(((depth, size, suffix), group)) = groups.pop_last() {
        if let (false, Some(from), Some(to)) = (group.ambiguous, group.source, group.target) {
            links.insert(to, from);
        } else if depth > 0 {
            let mut parts = suffix.components();
            parts.next();
            groups
                .entry((depth - 1, size, parts.as_path()))
                .or_default()
                .merge(&group);
        }
    }
    Ok(links)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdc_model::{Download, RemoteFile};

    fn file(name: &str, size: u64) -> File {
        File {
            name: name.to_owned(),
            size,
        }
    }

    fn completed(name: &str) -> Download {
        Download {
            completed: Some(jiff::Timestamp::UNIX_EPOCH),
            file_name: Some(name.to_owned()),
            link: Some("https://example.invalid/download".to_owned()),
            ..Download::default()
        }
    }

    #[test]
    fn snapshot_pins_only_successful_rows_before_import() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let local = root.join("tv/Show/Season");
        fs::create_dir_all(&local)?;
        let original = local.join("episode.mkv");
        fs::write(&original, b"episode")?;
        fs::write(local.join("unrelated"), b"other")?;
        let mut torrent = Torrent {
            category: Some("tv".into()),
            rd_name: Some("Show".into()),
            downloads: vec![
                completed("episode.mkv"),
                Download {
                    error: Some("failed".into()),
                    ..completed("failed")
                },
                Download {
                    completed: None,
                    ..completed("pending")
                },
            ],
            ..Torrent::default()
        };
        torrent.set_files(&[RemoteFile {
            path: "/Show/Season/episode.mkv".into(),
            ..RemoteFile::default()
        }]);
        let source = root.join("source");
        snapshot(root, &torrent, &source)?;
        assert!(snapshot(root, &torrent, &source).is_err());
        let pinned = source.join("Show/Season/episode.mkv");
        assert!(same_file::is_same_file(&original, &pinned)?);
        assert!(!source.join("Show/Season/unrelated").exists());
        fs::remove_file(original)?;
        let dest = root.join("seed");
        let files = [file("episode.mkv", 7)];
        assert_eq!(materialize(&source, &files, &dest)?, 1);
        assert!(same_file::is_same_file(pinned, dest.join("episode.mkv"))?);
        Ok(())
    }

    #[test]
    fn renamed_root_uses_longest_suffix_then_unique_size_and_skips_missing_extras() -> io::Result<()>
    {
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("source");
        for disc in ["one", "two"] {
            let dir = source.join("local").join(disc);
            fs::create_dir_all(&dir)?;
            fs::write(dir.join("track"), disc)?;
        }
        fs::write(source.join("local/renamed"), b"cover")?;
        let files = [
            file("release/missing", 9),
            file("release/cover.jpg", 5),
            file("release/two/track", 3),
            file("release/one/track", 3),
        ];
        let dest = temp.path().join("dest");
        assert_eq!(materialize(&source, &files, &dest)?, 3);
        assert_eq!(fs::read(dest.join("release/one/track"))?, b"one");
        assert_eq!(fs::read(dest.join("release/two/track"))?, b"two");
        assert_eq!(fs::read(dest.join("release/cover.jpg"))?, b"cover");
        assert!(!dest.join("release/missing").exists());
        Ok(())
    }

    #[test]
    fn neither_side_of_an_ambiguous_match_is_guessed() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("source");
        fs::create_dir_all(source.join("a"))?;
        fs::create_dir_all(source.join("b"))?;
        fs::write(source.join("a/sample"), b"a")?;
        fs::write(source.join("b/sample"), b"b")?;
        fs::write(source.join("renamed"), b"ab")?;
        let dest = temp.path().join("dest");
        let files = [
            file("sample", 1),
            file("x", 2),
            file("y", 2),
            file("a/sample", 9),
        ];
        assert_eq!(materialize(&source, &files, &dest)?, 0);
        assert!(fs::read_dir(&dest)?.next().is_none());
        let files = [file("sample", 1), file("a/sample", 1)];
        assert_eq!(materialize(&source, &files, &dest)?, 2);
        assert_eq!(fs::read(dest.join("sample"))?, b"b");
        Ok(())
    }

    #[test]
    fn size_separates_duplicate_names_on_a_partial_retry() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("source");
        let dest = temp.path().join("dest");
        fs::create_dir_all(source.join("a"))?;
        fs::create_dir_all(source.join("b"))?;
        fs::write(source.join("a/sample"), b"short")?;
        fs::write(source.join("b/sample"), b"longer")?;
        fs::create_dir_all(dest.join("one"))?;
        fs::hard_link(source.join("b/sample"), dest.join("one/sample"))?;
        let files = [file("one/sample", 6), file("two/sample", 5)];
        assert_eq!(materialize(&source, &files, &dest)?, 2);
        assert!(same_file::is_same_file(
            source.join("a/sample"),
            dest.join("two/sample")
        )?);
        Ok(())
    }

    #[test]
    fn retries_require_the_original_inode_even_when_the_bytes_match() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("source");
        let dest = temp.path().join("dest");
        fs::create_dir(&source)?;
        fs::create_dir(&dest)?;
        fs::write(source.join("file"), b"data")?;
        fs::write(dest.join("file"), b"data")?;
        let files = [file("file", 4)];
        assert!(materialize(&source, &files, &dest).is_err());
        assert!(!same_file::is_same_file(
            source.join("file"),
            dest.join("file")
        )?);
        fs::remove_file(dest.join("file"))?;
        assert_eq!(materialize(&source, &files, &dest)?, 1);
        assert_eq!(materialize(&source, &files, &dest)?, 1);
        Ok(())
    }

    #[test]
    fn rejects_unsafe_names_even_for_missing_files_before_linking() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("source");
        let dest = temp.path().join("dest");
        fs::create_dir(&source)?;
        fs::write(source.join("safe"), b"safe")?;
        for name in [
            "",
            ".",
            "../escape",
            "a/../b",
            "a//b",
            "a/./b",
            "/abs",
            "C:drive",
            r"a\..\b",
            r"\\server\share",
            "a\0b",
            "safe",
            "safe/child",
        ] {
            let files = [file("safe", 4), file(name, 9)];
            assert!(materialize(&source, &files, &dest).is_err(), "{name:?}");
        }
        assert!(!dest.join("safe").exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn permits_an_alias_above_the_configured_root() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let alias = temp.path().join("alias");
        std::os::unix::fs::symlink(temp.path(), &alias)?;
        let root = alias.join("downloads");
        fs::create_dir_all(root.join("Show"))?;
        fs::write(root.join("Show/file"), b"data")?;
        let torrent = Torrent {
            rd_name: Some("Show".into()),
            downloads: vec![completed("file")],
            ..Torrent::default()
        };
        let source = root.join("source");
        snapshot(&root, &torrent, &source)?;
        let dest = root.join("dest");
        assert_eq!(materialize(&source, &[file("file", 4)], &dest)?, 1);
        assert!(same_file::is_same_file(
            dest.join("file"),
            root.join("Show/file")
        )?);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn refuses_linked_directories_files_and_sockets() -> io::Result<()> {
        use std::os::unix::{fs::symlink, net::UnixListener};

        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let source = root.join("source");
        let dest = root.join("dest");
        fs::create_dir(&source)?;
        fs::create_dir(&dest)?;
        fs::write(source.join("file"), b"data")?;
        symlink(&source, root.join("Show"))?;
        let torrent = Torrent {
            rd_name: Some("Show".into()),
            downloads: vec![completed("file")],
            ..Torrent::default()
        };
        assert!(snapshot(root, &torrent, &root.join("snapshot")).is_err());
        let files = [file("dir/file", 4)];
        symlink(root, dest.join("dir"))?;
        assert!(materialize(&source, &files, &dest).is_err());
        assert!(!root.join("file").exists());
        fs::remove_file(dest.join("dir"))?;
        symlink(source.join("file"), source.join("alias"))?;
        assert!(materialize(&source, &files, &dest).is_err());
        fs::remove_file(source.join("alias"))?;
        let _socket = UnixListener::bind(source.join("socket"))?;
        assert!(materialize(&source, &files, &dest).is_err());
        Ok(())
    }
}
