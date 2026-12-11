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

mod exports;
mod imports;
mod support;

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use urd_git::oid::{Kind, Oid, oid};
use urd_git::tree::{Entry, write};
use urd_import::config::Config;
use urd_import::convert::Role;
use urd_import::export::{Reason, TagReason, Uncarried};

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
        updates.push_str(&format!("create {name} {id}\n"));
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
