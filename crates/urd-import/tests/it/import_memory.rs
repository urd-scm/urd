//! The import of histories held in memory into repositories of Urd in memory: the law of
//! the import, the same ids every time, and what is refused or reported.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::imports;
use crate::support;

use std::collections::BTreeSet;

use urd_engine::{Engine, Moves, RefName, RepoApi as _};
use urd_env::RealEnv;
use urd_git::oid::{Kind, Oid, oid};
use urd_git::tree::{self, Entry};
use urd_import::config::Config;
use urd_import::memory::MemoryRepository;
use urd_import::pipeline::{
    BlobProblem, Import, ImportError, Limits, RefChoice, RefOutcome, RefRefused, Report,
    TagOutcome, TagRefused, import,
};
use urd_import::source::{Head, ObjectReader as _, Repository as _};
use urd_meta::{KeyRange, MemMeta, MetaBackend as _};
use urd_store::MemObjects;
use urd_types::changeset::FileKind;
use urd_types::path::RepoPath;

use imports::{
    MemoryApi, check_law, commit_bytes, end_state, in_memory, memory_api, memory_history, proposal,
    reference, source, source_id,
};
use support::model::{Model, put_model};

/// The commits the references of `proposal` reach in `repo`, parents first.
fn reached(repo: &MemoryRepository, proposal: &urd_import::names::Proposal) -> Vec<Oid> {
    let reach: Vec<Oid> = proposal
        .refs
        .iter()
        .chain(&proposal.tags)
        .map(|named| named.reference.target)
        .collect();
    repo.commits(&reach, &[])
        .unwrap()
        .map(|commit| commit.unwrap().id)
        .collect()
}

/// Imports `repo` into `api` as `import` says.
async fn run(
    repo: &MemoryRepository,
    api: &MemoryApi,
    import_: Import,
) -> Result<Report, ImportError> {
    import(&RealEnv::new(), repo.clone(), api, in_memory(), import_).await
}

