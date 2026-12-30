//! Fetching a tree and its contents into a store: through one expansion or level by level,
//! the store ends with every object of the tree, each checked against its id; a fetch
//! interrupted anywhere keeps what it wrote, and the next one completes it without fetching
//! any of that again; a wrong frame is refused and nothing of it stored; a server that
//! lacks objects has them named, once the rest is fetched; a client that reads slowly
//! slows the server, whose memory stays bounded. Over the loopback, then in the
//! simulation, where the server crashes during a fetch.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::cast_precision_loss,
    reason = "tests"
)]

use crate::common;

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::trees::{
    Compressed, Counting, Made, Rng, Shape, Spoil, Tampered, compressed, random_tree,
};
use common::{Repo, Server, run};
use urd_engine::{Engine, Initialised};
use urd_env::sim::Sim;
use urd_env::{Env, Net, RealEnv};
use urd_meta::MemMeta;
use urd_rpc::{FetchProgress, Fetched, ObjectsError, RemoteClient, Trees, Wrong};
use urd_store::{Fault, Faulty, MemObjects, ObjectBackend};
use urd_types::Hash;
use urd_types::frame::{self, Codec};
use urd_types::object::ObjectType;

/// A repository `mono` served from a store that counts the frames read of it, holding
/// `made`.
struct Served {
    env: RealEnv,
    store: Counting<MemObjects>,
    server: Server,
}

impl Served {
    async fn start(made: &Made) -> Self {
        let env = RealEnv::new();
        let repo = Repo::new(env.clone()).await;
        made.put_into(&repo.objects).await;
        let store = Counting::new(repo.objects.clone());
        let server = Server::with_objects(
            &env,
            vec![("mono", Arc::clone(&repo.engine), store.clone())],
        )
        .await;
        Self { env, store, server }
    }

    fn client(&self) -> RemoteClient {
        self.server.client(&self.env, "mono")
    }
}

/// Every object `store` holds of `made`'s, checked against `made`; and whether it holds
/// them all.
async fn held<B: ObjectBackend>(store: &B, made: &Made) -> (BTreeSet<Hash>, bool) {
    let mut held = BTreeSet::new();
    for (id, (ty, bytes)) in &made.objects {
        if let Some(stored) = store.get(*id).await.unwrap() {
            assert_eq!((&stored.ty, &stored.bytes), (ty, bytes), "{id}");
            held.insert(*id);
        }
    }
    let all = held.len() == made.objects.len();
    (held, all)
}

#[test]
fn a_random_tree_fetched_through_one_expansion_or_level_by_level_gives_the_same_objects() {
    run(async {
        for seed in 0..4 {
            let made = random_tree(seed, Shape::default());
            let served = Served::start(&made).await;
            let client = served.client().objects();
            let mut stores = Vec::new();
            for trees in [Trees::Expand, Trees::Levels, Trees::Auto] {
                let store = MemObjects::new();
                let progress = FetchProgress::default();
                let fetched = client
                    .fetch_with_progress(made.root, &store, trees, &progress)
                    .await
                    .unwrap();
                // What it counted as it went is what it fetched.
                assert_eq!(
                    (progress.objects(), progress.bytes()),
                    (fetched.trees + fetched.contents, fetched.bytes),
                    "{trees:?}"
                );
                let (_, all) = held(&store, &made).await;
                assert!(all, "seed {seed}, {trees:?}: not every object fetched");
                // Nothing more than the tree.
                assert_eq!(store.counts().objects, made.objects.len(), "{trees:?}");
                assert_eq!(
                    fetched.trees + fetched.contents,
                    made.objects.len() as u64,
                    "{trees:?}: {fetched:?}"
                );
                assert_eq!(fetched.held, 0, "{fetched:?}");
                // Each object read once on the server.
                let read = served.store.take();
                let distinct: BTreeSet<Hash> = read.iter().copied().collect();
                assert_eq!(
                    distinct.len(),
                    read.len(),
                    "{trees:?}: an object read twice"
                );
                // A round a level of nodes, or one for the expansion; one for the contents.
                let rounds = match trees {
                    Trees::Levels => made.node_levels(),
                    _ => 1,
                };
                assert_eq!(fetched.round_trips, rounds + 1, "{trees:?}: {fetched:?}");
                let bytes: usize = made.objects.values().map(|(_, bytes)| bytes.len()).sum();
                assert_eq!(fetched.bytes, bytes as u64, "{trees:?}");
                stores.push(store);
            }
            served.server.stop().await;
        }
    });
}

