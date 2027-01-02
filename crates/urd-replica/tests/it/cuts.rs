//! Power cuts while two store nodes write and run rounds: after the restart, each digest
//! a node keeps equals one computed again by a scan of what it holds, and the rounds bring
//! both nodes to the union of what was answered. Half-way to each cut the node closes its
//! repository cleanly, as it does when stopped, so a cut can also meet digests that a
//! clean close wrote and the opening after it marked as no longer whole.

use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::rc::Rc;
use std::time::Duration;

use urd_env::sim::{CrashMode, DiskFaults, Sim, SimBuilder, SimEnv};
use urd_local::Options;
use urd_replica::{
    BoardTransport, Bug, Entropy, FixedMap, Map, Member, NodeId, Request, Response, StoreNode,
    StoreService, Switchboard, Transport,
};
use urd_store::{Namespace, Put};
use urd_types::Hash;

use crate::support::{Object, entropy, node, repo};

type Boot = Pin<Box<dyn Future<Output = std::io::Result<()>>>>;

/// The settings of the nodes: rounds every 300 ms.
fn config() -> Entropy {
    Entropy {
        every: Duration::from_millis(300),
        timeout: Duration::from_secs(2),
        ..entropy()
    }
}

/// What the writer had answered: each object by at least one node, and each record.
#[derive(Default)]
struct Answered {
    objects: BTreeSet<Hash>,
    records: BTreeSet<Vec<u8>>,
    done: bool,
}

/// The software of store node `n`, at each boot, with the deliberate bug `bug`; at its
/// first boot it closes its repositories cleanly after `close_at`, if given.
fn store(
    n: u64,
    board: &Switchboard,
    map: &FixedMap,
    bug: Option<Bug>,
    close_at: Option<Duration>,
) -> impl Fn(SimEnv) -> Boot + 'static {
    let (board, map) = (board.clone(), map.clone());
    let boots = Rc::new(Cell::new(0u32));
    move |env| {
        let (board, map) = (board.clone(), map.clone());
        boots.set(boots.get() + 1);
        let close_at = close_at.filter(|_| boots.get() == 1);
        Box::pin(async move {
            let root = PathBuf::from(format!("/n{n}"));
            let store = StoreNode::open(env, node(n), &root, Options::default())
                .await
                .unwrap()
                .with_entropy(map, board.transport(node(n)), config());
            let store = match bug {
                Some(bug) => store.with_bug(bug),
                None => store,
            };
            tokio::spawn(urd_replica::serve(
                board.attach(node(n)),
                StoreService::new(store.clone()),
            ));
            if let Some(at) = close_at {
                let closing = store.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(at).await;
                    closing.close().await;
                });
            }
            store.run_entropy().await;
            Ok(())
        })
    }
}

/// Writes 60 objects and 20 records, each to node 1, node 2 or both, a call at a time,
/// and notes what some node answered.
async fn write(caller: BoardTransport, answered: Rc<RefCell<Answered>>) {
    tokio::time::sleep(Duration::from_millis(2)).await;
    for n in 0..80u64 {
        let to: &[u64] = match n % 3 {
            0 => &[1],
            1 => &[2],
            _ => &[1, 2],
        };
        for &at in to {
            if n < 60 {
                let object = Object::numbered(n, 200 + 37 * usize::try_from(n).unwrap());
                let request = Request::Put {
                    repo: repo(),
                    ns: Namespace::PUBLIC.clone(),
                    frames: vec![object.frame()],
                    hint: None,
                };
                if let Ok(Response::Put(answers)) = caller.call(node(at), request).await
                    && matches!(answers[..], [Ok(Put::Stored | Put::AlreadyThere)])
                {
                    answered.borrow_mut().objects.insert(object.id);
                }
            } else {
                let key = format!("key {n}").into_bytes();
                let request = Request::SetRecords {
                    repo: repo(),
                    records: vec![(key.clone(), vec![7; 40])],
                    provisional: false,
                };
                if let Ok(Response::Set(Ok(_))) = caller.call(node(at), request).await {
                    answered.borrow_mut().records.insert(key);
                }
            }
            tokio::time::sleep(Duration::from_millis(3)).await;
        }
    }
    answered.borrow_mut().done = true;
}

