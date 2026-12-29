//! What can't be computed is said as a value, never guessed: a file whose contents have no
//! git blob id, keys of what is kept outside that do not decode or do not apply (every
//! descendant on the line of first parents says it too), and an entry kept outside where
//! Urd's tree has a file. And what is kept, held in the value or stored apart.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::common;

use std::collections::BTreeMap;

use common::{
    Changes, Counting, GitLeaves, History, changes, git_mode, git_model, kept_extra, oid, path,
    run, stored,
};
use urd_derive::{
    ContentInfo, GIT_TREE_PREFIX, GitTree, Kept, KeptDamage, KeptKey, KeptProblem, KeptValue,
    MAX_HELD, NoGitTree, RootTree, derive, git_tree_key, info_key,
};
use urd_git::oid::Oid;
use urd_store::{MemObjects, ObjectBackend, ObjectBackendExt};
use urd_types::changeset::{FileChange, FileKind};
use urd_types::id::ContentId;
use urd_types::tree::{Entry, Tree};

const SUBMODULE: &str = "0123456789abcdef0123456789abcdef01234567";

/// Puts `bytes` as a content whose info says it has no git blob id, as SHA-1's detection of
/// collision attacks would: no object of git can hold a known attack, so the info is
/// written by hand.
async fn without_git_id(store: &MemObjects, bytes: &[u8]) -> (FileChange, ContentId) {
    let content = store.put_content(bytes.to_vec()).await.unwrap();
    let info = ContentInfo {
        size: bytes.len() as u64,
        git: None,
    };
    store
        .set_record(info_key(content), info.to_bytes())
        .await
        .unwrap();
    let change = FileChange::Change {
        content,
        size: bytes.len() as u64,
        kind: FileKind::Regular,
        copy_from: None,
    };
    (change, content)
}

fn leaves(files: &[(&str, FileKind, Oid)]) -> GitLeaves {
    files
        .iter()
        .map(|(path, kind, id)| (path.as_bytes().to_vec(), (git_mode(*kind).to_owned(), *id)))
        .collect()
}

#[test]
fn a_file_without_a_git_blob_id_leaves_the_tree_without_one() {
    run(async {
        let store = MemObjects::new();
        let mut history = History::new(store.clone());
        let (ok, ok_id) = stored(&store, b"ok\n", FileKind::Regular).await;
        let (bad, content) = without_git_id(&store, b"attack\n").await;
        let c0 = history
            .commit(&[], &changes([("d/f", bad), ("a/g", ok.clone())]))
            .await;
        let none = Err(NoGitTree::NoBlobId {
            path: path("d/f"),
            content,
        });
        assert_eq!(derive::<GitTree, _>(&store, c0).await.unwrap().id, none);

        // The directory before it in the walk is recorded; the one that holds it, and the
        // root, are not.
        let RootTree(root) = derive::<RootTree, _>(&store, c0).await.unwrap();
        let tree = Tree::read_async(root, urd_store::StoreFetch::new(&store))
            .await
            .unwrap();
        let dir = |name: &str| match tree.get(name) {
            Some(Entry::Dir { tree, .. }) => *tree,
            other => panic!("{other:?}"),
        };
        assert!(
            store
                .record(&git_tree_key(dir("a")))
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            store
                .record(&git_tree_key(dir("d")))
                .await
                .unwrap()
                .is_none()
        );
        assert!(store.record(&git_tree_key(root)).await.unwrap().is_none());

        // A child that keeps it says the same; one that removes it has an id.
        let c1 = history.commit(&[c0], &changes([("h", ok)])).await;
        assert_eq!(derive::<GitTree, _>(&store, c1).await.unwrap().id, none);
        let c2 = history
            .commit(&[c1], &changes([("d/f", FileChange::Delete)]))
            .await;
        let expected = git_model(
            &leaves(&[
                ("a/g", FileKind::Regular, ok_id),
                ("h", FileKind::Regular, ok_id),
            ]),
            &BTreeMap::new(),
        );
        assert_eq!(
            derive::<GitTree, _>(&store, c2).await.unwrap().id,
            Ok(expected)
        );
    });
}

