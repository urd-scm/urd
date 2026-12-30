//! Changing the regions of a repository: setting one, removing one with the copy of its
//! contents, finishing a removal that stopped, and reading their log.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;

use urd_env::Env;
use urd_meta::{Cond, KeyRange, MetaBackend, Outcome, Txn, Write, append_key};
use urd_store::{Namespace, ObjectBackend, ObjectBackendExt, RegionId, StoreFetch};
use urd_types::conflict::Conflict;
use urd_types::id::{ChangesetId, ConflictId, ContentId, TreeId};
use urd_types::path::RepoPath;
use urd_types::tree::{self, Entry};

use crate::engine::{Engine, tree_error};
use crate::query::page_limit;
use crate::region_copy::{Changesets, named_files};
use crate::state::{
    CopyJob, KNOWN_KEY, REGION_LOG_PREFIX, REGIONS_KEY, decode_region_change, encode_region_change,
    encode_regions, region_copy_key,
};
use crate::{
    CopyProgress, Damage, Error, Refusal, Region, RegionChange, RegionLogPage, RegionMap,
    RegionRefusal, RegionState, is_user_name,
};

/// How many times a change of the regions runs while the regions change under it.
const ATTEMPTS: usize = 5;

/// How many keys of the index or of the log a scan reads at a time.
const SCAN_PAGE: usize = 1000;

/// The most bytes of contents a copy holds before it puts them.
const COPY_BYTES: usize = 8 << 20;

/// The most contents a copy puts in one call.
const COPY_ITEMS: usize = 256;

/// The condition that the regions are at `version`: absent while there was never a region.
fn at_version(version: Option<u64>) -> Cond {
    match version {
        None => Cond::Absent(REGIONS_KEY.to_vec()),
        Some(version) => Cond::VersionEq(REGIONS_KEY.to_vec(), version),
    }
}

/// The refusal of a change of `region` for `why`.
fn refused(region: &RegionId, why: RegionRefusal) -> Error {
    Error::Refused(Refusal::Region {
        region: region.clone(),
        why,
    })
}

/// Makes `region`, or changes its people. See [`RepoApi::set_region`](crate::RepoApi::set_region).
pub(crate) async fn set<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    region: &Region,
) -> Result<Region, Error> {
    let id = &region.id;
    if let Some(user) = region
        .readers
        .iter()
        .chain(&region.writers)
        .find(|user| !is_user_name(user))
    {
        return Err(refused(id, RegionRefusal::BadUser { user: user.clone() }));
    }
    let mut wanted = region.clone().normalized();
    // What the scans of the history read, kept from one try to the next: a scan again
    // reads only the changesets made known since.
    let mut history = History::default();
    for _ in 0..ATTEMPTS {
        let (regions, version) = engine.read_regions().await?;
        let before = regions.get(id).cloned();
        // For a new region, the condition that the changesets known are those its history
        // was scanned for: no changeset was made known since.
        let mut scanned = None;
        // For a new region over a folder with files in history, the job that copies them.
        let mut job = None;
        match &before {
            Some(there) if there.folder != wanted.folder => {
                return Err(refused(
                    id,
                    RegionRefusal::FolderFixed {
                        folder: there.folder.clone(),
                    },
                ));
            }
            Some(there) => {
                // Its people change; where it is in its life does not.
                wanted.state = there.state;
                if *there == wanted {
                    return Ok(wanted);
                }
            }
            None => {
                if let Some(other) = regions.at(&wanted.folder) {
                    return Err(refused(
                        id,
                        RegionRefusal::FolderTaken {
                            other: other.id.clone(),
                        },
                    ));
                }
                let generation = engine.known_generation().await?;
                if history.find(engine, &wanted.folder).await?.is_some() {
                    // Its files in history are copied into it, by a job that reads every
                    // changeset known when it runs: those made known meanwhile too.
                    wanted.state = RegionState::Copying(CopyProgress::default());
                    job = Some(CopyJob::default());
                } else {
                    wanted.state = RegionState::Active;
                    scanned = Some(match generation {
                        None => Cond::Absent(KNOWN_KEY.to_vec()),
                        Some(generation) => Cond::VersionEq(KNOWN_KEY.to_vec(), generation),
                    });
                }
            }
        }
        let after = regions.with(wanted.clone());
        let change = RegionChange {
            sequence: 0,
            millis: engine.millis(),
            by: engine.actor().map(str::to_owned),
            region: id.clone(),
            before,
            after: Some(wanted.clone()),
        };
        let copying = job.is_some();
        let extra = job.map(|job| Write::Put(region_copy_key(id), job.encode()));
        if write(engine, &after, version, scanned, extra, &change).await? {
            if copying {
                engine.wake_copies();
            }
            return Ok(wanted);
        }
    }
    Err(Error::Refused(Refusal::ChangedDuringCall))
}