#[test]
fn a_fetch_into_a_store_that_holds_part_of_the_tree_fetches_only_the_rest() {
    run(async {
        let made = random_tree(21, Shape::default());
        let served = Served::start(&made).await;
        let client = served.client().objects();
        let store = MemObjects::new();
        // Every other object is there already, the root among them.
        let mut there = BTreeSet::from([made.root.hash()]);
        for (n, (id, (ty, bytes))) in made.objects.iter().enumerate() {
            if n % 2 == 0 || *id == made.root.hash() {
                store.put(*ty, *id, bytes.clone()).await.unwrap();
                there.insert(*id);
            }
        }
        let fetched = client.fetch(made.root, &store, Trees::Auto).await.unwrap();
        assert!(held(&store, &made).await.1);
        let read: BTreeSet<Hash> = served.store.take().into_iter().collect();
        assert!(
            read.is_disjoint(&there),
            "fetched again what the store held"
        );
        assert_eq!(read.len() + there.len(), made.objects.len(), "{fetched:?}");
        // What it held, it counted.
        assert_eq!(fetched.held, there.len() as u64, "{fetched:?}");
        assert_eq!(fetched.trees + fetched.contents, read.len() as u64);
        // Fetched again: nothing to fetch.
        let again = client.fetch(made.root, &store, Trees::Auto).await.unwrap();
        assert!(served.store.take().is_empty(), "{again:?}");
        assert_eq!(again.trees + again.contents, 0);
        served.server.stop().await;
    });
}

#[test]
fn a_fetch_that_fails_anywhere_completes_when_run_again_and_fetches_nothing_twice() {
    run(async {
        let made = random_tree(31, Shape::default());
        let served = Served::start(&made).await;
        let client = served.client().objects();
        let mut rng = Rng::new(5);
        for round in 0..12 {
            let store = Faulty::new(MemObjects::new());
            // The store fails one of its writes, anywhere in the fetch.
            let n = rng.below(made.objects.len() as u64);
            store.fail_when(Fault::Before, 1, {
                let count = Arc::new(Mutex::new(0_u64));
                move |call| {
                    if matches!(call, urd_store::Call::Put { .. }) {
                        let mut count = count.lock().unwrap();
                        *count += 1;
                        *count == n + 1
                    } else {
                        false
                    }
                }
            });
            let trees = [Trees::Auto, Trees::Expand, Trees::Levels][round % 3];
            let failed = client.fetch(made.root, &store, trees).await;
            assert!(
                matches!(failed, Err(ObjectsError::Store(_))),
                "round {round}: {failed:?}"
            );
            let (written, _) = held(&store, &made).await;
            served.store.take();
            client.fetch(made.root, &store, Trees::Auto).await.unwrap();
            assert!(held(&store, &made).await.1, "round {round}: not complete");
            let again: BTreeSet<Hash> = served.store.take().into_iter().collect();
            assert!(
                again.is_disjoint(&written),
                "round {round}: fetched again what was written"
            );
        }
        served.server.stop().await;
    });
}

