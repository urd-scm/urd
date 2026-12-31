//! The model of the ref, kept outside the simulated disk, and the checks of the rules of
//! landing against it.
//!
//! Each check reads first, then compares and moves the model without a pause: a power cut
//! in the middle of the reads leaves the model as it was, for the next opening to check from.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::future::Future;
use std::ops::Bound;
use std::pin::Pin;

use urd_derive::{RootTree, derived};
use urd_engine::state::{KnownResolution, RefLogEntry, known_hash, known_prefix, ref_log_prefix};
use urd_engine::{Conflict, ConflictKind, Engine, LandMergedFile, LandRequest, Landed, RepoApi};
use urd_env::sim::SimEnv;
use urd_local::Local;
use urd_meta::{APPEND_SUFFIX_LEN, KeyRange, MetaBackend, append_key};
use urd_store::StoreFetch;
use urd_store::{ObjectBackend, ObjectBackendExt};
use urd_text::{Attributes, Known, Ladder, Resolution, Sides, Step};
use urd_types::Hash;
use urd_types::changeset::{Changeset, FileChange, FileChanges};
use urd_types::id::{ChangeId, ChangesetId, ContentId, TreeId};
use urd_types::path::RepoPath;
use urd_types::tree::{Entry, Tree};

use super::agent::{self, CHANGELOG, MANIFEST, TOOLS, VERSION};
use super::{Meant, Phase, Record, RefusedSides, Shared, lock, main_ref};
use crate::common::files::walk;

type Eng<M> = Engine<SimEnv, Local<SimEnv>, M>;

/// A check's future, its type erased: so that the lander's task, generic over the metadata
/// store, is seen to be `Send`.
type Boxed<'a> = Pin<Box<dyn Future<Output = Result<(), Unavailable>> + Send + 'a>>;

/// How many lands the model checks between two comparisons of the head's whole tree.
const TREE_EVERY: usize = 500;

/// The ref as the model has it: what the entries of its log checked so far left.
#[derive(Debug, Default)]
pub(crate) struct Model {
    /// Whether it holds the making of the ref.
    started: bool,
    /// The revision of the last entry checked, and the head it left.
    pub(crate) revision: u64,
    head: Option<ChangesetId>,
    /// The tree of the head, as read when it was checked.
    tree: Option<TreeId>,
    /// Each entry checked, by its revision, as its bytes were.
    entries: Vec<(u64, Vec<u8>)>,
    /// The place of each changeset of the ref's history on it: the first 0.
    positions: BTreeMap<ChangesetId, u64>,
    /// The files of the head, and the bytes of the shared ones.
    files: BTreeMap<RepoPath, ContentId>,
    shared: BTreeMap<RepoPath, Vec<u8>>,
    /// Where each path last changed on the ref, and each line of the manifest changed.
    last_change: BTreeMap<RepoPath, u64>,
    manifest_lines: Vec<(u64, usize)>,
    /// Each changeset landed, and what it became; each change id on the ref.
    landed: BTreeMap<ChangesetId, ChangesetId>,
    change_ids: BTreeSet<ChangeId>,
    /// What each land was, as its entry says, by its workspace and version.
    lands: BTreeMap<(String, u64), Fact>,
    /// Lands checked since the head's whole tree was last compared.
    since_tree: usize,
    /// Each version of each shared file on the ref, by the place where it landed; and the
    /// bytes of each version of the tools.
    history: BTreeMap<RepoPath, Vec<(u64, ContentId)>>,
    tools: Vec<(u64, Vec<u8>)>,
    /// The resolutions the ref may have learned, by their hashes: what the model learns
    /// again from each file a workspace landed after it was refused for it. An entry's
    /// lessons are added once it is checked whole: while an entry is checked, these are what
    /// the ref's history taught before it.
    derivable: Taught,
}

/// Resolutions by their hashes, each hash with every resolution the ref's history taught
/// for it.
type Taught = BTreeMap<Hash, BTreeSet<Vec<u8>>>;

/// The most ways to settle the clashes of one file that a replay tries.
const WAYS: usize = 4_096;

/// The resolutions the ref keeps, by their hashes.
pub(crate) type Kept = BTreeMap<Hash, Vec<u8>>;

/// The resolutions the ref keeps, looked up as a server looks them up: by the path and the
/// clash's sides, as they come, then swapped.
struct KeptResolutions<'a>(&'a Kept);

impl Known for KeptResolutions<'_> {
    fn get(&self, path: &str, sides: Sides<'_>) -> Option<Vec<u8>> {
        self.0
            .get(&known_hash(path, sides))
            .or_else(|| self.0.get(&known_hash(path, sides.swapped())))
            .cloned()
    }
}

/// A land, as the ref's log has it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Fact {
    revision: u64,
    previous: u64,
    before: ChangesetId,
    after: ChangesetId,
    pairs: Vec<(ChangesetId, ChangesetId)>,
    squashed: bool,
    merged: Vec<LandMergedFile>,
}

/// An answer an agent got, checked once the model holds what it answers about.
#[derive(Clone, Debug)]
pub(crate) enum Answer {
    /// Landed.
    Landed {
        request: LandRequest,
        landed: Box<Landed>,
    },
    /// Refused for paths that clash, the stack of top `top`; `theirs`, the ref's side of
    /// each file the server remembered.
    Refused {
        top: ChangesetId,
        conflicts: Vec<Conflict>,
        theirs: Vec<(RepoPath, ContentId)>,
    },
}

/// Why a check could not run: the repository failed under it.
#[derive(Debug)]
pub(crate) struct Unavailable;

/// An entry of the ref's log, and what its check reads.
struct Read {
    revision: u64,
    bytes: Vec<u8>,
    entry: Option<RefLogEntry>,
    changesets: BTreeMap<ChangesetId, ReadChangeset>,
}

/// A changeset a land made, as read.
struct ReadChangeset {
    changeset: Changeset,
    changes: BTreeMap<RepoPath, FileChange>,
    /// The entry of its tree at each path it changes.
    entries: BTreeMap<RepoPath, Option<Entry>>,
    /// The bytes it writes at each path its land merged.
    merged: BTreeMap<RepoPath, Vec<u8>>,
}

/// The revision an appended key ends with.
fn revision_of(key: &[u8]) -> u64 {
    let suffix: [u8; APPEND_SUFFIX_LEN] = key[key.len() - APPEND_SUFFIX_LEN..].try_into().unwrap();
    u64::from_be_bytes(suffix)
}

