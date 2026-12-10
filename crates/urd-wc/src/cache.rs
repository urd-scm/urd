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
//! it. A file of another version, older ones included, is an empty cache. Version 3, all
//! numbers little-endian, where a *time* is seconds `i64` and nanoseconds `u32` from the
//! Unix epoch, and *maybe* is `u8` 0 then zero bytes for none, or `u8` 1 then the value:
//!
//! | Part | Bytes |
//! |---|---|
//! | magic | `urd-stat` (8) |
//! | version | `u32` |
//! | boot in which the entries were read | maybe 16 bytes |
//! | number of entries | `u64` |
//! | each entry, in the order of paths | path length `u16`, path (UTF-8), kind `u8` (0: file, 1: link), length `u64`, modified (time), file id (maybe 16 bytes), size `u64`, content id (32), checked (time), the file system's clock (maybe time) |
//! | checksum | the BLAKE3 hash of every byte before it (32) |
//!
//! Version 2 had no clock.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use urd_env::{Boot, EntryKind, Env, File, FileId, Fs, Metadata, OpenOptions};
use urd_types::hash::{Domain, Hash};
use urd_types::id::ContentId;
use urd_types::path::RepoPath;

use crate::{NO_BUG, Planted};

/// What each file of a working copy looked like when it was last read, and what it held:
/// the shortcut that lets a status skip reading the files that did not change.
///
/// A status uses it and brings it up to date; [`StatCache::load`] and [`StatCache::save`]
/// keep it in a file between statuses.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StatCache {
    entries: BTreeMap<RepoPath, Entry>,
    /// The boot of the machine in which the entries were read; `None` if the system could
    /// not tell it.
    boot: Option<Boot>,
}

/// What the system says of a file without reading it, as far as the rule of trust looks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Stat {
    pub(crate) kind: EntryKind,
    pub(crate) len: u64,
    pub(crate) modified: SystemTime,
    pub(crate) id: Option<FileId>,
}

