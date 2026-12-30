//! The watchdog of an import: an import made to stop, by a barrier or a reader that never
//! answers, is reported once, with the stage it stopped at; an import that goes on, however
//! slowly, is never said to be stuck.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::imports;
use crate::support;

use std::collections::BTreeSet;
use std::convert::Infallible;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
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

/// How long an import here may make no progress before its watchdog tells: long enough
/// that a machine under load does not starve a stage for as long.
const AFTER: Duration = Duration::from_secs(1);

/// The longest a test waits for an import that stopped to be reported.
const DEADLINE: Duration = Duration::from_secs(60);

/// A watch of `after` that keeps every stall it is told of.
fn watch(after: Duration) -> (Watch, Arc<Mutex<Vec<Stall>>>) {
    let told: Arc<Mutex<Vec<Stall>>> = Arc::default();
    let keep = Arc::clone(&told);
    let watch = Watch::new(after, move |stall| keep.lock().unwrap().push(stall.clone()));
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

/// Waits until `told` holds a stall for which `stopped` holds, at most [`DEADLINE`]; then a
/// while longer, and checks that the stop was told once. Gives that stall.
///
/// A machine under load may starve a stage for a while before the stop: an earlier report
/// of that is right, and allowed.
async fn told(told: &Mutex<Vec<Stall>>, stopped: impl Fn(&Stall) -> bool) -> Stall {
    let start = tokio::time::Instant::now();
    let at = loop {
        if let Some(at) = told.lock().unwrap().iter().position(&stopped) {
            break at;
        }
        assert!(
            start.elapsed() < DEADLINE,
            "the stop was not reported: {:#?}",
            told.lock().unwrap()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    tokio::time::sleep(3 * AFTER).await;
    let told = told.lock().unwrap();
    assert_eq!(told.len(), at + 1, "the stop told once: {told:#?}");
    told[at].clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_barrier_that_never_answers_is_reported_at_the_finish() {
    let (repo, _) = line(30);
    let api = memory_api().await;
    let (watch, stalls) = watch(AFTER);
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
    // The stop: the finish waits for the barrier, and the conversion, ahead of it, to send
    // it the third batch.
    let stall = &told(&stalls, |stall| {
        stall.stage("finish").map(|finish| finish.waiting) == Some(Waiting::Barrier)
            && stall
                .stage("conversion")
                .map(|conversion| conversion.waiting)
                == Some(Waiting::Output)
    })
    .await;
    assert!(!importing.is_finished(), "the import never ends");
    importing.abort();
    let finish = stall.stage("finish").unwrap();
    assert!(stall.barrier, "{stall}");
    assert_eq!(stall.batch, Some(0), "{stall}");
    assert_eq!(stall.put, 10, "{stall}");
    assert_eq!(stall.verified, 10, "{stall}");
    assert_eq!(finish.taken, 1, "{stall}");
    assert_eq!(finish.given, 0, "{stall}");
    // The stages before it ran ahead as far as their queues let them, and wait for it.
    let conversion = stall.stage("conversion").unwrap();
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
        self.closed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        self.opened.notify_all();
    }

    fn pass(&self, id: Oid) {
        let mut closed = self.closed.lock().unwrap();
        while closed.contains(&id) {
            closed = self.opened.wait(closed).unwrap();
        }
    }
}

/// Opens every gate once dropped: a test that fails while a reader waits at a gate ends,
/// rather than wait for that reader as its runtime shuts down.
struct OpenOnDrop(Arc<Gate>);

impl Drop for OpenOnDrop {
    fn drop(&mut self) {
        self.0.open_all();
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
    // The last commit of the walk, which no run reads as a parent. A run that begins with a
    // commit reads that commit's first parent too, and where the reading cuts its runs
    // depends on when it finds the walk's commits: a commit with a child could hold both
    // readers, the one reading it and the one reading its child.
    let held = commits[39];
    gate.closed.lock().unwrap().insert(held);
    let opens = OpenOnDrop(Arc::clone(&gate));
    let api = memory_api().await;
    let (watch, stalls) = watch(AFTER);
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
    // The stop: the reading waits for the run that holds the commit, and the contents for
    // what the reading gives.
    let stall = &told(&stalls, |stall| {
        stall.stage("reading").map(|reading| reading.waiting) == Some(Waiting::Readers)
            && stall.stage("contents").map(|contents| contents.waiting) == Some(Waiting::Input)
    })
    .await;
    let reading = stall.stage("reading").unwrap();
    assert_eq!(stall.readers.readers, 2, "{stall}");
    assert_eq!(stall.readers.reading, 1, "one reader holds: {stall}");
    assert_eq!(stall.readers.idle, 1, "{stall}");
    assert_eq!(stall.readers.waiting, 0, "{stall}");
    // Nothing after the reading has the commit.
    let contents = stall.stage("contents").unwrap();
    assert!(reading.given < 40, "{stall}");
    assert_eq!(contents.taken, reading.given, "{stall}");
    assert_eq!(contents.queued, Some(0), "{stall}");
    assert!(!stall.barrier, "{stall}");
    // Let go, the import ends.
    drop(opens);
    let report = tokio::time::timeout(DEADLINE, importing)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(report.commits.imported, 40);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_import_that_goes_on_is_never_said_to_be_stuck() {
    let (repo, _) = line(12);
    let api = memory_api().await;
    // Twice the time of the other tests, so that a machine under load starves no stage
    // for as long.
    let after = 2 * AFTER;
    let (watch, stalls) = watch(after);
    // A barrier for each commit, each taking a quarter of the watchdog's time: the import
    // takes several times that time, and never stops for that long.
    let slow = move || async move {
        tokio::time::sleep(after / 4).await;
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
    assert_eq!(report.commits.imported, 12);
    assert!(report.stages.total > 3 * after, "{:?}", report.stages.total);
    assert_eq!(*stalls.lock().unwrap(), Vec::<Stall>::new());
}