#[test]
fn damaged_keys_leave_the_tree_and_its_descendants_without_an_id() {
    run(async {
        let store = MemObjects::new();
        let mut history = History::new(store.clone());
        let (f, f_id) = stored(&store, b"f\n", FileKind::Regular).await;
        let c0 = history.commit(&[], &changes([("f", f)])).await;
        // A removal of a submodule that is not kept.
        let c1 = history
            .commit_with(&[c0], &Changes::new(), kept_extra(&[(b"s", None)], &[]))
            .await;
        let damaged = Err(NoGitTree::Damaged {
            changeset: c1,
            damage: KeptDamage {
                key: KeptKey::Outside,
                problem: KeptProblem::NotKept(0),
            },
        });
        let value = derive::<GitTree, _>(&store, c1).await.unwrap();
        assert_eq!(value.id, damaged);
        assert_eq!(value.kept, KeptValue::Nothing);

        // Its descendants on the line of first parents say the same, whatever they change.
        let c2 = history.commit(&[c1], &Changes::new()).await;
        assert_eq!(derive::<GitTree, _>(&store, c2).await.unwrap().id, damaged);
        let put = kept_extra(&[(b"t", Some(("160000", oid(SUBMODULE))))], &[]);
        let c3 = history.commit_with(&[c2], &Changes::new(), put).await;
        assert_eq!(derive::<GitTree, _>(&store, c3).await.unwrap().id, damaged);

        // A merge whose first parent is whole has an id.
        let c4 = history.commit(&[c0, c3], &Changes::new()).await;
        let expected = git_model(&leaves(&[("f", FileKind::Regular, f_id)]), &BTreeMap::new());
        assert_eq!(
            derive::<GitTree, _>(&store, c4).await.unwrap().id,
            Ok(expected)
        );

        // Keys that do not decode.
        let mut extra = BTreeMap::new();
        extra.insert("import.git.modes".to_owned(), b"not cbor".to_vec());
        let c5 = history.commit_with(&[c0], &Changes::new(), extra).await;
        assert_eq!(
            derive::<GitTree, _>(&store, c5).await.unwrap().id,
            Err(NoGitTree::Damaged {
                changeset: c5,
                damage: KeptDamage {
                    key: KeptKey::Modes,
                    problem: KeptProblem::Layout,
                },
            })
        );
    });
}

#[test]
fn an_entry_kept_outside_where_urds_tree_has_a_file_is_a_clash() {
    run(async {
        let store = MemObjects::new();
        let mut history = History::new(store.clone());
        let (f, f_id) = stored(&store, b"f\n", FileKind::Regular).await;
        let sub = oid(SUBMODULE);
        let c0 = history
            .commit_with(
                &[],
                &changes([("a", f.clone())]),
                kept_extra(&[(b"s", Some(("160000", sub)))], &[]),
            )
            .await;
        let expected = git_model(
            &[
                (b"a".to_vec(), ("100644".to_owned(), f_id)),
                (b"s".to_vec(), ("160000".to_owned(), sub)),
            ]
            .into(),
            &BTreeMap::new(),
        );
        assert_eq!(
            derive::<GitTree, _>(&store, c0).await.unwrap().id,
            Ok(expected)
        );

        // A changeset made in Urd writes a file where the submodule is.
        let c1 = history.commit(&[c0], &changes([("s", f.clone())])).await;
        assert_eq!(
            derive::<GitTree, _>(&store, c1).await.unwrap().id,
            Err(NoGitTree::Clash {
                outside: b"s".to_vec(),
                path: path("s"),
            })
        );
        // Below it.
        let c2 = history.commit(&[c0], &changes([("s/x", f.clone())])).await;
        assert_eq!(
            derive::<GitTree, _>(&store, c2).await.unwrap().id,
            Err(NoGitTree::Clash {
                outside: b"s".to_vec(),
                path: path("s"),
            })
        );
        // An entry kept below a file of Urd's tree.
        let below = kept_extra(&[(b"a/b", Some(("160000", sub)))], &[]);
        let c3 = history.commit_with(&[c0], &Changes::new(), below).await;
        assert_eq!(
            derive::<GitTree, _>(&store, c3).await.unwrap().id,
            Err(NoGitTree::Clash {
                outside: b"a/b".to_vec(),
                path: path("a"),
            })
        );
        // Removing the submodule ends the clash.
        let gone = kept_extra(&[(b"s", None)], &[]);
        let c4 = history.commit_with(&[c1], &Changes::new(), gone).await;
        let expected = git_model(
            &leaves(&[
                ("a", FileKind::Regular, f_id),
                ("s", FileKind::Regular, f_id),
            ]),
            &BTreeMap::new(),
        );
        assert_eq!(
            derive::<GitTree, _>(&store, c4).await.unwrap().id,
            Ok(expected)
        );
    });
}