impl From<&Metadata> for Stat {
    fn from(found: &Metadata) -> Self {
        Self {
            kind: found.kind,
            len: found.len,
            modified: found.modified,
            id: found.id,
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
    /// Its id, if the system gave one.
    pub(crate) id: Option<FileId>,
    /// What it held.
    pub(crate) content: ContentId,
    /// The size of what it held.
    pub(crate) size: u64,
    /// The reading of the wall clock taken before its metadata was read, for the reading
    /// that made this entry.
    pub(crate) checked: SystemTime,
    /// The time of the file system's clock read before its metadata, for the reading that
    /// made this entry, kept only once a sync of that file system made what was read
    /// durable: see "The file system's clock" in the crate documentation.
    pub(crate) clock: Option<SystemTime>,
}

impl Entry {
    /// What the system said of the file when this entry was read.
    pub(crate) fn stat(&self) -> Stat {
        Stat {
            kind: if self.link {
                EntryKind::Symlink
            } else {
                EntryKind::File
            },
            len: self.len,
            modified: self.modified,
            id: self.id,
        }
    }

    /// Whether this entry may vouch for its file next time, as far as the file's own time
    /// goes: rule 4 of the rule of trust. Its directory is not looked at.
    fn trustworthy(&self, settle: Duration) -> bool {
        self.checked_after(self.modified, settle) || self.clock_after(self.modified, NO_BUG)
    }

    /// Whether this entry, of a cache read in the machine's current boot, vouches for the
    /// file that `found` describes now, in a directory whose entries last changed at
    /// `dir_modified` (`None`: unknown), so that the file need not be read: rules 2 to 5 of
    /// the rule of trust in the crate documentation.
    pub(crate) fn vouches_for(
        &self,
        found: &Stat,
        dir_modified: Option<SystemTime>,
        settle: Duration,
        bug: Planted,
    ) -> bool {
        let recorded = self.stat();
        if found.kind != recorded.kind || found.len != self.len || found.modified != self.modified {
            return false;
        }
        if planted!(bug, TrustUnsettled) {
            return true;
        }
        // Both without an id count as the same: then the directory's time decides.
        if found.id != self.id && !planted!(bug, IgnoreFileId) {
            return false;
        }
        if !(self.checked_after(self.modified, settle) || self.clock_after(self.modified, bug)) {
            return false;
        }
        if self.id.is_some() && found.id.is_some() || planted!(bug, IgnoreDirectoryTime) {
            return true;
        }
        dir_modified.is_some_and(|dir| {
            self.checked_after(dir, settle)
                || self.clock_after(dir, bug)
                || self.clock.is_some() && planted!(bug, IgnoreDirectoryClock)
        })
    }

    /// Whether the entry was checked at least `settle` after `time`. Never, if that
    /// moment can't be told.
    fn checked_after(&self, time: SystemTime, settle: Duration) -> bool {
        time.checked_add(settle)
            .is_some_and(|settled| self.checked >= settled)
    }

    /// Whether the entry recorded the file system's clock strictly after `time`: then
    /// anything that changed after the reading has a time of the clock or later, never
    /// `time`.
    fn clock_after(&self, time: SystemTime, bug: Planted) -> bool {
        self.clock
            .is_some_and(|clock| time < clock || time == clock && planted!(bug, TrustClockTie))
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

    /// The boot of the machine in which its entries were read, if the system could tell it.
    pub fn boot(&self) -> Option<Boot> {
        self.boot
    }

    /// Whether its entries may vouch for anything in the boot `now` (`None`: the system
    /// can't tell it): only if they were read in that same boot. Rule 1 of the rule of trust
    /// in the crate documentation.
    pub(crate) fn read_in(&self, now: Option<Boot>, bug: Planted) -> bool {
        now.is_some() && now == self.boot || planted!(bug, TrustOtherBoot)
    }

    pub(crate) fn get(&self, path: &RepoPath) -> Option<&Entry> {
        self.entries.get(path)
    }

    /// Whether this cache, brought up to date by a status, gains something over `before`,
    /// the one that status started from, so that saving it is worth its cost: it was read
    /// in another boot, a path of `before` is gone from it, or it has an entry that `before`
    /// lacks or holds otherwise and that may vouch for its file next time: its file had
    /// settled when it was read (`settle`, as
    /// [`Options::settle`](crate::Options::settle) says), or the file system's clock had
    /// passed its time and a sync made it durable (see the rule of trust in the [crate
    /// documentation](crate)).
    ///
    /// Any other entry of a file that had not settled gains nothing: the next status reads
    /// that file again whatever the cache holds. Not saving can only make a later status
    /// read more, never trust what it should not: the file keeps the entry it had, which no
    /// longer matches it.
    pub fn gains_over(&self, before: &StatCache, settle: Duration) -> bool {
        if self.boot != before.boot {
            return true;
        }
        // Both in the order of paths: one pass over the two.
        let (mut now, mut was) = (self.entries.iter().peekable(), before.entries.iter());
        for (path, old) in &mut was {
            // The entries before this path are new.
            while let Some((_, new)) = now.next_if(|(new_path, _)| *new_path < path) {
                if new.trustworthy(settle) {
                    return true;
                }
            }
            match now.next_if(|(new_path, _)| *new_path == path) {
                // Gone.
                None => return true,
                Some((_, new)) if new != old && new.trustworthy(settle) => return true,
                Some(_) => {}
            }
        }
        now.any(|(_, new)| new.trustworthy(settle))
    }

    /// Replaces the entries by `entries`, read in `boot`.
    pub(crate) fn replace(&mut self, entries: BTreeMap<RepoPath, Entry>, boot: Option<Boot>) {
        self.entries = entries;
        self.boot = boot;
    }

    /// The cache kept in the file at `path`. A missing file, or one that is cut short,
    /// damaged or of another version, gives an empty cache.
    ///
    /// # Errors
    ///
    /// Only if the disk fails.
    pub async fn load<E: Env>(env: &E, path: &Path) -> io::Result<Self> {
        Self::load_planted(env, path, NO_BUG).await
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
        let (boot, entries) = bytes
            .and_then(|bytes| decode(&bytes, bug))
            .unwrap_or_default();
        Ok(Self { entries, boot })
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
        self.save_planted(env, path, NO_BUG).await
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
        let bytes = encode(self.boot, &self.entries);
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
const VERSION: u32 = 3;

/// The bytes of a file that keeps `entries`, read in `boot`. An entry whose times can't be
/// written (more than 2^63 seconds from 1970) is left out: it will be read again. So is the
/// clock of an entry if it can't be written: the file will wait to settle.
fn encode(boot: Option<Boot>, entries: &BTreeMap<RepoPath, Entry>) -> Vec<u8> {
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
        push_maybe(&mut body, entry.id.map(FileId::to_bytes));
        body.extend_from_slice(&entry.size.to_le_bytes());
        body.extend_from_slice(entry.content.hash().as_bytes());
        push_time(&mut body, checked);
        match entry.clock.and_then(time_parts) {
            Some(clock) => {
                body.push(1);
                push_time(&mut body, clock);
            }
            None => body.extend_from_slice(&[0; 13]),
        }
        count += 1;
    }
    let mut out = Vec::with_capacity(MAGIC.len() + 4 + 17 + 8 + body.len() + Hash::LEN);
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&VERSION.to_le_bytes());
    push_maybe(&mut out, boot.map(Boot::to_bytes));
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

/// Writes *maybe 16*: a tag, then the bytes, or zeros for none.
fn push_maybe(out: &mut Vec<u8>, bytes: Option<[u8; 16]>) {
    out.push(u8::from(bytes.is_some()));
    out.extend_from_slice(&bytes.unwrap_or_default());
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

/// What [`Reader::maybe`] found when it is neither none (with zeros) nor some.
struct Damaged;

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

    /// Reads *maybe 16 bytes*: the bytes, or none.
    fn maybe(&mut self) -> Result<Option<[u8; 16]>, Damaged> {
        match (self.array::<1>(), self.array::<16>()) {
            (Some([0]), Some(bytes)) if bytes == [0; 16] => Ok(None),
            (Some([1]), Some(bytes)) => Ok(Some(bytes)),
            _ => Err(Damaged),
        }
    }

    /// Reads *maybe time*: the time, or none.
    fn maybe_time(&mut self) -> Result<Option<SystemTime>, Damaged> {
        match (self.array::<1>(), self.array::<12>()) {
            (Some([0]), Some(bytes)) if bytes == [0; 12] => Ok(None),
            (Some([1]), Some(bytes)) => {
                let time = Reader { bytes: &bytes }.time().ok_or(Damaged)?;
                Ok(Some(time))
            }
            _ => Err(Damaged),
        }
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
        let id = self.maybe().ok()?.map(FileId::from_bytes);
        let size = self.u64()?;
        let content = ContentId::from_hash(Hash::from_bytes(self.array()?));
        let checked = self.time()?;
        let clock = self.maybe_time().ok()?;
        let entry = Entry {
            link,
            len,
            modified,
            id,
            content,
            size,
            checked,
            clock,
        };
        Some((path, entry))
    }
}

/// The boot and the entries kept in `bytes`, or `None` if they are not a whole, undamaged
/// file of this version.
fn decode(bytes: &[u8], bug: Planted) -> Option<(Option<Boot>, BTreeMap<RepoPath, Entry>)> {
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
    let boot = reader.maybe().ok()?.map(Boot::from_bytes);
    let count = reader.u64()?;
    let mut entries = BTreeMap::new();
    let mut last: Option<RepoPath> = None;
    for _ in 0..count {
        let Some((path, entry)) = reader.entry() else {
            // Whatever came before the damage, with the deliberate bug.
            return partial.then_some((boot, entries));
        };
        if last.as_ref().is_some_and(|last| *last >= path) {
            return partial.then_some((boot, entries));
        }
        last = Some(path.clone());
        entries.insert(path, entry);
    }
    (partial || reader.bytes.is_empty()).then_some((boot, entries))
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
            id: (!n.is_multiple_of(3)).then(|| FileId::from_bytes([n; 16])),
            content: ContentId::of(&[n]),
            size: u64::from(n) * 1000 + 1,
            checked: at(1_700_000_200, u32::from(n)),
            clock: (n % 2 == 1).then(|| at(1_700_000_100, u32::from(n) * 100)),
        }
    }

    fn sample() -> BTreeMap<RepoPath, Entry> {
        ["a", "a/b", "a.b", "z/y/x"]
            .into_iter()
            .zip(1..)
            .map(|(path, n)| (RepoPath::new(path).unwrap(), entry(n)))
            .collect()
    }

    fn boot(n: u8) -> Boot {
        Boot::from_bytes([n; 16])
    }

    #[test]
    fn a_cache_reads_back_as_written() {
        for boot in [None, Some(boot(0)), Some(boot(u8::MAX))] {
            let entries = sample();
            let bytes = encode(boot, &entries);
            assert_eq!(decode(&bytes, NO_BUG), Some((boot, entries)));
            let empty = BTreeMap::new();
            let bytes = encode(boot, &empty);
            assert_eq!(decode(&bytes, NO_BUG), Some((boot, empty)));
        }
    }

    #[test]
    fn a_cache_vouches_only_in_the_boot_it_was_read_in() {
        let none = NO_BUG;
        let mut cache = StatCache::new();
        cache.replace(sample(), Some(boot(7)));
        assert!(cache.read_in(Some(boot(7)), none));
        assert!(!cache.read_in(Some(boot(8)), none));
        // A system that can't tell its boot trusts nothing.
        assert!(!cache.read_in(None, none));
        // Nor does a cache read where the boot could not be told.
        cache.replace(sample(), None);
        assert!(!cache.read_in(None, none));
        assert!(!cache.read_in(Some(boot(7)), none));
        assert!(!StatCache::new().read_in(Some(boot(7)), none));
    }

    /// The bytes of the file that keeps one link at `f` and one file at `g`, read in a boot.
    /// Its times are in steps of 100 ns, the finest that Windows keeps.
    fn frozen() -> Vec<u8> {
        let mut expected = b"urd-stat".to_vec();
        expected.extend_from_slice(&[3, 0, 0, 0]);
        // The boot.
        expected.push(1);
        expected.extend_from_slice(&[6; 16]);
        expected.extend_from_slice(&[2, 0, 0, 0, 0, 0, 0, 0]);
        // `f`: a link of 2 bytes, modified 3 s 400 ns after 1970, with an id.
        expected.extend_from_slice(&[1, 0, b'f', 1]);
        expected.extend_from_slice(&[2, 0, 0, 0, 0, 0, 0, 0]);
        expected.extend_from_slice(&3_u64.to_le_bytes());
        expected.extend_from_slice(&400_u32.to_le_bytes());
        expected.push(1);
        expected.extend_from_slice(&[9; 16]);
        expected.extend_from_slice(&[5, 0, 0, 0, 0, 0, 0, 0]);
        expected.extend_from_slice(&[7; 32]);
        // One second and 100 ns before 1970: -2 s, then 999 999 900 ns.
        expected.extend_from_slice(&(-2_i64).to_le_bytes());
        expected.extend_from_slice(&999_999_900_u32.to_le_bytes());
        // The file system's clock at 4 s 500 ns.
        expected.push(1);
        expected.extend_from_slice(&4_i64.to_le_bytes());
        expected.extend_from_slice(&500_u32.to_le_bytes());
        // `g`: a file of 256 bytes, modified at 1970, with no id.
        expected.extend_from_slice(&[1, 0, b'g', 0]);
        expected.extend_from_slice(&[0, 1, 0, 0, 0, 0, 0, 0]);
        expected.extend_from_slice(&[0; 12]);
        expected.extend_from_slice(&[0; 17]);
        expected.extend_from_slice(&[0, 1, 0, 0, 0, 0, 0, 0]);
        expected.extend_from_slice(&[8; 32]);
        expected.extend_from_slice(&[10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        // No clock.
        expected.extend_from_slice(&[0; 13]);
        let checksum = Hash::of(Domain::Content, &expected);
        expected.extend_from_slice(checksum.as_bytes());
        expected
    }

    /// The entries that [`frozen`] keeps.
    fn frozen_entries() -> BTreeMap<RepoPath, Entry> {
        let mut entries = BTreeMap::new();
        entries.insert(
            RepoPath::new("f").unwrap(),
            Entry {
                link: true,
                len: 2,
                modified: at(3, 400),
                id: Some(FileId::from_bytes([9; 16])),
                content: ContentId::from_hash(Hash::from_bytes([7; 32])),
                size: 5,
                checked: UNIX_EPOCH - Duration::new(1, 100),
                clock: Some(at(4, 500)),
            },
        );
        entries.insert(
            RepoPath::new("g").unwrap(),
            Entry {
                link: false,
                len: 256,
                modified: UNIX_EPOCH,
                id: None,
                content: ContentId::from_hash(Hash::from_bytes([8; 32])),
                size: 256,
                checked: at(10, 0),
                clock: None,
            },
        );
        entries
    }

    #[test]
    fn the_layout_is_the_documented_one() {
        let entries = frozen_entries();
        assert_eq!(encode(Some(boot(6)), &entries), frozen());
        assert_eq!(decode(&frozen(), NO_BUG), Some((Some(boot(6)), entries)));
    }

    #[test]
    fn a_file_of_version_2_is_no_cache() {
        // The bytes of version 2, which kept no clock, for the same entries: version 3 less
        // the clocks, with the checksum of what is left.
        let mut old = frozen();
        old.truncate(old.len() - Hash::LEN);
        old[8] = 2;
        let f_clock = MAGIC.len() + 4 + 17 + 8 + 2 + 1 + 1 + 8 + 12 + 17 + 8 + 32 + 12;
        assert_eq!(old[f_clock], 1, "the clock of `f`");
        old.drain(f_clock..f_clock + 13);
        old.truncate(old.len() - 13);
        let checksum = Hash::of(Domain::Content, &old);
        old.extend_from_slice(checksum.as_bytes());
        assert_eq!(decode(&old, NO_BUG), None);
    }

    #[test]
    fn a_file_of_version_1_is_no_cache() {
        // The bytes of version 1, which kept no boot and no id, for one file `f`.
        let mut old = b"urd-stat".to_vec();
        old.extend_from_slice(&[1, 0, 0, 0]);
        old.extend_from_slice(&[1, 0, 0, 0, 0, 0, 0, 0]);
        old.extend_from_slice(&[1, 0, b'f', 0]);
        old.extend_from_slice(&[2, 0, 0, 0, 0, 0, 0, 0]);
        old.extend_from_slice(&[3, 0, 0, 0, 0, 0, 0, 0, 4, 0, 0, 0]);
        old.extend_from_slice(&[2, 0, 0, 0, 0, 0, 0, 0]);
        old.extend_from_slice(&[7; 32]);
        old.extend_from_slice(&[10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        let checksum = Hash::of(Domain::Content, &old);
        old.extend_from_slice(checksum.as_bytes());
        assert_eq!(decode(&old, NO_BUG), None);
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
        let bytes = encode(Some(boot(3)), &sample());
        for len in 0..bytes.len() {
            assert_eq!(decode(&bytes[..len], NO_BUG), None, "cut at {len}");
        }
    }

    #[test]
    fn a_file_with_any_byte_changed_is_no_cache() {
        let bytes = encode(Some(boot(3)), &sample());
        for at in 0..bytes.len() {
            let mut damaged = bytes.clone();
            damaged[at] ^= 0x10;
            assert_eq!(decode(&damaged, NO_BUG), None, "byte {at}");
        }
    }

    /// `bytes` with the byte at `at` set to `value`, and a checksum that matches.
    fn changed(mut bytes: Vec<u8>, at: usize, value: u8) -> Vec<u8> {
        bytes[at] = value;
        let body = bytes.len() - Hash::LEN;
        let checksum = Hash::of(Domain::Content, &bytes[..body]);
        bytes[body..].copy_from_slice(checksum.as_bytes());
        bytes
    }

    #[test]
    fn a_file_of_another_version_or_kind_is_no_cache() {
        let none = NO_BUG;
        for version in [0, 1, 2, 4] {
            let other = changed(frozen(), 8, version);
            assert_eq!(decode(&other, none), None, "version {version}");
        }
        // The clock is there or not, and none is all zeros.
        let clock = MAGIC.len() + 4 + 17 + 8 + 2 + 1 + 1 + 8 + 12 + 17 + 8 + 32 + 12;
        assert_eq!(frozen()[clock], 1, "the clock of `f`");
        assert_eq!(decode(&changed(frozen(), clock, 2), none), None);
        let no_clock_but_a_time = changed(frozen(), clock, 0);
        assert_eq!(decode(&no_clock_but_a_time, none), None);
        // The boot is there or not, and none is all zeros.
        let odd_boot = changed(frozen(), 12, 2);
        assert_eq!(decode(&odd_boot, none), None);
        let no_boot_but_bytes = changed(frozen(), 12, 0);
        assert_eq!(decode(&no_boot_but_bytes, none), None);
        // So is the id of the first entry, `f`.
        let id = MAGIC.len() + 4 + 17 + 8 + 2 + 1 + 1 + 8 + 12;
        assert_eq!(frozen()[id..=id + 16], [[1].as_slice(), &[9; 16]].concat());
        assert_eq!(decode(&changed(frozen(), id, 0), none), None);
        assert_eq!(decode(&changed(frozen(), id, 2), none), None);
        assert_eq!(decode(b"", none), None);
        assert_eq!(decode(&[0; 100], none), None);
        let mut longer = frozen();
        longer.push(0);
        assert_eq!(decode(&longer, none), None);
    }

    #[test]
    fn entries_out_of_order_are_no_cache() {
        // Two entries, written by hand in the wrong order, with a good checksum.
        let one: BTreeMap<_, _> = [(RepoPath::new("b").unwrap(), entry(1))].into();
        let two: BTreeMap<_, _> = [(RepoPath::new("a").unwrap(), entry(2))].into();
        let (one, two) = (encode(None, &one), encode(None, &two));
        let header = MAGIC.len() + 4 + 17;
        let mut bytes = one[..header].to_vec();
        bytes.extend_from_slice(&2_u64.to_le_bytes());
        bytes.extend_from_slice(&one[header + 8..one.len() - Hash::LEN]);
        bytes.extend_from_slice(&two[header + 8..two.len() - Hash::LEN]);
        let checksum = Hash::of(Domain::Content, &bytes);
        bytes.extend_from_slice(checksum.as_bytes());
        assert_eq!(decode(&bytes, NO_BUG), None);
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
            id: entry.id,
        }
    }

    const SETTLE: Duration = Duration::from_secs(120);

    /// An entry of a file without an id, modified at second 1000, checked at second
    /// `checked`.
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
        let none = NO_BUG;
        assert!(entry.vouches_for(&seen(&entry, Duration::ZERO), dir, SETTLE, none));
        // 100 ns: the finest step of a file's time that Windows keeps.
        let later = seen(&entry, Duration::from_nanos(100));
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
        let none = NO_BUG;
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
        // About the year 19,400: far, and still a time that Windows can hold (it stops
        // near the year 30,800).
        let far = UNIX_EPOCH + Duration::from_secs(1 << 39);
        let mut odd = checked_at(5000);
        odd.modified = far;
        let now = seen(&odd, Duration::ZERO);
        assert!(!odd.vouches_for(&now, dir, Duration::MAX, none));
    }

    /// A cache of `entries`, read in the boot `n`.
    fn cache(n: u8, entries: &[(&str, Entry)]) -> StatCache {
        let mut cache = StatCache::new();
        let entries = entries
            .iter()
            .map(|(path, entry)| (RepoPath::new(*path).unwrap(), *entry))
            .collect();
        cache.replace(entries, Some(boot(n)));
        cache
    }

    #[test]
    fn a_cache_gains_by_a_settled_entry_a_path_gone_or_another_boot() {
        let (old, settled, unsettled) = (checked_at(2000), checked_at(3000), checked_at(1100));
        let before = cache(1, &[("a", old), ("b", old)]);
        // The same: nothing gained.
        assert!(!before.gains_over(&before, SETTLE));
        // An entry read again, or a new one, whose file has not settled: the next status
        // reads that file again anyway.
        let changed = cache(1, &[("a", unsettled), ("b", old)]);
        assert!(!changed.gains_over(&before, SETTLE));
        let added = cache(1, &[("a", old), ("ab", unsettled), ("b", old)]);
        assert!(!added.gains_over(&before, SETTLE));
        // An entry whose file has settled since it was last checked, new or read again.
        let changed = cache(1, &[("a", settled), ("b", old)]);
        assert!(changed.gains_over(&before, SETTLE));
        let added = cache(1, &[("a", old), ("b", old), ("c", settled)]);
        assert!(added.gains_over(&before, SETTLE));
        // A path gone.
        let gone = cache(1, &[("b", old)]);
        assert!(gone.gains_over(&before, SETTLE));
        let gone = cache(1, &[("a", old)]);
        assert!(gone.gains_over(&before, SETTLE));
        // Another boot, or one that can't be told.
        let other = cache(2, &[("a", old), ("b", old)]);
        assert!(other.gains_over(&before, SETTLE));
        let mut unknown = before.clone();
        unknown.boot = None;
        assert!(unknown.gains_over(&before, SETTLE));
        // From an empty cache, in the same boot: only settled entries gain.
        let empty = cache(1, &[]);
        assert!(!cache(1, &[("a", unsettled)]).gains_over(&empty, SETTLE));
        assert!(cache(1, &[("a", settled)]).gains_over(&empty, SETTLE));
    }

    /// An entry of a file without an id, modified at second 1000, checked at second 1001,
    /// long before it settles, that recorded the file system's clock at second `clock`.
    fn clocked_at(clock: u64) -> Entry {
        Entry {
            clock: Some(at(clock, 0)),
            ..checked_at(1001)
        }
    }

    #[test]
    fn an_entry_vouches_before_it_settles_once_the_clock_had_passed_its_time() {
        let none = NO_BUG;
        let dir = Some(at(900, 0));
        let now = seen(&checked_at(1001), Duration::ZERO);
        assert!(
            !checked_at(1001).vouches_for(&now, dir, SETTLE, none),
            "no clock"
        );
        // The clock strictly after the file's time.
        assert!(clocked_at(1001).vouches_for(&now, dir, SETTLE, none));
        // At the same time: the tick of a change after the reading.
        let tie = clocked_at(1000);
        assert!(!tie.vouches_for(&now, dir, SETTLE, none));
        #[cfg(feature = "bugs")]
        assert!(tie.vouches_for(&now, dir, SETTLE, crate::Bug::TrustClockTie));
        // Before it, a clock that lags: nothing.
        assert!(!clocked_at(999).vouches_for(&now, dir, SETTLE, none));
        // The rest of the rule holds as before: a later time, another length.
        let later = seen(&clocked_at(1001), Duration::from_secs(1));
        assert!(!clocked_at(2000).vouches_for(&later, dir, SETTLE, none));
        let longer = Stat {
            len: now.len + 1,
            ..now
        };
        assert!(!clocked_at(2000).vouches_for(&longer, dir, SETTLE, none));
    }

    #[test]
    fn without_ids_the_directory_must_be_older_than_the_clock_or_settled() {
        let none = NO_BUG;
        let now = seen(&checked_at(1001), Duration::ZERO);
        let entry = clocked_at(1005);
        // The directory's entries changed before the clock was read: none since.
        assert!(entry.vouches_for(&now, Some(at(1004, 0)), SETTLE, none));
        // In the clock's tick or after: maybe after the reading.
        for dir in [at(1005, 0), at(1006, 0)] {
            assert!(!entry.vouches_for(&now, Some(dir), SETTLE, none), "{dir:?}");
        }
        #[cfg(feature = "bugs")]
        {
            use crate::Bug::{IgnoreDirectoryClock, TrustClockTie};
            assert!(entry.vouches_for(&now, Some(at(1005, 0)), SETTLE, TrustClockTie));
            assert!(entry.vouches_for(&now, Some(at(1006, 0)), SETTLE, IgnoreDirectoryClock));
        }
        // A directory whose time is unknown vouches for nothing.
        assert!(!entry.vouches_for(&now, None, SETTLE, none));
        // A file that settled in a directory that did not, as before: the directory's time
        // against the clock.
        let settled = Entry {
            clock: Some(at(5000, 0)),
            ..checked_at(2000)
        };
        let now = seen(&settled, Duration::ZERO);
        assert!(settled.vouches_for(&now, Some(at(4999, 0)), SETTLE, none));
        assert!(!settled.vouches_for(&now, Some(at(5000, 0)), SETTLE, none));
        // With ids, the directory is not looked at.
        let id = Some(FileId::from_bytes([1; 16]));
        let with_id = Entry { id, ..entry };
        let now = Stat { id, ..now };
        let now = Stat {
            modified: with_id.modified,
            ..now
        };
        assert!(with_id.vouches_for(&now, Some(at(9000, 0)), SETTLE, none));
    }

    #[test]
    fn a_cache_gains_by_an_entry_that_the_clock_vouches_for() {
        let old = checked_at(2000);
        let before = cache(1, &[("a", old)]);
        // Read again before it settled: the clock vouches for it, or not.
        assert!(cache(1, &[("a", clocked_at(1001))]).gains_over(&before, SETTLE));
        assert!(!cache(1, &[("a", clocked_at(1000))]).gains_over(&before, SETTLE));
        assert!(!cache(1, &[("a", checked_at(1001))]).gains_over(&before, SETTLE));
        // New.
        let added = cache(1, &[("a", old), ("b", clocked_at(1001))]);
        assert!(added.gains_over(&before, SETTLE));
        // The same entry, the clock and all: nothing gained.
        let kept = cache(1, &[("a", clocked_at(1001))]);
        assert!(!kept.gains_over(&kept, SETTLE));
    }

    #[test]
    fn an_entry_with_an_id_vouches_only_for_that_file_whatever_its_directory() {
        let none = NO_BUG;
        let id = |n| Some(FileId::from_bytes([n; 16]));
        let entry = Entry {
            id: id(1),
            ..checked_at(1120)
        };
        let now = seen(&entry, Duration::ZERO);
        // The same file: the directory's time is not looked at.
        assert!(entry.vouches_for(&now, Some(at(5000, 0)), SETTLE, none));
        assert!(entry.vouches_for(&now, None, SETTLE, none));
        // Still settled after its own time only.
        let unsettled = Entry {
            id: id(1),
            ..checked_at(1119)
        };
        assert!(!unsettled.vouches_for(&now, Some(at(0, 0)), SETTLE, none));
        // Another file, or one whose id can't be told now, is read.
        let dir = Some(at(0, 0));
        for other in [id(2), None] {
            let found = Stat { id: other, ..now };
            assert!(!entry.vouches_for(&found, dir, SETTLE, none), "{other:?}");
        }
        // An entry without an id never vouches for a file that has one.
        let found = Stat { id: id(1), ..now };
        assert!(!checked_at(1120).vouches_for(&found, dir, SETTLE, none));
    }
}
