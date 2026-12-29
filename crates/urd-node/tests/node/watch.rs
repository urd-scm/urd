//! The refs the daemon keeps: pushed by the server as they move, kept from one stream to the
//! next when a stream is cut, by a partition or a restart of the server.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use urd_auth::Op;
use urd_engine::{Engine, Moves, RefName, RefRules, RepoApi};
use urd_env::sim::{SimBuilder, SimEnv};
use urd_env::{Env, Net};
use urd_meta::MemMeta;
use urd_rpc::RemoteClient;
use urd_store::MemObjects;
use urd_types::id::ChangesetId;

use crate::common::{Daemon, Guarded, mono, options, until};
use crate::rpc::trees::{Made, Shape, random_tree};
use crate::rpc::{Scratch, Stores, changeset, content, encoded, path, run, write};

/// The ref every test moves.
fn main_ref() -> RefName {
    RefName::new("main").unwrap()
}

/// A changeset made known to the repository of `client`, child of `parent`, that writes
/// the file numbered `n`.
async fn known(client: &RemoteClient, parent: Option<ChangesetId>, n: u64) -> ChangesetId {
    client.put_contents(vec![content(n)]).await.unwrap();
    let changes = BTreeMap::from([(path(&format!("f{n}")), write(&content(n)))]);
    let parents: Vec<ChangesetId> = parent.into_iter().collect();
    let (bytes, id) = encoded(&changeset(&parents, changes, i64::try_from(n).unwrap()));
    assert_eq!(client.put_changesets(vec![bytes]).await.unwrap(), [id]);
    id
}

/// What the daemon keeps of `main` in the repository `mono` of `origin`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kept {
    /// Its watch is not current.
    Nothing,
    /// Its watch is current, and `main` is at this head, or missing.
    Head(Option<ChangesetId>),
}

/// What the daemon keeps of `main` in the repository `mono` of `origin`.
fn kept<E: Env>(daemon: &Daemon<E>, origin: &str) -> Kept {
    match daemon.view.refs(origin, "mono") {
        None => Kept::Nothing,
        Some(refs) => Kept::Head(
            refs.into_iter()
                .find(|(name, _)| *name == main_ref())
                .map(|(_, now)| now.head),
        ),
    }
}

#[test]
fn a_move_on_the_server_reaches_the_daemon_within_100_ms() {
    run(async {
        let scratch = Scratch::new();
        let guarded = Guarded::start(&Made::default()).await;
        let token = guarded.token(mono(), Op::Write);
        let direct = guarded
            .server
            .client(&guarded.env, "mono")
            .with_token(&token);
        let first = known(&direct, None, 1).await;
        let rules = RefRules {
            moves: Moves::Forward,
            ..RefRules::default()
        };
        let made = direct
            .make_ref(&main_ref(), first, rules.clone())
            .await
            .unwrap();
        let daemon = Daemon::start(&guarded.env, &scratch.dir.join("node"), options()).await;
        let origin = format!("http://127.0.0.1:{}", guarded.server.port);
        let through = daemon.client(&guarded.url("mono")).with_token(&token);
        assert_eq!(
            through.reference(&main_ref()).await.unwrap(),
            Some(made.clone())
        );
        // The first read starts the watch.
        assert!(
            until(Duration::from_secs(10), || async {
                kept(&daemon, &origin) == Kept::Head(Some(first))
            })
            .await,
            "the watch never got current"
        );
        let mut slowest = Duration::ZERO;
        let mut head = first;
        let mut version = made.version;
        for n in 2..12 {
            let next = known(&direct, Some(head), n).await;
            let start = tokio::time::Instant::now();
            let moved = direct.move_ref(&main_ref(), next, version).await.unwrap();
            let reached = until(Duration::from_secs(5), || async {
                kept(&daemon, &origin) == Kept::Head(Some(next))
            })
            .await;
            assert!(reached, "the move to {next} never reached the daemon");
            slowest = slowest.max(start.elapsed());
            // Read through the daemon, it is the head now.
            assert_eq!(
                through.reference(&main_ref()).await.unwrap(),
                Some(moved.clone())
            );
            let page = through.refs(None, 10).await.unwrap();
            (head, version) = (next, moved.version);
            assert_eq!(page.refs, [(main_ref(), moved)]);
        }
        assert!(
            slowest < Duration::from_millis(100),
            "a move took {slowest:?} to reach the daemon"
        );
        // A ref made later comes as well.
        let other = RefName::new("other").unwrap();
        let made = direct.make_ref(&other, first, rules).await.unwrap();
        assert!(
            until(Duration::from_secs(5), || async {
                daemon
                    .view
                    .refs(&origin, "mono")
                    .is_some_and(|refs| refs.contains(&(other.clone(), made.clone())))
            })
            .await
        );
        assert_eq!(through.reference(&other).await.unwrap(), Some(made));
        daemon.stop().await;
        guarded.server.stop().await;
    });
}

/// The port of the server in the simulation.
const PORT: u16 = 7700;

/// What the hosts of the simulation share with the test: where the test is, and what the
/// writer made.
#[derive(Clone, Default)]
struct Shared {
    /// The step the test asks the writer to take: 1 moves `main` to the second changeset,
    /// 2 to the third.
    step: Arc<Mutex<u32>>,
    /// The changesets the writer made, in order, and the step it took last.
    made: Arc<Mutex<(Vec<ChangesetId>, u32)>>,
    /// The heads of `main` the daemon's watch was current at, in order, each once.
    seen: Arc<Mutex<Vec<ChangesetId>>>,
}