/// The entries of the ref's log after revision `after`, as their bytes are.
async fn log_after<M: MetaBackend>(
    local: &Local<SimEnv>,
    _: &Eng<M>,
    after: Option<u64>,
) -> Result<Vec<(u64, Vec<u8>)>, Unavailable> {
    let prefix = ref_log_prefix(&main_ref());
    let start = match after {
        Some(revision) => Bound::Excluded(append_key(&prefix, revision)),
        None => Bound::Included(append_key(&prefix, 0)),
    };
    let range = KeyRange::new(start, Bound::Included(append_key(&prefix, u64::MAX)));
    let read = local
        .meta()
        .scan(range, usize::MAX)
        .await
        .map_err(|_| Unavailable)?;
    Ok(read
        .value
        .into_iter()
        .map(|(key, entry)| (revision_of(&key), entry.value))
        .collect())
}

/// The resolutions the ref keeps.
async fn read_known(local: &Local<SimEnv>) -> Result<Kept, Unavailable> {
    let prefix = known_prefix(&main_ref());
    let mut end = prefix.clone();
    end.extend([0xff; 33]);
    let range = KeyRange::new(Bound::Included(prefix.clone()), Bound::Included(end));
    let read = local
        .meta()
        .scan(range, usize::MAX)
        .await
        .map_err(|_| Unavailable)?;
    let mut kept = Kept::new();
    for (key, entry) in read.value {
        let Ok(hash) = <[u8; 32]>::try_from(&key[prefix.len()..]) else {
            continue;
        };
        if let Ok(known) = KnownResolution::decode(&key, &entry.value) {
            kept.insert(Hash::from_bytes(hash), known.lines);
        }
    }
    Ok(kept)
}

/// Reads what the check of the entry `bytes` of `revision` needs: the changesets its lands
/// made, their changes, their trees at those paths, and the bytes of the files merged.
async fn read_entry<M: MetaBackend>(
    engine: &Eng<M>,
    local: &Local<SimEnv>,
    revision: u64,
    bytes: Vec<u8>,
) -> Result<Read, Unavailable> {
    let key = append_key(&ref_log_prefix(&main_ref()), revision);
    let entry = RefLogEntry::decode(&key, &bytes).ok();
    let mut changesets = BTreeMap::new();
    if let Some(RefLogEntry::Land(land)) = &entry {
        for one in &land.lands {
            let merged: BTreeSet<&RepoPath> = one.merged.iter().map(|file| &file.path).collect();
            for &(_, id) in &one.pairs {
                if changesets.contains_key(&id) {
                    continue;
                }
                let Some(changeset) = local
                    .get_object::<Changeset>(id)
                    .await
                    .map_err(|_| Unavailable)?
                else {
                    continue;
                };
                let FileChanges::Inline(changes) = changeset.file_changes.clone() else {
                    changesets.insert(
                        id,
                        ReadChangeset {
                            changeset,
                            changes: BTreeMap::new(),
                            entries: BTreeMap::new(),
                            merged: BTreeMap::new(),
                        },
                    );
                    continue;
                };
                let mut entries = BTreeMap::new();
                let mut bytes = BTreeMap::new();
                for (path, change) in &changes {
                    let found = engine.entry(id, path).await.map_err(|_| Unavailable)?;
                    entries.insert(path.clone(), found);
                    if let (true, FileChange::Change { content, .. }) =
                        (merged.contains(path), change)
                    {
                        let read = engine
                            .read_content(*content)
                            .await
                            .map_err(|_| Unavailable)?;
                        bytes.insert(path.clone(), read.unwrap_or_default());
                    }
                }
                changesets.insert(
                    id,
                    ReadChangeset {
                        changeset,
                        changes,
                        entries,
                        merged: bytes,
                    },
                );
            }
        }
    }
    Ok(Read {
        revision,
        bytes,
        entry,
        changesets,
    })
}

/// Invariant 10: what the permanent store lacks of the changesets the entry `read` lands,
/// read straight from it, with no workspace's context: each changeset, the record of its
/// tree, and its tree whole. Each tree is walked below what it shares with its parent's,
/// which was found whole when its own land was checked, or is the ref's first.
async fn lacked(local: &Local<SimEnv>, read: &Read) -> Result<Vec<String>, Unavailable> {
    let mut lacking = Vec::new();
    let Some(RefLogEntry::Land(land)) = &read.entry else {
        return Ok(lacking);
    };
    for &(_, id) in land.lands.iter().flat_map(|one| &one.pairs) {
        let held = local.has(id.hash()).await.map_err(|_| Unavailable)?;
        let tree = derived::<RootTree, _>(local, id)
            .await
            .map_err(|_| Unavailable)?;
        let (true, Some(RootTree(tree))) = (held, tree) else {
            lacking.push(format!(
                "entry {}: the permanent store lacks changeset {id} or its tree's record",
                read.revision
            ));
            continue;
        };
        let parent = match local.get_object::<Changeset>(id).await {
            Ok(Some(changeset)) => changeset.parents.first().copied(),
            _ => return Err(Unavailable),
        };
        let theirs = match parent {
            Some(parent) => derived::<RootTree, _>(local, parent)
                .await
                .map_err(|_| Unavailable)?
                .map(|RootTree(tree)| tree),
            None => None,
        };
        if let Some(what) = Box::pin(whole_below(local, tree, theirs)).await? {
            lacking.push(format!("entry {}: changeset {id}: {what}", read.revision));
        }
    }
    Ok(lacking)
}

/// What the permanent store lacks of the tree `ours` below what it shares with the tree
/// `theirs`, which it holds whole: `None` if nothing.
async fn whole_below(
    local: &Local<SimEnv>,
    ours: TreeId,
    theirs: Option<TreeId>,
) -> Result<Option<String>, Unavailable> {
    if Some(ours) == theirs {
        return Ok(None);
    }
    let Some(tree) = read_tree(local, ours).await? else {
        return Ok(Some(format!("it lacks the tree {ours}")));
    };
    let other = match theirs {
        Some(theirs) => read_tree(local, theirs).await?.unwrap_or_default(),
        None => Tree::default(),
    };
    for (name, entry) in tree.entries {
        let before = other.entries.get(&name);
        if before == Some(&entry) {
            continue;
        }
        match entry {
            Entry::Dir { tree, .. } => {
                let theirs = match before {
                    Some(Entry::Dir { tree, .. }) => Some(*tree),
                    _ => None,
                };
                if let Some(what) = Box::pin(whole_below(local, tree, theirs)).await? {
                    return Ok(Some(what));
                }
            }
            Entry::File { content, .. } => {
                if !local.has(content.hash()).await.map_err(|_| Unavailable)? {
                    return Ok(Some(format!("it lacks the contents {content} of {name}")));
                }
            }
            Entry::Conflict { .. } => return Ok(Some(format!("a conflict at {name}"))),
        }
    }
    Ok(None)
}

