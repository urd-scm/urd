//! Many lands at once that change one file, each its own lines, through a lander that lands
//! in batches as a server's does: each merged outside its round once, then merged again
//! inside the round when what landed meanwhile changed the file, so that none is answered
//! `busy`, and each merge replays from the stack's base, the stack and what it landed on; a
//! member back from merging lands before the members that came before it; past the round's
//! time, or the file's, the member goes back to merge outside, as it always did.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::expect_used,
    reason = "tests, which panic on a failure"
)]

use crate::common;

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use common::rules::check_rules;
use common::{Clock, EPOCH_MILLIS, MemEngine, Repo, changes, changeset, encoded, path, run};
use tokio::sync::{Notify, mpsc, oneshot};
use urd_engine::{
    Error, LandAnswer, LandLimits, LandMember, LandMerger, LandOutcome, LandRefusal, LandRequest,
    Landed, Lander, RefName, RefRules, Refusal, RepoApi, SyntaxFuture, WorkspaceName,
};
use urd_meta::MetaBackend;
use urd_store::ObjectBackend;
use urd_text::Ladder;
use urd_types::changeset::{Changeset, FileChange, FileKind};
use urd_types::id::{ChangeId, ChangesetId, ContentId};
use urd_types::tree::Entry;

/// The manifest every stack of these tests changes a line of.
const MANIFEST: &str = "Cargo.toml";

/// The lines of the manifest.
const LINES: usize = 200;

/// When the lands of these tests happen.
const LAND_MILLIS: i64 = EPOCH_MILLIS + 86_400_000;

fn main_ref() -> RefName {
    RefName::new("main").unwrap()
}

fn ws(name: &str) -> WorkspaceName {
    WorkspaceName::new(name).unwrap()
}

fn text(bytes: &[u8]) -> FileChange {
    FileChange::Change {
        content: ContentId::of(bytes),
        size: bytes.len() as u64,
        kind: FileKind::Regular,
        copy_from: None,
    }
}

/// The manifest with line `1 + 2n` of each `n` of `lines` set to its value: two lines
/// apart, no two stacks' lines touch, and each merges by lines.
fn manifest(lines: &[(usize, &str)]) -> Vec<u8> {
    let mut all: Vec<String> = (0..LINES).map(|n| format!("dep{n:03} = \"0\"")).collect();
    for (n, value) in lines {
        all[1 + 2 * n] = format!("dep{:03} = \"{value}\"", 1 + 2 * n);
    }
    let mut text = String::from("[dependencies]\n");
    for line in all {
        writeln!(text, "{line}").unwrap();
    }
    text.into_bytes()
}

/// A repository whose `main` is at a first changeset of `files`.
pub(crate) async fn repository(files: &[(&str, Vec<u8>)]) -> (Repo, ChangesetId) {
    let repo = Repo::new().await;
    repo.engine
        .put_contents(files.iter().map(|(_, bytes)| bytes.clone()).collect())
        .await
        .unwrap();
    let root = changeset(
        &[],
        changes(files.iter().map(|(name, bytes)| (*name, text(bytes)))),
        EPOCH_MILLIS,
    );
    let (bytes, root_id) = encoded(&root);
    let default = WorkspaceName::default_workspace();
    let version = repo
        .engine
        .workspace(&default)
        .await
        .unwrap()
        .unwrap()
        .version;
    repo.engine
        .create_changesets(&default, vec![bytes], version)
        .await
        .unwrap();
    repo.engine
        .make_ref(&main_ref(), root_id, RefRules::default())
        .await
        .unwrap();
    repo.clock.set(LAND_MILLIS);
    (repo, root_id)
}

