//! The trees of a batch of changesets, derived together ([`TreeBatch`]): for any history, the
//! same trees as one changeset at a time, and the same bytes in the store, every object and
//! every mapping; the objects of the batch written together, then the mappings in the order
//! of the batch; nothing the batch made read back from the store; a refused changeset leaving
//! nothing behind; a failed write leaving no mapping, and done again whole.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::common;

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use common::{Changes, Counting, Files, History, build, file, model, path, put, put_all, run};
use proptest::collection::vec;
use proptest::prelude::*;
use urd_derive::{DeriveError, Refusal, RootTree, TreeBatch, derive, derived, mapping_key};
use urd_store::{
    Fault, Faulty, MemObjects, ObjectBackend, ObjectBackendExt, Put, SetOnce, StoreError, Stored,
};
use urd_types::Hash;
use urd_types::changeset::{Changeset, FileChange};
use urd_types::id::{ChangesetId, ContentId, TreeId};
use urd_types::object::ObjectType;
use urd_types::path::RepoPath;

/// Everything a store was given: its objects, and its records.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct All {
    objects: BTreeMap<Hash, (ObjectType, Vec<u8>)>,
    records: BTreeMap<Vec<u8>, Vec<u8>>,
}

/// A store that keeps a copy of everything written to it, so that two stores can be
/// compared whole.
#[derive(Clone, Default)]
struct Copied {
    inner: MemObjects,
    all: Arc<Mutex<All>>,
}

impl Copied {
    fn all(&self) -> All {
        self.all.lock().unwrap().clone()
    }
}

impl ObjectBackend for Copied {
    async fn put(&self, ty: ObjectType, id: Hash, bytes: Vec<u8>) -> Result<Put, StoreError> {
        let put = self.inner.put(ty, id, bytes.clone()).await?;
        self.all.lock().unwrap().objects.insert(id, (ty, bytes));
        Ok(put)
    }

    fn get(&self, id: Hash) -> impl Future<Output = Result<Option<Stored>, StoreError>> + Send {
        self.inner.get(id)
    }

    fn has(&self, id: Hash) -> impl Future<Output = Result<bool, StoreError>> + Send {
        self.inner.has(id)
    }

    async fn set_record(&self, key: Vec<u8>, value: Vec<u8>) -> Result<SetOnce, StoreError> {
        let set = self.inner.set_record(key.clone(), value.clone()).await?;
        self.all.lock().unwrap().records.insert(key, value);
        Ok(set)
    }

    fn record(
        &self,
        key: &[u8],
    ) -> impl Future<Output = Result<Option<Vec<u8>>, StoreError>> + Send {
        self.inner.record(key)
    }
}

/// The changeset `id`, read from `store`.
async fn read<B: ObjectBackend>(store: &B, id: ChangesetId) -> Changeset {
    store.get_object::<Changeset>(id).await.unwrap().unwrap()
}

/// The names of paths: `a-` sorts before `a/…` by its text, after it by components.
const NAMES: [&str; 4] = ["a", "b", "a-", "c.d"];

/// Every path of one to three names.
fn pool() -> Vec<RepoPath> {
    let mut paths = Vec::new();
    let mut level: Vec<String> = vec![String::new()];
    for _ in 0..3 {
        let mut next = Vec::new();
        for prefix in &level {
            for name in NAMES {
                let text = if prefix.is_empty() {
                    name.to_owned()
                } else {
                    format!("{prefix}/{name}")
                };
                paths.push(path(&text));
                next.push(text);
            }
        }
        level = next;
    }
    paths
}

/// The size of the directory `big`, when there is one: about where it is cut into shards.
const BIG: u64 = 1_400;

fn big_path(i: u64) -> RepoPath {
    path(&format!("big/f{i:05}"))
}