/// The tree `id`, read whole from the permanent store: `None` if it lacks a node of it.
async fn read_tree(local: &Local<SimEnv>, id: TreeId) -> Result<Option<Tree>, Unavailable> {
    match Tree::read_async(id, StoreFetch::new(local)).await {
        Ok(tree) => Ok(Some(tree)),
        // A node missing, or the store stopped: the root tells which, as a missing shard
        // under a root held is found missing again when it is read below.
        Err(_) => match local.has(id.hash()).await {
            Ok(false) => Ok(None),
            _ => Err(Unavailable),
        },
    }
}

/// The ref's head and version, and the tree of its head.
async fn read_ref<M: MetaBackend>(
    engine: &Eng<M>,
) -> Result<Option<(ChangesetId, u64, TreeId)>, Unavailable> {
    let Some(now) = engine
        .reference(&main_ref())
        .await
        .map_err(|_| Unavailable)?
    else {
        return Ok(None);
    };
    let tree = engine.root_tree(now.head).await.map_err(|_| Unavailable)?;
    Ok(Some((now.head, now.version, tree)))
}

/// A step: checks the entries of the ref's log that the model lacks, the ref, and the
/// answers the model can check now. The lander runs it once each batch is durable.
pub(crate) fn step<'a, M: MetaBackend>(
    engine: &'a Eng<M>,
    local: &'a Local<SimEnv>,
    record: &'a Shared,
) -> Boxed<'a> {
    Box::pin(step_now(engine, local, record))
}

async fn step_now<M: MetaBackend>(
    engine: &Eng<M>,
    local: &Local<SimEnv>,
    record: &Shared,
) -> Result<(), Unavailable> {
    // The resolutions first: each was learned from a land already in the log.
    let kept = read_known(local).await?;
    let after = lock(record).model.revision;
    let mut reads = Vec::new();
    for (revision, bytes) in log_after(local, engine, Some(after)).await? {
        reads.push(read_entry(engine, local, revision, bytes).await?);
    }
    let now = read_ref(engine).await?;
    let mut lacking = Vec::new();
    for read in &reads {
        lacking.extend(lacked(local, read).await?);
    }
    let mut record = lock(record);
    record.stats.steps += 1;
    for what in lacking {
        record.violation(what);
    }
    for read in &reads {
        apply(&mut record, read);
    }
    check_kept(&mut record, &kept);
    check_ref(&mut record, now);
    check_answers(&mut record, false);
    drop(record);
    Ok(())
}

/// Compares the head's whole tree with the model's files if enough lands were checked since
/// the last comparison, or if `now`.
pub(crate) fn compare_tree<'a, M: MetaBackend>(
    local: &'a Local<SimEnv>,
    engine: &'a Eng<M>,
    record: &'a Shared,
    now: bool,
) -> Boxed<'a> {
    Box::pin(compare_tree_now(local, engine, record, now))
}

async fn compare_tree_now<M: MetaBackend>(
    local: &Local<SimEnv>,
    _: &Eng<M>,
    record: &Shared,
    now: bool,
) -> Result<(), Unavailable> {
    let (tree, revision) = {
        let record = lock(record);
        if !now && record.model.since_tree < TREE_EVERY {
            return Ok(());
        }
        (record.model.tree, record.model.revision)
    };
    let Some(tree) = tree else {
        return Ok(());
    };
    let files = walk(local, tree).await.map_err(|_| Unavailable)?;
    let mut record = lock(record);
    if record.model.revision != revision {
        return Ok(());
    }
    record.stats.trees_compared += 1;
    record.model.since_tree = 0;
    let found: BTreeMap<&RepoPath, ContentId> = files
        .iter()
        .map(|(path, file)| (path, file.content))
        .collect();
    let expected: BTreeMap<&RepoPath, ContentId> = record
        .model
        .files
        .iter()
        .map(|(path, content)| (path, *content))
        .collect();
    if found != expected {
        let differs: Vec<_> = found
            .keys()
            .chain(expected.keys())
            .filter(|path| found.get(*path) != expected.get(*path))
            .take(5)
            .map(|path| path.as_str().to_owned())
            .collect();
        let what = format!(
            "the head's tree at revision {revision} holds {} files, the model {}; they differ \
             at {differs:?}",
            found.len(),
            expected.len()
        );
        record.violation(what);
    }
    Ok(())
}

/// The check after an opening: every entry checked before is still in the ref's log, byte
/// for byte; the entries after it are checked; the ref is at the end of its log, with the
/// tree it had; and every land answered as landed is in the log.
pub(crate) fn recover<'a, M: MetaBackend>(
    engine: &'a Eng<M>,
    local: &'a Local<SimEnv>,
    record: &'a Shared,
) -> Boxed<'a> {
    Box::pin(recover_now(engine, local, record))
}

async fn recover_now<M: MetaBackend>(
    engine: &Eng<M>,
    local: &Local<SimEnv>,
    record: &Shared,
) -> Result<(), Unavailable> {
    let resolutions = read_known(local).await?;
    let log = log_after(local, engine, None).await?;
    let (started, checked) = {
        let record = lock(record);
        (record.model.started, record.model.revision)
    };
    let mut reads = Vec::new();
    let mut kept = Vec::new();
    for (revision, bytes) in log {
        // Before the model starts, the making of the ref is all it takes from the log.
        if revision <= checked || (!started && kept.is_empty()) {
            kept.push((revision, bytes));
        } else {
            reads.push(read_entry(engine, local, revision, bytes).await?);
        }
    }
    let now = read_ref(engine).await?;
    let mut record = lock(record);
    record.stats.recoveries += 1;
    if !record.model.started {
        start(&mut record, &kept);
    } else if kept != record.model.entries {
        let lost = record
            .model
            .entries
            .iter()
            .find(|entry| !kept.contains(entry))
            .map(|(revision, _)| *revision);
        let what = format!(
            "after an opening, the ref's log holds {} entries up to revision {checked}, where \
             {} were checked; the first not there as checked: {lost:?}",
            kept.len(),
            record.model.entries.len()
        );
        record.violation(what);
    }
    let tree = record.model.tree;
    for read in &reads {
        apply(&mut record, read);
    }
    check_kept(&mut record, &resolutions);
    if reads.is_empty()
        && let (Some(tree), Some((_, _, found))) = (tree, now)
        && tree != found
    {
        record.violation(format!(
            "after an opening, the head's tree is {found}, and it was {tree}"
        ));
    }
    check_ref(&mut record, now);
    check_answers(&mut record, true);
    drop(record);
    Ok(())
}

