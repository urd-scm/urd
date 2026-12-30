//! Each command of a stream, by hand: what it makes of the repository, file by file, and
//! what each changeset keeps.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::imports;
use crate::streams;

use std::collections::BTreeMap;
use std::fmt::Write as _;

use urd_engine::{RepoApi as _, Tagger};
use urd_git::commit::Commit;
use urd_git::oid::{Kind, Oid, oid};
use urd_git::tree::{EntryKind, build};
use urd_import::config::Config;
use urd_import::convert::{self, AUTHOR, COMMITTER, HEADERS, MESSAGE, SHA1};
use urd_types::changeset::{FileChange, FileKind, Person, Timestamp};
use urd_types::id::ChangesetId;

use imports::memory_api;
use streams::{
    changeset, extra_bytes, files, imported, mapped, outside, ref_at, tag_of, text_files,
};

use FileKind::{Executable, Regular, Symlink};

/// The author's and the committer's lines of the commits written here.
const PEOPLE: &str = "author A U Thor <author@example.com> 1700000000 +0100\n\
                      committer C O Mitter <c@example.com> 1700000100 -0230\n";

/// A blob `text` marked `mark`.
fn blob(mark: u64, text: &str) -> String {
    format!("blob\nmark :{mark}\ndata {}\n{text}\n", text.len())
}

/// The 20 bytes the commit marked `mark` gives as its original id.
fn original(mark: u64) -> Vec<u8> {
    let mut id = [0; 20];
    id[12..].copy_from_slice(&mark.to_be_bytes());
    id.to_vec()
}

/// A commit on `branch` marked `mark`, with the original id of [`original`], from `from` if
/// given, its file commands `body`.
fn commit(branch: &str, mark: u64, from: Option<&str>, body: &str) -> String {
    let id = Oid::from_sha1(<[u8; 20]>::try_from(original(mark)).unwrap());
    let mut text = format!(
        "commit refs/heads/{branch}\nmark :{mark}\noriginal-oid {id}\n{PEOPLE}data 9\ncommit {mark:02}\n"
    );
    if let Some(from) = from {
        writeln!(text, "from {from}").unwrap();
    }
    text.push_str(body);
    text.push('\n');
    text
}

/// The file changes `id` lists, as text: each path and what it becomes.
async fn changes(api: &imports::MemoryApi, id: ChangesetId) -> Vec<(String, Option<FileKind>)> {
    api.file_changes(id, None, 1000)
        .await
        .unwrap()
        .changes
        .into_iter()
        .map(|(path, change)| {
            let kind = match change {
                FileChange::Change { kind, .. } => Some(kind),
                FileChange::Delete => None,
                FileChange::Conflict { .. } => panic!("a conflict at {path}"),
            };
            (path.as_str().to_owned(), kind)
        })
        .collect()
}

