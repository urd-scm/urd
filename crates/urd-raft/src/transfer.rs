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
//! replies in flight, then go on from what the receiver holds. A transfer that makes no
//! progress for a few rounds fails, and the consensus tries it again later, from what the
//! receiver holds.
//!
//! The reply to the last chunk comes once the receiver installed the snapshot, which may
//! take long. Every chunk, the last one too, waits for its reply only the usual timeout:
//! if the last one's does not come by then, the sender asks, with a chunk with no bytes
//! every 50 ms, each question within the usual timeout, until the receiver says it
//! installed the snapshot, or [`SnapshotSending::install`] runs out. A receiver that
//! installs answers at once that it holds the whole file. One that holds less lost the
//! last chunk on its way, or restarted before it installed the snapshot: the sender goes on
//! from what it holds. So a receiver that goes down with the last chunk, whose reply never
//! comes, gets the snapshot once it is back, and the sender does not wait for the install's
//! whole time on a reply that will never come.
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
//! The install holds the receiver's lock, so no chunk touches the file while it is
//! installed: without it, a chunk of a second transfer of the same snapshot (the consensus
//! starts one when it gave up on the first) would cut the file's last bytes off as a file
//! left by a crash, between the check and the install. A chunk of the snapshot being
//! installed is answered at once that the receiver holds all of it, without the lock; one
//! of the snapshot last installed since the node started, that it is installed, with the
//! vote the install answered. A chunk of another snapshot waits for the install.
//!
//! # Why a crash anywhere is safe
//!
//! - **While chunks come**: the file is not the snapshot; the store and the log are as
//!   they were. After a restart the receiver resumes from a prefix it synced.
//! - **Between the last chunk and the install**: the file is whole and synced under its
//!   receiving name. After a restart the receiver trusts it but its last `bound` bytes;
//!   the sender, asking whether it installed the snapshot, learns so, sends the rest
//!   again, and the receiver finds the file whole.
//! - **During the install**: as any install (the crate's module `machine`): the snapshot
//!   in place and the store not replaced yet makes the next opening install it again, as
//!   the snapshot is ahead of the store.
//! - **After the install, before its reply**: the reply is lost with the node. The
//!   restarted receiver no longer knows the snapshot (the file was renamed into place), so
//!   the sender, asking, sends it whole again; the consensus skips an install of what it
//!   already holds, and the file stays under its receiving name until a chunk of the next
//!   snapshot, or the next opening, removes it.
//!
//! # At the opening
//!
//! The opening of a group removes each file a crash left under a receiving name, unless
//! its header reads and names an entry after the last the store applied: that one is of a
//! snapshot the node still needs, and its transfer resumes from what the file holds. Any
//! other, of a snapshot the store holds already, or too short to say, is of no use, and
//! would stay until the next snapshot sent to the node (see `tidy`).

use std::fmt::Write as _;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use futures_util::StreamExt as _;
use futures_util::stream::FuturesOrdered;
use urd_env::{EntryKind, Env, File as _, Fs as _, OpenOptions};

use crate::links::{GroupId, LinkError, Links};
use crate::machine::GroupSnapshot;
use crate::network::SnapshotSending;
use crate::snapshot::{self, Header};
use crate::types::{LogId, Vote};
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
        wire::decode_reply(&reply).map_err(|error| LinkError::BadReply(error.to_string()))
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
        let ended = match round(&sending, &source, vote, have).await? {
            Round::Sent => await_install(&sending, &source, vote).await?,
            ended => ended,
        };
        match ended {
            Round::Installed(vote) => return Ok(vote),
            Round::Holds(holds) | Round::Lost(holds) => {
                stalls = if holds > have { 0 } else { stalls + 1 };
                if stalls >= MAX_STALLS {
                    return Err(LinkError::Timeout);
                }
                have = holds;
            }
            Round::Sent => unreachable!("an install awaited ends otherwise"),
        }
    }
}

/// How a round of sending ended.
enum Round {
    Installed(Vote),
    /// The receiver refused a chunk, and holds this much.
    Holds(u64),
    /// Every chunk was sent, and the last one's reply did not come in time, or said that
    /// the receiver is installing the snapshot.
    Sent,
    /// The receiver, asked whether it installed the snapshot, holds only this much of it:
    /// the last chunk was lost on its way, or the receiver restarted before it installed
    /// the snapshot.
    Lost(u64),
}