/// What a step does, before it is made valid.
#[derive(Clone, Debug)]
enum Op {
    /// A file at a path of the pool.
    Put { at: usize, n: u64 },
    /// A deletion of one of the files there are.
    Delete { at: usize },
    /// One of the files there are moved to a path of the pool: deleted, and the same file
    /// written there.
    Rename { at: usize, to: usize },
    /// Every file of one of the directories there are deleted.
    Empty { at: usize },
    /// One of the files there are deleted, and a file written below its path.
    FileToDir { at: usize, name: usize, n: u64 },
    /// One of the files there are written again, the same.
    Same { at: usize },
    /// A file at one of the directories there are.
    DirToFile { at: usize, n: u64 },
    /// A run of files of `big` written or deleted.
    Big {
        start: u64,
        count: u64,
        delete: bool,
    },
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        3 => (any::<usize>(), 0..50_u64).prop_map(|(at, n)| Op::Put { at, n }),
        2 => any::<usize>().prop_map(|at| Op::Delete { at }),
        2 => (any::<usize>(), any::<usize>()).prop_map(|(at, to)| Op::Rename { at, to }),
        1 => any::<usize>().prop_map(|at| Op::Empty { at }),
        1 => (any::<usize>(), 0..NAMES.len(), 0..50_u64)
            .prop_map(|(at, name, n)| Op::FileToDir { at, name, n }),
        1 => any::<usize>().prop_map(|at| Op::Same { at }),
        1 => (any::<usize>(), 0..50_u64).prop_map(|(at, n)| Op::DirToFile { at, n }),
        2 => (0..BIG + 100, 1..60_u64, any::<bool>())
            .prop_map(|(start, count, delete)| Op::Big { start, count, delete }),
    ]
}

/// The directories of `files`.
fn directories(files: &Files) -> Vec<RepoPath> {
    let all: BTreeSet<RepoPath> = files.keys().flat_map(common::ancestors).collect();
    all.into_iter().collect()
}

/// The candidates that `ops` give on `files`, in no order, some invalid.
fn candidates(files: &Files, ops: &[Op]) -> Vec<(RepoPath, FileChange)> {
    let pool = pool();
    let existing: Vec<&RepoPath> = files.keys().collect();
    let dirs = directories(files);
    let pick = |at: usize| (!existing.is_empty()).then(|| existing[at % existing.len()].clone());
    let mut out = Vec::new();
    for op in ops {
        match *op {
            Op::Put { at, n } => out.push((pool[at % pool.len()].clone(), put(file(n)))),
            Op::Delete { at } => out.extend(pick(at).map(|path| (path, FileChange::Delete))),
            Op::Rename { at, to } => {
                if let Some(from) = pick(at) {
                    let moved = files[&from];
                    out.push((from, FileChange::Delete));
                    out.push((pool[to % pool.len()].clone(), put(moved)));
                }
            }
            Op::Empty { at } => {
                if !dirs.is_empty() {
                    let dir = &dirs[at % dirs.len()];
                    for path in files.keys().filter(|path| dir.is_ancestor_of(path)) {
                        out.push((path.clone(), FileChange::Delete));
                    }
                }
            }
            Op::FileToDir { at, name, n } => {
                if let Some(old) = pick(at) {
                    let below = path(&format!("{old}/{}", NAMES[name]));
                    out.push((old, FileChange::Delete));
                    out.push((below, put(file(n))));
                }
            }
            Op::Same { at } => {
                if let Some(path) = pick(at) {
                    let same = files[&path];
                    out.push((path, put(same)));
                }
            }
            Op::DirToFile { at, n } => {
                if !dirs.is_empty() {
                    out.push((dirs[at % dirs.len()].clone(), put(file(n))));
                }
            }
            Op::Big {
                start,
                count,
                delete,
            } => {
                for i in start..start + count {
                    let change = if delete {
                        FileChange::Delete
                    } else {
                        put(file(i + 7))
                    };
                    out.push((big_path(i), change));
                }
            }
        }
    }
    out
}

/// The valid changes among `candidates` on `files`: the first of each path, in order, each
/// kept if the model accepts it after the ones kept before it.
fn valid(files: &Files, candidates: Vec<(RepoPath, FileChange)>) -> Changes {
    let mut sorted = Changes::new();
    for (path, change) in candidates {
        sorted.entry(path).or_insert(change);
    }
    let mut kept = Changes::new();
    for (path, change) in sorted {
        if fits(files, &kept, &path, &change) {
            kept.insert(path, change);
        }
    }
    kept
}

