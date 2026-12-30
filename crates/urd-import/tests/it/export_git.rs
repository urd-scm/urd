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
//! - Entries Urd can't hold whose contents it holds at another path, in a changeset not
//!   written; past the first thousand that can't be written, those counted, not listed.
//! - A target that has part of the history: given only what it lacks; one that borrows the
//!   objects of another: asked for them.
//! - Below a commit the target has at another id: the commits and tags that name it differ,
//!   each saying why, a commit kept whole written as git writes one.
//! - Packs of a bounded number of objects.
//! - Files and directories changed a little at each commit: written as deltas of the version
//!   written before at the same path, in chains of a bounded depth.
//! - A tree that is not the tree the repository gives stops the export before git is given
//!   anything; a path that is no repository, or can't be looked at, and a program of git
//!   that is not there, are refused.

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
use crate::imports;
use crate::support;

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::path::Path;

use urd_derive::{ContentInfo, Derived as _, GitTree, KeptValue, info_key, mapping_key};
use urd_engine::{Engine, RefName, RepoApi, SourceName};
use urd_env::RealEnv;
use urd_git::commit::Commit;
use urd_git::oid::{Kind, Oid, oid};
use urd_git::tag::Tag as GitTag;
use urd_git::tree::{Entry, write};
use urd_import::config::Config;
use urd_import::convert;
use urd_import::export::exact::{GitTarget, MAX_MISSING, Objects, PackWritten, to_git};
use urd_import::export::{CommitReport, Commits, ExportError, Reason, TagReason};
use urd_meta::MemMeta;
use urd_store::{MemObjects, ObjectBackend as _};
use urd_types::changeset::{Changeset, FileChange, FileChanges, FileKind, Person, Timestamp};
use urd_types::object::ObjectType;
use urd_types::path::RepoPath;

