//! The stat cache: what each file looked like when it was last read, and what it held, kept
//! by directory.
//!
//! See the [crate documentation](crate) for the rule of trust and why it is enough. This
//! module keeps the entries, applies the rule, and keeps the cache in a file.
//!
//! # By directory, as bytes
//!
//! A status walks the working copy one directory at a time, each listed sorted by name. So
//! the cache is kept the same way: a **block** per directory, its path, then its entries
//! sorted by name, each block in the bytes the file keeps. A loaded cache is the file's bytes
//! and an index of its blocks, sorted by path: a status finds a directory's block once, by
//! its path, then walks it beside the directory's listing, and nothing is made per entry.
//! The load checks that every block and entry is one this version writes, in order, without
//! decoding them; an entry is decoded when a status walks its block, and one whose times
//! this system can't hold (written on another) vouches for nothing.
//! The status writes the new cache as it goes, a block per directory, and copies a block as
//! its bytes where every entry is the old one.
//!
//! A block may also record that its directory was **level** with the base: the base's
//! [`Token`] for the directory, the token of each of its subdirectories, and the kind each
//! file has in the base (see "The rule of trust" in the crate documentation).
//!
//! # The file
//!
//! A cache is a shortcut, never a source of truth, so its file is all or nothing: it
//! carries a version and a checksum of all its bytes, and a file that is missing, cut
//! short, damaged or of another version loads as an empty cache. Only a disk error is an
//! error. A save writes a new file beside it and renames it over it, and syncs nothing (see
//! "The cache file" in the crate documentation for why that is enough).
//!
//! The layout is private to this crate and may change at any version; nothing else reads
//! it. A file of another version, older ones included, is an empty cache. Version 4, all
//! numbers little-endian, where a *time* is seconds `i64` and nanoseconds `u32` from the
//! Unix epoch, *maybe N* is `u8` 0 then N zero bytes for none, or `u8` 1 then the N bytes,
//! and *maybe time* the same around a time:
//!
//! | Part | Bytes |
//! |---|---|
//! | magic | `urd-stat` (8) |
//! | version | `u32` |
//! | boot in which the entries were read | maybe 16 |
//! | number of blocks | `u32` |
//! | each block, in the order of their directories' paths | see below |
//! | checksum | the BLAKE3 hash of every byte before it (32) |
//!
//! A block:
//!
//! | Part | Bytes |
//! |---|---|
//! | path length | `u16` |
//! | path of the directory | UTF-8, `/` between names; empty for the root |
//! | the token of the base it was level with | maybe 32 |
//! | number of entries | `u32` |
//! | each entry, in the order of names | name length `u8`, name (UTF-8), kind `u8`, then as the kind says |
//!
//! An entry of kind 0 (a file) or 1 (a link): length `u64`, modified (time), file id
//! (maybe 16), size `u64`, content id (32), checked (time), the file system's clock (maybe
//! time), and its kind in the base `u8` (0: none, in a block with no token; 1: regular, 2:
//! executable, 3: link; a link for a link, and for a file any of the three, a link where
//! the system makes no links). An entry of kind 2, only in a block with a token: a
//! subdirectory of the base, and its token (32).
//!
//! Version 3 kept one list of entries by whole path, with no block and no token.

use std::cmp::Ordering;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use urd_env::{Boot, EntryKind, Env, File, FileId, Fs, Metadata, OpenOptions};
use urd_types::changeset::FileKind;
use urd_types::hash::{Domain, Hash};
use urd_types::id::ContentId;
use urd_types::path::{MAX_NAME_LEN, RepoPath};

use crate::base::Token;
use crate::{NO_BUG, Planted};

/// What each file of a working copy looked like when it was last read, and what it held:
/// the shortcut that lets a status skip reading the files that did not change, and listing
/// the base where nothing changed.
///
/// A status uses it and brings it up to date; [`StatCache::load`] and [`StatCache::save`]
/// keep it in a file between statuses.
#[derive(Clone, Default)]
pub struct StatCache {
    /// The blocks, each in the layout of the file, in any order; and, for a cache loaded
    /// from a file, the rest of the file around them.
    bytes: Vec<u8>,
    /// Where each block is in `bytes`, in the order of their directories' paths.
    blocks: Vec<Block>,
    /// The boot of the machine in which the entries were read; `None` if the system could
    /// not tell it.
    boot: Option<Boot>,
    /// The files and links it describes.
    files: usize,
    /// Whether the status that made it gained something worth a save.
    worth_saving: bool,
}