#[test]
fn a_mode_applies_to_an_entry_of_the_kind_it_means_and_to_nothing_else() {
    run(async {
        let store = MemObjects::new();
        let mut history = History::new(store.clone());
        let (f, f_id) = stored(&store, b"f\n", FileKind::Regular).await;
        let (x, x_id) = stored(&store, b"x\n", FileKind::Executable).await;
        // A mode at a path where there is no entry: it changes nothing.
        let c0 = history
            .commit_with(
                &[],
                &changes([("f", f.clone()), ("g", f)]),
                kept_extra(&[], &[("f", Some("100664")), ("gone", Some("100664"))]),
            )
            .await;
        let mut expected = leaves(&[("g", FileKind::Regular, f_id)]);
        expected.insert(b"f".to_vec(), ("100664".to_owned(), f_id));
        assert_eq!(
            derive::<GitTree, _>(&store, c0).await.unwrap().id,
            Ok(git_model(&expected, &BTreeMap::new()))
        );

        // Made executable in Urd: the mode means a file that is not, and changes nothing.
        let c1 = history.commit(&[c0], &changes([("f", x)])).await;
        let mut expected = leaves(&[("g", FileKind::Regular, f_id)]);
        expected.insert(b"f".to_vec(), ("100755".to_owned(), x_id));
        assert_eq!(
            derive::<GitTree, _>(&store, c1).await.unwrap().id,
            Ok(git_model(&expected, &BTreeMap::new()))
        );
    });
}

#[test]
fn what_is_kept_is_held_when_small_stored_apart_when_large_and_shared() {
    run(async {
        let store = Counting::new(MemObjects::new());
        let mut history = History::new(store.clone());
        let (f, _) = stored(&store, b"f\n", FileKind::Regular).await;
        let sub = oid(SUBMODULE);

        // A history that keeps nothing writes nothing for it. (The objects of Urd's tree are
        // written by its own derivation, first.)
        let c0 = history.commit(&[], &changes([("f", f.clone())])).await;
        derive::<RootTree, _>(&store, c0).await.unwrap();
        store.take();
        let value = derive::<GitTree, _>(&store, c0).await.unwrap();
        assert_eq!(value.kept, KeptValue::Nothing);
        assert_eq!(store.take().puts, []);

        // One submodule is held in the value.
        let one = kept_extra(&[(b"s", Some(("160000", sub)))], &[]);
        let c1 = history.commit_with(&[c0], &Changes::new(), one).await;
        let value = derive::<GitTree, _>(&store, c1).await.unwrap();
        let KeptValue::Held(held) = &value.kept else {
            panic!("{:?}", value.kept)
        };
        assert!(held.to_bytes().len() <= MAX_HELD);

        // Many are stored apart, once.
        let paths: Vec<Vec<u8>> = (0..40)
            .map(|i| format!("mod/s{i:03}").into_bytes())
            .collect();
        let many: Vec<_> = paths
            .iter()
            .map(|path| (path.as_slice(), Some(("160000", sub))))
            .collect();
        let c2 = history
            .commit_with(&[c1], &Changes::new(), kept_extra(&many, &[]))
            .await;
        derive::<RootTree, _>(&store, c2).await.unwrap();
        store.take();
        let value = derive::<GitTree, _>(&store, c2).await.unwrap();
        let KeptValue::Stored(content) = value.kept else {
            panic!("{:?}", value.kept)
        };
        assert_eq!(store.take().puts, [content.hash()]);
        let bytes = store.get_content(content).await.unwrap().unwrap();
        let kept = Kept::from_bytes(&bytes).unwrap();
        assert!(bytes.len() > MAX_HELD);
        assert_eq!(kept.outside().count(), 41);

        // Its children that change nothing of it name the same content, and write none.
        let c3 = history.commit(&[c2], &changes([("g", f)])).await;
        let RootTree(root) = derive::<RootTree, _>(&store, c3).await.unwrap();
        store.take();
        let value = derive::<GitTree, _>(&store, c3).await.unwrap();
        assert_eq!(value.kept, KeptValue::Stored(content));
        let log = store.take();
        assert_eq!(log.puts, []);

        // No record of a directory's git id is written for the root, on the way to them.
        assert_eq!(store.inner.record(&git_tree_key(root)).await.unwrap(), None);
        assert_eq!(log.written_under(GIT_TREE_PREFIX), Vec::<&[u8]>::new());
    });
}
