//! The landers of a repository: one task per ref that has lands waiting, which lands them
//! in batches, each in one transaction ([`Engine::land_batch`]).
//!
//! A land onto a ref waits in the ref's queue. The ref's task, made by the first land that
//! finds none, takes what waits, up to the size of a batch, and lands it; the lands that
//! came meanwhile wait for the next batch. That is a group commit: under load a batch holds
//! many lands and one transaction moves the ref for all of them, where alone each land
//! would race the others for the ref and lose. A task whose queue is empty ends at once:
//! no task is left for a ref nobody lands on, and no land waits for a timer.
//!
//! A land whose stack and the ref both changed a file goes back to its caller, which merges
//! the file outside the batch and queues the land again (see [`urd_engine::Lander`]): a
//! slow merge holds back no other land of the ref. Queued again, it goes into the next
//! batch before the lands that wait, which came while it merged and would change its files
//! again ([`LandMember::came_back`]).
//!
//! A batch's writes are held back for a barrier, as every write of the server's (see
//! [`durable`](crate::durable)): once it landed, the task waits for the barrier that makes
//! them durable, then answers every land of the batch, and takes the next. So a batch pays
//! one barrier, and the next batch, which grows meanwhile, does not write while it runs.
//!
//! The queues are not bounded here: each land that waits is a call in flight, and the
//! server bounds those.
//!
//! The tasks run in the repository's set of [`Tasks`], so that its closing waits for the
//! batch under way, or cuts it. A task cut, or never run as the set ended, takes its queue
//! out of the map: the lands in it are dropped with it, each answered as one whose task
//! stopped, and the next land of the ref makes a queue again.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};

use tokio::sync::{mpsc, oneshot};
use urd_engine::{Error, LandAnswer, LandMember, LandOutcome, Lander, RefName, Refusal};
use urd_env::Env;
use urd_meta::MetaBackend;
use urd_store::ObjectBackend;

use crate::durable::Coalescer;
use crate::tasks::Tasks;

/// A land waiting in the queue of its ref, and where its answer goes.
struct Waiting<E, O, M> {
    member: LandMember<E, O, M>,
    answer: oneshot::Sender<LandOutcome>,
}

/// The queue of a ref, where its task takes the lands waiting.
type Queue<E, O, M> = mpsc::UnboundedSender<Waiting<E, O, M>>;

/// Owned by the task of a ref, and dropped with it however it ends: takes the ref's queue
/// out of the map, unless another task's queue is there now.
struct Leaving<E: Env, O, M> {
    shared: Arc<Shared<E, O, M>>,
    onto: RefName,
    queue: Queue<E, O, M>,
}

impl<E: Env, O, M> Drop for Leaving<E, O, M> {
    fn drop(&mut self) {
        let mut queues = lock(&self.shared.queues);
        if queues
            .get(&self.onto)
            .is_some_and(|queue| queue.same_channel(&self.queue))
        {
            queues.remove(&self.onto);
        }
    }
}

/// The landers of one repository: see the [module documentation](self).
pub(crate) struct Landers<E: Env, O, M> {
    shared: Arc<Shared<E, O, M>>,
}

/// What the landers and their tasks share.
struct Shared<E: Env, O, M> {
    /// The most lands a batch takes, at least one.
    batch: usize,
    /// What makes a batch's writes durable before it is answered, if anything does.
    durable: Option<Arc<Coalescer<E>>>,
    /// The set the tasks run in, if any.
    tasks: Option<Arc<Tasks>>,
    /// The queue of each ref whose task runs.
    queues: Mutex<BTreeMap<RefName, Queue<E, O, M>>>,
    /// How many batches of each size were landed.
    sizes: Mutex<BTreeMap<usize, u64>>,
}