/// Writes `regions` and appends `change` to the log, with `extra` if given, on the condition
/// that the regions are at `version`, and on `condition` if it is given (as that the
/// changesets known are those a history was scanned for): whether it did.
async fn write<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    regions: &RegionMap,
    version: Option<u64>,
    condition: Option<Cond>,
    extra: Option<Write>,
    change: &RegionChange,
) -> Result<bool, Error> {
    let bytes = encode_regions(regions);
    let max = urd_meta::Limits::default().max_value_len;
    if bytes.len() > max {
        return Err(refused(
            &change.region,
            RegionRefusal::TooLarge {
                len: bytes.len(),
                max,
            },
        ));
    }
    let mut conditions = vec![at_version(version)];
    conditions.extend(condition);
    let mut writes = vec![
        Write::Put(REGIONS_KEY.to_vec(), bytes),
        Write::Append {
            prefix: REGION_LOG_PREFIX.to_vec(),
            value: encode_region_change(change),
        },
    ];
    writes.extend(extra);
    let txn = Txn::new(conditions, writes);
    match engine.meta.txn(txn).await.map_err(Error::meta)? {
        Outcome::Committed { .. } => Ok(true),
        Outcome::Conflict { .. } => Ok(false),
    }
}

/// Removes the region `id`. See [`RepoApi::remove_region`](crate::RepoApi::remove_region).
pub(crate) async fn remove<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    id: &RegionId,
) -> Result<(), Error> {
    let mut copy = Copy::default();
    let job = region_copy_key(id);
    for _ in 0..ATTEMPTS {
        let (regions, version) = engine.read_regions().await?;
        let Some(region) = regions.get(id).cloned() else {
            return Err(crate::api::unknown_region(id));
        };
        // A copy of the history of its folder stops first: it writes nothing more, and the
        // removal is made on the condition that it is still stopped.
        let stop = Txn::new(Vec::new(), vec![Write::Delete(job.clone())]);
        engine.meta.txn(stop).await.map_err(Error::meta)?;
        // Copied while the region is there, so that its readers find every content all
        // along; then once more after, for what was put in it meanwhile. A put in the
        // public namespace makes public again the public copies that the copy of its
        // history withdrew: every one of them is in its namespace, copied before any was.
        copy.run(engine, &regions, &region).await?;
        let after = regions.clone().without(id);
        let change = RegionChange {
            sequence: 0,
            millis: engine.millis(),
            by: engine.actor().map(str::to_owned),
            region: id.clone(),
            before: Some(region.clone()),
            after: None,
        };
        let stopped = Some(Cond::Absent(job.clone()));
        if write(engine, &after, version, stopped, None, &change).await? {
            copy.run(engine, &regions, &region).await?;
            engine
                .objects
                .drop_region(id)
                .await
                .map_err(Error::objects)?;
            return Ok(());
        }
    }
    Err(Error::Refused(Refusal::ChangedDuringCall))
}

/// Finishes each removal of a region that stopped before its store was dropped: the
/// regions the store holds that the repository does not have. See
/// [`Engine::finish_region_removals`].
pub(crate) async fn finish<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
) -> Result<Vec<RegionId>, Error> {
    let held = engine
        .objects
        .regions_held()
        .await
        .map_err(Error::objects)?;
    let (regions, _) = engine.read_regions().await?;
    let strays: Vec<RegionId> = held
        .into_iter()
        .filter(|region| !regions.contains(region))
        .collect();
    if strays.is_empty() {
        return Ok(strays);
    }
    let removed = last_removed(engine, &strays).await?;
    for stray in &strays {
        // A store of a region with no entry in the log was never a region's: nothing in
        // the history is in it.
        if let Some(region) = removed.get(stray) {
            let before = regions.clone().with(region.clone());
            Copy::default().run(engine, &before, region).await?;
        }
        engine
            .objects
            .drop_region(stray)
            .await
            .map_err(Error::objects)?;
    }
    Ok(strays)
}

