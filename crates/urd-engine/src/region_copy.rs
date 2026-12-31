//! The copy of the history of a region's folder into its namespace, for a region declared
//! over a folder that already had files: a job that runs in the background, and goes on from
//! where it stopped.
//!
//! 1. **The copy.** Every changeset of the index, in the order of its keys, its tree walked
//!    down to the folder and through it (each directory once), and each content found
//!    copied into the region's namespace from the namespace the folder fell in before the
//!    region, once. After a few changesets, the contents copied are durable, and the job
//!    record ([`CopyJob`]) says the last changeset done, so a run cut anywhere goes on from
//!    there. A changeset made known after the region's own transaction needs no copy: it was
//!    checked against the regions that hold it, so its files' contents are in the region,
//!    and those it did not change come from changesets known before, which the copy reads.
//! 2. **The withdrawal.** Once every content is copied: which of them a public path uses, in
//!    the tree of any changeset (the region folders left out, each directory that holds no
//!    region walked once). The others get a key that withdraws their public copy, written in
//!    as many transactions as needed: none withdraws anything while the region is copying.
//! 3. **Active.** One transaction makes the region active, logs it, and removes the job, on
//!    the conditions that the regions are those read and that no changeset was made known
//!    since the walk: a changeset made known meanwhile may use one of the contents at a
//!    public path, so the walk reads the new changesets, and the keys of the contents they
//!    use are removed, before it tries again.

use std::collections::BTreeSet;
use std::ops::Bound;

use urd_env::Env;
use urd_meta::{Cond, KeyRange, MetaBackend, Outcome, Txn, Write};
use urd_store::{Namespace, ObjectBackend, ObjectBackendExt, RegionId, StoreFetch};
use urd_types::conflict::Conflict;
use urd_types::id::{ChangesetId, ConflictId, ContentId, TreeId};
use urd_types::path::RepoPath;
use urd_types::tree::{self, Entry};

use crate::engine::{Engine, tree_error};
use crate::query::index_id;
use crate::state::{
    CopyJob, INDEX_PREFIX, KNOWN_KEY, REGION_COPY_PREFIX, REGION_LOG_PREFIX, REGIONS_KEY,
    StateError, StateProblem, decode_index, decode_withdrawn, encode_region_change, encode_regions,
    index_key, region_copy_key, withdrawn_key,
};
use crate::{CopyProgress, Damage, Error, Refusal, Region, RegionChange, RegionMap, RegionState};

/// How many keys of the index a scan reads at a time.
const SCAN_PAGE: usize = 1000;

/// The most bytes of contents the copy holds before it puts them.
const COPY_BYTES: usize = 8 << 20;

/// The most contents the copy puts in one call.
const COPY_ITEMS: usize = 256;

/// How many changesets the copy reads between two records of how far it is.
const PROGRESS_EVERY: u64 = 1000;

/// The most keys of withdrawn copies one transaction writes or removes.
const KEYS_PER_TXN: usize = 400;

/// How many times the last step runs while changesets are made known under it.
const ACTIVE_ATTEMPTS: usize = 32;

/// How a run of the copy of one region ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Copied {
    /// The region is active.
    Active,
    /// The region is gone, active already, or another run took the copy over.
    Stopped,
}

/// Runs the copy of every region that is copying, one after the other, until none is. See
/// [`Engine::copy_regions`].
pub(crate) async fn run_all<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
) -> Result<Vec<RegionId>, Error> {
    let mut active = Vec::new();
    let mut tried = BTreeSet::new();
    loop {
        let (regions, _) = engine.read_regions().await?;
        // A job whose region is gone or active is left from a removal or a run cut short.
        for (id, version) in jobs(engine).await? {
            if !regions.is_copying(&id) {
                let txn = Txn::new(
                    vec![Cond::VersionEq(region_copy_key(&id), version)],
                    vec![Write::Delete(region_copy_key(&id))],
                );
                engine.meta.txn(txn).await.map_err(Error::meta)?;
            }
        }
        let Some(region) = regions
            .regions()
            .into_iter()
            .find(|region| region.state.is_copying() && !tried.contains(&region.id))
            .cloned()
        else {
            return Ok(active);
        };
        tried.insert(region.id.clone());
        if copy(engine, &region.id).await? == Copied::Active {
            active.push(region.id);
        }
    }
}