#[test]
fn a_fetch_dropped_at_any_point_completes_when_run_again() {
    run(async {
        let made = random_tree(
            41,
            Shape {
                depth: 3,
                width: 10,
                file: 30_000,
            },
        );
        let served = Served::start(&made).await;
        let client = served.client().objects();
        // How long a whole fetch takes, to cut the others anywhere in it.
        let whole = {
            let started = tokio::time::Instant::now();
            client
                .fetch(made.root, &MemObjects::new(), Trees::Auto)
                .await
                .unwrap();
            served.store.take();
            started.elapsed()
        };
        let mut rng = Rng::new(9);
        let mut cut = Vec::new();
        for _ in 0..8 {
            let store = MemObjects::new();
            let after = whole.mul_f64(rng.below(1_000) as f64 / 1_000.0);
            let first = tokio::time::timeout(after, client.fetch(made.root, &store, Trees::Auto));
            let ended = first.await.is_ok();
            let (written, _) = held(&store, &made).await;
            if !ended {
                cut.push(written.len());
            }
            served.store.take();
            client.fetch(made.root, &store, Trees::Auto).await.unwrap();
            assert!(held(&store, &made).await.1);
            let again: BTreeSet<Hash> = served.store.take().into_iter().collect();
            assert!(again.is_disjoint(&written));
        }
        eprintln!(
            "{} of 8 fetches cut, having written {cut:?} of {} objects",
            cut.len(),
            made.objects.len()
        );
        served.server.stop().await;
    });
}

#[test]
fn a_wrong_frame_is_refused_and_nothing_of_it_stored() {
    run(async {
        let made = random_tree(51, Shape::default());
        let env = RealEnv::new();
        let repo = Repo::new(env.clone()).await;
        made.put_into(&repo.objects).await;
        // Directories below the root, not shards.
        let trees: Vec<Hash> = made
            .trees
            .iter()
            .copied()
            .filter(|id| *id != made.root.hash() && made.objects[id].0 == ObjectType::Tree)
            .collect();
        let contents: Vec<Hash> = made.contents.keys().copied().collect();
        // A tree the server walks in an expansion is read by the server first, which
        // refuses to go on if it does not read: the client then gets the server's failure.
        for (spoil, id, walked) in [
            (Spoil::Hash, trees[0], false),
            (Spoil::Hash, contents[0], false),
            (Spoil::OtherId, contents[1], false),
            (Spoil::OtherId, trees[trees.len() / 2], true),
            (Spoil::Garbage, contents[2], false),
            (Spoil::Garbage, trees[trees.len() - 1], true),
        ] {
            let store = Tampered {
                inner: repo.objects.clone(),
                spoilt: Arc::new(BTreeMap::from([(id, spoil)])),
            };
            let server =
                Server::with_objects(&env, vec![("mono", Arc::clone(&repo.engine), store)]).await;
            let client = server.client(&env, "mono").objects();
            for trees in [Trees::Expand, Trees::Levels] {
                let local = MemObjects::new();
                let refused = client.fetch(made.root, &local, trees).await;
                match &refused {
                    Err(ObjectsError::BadAnswer(bad)) => {
                        if spoil == Spoil::Hash {
                            assert_eq!((bad.id, &bad.wrong), (Some(id), &Wrong::Hash));
                        }
                    }
                    Err(ObjectsError::Remote(_)) if walked && trees == Trees::Expand => {}
                    other => panic!("{spoil:?}, {trees:?}: not refused: {other:?}"),
                }
                assert!(!local.has(id).await.unwrap(), "{spoil:?}: stored");
                // Nothing else is stored under the id of what was sent instead.
                let (held, _) = held(&local, &made).await;
                assert_eq!(local.counts().objects, held.len());
            }
            server.stop().await;
        }
    });
}

