//! The law of the import, against git itself, on a real disk.
//!
//! Histories are drawn from seeds and made by git (see the support's `maker`): merges,
//! several roots, executable files, links, submodules, names beyond ASCII, signed commits,
//! commits with an `encoding`, a commit of many files now and then; and branches, `HEAD` on
//! one of them, tags lightweight and annotated, a tag of a tag, a tag without a tagger,
//! signed tags, tags of a blob and of a tree, names that are no names of Urd's.
//!
//! Each is imported through the reader over git into a repository of `urd-local` that
//! defers durability, its barrier given to the import, and then, for every commit: the map
//! gives a changeset, the commit written back from it is the commit, and git's tree id of
//! it is the commit's tree; every reference named is a ref or a tag at the changeset of
//! the commit it comes to, every annotated tag keeps its bytes, and a tag of a blob or a
//! tree is reported, not made. The repository is then closed, opened again, and imported
//! again: nothing is imported twice.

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

use crate::imports;
use crate::support;

use urd_engine::Engine;
use urd_env::RealEnv;
use urd_git::oid::Kind;
use urd_import::config::Config;
use urd_import::git::GitRepository;
use urd_import::names::{Unnamed, propose};
use urd_import::pipeline::{Import, RefOutcome, TagOutcome, TagRefused, import};
use urd_import::source::Repository as _;
use urd_local::{Local, Options};

use imports::{check_law, source};
use support::Scratch;
use support::maker::{Seen, make, references};

/// How many histories are drawn.
const SEEDS: u64 = 5;

/// Imports `repo` into the repository of `urd-local` at `dir`, made if it is not there.
async fn import_into(
    dir: &std::path::Path,
    repo: &std::path::Path,
    readers: usize,
) -> urd_import::pipeline::Report {
    let env = RealEnv::new();
    let local = match Local::open(env.clone(), dir, Options::default().with_defer(true)).await {
        Ok(local) => local,
        Err(_) => Local::init(env.clone(), dir, Options::default().with_defer(true))
            .await
            .unwrap(),
    };
    let (api, _) = Engine::init(env.clone(), local.clone(), local.meta().clone())
        .await
        .unwrap();
    let git = GitRepository::open(repo).unwrap();
    let proposal = propose(&git.references().unwrap(), &git.head().unwrap());
    let barrier = {
        let local = local.clone();
        move || {
            let local = local.clone();
            async move { local.barrier().await }
        }
    };
    let report = import(
        &env,
        git,
        &api,
        barrier,
        Import::new(source(), Config::default())
            .with_proposal(&proposal)
            .with_readers(readers)
            .with_batch(4),
    )
    .await
    .unwrap_or_else(|error| panic!("{error}"));
    local.close().await.unwrap();
    report
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_commit_and_reference_comes_over_and_is_proved_by_its_ids() {
    let mut seen = Seen::default();
    for seed in 0..SEEDS {
        let Some(scratch) = Scratch::new() else {
            return;
        };
        let (repo, commits) = make(&scratch, seed, &mut seen);
        references(&scratch, &repo, &commits, seed, &mut seen);
        let dir = scratch.path("urd");
        let report = import_into(&dir, &repo, 1 + usize::try_from(seed).unwrap() % 3).await;
        assert_eq!(report.commits.imported, report.commits.walked);
        assert_eq!(report.commits.verified, report.commits.walked);

        // The law, read from the repository opened again.
        let env = RealEnv::new();
        let local = Local::open(env.clone(), &dir, Options::default())
            .await
            .unwrap();
        let (api, _) = Engine::init(env, local.clone(), local.meta().clone())
            .await
            .unwrap();
        let git = GitRepository::open(&repo).unwrap();
        let proposal = propose(&git.references().unwrap(), &git.head().unwrap());
        let walked: Vec<_> = git
            .commits(
                &proposal
                    .refs
                    .iter()
                    .chain(&proposal.tags)
                    .map(|named| named.reference.target)
                    .collect::<Vec<_>>(),
                &[],
            )
            .unwrap()
            .map(|commit| commit.unwrap().id)
            .collect();
        assert_eq!(walked.len() as u64, report.commits.walked);
        check_law(&git, &api, &source(), &proposal, &walked).await;
        local.close().await.unwrap();
        for skipped in &proposal.skipped {
            assert!(
                matches!(skipped.why, Unnamed::Invalid(_) | Unnamed::Taken { .. }),
                "{skipped:?}"
            );
        }
        for done in &report.refs {
            assert!(matches!(done.outcome, RefOutcome::Made { .. }), "{done:?}");
        }
        for done in &report.tags {
            assert!(
                matches!(
                    done.outcome,
                    TagOutcome::Made { .. }
                        | TagOutcome::Refused(TagRefused::NotACommit {
                            kind: Kind::Blob | Kind::Tree
                        })
                ),
                "{done:?}"
            );
        }

        // Imported again: nothing is imported twice, everything is there.
        let again = import_into(&dir, &repo, 2).await;
        assert_eq!(again.commits.imported, 0);
        assert_eq!(again.commits.skipped, report.commits.walked);
        for done in &again.refs {
            assert!(matches!(done.outcome, RefOutcome::There { .. }), "{done:?}");
        }
    }
    // Every case happened at least once.
    let counts = [
        seen.merges,
        seen.roots,
        seen.executables,
        seen.links,
        seen.gitlinks_added,
        seen.encodings,
        seen.signed,
        seen.branches,
        seen.lightweight_tags,
        seen.annotated_tags,
        seen.tags_of_tags,
        seen.tags_without_tagger,
        seen.signed_tags,
        seen.tags_of_blobs_or_trees,
        seen.unnamed,
    ];
    assert!(counts.iter().all(|&n| n > 0), "a case never met: {seen:?}");
}
