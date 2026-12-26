//! The people of a region through the daemon: what it holds of a region goes only to a
//! token the server lately let read that region, never to one it only let write there, and
//! to one the server answers an expansion of the region as soon as the answer starts, until
//! the server refuses it one; the calls on regions are relayed; and a cache of the layout
//! before caches were kept per repository is removed when the daemon opens, the caches
//! beside it kept.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::Notify;
use urd_auth::{Grant, Op, Repos, Revoked, RootKey, Token, Verifier};
use urd_engine::{Engine, Error, Refusal, Region, RepoApi, TransportKind, WorkspaceName};
use urd_env::{Env, Fs as _, RealEnv};
use urd_meta::MemMeta;
use urd_node::NodeOptions;
use urd_rpc::{Guard, ObjectStore, ObjectsError, Part, RemoteClient, Resolve, ServiceOptions};
use urd_store::{MemObjects, Namespace, ObjectBackend, Put, RegionId, SetOnce, StoreError, Stored};
use urd_types::Hash;
use urd_types::id::{ContentId, TreeId};
use urd_types::object::ObjectType;

use crate::common::{Daemon, options};
use crate::rpc::{MemEngine, Scratch, Server, changeset, content, encoded, path, run, write};
use crate::trust::answer_kind;

fn hr() -> Namespace {
    Namespace::Region(RegionId::new("hr").unwrap())
}

/// The region of the tests, over `people`: read by `readers`, written by `writers`.
fn people(readers: &[&str], writers: &[&str]) -> Region {
    Region::new(RegionId::new("hr").unwrap(), path("people"))
        .reading(readers.iter().copied())
        .writing(writers.iter().copied())
}

/// The repository `mono`, served to each caller as an engine that acts for them and checks
/// their access to its regions, as the server's daemon serves it.
struct Acting {
    engine: Arc<MemEngine<RealEnv>>,
    objects: Budgeted,
}

impl Resolve for Acting {
    type Repo = MemEngine<RealEnv>;

    fn resolve(&self, name: &str) -> Option<Arc<Self::Repo>> {
        (name == "mono").then(|| Arc::clone(&self.engine))
    }

    fn resolve_for(&self, name: &str, extensions: &http::Extensions) -> Option<Arc<Self::Repo>> {
        let engine = self.resolve(name)?;
        Some(match extensions.get::<urd_auth::Caller>() {
            Some(caller) => Arc::new((*engine).clone().checked_for(caller.user.clone())),
            None => engine,
        })
    }

    fn objects(&self, name: &str) -> Option<ObjectStore> {
        (name == "mono").then(|| ObjectStore::new(self.objects.clone()))
    }
}

/// A store in memory whose reads of objects are counted against a budget, if it has one:
/// past it, they wait until it is raised.
#[derive(Clone)]
struct Budgeted {
    inner: MemObjects,
    budget: Arc<Budget>,
}

/// How many reads of objects may go on: `None` for any.
#[derive(Default)]
struct Budget {
    left: Mutex<Option<usize>>,
    raised: Notify,
}

impl Budget {
    /// Lets `left` reads more go on, any for `None`.
    fn set(&self, left: Option<usize>) {
        *self.left.lock().unwrap() = left;
        self.raised.notify_waiters();
    }

    /// Waits until a read may go on, and counts it.
    async fn pass(&self) {
        loop {
            let raised = self.raised.notified();
            {
                let mut left = self.left.lock().unwrap();
                match *left {
                    None => return,
                    Some(0) => {}
                    Some(n) => {
                        *left = Some(n - 1);
                        return;
                    }
                }
            }
            raised.await;
        }
    }
}

impl ObjectBackend for Budgeted {
    async fn put(&self, ty: ObjectType, id: Hash, bytes: Vec<u8>) -> Result<Put, StoreError> {
        self.inner.put(ty, id, bytes).await
    }

    async fn get(&self, id: Hash) -> Result<Option<Stored>, StoreError> {
        self.budget.pass().await;
        self.inner.get(id).await
    }

    async fn frame(&self, id: Hash) -> Result<Option<Vec<u8>>, StoreError> {
        self.budget.pass().await;
        self.inner.frame(id).await
    }

