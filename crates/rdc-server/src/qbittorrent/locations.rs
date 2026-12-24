//! Torrent directories, as this process sees them and as the media manager does.

use std::{
    cell::{LazyCell, OnceCell},
    collections::{HashMap, HashSet},
    ffi::{OsStr, OsString},
    fs,
    path::{Component, MAIN_SEPARATOR, Path, PathBuf},
};

use rdc_model::{Provider, RemoteFile, Torrent, paths, settings::Settings};

use super::models::configured_categories;

/// The download directory under the path the media manager knows, in that system's notation.
pub(super) struct Root {
    path: String,
    separator: char,
}

impl Root {
    pub(super) fn new(settings: &Settings) -> Self {
        let client = &settings.download_client;
        let path = if client.mapped_path.trim().is_empty() {
            &client.download_path
        } else {
            &client.mapped_path
        };
        // The media manager may run on another system than this process.
        let separator = if path.starts_with('/') {
            '/'
        } else if path.contains('\\') {
            '\\'
        } else if path.contains('/') {
            '/'
        } else {
            MAIN_SEPARATOR
        };
        Self {
            path: format!("{}{separator}", path.trim_end_matches(['\\', '/'])),
            separator,
        }
    }

    /// The download directory, ending in a separator.
    pub(super) fn path(&self) -> &str {
        &self.path
    }

    /// The directory `name` of the download directory, ending in a separator.
    pub(super) fn directory(&self, name: &str) -> String {
        format!("{}{name}{}", self.path, self.separator)
    }

    /// Save path of the torrents of a category, the layout the engine writes to.
    pub(super) fn category(&self, category: &str) -> String {
        match paths::safe_component(category) {
            Some(directory) => format!("{}{directory}", self.path),
            None => self.path.clone(),
        }
    }

    /// `relative` below the save path of a category.
    fn below(&self, save_path: &str, relative: &Path) -> String {
        let mut path = save_path.to_owned();
        for part in relative.components() {
            if !path.ends_with(self.separator) {
                path.push(self.separator);
            }
            path.push_str(&part.as_os_str().to_string_lossy());
        }
        path
    }
}

/// Save and content paths of a list of torrents. Every directory is read at most once,
/// however many torrents are looked up in it.
pub(super) struct Locations<'a> {
    root: Root,
    /// Paths of the download directory that may exist on this system: the one the engine
    /// writes to, then the media manager's.
    local_roots: Vec<PathBuf>,
    categories: HashMap<&'a str, Category>,
    /// Directories holding a whole category rather than one torrent.
    category_directories: HashSet<OsString>,
}

struct Category {
    save_path: String,
    directory: PathBuf,
    local: OnceCell<Vec<LocalDirectory>>,
}

struct LocalDirectory {
    path: PathBuf,
    holders: OnceCell<Holders>,
}

/// Names of directories by the lower-cased names of their entries.
type Holders = HashMap<String, Vec<OsString>>;

impl<'a> Locations<'a> {
    /// Prepares the lookups of `torrents`; the other methods accept only these.
    pub(super) fn new(settings: &Settings, torrents: &'a [Torrent]) -> Self {
        let root = Root::new(settings);
        let client = &settings.download_client;
        let mut local_roots = vec![PathBuf::from(&client.download_path)];
        let mapped = PathBuf::from(&client.mapped_path);
        if !client.mapped_path.trim().is_empty() && !local_roots.contains(&mapped) {
            local_roots.push(mapped);
        }
        let mut categories = HashMap::new();
        for torrent in torrents {
            let name = torrent.category.as_deref().unwrap_or_default();
            categories.entry(name).or_insert_with(|| Category {
                save_path: root.category(name),
                directory: paths::category_directory(torrent),
                local: OnceCell::new(),
            });
        }
        let category_directories = configured_categories(settings)
            .filter_map(paths::safe_component)
            .map(OsString::from)
            .chain(
                categories
                    .values()
                    .map(|category| category.directory.clone().into_os_string()),
            )
            .collect();
        Self {
            root,
            local_roots,
            categories,
            category_directories,
        }
    }

