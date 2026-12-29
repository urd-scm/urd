//! What a changeset keeps outside Urd's tree, written by hand into changesets, and the same
//! trees made by git itself: gitlinks with `git update-index --cacheinfo`, odd modes and
//! names that are not UTF-8 with `git mktree`. Each git tree id derived is git's.
//!
//! One tree git's tools can't make: a directory written `040000`, which `git mktree` writes
//! as the number it reads, `40000`. Its bytes are written by hand, and stored as they are
//! with `git hash-object --literally`.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::common;
use crate::scratch;

use common::{Changes, EMPTY_TREE, History, changes, kept_extra, oid, run, stored};
use scratch::Scratch;
use urd_derive::{GitTree, KeptValue, derive};
use urd_git::oid::Oid;
use urd_store::MemObjects;
use urd_types::changeset::{FileChange, FileKind};
use urd_types::id::ChangesetId;

/// A commit of another repository, which a gitlink names.
const SUBMODULE: &str = "0123456789abcdef0123456789abcdef01234567";

/// Git's tree id of `changeset`.
async fn git_id(store: &MemObjects, changeset: ChangesetId) -> Oid {
    derive::<GitTree, _>(store, changeset)
        .await
        .unwrap()
        .id
        .unwrap()
}

/// A file of `bytes`, stored, written in git too: the change, and its git id.
async fn file(
    scratch: &Scratch,
    store: &MemObjects,
    bytes: &[u8],
    kind: FileKind,
) -> (FileChange, Oid) {
    let (change, id) = stored(store, bytes, kind).await;
    assert_eq!(scratch.blobs(&[bytes.to_vec()]), [id]);
    (change, id)
}

#[test]
fn a_submodule_added_moved_and_removed_has_the_trees_git_makes() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    run(async {
        let store = MemObjects::new();
        let mut history = History::new(store.clone());
        let (a, a_id) = file(&scratch, &store, b"a\n", FileKind::Regular).await;
        let (x, x_id) = file(&scratch, &store, b"x\n", FileKind::Executable).await;
        let sub = oid(SUBMODULE);

        let c0 = history.commit(&[], &changes([("a", a), ("d/x", x)])).await;
        let git0 = scratch.index_tree(&[("100644", a_id, "a"), ("100755", x_id, "d/x")]);
        // Derived first: the git id of `d` is recorded by its tree's id, which the next
        // changeset keeps, with a submodule in it.
        assert_eq!(git_id(&store, c0).await, git0);

        let added = kept_extra(&[(b"d/s", Some(("160000", sub)))], &[]);
        let c1 = history.commit_with(&[c0], &Changes::new(), added).await;
        let git1 = scratch.index_tree(&[
            ("100644", a_id, "a"),
            ("100755", x_id, "d/x"),
            ("160000", sub, "d/s"),
        ]);
        assert_eq!(git_id(&store, c1).await, git1);

        // Moved to a directory that holds only the submodule.
        let moved = kept_extra(&[(b"d/s", None), (b"e/s", Some(("160000", sub)))], &[]);
        let c2 = history.commit_with(&[c1], &Changes::new(), moved).await;
        let git2 = scratch.index_tree(&[
            ("100644", a_id, "a"),
            ("100755", x_id, "d/x"),
            ("160000", sub, "e/s"),
        ]);
        assert_eq!(git_id(&store, c2).await, git2);

        // A changeset made in Urd keeps it.
        let (y, y_id) = file(&scratch, &store, b"y\n", FileKind::Regular).await;
        let c3 = history.commit(&[c2], &changes([("y", y)])).await;
        let git3 = scratch.index_tree(&[
            ("100644", a_id, "a"),
            ("100755", x_id, "d/x"),
            ("160000", sub, "e/s"),
            ("100644", y_id, "y"),
        ]);
        assert_eq!(git_id(&store, c3).await, git3);

        // Removed.
        let removed = kept_extra(&[(b"e/s", None)], &[]);
        let c4 = history
            .commit_with(&[c3], &changes([("y", FileChange::Delete)]), removed)
            .await;
        assert_eq!(git_id(&store, c4).await, git0);

        // A merge keeps what its first parent keeps, whatever the others keep.
        let c5 = history.commit(&[c4, c2], &Changes::new()).await;
        assert_eq!(git_id(&store, c5).await, git0);
        let c6 = history.commit(&[c2, c4], &Changes::new()).await;
        assert_eq!(git_id(&store, c6).await, git2);
    });
}