/// The regions of `regions` that are copying, each with how far its copy is.
pub(crate) async fn with_progress<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    regions: RegionMap,
) -> Result<RegionMap, Error> {
    if !regions.any_copying() {
        return Ok(regions);
    }
    let mut map = regions.clone();
    for region in regions.regions() {
        if !region.state.is_copying() {
            continue;
        }
        let progress = read_job(engine, &region.id)
            .await?
            .map_or_else(CopyProgress::default, |(job, _)| job.progress());
        let mut region = region.clone();
        region.state = RegionState::Copying(progress);
        map = map.with(region);
    }
    Ok(map)
}

/// The regions that have a job, each with the version of its record.
async fn jobs<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
) -> Result<Vec<(RegionId, u64)>, Error> {
    let read = engine
        .meta
        .scan(KeyRange::prefix(REGION_COPY_PREFIX), usize::MAX)
        .await
        .map_err(Error::meta)?;
    let mut jobs = Vec::with_capacity(read.value.len());
    for (key, entry) in read.value {
        let id = key
            .strip_prefix(REGION_COPY_PREFIX)
            .and_then(|id| std::str::from_utf8(id).ok())
            .and_then(|id| RegionId::new(id).ok())
            .ok_or_else(|| {
                Error::from(StateError {
                    key: key.clone(),
                    problem: StateProblem::NotCanonical,
                })
            })?;
        jobs.push((id, entry.version));
    }
    Ok(jobs)
}

/// The job of the region `id`, with the version of its record, if it has one.
async fn read_job<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    id: &RegionId,
) -> Result<Option<(CopyJob, u64)>, Error> {
    let key = region_copy_key(id);
    let read = engine.meta.get(&key).await.map_err(Error::meta)?;
    match read.value {
        None => Ok(None),
        Some(entry) => Ok(Some((CopyJob::decode(&key, &entry.value)?, entry.version))),
    }
}

/// Writes `job` as the job of the region `id`, on the condition that its record is at
/// `version` (absent for `None`): the new version, or `None` if the condition failed.
async fn put_job<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    id: &RegionId,
    job: &CopyJob,
    version: Option<u64>,
) -> Result<Option<u64>, Error> {
    let key = region_copy_key(id);
    let condition = match version {
        None => Cond::Absent(key.clone()),
        Some(version) => Cond::VersionEq(key.clone(), version),
    };
    let txn = Txn::new(vec![condition], vec![Write::Put(key, job.encode())]);
    match engine.meta.txn(txn).await.map_err(Error::meta)? {
        Outcome::Committed { revision } => Ok(Some(revision)),
        Outcome::Conflict { .. } => Ok(None),
    }
}

/// Runs the copy of the region `id` to its end, from where its job says it is.
async fn copy<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    id: &RegionId,
) -> Result<Copied, Error> {
    loop {
        let (regions, _) = engine.read_regions().await?;
        let Some(region) = regions.get(id).filter(|region| region.state.is_copying()) else {
            return Ok(Copied::Stopped);
        };
        let region = region.clone();
        let Some((job, version)) = read_job(engine, id).await? else {
            // A region copying without its job, whose removal failed after it stopped the
            // copy: the copy starts again.
            put_job(engine, id, &CopyJob::default(), None).await?;
            continue;
        };
        if job.withdrawing {
            return Box::pin(withdraw(engine, &region, version)).await;
        }
        if !Box::pin(copy_contents(engine, &regions, &region, job, version)).await? {
            return Ok(Copied::Stopped);
        }
    }
}