    /// A filtered queue can omit categories that are present on disk.
    pub(super) fn exclude_categories(&mut self, names: &HashSet<String>) {
        self.category_directories.extend(
            names
                .iter()
                .filter_map(|name| paths::safe_component(name))
                .map(OsString::from),
        );
    }

    fn category(&self, torrent: &Torrent) -> &Category {
        &self.categories[torrent.category.as_deref().unwrap_or_default()]
    }

    /// Directory of the torrent's category.
    pub(super) fn save_path(&self, torrent: &Torrent) -> &str {
        &self.category(torrent).save_path
    }

    /// Directory (ending in a separator) or single file holding the torrent's content; the
    /// save path while the torrent has no usable name.
    pub(super) fn content_path(&self, torrent: &Torrent) -> String {
        let category = self.category(torrent);
        let Some(name) = torrent.rd_name.as_deref().and_then(paths::safe_component) else {
            return category.save_path.clone();
        };
        let directory = |name: &OsStr| {
            let mut path = self.root.below(&category.save_path, Path::new(name));
            path.push(self.root.separator);
            path
        };
        let files = LazyCell::new(|| torrent.files());
        let single = (torrent.client_kind == Some(Provider::AllDebrid))
            .then(|| match files.as_slice() {
                [file] => plain_relative(&file.path),
                _ => None,
            })
            .flatten();
        let local = if torrent.completed.is_some() {
            self.local(category)
        } else {
            &[]
        };
        if let Some(relative) = &single
            && (local.is_empty() || local.iter().any(|local| exists(&local.path.join(relative))))
        {
            return self.root.below(&category.save_path, relative);
        }
        if torrent.completed.is_none() {
            let name = pending_name(torrent, &name, &files).unwrap_or(name);
            return directory(OsStr::new(&name));
        }
        if local.iter().any(|local| local.path.join(&name).is_dir()) {
            return directory(OsStr::new(&name));
        }
        if !local.is_empty() {
            let content = MainFile::of(torrent, &files);
            if let Some(found) = local.iter().find_map(|local| self.holder(local, &content)) {
                return directory(found);
            }
        }
        match single {
            Some(relative) => self.root.below(&category.save_path, &relative),
            None => directory(OsStr::new(&name)),
        }
    }

    /// The category's directories that exist on this system.
    fn local<'b>(&self, category: &'b Category) -> &'b [LocalDirectory] {
        category.local.get_or_init(|| {
            self.local_roots
                .iter()
                .map(|root| root.join(&category.directory))
                .filter(|path| path.is_dir())
                .map(|path| LocalDirectory {
                    path,
                    holders: OnceCell::new(),
                })
                .collect()
        })
    }

    /// Name of the directory the content was written to before the provider renamed the
    /// torrent. One holding the file at its exact size is preferred.
    fn holder<'b>(&self, local: &'b LocalDirectory, content: &MainFile) -> Option<&'b OsStr> {
        let holders = local
            .holders
            .get_or_init(|| read_holders(&local.path, &self.category_directories));
        content
            .places
            .iter()
            .filter_map(|place| Some((place, place.components().next()?.as_os_str())))
            .filter_map(|(place, first)| {
                Some((place, holders.get(&first.to_string_lossy().to_lowercase())?))
            })
            .flat_map(|(place, directories)| {
                directories.iter().filter_map(move |directory| {
                    let path = local.path.join(directory).join(place);
                    let metadata = fs::symlink_metadata(path).ok()?;
                    (!metadata.is_dir()).then_some((directory, metadata.len()))
                })
            })
            .min_by_key(|(_, length)| content.bytes.is_some_and(|bytes| bytes != *length))
            .map(|(directory, _)| directory.as_os_str())
    }
}

