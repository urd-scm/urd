//! The stat cache: what each file looked like when it was last read, and what it held.
//!
//! See the [crate documentation](crate) for the rule of trust and why it is enough. This
//! module keeps the entries, applies the rule, and keeps the cache in a file.
//!
//! # The file
//!
//! A cache is a shortcut, never a source of truth, so its file is all or nothing: it
//! carries a version and a checksum of all its bytes, and a file that is missing, cut
//! short, damaged or of another version loads as an empty cache. Only a disk error is an
//! error. It is replaced atomically and durably: a new file is written beside it, synced,
//! renamed over it, and the directory synced.
//!
//! The layout is private to this crate and may change at any version; nothing else reads
//! it. Version 1, all numbers little-endian:
//!
//! | Part | Bytes |
//! |---|---|
//! | magic | `urd-stat` (8) |
//! | version | `u32` |
//! | number of entries | `u64` |
//! | each entry, in the order of paths | path length `u16`, path (UTF-8), kind `u8` (0: file, 1: link), length `u64`, modified (seconds `i64` and nanoseconds `u32` from the Unix epoch), size `u64`, content id (32), checked (as modified) |
//! | checksum | the BLAKE3 hash of every byte before it (32) |

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use urd_env::{EntryKind, Env, File, Fs, Metadata, OpenOptions};
use urd_types::hash::{Domain, Hash};
use urd_types::id::ContentId;
use urd_types::path::RepoPath;

use crate::Planted;

/// What each file of a working copy looked like when it was last read, and what it held:
/// the shortcut that lets a status skip reading the files that did not change.
///
/// A status uses it and brings it up to date; [`StatCache::load`] and [`StatCache::save`]
/// keep it in a file between statuses.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StatCache {
    entries: BTreeMap<RepoPath, Entry>,
}

/// What the system says of a file without reading it, as far as the rule of trust looks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Stat {
    pub(crate) kind: EntryKind,
    pub(crate) len: u64,
    pub(crate) modified: SystemTime,
}

impl From<&Metadata> for Stat {
    fn from(found: &Metadata) -> Self {
        Self {
            kind: found.kind,
            len: found.len,
            modified: found.modified,
        }
    }
}

/// What a file looked like when it was read, and what it held.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    /// Whether it is a symbolic link, rather than a regular file.
    pub(crate) link: bool,
    /// Its length, as the system gave it.
    pub(crate) len: u64,
    /// Its modification time.
    pub(crate) modified: SystemTime,
    /// What it held.
    pub(crate) content: ContentId,
    /// The size of what it held.
    pub(crate) size: u64,
    /// The reading of the wall clock taken before its metadata was read, for the reading
    /// that made this entry.
    pub(crate) checked: SystemTime,
}

impl Entry {
    /// Whether this entry vouches for the file that `found` describes now, in a directory
    /// whose entries last changed at `dir_modified` (`None`: unknown), so that the file
    /// need not be read: the rule of trust of the crate documentation.
    pub(crate) fn vouches_for(
        &self,
        found: &Stat,
        dir_modified: Option<SystemTime>,
        settle: Duration,
        bug: Planted,
    ) -> bool {
        let kind = if self.link {
            EntryKind::Symlink
        } else {
            EntryKind::File
        };
        if found.kind != kind || found.len != self.len || found.modified != self.modified {
            return false;
        }
        if planted!(bug, TrustUnsettled) {
            return true;
        }
        if !self.checked_after(self.modified, settle) {
            return false;
        }
        if planted!(bug, IgnoreDirectoryTime) {
            return true;
        }
        dir_modified.is_some_and(|dir| self.checked_after(dir, settle))
    }

    /// Whether the entry was checked at least `settle` after `time`. Never, if that
    /// moment can't be told.
    fn checked_after(&self, time: SystemTime, settle: Duration) -> bool {
        time.checked_add(settle)
            .is_some_and(|settled| self.checked >= settled)
    }
}

impl StatCache {
    /// An empty cache: every file will be read.
    pub fn new() -> Self {
        Self::default()
    }

    /// The number of files it describes.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether it describes no file.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Whether it describes the file at `path`.
    pub fn contains(&self, path: &RepoPath) -> bool {
        self.entries.contains_key(path)
    }

    pub(crate) fn get(&self, path: &RepoPath) -> Option<&Entry> {
        self.entries.get(path)
    }

