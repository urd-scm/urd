//! The cluster in one process: made, joined with a token used once, each refusal of a
//! join, links both ways, a node removed, and renewals under a clock moved by hand.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;

use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use common::{Scratch, run};
use connectrpc::ErrorCode;
use urd_ca::{JoinToken, Roles};
use urd_env::{Boot, Env, Listener as _, Net as _, RealEnv};
use urdd::cluster::{self, ClusterError, Node, pb};
use urdd::config::Cluster;
use urdd::{Config, folder};

/// The real environment, its clock moved by hand.
#[derive(Clone)]
struct Clocked {
    real: RealEnv,
    ahead: Arc<Mutex<Duration>>,
}

impl Clocked {
    fn new() -> Self {
        Self {
            real: RealEnv::new(),
            ahead: Arc::default(),
        }
    }

    fn advance(&self, by: Duration) {
        *self.ahead.lock().unwrap_or_else(PoisonError::into_inner) += by;
    }
}

impl Env for Clocked {
    type Fs = <RealEnv as Env>::Fs;
    type Net = <RealEnv as Env>::Net;

    fn now(&self) -> SystemTime {
        self.real.now() + *self.ahead.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn fill_random(&self, buf: &mut [u8]) -> io::Result<()> {
        self.real.fill_random(buf)
    }

    fn fs(&self) -> &Self::Fs {
        self.real.fs()
    }

    fn net(&self) -> &Self::Net {
        self.real.net()
    }

    fn boot(&self) -> io::Result<Boot> {
        self.real.boot()
    }

    fn blocking<T, F>(&self, work: F) -> impl Future<Output = T> + Send
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        self.real.blocking(work)
    }
}

fn roles(text: &str) -> Roles {
    text.parse().unwrap()
}

/// A data folder `name` in `scratch` that serves a cluster, on ports the system picks.
async fn made<E: Env>(env: &E, scratch: &Scratch, name: &str) -> PathBuf {
    let dir = scratch.dir.join(name);
    let config = Config {
        listen: "127.0.0.1:0".parse().unwrap(),
        admin: "127.0.0.1:0".parse().unwrap(),
        cluster: Cluster {
            listen: Some("127.0.0.1:0".parse().unwrap()),
            ..Cluster::default()
        },
        ..Config::default()
    };
    folder::init(env, &dir, &config).await.unwrap();
    dir
}

/// The node of the folder `dir`, serving its cluster on a port of the loopback; and its
/// address.
async fn serving<E: Env>(env: &E, dir: &Path) -> (Arc<Node<E>>, String) {
    let node = Arc::new(
        Node::open(env.clone(), dir, urd_ca::NODE_LIFETIME)
            .await
            .unwrap(),
    );
    let listener = RealEnv::new().net().bind(0).await.unwrap();
    let address = format!("127.0.0.1:{}", listener.local_port().unwrap());
    tokio::spawn(Arc::clone(&node).serve(listener));
    (node, address)
}

/// The code of the refusal `result` holds.
fn refused<T: std::fmt::Debug>(result: Result<T, ClusterError>) -> (ErrorCode, String) {
    match result {
        Err(ClusterError::Refused { code, message }) => (code, message),
        other => panic!("not a refusal: {other:?}"),
    }
}

/// A cluster made in `scratch`, its authority's node serving: the folder, the node, its
/// address.
async fn cluster_in<E: Env>(env: &E, scratch: &Scratch) -> (PathBuf, Arc<Node<E>>, String) {
    let dir = made(env, scratch, "a").await;
    cluster::init(env, &dir, Roles::all()).await.unwrap();
    let (node, address) = serving(env, &dir).await;
    (dir, node, address)
}

#[test]
fn a_node_joins_with_a_token_used_once() {
    let scratch = Scratch::new();
    let env = RealEnv::new();
    run(async {
        let (a, _node, address) = cluster_in(&env, &scratch).await;
        let token = cluster::join_token(&env, &a, roles("store,meta"), Duration::from_hours(1))
            .await
            .unwrap();
        let b = made(&env, &scratch, "b").await;
        let joined = cluster::join(&env, &b, &address, &token, Roles::NONE)
            .await
            .unwrap();
        assert_eq!(joined.roles, roles("store,meta"));
        assert!(!joined.authority);
        let shown = cluster::show(&env, &b).await.unwrap();
        assert_eq!(shown, joined);
        assert_eq!(
            shown.fingerprint,
            cluster::show(&env, &a).await.unwrap().fingerprint
        );
        let c = made(&env, &scratch, "c").await;
        let (code, message) = refused(cluster::join(&env, &c, &address, &token, Roles::NONE).await);
        assert_eq!(code, ErrorCode::PermissionDenied, "{message}");
        assert!(matches!(
            cluster::show(&env, &c).await,
            Err(ClusterError::NoCluster { .. })
        ));
        assert!(matches!(
            cluster::join(&env, &b, &address, &token, Roles::NONE).await,
            Err(ClusterError::InCluster { .. })
        ));
    });
}