/// The file that identifies a torrent's directory: its largest one, since small ones such as
/// `RARBG.txt` are part of many torrents.
struct MainFile {
    /// Where the file can be below the torrent's directory.
    places: Vec<PathBuf>,
    bytes: Option<u64>,
}

impl MainFile {
    fn of(torrent: &Torrent, files: &[RemoteFile]) -> Self {
        let downloaded: Vec<&str> = torrent
            .downloads
            .iter()
            .filter_map(|download| {
                Path::new(download.file_name.as_deref()?)
                    .file_name()?
                    .to_str()
            })
            .collect();
        let names: HashSet<&str> = downloaded.iter().copied().collect();
        let selected = files
            .iter()
            .filter(|file| file.selected)
            .filter_map(|file| Some((plain_relative(&file.path)?, file.bytes)));
        // Host-side rules can skip files that are selected at the provider.
        let main = selected.max_by_key(|(path, bytes)| {
            let downloaded = path
                .file_name()
                .and_then(OsStr::to_str)
                .is_some_and(|name| names.contains(name));
            (downloaded, *bytes)
        });
        let Some((path, bytes)) = main else {
            return Self {
                places: downloaded.into_iter().map(PathBuf::from).collect(),
                bytes: None,
            };
        };
        let mut places = vec![path.clone()];
        let nested: PathBuf = path.components().skip(1).collect();
        if !nested.as_os_str().is_empty() {
            places.push(nested);
            places.extend(path.file_name().map(PathBuf::from));
        }
        Self {
            places,
            bytes: u64::try_from(bytes).ok(),
        }
    }
}

fn read_holders(root: &Path, skipped: &HashSet<OsString>) -> Holders {
    let mut directories: Vec<OsString> = entries(root)
        .filter(|entry| {
            entry
                .file_type()
                .is_ok_and(|kind| kind.is_dir() || kind.is_symlink() && entry.path().is_dir())
        })
        .map(|entry| entry.file_name())
        .filter(|name| !skipped.contains(name))
        .collect();
    directories.sort_unstable();
    let mut holders = Holders::new();
    for directory in directories {
        for entry in entries(&root.join(&directory)) {
            holders
                .entry(entry.file_name().to_string_lossy().to_lowercase())
                .or_default()
                .push(directory.clone());
        }
    }
    holders
}

/// Entries of a directory; none when it cannot be read.
fn entries(path: &Path) -> impl Iterator<Item = fs::DirEntry> + use<> {
    fs::read_dir(path)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
}

/// Whether anything is at `path`. A link counts without following it: its target can be on a
/// slow or disconnected mount.
fn exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

/// Plain components of a provider file path; `None` when it has none or any other kind.
fn plain_relative(path: &str) -> Option<PathBuf> {
    let path = PathBuf::from(path.trim_matches(['/', '\\']).replace('\\', "/"));
    (path
        .components()
        .all(|part| matches!(part, Component::Normal(_)))
        && !path.as_os_str().is_empty())
    .then_some(path)
}

/// Name a pending torrent `name` gets from its only selected file once the provider has it.
fn pending_name(torrent: &Torrent, name: &str, files: &[RemoteFile]) -> Option<String> {
    if torrent.client_kind == Some(Provider::TorBox) {
        return None;
    }
    let mut selected = files.iter().filter(|file| file.selected);
    let (Some(file), None) = (selected.next(), selected.next()) else {
        return None;
    };
    let path = file.path.trim_matches(['/', '\\']);
    let stem = Path::new(path).file_stem()?.to_str()?;
    if path.contains(['/', '\\']) || !stem.eq_ignore_ascii_case(name) {
        return None;
    }
    paths::safe_component(path)
}