/// The first step: copies the contents of the folder of `region` in every changeset, from
/// where `job` (whose record is at `version`) says it is. Whether it finished it; `false` if
/// it stopped, as another run took the copy over or the region is no longer copying.
async fn copy_contents<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    regions: &RegionMap,
    region: &Region,
    mut job: CopyJob,
    mut version: u64,
) -> Result<bool, Error> {
    let id = &region.id;
    if job.after.is_none() && job.known == 0 {
        job.known = count_known(engine).await?;
    }
    let mut copier = Copier {
        from: regions.around(id),
        to: Namespace::Region(id.clone()),
        met: BTreeSet::new(),
        waiting: Vec::new(),
        held: 0,
        copied: 0,
        put: false,
    };
    let mut walk = FolderWalk::new(regions, region);
    let mut changesets = Changesets::after(job.after);
    let mut since = 0;
    let mut found = Vec::new();
    loop {
        let page = changesets.next_page(engine).await?;
        if page.is_empty() {
            break;
        }
        for changeset in page {
            let root = engine.tree_of(changeset).await?;
            walk.contents(engine, root, &mut found).await?;
            for content in found.drain(..) {
                copier.copy(engine, content).await?;
            }
            for conflict in walk.conflicts.drain(..) {
                engine
                    .objects
                    .put_object_in(&copier.to, &conflict)
                    .await
                    .map_err(Error::objects)?;
            }
            job.changesets += 1;
            job.after = Some(changeset);
            since += 1;
            // Once contents were put, the rest of those met so far are put too, and the
            // record says how far the copy is: a run cut later goes on from here.
            if since >= PROGRESS_EVERY || copier.put {
                copier.flush(engine).await?;
                copier.put = false;
                job.copied += std::mem::take(&mut copier.copied);
                let Some(next) = put_job(engine, id, &job, Some(version)).await? else {
                    return Ok(false);
                };
                version = next;
                since = 0;
                if !engine.read_regions().await?.0.is_copying(id) {
                    return Ok(false);
                }
            }
        }
    }
    copier.flush(engine).await?;
    job.copied += copier.copied;
    job.withdrawing = true;
    job.after = None;
    Ok(put_job(engine, id, &job, Some(version)).await?.is_some())
}

/// How many changesets the index holds.
async fn count_known<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
) -> Result<u64, Error> {
    let mut changesets = Changesets::after(None);
    let mut count = 0_u64;
    loop {
        let page = changesets.next_page(engine).await?;
        if page.is_empty() {
            return Ok(count);
        }
        count += u64::try_from(page.len()).unwrap_or(u64::MAX);
    }
}

/// The contents of a copy, read where the folder's files were and put in the region.
struct Copier {
    /// The namespace the folder fell in before the region.
    from: Namespace,
    /// The region's namespace.
    to: Namespace,
    /// The contents met.
    met: BTreeSet<ContentId>,
    /// The contents read and not put yet.
    waiting: Vec<Vec<u8>>,
    /// Their bytes.
    held: usize,
    /// The contents put, or read to be, since the count was last taken.
    copied: u64,
    /// Whether contents were put since the record of how far the copy is was last written.
    put: bool,
}

impl Copier {
    /// Copies `content`, unless it was met already or the region holds it.
    async fn copy<E: Env, O: ObjectBackend, M: MetaBackend>(
        &mut self,
        engine: &Engine<E, O, M>,
        content: ContentId,
    ) -> Result<(), Error> {
        if !self.met.insert(content) {
            return Ok(());
        }
        let objects = &engine.objects;
        if objects
            .has_in(&self.to, content.hash())
            .await
            .map_err(Error::objects)?
        {
            return Ok(());
        }
        let mut bytes = objects
            .get_content_in(&self.from, content)
            .await
            .map_err(Error::objects)?;
        // A region around it copying too may not hold it yet: its public copy is the one,
        // withdrawn or not, which only the region's own copy reads.
        if bytes.is_none() && !self.from.is_public() {
            bytes = objects.get_content(content).await.map_err(Error::objects)?;
        }
        let Some(bytes) = bytes else {
            // Held nowhere: nothing to copy.
            return Ok(());
        };
        self.held += bytes.len();
        self.waiting.push(bytes);
        self.copied += 1;
        if self.held >= COPY_BYTES || self.waiting.len() >= COPY_ITEMS {
            self.flush(engine).await?;
            self.put = true;
        }
        Ok(())
    }