/// Asks node `n` for `request`, until it answers.
async fn ask(caller: &BoardTransport, n: NodeId, request: Request) -> Response {
    loop {
        match caller.call(n, request.clone()).await {
            Ok(answer) => return answer,
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
}

/// What the checks found broken once rounds ran after the writes: digests that differ from
/// a scan, and what a node lacks of what was answered.
async fn check(
    caller: BoardTransport,
    answered: Rc<RefCell<Answered>>,
    broke: Rc<RefCell<Vec<String>>>,
) {
    tokio::time::sleep(Duration::from_secs(3)).await;
    for n in [node(1), node(2)] {
        match ask(&caller, n, Request::Audit).await {
            Response::Audit(differ) => broke.borrow_mut().extend(differ),
            other => broke
                .borrow_mut()
                .push(format!("node {n} audited as {other:?}")),
        }
        let ids: Vec<Hash> = answered.borrow().objects.iter().copied().collect();
        let request = Request::Has {
            repo: repo(),
            ns: Namespace::PUBLIC.clone(),
            ids,
        };
        if let Response::Held(held) = ask(&caller, n, request).await {
            let lacks = held.iter().filter(|yes| !**yes).count();
            if lacks > 0 {
                broke
                    .borrow_mut()
                    .push(format!("node {n} lacks {lacks} objects answered"));
            }
        }
        let keys: Vec<Vec<u8>> = answered.borrow().records.iter().cloned().collect();
        if let Response::Records(values) =
            ask(&caller, n, Request::GetRecords { repo: repo(), keys }).await
        {
            let lacks = values.iter().filter(|v| v.is_none()).count();
            if lacks > 0 {
                broke
                    .borrow_mut()
                    .push(format!("node {n} lacks {lacks} records answered"));
            }
        }
    }
}

/// Runs the two nodes and the writer, closes node 1's repository cleanly half-way to `cut`,
/// cuts its power after `cut` of simulated time, restarts it, and checks once the writes
/// are done: what broke.
fn cut_at(cut: Duration, mode: CrashMode, bug: Option<Bug>) -> Vec<String> {
    let seed = 60 + u64::try_from(cut.as_millis()).unwrap();
    let mut sim = SimBuilder::new(seed)
        .duration(Duration::from_secs(600))
        .build();
    let board = Switchboard::new();
    let members = (1..=2)
        .map(|n| Member::store(node(n), 100, format!("d{n}")))
        .collect();
    let map = FixedMap::new(Map::new(1, members).unwrap());
    for n in [1, 2] {
        let close_at = (n == 1).then_some(cut / 2);
        sim.host(&format!("store-{n}"), store(n, &board, &map, bug, close_at))
            .unwrap();
    }
    let faults = DiskFaults {
        crash_mode: mode,
        ..DiskFaults::default()
    };
    sim.set_disk_faults("store-1", faults).unwrap();
    let answered: Rc<RefCell<Answered>> = Rc::default();
    let (caller, written) = (board.transport(node(100)), answered.clone());
    sim.client("writer", move |_env| {
        let (caller, written) = (caller.clone(), written.clone());
        async move {
            write(caller, written).await;
            Ok(())
        }
    })
    .unwrap();
    sim.run_for(cut).unwrap();
    sim.crash("store-1").unwrap();
    board.detach(node(1));
    sim.restart("store-1").unwrap();
    finish(&mut sim, &board, &answered)
}

/// Lets the writer finish, then runs the checks: what broke.
fn finish(sim: &mut Sim<'_>, board: &Switchboard, answered: &Rc<RefCell<Answered>>) -> Vec<String> {
    while !answered.borrow().done {
        sim.run_for(Duration::from_millis(100)).unwrap();
    }
    let broke: Rc<RefCell<Option<Vec<String>>>> = Rc::default();
    let (caller, answered, found) = (board.transport(node(101)), answered.clone(), broke.clone());
    sim.client("check", move |_env| {
        let (caller, answered, found) = (caller.clone(), answered.clone(), found.clone());
        async move {
            let seen: Rc<RefCell<Vec<String>>> = Rc::default();
            check(caller, answered, seen.clone()).await;
            *found.borrow_mut() = Some(seen.borrow().clone());
            Ok(())
        }
    })
    .unwrap();
    while broke.borrow().is_none() {
        sim.run_for(Duration::from_millis(100)).unwrap();
    }
    broke.borrow_mut().take().unwrap_or_default()
}

/// The points of the cuts: through the writes, the rounds and the pulls between them.
fn cuts() -> Vec<Duration> {
    [5, 40, 90, 170, 260, 350, 480, 640, 820, 1100]
        .into_iter()
        .map(Duration::from_millis)
        .collect()
}

#[test]
fn after_a_power_cut_at_any_point_each_digest_equals_a_scan() {
    for mode in [CrashMode::Prefix, CrashMode::AnySubset] {
        for cut in cuts() {
            let broke = cut_at(cut, mode, None);
            assert!(
                broke.is_empty(),
                "a cut at {cut:?} ({mode:?}) broke: {broke:#?}"
            );
        }
    }
}

#[test]
fn a_write_that_leaves_the_digests_as_they_were_is_caught() {
    let caught = cuts()
        .into_iter()
        .map(|cut| cut_at(cut, CrashMode::Prefix, Some(Bug::DigestNotUpdated)))
        .find(|broke| !broke.is_empty())
        .expect("a write that leaves the digests went unseen");
    assert!(
        caught.iter().any(|b| b.contains("differs from a scan")),
        "{caught:#?}"
    );
}