#[test]
fn an_expired_token_is_refused() {
    let scratch = Scratch::new();
    let env = Clocked::new();
    run(async {
        let (a, _node, address) = cluster_in(&env, &scratch).await;
        let token = cluster::join_token(&env, &a, roles("store"), Duration::from_hours(1))
            .await
            .unwrap();
        env.advance(Duration::from_hours(1));
        let b = made(&env, &scratch, "b").await;
        let (code, message) = refused(cluster::join(&env, &b, &address, &token, Roles::NONE).await);
        assert_eq!(code, ErrorCode::PermissionDenied);
        assert!(message.contains("expired"), "{message}");
    });
}

#[test]
fn a_token_for_store_gives_no_meta_role() {
    let scratch = Scratch::new();
    let env = RealEnv::new();
    run(async {
        let (a, _node, address) = cluster_in(&env, &scratch).await;
        let token = cluster::join_token(&env, &a, roles("store"), Duration::from_hours(1))
            .await
            .unwrap();
        let b = made(&env, &scratch, "b").await;
        let (code, message) =
            refused(cluster::join(&env, &b, &address, &token, roles("meta")).await);
        assert_eq!(code, ErrorCode::PermissionDenied);
        assert!(message.contains("store"), "{message}");
        // Refused, the token is not used: it joins with the roles it gives.
        let joined = cluster::join(&env, &b, &address, &token, Roles::NONE)
            .await
            .unwrap();
        assert_eq!(joined.roles, roles("store"));
    });
}

#[test]
fn a_join_to_another_authority_than_the_token_names_is_refused_by_the_node_that_joins() {
    let scratch = Scratch::new();
    let env = RealEnv::new();
    run(async {
        let (a, _node, address) = cluster_in(&env, &scratch).await;
        let other = made(&env, &scratch, "other").await;
        cluster::init(&env, &other, Roles::all()).await.unwrap();
        let (_other_node, other_address) = serving(&env, &other).await;
        let token = cluster::join_token(&env, &a, roles("store"), Duration::from_hours(1))
            .await
            .unwrap();
        let b = made(&env, &scratch, "b").await;
        match cluster::join(&env, &b, &other_address, &token, Roles::NONE).await {
            Err(ClusterError::Link(_)) => {}
            other => panic!("a join to another authority: {other:?}"),
        }
        // The token never reached it: it joins where it belongs.
        cluster::join(&env, &b, &address, &token, Roles::NONE)
            .await
            .unwrap();
    });
}

#[test]
fn a_text_that_is_no_token_is_refused_by_the_node_that_joins() {
    let scratch = Scratch::new();
    let env = RealEnv::new();
    run(async {
        let path = scratch.dir.join("token");
        common::write_file(&path, b"urdjoin1_nothing\n");
        match cluster::read_token_file(&env, &path).await {
            Err(error) => assert!(!error.to_string().contains("nothing"), "{error}"),
            Ok(_) => panic!("no token read"),
        }
    });
}