    /// Puts the contents waiting in the region.
    async fn flush<E: Env, O: ObjectBackend, M: MetaBackend>(
        &mut self,
        engine: &Engine<E, O, M>,
    ) -> Result<(), Error> {
        if self.waiting.is_empty() {
            return Ok(());
        }
        let contents = std::mem::take(&mut self.waiting)
            .into_iter()
            .map(|bytes| (bytes, None))
            .collect();
        self.held = 0;
        engine.put_all(&self.to, contents).await.map(|_| ())
    }
}

/// The last steps: withdraws the public copies of the contents of the folder of `region`
/// that no public path uses, then makes it active. The job's record is at `version`.
async fn withdraw<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    region: &Region,
    mut version: u64,
) -> Result<Copied, Error> {
    let id = &region.id;
    let mut walks: Option<Walks> = None;
    for _ in 0..ACTIVE_ATTEMPTS {
        let (regions, regions_version) = engine.read_regions().await?;
        let Some(now) = regions.get(id).filter(|region| region.state.is_copying()) else {
            return Ok(Copied::Stopped);
        };
        let now = now.clone();
        let generation = engine.known_generation().await?;
        // The walks hold for the folders they were made with: another region made or
        // removed makes other paths public, and they start again.
        let shape = folders(&regions);
        if walks.as_ref().is_none_or(|walks| walks.shape != shape) {
            walks = Some(Walks::new(engine, &regions, &now, shape).await?);
        }
        let Some(walks) = walks.as_mut() else {
            continue;
        };
        walks.read_new(engine).await?;
        let Some(next) = write_keys(engine, id, &walks.wanted, &walks.used, version).await? else {
            // Another run, or a removal, has the job now.
            if read_job(engine, id).await?.is_none() {
                return Ok(Copied::Stopped);
            }
            continue;
        };
        version = next;
        let mut active = now.clone();
        active.state = RegionState::Active;
        let after = regions.clone().with(active.clone());
        let change = RegionChange {
            sequence: 0,
            millis: engine.millis(),
            by: engine.actor().map(str::to_owned),
            region: id.clone(),
            before: Some(now),
            after: Some(active),
        };
        let generation = match generation {
            None => Cond::Absent(KNOWN_KEY.to_vec()),
            Some(generation) => Cond::VersionEq(KNOWN_KEY.to_vec(), generation),
        };
        // A region is there: so is the key of the regions.
        let regions_at = match regions_version {
            None => Cond::Absent(REGIONS_KEY.to_vec()),
            Some(version) => Cond::VersionEq(REGIONS_KEY.to_vec(), version),
        };
        let txn = Txn::new(
            vec![
                regions_at,
                generation,
                Cond::VersionEq(region_copy_key(id), version),
            ],
            vec![
                Write::Put(REGIONS_KEY.to_vec(), encode_regions(&after)),
                Write::Append {
                    prefix: REGION_LOG_PREFIX.to_vec(),
                    value: encode_region_change(&change),
                },
                Write::Delete(region_copy_key(id)),
            ],
        );
        match engine.meta.txn(txn).await.map_err(Error::meta)? {
            Outcome::Committed { .. } => return Ok(Copied::Active),
            Outcome::Conflict { .. } => {
                if read_job(engine, id).await?.is_none() {
                    return Ok(Copied::Stopped);
                }
            }
        }
    }
    Err(Error::Refused(Refusal::ChangedDuringCall))
}

/// The folders of the regions of `regions`, with their ids: what the paths' namespaces
/// depend on.
fn folders(regions: &RegionMap) -> Vec<(RepoPath, RegionId)> {
    regions
        .regions()
        .into_iter()
        .map(|region| (region.folder.clone(), region.id.clone()))
        .collect()
}