/// The model at the making of the ref: its first entry, at the base, which holds the files
/// of [`agent::base_files`].
fn start(record: &mut Record, kept: &[(u64, Vec<u8>)]) {
    let Some(base) = record.base else {
        record.violation("the model starts before the base is made".to_owned());
        return;
    };
    let [(revision, bytes)] = kept else {
        record.violation(format!(
            "at the first opening, the ref's log holds {} entries, not its making",
            kept.len()
        ));
        return;
    };
    let key = append_key(&ref_log_prefix(&main_ref()), *revision);
    match RefLogEntry::decode(&key, bytes) {
        Ok(RefLogEntry::Move(made)) if made.before.is_none() && made.after == base => {}
        other => {
            record.violation(format!(
                "the ref's first entry is {other:?}, not its making"
            ));
            return;
        }
    }
    let model = &mut record.model;
    model.started = true;
    model.revision = *revision;
    model.head = Some(base);
    model.entries = kept.to_vec();
    model.positions.insert(base, 0);
    for (path, bytes) in agent::base_files() {
        model.files.insert(path.clone(), ContentId::of(&bytes));
        if path.as_str() == TOOLS {
            model.tools.push((0, bytes.clone()));
        }
        if agent::is_shared(&path) {
            model
                .history
                .insert(path.clone(), vec![(0, ContentId::of(&bytes))]);
            model.shared.insert(path.clone(), bytes);
        }
        model.last_change.insert(path, 0);
    }
}

/// Checks that each resolution the ref keeps is one the model learned again from a file a
/// workspace landed after it was refused for it.
fn check_kept(record: &mut Record, kept: &Kept) {
    record.stats.known_checked += kept.len();
    record.stats.known_kept = record.stats.known_kept.max(kept.len());
    let mut problems = Vec::new();
    for (hash, lines) in kept {
        let learned = record
            .model
            .derivable
            .get(hash)
            .is_some_and(|all| all.contains(lines));
        if !learned {
            problems.push(format!(
                "the ref keeps the resolution {hash} ({:?}), which no file landed after a \
                 refusal shows",
                String::from_utf8_lossy(lines)
            ));
        }
    }
    for problem in problems {
        record.violation(problem);
    }
}

/// Learns again what `lesson` teaches, as the server learns it: for each file of its
/// workspace's refused lands that the land changed, the refused merge made again, and what
/// took each clash's place in the file as it landed.
fn learn_again(record: &mut Record, rules: &Attributes, lesson: &Lesson) {
    let ladder = Ladder {
        attributes: Some(rules),
        ..Ladder::default()
    };
    let mut sides: Vec<(RepoPath, RefusedSides)> = record
        .refusals
        .remove(&lesson.workspace)
        .unwrap_or_default()
        .into_iter()
        .collect();
    // A land of the tools may follow a refusal the agent never read: one copy of the land
    // refused, a later one settled by what the ref learned in between, or an answer a power
    // cut took. Its sides are the stack's, and a version of the ref's since the stack's base.
    let tools = RepoPath::new(TOOLS).unwrap();
    if let (Some((base, ours)), true) = (&lesson.tools, lesson.left.contains_key(&tools)) {
        let versions = record
            .model
            .tools
            .iter()
            .filter(|(at, _)| (lesson.since + 1..=lesson.before).contains(at));
        sides.extend(versions.map(|(_, theirs)| {
            let sides = RefusedSides {
                base: base.clone(),
                ours: ours.clone(),
                theirs: theirs.clone(),
            };
            (tools.clone(), sides)
        }));
    }
    for (path, sides) in sides {
        let Some(file) = lesson.left.get(&path) else {
            continue;
        };
        let Ok(merge) = ladder.resolve(path.as_str(), &sides.base, &sides.ours, &sides.theirs)
        else {
            continue;
        };
        for learned in merge.learn(file) {
            let hash = known_hash(
                path.as_str(),
                Sides {
                    base: &learned.base,
                    ours: &learned.ours,
                    theirs: &learned.theirs,
                },
            );
            record
                .model
                .derivable
                .entry(hash)
                .or_default()
                .insert(learned.resolution);
        }
    }
}

/// The versions of the small file at `path` around a land of the stack `originals` whose
/// base is at place `base`: as each changeset of the stack read and wrote it, and each
/// version of the ref's since the base, for a person to read in a broken rule.
fn sides_of(
    record: &Record,
    model: &Model,
    originals: &[ChangesetId],
    path: &RepoPath,
    base: u64,
) -> String {
    let text = |bytes: &[u8]| -> String {
        if bytes.len() > 400 {
            format!("{} bytes", bytes.len())
        } else {
            format!("{:?}", String::from_utf8_lossy(bytes))
        }
    };
    let mut out = String::new();
    for id in originals {
        if let Some(shared) = record.made.get(id).and_then(|made| made.shared.get(path)) {
            let (read, wrote) = (text(&shared.base), text(&shared.ours));
            write!(out, "{id} read {read} and wrote {wrote}; ").unwrap();
        } else if let Some(change) = record.made.get(id).and_then(|made| made.changes.get(path)) {
            write!(out, "{id} wrote {change:?}; ").unwrap();
        }
    }
    // From the version the base holds on.
    let versions = model.history.get(path).map_or(&[][..], Vec::as_slice);
    let start = versions
        .iter()
        .map(|(at, _)| *at)
        .filter(|at| *at <= base)
        .max()
        .unwrap_or(0);
    let since: Vec<&(u64, ContentId)> = versions.iter().filter(|(at, _)| *at >= start).collect();
    write!(out, "the ref's versions from the base's on {since:?}").unwrap();
    if path.as_str() == TOOLS {
        for (at, bytes) in model.tools.iter().filter(|(at, _)| *at >= start) {
            write!(out, "; at {at} {}", text(bytes)).unwrap();
        }
    }
    out
}

