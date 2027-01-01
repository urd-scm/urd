//! A snapshot sent from the leader to a node behind it: in chunks, resumable, with a bound
//! on the bytes in flight.
//!
//! # The sender
//!
//! The leader's file (see [`crate::snapshot`]) is named by its id, the hash it ends with.
//! The leader first asks the receiver how much of that file it holds (a chunk with no
//! bytes), then sends the rest from there, in chunks of at most
//! [`SnapshotSending::chunk`] bytes, at most [`SnapshotSending::window`] of them sent and
//! not answered: so at most `chunk × window` bytes are in flight. Each reply says how much
//! of the file the receiver holds, from its start. A chunk the receiver did not take (it
//! came out of order, or after the receiver restarted) makes the sender wait for the
//! replies in flight, then go on from what the receiver holds. The reply to the last chunk
//! comes once the receiver installed the snapshot. A transfer that makes no progress for a
//! few rounds fails, and the consensus tries it again later, from what the receiver holds.
//!
//! # The receiver
//!
//! The receiver writes the file under `raft/recv-<id in hex>`, beside the log, and takes
//! only the chunk that starts where what it holds ends. **It syncs each chunk before it
//! answers**, so that what it says it holds is durable: a crash loses at most the chunk it
//! was writing. After a restart, it trusts what the file holds but its last `bound` bytes,
//! a bound each chunk carries (the most one chunk holds), and cuts them off: they may be a
//! chunk written and never synced, whole, torn or with zeros for data. The sender then
//! sends again from there.
//!
//! Once it holds the whole file, it checks the file's hash, and only then hands it to the
//! consensus, which installs it (the crate's module `machine`): the file is renamed into
//! place as the snapshot, then replaces the store in one durable commit. A file whose hash
//! is wrong is removed, and the transfer starts again from nothing. A chunk of another
//! snapshot removes the file of the one before.
//!
//! # Why a crash anywhere is safe
//!
//! - **While chunks come**: the file is not the snapshot; the store and the log are as
//!   they were. After a restart the receiver resumes from a prefix it synced.
//! - **Between the last chunk and the install**: the file is whole and synced under its
//!   receiving name; the sender sends its last chunk again, and the receiver finds it whole.
//! - **During the install**: as any install (the crate's module `machine`): the snapshot
//!   in place and the store not replaced yet makes the next opening install it again, as
//!   the snapshot is ahead of the store.

use std::fmt::Write as _;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt as _;
use futures_util::stream::FuturesOrdered;
use urd_env::{EntryKind, Env, File as _, Fs as _, OpenOptions};

use crate::links::{GroupId, LinkError, Links};
use crate::machine::GroupSnapshot;
use crate::network::SnapshotSending;
use crate::snapshot::{self, Header};
use crate::types::Vote;
use crate::wire::{self, Chunk, Reply, Request};

/// The start of the name of a snapshot being received.
const RECEIVING: &str = "recv-";

/// The bytes of a snapshot's id: the hash its file ends with.
const ID_LEN: u64 = 32;

/// Rounds of a transfer in a row that the receiver takes nothing of, before it fails.
const MAX_STALLS: usize = 3;

/// A transfer of a snapshot to one peer.
pub(crate) struct Sending {
    pub(crate) links: Arc<dyn Links>,
    pub(crate) group: GroupId,
    pub(crate) target: u64,
    pub(crate) addr: String,
    pub(crate) settings: SnapshotSending,
    /// How long one chunk may wait for its reply.
    pub(crate) timeout: Duration,
}

impl Sending {
    async fn call(&self, chunk: Chunk, timeout: Duration) -> Result<Reply, LinkError> {
        let bytes = wire::encode_request(&Request::Chunk(chunk));
        let reply = self
            .links
            .call(self.target, &self.addr, self.group, bytes, timeout)
            .await?;
        wire::decode_reply(&reply).map_err(|error| LinkError::Refused(error.to_string()))
    }
}

/// The snapshot's file, open, with its length and id.
struct Source<E: Env> {
    env: E,
    file: Arc<urd_env::FileOf<E>>,
    total: u64,
    id: [u8; 32],
}