/// The files `want`, as [`text_files`] gives them.
fn want(files: &[(&str, FileKind, &str)]) -> Vec<(String, FileKind, String)> {
    files
        .iter()
        .map(|&(path, kind, text)| (path.to_owned(), kind, text.to_owned()))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_copy_takes_a_file_or_a_directory_and_keeps_its_source() {
    let stream = [
        blob(1, "one"),
        blob(2, "two"),
        commit(
            "main",
            10,
            None,
            "M 100644 :1 a/x\nM 100755 :2 a/y\nM 100644 :2 b",
        ),
        // A directory to a new place, a file into a new directory, a file over a file.
        commit("main", 11, None, "C a c\nC b d/e\nC a/x b"),
        "done\n".to_owned(),
    ]
    .concat();
    let api = memory_api().await;
    imported(&api, stream.as_bytes()).await;
    let main = ref_at(&api, "main").await.unwrap();
    assert_eq!(
        text_files(&api, main).await,
        want(&[
            ("a/x", Regular, "one"),
            ("a/y", Executable, "two"),
            ("b", Regular, "one"),
            ("c/x", Regular, "one"),
            ("c/y", Executable, "two"),
            ("d/e", Regular, "two"),
        ])
    );
    assert_eq!(
        changes(&api, main).await,
        [
            ("b".to_owned(), Some(Regular)),
            ("c/x".to_owned(), Some(Regular)),
            ("c/y".to_owned(), Some(Executable)),
            ("d/e".to_owned(), Some(Regular)),
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rename_moves_a_file_or_a_directory_and_leaves_nothing_behind() {
    let stream = [
        blob(1, "one"),
        blob(2, "two"),
        commit(
            "main",
            10,
            None,
            "M 100644 :1 a/x\nM 100755 :2 a/y\nM 120000 :2 b\nM 100644 :1 k",
        ),
        // A directory into a new place; a link into it; a file over another file.
        commit("main", 11, None, "R a c\nR b c/z\nR k a2"),
        "done\n".to_owned(),
    ]
    .concat();
    let api = memory_api().await;
    imported(&api, stream.as_bytes()).await;
    let main = ref_at(&api, "main").await.unwrap();
    assert_eq!(
        text_files(&api, main).await,
        want(&[
            ("a2", Regular, "one"),
            ("c/x", Regular, "one"),
            ("c/y", Executable, "two"),
            ("c/z", Symlink, "two"),
        ])
    );
    assert_eq!(
        changes(&api, main).await,
        [
            ("a/x".to_owned(), None),
            ("a/y".to_owned(), None),
            ("a2".to_owned(), Some(Regular)),
            ("b".to_owned(), None),
            ("c/x".to_owned(), Some(Regular)),
            ("c/y".to_owned(), Some(Executable)),
            ("c/z".to_owned(), Some(Symlink)),
            ("k".to_owned(), None),
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleteall_empties_the_tree_and_the_changeset_lists_only_what_differs() {
    let stream = [
        blob(1, "one"),
        blob(2, "two"),
        commit(
            "main",
            10,
            None,
            "M 100644 :1 a/x\nM 100644 :2 b\nM 100644 :1 c",
        ),
        // `b` is written again as it was: no change; `d` is new; the rest is gone.
        commit("main", 11, None, "deleteall\nM 100644 :2 b\nM 100644 :1 d"),
        // Nothing written again: everything goes.
        commit("main", 12, None, "deleteall\nM 100755 :2 e/f"),
        "done\n".to_owned(),
    ]
    .concat();
    let api = memory_api().await;
    imported(&api, stream.as_bytes()).await;
    let main = mapped(&api, &original(11)).await.unwrap();
    assert_eq!(
        text_files(&api, main).await,
        want(&[("b", Regular, "two"), ("d", Regular, "one")])
    );
    let last = ref_at(&api, "main").await.unwrap();
    assert_eq!(
        text_files(&api, last).await,
        want(&[("e/f", Executable, "two")])
    );
    assert_eq!(
        changes(&api, main).await,
        [
            ("a/x".to_owned(), None),
            ("c".to_owned(), None),
            ("d".to_owned(), Some(Regular)),
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delete_takes_a_file_or_a_directory_and_of_nothing_does_nothing() {
    let stream = [
        blob(1, "one"),
        commit(
            "main",
            10,
            None,
            "M 100644 :1 a/x\nM 100644 :1 a/y/z\nM 100644 :1 b",
        ),
        commit("main", 11, None, "D a\nD nothing/there\nD b/below"),
        "done\n".to_owned(),
    ]
    .concat();
    let api = memory_api().await;
    imported(&api, stream.as_bytes()).await;
    let main = ref_at(&api, "main").await.unwrap();
    assert_eq!(text_files(&api, main).await, want(&[("b", Regular, "one")]));
    assert_eq!(
        changes(&api, main).await,
        [("a/x".to_owned(), None), ("a/y/z".to_owned(), None)]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_becomes_a_directory_and_a_directory_a_file() {
    let stream = [
        blob(1, "one"),
        blob(2, "two"),
        commit(
            "main",
            10,
            None,
            "M 100644 :1 f\nM 100644 :1 d/x\nM 100644 :1 d/y",
        ),
        commit("main", 11, None, "M 100644 :2 f/inside\nM 100755 :2 d"),
        "done\n".to_owned(),
    ]
    .concat();
    let api = memory_api().await;
    imported(&api, stream.as_bytes()).await;
    let main = ref_at(&api, "main").await.unwrap();
    assert_eq!(
        text_files(&api, main).await,
        want(&[("d", Executable, "two"), ("f/inside", Regular, "two")])
    );
    // A file over a directory says nothing of the files below it; a directory over a file
    // removes the file first.
    assert_eq!(
        changes(&api, main).await,
        [
            ("d".to_owned(), Some(Executable)),
            ("f".to_owned(), None),
            ("f/inside".to_owned(), Some(Regular)),
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_that_becomes_a_directory_as_git_writes_it() {
    // `git fast-export` writes the files below a path before the removal of the file the
    // path was: the removal is of the file, which the directory replaced already.
    let stream = [
        blob(1, "one"),
        blob(2, "two"),
        commit(
            "main",
            10,
            None,
            "M 100644 :1 d
M 100644 :1 e/x",
        ),
        commit(
            "main",
            11,
            None,
            "M 100644 :2 d/inside
D d
M 100644 :2 e
D e/x",
        ),
        // A removal of a directory made in the commit, but for that one: it goes.
        commit(
            "main",
            12,
            None,
            "D d
M 100644 :1 f/g
D f",
        ),
        // Only the first removal after the file became a directory is of the file: a second
        // removes the directory.
        commit(
            "main",
            13,
            None,
            "M 100644 :1 e/y
D e
D e",
        ),
        "done\n".to_owned(),
    ]
    .concat();
    let api = memory_api().await;
    imported(&api, stream.as_bytes()).await;
    let second = mapped(&api, &original(11)).await.unwrap();
    assert_eq!(
        text_files(&api, second).await,
        want(&[("d/inside", Regular, "two"), ("e", Regular, "two")])
    );
    let third = mapped(&api, &original(12)).await.unwrap();
    assert_eq!(
        text_files(&api, third).await,
        want(&[("e", Regular, "two")])
    );
    let fourth = mapped(&api, &original(13)).await.unwrap();
    assert_eq!(text_files(&api, fourth).await, want(&[]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_comes_by_mark_by_id_or_inline() {
    let inline = "given inline\n";
    let by_mark = "given by mark";
    let stream = [
        blob(1, by_mark),
        commit(
            "main",
            10,
            None,
            &format!(
                "M 100644 inline f\ndata {}\n{inline}\nM 100644 :1 g",
                inline.len()
            ),
        ),
        // The contents named by their git blob ids, as an export of Urd names a content
        // the second time.
        commit(
            "main",
            11,
            None,
            &format!(
                "M 100644 {} h\nM 100755 {} i",
                oid(Kind::Blob, inline.as_bytes()).unwrap(),
                oid(Kind::Blob, by_mark.as_bytes()).unwrap()
            ),
        ),
        "done\n".to_owned(),
    ]
    .concat();
    let api = memory_api().await;
    let report = imported(&api, stream.as_bytes()).await;
    let main = ref_at(&api, "main").await.unwrap();
    assert_eq!(
        text_files(&api, main).await,
        want(&[
            ("f", Regular, inline),
            ("g", Regular, by_mark),
            ("h", Regular, inline),
            ("i", Executable, by_mark),
        ])
    );
    assert_eq!(report.commits.read, 2);
    assert_eq!(report.contents, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_merge_keeps_every_parent_in_order() {
    let stream = [
        blob(101, "one"),
        commit("a", 1, None, "M 100644 :101 f"),
        commit("b", 2, None, "M 100644 :101 g"),
        commit("c", 3, None, "M 100644 :101 h"),
        format!(
            "commit refs/heads/main\nmark :4\n{PEOPLE}data 5\nmerge\nfrom :1\nmerge :2\n\
             merge :3\nM 100644 :101 g\nM 100644 :101 h\n\n"
        ),
        "done\n".to_owned(),
    ]
    .concat();
    let api = memory_api().await;
    imported(&api, stream.as_bytes()).await;
    let parents = changeset(&api, ref_at(&api, "main").await.unwrap())
        .await
        .parents;
    let expected = [
        ref_at(&api, "a").await.unwrap(),
        ref_at(&api, "b").await.unwrap(),
        ref_at(&api, "c").await.unwrap(),
    ];
    assert_eq!(parents, expected);
    let mapped_a = mapped(&api, &original(1)).await;
    assert_eq!(mapped_a, Some(expected[0]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reset_without_from_starts_a_branch_anew_and_with_from_moves_it() {
    let stream = [
        blob(101, "one"),
        commit("main", 1, None, "M 100644 :101 f"),
        "reset refs/heads/main\n\n".to_owned(),
        // No `from`, on a branch reset: a root.
        commit("main", 2, None, "M 100644 :101 g"),
        "reset refs/heads/other\nfrom :1\n\n".to_owned(),
        "done\n".to_owned(),
    ]
    .concat();
    let api = memory_api().await;
    imported(&api, stream.as_bytes()).await;
    let main = ref_at(&api, "main").await.unwrap();
    assert_eq!(changeset(&api, main).await.parents, []);
    assert_eq!(text_files(&api, main).await, want(&[("g", Regular, "one")]));
    assert_eq!(
        ref_at(&api, "other").await,
        mapped(&api, &original(1)).await
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tags_annotated_and_lightweight() {
    let stream = [
        blob(101, "one"),
        commit("main", 1, None, "M 100644 :101 f"),
        commit("main", 2, None, "M 100644 :101 g"),
        "tag v1\nfrom :2\ntagger T Agger <t@example.com> 1700000300 +0200\ndata 11\nthe release\n"
            .to_owned(),
        // A tag without a tagger, as git's oldest; and one of a tag, peeled.
        "tag old\nmark :3\nfrom :1\ndata 4\nold\n".to_owned(),
        "tag outer\nfrom :3\ndata 5\nouter\n".to_owned(),
        "reset refs/tags/light\nfrom :1\n\n".to_owned(),
        "done\n".to_owned(),
    ]
    .concat();
    let api = memory_api().await;
    let report = imported(&api, stream.as_bytes()).await;
    let (first, second) = (
        mapped(&api, &original(1)).await.unwrap(),
        mapped(&api, &original(2)).await.unwrap(),
    );
    let v1 = tag_of(&api, "v1").await.unwrap();
    assert_eq!(v1.changeset, second);
    let annotation = v1.annotation.unwrap();
    assert_eq!(annotation.message, "the release");
    assert_eq!(
        annotation.tagger,
        Some(Tagger {
            person: Person {
                name: "T Agger".to_owned(),
                email: "t@example.com".to_owned(),
            },
            time: Timestamp {
                millis: 1_700_000_300_000,
                offset_minutes: 120,
            },
        })
    );
    let old = tag_of(&api, "old").await.unwrap();
    assert_eq!(old.changeset, first);
    assert_eq!(old.annotation.unwrap().tagger, None);
    let outer = tag_of(&api, "outer").await.unwrap();
    assert_eq!(outer.changeset, first);
    assert_eq!(outer.annotation.unwrap().message, "outer");
    let light = tag_of(&api, "light").await.unwrap();
    assert_eq!((light.changeset, light.annotation), (first, None));
    assert_eq!(report.tags.len(), 4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gitlink_is_kept_outside_the_tree_and_counts_in_its_git_id() {
    let link = Oid::from_hex(b"0123456789abcdef0123456789abcdef01234567").unwrap();
    let stream = [
        blob(1, "one"),
        commit(
            "main",
            1,
            None,
            &format!("M 100644 :1 f\nM 160000 {link} sub\nM 160000 {link} d/deep"),
        ),
        // Moved, then removed with the directory it is in.
        commit("main", 2, None, "R sub moved\nD d"),
        "done\n".to_owned(),
    ]
    .concat();
    let api = memory_api().await;
    imported(&api, stream.as_bytes()).await;
    let (first, second) = (
        mapped(&api, &original(1)).await.unwrap(),
        mapped(&api, &original(2)).await.unwrap(),
    );
    assert_eq!(
        text_files(&api, first).await,
        want(&[("f", Regular, "one")])
    );
    let gitlink = || Some(("160000".to_owned(), link));
    assert_eq!(
        outside(&changeset(&api, first).await),
        [
            ("d/deep".to_owned(), gitlink()),
            ("sub".to_owned(), gitlink())
        ]
    );
    assert_eq!(
        outside(&changeset(&api, second).await),
        [
            ("d/deep".to_owned(), None),
            ("moved".to_owned(), gitlink()),
            ("sub".to_owned(), None)
        ]
    );
    // Git's tree of each, as git would make it of the same entries.
    let blob_id = oid(Kind::Blob, b"one").unwrap();
    let d = oid(
        Kind::Tree,
        &build([(EntryKind::Gitlink, "deep", link)]).unwrap(),
    )
    .unwrap();
    let tree =
        |entries: Vec<(EntryKind, &str, Oid)>| oid(Kind::Tree, &build(entries).unwrap()).unwrap();
    assert_eq!(
        api.git_tree(first).await.unwrap(),
        Ok(tree(vec![
            (EntryKind::File, "f", blob_id),
            (EntryKind::Gitlink, "sub", link),
            (EntryKind::Directory, "d", d),
        ]))
    );
    assert_eq!(
        api.git_tree(second).await.unwrap(),
        Ok(tree(vec![
            (EntryKind::File, "f", blob_id),
            (EntryKind::Gitlink, "moved", link),
        ]))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_link_and_an_empty_commit() {
    let stream = [
        commit("main", 1, None, "M 120000 inline l\ndata 6\ntarget"),
        commit("main", 2, None, ""),
        "done\n".to_owned(),
    ]
    .concat();
    let api = memory_api().await;
    imported(&api, stream.as_bytes()).await;
    let (first, second) = (
        mapped(&api, &original(1)).await.unwrap(),
        mapped(&api, &original(2)).await.unwrap(),
    );
    assert_eq!(
        text_files(&api, second).await,
        want(&[("l", Symlink, "target")])
    );
    let empty = changeset(&api, second).await;
    assert_eq!(empty.parents, [first]);
    assert_eq!(changes(&api, second).await, []);
    assert_eq!(empty.message, "commit 02");
}

/// The changeset `urd import git` makes of the commit `bytes`, which has no parent, for
/// what a commit's people, headers and message give: the import of a stream reads them as
/// the import of the commit git's import of the stream makes.
fn as_git_import(bytes: &[u8]) -> urd_types::changeset::Changeset {
    let commit = Commit::parse(bytes).unwrap();
    let id = oid(Kind::Commit, bytes).unwrap();
    let converted = convert::changeset(
        &commit,
        id,
        &[],
        std::iter::empty(),
        |_| Err::<_, std::io::Error>(std::io::Error::other("no content")),
        |_| {},
        Config::default(),
    )
    .unwrap();
    let mut changeset = converted.changeset;
    changeset.extra.remove(SHA1);
    changeset
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn people_encodings_and_signatures_are_kept_as_an_import_of_git_keeps_them() {
    let signature = "-----BEGIN PGP SIGNATURE-----\n\niQEzBAAB\n=abcd\n-----END PGP SIGNATURE-----";
    let mut stream: Vec<u8> = Vec::new();
    // A committer that is the author, a message in Latin-1.
    stream.extend_from_slice(
        b"commit refs/heads/a\nmark :1\nauthor A <a@example.com> 1700000000 +0000\n\
          committer A <a@example.com> 1700000000 +0000\nencoding ISO-8859-1\ndata 5\ncaf\xe9\n\n",
    );
    // A signature, and a committer with no name at a zone of `-0000`.
    stream.extend_from_slice(
        format!(
            "commit refs/heads/b\nmark :2\nauthor B B <b@example.com> 1600000000 +0530\n\
             committer <c@example.com> 1600000060 -0000\ngpgsig sha1 openpgp\ndata {}\n{signature}\n\
             data 7\nsigned\n\n",
            signature.len()
        )
        .as_bytes(),
    );
    // No author: the committer is both. A time before 1970.
    stream.extend_from_slice(
        b"commit refs/heads/c\nmark :3\ncommitter C <c@x> -86400 +0100\ndata 0\n\n",
    );
    stream.extend_from_slice(b"done\n");
    let api = memory_api().await;
    imported(&api, &stream).await;

    let git_a = b"tree 4b825dc642cb6eb9a060e54bf8d69288fbee4904\n\
        author A <a@example.com> 1700000000 +0000\ncommitter A <a@example.com> 1700000000 +0000\n\
        encoding ISO-8859-1\n\ncaf\xe9\n";
    let a = changeset(&api, ref_at(&api, "a").await.unwrap()).await;
    assert_eq!(a, as_git_import(git_a));
    assert_eq!(a.committer, None);
    assert_eq!(a.message, "caf\u{fffd}\n");
    assert_eq!(extra_bytes(&a, MESSAGE).unwrap(), b"caf\xe9\n");
    assert_eq!(extra_bytes(&a, HEADERS).unwrap(), b"encoding ISO-8859-1\n");

    let folded = signature.replace('\n', "\n ");
    let git_b = format!(
        "tree 4b825dc642cb6eb9a060e54bf8d69288fbee4904\n\
         author B B <b@example.com> 1600000000 +0530\ncommitter  <c@example.com> 1600000060 -0000\n\
         gpgsig {folded}\n\nsigned\n"
    );
    let b = changeset(&api, ref_at(&api, "b").await.unwrap()).await;
    assert_eq!(b, as_git_import(git_b.as_bytes()));
    assert_eq!(
        extra_bytes(&b, HEADERS).unwrap(),
        format!("gpgsig {folded}\n").as_bytes()
    );
    assert_eq!(
        extra_bytes(&b, COMMITTER).unwrap(),
        b" <c@example.com> 1600000060 -0000"
    );
    assert_eq!(extra_bytes(&b, AUTHOR), None);

    let git_c = b"tree 4b825dc642cb6eb9a060e54bf8d69288fbee4904\n\
        author C <c@x> -86400 +0100\ncommitter C <c@x> -86400 +0100\n\n";
    let c = changeset(&api, ref_at(&api, "c").await.unwrap()).await;
    assert_eq!(c, as_git_import(git_c));
    assert_eq!(c.author_time.millis, -86_400_000);
    // Nothing of the stream's own ids: a changeset made from a stream has no `sha1`.
    for changeset in [&a, &b, &c] {
        assert_eq!(changeset.extra.get(SHA1), None);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_alias_names_what_its_target_names() {
    let stream = [
        blob(1, "one"),
        commit("main", 2, None, "M 100644 :1 f"),
        "alias\nmark :7\nto :2\n\n".to_owned(),
        commit("side", 3, Some(":7"), "M 100644 :1 g"),
        "done\n".to_owned(),
    ]
    .concat();
    let api = memory_api().await;
    imported(&api, stream.as_bytes()).await;
    let side = changeset(&api, ref_at(&api, "side").await.unwrap()).await;
    assert_eq!(side.parents, [ref_at(&api, "main").await.unwrap()]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_commit_without_from_continues_its_branch_and_from_names_any_commit() {
    let stream = [
        blob(101, "one"),
        blob(102, "two"),
        commit("main", 1, None, "M 100644 :101 f"),
        commit("main", 2, None, "M 100644 :102 g"),
        // From a branch by its name, and from a commit by the original id it was mapped to.
        commit("side", 3, Some("refs/heads/main"), "M 100644 :101 h"),
        commit(
            "third",
            4,
            Some(&Oid::from_sha1(<[u8; 20]>::try_from(original(1)).unwrap()).to_string()),
            "M 100644 :102 i",
        ),
        "done\n".to_owned(),
    ]
    .concat();
    let api = memory_api().await;
    imported(&api, stream.as_bytes()).await;
    let ids: BTreeMap<u64, ChangesetId> = {
        let mut ids = BTreeMap::new();
        for mark in 1..=4 {
            ids.insert(mark, mapped(&api, &original(mark)).await.unwrap());
        }
        ids
    };
    assert_eq!(changeset(&api, ids[&2]).await.parents, [ids[&1]]);
    assert_eq!(changeset(&api, ids[&3]).await.parents, [ids[&2]]);
    assert_eq!(changeset(&api, ids[&4]).await.parents, [ids[&1]]);
    assert_eq!(
        text_files(&api, ids[&4]).await,
        want(&[("f", Regular, "one"), ("i", Regular, "two")])
    );
    let files_3 = files(&api, ids[&3]).await;
    assert_eq!(
        files_3.keys().map(String::as_str).collect::<Vec<_>>(),
        ["f", "g", "h"]
    );
}