/// Writes the keys that withdraw the public copies of `wanted` that `used` does not hold,
/// and removes those of `used`, in transactions on the condition that the job's record is
/// at `version`, each putting it again: its version after, or `None` if a condition failed.
async fn write_keys<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    id: &RegionId,
    wanted: &BTreeSet<ContentId>,
    used: &BTreeSet<ContentId>,
    mut version: u64,
) -> Result<Option<u64>, Error> {
    let ids: Vec<ContentId> = wanted.iter().copied().collect();
    let value = id.as_str().as_bytes().to_vec();
    let job_key = region_copy_key(id);
    for part in ids.chunks(KEYS_PER_TXN) {
        let keys: Vec<Vec<u8>> = part.iter().map(|&content| withdrawn_key(content)).collect();
        let read = engine
            .meta
            .get_many(keys.clone())
            .await
            .map_err(Error::meta)?;
        let mut conditions = vec![Cond::VersionEq(job_key.clone(), version)];
        let mut writes = Vec::new();
        for ((content, key), entry) in part.iter().zip(keys).zip(read.value) {
            match (used.contains(content), entry) {
                // Used at a public path: public, whoever withdrew it.
                (true, Some(entry)) => {
                    conditions.push(Cond::VersionEq(key.clone(), entry.version));
                    writes.push(Write::Delete(key));
                }
                (true, None) => {}
                (false, None) => {
                    conditions.push(Cond::Absent(key.clone()));
                    writes.push(Write::Put(key, value.clone()));
                }
                // Withdrawn already, by this copy or another region's.
                (false, Some(entry)) => {
                    decode_withdrawn(&key, &entry.value)?;
                }
            }
        }
        if writes.is_empty() {
            continue;
        }
        let read_job = engine.meta.get(&job_key).await.map_err(Error::meta)?;
        let Some(job) = read_job.value else {
            return Ok(None);
        };
        writes.push(Write::Put(job_key.clone(), job.value));
        match engine
            .meta
            .txn(Txn::new(conditions, writes))
            .await
            .map_err(Error::meta)?
        {
            Outcome::Committed { revision } => version = revision,
            Outcome::Conflict { .. } => return Ok(None),
        }
    }
    Ok(Some(version))
}

/// The walks of the withdrawal: the contents of the region's folder, and those of them that
/// a public path uses, in the changesets read so far.
struct Walks {
    /// The folders of the regions the walks are for.
    shape: Vec<(RepoPath, RegionId)>,
    /// The contents of the region's folder in the changesets known when the withdrawal
    /// started: those whose public copies it withdraws, unless used.
    wanted: BTreeSet<ContentId>,
    /// Those of `wanted` that a public path uses.
    used: BTreeSet<ContentId>,
    /// The walk of the public paths.
    public: PublicWalk,
    /// The changesets read by the walk of the public paths.
    read: BTreeSet<ChangesetId>,
}

impl Walks {
    /// The walks for `regions`, which hold `region`, with the contents of its folder in
    /// every changeset known now.
    async fn new<E: Env, O: ObjectBackend, M: MetaBackend>(
        engine: &Engine<E, O, M>,
        regions: &RegionMap,
        region: &Region,
        shape: Vec<(RepoPath, RegionId)>,
    ) -> Result<Self, Error> {
        let mut walk = FolderWalk::new(regions, region);
        let mut changesets = Changesets::after(None);
        let mut found = Vec::new();
        let mut wanted = BTreeSet::new();
        loop {
            let page = changesets.next_page(engine).await?;
            if page.is_empty() {
                break;
            }
            for changeset in page {
                let root = engine.tree_of(changeset).await?;
                walk.contents(engine, root, &mut found).await?;
                wanted.extend(found.drain(..));
                // Copied already: only the files they name are withdrawn.
                walk.conflicts.clear();
            }
        }
        Ok(Self {
            shape,
            wanted,
            used: BTreeSet::new(),
            public: PublicWalk::new(regions),
            read: BTreeSet::new(),
        })
    }

