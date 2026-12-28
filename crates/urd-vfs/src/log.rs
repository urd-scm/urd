//! The log of a [`StoreOverlay`](crate::StoreOverlay) that keeps one: each group of changes
//! the core hands to the overlay, written to the operating system before the call that made
//! it answers, and replayed into the store at the next opening.
//!
//! The store of the state defers durability to the overlay's syncs: until one, a crash of
//! the daemon loses the groups applied since the last, though a client of the mount may have
//! been told of them (an inode number it keeps, a change it was answered). The log closes
//! that gap. Each group is written to it as one record, in the order the groups are applied:
//! the operating system keeps it once the daemon is gone, and a sync of the log's data
//! ([`Log::sync`]) keeps it through a power cut, one sync of a file where the store's own
//! makes two of its pages and its header.
//!
//! # The records
//!
//! A record is `len: u32 | seq: u64 | check: [u8; 16] | payload`, numbers big-endian, `check`
//! the first 16 bytes of the BLAKE3 hash of `len`, `seq` and the payload, and the payload the
//! writes of the group to the store, each `P`, the key and the value, or `D` and the key, a
//! key and a value each after its length as a `u32`. Records are numbered from 1 up, across
//! the runs of the daemon, and each group also writes the number of its record into the
//! store ([`LOG_KEY`]): so the store says which record it holds last, whatever a crash took.
//! The opening replays the records after that one, in order, as long as their numbers follow
//! each other, and stops at the first that doesn't read (torn by a power cut, or never
//! written): what it replays is a run of groups that follows what the store holds. Records
//! it finds past a gap belong to a run that a crash cut: the store then takes the highest
//! number found as its last, so that no record written after has the number of one of them.
//!
//! # The files
//!
//! There are two, [`LOG_FILES`], in the folder of the overlay, made once with
//! [`PREALLOCATED`] bytes of zeros, synced, so that a record most often overwrites bytes the
//! file has: a sync of its data then changes no length, and is the cheapest a file system
//! makes. Records are written one after the other into the current file. A sync of the
//! overlay switches to the other file before it makes the store durable; once it has, the
//! file it left holds only records the store holds, and the next switch writes over it from
//! its start. Records left behind the last one written read as records of numbers the store
//! holds, or not at all, and are never replayed. The switch waits for a sync of the store
//! that succeeded: a file whose records the store may not hold is never written over.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use urd_env::{Env, File as _, FileOf, Fs, OpenOptions};
use urd_meta::Write;

/// The files of the log, in the folder of the overlay.
pub const LOG_FILES: [&str; 2] = ["log.0", "log.1"];

/// The key of the store that holds the number of the last record whose group it holds.
pub(crate) const LOG_KEY: &[u8] = b"l";

/// The bytes of zeros each file of the log is made with.
pub(crate) const PREALLOCATED: u64 = 4 << 20;

/// The bytes before a record's payload: its length, its number, its check.
const HEADER: usize = 4 + 8 + 16;

/// The log of an overlay: its two files and where the next record goes.
pub(crate) struct Log<E: Env> {
    env: E,
    files: [Arc<FileOf<E>>; 2],
    writer: Mutex<Writer>,
    /// The number of the last record a sync of the files' data covered; held by a sync, so
    /// that the syncs asked together wait for one.
    synced: tokio::sync::Mutex<u64>,
}

#[derive(Debug)]
struct Writer {
    /// The number of the last record written, or replayed.
    seq: u64,
    /// The file records are written to.
    current: usize,
    /// Where the next record goes in it.
    offset: u64,
    /// Whether the other file holds only records the store holds, so that a switch may write
    /// over it.
    spare_free: bool,
    /// Whether each file holds records written since its last sync.
    unsynced: [bool; 2],
}

/// The check of a record of length `len` and number `seq`.
fn check(len: u32, seq: u64, payload: &[u8]) -> [u8; 16] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(&len.to_be_bytes());
    hasher.update(&seq.to_be_bytes());
    hasher.update(payload);
    let mut out = [0; 16];
    out.copy_from_slice(&hasher.finalize().as_bytes()[..16]);
    out
}