/// Where a block is, in the bytes of a cache.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Block {
    /// Its first byte: the length of its path.
    start: usize,
    /// The length of its path.
    path_len: usize,
    /// Its first entry.
    entries: usize,
    /// Just past its last byte.
    end: usize,
    /// Its entries.
    count: u32,
    /// Its entries that describe a file or a link.
    files: u32,
    /// The token of the base its directory was level with.
    token: Option<Token>,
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

/// An entry of a block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Record {
    /// A file or a link, and, in a block with a token, its kind in the base.
    File {
        entry: Entry,
        base: Option<FileKind>,
    },
    /// A subdirectory of the base, in a block with a token, and its token.
    Dir(Token),
    /// A file or a link whose times this system can't hold, as a file written on another
    /// system may have: it vouches for nothing, and its directory is not level.
    Unreadable,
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
    pub(crate) fn trustworthy(&self, settle: Duration) -> bool {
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
        self.files
    }

    /// Whether it describes no file.
    pub fn is_empty(&self) -> bool {
        self.files == 0
    }

    /// Whether it describes the file at `path`.
    pub fn contains(&self, path: &RepoPath) -> bool {
        let Some(block) = self.block(path.parent().as_ref()) else {
            return false;
        };
        let name = path.name().as_bytes();
        self.entries(&block)
            .any(|(found, record)| found == name && matches!(record, Record::File { .. }))
    }

    /// The boot of the machine in which its entries were read, if the system could tell it.
    pub fn boot(&self) -> Option<Boot> {
        self.boot
    }

    /// Whether the status that brought it up to date gained something by it worth the cost
    /// of a save: it was read in another boot; a file it described is gone from it; it has
    /// an entry new or changed that may vouch for its file next time, as its file had
    /// settled when it was read (see [`Options::settle`](crate::Options::settle)) or the
    /// file system's clock had passed its time and a sync made it durable; or it records a
    /// directory level with another token of the base than before (see the rule of trust in
    /// the [crate documentation](crate)).
    ///
    /// Any other change gains nothing: an entry of a file that had not settled, as the next
    /// status reads that file again whatever the cache holds; a token lost. Not saving can
    /// only make a later status read more, never trust what it should not: the file keeps
    /// what it had, each entry and token of which was true when it was found.
    ///
    /// A cache that a status has not brought up to date, loaded or new, gains nothing.
    pub fn worth_saving(&self) -> bool {
        self.worth_saving
    }

    /// Whether its entries may vouch for anything in the boot `now` (`None`: the system
    /// can't tell it): only if they were read in that same boot. Rule 1 of the rule of trust
    /// in the crate documentation.
    pub(crate) fn read_in(&self, now: Option<Boot>, bug: Planted) -> bool {
        now.is_some() && now == self.boot || planted!(bug, TrustOtherBoot)
    }

    /// The block of the directory `dir` (`None`: the root), if it has one.
    pub(crate) fn block(&self, dir: Option<&RepoPath>) -> Option<Block> {
        let path = dir.map_or(&b""[..], |dir| dir.as_str().as_bytes());
        let at = self
            .blocks
            .binary_search_by(|block| path_order(self.path(block), path))
            .ok()?;
        self.blocks.get(at).copied()
    }

    /// The path of `block`, as bytes: empty for the root.
    fn path(&self, block: &Block) -> &[u8] {
        let start = block.start + 2;
        self.bytes
            .get(start..start + block.path_len)
            .unwrap_or_default()
    }

    /// The bytes of `block`, whole.
    fn block_bytes(&self, block: &Block) -> &[u8] {
        self.bytes.get(block.start..block.end).unwrap_or_default()
    }

    /// The token `block` records.
    pub(crate) fn token(block: &Block) -> Option<Token> {
        block.token
    }

    /// The entries of `block`, in the order of names: each name, as bytes, and what it
    /// records.
    pub(crate) fn entries(&self, block: &Block) -> Entries<'_> {
        Entries {
            bytes: self.bytes.get(block.entries..block.end).unwrap_or_default(),
            left: block.count,
            token: block.token.is_some(),
        }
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
        Ok(bytes
            .and_then(|bytes| decode(bytes, bug))
            .unwrap_or_default())
    }

    /// Keeps the cache in the file at `path`: its bytes are written to a file beside it,
    /// named after it with `.tmp` added, which is then renamed over it. Nothing is synced: a
    /// crash of the process leaves the old file or the new one, and after a power cut the
    /// file, whatever it holds, is of another boot, and vouches for nothing (see "The cache
    /// file" in the [crate documentation](crate)). The directory of `path` must exist.
    ///
    /// # Errors
    ///
    /// If `path` names no file, or the disk fails. After an error, the file may be the old
    /// one or the new one.
    pub async fn save<E: Env>(&self, env: &E, path: &Path) -> io::Result<()> {
        let bytes = self.encode();
        let temp = save_path(path)?;
        let (fs, path) = (env.fs().clone(), path.to_path_buf());
        env.blocking(move || {
            let options = OpenOptions {
                truncate: true,
                ..OpenOptions::create()
            };
            let file = fs.open(&temp, &options)?;
            file.write_all_at(&bytes, 0)?;
            drop(file);
            fs.rename(&temp, &path)
        })
        .await
    }

    /// The bytes of the file that keeps this cache.
    fn encode(&self) -> Vec<u8> {
        let body: usize = self
            .blocks
            .iter()
            .map(|block| block.end - block.start)
            .sum();
        let mut out = Vec::with_capacity(HEADER_LEN + body + Hash::LEN);
        out.extend_from_slice(&MAGIC);
        out.extend_from_slice(&VERSION.to_le_bytes());
        push_maybe(&mut out, self.boot.map(Boot::to_bytes));
        let count = u32::try_from(self.blocks.len()).unwrap_or(u32::MAX);
        out.extend_from_slice(&count.to_le_bytes());
        for block in self.blocks.iter().take(count as usize) {
            out.extend_from_slice(self.block_bytes(block));
        }
        let checksum = Hash::of(Domain::Content, &out);
        out.extend_from_slice(checksum.as_bytes());
        out
    }

    /// How many bytes it holds: about what a status that brings it up to date writes.
    pub(crate) fn size(&self) -> usize {
        self.bytes.len()
    }

    /// Takes the file system's clock `time` from every entry that recorded it, as the sync
    /// that would have made it true failed.
    pub(crate) fn drop_clock(&mut self, time: SystemTime) {
        let Some(time) = time_parts(time) else {
            return;
        };
        let mut recorded = vec![1];
        push_time(&mut recorded, time);
        // Where the clock of each entry that recorded it is.
        let mut found = Vec::new();
        for block in &self.blocks {
            let mut at = block.entries;
            for _ in 0..block.count {
                let Some(&len) = self.bytes.get(at) else {
                    break;
                };
                let kind_at = at + 1 + usize::from(len);
                if self.bytes.get(kind_at) == Some(&DIR) {
                    at = kind_at + 1 + Token::LEN;
                    continue;
                }
                let clock = kind_at + 1 + CLOCK_AT;
                if self.bytes.get(clock..clock + recorded.len()) == Some(&recorded[..]) {
                    found.push(clock);
                }
                at = kind_at + 1 + FILE_LEN;
            }
        }
        for clock in found {
            if let Some(slot) = self.bytes.get_mut(clock..clock + recorded.len()) {
                slot.fill(0);
            }
        }
    }

    /// Records whether the status that made this cache gained something worth a save.
    pub(crate) fn set_worth_saving(&mut self, worth: bool) {
        self.worth_saving = worth;
    }
}