    /// Walks the public paths of every changeset of the index not walked yet.
    async fn read_new<E: Env, O: ObjectBackend, M: MetaBackend>(
        &mut self,
        engine: &Engine<E, O, M>,
    ) -> Result<(), Error> {
        let mut changesets = Changesets::after(None);
        loop {
            let page = changesets.next_page(engine).await?;
            if page.is_empty() {
                return Ok(());
            }
            for changeset in page {
                if !self.read.insert(changeset) {
                    continue;
                }
                let root = engine.tree_of(changeset).await?;
                self.public
                    .uses(engine, root, &self.wanted, &mut self.used)
                    .await?;
            }
        }
    }
}

/// The walk of the folder of a region through the trees of changesets: the contents of the
/// files whose namespace is the region's (those of a region inside it left out), each
/// directory met once.
pub(crate) struct FolderWalk {
    /// The regions, the region among them.
    regions: RegionMap,
    /// The region's namespace.
    region: Namespace,
    /// Its folder.
    folder: RepoPath,
    /// Whether a region is inside it: the namespace of a file then depends on its path.
    nested: bool,
    /// The trees met on the way down to the folder, with their depths.
    above: BTreeSet<(TreeId, usize)>,
    /// The directories of the folder walked, when no region is inside it: such a directory
    /// holds the same files wherever it is.
    dirs: BTreeSet<TreeId>,
    /// The directories walked at their paths, when a region is inside it.
    at: BTreeSet<(TreeId, RepoPath)>,
    /// The namespace the folder fell in before the region, where its conflicts are read.
    from: Namespace,
    /// The conflicts met, each once: the contents they name are found with the others, and
    /// the objects themselves are the caller's to take.
    pub(crate) conflicts: Vec<Conflict>,
    /// The ids of the conflicts met.
    met: BTreeSet<ConflictId>,
}

impl FolderWalk {
    /// The walk of the folder of `region`, one of `regions`.
    pub(crate) fn new(regions: &RegionMap, region: &Region) -> Self {
        Self {
            regions: regions.clone(),
            region: Namespace::Region(region.id.clone()),
            folder: region.folder.clone(),
            nested: regions.has_inside(&region.folder),
            above: BTreeSet::new(),
            dirs: BTreeSet::new(),
            at: BTreeSet::new(),
            from: regions.around(&region.id),
            conflicts: Vec::new(),
            met: BTreeSet::new(),
        }
    }

    /// Adds to `found` the files the conflict `id` names, and keeps the conflict, read where
    /// the folder's files were, if it was not met before.
    async fn conflict<E: Env, O: ObjectBackend, M: MetaBackend>(
        &mut self,
        engine: &Engine<E, O, M>,
        id: ConflictId,
        found: &mut Vec<ContentId>,
    ) -> Result<(), Error> {
        if !self.met.insert(id) {
            return Ok(());
        }
        if let Some(conflict) = conflict_in(engine, &self.from, id).await? {
            found.extend(named_files(&conflict));
            self.conflicts.push(conflict);
        }
        Ok(())
    }

    /// Adds to `found` the contents of the folder in the tree `root` that were not met in
    /// the trees walked before.
    pub(crate) async fn contents<E: Env, O: ObjectBackend, M: MetaBackend>(
        &mut self,
        engine: &Engine<E, O, M>,
        root: TreeId,
        found: &mut Vec<ContentId>,
    ) -> Result<(), Error> {
        let names: Vec<&str> = self.folder.components().collect();
        let mut dir = root;
        let mut entry = None;
        for (depth, name) in names.iter().enumerate() {
            if !self.above.insert((dir, depth)) {
                return Ok(());
            }
            let next = tree::lookup_async(dir, name, StoreFetch::new(&engine.objects))
                .await
                .map_err(|error| tree_error(dir, error))?;
            match next {
                Some(next) if depth + 1 == names.len() => entry = Some(next),
                Some(Entry::Dir { tree, .. }) => dir = tree,
                None | Some(Entry::File { .. } | Entry::Conflict { .. }) => return Ok(()),
            }
        }
        match entry {
            Some(Entry::File { content, .. }) => found.push(content),
            Some(Entry::Dir { tree, .. }) => self.walk(engine, tree, found).await?,
            Some(Entry::Conflict { conflict }) => self.conflict(engine, conflict, found).await?,
            None => {}
        }
        Ok(())
    }

