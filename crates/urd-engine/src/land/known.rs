//! Step 5 of the ladder on a server: resolutions learned from the ref's own landed history.
//!
//! A server sees no one settle a conflict, so it learns from what it saw itself:
//!
//! 1. It **refuses** a land for files its merge left in conflict, and remembers each such
//!    file for the workspace: its path, the ref, the tree of the ref's head it merged
//!    against (whose attributes file gave the rules), and the contents of the three sides
//!    ([`RefusedFile`]), not the conflicts, which are made again from them. At most
//!    [`KnownLimits::refused_files`] files a workspace, the oldest going first; a newer
//!    refusal replaces a file's record. One value per workspace, written in the refusal's own
//!    path: one read and one transaction, on the condition that the workspace is still where
//!    the refused land found it.
//! 2. The same workspace later **lands** onto that ref with those files settled (its author
//!    synced, settled, landed again). The land reads the records with its records of landed
//!    changesets, in the same read, and removes them in its transaction: a land that has
//!    none makes no call more. What it landed of each recorded file its stack changed waits,
//!    in the engine's memory, for the task that learns ([`Engine::learn`]), told once the
//!    transaction committed ([`Engine::on_learn`]): learning never holds a land back, nor
//!    fails one.
//! 3. That task makes the refused merge again (the ladder's steps that need no command and
//!    no worker: the lines that align again, the rules of the attributes of the tree merged
//!    against; the syntax-tree step did not settle the file then, or the land would not have
//!    been refused, so its pieces are the same), its sides read in the workspace's bubble,
//!    where the side of the workspace that never landed is, and reads back from the file as
//!    it landed
//!    what took each conflict's place, where that place is certain
//!    ([`Resolution::learn`]). It keeps each resolution **for that ref**, by the hash of the
//!    path and of the conflict's three sides ([`known_hash`]): at most
//!    [`KnownLimits::resolutions`] and [`KnownLimits::bytes`] a ref, the oldest going first,
//!    each of at most [`MAX_KNOWN_RESOLUTION`] bytes.
//! 4. A later land onto the ref whose merge leaves a conflict of the same path and sides is
//!    settled by it, at step 5, looked up for the conflicts the steps before left, in one read
//!    ([`settle`]); the land names step `known` for the file.
//!
//! So every resolution a land uses came from a file that landed on that ref, settled by
//! someone allowed to write it, and that anyone who reads the ref reads: never from another
//! ref, another repository, a workspace that never landed, nor from what a client sends.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use urd_env::Env;
use urd_meta::{Cond, KeyRange, MetaBackend, Outcome, Txn, Write};
use urd_store::{BubbleId, Namespace, ObjectBackend};
use urd_text::{Attributes, Known, Ladder, MergeRule, Resolution, Sides};
use urd_types::Hash;
use urd_types::changeset::FileKind;
use urd_types::id::{ChangesetId, ContentId, TreeId};
use urd_types::path::RepoPath;
use urd_types::tree::Entry;

use super::{LandRequest, MAX_MERGE_BYTES, Stacked};
use crate::merge::read_attributes;
use crate::state::{
    KnownCount, KnownOrder, KnownResolution, RefusedFile, decode_known_count,
    decode_land_conflicts, encode_known_count, encode_land_conflicts, known_count_key, known_hash,
    known_key, known_order_key, known_order_prefix, land_conflicts_key, workspace_key,
};
use crate::{Engine, Error, MAX_MERGE_LINES, RefName, RegionMap, RepoApi};

/// The most files whose conflicts a workspace's refused lands keep, unless the engine is
/// told otherwise ([`KnownLimits::refused_files`]): past it, the oldest go.
pub const MAX_REFUSED_FILES: usize = 256;

/// The most resolutions a ref keeps, unless the engine is told otherwise
/// ([`KnownLimits::resolutions`]): past it, the oldest go.
pub const MAX_KNOWN: usize = 100_000;

/// The most bytes the resolutions of a ref take together, unless the engine is told
/// otherwise ([`KnownLimits::bytes`]): past it, the oldest go.
pub const MAX_KNOWN_BYTES: u64 = 64 << 20;