/// Whether the model accepts `change` at `path` after `kept`: it depends only on the last of
/// them and on those at the ancestors of `path`.
fn fits(files: &Files, kept: &Changes, path: &RepoPath, change: &FileChange) -> bool {
    let mut some: Changes = common::ancestors(path)
        .into_iter()
        .filter_map(|ancestor| kept.get(&ancestor).map(|change| (ancestor, change.clone())))
        .collect();
    if let Some((last, change)) = kept.last_key_value() {
        some.insert(last.clone(), change.clone());
    }
    some.insert(path.clone(), change.clone());
    model(files, &some).is_ok()
}

/// The files written by `(at, n)` pairs on nothing, those the model accepts, and the
/// directory `big` of `BIG` files and `extra` more if there is one.
fn first_files(pairs: &[(usize, u64)], big: Option<u64>) -> Files {
    let pool = pool();
    let candidates: Vec<(RepoPath, FileChange)> = pairs
        .iter()
        .map(|&(at, n)| (pool[at % pool.len()].clone(), put(file(n))))
        .collect();
    let mut files = model(&Files::new(), &valid(&Files::new(), candidates)).unwrap();
    if let Some(extra) = big {
        files.extend((0..BIG + extra).map(|i| (big_path(i), file(i))));
    }
    files
}

/// How a step meets the rest of history.
#[derive(Clone, Debug)]
enum Merge {
    /// A changeset with one parent.
    None,
    /// A merge with a changeset without parents, of these files.
    Unrelated(Vec<(usize, u64)>),
    /// A merge with a branch off a changeset this many steps back, which makes these
    /// changes.
    Branch(usize, Vec<Op>),
}

fn merge() -> impl Strategy<Value = Merge> {
    prop_oneof![
        4 => Just(Merge::None),
        1 => vec((any::<usize>(), 0..50_u64), 0..8).prop_map(Merge::Unrelated),
        1 => (0..4_usize, vec(op(), 0..6)).prop_map(|(back, ops)| Merge::Branch(back, ops)),
    ]
}

#[derive(Clone, Debug)]
struct Story {
    first: Vec<(usize, u64)>,
    big: Option<u64>,
    steps: Vec<(Vec<Op>, Merge)>,
    /// How many changesets, of those made, are derived one at a time before the batch.
    before: usize,
    /// After which changesets of the batch it writes what it holds: drawn per changeset.
    writes: Vec<bool>,
}

fn story() -> impl Strategy<Value = Story> {
    (
        vec((any::<usize>(), 0..50_u64), 0..24),
        prop::option::weighted(0.3, 0..100_u64),
        vec((vec(op(), 0..12), merge()), 1..9),
        0..4_usize,
        vec(prop::bool::weighted(0.2), 24),
    )
        .prop_map(|(first, big, steps, before, writes)| Story {
            first,
            big,
            steps,
            before,
            writes,
        })
}

