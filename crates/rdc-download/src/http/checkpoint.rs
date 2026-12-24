//! The checkpoint a partial file carries, so a later run can continue the download.
//!
//! It lives behind the data, in the partial file itself: nothing else has to be kept in step
//! with the data, listed next to it or cleaned up after it. Two slots are written in turn and
//! each carries a checksum, so a write cut short by a crash costs one checkpoint, not all:
//!
//! ```text
//! | data (size bytes) | padding to 4 KiB | slot 0 (12 KiB) | slot 1 (12 KiB) |
//! ```
//!
//! A slot is a sequence of little-endian 64-bit words: a magic number naming the format, the
//! generation (the higher valid one counts), the identity of the remote file, the number of
//! chunks, the bytes written of each chunk and the checksum of all that.

use std::hash::{DefaultHasher, Hasher};

use reqwest::header::HeaderValue;

use super::config::MAX_CHUNK_COUNT;
use super::plan::{ChunkRange, plan_chunks};
use super::probe::RemoteFile;

/// Room for one checkpoint of [`MAX_CHUNK_COUNT`] chunks, in whole pages: writing one slot
/// never touches a page of the other one or of the data.
pub(crate) const SLOT_LEN: usize = 12 * 1024;
/// Length of both slots.
pub(crate) const FOOTER_LEN: u64 = 2 * SLOT_LEN as u64;
const PAGE_LEN: u64 = 4096;
const MAGIC: u64 = u64::from_le_bytes(*b"RDCPART1");
/// Words before the chunk positions.
const HEADER_WORDS: usize = 7;
/// Stands for a header the server did not send.
const ABSENT: u64 = 0;

/// What tells one version of a remote file from another.
///
/// Links and headers are kept as fingerprints: a link usually carries an access token, which has
/// no place on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Identity {
    pub(crate) size: u64,
    link: u64,
    /// The strong entity tag.
    etag: u64,
    last_modified: u64,
}

impl Identity {
    /// The identity of `remote`; `None` when no later run could continue its download: its size
    /// is unknown, or the server does not serve ranges.
    pub(crate) fn of(remote: &RemoteFile) -> Option<Self> {
        let header = |value: &Option<HeaderValue>| {
            value
                .as_ref()
                .map_or(ABSENT, |value| fingerprint(value.as_bytes()))
        };
        Some(Self {
            size: remote.size.filter(|_| remote.supports_ranges)?,
            link: fingerprint(remote.link.as_str().as_bytes()),
            etag: header(&remote.etag),
            last_modified: header(&remote.last_modified),
        })
    }

    /// Whether `self` may be the same version of the same file as `current`. A strong entity
    /// tag names it even behind a new link. Anything less only counts for the link it came
    /// from: files of one set often share their size and their modification date.
    pub(crate) fn matches(&self, current: &Self) -> bool {
        let same_version = if self.etag == ABSENT {
            self.link == current.link && self.last_modified == current.last_modified
        } else {
            true
        };
        self.size == current.size && self.etag == current.etag && same_version
    }
}

/// How far each chunk of a download got.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Checkpoint {
    pub(crate) generation: u64,
    pub(crate) identity: Identity,
    /// Bytes written of each chunk, from its start.
    pub(crate) positions: Vec<u64>,
}

impl Checkpoint {
    /// The bytes of the slot holding this checkpoint.
    pub(crate) fn encode(&self) -> Vec<u8> {
        let header: [u64; HEADER_WORDS] = [
            MAGIC,
            self.generation,
            self.identity.size,
            self.identity.link,
            self.identity.etag,
            self.identity.last_modified,
            self.positions.len() as u64,
        ];
        let mut slot: Vec<u8> = header
            .iter()
            .chain(&self.positions)
            .flat_map(|word| word.to_le_bytes())
            .collect();
        slot.extend(fingerprint(&slot).to_le_bytes());
        slot
    }

    /// Reads a slot; `None` when it holds no intact checkpoint.
    pub(crate) fn decode(slot: &[u8]) -> Option<Self> {
        let (words, _) = slot.as_chunks::<8>();
        let word = |index: usize| words.get(index).map(|word| u64::from_le_bytes(*word));
        if word(0)? != MAGIC {
            return None;
        }
        let count = word(6).filter(|count| (1..=MAX_CHUNK_COUNT).contains(count))?;
        let checksum_at = HEADER_WORDS + usize::try_from(count).ok()?;
        if word(checksum_at)? != fingerprint(slot.get(..checksum_at * 8)?) {
            return None;
        }
        Some(Self {
            generation: word(1)?,
            identity: Identity {
                size: word(2)?,
                link: word(3)?,
                etag: word(4)?,
                last_modified: word(5)?,
            },
            positions: (HEADER_WORDS..checksum_at).map_while(word).collect(),
        })
    }

    /// The chunks the positions refer to; `None` when they do not fit this version's plan.
    pub(crate) fn plan(&self) -> Option<Vec<ChunkRange>> {
        let count = self.positions.len();
        let plan = plan_chunks(Some(self.identity.size), true, count as u64);
        let fits = plan.len() == count
            && plan
                .iter()
                .zip(&self.positions)
                .all(|(range, position)| range.len().is_some_and(|len| *position <= len));
        fits.then_some(plan)
    }
}