/// The record of number `seq` whose payload is `payload`.
fn record(seq: u64, payload: &[u8]) -> io::Result<Vec<u8>> {
    let len = u32::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "a group too large to log"))?;
    let mut out = Vec::with_capacity(HEADER + payload.len());
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&seq.to_be_bytes());
    out.extend_from_slice(&check(len, seq, payload));
    out.extend_from_slice(payload);
    Ok(out)
}

/// The records that read in `bytes`, from its start up to the first that doesn't: number
/// and payload.
pub(crate) fn records(bytes: &[u8]) -> Vec<(u64, Vec<u8>)> {
    let mut out = Vec::new();
    let mut at = 0;
    while let Some(header) = bytes.get(at..at + HEADER) {
        let len = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
        let mut seq_bytes = [0; 8];
        seq_bytes.copy_from_slice(&header[4..12]);
        let seq = u64::from_be_bytes(seq_bytes);
        let Some(end) = usize::try_from(len)
            .ok()
            .and_then(|len| (at + HEADER).checked_add(len))
        else {
            break;
        };
        let Some(payload) = bytes.get(at + HEADER..end) else {
            break;
        };
        if len == 0 || header[12..HEADER] != check(len, seq, payload) {
            break;
        }
        out.push((seq, payload.to_vec()));
        at = end;
    }
    out
}

/// The payload of a group of writes.
pub(crate) fn encode_writes(writes: &[Write]) -> io::Result<Vec<u8>> {
    fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) -> io::Result<()> {
        let len = u32::try_from(bytes.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "a key or value too large"))?;
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(bytes);
        Ok(())
    }
    let mut out = Vec::new();
    for write in writes {
        match write {
            Write::Put(key, value) => {
                out.push(b'P');
                put_bytes(&mut out, key)?;
                put_bytes(&mut out, value)?;
            }
            Write::Delete(key) => {
                out.push(b'D');
                put_bytes(&mut out, key)?;
            }
            // Its key is the revision of the transaction it lands in, which a replay would
            // change: the overlay writes none.
            Write::Append { .. } => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "an append can't be logged",
                ));
            }
        }
    }
    Ok(out)
}

/// The writes of a payload.
pub(crate) fn decode_writes(mut bytes: &[u8]) -> Result<Vec<Write>, String> {
    fn take<'a>(bytes: &mut &'a [u8], n: usize) -> Result<&'a [u8], String> {
        if bytes.len() < n {
            return Err("a record of the log ends too soon".to_owned());
        }
        let (taken, rest) = bytes.split_at(n);
        *bytes = rest;
        Ok(taken)
    }
    fn take_bytes(bytes: &mut &[u8]) -> Result<Vec<u8>, String> {
        let len = take(bytes, 4)?;
        let len = u32::from_be_bytes([len[0], len[1], len[2], len[3]]) as usize;
        Ok(take(bytes, len)?.to_vec())
    }
    let mut writes = Vec::new();
    while let Some((&tag, rest)) = bytes.split_first() {
        bytes = rest;
        writes.push(match tag {
            b'P' => {
                let key = take_bytes(&mut bytes)?;
                Write::Put(key, take_bytes(&mut bytes)?)
            }
            b'D' => Write::Delete(take_bytes(&mut bytes)?),
            other => return Err(format!("a write of kind {other} in the log")),
        });
    }
    Ok(writes)
}

/// The records of the files of the log in the folder `dir`, from both, by number: none if
/// it has none.
pub(crate) fn read_all<F: Fs>(fs: &F, dir: &Path) -> io::Result<BTreeMap<u64, Vec<u8>>> {
    let mut all = BTreeMap::new();
    for name in LOG_FILES {
        let file = match fs.open(&dir.join(name), &OpenOptions::read_only()) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let len = usize::try_from(file.len()?)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "a log too large"))?;
        let mut bytes = vec![0; len];
        file.read_exact_at(&mut bytes, 0)?;
        all.extend(records(&bytes));
    }
    Ok(all)
}