/// How long the sender waits between two questions to a receiver installing a snapshot.
const ASK_EVERY: Duration = Duration::from_millis(50);

/// Asks the receiver, with a chunk with no bytes, each question within the usual timeout,
/// whether it installed the snapshot, until it did or [`SnapshotSending::install`] runs out.
/// A receiver that holds less than the whole file restarted before it installed it: the
/// sender goes on from what it holds. No question is lost on a receiver that went down with
/// the last chunk: the next one reaches it once it is back.
async fn await_install<E: Env>(
    sending: &Sending,
    source: &Source<E>,
    vote: Vote,
) -> Result<Round, LinkError> {
    let deadline = tokio::time::Instant::now() + sending.settings.install;
    loop {
        if tokio::time::Instant::now() >= deadline {
            return Err(LinkError::Timeout);
        }
        tokio::time::sleep(ASK_EVERY).await;
        let question = chunk(sending, source, vote, 0, Vec::new());
        match sending.call(question, sending.timeout).await {
            Ok(Reply::Installed(vote)) => return Ok(Round::Installed(vote)),
            Ok(Reply::Have(have)) if have >= source.total => {}
            Ok(Reply::Have(have)) => return Ok(Round::Lost(have)),
            Ok(other) => return Err(refused(&other)),
            Err(LinkError::Timeout) => {}
            Err(error) => return Err(error),
        }
    }
}

/// Sends chunks from `have` on, at most a window of them in flight, until the receiver
/// installs the snapshot or refuses a chunk (then waits for the replies in flight), or the
/// last chunk's reply does not come within the usual timeout, or says that the receiver
/// installs the snapshot.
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
            let offset = next;
            in_flight.push_back(async move {
                let data = source
                    .read(offset, len)
                    .await
                    .map_err(|error| LinkError::Unreachable(error.to_string()))?;
                let chunk = chunk(sending, source, vote, offset, data);
                let replied = sending.call(chunk, sending.timeout).await;
                Ok::<_, LinkError>((end, replied))
            });
            next = end;
        }
        let Some(answered) = in_flight.next().await else {
            return Ok(Round::Holds(holds));
        };
        let (end, replied) = answered?;
        let last = end == source.total;
        match replied {
            Ok(Reply::Installed(vote)) => return Ok(Round::Installed(vote)),
            // The receiver holds the whole file and installs it: it answers the chunk once
            // it installed it, or says so to a chunk that comes while it installs.
            Ok(Reply::Have(have)) if last && have >= source.total => return Ok(Round::Sent),
            Err(LinkError::Timeout) if last => return Ok(Round::Sent),
            Ok(Reply::Have(have)) => {
                holds = holds.max(have);
                refused_one |= have < end;
            }
            Ok(other) => return Err(refused(&other)),
            Err(error) => return Err(error),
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
        other => LinkError::BadReply(format!("an unexpected reply: {other:?}")),
    }
}

/// What a group receives of a snapshot: see the [module documentation](self).
#[derive(Debug, Default)]
pub(crate) struct Receiver {
    state: tokio::sync::Mutex<Slot>,
    /// The id of the snapshot being installed, read without the lock, which the install
    /// holds.
    installing: std::sync::Mutex<Option<[u8; 32]>>,
}

#[derive(Debug, Default)]
struct Slot {
    receiving: Option<Receiving>,
    /// The last snapshot installed since the node started, or found no newer than what
    /// the node held, under the vote of its sender, which its install answered.
    installed: Option<([u8; 32], Vote)>,
}

/// Marks a snapshot as being installed while it lives.
struct Installing<'a>(&'a std::sync::Mutex<Option<[u8; 32]>>);

impl<'a> Installing<'a> {
    fn new(slot: &'a std::sync::Mutex<Option<[u8; 32]>>, id: [u8; 32]) -> Self {
        *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(id);
        Self(slot)
    }
}

impl Drop for Installing<'_> {
    fn drop(&mut self) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }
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
    /// The receiver holds this much of the file, from its start: all of it while it
    /// installs the snapshot.
    Have(u64),
    /// The snapshot is installed, and its install answered this vote.
    Installed(Vote),
}