#[test]
fn a_node_that_holds_a_certificate_joins_again_once_removed() {
    let scratch = Scratch::new();
    let env = RealEnv::new();
    run(async {
        let (a, node, address) = cluster_in(&env, &scratch).await;
        let mint = || cluster::join_token(&env, &a, roles("store"), Duration::from_hours(1));
        let b = made(&env, &scratch, "b").await;
        let joined = cluster::join(&env, &b, &address, &mint().await.unwrap(), Roles::NONE)
            .await
            .unwrap();
        // Another folder of the same node: as a node that lost its files would be.
        let again = made(&env, &scratch, "again").await;
        common::write_file(
            &again.join(folder::NODE_FILE),
            format!("{:x}\n", joined.node.get()).as_bytes(),
        );
        let token = mint().await.unwrap();
        let (code, message) =
            refused(cluster::join(&env, &again, &address, &token, Roles::NONE).await);
        assert_eq!(code, ErrorCode::AlreadyExists, "{message}");
        assert_eq!(
            cluster::remove_node(&env, &a, joined.node).await.unwrap(),
            1
        );
        node.look_at_revoked().await.unwrap();
        // The refusal left the token unused.
        let rejoined = cluster::join(&env, &again, &address, &token, Roles::NONE)
            .await
            .unwrap();
        assert_eq!(rejoined.node, joined.node);
        assert_ne!(rejoined.serial, joined.serial);
        let own = cluster::show(&env, &a).await.unwrap().node;
        assert!(matches!(
            cluster::remove_node(&env, &a, own).await,
            Err(ClusterError::Invalid(_))
        ));
        assert!(matches!(
            cluster::remove_node(&env, &b, own).await,
            Err(ClusterError::NotAuthority { .. })
        ));
    });
}

/// A node joined to the cluster of `a`, at `address`, with `roles`, serving.
async fn joined<E: Env>(
    env: &E,
    scratch: &Scratch,
    (a, address): (&Path, &str),
    (name, given): (&str, Roles),
) -> (PathBuf, Arc<Node<E>>, String) {
    let token: JoinToken = cluster::join_token(env, a, given, Duration::from_hours(1))
        .await
        .unwrap();
    let dir = made(env, scratch, name).await;
    cluster::join(env, &dir, address, &token, Roles::NONE)
        .await
        .unwrap();
    let (node, at) = serving(env, &dir).await;
    (dir, node, at)
}

#[test]
fn two_nodes_talk_over_links_each_knowing_the_other() {
    let scratch = Scratch::new();
    let env = RealEnv::new();
    run(async {
        let (a, node_a, address_a) = cluster_in(&env, &scratch).await;
        let (_b, node_b, address_b) =
            joined(&env, &scratch, (&a, &address_a), ("b", roles("store"))).await;
        let to_a = node_b
            .client(&address_a, Some(node_a.links().node()))
            .unwrap();
        let answer = to_a
            .hello(pb::HelloRequest::default())
            .await
            .unwrap()
            .into_owned();
        assert_eq!(answer.node, node_a.links().node().to_string());
        assert_eq!(answer.roles, Roles::all().to_string());
        assert_eq!(answer.caller, node_b.links().node().to_string());
        assert_eq!(answer.caller_roles, "store");
        // The same link serves the next call.
        to_a.hello(pb::HelloRequest::default()).await.unwrap();
        let to_b = node_a.client(&address_b, None).unwrap();
        let answer = to_b
            .hello(pb::HelloRequest::default())
            .await
            .unwrap()
            .into_owned();
        assert_eq!(answer.node, node_b.links().node().to_string());
        assert_eq!(answer.caller, node_a.links().node().to_string());
        // A node that is not the one expected is refused.
        let elsewhere = node_b
            .client(&address_a, Some(node_b.links().node()))
            .unwrap();
        assert!(elsewhere.hello(pb::HelloRequest::default()).await.is_err());
        // Only the authority's node renews, and only on a link.
        match to_b.renew(pb::RenewRequest::default()).await {
            Err(error) => assert_eq!(error.code, ErrorCode::FailedPrecondition),
            Ok(_) => panic!("a node that holds no authority renewed"),
        }
    });
}

#[test]
fn a_removed_node_is_refused_at_its_next_link() {
    let scratch = Scratch::new();
    let env = RealEnv::new();
    run(async {
        let (a, node_a, address_a) = cluster_in(&env, &scratch).await;
        let (_b, node_b, _) = joined(&env, &scratch, (&a, &address_a), ("b", roles("store"))).await;
        let hello = || async {
            node_b
                .client(&address_a, None)
                .unwrap()
                .hello(pb::HelloRequest::default())
                .await
                .map(|_| ())
        };
        hello().await.unwrap();
        cluster::remove_node(&env, &a, node_b.links().node())
            .await
            .unwrap();
        assert_eq!(node_a.look_at_revoked().await.unwrap(), 1);
        assert!(
            hello().await.is_err(),
            "a revoked certificate opens no link"
        );
        assert!(node_b.renew().await.is_err(), "nor renews");
    });
}