impl<E: Env> Log<E> {
    /// Opens the log in the folder `dir`, making its files if missing, each with
    /// [`PREALLOCATED`] bytes at least, synced, and their names durable. Records already
    /// there are kept: the first record written goes after `seq`, at the start of the first
    /// file, as every record there is one the store holds once the opening replayed them.
    pub(crate) async fn open(env: E, dir: &Path, seq: u64) -> io::Result<Self> {
        let (fs, at) = (env.fs().clone(), dir.to_path_buf());
        let files = env
            .blocking(move || {
                let mut made = false;
                let mut open = |name: &str| -> io::Result<FileOf<E>> {
                    let path = at.join(name);
                    let file = match fs.open(&path, &OpenOptions::read_write()) {
                        Ok(file) => file,
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {
                            made = true;
                            fs.open(&path, &OpenOptions::create())?
                        }
                        Err(error) => return Err(error),
                    };
                    let len = file.len()?;
                    if len < PREALLOCATED {
                        // Zeros written, not a hole: a later record overwrites blocks the
                        // file has.
                        let zeros = vec![0; usize::try_from(PREALLOCATED - len).unwrap_or(0)];
                        file.write_all_at(&zeros, len)?;
                        file.sync_data()?;
                    }
                    Ok(file)
                };
                let first = open(LOG_FILES[0])?;
                let second = open(LOG_FILES[1])?;
                if made {
                    fs.sync_dir(&at)?;
                }
                Ok::<_, io::Error>([Arc::new(first), Arc::new(second)])
            })
            .await?;
        Ok(Self {
            env,
            files,
            writer: Mutex::new(Writer {
                seq,
                current: 0,
                offset: 0,
                spare_free: true,
                unsynced: [false; 2],
            }),
            synced: tokio::sync::Mutex::new(seq),
        })
    }

    fn writer(&self) -> MutexGuard<'_, Writer> {
        self.writer.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Writes the group whose writes `make` gives once told the number of its record, then
    /// hands them to `then`, all under the log's lock: the records are in the order of the
    /// groups handed on.
    pub(crate) fn append(
        &self,
        make: impl FnOnce(u64) -> Vec<Write>,
        then: impl FnOnce(Vec<Write>) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut writer = self.writer();
        let seq = writer.seq + 1;
        let group = make(seq);
        let bytes = record(seq, &encode_writes(&group)?)?;
        let current = writer.current;
        self.files[current].write_all_at(&bytes, writer.offset)?;
        writer.offset += bytes.len() as u64;
        writer.unsynced[current] = true;
        writer.seq = seq;
        then(group)
    }

    /// Switches to the other file if it holds only records the store holds: for a sync of
    /// the store, which says it holds every group handed on before.
    pub(crate) fn switch(&self) {
        let mut writer = self.writer();
        if writer.spare_free {
            writer.current ^= 1;
            writer.offset = 0;
            writer.spare_free = false;
        }
    }

    /// Takes word that the store holds every group handed on before the last
    /// [`switch`](Self::switch): the file left then may be written over at the next.
    pub(crate) fn settled(&self) {
        self.writer().spare_free = true;
    }

    /// Makes every record written so far durable: one sync of the data of each file that
    /// holds records not synced, shared by the calls that wait together.
    pub(crate) async fn sync(&self) -> io::Result<()> {
        let wanted = self.writer().seq;
        let mut synced = self.synced.lock().await;
        if *synced >= wanted {
            return Ok(());
        }
        let (seq, files) = {
            let mut writer = self.writer();
            let files: Vec<(usize, Arc<FileOf<E>>)> = (0..2)
                .filter(|&index| std::mem::take(&mut writer.unsynced[index]))
                .map(|index| (index, Arc::clone(&self.files[index])))
                .collect();
            (writer.seq, files)
        };
        let to_sync: Vec<Arc<FileOf<E>>> = files.iter().map(|(_, file)| Arc::clone(file)).collect();
        let done = self
            .env
            .blocking(move || to_sync.iter().try_for_each(|file| file.sync_data()))
            .await;
        if let Err(error) = done {
            let mut writer = self.writer();
            for (index, _) in files {
                writer.unsynced[index] = true;
            }
            return Err(error);
        }
        *synced = seq;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;

    use urd_env::sim::{SimBuilder, SimEnv};

    use super::*;

    /// Runs `software` as the one client of a simulation, to its end.
    fn in_sim<Fut: Future<Output = io::Result<()>> + 'static>(
        software: impl FnOnce(SimEnv) -> Fut,
    ) {
        let mut sim = SimBuilder::new(1).build();
        sim.client("log", software).unwrap();
        sim.run().unwrap();
    }