/// What a land of a log entry leaves to learn, as the server learns it: its workspace, the
/// files it changed as they are after it, the tools at the stack's base and as the stack
/// wrote them if it changed them, the place of the stack's base and the last place before
/// the land.
struct Lesson {
    workspace: String,
    left: BTreeMap<RepoPath, Vec<u8>>,
    tools: Option<(Vec<u8>, Vec<u8>)>,
    since: u64,
    before: u64,
}

/// Checks that the ref is at the end of its log, as the model has it.
fn check_ref(record: &mut Record, now: Option<(ChangesetId, u64, TreeId)>) {
    let model = &mut record.model;
    match now {
        Some((head, version, tree)) if Some(head) == model.head && version == model.revision => {
            model.tree = Some(tree);
        }
        now => {
            let what = format!(
                "the ref is at {now:?}, and its log ends at {:?} of revision {}",
                model.head, model.revision
            );
            record.violation(what);
        }
    }
}

/// Checks the answers the agents got that the model can check: all of them `at_opening`,
/// when every land answered must be in the log.
fn check_answers(record: &mut Record, at_opening: bool) {
    let answers = std::mem::take(&mut record.answers);
    let mut problems = Vec::new();
    let mut later = Vec::new();
    for answer in answers {
        match &answer {
            Answer::Landed { request, landed } => {
                let key = (request.workspace.as_str().to_owned(), request.expected);
                let Some(fact) = record.model.lands.get(&key) else {
                    if at_opening {
                        problems.push(format!(
                            "{} at version {} was answered as landed at revision {}, and its \
                             land is not in the ref's log after an opening",
                            request.workspace, request.expected, landed.after.version
                        ));
                    } else {
                        later.push(answer);
                    }
                    continue;
                };
                record.stats.answers_checked += 1;
                let answered = Fact {
                    revision: landed.after.version,
                    previous: landed.before.version,
                    before: landed.before.head,
                    after: landed.after.head,
                    pairs: landed.landed.clone(),
                    squashed: landed.squashed,
                    merged: landed.merged.clone(),
                };
                let workspace = (landed.workspace.head, landed.workspace.version);
                let expected = (fact.pairs.last().map(|(_, id)| *id), fact.revision);
                if answered != *fact || workspace != expected {
                    problems.push(format!(
                        "{} at version {} was answered {answered:?} (workspace {workspace:?}), \
                         and its land in the log is {fact:?}",
                        request.workspace, request.expected
                    ));
                }
            }
            Answer::Refused {
                top,
                conflicts,
                theirs,
            } => match refusal(record, *top, conflicts, theirs) {
                Ok(true) => record.stats.refusals_checked += 1,
                Ok(false) if !at_opening => later.push(answer),
                Ok(false) => problems.push(format!(
                    "the stack of {top} was refused, and its base is not in the ref's history"
                )),
                Err(problem) => problems.push(problem),
            },
        }
    }
    record.answers = later;
    for problem in problems {
        record.violation(problem);
    }
}

/// Checks the refusal of the stack of `top` for `conflicts`: each path is one the stack
/// changes and that what landed since its base clashes with. `Ok(false)` if the model does
/// not hold the stack's base yet.
fn refusal(
    record: &Record,
    top: ChangesetId,
    conflicts: &[Conflict],
    theirs: &[(RepoPath, ContentId)],
) -> Result<bool, String> {
    let model = &record.model;
    let stack = record
        .stacks
        .get(&top)
        .ok_or_else(|| format!("a refusal of {top}, which no agent made"))?;
    let Some(&base) = model.positions.get(&stack.base) else {
        return Ok(false);
    };
    // Whether any of it landed after is the log's to say: none may, unless the stack was
    // sent again (`Record::refused`).
    if conflicts.is_empty() {
        return Err(format!("the stack of {top} was refused for no path"));
    }
    for conflict in conflicts {
        let path = &conflict.path;
        let made = stack
            .ids
            .iter()
            .filter_map(|id| record.made.get(id))
            .find(|made| made.changes.contains_key(path))
            .ok_or_else(|| {
                format!("the stack of {top} was refused at {path}, not one it changes")
            })?;
        let since = |path: &RepoPath| model.last_change.get(path).is_some_and(|&at| at > base);
        let clashes = match (path.as_str(), conflict.kind.clone()) {
            (VERSION, ConflictKind::BothChanged) => since(path),
            (MANIFEST, ConflictKind::BothChanged) => {
                let line = made.shared.get(path).and_then(|shared| shared.line);
                line.is_some_and(|line| {
                    model
                        .manifest_lines
                        .iter()
                        .any(|&(at, other)| at > base && line.abs_diff(other) <= 1)
                })
            }
            // A line of a tool both changed, two ways, by a version that landed since the
            // stack's base.
            (TOOLS, ConflictKind::BothChanged) => made.shared.get(path).is_some_and(|shared| {
                let (at_base, ours) =
                    (agent::lines_of(&shared.base), agent::lines_of(&shared.ours));
                model
                    .tools
                    .iter()
                    .filter(|(at, _)| *at > base)
                    .any(|(_, version)| {
                        let theirs = agent::lines_of(version);
                        (0..at_base.len()).any(|n| {
                            ours.get(n) != at_base.get(n)
                                && theirs.get(n) != at_base.get(n)
                                && ours.get(n) != theirs.get(n)
                        })
                    })
            }),
            _ => false,
        };
        if !clashes {
            return Err(format!(
                "the stack of {top} was refused at {path} ({}), and nothing that landed since \
                 its base clashes with it",
                conflict.kind
            ));
        }
    }
    // The ref's side the server remembered is a version of the file that landed since the
    // stack's base.
    for (path, content) in theirs {
        let landed = model
            .history
            .get(path)
            .is_some_and(|versions| versions.iter().any(|(at, id)| *at > base && id == content));
        if !landed {
            return Err(format!(
                "the refusal of the stack of {top} remembers {content} as the ref's {path}, not \
                 a version that landed since its base"
            ));
        }
    }
    Ok(true)
}

