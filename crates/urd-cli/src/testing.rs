//! What the unit tests share: a repository in memory, and changesets made in it.

#![allow(clippy::unwrap_used, reason = "tests")]

use urd_engine::{Engine, MAX_ITEMS, RepoApi, WorkspaceName};
use urd_env::RealEnv;
use urd_meta::MemMeta;
use urd_store::MemObjects;
use urd_types::changeset::{
    Changeset, FileChange, FileChangesBuilder, FileKind, Person, Timestamp,
};
use urd_types::id::{ChangesetId, ContentId};
use urd_types::object::{Object as _, ObjectType};
use urd_types::path::RepoPath;
use urd_types::shard::NewObject;

/// The engine over stores in memory.
pub(crate) type Mem = Engine<RealEnv, MemObjects, MemMeta>;

/// A new repository in memory, and its store of objects.
pub(crate) async fn repository() -> (Mem, MemObjects) {
    let objects = MemObjects::new();
    let (engine, _) = Engine::init(RealEnv::new(), objects.clone(), MemMeta::new())
        .await
        .unwrap();
    (engine, objects)
}

/// Makes, in `api`, the changeset on `parents` that writes `files`, given in the order of
/// paths, each a regular file holding its bytes; the workspace `default` moves to it.
pub(crate) async fn make<A: RepoApi>(
    api: &A,
    parents: &[ChangesetId],
    files: &[(&str, &[u8])],
) -> ChangesetId {
    let contents: Vec<Vec<u8>> = files.iter().map(|(_, bytes)| bytes.to_vec()).collect();
    for chunk in contents.chunks(MAX_ITEMS) {
        api.put_contents(chunk.to_vec()).await.unwrap();
    }
    let mut nodes = Vec::new();
    let mut builder = FileChangesBuilder::new(parents, |node: NewObject| nodes.push(node.bytes));
    for (path, bytes) in files {
        let change = FileChange::Change {
            content: ContentId::of(bytes),
            size: bytes.len() as u64,
            kind: FileKind::Regular,
            copy_from: None,
        };
        builder.push(RepoPath::new(*path).unwrap(), change).unwrap();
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