    async fn has(&self, id: Hash) -> Result<bool, StoreError> {
        self.inner.has(id).await
    }

    async fn set_record(&self, key: Vec<u8>, value: Vec<u8>) -> Result<SetOnce, StoreError> {
        self.inner.set_record(key, value).await
    }

    async fn record(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        self.inner.record(key).await
    }

    async fn put_in(
        &self,
        ns: &Namespace,
        ty: ObjectType,
        id: Hash,
        bytes: Vec<u8>,
    ) -> Result<Put, StoreError> {
        self.inner.put_in(ns, ty, id, bytes).await
    }

    async fn get_in(&self, ns: &Namespace, id: Hash) -> Result<Option<Stored>, StoreError> {
        self.budget.pass().await;
        self.inner.get_in(ns, id).await
    }

    async fn has_in(&self, ns: &Namespace, id: Hash) -> Result<bool, StoreError> {
        self.inner.has_in(ns, id).await
    }

    async fn regions_held(&self) -> Result<Vec<RegionId>, StoreError> {
        self.inner.regions_held().await
    }

    async fn drop_region(&self, region: &RegionId) -> Result<(), StoreError> {
        self.inner.drop_region(region).await
    }
}

/// A server of `mono`, with the region `hr` read by ada and written by grace, that checks
/// the tokens of its key; and a daemon in front of it.
struct Served {
    env: RealEnv,
    key: RootKey,
    verifier: Arc<Verifier>,
    engine: Arc<MemEngine<RealEnv>>,
    budget: Arc<Budget>,
    server: Server,
    daemon: Daemon<RealEnv>,
    _scratch: Scratch,
}

impl Served {
    async fn start() -> Self {
        Self::start_with(options()).await
    }

    /// The server, and a daemon with the options `options` in front of it.
    async fn start_with(options: NodeOptions) -> Self {
        let env = RealEnv::new();
        let key = RootKey::generate(&env).unwrap();
        let verifier = Arc::new(Verifier::new(key.public()));
        let objects = MemObjects::new();
        let budget = Arc::new(Budget::default());
        let (engine, _) = Engine::init(env.clone(), objects.clone(), MemMeta::new())
            .await
            .unwrap();
        engine
            .set_region(&people(&["ada"], &["grace"]))
            .await
            .unwrap();
        let engine = Arc::new(engine);
        let guarded = ServiceOptions::default().with_interceptor(Arc::new(Guard::repositories(
            env.clone(),
            Arc::clone(&verifier),
        )));
        let acting = Acting {
            engine: Arc::clone(&engine),
            objects: Budgeted {
                inner: objects,
                budget: Arc::clone(&budget),
            },
        };
        let server = Server::with_router(&env, urd_rpc::router_with(acting, &guarded)).await;
        let scratch = Scratch::new();
        let daemon = Daemon::start(&env, &scratch.dir.join("node"), options).await;
        Self {
            env,
            key,
            verifier,
            engine,
            budget,
            server,
            daemon,
            _scratch: scratch,
        }
    }

    fn token(&self, user: &str, op: Op) -> Token {
        self.key
            .mint(
                &self.env,
                &Grant {
                    user: user.to_owned(),
                    repos: Repos::One("mono".to_owned()),
                    op,
                    expires: self.env.now() + Duration::from_hours(1),
                },
            )
            .unwrap()
    }

    /// A client of `mono` through the daemon, with a token of `user` that allows `op`.
    fn client(&self, user: &str, op: Op) -> RemoteClient {
        self.daemon
            .client(&self.server.url("mono"))
            .with_token(&self.token(user, op))
    }

    async fn stop(self) {
        self.daemon.stop().await;
        self.server.stop().await;
    }
}

/// The frame of the contents `bytes`, not compressed.
fn framed(bytes: &[u8]) -> Vec<u8> {
    use urd_types::frame::{self, Codec, Frame};
    use urd_types::object::ObjectType;
    let mut out = Vec::new();
    frame::encode(
        &Frame {
            id: ObjectType::Content.hash(bytes),
            tag: ObjectType::Content.tag(),
            codec: Codec::None,
            raw_len: u32::try_from(bytes.len()).unwrap(),
            payload: bytes,
        },
        &mut out,
    )
    .unwrap();
    out
}