#[test]
fn a_certificate_is_renewed_at_two_thirds_of_its_life_and_refused_past_its_end() {
    let scratch = Scratch::new();
    let env = Clocked::new();
    run(async {
        let (a, node_a, address_a) = cluster_in(&env, &scratch).await;
        let (b, node_b, _) = joined(&env, &scratch, (&a, &address_a), ("b", roles("store"))).await;
        let first = cluster::show(&env, &b).await.unwrap();
        let renewal = first.validity.renewal();
        let to_renewal = renewal.duration_since(env.now()).unwrap();
        env.advance(to_renewal.checked_sub(Duration::from_mins(1)).unwrap());
        assert_eq!(node_b.renew_if_due().await.unwrap(), None, "not yet");
        env.advance(Duration::from_mins(2));
        let renewed = node_b.renew_if_due().await.unwrap().expect("renewed");
        assert!(renewed.not_after > first.validity.not_after);
        let now = cluster::show(&env, &b).await.unwrap();
        assert_ne!(now.serial, first.serial);
        assert_eq!(now.validity, renewed);
        assert_eq!(now.roles, first.roles);
        // The links from now on present the new certificate.
        let answer = node_b
            .client(&address_a, None)
            .unwrap()
            .hello(pb::HelloRequest::default())
            .await
            .unwrap()
            .into_owned();
        assert_eq!(answer.caller_serial, now.serial.to_string());
        // The authority's node renews its own.
        assert!(node_a.renew_if_due().await.unwrap().is_some());
        // Past the end, unrenewed: refused at the handshake, and no renewal.
        env.advance(renewed.not_after.duration_since(env.now()).unwrap() + Duration::from_secs(1));
        node_a.renew().await.unwrap();
        let refused_link = node_b
            .client(&address_a, None)
            .unwrap()
            .hello(pb::HelloRequest::default())
            .await;
        assert!(refused_link.is_err());
        assert!(matches!(
            node_b.renew_if_due().await,
            Err(ClusterError::Expired { .. })
        ));
    });
}

#[test]
fn joins_past_the_bucket_are_refused() {
    let scratch = Scratch::new();
    let env = RealEnv::new();
    run(async {
        let (a, _node, address) = cluster_in(&env, &scratch).await;
        let fingerprint = cluster::show(&env, &a).await.unwrap().fingerprint;
        // Tokens of the authority that were never minted, all at once, each from a folder
        // of its own.
        let mut tries = Vec::new();
        for n in 0..3 * cluster::JOINS_PER_SECOND {
            let dir = made(&env, &scratch, &format!("b{n}")).await;
            tries.push((dir, JoinToken::generate(&env, fingerprint).unwrap()));
        }
        let joins = tries
            .iter()
            .map(|(dir, token)| cluster::join(&env, dir, &address, token, Roles::NONE));
        let codes: Vec<ErrorCode> = futures_util::future::join_all(joins)
            .await
            .into_iter()
            .map(|result| refused(result).0)
            .collect();
        assert!(codes.contains(&ErrorCode::ResourceExhausted), "{codes:?}");
    });
}

#[test]
fn the_configuration_of_the_cluster_is_read_whole_or_refused() {
    let config = Config {
        cluster: Cluster {
            listen: Some("10.0.0.5:7702".parse().unwrap()),
            cert_ttl: Duration::from_hours(36),
        },
        ..Config::default()
    };
    assert_eq!(Config::parse(&config.to_toml()).unwrap(), config);
    assert_eq!(
        Config::parse(&Config::default().to_toml()).unwrap().cluster,
        Cluster::default()
    );
    assert_eq!(Cluster::default().cert_ttl, urd_ca::NODE_LIFETIME);
    for text in [
        "[cluster]\ncert_ttl = \"59m\"",
        "[cluster]\ncert_ttl = \"31d\"",
        "[cluster]\nlisten = \"node:7702\"",
        "[cluster]\nlisen = \"10.0.0.1:7702\"",
    ] {
        let error = Config::parse(text).unwrap_err();
        assert!(
            error
                .key
                .as_deref()
                .is_some_and(|key| key.starts_with("cluster.")),
            "{text}: {error}"
        );
    }
}