impl<E: Env, O, M> Landers<E, O, M> {
    /// Landers that land at most `batch` lands in one transaction (at least one), and
    /// answer a batch once `durable` made what it wrote durable, if given, their tasks in
    /// `tasks` if given.
    pub(crate) fn new(
        batch: usize,
        durable: Option<Arc<Coalescer<E>>>,
        tasks: Option<Arc<Tasks>>,
    ) -> Self {
        Self {
            shared: Arc::new(Shared {
                batch: batch.max(1),
                durable,
                tasks,
                queues: Mutex::default(),
                sizes: Mutex::default(),
            }),
        }
    }

    /// How many batches of each size were landed so far.
    #[cfg(test)]
    pub(crate) fn sizes(&self) -> BTreeMap<usize, u64> {
        lock(&self.shared.sizes).clone()
    }

    /// How many refs have a task now.
    #[cfg(test)]
    pub(crate) fn running(&self) -> usize {
        lock(&self.shared.queues).len()
    }
}

impl<E: Env, O: ObjectBackend, M: MetaBackend> Lander<E, O, M> for Landers<E, O, M> {
    fn land(&self, member: LandMember<E, O, M>) -> LandAnswer {
        let (answer, answered) = oneshot::channel();
        let onto = member.request.onto.clone();
        Shared::queue(&self.shared, onto, Waiting { member, answer });
        Box::pin(async move {
            // A task that ended before it answered failed in the middle of a batch: its
            // transaction committed or not, and the land sent again answers which.
            answered
                .await
                .unwrap_or(LandOutcome::answered(Err(Error::Refused(
                    Refusal::ChangedDuringCall,
                ))))
        })
    }
}

impl<E: Env, O: ObjectBackend, M: MetaBackend> Shared<E, O, M> {
    /// Puts `waiting` in the queue of `onto`, and starts the ref's task if it has none.
    fn queue(shared: &Arc<Self>, onto: RefName, waiting: Waiting<E, O, M>) {
        let mut queues = lock(&shared.queues);
        let waiting = match queues.get(&onto) {
            // The task takes it, as its queue is in the map until the task ends, and it
            // ends only with the lock held and its queue empty.
            Some(queue) => match queue.send(waiting) {
                Ok(()) => return,
                // A task that stopped in the middle, its queue left behind.
                Err(mpsc::error::SendError(waiting)) => waiting,
            },
            None => waiting,
        };
        let (queue, taken) = mpsc::unbounded_channel();
        if queue.send(waiting).is_err() {
            // The receiver is right here: never.
            return;
        }
        queues.insert(onto.clone(), queue.clone());
        drop(queues);
        let leaving = Leaving {
            shared: Arc::clone(shared),
            onto,
            queue,
        };
        let run = Self::run(leaving, taken);
        match &shared.tasks {
            // Refused once the repository closes: the land, never taken, is answered as one
            // whose task stopped, and the queue leaves the map, as `run` is dropped.
            Some(tasks) => {
                tasks.spawn(run);
            }
            None => {
                tokio::spawn(run);
            }
        }
    }

    /// The task of the ref of `leaving`: lands what waits in `taken`, a batch at a time,
    /// until nothing waits.
    async fn run(leaving: Leaving<E, O, M>, mut taken: mpsc::UnboundedReceiver<Waiting<E, O, M>>) {
        let (shared, onto) = (&leaving.shared, &leaving.onto);
        // What waits, out of the queue: so that a land back from merging is taken first.
        let mut waiting = VecDeque::new();
        loop {
            while let Ok(one) = taken.try_recv() {
                waiting.push_back(one);
            }
            if waiting.is_empty() {
                let mut queues = lock(&shared.queues);
                // A land queued after the last look, before the lock.
                let Ok(one) = taken.try_recv() else {
                    queues.remove(onto);
                    return;
                };
                waiting.push_back(one);
            }
            let batch = next_batch(&mut waiting, shared.batch, |one| one.member.came_back());
            *lock(&shared.sizes).entry(batch.len()).or_default() += 1;
            let (members, answers): (Vec<_>, Vec<_>) = batch
                .into_iter()
                .map(|one| (one.member, one.answer))
                .unzip();
            // Any member's engine lands the batch: they differ only in whom they act for,
            // and each member is checked by its own.
            let Some(engine) = members.first().map(|member| member.engine.clone()) else {
                continue;
            };
            let results = engine.land_batch(onto, members).await;
            if let Some(durable) = &shared.durable {
                // A failed barrier fails each answer where it waits in turn.
                drop(durable.settle().await);
            }
            for (answer, result) in answers.into_iter().zip(results) {
                // A caller that went away still landed; sent again, its land answers so.
                drop(answer.send(result));
            }
        }
    }
}