/// The largest resolution a ref keeps: the lines that took a conflict's place, at most
/// 64 KiB.
pub const MAX_KNOWN_RESOLUTION: usize = 64 << 10;

/// How long one run of [`Engine::learn`] learns: what waits past it, the next run learns.
pub const LEARN_TIME: Duration = Duration::from_secs(10);

/// The most lands an engine keeps to learn from, waiting for its task: past it, the oldest
/// go, unlearned.
pub const MAX_LESSONS: usize = 256;

/// The most bytes the files of a workspace's refused lands take, as [`RefusedFile::size`]
/// counts them: past them the oldest go, so that the value stays well within a value of the
/// metadata store, however long the paths.
const MAX_REFUSED_BYTES: usize = 512 << 10;

/// The most conflicts of one file looked up at step 5: the others are left.
const MAX_LOOKED_UP: usize = 512;

/// The most resolutions one transaction keeps, and their bytes: within a transaction's
/// operations and bytes, with what it drops.
const KEEP_CHUNK: usize = 64;
const KEEP_CHUNK_BYTES: usize = 1 << 20;

/// The most resolutions one transaction drops.
const MAX_DROPPED: usize = 400;

/// How many times a write of the records or of the resolutions reads again and tries again,
/// when another wrote the same keys meanwhile.
const ATTEMPTS: usize = 4;

/// The bounds of what an engine remembers of refused lands and learns from lands
/// ([`Engine::with_known_limits`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct KnownLimits {
    /// The most files a workspace's refused lands keep the conflicts of, the oldest going
    /// first: 0 remembers none, and so learns nothing.
    pub refused_files: usize,
    /// The most resolutions a ref keeps, the oldest going first.
    pub resolutions: usize,
    /// The most bytes the resolutions of a ref take together, the oldest going first.
    pub bytes: u64,
}

impl Default for KnownLimits {
    /// [`MAX_REFUSED_FILES`], [`MAX_KNOWN`] and [`MAX_KNOWN_BYTES`].
    fn default() -> Self {
        Self {
            refused_files: MAX_REFUSED_FILES,
            resolutions: MAX_KNOWN,
            bytes: MAX_KNOWN_BYTES,
        }
    }
}

/// What a run of [`Engine::learn`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Learnt {
    /// The lands it learned from.
    pub lands: usize,
    /// The resolutions it kept.
    pub kept: usize,
    /// The lands left waiting, for the next run.
    pub left: usize,
}

/// What a land left to learn from: what it landed onto `onto`, ending at `tip`, of each of
/// `files`, files of the refused lands of its workspace onto that ref, which its stack
/// changed; and the bubble of the workspace, if it has one, which holds the sides of those
/// files that never landed.
#[derive(Clone, Debug)]
pub(crate) struct Lesson {
    onto: RefName,
    tip: ChangesetId,
    files: Vec<RefusedFile>,
    bubble: Option<BubbleId>,
}

/// What an engine and its clones share to learn: the lands waiting, what to tell when one
/// comes, and the bounds.
#[derive(Clone, Default)]
pub(crate) struct Learning {
    lessons: Arc<Mutex<VecDeque<Lesson>>>,
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
    pub(crate) limits: KnownLimits,
}

impl Learning {
    /// Tells `wake` each time a land leaves something to learn.
    pub(crate) fn on_learn(&mut self, wake: Arc<dyn Fn() + Send + Sync>) {
        self.wake = Some(wake);
    }