/// Writes `bytes` in a new file `path`.
fn write_file(env: &RealEnv, path: &std::path::Path, bytes: &[u8]) {
    use urd_env::File as _;
    let file = env
        .fs()
        .open(path, &urd_env::OpenOptions::create())
        .unwrap();
    file.write_all_at(bytes, 0).unwrap();
}

/// The ids given in the answer of a `Get`, read to its end; or its failure.
async fn got(answer: Result<urd_rpc::Answer, ObjectsError>) -> Result<Vec<Hash>, ObjectsError> {
    let mut answer = answer?;
    let mut given = Vec::new();
    while let Some(Part { objects, .. }) = answer.next().await? {
        given.extend(objects.iter().map(|object| object.id));
    }
    Ok(given)
}

/// The refusal in the failure of a call of objects.
fn refused<T: std::fmt::Debug>(result: Result<T, ObjectsError>) -> Refusal {
    match result {
        Err(ObjectsError::Remote(Error::Refused(refusal))) => refusal,
        other => panic!("not a refusal: {other:?}"),
    }
}

#[test]
fn what_the_daemon_holds_of_a_region_goes_to_its_readers_alone() {
    run(async {
        let served = Served::start().await;
        let secret = content(2);
        let id = ContentId::of(&secret);
        served
            .engine
            .put_contents_in(&hr(), vec![secret.clone()])
            .await
            .unwrap();

        // A reader fills the daemon's cache.
        let ada = served.client("ada", Op::Read);
        assert_eq!(
            got(ada.objects().get_in(&hr(), &[id.hash()]).await)
                .await
                .unwrap(),
            [id.hash()]
        );
        assert_eq!(
            ada.read_content_in(&hr(), id).await.unwrap(),
            Some(secret.clone())
        );

        // Another token of the repository, an admin's too, gets nothing of it.
        for user in [("bob", Op::Read), ("root", Op::Admin)] {
            let other = served.client(user.0, user.1);
            assert!(matches!(
                refused(got(other.objects().get_in(&hr(), &[id.hash()]).await).await),
                Refusal::NotReader { .. }
            ));
            assert!(matches!(
                other.read_content_in(&hr(), id).await,
                Err(Error::Refused(Refusal::NotReader { .. }))
            ));
        }

        // The calls on regions are relayed: the map to any reader, its changes to an admin.
        let bob = served.client("bob", Op::Read);
        assert_eq!(
            bob.regions().await.unwrap(),
            served.engine.regions().await.unwrap()
        );
        served
            .client("root", Op::Admin)
            .set_region(&people(&["ada", "bob"], &["grace"]))
            .await
            .unwrap();
        assert_eq!(bob.read_content_in(&hr(), id).await.unwrap(), Some(secret));
        let log = served
            .client("root", Op::Admin)
            .region_log(None, None, 10)
            .await
            .unwrap();
        assert_eq!(log.changes.len(), 2);
        served.stop().await;
    });
}

#[test]
fn a_token_that_only_put_into_a_region_is_not_trusted_to_read_it() {
    run(async {
        let served = Served::start().await;
        let (through_repo, through_objects) = (content(9), content(10));
        let (repo_id, objects_id) = (
            ContentId::of(&through_repo),
            ContentId::of(&through_objects),
        );

        // Grace writes the region, so reads it, through the daemon: with one token through
        // the repository's calls, with another through the service of objects. Ada reads
        // both, and the daemon holds them.
        let grace = served.client("grace", Op::Write);
        grace
            .put_contents_in(&hr(), vec![through_repo.clone()])
            .await
            .unwrap();
        let grace_objects = served.client("grace", Op::Write);
        grace_objects
            .objects()
            .put_in(&hr(), vec![framed(&through_objects)])
            .await
            .unwrap();
        let ada = served.client("ada", Op::Read);
        assert_eq!(
            ada.read_content_in(&hr(), repo_id).await.unwrap(),
            Some(through_repo)
        );
        assert_eq!(
            got(ada.objects().get_in(&hr(), &[objects_id.hash()]).await)
                .await
                .unwrap(),
            [objects_id.hash()]
        );

        // Grace is no longer of the region: the puts said nothing of her reads, so the
        // daemon asks the server, which refuses.
        served
            .engine
            .set_region(&people(&["ada"], &[]))
            .await
            .unwrap();
        assert!(matches!(
            grace.read_content_in(&hr(), repo_id).await,
            Err(Error::Refused(Refusal::NotReader { .. }))
        ));
        assert!(matches!(
            refused(
                got(grace_objects
                    .objects()
                    .get_in(&hr(), &[objects_id.hash()])
                    .await)
                .await
            ),
            Refusal::NotReader { .. }
        ));
        served.stop().await;
    });
}

