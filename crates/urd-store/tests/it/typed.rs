//! The typed helpers: every type that implements `Object` in `urd-types` (a changeset, a
//! tree root flat and sharded, a tree shard, a node of a list of file changes), and contents,
//! round-trip through a store, and `get_object` says when an id names something else.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use std::collections::BTreeMap;
use std::error::Error;
use std::fmt::Debug;

use urd_store::{Fault, Faulty, MemObjects, ObjectBackend, ObjectBackendExt, StoreError};
use urd_types::changeset::{
    Changeset, FileChange, FileChangeList, FileChanges, FileKind, Person, Timestamp,
};
use urd_types::id::{ChangesetId, ContentId, Id, TreeId};
use urd_types::object::{Object, ObjectType};
use urd_types::path::{Name, RepoPath};
use urd_types::shard::NewObject;
use urd_types::tree::{Entry, Rollup, Tree, TreeRoot, TreeShard};

/// How many entries the large maps hold: enough that they take several times the bytes one
/// object may hold, so that their builders cut them into nodes.
const MANY: u64 = 3_000;

fn changeset() -> Changeset {
    let mut changeset = Changeset::new(
        Person {
            name: "Ada".to_owned(),
            email: "ada@example.com".to_owned(),
        },
        Timestamp {
            millis: 1_700_000_000_000,
            offset_minutes: 60,
        },
    );
    changeset.parents = vec![ChangesetId::of(b"parent")];
    "Add the store".clone_into(&mut changeset.message);
    changeset.file_changes = FileChanges::Inline(BTreeMap::from([
        (
            RepoPath::new("src/lib.rs").unwrap(),
            FileChange::Change {
                content: ContentId::of(b"fn main() {}\n"),
                size: 13,
                kind: FileKind::Regular,
                copy_from: None,
            },
        ),
        (RepoPath::new("old.txt").unwrap(), FileChange::Delete),
    ]));
    changeset
}

fn tree() -> TreeRoot {
    TreeRoot::Flat(Tree {
        entries: BTreeMap::from([
            (
                Name::new("README").unwrap(),
                Entry::File {
                    content: ContentId::of(b"hello\n"),
                    size: 6,
                    kind: FileKind::Regular,
                },
            ),
            (
                Name::new("src").unwrap(),
                Entry::Dir {
                    tree: TreeId::of(b"a subtree"),
                    rollup: Rollup {
                        files: 2,
                        dirs: 1,
                        bytes: 100,
                    },
                },
            ),
        ]),
    })
}

/// A directory too large for one object.
fn large_tree() -> Tree {
    let entries = (0..MANY).map(|i| {
        let name = format!("file-{i:05}");
        let entry = Entry::File {
            content: ContentId::of(name.as_bytes()),
            size: i,
            kind: FileKind::Regular,
        };
        (Name::new(name).unwrap(), entry)
    });
    Tree {
        entries: entries.collect(),
    }
}

/// File changes too many to be inline in a changeset.
fn many_changes() -> BTreeMap<RepoPath, FileChange> {
    let changes = (0..MANY).map(|i| {
        let path = format!("src/file-{i:05}.rs");
        let change = FileChange::Change {
            content: ContentId::of(path.as_bytes()),
            size: i,
            kind: FileKind::Regular,
            copy_from: None,
        };
        (RepoPath::new(path).unwrap(), change)
    });
    changes.collect()
}

/// An object a builder made, as a value of its type.
fn decode<T: Object>(object: &NewObject) -> T {
    assert_eq!(object.ty, T::TYPE);
    let value = T::from_bytes(&object.bytes).unwrap();
    assert_eq!(value.to_bytes(), object.bytes);
    value
}

/// Puts `value` with `put_object`, checks that it comes back whole with `get_object`, and
/// returns its id.
async fn round_trip<T>(store: &MemObjects, value: &T) -> Id<T::Kind>
where
    T: Object + PartialEq + Debug,
{
    let id = store.put_object(value).await.unwrap();
    assert_eq!(id, value.id());
    assert_eq!(
        store.get_object::<T>(id).await.unwrap().as_ref(),
        Some(value)
    );
    id
}

#[tokio::test]
async fn a_changeset_round_trips() {
    let store = MemObjects::new();
    let changeset = changeset();
    let id = store.put_object(&changeset).await.unwrap();
    assert_eq!(id, changeset.id());
    let stored = store.get(id.hash()).await.unwrap().unwrap();
    assert_eq!(stored.ty, ObjectType::Changeset);
    assert_eq!(
        store.get_object::<Changeset>(id).await.unwrap(),
        Some(changeset.clone())
    );

    // A second put gives the same id, and stores nothing.
    let before = store.counts();
    assert_eq!(store.put_object(&changeset).await.unwrap(), id);
    assert_eq!(store.counts(), before);
}

#[tokio::test]
async fn a_flat_tree_round_trips() {
    let store = MemObjects::new();
    for tree in [tree(), TreeRoot::Flat(Tree::default())] {
        let id = round_trip(&store, &tree).await;
        assert_eq!(
            store.get(id.hash()).await.unwrap().unwrap().ty,
            ObjectType::Tree
        );
    }
}