/// The software of the server's host: the repository `mono` over stores that outlive a
/// restart, with the feed of its refs.
async fn serve(env: SimEnv, objects: MemObjects, meta: MemMeta) -> io::Result<()> {
    let engine = match Engine::open(env.clone(), objects.clone(), meta.clone()).await {
        Ok(engine) => engine,
        Err(_) => {
            Engine::init(env.clone(), objects.clone(), meta.clone())
                .await
                .map_err(|error| io::Error::other(error.to_string()))?
                .0
        }
    };
    let router = urd_rpc::router(Stores::new(vec![("mono", Arc::new(engine), objects)]));
    let listener = env.net().bind(PORT).await?;
    urd_rpc::serve(listener, router, std::future::pending()).await;
    Ok(())
}

/// The software of the writer: makes three changesets and `main` at the first, then moves
/// `main` to the next each time the test asks.
async fn writer(env: SimEnv, shared: Shared) -> io::Result<()> {
    let client = RemoteClient::new(&env, &format!("http://server:{PORT}/mono")).unwrap();
    // The server may not listen yet.
    let first = loop {
        match client.put_contents(vec![content(1)]).await {
            Ok(_) => break known(&client, None, 1).await,
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    };
    let second = known(&client, Some(first), 2).await;
    let third = known(&client, Some(second), 3).await;
    let rules = RefRules {
        moves: Moves::Forward,
        ..RefRules::default()
    };
    client.make_ref(&main_ref(), first, rules).await.unwrap();
    *shared.made.lock().unwrap() = (vec![first, second, third], 0);
    for (step, to) in [(1, second), (2, third)] {
        while *shared.step.lock().unwrap() < step {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // The server may be restarting.
        loop {
            let now = client.reference(&main_ref()).await;
            if let Ok(Some(now)) = now
                && client.move_ref(&main_ref(), to, now.version).await.is_ok()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        shared.made.lock().unwrap().1 = step;
    }
    Ok(())
}

#[test]
fn a_cut_watch_is_opened_again_and_resumes_from_the_heads_as_they_are() {
    let mut sim = SimBuilder::new(51)
        .tick(Duration::from_millis(1))
        .duration(Duration::from_mins(30))
        .build();
    let (objects, meta) = (MemObjects::new(), MemMeta::new());
    sim.host("server", move |env| {
        serve(env, objects.clone(), meta.clone())
    })
    .unwrap();
    let shared = Shared::default();
    let writing = shared.clone();
    sim.client("writer", move |env| writer(env, writing))
        .unwrap();
    let watching = shared.clone();
    let done = Rc::new(Cell::new(false));
    let finished = Rc::clone(&done);
    sim.client("test", move |env| async move {
        let made = loop {
            let made = watching.made.lock().unwrap().0.clone();
            if !made.is_empty() {
                break made;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        let daemon = Daemon::start(&env, Path::new("/node"), options()).await;
        let through = daemon.client(&format!("http://server:{PORT}/mono"));
        through.reference(&main_ref()).await.unwrap();
        let origin = format!("http://server:{PORT}");
        // Every head the watch is current at, until the last.
        while watching.seen.lock().unwrap().last() != made.last() {
            if let Kept::Head(Some(head)) = kept(&daemon, &origin) {
                let mut seen = watching.seen.lock().unwrap();
                if seen.last() != Some(&head) {
                    seen.push(head);
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        daemon.stop().await;
        finished.set(true);
        Ok(())
    })
    .unwrap();
    let seen = |count: usize| shared.seen.lock().unwrap().len() >= count;
    // The watch gets current at the first changeset.
    while !seen(1) {
        sim.step().unwrap();
    }
    // Cut from the server, the daemon misses the move to the second; once the cut is
    // repaired, the stream it held stays silent, and it opens another.
    sim.partition("test", "server").unwrap();
    *shared.step.lock().unwrap() = 1;
    while shared.made.lock().unwrap().1 < 1 {
        sim.step().unwrap();
    }
    sim.run_for(Duration::from_secs(5)).unwrap();
    sim.repair("test", "server").unwrap();
    let cut = sim.elapsed();
    while !seen(2) {
        sim.step().unwrap();
    }
    let resumed = sim.elapsed().saturating_sub(cut);
    assert!(
        resumed < Duration::from_mins(1),
        "resumed {resumed:?} after the repair"
    );
    // The server restarts, and `main` moves meanwhile: the daemon opens a stream again.
    sim.restart("server").unwrap();
    *shared.step.lock().unwrap() = 2;
    while !done.get() {
        sim.step().unwrap();
    }
    let made = shared.made.lock().unwrap().0.clone();
    assert_eq!(*shared.seen.lock().unwrap(), made);
}

#[test]
fn a_tree_is_fetched_through_the_daemon_while_its_watch_runs() {
    // The watch shares the daemon's connection upstream with the fetches.
    run(async {
        let scratch = Scratch::new();
        let made = random_tree(52, Shape::default());
        let guarded = Guarded::start(&made).await;
        let token = guarded.token(mono(), Op::Read);
        let daemon = Daemon::start(&guarded.env, &scratch.dir.join("node"), options()).await;
        let through = daemon.client(&guarded.url("mono")).with_token(&token);
        assert_eq!(through.reference(&main_ref()).await.unwrap(), None);
        let into = MemObjects::new();
        through
            .objects()
            .fetch(made.root, &into, urd_rpc::Trees::Auto)
            .await
            .unwrap();
        crate::common::holds_all(&into, &made).await;
        daemon.stop().await;
        guarded.server.stop().await;
    });
}