/// Path of a provider file below the save path, where the engine writes it.
pub(super) fn file_path(torrent: &Torrent, path: &str) -> String {
    let path = path.trim_matches(['/', '\\']).replace('\\', "/");
    let Some(name) = torrent.rd_name.as_deref().and_then(paths::safe_component) else {
        return path;
    };
    match path.split_once('/') {
        Some((first, rest)) if first.to_lowercase() == name.to_lowercase() => {
            format!("{name}/{rest}")
        }
        _ => format!("{name}/{path}"),
    }
}

#[cfg(test)]
mod tests {
    use rdc_model::Download;

    use super::*;

    const SEP: char = MAIN_SEPARATOR;

    /// Settings of an engine writing to `download`, which the media manager sees as `mapped`.
    fn settings(download: &Path, mapped: &str) -> Settings {
        let mut settings = Settings::default();
        settings.download_client.download_path = download.to_string_lossy().into_owned();
        settings.download_client.mapped_path = mapped.to_owned();
        settings
    }

    fn file(path: &str, bytes: i64) -> RemoteFile {
        RemoteFile {
            id: 1,
            path: path.to_owned(),
            bytes,
            selected: true,
            download_link: None,
        }
    }

    fn completed(name: &str, category: Option<&str>, files: &[RemoteFile]) -> Torrent {
        let mut torrent = Torrent {
            rd_name: Some(name.to_owned()),
            category: category.map(str::to_owned),
            completed: Some(jiff::Timestamp::now()),
            ..Torrent::default()
        };
        torrent.set_files(files);
        torrent
    }

    fn content_path(torrent: &Torrent, settings: &Settings) -> String {
        Locations::new(settings, std::slice::from_ref(torrent)).content_path(torrent)
    }

    fn write(path: &Path, bytes: &[u8]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    #[test]
    fn paths_use_the_notation_of_the_media_manager() {
        let local = Path::new("/data/downloads");
        for (mapped, root, category) in [
            ("D:\\Downloads", "D:\\Downloads\\", "D:\\Downloads\\tv"),
            ("\\\\nas\\media\\", "\\\\nas\\media\\", "\\\\nas\\media\\tv"),
            ("/downloads//", "/downloads/", "/downloads/tv"),
            ("D:/Downloads", "D:/Downloads/", "D:/Downloads/tv"),
            ("/", "/", "/tv"),
            (" ", "/data/downloads/", "/data/downloads/tv"),
        ] {
            let settings = settings(local, mapped);
            assert_eq!(Root::new(&settings).path(), root, "{mapped}");
            let torrent = completed("Show", Some("tv"), &[]);
            let locations = Locations::new(&settings, std::slice::from_ref(&torrent));
            assert_eq!(locations.save_path(&torrent), category, "{mapped}");
            let separator = root.chars().last().unwrap();
            assert_eq!(
                locations.content_path(&torrent),
                format!("{category}{separator}Show{separator}"),
                "{mapped}"
            );
        }
    }

    #[test]
    fn completed_content_paths_follow_the_existing_download_root() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let nested = root.join("tracker - X.mkv");
        write(&nested.join("X/X.mkv"), b"data");
        let torrent = completed("tracker - X", None, &[file("/X/X.mkv", 4)]);
        assert_eq!(
            content_path(&torrent, &settings(root, &root.to_string_lossy())),
            format!("{}{SEP}", nested.display())
        );
    }

    #[test]
    fn renamed_content_is_found_where_the_engine_writes_and_reported_as_mapped() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        write(&root.join("tv/Old name/Show/S01/e1.mkv"), b"data");
        // Same small file and same names, other content.
        write(&root.join("tv/A other/RARBG.txt"), b"site");
        write(&root.join("tv/A other/e1.mkv"), b"other");
        let settings = settings(root, "/media");
        let files = [file("/Show/S01/e1.mkv", 4), file("/Show/RARBG.txt", 1)];
        let torrent = completed("New name", Some("tv"), &files);
        assert_eq!(content_path(&torrent, &settings), "/media/tv/Old name/");