/// Makes the history of `story` in `store`: every changeset, in the order it was made,
/// parents first.
async fn make<B: ObjectBackend>(objects: B, story: &Story) -> Vec<ChangesetId> {
    let mut history = History::new(objects);
    let mut order = Vec::new();
    let first = first_files(&story.first, story.big);
    let id = history.commit(&[], &common::writes(&first)).await;
    order.push(id);
    let mut main = vec![(id, first)];
    for (ops, merge) in &story.steps {
        let (parent, files) = main.last().unwrap().clone();
        let changes = valid(&files, candidates(&files, ops));
        let after = model(&files, &changes).unwrap();
        let mut parents = vec![parent];
        match merge {
            Merge::None => {}
            Merge::Unrelated(pairs) => {
                let side = first_files(pairs, None);
                let id = history.commit(&[], &common::writes(&side)).await;
                order.push(id);
                parents.push(id);
            }
            Merge::Branch(back, ops) => {
                let (base, base_files) = main[main.len() - 1 - back % main.len()].clone();
                let changes = valid(&base_files, candidates(&base_files, ops));
                let id = history.commit(&[base], &changes).await;
                if !order.contains(&id) {
                    order.push(id);
                }
                if id != parent {
                    parents.push(id);
                }
            }
        }
        let id = history.commit(&parents, &changes).await;
        order.push(id);
        main.push((id, after));
    }
    order
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn a_batch_derives_and_writes_what_one_at_a_time_does(story in story()) {
        run(async {
            // One at a time, in the order they were made.
            let alone = Copied::default();
            let order = make(alone.clone(), &story).await;
            let mut trees = Vec::new();
            for &id in &order {
                trees.push(derive::<RootTree, _>(&alone, id).await.unwrap().0);
            }

            // The same history; the first changesets derived one at a time, the others in a
            // batch that writes what it holds now and then.
            let batched = Copied::default();
            prop_assert_eq!(&make(batched.clone(), &story).await, &order);
            let before = story.before.min(order.len() - 1);
            for &id in &order[..before] {
                derive::<RootTree, _>(&batched, id).await.unwrap();
            }
            let mut batch = TreeBatch::new(&batched);
            for (at, &id) in order.iter().enumerate().skip(before) {
                let changeset = read(&batched, id).await;
                let tree = batch.add(id, &changeset).await.unwrap();
                prop_assert_eq!(tree, trees[at], "changeset {}", at);
                if story.writes[at % story.writes.len()] {
                    batch.write().await.unwrap();
                }
            }
            batch.write().await.unwrap();

            let (alone, batched) = (alone.all(), batched.all());
            prop_assert_eq!(alone.records.len(), batched.records.len());
            prop_assert!(alone.records == batched.records, "the records differ");
            prop_assert_eq!(alone.objects.len(), batched.objects.len());
            prop_assert!(alone.objects == batched.objects, "the objects differ");
            Ok(())
        })?;
    }
}

/// Contents numbered `n`, as a file.
fn written(n: u64) -> FileChange {
    put(file(n))
}

/// A history of three changesets on a line, `a`, `b` and `c`, and `bad`, a child of `b`
/// that leaves a directory before the change it is refused for.
async fn line<B: ObjectBackend>(store: B) -> ([ChangesetId; 3], ChangesetId) {
    let mut history = History::new(store);
    let a = history
        .commit(
            &[],
            &common::changes([("x/f", written(1)), ("y/g", written(2))]),
        )
        .await;
    let b = history
        .commit(&[a], &common::changes([("x/h", written(3))]))
        .await;
    let bad = history
        .commit(
            &[b],
            &common::changes([("w/new", written(4)), ("zz", FileChange::Delete)]),
        )
        .await;
    let c = history
        .commit(&[b], &common::changes([("y/k", written(5))]))
        .await;
    ([a, b, c], bad)
}

#[test]
fn a_refused_changeset_leaves_nothing_and_the_batch_goes_on() {
    run(async {
        let alone = Copied::default();
        let ([a, b, c], bad) = line(alone.clone()).await;
        for id in [a, b, c] {
            derive::<RootTree, _>(&alone, id).await.unwrap();
        }
        let expected = alone.all();
        // One at a time, the refusal, and objects of the directory left before it.
        let refusal = derive::<RootTree, _>(&alone, bad).await.unwrap_err();
        let DeriveError::Refused(refusal) = refusal else {
            panic!("{refusal:?}");
        };
        assert_eq!(refusal, Refusal::DeleteMissing { path: path("zz") });
        assert!(alone.all().objects.len() > expected.objects.len());

        let batched = Copied::default();
        line(batched.clone()).await;
        let mut batch = TreeBatch::new(&batched);
        for id in [a, b] {
            batch.add(id, &read(&batched, id).await).await.unwrap();
        }
        let held = batch.held_bytes();
        match batch.add(bad, &read(&batched, bad).await).await {
            Err(DeriveError::Refused(found)) => assert_eq!(found, refusal),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            batch.held_bytes(),
            held,
            "the refused changeset held nothing"
        );
        batch.add(c, &read(&batched, c).await).await.unwrap();
        batch.write().await.unwrap();
        assert_eq!(batched.all(), expected);
        assert_eq!(derived::<RootTree, _>(&batched, bad).await.unwrap(), None);
    });
}

