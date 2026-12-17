//! The exact export: a history imported from git, written back to a repository of git as
//! git's own objects, comes back whole, every commit, tree, blob and tag at the id it had,
//! and every branch and tag where it was.
//!
//! - Histories drawn from seeds and made by git (see the support's `maker`), with commits
//!   made by hand on top: merges, several roots, links, executables, submodules, signed
//!   commits, merged tags, encodings, tags of every kind.
//! - What the stream can't carry, made by hand: modes written otherwise (`100664`), headers
//!   it has no command for (`mergetag`, `change-id`), an empty directory, a mode git does not
//!   know, a name `git fast-import` refuses, a commit kept whole, a tag of a tag, a tag that
//!   holds another name, a tag with no message.
//! - Entries Urd can't hold: written when the store has their object, said when it has not.
//! - Changesets made in Urd: the commit `git_commit` makes of each, the ids the stream gives.
//! - A target that has part of the history: given only what it lacks.
//! - Packs of a bounded number of objects.
//! - A tree that is not the tree the repository gives stops the export before git is given
//!   anything.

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

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::path::Path;

use urd_derive::{ContentInfo, Derived as _, GitTree, KeptValue, info_key, mapping_key};
use urd_engine::{Engine, RefName, RepoApi, SourceName};
use urd_env::RealEnv;
use urd_git::oid::{Kind, Oid, oid};
use urd_git::tree::{Entry, write};
use urd_import::config::Config;
use urd_import::convert;
use urd_import::export::ExportError;
use urd_import::export::exact::{GitTarget, Objects, PackWritten, to_git};
use urd_meta::MemMeta;
use urd_store::{MemObjects, ObjectBackend as _};
use urd_types::changeset::{Changeset, FileChange, FileChanges, FileKind, Person, Timestamp};
use urd_types::object::ObjectType;
use urd_types::path::RepoPath;

use exports::made::made_in_urd;
use exports::{
    by_hand, check_exact, check_packs, everything_as_in, fsck_strict, imported, objects_of,
    pack_dir, references_of, stream_of, to_git_of,
};
use support::Scratch;
use support::maker::{Seen, make, references};

/// How many histories are drawn.
const SEEDS: u64 = 5;

/// A new bare repository `name` in `scratch`.
fn init(scratch: &Scratch, name: &str) -> std::path::PathBuf {
    let repo = scratch.path(name);
    let output = scratch
        .git()
        .args(["init", "-q", "--bare"])
        .arg(&repo)
        .output()
        .unwrap();
    assert!(output.status.success(), "git init: {output:?}");
    repo
}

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

/// Sets the references `updates`, whole names and ids, in `repo`, and `HEAD` on `main`.
fn set_references(scratch: &Scratch, repo: &Path, updates: &[(&str, Oid)]) {
    let mut lines = String::new();
    for (name, id) in updates {
        writeln!(lines, "create {name} {id}").unwrap();
    }
    scratch.ok_in(repo, &["update-ref", "--stdin"], lines.as_bytes());
    scratch.ok_in(repo, &["symbolic-ref", "HEAD", "refs/heads/main"], b"");
}

/// The usual people.
const PEOPLE: &str = "author A U Thor <a@example.com> 1500000000 +0100\ncommitter C O Mitter <c@example.com> 1500000100 -0230\n";

/// A signature, as a header.
const SIGNATURE: &str = "gpgsig -----BEGIN PGP SIGNATURE-----\n \n iQEzBAABCAAdFiEE\n =abcd\n -----END PGP SIGNATURE-----\n";

