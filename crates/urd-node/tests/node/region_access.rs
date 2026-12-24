//! The people of a region through the daemon: what it holds of a region goes only to a
//! token the server lately let read that region, never to one it only let write there; the
//! calls on regions are relayed; and a cache of the layout before caches were kept per
//! repository is removed when the daemon opens, the caches beside it kept.

use std::sync::Arc;
use std::time::Duration;

use urd_auth::{Grant, Op, Repos, RootKey, Token, Verifier};
use urd_engine::{Engine, Error, Refusal, Region, RepoApi};
use urd_env::{Env, Fs as _, RealEnv};
use urd_meta::MemMeta;
use urd_rpc::{Guard, ObjectStore, ObjectsError, Part, RemoteClient, Resolve, ServiceOptions};
use urd_store::{MemObjects, Namespace, RegionId};
use urd_types::Hash;
use urd_types::id::ContentId;

use crate::common::{Daemon, options};
use crate::rpc::{MemEngine, Scratch, Server, content, path, run};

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
    objects: MemObjects,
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

/// A server of `mono`, with the region `hr` read by ada and written by grace, that checks
/// the tokens of its key; and a daemon in front of it.
struct Served {
    env: RealEnv,
    key: RootKey,
    engine: Arc<MemEngine<RealEnv>>,
    server: Server,
    daemon: Daemon<RealEnv>,
    _scratch: Scratch,
}

impl Served {
    async fn start() -> Self {
        let env = RealEnv::new();
        let key = RootKey::generate(&env).unwrap();
        let verifier = Arc::new(Verifier::new(key.public()));
        let objects = MemObjects::new();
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
            objects,
        };
        let server = Server::with_router(&env, urd_rpc::router_with(acting, &guarded)).await;
        let scratch = Scratch::new();
        let daemon = Daemon::start(&env, &scratch.dir.join("node"), options()).await;
        Self {
            env,
            key,
            engine,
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