/// What a [`Watched`] store saw, in order.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Event {
    Put(Hash),
    Record(Vec<u8>),
}

#[derive(Default)]
struct Watch {
    events: Vec<Event>,
    in_flight: usize,
    most: usize,
}

/// A store that logs the objects and records written, in order, and counts the puts in
/// flight at once: each put waits once before it reaches the store below.
#[derive(Clone, Default)]
struct Watched {
    inner: MemObjects,
    watch: Arc<Mutex<Watch>>,
}

impl Watched {
    fn take(&self) -> Watch {
        std::mem::take(&mut *self.watch.lock().unwrap())
    }
}

/// A future that is not ready at its first poll, and is at its second.
struct Once(bool);

impl Future for Once {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.0 {
            Poll::Ready(())
        } else {
            self.0 = true;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    }
}

impl ObjectBackend for Watched {
    async fn put(&self, ty: ObjectType, id: Hash, bytes: Vec<u8>) -> Result<Put, StoreError> {
        {
            let mut watch = self.watch.lock().unwrap();
            watch.events.push(Event::Put(id));
            watch.in_flight += 1;
            watch.most = watch.most.max(watch.in_flight);
        }
        Once(false).await;
        let put = self.inner.put(ty, id, bytes).await;
        self.watch.lock().unwrap().in_flight -= 1;
        put
    }

    fn get(&self, id: Hash) -> impl Future<Output = Result<Option<Stored>, StoreError>> + Send {
        self.inner.get(id)
    }

    fn has(&self, id: Hash) -> impl Future<Output = Result<bool, StoreError>> + Send {
        self.inner.has(id)
    }

    fn set_record(
        &self,
        key: Vec<u8>,
        value: Vec<u8>,
    ) -> impl Future<Output = Result<SetOnce, StoreError>> + Send {
        self.watch
            .lock()
            .unwrap()
            .events
            .push(Event::Record(key.clone()));
        self.inner.set_record(key, value)
    }

    fn record(
        &self,
        key: &[u8],
    ) -> impl Future<Output = Result<Option<Vec<u8>>, StoreError>> + Send {
        self.inner.record(key)
    }
}

#[test]
fn the_objects_are_written_together_then_the_mappings_in_the_order_of_the_batch() {
    run(async {
        let store = Watched::default();
        let ([a, b, c], _) = line(store.clone()).await;
        let changesets = [
            (a, read(&store, a).await),
            (b, read(&store, b).await),
            (c, read(&store, c).await),
        ];
        let extra = b"held with the batch".to_vec();
        let extra_id = ObjectType::Content.hash(&extra);
        store.take();

        let mut batch = TreeBatch::new(&store);
        for (id, changeset) in &changesets {
            batch.add(*id, changeset).await.unwrap();
        }
        batch.hold(ObjectType::Content, extra_id, extra);
        assert!(
            store.take().events.is_empty(),
            "nothing is written by an add"
        );
        batch.write().await.unwrap();

        let watch = store.take();
        let puts: Vec<Hash> = watch
            .events
            .iter()
            .filter_map(|event| match event {
                Event::Put(hash) => Some(*hash),
                Event::Record(_) => None,
            })
            .collect();
        let records: Vec<Vec<u8>> = watch
            .events
            .iter()
            .filter_map(|event| match event {
                Event::Record(key) => Some(key.clone()),
                Event::Put(_) => None,
            })
            .collect();
        // Every object once, all in flight at once, all before the first mapping.
        let distinct: BTreeSet<&Hash> = puts.iter().collect();
        assert_eq!(distinct.len(), puts.len(), "an object written twice");
        assert!(puts.contains(&extra_id), "the object held is written");
        assert_eq!(watch.most, puts.len(), "the objects are written together");
        assert!(matches!(
            watch.events.get(puts.len()),
            Some(Event::Record(_))
        ));
        assert!(
            watch.events[..puts.len()]
                .iter()
                .all(|event| matches!(event, Event::Put(_)))
        );
        assert_eq!(
            records,
            [a, b, c].map(mapping_key::<RootTree>),
            "the mappings, in the order of the batch"
        );
        // And written again, nothing.
        batch.write().await.unwrap();
        assert_eq!(store.take().events, []);
    });
}