/// The rules of the ladder the model merges with: those of the base's attributes file.
fn attributes() -> Attributes {
    Attributes::parse(agent::ATTRIBUTES).0
}

/// Checks the entry of `read` against the model, and moves the model past it.
#[expect(
    clippy::too_many_lines,
    reason = "one entry checked whole: its place, each land, each changeset, each merge"
)]
fn apply(record: &mut Record, read: &Read) {
    let mut problems = Vec::new();
    let revision = read.revision;
    let Some(RefLogEntry::Land(land)) = &read.entry else {
        record.violation(format!(
            "the entry of revision {revision} of the ref's log is {:?}, not lands",
            read.entry
        ));
        return;
    };
    let model = &record.model;
    if revision <= model.revision || land.previous != model.revision {
        problems.push(format!(
            "the entry of revision {revision} names version {} before it, and the last \
             checked is {}",
            land.previous, model.revision
        ));
    }
    if Some(land.before) != model.head {
        problems.push(format!(
            "the entry of revision {revision} moves the ref from {}, and it was at {:?}",
            land.before, model.head
        ));
    }
    if land.lands.is_empty() {
        problems.push(format!("the entry of revision {revision} lands nothing"));
    }
    let ladder_rules = attributes();
    let mut lessons: Vec<Lesson> = Vec::new();
    let tools_path = RepoPath::new(TOOLS).unwrap();
    let mut model = std::mem::take(&mut record.model);
    let mut tip = land.before;
    let mut position = model.positions.values().max().copied().unwrap_or(0);
    for one in &land.lands {
        let before_land = position;
        let Some(&(top, _)) = one.pairs.last() else {
            problems.push(format!("a land of revision {revision} with no changeset"));
            continue;
        };
        let Some(stack) = record.stacks.get(&top) else {
            problems.push(format!(
                "revision {revision} lands {top}, which no agent made"
            ));
            continue;
        };
        let originals: Vec<ChangesetId> = one.pairs.iter().map(|(id, _)| *id).collect();
        if originals != stack.ids || one.workspace != stack.workspace {
            problems.push(format!(
                "revision {revision} lands {originals:?} of {}, and the stack is {:?} of {}",
                one.workspace, stack.ids, stack.workspace
            ));
            continue;
        }
        if stack.meant != Meant::Land {
            problems.push(format!(
                "revision {revision} lands the stack of {top}, which holds a {:?}",
                stack.meant
            ));
        }
        for id in &originals {
            if model.landed.contains_key(id) {
                problems.push(format!("revision {revision} lands {id} a second time"));
            }
            if record.refused.contains(id) {
                problems.push(format!(
                    "revision {revision} lands {id}, whose stack was refused"
                ));
            }
        }
        let Some(&base) = model.positions.get(&stack.base) else {
            problems.push(format!(
                "revision {revision} lands the stack of {top}, whose base {} is not in the \
                 ref's history",
                stack.base
            ));
            continue;
        };
        // What the stack changes, and which changeset of it changes each path.
        let mut changes: BTreeMap<RepoPath, (ChangesetId, Option<ContentId>)> = BTreeMap::new();
        for id in &originals {
            for (path, content) in &record.made[id].changes {
                changes.insert(path.clone(), (*id, *content));
            }
        }
        let merged: BTreeMap<&RepoPath, &LandMergedFile> =
            one.merged.iter().map(|file| (&file.path, file)).collect();
        for (path, (_, written)) in &changes {
            // Changed since the base: for a shared file, which can go back to a version it
            // had, the content at the tip is not the one at the base (both changes are then
            // in the history, and three ways give the stack's side); for any other, a change
            // landed after the base.
            let since = match model.history.get(path) {
                Some(versions) => {
                    let at_base = versions
                        .iter()
                        .rev()
                        .find(|(at, _)| *at <= base)
                        .map(|(_, content)| *content);
                    model.files.get(path).copied() != at_base
                }
                None => model.last_change.get(path).is_some_and(|&at| at > base),
            };
            // The ref holds what the stack writes: the same change on both sides, nothing
            // to merge.
            let same = model.files.get(path).copied() == *written;
            match (since && !same, merged.contains_key(path)) {
                (true, false) => problems.push(format!(
                    "revision {revision} lands {path} from the stack of {top} over a change made \
                     since its base, unmerged: a lost update (base {} at place {base}, the path \
                     changed at place {:?}, the land's pairs {:?}, workspace {} at version {}, \
                     merges recorded {:?}; {})",
                    stack.base,
                    model.last_change.get(path),
                    one.pairs,
                    one.workspace,
                    one.version,
                    one.merged,
                    sides_of(record, &model, &originals, path, base)
                )),
                (false, true) => problems.push(format!(
                    "revision {revision} merged {path}, which only the stack of {top} changed"
                )),
                _ => {}
            }
        }
        if let Some(path) = merged.keys().find(|path| !changes.contains_key(**path)) {
            problems.push(format!(
                "revision {revision} merged {path}, which the stack of {top} does not change"
            ));
        }
        // Each changeset it became, with what it must change.
        let mut made_now: Vec<(ChangesetId, Vec<ChangesetId>)> = Vec::new();
        for &(original, landed) in &one.pairs {
            match made_now.last_mut() {
                Some((last, originals)) if *last == landed => originals.push(original),
                _ => made_now.push((landed, vec![original])),
            }
        }
        let shape = if one.squashed {
            made_now.len() == 1
        } else {
            made_now.len() == one.pairs.len()
        };
        if !shape {
            problems.push(format!(
                "revision {revision} lands the stack of {top} as {} changesets, squashed: {}",
                made_now.len(),
                one.squashed
            ));
        }
        for (landed, from) in &made_now {
            let Some(read) = read.changesets.get(landed) else {
                problems.push(format!("revision {revision} names {landed}, not stored"));
                continue;
            };
            let changeset = &read.changeset;
            if changeset.parents != [tip] {
                problems.push(format!(
                    "{landed} of revision {revision} has parents {:?}, not the tip {tip}",
                    changeset.parents
                ));
            }
            if changeset.snapshot {
                problems.push(format!("{landed} of revision {revision} is a snapshot"));
            }
            let first = &record.made[&from[0]];
            match changeset.change_id {
                Some(id) if id == first.change_id => {
                    if !model.change_ids.insert(id) {
                        problems.push(format!(
                            "{landed} of revision {revision} has the change id of a changeset \
                             already on the ref"
                        ));
                    }
                }
                other => problems.push(format!(
                    "{landed} of revision {revision} has change id {other:?}, not its \
                     original's"
                )),
            }
            let expected: BTreeMap<&RepoPath, &(ChangesetId, Option<ContentId>)> = changes
                .iter()
                .filter(|(_, (id, _))| from.contains(id))
                .collect();
            let paths: Vec<&RepoPath> = read.changes.keys().collect();
            if paths != expected.keys().copied().collect::<Vec<_>>() {
                problems.push(format!(
                    "{landed} of revision {revision} changes {paths:?}, and its stack {:?}",
                    expected.keys().collect::<Vec<_>>()
                ));
                continue;
            }
            position += 1;
            for (path, change) in &read.changes {
                let (original, written) = expected[path];
                let content = match change {
                    FileChange::Change { content, .. } => Some(*content),
                    FileChange::Delete => None,
                    FileChange::Conflict { .. } => {
                        problems.push(format!("revision {revision} holds a conflict at {path}"));
                        continue;
                    }
                };
                if let Some(file) = merged.get(path) {
                    let bytes = read.merged.get(path).cloned().unwrap_or_default();
                    let theirs = model.shared.get(path).cloned().unwrap_or_default();
                    match record.made[original].shared.get(path) {
                        Some(shared) => {
                            let taught = &model.derivable;
                            if let Err(why) =
                                replay(&ladder_rules, taught, path, shared, &theirs, &bytes, file)
                            {
                                problems.push(format!("revision {revision}: {why}"));
                            }
                        }
                        None => problems.push(format!(
                            "revision {revision} merged {path}, which no agent read"
                        )),
                    }
                    model.shared.insert(path.clone(), bytes);
                } else {
                    if content != *written {
                        problems.push(format!(
                            "{landed} of revision {revision} writes {content:?} at {path}, and \
                             its stack {written:?}"
                        ));
                    }
                    if let Some(shared) = record.made[original].shared.get(path) {
                        let now = model.shared.get(path);
                        if now != Some(&shared.base) && now != Some(&shared.ours) {
                            problems.push(format!(
                                "{landed} of revision {revision} writes {path} over a version \
                                 other than its stack's base, unmerged"
                            ));
                        }
                        model.shared.insert(path.clone(), shared.ours.clone());
                    }
                }
                let before = match content {
                    Some(content) => model.files.insert(path.clone(), content),
                    None => model.files.remove(path),
                };
                // A change to what the ref holds already changes nothing: the tree is the
                // same, and no later land merges over it.
                if before != content {
                    if let (true, Some(content)) = (agent::is_shared(path), content) {
                        model
                            .history
                            .entry(path.clone())
                            .or_default()
                            .push((position, content));
                    }
                    if path.as_str() == TOOLS
                        && let Some(bytes) = model.shared.get(path)
                    {
                        model.tools.push((position, bytes.clone()));
                    }
                    model.last_change.insert(path.clone(), position);
                    if path.as_str() == MANIFEST
                        && let Some(line) = record.made[original]
                            .shared
                            .get(path)
                            .and_then(|shared| shared.line)
                    {
                        model.manifest_lines.push((position, line));
                    }
                }
                let found = match read.entries.get(path) {
                    Some(Some(Entry::File { content, .. })) => Some(*content),
                    _ => None,
                };
                if found != model.files.get(path).copied() {
                    problems.push(format!(
                        "the tree of {landed} of revision {revision} holds {found:?} at {path}, \
                         the model {:?}",
                        model.files.get(path)
                    ));
                }
            }
            record.stats.files_compared += read.changes.len();
            record.stats.changesets_checked += 1;
            model.positions.insert(*landed, position);
            tip = *landed;
        }
        for &(original, landed) in &one.pairs {
            model.landed.insert(original, landed);
        }
        // The files the land left, as the server learns from them.
        let left = changes
            .keys()
            .filter_map(|path| Some((path.clone(), model.shared.get(path)?.clone())))
            .collect();
        let tools = originals
            .iter()
            .filter_map(|id| record.made.get(id))
            .find_map(|made| made.shared.get(&tools_path).cloned())
            .map(|shared| (shared.base, shared.ours));
        lessons.push(Lesson {
            workspace: one.workspace.as_str().to_owned(),
            left,
            tools,
            since: base,
            before: before_land,
        });
        if one.merged.iter().any(|file| file.step == Some(Step::Known)) {
            record.stats.known_lands += 1;
        }
        record.stats.merges_replayed += one.merged.len();
        record.stats.lands_checked += 1;
        model.since_tree += 1;
        model.lands.insert(
            (one.workspace.as_str().to_owned(), one.version),
            Fact {
                revision,
                previous: land.previous,
                before: land.before,
                after: land.after,
                pairs: one.pairs.clone(),
                squashed: one.squashed,
                merged: one.merged.clone(),
            },
        );
    }
    if land.after != tip {
        problems.push(format!(
            "the entry of revision {revision} moves the ref to {}, and its last land made {tip}",
            land.after
        ));
    }
    model.head = Some(land.after);
    model.revision = revision;
    model.entries.push((revision, read.bytes.clone()));
    record.model = model;
    for lesson in lessons {
        learn_again(record, &ladder_rules, &lesson);
    }
    record.stats.entries += 1;
    for problem in problems {
        record.violation(problem);
    }
}