/// Makes the workspace `name` at `base` with one changeset writing `files`: the request
/// that lands it onto `main`.
pub(crate) async fn work(
    engine: &MemEngine,
    name: &str,
    base: ChangesetId,
    files: Vec<(&str, Vec<u8>)>,
    millis: i64,
) -> LandRequest {
    engine
        .put_contents(files.iter().map(|(_, bytes)| bytes.clone()).collect())
        .await
        .unwrap();
    let info = engine
        .make_workspace(&ws(name), Some(base), None)
        .await
        .unwrap();
    let mut made: Changeset = changeset(
        &[base],
        changes(files.iter().map(|(file, bytes)| (*file, text(bytes)))),
        millis,
    );
    made.message = format!("work of {name}");
    let mut id = [0; 16];
    id[..8].copy_from_slice(&millis.to_be_bytes());
    made.change_id = Some(ChangeId::from_bytes(id));
    let (bytes, _) = encoded(&made);
    let created = engine
        .create_changesets(&ws(name), vec![bytes], info.version)
        .await
        .unwrap();
    LandRequest {
        workspace: ws(name),
        expected: created.version,
        onto: main_ref(),
        squash: false,
        message: None,
        agent: None,
    }
}

/// Moves `main` forward by a changeset of `files` made elsewhere: what landed meanwhile.
pub(crate) async fn advance(engine: &MemEngine, files: Vec<(&str, Vec<u8>)>, millis: i64) {
    engine
        .put_contents(files.iter().map(|(_, bytes)| bytes.clone()).collect())
        .await
        .unwrap();
    let now = engine.reference(&main_ref()).await.unwrap().unwrap();
    let made = changeset(
        &[now.head],
        changes(files.iter().map(|(file, bytes)| (*file, text(bytes)))),
        millis,
    );
    let (bytes, id) = encoded(&made);
    engine.put_changesets(vec![bytes]).await.unwrap();
    engine.move_ref(&main_ref(), id, now.version).await.unwrap();
}

/// The bytes of the file at `name` in the tree of `at`.
async fn bytes(engine: &MemEngine, at: ChangesetId, name: &str) -> Vec<u8> {
    let Some(Entry::File { content, .. }) = engine.entry(at, &path(name)).await.unwrap() else {
        panic!("no file at {name}");
    };
    engine.read_content(content).await.unwrap().unwrap()
}

/// What runs before a merger gives the syntax-tree merge of a land: given how many lands
/// it has served, this one counted.
pub(crate) type Before =
    Box<dyn Fn(usize) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

/// A merger with no syntax-tree step that counts the lands it serves, each a merge outside
/// the round, and runs `before` for each.
pub(crate) struct Counted {
    served: Arc<AtomicUsize>,
    before: Before,
}

impl LandMerger for Counted {
    fn syntax(&self) -> SyntaxFuture {
        let served = self.served.fetch_add(1, Ordering::SeqCst) + 1;
        let before = (self.before)(served);
        Box::pin(async move {
            before.await;
            None
        })
    }
}

/// A merger that counts the merges outside the round and runs `before` for each: it, and
/// its count.
pub(crate) fn counted(before: Before) -> (Arc<Counted>, Arc<AtomicUsize>) {
    let served = Arc::new(AtomicUsize::new(0));
    let merger = Arc::new(Counted {
        served: Arc::clone(&served),
        before,
    });
    (merger, served)
}

/// A land waiting for its batch, and where its answer goes.
type Waiting<O, M> = (LandMember<Clock, O, M>, oneshot::Sender<LandOutcome>);

/// A lander as a server's: a task that takes what waits and lands it in one batch, each
/// batch after the last; first waiting for as many lands as each of `sizes` says,
/// then taking what waits, up to 64. Each land it takes in is told on `arrived`.
struct Batches<O, M> {
    queue: mpsc::UnboundedSender<Waiting<O, M>>,
}

impl<O: ObjectBackend, M: MetaBackend> Batches<O, M> {
    fn start(sizes: Vec<usize>, arrived: Option<mpsc::UnboundedSender<String>>) -> Arc<Self> {
        let (queue, taken) = mpsc::unbounded_channel::<Waiting<O, M>>();
        // On the test's own thread: a task over the engine whose future the compiler can't
        // show to be `Send` for every lifetime, which only `spawn` needs.
        tokio::task::spawn_local(batches(sizes.into(), arrived, taken));
        Arc::new(Self { queue })
    }
}