#[test]
fn a_server_serves_its_cluster_beside_its_repositories() {
    let scratch = Scratch::new();
    let env = RealEnv::new();
    run(async {
        let a = made(&env, &scratch, "a").await;
        cluster::init(&env, &a, Roles::all()).await.unwrap();
        let server = urdd::Server::open(env.clone(), &a, urdd::Options::default())
            .await
            .unwrap();
        assert!(server.cluster().is_some());
        let net = env.net();
        let (listener, admin, cluster_listener) = (
            net.bind(0).await.unwrap(),
            net.bind(0).await.unwrap(),
            net.bind(0).await.unwrap(),
        );
        let port = cluster_listener.local_port().unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let serving = tokio::spawn(server.run_with_cluster(
            listener,
            admin,
            Some(cluster_listener),
            async move {
                let _ = stopped.await;
            },
        ));
        let serving_file = loop {
            if let Ok(text) = common::read_file(&a.join(folder::SERVING_FILE)) {
                break String::from_utf8(text).unwrap();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert!(
            serving_file.contains(&format!("cluster = \"127.0.0.1:{port}\"")),
            "{serving_file}"
        );
        let token = cluster::join_token(&env, &a, roles("cache"), Duration::from_hours(1))
            .await
            .unwrap();
        let b = made(&env, &scratch, "b").await;
        cluster::join(&env, &b, &format!("127.0.0.1:{port}"), &token, Roles::NONE)
            .await
            .unwrap();
        let greeting = cluster::hello(&env, &b, &format!("127.0.0.1:{port}"))
            .await
            .unwrap();
        assert_eq!(greeting.caller_roles, "cache");
        stop.send(()).unwrap();
        serving.await.unwrap().unwrap();
        // A folder in no cluster, told to serve one, does not start.
        let c = made(&env, &scratch, "c").await;
        assert!(matches!(
            urdd::Server::open(env.clone(), &c, urdd::Options::default()).await,
            Err(urdd::ServeError::Cluster(ClusterError::NoCluster { .. }))
        ));
    });
}

#[test]
fn a_join_on_a_link_is_refused() {
    let scratch = Scratch::new();
    let env = RealEnv::new();
    run(async {
        let (a, _node_a, address_a) = cluster_in(&env, &scratch).await;
        let (_b, node_b, _) = joined(&env, &scratch, (&a, &address_a), ("b", roles("store"))).await;
        let token = cluster::join_token(&env, &a, roles("meta"), Duration::from_hours(1))
            .await
            .unwrap();
        let request = pb::JoinRequest {
            token: token.expose().to_string(),
            node: "00000000000000ff".to_owned(),
            public_key: vec![0; 32],
            ..Default::default()
        };
        match node_b.client(&address_a, None).unwrap().join(request).await {
            Err(error) => assert_eq!(error.code, ErrorCode::PermissionDenied),
            Ok(_) => panic!("a join on a link"),
        }
    });
}

#[test]
fn a_renewal_or_a_greeting_on_a_join_connection_is_refused() {
    use connectrpc::client::{ClientConfig, Http2Connection};
    let scratch = Scratch::new();
    let env = RealEnv::new();
    run(async {
        let (a, _node, address) = cluster_in(&env, &scratch).await;
        let fingerprint = cluster::show(&env, &a).await.unwrap().fingerprint;
        let (host, port) = cluster::split_address(&address).unwrap();
        for call in ["renew", "hello"] {
            let (tls, _) = urd_ca::join::connect(&env, &host, port, fingerprint)
                .await
                .unwrap();
            let once = Arc::new(Mutex::new(Some(tls)));
            let connector = tower::service_fn(move |_: http::Uri| {
                let taken = once.lock().unwrap().take();
                async move {
                    taken
                        .map(hyper_util::rt::TokioIo::new)
                        .ok_or_else(|| io::Error::other("used"))
                }
            });
            let uri: http::Uri = "http://node.urd.invalid".parse().unwrap();
            let connection = Http2Connection::builder()
                .lazy_with_connector(connector, uri.clone())
                .shared(1);
            let client = pb::ClusterClient::new(connection, ClientConfig::new(uri));
            let code = match call {
                "renew" => {
                    client
                        .renew(pb::RenewRequest::default())
                        .await
                        .map(|_| ())
                        .unwrap_err()
                        .code
                }
                _ => {
                    client
                        .hello(pb::HelloRequest::default())
                        .await
                        .map(|_| ())
                        .unwrap_err()
                        .code
                }
            };
            assert_eq!(code, ErrorCode::Unauthenticated, "{call}");
        }
    });
}
