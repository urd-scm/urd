//! The watchdog of an import: an import made to stop, by a barrier or a reader that never
//! answers, is reported once, with the stage it stopped at; an import that goes on, however
//! slowly, is never said to be stuck.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

mod imports;
mod support;

use std::collections::BTreeSet;
use std::convert::Infallible;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use urd_env::RealEnv;
use urd_git::oid::{Kind, Oid};
use urd_import::config::Config;
use urd_import::error::Error;
use urd_import::memory::{MemoryReader, MemoryRepository};
use urd_import::pipeline::{Import, Stall, Waiting, Watch, import};
use urd_import::source::{Head, Object, ObjectReader, Reference, Repository};
use urd_types::changeset::FileKind;
use urd_types::path::RepoPath;

use imports::{commit_bytes, in_memory, memory_api, proposal};
use support::model::{Model, put_model};

/// How long an import here may make no progress before its watchdog tells.
const AFTER: Duration = Duration::from_millis(300);

/// The longest a test waits for an import that stopped to be reported.
const DEADLINE: Duration = Duration::from_secs(30);

/// A watch that keeps every stall it is told of.
fn watch() -> (Watch, Arc<Mutex<Vec<Stall>>>) {
    let told: Arc<Mutex<Vec<Stall>>> = Arc::default();
    let keep = Arc::clone(&told);
    let watch = Watch::new(AFTER, move |stall| keep.lock().unwrap().push(stall.clone()));
    (watch, told)
}

/// A line of `count` commits, each writing anew one file of four: the repository, and its
/// commits in the order of the line, which is the walk's.
fn line(count: usize) -> (MemoryRepository, Vec<Oid>) {
    let mut repo = MemoryRepository::new();
    let mut model = Model::default();
    let mut commits: Vec<Oid> = Vec::with_capacity(count);
    for i in 0..count {
        let blob = repo
            .insert(Kind::Blob, format!("version {i}\n").into_bytes())
            .unwrap();
        let path = RepoPath::new(format!("d/f{}", i % 4)).unwrap();
        model.files.insert(path, (FileKind::Regular, blob));
        let tree = put_model(&mut repo, &model);
        let parents: Vec<Oid> = commits.last().copied().into_iter().collect();
        let bytes = commit_bytes(tree, &parents, 1_000 + i as u64, &format!("{i}"));
        commits.push(repo.insert(Kind::Commit, bytes).unwrap());
    }
    repo.set_reference("refs/heads/main", *commits.last().unwrap());
    repo.set_head(Head::Symbolic(b"refs/heads/main".to_vec()));
    (repo, commits)
}