    /// Keeps what the members `landing` of a round that committed leave to learn, for the
    /// task that learns, and tells it, if any left some.
    pub(super) fn queue(&self, landing: &mut [(usize, super::Prepared)]) {
        let lessons: Vec<Lesson> = landing
            .iter_mut()
            .filter_map(|(_, prepared)| prepared.lesson.take())
            .collect();
        if lessons.is_empty() {
            return;
        }
        {
            let mut waiting = self.lock();
            waiting.extend(lessons);
            while waiting.len() > MAX_LESSONS {
                waiting.pop_front();
            }
        }
        if let Some(wake) = &self.wake {
            wake();
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, VecDeque<Lesson>> {
        // Each change under the lock is one step: a panic leaves it whole.
        self.lessons.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Remembers `refused`, the files the merge of the land `request` left in conflict, for its
/// workspace, if the workspace is still at the version the land expected: a newer record of
/// a path replaces the older, and past the bounds the oldest go. A record that does not
/// read is replaced.
///
/// # Errors
///
/// If the store fails: the caller answers the refusal all the same.
pub(super) async fn remember<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    request: &LandRequest,
    refused: Vec<RefusedFile>,
) -> Result<(), Error> {
    let most = engine.landing.learning.limits.refused_files;
    if refused.is_empty() || most == 0 {
        return Ok(());
    }
    let key = land_conflicts_key(&request.workspace);
    let workspace = workspace_key(&request.workspace);
    for _ in 0..ATTEMPTS {
        let read = engine.meta.get(&key).await.map_err(Error::meta)?;
        let (mut files, condition) = match read.value {
            None => (Vec::new(), Cond::Absent(key.clone())),
            Some(entry) => (
                decode_land_conflicts(&key, &entry.value).unwrap_or_default(),
                Cond::VersionEq(key.clone(), entry.version),
            ),
        };
        added(&mut files, &refused, most);
        let txn = Txn::new(
            vec![
                Cond::VersionEq(workspace.clone(), request.expected),
                condition,
            ],
            vec![Write::Put(key.clone(), encode_land_conflicts(&files))],
        );
        match engine.meta.txn(txn).await.map_err(Error::meta)? {
            Outcome::Committed { .. } => return Ok(()),
            // The workspace moved: the stack refused is no longer its own.
            Outcome::Conflict { failed } if failed.contains(&0) => return Ok(()),
            // Another refusal of the workspace wrote its records meanwhile: read again.
            Outcome::Conflict { .. } => {}
        }
    }
    Ok(())
}

/// `files` with `refused` added, the newest: a file of the same path goes, and past `most`
/// files or [`MAX_REFUSED_BYTES`] the oldest go.
fn added(files: &mut Vec<RefusedFile>, refused: &[RefusedFile], most: usize) {
    files.retain(|kept| !refused.iter().any(|file| file.path == kept.path));
    files.extend(refused.iter().cloned());
    let mut drop = files.len().saturating_sub(most);
    let mut bytes: usize = files.iter().skip(drop).map(RefusedFile::size).sum();
    // The newest stays, whatever its size: a path is far shorter than the bound.
    while bytes > MAX_REFUSED_BYTES
        && drop + 1 < files.len()
        && let Some(file) = files.get(drop)
    {
        bytes -= file.size();
        drop += 1;
    }
    files.drain(..drop);
}

/// What a land of `stack`, from its workspace whose refused lands left `files` and whose
/// bubble is `bubble`, landed onto `onto` up to `tip`, leaves to learn: the files of those
/// refused lands onto that ref that the stack changed.
pub(super) fn lesson(
    onto: &RefName,
    (stack, bubble): (&[Stacked], Option<BubbleId>),
    files: Vec<RefusedFile>,
    tip: ChangesetId,
) -> Option<Lesson> {
    let changed: BTreeSet<&RepoPath> = stack
        .iter()
        .flat_map(|stacked| stacked.changes.keys())
        .collect();
    let files: Vec<RefusedFile> = files
        .into_iter()
        .filter(|file| file.onto == *onto && changed.contains(&file.path))
        .collect();
    (!files.is_empty()).then(|| Lesson {
        onto: onto.clone(),
        tip,
        files,
        bubble,
    })
}

/// Resolutions read from the store for the conflicts of one file, by their hashes.
struct Found(BTreeMap<Hash, Vec<u8>>);

impl Known for Found {
    fn get(&self, path: &str, sides: Sides<'_>) -> Option<Vec<u8>> {
        self.0
            .get(&known_hash(path, sides))
            .or_else(|| self.0.get(&known_hash(path, sides.swapped())))
            .cloned()
    }
}

/// Step 5 for the merge of the file at `path` of a land onto `onto`, once the steps before
/// left conflicts in `resolution`: each conflict whose resolution the ref keeps, as its sides
/// come or swapped, settled by it. One read of the store, for the first
/// [`MAX_LOOKED_UP`] conflicts; a resolution that does not read is none.
///
/// # Errors
///
/// If the store fails.
pub(crate) async fn settle<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    onto: &RefName,
    path: &RepoPath,
    resolution: &mut Resolution,
) -> Result<(), Error> {
    let hashes: Vec<Hash> = resolution
        .hunks()
        .take(MAX_LOOKED_UP)
        .flat_map(|sides| {
            [
                known_hash(path.as_str(), sides),
                known_hash(path.as_str(), sides.swapped()),
            ]
        })
        .collect();
    if hashes.is_empty() {
        return Ok(());
    }
    let keys: Vec<Vec<u8>> = hashes.iter().map(|hash| known_key(onto, hash)).collect();
    let read = engine
        .meta
        .get_many(keys.clone())
        .await
        .map_err(Error::meta)?
        .value;
    let found: BTreeMap<Hash, Vec<u8>> = hashes
        .into_iter()
        .zip(keys)
        .zip(read)
        .filter_map(|((hash, key), entry)| {
            let known = KnownResolution::decode(&key, &entry?.value).ok()?;
            Some((hash, known.lines))
        })
        .collect();
    if !found.is_empty() {
        resolution.settle_known(path.as_str(), &Found(found));
    }
    Ok(())
}

/// Learns from the lands that wait, for at most [`LEARN_TIME`]. See [`Engine::learn`].
pub(crate) async fn learn<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
) -> Result<Learnt, Error> {
    let learning = &engine.landing.learning;
    let limit = i64::try_from(LEARN_TIME.as_millis()).unwrap_or(i64::MAX);
    let deadline = engine.millis().saturating_add(limit);
    let mut learnt = Learnt::default();
    let mut regions = None;
    loop {
        if engine.millis() >= deadline {
            break;
        }
        let Some(lesson) = learning.lock().pop_front() else {
            break;
        };
        learnt.lands += 1;
        if regions.is_none() {
            regions = Some(engine.read_regions().await?.0);
        }
        let Some(map) = &regions else {
            break;
        };
        let found = lessons_of(engine, map, &lesson, deadline).await?;
        learnt.kept += keep(engine, &lesson.onto, found).await?;
    }
    learnt.left = learning.lock().len();
    Ok(learnt)
}

/// The resolutions the land of `lesson` teaches, by their hashes, under `regions`: for each
/// of its files, the refused merge made again, and what took each conflict's place in the
/// file as it landed, where that place is certain. A file whose versions can't be read, or
/// that grew too large to merge, teaches nothing; nor does any once `deadline` passed.
async fn lessons_of<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    regions: &RegionMap,
    lesson: &Lesson,
    deadline: i64,
) -> Result<Vec<(Hash, Vec<u8>)>, Error> {
    let tip = engine.tree_of(lesson.tip).await?;
    // The sides that never landed, the workspace's as it was refused, are in its bubble.
    let sides = engine.in_bubble(lesson.bubble);
    let mut rules: BTreeMap<TreeId, Option<Arc<Attributes>>> = BTreeMap::new();
    let mut found = Vec::new();
    for file in &lesson.files {
        if engine.millis() >= deadline {
            break;
        }
        let attributes = if let Some(attributes) = rules.get(&file.against) {
            attributes.clone()
        } else {
            let read = read_attributes(engine, regions, Some(file.against)).await?;
            rules.insert(file.against, read.clone());
            read
        };
        let regenerated = attributes.as_ref().is_some_and(|attributes| {
            matches!(
                attributes.rules(file.path.as_str()).merge,
                Some(MergeRule::Regenerate(_))
            )
        });
        if regenerated {
            continue;
        }
        let Some(landed) = landed(engine, tip, &file.path).await? else {
            continue;
        };
        let ns = regions.namespace_of(&file.path);
        let (Some(base), Some(ours), Some(theirs), Some(landed)) = (
            side(&sides, &ns, file.base).await?,
            side(&sides, &ns, Some(file.ours)).await?,
            side(&sides, &ns, Some(file.theirs)).await?,
            side(&sides, &ns, Some(landed)).await?,
        ) else {
            continue;
        };
        let too_large = [&base, &ours, &theirs, &landed].iter().any(|bytes| {
            u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_MERGE_BYTES
                || bytecount(bytes) > MAX_MERGE_LINES
        });
        if too_large {
            continue;
        }
        let ladder = Ladder {
            attributes: attributes.as_deref(),
            ..Ladder::default()
        };
        let Ok(refused) = ladder.resolve(file.path.as_str(), &base, &ours, &theirs) else {
            continue;
        };
        for learned in refused.learn(&landed) {
            if learned.resolution.len() > MAX_KNOWN_RESOLUTION {
                continue;
            }
            let sides = Sides {
                base: &learned.base,
                ours: &learned.ours,
                theirs: &learned.theirs,
            };
            found.push((known_hash(file.path.as_str(), sides), learned.resolution));
        }
    }
    Ok(found)
}