impl PartialEq for StatCache {
    /// The same boot, and the same blocks, byte for byte: what a status would find in each.
    fn eq(&self, other: &Self) -> bool {
        self.boot == other.boot
            && self.blocks.len() == other.blocks.len()
            && self
                .blocks
                .iter()
                .zip(&other.blocks)
                .all(|(a, b)| self.block_bytes(a) == other.block_bytes(b))
    }
}

impl Eq for StatCache {}

impl fmt::Debug for StatCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StatCache")
            .field("boot", &self.boot)
            .field("blocks", &self.blocks.len())
            .field("files", &self.files)
            .finish_non_exhaustive()
    }
}

/// The entries of a block, in the order of names.
#[derive(Clone)]
pub(crate) struct Entries<'a> {
    bytes: &'a [u8],
    left: u32,
    /// Whether the block has a token: then its files have a kind in the base.
    token: bool,
}

impl<'a> Iterator for Entries<'a> {
    type Item = (&'a [u8], Record);

    fn next(&mut self) -> Option<Self::Item> {
        if self.left == 0 {
            return None;
        }
        let mut reader = Reader { bytes: self.bytes };
        let Some(found) = reader.record(self.token) else {
            // Checked when loaded: never, but for a cache damaged in memory.
            self.left = 0;
            return None;
        };
        self.bytes = reader.bytes;
        self.left -= 1;
        Some(found)
    }
}

impl Entries<'_> {
    /// The entry named `name`, if the block has one: the entries before it are passed over,
    /// so the names asked for must come in order.
    pub(crate) fn seek(&mut self, name: &[u8]) -> Option<Record> {
        loop {
            let mut ahead = self.clone();
            let (found, record) = ahead.next()?;
            match found.cmp(name) {
                Ordering::Less => *self = ahead,
                Ordering::Equal => {
                    *self = ahead;
                    return Some(record);
                }
                Ordering::Greater => return None,
            }
        }
    }
}