/// Replays the merge of `path`: the ladder, with the rules of the base and a resolution the
/// ref's history `taught` before the land for each clash left, on the version the agent read
/// at its base, the one it wrote, and `theirs` on the ref, must give `bytes` by the step
/// `file` records. And the model's own merge must agree: the manifest holds every line each
/// side changed, the changelog each side's entries, each once.
fn replay(
    rules: &Attributes,
    taught: &Taught,
    path: &RepoPath,
    shared: &super::SharedFile,
    theirs: &[u8],
    bytes: &[u8],
    file: &LandMergedFile,
) -> Result<(), String> {
    replay_ladder(rules, taught, path, shared, theirs, bytes, file)?;
    match path.as_str() {
        MANIFEST => {
            let line = shared.line.ok_or("a change of the manifest with no line")?;
            if agent::set_line(theirs, line, &agent::line_of(&shared.ours, line)) != bytes {
                return Err(format!(
                    "the manifest merged is not the ref's with line {line} of the stack"
                ));
            }
        }
        CHANGELOG => {
            let mut expected = agent::entries(theirs);
            expected.extend(
                agent::entries(&shared.ours)
                    .into_iter()
                    .filter(|entry| !agent::entries(&shared.base).contains(entry)),
            );
            expected.sort();
            let mut found = agent::entries(bytes);
            found.sort();
            if found != expected || !bytes.starts_with(agent::CHANGELOG_HEADER.as_bytes()) {
                return Err(
                    "the changelog merged does not hold each side's entries once".to_owned(),
                );
            }
        }
        TOOLS => {
            // Each line one side changed is that side's; a line both changed two ways is
            // settled by a resolution the ref learned, or the land is refused.
            let (at_base, ours, theirs_lines, found) = (
                agent::lines_of(&shared.base),
                agent::lines_of(&shared.ours),
                agent::lines_of(theirs),
                agent::lines_of(bytes),
            );
            if ours.len() != at_base.len() || theirs_lines.len() != at_base.len() {
                return Err("the tools of a side have lines added or removed".to_owned());
            }
            let mut clashed = false;
            for (n, base_line) in at_base.iter().enumerate() {
                let (mine, other) = (&ours[n], &theirs_lines[n]);
                let expected = match (mine != base_line, other != base_line) {
                    (true, true) if mine != other => {
                        clashed = true;
                        continue;
                    }
                    (true, _) => mine,
                    (false, _) => other,
                };
                if found.get(n) != Some(expected) {
                    return Err(format!(
                        "line {n} of the tools merged is {:?}, and the model's {expected:?}",
                        found.get(n)
                    ));
                }
            }
            if clashed != (file.step == Some(Step::Known)) || found.len() != at_base.len() {
                return Err(format!(
                    "the tools merged by {:?}, and the model finds a clash: {clashed}",
                    file.step
                ));
            }
        }
        _ => return Err(format!("{path} merged, which can't merge")),
    }
    Ok(())
}