    pub(crate) fn replace(&mut self, entries: BTreeMap<RepoPath, Entry>) {
        self.entries = entries;
    }

    /// The cache kept in the file at `path`. A missing file, or one that is cut short,
    /// damaged or of another version, gives an empty cache.
    ///
    /// # Errors
    ///
    /// Only if the disk fails.
    pub async fn load<E: Env>(env: &E, path: &Path) -> io::Result<Self> {
        Self::load_planted(env, path, Planted::default()).await
    }

    /// [`StatCache::load`], with a deliberate bug (feature `bugs`, for tests only).
    ///
    /// # Errors
    ///
    /// As [`StatCache::load`].
    #[cfg(feature = "bugs")]
    pub async fn load_with_bug<E: Env>(env: &E, path: &Path, bug: crate::Bug) -> io::Result<Self> {
        Self::load_planted(env, path, bug).await
    }

    async fn load_planted<E: Env>(env: &E, path: &Path, bug: Planted) -> io::Result<Self> {
        let fs = env.fs().clone();
        let path = path.to_path_buf();
        let bytes = env.blocking(move || read_whole(&fs, &path)).await?;
        let entries = bytes.and_then(|bytes| decode(&bytes, bug));
        Ok(Self {
            entries: entries.unwrap_or_default(),
        })
    }

    /// Keeps the cache in the file at `path`, replacing it atomically and durably: a crash
    /// leaves the old file or the new one. The directory of `path` must exist; a file
    /// beside it, named after it with `.tmp` added, is used on the way.
    ///
    /// # Errors
    ///
    /// If `path` names no file, or the disk fails. After an error, the file may be the old
    /// one or the new one.
    pub async fn save<E: Env>(&self, env: &E, path: &Path) -> io::Result<()> {
        self.save_planted(env, path, Planted::default()).await
    }

    /// [`StatCache::save`], with a deliberate bug (feature `bugs`, for tests only).
    ///
    /// # Errors
    ///
    /// As [`StatCache::save`].
    #[cfg(feature = "bugs")]
    pub async fn save_with_bug<E: Env>(
        &self,
        env: &E,
        path: &Path,
        bug: crate::Bug,
    ) -> io::Result<()> {
        self.save_planted(env, path, bug).await
    }

    async fn save_planted<E: Env>(&self, env: &E, path: &Path, bug: Planted) -> io::Result<()> {
        let bytes = encode(&self.entries);
        let (temp, dir) = save_paths(path)?;
        let sync = !planted!(bug, SaveWithoutSync);
        let (fs, path) = (env.fs().clone(), path.to_path_buf());
        env.blocking(move || {
            let options = OpenOptions {
                truncate: true,
                ..OpenOptions::create()
            };
            let file = fs.open(&temp, &options)?;
            file.write_all_at(&bytes, 0)?;
            if sync {
                file.sync_data()?;
            }
            fs.rename(&temp, &path)?;
            fs.sync_dir(&dir)
        })
        .await
    }
}

/// The temporary file of a save to `path`, and the directory of both.
fn save_paths(path: &Path) -> io::Result<(PathBuf, PathBuf)> {
    let Some(name) = path.file_name() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a stat cache is kept in a file, and this path names none",
        ));
    };
    let mut temp = name.to_os_string();
    temp.push(".tmp");
    let dir = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.to_path_buf(),
        _ => PathBuf::from("."),
    };
    Ok((path.with_file_name(temp), dir))
}