#[tokio::test]
async fn a_sharded_tree_round_trips() {
    let store = MemObjects::new();
    let tree = large_tree();
    let mut built = Vec::new();
    let id = tree.build(|object| built.push(object));

    // The root comes last, after the shards below it.
    let (root, shards) = built.split_last().unwrap();
    let root: TreeRoot = decode(root);
    assert!(
        matches!(root, TreeRoot::Sharded { .. }),
        "level {}",
        root.level()
    );
    assert_eq!(round_trip(&store, &root).await, id);
    assert_ne!(shards.len(), 0);
    for shard in shards {
        let shard: TreeShard = decode(shard);
        let id = round_trip(&store, &shard).await;
        let stored = store.get(id.hash()).await.unwrap().unwrap();
        assert_eq!(stored.ty, ObjectType::TreeShard);
    }
}

#[tokio::test]
async fn a_sharded_list_of_file_changes_round_trips() {
    let store = MemObjects::new();
    let mut changeset = changeset();
    let mut built = Vec::new();
    let changes = FileChanges::build(&changeset.parents, &many_changes(), |object| {
        built.push(object);
    })
    .unwrap();
    let FileChanges::Sharded(top_id) = changes.file_changes else {
        panic!("{MANY} changes stayed inline");
    };

    // The top node comes last, after the nodes below it.
    let (top, below) = built.split_last().unwrap();
    let top: FileChangeList = decode(top);
    assert_eq!(round_trip(&store, &top).await, top_id);
    assert_ne!(below.len(), 0);
    for node in below {
        let node: FileChangeList = decode(node);
        let id = round_trip(&store, &node).await;
        let stored = store.get(id.hash()).await.unwrap().unwrap();
        assert_eq!(stored.ty, ObjectType::FileChangeList);
    }

    // And the changeset that names the list.
    changeset.file_changes = FileChanges::Sharded(top_id);
    round_trip(&store, &changeset).await;
}

#[tokio::test]
async fn contents_round_trip() {
    let store = MemObjects::new();
    for bytes in [Vec::new(), b"hello\n".to_vec(), vec![0xff; 100_000]] {
        let id = store.put_content(bytes.clone()).await.unwrap();
        assert_eq!(id, ContentId::of(&bytes));
        assert_eq!(store.get_content(id).await.unwrap(), Some(bytes));
    }
}

#[tokio::test]
async fn an_absent_id_is_nothing() {
    let store = MemObjects::new();
    let changeset = store.get_object::<Changeset>(ChangesetId::of(b"absent"));
    assert_eq!(changeset.await.unwrap(), None);
    let tree = store.get_object::<TreeRoot>(TreeId::of(b"absent"));
    assert_eq!(tree.await.unwrap(), None);
    let content = store.get_content(ContentId::of(b"absent"));
    assert_eq!(content.await.unwrap(), None);
}

#[tokio::test]
async fn an_id_that_names_another_type_is_an_error() {
    let store = MemObjects::new();
    let tree = store.put_object(&tree()).await.unwrap();

    // Ids of different kinds never share a hash, so this takes a bug or damage.
    let as_changeset = ChangesetId::from_hash(tree.hash());
    let error = store
        .get_object::<Changeset>(as_changeset)
        .await
        .unwrap_err();
    assert!(
        matches!(error, StoreError::WrongType {
            id,
            expected: ObjectType::Changeset,
            found: ObjectType::Tree,
        } if id == tree.hash()),
        "{error:?}"
    );
    assert!(!error.is_refusal());
    assert!(error.to_string().contains(&tree.to_string()), "{error}");

    let as_content = ContentId::from_hash(tree.hash());
    let error = store.get_content(as_content).await.unwrap_err();
    assert!(
        matches!(
            error,
            StoreError::WrongType {
                expected: ObjectType::Content,
                found: ObjectType::Tree,
                ..
            }
        ),
        "{error:?}"
    );
}

#[tokio::test]
async fn bytes_that_do_not_decode_are_an_error() {
    let store = MemObjects::new();
    // Stored under the right id, so the store takes them; but they are no changeset.
    let bytes = b"not a changeset".to_vec();
    let id = ObjectType::Changeset.hash(&bytes);
    store.put(ObjectType::Changeset, id, bytes).await.unwrap();

    let error = store
        .get_object::<Changeset>(ChangesetId::from_hash(id))
        .await
        .unwrap_err();
    let StoreError::Undecodable {
        id: said,
        ty: ObjectType::Changeset,
        error: cause,
    } = &error
    else {
        panic!("expected bytes that don't decode, got {error:?}");
    };
    assert_eq!(*said, id);
    assert!(!error.is_refusal());
    assert_eq!(error.source().unwrap().to_string(), cause.to_string());
}

#[tokio::test]
async fn a_failure_of_the_store_passes_through() {
    let store = Faulty::new(MemObjects::new());
    store.fail_when(Fault::Before, u64::MAX, |_| true);
    assert!(matches!(
        store.put_object(&tree()).await,
        Err(StoreError::Failed(_))
    ));
    assert!(matches!(
        store.get_object::<TreeRoot>(tree().id()).await,
        Err(StoreError::Failed(_))
    ));
    assert!(matches!(
        store.put_content(b"x".to_vec()).await,
        Err(StoreError::Failed(_))
    ));
    assert!(matches!(
        store.get_content(ContentId::of(b"x")).await,
        Err(StoreError::Failed(_))
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_helpers_run_in_spawned_tasks() {
    let store = MemObjects::new();
    let writer = store.clone();
    let id = tokio::spawn(async move { writer.put_object(&tree()).await })
        .await
        .unwrap()
        .unwrap();
    let reader = store.clone();
    let read = tokio::spawn(async move { reader.get_object::<TreeRoot>(id).await });
    assert_eq!(read.await.unwrap().unwrap(), Some(tree()));
}