/// An import of every reference `repo` names.
fn of_all(repo: &MemoryRepository) -> Import {
    Import::new(source(), Config::default()).with_proposal(&proposal(repo))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_history_comes_over_whole_with_its_ids_its_trees_and_its_references() {
    for seed in 0..8 {
        let n = usize::try_from(seed).unwrap();
        let history = memory_history(seed, 30 + 5 * n);
        let proposal = proposal(&history.repo);
        let walked = reached(&history.repo, &proposal);
        let api = memory_api().await;
        let report = run(
            &history.repo,
            &api,
            of_all(&history.repo).with_batch(7).with_readers(1 + n % 3),
        )
        .await
        .unwrap();
        let count = walked.len() as u64;
        assert_eq!(report.commits.walked, count);
        assert_eq!(report.commits.imported, count);
        assert_eq!(report.commits.verified, count);
        assert_eq!(report.commits.skipped, 0);
        assert_eq!(report.batches, count.div_ceil(7));
        assert_eq!(report.not_verifiable, []);
        assert_eq!(report.not_verified, []);
        check_law(&history.repo, &api, &source(), &proposal, &walked).await;
        // Every ref and every tag of a commit made; the tags of a blob and a tree reported.
        let refs: Vec<(&str, &RefOutcome)> = report
            .refs
            .iter()
            .map(|done| (done.name.as_str(), &done.outcome))
            .collect();
        assert_eq!(refs.len(), 2, "{refs:?}");
        assert!(
            refs.iter()
                .all(|(_, outcome)| matches!(outcome, RefOutcome::Made { .. }))
        );
        for done in &report.tags {
            match done.name.as_str() {
                "of-blob" => assert_eq!(
                    done.outcome,
                    TagOutcome::Refused(TagRefused::NotACommit { kind: Kind::Blob })
                ),
                "of-tree" => assert_eq!(
                    done.outcome,
                    TagOutcome::Refused(TagRefused::NotACommit { kind: Kind::Tree })
                ),
                _ => assert!(matches!(done.outcome, TagOutcome::Made { .. }), "{done:?}"),
            }
        }
        assert_eq!(report.tags.len(), 6);
        // Each stage said what it did.
        let stages = report.stages;
        assert_eq!(stages.walk.count, count);
        assert_eq!(stages.put.count, count);
        assert_eq!(stages.verify.count, count);
        assert_eq!(stages.map.count, count);
        assert_eq!(stages.barriers.count, report.batches + 1);
        assert!(stages.read.count >= count, "{stages:?}");
        assert!(
            stages.upload.count > 0 && stages.upload.bytes > 0,
            "{stages:?}"
        );
        assert!(stages.total >= stages.put.time);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_same_history_gives_the_same_ids_however_it_is_read() {
    for seed in 10..14 {
        let history = memory_history(seed, 40);
        let commits = reached(&history.repo, &proposal(&history.repo));
        let mut ends = Vec::new();
        for (readers, batch, limits) in [
            (1, 1000, Limits::default()),
            (4, 3, Limits::default()),
            // So little held that parents are found in the map, blobs looked up again and
            // trees read again.
            (
                2,
                2,
                Limits {
                    commits: 1,
                    blobs: 1,
                    trees: 0,
                },
            ),
        ] {
            let api = memory_api().await;
            run(
                &history.repo,
                &api,
                of_all(&history.repo)
                    .with_readers(readers)
                    .with_batch(batch)
                    .with_limits(limits),
            )
            .await
            .unwrap();
            ends.push(end_state(&api, &source(), &commits).await);
        }
        assert_eq!(ends[0], ends[1]);
        assert_eq!(ends[0], ends[2]);
        assert!(ends[0].map.iter().all(|(_, changeset)| changeset.is_some()));
    }
}

/// Every key and value of `meta`, and what `objects` holds.
async fn everything(meta: &MemMeta, objects: &MemObjects) -> (Vec<(Vec<u8>, Vec<u8>)>, String) {
    let read = meta.scan(KeyRange::all(), usize::MAX).await.unwrap();
    let keys = read
        .value
        .into_iter()
        .map(|(key, entry)| (key, entry.value))
        .collect();
    (keys, format!("{:?}", objects.counts()))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_configuration_is_refused_before_anything_is_written() {
    let history = memory_history(20, 25);
    let (objects, meta) = (MemObjects::new(), MemMeta::new());
    let (api, _) = Engine::init(RealEnv::new(), objects.clone(), meta.clone())
        .await
        .unwrap();
    run(&history.repo, &api, of_all(&history.repo))
        .await
        .unwrap();
    let before = everything(&meta, &objects).await;
    let other = Import::new(source(), Config::keep_going()).with_proposal(&proposal(&history.repo));
    match run(&history.repo, &api, other).await {
        Err(ImportError::Configuration {
            source: named,
            recorded,
        }) => {
            assert_eq!(named, source());
            assert_eq!(recorded, Config::default().hash());
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(everything(&meta, &objects).await, before);
    // Under another name, it is another source with a map of its own: imported again, to
    // the same changesets, as the configuration changes nothing in this history.
    let other_source = urd_engine::SourceName::new("git-2").unwrap();
    let elsewhere = Import::new(other_source.clone(), Config::keep_going())
        .with_proposal(&proposal(&history.repo));
    let report = run(&history.repo, &api, elsewhere).await.unwrap();
    assert_eq!(report.commits.imported, report.commits.walked);
    let commits = reached(&history.repo, &proposal(&history.repo));
    let (first, second) = (
        end_state(&api, &source(), &commits).await,
        end_state(&api, &other_source, &commits).await,
    );
    assert_eq!(first.map, second.map);
    assert!(
        report
            .refs
            .iter()
            .all(|done| matches!(done.outcome, RefOutcome::There { .. }))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_import_run_again_skips_every_commit_and_finds_its_references_there() {
    let history = memory_history(30, 40);
    let api = memory_api().await;
    let first = run(&history.repo, &api, of_all(&history.repo).with_batch(9))
        .await
        .unwrap();
    let again = run(&history.repo, &api, of_all(&history.repo).with_batch(9))
        .await
        .unwrap();
    assert_eq!(again.commits.walked, first.commits.walked);
    assert_eq!(again.commits.skipped, first.commits.walked);
    assert_eq!(again.commits.imported, 0);
    assert_eq!(again.stages.put.count, 0);
    assert_eq!(again.stages.upload.count, 0);
    assert_eq!(again.batches, 0);
    for (first, again) in first.refs.iter().zip(&again.refs) {
        let RefOutcome::Made { at } = first.outcome else {
            panic!("{first:?}")
        };
        assert_eq!(again.outcome, RefOutcome::There { at });
    }
    for (first, again) in first.tags.iter().zip(&again.tags) {
        match &first.outcome {
            TagOutcome::Made { at } => assert_eq!(again.outcome, TagOutcome::There { at: *at }),
            refused => assert_eq!(&again.outcome, refused),
        }
    }
}

/// A line of `count` commits, each writing the file `f` anew; gives the repository and its
/// commits.
fn line(count: usize) -> (MemoryRepository, Vec<Oid>) {
    let mut repo = MemoryRepository::new();
    let mut commits = Vec::new();
    let mut model = Model::default();
    for i in 0..count {
        let blob = repo
            .insert(Kind::Blob, format!("version {i}\n").into_bytes())
            .unwrap();
        model
            .files
            .insert(RepoPath::new("f").unwrap(), (FileKind::Regular, blob));
        let tree = put_model(&mut repo, &model);
        let parents: Vec<Oid> = commits.last().copied().into_iter().collect();
        let id = repo
            .insert(
                Kind::Commit,
                commit_bytes(tree, &parents, 100 + i as u64, &format!("{i}")),
            )
            .unwrap();
        commits.push(id);
    }
    repo.set_reference("refs/heads/main", commits[count - 1]);
    repo.set_head(Head::Symbolic(b"refs/heads/main".to_vec()));
    (repo, commits)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_ref_that_would_move_backward_is_reported_and_stays_unless_it_moves_anywhere() {
    let (mut repo, commits) = line(5);
    repo.set_reference("refs/heads/loose", commits[4]);
    let api = memory_api().await;
    let mut first = of_all(&repo);
    // The caller lets `loose` move anywhere.
    for choice in &mut first.refs {
        if choice.name.as_str() == "loose" {
            choice.moves = Moves::Anywhere;
        }
    }
    let report = run(&repo, &api, first).await.unwrap();
    let mapped = |at: usize| {
        let ids = [source_id(commits[at])];
        let api = &api;
        async move { api.mapped_ids(&source(), &ids).await.unwrap()[0].unwrap() }
    };
    let (head, older) = (mapped(4).await, mapped(1).await);
    assert!(
        report
            .refs
            .iter()
            .all(|done| done.outcome == RefOutcome::Made { at: head })
    );
    // The branches are rewritten at the source, back to an older commit.
    repo.set_reference("refs/heads/main", commits[1]);
    repo.set_reference("refs/heads/loose", commits[1]);
    let mut again = of_all(&repo);
    for choice in &mut again.refs {
        choice.moves = Moves::Anywhere;
    }
    let report = run(&repo, &api, again).await.unwrap();
    for done in &report.refs {
        match done.name.as_str() {
            // Made to move forward only: the import's allowing it now changes nothing.
            "main" => assert_eq!(
                done.outcome,
                RefOutcome::Refused(RefRefused::NotForward { head, to: older })
            ),
            "loose" => assert_eq!(
                done.outcome,
                RefOutcome::Moved {
                    from: head,
                    to: older
                }
            ),
            other => panic!("{other}"),
        }
    }
    let main = api
        .reference(&RefName::new("main").unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(main.head, head, "the ref stays");
    // Back where it is, it stays there.
    repo.set_reference("refs/heads/main", commits[4]);
    let report = run(&repo, &api, of_all(&repo)).await.unwrap();
    let main = report
        .refs
        .iter()
        .find(|done| done.name.as_str() == "main")
        .unwrap();
    assert_eq!(main.outcome, RefOutcome::There { at: head });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_blob_whose_bytes_have_another_id_fails_the_import_naming_the_commit_and_path() {
    let (mut repo, commits) = line(4);
    // The blob of the third commit, given other bytes by the repository.
    let blob = oid(Kind::Blob, b"version 2\n").unwrap();
    repo.insert_under(blob, Kind::Blob, b"not version 2\n".to_vec());
    let api = memory_api().await;
    match run(&repo, &api, of_all(&repo).with_batch(1)).await {
        Err(ImportError::Blob {
            commit,
            path,
            blob: named,
            problem: BlobProblem::Mismatch { found },
        }) => {
            assert_eq!(commit, commits[2]);
            assert_eq!(path.as_str(), "f");
            assert_eq!(named, blob);
            assert_eq!(found, Some(oid(Kind::Blob, b"not version 2\n").unwrap()));
        }
        other => panic!("{other:?}"),
    }
    // It and what follows are not mapped, and no ref is made. (What came before it may be:
    // contents are stored for a group of commits before any of them is converted.)
    let end = end_state(&api, &source(), &commits).await;
    let mapped: Vec<bool> = end.map.iter().map(|(_, at)| at.is_some()).collect();
    assert_eq!(mapped[2..], [false, false]);
    assert_eq!(end.refs, []);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_commit_whose_bytes_have_another_id_fails_the_import() {
    let (mut repo, commits) = line(3);
    // The second commit, given the bytes of another commit with the same tree and parent.
    let bytes = repo
        .reader()
        .unwrap()
        .read_many([commits[1]], u64::MAX)
        .next()
        .unwrap()
        .unwrap()
        .1
        .unwrap()
        .bytes
        .unwrap();
    let mut other = bytes.clone();
    other.extend_from_slice(b"and a line more\n");
    repo.insert_under(commits[1], Kind::Commit, other.clone());
    let api = memory_api().await;
    match run(&repo, &api, of_all(&repo)).await {
        Err(ImportError::Read(urd_import::error::Error::HashMismatch { id, found })) => {
            assert_eq!(id, commits[1]);
            assert_eq!(found, oid(Kind::Commit, &other).unwrap());
        }
        other => panic!("{other:?}"),
    }
    let end = end_state(&api, &source(), &commits).await;
    assert_eq!(end.map[1].1, None, "a commit that lies is not mapped");
    assert_eq!(end.refs, []);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tree_that_does_not_verify_fails_the_import_and_no_ref_is_made() {
    for keep_going in [false, true] {
        let (mut repo, commits) = line(4);
        // The tree of the third commit, given the bytes of another tree.
        let bytes = repo
            .reader()
            .unwrap()
            .read_many([commits[2]], u64::MAX)
            .next()
            .unwrap()
            .unwrap()
            .1
            .unwrap()
            .bytes
            .unwrap();
        let tree = urd_git::commit::Commit::parse(&bytes)
            .unwrap()
            .tree()
            .unwrap();
        let other =
            tree::write(&[
                Entry::new(b"100644", b"g", oid(Kind::Blob, b"version 0\n").unwrap()).unwrap(),
            ]);
        repo.insert_under(tree, Kind::Tree, other.clone());
        let api = memory_api().await;
        let config = if keep_going {
            Config::keep_going()
        } else {
            Config::default()
        };
        let import_ = Import::new(source(), config)
            .with_proposal(&proposal(&repo))
            .with_batch(1);
        let answer = run(&repo, &api, import_).await;
        if keep_going {
            let report = answer.unwrap();
            assert_eq!(report.commits.verified, 3);
            let found: Vec<Oid> = report.not_verified.iter().map(|n| n.commit).collect();
            assert_eq!(found, [commits[2]]);
            assert_eq!(
                report.not_verified[0].found,
                Ok(oid(Kind::Tree, &other).unwrap())
            );
            assert!(matches!(report.refs[0].outcome, RefOutcome::Made { .. }));
            continue;
        }
        match answer {
            Err(ImportError::NotVerified {
                commit,
                tree: named,
                found,
            }) => {
                assert_eq!((commit, named), (commits[2], tree));
                assert_eq!(found, Ok(oid(Kind::Tree, &other).unwrap()));
            }
            other => panic!("{other:?}"),
        }
        let end = end_state(&api, &source(), &commits).await;
        let mapped: Vec<bool> = end.map.iter().map(|(_, at)| at.is_some()).collect();
        assert_eq!(
            mapped,
            [true, true, false, false],
            "a commit not verified is not mapped"
        );
        assert_eq!(end.refs, []);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_name_the_caller_gives_to_a_reference_not_named_is_made() {
    let history = memory_history(40, 20);
    let proposal = proposal(&history.repo);
    let skipped: Vec<&[u8]> = proposal
        .skipped
        .iter()
        .map(|skipped| skipped.reference.name.as_slice())
        .collect();
    assert_eq!(skipped, [b"refs/heads/Upper".as_slice()]);
    let mut import_ = Import::new(source(), Config::default()).with_proposal(&proposal);
    import_.refs.push(RefChoice {
        name: RefName::new("upper").unwrap(),
        reference: reference(&history.repo.references().unwrap(), "refs/heads/Upper"),
        moves: Moves::Forward,
    });
    let api = memory_api().await;
    let report = run(&history.repo, &api, import_).await.unwrap();
    let upper = report
        .refs
        .iter()
        .find(|done| done.name.as_str() == "upper")
        .unwrap();
    assert_eq!(upper.git, b"refs/heads/Upper");
    assert!(matches!(upper.outcome, RefOutcome::Made { .. }));
    let names: BTreeSet<String> = end_state(&api, &source(), &[])
        .await
        .refs
        .into_iter()
        .map(|(name, _, _)| name)
        .collect();
    assert_eq!(names, ["main", "topic", "upper"].map(str::to_owned).into());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_broken_tree_fails_by_default_and_is_reported_not_verifiable_when_kept_going() {
    let mut repo = MemoryRepository::new();
    let blob = repo.insert(Kind::Blob, b"x\n".to_vec()).unwrap();
    // Entries out of git's order: a tree git calls broken.
    let mut broken = Vec::new();
    broken.extend_from_slice(b"100644 b\0");
    broken.extend_from_slice(blob.as_bytes());
    broken.extend_from_slice(b"100644 a\0");
    broken.extend_from_slice(blob.as_bytes());
    let tree = repo.insert(Kind::Tree, broken).unwrap();
    let first = repo
        .insert(Kind::Commit, commit_bytes(tree, &[], 1, "broken"))
        .unwrap();
    let mut model = Model::default();
    model
        .files
        .insert(RepoPath::new("a").unwrap(), (FileKind::Regular, blob));
    let fixed = put_model(&mut repo, &model);
    let second = repo
        .insert(Kind::Commit, commit_bytes(fixed, &[first], 2, "fixed"))
        .unwrap();
    repo.set_reference("refs/heads/main", second);
    let api = memory_api().await;
    match run(&repo, &api, of_all(&repo)).await {
        Err(ImportError::Convert(error)) => assert_eq!(error.commit, first),
        other => panic!("{other:?}"),
    }
    let api = memory_api().await;
    let kept = Import::new(source(), Config::keep_going()).with_proposal(&proposal(&repo));
    let report = run(&repo, &api, kept).await.unwrap();
    assert_eq!(report.not_verifiable.len(), 1);
    assert_eq!(report.not_verifiable[0].commit, first);
    assert_ne!(report.not_verifiable[0].broken, []);
    // The next commit's tree is whole: it verifies.
    assert_eq!(report.commits.verified, 1);
    assert_eq!(report.not_verified, []);
}