    /// Adds to `found` the contents of the directory `tree` of the folder, at any depth.
    async fn walk<E: Env, O: ObjectBackend, M: MetaBackend>(
        &mut self,
        engine: &Engine<E, O, M>,
        tree: TreeId,
        found: &mut Vec<ContentId>,
    ) -> Result<(), Error> {
        let mut dirs = vec![(tree, self.folder.clone())];
        while let Some((dir, at)) = dirs.pop() {
            let first = if self.nested {
                self.at.insert((dir, at.clone()))
            } else {
                self.dirs.insert(dir)
            };
            if !first {
                continue;
            }
            let mut entries = tree::entries_async(dir, StoreFetch::new(&engine.objects));
            while let Some(next) = entries.next().await {
                let (name, entry) = next.map_err(|error| tree_error(dir, error))?;
                // A path in a tree is never too long: its changeset was checked.
                let Ok(inner) = at.join(&name) else {
                    continue;
                };
                if self.nested && self.regions.namespace_of(&inner) != self.region {
                    // A region inside: its contents are its own.
                    continue;
                }
                match entry {
                    Entry::Dir { tree, .. } => dirs.push((tree, inner)),
                    Entry::File { content, .. } => found.push(content),
                    Entry::Conflict { conflict } => self.conflict(engine, conflict, found).await?,
                }
            }
        }
        Ok(())
    }
}

/// The walk of the public paths of the trees of changesets: the region folders left out,
/// each directory that holds no region, and is in none, walked once wherever it is met.
pub(crate) struct PublicWalk {
    /// The regions.
    regions: RegionMap,
    /// The directories walked that touch no region.
    plain: BTreeSet<TreeId>,
    /// The directories walked at their paths, which hold a region.
    at: BTreeSet<(TreeId, String)>,
}

impl PublicWalk {
    /// The walk of the public paths with `regions`.
    pub(crate) fn new(regions: &RegionMap) -> Self {
        Self {
            regions: regions.clone(),
            plain: BTreeSet::new(),
            at: BTreeSet::new(),
        }
    }