use exports::made::made_in_urd;
use exports::{
    MAX_DEPTH, PackEntry, by_hand, check_exact, check_packs, everything_as_in, fsck_strict,
    imported, objects_of, pack_dir, pack_entries, references_of, stream_of, to_git_of,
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
        // The git ids of directories with nothing kept below them are kept, a bounded number.
        assert!(
            (1..=1 << 16).contains(&report.held.trees),
            "{:?}",
            report.held
        );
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
    assert_eq!(report.missing_count, 2, "each counted once");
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

/// A history of two changesets made in Urd, with a file in `secret` in each, its contents
/// put in the namespace of each path; in a repository with the region `secret` over that
/// folder if `region`. Gives the head, at the ref `main`.
async fn with_a_secret_folder(api: &imports::MemoryApi, region: bool) {
    use urd_engine::{RefRules, Region};
    use urd_store::RegionId;

    if region {
        let secret = Region::new(
            RegionId::new("secret").unwrap(),
            RepoPath::new("secret").unwrap(),
        );
        api.set_region(&secret).await.unwrap();
    }
    let regions = api.regions().await.unwrap();
    let mut parents = Vec::new();
    for round in 0..2_u8 {
        let files = [
            ("README", format!("read me {round}\n")),
            ("secret/key.txt", format!("the key {round}\n")),
            // The same bytes in public and in the region: one copy in each namespace.
            ("secret/same.txt", "the same\n".to_owned()),
            ("src/same.txt", "the same\n".to_owned()),
        ];
        let mut changes = BTreeMap::new();
        for (file, bytes) in files {
            let path = RepoPath::new(file).unwrap();
            let ns = regions.namespace_of(&path);
            let put = api
                .put_contents_in(&ns, vec![bytes.clone().into_bytes()])
                .await
                .unwrap();
            changes.insert(
                path,
                FileChange::Change {
                    content: put[0],
                    size: bytes.len() as u64,
                    kind: FileKind::Regular,
                    copy_from: None,
                },
            );
        }
        let mut changeset = Changeset::new(
            Person {
                name: "Ada".to_owned(),
                email: "ada@example.com".to_owned(),
            },
            Timestamp {
                millis: 1_767_225_600_000 + i64::from(round),
                offset_minutes: 0,
            },
        );
        changeset.parents.clone_from(&parents);
        changeset.message = format!("round {round}\n");
        changeset.file_changes = FileChanges::Inline(changes);
        let (bytes, id) = exports::made::encoded(&changeset);
        assert_eq!(api.put_changesets(vec![bytes]).await.unwrap(), [id]);
        parents = vec![id];
    }
    api.make_ref(
        &RefName::new("main").unwrap(),
        parents[0],
        RefRules::default(),
    )
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_repository_with_a_region_exports_the_ids_of_one_without_when_the_region_is_read() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    let plain = imports::memory_api().await;
    with_a_secret_folder(&plain, false).await;
    let export = urd_import::export::Export::everything(&plain)
        .await
        .unwrap();
    let (expected, _) =
        to_git_of(&plain, &export, &GitTarget::new(scratch.path("plain.git"))).await;

    let with_region = imports::memory_api().await;
    with_a_secret_folder(&with_region, true).await;
    let export = urd_import::export::Export::everything(&with_region)
        .await
        .unwrap();
    // Read in the public namespace alone, the region's contents are missing.
    let target = GitTarget::new(scratch.path("public.git"));
    let refused = to_git(&RealEnv::new(), &with_region, &export, &target, |_| {}).await;
    assert!(
        matches!(&refused, Err(ExportError::Damaged { what, .. }) if what.contains("secret/key.txt")),
        "{refused:?}"
    );
    // Read in the region too, every id is the one the plain repository gives.
    let secret = urd_store::RegionId::new("secret").unwrap();
    let target = GitTarget::new(scratch.path("target.git")).with_regions([secret]);
    let (report, _) = to_git_of(&with_region, &export, &target).await;
    assert_eq!(report.refs, expected.refs);
    assert_eq!(report.written, expected.written);
    assert!(fsck_strict(&scratch, &scratch.path("target.git")));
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
                    ..urd_engine::RefRules::default()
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

/// A history made by hand in a new repository `name`: `count` commits on `main`, each
/// changing one line of the file `src/f` of 300 lines, beside files that never change. Gives
/// the repository and each version of `src/f`.
fn a_line_at_a_time(
    scratch: &Scratch,
    name: &str,
    count: usize,
) -> (std::path::PathBuf, Vec<Vec<u8>>) {
    let repo = init(scratch, name);
    let still = put(
        scratch,
        &repo,
        &[(Kind::Blob, b"never changes\n".repeat(40))],
    )[0];
    let mut lines: Vec<String> = (0..300)
        .map(|n| format!("line {n} of the file f\n"))
        .collect();
    let (mut versions, mut parent) = (Vec::new(), None);
    for n in 0..count {
        lines[n * 7 % 300] = format!("line {n}, changed at commit {n}\n");
        let bytes = lines.concat().into_bytes();
        let blob = put(scratch, &repo, &[(Kind::Blob, bytes.clone())])[0];
        versions.push(bytes);
        let names = ["a", "b", "c", "d", "e", "g", "h"];
        let mut entries: Vec<(&str, &[u8], Oid)> = names
            .iter()
            .map(|name| ("100644", name.as_bytes(), still))
            .collect();
        entries.insert(5, ("100644", b"f", blob));
        let src = put(scratch, &repo, &[(Kind::Tree, tree(&entries))])[0];
        let root = put(
            scratch,
            &repo,
            &[(
                Kind::Tree,
                tree(&[("100644", b"README", still), ("40000", b"src", src)]),
            )],
        )[0];
        let mut commit = format!("tree {root}\n");
        if let Some(parent) = parent {
            writeln!(commit, "parent {parent}").unwrap();
        }
        write!(commit, "{PEOPLE}\ncommit {n}\n").unwrap();
        parent = Some(put(scratch, &repo, &[(Kind::Commit, commit.into_bytes())])[0]);
    }
    set_references(scratch, &repo, &[("refs/heads/main", parent.unwrap())]);
    (repo, versions)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_changes_a_little_is_written_as_deltas_of_bounded_depth() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    let count = 2 * MAX_DEPTH as usize + 20;
    let (repo, versions) = a_line_at_a_time(&scratch, "lines.git", count);
    let api = imported(&repo, Config::default()).await;
    let export = everything_as_in(&api, &repo).await;
    let target = scratch.path("target.git");
    let (report, each) = to_git_of(&api, &export, &GitTarget::new(&target)).await;
    // Every object at its id, each delta of an object of its kind before it, at most
    // `MAX_DEPTH` deep.
    check_exact(&scratch, &repo, &target, &report, &each);
    let packs: Vec<_> = pack_dir(&target)
        .into_iter()
        .filter(|path| path.extension() == Some(OsStr::new("pack")))
        .collect();
    let entries = pack_entries(&scratch, &target, &packs[0]);
    let versions_of_f: BTreeSet<Oid> = versions
        .iter()
        .map(|bytes| oid(Kind::Blob, bytes).unwrap())
        .collect();
    let (whole, deltas): (Vec<&PackEntry>, Vec<&PackEntry>) = entries
        .iter()
        .filter(|entry| versions_of_f.contains(&entry.id))
        .partition(|entry| entry.delta.is_none());
    // Each version of `f` a delta of the one before it, but one in every `MAX_DEPTH + 1`.
    assert_eq!(
        whole.len(),
        count.div_ceil(MAX_DEPTH as usize + 1),
        "{whole:?}"
    );
    assert_eq!(deltas.len(), count - whole.len());
    assert!(
        deltas
            .iter()
            .any(|entry| entry.delta.unwrap().0 == MAX_DEPTH)
    );
    // The trees too, `src` and the root.
    let trees = entries
        .iter()
        .filter(|entry| entry.kind == Kind::Tree && entry.delta.is_some())
        .count();
    assert!(
        trees >= 2 * (count - 2 * whole.len()),
        "{trees} trees are deltas"
    );
    // So the pack is far smaller than the versions of `f` alone.
    let all: usize = versions.iter().map(Vec::len).sum();
    let pack = std::fs::metadata(&packs[0]).unwrap().len();
    assert!(pack < (all / 10) as u64, "a pack of {pack} bytes");
}

/// The people of a commit kept whole, its committer before its author.
const SWAPPED: &str = "committer C O Mitter <c@example.com> 1500000100 -0230\nauthor A U Thor <a@example.com> 1500000000 +0100\n";

/// What [`diamond`] made.
struct Diamond {
    repo: std::path::PathBuf,
    /// The blobs `one`, `two`, `three`.
    blobs: Vec<Oid>,
    /// The trees of `a`; `a` and `b`; `a` and `c`; `a`, `b` and `c`.
    trees: Vec<Oid>,
    first: Oid,
    second: Oid,
    topic: Oid,
    rewritten: Oid,
    merge: Oid,
    after: Oid,
    both: Oid,
}

/// A history made by hand in a new repository `name`: `first`; `second` and `topic` after
/// it; `rewritten`, which is `topic` with another message, and which no reference names;
/// `merge`, of `topic` into `second`; `after`, a commit after `topic` kept whole, its
/// committer before its author, on `after`; `both`, the merge of `after` into `merge`, on
/// `main`; an annotated tag `v1` and a lightweight tag `light`, both of `merge`.
fn diamond(scratch: &Scratch, name: &str) -> Diamond {
    let repo = init(scratch, name);
    let blobs = put(
        scratch,
        &repo,
        &[
            (Kind::Blob, b"one\n".to_vec()),
            (Kind::Blob, b"two\n".to_vec()),
            (Kind::Blob, b"three\n".to_vec()),
        ],
    );
    let (one, two, three) = (blobs[0], blobs[1], blobs[2]);
    let trees = put(
        scratch,
        &repo,
        &[
            (Kind::Tree, tree(&[("100644", b"a", one)])),
            (
                Kind::Tree,
                tree(&[("100644", b"a", one), ("100644", b"b", two)]),
            ),
            (
                Kind::Tree,
                tree(&[("100644", b"a", one), ("100644", b"c", three)]),
            ),
            (
                Kind::Tree,
                tree(&[
                    ("100644", b"a", one),
                    ("100644", b"b", two),
                    ("100644", b"c", three),
                ]),
            ),
        ],
    );
    let commit = |tree: Oid, parents: &[Oid], people: &str, message: &str| {
        let mut bytes = format!("tree {tree}\n");
        for parent in parents {
            writeln!(bytes, "parent {parent}").unwrap();
        }
        write!(bytes, "{people}\n{message}").unwrap();
        put(scratch, &repo, &[(Kind::Commit, bytes.into_bytes())])[0]
    };
    let first = commit(trees[0], &[], PEOPLE, "first\n");
    let second = commit(trees[1], &[first], PEOPLE, "second\n");
    let topic = commit(trees[2], &[first], PEOPLE, "topic\n");
    let rewritten = commit(trees[2], &[first], PEOPLE, "topic, rewritten\n");
    let merge = commit(trees[3], &[second, topic], PEOPLE, "merge\n");
    let after = commit(trees[2], &[topic], SWAPPED, "after\n");
    let both = commit(trees[3], &[merge, after], PEOPLE, "both\n");
    let v1 = put(
        scratch,
        &repo,
        &[(
            Kind::Tag,
            format!(
                "object {merge}\ntype commit\ntag v1\n\
                 tagger T Agger <t@example.com> 1300000000 +0000\n\na tag\n"
            )
            .into_bytes(),
        )],
    )[0];
    set_references(
        scratch,
        &repo,
        &[
            ("refs/heads/main", both),
            ("refs/heads/after", after),
            ("refs/tags/v1", v1),
            ("refs/tags/light", merge),
        ],
    );
    Diamond {
        repo,
        blobs,
        trees,
        first,
        second,
        topic,
        rewritten,
        merge,
        after,
        both,
    }
}

/// The changeset `api` imported the commit `commit` of git as.
async fn changeset_of<A: RepoApi>(api: &A, commit: Oid) -> urd_types::id::ChangesetId {
    api.mapped_ids(&imports::source(), &[imports::source_id(commit)])
        .await
        .unwrap()[0]
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[allow(
    clippy::too_many_lines,
    reason = "the commits, then the tags, then the target as a whole"
)]
async fn below_a_commit_the_target_has_at_another_id_what_names_it_differs_and_says_why() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    let d = diamond(&scratch, "diamond.git");
    let api = imported(&d.repo, Config::default()).await;
    let (first, topic) = (
        changeset_of(&api, d.first).await,
        changeset_of(&api, d.topic).await,
    );
    // The target holds `first`, and `rewritten` where the source holds `topic`: as after a
    // rewrite of it.
    let target = init(&scratch, "target.git");
    let held: Vec<(Kind, Vec<u8>)> = [
        (Kind::Blob, d.blobs[0]),
        (Kind::Blob, d.blobs[2]),
        (Kind::Tree, d.trees[0]),
        (Kind::Tree, d.trees[2]),
        (Kind::Commit, d.first),
        (Kind::Commit, d.rewritten),
    ]
    .into_iter()
    .map(|(kind, id)| (kind, scratch.cat(&d.repo, kind, id)))
    .collect();
    scratch.write_objects(&target, &held);
    set_references(&scratch, &target, &[("refs/heads/topic", d.rewritten)]);
    let before = objects_of(&scratch, &target);
    let export = everything_as_in(&api, &d.repo)
        .await
        .with_has(first, d.first)
        .with_has(topic, d.rewritten);
    let (report, each) = to_git_of(&api, &export, &GitTarget::new(&target)).await;

    // `second` is as it was; the merge and `after` name the rewritten commit, and say so;
    // `both`, whose parents both differ, names the first.
    let by_original: BTreeMap<Oid, &CommitReport> = each
        .iter()
        .map(|commit| (commit.original.unwrap(), commit))
        .collect();
    assert_eq!(by_original.len(), 4, "{each:?}");
    assert!(by_original[&d.second].is_exact(), "{each:?}");
    assert_eq!(by_original[&d.second].reason, None);
    let merge_changeset = changeset_of(&api, d.merge).await;
    for (commit, parent) in [
        (d.merge, topic),
        (d.after, topic),
        (d.both, merge_changeset),
    ] {
        assert_ne!(by_original[&commit].id, commit);
        assert_eq!(
            by_original[&commit].reason,
            Some(Reason::Parent(parent)),
            "{commit}"
        );
    }
    assert_eq!(
        report.commits,
        Commits {
            exported: 4,
            exact: 1,
            differ: 3,
            made: 0
        }
    );
    let (merge, after, both) = (
        by_original[&d.merge].id,
        by_original[&d.after].id,
        by_original[&d.both].id,
    );
    let parents = |id: Oid| {
        Commit::parse(&scratch.cat(&target, Kind::Commit, id))
            .unwrap()
            .parents()
            .to_vec()
    };
    assert_eq!(parents(merge), vec![d.second, d.rewritten]);
    assert_eq!(parents(both), vec![merge, after]);
    // Kept whole naming `topic`, `after` is written as git writes a commit.
    assert_eq!(parents(after), vec![d.rewritten]);
    let bytes = scratch.cat(&target, Kind::Commit, after);
    assert!(
        bytes.starts_with(
            format!("tree {}\nparent {}\nauthor ", d.trees[2], d.rewritten).as_bytes()
        ),
        "{}",
        bytes.escape_ascii()
    );

    // The tags of the merge differ for its sake, and name it as written.
    assert_eq!(report.tags.len(), 2);
    for tag in &report.tags {
        assert_eq!(tag.reason, Some(TagReason::Commit), "{tag:?}");
        assert!(!tag.is_exact(), "{tag:?}");
        let named = if tag.annotated {
            GitTag::parse(&scratch.cat(&target, Kind::Tag, tag.id))
                .unwrap()
                .object()
                .unwrap()
        } else {
            tag.id
        };
        assert_eq!(named, merge, "{tag:?}");
    }
    let references = references_of(&scratch, &target);
    assert_eq!(references[b"refs/heads/main".as_slice()], both);
    assert_eq!(references[b"refs/heads/after".as_slice()], after);
    assert_eq!(references[b"refs/heads/topic".as_slice()], d.rewritten);

    // Nothing the target had is written again, and its history is whole.
    for pack in check_packs(&scratch, &target, &[]) {
        for (id, _) in pack {
            assert!(!before.contains_key(&id), "{id} was there already");
        }
    }
    assert!(fsck_strict(&scratch, &target), "git fsck --strict");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_target_that_borrows_the_objects_of_another_is_asked_for_them() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    let d = diamond(&scratch, "diamond.git");
    let api = imported(&d.repo, Config::default()).await;
    // The target holds no object of its own: it borrows those of the source, named with `/`
    // on every system, as git reads it.
    let target = init(&scratch, "target.git");
    let borrowed = d.repo.join("objects").to_str().unwrap().replace('\\', "/");
    std::fs::write(
        target.join("objects/info/alternates"),
        format!("{borrowed}\n"),
    )
    .unwrap();
    let export = everything_as_in(&api, &d.repo).await;
    let (report, each) = to_git_of(&api, &export, &GitTarget::new(&target)).await;
    assert!(each.iter().all(CommitReport::is_exact), "{each:?}");
    assert_eq!(report.written, Objects::default(), "{report:?}");
    assert_eq!(
        report.found,
        Objects {
            commits: 6,
            trees: 4,
            blobs: 3,
            tags: 1
        }
    );
    assert_eq!(report.packs, Vec::<PackWritten>::new());
    let references = references_of(&scratch, &target);
    assert_eq!(references[b"refs/heads/main".as_slice()], d.both);
    assert_eq!(references[b"refs/heads/after".as_slice()], d.after);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_entry_urd_cant_hold_is_written_from_contents_it_holds_elsewhere() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    let repo = init(&scratch, "elsewhere.git");
    let blobs = put(
        &scratch,
        &repo,
        &[
            (Kind::Blob, b"one\n".to_vec()),
            (Kind::Blob, b"held at another path\n".to_vec()),
        ],
    );
    let trees = put(
        &scratch,
        &repo,
        &[
            (Kind::Tree, tree(&[("100644", b"x.txt", blobs[1])])),
            (
                Kind::Tree,
                tree(&[
                    ("100644", b"ok", blobs[0]),
                    ("100755", b"\xff.sh", blobs[1]),
                ]),
            ),
        ],
    );
    let commits = put(
        &scratch,
        &repo,
        &[
            (
                Kind::Commit,
                format!("tree {}\n{PEOPLE}\nthe contents\n", trees[0]).into_bytes(),
            ),
            (
                Kind::Commit,
                format!("tree {}\n{PEOPLE}\na name Urd can't hold\n", trees[1]).into_bytes(),
            ),
        ],
    );
    set_references(
        &scratch,
        &repo,
        &[
            ("refs/heads/other", commits[0]),
            ("refs/heads/main", commits[1]),
        ],
    );
    let api = imported(&repo, Config::keep_going()).await;
    // Only `main`: Urd holds the contents of `\xff.sh` from `other`, which is not written.
    let export = urd_import::export::Export::new().with_ref(RefName::new("main").unwrap());
    let target = scratch.path("target.git");
    let (report, each) = to_git_of(&api, &export, &GitTarget::new(&target)).await;
    assert!(report.missing.is_empty(), "{:?}", report.missing);
    assert_eq!(report.missing_count, 0);
    assert_eq!(each.len(), 1);
    assert_eq!(each[0].original, Some(commits[1]));
    check_exact(&scratch, &repo, &target, &report, &each);
    assert!(objects_of(&scratch, &target).contains_key(&blobs[1]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn past_the_first_thousand_objects_that_could_not_be_written_are_counted_not_listed() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    let repo = init(&scratch, "many.git");
    let count = MAX_MISSING + 1;
    let contents: Vec<(Kind, Vec<u8>)> = (0..count)
        .map(|n| (Kind::Blob, format!("held nowhere else {n}\n").into_bytes()))
        .collect();
    let blobs = put(&scratch, &repo, &contents);
    // Each at a name that is not UTF-8, in git's order.
    let names: Vec<Vec<u8>> = (0..count)
        .map(|n| [b"\xff".as_slice(), format!("{n:05}").as_bytes()].concat())
        .collect();
    let entries: Vec<(&str, &[u8], Oid)> = names
        .iter()
        .zip(&blobs)
        .map(|(name, id)| ("100644", name.as_slice(), *id))
        .collect();
    let root = put(&scratch, &repo, &[(Kind::Tree, tree(&entries))])[0];
    let commit = put(
        &scratch,
        &repo,
        &[(
            Kind::Commit,
            format!("tree {root}\n{PEOPLE}\nmany names Urd can't hold\n").into_bytes(),
        )],
    )[0];
    set_references(&scratch, &repo, &[("refs/heads/main", commit)]);
    let api = imported(&repo, Config::keep_going()).await;
    let export = everything_as_in(&api, &repo).await;
    let target = scratch.path("target.git");
    let (report, each) = to_git_of(&api, &export, &GitTarget::new(&target)).await;
    assert_eq!(report.missing_count, count as u64);
    assert_eq!(report.missing.len(), MAX_MISSING);
    let listed: BTreeSet<Oid> = report.missing.iter().map(|missing| missing.id).collect();
    assert_eq!(listed.len(), MAX_MISSING, "each listed once");
    assert!(listed.is_subset(&blobs.iter().copied().collect()));
    // The commit and its tree are written, at their ids, and none of the objects.
    assert_eq!(each.len(), 1);
    assert!(each[0].is_exact(), "{each:?}");
    let held = objects_of(&scratch, &target);
    assert_eq!(
        held.keys().copied().collect::<BTreeSet<Oid>>(),
        [commit, root].into_iter().collect()
    );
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
        Err(error @ ExportError::Git(urd_import::error::Error::NotARepository { .. })) => {
            // What git said is the error's source.
            let source = std::error::Error::source(&error)
                .and_then(|source| source.downcast_ref::<urd_import::error::Error>());
            assert!(
                matches!(
                    source,
                    Some(urd_import::error::Error::NotARepository { .. })
                ),
                "{error:?}"
            );
        }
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
    // A path that can't be looked at is not taken for one where nothing is: no repository is
    // made there.
    #[cfg(unix)]
    {
        let below = file.join("target.git");
        match to_git(&env, &api, &export, &GitTarget::new(&below), |_| {}).await {
            Err(ExportError::File { path, error }) => {
                assert_eq!(path, below);
                assert_eq!(error.kind(), std::io::ErrorKind::NotADirectory);
            }
            Err(error) => panic!("{error}"),
            Ok(report) => panic!("{report:?}"),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_program_of_git_that_is_not_there_is_said_and_nothing_is_made() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    let api = imports::memory_api().await;
    made_in_urd(&api, 1).await;
    let export = urd_import::export::Export::everything(&api).await.unwrap();
    let env = RealEnv::new();
    let program = scratch.path("no-git-here");
    let target = scratch.path("target.git");
    let given = GitTarget::new(&target).with_program(&program);
    match to_git(&env, &api, &export, &given, |_| {}).await {
        Err(ExportError::Git(urd_import::error::Error::GitNotFound { program: named })) => {
            assert_eq!(named, program.as_os_str());
        }
        Err(error) => panic!("{error}"),
        Ok(report) => panic!("{report:?}"),
    }
    assert!(!target.exists());
}
