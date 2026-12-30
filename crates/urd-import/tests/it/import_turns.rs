//! The readers of an import are shared: the reading takes them for commits and their
//! trees, the contents for blobs. A turn of a reader freed while the reading waits for the
//! contents to take what it read must not be lost to a run of the reading that nobody looks
//! at: the contents would then wait for a reader forever, and the reading for the
//! contents.
//!
//! Commits that each write many new files, read by one reader, make the contents slow and
//! the reading wait often: the import must end, and its watchdog must never find it stuck.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::imports;
use crate::support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use urd_env::RealEnv;
use urd_git::oid::{Kind, Oid};
use urd_import::config::Config;
use urd_import::memory::MemoryRepository;
use urd_import::pipeline::{Import, Stall, Watch, import};
use urd_import::source::Head;
use urd_types::changeset::FileKind;
use urd_types::path::RepoPath;

use imports::{commit_bytes, in_memory, memory_api, proposal};
use support::model::{Model, put_model};

/// The commits of the history.
const COMMITS: usize = 500;

/// The files each commit writes anew.
const FILES: usize = 40;

/// How long the import may make no progress before it is stuck.
const AFTER: Duration = Duration::from_secs(10);

/// The longest the import may take.
const DEADLINE: Duration = Duration::from_mins(10);

/// A line of [`COMMITS`] commits, each writing every one of [`FILES`] files anew.
fn wide() -> MemoryRepository {
    let mut repo = MemoryRepository::new();
    let mut model = Model::default();
    let mut last = None;
    for i in 0..COMMITS {
        for f in 0..FILES {
            let blob = repo
                .insert(Kind::Blob, format!("version {i} of {f}\n").into_bytes())
                .unwrap();
            let path = RepoPath::new(format!("d{}/f{f}", f % 8)).unwrap();
            model.files.insert(path, (FileKind::Regular, blob));
        }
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_import_of_wide_commits_by_one_reader_ends() {
    let repo = wide();
    let api = memory_api().await;
    let stuck: Arc<Mutex<Option<Stall>>> = Arc::default();
    let watch = {
        let stuck = Arc::clone(&stuck);
        Watch::new(AFTER, move |stall| {
            *stuck.lock().unwrap() = Some(stall.clone());
        })
    };
    let importing = tokio::spawn({
        let repo = repo.clone();
        async move {
            import(
                &RealEnv::new(),
                repo.clone(),
                &api,
                in_memory(),
                Import::new(imports::source(), Config::default())
                    .with_proposal(&proposal(&repo))
                    .with_readers(1)
                    .with_batch(100)
                    .with_watch(watch),
            )
            .await
        }
    });
    // The import ends, or its watchdog says where it stopped; past the deadline, a test
    // that would hang fails.
    let start = tokio::time::Instant::now();
    while !importing.is_finished() {
        if let Some(stall) = stuck.lock().unwrap().take() {
            importing.abort();
            panic!("the import stopped after {:?}:\n{stall}", start.elapsed());
        }
        if start.elapsed() > DEADLINE {
            importing.abort();
            panic!("the import took more than {DEADLINE:?}, and its watchdog said nothing");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let report = importing.await.unwrap().unwrap();
    assert_eq!(report.commits.imported, COMMITS as u64);
}