/// A merged tag, as a header.
const MERGETAG: &str = "mergetag object 0123456789abcdef0123456789abcdef01234567\n type commit\n tag v1\n tagger A U Thor <a@example.com> 1600000000 +0000\n \n a tag\n";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_object_and_reference_comes_back_at_its_id() {
    let mut seen = Seen::default();
    let mut sharded = 0;
    for seed in 0..SEEDS {
        let Some(scratch) = Scratch::new() else {
            return;
        };
        let (repo, commits) = make(&scratch, seed, &mut seen);
        by_hand(&scratch, &repo, *commits.last().unwrap());
        references(&scratch, &repo, &commits, seed, &mut seen);
        let api = imported(&repo, Config::default()).await;
        let export = everything_as_in(&api, &repo).await;
        let target = scratch.path("target.git");
        let (report, each) = to_git_of(&api, &export, &GitTarget::new(&target)).await;
        assert!(report.created, "the target is made");
        assert!(report.missing.is_empty(), "{:?}", report.missing);
        assert!(
            fsck_strict(&scratch, &repo),
            "the history drawn is one git takes"
        );
        check_exact(&scratch, &repo, &target, &report, &each);
        for commit in &each {
            let changeset = api.changesets(&[commit.changeset]).await.unwrap()[0]
                .clone()
                .unwrap();
            sharded += usize::from(matches!(changeset.file_changes, FileChanges::Sharded(_)));
        }
        eprintln!(
            "seed {seed}: {:?}, written {:?}, {} refs, {} tags",
            report.commits,
            report.written,
            report.refs.len(),
            report.tags.len()
        );
    }
    let counts = [
        seen.merges,
        seen.roots,
        seen.executables,
        seen.links,
        seen.gitlinks_added,
        seen.gitlinks_moved,
        seen.encodings,
        seen.signed,
        sharded,
        seen.annotated_tags,
        seen.lightweight_tags,
        seen.tags_of_tags,
        seen.tags_without_tagger,
        seen.signed_tags,
    ];
    assert!(counts.iter().all(|&n| n > 0), "a case never met: {seen:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[allow(clippy::too_many_lines, reason = "one case after another, in order")]
async fn what_the_stream_cant_carry_comes_back_exact() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    let repo = init(&scratch, "unusual.git");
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
    let link = Oid::from_sha1([7; 20]);
    let inner = put(
        &scratch,
        &repo,
        &[(
            Kind::Tree,
            tree(&[("160000", b"sub", link), ("100664", b"x", two)]),
        )],
    )[0];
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
                    ("40000", b"inner", inner),
                ]),
            ),
            (
                Kind::Tree,
                tree(&[
                    ("100644", b"a", one),
                    ("100644", b"b", three),
                    ("170000", b"odd", two),
                    ("040000", b"zero", inner),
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
    let swapped = "committer C O Mitter <c@example.com> 1500000100 -0230\nauthor A U Thor <a@example.com> 1500000000 +0100\n";
    let no_space = "author A U Thor<a@example.com> 1500000000 +0100\ncommitter C O Mitter <c@example.com> 1500000100 -0230\n";
    let late_encoding = format!("{SIGNATURE}encoding ISO-8859-1\n");
    let cases: Vec<(Oid, &str, String, &[u8])> = vec![
        (trees[0], PEOPLE, String::new(), b"a mode of 664\n"),
        (trees[1], PEOPLE, String::new(), b"canonical again\n"),
        (trees[1], PEOPLE, MERGETAG.to_owned(), b"a merged tag\n"),
        (
            trees[1],
            PEOPLE,
            "change-id 1234\n".to_owned(),
            b"a change id\n",
        ),
        (trees[2], PEOPLE, String::new(), b"an empty directory\n"),
        (
            trees[3],
            PEOPLE,
            String::new(),
            b"modes git does not write\n",
        ),
        (trees[4], PEOPLE, String::new(), b"a name git refuses\n"),
        (trees[1], no_space, String::new(), b"no space\n"),
        (trees[1], PEOPLE, late_encoding, b"caf\xe9\n"),
        (trees[1], swapped, String::new(), b"swapped\n"),
        (trees[1], PEOPLE, SIGNATURE.to_owned(), b"signed\n"),
        (trees[1], PEOPLE, String::new(), b""),
    ];
    let mut parent: Option<Oid> = None;
    let mut made = Vec::new();
    for (tree, people, headers, message) in &cases {
        let parent_line = parent.map_or_else(String::new, |p| format!("parent {p}\n"));
        let mut bytes = format!("tree {tree}\n{parent_line}{people}{headers}\n").into_bytes();
        bytes.extend_from_slice(message);
        let id = put(&scratch, &repo, &[(Kind::Commit, bytes)])[0];
        made.push(id);
        parent = Some(id);
    }
    let last = parent.unwrap();
    let tag = |object: Oid, kind: Kind, name: &str, tagger: bool, message: bool| {
        let mut bytes = format!("object {object}\ntype {}\ntag {name}\n", kind.name());
        if tagger {
            bytes.push_str("tagger T Agger <t@example.com> 1300000000 +0000\n");
        }
        if message {
            bytes.push_str("\na tag\n");
        }
        bytes.into_bytes()
    };
    let tags = put(
        &scratch,
        &repo,
        &[
            (
                Kind::Tag,
                tag(made[1], Kind::Commit, "other-name", true, true),
            ),
            (Kind::Tag, tag(made[1], Kind::Commit, "inner", true, true)),
            (
                Kind::Tag,
                tag(made[2], Kind::Commit, "no-message", true, false),
            ),
            (Kind::Tag, tag(last, Kind::Commit, "of-last", true, true)),
            (Kind::Tag, tag(made[4], Kind::Commit, "old", false, true)),
        ],
    );
    let outer = put(
        &scratch,
        &repo,
        &[(Kind::Tag, tag(tags[1], Kind::Tag, "outer", true, true))],
    )[0];
    let outermost = put(
        &scratch,
        &repo,
        &[(Kind::Tag, tag(outer, Kind::Tag, "outermost", true, true))],
    )[0];
    set_references(
        &scratch,
        &repo,
        &[
            ("refs/heads/main", last),
            ("refs/heads/side", made[5]),
            ("refs/tags/named", tags[0]),
            ("refs/tags/outer", outermost),
            ("refs/tags/no-message", tags[2]),
            ("refs/tags/of-last", tags[3]),
            ("refs/tags/old", tags[4]),
            ("refs/tags/light", made[3]),
        ],
    );

    let api = imported(&repo, Config::default()).await;
    let export = everything_as_in(&api, &repo).await;
    // The stream gives back few of these.
    let (_, stream_report, _) = stream_of(&api, &export).await;
    assert!(stream_report.commits.differ > 0);
    let target = scratch.path("target.git");
    let (report, each) = to_git_of(&api, &export, &GitTarget::new(&target)).await;
    assert_eq!(each.len(), cases.len());
    for (commit, id) in each.iter().zip(&made) {
        assert_eq!(commit.original, Some(*id));
    }
    assert_eq!(report.tags.len(), 6);
    assert!(report.missing.is_empty(), "{:?}", report.missing);
    check_exact(&scratch, &repo, &target, &report, &each);
    // Every tag in the chain of a tag of a tag is there, each at its id.
    let objects = objects_of(&scratch, &target);
    for id in [tags[1], outer, outermost, inner, empty] {
        assert!(objects.contains_key(&id), "{id}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[allow(
    clippy::too_many_lines,
    reason = "one target that lacks the objects, then one that has them"
)]
async fn entries_urd_cant_hold_are_written_when_urd_has_them_and_said_when_not() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    let repo = init(&scratch, "names.git");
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
    let inner = tree(&[("100644", b"x", blobs[1])]);
    let inner_id = put(&scratch, &repo, &[(Kind::Tree, inner.clone())])[0];
    // A file at a name that is not UTF-8 whose bytes Urd holds at another path, one whose
    // bytes it holds nowhere, a directory of such a name, an empty one.
    let root = put(
        &scratch,
        &repo,
        &[(
            Kind::Tree,
            tree(&[
                ("100644", b"ok", blobs[0]),
                ("40000", b"\xfd-empty", blobs[3]),
                ("40000", b"\xfe-dir", inner_id),
                ("100755", b"\xff.sh", blobs[0]),
                ("100644", b"\xff.txt", blobs[2]),
            ]),
        )],
    )[0];
    let first = put(
        &scratch,
        &repo,
        &[(
            Kind::Commit,
            format!("tree {root}\n{PEOPLE}\nnames Urd can't hold\n").into_bytes(),
        )],
    )[0];
    let second = put(
        &scratch,
        &repo,
        &[(
            Kind::Commit,
            format!("tree {root}\nparent {first}\n{PEOPLE}\nthe same tree\n").into_bytes(),
        )],
    )[0];
    set_references(&scratch, &repo, &[("refs/heads/main", second)]);
    let api = imported(&repo, Config::keep_going()).await;
    let export = everything_as_in(&api, &repo).await;

    // To a target that has nothing: what Urd never had is said, once.
    let target = scratch.path("target.git");
    let (report, each) = to_git_of(&api, &export, &GitTarget::new(&target)).await;
    let missing: BTreeSet<(Vec<u8>, String, Oid)> = report
        .missing
        .iter()
        .map(|missing| (missing.path.clone(), missing.mode.clone(), missing.id))
        .collect();
    let expected: BTreeSet<(Vec<u8>, String, Oid)> = [
        (b"\xfe-dir".to_vec(), "40000".to_owned(), inner_id),
        (b"\xff.txt".to_vec(), "100644".to_owned(), blobs[2]),
    ]
    .into_iter()
    .collect();
    assert_eq!(missing, expected);
    assert_eq!(report.missing.len(), 2, "each said once");
    assert!(
        report
            .missing
            .iter()
            .all(|m| m.changeset == each[0].changeset)
    );
    check_exact(&scratch, &repo, &target, &report, &each);
    assert!(!fsck_strict(&scratch, &target), "the target lacks them");

    // To a target that has them: nothing is missing, and git finds nothing wrong.
    let having = init(&scratch, "having.git");
    scratch.write_objects(
        &having,
        &[
            (Kind::Blob, b"two\n".to_vec()),
            (Kind::Blob, b"three\n".to_vec()),
            (Kind::Tree, inner),
        ],
    );
    let before = objects_of(&scratch, &having);
    let (report, each) = to_git_of(&api, &export, &GitTarget::new(&having)).await;
    assert!(!report.created);
    assert!(report.missing.is_empty(), "{:?}", report.missing);
    // The directory and the file Urd never had; not the empty tree, which is not asked.
    assert_eq!(report.found.trees + report.found.blobs, 2);
    for commit in &each {
        assert_eq!(commit.original, Some(commit.id));
    }
    let after = objects_of(&scratch, &having);
    for pack in check_packs(&scratch, &having, &[]) {
        for (id, _) in pack {
            assert!(!before.contains_key(&id), "{id} was there already");
        }
    }
    // Git says that it has the empty tree, which it makes of nothing, and `git fsck` wants
    // it held: it is written.
    assert_eq!(
        (
            report.written.commits,
            report.written.trees,
            report.written.blobs
        ),
        (2, 2, 1),
        "{report:?}"
    );
    assert_eq!(
        after.len() as u64,
        before.len() as u64 + report.written.total(),
        "{after:?}"
    );
    assert!(fsck_strict(&scratch, &having) || !fsck_strict(&scratch, &repo));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn changesets_made_in_urd_are_the_commits_git_commit_makes() {
    for seed in 0..4 {
        let Some(scratch) = Scratch::new() else {
            return;
        };
        let api = imports::memory_api().await;
        let made = made_in_urd(&api, seed).await;
        let export = urd_import::export::Export::everything(&api).await.unwrap();
        let target = scratch.path("target.git");
        let (report, each) = to_git_of(&api, &export, &GitTarget::new(&target)).await;
        assert_eq!(report.commits.made, report.commits.exported);
        assert!(fsck_strict(&scratch, &target), "git finds nothing wrong");
        check_packs(&scratch, &target, &[]);
        // The stream gives the same ids.
        let (_, stream_report, stream_each) = stream_of(&api, &export).await;
        let ids: BTreeMap<_, _> = each.iter().map(|c| (c.changeset, c.id)).collect();
        let stream_ids: BTreeMap<_, _> = stream_each.iter().map(|c| (c.changeset, c.id)).collect();
        assert_eq!(ids, stream_ids, "the ids the stream gives");
        assert_eq!(report.refs, stream_report.refs);
        assert_eq!(report.tags, stream_report.tags);
        // Each commit is the one `git_commit` makes of its changeset, where it makes one.
        let by_id: BTreeMap<_, _> = made.iter().cloned().collect();
        for commit in &each {
            let changeset = &by_id[&commit.changeset];
            let tree = api.git_tree(commit.changeset).await.unwrap().unwrap();
            let parents: Vec<Oid> = changeset.parents.iter().map(|p| ids[p]).collect();
            let bytes = scratch.cat(&target, Kind::Commit, commit.id);
            if let Ok(expected) = convert::git_commit(changeset, tree, &parents) {
                assert_eq!(bytes, expected, "the commit of {}", commit.changeset);
            }
        }
        let refs = references_of(&scratch, &target);
        assert_eq!(refs.len(), report.refs.len() + report.tags.len());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_target_that_has_part_is_given_only_what_it_lacks() {
    let mut seen = Seen::default();
    for seed in 0..3 {
        let Some(scratch) = Scratch::new() else {
            return;
        };
        let (repo, commits) = make(&scratch, 100 + seed, &mut seen);
        references(&scratch, &repo, &commits, seed, &mut seen);
        let api = imported(&repo, Config::default()).await;
        let whole = everything_as_in(&api, &repo).await;
        let all = scratch.path("all.git");
        let (report, _) = to_git_of(&api, &whole, &GitTarget::new(&all)).await;
        assert!(report.written.commits > 0);

        // A target with an older state of each branch.
        let mut older = urd_import::export::Export::new();
        for (n, out) in whole.refs.iter().enumerate() {
            let head = api.reference(&out.name).await.unwrap().unwrap().head;
            let back = api
                .first_parent_ancestor(head, 2 + n as u64 % 3)
                .await
                .unwrap()
                .unwrap_or(head);
            let name = RefName::new(format!("old/{n}")).unwrap();
            api.make_ref(
                &name,
                back,
                urd_engine::RefRules {
                    moves: urd_engine::Moves::Anywhere,
                },
            )
            .await
            .unwrap();
            older = older.with_ref(name);
        }
        let target = scratch.path("target.git");
        to_git_of(&api, &older, &GitTarget::new(&target)).await;
        let before = objects_of(&scratch, &target);
        let packs_before = pack_dir(&target);

        // The rest: the changesets the target's refs hold are found by the map of the
        // import, and nothing it has is written again.
        let source = SourceName::new("git").unwrap();
        let rest = GitTarget::new(&target).with_source(source.clone());
        let (report, each) = to_git_of(&api, &whole, &rest).await;
        for commit in &each {
            assert_eq!(commit.original, Some(commit.id));
            assert!(!before.contains_key(&commit.id), "{commit:?} written again");
        }
        // The empty tree is written by each export that names it: git says it has it,
        // which it makes of nothing.
        let empty = oid(Kind::Tree, b"").unwrap();
        for pack in pack_dir(&target) {
            if packs_before.contains(&pack) || pack.extension() != Some(OsStr::new("pack")) {
                continue;
            }
            for (id, _) in exports::pack_objects(&scratch, &target, &pack) {
                assert!(
                    !before.contains_key(&id) || id == empty,
                    "{id} written again"
                );
            }
        }
        check_packs(&scratch, &target, &[empty]);
        assert_eq!(objects_of(&scratch, &target), objects_of(&scratch, &all));
        let mut target_refs = references_of(&scratch, &target);
        target_refs.retain(|name, _| !name.starts_with(b"refs/heads/old/"));
        assert_eq!(target_refs, references_of(&scratch, &all));
        assert_eq!(
            report.written.commits + report.found.commits,
            report.commits.exported
        );

        // Once more: nothing is written.
        let (again, _) = to_git_of(&api, &whole, &rest).await;
        assert_eq!(again.written, Objects::default(), "{again:?}");
        assert_eq!(again.packs, Vec::<PackWritten>::new());
        assert_eq!(objects_of(&scratch, &target), objects_of(&scratch, &all));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn packs_of_a_bounded_number_of_objects_hold_each_object_once() {
    let mut seen = Seen::default();
    for seed in 0..2 {
        let Some(scratch) = Scratch::new() else {
            return;
        };
        let (repo, commits) = make(&scratch, 200 + seed, &mut seen);
        references(&scratch, &repo, &commits, seed, &mut seen);
        let api = imported(&repo, Config::default()).await;
        let export = everything_as_in(&api, &repo).await;
        let target = scratch.path("target.git");
        let (report, each) =
            to_git_of(&api, &export, &GitTarget::new(&target).with_pack_limit(20)).await;
        assert!(report.packs.len() > 2, "{:?}", report.packs);
        check_exact(&scratch, &repo, &target, &report, &each);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tree_that_is_not_the_repository_s_stops_the_export_before_git_has_anything() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    let objects = MemObjects::new();
    let api = Engine::init(RealEnv::new(), objects.clone(), MemMeta::new())
        .await
        .unwrap()
        .0;
    let made = made_in_urd(&api, 3).await;
    let export = urd_import::export::Export::everything(&api).await.unwrap();
    // The repository gives another tree for one changeset, as a store that lies would.
    let (lied, _) = made[made.len() / 2];
    let lie = Oid::from_sha1([9; 20]);
    let value = GitTree {
        id: Ok(lie),
        kept: KeptValue::Nothing,
    };
    objects
        .set_record(mapping_key::<GitTree>(lied), value.to_bytes())
        .await
        .unwrap();
    assert_eq!(api.git_tree(lied).await.unwrap(), Ok(lie));
    let target = init(&scratch, "target.git");
    let env = RealEnv::new();
    let mut each = Vec::new();
    let result = to_git(&env, &api, &export, &GitTarget::new(&target), |commit| {
        each.push(commit.clone());
    })
    .await;
    match result {
        Err(ExportError::TreeDiffers {
            changeset,
            expected,
            written,
        }) => {
            assert_eq!(changeset, lied);
            assert_eq!(expected, lie);
            assert_ne!(written, lie);
            let message = result_message(changeset, expected, written);
            assert!(message.contains(&lied.to_string()), "{message}");
        }
        Err(error) => panic!("{error}"),
        Ok(report) => panic!("{report:?}"),
    }
    // Git was given nothing: no pack, nothing left behind, no reference.
    assert_eq!(pack_dir(&target), Vec::<std::path::PathBuf>::new());
    assert!(objects_of(&scratch, &target).is_empty());
    assert!(references_of(&scratch, &target).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn contents_that_are_not_their_git_blob_stop_the_export_before_git_has_anything() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    let objects = MemObjects::new();
    let api = Engine::init(RealEnv::new(), objects.clone(), MemMeta::new())
        .await
        .unwrap()
        .0;
    // The info of a content says another git blob id than its bytes': git's tree of the
    // changeset, made from the info, names that id, and the tree written agrees with it.
    let bytes = b"what the info does not say\n".to_vec();
    let (content, info) = ContentInfo::of(&bytes);
    let lie = Oid::from_sha1([5; 20]);
    objects
        .set_record(
            info_key(content),
            ContentInfo {
                size: info.size,
                git: Some(lie),
            }
            .to_bytes(),
        )
        .await
        .unwrap();
    objects
        .put(ObjectType::Content, content.hash(), bytes.clone())
        .await
        .unwrap();
    let mut changeset = Changeset::new(
        Person {
            name: "A U Thor".to_owned(),
            email: "a@example.com".to_owned(),
        },
        Timestamp {
            millis: 1_500_000_000_000,
            offset_minutes: 0,
        },
    );
    changeset.file_changes = FileChanges::Inline(
        [(
            RepoPath::new("a.txt").unwrap(),
            FileChange::Change {
                content,
                size: info.size,
                kind: FileKind::Regular,
                copy_from: None,
            },
        )]
        .into(),
    );
    let (encoded, id) = exports::made::encoded(&changeset);
    api.put_changesets(vec![encoded]).await.unwrap();
    api.make_ref(
        &RefName::new("main").unwrap(),
        id,
        urd_engine::RefRules::default(),
    )
    .await
    .unwrap();
    let export = urd_import::export::Export::everything(&api).await.unwrap();
    let target = init(&scratch, "target.git");
    let env = RealEnv::new();
    match to_git(&env, &api, &export, &GitTarget::new(&target), |_| {}).await {
        Err(ExportError::Damaged { changeset, what }) => {
            assert_eq!(changeset, id);
            assert!(what.contains(&lie.to_string()), "{what}");
        }
        Err(error) => panic!("{error}"),
        Ok(report) => panic!("{report:?}"),
    }
    assert_eq!(pack_dir(&target), Vec::<std::path::PathBuf>::new());
    assert!(objects_of(&scratch, &target).is_empty());
}

/// The message of the error of a tree written as `written`, where the repository gives
/// `expected`, for `changeset`.
fn result_message(changeset: urd_types::id::ChangesetId, expected: Oid, written: Oid) -> String {
    ExportError::TreeDiffers {
        changeset,
        expected,
        written,
    }
    .to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_path_that_is_not_a_repository_of_git_is_refused() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    let api = imports::memory_api().await;
    made_in_urd(&api, 1).await;
    let export = urd_import::export::Export::everything(&api).await.unwrap();
    let env = RealEnv::new();
    let dir = scratch.path("plain");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("file"), b"x").unwrap();
    match to_git(&env, &api, &export, &GitTarget::new(&dir), |_| {}).await {
        Err(ExportError::Git(urd_import::error::Error::NotARepository { .. })) => {}
        Err(error) => panic!("{error}"),
        Ok(report) => panic!("{report:?}"),
    }
    assert_eq!(std::fs::read(dir.join("file")).unwrap(), b"x");
    let file = scratch.path("a-file");
    std::fs::write(&file, b"x").unwrap();
    assert!(
        to_git(&env, &api, &export, &GitTarget::new(&file), |_| {})
            .await
            .is_err()
    );
}
