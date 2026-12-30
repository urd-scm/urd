//! The check of an import again: each commit the source maps, among those git's references
//! reach, has the changeset whose git tree is the commit's tree; a map entry made wrong is
//! found and named; a sample is drawn from a seed, the same commits for the same seed,
//! spread over the whole history.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

mod imports;
mod support;

use std::collections::BTreeSet;

use urd_engine::{RepoApi as _, SourceName};
use urd_env::RealEnv;
use urd_git::commit::Commit;
use urd_git::oid::{Kind, Oid};
use urd_import::config::Config;
use urd_import::memory::MemoryRepository;
use urd_import::pipeline::{Import, import};
use urd_import::source::{ObjectReader as _, Repository as _};
use urd_import::verify::{Checked, Sample, Verify, VerifyError, verify};
use urd_types::id::ChangesetId;

use imports::{
    MemoryApi, commit_bytes, in_memory, memory_api, memory_history, proposal, source, source_id,
};

/// Imports `repo` into a new repository in memory, as the proposal names its references.
async fn imported(repo: &MemoryRepository) -> MemoryApi {
    let api = memory_api().await;
    let proposal = proposal(repo);
    import(
        &RealEnv::new(),
        repo.clone(),
        &api,
        in_memory(),
        Import::new(source(), Config::default())
            .with_proposal(&proposal)
            .with_batch(16),
    )
    .await
    .unwrap();
    api
}

/// Verifies the map of `api` against `repo` as `how` says; gives the answer and each commit
/// checked.
async fn checked(
    repo: &MemoryRepository,
    api: &MemoryApi,
    how: &Verify,
) -> (urd_import::verify::Verified, Vec<Checked>) {
    let mut seen = Vec::new();
    let verified = verify(&RealEnv::new(), repo.clone(), api, how, |check| {
        seen.push(check.clone());
    })
    .await
    .unwrap_or_else(|error| panic!("{error}"));
    (verified, seen)
}

/// The tree `commit` names.
fn tree_of(repo: &MemoryRepository, commit: Oid) -> Oid {
    let bytes = repo
        .reader()
        .unwrap()
        .read(commit, u64::MAX)
        .unwrap()
        .unwrap()
        .bytes
        .unwrap();
    Commit::parse(&bytes).unwrap().tree().unwrap()
}