/// Where the slots of a file of `size` bytes start; `None` for a size no file can have.
pub(crate) fn footer_start(size: u64) -> Option<u64> {
    size.checked_next_multiple_of(PAGE_LEN)
        .filter(|start| start.checked_add(FOOTER_LEN).is_some())
}

/// A 64-bit digest that tells accidental differences apart. The standard library may change
/// the algorithm in a later version; older checkpoints then read as damaged and their
/// downloads start over.
fn fingerprint(bytes: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    hasher.write(bytes);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use reqwest::Url;
    use reqwest::header::HeaderValue;

    use super::*;

    fn remote(link: &str, etag: Option<&'static str>) -> RemoteFile {
        let link = Url::parse(link).expect("link");
        RemoteFile {
            url: link.clone(),
            link,
            size: Some(10_000),
            supports_ranges: true,
            etag: etag.map(HeaderValue::from_static),
            last_modified: None,
        }
    }

    fn identity(link: &str, etag: Option<&'static str>) -> Identity {
        Identity::of(&remote(link, etag)).expect("resumable")
    }

    fn checkpoint(positions: Vec<u64>) -> Checkpoint {
        Checkpoint {
            generation: 7,
            identity: identity("https://host/file", Some("\"v1\"")),
            positions,
        }
    }

    #[test]
    fn a_checkpoint_survives_its_slot() {
        let saved = checkpoint(vec![0, 2500, 17, 1]);
        let mut slot = saved.encode();
        slot.resize(SLOT_LEN, 0);
        assert_eq!(Checkpoint::decode(&slot), Some(saved));
    }

    #[test]
    fn the_largest_checkpoint_fits_its_slot() {
        let count = usize::try_from(MAX_CHUNK_COUNT).expect("count");
        assert!(checkpoint(vec![1; count]).encode().len() <= SLOT_LEN);
    }

    #[test]
    fn any_damaged_byte_invalidates_the_slot() {
        let slot = checkpoint(vec![1, 2, 3]).encode();
        for index in 0..slot.len() {
            let mut damaged = slot.clone();
            damaged[index] ^= 0x10;
            assert_eq!(Checkpoint::decode(&damaged), None, "byte {index}");
        }
        assert_eq!(Checkpoint::decode(&slot[..slot.len() - 1]), None);
        assert_eq!(Checkpoint::decode(&[0; SLOT_LEN]), None);
        assert_eq!(Checkpoint::decode(&[]), None);
    }

    #[test]
    fn positions_beyond_their_chunk_are_refused() {
        assert!(checkpoint(vec![2500; 4]).plan().is_some());
        assert_eq!(checkpoint(vec![2501, 0, 0, 0]).plan(), None);
    }

    #[test]
    fn only_a_strong_tag_recognises_a_file_behind_a_new_link() {
        let v1 = identity("https://a/file", Some("\"v1\""));
        assert!(v1.matches(&identity("https://b/file", Some("\"v1\""))));
        assert!(!v1.matches(&identity("https://a/file", Some("\"v2\""))));
        assert!(!v1.matches(&identity("https://a/file", None)));
        let unversioned = identity("https://a/file", None);
        assert!(unversioned.matches(&identity("https://a/file", None)));
        assert!(!unversioned.matches(&identity("https://b/file", None)));
        let dated = |link, date| {
            let file = RemoteFile {
                last_modified: Some(HeaderValue::from_static(date)),
                ..remote(link, None)
            };
            Identity::of(&file).expect("resumable")
        };
        let monday = "Mon, 07 Dec 2026 10:00:00 GMT";
        let part1 = dated("https://a/part1.rar", monday);
        assert!(part1.matches(&dated("https://a/part1.rar", monday)));
        assert!(!part1.matches(&dated("https://a/part2.rar", monday)));
        assert!(!part1.matches(&dated(
            "https://a/part1.rar",
            "Tue, 08 Dec 2026 10:00:00 GMT"
        )));
        assert!(!part1.matches(&identity("https://a/part1.rar", None)));
        assert!(!part1.matches(&v1));
        let resized = RemoteFile {
            size: Some(10_001),
            ..remote("https://a/file", Some("\"v1\""))
        };
        assert!(!v1.matches(&Identity::of(&resized).expect("resumable")));
    }

    #[test]
    fn downloads_that_cannot_continue_have_no_identity() {
        let file = remote("https://a/file", Some("\"v1\""));
        let unsized_file = RemoteFile {
            size: None,
            ..file.clone()
        };
        assert_eq!(Identity::of(&unsized_file), None);
        let unranged = RemoteFile {
            supports_ranges: false,
            ..file
        };
        assert_eq!(Identity::of(&unranged), None);
    }

    #[test]
    fn slots_start_on_a_page_of_their_own() {
        assert_eq!(footer_start(1), Some(4096));
        assert_eq!(footer_start(4096), Some(4096));
        assert_eq!(footer_start(4097), Some(8192));
        assert_eq!(footer_start(u64::MAX), None);
        assert_eq!(footer_start(u64::MAX - 4095), None);
    }
}