/// The order of the paths of directories, as bytes: the order of [`RepoPath`], with the
/// root, empty, first.
fn path_order(a: &[u8], b: &[u8]) -> Ordering {
    let key = |byte: u8| if byte == b'/' { 0 } else { byte };
    match a.iter().zip(b).position(|(x, y)| x != y) {
        Some(at) => key(a[at]).cmp(&key(b[at])),
        None => a.len().cmp(&b.len()),
    }
}

/// An entry to write in a block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Item<'n> {
    /// A file or a link: its name, its entry, and, where the block has a token, its kind in
    /// the base.
    File {
        name: &'n str,
        entry: Entry,
        base: Option<FileKind>,
    },
    /// A subdirectory of the base, where the block has a token: its name and its token.
    Dir { name: &'n str, token: Token },
}

/// The blocks of a new cache, written as a status goes.
pub(crate) struct Writer {
    bytes: Vec<u8>,
    blocks: Vec<Block>,
}

impl Writer {
    /// A writer that expects about `capacity` bytes.
    pub(crate) fn with_capacity(capacity: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(capacity),
            blocks: Vec::new(),
        }
    }

    /// Writes `block` of `from` again, as its bytes.
    pub(crate) fn copy(&mut self, from: &StatCache, block: &Block) {
        let start = self.bytes.len();
        self.bytes.extend_from_slice(from.block_bytes(block));
        self.blocks.push(Block {
            start,
            entries: start + (block.entries - block.start),
            end: self.bytes.len(),
            ..*block
        });
    }

    /// Writes the block of the directory `dir` (`None`: the root), level with the base of
    /// `token` if any, with `items`, sorted by name. A file whose times can't be written
    /// (more than 2^63 seconds from 1970) is left out, and will be read again; so then is
    /// the token, as the block would not hold every file of the base. A clock that can't be
    /// written is left out: the file waits to settle. A block of no entry and no token is
    /// not written.
    pub(crate) fn write(
        &mut self,
        dir: Option<&RepoPath>,
        token: Option<Token>,
        items: &[Item<'_>],
    ) {
        let complete = items.iter().all(|item| match item {
            Item::File { entry, .. } => {
                time_parts(entry.modified).is_some() && time_parts(entry.checked).is_some()
            }
            Item::Dir { .. } => true,
        });
        let token = token.filter(|_| complete);
        let path = dir.map_or("", RepoPath::as_str);
        let Ok(path_len) = u16::try_from(path.len()) else {
            return;
        };
        let start = self.bytes.len();
        self.bytes.extend_from_slice(&path_len.to_le_bytes());
        self.bytes.extend_from_slice(path.as_bytes());
        push_maybe(&mut self.bytes, token.map(Token::to_bytes));
        let count_at = self.bytes.len();
        self.bytes.extend_from_slice(&[0; 4]);
        let entries = self.bytes.len();
        let (mut count, mut files) = (0_u32, 0_u32);
        for item in items {
            let written = match *item {
                Item::File { name, entry, base } => {
                    let base = if token.is_some() { base } else { None };
                    let written = push_file(&mut self.bytes, name, &entry, base);
                    files += u32::from(written);
                    written
                }
                Item::Dir { name, token: below } => {
                    token.is_some() && push_dir(&mut self.bytes, name, below)
                }
            };
            count += u32::from(written);
        }
        if count == 0 && token.is_none() {
            self.bytes.truncate(start);
            return;
        }
        self.bytes[count_at..entries].copy_from_slice(&count.to_le_bytes());
        self.blocks.push(Block {
            start,
            path_len: path.len(),
            entries,
            end: self.bytes.len(),
            count,
            files,
            token,
        });
    }

    /// The cache of the blocks written, read in `boot`.
    pub(crate) fn finish(self, boot: Option<Boot>) -> StatCache {
        let Self { bytes, mut blocks } = self;
        let path = |block: &Block| {
            let start = block.start + 2;
            bytes.get(start..start + block.path_len).unwrap_or_default()
        };
        blocks.sort_by(|a, b| path_order(path(a), path(b)));
        // A directory is written once; were it twice, the first stays.
        blocks.dedup_by(|later, kept| path(later) == path(kept));
        let files = blocks.iter().map(|block| block.files as usize).sum();
        StatCache {
            bytes,
            blocks,
            boot,
            files,
            worth_saving: false,
        }
    }
}