/// Every commit git's references of `repo` reach, parents first.
fn reachable(repo: &MemoryRepository) -> Vec<Oid> {
    let reach: Vec<Oid> = repo
        .references()
        .unwrap()
        .iter()
        .map(|reference| reference.target)
        .collect();
    repo.commits(&reach, &[])
        .unwrap()
        .map(|commit| commit.unwrap().id)
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_import_verifies_whole() {
    for seed in 0..4 {
        let history = memory_history(seed, 60);
        let api = imported(&history.repo).await;
        let (verified, seen) = checked(&history.repo, &api, &Verify::new(source())).await;
        let walked = reachable(&history.repo);
        let mapped = api
            .mapped_ids(
                &source(),
                &walked.iter().map(|&id| source_id(id)).collect::<Vec<_>>(),
            )
            .await
            .unwrap();
        let expected: Vec<(Oid, ChangesetId)> = walked
            .iter()
            .zip(&mapped)
            .filter_map(|(&commit, changeset)| Some((commit, (*changeset)?)))
            .collect();
        assert!(expected.len() >= 10, "{expected:?}");
        assert_eq!(verified.walked, walked.len() as u64);
        assert_eq!(verified.mapped, expected.len() as u64);
        assert_eq!(verified.checked, expected.len() as u64);
        assert_eq!(verified.mismatches, 0);
        assert_eq!(verified.sample, None);
        let checked: BTreeSet<(Oid, ChangesetId)> = seen
            .iter()
            .map(|check| (check.commit, check.changeset))
            .collect();
        assert_eq!(checked.len(), seen.len(), "each mapped commit once");
        assert_eq!(checked, expected.into_iter().collect());
        for check in &seen {
            assert!(check.is_match(), "{check:?}");
            assert_eq!(check.tree, tree_of(&history.repo, check.commit));
            assert_eq!(check.found, Ok(check.tree));
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wrong_entry_of_the_map_is_found_and_named() {
    let history = memory_history(5, 40);
    let api = imported(&history.repo).await;
    let mut repo = history.repo.clone();
    // A commit added in git on top of `main`, with a tree of its own, mapped by hand to
    // the changeset of its parent: an entry the import would never write.
    let main = repo
        .references()
        .unwrap()
        .into_iter()
        .find(|reference| reference.name == b"refs/heads/main")
        .unwrap()
        .target;
    let blob = repo.insert(Kind::Blob, b"new\n".to_vec()).unwrap();
    let mut tree = b"100644 new\0".to_vec();
    tree.extend_from_slice(blob.as_bytes());
    let tree = repo.insert(Kind::Tree, tree).unwrap();
    let added = repo
        .insert(
            Kind::Commit,
            commit_bytes(tree, &[main], 2_000_000, "added"),
        )
        .unwrap();
    repo.set_reference("refs/heads/main", added);
    let parent = api.mapped_ids(&source(), &[source_id(main)]).await.unwrap()[0].unwrap();
    api.map_ids(&source(), vec![(source_id(added), parent)])
        .await
        .unwrap();

    let (verified, seen) = checked(&repo, &api, &Verify::new(source())).await;
    assert_eq!(verified.mismatches, 1);
    let wrong: Vec<&Checked> = seen.iter().filter(|check| !check.is_match()).collect();
    assert_eq!(wrong.len(), 1);
    let wrong = wrong[0];
    assert_eq!(wrong.commit, added);
    assert_eq!(wrong.changeset, parent);
    assert_eq!(wrong.tree, tree);
    assert_eq!(wrong.found, Ok(tree_of(&repo, main)));
    assert_eq!(verified.checked, verified.mapped);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sample_is_drawn_from_its_seed_over_the_whole_history() {
    let history = memory_history(6, 120);
    let api = imported(&history.repo).await;
    let (all, every) = checked(&history.repo, &api, &Verify::new(source())).await;
    let order: Vec<Oid> = every.iter().map(|check| check.commit).collect();
    let sampled = |seed: u64, size: u64| {
        let (repo, api, order, all) = (&history.repo, &api, &order, &all);
        async move {
            let how = Verify::new(source()).with_sample(Sample { size, seed });
            let (verified, seen) = checked(repo, api, &how).await;
            assert_eq!(verified.mapped, all.mapped);
            assert_eq!(verified.checked, size.min(all.mapped));
            assert_eq!(verified.sample, Some(Sample { size, seed }));
            assert_eq!(verified.mismatches, 0);
            let commits: Vec<Oid> = seen.iter().map(|check| check.commit).collect();
            // In the walk's order, each once.
            let positions: Vec<usize> = commits
                .iter()
                .map(|commit| order.iter().position(|c| c == commit).unwrap())
                .collect();
            assert!(
                positions.windows(2).all(|pair| pair[0] < pair[1]),
                "{positions:?}"
            );
            positions
        }
    };
    // The same seed, the same commits.
    for seed in [0, 1, 0xdead_beef] {
        assert_eq!(sampled(seed, 10).await, sampled(seed, 10).await);
    }
    // Another seed, other commits; over a few seeds, every part of the history is drawn.
    let mut drawn = BTreeSet::new();
    let mut distinct = BTreeSet::new();
    for seed in 0..12 {
        let positions = sampled(seed, 10).await;
        drawn.extend(positions.iter().map(|&at| at * 4 / order.len()));
        distinct.insert(positions);
    }
    assert!(distinct.len() > 6, "{distinct:?}");
    assert_eq!(drawn, BTreeSet::from([0, 1, 2, 3]), "a quarter never drawn");
    // A sample larger than the map checks it all.
    let positions = sampled(3, all.mapped + 5).await;
    assert_eq!(positions, (0..order.len()).collect::<Vec<_>>());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_source_never_declared_is_refused() {
    let history = memory_history(7, 10);
    let api = imported(&history.repo).await;
    let other = SourceName::new("other").unwrap();
    let error = verify(
        &RealEnv::new(),
        history.repo.clone(),
        &api,
        &Verify::new(other.clone()),
        |_| {},
    )
    .await
    .unwrap_err();
    assert!(
        matches!(&error, VerifyError::Undeclared(source) if *source == other),
        "{error:?}"
    );
}