/// The contents of the file at `path` in the tree `tree`, if a file of text may be there:
/// a regular or executable file.
async fn landed<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    tree: TreeId,
    path: &RepoPath,
) -> Result<Option<ContentId>, Error> {
    Ok(match engine.lookup(tree, path).await? {
        Some(Entry::File {
            content,
            kind: FileKind::Regular | FileKind::Executable,
            ..
        }) => Some(content),
        _ => None,
    })
}

/// The contents `id` in the namespace `ns`, empty for none, as a merge reads a side; none
/// for contents missing or refused.
///
/// # Errors
///
/// If the store fails.
async fn side<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    ns: &Namespace,
    id: Option<ContentId>,
) -> Result<Option<Vec<u8>>, Error> {
    let Some(id) = id else {
        return Ok(Some(Vec::new()));
    };
    match engine.read_content_in(ns, id).await {
        Ok(bytes) => Ok(bytes),
        Err(Error::Refused(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

/// How many lines `bytes` hold, as the merge counts them.
#[allow(
    clippy::naive_bytecount,
    reason = "one count for each file learned from, which no dependency is worth"
)]
fn bytecount(bytes: &[u8]) -> usize {
    let breaks = bytes.iter().filter(|&&byte| byte == b'\n').count();
    breaks + usize::from(bytes.last().is_some_and(|&byte| byte != b'\n'))
}

/// Keeps `found`, resolutions by their hashes, for `onto`, the newest: a resolution kept
/// already takes its new lines and a new place; then the oldest go past the bounds. Gives
/// how many it kept. Each transaction writes whole resolutions, their places and the count.
async fn keep<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    onto: &RefName,
    found: Vec<(Hash, Vec<u8>)>,
) -> Result<usize, Error> {
    // One resolution a hash: the last found.
    let mut seen = BTreeSet::new();
    let mut found: Vec<(Hash, Vec<u8>)> = found
        .into_iter()
        .rev()
        .filter(|(hash, _)| seen.insert(*hash))
        .collect();
    found.reverse();
    if found.is_empty() {
        return Ok(0);
    }
    let mut kept = 0;
    let mut chunk = Vec::new();
    let mut bytes = 0;
    for one in found {
        if chunk.len() == KEEP_CHUNK || bytes + one.1.len() > KEEP_CHUNK_BYTES {
            kept += keep_chunk(engine, onto, &chunk).await?;
            chunk.clear();
            bytes = 0;
        }
        bytes += one.1.len();
        chunk.push(one);
    }
    kept += keep_chunk(engine, onto, &chunk).await?;
    trim(engine, onto).await?;
    Ok(kept)
}

/// Keeps the resolutions `chunk` for `onto` in one transaction, on the condition of the
/// version of the count: how many.
async fn keep_chunk<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    onto: &RefName,
    chunk: &[(Hash, Vec<u8>)],
) -> Result<usize, Error> {
    if chunk.is_empty() {
        return Ok(0);
    }
    let count_key = known_count_key(onto);
    for _ in 0..ATTEMPTS {
        let mut keys = vec![count_key.clone()];
        keys.extend(chunk.iter().map(|(hash, _)| known_key(onto, hash)));
        let mut read = engine
            .meta
            .get_many(keys)
            .await
            .map_err(Error::meta)?
            .value
            .into_iter();
        let (mut count, condition) = match read.next().flatten() {
            None => (KnownCount::default(), Cond::Absent(count_key.clone())),
            Some(entry) => (
                decode_known_count(&count_key, &entry.value)?,
                Cond::VersionEq(count_key.clone(), entry.version),
            ),
        };
        let mut writes = Vec::with_capacity(3 * chunk.len() + 1);
        for ((hash, lines), old) in chunk.iter().zip(read) {
            let key = known_key(onto, hash);
            if let Some(old) = old {
                let old = KnownResolution::decode(&key, &old.value)?;
                writes.push(Write::Delete(known_order_key(onto, old.place)));
                count.count = count.count.saturating_sub(1);
                count.bytes = count.bytes.saturating_sub(len(&old.lines));
            }
            let place = count.next;
            count.next += 1;
            count.count += 1;
            count.bytes += len(lines);
            let resolution = KnownResolution {
                place,
                lines: lines.clone(),
            };
            writes.push(Write::Put(key, resolution.encode()));
            let order = KnownOrder {
                hash: *hash,
                len: len(lines),
            };
            writes.push(Write::Put(known_order_key(onto, place), order.encode()));
        }
        writes.push(Write::Put(count_key.clone(), encode_known_count(&count)));
        match engine
            .meta
            .txn(Txn::new(vec![condition], writes))
            .await
            .map_err(Error::meta)?
        {
            Outcome::Committed { .. } => return Ok(chunk.len()),
            Outcome::Conflict { .. } => {}
        }
    }
    Err(Error::Refused(crate::Refusal::ChangedDuringCall))
}