/// Whether `new`, which a status made from `old`, gains something over it worth a save:
/// see [`StatCache::worth_saving`]. One pass over the two, in the order of their blocks; a
/// block whose bytes are the old one's gains nothing.
pub(crate) fn gains_over(new: &StatCache, old: &StatCache, settle: Duration) -> bool {
    if new.boot != old.boot {
        return true;
    }
    let (mut now, mut was) = (new.blocks.iter().peekable(), old.blocks.iter().peekable());
    loop {
        let order = match (now.peek(), was.peek()) {
            (None, None) => return false,
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (Some(a), Some(b)) => path_order(new.path(a), old.path(b)),
        };
        match order {
            // A new block: a token, or an entry that may vouch.
            Ordering::Less => {
                let Some(block) = now.next() else {
                    return false;
                };
                let token = block.token.is_some();
                if token
                    || new
                        .entries(block)
                        .any(|(_, record)| may_vouch(&record, settle))
                {
                    return true;
                }
            }
            // A block gone: its files are gone.
            Ordering::Greater => {
                if was.next().is_some_and(|block| block.files > 0) {
                    return true;
                }
            }
            Ordering::Equal => {
                let (Some(a), Some(b)) = (now.next(), was.next()) else {
                    return false;
                };
                if new.block_bytes(a) == old.block_bytes(b) {
                    continue;
                }
                let token = a.token.is_some() && a.token != b.token;
                if token || entries_gain(new.entries(a), old.entries(b), settle) {
                    return true;
                }
            }
        }
    }
}

/// The files and links of `entries` that this system can read: each name, and its entry.
fn files(entries: Entries<'_>) -> impl Iterator<Item = (&[u8], Entry)> {
    entries.filter_map(|(name, record)| match record {
        Record::File { entry, .. } => Some((name, entry)),
        Record::Dir(_) | Record::Unreadable => None,
    })
}

/// Whether `record` describes a file that may be trusted next time.
fn may_vouch(record: &Record, settle: Duration) -> bool {
    matches!(record, Record::File { entry, .. } if entry.trustworthy(settle))
}

/// Whether the entries `now` of a block gain over the entries `was` of the same directory:
/// a file gone, or an entry new or changed that may vouch for its file next time.
fn entries_gain(now: Entries<'_>, was: Entries<'_>, settle: Duration) -> bool {
    let (mut now, was) = (files(now).peekable(), files(was));
    for (name, old) in was {
        // The entries before this name are new.
        while let Some((_, new)) = now.next_if(|(new_name, _)| *new_name < name) {
            if new.trustworthy(settle) {
                return true;
            }
        }
        match now.next_if(|(new_name, _)| *new_name == name) {
            // Gone.
            None => return true,
            Some((_, new)) if new != old && new.trustworthy(settle) => return true,
            Some(_) => {}
        }
    }
    now.any(|(_, new)| new.trustworthy(settle))
}

/// The temporary file of a save to `path`.
fn save_path(path: &Path) -> io::Result<PathBuf> {
    let Some(name) = path.file_name() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a stat cache is kept in a file, and this path names none",
        ));
    };
    let mut temp = name.to_os_string();
    temp.push(".tmp");
    Ok(path.with_file_name(temp))
}