/// The bytes of the file at `path`, or `None` if there is no such file.
fn read_whole<F: Fs>(fs: &F, path: &Path) -> io::Result<Option<Vec<u8>>> {
    let file = match fs.open(path, &OpenOptions::read_only()) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut bytes = Vec::new();
    let mut chunk = vec![0; 64 << 10];
    loop {
        match file.read_at(&mut chunk, bytes.len() as u64) {
            Ok(0) => return Ok(Some(bytes)),
            Ok(n) => bytes.extend_from_slice(&chunk[..n]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

const MAGIC: [u8; 8] = *b"urd-stat";
const VERSION: u32 = 1;

/// The bytes of a file that keeps `entries`. An entry whose times can't be written (more
/// than 2^63 seconds from 1970) is left out: it will be read again.
fn encode(entries: &BTreeMap<RepoPath, Entry>) -> Vec<u8> {
    let mut body = Vec::new();
    let mut count: u64 = 0;
    for (path, entry) in entries {
        let (Some(modified), Some(checked), Ok(path_len)) = (
            time_parts(entry.modified),
            time_parts(entry.checked),
            u16::try_from(path.as_str().len()),
        ) else {
            continue;
        };
        body.extend_from_slice(&path_len.to_le_bytes());
        body.extend_from_slice(path.as_str().as_bytes());
        body.push(u8::from(entry.link));
        body.extend_from_slice(&entry.len.to_le_bytes());
        push_time(&mut body, modified);
        body.extend_from_slice(&entry.size.to_le_bytes());
        body.extend_from_slice(entry.content.hash().as_bytes());
        push_time(&mut body, checked);
        count += 1;
    }
    let mut out = Vec::with_capacity(MAGIC.len() + 12 + body.len() + Hash::LEN);
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&VERSION.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&body);
    let checksum = Hash::of(Domain::Content, &out);
    out.extend_from_slice(checksum.as_bytes());
    out
}

fn push_time(out: &mut Vec<u8>, (secs, nanos): (i64, u32)) {
    out.extend_from_slice(&secs.to_le_bytes());
    out.extend_from_slice(&nanos.to_le_bytes());
}

/// `time` as whole seconds from the Unix epoch, rounded down, and nanoseconds past them.
fn time_parts(time: SystemTime) -> Option<(i64, u32)> {
    match time.duration_since(UNIX_EPOCH) {
        Ok(after) => Some((i64::try_from(after.as_secs()).ok()?, after.subsec_nanos())),
        Err(before) => {
            let before = before.duration();
            let secs = i64::try_from(before.as_secs()).ok()?;
            match before.subsec_nanos() {
                0 => Some((-secs, 0)),
                nanos => Some((secs.checked_neg()?.checked_sub(1)?, 1_000_000_000 - nanos)),
            }
        }
    }
}

/// The time that [`time_parts`] gave as `(secs, nanos)`.
fn time_from((secs, nanos): (i64, u32)) -> Option<SystemTime> {
    if nanos >= 1_000_000_000 {
        return None;
    }
    let whole = match u64::try_from(secs) {
        Ok(after) => UNIX_EPOCH.checked_add(Duration::from_secs(after)),
        Err(_) => UNIX_EPOCH.checked_sub(Duration::from_secs(secs.unsigned_abs())),
    };
    whole?.checked_add(Duration::from_nanos(u64::from(nanos)))
}

/// Reads a file's bytes in order.
struct Reader<'a> {
    bytes: &'a [u8],
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.bytes.len() < n {
            return None;
        }
        let (taken, rest) = self.bytes.split_at(n);
        self.bytes = rest;
        Some(taken)
    }

    fn array<const N: usize>(&mut self) -> Option<[u8; N]> {
        self.take(N)?.try_into().ok()
    }

    fn u64(&mut self) -> Option<u64> {
        self.array().map(u64::from_le_bytes)
    }

    fn time(&mut self) -> Option<SystemTime> {
        let secs = i64::from_le_bytes(self.array()?);
        let nanos = u32::from_le_bytes(self.array()?);
        time_from((secs, nanos))
    }

    fn entry(&mut self) -> Option<(RepoPath, Entry)> {
        let len = u16::from_le_bytes(self.array()?);
        let path = std::str::from_utf8(self.take(usize::from(len))?).ok()?;
        let path = RepoPath::new(path).ok()?;
        let link = match self.array::<1>()? {
            [0] => false,
            [1] => true,
            _ => return None,
        };
        let len = self.u64()?;
        let modified = self.time()?;
        let size = self.u64()?;
        let content = ContentId::from_hash(Hash::from_bytes(self.array()?));
        let checked = self.time()?;
        let entry = Entry {
            link,
            len,
            modified,
            content,
            size,
            checked,
        };
        Some((path, entry))
    }
}

/// The entries kept in `bytes`, or `None` if they are not a whole, undamaged file of this
/// version.
fn decode(bytes: &[u8], bug: Planted) -> Option<BTreeMap<RepoPath, Entry>> {
    let partial = planted!(bug, TrustDamagedCache);
    let body = if partial {
        bytes
    } else {
        let (body, checksum) = bytes.split_at_checked(bytes.len().checked_sub(Hash::LEN)?)?;
        if Hash::of(Domain::Content, body).as_bytes() != checksum {
            return None;
        }
        body
    };
    let mut reader = Reader { bytes: body };
    if reader.array()? != MAGIC || u32::from_le_bytes(reader.array()?) != VERSION {
        return None;
    }
    let count = reader.u64()?;
    let mut entries = BTreeMap::new();
    let mut last: Option<RepoPath> = None;
    for _ in 0..count {
        let Some((path, entry)) = reader.entry() else {
            // Whatever came before the damage, with the deliberate bug.
            return partial.then_some(entries);
        };
        if last.as_ref().is_some_and(|last| *last >= path) {
            return partial.then_some(entries);
        }
        last = Some(path.clone());
        entries.insert(path, entry);
    }
    (partial || reader.bytes.is_empty()).then_some(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(secs: u64, nanos: u32) -> SystemTime {
        UNIX_EPOCH + Duration::new(secs, nanos)
    }

    fn entry(n: u8) -> Entry {
        Entry {
            link: n % 2 == 1,
            len: u64::from(n) * 1000,
            modified: at(1_700_000_000 + u64::from(n), 123_456_789),
            content: ContentId::of(&[n]),
            size: u64::from(n) * 1000 + 1,
            checked: at(1_700_000_200, u32::from(n)),
        }
    }

    fn sample() -> BTreeMap<RepoPath, Entry> {
        ["a", "a/b", "a.b", "z/y/x"]
            .into_iter()
            .zip(1..)
            .map(|(path, n)| (RepoPath::new(path).unwrap(), entry(n)))
            .collect()
    }

    #[test]
    fn a_cache_reads_back_as_written() {
        let entries = sample();
        assert_eq!(decode(&encode(&entries), Planted::default()), Some(entries));
        let empty = BTreeMap::new();
        assert_eq!(decode(&encode(&empty), Planted::default()), Some(empty));
    }

    #[test]
    fn the_layout_is_the_documented_one() {
        let mut entries = BTreeMap::new();
        entries.insert(
            RepoPath::new("f").unwrap(),
            Entry {
                link: true,
                len: 2,
                modified: at(3, 4),
                content: ContentId::from_hash(Hash::from_bytes([7; 32])),
                size: 5,
                checked: UNIX_EPOCH - Duration::new(1, 1),
            },
        );
        let bytes = encode(&entries);
        let mut expected = b"urd-stat".to_vec();
        expected.extend_from_slice(&[1, 0, 0, 0]);
        expected.extend_from_slice(&[1, 0, 0, 0, 0, 0, 0, 0]);
        expected.extend_from_slice(&[1, 0, b'f', 1]);
        expected.extend_from_slice(&[2, 0, 0, 0, 0, 0, 0, 0]);
        expected.extend_from_slice(&[3, 0, 0, 0, 0, 0, 0, 0, 4, 0, 0, 0]);
        expected.extend_from_slice(&[5, 0, 0, 0, 0, 0, 0, 0]);
        expected.extend_from_slice(&[7; 32]);
        // One second and one nanosecond before 1970: -2 s, then 999 999 999 ns.
        expected.extend_from_slice(&(-2_i64).to_le_bytes());
        expected.extend_from_slice(&999_999_999_u32.to_le_bytes());
        let checksum = Hash::of(Domain::Content, &expected);
        expected.extend_from_slice(checksum.as_bytes());
        assert_eq!(bytes, expected);
    }

    #[test]
    fn times_before_and_after_1970_read_back() {
        for time in [
            UNIX_EPOCH,
            at(0, 1),
            at(1_700_000_000, 999_999_999),
            UNIX_EPOCH - Duration::new(0, 1),
            UNIX_EPOCH - Duration::new(5, 0),
            UNIX_EPOCH - Duration::new(5, 500),
        ] {
            assert_eq!(time_from(time_parts(time).unwrap()), Some(time), "{time:?}");
        }
        assert_eq!(time_from((0, 1_000_000_000)), None);
    }

    #[test]
    fn a_file_cut_short_anywhere_is_no_cache() {
        let bytes = encode(&sample());
        for len in 0..bytes.len() {
            assert_eq!(
                decode(&bytes[..len], Planted::default()),
                None,
                "cut at {len}"
            );
        }
    }

    #[test]
    fn a_file_with_any_byte_changed_is_no_cache() {
        let bytes = encode(&sample());
        for at in 0..bytes.len() {
            let mut damaged = bytes.clone();
            damaged[at] ^= 0x10;
            assert_eq!(decode(&damaged, Planted::default()), None, "byte {at}");
        }
    }

    #[test]
    fn a_file_of_another_version_or_kind_is_no_cache() {
        let mut other = encode(&sample());
        other[8] = 2;
        let body = other.len() - Hash::LEN;
        let checksum = Hash::of(Domain::Content, &other[..body]);
        other[body..].copy_from_slice(checksum.as_bytes());
        assert_eq!(decode(&other, Planted::default()), None);
        assert_eq!(decode(b"", Planted::default()), None);
        assert_eq!(decode(&[0; 100], Planted::default()), None);
        let mut longer = encode(&sample());
        longer.push(0);
        assert_eq!(decode(&longer, Planted::default()), None);
    }

    #[test]
    fn entries_out_of_order_are_no_cache() {
        // Two entries, written by hand in the wrong order, with a good checksum.
        let one: BTreeMap<_, _> = [(RepoPath::new("b").unwrap(), entry(1))].into();
        let two: BTreeMap<_, _> = [(RepoPath::new("a").unwrap(), entry(2))].into();
        let (one, two) = (encode(&one), encode(&two));
        let header = MAGIC.len() + 4;
        let mut bytes = one[..header].to_vec();
        bytes.extend_from_slice(&2_u64.to_le_bytes());
        bytes.extend_from_slice(&one[header + 8..one.len() - Hash::LEN]);
        bytes.extend_from_slice(&two[header + 8..two.len() - Hash::LEN]);
        let checksum = Hash::of(Domain::Content, &bytes);
        bytes.extend_from_slice(checksum.as_bytes());
        assert_eq!(decode(&bytes, Planted::default()), None);
    }

    /// What the system says of a file that `entry` describes, `shift` later.
    fn seen(entry: &Entry, shift: Duration) -> Stat {
        Stat {
            kind: if entry.link {
                EntryKind::Symlink
            } else {
                EntryKind::File
            },
            len: entry.len,
            modified: entry.modified + shift,
        }
    }

    const SETTLE: Duration = Duration::from_secs(120);

    /// An entry of a file modified at second 1000, checked at second `checked`.
    fn checked_at(checked: u64) -> Entry {
        Entry {
            modified: at(1000, 0),
            checked: at(checked, 0),
            ..entry(0)
        }
    }

    #[test]
    fn an_entry_vouches_only_for_its_kind_length_and_time() {
        let entry = checked_at(2000);
        let dir = Some(at(500, 0));
        let none = Planted::default();
        assert!(entry.vouches_for(&seen(&entry, Duration::ZERO), dir, SETTLE, none));
        let later = seen(&entry, Duration::from_nanos(1));
        assert!(!entry.vouches_for(&later, dir, SETTLE, none));
        let longer = Stat {
            len: entry.len + 1,
            ..seen(&entry, Duration::ZERO)
        };
        assert!(!entry.vouches_for(&longer, dir, SETTLE, none));
        let link = Stat {
            kind: EntryKind::Symlink,
            ..seen(&entry, Duration::ZERO)
        };
        assert!(!entry.vouches_for(&link, dir, SETTLE, none));
    }

    #[test]
    fn an_entry_vouches_once_settled_after_its_file_and_its_directory() {
        let none = Planted::default();
        let dir = Some(at(1000, 0));
        // The file's time is second 1000: settled from second 1120 on.
        let unsettled = checked_at(1119);
        let now = seen(&unsettled, Duration::ZERO);
        assert!(!unsettled.vouches_for(&now, dir, SETTLE, none));
        let settled = checked_at(1120);
        assert!(settled.vouches_for(&now, dir, SETTLE, none));
        // The directory changed later than the file: settled from its time on.
        assert!(!settled.vouches_for(&now, Some(at(1001, 0)), SETTLE, none));
        assert!(checked_at(1121).vouches_for(&now, Some(at(1001, 0)), SETTLE, none));
        // A directory whose time is unknown vouches for nothing.
        assert!(!checked_at(5000).vouches_for(&now, None, SETTLE, none));
        // A time so far that it can't be settled is never settled.
        let far = UNIX_EPOCH + Duration::from_secs(u64::MAX / 2);
        let mut odd = checked_at(5000);
        odd.modified = far;
        let now = seen(&odd, Duration::ZERO);
        assert!(!odd.vouches_for(&now, dir, Duration::MAX, none));
    }
}