/// A tree of 100 directories of 100 files, file `n` in directory `n % 100`.
fn hundred_by_hundred() -> Files {
    (0..10_000_u64)
        .map(|n| (path(&format!("d{:02}/f{n:04}", n % 100)), file(n)))
        .collect()
}

#[test]
fn a_batch_reads_nothing_it_made_and_no_object_twice() {
    run(async {
        let store = Counting::new(MemObjects::new());
        let base = hundred_by_hundred();
        let (root, objects) = build(&base);
        put_all(&store, objects).await;
        let mut history = History::new(store.clone());
        let first = history.commit(&[], &Changes::new()).await;
        store
            .set_record(
                mapping_key::<RootTree>(first),
                root.hash().as_bytes().to_vec(),
            )
            .await
            .unwrap();
        // A line of 20 changesets, each writing new files in five directories.
        let mut line = Vec::new();
        let mut tip = first;
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        for step in 0..20_u64 {
            let changes: Changes = (0..5)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    let n = seed % 10_000;
                    (
                        path(&format!("d{:02}/f{n:04}", n % 100)),
                        written(20_000 + step),
                    )
                })
                .collect();
            tip = history.commit(&[tip], &changes).await;
            line.push((tip, read(&store.inner, tip).await));
        }
        store.take();

        let mut batch = TreeBatch::new(&store);
        for (id, changeset) in &line {
            batch.add(*id, changeset).await.unwrap();
        }
        let added = store.take();
        batch.write().await.unwrap();
        let written = store.take();
        let made: BTreeSet<Hash> = written.puts.iter().copied().collect();

        assert!(added.puts.is_empty() && added.set_records == 0);
        let read: BTreeSet<Hash> = added.gets.iter().copied().collect();
        assert_eq!(read.len(), added.gets.len(), "an object read twice");
        assert!(read.is_disjoint(&made), "an object the batch made was read");
        // No changeset is read: the batch is given them. The records read: the mapping of
        // each changeset, and of the first one's parent.
        assert!(line.iter().all(|(id, _)| !read.contains(&id.hash())));
        assert_eq!(added.records, line.len() + 1, "{:?}", added.record_keys);
        eprintln!(
            "a batch of {} changesets: {} objects read, {} written",
            line.len(),
            read.len(),
            made.len()
        );

        // One at a time, the same changesets read the trees their parents made.
        let alone = Counting::new(MemObjects::new());
        let (root, objects) = build(&base);
        put_all(&alone, objects).await;
        let mut history = History::new(alone.clone());
        let first = history.commit(&[], &Changes::new()).await;
        alone
            .set_record(
                mapping_key::<RootTree>(first),
                root.hash().as_bytes().to_vec(),
            )
            .await
            .unwrap();
        for (id, changeset) in &line {
            let made = alone.inner.put_object(changeset).await.unwrap();
            assert_eq!(made, *id);
        }
        alone.take();
        for (id, _) in &line {
            derive::<RootTree, _>(&alone, *id).await.unwrap();
        }
        let log = alone.take();
        eprintln!(
            "one at a time: {} objects read, {} written",
            log.gets.len(),
            log.puts.len()
        );
        assert!(log.gets.len() > added.gets.len());
    });
}

#[test]
fn a_parent_outside_the_batch_is_derived_on_the_way() {
    run(async {
        let alone = Copied::default();
        let ([a, b, c], _) = line(alone.clone()).await;
        let RootTree(expected) = derive::<RootTree, _>(&alone, c).await.unwrap();

        let batched = Copied::default();
        line(batched.clone()).await;
        let mut batch = TreeBatch::new(&batched);
        assert_eq!(
            batch.add(c, &read(&batched, c).await).await.unwrap(),
            expected
        );
        // Its parents were derived and their mappings written: `c`'s waits for the write.
        for id in [a, b] {
            assert!(
                derived::<RootTree, _>(&batched, id)
                    .await
                    .unwrap()
                    .is_some()
            );
        }
        assert_eq!(derived::<RootTree, _>(&batched, c).await.unwrap(), None);
        batch.write().await.unwrap();
        assert_eq!(batched.all(), alone.all());
    });
}