/// The bytes of the file at `path`, or `None` if there is no such file.
fn read_whole<F: Fs>(fs: &F, path: &Path) -> io::Result<Option<Vec<u8>>> {
    let file = match fs.open(path, &OpenOptions::read_only()) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    // The length now, and a byte more: a file that grew meanwhile is read to its end.
    let len = usize::try_from(file.len()?).unwrap_or(0);
    let mut bytes = vec![0; len.saturating_add(1).max(64 << 10)];
    let mut filled = 0;
    loop {
        if filled == bytes.len() {
            bytes.resize(bytes.len() * 2, 0);
        }
        match file.read_at(&mut bytes[filled..], filled as u64) {
            Ok(0) => {
                bytes.truncate(filled);
                return Ok(Some(bytes));
            }
            Ok(n) => filled += n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

const MAGIC: [u8; 8] = *b"urd-stat";
const VERSION: u32 = 4;

/// The bytes before the first block: magic, version, boot, number of blocks.
const HEADER_LEN: usize = 8 + 4 + 17 + 4;

/// The kinds of an entry.
const FILE: u8 = 0;
const LINK: u8 = 1;
const DIR: u8 = 2;

/// The bytes of an entry of a file or a link after its kind: length, modified, id, size,
/// content, checked, clock, kind in the base.
const FILE_LEN: usize = 8 + 12 + 17 + 8 + 32 + 12 + 13 + 1;

/// Where the clock of an entry of a file is, after its kind.
const CLOCK_AT: usize = 8 + 12 + 17 + 8 + 32 + 12;

impl Token {
    /// The length of a token.
    const LEN: usize = 32;
}

/// Writes the entry of the file or link `name`, as `entry` says, and its kind in the base:
/// whether it could, as its times fit.
fn push_file(out: &mut Vec<u8>, name: &str, entry: &Entry, base: Option<FileKind>) -> bool {
    let (Some(modified), Some(checked), Ok(name_len)) = (
        time_parts(entry.modified),
        time_parts(entry.checked),
        u8::try_from(name.len()),
    ) else {
        return false;
    };
    out.push(name_len);
    out.extend_from_slice(name.as_bytes());
    out.push(if entry.link { LINK } else { FILE });
    out.extend_from_slice(&entry.len.to_le_bytes());
    push_time(out, modified);
    push_maybe(out, entry.id.map(FileId::to_bytes));
    out.extend_from_slice(&entry.size.to_le_bytes());
    out.extend_from_slice(entry.content.hash().as_bytes());
    push_time(out, checked);
    match entry.clock.and_then(time_parts) {
        Some(clock) => {
            out.push(1);
            push_time(out, clock);
        }
        None => out.extend_from_slice(&[0; 13]),
    }
    out.push(match base {
        None => 0,
        Some(FileKind::Regular) => 1,
        Some(FileKind::Executable) => 2,
        Some(FileKind::Symlink) => 3,
    });
    true
}

/// Writes the entry of the subdirectory `name` of the base, and its token.
fn push_dir(out: &mut Vec<u8>, name: &str, token: Token) -> bool {
    let Ok(name_len) = u8::try_from(name.len()) else {
        return false;
    };
    out.push(name_len);
    out.extend_from_slice(name.as_bytes());
    out.push(DIR);
    out.extend_from_slice(token.as_bytes());
    true
}

fn push_time(out: &mut Vec<u8>, (secs, nanos): (i64, u32)) {
    out.extend_from_slice(&secs.to_le_bytes());
    out.extend_from_slice(&nanos.to_le_bytes());
}

/// Writes *maybe N*: a tag, then the bytes, or zeros for none.
fn push_maybe<const N: usize>(out: &mut Vec<u8>, bytes: Option<[u8; N]>) {
    out.push(u8::from(bytes.is_some()));
    out.extend_from_slice(&bytes.unwrap_or([0; N]));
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

    fn u8(&mut self) -> Option<u8> {
        let [byte] = self.array()?;
        Some(byte)
    }

    fn u16(&mut self) -> Option<u16> {
        self.array().map(u16::from_le_bytes)
    }

    fn u32(&mut self) -> Option<u32> {
        self.array().map(u32::from_le_bytes)
    }

    /// Reads *maybe N*: the bytes, or none.
    fn maybe<const N: usize>(&mut self) -> Result<Option<[u8; N]>, Damaged> {
        match (self.u8(), self.array::<N>()) {
            (Some(0), Some(bytes)) if bytes == [0; N] => Ok(None),
            (Some(1), Some(bytes)) => Ok(Some(bytes)),
            _ => Err(Damaged),
        }
    }

    /// Reads an entry of a block whose having a token is `token`, as bytes: its name and
    /// what follows it, checked to be what this version writes, but for the times a
    /// system may not hold. `None` if it is not.
    fn raw(&mut self, token: bool) -> Option<(&'a [u8], Raw<'a>)> {
        let len = self.u8()?;
        let name = self.take(usize::from(len))?;
        let raw = match self.u8()? {
            kind @ (FILE | LINK) => {
                let fields: &[u8; FILE_LEN] = self.take(FILE_LEN)?.try_into().ok()?;
                let link = kind == LINK;
                if !well_formed(fields, token, link) {
                    return None;
                }
                Raw::File { link, fields }
            }
            DIR if token => Raw::Dir(self.array()?),
            _ => return None,
        };
        Some((name, raw))
    }

    /// Reads an entry of a block whose having a token is `token`: its name and what it
    /// records. `None` if it is not one this version writes.
    fn record(&mut self, token: bool) -> Option<(&'a [u8], Record)> {
        let (name, raw) = self.raw(token)?;
        Some((name, raw.record()))
    }
}

/// An entry of a block, as its bytes.
enum Raw<'a> {
    /// A file or a link: its fields after its kind.
    File {
        link: bool,
        fields: &'a [u8; FILE_LEN],
    },
    /// A subdirectory, and its token.
    Dir([u8; 32]),
}

impl Raw<'_> {
    /// What the entry records: [`Record::Unreadable`] for a file whose times this system
    /// can't hold.
    fn record(&self) -> Record {
        match *self {
            Self::File { link, fields } => match file_entry(link, fields) {
                Some(entry) => Record::File {
                    entry,
                    base: match fields[102] {
                        1 => Some(FileKind::Regular),
                        2 => Some(FileKind::Executable),
                        3 => Some(FileKind::Symlink),
                        _ => None,
                    },
                },
                None => Record::Unreadable,
            },
            Self::Dir(token) => Record::Dir(Token::from_bytes(token)),
        }
    }
}

/// The `N` bytes of `fields` from `at`.
fn bytes_at<const N: usize>(fields: &[u8; FILE_LEN], at: usize) -> [u8; N] {
    let mut out = [0; N];
    if let Some(found) = fields.get(at..at + N) {
        out.copy_from_slice(found);
    }
    out
}

/// The time written at `at` in `fields`, if this system can hold it.
fn time_at(fields: &[u8; FILE_LEN], at: usize) -> Option<SystemTime> {
    let secs = i64::from_le_bytes(bytes_at(fields, at));
    let nanos = u32::from_le_bytes(bytes_at(fields, at + 8));
    time_from((secs, nanos))
}

/// The entry of a file or a link, a link if `link`, written as `fields`, if this system can
/// hold its times. The layout: length at 0, modified at 8, the id's tag at 20 and its bytes
/// at 21, size at 37, content at 45, checked at 77, the clock's tag at 89 and its time at
/// 90, the kind in the base at 102.
fn file_entry(link: bool, fields: &[u8; FILE_LEN]) -> Option<Entry> {
    Some(Entry {
        link,
        len: u64::from_le_bytes(bytes_at(fields, 0)),
        modified: time_at(fields, 8)?,
        id: (fields[20] == 1).then(|| FileId::from_bytes(bytes_at(fields, 21))),
        size: u64::from_le_bytes(bytes_at(fields, 37)),
        content: ContentId::from_hash(Hash::from_bytes(bytes_at(fields, 45))),
        checked: time_at(fields, 77)?,
        clock: match fields[89] {
            1 => Some(time_at(fields, 90)?),
            _ => None,
        },
    })
}

/// Whether `fields`, of a file or a link (`link`) in a block whose having a token is
/// `token`, are as this version writes them: every tag 0 with zeros or 1, nanoseconds
/// below a second, a kind in the base where the block has a token and only there, the kind
/// of a link for a link, and any kind for a file: a link's where the system makes no links
/// ([`Options::without_links`](crate::Options::without_links)). Whether this system can
/// hold the times is not looked at.
fn well_formed(fields: &[u8; FILE_LEN], token: bool, link: bool) -> bool {
    let nanos = |at: usize| u32::from_le_bytes(bytes_at(fields, at + 8)) < 1_000_000_000;
    let zeros = |from: usize, to: usize| {
        fields
            .get(from..to)
            .is_some_and(|z| z.iter().all(|&b| b == 0))
    };
    let id = match fields[20] {
        0 => zeros(21, 37),
        1 => true,
        _ => false,
    };
    let clock = match fields[89] {
        0 => zeros(90, 102),
        1 => nanos(90),
        _ => false,
    };
    let base = matches!(
        (fields[102], token, link),
        (0, false, _) | (1..=3, true, false) | (3, true, true)
    );
    nanos(8) && nanos(77) && id && clock && base
}

/// Whether `name` is the name of a file or a directory, as [`urd_types::path::Name`] says,
/// without making one.
fn valid_name(name: &[u8]) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME_LEN
        && !name.contains(&b'/')
        && !name.contains(&0)
        && name != b"."
        && name != b".."
        && std::str::from_utf8(name).is_ok()
}

