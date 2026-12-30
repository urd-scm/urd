//! A put of a batch derives the trees of its changesets together: the repository it leaves is
//! the one that a put of each changeset alone leaves, byte for byte: every object, every
//! record, every key and value of the state. On histories with merges, deletions, renames, a
//! directory cut into pieces whose list of changes is sharded, copies from a parent earlier in
//! the batch, and sometimes a changeset refused in the middle, the batch sent in calls of every
//! size.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use crate::common;

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::{Arc, Mutex};

use common::files::{File, Files, apply};
use common::rules::check_rules;
use common::{Clock, build_changes, changeset, content, dump, encoded, path, refusal, run};
use proptest::prelude::*;
use urd_derive::Refusal as TreeRefusal;
use urd_engine::{ChangesetRefusal, Engine, Refusal, RepoApi};
use urd_meta::MemMeta;
use urd_store::{MemObjects, ObjectBackend, Put, SetOnce, StoreError, Stored};
use urd_types::Hash;
use urd_types::changeset::{FileChange, FileKind};
use urd_types::id::{ChangesetId, ContentId};
use urd_types::object::ObjectType;
use urd_types::path::RepoPath;

/// Everything a store was given: its objects, and its records.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct All {
    objects: BTreeMap<Hash, (ObjectType, Vec<u8>)>,
    records: BTreeMap<Vec<u8>, Vec<u8>>,
}

/// A store in memory that keeps a copy of everything written to it, so that two stores can
/// be compared whole.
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

type CopiedEngine = Engine<Clock, Copied, MemMeta>;

/// A repository whose store keeps a copy of what it is given.
async fn repo() -> (CopiedEngine, Copied, MemMeta) {
    let (objects, meta) = (Copied::default(), MemMeta::new());
    let (engine, _) = Engine::init(Clock::new(), objects.clone(), meta.clone())
        .await
        .unwrap();
    (engine, objects, meta)
}

/// The paths changes are made at, besides the large directory: nested, so that files become
/// directories and back.
const PATHS: &[&str] = &[
    "a", "a/b", "a/b/c", "a/d", "a-", "e", "f/g/h", "f/g/i", "f/j", "k/l",
];

/// The files of the large directory at first: enough to cut it into pieces, and to shard the
/// list of changes that writes them.
const BIG: u64 = 1_500;

fn big(i: u64) -> RepoPath {
    path(&format!("big/f{i:05}"))
}

/// The contents put before the batch: numbered below this.
const CONTENTS: u64 = 2_000;

fn write(n: u64) -> FileChange {
    let bytes = content(n % CONTENTS);
    FileChange::Change {
        content: ContentId::of(&bytes),
        size: bytes.len() as u64,
        kind: FileKind::Regular,
        copy_from: None,
    }
}

/// A random number generator for the stories: xorshift.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        usize::try_from(self.next() % n as u64).unwrap()
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }
}

/// A file of `files`, drawn: its path.
fn pick(rng: &mut Rng, files: &Files) -> Option<RepoPath> {
    (!files.is_empty()).then(|| files.keys().nth(rng.below(files.len())).unwrap().clone())
}

/// The change that writes `file` again, copied from `from` in `parent` if one is given.
fn rewrite(file: File, copy: Option<(RepoPath, ChangesetId)>) -> FileChange {
    FileChange::Change {
        content: file.content,
        size: file.size,
        kind: file.kind,
        copy_from: copy,
    }
}

/// The changes of a changeset on `files`, the files of its first parent `parent`, drawn
/// with `rng`: each change kept if the changes still apply.
fn draw(rng: &mut Rng, files: &Files, parent: ChangesetId) -> BTreeMap<RepoPath, FileChange> {
    let mut changes = BTreeMap::new();
    for _ in 0..=rng.below(6) {
        let mut candidate = changes.clone();
        match rng.below(6) {
            0 => {
                let at = PATHS[rng.below(PATHS.len())];
                candidate.insert(path(at), write(rng.next()));
            }
            1 => {
                if let Some(at) = pick(rng, files) {
                    candidate.insert(at, FileChange::Delete);
                }
            }
            2 => {
                // Renamed: deleted, and written again elsewhere, the same.
                if let Some(from) = pick(rng, files) {
                    let to = path(PATHS[rng.below(PATHS.len())]);
                    candidate.insert(to, rewrite(files[&from], None));
                    candidate.insert(from, FileChange::Delete);
                }
            }
            3 => {
                // A copy from the parent, which may be earlier in the batch.
                if let Some(from) = pick(rng, files) {
                    let to = path(PATHS[rng.below(PATHS.len())]);
                    candidate.insert(to, rewrite(files[&from], Some((from, parent))));
                }
            }
            4 => {
                // A run of the large directory, written or deleted.
                let start = rng.next() % (BIG + 200);
                let delete = rng.chance(40);
                for i in start..start + 1 + rng.next() % 50 {
                    if delete {
                        if files.contains_key(&big(i)) {
                            candidate.insert(big(i), FileChange::Delete);
                        }
                    } else {
                        candidate.insert(big(i), write(rng.next()));
                    }
                }
            }
            _ => {
                let at = big(rng.next() % (BIG + 200));
                candidate.insert(at, write(rng.next()));
            }
        }
        if apply(files, &candidate).is_ok() {
            changes = candidate;
        }
    }
    changes
}

