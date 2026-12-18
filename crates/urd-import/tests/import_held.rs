//! What an import holds does not grow with the history: a long line of commits, each
//! writing one file of a tree of 64, imported with small limits, holds at most what the
//! limits and the queues allow, as much for 5,000 commits as for 1,000.
//!
//! The line of 100,000 commits the import must hold flat is measured by hand, in release:
//!
//! ```text
//! cargo test --release -p urd-import --test import_held -- --ignored --nocapture
//! ```

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

mod imports;
mod support;

use urd_env::RealEnv;
use urd_git::oid::{Kind, Oid};
use urd_import::config::Config;
use urd_import::memory::MemoryRepository;
use urd_import::pipeline::{Held, Import, Limits, import};
use urd_import::source::Head;
use urd_types::changeset::FileKind;
use urd_types::path::RepoPath;

use imports::{commit_bytes, in_memory, memory_api, proposal};
use support::model::{Model, put_model};

/// The limits of the imports here.
const LIMITS: Limits = Limits {
    commits: 256,
    blobs: 256,
    trees: 256 << 10,
};

/// The commits of a batch here.
const BATCH: usize = 100;

/// The readers here.
const READERS: usize = 2;

/// A line of `count` commits, each writing anew one file of 64 in 8 directories.
fn line(count: usize) -> MemoryRepository {
    let mut repo = MemoryRepository::new();
    let mut model = Model::default();
    let mut last = None;
    for i in 0..count {
        let blob = repo
            .insert(Kind::Blob, format!("version {i}\n").into_bytes())
            .unwrap();
        let path = RepoPath::new(format!("d{}/f{}", i % 8, i % 64)).unwrap();
        model.files.insert(path, (FileKind::Regular, blob));
        let tree = put_model(&mut repo, &model);
        let parents: Vec<Oid> = last.into_iter().collect();
        let id = repo
            .insert(
                Kind::Commit,
                commit_bytes(tree, &parents, 1_000 + i as u64, &format!("{i}")),
            )
            .unwrap();
        last = Some(id);
    }
    repo.set_reference("refs/heads/main", last.unwrap());
    repo.set_head(Head::Symbolic(b"refs/heads/main".to_vec()));
    repo
}

/// The longest an import here may take: one that waits for itself, its stages each waiting
/// for another, fails rather than hangs.
const DEADLINE: std::time::Duration = std::time::Duration::from_mins(15);

/// Imports a line of `count` commits; gives what was held at most.
async fn held(count: usize) -> Held {
    let repo = line(count);
    let api = memory_api().await;
    let env = RealEnv::new();
    let imported = import(
        &env,
        repo.clone(),
        &api,
        in_memory(),
        Import::new(imports::source(), Config::default())
            .with_proposal(&proposal(&repo))
            .with_batch(BATCH)
            .with_readers(READERS)
            .with_limits(LIMITS),
    );
    let report = tokio::time::timeout(DEADLINE, imported)
        .await
        .unwrap_or_else(|_| panic!("an import of {count} commits stuck for {DEADLINE:?}"))
        .unwrap();
    assert_eq!(report.commits.imported, count as u64);
    assert_eq!(report.commits.verified, count as u64);
    report.held
}

/// Checks that `held` is within what the limits and the queues allow, whatever the length
/// of the history.
fn check(held: &Held) {
    // Four batches not mapped yet at most, and the most used beyond them: the batch whose
    // barrier runs, the one being put meanwhile, the one waiting, and the one converted.
    assert!(
        held.commits <= (LIMITS.commits + 4 * BATCH) as u64,
        "{held:?}"
    );
    assert!(held.blobs <= LIMITS.blobs as u64, "{held:?}");
    assert!(held.trees <= LIMITS.trees as u64, "{held:?}");
    // The queues: the walk's, the readers' runs, the two between the stages, a group of
    // contents and three batches.
    let queued = 1024 + 2 * READERS * 16 + 2 * 256 + 64 + 3 * BATCH;
    assert!(held.queued <= queued as u64, "{held:?}");
    assert!(held.changes <= queued as u64, "{held:?}");
    // A changeset of one file is a few hundred bytes.
    assert!(held.batch_bytes <= 3 * BATCH as u64 * 1024, "{held:?}");
    assert!(held.blob_bytes <= 1 << 20, "{held:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_an_import_holds_does_not_grow_with_the_history() {
    let short = held(1_000).await;
    check(&short);
    let long = held(5_000).await;
    check(&long);
    println!("1,000 commits: {short:?}\n5,000 commits: {long:?}");
    // The caches are full in both, and hold no more in the longer.
    assert_eq!(long.blobs, short.blobs);
    assert_eq!(long.commits, short.commits);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a measurement, run by hand in release"]
async fn a_line_of_a_hundred_thousand_commits_is_held_flat() {
    let start = tokio::time::Instant::now();
    let held = held(100_000).await;
    println!("100,000 commits in {:?}: {held:?}", start.elapsed());
    check(&held);
}
