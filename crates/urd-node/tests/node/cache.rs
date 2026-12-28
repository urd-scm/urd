//! The daemon's caches on the disk: its owner's alone, bounded, and evicted whole, the one
//! used least lately first, never under a call, and never left by a crash in a state that
//! does not open.

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Semaphore;
use urd_env::sim::{SimBuilder, SimEnv};
use urd_env::{EntryKind, Env, Fs, Net, RealEnv};
use urd_node::{CACHE_DIR, DEFAULT_CACHE_LIMIT, NodeOptions, TRASH_PREFIX};
use urd_rpc::Trees;
use urd_store::{MemObjects, ObjectBackend, Put, StoreError, Stored};
use urd_types::Hash;
use urd_types::object::ObjectType;

use crate::common::{Daemon, holds_all, options, until};
use crate::rpc::trees::{Counting, Made, Shape, random_tree};
use crate::rpc::{Repo, Scratch, Server, Stores, run};

/// Whether something is at `path`.
fn exists<E: Env>(env: &E, path: &Path) -> bool {
    env.fs().metadata(path).is_ok()
}

/// Fetches the tree `made` of the repository at `url` through `daemon`, and checks that it
/// came whole.
async fn fetch<E: Env>(daemon: &Daemon<E>, url: &str, made: &Made) {
    let into = MemObjects::new();
    daemon
        .client(url)
        .objects()
        .fetch(made.root, &into, Trees::Auto)
        .await
        .unwrap();
    holds_all(&into, made).await;
}

// ----- private -----

/// The mode of the folder `path`, its permission bits.
#[cfg(unix)]
#[allow(
    clippy::disallowed_methods,
    reason = "the test reads the permission bits themselves"
)]
fn mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::symlink_metadata(path)
        .unwrap()
        .permissions()
        .mode()
        & 0o7777
}

/// Gives the folder `path` the mode `mode`.
#[cfg(unix)]
#[allow(
    clippy::disallowed_methods,
    reason = "the test opens folders as an older daemon left them"
)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

#[cfg(unix)]
#[test]
fn the_folder_of_the_daemon_and_its_caches_are_its_owners_alone() {
    run(async {
        let scratch = Scratch::new();
        let made = random_tree(61, Shape::default());
        let env = RealEnv::new();
        let store = MemObjects::new();
        made.put_into(&store).await;
        let repo = Repo::new(env.clone()).await;
        let stores = Stores::new(vec![("mono", Arc::clone(&repo.engine), store)]);
        let server = Server::with_router(&env, urd_rpc::router(stores)).await;
        let origin = format!("http://127.0.0.1:{}", server.port);
        let dir = scratch.dir.join("node");
        // A folder made open to all, as an older daemon left it, with a cache.
        let older = urd_node::repo_cache_dir(&dir, &origin, "older");
        env.fs().create_dir_all(&older).unwrap();
        let folders = [
            dir.clone(),
            dir.join(CACHE_DIR),
            urd_node::cache_dir(&dir, &origin),
            older,
        ];
        for folder in &folders {
            set_mode(folder, 0o755);
        }

        let daemon = Daemon::start(&env, &dir, options()).await;
        for folder in &folders {
            assert_eq!(mode(folder), 0o700, "{}", folder.display());
        }
        // A cache made since is private too, and so is the folder of a new server.
        fetch(&daemon, &server.url("mono"), &made).await;
        let mono = urd_node::repo_cache_dir(&dir, &origin, "mono");
        assert_eq!(mode(&mono), 0o700);
        daemon.stop().await;
        server.stop().await;
    });
}