/// Takes `one` in among `waiting`, told on `arrived`.
fn receive<O, M>(
    arrived: Option<&mpsc::UnboundedSender<String>>,
    waiting: &mut Vec<Waiting<O, M>>,
    one: Waiting<O, M>,
) {
    if let Some(arrived) = arrived {
        drop(arrived.send(one.0.request.workspace.to_string()));
    }
    waiting.push(one);
}

/// The task of [`Batches`].
async fn batches<O: ObjectBackend, M: MetaBackend>(
    mut sizes: VecDeque<usize>,
    arrived: Option<mpsc::UnboundedSender<String>>,
    mut taken: mpsc::UnboundedReceiver<Waiting<O, M>>,
) {
    let mut waiting: Vec<Waiting<O, M>> = Vec::new();
    loop {
        if waiting.is_empty() {
            let Some(one) = taken.recv().await else {
                return;
            };
            receive(arrived.as_ref(), &mut waiting, one);
        }
        while let Ok(one) = taken.try_recv() {
            receive(arrived.as_ref(), &mut waiting, one);
        }
        if let Some(size) = sizes.pop_front() {
            while waiting.len() < size {
                let Some(one) = taken.recv().await else {
                    return;
                };
                receive(arrived.as_ref(), &mut waiting, one);
            }
        }
        let batch: Vec<Waiting<O, M>> = waiting.drain(..waiting.len().min(64)).collect();
        let (members, answers): (Vec<_>, Vec<_>) = batch.into_iter().unzip();
        let engine = members[0].engine.clone();
        let outcomes = engine.land_batch(&main_ref(), members).await;
        for (answer, outcome) in answers.into_iter().zip(outcomes) {
            drop(answer.send(outcome));
        }
    }
}

impl<O: ObjectBackend, M: MetaBackend> Lander<Clock, O, M> for Batches<O, M> {
    fn land(&self, member: LandMember<Clock, O, M>) -> LandAnswer {
        let (answer, answered) = oneshot::channel();
        drop(self.queue.send((member, answer)));
        Box::pin(async move {
            answered.await.unwrap_or_else(|_| {
                LandOutcome::answered(Err(Error::Refused(Refusal::ChangedDuringCall)))
            })
        })
    }
}

/// Runs `future` as [`run`] does, where the lander's task runs beside it.
fn run_local<T>(future: impl Future<Output = T>) -> T {
    run(tokio::task::LocalSet::new().run_until(future))
}

/// Whether `answer` is the refusal `busy`.
fn busy(answer: &Result<Landed, Error>) -> bool {
    matches!(answer, Err(Error::Refused(Refusal::Land(why))) if **why == LandRefusal::Busy)
}

