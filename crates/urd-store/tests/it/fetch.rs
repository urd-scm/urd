//! `StoreFetch`: the readers of stored maps read from any store through it. They find what
//! the store holds, an object missing is missing, an object of another type under the hash
//! is a read error, and a failure of the store passes through untouched.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use urd_store::{Fault, Faulty, InjectedFault, MemObjects, ObjectBackend, StoreError, StoreFetch};
use urd_types::changeset::{self, FileChange, FileChanges, FileKind};
use urd_types::id::{ContentId, TreeId};
use urd_types::object::ObjectType;
use urd_types::path::{Name, RepoPath};
use urd_types::shard::{FetchError, NewObject, ReadError};
use urd_types::tree::{self, Entry, Tree, TreeRoot};

fn file(n: u64) -> Entry {
    Entry::File {
        content: ContentId::of(&n.to_le_bytes()),
        size: n,
        kind: FileKind::Regular,
    }
}

/// A directory of `n` files, sharded when `n` is in the thousands.
fn directory(n: u64) -> Tree {
    Tree {
        entries: (0..n)
            .map(|i| (Name::new(format!("file-{i:05}")).unwrap(), file(i)))
            .collect(),
    }
}

async fn put_all(store: &impl ObjectBackend, objects: Vec<NewObject>) {
    for object in objects {
        store
            .put(object.ty, object.hash, object.bytes)
            .await
            .unwrap();
    }
}

/// Stores `tree` in `store`, and returns its id.
async fn store_tree(store: &impl ObjectBackend, tree: &Tree) -> TreeId {
    let mut objects = Vec::new();
    let id = tree.build(|object| objects.push(object));
    put_all(store, objects).await;
    id
}

#[tokio::test]
async fn a_stored_tree_reads_back_whole_and_by_name() {
    let store = MemObjects::new();
    let tree = directory(5_000);
    let id = store_tree(&store, &tree).await;
    // The tree is sharded: the readers walk several objects.
    let stored = store.get(id.hash()).await.unwrap().unwrap();
    assert!(matches!(
        <TreeRoot as urd_types::object::Object>::from_bytes(&stored.bytes),
        Ok(TreeRoot::Sharded { .. })
    ));

    let read = Tree::read_async(id, StoreFetch::new(&store)).await.unwrap();
    assert_eq!(read, tree);
    let found = tree::lookup_async(id, "file-04321", StoreFetch::new(&store))
        .await
        .unwrap();
    assert_eq!(found, Some(file(4_321)));
    let absent = tree::lookup_async(id, "nothing", StoreFetch::new(&store))
        .await
        .unwrap();
    assert_eq!(absent, None);
}

#[tokio::test]
async fn a_sharded_list_of_changes_reads_back() {
    let store = MemObjects::new();
    let changes: std::collections::BTreeMap<RepoPath, FileChange> = (0..3_000_u64)
        .map(|i| {
            let path = RepoPath::new(format!("dir/file-{i:05}")).unwrap();
            let change = FileChange::Change {
                content: ContentId::of(&i.to_le_bytes()),
                size: i,
                kind: FileKind::Regular,
                copy_from: None,
            };
            (path, change)
        })
        .collect();
    let mut nodes = Vec::new();
    let built = FileChanges::build(&[], &changes, |node| nodes.push(node)).unwrap();
    let FileChanges::Sharded(top) = built.file_changes else {
        panic!("the changes fit inline");
    };
    put_all(&store, nodes).await;

    let read = built
        .file_changes
        .read_async(StoreFetch::new(&store))
        .await
        .unwrap();
    assert_eq!(read, changes);
    let path = RepoPath::new("dir/file-00007").unwrap();
    let found = changeset::lookup_file_change_async(top, &path, StoreFetch::new(&store))
        .await
        .unwrap();
    assert_eq!(found.as_ref(), changes.get(&path));
}

#[tokio::test]
async fn a_missing_object_is_missing() {
    let store = MemObjects::new();
    let id = Tree::default().id();
    let error = Tree::read_async(id, StoreFetch::new(&store))
        .await
        .unwrap_err();
    assert!(
        matches!(error, FetchError::Read(ReadError::Missing(hash)) if hash == id.hash()),
        "{error:?}"
    );
}

#[tokio::test]
async fn an_object_of_another_type_is_a_read_error_not_a_missing_one() {
    let store = MemObjects::new();
    let bytes = b"not a tree".to_vec();
    let hash = ObjectType::Content.hash(&bytes);
    store.put(ObjectType::Content, hash, bytes).await.unwrap();

    // The hash names contents, asked for as a tree.
    let id = TreeId::from_hash(hash);
    let error = Tree::read_async(id, StoreFetch::new(&store))
        .await
        .unwrap_err();
    assert!(
        matches!(error, FetchError::Read(ReadError::WrongHash(wrong)) if wrong == hash),
        "{error:?}"
    );
}

#[tokio::test]
async fn a_failure_of_the_store_passes_through() {
    let store = Faulty::new(MemObjects::new());
    let id = store_tree(&store, &directory(3)).await;
    store.fail_nth(0, Fault::Before);

    let error = Tree::read_async(id, StoreFetch::new(&store))
        .await
        .unwrap_err();
    let FetchError::Fetch(StoreError::Failed(cause)) = error else {
        panic!("not a failure of the store: {error:?}");
    };
    assert!(cause.downcast_ref::<InjectedFault>().is_some());

    // The store answers again: the tree reads back.
    let read = Tree::read_async(id, StoreFetch::new(&store)).await.unwrap();
    assert_eq!(read, directory(3));
}