impl<E: Env> Source<E> {
    async fn open(env: E, path: PathBuf) -> io::Result<Self> {
        let fs = env.fs().clone();
        let (file, total, id) = env
            .blocking(move || -> io::Result<_> {
                let file = fs.open(&path, &OpenOptions::read_only())?;
                let total = file.len()?;
                let mut id = [0; 32];
                let at = total
                    .checked_sub(ID_LEN)
                    .ok_or_else(|| io::Error::other("a snapshot too short"))?;
                file.read_exact_at(&mut id, at)?;
                Ok((file, total, id))
            })
            .await?;
        Ok(Self {
            env,
            file: Arc::new(file),
            total,
            id,
        })
    }

    /// The bytes of the file from `offset`, at most `len`.
    async fn read(&self, offset: u64, len: usize) -> io::Result<Vec<u8>> {
        let file = self.file.clone();
        self.env
            .blocking(move || {
                let mut data = vec![0; len];
                file.read_exact_at(&mut data, offset)?;
                Ok(data)
            })
            .await
    }
}

/// Sends `snapshot` as `sending` says, and answers the receiver's vote once it installed
/// it: see the [module documentation](self).
pub(crate) async fn send<E: Env>(
    env: E,
    sending: Sending,
    vote: Vote,
    snapshot: GroupSnapshot,
) -> Result<Vote, LinkError> {
    let path = snapshot.snapshot.path().to_path_buf();
    let source = Source::open(env, path)
        .await
        .map_err(|error| LinkError::Unreachable(format!("the snapshot's file: {error}")))?;
    let probe = chunk(&sending, &source, vote, 0, Vec::new());
    let mut have = match sending.call(probe, sending.timeout).await? {
        Reply::Have(have) => have,
        Reply::Installed(vote) => return Ok(vote),
        other => return Err(refused(&other)),
    };
    let mut stalls = 0;
    loop {
        match round(&sending, &source, vote, have).await? {
            Round::Installed(vote) => return Ok(vote),
            Round::Holds(holds) => {
                stalls = if holds > have { 0 } else { stalls + 1 };
                if stalls >= MAX_STALLS {
                    return Err(LinkError::Timeout);
                }
                have = holds;
            }
        }
    }
}

/// How a round of sending ended.
enum Round {
    Installed(Vote),
    /// The receiver refused a chunk, and holds this much.
    Holds(u64),
}

/// Sends chunks from `have` on, at most a window of them in flight, until the receiver
/// installs the snapshot or refuses a chunk: then waits for the replies in flight.
async fn round<E: Env>(
    sending: &Sending,
    source: &Source<E>,
    vote: Vote,
    have: u64,
) -> Result<Round, LinkError> {
    let settings = sending.settings;
    let mut next = have;
    let mut holds = have;
    let mut refused_one = false;
    let mut in_flight = FuturesOrdered::new();
    loop {
        while !refused_one && next < source.total && in_flight.len() < settings.window.max(1) {
            let len = usize::try_from(source.total - next)
                .unwrap_or(usize::MAX)
                .min(settings.chunk.max(1));
            let end = next + len as u64;
            let timeout = if end == source.total {
                sending.timeout.max(settings.install)
            } else {
                sending.timeout
            };
            let offset = next;
            in_flight.push_back(async move {
                let data = source
                    .read(offset, len)
                    .await
                    .map_err(|error| LinkError::Unreachable(error.to_string()))?;
                let chunk = chunk(sending, source, vote, offset, data);
                sending.call(chunk, timeout).await.map(|reply| (end, reply))
            });
            next = end;
        }
        let Some(answered) = in_flight.next().await else {
            return Ok(Round::Holds(holds));
        };
        match answered? {
            (_, Reply::Installed(vote)) => return Ok(Round::Installed(vote)),
            (end, Reply::Have(have)) => {
                holds = holds.max(have);
                refused_one |= have < end;
            }
            (_, other) => return Err(refused(&other)),
        }
    }
}

fn chunk<E: Env>(
    sending: &Sending,
    source: &Source<E>,
    vote: Vote,
    offset: u64,
    data: Vec<u8>,
) -> Chunk {
    Chunk {
        vote,
        id: source.id,
        total: source.total,
        bound: u32::try_from(sending.settings.chunk).unwrap_or(u32::MAX),
        offset,
        data,
    }
}

fn refused(reply: &Reply) -> LinkError {
    match reply {
        Reply::Failed(why) => LinkError::Refused(why.clone()),
        other => LinkError::Refused(format!("an unexpected reply: {other:?}")),
    }
}