#[test]
fn a_cache_of_the_old_layout_is_removed_when_the_daemon_opens_and_the_others_kept() {
    run(async {
        let env = RealEnv::new();
        let scratch = Scratch::new();
        let dir = scratch.dir.join("node");
        let fs = env.fs();
        // The folder of one server held a store of its own, as before caches were kept per
        // repository; beside it, the cache of a repository of that server.
        let server = urd_node::cache_dir(&dir, "https://example.com");
        let repo = urd_node::repo_cache_dir(&dir, "https://example.com", "mono");
        for made in [
            server.join(urd_local::OBJECTS_DIR).join("segments"),
            server.join(urd_local::META_DIR),
            repo.join(urd_local::OBJECTS_DIR),
        ] {
            fs.create_dir_all(&made).unwrap();
        }
        for file in [
            server.join(urd_local::FORMAT_FILE),
            server.join(urd_local::LOCK_FILE),
            server.join(urd_local::META_DIR).join("state"),
            repo.join(urd_local::FORMAT_FILE),
        ] {
            write_file(&env, &file, urd_local::FORMAT_MARK);
        }

        let daemon = Daemon::start(&env, &dir, options()).await;
        daemon.stop().await;
        for gone in [
            urd_local::FORMAT_FILE,
            urd_local::LOCK_FILE,
            urd_local::OBJECTS_DIR,
            urd_local::META_DIR,
        ] {
            assert!(
                fs.metadata(&server.join(gone)).is_err(),
                "{gone} is still there"
            );
        }
        assert!(fs.metadata(&repo.join(urd_local::FORMAT_FILE)).is_ok());
        assert!(fs.metadata(&repo.join(urd_local::OBJECTS_DIR)).is_ok());
    });
}

fn hr_id() -> RegionId {
    RegionId::new("hr").unwrap()
}

/// Makes in `mono` a changeset of `README`, public, and of `people/a.txt`, `people/b.txt`
/// and `people/c.txt`, in `hr`: the root tree of its files, and the ids of the three in
/// `hr`.
async fn people_tree(served: &Served) -> (TreeId, Vec<Hash>) {
    let engine = &served.engine;
    engine.put_contents(vec![content(20)]).await.unwrap();
    let mut changes = BTreeMap::from([(path("README"), write(&content(20)))]);
    let mut secrets = Vec::new();
    for (n, file) in [
        (21, "people/a.txt"),
        (22, "people/b.txt"),
        (23, "people/c.txt"),
    ] {
        let bytes = content(n);
        engine
            .put_contents_in(&hr(), vec![bytes.clone()])
            .await
            .unwrap();
        changes.insert(path(file), write(&bytes));
        secrets.push(ContentId::of(&bytes).hash());
    }
    let (bytes, head) = encoded(&changeset(&[], changes, 1_767_225_600_000));
    let workspace = WorkspaceName::default_workspace();
    let version = engine
        .workspace(&workspace)
        .await
        .unwrap()
        .map_or(0, |workspace| workspace.version);
    engine
        .create_changesets(&workspace, vec![bytes], version)
        .await
        .unwrap();
    (engine.root_tree(head).await.unwrap(), secrets)
}