        let gone = completed(
            "Gone",
            Some("tv"),
            &[file("x.mkv", 9), file("RARBG.txt", 4)],
        );
        assert_eq!(content_path(&gone, &settings), "/media/tv/Gone/");
    }

    #[test]
    fn a_category_directory_is_never_the_content_of_one_torrent() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        write(&root.join("radarr/Film/Film.mkv"), b"data");
        let mut settings = settings(root, "/media");
        settings.general.categories = Some("sonarr, radarr".to_owned());
        let torrent = completed("Film", None, &[file("/Film/Film.mkv", 4)]);
        assert_eq!(content_path(&torrent, &settings), "/media/Film/");
    }

    #[test]
    fn unpacked_archives_are_in_the_torrent_directory() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        write(&root.join("Film/Film.mkv"), b"data");
        let settings = settings(root, "/media");
        let mut torrent = completed("Film", None, &[file("/Film.rar", 9)]);
        torrent.downloads.push(Download {
            file_name: Some("Film.rar".to_owned()),
            ..Download::default()
        });
        assert_eq!(content_path(&torrent, &settings), "/media/Film/");
        torrent.client_kind = Some(Provider::AllDebrid);
        assert_eq!(content_path(&torrent, &settings), "/media/Film/");
    }

    #[test]
    fn single_all_debrid_files_keep_their_path_where_it_exists() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        write(&root.join("Film/Film.mkv"), b"data");
        let mut torrent = completed("Film", None, &[file("Film/Film.mkv", 4)]);
        torrent.client_kind = Some(Provider::AllDebrid);
        let mapped = settings(root, "/media");
        assert_eq!(content_path(&torrent, &mapped), "/media/Film/Film.mkv");
        let remote = settings(&root.join("missing"), "/media");
        assert_eq!(content_path(&torrent, &remote), "/media/Film/Film.mkv");
    }

    #[cfg(unix)]
    #[test]
    fn links_count_without_their_mount() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        fs::create_dir(root.join("Old")).unwrap();
        std::os::unix::fs::symlink("/missing-mount/x.mkv", root.join("Old/x.mkv")).unwrap();
        let torrent = completed("New", None, &[file("x.mkv", 4)]);
        assert_eq!(
            content_path(&torrent, &settings(root, "/media")),
            "/media/Old/"
        );
    }

    #[test]
    fn content_paths_stay_below_the_download_root_like_the_files() {
        let settings = settings(Path::new("/data/downloads"), "");
        for (category, name, directory) in [
            (Some("../x"), "../../media/tv/Show", "x/mediatvShow"),
            (Some("/abs"), "/etc", "abs/etc"),
            (Some("a/b"), "Film", "ab/Film"),
            (Some(".."), "Film", "Film"),
        ] {
            let torrent = completed(name, category, &[]);
            assert_eq!(
                paths::torrent_directory(&torrent).unwrap(),
                Path::new(directory),
                "{category:?} {name}"
            );
            assert_eq!(
                content_path(&torrent, &settings),
                format!("/data/downloads/{directory}/"),
                "{category:?} {name}"
            );
        }
        let mut torrent = completed("Film", None, &[file("../../etc/passwd", 1)]);
        torrent.client_kind = Some(Provider::AllDebrid);
        assert_eq!(content_path(&torrent, &settings), "/data/downloads/Film/");
    }

    #[test]
    fn file_paths_are_relative_to_the_save_path() {
        let mut torrent = completed("Show", None, &[]);
        for (path, expected) in [
            ("/e1.mkv", "Show/e1.mkv"),
            ("/show/S01/e1.mkv", "Show/S01/e1.mkv"),
            ("S01\\e1.mkv", "Show/S01/e1.mkv"),
        ] {
            assert_eq!(file_path(&torrent, path), expected, "{path}");
        }
        torrent.rd_name = None;
        assert_eq!(file_path(&torrent, "/e1.mkv"), "e1.mkv");
    }
}