/// The encoded changesets of a history drawn from `seed`, parents first, and the nodes of
/// their sharded lists; with a changeset refused for its tree after `refused` of them, when
/// it is given, and three more after it.
fn story(seed: u64, steps: usize, refused: Option<usize>) -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
    let mut rng = Rng(seed | 1);
    let mut nodes = Vec::new();
    let mut made: Vec<(ChangesetId, Files)> = Vec::new();
    let mut encoded_all = Vec::new();
    let mut millis = 0;
    let mut commit = |parents: &[ChangesetId],
                      changes: &BTreeMap<RepoPath, FileChange>,
                      nodes: &mut Vec<Vec<u8>>|
     -> ChangesetId {
        let (file_changes, built) = build_changes(parents, changes);
        nodes.extend(built.into_iter().map(|node| node.bytes));
        millis += 1;
        let mut made = changeset(parents, BTreeMap::new(), millis);
        made.file_changes = file_changes;
        let (bytes, id) = encoded(&made);
        encoded_all.push(bytes);
        id
    };

    // The first: the large directory and a few nested files.
    let mut first: BTreeMap<RepoPath, FileChange> = (0..BIG).map(|i| (big(i), write(i))).collect();
    first.insert(path("a/b/c"), write(1));
    first.insert(path("f/g/h"), write(2));
    let files = apply(&Files::new(), &first).unwrap();
    let id = commit(&[], &first, &mut nodes);
    made.push((id, files));

    for step in 0..steps {
        if refused == Some(step) {
            let (tip, _) = made.last().unwrap();
            let bad = BTreeMap::from([(path("0-nothing"), FileChange::Delete)]);
            commit(&[*tip], &bad, &mut nodes);
        }
        // Mostly on the tip; sometimes on an earlier changeset, the start of a branch.
        let base = if rng.chance(80) {
            made.len() - 1
        } else {
            rng.below(made.len())
        };
        let (parent, files) = made[base].clone();
        let changes = draw(&mut rng, &files, parent);
        let after = apply(&files, &changes).unwrap();
        // Sometimes a merge of the tip with a changeset of another line.
        let mut parents = vec![parent];
        if rng.chance(20) {
            let (other, _) = made[rng.below(made.len())].clone();
            if other != parent {
                parents.push(other);
            }
        }
        let id = commit(&parents, &changes, &mut nodes);
        made.push((id, after));
    }
    if refused.is_some_and(|at| at >= steps) {
        let (tip, _) = made.last().unwrap();
        let bad = BTreeMap::from([(path("0-nothing"), FileChange::Delete)]);
        commit(&[*tip], &bad, &mut nodes);
    }
    (encoded_all, nodes)
}

/// Puts the contents and the nodes of a story through `engine`.
async fn put_objects(engine: &CopiedEngine, nodes: &[Vec<u8>]) {
    let contents: Vec<Vec<u8>> = (0..CONTENTS).map(content).collect();
    for chunk in contents.chunks(1_000) {
        engine.put_contents(chunk.to_vec()).await.unwrap();
    }
    for chunk in nodes.chunks(1_000) {
        engine.put_change_lists(chunk.to_vec()).await.unwrap();
    }
}

/// The refusal of changeset `index` of a batch, whose bytes are `bytes`: the deletion of a
/// path the first parent lacks.
fn refused_at(index: usize, bytes: &[u8]) -> Refusal {
    let id = ChangesetId::from_hash(ObjectType::Changeset.hash(bytes));
    Refusal::Changeset {
        index,
        id,
        why: Box::new(ChangesetRefusal::Tree(TreeRefusal::DeleteMissing {
            path: path("0-nothing"),
        })),
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    #[test]
    fn a_batch_leaves_the_repository_that_one_changeset_per_call_leaves(
        seed in any::<u64>(),
        steps in 1..40_usize,
        refused in prop::option::weighted(0.3, 0..40_usize),
        cuts in prop::collection::vec(1..40_usize, 1..4),
    ) {
        let (batch, nodes) = story(seed, steps, refused);
        let bad = refused.map(|at| at.min(steps) + 1);
        run(async {
            // One changeset per call, up to the one refused.
            let (alone, alone_objects, alone_meta) = repo().await;
            put_objects(&alone, &nodes).await;
            for (index, bytes) in batch.iter().enumerate() {
                let put = alone.put_changesets(vec![bytes.clone()]).await;
                if Some(index) == bad {
                    prop_assert_eq!(refusal(put), refused_at(0, bytes));
                    break;
                }
                put.unwrap();
            }

            // In calls of the sizes drawn, each a batch, up to the one refused.
            let (batched, batched_objects, batched_meta) = repo().await;
            put_objects(&batched, &nodes).await;
            let mut start = 0;
            let mut cut = cuts.iter().cycle();
            while start < batch.len() {
                let end = (start + cut.next().unwrap()).min(batch.len());
                let put = batched.put_changesets(batch[start..end].to_vec()).await;
                if let Some(bad) = bad.filter(|bad| (start..end).contains(bad)) {
                    prop_assert_eq!(refusal(put), refused_at(bad - start, &batch[bad]));
                    break;
                }
                put.unwrap();
                start = end;
            }

            let (alone_all, batched_all) = (alone_objects.all(), batched_objects.all());
            prop_assert_eq!(alone_all.records.len(), batched_all.records.len());
            prop_assert!(alone_all.records == batched_all.records, "the records differ");
            prop_assert_eq!(alone_all.objects.len(), batched_all.objects.len());
            prop_assert!(alone_all.objects == batched_all.objects, "the objects differ");
            let state = |dump: Vec<(Vec<u8>, Vec<u8>, u64)>| -> Vec<(Vec<u8>, Vec<u8>)> {
                dump.into_iter().map(|(key, value, _)| (key, value)).collect()
            };
            prop_assert!(
                state(dump(&alone_meta).await) == state(dump(&batched_meta).await),
                "the states differ"
            );
            check_rules(&batched_objects.inner, &batched_meta).await.unwrap();
            Ok(())
        })?;
    }
}