#[test]
fn a_reader_the_server_no_longer_lets_expand_a_region_is_trusted_there_no_more() {
    run(async {
        let served = Served::start().await;
        let (root, secrets) = people_tree(&served).await;
        // Ada reads a content of the region: the daemon holds it, and trusts her there.
        let ada = served.client("ada", Op::Read);
        assert_eq!(
            got(ada.objects().get_in(&hr(), &secrets[..1]).await)
                .await
                .unwrap(),
            secrets[..1]
        );
        // She is no longer of the region: the server refuses her an expansion that lists
        // it, and the daemon hears that refusal.
        served
            .engine
            .set_region(&people(&[], &["grace"]))
            .await
            .unwrap();
        let expanded = ada
            .objects()
            .expand_in(root, None, Some(1 << 20), &[hr_id()])
            .await;
        assert!(matches!(
            refused(got(expanded).await),
            Refusal::NotReader { .. }
        ));
        // So what the daemon holds of the region is refused her, as the server refuses it.
        assert!(matches!(
            refused(got(ada.objects().get_in(&hr(), &secrets[..1]).await).await),
            Refusal::NotReader { .. }
        ));
        served.stop().await;
    });
}

#[test]
fn a_token_is_trusted_in_a_region_once_the_server_s_answer_to_an_expansion_of_it_starts() {
    run(async {
        let served = Served::start().await;
        let (root, secrets) = people_tree(&served).await;
        served
            .engine
            .set_region(&people(&["ada", "bob"], &["grace"]))
            .await
            .unwrap();
        // Bob reads a content of the region: the daemon holds it.
        let bob = served.client("bob", Op::Read);
        got(bob.objects().get_in(&hr(), &secrets[..1]).await)
            .await
            .unwrap();
        // Ada, never trusted in the region, expands the tree with it. The server reads the
        // public objects (the root, `README`, `people`) and the first content of the
        // region, then waits: the public part of the answer is sent, the rest is not.
        served.budget.set(Some(4));
        let token = served.token("ada", Op::Read);
        let ada = served
            .daemon
            .client(&served.server.url("mono"))
            .with_token(&token);
        let mut answer = ada
            .objects()
            .expand_in(root, None, Some(1 << 20), &[hr_id()])
            .await
            .unwrap();
        let first = answer.next().await.unwrap().unwrap();
        assert_eq!(
            (first.namespace.clone(), first.objects.len()),
            (Namespace::Public, 3)
        );
        // The answer started: the daemon trusts her token in the region, even revoked on the
        // server since, and serves her what it holds there without asking the server.
        served
            .verifier
            .revoke(Revoked::none().with(&token.ids().unwrap()[0]).unwrap());
        assert_eq!(
            got(ada.objects().get_in(&hr(), &secrets[..1]).await)
                .await
                .unwrap(),
            secrets[..1]
        );
        // And the expansion goes on to its end.
        served.budget.set(None);
        let mut contents = Vec::new();
        while let Some(part) = answer.next().await.unwrap() {
            assert_eq!(part.namespace, hr());
            contents.extend(part.objects.iter().map(|object| object.id));
        }
        contents.sort();
        let mut expected = secrets.clone();
        expected.sort();
        assert_eq!(contents, expected);
        served.stop().await;
    });
}

#[test]
fn the_trust_an_expansion_gives_runs_from_the_start_of_its_answer_not_from_its_end() {
    run(async {
        // A window of trust shorter than the answer below takes.
        let window = Duration::from_secs(2);
        let served = Served::start_with(options().with_trust(window)).await;
        let (root, secrets) = people_tree(&served).await;
        // Ada expands the tree with the region: the server sends the public part of the
        // answer, then waits.
        served.budget.set(Some(4));
        let token = served.token("ada", Op::Read);
        let ada = served
            .daemon
            .client(&served.server.url("mono"))
            .with_token(&token);
        let mut answer = ada
            .objects()
            .expand_in(root, None, Some(1 << 20), &[hr_id()])
            .await
            .unwrap();
        answer.next().await.unwrap().unwrap();
        // Her token is revoked on the server, and the window runs out before the answer ends.
        served
            .verifier
            .revoke(Revoked::none().with(&token.ids().unwrap()[0]).unwrap());
        tokio::time::sleep(window + Duration::from_millis(500)).await;
        served.budget.set(None);
        while answer.next().await.unwrap().is_some() {}
        // The server accepted her token as its answer started, longer ago than the window:
        // what the daemon holds of the region is hers only once the server says so again,
        // and it refuses.
        assert_eq!(
            answer_kind(ada.objects().get_in(&hr(), &secrets[..1]).await).await,
            TransportKind::Unauthenticated
        );
        served.stop().await;
    });
}
