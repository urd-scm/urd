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

mod exports;
mod imports;
mod support;

use std::collections::BTreeMap;

use urd_engine::{Moves, RefName, RefRules, RepoApi};
use urd_git::oid::Oid;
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
        assert!(!each.is_empty());
        let all = scratch.path("all.git");
        fast_import(&scratch, &all, &stream);
        assert!(!references_of(&scratch, &all).is_empty());
        let ids: BTreeMap<ChangesetId, Oid> = each
            .iter()
            .map(|commit| (commit.changeset, commit.id))
            .collect();

        // A target that has older states: then the rest.
        let older = older(&api, &whole).await;
        let old = mark_older(&api, &older).await;
        let (stream, _, before) = stream_of(&api, &old).await;
        assert!(!before.is_empty());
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