/// What a group receives of a snapshot: see the [module documentation](self).
#[derive(Debug, Default)]
pub(crate) struct Receiver {
    state: tokio::sync::Mutex<Option<Receiving>>,
}

#[derive(Debug)]
struct Receiving {
    id: [u8; 32],
    path: PathBuf,
    have: u64,
}

/// What a chunk led to.
#[derive(Debug)]
pub(crate) enum Received {
    /// The receiver holds this much of the file, from its start.
    Have(u64),
    /// The file is whole and checked, at this path, with this header: to install.
    Whole(PathBuf, Header),
}

/// The name of the file of the snapshot `id` being received.
fn receiving_name(id: &[u8; 32]) -> String {
    let mut name = String::from(RECEIVING);
    for byte in id {
        let _ = write!(name, "{byte:02x}");
    }
    name
}

impl Receiver {
    /// Takes `chunk` into the file of its snapshot, in the group's directory `dir`, if it
    /// starts where what the file holds ends; checks the file once whole. `trust_all` is
    /// the planted bug that trusts a whole file left by a crash, and installs it unchecked.
    pub(crate) async fn receive<E: Env>(
        &self,
        env: &E,
        dir: &Path,
        chunk: Chunk,
        trust_all: bool,
    ) -> io::Result<Received> {
        let mut state = self.state.lock().await;
        if state
            .as_ref()
            .is_none_or(|receiving| receiving.id != chunk.id)
        {
            *state = None;
            let (fs, dir, id, bound) = (env.fs().clone(), dir.to_path_buf(), chunk.id, chunk.bound);
            let resumed = env
                .blocking(move || resume(&fs, &dir, &id, u64::from(bound), trust_all))
                .await?;
            *state = Some(resumed);
        }
        let Some(receiving) = state.as_mut() else {
            return Ok(Received::Have(0));
        };
        if !chunk.data.is_empty() && chunk.offset == receiving.have {
            let end = chunk.offset + chunk.data.len() as u64;
            if end > chunk.total {
                return Err(io::Error::other("a chunk past the end of its snapshot"));
            }
            let (fs, path) = (env.fs().clone(), receiving.path.clone());
            env.blocking(move || -> io::Result<()> {
                let file = fs.open(&path, &OpenOptions::read_write())?;
                file.write_all_at(&chunk.data, chunk.offset)?;
                file.sync_data()
            })
            .await?;
            receiving.have = end;
        }
        if receiving.have < chunk.total {
            return Ok(Received::Have(receiving.have));
        }
        let (fs, path) = (env.fs().clone(), receiving.path.clone());
        let checked = env
            .blocking(move || {
                if trust_all {
                    snapshot::read_header(&fs, &path)
                } else {
                    snapshot::verify(&fs, &path)
                }
            })
            .await;
        let path = receiving.path.clone();
        *state = None;
        if let Ok(header) = checked {
            Ok(Received::Whole(path, header))
        } else {
            let fs = env.fs().clone();
            env.blocking(move || fs.remove_file(&path)).await?;
            Ok(Received::Have(0))
        }
    }
}

/// Opens, or makes, the file of the snapshot `id` in `dir`, removing the files of any other
/// snapshot received there: a file left by an earlier life is trusted but its last `bound`
/// bytes, which are cut off (all of it, with the planted bug `trust_all`).
fn resume<F: urd_env::Fs>(
    fs: &F,
    dir: &Path,
    id: &[u8; 32],
    bound: u64,
    trust_all: bool,
) -> io::Result<Receiving> {
    let name = receiving_name(id);
    for entry in fs.read_dir(dir)? {
        let other = entry.name.to_string_lossy();
        if entry.kind == EntryKind::File && other.starts_with(RECEIVING) && other != name {
            fs.remove_file(&dir.join(&entry.name))?;
        }
    }
    let path = dir.join(&name);
    let have = match fs.open(&path, &OpenOptions::read_write()) {
        Ok(file) => {
            let len = file.len()?;
            let trusted = if trust_all {
                len
            } else {
                len.saturating_sub(bound)
            };
            file.set_len(trusted)?;
            file.sync_data()?;
            trusted
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            drop(fs.open(&path, &OpenOptions::create_new())?);
            fs.sync_dir(dir)?;
            0
        }
        Err(error) => return Err(error),
    };
    Ok(Receiving {
        id: *id,
        path,
        have,
    })
}
