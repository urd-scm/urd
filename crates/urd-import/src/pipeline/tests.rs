//! The stages of the pipeline and their readers, driven step by step: readers whose reads of
//! chosen objects wait until the test lets them go, so that the order of events is the
//! test's, not the scheduler's.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "tests may panic on bad fixtures"
)]

use std::collections::BTreeSet;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use urd_env::RealEnv;
use urd_git::oid::{Kind, Oid};
use urd_git::tree::{self, Entry};

use super::ImportError;
use super::read::{Counted, Item, Pool, Step, reading};
use super::shared::Shared;
use super::watch::{Part, Waiting};
use crate::changes::Trees;
use crate::config::Config;
use crate::error::Error;
use crate::memory::{MemoryReader, MemoryRepository};
use crate::source::{Head, Object, ObjectReader, Repository};

/// The longest a test waits for anything: a wait that ends past it is a stage that waits
/// for itself, and fails the test rather than hang it.
const DEADLINE: Duration = Duration::from_secs(10);

/// Objects whose reads wait until the test lets them go.
#[derive(Default)]
struct Gates {
    state: Mutex<GatesState>,
    changed: Condvar,
}

#[derive(Default)]
struct GatesState {
    /// The objects whose reads wait.
    closed: BTreeSet<Oid>,
    /// The objects a read waited for.
    reached: BTreeSet<Oid>,
}

impl Gates {
    fn close(&self, id: Oid) {
        self.state.lock().unwrap().closed.insert(id);
    }

    fn open(&self, id: Oid) {
        self.state.lock().unwrap().closed.remove(&id);
        self.changed.notify_all();
    }

    fn reached(&self, id: Oid) -> bool {
        self.state.lock().unwrap().reached.contains(&id)
    }

    /// Waits, on the reader's thread, while the gate of `id` is closed.
    fn pass(&self, id: Oid) {
        let mut state = self.state.lock().unwrap();
        if state.closed.contains(&id) {
            state.reached.insert(id);
        }
        while state.closed.contains(&id) {
            state = self.changed.wait(state).unwrap();
        }
    }
}

/// Opens every gate once dropped: a test that fails while a reader waits at a gate ends,
/// rather than wait for that reader as its runtime shuts down.
struct OpenOnDrop(Arc<Gates>);

impl Drop for OpenOnDrop {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.closed.clear();
        self.0.changed.notify_all();
    }
}

/// A reader of a repository in memory whose reads pass the gates first.
struct Gated {
    inner: MemoryReader,
    gates: Arc<Gates>,
}

impl ObjectReader for Gated {
    fn read_many<'a, I>(
        &'a mut self,
        ids: I,
        limit: u64,
    ) -> impl Iterator<Item = Result<(Oid, Option<Object>), Error>> + 'a
    where
        I: IntoIterator<Item = Oid>,
        I::IntoIter: 'a,
    {
        let gates = Arc::clone(&self.gates);
        let inner = &mut self.inner;
        ids.into_iter().map(move |id| {
            gates.pass(id);
            inner.read(id, limit).map(|object| (id, object))
        })
    }
}

/// A line of `count` commits, each writing anew the one file of its tree: the repository
/// and its commits, parents first.
fn line(count: usize) -> (MemoryRepository, Vec<Oid>) {
    let mut repo = MemoryRepository::new();
    let mut commits: Vec<Oid> = Vec::with_capacity(count);
    for i in 0..count {
        let blob = repo
            .insert(Kind::Blob, format!("version {i}\n").into_bytes())
            .unwrap();
        let tree = repo
            .insert(
                Kind::Tree,
                tree::write(&[Entry::new(b"100644", b"f", blob).unwrap()]),
            )
            .unwrap();
        let parent = commits
            .last()
            .map_or_else(String::new, |parent| format!("parent {parent}\n"));
        let bytes = format!(
            "tree {tree}\n{parent}author A <a@example.com> {i} +0000\n\
             committer A <a@example.com> {i} +0000\n\n{i}\n"
        );
        commits.push(repo.insert(Kind::Commit, bytes.into_bytes()).unwrap());
    }
    repo.set_reference("refs/heads/main", *commits.last().unwrap());
    repo.set_head(Head::Symbolic(b"refs/heads/main".to_vec()));
    (repo, commits)
}