/// The length of `lines`, as the count keeps it.
fn len(lines: &[u8]) -> u64 {
    u64::try_from(lines.len()).unwrap_or(u64::MAX)
}

/// Drops the oldest resolutions of `onto` until it keeps no more than the bounds, at most
/// [`MAX_DROPPED`] a transaction, each on the condition of the version of the count.
async fn trim<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    onto: &RefName,
) -> Result<(), Error> {
    let limits = engine.landing.learning.limits;
    let most = u64::try_from(limits.resolutions).unwrap_or(u64::MAX);
    let count_key = known_count_key(onto);
    let prefix = known_order_prefix(onto);
    let mut tries = 0;
    loop {
        let read = engine.meta.get(&count_key).await.map_err(Error::meta)?;
        let Some(entry) = read.value else {
            return Ok(());
        };
        let mut count = decode_known_count(&count_key, &entry.value)?;
        if count.count <= most && count.bytes <= limits.bytes {
            return Ok(());
        }
        let oldest = engine
            .meta
            .scan(KeyRange::prefix(&prefix), MAX_DROPPED)
            .await
            .map_err(Error::meta)?
            .value;
        let mut writes = Vec::new();
        for (key, place) in oldest {
            if count.count <= most && count.bytes <= limits.bytes {
                break;
            }
            let place = KnownOrder::decode(&key, &place.value)?;
            writes.push(Write::Delete(key));
            writes.push(Write::Delete(known_key(onto, &place.hash)));
            count.count = count.count.saturating_sub(1);
            count.bytes = count.bytes.saturating_sub(place.len);
        }
        if writes.is_empty() {
            return Ok(());
        }
        writes.push(Write::Put(count_key.clone(), encode_known_count(&count)));
        let txn = Txn::new(
            vec![Cond::VersionEq(count_key.clone(), entry.version)],
            writes,
        );
        match engine.meta.txn(txn).await.map_err(Error::meta)? {
            Outcome::Committed { .. } => tries = 0,
            Outcome::Conflict { .. } => {
                tries += 1;
                if tries == ATTEMPTS {
                    return Err(Error::Refused(crate::Refusal::ChangedDuringCall));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str) -> RefusedFile {
        RefusedFile {
            path: RepoPath::new(path).unwrap_or_else(|_| unreachable!()),
            onto: RefName::new("main").unwrap_or_else(|_| unreachable!()),
            against: TreeId::from_hash(Hash::from_bytes([1; 32])),
            base: None,
            ours: ContentId::of(path.as_bytes()),
            theirs: ContentId::of(b"theirs"),
        }
    }

    fn paths(files: &[RefusedFile]) -> Vec<&str> {
        files.iter().map(|file| file.path.as_str()).collect()
    }

    #[test]
    fn a_newer_record_of_a_path_replaces_the_older_and_the_oldest_go_past_the_bound() {
        let mut files = Vec::new();
        added(&mut files, &[file("a"), file("b")], 3);
        added(&mut files, &[file("a")], 3);
        assert_eq!(paths(&files), ["b", "a"]);
        added(&mut files, &[file("c"), file("d")], 3);
        assert_eq!(paths(&files), ["a", "c", "d"]);
    }

    #[test]
    fn records_of_long_paths_stay_within_their_bytes() {
        let long = "d/".repeat(1000);
        let refused: Vec<RefusedFile> = (0..MAX_REFUSED_FILES)
            .map(|n| file(&format!("{long}{n}")))
            .collect();
        let mut files = Vec::new();
        added(&mut files, &refused, MAX_REFUSED_FILES);
        assert!(files.len() < MAX_REFUSED_FILES);
        assert!(files.iter().map(RefusedFile::size).sum::<usize>() <= MAX_REFUSED_BYTES);
        assert_eq!(files.last(), refused.last());
        assert!(encode_land_conflicts(&files).len() < 1 << 20);
    }

    /// The conflicts of the file of the measurement of step 5.
    const CONFLICTS: usize = 20;

    /// What step 5 costs a land's file of 20 conflicts, over `urd-local` with every write
    /// durable: the ref keeps the resolution of each, and the lookup reads them all and
    /// settles the file, timed alone, 201 times. A measurement, run by hand in release:
    ///
    /// ```text
    /// cargo test --release -p urd-engine --lib -- --ignored --nocapture land::known::
    /// ```
    ///
    /// The repository is made in the folder for temporary files, and removed after.
    #[test]
    #[ignore = "a measurement, run by hand in release"]
    #[allow(
        clippy::disallowed_methods,
        reason = "a measurement on the real disk, in the folder for temporary files"
    )]
    fn step_five_settles_the_twenty_conflicts_of_a_file_in_one_read() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .unwrap();
        let dir = std::env::temp_dir().join("urd-step-five-speed");
        if dir.exists() {
            std::fs::remove_dir_all(&dir).unwrap();
        }
        runtime.block_on(async {
            let env = urd_env::RealEnv::new();
            let local = urd_local::Local::init(env.clone(), &dir, urd_local::Options::default())
                .await
                .unwrap();
            let (engine, _) = Engine::init(env, local.clone(), local.meta().clone())
                .await
                .unwrap();
            let onto = RefName::new("main").unwrap();
            let path = RepoPath::new("src/lib.rs").unwrap();
            // Blocks of 8 lines, the first of each changed on both sides.
            let file = |side: &str| {
                let mut file = Vec::new();
                for n in 0..CONFLICTS {
                    file.extend_from_slice(format!("fn f{n}(){side}\n").as_bytes());
                    file.extend_from_slice(b"1\n2\n3\n4\n5\n6\n7\n");
                }
                file
            };
            let (base, ours, theirs) = (file(""), file(" // a stack"), file(" // the ref"));
            let resolution = Ladder::default()
                .resolve(path.as_str(), &base, &ours, &theirs)
                .unwrap();
            assert_eq!(resolution.hunks().count(), CONFLICTS);
            let found = resolution
                .hunks()
                .map(|sides| (known_hash(path.as_str(), sides), b"settled\n".to_vec()))
                .collect();
            assert_eq!(keep(&engine, &onto, found).await.unwrap(), CONFLICTS);
            let mut times = Vec::new();
            for _ in 0..201 {
                let mut settled = resolution.clone();
                let start = tokio::time::Instant::now();
                settle(&engine, &onto, &path, &mut settled).await.unwrap();
                times.push(start.elapsed());
                assert!(settled.is_clean());
            }
            times.sort();
            println!(
                "summary: step 5 settles the {CONFLICTS} conflicts of a file in a median of \
                 {:?} (fastest {:?}, slowest {:?})",
                times[times.len() / 2],
                times[0],
                times[times.len() - 1]
            );
        });
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