/// The cache kept in `bytes`, or `None` if they are not a whole, undamaged file of this
/// version. With the deliberate bug that trusts a damaged file, its checksum is not checked,
/// and the blocks that decode before the damage are kept.
fn decode(mut bytes: Vec<u8>, bug: Planted) -> Option<StatCache> {
    let partial = planted!(bug, TrustDamagedCache);
    if !partial {
        let body = bytes.len().checked_sub(Hash::LEN)?;
        let (data, checksum) = bytes.split_at(body);
        if Hash::of(Domain::Content, data).as_bytes() != checksum {
            return None;
        }
        bytes.truncate(body);
    }
    let mut reader = Reader { bytes: &bytes };
    if reader.array()? != MAGIC || reader.u32()? != VERSION {
        return None;
    }
    let boot = reader.maybe().ok()?.map(Boot::from_bytes);
    let count = reader.u32()?;
    let mut blocks: Vec<Block> = Vec::new();
    for _ in 0..count {
        let start = bytes.len() - reader.bytes.len();
        let after = blocks.last().and_then(|last| {
            let from = last.start + 2;
            bytes.get(from..from + last.path_len)
        });
        match read_block(&mut reader, start, after) {
            Some(block) => blocks.push(block),
            None if partial => break,
            None => return None,
        }
    }
    if !partial && !reader.bytes.is_empty() {
        return None;
    }
    let files = blocks.iter().map(|block| block.files as usize).sum();
    Some(StatCache {
        bytes,
        blocks,
        boot,
        files,
        worth_saving: false,
    })
}