/// The region each of `ids` was when it was last removed, as the log says.
async fn last_removed<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    ids: &[RegionId],
) -> Result<BTreeMap<RegionId, Region>, Error> {
    let mut removed = BTreeMap::new();
    let mut after = None;
    loop {
        let (changes, more) = log_scan(engine, after, SCAN_PAGE).await?;
        for change in &changes {
            if let (Some(before), None) = (&change.before, &change.after)
                && ids.contains(&change.region)
            {
                removed.insert(change.region.clone(), before.clone());
            }
        }
        after = changes.last().map(|change| change.sequence);
        if !more {
            return Ok(removed);
        }
    }
}

/// A page of the log of the regions. See [`RepoApi::region_log`](crate::RepoApi::region_log).
pub(crate) async fn log<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    region: Option<&RegionId>,
    after: Option<u64>,
    limit: usize,
) -> Result<RegionLogPage, Error> {
    let limit = page_limit(limit)?;
    let mut changes = Vec::new();
    let mut from = after;
    loop {
        let (page, more) = log_scan(engine, from, SCAN_PAGE).await?;
        from = page.last().map(|change| change.sequence).or(from);
        for change in page {
            if region.is_some_and(|region| *region != change.region) {
                continue;
            }
            if changes.len() == limit {
                return Ok(RegionLogPage {
                    changes,
                    more: true,
                });
            }
            changes.push(change);
        }
        if !more {
            return Ok(RegionLogPage {
                changes,
                more: false,
            });
        }
    }
}

/// The entries of the log after `after`, at most `limit`, the oldest first, and whether
/// more may follow.
async fn log_scan<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    after: Option<u64>,
    limit: usize,
) -> Result<(Vec<RegionChange>, bool), Error> {
    let start = match after {
        None => Bound::Included(REGION_LOG_PREFIX.to_vec()),
        Some(sequence) => Bound::Excluded(append_key(REGION_LOG_PREFIX, sequence)),
    };
    let range = KeyRange::new(start, KeyRange::prefix(REGION_LOG_PREFIX).end);
    let read = engine.meta.scan(range, limit).await.map_err(Error::meta)?;
    let more = read.value.len() == limit;
    let mut changes = Vec::with_capacity(read.value.len());
    for (key, entry) in read.value {
        let sequence = key
            .strip_prefix(REGION_LOG_PREFIX)
            .and_then(|rest| <[u8; 8]>::try_from(rest).ok())
            .map(u64::from_be_bytes)
            .ok_or_else(|| Error::damaged(Damage::LogEntry { key: key.clone() }))?;
        changes.push(decode_region_change(&key, sequence, &entry.value)?);
    }
    Ok((changes, more))
}

/// The scans of the history for the folder of a new region, and what they read: a scan
/// again reads only the changesets it did not read.
#[derive(Default)]
struct History {
    /// The changesets whose trees were walked.
    read: BTreeSet<ChangesetId>,
    /// Whether the directory met at a depth has an entry at the folder.
    seen: BTreeMap<(TreeId, usize), bool>,
}

impl History {
    /// The first changeset the repository knows whose tree has an entry at `folder`, if
    /// any: every changeset of the index not read before, each tree walked down to the
    /// folder, each directory met once at its depth. `folder` is the same at each call.
    async fn find<E: Env, O: ObjectBackend, M: MetaBackend>(
        &mut self,
        engine: &Engine<E, O, M>,
        folder: &RepoPath,
    ) -> Result<Option<ChangesetId>, Error> {
        let names: Vec<&str> = folder.components().collect();
        let mut known = Changesets::after(None);
        loop {
            let page = known.next_page(engine).await?;
            if page.is_empty() {
                return Ok(None);
            }
            for id in page {
                if !self.read.insert(id) {
                    continue;
                }
                let root = engine.tree_of(id).await?;
                if has_entry(engine, root, &names, &mut self.seen).await? {
                    return Ok(Some(id));
                }
            }
        }
    }
}

