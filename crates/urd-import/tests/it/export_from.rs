//! An export to a target that has part of the history already: given the changesets the
//! target has, each with its commit's id there, it writes nothing of them nor of their
//! ancestors, and the target's import of the rest gives the same ids as a whole export.
//!
//! A parent the target has must have its id given, or follow from one given: below a
//! changeset whose commit has the id it had in git, every commit has the id it had.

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

use std::collections::BTreeMap;

use urd_engine::{Moves, RefName, RefRules, RepoApi};
use urd_git::oid::{Kind, Oid, oid};
use urd_import::config::Config;
use urd_import::export::{Export, ExportError, export};
use urd_types::id::ChangesetId;

use exports::{everything_as_in, fast_import, imported, references_of, stream_of};
use imports::{memory_api, memory_history};
use support::Scratch;
use support::maker::{Seen, make, references};

/// The changesets a few first parents below the heads of the refs of `export`: the older
/// states a target may have.
async fn older<A: RepoApi>(api: &A, export: &Export) -> Vec<ChangesetId> {
    let mut older = Vec::new();
    for (n, out) in export.refs.iter().enumerate() {
        let head = api.reference(&out.name).await.unwrap().unwrap().head;
        if let Some(back) = api
            .first_parent_ancestor(head, 2 + n as u64 % 3)
            .await
            .unwrap()
            && !older.contains(&back)
        {
            older.push(back);
        }
    }
    older
}

/// Makes the refs `old/<n>` at `changesets`.
async fn mark_older<A: RepoApi>(api: &A, changesets: &[ChangesetId]) -> Export {
    let mut export = Export::new();
    for (n, &changeset) in changesets.iter().enumerate() {
        let name = RefName::new(format!("old/{n}")).unwrap();
        api.make_ref(
            &name,
            changeset,
            RefRules {
                moves: Moves::Anywhere,
                ..RefRules::default()
            },
        )
        .await
        .unwrap();
        export = export.with_ref(name);
    }
    export
}

