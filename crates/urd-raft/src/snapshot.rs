//! The snapshot of a group: the whole state of the store at one entry of the log, in one
//! file, `raft/snapshot`.
//!
//! ```text
//! file    := magic ("urd-raft-snapshot", 17 bytes) ‖ layout (1) = 1
//!            ‖ revision (u64) ‖ last applied (optional log id) ‖ membership (stored)
//!            ‖ { 1 ‖ key ‖ version (u64) ‖ value } ‖ 0
//!            ‖ blake3 of every byte before (32)
//! ```
//!
//! (The encodings are those of the log, in the crate's module `codec`.) The keys come in
//! strictly increasing order.
//!
//! A snapshot is written under another name, `raft/snapshot.new`, synced, renamed into
//! place, and the directory synced: the file in place is always whole. Its hash is checked
//! before an install reads its entries.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use urd_env::{File, Fs, OpenOptions};
use urd_meta::{Entry, Feed, Key, MetaError, Picture};

use crate::codec::{self, Reader};
use crate::types::{LogId, SnapshotMeta, StoredMembership};

/// The name of the snapshot in the group's directory.
pub(crate) const SNAPSHOT_FILE: &str = "snapshot";
/// The name under which a snapshot is written, before it is renamed into place.
const NEW_SNAPSHOT_FILE: &str = "snapshot.new";

const MAGIC: &[u8; 17] = b"urd-raft-snapshot";
const LAYOUT: u8 = 1;
const HASH_LEN: u64 = 32;
/// The bytes written or read at once.
const BUFFER: usize = 1 << 20;

/// A snapshot's file, as openraft passes it: the path of a whole file, in place.
#[derive(Clone, PartialEq, Eq)]
pub struct SnapshotFile {
    path: PathBuf,
}

impl fmt::Debug for SnapshotFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("SnapshotFile").field(&self.path).finish()
    }
}

impl SnapshotFile {
    /// The file at `path`.
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// Its path.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// What a snapshot's header says.
#[derive(Clone, Debug)]
pub(crate) struct Header {
    pub(crate) revision: u64,
    pub(crate) last_applied: Option<LogId>,
    pub(crate) membership: StoredMembership,
    /// The bytes of the header, where the entries start.
    len: u64,
}

impl Header {
    pub(crate) fn meta(&self) -> SnapshotMeta {
        SnapshotMeta {
            last_log_id: self.last_applied,
            last_membership: self.membership.clone(),
        }
    }
}

/// Writes the state of `picture` as the snapshot of `dir`, whose header says that it holds
/// the log up to `last_applied`, with `membership`: under another name first, synced, then
/// renamed into place and `dir` synced. Reads the store's file and writes this one: call it
/// in blocking work.
pub(crate) fn write<F: Fs>(
    fs: &F,
    dir: &Path,
    picture: &Picture,
    last_applied: Option<&LogId>,
    membership: &StoredMembership,
) -> io::Result<SnapshotFile> {
    let fresh = dir.join(NEW_SNAPSHOT_FILE);
    match fs.remove_file(&fresh) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let mut out = Writer::new(fs.open(&fresh, &OpenOptions::create_new())?);
    let mut header = MAGIC.to_vec();
    header.push(LAYOUT);
    header.extend_from_slice(&picture.revision().to_le_bytes());
    codec::put_optional_log_id(&mut header, last_applied);
    header.extend_from_slice(&codec::encode_stored_membership(membership));
    out.put(&header)?;
    picture
        .for_each(|key, entry| -> Result<(), MetaError> {
            let mut record = Vec::with_capacity(key.len() + entry.value.len() + 17);
            record.push(1);
            codec::put_bytes(&mut record, key);
            record.extend_from_slice(&entry.version.to_le_bytes());
            codec::put_bytes(&mut record, &entry.value);
            out.put(&record).map_err(disk)
        })
        .map_err(io::Error::other)?;
    out.put(&[0])?;
    let file = out.finish()?;
    file.sync_data()?;
    drop(file);
    let path = dir.join(SNAPSHOT_FILE);
    fs.rename(&fresh, &path)?;
    fs.sync_dir(dir)?;
    Ok(SnapshotFile::new(path))
}

/// The header of the snapshot at `path`.
pub(crate) fn read_header<F: Fs>(fs: &F, path: &Path) -> io::Result<Header> {
    let file = fs.open(path, &OpenOptions::read_only())?;
    let len = file.len()?;
    let mut head = vec![0; usize::try_from(len.min(1 << 16)).unwrap_or(1 << 16)];
    file.read_exact_at(&mut head, 0)?;
    parse_header(&head)
}

fn parse_header(head: &[u8]) -> io::Result<Header> {
    let mut reader = Reader::new(head);
    let magic: Vec<u8> = (0..MAGIC.len())
        .map(|_| reader.u8())
        .collect::<io::Result<_>>()?;
    if magic != MAGIC[..] || reader.u8()? != LAYOUT {
        return Err(codec::corrupt("not a snapshot of this layout"));
    }
    let revision = reader.u64()?;
    let last_applied = codec::optional_log_id(&mut reader)?;
    let membership = codec::stored_membership(&mut reader)?;
    Ok(Header {
        revision,
        last_applied,
        membership,
        len: (head.len() - reader.remaining()) as u64,
    })
}

/// Checks the hash of the snapshot at `path`, and returns its header.
pub(crate) fn verify<F: Fs>(fs: &F, path: &Path) -> io::Result<Header> {
    let header = read_header(fs, path)?;
    let file = fs.open(path, &OpenOptions::read_only())?;
    let len = file.len()?;
    let body = len
        .checked_sub(HASH_LEN)
        .ok_or_else(|| codec::corrupt("a snapshot too short"))?;
    let mut hasher = blake3::Hasher::new();
    let mut buffer = vec![0; BUFFER];
    let mut at = 0;
    while at < body {
        let take = usize::try_from((body - at).min(BUFFER as u64)).unwrap_or(BUFFER);
        file.read_exact_at(&mut buffer[..take], at)?;
        hasher.update(&buffer[..take]);
        at += take as u64;
    }
    let mut stored = [0; 32];
    file.read_exact_at(&mut stored, body)?;
    if hasher.finalize().as_bytes() != &stored {
        return Err(codec::corrupt("the hash of a snapshot"));
    }
    Ok(header)
}

/// The entries of the snapshot at `path`, whose header is `header`, as an install of the
/// store reads them.
pub(crate) fn feed<F: Fs>(fs: F, path: PathBuf, header: &Header) -> Feed {
    let start = header.len;
    Box::new(move |sink| {
        let file = fs.open(&path, &OpenOptions::read_only()).map_err(disk)?;
        let mut input = Input::new(file, start).map_err(disk)?;
        loop {
            match input.u8().map_err(disk)? {
                0 => return Ok(()),
                1 => {}
                _ => return Err(MetaError::Corrupt("a record of a snapshot".to_owned())),
            }
            let key: Key = input.bytes().map_err(disk)?;
            let version = input.u64().map_err(disk)?;
            let value = input.bytes().map_err(disk)?;
            sink(key, Entry { value, version })?;
        }
    })
}

fn disk(error: io::Error) -> MetaError {
    if error.kind() == io::ErrorKind::InvalidData {
        MetaError::Corrupt(error.to_string())
    } else {
        MetaError::Io(std::sync::Arc::new(error))
    }
}

/// Writes a file from its start, buffered, hashing what it writes.
struct Writer<T: File> {
    file: T,
    at: u64,
    buffer: Vec<u8>,
    hasher: blake3::Hasher,
}

impl<T: File> Writer<T> {
    fn new(file: T) -> Self {
        Self {
            file,
            at: 0,
            buffer: Vec::with_capacity(BUFFER),
            hasher: blake3::Hasher::new(),
        }
    }