/// Removes each file of a snapshot being received in `dir`, a group's directory, unless
/// its header reads and names an entry after `applied`, the last the store applied: see
/// the [module documentation](self#at-the-opening).
pub(crate) fn tidy<F: urd_env::Fs>(fs: &F, dir: &Path, applied: Option<LogId>) -> io::Result<()> {
    let entries = match fs.read_dir(dir) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        listed => listed?,
    };
    for entry in entries {
        let name = entry.name.to_string_lossy();
        if entry.kind != EntryKind::File || !name.starts_with(RECEIVING) {
            continue;
        }
        let path = dir.join(&entry.name);
        let ahead = snapshot::read_header(fs, &path)
            .is_ok_and(|header| header.last_applied.is_some() && header.last_applied > applied);
        if !ahead {
            fs.remove_file(&path)?;
        }
    }
    Ok(())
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
    /// starts where what the file holds ends; checks the file once whole, and installs it
    /// with `install`, which answers the vote or why it failed. `trust_all` is the planted
    /// bug that trusts a whole file left by a crash, and installs it unchecked.
    ///
    /// The install holds the lock, so no chunk touches the file while it is installed: a
    /// chunk of the snapshot being installed is told at once that the receiver holds all
    /// of it, and one of the snapshot last installed that it is installed.
    pub(crate) async fn receive<E, F, I>(
        &self,
        env: &E,
        dir: &Path,
        chunk: Chunk,
        trust_all: bool,
        install: F,
    ) -> Result<Received, String>
    where
        E: Env,
        F: FnOnce(PathBuf, Header) -> I,
        I: Future<Output = Result<Vote, String>>,
    {
        let installing = *self
            .installing
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if installing == Some(chunk.id) {
            return Ok(Received::Have(chunk.total));
        }
        let mut slot = self.state.lock().await;
        if let Some((id, vote)) = slot.installed
            && id == chunk.id
        {
            return Ok(Received::Installed(vote));
        }
        let (id, asked) = (chunk.id, chunk.vote);
        let whole = take(env, dir, &mut slot.receiving, chunk, trust_all)
            .await
            .map_err(|error| format!("receiving a snapshot: {error}"))?;
        let Some((path, header)) = whole else {
            let have = slot
                .receiving
                .as_ref()
                .map_or(0, |receiving| receiving.have);
            return Ok(Received::Have(have));
        };
        let marked = Installing::new(&self.installing, id);
        let vote = install(path, header).await?;
        drop(marked);
        // The consensus answers a higher vote, and installs nothing, to a sender whose vote
        // it no longer holds: only an install under the sender's vote is remembered, else
        // a later sender of the same snapshot would be told it is installed.
        if vote == asked {
            slot.installed = Some((id, vote));
        }
        Ok(Received::Installed(vote))
    }
}

/// Takes `chunk` into `receiving`, the file it is of, made or resumed if it is of another
/// snapshot: the file, whole and checked, with its header, once the chunk completes it.
async fn take<E: Env>(
    env: &E,
    dir: &Path,
    receiving: &mut Option<Receiving>,
    chunk: Chunk,
    trust_all: bool,
) -> io::Result<Option<(PathBuf, Header)>> {
    if receiving.as_ref().is_none_or(|held| held.id != chunk.id) {
        *receiving = None;
        let (fs, dir, id, bound) = (env.fs().clone(), dir.to_path_buf(), chunk.id, chunk.bound);
        let resumed = env
            .blocking(move || resume(&fs, &dir, &id, u64::from(bound), trust_all))
            .await?;
        *receiving = Some(resumed);
    }
    let Some(held) = receiving.as_mut() else {
        return Ok(None);
    };
    if !chunk.data.is_empty() && chunk.offset == held.have {
        let end = chunk.offset + chunk.data.len() as u64;
        if end > chunk.total {
            return Err(io::Error::other("a chunk past the end of its snapshot"));
        }
        let (fs, path) = (env.fs().clone(), held.path.clone());
        env.blocking(move || -> io::Result<()> {
            let file = fs.open(&path, &OpenOptions::read_write())?;
            file.write_all_at(&chunk.data, chunk.offset)?;
            file.sync_data()
        })
        .await?;
        held.have = end;
    }
    if held.have < chunk.total {
        return Ok(None);
    }
    let (fs, path) = (env.fs().clone(), held.path.clone());
    let checked = env
        .blocking(move || {
            if trust_all {
                snapshot::read_header(&fs, &path)
            } else {
                snapshot::verify(&fs, &path)
            }
        })
        .await;
    let path = held.path.clone();
    *receiving = None;
    if let Ok(header) = checked {
        Ok(Some((path, header)))
    } else {
        let fs = env.fs().clone();
        env.blocking(move || fs.remove_file(&path)).await?;
        Ok(None)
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