    /// Appends a group of one write, whose value is `value`.
    fn append<E: Env>(log: &Log<E>, value: u8) {
        log.append(|_| vec![Write::Put(b"k".to_vec(), vec![value])], |_| Ok(()))
            .unwrap();
    }

    /// The values of the records of the log in `dir`, by number.
    fn values<F: Fs>(fs: &F, dir: &Path) -> Vec<(u64, u8)> {
        read_all(fs, dir)
            .unwrap()
            .into_iter()
            .map(
                |(seq, payload)| match decode_writes(&payload).unwrap().as_slice() {
                    [Write::Put(_, value)] => (seq, value[0]),
                    other => panic!("the record {seq} holds {other:?}"),
                },
            )
            .collect()
    }

    #[test]
    fn the_files_of_a_new_log_are_made_with_their_zeros() {
        in_sim(|env| async move {
            let dir = Path::new("/ws");
            env.fs().create_dir_all(dir)?;
            assert_eq!(read_all(env.fs(), dir)?.len(), 0, "no files, no records");
            let log = Log::open(env.clone(), dir, 0).await?;
            for name in LOG_FILES {
                assert_eq!(env.fs().metadata(&dir.join(name))?.len, 4 << 20, "{name}");
            }
            append(&log, 1);
            drop(log);
            // Opened again, the files keep their length and their records.
            let _log = Log::open(env.clone(), dir, 1).await?;
            for name in LOG_FILES {
                assert_eq!(env.fs().metadata(&dir.join(name))?.len, 4 << 20, "{name}");
            }
            assert_eq!(values(env.fs(), dir), [(1, 1)]);
            Ok(())
        });
    }

    #[test]
    fn a_switch_goes_to_the_other_file_only_once_the_store_holds_what_it_left() {
        in_sim(|env| async move {
            let dir = Path::new("/ws");
            env.fs().create_dir_all(dir)?;
            let log = Log::open(env.clone(), dir, 0).await?;
            append(&log, 1);
            log.switch();
            append(&log, 2);
            // The store doesn't hold the group of the record 2 yet: no switch.
            log.switch();
            append(&log, 3);
            assert_eq!(values(env.fs(), dir), [(1, 1), (2, 2), (3, 3)]);
            log.settled();
            log.switch();
            // At the start of the first file, over the record 1.
            append(&log, 4);
            assert_eq!(values(env.fs(), dir), [(2, 2), (3, 3), (4, 4)]);
            Ok(())
        });
    }

    #[test]
    fn a_log_file_that_cannot_be_read_is_a_failure() {
        in_sim(|env| async move {
            let dir = Path::new("/ws");
            env.fs().create_dir_all(&dir.join(LOG_FILES[0]))?;
            assert!(read_all(env.fs(), dir).is_err());
            Ok(())
        });
    }

    #[test]
    fn records_read_back_up_to_the_first_that_does_not() {
        let writes = vec![
            Write::Put(b"n\0\0\0\0\0\0\0\x05".to_vec(), vec![1, 2, 3]),
            Write::Delete(b"d\0\0\0\0\0\0\0\x01x".to_vec()),
            Write::Put(Vec::new(), Vec::new()),
        ];
        let payload = encode_writes(&writes).unwrap();
        assert_eq!(decode_writes(&payload).unwrap(), writes);
        let mut bytes = record(7, &payload).unwrap();
        bytes.extend(record(8, b"D\0\0\0\x01k").unwrap());
        let whole = bytes.len();
        bytes.extend(record(9, b"D\0\0\0\x01k").unwrap());
        // A torn last record, and zeros after.
        bytes.truncate(bytes.len() - 1);
        bytes.extend([0; 64]);
        let read = records(&bytes);
        assert_eq!(read.len(), 2);
        assert_eq!(read[0], (7, payload));
        assert_eq!(read[1].0, 8);
        // A changed byte stops the reading there.
        bytes[whole - 1] ^= 1;
        assert_eq!(records(&bytes).len(), 1);
        assert_eq!(records(&[0; 64]), Vec::new());
        assert!(
            encode_writes(&[Write::Append {
                prefix: b"x".to_vec(),
                value: Vec::new(),
            }])
            .is_err()
        );
        assert!(decode_writes(b"X").is_err());
        assert!(decode_writes(b"P\0\0\0\x05ab").is_err());
    }
}