    fn put(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.hasher.update(bytes);
        self.buffer.extend_from_slice(bytes);
        if self.buffer.len() >= BUFFER {
            self.flush()?;
        }
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.write_all_at(&self.buffer, self.at)?;
        self.at += self.buffer.len() as u64;
        self.buffer.clear();
        Ok(())
    }

    /// Writes the hash after the rest, and returns the file, not synced.
    fn finish(mut self) -> io::Result<T> {
        let hash = self.hasher.finalize();
        self.buffer.extend_from_slice(hash.as_bytes());
        self.flush()?;
        Ok(self.file)
    }
}

/// Reads a file from an offset, buffered.
struct Input<T: File> {
    file: T,
    /// Where the buffer starts in the file.
    at: u64,
    len: u64,
    buffer: Vec<u8>,
    /// What was read of the buffer.
    taken: usize,
}

impl<T: File> Input<T> {
    fn new(file: T, at: u64) -> io::Result<Self> {
        let len = file.len()?;
        Ok(Self {
            file,
            at,
            len,
            buffer: Vec::new(),
            taken: 0,
        })
    }

    fn take(&mut self, count: usize) -> io::Result<&[u8]> {
        if self.buffer.len() - self.taken < count {
            self.refill(count)?;
        }
        let taken = &self.buffer[self.taken..self.taken + count];
        self.taken += count;
        Ok(taken)
    }

    /// Keeps what is left of the buffer, and reads after it at least `count` bytes in all,
    /// and up to [`BUFFER`].
    fn refill(&mut self, count: usize) -> io::Result<()> {
        self.at += self.taken as u64;
        self.buffer.drain(..self.taken);
        self.taken = 0;
        let have = self.buffer.len();
        let end = self.at + have as u64;
        let want = (count.max(BUFFER) - have) as u64;
        let more = self.len.saturating_sub(end).min(want);
        if have as u64 + more < count as u64 {
            return Err(codec::corrupt("a snapshot ends too soon"));
        }
        self.buffer
            .resize(have + usize::try_from(more).unwrap_or(0), 0);
        self.file.read_exact_at(&mut self.buffer[have..], end)
    }

    fn u8(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> io::Result<u32> {
        let bytes: [u8; 4] = self
            .take(4)?
            .try_into()
            .map_err(|_| codec::corrupt("u32"))?;
        Ok(u32::from_le_bytes(bytes))
    }

    fn u64(&mut self) -> io::Result<u64> {
        let bytes: [u8; 8] = self
            .take(8)?
            .try_into()
            .map_err(|_| codec::corrupt("u64"))?;
        Ok(u64::from_le_bytes(bytes))
    }

    fn bytes(&mut self) -> io::Result<Vec<u8>> {
        let len = self.u32()? as usize;
        Ok(self.take(len)?.to_vec())
    }
}