#[test]
fn a_changeset_derived_already_is_taken_as_it_is() {
    run(async {
        let store = Watched::default();
        let ([.., c], _) = line(store.clone()).await;
        let RootTree(tree) = derive::<RootTree, _>(&store, c).await.unwrap();
        let mut history = History::new(store.clone());
        let child = history
            .commit(&[c], &common::changes([("x/f", FileChange::Delete)]))
            .await;
        let (parent, changeset) = (read(&store, c).await, read(&store, child).await);
        store.take();
        let mut batch = TreeBatch::new(&store);
        assert_eq!(batch.add(c, &parent).await.unwrap(), tree);
        assert_eq!(batch.held_bytes(), 0);
        batch.write().await.unwrap();
        assert!(store.take().events.is_empty(), "nothing written");
        // Its child in the batch has the tree one at a time gives.
        let found = batch.add(child, &changeset).await.unwrap();
        assert_eq!(
            derive::<RootTree, _>(&store, child).await.unwrap(),
            RootTree(found)
        );
    });
}

#[test]
fn a_mapping_written_meanwhile_with_another_value_is_a_conflict() {
    run(async {
        let store = MemObjects::new();
        let ([a, ..], _) = line(store.clone()).await;
        let mut batch = TreeBatch::new(&store);
        let tree = batch.add(a, &read(&store, a).await).await.unwrap();
        let other = ContentId::of(b"another tree").hash().as_bytes().to_vec();
        store
            .set_record(mapping_key::<RootTree>(a), other.clone())
            .await
            .unwrap();
        match batch.write().await {
            Err(DeriveError::Conflict {
                name,
                version,
                changeset,
                stored,
                derived,
            }) => {
                assert_eq!((name, version, changeset), ("tree", 2, a));
                assert_eq!(stored, other);
                assert_eq!(derived, tree.hash().as_bytes().to_vec());
            }
            other => panic!("{other:?}"),
        }
    });
}

#[test]
fn a_failed_write_leaves_no_mapping_and_is_done_again_whole() {
    run(async {
        let alone = Copied::default();
        let ([a, b, c], _) = line(alone.clone()).await;
        for id in [a, b, c] {
            derive::<RootTree, _>(&alone, id).await.unwrap();
        }

        for fault in [Fault::Before, Fault::After] {
            let copied = Copied::default();
            let store = Faulty::new(copied.clone());
            line(store.clone()).await;
            let mut batch = TreeBatch::new(&store);
            for id in [a, b, c] {
                batch.add(id, &read(&store, id).await).await.unwrap();
            }
            // The third object put fails.
            let puts = Arc::new(Mutex::new(0_u32));
            let count = puts.clone();
            store.fail_when(fault, 1, move |call| {
                let urd_store::Call::Put { .. } = call else {
                    return false;
                };
                let mut count = count.lock().unwrap();
                *count += 1;
                *count == 3
            });
            assert!(matches!(
                batch.write().await,
                Err(DeriveError::Store(StoreError::Failed(_)))
            ));
            for id in [a, b, c] {
                assert_eq!(derived::<RootTree, _>(&store, id).await.unwrap(), None);
            }
            batch.write().await.unwrap();
            assert_eq!(copied.all(), alone.all(), "{fault:?}");
        }
    });
}

/// The tree of a batch of changesets whose first parent is the empty tree: the empty tree is
/// an object like any other, written with the batch.
#[test]
fn a_changeset_with_no_file_has_the_empty_tree_written_with_the_batch() {
    run(async {
        let store = Copied::default();
        let mut history = History::new(store.clone());
        let empty = history.commit(&[], &Changes::new()).await;
        let mut batch = TreeBatch::new(&store);
        let tree: TreeId = batch.add(empty, &read(&store, empty).await).await.unwrap();
        assert!(batch.held_bytes() > 0);
        batch.write().await.unwrap();
        assert!(store.has(tree.hash()).await.unwrap());
        assert_eq!(
            derived::<RootTree, _>(&store, empty).await.unwrap(),
            Some(RootTree(tree))
        );
    });
}