#[test]
fn a_file_every_land_changes_a_line_of_lands_from_all_and_each_merge_replays() {
    run_local(async {
        const LANDS: usize = 40;
        const DISJOINT: usize = 20;
        let (repo, root) =
            repository(&[(MANIFEST, manifest(&[])), ("README", b"r\n".to_vec())]).await;
        let (merger, served) = counted(Box::new(|_| Box::pin(async {})));
        let engine = repo
            .engine
            .clone()
            .with_merger(merger)
            .with_lander(Batches::start(Vec::new(), None));
        let mut requests = Vec::new();
        for n in 0..LANDS {
            let value = format!("{n}.1");
            let files = vec![(MANIFEST, manifest(&[(n, &value)]))];
            let millis = 100 + i64::try_from(n).unwrap();
            requests.push(work(&engine, &format!("m{n}"), root, files, millis).await);
        }
        for n in 0..DISJOINT {
            let (file, millis) = (format!("own/{n}"), 200 + i64::try_from(n).unwrap());
            let files = vec![(file.as_str(), format!("{n}\n").into_bytes())];
            requests.push(work(&engine, &format!("d{n}"), root, files, millis).await);
        }
        let mut tasks = Vec::new();
        for request in requests.clone() {
            let engine = engine.clone();
            tasks.push(tokio::spawn(async move { engine.land(request).await }));
        }
        let mut answers = Vec::new();
        for task in tasks {
            answers.push(task.await.unwrap());
        }
        let busy_lands = answers.iter().filter(|answer| busy(answer)).count();
        assert_eq!(busy_lands, 0, "lands answered busy: {answers:#?}");
        let landed: Vec<&Landed> = answers.iter().map(|a| a.as_ref().unwrap()).collect();
        // Each merged outside at most once: what changed since, the round merged.
        assert!(
            served.load(Ordering::SeqCst) < LANDS,
            "{} merges outside for {LANDS} lands",
            served.load(Ordering::SeqCst)
        );
        // The head holds every line.
        let head = engine.reference(&main_ref()).await.unwrap().unwrap().head;
        let values: Vec<String> = (0..LANDS).map(|n| format!("{n}.1")).collect();
        let all: Vec<(usize, &str)> = values.iter().map(String::as_str).enumerate().collect();
        assert_eq!(bytes(&engine, head, MANIFEST).await, manifest(&all));
        // Each merge replays: the ladder on the base, the stack's version and the version
        // it landed on gives what it landed, by the step it recorded.
        let base = manifest(&[]);
        for (n, one) in landed.iter().take(LANDS).enumerate() {
            let tip = one.tip().unwrap();
            let parent = engine.changesets(&[tip]).await.unwrap()[0]
                .as_ref()
                .unwrap()
                .parents[0];
            let theirs = bytes(&engine, parent, MANIFEST).await;
            let ours = manifest(&[(n, &values[n])]);
            let resolution = Ladder::default()
                .resolve(MANIFEST, &base, &ours, &theirs)
                .unwrap();
            let step = resolution.settled().iter().map(|s| s.step).max();
            assert_eq!(
                resolution.content().as_deref(),
                Some(bytes(&engine, tip, MANIFEST).await.as_slice()),
                "the merge of m{n} does not replay"
            );
            let recorded: Vec<_> = one.merged.iter().map(|file| file.step).collect();
            if theirs == base {
                assert!(recorded.is_empty(), "m{n} merged nothing: {recorded:?}");
            } else {
                assert_eq!(recorded, vec![step], "m{n}");
            }
        }
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

#[test]
fn a_member_back_from_merging_lands_before_the_members_that_came_before_it() {
    run_local(async {
        let (repo, root) = repository(&[("f", ten("1", "10"))]).await;
        // The merge outside waits until the test lets it go.
        let gate = Arc::new(Notify::new());
        let merging = Arc::new(Notify::new());
        let (merger, _) = counted(Box::new({
            let (gate, merging) = (Arc::clone(&gate), Arc::clone(&merging));
            move |_| {
                let (gate, merging) = (Arc::clone(&gate), Arc::clone(&merging));
                Box::pin(async move {
                    merging.notify_one();
                    gate.notified().await;
                })
            }
        }));
        let (arrived, mut arrivals) = mpsc::unbounded_channel();
        // A batch of the first land alone; then one of three.
        let lander = Batches::start(vec![1, 3], Some(arrived));
        let engine = repo.engine.clone().with_merger(merger).with_lander(lander);
        let a = work(&engine, "a", root, vec![("f", ten("one", "10"))], 10).await;
        let b = work(&engine, "b", root, vec![("g", b"g\n".to_vec())], 11).await;
        let c = work(&engine, "c", root, vec![("h", b"h\n".to_vec())], 12).await;
        advance(&engine, vec![("f", ten("1", "ten"))], 20).await;
        let land = |request: LandRequest| {
            let engine = engine.clone();
            tokio::spawn(async move { engine.land(request).await })
        };
        let a = land(a);
        merging.notified().await;
        assert_eq!(arrivals.recv().await.unwrap(), "a");
        // Two lands queued while the first merges.
        let (b, c) = (land(b), land(c));
        assert_eq!(arrivals.recv().await.unwrap(), "b");
        assert_eq!(arrivals.recv().await.unwrap(), "c");
        gate.notify_one();
        let (a, b, c) = (
            a.await.unwrap().unwrap(),
            b.await.unwrap().unwrap(),
            c.await.unwrap().unwrap(),
        );
        assert_eq!(arrivals.recv().await.unwrap(), "a");
        // One transaction; the member back from merging first.
        assert_eq!((&a.before, &a.after), (&b.before, &b.after));
        assert_eq!(c.before, a.before);
        let parent = |landed: &Landed| {
            let tip = landed.tip().unwrap();
            let engine = engine.clone();
            async move {
                engine.changesets(&[tip]).await.unwrap()[0]
                    .as_ref()
                    .unwrap()
                    .parents[0]
            }
        };
        assert_eq!(parent(&a).await, a.before.head);
        assert_eq!(parent(&b).await, a.tip().unwrap());
        assert_eq!(parent(&c).await, b.tip().unwrap());
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

/// The version of `f` in the tests of merging again: ten lines, the first `first` and the
/// last `last`.
pub(crate) fn ten(first: &str, last: &str) -> Vec<u8> {
    let mut text = format!("{first}\n");
    for n in 2..10 {
        writeln!(text, "{n}").unwrap();
    }
    writeln!(text, "{last}").unwrap();
    text.into_bytes()
}

/// Lands a stack that changes the first line of `f` onto a ref that changed its last, the
/// ref changing it again while the land merges outside, with the limits `limits` and the
/// clock moving `tick` at each reading during the land: the answer, and the merges outside.
async fn land_while_the_ref_moves_once(
    limits: LandLimits,
    tick: Duration,
) -> (Result<Landed, Error>, usize, MemEngine) {
    let (repo, root) = repository(&[("f", ten("1", "10"))]).await;
    let moving = repo.engine.clone();
    let (merger, served) = counted(Box::new(move |served| {
        let moving = moving.clone();
        Box::pin(async move {
            if served == 1 {
                advance(&moving, vec![("f", ten("1", "ten-1"))], 50).await;
            }
        })
    }));
    let engine = repo
        .engine
        .clone()
        .with_merger(merger)
        .with_land_limits(limits);
    let request = work(&engine, "w", root, vec![("f", ten("one", "10"))], 30).await;
    advance(&engine, vec![("f", ten("1", "ten-0"))], 40).await;
    repo.clock.tick(tick);
    let answer = engine.land(request).await;
    repo.clock.tick(Duration::ZERO);
    (answer, served.load(Ordering::SeqCst), engine)
}

#[test]
fn a_file_the_ref_changed_again_while_it_merged_is_merged_again_in_the_round_unless_past_its_time()
{
    run(async {
        // Within the round's time: merged again in the round, no second merge outside.
        let (answer, served, engine) =
            land_while_the_ref_moves_once(LandLimits::default(), Duration::ZERO).await;
        let landed = answer.unwrap();
        assert_eq!(served, 1);
        assert_eq!(
            bytes(&engine, landed.tip().unwrap(), "f").await,
            ten("one", "ten-1")
        );
        assert_eq!(landed.merged.len(), 1);
        assert_eq!(landed.merged[0].step, None);
        // The round has no time for it: back to merge outside, as before.
        let none = LandLimits {
            round_merge: Duration::ZERO,
            ..LandLimits::default()
        };
        let (answer, served, engine) = land_while_the_ref_moves_once(none, Duration::ZERO).await;
        let landed = answer.unwrap();
        assert_eq!(served, 2);
        assert_eq!(
            bytes(&engine, landed.tip().unwrap(), "f").await,
            ten("one", "ten-1")
        );
        // The file's merge takes longer than a file may: back too.
        let (answer, served, engine) =
            land_while_the_ref_moves_once(LandLimits::default(), Duration::from_millis(5)).await;
        let landed = answer.unwrap();
        assert_eq!(served, 2);
        assert_eq!(
            bytes(&engine, landed.tip().unwrap(), "f").await,
            ten("one", "ten-1")
        );
    });
}
