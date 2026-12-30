//! What the tests of this crate share: a repository in memory, and changesets made in it
//! from trees.

#![allow(
    dead_code,
    unreachable_pub,
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers, each test file uses a part of them, and they may panic on bad fixtures"
)]

pub mod counting;

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::Arc;

use urd_engine::{Engine, Initialised, MAX_ITEMS, RepoApi, WorkspaceName};
use urd_env::RealEnv;
use urd_meta::MemMeta;
use urd_store::MemObjects;
use urd_types::changeset::{
    Changeset, FileChange, FileChanges, FileChangesBuilder, FileKind, Person, Timestamp,
};
use urd_types::id::{ChangesetId, ContentId};
use urd_types::object::{Object, ObjectType};
use urd_types::path::RepoPath;

/// The engine of the tests: over stores in memory.
pub type MemEngine = Engine<RealEnv, MemObjects, MemMeta>;

/// The files of a tree: what each holds, and its kind.
pub type Files = BTreeMap<RepoPath, (Vec<u8>, FileKind)>;

/// A repository in memory.
pub struct Repo {
    pub engine: Arc<MemEngine>,
    /// Its store of objects, for the objects no call puts.
    pub objects: MemObjects,
}

impl Repo {
    pub async fn new() -> Self {
        let objects = MemObjects::new();
        let (engine, made) = Engine::init(RealEnv::new(), objects.clone(), MemMeta::new())
            .await
            .unwrap();
        assert_eq!(made, Initialised::Made);
        Self {
            engine: Arc::new(engine),
            objects,
        }
    }
}

/// Runs `future` to its end on a runtime of its own.
pub fn run<T>(future: impl Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(future)
}

pub fn path(text: &str) -> RepoPath {
    RepoPath::new(text).unwrap()
}

/// The change that writes `bytes` at a path as a file of `kind`, copied from `copy_from`.
pub fn file(
    bytes: &[u8],
    kind: FileKind,
    copy_from: Option<(RepoPath, ChangesetId)>,
) -> FileChange {
    FileChange::Change {
        content: ContentId::of(bytes),
        size: bytes.len() as u64,
        kind,
        copy_from,
    }
}

/// Puts the contents of `files` that the repository lacks.
pub async fn put(api: &MemEngine, files: &Files) {
    let mut seen = BTreeSet::new();
    let contents: Vec<Vec<u8>> = files
        .values()
        .map(|(bytes, _)| bytes.clone())
        .filter(|bytes| seen.insert(ContentId::of(bytes)))
        .collect();
    for chunk in contents.chunks(MAX_ITEMS) {
        api.put_contents(chunk.to_vec()).await.unwrap();
    }
}

/// Makes the changeset on `parents` whose tree is `files`, the tree of its first parent
/// being `base`: its changes inline or sharded, as they fit.
pub async fn make(
    api: &MemEngine,
    parents: &[ChangesetId],
    base: &Files,
    files: &Files,
) -> ChangesetId {
    put(api, files).await;
    let paths: BTreeSet<&RepoPath> = base.keys().chain(files.keys()).collect();
    let changes = paths
        .into_iter()
        .filter_map(|at| match (base.get(at), files.get(at)) {
            (_, Some((bytes, kind))) if base.get(at) != files.get(at) => {
                Some((at.clone(), file(bytes, *kind, None)))
            }
            (Some(_), None) => Some((at.clone(), FileChange::Delete)),
            _ => None,
        })
        .collect();
    make_with(api, parents, changes).await
}

/// Makes the changeset on `parents` that makes `changes`, given in the order of paths, at a
/// time after the last one made; the head of `default` moves to it.
pub async fn make_with(
    api: &MemEngine,
    parents: &[ChangesetId],
    changes: Vec<(RepoPath, FileChange)>,
) -> ChangesetId {
    let mut nodes = Vec::new();
    let mut builder = FileChangesBuilder::new(parents, |node: urd_types::shard::NewObject| {
        nodes.push(node.bytes);
    });
    for (at, change) in changes {
        builder.push(at, change).unwrap();
    }
    let built = builder.finish().unwrap();
    for chunk in nodes.chunks(64) {
        api.put_change_lists(chunk.to_vec()).await.unwrap();
    }
    let mut changeset = Changeset::new(
        Person {
            name: "Ada".into(),
            email: "ada@example.com".into(),
        },
        Timestamp {
            millis: 1_000,
            offset_minutes: 0,
        },
    );
    changeset.parents = parents.to_vec();
    changeset.file_changes = built.file_changes;
    let bytes = changeset.to_bytes();
    let id = ChangesetId::from_hash(ObjectType::Changeset.hash(&bytes));
    let workspace = WorkspaceName::default_workspace();
    let version = api
        .workspace(&workspace)
        .await
        .unwrap()
        .map_or(0, |workspace| workspace.version);
    api.create_changesets(&workspace, vec![bytes], version)
        .await
        .unwrap();
    id
}

/// Whether the changes of `changeset` are sharded.
pub fn sharded(changeset: &Changeset) -> bool {
    matches!(changeset.file_changes, FileChanges::Sharded(_))
}

/// Makes `count` changesets that change no file, each on the one before, the first on
/// `parent`; the head of `default` moves to the last. Their ids, the first first.
pub async fn chain(api: &MemEngine, parent: Option<ChangesetId>, count: usize) -> Vec<ChangesetId> {
    let workspace = WorkspaceName::default_workspace();
    let mut ids = Vec::with_capacity(count);
    let mut last = parent;
    while ids.len() < count {
        let mut batch = Vec::new();
        while batch.len() < 1000 && ids.len() < count {
            let mut changeset = Changeset::new(
                Person {
                    name: "Ada".into(),
                    email: "ada@example.com".into(),
                },
                Timestamp {
                    millis: 1_000,
                    offset_minutes: 0,
                },
            );
            changeset.parents = last.into_iter().collect();
            let bytes = changeset.to_bytes();
            let id = ChangesetId::from_hash(ObjectType::Changeset.hash(&bytes));
            batch.push(bytes);
            ids.push(id);
            last = Some(id);
        }
        let version = api
            .workspace(&workspace)
            .await
            .unwrap()
            .map_or(0, |workspace| workspace.version);
        api.create_changesets(&workspace, batch, version)
            .await
            .unwrap();
    }
    ids
}