/// Whether the tree `root` has an entry at the path of `names`; `seen` holds the answers
/// for the directories met, by their tree and depth.
async fn has_entry<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    root: TreeId,
    names: &[&str],
    seen: &mut BTreeMap<(TreeId, usize), bool>,
) -> Result<bool, Error> {
    let mut dir = root;
    let mut met = Vec::new();
    let mut answer = false;
    for (depth, name) in names.iter().enumerate() {
        if let Some(&known) = seen.get(&(dir, depth)) {
            answer = known;
            break;
        }
        met.push((dir, depth));
        let entry = tree::lookup_async(dir, name, StoreFetch::new(&engine.objects))
            .await
            .map_err(|error| tree_error(dir, error))?;
        match entry {
            Some(_) if depth + 1 == names.len() => {
                answer = true;
                break;
            }
            Some(Entry::Dir { tree, .. }) => dir = tree,
            // Nothing there, or a file or a conflict above the folder: nothing is in it.
            None | Some(Entry::File { .. } | Entry::Conflict { .. }) => break,
        }
    }
    for at in met {
        seen.insert(at, answer);
    }
    Ok(answer)
}

/// The copy of the contents of a region to the namespace its files fall in without it: the
/// files of its folder in the tree of every changeset the repository knows, but those of
/// the regions inside it. Run again, it reads only the trees it did not read.
#[derive(Default)]
struct Copy {
    /// The trees of the changesets read.
    roots: BTreeSet<TreeId>,
    /// The directories of the folder walked, when no region is inside it: such a directory
    /// holds the same files wherever it is.
    dirs: BTreeSet<TreeId>,
    /// The contents copied, or found missing in the region.
    contents: BTreeSet<ContentId>,
    /// The conflicts copied, or found missing in the region.
    conflicts: BTreeSet<ConflictId>,
    /// The contents waiting to be put, with their bytes.
    waiting: Vec<Vec<u8>>,
    /// The bytes of the contents waiting.
    held: usize,
}

impl Copy {
    /// Copies the contents of `region`, one of `regions`.
    async fn run<E: Env, O: ObjectBackend, M: MetaBackend>(
        &mut self,
        engine: &Engine<E, O, M>,
        regions: &RegionMap,
        region: &Region,
    ) -> Result<(), Error> {
        let from = Namespace::Region(region.id.clone());
        let to = regions
            .clone()
            .without(&region.id)
            .namespace_of(&region.folder);
        let names: Vec<&str> = region.folder.components().collect();
        let mut seen = BTreeSet::new();
        let mut known = Changesets::after(None);
        loop {
            let page = known.next_page(engine).await?;
            if page.is_empty() {
                break;
            }
            for id in page {
                let root = engine.tree_of(id).await?;
                if !self.roots.insert(root) {
                    continue;
                }
                match entry_at(engine, root, &names, &mut seen).await? {
                    Some(Entry::Dir { tree, .. }) => {
                        let walk = Walk {
                            regions,
                            from: &from,
                            to: &to,
                            nested: regions.has_inside(&region.folder),
                        };
                        self.walk(engine, &walk, tree, &region.folder).await?;
                    }
                    Some(Entry::File { content, .. }) => {
                        self.copy(engine, &from, &to, content).await?;
                    }
                    Some(Entry::Conflict { conflict }) => {
                        self.copy_conflict(engine, &from, &to, conflict).await?;
                    }
                    None => {}
                }
            }
        }
        self.flush(engine, &to).await
    }