/// Takes the next batch from `queued`, at most `size`: first those that `first` says go
/// first, then the others, each in their order.
fn next_batch<T>(queued: &mut VecDeque<T>, size: usize, first: impl Fn(&T) -> bool) -> Vec<T> {
    let mut batch = Vec::with_capacity(size.min(queued.len()));
    let mut rest = VecDeque::with_capacity(queued.len());
    for waiting in queued.drain(..) {
        if batch.len() < size && first(&waiting) {
            batch.push(waiting);
        } else {
            rest.push_back(waiting);
        }
    }
    while batch.len() < size {
        let Some(waiting) = rest.pop_front() else {
            break;
        };
        batch.push(waiting);
    }
    *queued = rest;
    batch
}

/// The value `mutex` guards: a task that panicked with the lock held left it whole, as
/// every change under it is one step.
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, VecDeque};
    use std::path::Path;

    use urd_engine::{
        Engine, LandMerger, LandRefusal, LandRequest, Landed, RefRules, RepoApi, SyntaxFuture,
        WorkspaceName,
    };
    use urd_env::sim::{DiskFaults, SimBuilder, SimEnv};
    use urd_local::{Local, Options};
    use urd_types::changeset::{Changeset, FileChange, FileChanges, FileKind, Person, Timestamp};
    use urd_types::id::{ChangesetId, ContentId};
    use urd_types::object::{Object, ObjectType};
    use urd_types::path::RepoPath;

    use super::*;

    type TestEngine<M> = Engine<SimEnv, Local<SimEnv>, M>;

    fn content(n: u64) -> Vec<u8> {
        format!("contents {n}\n").into_bytes()
    }

    /// A changeset on `parent` writing `file` with the contents numbered `n`.
    fn changeset(parent: Option<ChangesetId>, file: &str, n: u64) -> (Vec<u8>, ChangesetId) {
        let bytes = content(n);
        let mut made = Changeset::new(
            Person {
                name: "Ada".into(),
                email: "ada@example.com".into(),
            },
            Timestamp {
                millis: i64::try_from(n).unwrap(),
                offset_minutes: 0,
            },
        );
        made.parents = parent.into_iter().collect();
        made.file_changes = FileChanges::Inline(BTreeMap::from([(
            RepoPath::new(file).unwrap(),
            FileChange::Change {
                content: ContentId::of(&bytes),
                size: bytes.len() as u64,
                kind: FileKind::Regular,
                copy_from: None,
            },
        )]));
        let encoded = made.to_bytes();
        let id = ChangesetId::from_hash(ObjectType::Changeset.hash(&encoded));
        (encoded, id)
    }

    /// A repository in the simulation whose `main` is at a first changeset; and that
    /// changeset.
    async fn repository(env: &SimEnv) -> (TestEngine<impl MetaBackend>, ChangesetId) {
        let local = Local::init(env.clone(), Path::new("/repo"), Options::default())
            .await
            .unwrap();
        let (engine, _) = Engine::init(env.clone(), local.clone(), local.meta().clone())
            .await
            .unwrap();
        engine
            .put_contents((0..100).map(content).collect())
            .await
            .unwrap();
        let (bytes, root) = changeset(None, "base", 0);
        engine.put_changesets(vec![bytes]).await.unwrap();
        engine
            .make_ref(&RefName::new("main").unwrap(), root, RefRules::default())
            .await
            .unwrap();
        (engine, root)
    }

    /// The workspace `name`, made at `base` with one changeset writing `file`: the request
    /// to land it onto `main`.
    async fn work<O: ObjectBackend, M: MetaBackend>(
        engine: &Engine<SimEnv, O, M>,
        name: &str,
        base: ChangesetId,
        file: &str,
        n: u64,
    ) -> LandRequest {
        let workspace = WorkspaceName::new(name).unwrap();
        let info = engine
            .make_workspace(&workspace, Some(base), None)
            .await
            .unwrap();
        let (bytes, _) = changeset(Some(base), file, n);
        let created = engine
            .create_changesets(&workspace, vec![bytes], info.version)
            .await
            .unwrap();
        LandRequest {
            workspace,
            expected: created.version,
            onto: RefName::new("main").unwrap(),
            squash: false,
            message: None,
            agent: None,
        }
    }

    /// Runs `test` in the simulation of seed 1.
    fn simulated<F: Future<Output = ()> + 'static>(test: impl FnOnce(SimEnv) -> F + 'static) {
        let mut sim = SimBuilder::new(1).build();
        sim.client("test", move |env: SimEnv| async move {
            test(env).await;
            Ok(())
        })
        .unwrap();
        sim.run().unwrap();
    }

    #[test]
    fn a_batch_takes_the_lands_back_from_merging_first_then_the_others_in_their_order() {
        let back = |n: &u32| [12, 14].contains(n);
        let mut waiting: VecDeque<u32> = (10..15).collect();
        assert_eq!(next_batch(&mut waiting, 3, back), [12, 14, 10]);
        assert_eq!(waiting, [11, 13]);
        assert_eq!(next_batch(&mut waiting, 3, back), [11, 13]);
        assert!(waiting.is_empty());
        let mut waiting: VecDeque<u32> = (10..15).collect();
        assert_eq!(next_batch(&mut waiting, 1, back), [12]);
        assert_eq!(waiting, [10, 11, 13, 14]);
    }

    #[test]
    fn lands_queued_at_once_land_in_one_batch_each_answered_alone() {
        simulated(|env| async move {
            let (engine, root) = repository(&env).await;
            let landers = Arc::new(Landers::new(64, None, None));
            let engine = engine.with_lander(landers.clone());
            let mut requests = Vec::new();
            for n in 1..=4 {
                requests.push(work(&engine, &format!("w{n}"), root, &format!("f{n}"), n).await);
            }
            // One writes a file another of the batch writes; one is stale.
            requests.push(work(&engine, "clash", root, "f1", 5).await);
            let mut stale = work(&engine, "stale", root, "g", 6).await;
            stale.expected += 1;
            requests.push(stale);
            // Queued before the ref's task runs: one batch.
            let answers: Vec<LandAnswer> = requests
                .into_iter()
                .map(|request| landers.land(LandMember::new(engine.clone(), request)))
                .collect();
            assert_eq!(landers.running(), 1);
            let mut results = Vec::new();
            for answer in answers {
                results.push(answer.await.answer().unwrap());
            }
            assert_eq!(landers.sizes(), BTreeMap::from([(6, 1)]));
            let landed: Vec<&Landed> = results.iter().filter_map(|r| r.as_ref().ok()).collect();
            assert_eq!(landed.len(), 4);
            assert!(
                matches!(&results[4], Err(Error::Refused(Refusal::Land(_)))),
                "{:?}",
                results[4]
            );
            assert!(
                matches!(&results[5], Err(Error::Moved { now: Some(_) })),
                "{:?}",
                results[5]
            );
            // One transaction moved the ref once, from its head to the last tip.
            let main = engine
                .reference(&RefName::new("main").unwrap())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(Some(main.head), landed[3].tip());
            assert!(landed.iter().all(|one| one.before == landed[0].before));
            // Nothing waits: the task is gone.
            assert_eq!(landers.running(), 0);
        });
    }

    #[test]
    fn a_batch_takes_at_most_its_size_and_a_lander_left_idle_is_gone_then_made_again() {
        simulated(|env| async move {
            let (engine, root) = repository(&env).await;
            let landers = Arc::new(Landers::new(3, None, None));
            let engine = engine.with_lander(landers.clone());
            let mut requests = Vec::new();
            for n in 1..=7 {
                requests.push(work(&engine, &format!("w{n}"), root, &format!("f{n}"), n).await);
            }
            let answers: Vec<LandAnswer> = requests
                .into_iter()
                .map(|request| landers.land(LandMember::new(engine.clone(), request)))
                .collect();
            for answer in answers {
                answer.await.answer().unwrap().unwrap();
            }
            assert_eq!(landers.sizes(), BTreeMap::from([(1, 1), (3, 2)]));
            assert_eq!(landers.running(), 0);
            // Through the engine, which hands its lands to the landers.
            let main = engine
                .reference(&RefName::new("main").unwrap())
                .await
                .unwrap()
                .unwrap();
            let request = work(&engine, "late", main.head, "late", 8).await;
            let landed = engine.land(request).await.unwrap();
            assert_eq!(landed.before, main);
            assert_eq!(landers.sizes(), BTreeMap::from([(1, 2), (3, 2)]));
            assert_eq!(landers.running(), 0);
        });
    }

    /// A merger whose every merge takes `0` of the simulation's time before its files merge,
    /// with no syntax-tree step.
    struct Slow(std::time::Duration);

    impl LandMerger for Slow {
        fn syntax(&self) -> SyntaxFuture {
            let takes = self.0;
            Box::pin(async move {
                tokio::time::sleep(takes).await;
                None
            })
        }
    }

    /// Lands `requests` on `engine` at once, each in a task of its own: how long after
    /// `start` the last answered.
    async fn all_at_once<M: MetaBackend + 'static>(
        engine: &TestEngine<M>,
        requests: Vec<LandRequest>,
        start: tokio::time::Instant,
    ) -> std::time::Duration {
        let mut lands = Vec::new();
        for request in requests {
            let engine = engine.clone();
            lands.push(tokio::spawn(async move { engine.land(request).await }));
        }
        for land in lands {
            land.await.unwrap().unwrap();
        }
        start.elapsed()
    }

    #[test]
    fn a_slow_merge_holds_back_no_other_land_of_the_ref() {
        simulated(|env| async move {
            const MERGE: std::time::Duration = std::time::Duration::from_secs(10);
            let (engine, root) = repository(&env).await;
            let landers = Arc::new(Landers::new(64, None, None));
            let engine = engine
                .with_lander(landers.clone())
                .with_merger(Arc::new(Slow(MERGE)));
            // A stack that changes the file the ref changed meanwhile: merged, for ten
            // seconds of the simulation.
            let slow = work(&engine, "slow", root, "base", 1).await;
            let moved = work(&engine, "mover", root, "base", 2).await;
            engine.land(moved).await.unwrap();
            let mut first = Vec::new();
            let mut then = Vec::new();
            for n in 0..100 {
                first.push(work(&engine, &format!("d{n}"), root, &format!("f{n}"), 3).await);
                then.push(work(&engine, &format!("e{n}"), root, &format!("g{n}"), 4).await);
            }
            // A hundred lands alone, then a hundred while the slow land merges.
            let alone = all_at_once(&engine, first, tokio::time::Instant::now()).await;
            let start = tokio::time::Instant::now();
            let slow = tokio::spawn({
                let engine = engine.clone();
                async move { (engine.land(slow).await, start.elapsed()) }
            });
            // The slow land is in its merge before the others come.
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            let beside = all_at_once(&engine, then, tokio::time::Instant::now()).await;
            let (answer, slow_took) = slow.await.unwrap();
            // The one line of the file, changed on both sides, does not merge.
            assert!(
                matches!(&answer, Err(Error::Refused(Refusal::Land(why)))
                    if matches!(&**why, LandRefusal::Conflicts(_))),
                "{answer:?}"
            );
            assert!(slow_took >= MERGE, "{slow_took:?}");
            assert!(
                beside < MERGE / 2 && beside <= alone * 3 / 2,
                "the lands took {beside:?} beside a merge of ten seconds, {alone:?} alone"
            );
        });
    }

    /// A repository whose writes go through a coalescer, on a disk whose every sync takes
    /// [`SYNC`]: so that a batch waits that long for its barrier.
    async fn held_back(
        env: &SimEnv,
    ) -> (
        Engine<SimEnv, crate::durable::Objects<SimEnv>, impl MetaBackend>,
        ChangesetId,
        Arc<Coalescer<SimEnv>>,
    ) {
        let local = Local::init(env.clone(), Path::new("/repo"), Options::default())
            .await
            .unwrap();
        let coalescer = Coalescer::new("repo", local);
        let (engine, _) = Engine::init(env.clone(), coalescer.objects(), coalescer.meta())
            .await
            .unwrap();
        engine
            .put_contents((0..10).map(content).collect())
            .await
            .unwrap();
        let (bytes, root) = changeset(None, "base", 0);
        engine.put_changesets(vec![bytes]).await.unwrap();
        engine
            .make_ref(&RefName::new("main").unwrap(), root, RefRules::default())
            .await
            .unwrap();
        (engine, root, coalescer)
    }

    const SYNC: std::time::Duration = std::time::Duration::from_secs(2);

    /// Whether `answer` answered at once as a land whose task stopped.
    async fn stopped(answer: LandAnswer) -> bool {
        let answered = tokio::time::timeout(std::time::Duration::from_millis(1), answer).await;
        matches!(
            answered.map(LandOutcome::answer),
            Ok(Some(Err(Error::Refused(Refusal::ChangedDuringCall))))
        )
    }

    #[test]
    fn a_land_whose_task_is_cut_is_answered_and_its_queue_leaves() {
        let mut sim = SimBuilder::new(1)
            .duration(std::time::Duration::from_secs(3600))
            .build();
        sim.client("test", |env: SimEnv| async move {
            let (engine, root, coalescer) = held_back(&env).await;
            let tasks = Arc::new(Tasks::new());
            let landers = Arc::new(Landers::new(2, Some(coalescer), Some(Arc::clone(&tasks))));
            let engine = engine.with_lander(landers.clone());
            let mut requests = Vec::new();
            for n in 1..=6 {
                requests.push(work(&engine, &format!("w{n}"), root, &format!("f{n}"), n).await);
            }
            let late = requests.pop().unwrap();
            // A batch of two waits for its barrier, three lands behind it, as the
            // repository's tasks are cut.
            let answers: Vec<LandAnswer> = requests
                .into_iter()
                .map(|request| landers.land(LandMember::new(engine.clone(), request)))
                .collect();
            tokio::time::sleep(SYNC / 10).await;
            assert_eq!(landers.sizes(), BTreeMap::from([(2, 1)]));
            tasks.end(Some(tokio::time::Instant::now())).await;
            assert_eq!(landers.running(), 0, "the queue of the task cut stayed");
            for (n, answer) in answers.into_iter().enumerate() {
                assert!(stopped(answer).await, "land {n} was not answered at once");
            }
            // Once the set ended, a land is answered at once, and leaves no queue.
            let answer = landers.land(LandMember::new(engine.clone(), late));
            assert!(
                stopped(answer).await,
                "the late land was not answered at once"
            );
            assert_eq!(landers.running(), 0, "the queue of the task refused stayed");
            Ok(())
        })
        .unwrap();
        sim.set_disk_faults(
            "test",
            DiskFaults {
                min_sync_latency: SYNC,
                max_sync_latency: SYNC,
                ..DiskFaults::default()
            },
        )
        .unwrap();
        sim.run().unwrap();
    }
}