#[test]
fn a_mode_written_otherwise_is_git_s_until_it_is_set_back() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    run(async {
        let store = MemObjects::new();
        let mut history = History::new(store.clone());
        let (f, f_id) = file(&scratch, &store, b"f\n", FileKind::Regular).await;
        let (g, g_id) = file(&scratch, &store, b"g\n", FileKind::Executable).await;
        let (i, i_id) = file(&scratch, &store, b"i\n", FileKind::Regular).await;
        let c0 = history
            .commit(&[], &changes([("f", f), ("g", g), ("h/i", i)]))
            .await;
        let git0 = scratch.index_tree(&[
            ("100644", f_id, "f"),
            ("100755", g_id, "g"),
            ("100644", i_id, "h/i"),
        ]);
        assert_eq!(git_id(&store, c0).await, git0);

        // `f` written 100664, and `h/i` 100600 below a directory recorded by its tree's id.
        let set = kept_extra(&[], &[("f", Some("100664")), ("h/i", Some("100600"))]);
        let c1 = history.commit_with(&[c0], &Changes::new(), set).await;
        let h = scratch.mktree(&[("100600", "blob", i_id, b"i")]);
        let git1 = scratch.mktree(&[
            ("100664", "blob", f_id, b"f"),
            ("100755", "blob", g_id, b"g"),
            ("40000", "tree", h, b"h"),
        ]);
        assert_eq!(git_id(&store, c1).await, git1);

        // Set back, one then the other.
        let back = kept_extra(&[], &[("f", None)]);
        let c2 = history.commit_with(&[c1], &Changes::new(), back).await;
        let git2 = scratch.mktree(&[
            ("100644", "blob", f_id, b"f"),
            ("100755", "blob", g_id, b"g"),
            ("40000", "tree", h, b"h"),
        ]);
        assert_eq!(git_id(&store, c2).await, git2);
        let back = kept_extra(&[], &[("h/i", None)]);
        let c3 = history.commit_with(&[c2], &Changes::new(), back).await;
        assert_eq!(git_id(&store, c3).await, git0);
    });
}

#[test]
fn a_directory_written_040000_is_git_s() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    run(async {
        let store = MemObjects::new();
        let mut history = History::new(store.clone());
        let (x, x_id) = file(&scratch, &store, b"x\n", FileKind::Regular).await;
        let (y, y_id) = file(&scratch, &store, b"y\n", FileKind::Symlink).await;
        let c0 = history.commit(&[], &changes([("d/x", x), ("y", y)])).await;
        let git0 = scratch.index_tree(&[("100644", x_id, "d/x"), ("120000", y_id, "y")]);
        assert_eq!(git_id(&store, c0).await, git0);

        let set = kept_extra(&[], &[("d", Some("040000"))]);
        let c1 = history.commit_with(&[c0], &Changes::new(), set).await;
        let d = scratch.mktree(&[("100644", "blob", x_id, b"x")]);
        let mut bytes = b"040000 d\0".to_vec();
        bytes.extend_from_slice(d.as_bytes());
        bytes.extend_from_slice(b"120000 y\0");
        bytes.extend_from_slice(y_id.as_bytes());
        let git1 = scratch.literal_tree(&bytes);
        assert_eq!(git_id(&store, c1).await, git1);

        let back = kept_extra(&[], &[("d", None)]);
        let c2 = history.commit_with(&[c1], &Changes::new(), back).await;
        assert_eq!(git_id(&store, c2).await, git0);
    });
}