    /// Adds to `used` each of `wanted` that a public path of the tree `root` holds.
    pub(crate) async fn uses<E: Env, O: ObjectBackend, M: MetaBackend>(
        &mut self,
        engine: &Engine<E, O, M>,
        root: TreeId,
        wanted: &BTreeSet<ContentId>,
        used: &mut BTreeSet<ContentId>,
    ) -> Result<(), Error> {
        // Each directory, with its path if it touches a region.
        let mut dirs: Vec<(TreeId, Option<String>)> = Vec::new();
        if self.regions.touches("") {
            if self.at.insert((root, String::new())) {
                dirs.push((root, Some(String::new())));
            }
        } else if self.plain.insert(root) {
            dirs.push((root, None));
        }
        while let Some((dir, at)) = dirs.pop() {
            let mut entries = tree::entries_async(dir, StoreFetch::new(&engine.objects));
            while let Some(next) = entries.next().await {
                let (name, entry) = next.map_err(|error| tree_error(dir, error))?;
                let inner = at.as_ref().map(|at| joined(at, name.as_str()));
                match (entry, inner) {
                    (Entry::Dir { tree, .. }, None) => {
                        if self.plain.insert(tree) {
                            dirs.push((tree, None));
                        }
                    }
                    (Entry::Dir { tree, .. }, Some(inner)) => {
                        let Ok(path) = RepoPath::new(&inner) else {
                            continue;
                        };
                        if !self.regions.namespace_of(&path).is_public() {
                            // A region's folder, or in one: not public.
                            continue;
                        }
                        if self.regions.touches(&inner) {
                            if self.at.insert((tree, inner.clone())) {
                                dirs.push((tree, Some(inner)));
                            }
                        } else if self.plain.insert(tree) {
                            dirs.push((tree, None));
                        }
                    }
                    (Entry::Conflict { conflict }, inner) => {
                        let public = match inner {
                            None => true,
                            Some(inner) => RepoPath::new(&inner)
                                .is_ok_and(|path| self.regions.namespace_of(&path).is_public()),
                        };
                        if !public {
                            continue;
                        }
                        // The files a public conflict names are used by a public path.
                        if let Some(conflict) =
                            conflict_in(engine, &Namespace::Public, conflict).await?
                        {
                            for content in named_files(&conflict) {
                                if wanted.contains(&content) {
                                    used.insert(content);
                                }
                            }
                        }
                    }
                    (Entry::File { content, .. }, inner) => {
                        let public = match inner {
                            None => true,
                            Some(inner) => RepoPath::new(&inner)
                                .is_ok_and(|path| self.regions.namespace_of(&path).is_public()),
                        };
                        if public && wanted.contains(&content) {
                            used.insert(content);
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

/// The conflict `id` of a path whose files were in the namespace `from`: read there, or in
/// the public namespace where a region around it, copying too, lacks it yet; `None` if it
/// is held in neither.
pub(crate) async fn conflict_in<E: Env, O: ObjectBackend, M: MetaBackend>(
    engine: &Engine<E, O, M>,
    from: &Namespace,
    id: ConflictId,
) -> Result<Option<Conflict>, Error> {
    let objects = &engine.objects;
    let mut found = objects
        .get_object_in(from, id)
        .await
        .map_err(Error::objects)?;
    if found.is_none() && !from.is_public() {
        found = objects.get_object(id).await.map_err(Error::objects)?;
    }
    Ok(found)
}

/// The contents of the files `conflict` names: its base's and its sides'.
pub(crate) fn named_files(conflict: &Conflict) -> impl Iterator<Item = ContentId> + '_ {
    conflict
        .base
        .iter()
        .chain(conflict.sides.iter().flatten())
        .map(|file| file.content)
}

/// The path of the entry `name` of the directory at `dir`, `""` for the root.
fn joined(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}

/// The changesets of the index, a page at a time, in the order of their keys.
pub(crate) struct Changesets {
    /// The key of the last entry read.
    last: Option<Vec<u8>>,
    /// Whether the index was read to its end.
    done: bool,
}

impl Changesets {
    /// The changesets after `after` in the order of the index: all of them for `None`.
    pub(crate) fn after(after: Option<ChangesetId>) -> Self {
        Self {
            last: after.map(index_key),
            done: false,
        }
    }

    /// The next page: empty once every changeset was given. The changesets of workspaces'
    /// bubbles are left out: their contents stay in their bubbles until a land promotes
    /// them, to the namespaces of the regions as they are then. A page of the index that
    /// holds only those is passed over, so that a page given is empty only at the end.
    pub(crate) async fn next_page<E: Env, O: ObjectBackend, M: MetaBackend>(
        &mut self,
        engine: &Engine<E, O, M>,
    ) -> Result<Vec<ChangesetId>, Error> {
        let mut ids = Vec::new();
        while ids.is_empty() && !self.done {
            let start = match self.last.take() {
                None => Bound::Included(INDEX_PREFIX.to_vec()),
                Some(key) => Bound::Excluded(key),
            };
            let range = KeyRange::new(start, KeyRange::prefix(INDEX_PREFIX).end);
            let read = engine
                .meta
                .scan(range, SCAN_PAGE)
                .await
                .map_err(Error::meta)?;
            self.done = read.value.len() < SCAN_PAGE;
            for (key, entry) in read.value {
                let id = index_id(&key)
                    .ok_or_else(|| Error::damaged(Damage::IndexKey { key: key.clone() }))?;
                if decode_index(&key, &entry.value)?.is_none() {
                    ids.push(id);
                }
                self.last = Some(key);
            }
        }
        Ok(ids)
    }
}