    /// Copies the files of the directory `tree` at `path`, at any depth, but those of the
    /// regions inside the region.
    async fn walk<E: Env, O: ObjectBackend, M: MetaBackend>(
        &mut self,
        engine: &Engine<E, O, M>,
        walk: &Walk<'_>,
        tree: TreeId,
        path: &RepoPath,
    ) -> Result<(), Error> {
        let mut dirs = vec![(tree, path.clone())];
        while let Some((dir, at)) = dirs.pop() {
            if !walk.nested && !self.dirs.insert(dir) {
                continue;
            }
            let mut entries = tree::entries_async(dir, StoreFetch::new(&engine.objects));
            while let Some(next) = entries.next().await {
                let (name, entry) = next.map_err(|error| tree_error(dir, error))?;
                // A path in a tree is never too long: its changeset was checked.
                let Ok(inner) = at.join(&name) else {
                    continue;
                };
                if walk.nested && walk.regions.namespace_of(&inner) != *walk.from {
                    // A region inside: its contents stay there.
                    continue;
                }
                match entry {
                    Entry::Dir { tree, .. } => dirs.push((tree, inner)),
                    Entry::File { content, .. } => {
                        self.copy(engine, walk.from, walk.to, content).await?;
                    }
                    Entry::Conflict { conflict } => {
                        self.copy_conflict(engine, walk.from, walk.to, conflict)
                            .await?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Copies the conflict `id` from `from` to `to`, with the files it names.
    async fn copy_conflict<E: Env, O: ObjectBackend, M: MetaBackend>(
        &mut self,
        engine: &Engine<E, O, M>,
        from: &Namespace,
        to: &Namespace,
        id: ConflictId,
    ) -> Result<(), Error> {
        if !self.conflicts.insert(id) {
            return Ok(());
        }
        let objects = &engine.objects;
        let Some(conflict) = objects
            .get_object_in::<Conflict>(from, id)
            .await
            .map_err(Error::objects)?
        else {
            // Never put in the region: nothing to copy.
            return Ok(());
        };
        for content in named_files(&conflict) {
            self.copy(engine, from, to, content).await?;
        }
        objects
            .put_object_in(to, &conflict)
            .await
            .map_err(Error::objects)?;
        Ok(())
    }

    /// Reads `content` in `from`, to put it in `to` with the others waiting.
    async fn copy<E: Env, O: ObjectBackend, M: MetaBackend>(
        &mut self,
        engine: &Engine<E, O, M>,
        from: &Namespace,
        to: &Namespace,
        content: ContentId,
    ) -> Result<(), Error> {
        if !self.contents.insert(content) {
            return Ok(());
        }
        let Some(bytes) = engine
            .objects
            .get_content_in(from, content)
            .await
            .map_err(Error::objects)?
        else {
            // Never put in the region: nothing to copy.
            return Ok(());
        };
        self.held += bytes.len();
        self.waiting.push(bytes);
        if self.held >= COPY_BYTES || self.waiting.len() >= COPY_ITEMS {
            self.flush(engine, to).await?;
        }
        Ok(())
    }

    /// Puts the contents waiting in `to`.
    async fn flush<E: Env, O: ObjectBackend, M: MetaBackend>(
        &mut self,
        engine: &Engine<E, O, M>,
        to: &Namespace,
    ) -> Result<(), Error> {
        if self.waiting.is_empty() {
            return Ok(());
        }
        let contents = std::mem::take(&mut self.waiting)
            .into_iter()
            .map(|bytes| (bytes, None))
            .collect();
        self.held = 0;
        engine.put_all(to, contents).await.map(|_| ())
    }
}

/// What a walk of the folder of a region copies from where to where.
struct Walk<'a> {
    /// The regions, the region included.
    regions: &'a RegionMap,
    /// The region's namespace.
    from: &'a Namespace,
    /// Where its files fall without it.
    to: &'a Namespace,
    /// Whether a region is inside it.
    nested: bool,
}

/// The entry at the path of `names` in the tree `root`, if any, and if the directory where
/// it is found was not met at its depth before (`seen`): what is below one met was copied
/// then.
async fn entry_at<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    root: TreeId,
    names: &[&str],
    seen: &mut BTreeSet<(TreeId, usize)>,
) -> Result<Option<Entry>, Error> {
    let mut dir = root;
    for (depth, name) in names.iter().enumerate() {
        if !seen.insert((dir, depth)) {
            return Ok(None);
        }
        let entry = tree::lookup_async(dir, name, StoreFetch::new(&engine.objects))
            .await
            .map_err(|error| tree_error(dir, error))?;
        match entry {
            Some(entry) if depth + 1 == names.len() => return Ok(Some(entry)),
            Some(Entry::Dir { tree, .. }) => dir = tree,
            None | Some(Entry::File { .. } | Entry::Conflict { .. }) => return Ok(None),
        }
    }
    Ok(None)
}