#[test]
fn objects_the_server_lacks_are_named_once_the_rest_is_fetched() {
    run(async {
        let made = random_tree(61, Shape::default());
        let env = RealEnv::new();
        let repo = Repo::new(env.clone()).await;
        let lacking: BTreeSet<Hash> = made
            .objects
            .keys()
            .copied()
            .filter(|id| *id != made.root.hash() && made.contents.contains_key(id))
            .take(3)
            .collect();
        for (id, (ty, bytes)) in &made.objects {
            if !lacking.contains(id) {
                repo.objects.put(*ty, *id, bytes.clone()).await.unwrap();
            }
        }
        let server = Server::with_objects(
            &env,
            vec![("mono", Arc::clone(&repo.engine), repo.objects.clone())],
        )
        .await;
        let client = server.client(&env, "mono").objects();
        let local = MemObjects::new();
        match client.fetch(made.root, &local, Trees::Auto).await {
            Err(ObjectsError::Missing(missing)) => {
                assert_eq!(missing.into_iter().collect::<BTreeSet<_>>(), lacking);
            }
            other => panic!("not missing: {other:?}"),
        }
        let (held, _) = held(&local, &made).await;
        assert_eq!(held.len(), made.objects.len() - lacking.len());
        server.stop().await;
    });
}

#[test]
fn a_client_that_reads_slowly_slows_the_server_whose_memory_stays_bounded() {
    run(async {
        // 48 contents of a MiB each, that don't compress.
        let mut rng = Rng::new(3);
        let mut made = Made::default();
        let mut ids = Vec::new();
        for _ in 0..48 {
            let bytes: Vec<u8> = (0..1 << 20).map(|_| rng.next().to_le_bytes()[0]).collect();
            let id = ObjectType::Content.hash(&bytes);
            made.objects.insert(id, (ObjectType::Content, bytes));
            ids.push(id);
        }
        let served = Served::start(&made).await;
        let client = served.client().objects();
        let mut answer = client.get(&ids).await.unwrap();
        let (mut received, mut most_ahead) = (0_u64, 0_u64);
        while let Some(part) = answer.next().await.unwrap() {
            received += part
                .objects
                .iter()
                .map(|object| object.bytes.len() as u64)
                .sum::<u64>();
            // What the server read and the client has not received yet.
            tokio::time::sleep(Duration::from_millis(30)).await;
            let ahead = served.store.bytes().saturating_sub(received);
            most_ahead = most_ahead.max(ahead);
        }
        assert_eq!(received, 48 << 20);
        eprintln!(
            "the server was at most {:.1} MiB ahead of a slow reader",
            most_ahead as f64 / f64::from(1 << 20)
        );
        assert!(
            most_ahead <= 16 << 20,
            "the server read {most_ahead} bytes ahead of a slow reader"
        );
        served.server.stop().await;
    });
}

/// The port of the server in the simulation.
const PORT: u16 = 7700;

/// A simulation of a server of `made` and a client that fetches it into its store in
/// memory; `fault` is done a moment into the fetch, then the server comes back and the
/// client fetches again. Gives the first answer, the second, and whether the store ends
/// with the whole tree.
fn simulated(
    seed: u64,
    made: &Made,
    fault: Option<fn(&mut Sim<'_>)>,
) -> (String, Option<Fetched>, bool) {
    let mut sim = Sim::new(seed);
    let objects = Arc::new(made.clone());
    let served = Arc::clone(&objects);
    sim.host("server", move |env| {
        let served = Arc::clone(&served);
        async move {
            let store = MemObjects::new();
            served.put_into(&store).await;
            let (engine, made) = Engine::init(env.clone(), store.clone(), MemMeta::new())
                .await
                .map_err(io::Error::other)?;
            assert_eq!(made, Initialised::Made);
            let listener = env.net().bind(PORT).await?;
            let router =
                urd_rpc::router(common::Stores::new(vec![("mono", Arc::new(engine), store)]));
            urd_rpc::serve(listener, router, std::future::pending()).await;
            Ok(())
        }
    })
    .unwrap();
    let answers = Arc::new(Mutex::new((String::new(), None, false)));
    let kept = Arc::clone(&answers);
    let root = made.root;
    sim.client("client", move |env| async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        let client = RemoteClient::new(&env, &format!("http://server:{PORT}/mono"))
            .map_err(io::Error::other)?
            .with_timeout(Duration::from_secs(2))
            .objects();
        let store = MemObjects::new();
        let first = client.fetch(root, &store, Trees::Auto).await;
        kept.lock().unwrap().0 = format!("{first:?}");
        // Until the server is back.
        let mut second = None;
        for _ in 0..50 {
            match client.fetch(root, &store, Trees::Auto).await {
                Ok(fetched) => {
                    second = Some(fetched);
                    break;
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(200)).await,
            }
        }
        let (_, all) = held(&store, &objects).await;
        let mut answers = kept.lock().unwrap();
        answers.1 = second;
        answers.2 = all;
        Ok(())
    })
    .unwrap();
    let (mut faulted, mut back) = (false, false);
    while !sim.step().unwrap() {
        if let Some(fault) = fault
            && !faulted
            && sim.elapsed() > Duration::from_millis(22 + 3 * seed)
        {
            fault(&mut sim);
            faulted = true;
        }
        if faulted && !back && sim.elapsed() > Duration::from_millis(1_000) {
            // The server comes back, its store in memory filled again.
            sim.restart("server").unwrap();
            back = true;
        }
    }
    let answers = answers.lock().unwrap();
    (answers.0.clone(), answers.1, answers.2)
}

