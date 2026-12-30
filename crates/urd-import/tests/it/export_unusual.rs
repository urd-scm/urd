//! What the stream can't carry, each case made by hand in git: the report names it, before
//! anything is imported, with its reason; its descendants as "a parent differs"; and the
//! ids it predicts are the ids `git fast-import` makes.
//!
//! - modes written otherwise (`100664`), then given back canonically;
//! - headers the stream has no command for (`mergetag`, `change-id`), and an `encoding`
//!   after a signature, which the stream can only write before it;
//! - an empty directory, a mode git does not know, a name git refuses in a tree;
//! - a person's line with no space before its email;
//! - a commit kept whole, its author and committer swapped;
//! - tags: one whose object holds another name, a tag of a tag, one with no message at
//!   all, and tags of a commit that differs;
//! - entries Urd can't hold (a name that is not UTF-8, a whole directory of them): written
//!   only to a target that has their objects, where the commit comes back exact.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]
#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "the tests make repositories with git, on a real disk"
)]

use crate::exports;
use crate::support;

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;

use urd_git::oid::{Kind, Oid, oid};
use urd_git::tree::{Entry, EntryKind, build, write};
use urd_import::config::Config;
use urd_import::convert::Role;
use urd_import::export::{Reason, RefReport, TagReason, Uncarried};

use exports::{check_law, everything_as_in, fast_import, imported, stream_of};
use support::Scratch;

/// The bytes of a tree of these entries, as given: mode, name, id.
fn tree(entries: &[(&str, &[u8], Oid)]) -> Vec<u8> {
    let entries: Vec<Entry<'_>> = entries
        .iter()
        .map(|(mode, name, id)| Entry::new(mode.as_bytes(), name, *id).unwrap())
        .collect();
    write(&entries)
}

/// Writes `objects` in `repo` as they are; gives their ids.
fn put(scratch: &Scratch, repo: &Path, objects: &[(Kind, Vec<u8>)]) -> Vec<Oid> {
    scratch.write_objects(repo, objects);
    objects
        .iter()
        .map(|(kind, bytes)| oid(*kind, bytes).unwrap())
        .collect()
}

/// The bytes of a commit of `tree` and `parent`, with `headers` after the committer.
fn commit(tree: Oid, parent: Option<Oid>, people: &str, headers: &str, message: &str) -> Vec<u8> {
    let parent = parent.map_or_else(String::new, |p| format!("parent {p}\n"));
    format!("tree {tree}\n{parent}{people}{headers}\n{message}").into_bytes()
}

/// The usual people.
const PEOPLE: &str = "author A U Thor <a@example.com> 1500000000 +0100\ncommitter C O Mitter <c@example.com> 1500000100 -0230\n";

/// A signature, as a header.
const SIGNATURE: &str = "gpgsig -----BEGIN PGP SIGNATURE-----\n \n iQEzBAABCAAdFiEE\n =abcd\n -----END PGP SIGNATURE-----\n";