#[test]
fn the_folders_of_an_older_daemon_are_made_private_when_it_opens() {
    let mut sim = SimBuilder::new(62)
        .tick(Duration::from_millis(1))
        .duration(Duration::from_secs(60))
        .build();
    let found = Rc::new(RefCell::new(Vec::new()));
    let out = Rc::clone(&found);
    sim.client("test", move |env| async move {
        let dir = Path::new("/node");
        let origin = "http://server:7700";
        let folders = [
            dir.to_path_buf(),
            dir.join(CACHE_DIR),
            urd_node::cache_dir(dir, origin),
            urd_node::repo_cache_dir(dir, origin, "mono"),
        ];
        env.fs().create_dir_all(&folders[3])?;
        let before: Vec<Option<bool>> = folders
            .iter()
            .map(|folder| env.fs().metadata(folder).unwrap().private)
            .collect();
        assert_eq!(before, [Some(false); 4], "a new folder is open");
        let daemon = Daemon::start(&env, dir, options()).await;
        for folder in &folders {
            let private = env.fs().metadata(folder)?.private;
            out.borrow_mut().push((folder.clone(), private));
        }
        daemon.stop().await;
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
    for (folder, private) in found.borrow().iter() {
        assert_eq!(*private, Some(true), "{}", folder.display());
    }
    assert_eq!(found.borrow().len(), 4);
}

// ----- the bound -----

/// A server on the loopback of two repositories, `a` and `b`, each holding a tree of its
/// own in a store that counts what is read of it, without tokens; the store of `a` serves
/// nothing until its gate opens, if it is shut.
struct Two {
    env: RealEnv,
    a: Made,
    b: Made,
    a_store: Counting<Gated>,
    b_store: Counting<Gated>,
    server: Server,
    origin: String,
}

impl Two {
    async fn start(gate: Arc<Semaphore>) -> Self {
        let env = RealEnv::new();
        let (a, b) = (
            random_tree(63, Shape::default()),
            random_tree(64, Shape::default()),
        );
        let (a_store, b_store) = (
            Counting::new(Gated::new(gate)),
            Counting::new(Gated::new(Gated::open())),
        );
        a.put_into(&a_store.inner.inner).await;
        b.put_into(&b_store.inner.inner).await;
        let (a_repo, b_repo) = (Repo::new(env.clone()).await, Repo::new(env.clone()).await);
        let stores = Stores::new(vec![
            ("a", Arc::clone(&a_repo.engine), a_store.clone()),
            ("b", Arc::clone(&b_repo.engine), b_store.clone()),
        ]);
        let server = Server::with_router(&env, urd_rpc::router(stores)).await;
        let origin = format!("http://127.0.0.1:{}", server.port);
        Self {
            env,
            a,
            b,
            a_store,
            b_store,
            server,
            origin,
        }
    }

    /// The tree of the repository `name`.
    fn made(&self, name: &str) -> &Made {
        if name == "a" { &self.a } else { &self.b }
    }

    /// Fetches the tree of the repository `name` through `daemon`, whole.
    async fn fetch(&self, daemon: &Daemon<RealEnv>, name: &str) {
        fetch(daemon, &self.server.url(name), self.made(name)).await;
    }

    /// The cache of the repository `name` in the daemon's folder `dir`.
    fn cache(&self, dir: &Path, name: &str) -> PathBuf {
        urd_node::repo_cache_dir(dir, &self.origin, name)
    }

    /// What the caches of `a` and of `b` take, each alone, once their daemon stopped, in
    /// the daemon's folder `dir`, which this leaves empty.
    async fn sizes(&self, dir: &Path) -> (u64, u64) {
        let daemon = Daemon::start(&self.env, dir, options()).await;
        self.fetch(&daemon, "a").await;
        daemon.stop().await;
        let a = urd_node::usage(&self.env, dir).await.unwrap();
        let daemon = Daemon::start(&self.env, dir, options()).await;
        self.fetch(&daemon, "b").await;
        daemon.stop().await;
        let both = urd_node::usage(&self.env, dir).await.unwrap();
        assert_eq!((a.caches, both.caches), (1, 2));
        remove_tree(&self.env, dir);
        (a.bytes, both.bytes - a.bytes)
    }
}

/// Removes `path`, and everything in it.
fn remove_tree<E: Env>(env: &E, path: &Path) {
    for entry in env.fs().read_dir(path).unwrap() {
        let inner = path.join(&entry.name);
        match entry.kind {
            EntryKind::Dir => remove_tree(env, &inner),
            _ => env.fs().remove_file(&inner).unwrap(),
        }
    }
    env.fs().remove_dir(path).unwrap();
}

/// A store in memory whose reads of objects wait for its gate to open.
#[derive(Clone)]
struct Gated {
    inner: MemObjects,
    gate: Arc<Semaphore>,
}

impl Gated {
    fn new(gate: Arc<Semaphore>) -> Self {
        Self {
            inner: MemObjects::new(),
            gate,
        }
    }

    /// A gate shut until [`Gated::open_gate`].
    fn shut() -> Arc<Semaphore> {
        Arc::new(Semaphore::new(0))
    }

    /// A gate open.
    fn open() -> Arc<Semaphore> {
        let gate = Self::shut();
        Self::open_gate(&gate);
        gate
    }

    fn open_gate(gate: &Semaphore) {
        gate.add_permits(Semaphore::MAX_PERMITS);
    }

    async fn pass(&self) {
        drop(self.gate.acquire().await.unwrap());
    }
}

impl ObjectBackend for Gated {
    async fn put(&self, ty: ObjectType, id: Hash, bytes: Vec<u8>) -> Result<Put, StoreError> {
        self.inner.put(ty, id, bytes).await
    }

    async fn get(&self, id: Hash) -> Result<Option<Stored>, StoreError> {
        self.pass().await;
        self.inner.get(id).await
    }

    async fn frame(&self, id: Hash) -> Result<Option<Vec<u8>>, StoreError> {
        self.pass().await;
        self.inner.frame(id).await
    }

    async fn has(&self, id: Hash) -> Result<bool, StoreError> {
        self.inner.has(id).await
    }

    async fn set_record(
        &self,
        key: Vec<u8>,
        value: Vec<u8>,
    ) -> Result<urd_store::SetOnce, StoreError> {
        self.inner.set_record(key, value).await
    }

    async fn record(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        self.inner.record(key).await
    }
}

#[test]
fn the_default_limit_is_ten_gibibytes() {
    assert_eq!(DEFAULT_CACHE_LIMIT, 10 << 30);
    assert_eq!(NodeOptions::default().cache_limit(), DEFAULT_CACHE_LIMIT);
    assert_eq!(NodeOptions::default().with_cache_limit(7).cache_limit(), 7);
}

#[test]
fn past_the_limit_the_cache_used_least_lately_is_evicted_and_the_other_serves() {
    run(async {
        let scratch = Scratch::new();
        let two = Two::start(Gated::open()).await;
        let dir = scratch.dir.join("node");
        let (a_bytes, b_bytes) = two.sizes(&dir).await;
        // Room for either, not for both.
        let limit = a_bytes + b_bytes - a_bytes.min(b_bytes) / 2;
        let env = &two.env;
        // The folders of both caches are there, empty, as the daemon starts: each pass
        // before the eviction counts two caches, so the first to say one is the pass that
        // evicted `a`. Else the pass at the start could find the folder of `a` as its cache
        // is made, empty, and say so until the pass that evicts it ends, after its folder
        // is gone.
        for name in ["a", "b"] {
            env.fs().create_dir_all(&two.cache(&dir, name)).unwrap();
        }

        let daemon = Daemon::start(env, &dir, options().with_cache_limit(limit)).await;
        assert_eq!(daemon.view.cache_limit(), limit);
        two.fetch(&daemon, "a").await;
        two.fetch(&daemon, "b").await;
        let evicted = until(Duration::from_secs(30), || async {
            !exists(env, &two.cache(&dir, "a"))
        })
        .await;
        assert!(evicted, "the cache of a was not evicted");
        assert!(exists(env, &two.cache(&dir, "b")));
        // The pass that evicted it says so once it ended.
        let measured = until(Duration::from_secs(30), || async {
            daemon.view.usage().caches == 1
        })
        .await;
        let usage = daemon.view.usage();
        assert!(measured, "{usage:?}");
        assert!(
            usage.bytes > 0 && usage.bytes <= limit,
            "{usage:?}, past {limit}"
        );

        // `b` is served from its cache: nothing of it read upstream.
        two.b_store.take();
        two.fetch(&daemon, "b").await;
        assert_eq!(two.b_store.take(), Vec::<Hash>::new());
        // `a` is fetched again, and `b`, now the one used least lately, goes.
        two.a_store.take();
        two.fetch(&daemon, "a").await;
        assert!(!two.a_store.take().is_empty(), "a was not fetched again");
        let evicted = until(Duration::from_secs(30), || async {
            !exists(env, &two.cache(&dir, "b"))
        })
        .await;
        assert!(evicted, "the cache of b was not evicted");
        assert!(exists(env, &two.cache(&dir, "a")));
        daemon.stop().await;
        two.server.stop().await;
    });
}

#[test]
fn the_order_of_use_outlives_the_daemon() {
    run(async {
        let scratch = Scratch::new();
        let two = Two::start(Gated::open()).await;
        let dir = scratch.dir.join("node");
        let (a_bytes, b_bytes) = two.sizes(&dir).await;
        let limit = a_bytes + b_bytes - a_bytes.min(b_bytes) / 2;
        let env = &two.env;
        // Both, without a bound: `b` used last.
        let daemon = Daemon::start(env, &dir, options()).await;
        two.fetch(&daemon, "b").await;
        two.fetch(&daemon, "a").await;
        two.fetch(&daemon, "b").await;
        daemon.stop().await;
        // With the bound, the daemon evicts `a` as it opens.
        let daemon = Daemon::start(env, &dir, options().with_cache_limit(limit)).await;
        let evicted = until(Duration::from_secs(30), || async {
            !exists(env, &two.cache(&dir, "a"))
        })
        .await;
        assert!(evicted, "the cache of a was not evicted");
        assert!(exists(env, &two.cache(&dir, "b")));
        daemon.stop().await;
        two.server.stop().await;
    });
}

#[test]
fn a_cache_under_a_fetch_in_flight_is_never_evicted() {
    run(async {
        let scratch = Scratch::new();
        let gate = Gated::shut();
        let two = Two::start(Arc::clone(&gate)).await;
        let dir = scratch.dir.join("node");
        let env = &two.env;
        // Every cache is past this limit.
        let daemon = Daemon::start(env, &dir, options().with_cache_limit(1)).await;
        let flying = two.fetch(&daemon, "a");
        let meanwhile = async {
            // The fetch of `a` waits upstream, its cache open.
            let opened = until(Duration::from_secs(30), || async {
                exists(env, &two.cache(&dir, "a"))
            });
            assert!(opened.await);
            two.fetch(&daemon, "b").await;
            // The daemon evicts what no call uses, and only that.
            let evicted = until(Duration::from_secs(30), || async {
                !exists(env, &two.cache(&dir, "b"))
            })
            .await;
            assert!(evicted, "the cache of b was not evicted");
            // A moment more, for a pass that would evict it.
            tokio::time::sleep(Duration::from_secs(2)).await;
            assert!(
                exists(env, &two.cache(&dir, "a")),
                "evicted under its fetch"
            );
            Gated::open_gate(&gate);
        };
        tokio::join!(flying, meanwhile);
        // Once its fetch ended, it goes too.
        let evicted = until(Duration::from_secs(30), || async {
            !exists(env, &two.cache(&dir, "a"))
        })
        .await;
        assert!(evicted, "the cache of a was not evicted after its fetch");
        daemon.stop().await;
        two.server.stop().await;
    });
}

// ----- a crash -----

/// The port of the server in the simulation.
const PORT: u16 = 7700;

/// The software of the server's host: `a` and `b`, without tokens.
async fn serve(env: SimEnv, a: Made, b: Made) -> io::Result<()> {
    let (a_store, b_store) = (MemObjects::new(), MemObjects::new());
    a.put_into(&a_store).await;
    b.put_into(&b_store).await;
    let (a_repo, b_repo) = (Repo::new(env.clone()).await, Repo::new(env.clone()).await);
    let stores = Stores::new(vec![
        ("a", a_repo.engine, a_store),
        ("b", b_repo.engine, b_store),
    ]);
    let listener = env.net().bind(PORT).await?;
    urd_rpc::serve(listener, urd_rpc::router(stores), std::future::pending()).await;
    Ok(())
}

/// The folder of the daemon in the simulation.
const NODE: &str = "/node";

/// What the host of the daemon found, boot by boot.
#[derive(Debug, Default)]
struct Seen {
    /// How far the first boot got: 1 once `a` was fetched, 2 once `b` was, 3 once `a` was
    /// evicted.
    phase: u8,
    /// Whether a later boot found what an eviction cut short left.
    leftover: bool,
    /// Whether what it found was gone once the daemon opened.
    tidied: bool,
    /// Whether a later boot opened the daemon and fetched both trees through it, whole.
    served: bool,
}

/// The URL of the repository `name` in the simulation.
fn sim_url(name: &str) -> String {
    format!("http://server:{PORT}/{name}")
}

/// The software of the daemon's host, with the bound `limit`: its first boot fetches `a`
/// then `b`, and waits for `a` to be evicted; every later boot notes what an eviction left,
/// opens the daemon, and fetches both.
fn node_software(
    a: Made,
    b: Made,
    limit: u64,
    seen: Rc<RefCell<Seen>>,
) -> impl Fn(SimEnv) -> std::pin::Pin<Box<dyn Future<Output = io::Result<()>>>> {
    let boots = Rc::new(Cell::new(0));
    move |env| {
        let (a, b, seen, boots) = (a.clone(), b.clone(), Rc::clone(&seen), Rc::clone(&boots));
        Box::pin(async move {
            boots.set(boots.get() + 1);
            let dir = Path::new(NODE);
            let options = options().with_cache_limit(limit);
            if boots.get() == 1 {
                let daemon = Daemon::start(&env, dir, options.clone()).await;
                fetch(&daemon, &sim_url("a"), &a).await;
                seen.borrow_mut().phase = 1;
                fetch(&daemon, &sim_url("b"), &b).await;
                seen.borrow_mut().phase = 2;
                let cache = urd_node::repo_cache_dir(dir, &format!("http://server:{PORT}"), "a");
                while exists(&env, &cache) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                seen.borrow_mut().phase = 3;
                std::future::pending::<()>().await;
            }
            let server = urd_node::cache_dir(dir, &format!("http://server:{PORT}"));
            let left = |env: &SimEnv| {
                env.fs().read_dir(&server).is_ok_and(|entries| {
                    entries
                        .iter()
                        .any(|entry| entry.name.to_string_lossy().starts_with(TRASH_PREFIX))
                })
            };
            seen.borrow_mut().leftover |= left(&env);
            let daemon = Daemon::start(&env, dir, options.clone()).await;
            seen.borrow_mut().tidied = !left(&env);
            fetch(&daemon, &sim_url("a"), &a).await;
            fetch(&daemon, &sim_url("b"), &b).await;
            seen.borrow_mut().served = true;
            std::future::pending::<()>().await;
            Ok(())
        })
    }
}

/// A simulation of the server and of the daemon's host, with the bound `limit`.
fn simulation(
    a: &Made,
    b: &Made,
    limit: u64,
    seen: &Rc<RefCell<Seen>>,
) -> urd_env::sim::Sim<'static> {
    let mut sim = SimBuilder::new(65)
        .tick(Duration::from_millis(1))
        .duration(Duration::from_mins(30))
        .build();
    let (sa, sb) = (a.clone(), b.clone());
    sim.host("server", move |env| serve(env, sa.clone(), sb.clone()))
        .unwrap();
    sim.host(
        "node",
        node_software(a.clone(), b.clone(), limit, Rc::clone(seen)),
    )
    .unwrap();
    sim
}

/// What the caches of `a` alone, and of `a` and `b`, take in the simulation, once their
/// daemon stopped.
fn sim_sizes(a: &Made, b: &Made) -> (u64, u64) {
    let mut sim = SimBuilder::new(65)
        .tick(Duration::from_millis(1))
        .duration(Duration::from_mins(30))
        .build();
    let (sa, sb) = (a.clone(), b.clone());
    sim.host("server", move |env| serve(env, sa.clone(), sb.clone()))
        .unwrap();
    let sizes = Rc::new(Cell::new((0, 0)));
    let out = Rc::clone(&sizes);
    let (a, b) = (a.clone(), b.clone());
    sim.client("sizes", move |env| async move {
        let dir = Path::new(NODE);
        let daemon = Daemon::start(&env, dir, options()).await;
        fetch(&daemon, &sim_url("a"), &a).await;
        daemon.stop().await;
        let alone = urd_node::usage(&env, dir).await?.bytes;
        let daemon = Daemon::start(&env, dir, options()).await;
        fetch(&daemon, &sim_url("b"), &b).await;
        daemon.stop().await;
        let both = urd_node::usage(&env, dir).await?.bytes;
        out.set((alone, both));
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
    sizes.get()
}

/// The steps around the end of an eviction at each of which a crash is tried.
const WINDOW: usize = 16;

#[test]
fn a_crash_during_an_eviction_leaves_caches_that_open_and_serve() {
    let (a, b) = (
        random_tree(66, Shape::default()),
        random_tree(67, Shape::default()),
    );
    let (alone, both) = sim_sizes(&a, &b);
    let b_bytes = both - alone;
    let limit = both - alone.min(b_bytes) / 2;

    // A run without a crash: the steps from the end of the fetch of `b` to the moment its
    // client finds the cache of `a` gone.
    let seen = Rc::new(RefCell::new(Seen::default()));
    let mut sim = simulation(&a, &b, limit, &seen);
    let mut step = 0_usize;
    let mut fetched = None;
    while seen.borrow().phase < 3 {
        sim.step().unwrap();
        step += 1;
        if fetched.is_none() && seen.borrow().phase >= 2 {
            fetched = Some((step, sim.elapsed()));
        }
        // The cache of `a` goes a pass after the fetch of `b`: one that stays fails here, at
        // once, rather than once the simulation ends.
        match fetched {
            None => assert!(
                sim.elapsed() < Duration::from_mins(5),
                "the trees were never fetched"
            ),
            Some((_, at)) => assert!(
                sim.elapsed() < at + Duration::from_secs(30),
                "the cache of `a` was never evicted"
            ),
        }
    }
    let (from, to) = (fetched.unwrap().0, step);
    // The eviction closes the cache, renames its folder and removes it within a few steps of
    // its end: a crash at every one of those, and at steps spread over the wait before.
    let near = to.saturating_sub(WINDOW).max(from);
    let spread = (near - from).div_ceil(6).max(1);
    let mut points: Vec<usize> = (from..near).step_by(spread).collect();
    points.extend(near..=to + WINDOW);

    let mut leftovers = 0;
    for point in points {
        let seen = Rc::new(RefCell::new(Seen::default()));
        let mut sim = simulation(&a, &b, limit, &seen);
        for _ in 0..point {
            sim.step().unwrap();
        }
        sim.crash("node").unwrap();
        sim.restart("node").unwrap();
        let deadline = sim.elapsed() + Duration::from_mins(5);
        while !seen.borrow().served {
            assert!(
                sim.elapsed() < deadline,
                "step {point}: never served after the crash"
            );
            sim.step().unwrap();
        }
        let seen = seen.borrow();
        assert!(
            seen.tidied,
            "step {point}: the daemon opened beside what an eviction left"
        );
        if seen.leftover {
            leftovers += 1;
        }
    }
    assert!(leftovers > 0, "no crash cut an eviction after its rename");
}