/// The number of commits a stream writes.
fn commits_in(stream: &[u8]) -> usize {
    stream
        .split(|&b| b == b'\n')
        .filter(|line| line.starts_with(b"commit refs/"))
        .count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_rest_of_a_history_gives_the_ids_of_a_whole_export() {
    let mut seen = Seen::default();
    for seed in 0..4 {
        let Some(scratch) = Scratch::new() else {
            return;
        };
        let (repo, commits) = make(&scratch, seed, &mut seen);
        references(&scratch, &repo, &commits, seed, &mut seen);
        let api = imported(&repo, Config::default()).await;
        let whole = everything_as_in(&api, &repo).await;

        // A whole export.
        let (stream, _, each) = stream_of(&api, &whole).await;
        assert_ne!(each.len(), 0);
        let all = scratch.path("all.git");
        fast_import(&scratch, &all, &stream);
        assert_ne!(references_of(&scratch, &all).len(), 0);
        let ids: BTreeMap<ChangesetId, Oid> = each
            .iter()
            .map(|commit| (commit.changeset, commit.id))
            .collect();

        // A target that has older states: then the rest.
        let older = older(&api, &whole).await;
        let old = mark_older(&api, &older).await;
        let (stream, _, before) = stream_of(&api, &old).await;
        assert_ne!(before.len(), 0);
        let target = scratch.path("target.git");
        fast_import(&scratch, &target, &stream);
        let mut rest = whole.clone();
        for commit in &before {
            assert_eq!(commit.id, ids[&commit.changeset], "the same id either way");
            rest = rest.with_has(commit.changeset, commit.id);
        }
        let (stream, report, after) = stream_of(&api, &rest).await;
        assert_eq!(commits_in(&stream), after.len(), "one commit per changeset");
        assert_eq!(report.commits.exported, after.len() as u64);
        for commit in &after {
            assert!(
                !before.iter().any(|had| had.changeset == commit.changeset),
                "{} written again",
                commit.changeset
            );
            assert_eq!(commit.id, ids[&commit.changeset], "the same id either way");
        }
        assert_eq!(before.len() + after.len(), each.len());
        fast_import(&scratch, &target, &stream);
        let mut target_refs = references_of(&scratch, &target);
        target_refs.retain(|name, _| !name.starts_with(b"refs/heads/old/"));
        assert_eq!(target_refs, references_of(&scratch, &all));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_parent_the_target_has_needs_its_id() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    // A history that comes back exact: below a commit at its own id, all are.
    let history = memory_history(7, 40);
    let api = memory_api().await;
    let env = urd_env::RealEnv::new();
    let proposal = imports::proposal(&history.repo);
    urd_import::pipeline::import(
        &env,
        history.repo.clone(),
        &api,
        imports::in_memory(),
        urd_import::pipeline::Import::new(imports::source(), Config::default())
            .with_proposal(&proposal),
    )
    .await
    .unwrap();
    let whole = Export::everything(&api).await.unwrap();
    let (stream, report, each) = stream_of(&api, &whole).await;
    assert_eq!(report.commits.exact, report.commits.exported, "{each:?}");
    let all = scratch.path("all.git");
    fast_import(&scratch, &all, &stream);

    // Only the heads of the older states are given, at their own ids: the parents below
    // them follow.
    let older = older(&api, &whole).await;
    let old = mark_older(&api, &older).await;
    let (stream, _, _) = stream_of(&api, &old).await;
    let target = scratch.path("target.git");
    fast_import(&scratch, &target, &stream);
    let mut rest = whole.clone();
    let mut wrong = whole.clone();
    for &changeset in &older {
        let read = api.changesets(&[changeset]).await.unwrap()[0]
            .clone()
            .unwrap();
        let id = urd_import::convert::git_id(&read).unwrap().unwrap();
        rest = rest.with_has(changeset, id);
        // Given at another id, the parents below can't follow.
        let mut other: [u8; 20] = id.as_bytes().try_into().unwrap();
        other[0] ^= 1;
        wrong = wrong.with_has(changeset, Oid::from_sha1(other));
    }
    let (stream, _, _) = stream_of(&api, &rest).await;
    fast_import(&scratch, &target, &stream);
    let mut target_refs = references_of(&scratch, &target);
    target_refs.retain(|name, _| !name.starts_with(b"refs/heads/old/"));
    assert_eq!(target_refs, references_of(&scratch, &all));

    // A parent below a changeset given at another id is not known.
    let mut nothing = Vec::new();
    match export(&api, &wrong, &mut nothing, |_| {}).await {
        Err(ExportError::Unknown { .. }) => {}
        Ok(_) => {
            // Every parent outside was given itself: then the export is right too. The
            // history drawn has merges of older commits, so this is not expected.
            panic!("no parent followed from the ones given");
        }
        Err(error) => panic!("{error}"),
    }
    assert!(nothing.is_empty(), "nothing is written before the report");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_parent_follows_only_from_a_changeset_given_above_it() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    // root ← a (main); root ← b1 ← b2 (b); b1 ← c (c).
    let repo = scratch.path("lines.git");
    let output = scratch
        .git()
        .args(["init", "-q", "--bare"])
        .arg(&repo)
        .output()
        .unwrap();
    assert!(output.status.success());
    let blob = (Kind::Blob, b"one\n".to_vec());
    let blob_id = oid(blob.0, &blob.1).unwrap();
    let tree =
        urd_git::tree::write(&[urd_git::tree::Entry::new(b"100644", b"f", blob_id).unwrap()]);
    let tree_id = oid(Kind::Tree, &tree).unwrap();
    let people =
        "author A <a@example.com> 1500000000 +0000\ncommitter A <a@example.com> 1500000000 +0000\n";
    let commit = |parent: Option<Oid>, message: &str| {
        let parent = parent.map_or_else(String::new, |p| format!("parent {p}\n"));
        let bytes = format!("tree {tree_id}\n{parent}{people}\n{message}\n").into_bytes();
        (oid(Kind::Commit, &bytes).unwrap(), bytes)
    };
    let (root, root_bytes) = commit(None, "root");
    let (a, a_bytes) = commit(Some(root), "a");
    let (b1, b1_bytes) = commit(Some(root), "b1");
    let (b2, b2_bytes) = commit(Some(b1), "b2");
    let (c, c_bytes) = commit(Some(b1), "c");
    scratch.write_objects(
        &repo,
        &[
            blob,
            (Kind::Tree, tree),
            (Kind::Commit, root_bytes),
            (Kind::Commit, a_bytes),
            (Kind::Commit, b1_bytes),
            (Kind::Commit, b2_bytes),
            (Kind::Commit, c_bytes),
        ],
    );
    let updates =
        format!("create refs/heads/main {a}\ncreate refs/heads/b {b2}\ncreate refs/heads/c {c}\n");
    scratch.ok_in(&repo, &["update-ref", "--stdin"], updates.as_bytes());
    scratch.ok_in(&repo, &["symbolic-ref", "HEAD", "refs/heads/main"], b"");
    let api = imported(&repo, Config::default()).await;
    let head = |name: &'static str| {
        let api = &api;
        async move {
            api.reference(&RefName::new(name).unwrap())
                .await
                .unwrap()
                .unwrap()
                .head
        }
    };
    let (at_a, at_b2) = (head("main").await, head("b").await);
    let only_c = Export::new().with_ref(RefName::new("c").unwrap());

    // `a` is given at its own id, but `b1`, the parent of `c`, is not below it; `b2`, above
    // `b1`, is given at another id. So `b1`'s id is not known.
    let mut other: [u8; 20] = b2.as_bytes().try_into().unwrap();
    other[0] ^= 1;
    let unknown = only_c
        .clone()
        .with_has(at_a, a)
        .with_has(at_b2, Oid::from_sha1(other));
    let mut nothing = Vec::new();
    match export(&api, &unknown, &mut nothing, |_| {}).await {
        Err(ExportError::Unknown { .. }) => {}
        Ok(_) => panic!("the id of `b1` followed from `a`, which is not above it"),
        Err(error) => panic!("{error}"),
    }
    assert_eq!(nothing, b"");

    // `b2` at its own id: `b1` follows.
    let known = only_c.with_has(at_a, a).with_has(at_b2, b2);
    let (stream, report, each) = stream_of(&api, &known).await;
    assert_eq!(each.len(), 1);
    assert_eq!(each[0].id, c);
    assert_eq!(report.commits.exact, 1);
    let from = format!("\nfrom {b1}\n");
    assert!(stream.windows(from.len()).any(|w| w == from.as_bytes()));
}