#[test]
fn names_that_are_not_utf_8_kept_outside_as_a_blob_and_a_subtree_are_git_s() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    run(async {
        let store = MemObjects::new();
        let mut history = History::new(store.clone());
        let (a, a_id) = file(&scratch, &store, b"a\n", FileKind::Regular).await;
        let (k, k_id) = file(&scratch, &store, b"k\n", FileKind::Regular).await;
        let blob = scratch.blobs(&[b"latin-1\n".to_vec()])[0];
        let x = scratch.blobs(&[b"x\n".to_vec()])[0];
        let subtree = scratch.mktree(&[("100644", "blob", x, b"x")]);
        let c0 = history
            .commit(&[], &changes([("a", a), ("sub/k", k)]))
            .await;

        // In Urd's order of paths: `sub/...` before the byte 0xff.
        let kept = kept_extra(
            &[
                (b"sub/\xe9t\xe9", Some(("40000", subtree))),
                (b"\xff\xfe", Some(("100644", blob))),
            ],
            &[],
        );
        let c1 = history.commit_with(&[c0], &Changes::new(), kept).await;
        let sub = scratch.mktree(&[
            ("100644", "blob", k_id, b"k"),
            ("40000", "tree", subtree, b"\xe9t\xe9"),
        ]);
        let git1 = scratch.mktree(&[
            ("100644", "blob", a_id, b"a"),
            ("100644", "blob", blob, b"\xff\xfe"),
            ("40000", "tree", sub, b"sub"),
        ]);
        assert_eq!(git_id(&store, c1).await, git1);
    });
}

#[test]
fn empty_directories_and_names_around_a_directory_are_git_s() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    run(async {
        let store = MemObjects::new();
        let mut history = History::new(store.clone());
        let (f, f_id) = file(&scratch, &store, b"f\n", FileKind::Regular).await;
        let sub = oid(SUBMODULE);
        let empty = oid(EMPTY_TREE);
        let c0 = history.commit(&[], &changes([("lib/f", f)])).await;

        // An empty directory, one in a directory that holds nothing else, and gitlinks
        // whose names git sorts before the directory `lib` (as `lib/`), Urd after it.
        let kept = kept_extra(
            &[
                (b"e", Some(("40000", empty))),
                (b"lib-x", Some(("160000", sub))),
                (b"lib.d", Some(("160000", sub))),
                (b"only/e", Some(("40000", empty))),
            ],
            &[],
        );
        let c1 = history.commit_with(&[c0], &Changes::new(), kept).await;
        let lib = scratch.mktree(&[("100644", "blob", f_id, b"f")]);
        let only = scratch.mktree(&[("40000", "tree", empty, b"e")]);
        let git1 = scratch.mktree(&[
            ("40000", "tree", empty, b"e"),
            ("40000", "tree", lib, b"lib"),
            ("160000", "commit", sub, b"lib-x"),
            ("160000", "commit", sub, b"lib.d"),
            ("40000", "tree", only, b"only"),
        ]);
        assert_eq!(git_id(&store, c1).await, git1);
    });
}

#[test]
fn a_directory_kept_outside_is_sorted_as_git_sorts_a_directory() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    run(async {
        let store = MemObjects::new();
        let mut history = History::new(store.clone());
        let (f, f_id) = file(&scratch, &store, b"f\n", FileKind::Regular).await;
        let empty = oid(EMPTY_TREE);
        let c0 = history
            .commit(&[], &changes([("e-x", f.clone()), ("e.c", f)]))
            .await;

        // An empty directory `e`, kept outside: git sorts it as `e/`, after `e-x` and
        // `e.c`, where a file `e` would come before them.
        let kept = kept_extra(&[(b"e", Some(("40000", empty)))], &[]);
        let c1 = history.commit_with(&[c0], &Changes::new(), kept).await;
        let git1 = scratch.mktree(&[
            ("100644", "blob", f_id, b"e-x"),
            ("100644", "blob", f_id, b"e.c"),
            ("40000", "tree", empty, b"e"),
        ]);
        assert_eq!(git_id(&store, c1).await, git1);
    });
}

#[test]
fn a_changeset_of_no_file_has_git_s_empty_tree() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    run(async {
        let store = MemObjects::new();
        let mut history = History::new(store.clone());
        let c0 = history.commit(&[], &Changes::new()).await;
        let value = derive::<GitTree, _>(&store, c0).await.unwrap();
        assert_eq!(value.id, Ok(oid(EMPTY_TREE)));
        assert_eq!(value.kept, KeptValue::Nothing);
        assert_eq!(scratch.mktree(&[]), oid(EMPTY_TREE));
    });
}
