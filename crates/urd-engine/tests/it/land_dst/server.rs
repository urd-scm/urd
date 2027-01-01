//! The host's software, as a server runs a repository: it opens the repository to defer
//! durability to barriers, makes it the first time, checks it after each opening, lands in
//! batches, answers only what is durable, learns from its lands in a task of its own, and
//! stops at a failed barrier until it opens the repository again.

use std::collections::VecDeque;
use std::future::Future;
use std::io;
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::sync::{Notify, mpsc, oneshot};
use tokio::task::{JoinHandle, JoinSet};
use urd_engine::{
    Engine, Error, LandAnswer, LandMember, LandOutcome, Lander, NoSyntax, RefRules, Refusal,
    RepoApi,
};
use urd_env::sim::{SimEnv, SimRng};
use urd_local::{Local, OpenError, Options};
use urd_meta::MetaBackend;
use urd_types::changeset::{Changeset, FileChange, FileChanges, FileKind, Person, Timestamp};
use urd_types::id::{ChangesetId, ContentId};
use urd_types::object::{Object as _, ObjectType};

use super::{Phase, Shared, agent, check, lock, main_ref};

type Eng<M> = Engine<SimEnv, Local<SimEnv>, M>;

/// The most lands a batch takes, as a server's default.
const BATCH: usize = 64;