/// A merged tag, as a header.
const MERGETAG: &str = "mergetag object 0123456789abcdef0123456789abcdef01234567\n type commit\n tag v1\n tagger A U Thor <a@example.com> 1600000000 +0000\n \n a tag\n";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[allow(clippy::too_many_lines, reason = "one case after another, in order")]
async fn what_the_stream_cant_carry_is_reported_and_predicted() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    let repo = scratch.path("unusual.git");
    let output = scratch
        .git()
        .args(["init", "-q", "--bare"])
        .arg(&repo)
        .output()
        .unwrap();
    assert!(output.status.success());
    let blobs = put(
        &scratch,
        &repo,
        &[
            (Kind::Blob, b"one\n".to_vec()),
            (Kind::Blob, b"two\n".to_vec()),
            (Kind::Blob, b"three\n".to_vec()),
            (Kind::Tree, Vec::new()),
        ],
    );
    let (one, two, three, empty) = (blobs[0], blobs[1], blobs[2], blobs[3]);
    let trees = put(
        &scratch,
        &repo,
        &[
            (
                Kind::Tree,
                tree(&[("100664", b"a", one), ("100644", b"b", two)]),
            ),
            (
                Kind::Tree,
                tree(&[("100644", b"a", one), ("100644", b"b", three)]),
            ),
            (
                Kind::Tree,
                tree(&[
                    ("100644", b"a", one),
                    ("100644", b"b", three),
                    ("40000", b"empty", empty),
                ]),
            ),
            (
                Kind::Tree,
                tree(&[
                    ("100644", b"a", one),
                    ("100644", b"b", three),
                    ("170000", b"odd", two),
                ]),
            ),
            (
                Kind::Tree,
                tree(&[
                    ("100644", b"a", one),
                    ("100644", b"b", three),
                    ("100644", b"git~1", two),
                ]),
            ),
        ],
    );
    let (modes, plain, with_empty, with_odd, with_dot_git) =
        (trees[0], trees[1], trees[2], trees[3], trees[4]);

    // Each commit on the last, with the reason the report must give.
    let swapped = "committer C O Mitter <c@example.com> 1500000100 -0230\nauthor A U Thor <a@example.com> 1500000000 +0100\n";
    let no_space = "author A U Thor<a@example.com> 1500000000 +0100\ncommitter C O Mitter <c@example.com> 1500000100 -0230\n";
    let late_encoding = format!("{SIGNATURE}encoding ISO-8859-1\n");
    let cases: Vec<(Oid, &str, String, &str, Option<Reason>)> = vec![
        (
            modes,
            PEOPLE,
            String::new(),
            "a mode of 664\n",
            Some(Reason::Mode {
                path: b"a".to_vec(),
                mode: "100664".to_owned(),
            }),
        ),
        (plain, PEOPLE, String::new(), "canonical again\n", None),
        (
            plain,
            PEOPLE,
            MERGETAG.to_owned(),
            "a merged tag\n",
            Some(Reason::Header(b"mergetag".to_vec())),
        ),
        (
            plain,
            PEOPLE,
            "change-id 1234\n".to_owned(),
            "a change id\n",
            Some(Reason::Header(b"change-id".to_vec())),
        ),
        (
            with_empty,
            PEOPLE,
            String::new(),
            "an empty directory\n",
            Some(Reason::Entry {
                path: b"empty".to_vec(),
                why: Uncarried::EmptyDirectory,
            }),
        ),
        (
            with_odd,
            PEOPLE,
            String::new(),
            "a mode git does not know\n",
            Some(Reason::Entry {
                path: b"odd".to_vec(),
                why: Uncarried::UnknownMode("170000".to_owned()),
            }),
        ),
        (
            with_dot_git,
            PEOPLE,
            String::new(),
            "a name git refuses\n",
            Some(Reason::Entry {
                path: b"git~1".to_vec(),
                why: Uncarried::Name,
            }),
        ),
        (
            plain,
            no_space,
            String::new(),
            "no space\n",
            Some(Reason::Person(Role::Author)),
        ),
        (
            plain,
            PEOPLE,
            late_encoding,
            "caf\u{e9}\n",
            Some(Reason::Header(b"encoding".to_vec())),
        ),
        (
            plain,
            swapped,
            String::new(),
            "swapped\n",
            Some(Reason::Irregular),
        ),
        (plain, PEOPLE, SIGNATURE.to_owned(), "signed\n", None),
    ];
    let mut parent = None;
    let mut made = Vec::new();
    for (tree, people, headers, message, _) in &cases {
        let bytes = commit(*tree, parent, people, headers, message);
        let id = put(&scratch, &repo, &[(Kind::Commit, bytes)])[0];
        made.push(id);
        parent = Some(id);
    }
    let last = parent.unwrap();
    let tag = |object: Oid, kind: Kind, name: &str, message: bool| {
        let mut bytes = format!(
            "object {object}\ntype {}\ntag {name}\ntagger T Agger <t@example.com> 1300000000 +0000\n",
            kind.name()
        );
        if message {
            bytes.push_str("\na tag\n");
        }
        bytes.into_bytes()
    };
    let tags = put(
        &scratch,
        &repo,
        &[
            (Kind::Tag, tag(made[1], Kind::Commit, "other-name", true)),
            (Kind::Tag, tag(made[1], Kind::Commit, "inner", true)),
            (Kind::Tag, tag(made[1], Kind::Commit, "no-message", false)),
            (Kind::Tag, tag(last, Kind::Commit, "of-last", true)),
        ],
    );
    let outer = put(
        &scratch,
        &repo,
        &[(Kind::Tag, tag(tags[1], Kind::Tag, "outer", true))],
    )[0];
    let mut updates = String::new();
    for (name, id) in [
        ("refs/heads/main", last),
        ("refs/tags/named", tags[0]),
        ("refs/tags/outer", outer),
        ("refs/tags/no-message", tags[2]),
        ("refs/tags/of-last", tags[3]),
        ("refs/tags/light", last),
    ] {
        writeln!(updates, "create {name} {id}").unwrap();
    }
    scratch.ok_in(&repo, &["update-ref", "--stdin"], updates.as_bytes());
    scratch.ok_in(&repo, &["symbolic-ref", "HEAD", "refs/heads/main"], b"");

    let api = imported(&repo, Config::default()).await;
    let export = everything_as_in(&api, &repo).await;
    let (stream, report, each) = stream_of(&api, &export).await;
    assert_eq!(each.len(), cases.len());
    for ((commit, case), id) in each.iter().zip(&cases).zip(&made) {
        assert_eq!(commit.original, Some(*id));
        let expected = match &case.4 {
            Some(reason) => Some(reason.clone()),
            // A commit with no reason of its own differs if its parent does.
            None if commit.id == *id => None,
            None => {
                let Some(Reason::Parent(_)) = commit.reason else {
                    panic!("{commit:?}: a parent differs");
                };
                commit.reason.clone()
            }
        };
        assert_eq!(
            commit.reason,
            expected,
            "the commit {id} ({})",
            case.3.trim()
        );
    }
    // Only the root's mode, then the rest: no commit is exact here.
    assert_eq!(report.commits.exact, 0);
    let reason = |name: &str| {
        report
            .tags
            .iter()
            .find(|tag| tag.name.as_str() == name)
            .unwrap()
            .reason
            .clone()
    };
    assert_eq!(reason("named"), Some(TagReason::Name));
    assert_eq!(reason("outer"), Some(TagReason::TagOfTag));
    assert_eq!(reason("no-message"), Some(TagReason::Irregular));
    assert_eq!(reason("of-last"), Some(TagReason::Commit));
    assert_eq!(reason("light"), Some(TagReason::Commit));
    let target = scratch.path("target.git");
    fast_import(&scratch, &target, &stream);
    check_law(&scratch, &target, &report, &each);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn entries_urd_cant_hold_go_to_a_target_that_has_them() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    let repo = scratch.path("names.git");
    let output = scratch
        .git()
        .args(["init", "-q", "--bare"])
        .arg(&repo)
        .output()
        .unwrap();
    assert!(output.status.success());
    let blobs = put(
        &scratch,
        &repo,
        &[
            (Kind::Blob, b"one\n".to_vec()),
            (Kind::Blob, b"two\n".to_vec()),
        ],
    );
    let inner = tree(&[("100644", b"x", blobs[1])]);
    let inner_id = put(&scratch, &repo, &[(Kind::Tree, inner.clone())])[0];
    let root = put(
        &scratch,
        &repo,
        &[(
            Kind::Tree,
            tree(&[
                ("100644", b"ok", blobs[0]),
                ("40000", b"\xfe-dir", inner_id),
                ("100755", b"\xff.sh", blobs[0]),
            ]),
        )],
    )[0];
    let first = put(
        &scratch,
        &repo,
        &[(
            Kind::Commit,
            commit(root, None, PEOPLE, "", "names Urd can't hold\n"),
        )],
    )[0];
    let second = put(
        &scratch,
        &repo,
        &[(
            Kind::Commit,
            commit(root, Some(first), PEOPLE, "", "the same tree\n"),
        )],
    )[0];
    scratch.ok_in(
        &repo,
        &["update-ref", "refs/heads/main", &second.to_string()],
        b"",
    );
    scratch.ok_in(&repo, &["symbolic-ref", "HEAD", "refs/heads/main"], b"");
    let api = imported(&repo, Config::keep_going()).await;

    // To a target that has nothing: both entries are left out, and said.
    let export = everything_as_in(&api, &repo).await;
    let (stream, report, each) = stream_of(&api, &export).await;
    let Some(Reason::Entry { path, why }) = &each[0].reason else {
        panic!("{:?}", each[0]);
    };
    assert_eq!(path, b"\xfe-dir");
    assert_eq!(
        *why,
        Uncarried::Missing {
            mode: "40000".to_owned(),
            id: inner_id
        }
    );
    let empty_target = scratch.path("empty.git");
    fast_import(&scratch, &empty_target, &stream);
    check_law(&scratch, &empty_target, &report, &each);

    // To a target that has their objects: written, and exact.
    let having = scratch.path("having.git");
    let output = scratch
        .git()
        .args(["init", "-q", "--bare"])
        .arg(&having)
        .output()
        .unwrap();
    assert!(output.status.success());
    scratch.write_objects(
        &having,
        &[
            (Kind::Blob, b"one\n".to_vec()),
            (Kind::Blob, b"two\n".to_vec()),
            (Kind::Tree, inner),
        ],
    );
    let has: BTreeSet<Oid> = [blobs[0], blobs[1], inner_id].into_iter().collect();
    let export = everything_as_in(&api, &repo)
        .await
        .with_target_has(Arc::new(move |id| has.contains(&id)));
    let (stream, report, each) = stream_of(&api, &export).await;
    assert_eq!(report.commits.exact, 2, "{each:?}");
    fast_import(&scratch, &having, &stream);
    check_law(&scratch, &having, &report, &each);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[allow(clippy::too_many_lines, reason = "one case after another, in order")]