/// Reads the block that starts `start` bytes into the file, at `reader`, which must come
/// after the block of the path `after`: where it is, or `None` if it is not a block this
/// version writes, or comes out of order.
fn read_block(reader: &mut Reader<'_>, start: usize, after: Option<&[u8]>) -> Option<Block> {
    let full = reader.bytes.len();
    let path_len = usize::from(reader.u16()?);
    let path = reader.take(path_len)?;
    let valid =
        path.is_empty() || std::str::from_utf8(path).is_ok_and(|path| RepoPath::new(path).is_ok());
    if !valid || after.is_some_and(|after| path_order(after, path) != Ordering::Less) {
        return None;
    }
    let token = reader.maybe().ok()?.map(Token::from_bytes);
    let count = reader.u32()?;
    let entries = start + (full - reader.bytes.len());
    let mut files = 0;
    let mut last: Option<&[u8]> = None;
    for _ in 0..count {
        // Read as bytes, not decoded: what a status walks, it decodes then.
        let (name, raw) = reader.raw(token.is_some())?;
        if !valid_name(name) || last.is_some_and(|last| last >= name) {
            return None;
        }
        last = Some(name);
        files += u32::from(matches!(raw, Raw::File { .. }));
    }
    Some(Block {
        start,
        path_len,
        entries,
        end: start + (full - reader.bytes.len()),
        count,
        files,
        token,
    })
}

#[cfg(test)]
mod tests;