/// The software of the host, at each boot: opens the repository (makes it the first time),
/// and runs it until it fails; then again.
pub(crate) async fn host(env: SimEnv, record: Shared, rng: Arc<Mutex<SimRng>>) -> io::Result<()> {
    loop {
        let Some(local) = open_or_make(&env, &record).await else {
            tokio::time::sleep(Duration::from_millis(5)).await;
            continue;
        };
        let meta = local.meta().clone();
        boot(&env, &local, meta, &record, &rng).await;
        drop(local.close().await);
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

/// Opens the repository, deferring durability, its metadata a group if the run says so,
/// or makes it the first time: `None` if the disk failed.
async fn open_or_make(env: &SimEnv, record: &Shared) -> Option<Local<SimEnv>> {
    let (first, group) = {
        let record = lock(record);
        (record.phase == Phase::Setup, record.config().group)
    };
    let options = Options::default().with_defer(true);
    let options = if group {
        options.with_group(1)
    } else {
        options
    };
    let dir = Path::new("/repo");
    let opened = match Local::open(env.clone(), dir, options.clone()).await {
        Err(OpenError::NotARepository { .. }) if first => {
            Local::init(env.clone(), dir, options).await
        }
        opened => opened,
    };
    match opened {
        Ok(local) => Some(local),
        Err(OpenError::Io { .. } | OpenError::Meta { .. } | OpenError::Objects { .. }) => None,
        Err(error) => {
            lock(record).violation(format!("the repository did not open: {error}"));
            None
        }
    }
}

/// One boot with the repository open: the engine, its first state the first time, the
/// lander, the check of what the repository holds, then the agents, until a barrier fails
/// or the run is over.
async fn boot<M: MetaBackend>(
    env: &SimEnv,
    local: &Local<SimEnv>,
    meta: M,
    record: &Shared,
    rng: &Arc<Mutex<SimRng>>,
) {
    lock(record).stats.boots += 1;
    let engine = match Engine::init(env.clone(), local.clone(), meta).await {
        Ok((engine, _)) => engine,
        Err(urd_engine::OpenError::Failed(_)) => return,
        Err(error) => {
            lock(record).violation(format!("the engine did not open: {error}"));
            return;
        }
    };
    let durable = Arc::new(Coalescer::new(local.clone(), Arc::clone(record)));
    if lock(record).phase == Phase::Setup && setup(&engine, &durable, record).await.is_err() {
        return;
    }
    let lander = Arc::new(BatchLander::start(
        local.clone(),
        Arc::clone(&durable),
        Arc::clone(record),
    ));
    let wake = Arc::new(Notify::new());
    let waker = Arc::clone(&wake);
    let engine = engine
        .with_merger(Arc::new(NoSyntax))
        .with_lander(lander.clone())
        .on_learn(move || waker.notify_one());
    if check::recover(&engine, local, record).await.is_err() {
        return;
    }
    if lock(record).phase >= Phase::Finishing {
        if check::finish(&engine, local, record).await.is_err() {
            lock(record).violation("the last check could not read the repository".to_owned());
        }
        std::future::pending::<()>().await;
    }
    let learner = tokio::task::spawn_local(learn(engine.clone(), wake, Arc::clone(record)));
    let agents = lock(record).agents.len();
    let mut tasks = JoinSet::new();
    for agent in 0..agents {
        tasks.spawn(agent::run(
            agent,
            env.clone(),
            engine.clone(),
            local.clone(),
            Arc::clone(&durable),
            Arc::clone(record),
            Arc::clone(rng),
        ));
    }
    loop {
        tokio::select! {
            biased;
            () = durable.failed() => {
                lock(record).stats.failed_barriers += 1;
                break;
            }
            joined = tasks.join_next() => {
                if joined.is_none() {
                    // Every agent stopped: the host waits for the last power cut.
                    durable.failed().await;
                    break;
                }
            }
        }
    }
    tasks.shutdown().await;
    lander.stop();
    learner.abort();
}

/// The task that learns from the lands, each time one leaves something to learn, as a
/// server's does.
async fn learn<M: MetaBackend>(engine: Eng<M>, wake: Arc<Notify>, record: Shared) {
    loop {
        wake.notified().await;
        let learnt = engine.learn().await;
        let mut record = lock(&record);
        record.stats.learn_runs += 1;
        match learnt {
            Ok(learnt) => record.stats.learned += learnt.kept,
            Err(_) => record.stats.learn_failures += 1,
        }
    }
}

/// The first state: the base, the ref at it, made durable.
async fn setup<M: MetaBackend>(
    engine: &Eng<M>,
    durable: &Coalescer,
    record: &Shared,
) -> Result<(), ()> {
    let files = agent::base_files();
    engine
        .put_contents(files.values().cloned().collect())
        .await
        .map_err(|_| ())?;
    let mut base = Changeset::new(
        Person {
            name: "base".into(),
            email: "base@example.com".into(),
        },
        Timestamp {
            millis: 0,
            offset_minutes: 0,
        },
    );
    base.message = "the base".into();
    base.file_changes = FileChanges::Inline(
        files
            .iter()
            .map(|(path, bytes)| {
                (
                    path.clone(),
                    FileChange::Change {
                        content: ContentId::of(bytes),
                        size: bytes.len() as u64,
                        kind: FileKind::Regular,
                        copy_from: None,
                    },
                )
            })
            .collect(),
    );
    let bytes = base.to_bytes();
    let id = ChangesetId::from_hash(ObjectType::Changeset.hash(&bytes));
    engine.put_changesets(vec![bytes]).await.map_err(|_| ())?;
    engine
        .make_ref(&main_ref(), id, RefRules::default())
        .await
        .map_err(|_| ())?;
    durable.settle().await?;
    let mut record = lock(record);
    record.base = Some(id);
    record.phase = Phase::Running;
    Ok(())
}

fn lock_barriers(mutex: &Mutex<Barriers>) -> MutexGuard<'_, Barriers> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What makes the writes of a repository durable before what they show is answered: one
/// barrier at a time, and the calls that ask meanwhile share the next.
pub(crate) struct Coalescer {
    local: Local<SimEnv>,
    barriers: Mutex<Barriers>,
    done: Notify,
    /// Where it says whether a barrier is in flight, for the nemesis to aim at.
    record: Shared,
}

/// The barriers of a [`Coalescer`]: how many started and finished, whether one runs, and
/// whether one failed, which stops the repository until it opens again.
#[derive(Default)]
struct Barriers {
    started: u64,
    finished: u64,
    running: bool,
    failed: bool,
}

impl Coalescer {
    fn new(local: Local<SimEnv>, record: Shared) -> Self {
        lock(&record).syncing = false;
        Self {
            local,
            barriers: Mutex::default(),
            done: Notify::new(),
            record,
        }
    }

    /// Returns once a barrier that started after the call made everything applied before
    /// it durable; fails once a barrier failed.
    pub(crate) fn settle(&self) -> Pin<Box<dyn Future<Output = Result<(), ()>> + Send + '_>> {
        Box::pin(self.settled())
    }

    async fn settled(&self) -> Result<(), ()> {
        let ticket = lock_barriers(&self.barriers).started + 1;
        loop {
            let mine = {
                let mut barriers = lock_barriers(&self.barriers);
                if barriers.running || barriers.failed || barriers.finished >= ticket {
                    None
                } else {
                    barriers.running = true;
                    barriers.started += 1;
                    Some(barriers.started)
                }
            };
            if let Some(number) = mine {
                lock(&self.record).syncing = true;
                let made = self.local.barrier().await.is_ok();
                lock(&self.record).syncing = false;
                {
                    let mut barriers = lock_barriers(&self.barriers);
                    barriers.running = false;
                    if made {
                        barriers.finished = number;
                    } else {
                        barriers.failed = true;
                    }
                }
                self.done.notify_waiters();
            }
            let (failed, done) = {
                let barriers = lock_barriers(&self.barriers);
                (barriers.failed, barriers.finished >= ticket)
            };
            match (failed, done) {
                (true, _) => return Err(()),
                (false, true) => return Ok(()),
                (false, false) => self.wait(Until::Idle).await,
            }
        }
    }

    /// Returns once a barrier failed.
    pub(crate) async fn failed(&self) {
        self.wait(Until::Failed).await;
    }

    /// Returns once the barriers are as `until` says.
    async fn wait(&self, until: Until) {
        loop {
            let notified = self.done.notified();
            let mut notified = std::pin::pin!(notified);
            notified.as_mut().enable();
            let reached = {
                let barriers = lock_barriers(&self.barriers);
                match until {
                    Until::Idle => !barriers.running,
                    Until::Failed => barriers.failed,
                }
            };
            if reached {
                return;
            }
            notified.await;
        }
    }
}

/// What a wait on the barriers waits for.
#[derive(Clone, Copy)]
enum Until {
    /// No barrier runs.
    Idle,
    /// A barrier failed.
    Failed,
}

/// A land waiting for its batch, and where its answer goes.
struct Waiting<M> {
    member: LandMember<SimEnv, Local<SimEnv>, M>,
    answer: oneshot::Sender<LandOutcome>,
}

/// The lander of the ref, as a server's: a task that takes what waits, up to [`BATCH`]
/// lands, those back from merging their files first, lands them in one call, waits for the
/// barrier that makes them durable, checks the ref's log, and answers them.
pub(crate) struct BatchLander<M> {
    queue: mpsc::UnboundedSender<Waiting<M>>,
    task: JoinHandle<()>,
}

impl<M: MetaBackend> BatchLander<M> {
    fn start(local: Local<SimEnv>, durable: Arc<Coalescer>, record: Shared) -> Self {
        let (queue, taken) = mpsc::unbounded_channel();
        // On the host's own thread: a task generic over the metadata store whose futures
        // the compiler can't show to be `Send` for every lifetime, which only `spawn` needs.
        let task = tokio::task::spawn_local(run(taken, local, durable, record));
        Self { queue, task }
    }
}

impl<M> BatchLander<M> {
    fn stop(&self) {
        self.task.abort();
    }
}

impl<M: MetaBackend> Lander<SimEnv, Local<SimEnv>, M> for BatchLander<M> {
    fn land(&self, member: LandMember<SimEnv, Local<SimEnv>, M>) -> LandAnswer {
        let (answer, answered) = oneshot::channel();
        let sent = self.queue.send(Waiting { member, answer });
        let unknown = || LandOutcome::answered(Err(Error::Refused(Refusal::ChangedDuringCall)));
        let pending: Pin<Box<dyn Future<Output = LandOutcome> + Send>> = if sent.is_ok() {
            Box::pin(async move { answered.await.unwrap_or_else(|_| unknown()) })
        } else {
            Box::pin(std::future::ready(unknown()))
        };
        pending
    }
}

/// The output of `future`, and the real time it took, for a person: the simulation never
/// reads it.
#[allow(
    clippy::disallowed_methods,
    reason = "the real time of a round, printed for a person"
)]
async fn timed<T>(future: impl Future<Output = T>) -> (T, Duration) {
    let begun = std::time::Instant::now();
    let output = future.await;
    (output, begun.elapsed())
}