async fn what_the_stream_carries_comes_back_exact() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    let repo = scratch.path("carried.git");
    let output = scratch
        .git()
        .args(["init", "-q", "--bare"])
        .arg(&repo)
        .output()
        .unwrap();
    assert!(output.status.success());
    let blobs = put(
        &scratch,
        &repo,
        &[
            (Kind::Blob, b"one\n".to_vec()),
            (Kind::Blob, b"#!/bin/sh\n".to_vec()),
            (Kind::Blob, b"one".to_vec()),
        ],
    );
    let link = Oid::from_sha1([7; 20]);
    let inner = build([
        (EntryKind::File, b"f".to_vec(), blobs[0]),
        (EntryKind::Gitlink, b"sub".to_vec(), link),
    ])
    .unwrap();
    let inner = put(&scratch, &repo, &[(Kind::Tree, inner)])[0];
    let root = build([
        (EntryKind::File, b"a".to_vec(), blobs[0]),
        (EntryKind::Executable, b"run".to_vec(), blobs[1]),
        (EntryKind::Symlink, b"link".to_vec(), blobs[2]),
        (EntryKind::Directory, b"d".to_vec(), inner),
    ])
    .unwrap();
    let tree = put(&scratch, &repo, &[(Kind::Tree, root)])[0];
    let ssh = "gpgsig -----BEGIN SSH SIGNATURE-----\n U1NIU0lHAAAAAQAAADMAAAALc3NoLWVkMjU1MTkAAAAg\n \n -----END SSH SIGNATURE-----\n";
    let sha256 = "gpgsig-sha256 -----BEGIN SSH SIGNATURE-----\n U1NIU0lHAAAAAQ\n -----END SSH SIGNATURE-----\n";
    // People, headers, message: each commit on the last.
    let cases: Vec<(String, String, Vec<u8>)> = vec![
        (
            "author A U Thor <a@example.com> 1500000000 -0000\ncommitter C O Mitter <c@example.com> 1500000100 +0000\n".to_owned(),
            String::new(),
            b"an author at -0000\n".to_vec(),
        ),
        (
            "author A U Thor <a@example.com> 1500000200 -0000\ncommitter A U Thor <a@example.com> 1500000200 -0000\n".to_owned(),
            String::new(),
            b"both at -0000\n".to_vec(),
        ),
        (
            "author  <nobody@example.com> 1500000300 +0000\ncommitter Odd  Name  <odd@example.com> 1500000300 +1400\n".to_owned(),
            String::new(),
            b"no name; a name with spaces in it and after it\n".to_vec(),
        ),
        (
            "author A U Thor <a@example.com> -5 +0000\ncommitter A U Thor <a@example.com> 0 -1200\n".to_owned(),
            String::new(),
            b"before 1970".to_vec(),
        ),
        (
            PEOPLE.to_owned(),
            "encoding ISO-8859-1\n".to_owned(),
            b"caf\xe9\n".to_vec(),
        ),
        (PEOPLE.to_owned(), SIGNATURE.to_owned(), b"signed\n".to_vec()),
        (
            PEOPLE.to_owned(),
            format!("{ssh}{sha256}"),
            b"signed twice\n".to_vec(),
        ),
        (
            PEOPLE.to_owned(),
            format!("encoding ISO-8859-1\n{SIGNATURE}"),
            b"signed, in Latin-1: \xe9\n".to_vec(),
        ),
        (PEOPLE.to_owned(), String::new(), Vec::new()),
    ];
    let mut parent: Option<Oid> = None;
    let mut made = Vec::new();
    for (people, headers, message) in &cases {
        let parent_line = parent.map_or_else(String::new, |p| format!("parent {p}\n"));
        let mut bytes = format!("tree {tree}\n{parent_line}{people}{headers}\n").into_bytes();
        bytes.extend_from_slice(message);
        let id = put(&scratch, &repo, &[(Kind::Commit, bytes)])[0];
        made.push(id);
        parent = Some(id);
    }
    // An octopus of three earlier commits.
    let octopus = format!(
        "tree {tree}\nparent {}\nparent {}\nparent {}\n{PEOPLE}\nan octopus\n",
        made[8], made[2], made[5]
    );
    let last = put(&scratch, &repo, &[(Kind::Commit, octopus.into_bytes())])[0];
    let tag_bytes = |name: &str, tagger: &str, message: &str| {
        format!("object {last}\ntype commit\ntag {name}\n{tagger}\n{message}").into_bytes()
    };
    let tags = put(
        &scratch,
        &repo,
        &[
            (
                Kind::Tag,
                tag_bytes(
                    "v1",
                    "tagger T Agger <t@example.com> 1600000000 -0000\n",
                    "a tag\n",
                ),
            ),
            (
                Kind::Tag,
                tag_bytes(
                    "v2",
                    "tagger T Agger <t@example.com> 1600000000 +0000\n",
                    "signed\n-----BEGIN PGP SIGNATURE-----\n\niQEz\n-----END PGP SIGNATURE-----\n",
                ),
            ),
            (Kind::Tag, tag_bytes("v0", "", "no tagger\n")),
        ],
    );
    let mut updates = format!(
        "create refs/heads/main {last}\ncreate refs/tags/light {}\n",
        made[3]
    );
    for (name, id) in ["v1", "v2", "v0"].iter().zip(&tags) {
        writeln!(updates, "create refs/tags/{name} {id}").unwrap();
    }
    scratch.ok_in(&repo, &["update-ref", "--stdin"], updates.as_bytes());
    scratch.ok_in(&repo, &["symbolic-ref", "HEAD", "refs/heads/main"], b"");

    let api = imported(&repo, Config::default()).await;
    let export = everything_as_in(&api, &repo).await;
    let (stream, report, each) = stream_of(&api, &export).await;
    for commit in &each {
        assert_eq!(commit.reason, None, "{commit:?}");
    }
    assert_eq!(report.commits.exact, cases.len() as u64 + 1);
    for tag in &report.tags {
        assert!(tag.is_exact(), "{tag:?}");
    }
    assert!(report.refs.iter().all(RefReport::is_exact));
    let target = scratch.path("target.git");
    fast_import(&scratch, &target, &stream);
    check_law(&scratch, &target, &report, &each);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_merge_whose_second_parent_differs_and_a_tagger_written_as_the_stream_carries_it() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    let repo = scratch.path("merge.git");
    let output = scratch
        .git()
        .args(["init", "-q", "--bare"])
        .arg(&repo)
        .output()
        .unwrap();
    assert!(output.status.success());
    let blob = put(&scratch, &repo, &[(Kind::Blob, b"one\n".to_vec())])[0];
    let tree_id = put(
        &scratch,
        &repo,
        &[(Kind::Tree, tree(&[("100644", b"a", blob)]))],
    )[0];
    // A root that comes back exact; a child of it that can't (a merged tag); a merge of
    // the two, the exact one first.
    let root = put(
        &scratch,
        &repo,
        &[(Kind::Commit, commit(tree_id, None, PEOPLE, "", "root\n"))],
    )[0];
    let side = put(
        &scratch,
        &repo,
        &[(
            Kind::Commit,
            commit(tree_id, Some(root), PEOPLE, MERGETAG, "side\n"),
        )],
    )[0];
    let merge = format!("tree {tree_id}\nparent {root}\nparent {side}\n{PEOPLE}\nmerge\n");
    let merge = put(&scratch, &repo, &[(Kind::Commit, merge.into_bytes())])[0];
    // A tag whose tagger has no space before its email: the stream writes the closest line
    // it carries, never none.
    let tag = format!(
        "object {root}\ntype commit\ntag v1\ntagger T Agger<t@example.com> 1600000000 +0000\n\na tag\n"
    );
    let tag = put(&scratch, &repo, &[(Kind::Tag, tag.into_bytes())])[0];
    let updates = format!("create refs/heads/main {merge}\ncreate refs/tags/v1 {tag}\n");
    scratch.ok_in(&repo, &["update-ref", "--stdin"], updates.as_bytes());
    scratch.ok_in(&repo, &["symbolic-ref", "HEAD", "refs/heads/main"], b"");

    let api = imported(&repo, Config::default()).await;
    let export = everything_as_in(&api, &repo).await;
    let (stream, report, each) = stream_of(&api, &export).await;
    let of = |id: Oid| each.iter().find(|c| c.original == Some(id)).unwrap();
    assert_eq!(of(root).reason, None);
    assert_eq!(of(side).reason, Some(Reason::Header(b"mergetag".to_vec())));
    // The merge differs because of its second parent: that is its reason.
    assert_eq!(of(merge).reason, Some(Reason::Parent(of(side).changeset)));

    assert_eq!(report.tags.len(), 1);
    // Such a line makes the tag irregular; it is written all the same, with that tagger.
    assert_eq!(report.tags[0].reason, Some(TagReason::Irregular));
    let taggers: Vec<&[u8]> = stream
        .split(|&b| b == b'\n')
        .filter(|line| line.starts_with(b"tagger "))
        .collect();
    assert_eq!(
        taggers,
        [b"tagger T Agger <t@example.com> 1600000000 +0000".as_slice()]
    );
    let target = scratch.path("target.git");
    fast_import(&scratch, &target, &stream);
    check_law(&scratch, &target, &report, &each);
}