/// Waits until `told` holds a stall, at most [`DEADLINE`]; then a while longer, so that a
/// second report would come; gives what was told.
async fn told(told: &Mutex<Vec<Stall>>) -> Vec<Stall> {
    let start = tokio::time::Instant::now();
    while told.lock().unwrap().is_empty() {
        assert!(start.elapsed() < DEADLINE, "no stop was reported");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(4 * AFTER).await;
    told.lock().unwrap().clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_barrier_that_never_answers_is_reported_at_the_finish() {
    let (repo, _) = line(30);
    let api = memory_api().await;
    let (watch, stalls) = watch();
    let never = || std::future::pending::<Result<(), Infallible>>();
    let importing = tokio::spawn({
        let repo = repo.clone();
        async move {
            import(
                &RealEnv::new(),
                repo.clone(),
                &api,
                never,
                Import::new(imports::source(), Config::default())
                    .with_proposal(&proposal(&repo))
                    .with_batch(10)
                    .with_watch(watch),
            )
            .await
        }
    });
    let stalls = told(&stalls).await;
    assert!(!importing.is_finished(), "the import never ends");
    importing.abort();
    assert_eq!(stalls.len(), 1, "told once: {stalls:#?}");
    let stall = &stalls[0];
    let finish = stall.stage("finish").unwrap();
    assert_eq!(finish.waiting, Waiting::Barrier, "{stall}");
    assert!(stall.barrier, "{stall}");
    assert_eq!(stall.batch, Some(0), "{stall}");
    assert_eq!(stall.put, 10, "{stall}");
    assert_eq!(stall.verified, 10, "{stall}");
    assert_eq!(finish.taken, 1, "{stall}");
    assert_eq!(finish.given, 0, "{stall}");
    // The stages before it ran ahead as far as their queues let them, and wait for it.
    let conversion = stall.stage("conversion").unwrap();
    assert_eq!(conversion.waiting, Waiting::Output, "{stall}");
    assert_eq!(conversion.given, 2, "a batch taken, one waiting: {stall}");
    assert_eq!(finish.queued, Some(1), "{stall}");
    let references = stall.stage("references").unwrap();
    assert_eq!(references.waiting, Waiting::NotStarted, "{stall}");
    assert_eq!(stall.readers.reading, 0, "{stall}");
    let shown = stall.to_string();
    assert!(
        shown.contains("finish") && shown.contains("waits for a barrier"),
        "{shown}"
    );
}

/// Reads of chosen objects wait until the test lets them go.
#[derive(Default)]
struct Gate {
    closed: Mutex<BTreeSet<Oid>>,
    opened: Condvar,
}

impl Gate {
    fn open_all(&self) {
        self.closed.lock().unwrap().clear();
        self.opened.notify_all();
    }

    fn pass(&self, id: Oid) {
        let mut closed = self.closed.lock().unwrap();
        while closed.contains(&id) {
            closed = self.opened.wait(closed).unwrap();
        }
    }
}

/// A repository in memory whose readers pass a gate before each read.
#[derive(Clone)]
struct Gated {
    inner: MemoryRepository,
    gate: Arc<Gate>,
}

/// A reader of a [`Gated`] repository.
struct GatedReader {
    inner: MemoryReader,
    gate: Arc<Gate>,
}

impl ObjectReader for GatedReader {
    fn read_many<'a, I>(
        &'a mut self,
        ids: I,
        limit: u64,
    ) -> impl Iterator<Item = Result<(Oid, Option<Object>), Error>> + 'a
    where
        I: IntoIterator<Item = Oid>,
        I::IntoIter: 'a,
    {
        let gate = Arc::clone(&self.gate);
        let inner = &mut self.inner;
        ids.into_iter().map(move |id| {
            gate.pass(id);
            inner.read(id, limit).map(|object| (id, object))
        })
    }
}

impl Repository for Gated {
    type Reader = GatedReader;
    type Commits = <MemoryRepository as Repository>::Commits;

    fn references(&self) -> Result<Vec<Reference>, Error> {
        self.inner.references()
    }

    fn head(&self) -> Result<Head, Error> {
        self.inner.head()
    }

    fn reader(&self) -> Result<GatedReader, Error> {
        Ok(GatedReader {
            inner: self.inner.reader()?,
            gate: Arc::clone(&self.gate),
        })
    }

    fn unchecked_reader(&self) -> Result<GatedReader, Error> {
        Ok(GatedReader {
            inner: self.inner.unchecked_reader()?,
            gate: Arc::clone(&self.gate),
        })
    }

    fn commits(&self, reach: &[Oid], leave_out: &[Oid]) -> Result<Self::Commits, Error> {
        self.inner.commits(reach, leave_out)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reader_that_never_answers_is_reported_at_the_reading() {
    let (inner, commits) = line(40);
    let gate = Arc::new(Gate::default());
    let repo = Gated {
        inner,
        gate: Arc::clone(&gate),
    };
    // The twenty-first commit of the walk.
    let held = commits[20];
    gate.closed.lock().unwrap().insert(held);
    let api = memory_api().await;
    let (watch, stalls) = watch();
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
                    .with_readers(2)
                    .with_batch(10)
                    .with_watch(watch),
            )
            .await
        }
    });
    let stalls = told(&stalls).await;
    assert_eq!(stalls.len(), 1, "told once: {stalls:#?}");
    let stall = &stalls[0];
    let reading = stall.stage("reading").unwrap();
    assert_eq!(reading.waiting, Waiting::Readers, "{stall}");
    assert_eq!(stall.readers.readers, 2, "{stall}");
    assert_eq!(stall.readers.reading, 1, "one reader holds: {stall}");
    assert_eq!(stall.readers.idle, 1, "{stall}");
    assert_eq!(stall.readers.waiting, 0, "{stall}");
    // Nothing after the reading has the commit, nor what follows it.
    let contents = stall.stage("contents").unwrap();
    assert!(reading.given <= 20, "{stall}");
    assert_eq!(contents.taken, reading.given, "{stall}");
    assert_eq!(contents.queued, Some(0), "{stall}");
    assert!(!stall.barrier, "{stall}");
    // Let go, the import ends, and is not reported again.
    gate.open_all();
    let report = tokio::time::timeout(DEADLINE, importing)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(report.commits.imported, 40);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_import_that_goes_on_is_never_said_to_be_stuck() {
    let (repo, _) = line(40);
    let api = memory_api().await;
    let (watch, stalls) = watch();
    // A barrier for each commit, each taking a third of the watchdog's time: the import
    // takes many times that time, and never stops for that long.
    let slow = || async {
        tokio::time::sleep(AFTER / 3).await;
        Ok::<(), Infallible>(())
    };
    let report = import(
        &RealEnv::new(),
        repo.clone(),
        &api,
        slow,
        Import::new(imports::source(), Config::default())
            .with_proposal(&proposal(&repo))
            .with_batch(1)
            .with_watch(watch),
    )
    .await
    .unwrap();
    assert_eq!(report.commits.imported, 40);
    assert!(report.stages.total > 4 * AFTER, "{:?}", report.stages.total);
    assert_eq!(*stalls.lock().unwrap(), Vec::<Stall>::new());
}