#[test]
fn in_the_simulation_a_fetch_completes() {
    let made = random_tree(71, Shape::default());
    for seed in 0..2 {
        let (first, second, all) = simulated(seed, &made, None);
        assert!(first.starts_with("Ok("), "{first}");
        assert!(all);
        assert_eq!(second.unwrap().trees + second.unwrap().contents, 0);
    }
}

#[test]
fn in_the_simulation_a_fetch_the_server_crashes_in_completes_once_it_is_back() {
    let made = random_tree(
        72,
        Shape {
            depth: 3,
            width: 10,
            file: 20_000,
        },
    );
    for seed in 0..3 {
        let (first, second, all) = simulated(seed, &made, Some(|sim| sim.crash("server").unwrap()));
        eprintln!("seed {seed}: the fetch the server crashed in: {first}");
        assert!(second.is_some(), "seed {seed}: never completed");
        assert!(all, "seed {seed}");
    }
}

#[test]
fn a_fetch_keeps_the_compressed_frames_as_the_server_gives_them() {
    run(async {
        let made = random_tree(
            9,
            Shape {
                depth: 2,
                width: 6,
                file: 2_000,
            },
        );
        let env = RealEnv::new();
        let repo = Repo::new(env.clone()).await;
        made.put_into(&repo.objects).await;
        // Frames compressed as the repository that fetches never compresses them.
        let source = Compressed {
            inner: repo.objects.clone(),
        };
        let server = Server::with_objects(
            &env,
            vec![("mono", Arc::clone(&repo.engine), source.clone())],
        )
        .await;
        let client = server.client(&env, "mono").objects();
        let scratch = common::Scratch::new();
        let options = urd_local::Options::default().with_defer(true);
        let fetched = urd_local::Local::init(env.clone(), &scratch.dir, options)
            .await
            .unwrap();
        client
            .fetch(made.root, &fetched, Trees::Expand)
            .await
            .unwrap();
        let (_, all) = held(&fetched, &made).await;
        assert!(all, "not every object fetched");
        // Each compressed frame is kept as it came: the object was not compressed again.
        let mut kept = 0;
        for (id, (ty, bytes)) in &made.objects {
            let theirs = compressed(*id, *ty, bytes);
            if frame::decode(&theirs).unwrap().0.codec != Codec::None {
                let ours = fetched.frame(*id).await.unwrap().unwrap();
                assert!(ours == theirs, "the frame of {id} is not kept as it came");
                kept += 1;
            }
        }
        assert!(kept * 3 > made.objects.len(), "{kept} compressed frames");
        server.stop().await;
        fetched.close().await.unwrap();
    });
}