/// Replays the ladder on the merge of `path`: with some resolution the ref's history `taught`
/// for each clash the steps before step 5 leave, if any, it must give `bytes` by the step
/// `file` records.
///
/// Not with the resolutions the ref keeps when the land is checked: it keeps the last it
/// learned of a clash, and a land after this one, or one before it the server had not learned
/// from yet when this one merged, may have taught the same clash settled another way since.
/// So each way the history offers is tried, of those whose lines are in the file landed.
fn replay_ladder(
    rules: &Attributes,
    taught: &Taught,
    path: &RepoPath,
    shared: &super::SharedFile,
    theirs: &[u8],
    bytes: &[u8],
    file: &LandMergedFile,
) -> Result<(), String> {
    let ladder = Ladder {
        attributes: Some(rules),
        commands: None,
        syntax: None,
        known: None,
    };
    let failed = |error| format!("{path} merged, and its replay fails: {error}");
    let left = ladder
        .resolve(path.as_str(), &shared.base, &shared.ours, theirs)
        .map_err(failed)?;
    let ways = ways(path, &left, taught, bytes)
        .ok_or_else(|| format!("{path} merged, with more than {WAYS} ways to settle it"))?;
    let mut first = None;
    for way in &ways {
        let known = KeptResolutions(way);
        let resolution = Ladder {
            known: Some(&known),
            ..ladder
        }
        .resolve(path.as_str(), &shared.base, &shared.ours, theirs)
        .map_err(failed)?;
        let step = resolution
            .settled()
            .iter()
            .map(|settled| settled.step)
            .max();
        let content = resolution.content();
        if content.as_deref() == Some(bytes) && step == file.step {
            return Ok(());
        }
        first.get_or_insert((content.map(|content| content.len()), step));
    }
    let (len, step) = first.unwrap_or_default();
    Err(format!(
        "{path} merged by {:?} into {} bytes; its replay gives {len:?} bytes by {step:?} (of {} \
         ways to settle it with what the ref's history taught before it)",
        file.step,
        bytes.len(),
        ways.len()
    ))
}

/// Each way to settle the clashes `left` leaves in the file at `path` with what `taught`
/// holds for their sides, as they come or swapped: for each clash, one of those resolutions
/// whose lines are in `bytes`, or none if there is none; none past [`WAYS`].
fn ways(path: &RepoPath, left: &Resolution, taught: &Taught, bytes: &[u8]) -> Option<Vec<Kept>> {
    let found =
        |lines: &[u8]| lines.is_empty() || bytes.windows(lines.len()).any(|window| window == lines);
    let mut ways = vec![Kept::new()];
    let mut seen = BTreeSet::new();
    for sides in left.hunks() {
        let hash = known_hash(path.as_str(), sides);
        if !seen.insert(hash) {
            continue;
        }
        let swapped = known_hash(path.as_str(), sides.swapped());
        let each: BTreeSet<&Vec<u8>> = [hash, swapped]
            .iter()
            .filter_map(|hash| taught.get(hash))
            .flatten()
            .filter(|lines| found(lines))
            .collect();
        if each.is_empty() {
            continue;
        }
        if ways.len() * each.len() > WAYS {
            return None;
        }
        ways = ways
            .iter()
            .flat_map(|way| {
                each.iter().map(move |lines| {
                    let mut way = way.clone();
                    way.insert(hash, (*lines).clone());
                    way
                })
            })
            .collect();
    }
    Some(ways)
}

/// The last check, once the run is over and the repository opened after a last power cut:
/// the head's whole tree, every answer, the rules of the whole state.
pub(crate) fn finish<'a, M: MetaBackend>(
    engine: &'a Eng<M>,
    local: &'a Local<SimEnv>,
    record: &'a Shared,
) -> Boxed<'a> {
    Box::pin(finish_now(engine, local, record))
}

async fn finish_now<M: MetaBackend>(
    engine: &Eng<M>,
    local: &Local<SimEnv>,
    record: &Shared,
) -> Result<(), Unavailable> {
    compare_tree_now(local, engine, record, true).await?;
    let state = crate::common::rules::check_rules(local, local.meta()).await;
    let mut record = lock(record);
    if let Err(why) = state {
        record.violation(format!("at the end, the state breaks a rule: {why}"));
    }
    if !record.answers.is_empty() {
        let left = record.answers.len();
        record.violation(format!("{left} answers were never checked"));
    }
    record.phase = Phase::Done;
    Ok(())
}