/// The task of the lander.
async fn run<M: MetaBackend>(
    mut taken: mpsc::UnboundedReceiver<Waiting<M>>,
    local: Local<SimEnv>,
    durable: Arc<Coalescer>,
    record: Shared,
) {
    let mut queued = VecDeque::new();
    loop {
        if queued.is_empty() {
            let Some(first) = taken.recv().await else {
                return;
            };
            queued.push_back(first);
        }
        while let Ok(waiting) = taken.try_recv() {
            queued.push_back(waiting);
        }
        let (back, new): (VecDeque<_>, VecDeque<_>) = queued
            .drain(..)
            .partition(|waiting: &Waiting<M>| waiting.member.came_back());
        queued = back.into_iter().chain(new).collect();
        let batch: Vec<Waiting<M>> = queued.drain(..queued.len().min(BATCH)).collect();
        *lock(&record).stats.batches.entry(batch.len()).or_default() += 1;
        let (members, answers): (Vec<_>, Vec<_>) = batch
            .into_iter()
            .map(|waiting| (waiting.member, waiting.answer))
            .unzip();
        let engine = members[0].engine.clone();
        let onto = main_ref();
        let back = members.iter().any(LandMember::came_back);
        let (outcomes, took) = timed(engine.land_batch(&onto, members)).await;
        {
            let rounds = &mut lock(&record).rounds;
            let times = if back {
                &mut rounds.back
            } else {
                &mut rounds.plain
            };
            times.push(took);
        }
        let durable_now = durable.settle().await.is_ok();
        if durable_now {
            // A check that could not read is made by the next step, or the next opening.
            if check::step(&engine, &local, &record).await.is_ok() {
                drop(check::compare_tree(&local, &engine, &record, false).await);
            }
        }
        for (answer, outcome) in answers.into_iter().zip(outcomes) {
            let outcome = if durable_now {
                outcome
            } else {
                LandOutcome::answered(Err(Error::Refused(Refusal::ChangedDuringCall)))
            };
            drop(answer.send(outcome));
        }
    }
}