/// Waits until `done` holds, at most [`DEADLINE`]; panics with `what` past it.
async fn until(what: &str, mut done: impl FnMut() -> bool) {
    let start = tokio::time::Instant::now();
    while !done() {
        assert!(start.elapsed() < DEADLINE, "waited {DEADLINE:?} for {what}");
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

/// Gives the reading `ids` as commits to import, without awaiting: on a runtime of one
/// thread, where no task runs until the test awaits, the reading finds them all at once and
/// gives them to a reader as one run.
fn give(steps: &mpsc::Sender<Step>, ids: &[Oid]) {
    for &id in ids {
        steps.try_send(Step::Todo(id)).unwrap();
    }
}

/// A job of the next stage, spawned: reads `id` with a reader of `pool` once it has its
/// turn, and says whether it found it.
fn read_with(
    pool: &Arc<Pool<Counted<Gated>>>,
    env: &RealEnv,
    id: Oid,
) -> JoinHandle<Result<Result<bool, Error>, ImportError>> {
    tokio::spawn(Arc::clone(pool).run(env.clone(), move |reader| {
        reader.read(id, u64::MAX).map(|object| object.is_some())
    }))
}

/// The reading stage waits to give a run's commits to the next stage, which takes nothing
/// until a job of its own has read something. Meanwhile, the one reader is freed by another
/// job, and its turn goes to the next run the reading gave, which waited for it. That run
/// must use its turn and give it back, though its stage does not look at it while it waits
/// to send: else the next stage's job never gets the reader, the next stage never takes,
/// and the reading never sends.
///
/// The runtime runs its tasks on the test's one thread, only while the test awaits: each
/// run is the sixteen commits the test gives at once, and the jobs and the runs wait for
/// their turns in the order the test makes them, however loaded the machine. On a runtime
/// of several threads, the reading could take commits as they come and give a shorter run,
/// which would wait for a turn beside the job, ahead of the run the test gives next.
#[tokio::test(flavor = "current_thread")]
async fn a_turn_given_to_a_run_while_the_reading_waits_to_send_comes_back() {
    let (repo, commits) = line(40);
    let gates = Arc::new(Gates::default());
    let _opens = OpenOnDrop(Arc::clone(&gates));
    let reader = Gated {
        inner: repo.unchecked_reader().unwrap(),
        gates: Arc::clone(&gates),
    };
    let pool = Pool::new(vec![Counted::new(reader)]);
    let shared = Arc::new(Shared::new(1, 16, tokio::time::Instant::now(), None));
    let env = RealEnv::new();
    let (steps, to_read) = mpsc::channel(64);
    // Room for one commit: the reading waits to send as soon as a run is read.
    let (read, mut to_store) = mpsc::channel(1);
    let stage = tokio::spawn(reading(
        env.clone(),
        Arc::clone(&pool),
        Trees::new(1 << 20),
        Config::default(),
        to_read,
        read,
        Arc::clone(&shared),
    ));

    // The first run takes the reader, and waits at its first commit.
    let (first, second) = commits.split_at(16);
    gates.close(first[0]);
    give(&steps, first);
    until("the first run to wait at its first commit", || {
        gates.reached(first[0])
    })
    .await;

    // A job of the next stage waits for the reader, then the second run does.
    let other = commits[39];
    gates.close(other);
    let job = read_with(&pool, &env, other);
    until("the job to wait for a turn", || pool.turns().waiting() == 1).await;
    let second = &second[..16];
    gates.close(second[0]);
    give(&steps, second);
    until("the second run to wait for a turn", || {
        pool.turns().waiting() == 2
    })
    .await;

    // The first run ends: the reader goes to the job, which waits at its object, and the
    // reading waits to send the first run's commits.
    gates.open(first[0]);
    until("the job to take the reader", || gates.reached(other)).await;
    until("the reading to wait to send", || {
        shared.counts.waits(Part::Reading) == Waiting::Output
    })
    .await;
    assert_eq!(pool.turns().waiting(), 1, "the second run waits still");

    // The job ends: its turn goes to the second run, which takes the reader, though the
    // reading, waiting to send, does not look at it.
    gates.open(other);
    let read = tokio::time::timeout(DEADLINE, job).await.unwrap().unwrap();
    assert!(read.unwrap().unwrap(), "the job read its object");
    until("the second run to take the reader its turn gave it", || {
        gates.reached(second[0])
    })
    .await;
    assert_eq!(
        shared.counts.waits(Part::Reading),
        Waiting::Output,
        "the reading waits to send still"
    );

    // The second run ends and gives the reader back: the next stage's next job gets it.
    let next = read_with(&pool, &env, other);
    gates.open(second[0]);
    let Ok(read) = tokio::time::timeout(DEADLINE, next).await else {
        panic!("the next job never got the reader: the second run kept it");
    };
    assert!(
        read.unwrap().unwrap().unwrap(),
        "the next job read its object"
    );

    // The reading gives every commit, in order, and ends.
    steps.send(Step::End).await.unwrap();
    let mut given = Vec::new();
    loop {
        let item = tokio::time::timeout(DEADLINE, to_store.recv()).await;
        match item.unwrap().unwrap() {
            Item::Read(read) => given.push(read.id),
            Item::End => break,
            Item::Skip { .. } => panic!("only commits to read were given"),
        }
    }
    assert_eq!(given, commits[..32]);
    assert!(stage.await.unwrap().is_ok(), "the reading ends");
}
