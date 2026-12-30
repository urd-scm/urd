//! When the network fails, or the server is not one, a call fails with
//! [`Error::Transport`], never a panic, and never later than the client's timeout: nothing
//! listens; the connection fails, of a kind the failure says; the server goes away in the
//! middle of a call, or resets it, or cuts it at its time limit; the answer is garbage, or
//! of the wrong shape, or an error whose code does not go with it, or an error of the
//! framework; no answer comes. Over the loopback, then in the simulation, where the
//! server's host crashes or the network splits during a call.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]
#![allow(
    clippy::disallowed_types,
    reason = "the streams of the real network are tokio's, which a reset needs"
)]

use crate::common;

use std::future::Future;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use buffa::Message as _;
use common::fake::Fails;
use common::run;
use http::{HeaderValue, StatusCode, header};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use urd_engine::{Error, RefName, RepoApi, Transport, TransportKind};
use urd_env::sim::Sim;
use urd_env::{Boot, Env, Listener, Net, RealEnv};
use urd_proto::v1::error as pe;
use urd_rpc::{RemoteClient, ServiceOptions};
use urd_types::id::{ChangesetId, ContentId};

/// The timeout of the clients of these tests.
const TIMEOUT: Duration = Duration::from_secs(2);

/// How long a test waits for a client past its timeout before it calls it a hang.
const HANG: Duration = Duration::from_secs(8);

/// A server on the loopback that does `behave` with each connection it accepts.
async fn rogue<F, Fut>(env: &RealEnv, behave: F) -> u16
where
    F: Fn(tokio::net::TcpStream) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let listener = env.net().bind(0).await.unwrap();
    let port = listener.local_port().unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(behave(stream));
        }
    });
    port
}

/// Reads what the client sends first: the start of its request.
async fn read_some(stream: &mut tokio::net::TcpStream) {
    let mut buf = vec![0; 4096];
    drop(stream.read(&mut buf).await);
}

/// The failure of a call to the repository `mono` on `port`, which must be one of the
/// network, within the client's timeout.
async fn failure(env: &RealEnv, port: u16) -> Transport {
    failure_within(env, port, TIMEOUT).await
}

/// As [`failure`], for a client whose timeout is `timeout`.
async fn failure_within(env: &RealEnv, port: u16, timeout: Duration) -> Transport {
    let client = RemoteClient::new(env, &format!("http://127.0.0.1:{port}/mono"))
        .unwrap()
        .with_timeout(timeout);
    let ids = [ContentId::of(b"a"), ContentId::of(b"b")];
    match tokio::time::timeout(timeout + HANG, client.has_contents(&ids)).await {
        Ok(Err(Error::Transport(transport))) => transport,
        Ok(other) => panic!("not a failure of the network: {other:?}"),
        Err(elapsed) => panic!("the call hung past its timeout: {elapsed}"),
    }
}

#[test]
fn a_server_that_is_not_there_is_unreachable() {
    run(async {
        let env = RealEnv::new();
        let listener = env.net().bind(0).await.unwrap();
        let port = listener.local_port().unwrap();
        drop(listener);
        // Windows takes seconds to give up on a port of the loopback that refuses.
        let failure = failure_within(&env, port, Duration::from_secs(20)).await;
        assert_eq!(failure.kind, TransportKind::Unreachable, "{failure}");
        assert!(Error::Transport(failure).is_retry());
    });
}

#[test]
fn a_server_that_goes_away_breaks_the_call() {
    run(async {
        let env = RealEnv::new();
        let at_once = rogue(&env, |stream| async move { drop(stream) }).await;
        let mid_call = rogue(&env, |mut stream| async move {
            read_some(&mut stream).await;
            drop(stream);
        })
        .await;
        for port in [at_once, mid_call] {
            let failure = failure(&env, port).await;
            assert!(
                matches!(
                    failure.kind,
                    TransportKind::Broken | TransportKind::Unreachable
                ),
                "{failure}"
            );
        }
    });
}

#[test]
fn a_reset_breaks_the_call() {
    run(async {
        let env = RealEnv::new();
        let port = rogue(&env, |mut stream| async move {
            read_some(&mut stream).await;
            stream.set_zero_linger().unwrap();
            drop(stream);
        })
        .await;
        let failure = failure(&env, port).await;
        assert!(
            matches!(
                failure.kind,
                TransportKind::Broken | TransportKind::Unreachable
            ),
            "{failure}"
        );
    });
}

#[test]
fn garbage_for_an_answer_fails_the_call() {
    run(async {
        let env = RealEnv::new();
        let port = rogue(&env, |mut stream| async move {
            read_some(&mut stream).await;
            drop(
                stream
                    .write_all(b"\x00\x01garbage, and not HTTP/2 at all\r\n\r\n")
                    .await,
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        })
        .await;
        let failure = failure(&env, port).await;
        assert_ne!(failure.kind, TransportKind::TimedOut, "{failure}");
    });
}

#[test]
fn a_server_that_never_answers_times_out() {
    run(async {
        let env = RealEnv::new();
        let port = rogue(&env, |mut stream| async move {
            read_some(&mut stream).await;
            std::future::pending::<()>().await;
            drop(stream);
        })
        .await;
        let failure = failure(&env, port).await;
        assert_eq!(failure.kind, TransportKind::TimedOut, "{failure}");
    });
}

#[test]
fn a_repository_that_takes_too_long_times_out() {
    run(async {
        let env = RealEnv::new();
        let slow = Arc::new(Fails::slow(
            Error::Unknown(ChangesetId::of(b"x")),
            3 * TIMEOUT,
        ));
        let server = common::Server::start(&env, vec![("mono", slow)]).await;
        let failure = failure(&env, server.port).await;
        assert_eq!(failure.kind, TransportKind::TimedOut, "{failure}");
    });
}

#[test]
fn a_call_past_the_server_s_time_limit_times_out() {
    run(async {
        let env = RealEnv::new();
        let slow = Arc::new(Fails::slow(
            Error::Unknown(ChangesetId::of(b"x")),
            Duration::from_secs(30),
        ));
        let options = ServiceOptions::default().with_time_limit(Duration::from_millis(200));
        let router = urd_rpc::router_with(move |_: &str| Some(Arc::clone(&slow)), &options);
        let server = common::Server::with_router(&env, router).await;
        // The client would wait for a minute: the server cuts the call first.
        let failure = failure_within(&env, server.port, Duration::from_secs(60)).await;
        assert_eq!(failure.kind, TransportKind::TimedOut, "{failure}");
        assert!(failure.detail.starts_with("deadline_exceeded"), "{failure}");
    });
}

/// The real environment, whose every connection fails at once with an error of a kind.
#[derive(Clone)]
struct Failing {
    env: RealEnv,
    net: FailingNet,
}

/// The real network, whose every connection fails at once with an error of `kind`.
#[derive(Clone)]
struct FailingNet {
    net: <RealEnv as Env>::Net,
    kind: io::ErrorKind,
}

impl Net for FailingNet {
    type Listener = <<RealEnv as Env>::Net as Net>::Listener;
    type Stream = <<RealEnv as Env>::Net as Net>::Stream;

    fn bind(&self, port: u16) -> impl Future<Output = io::Result<Self::Listener>> + Send {
        self.net.bind(port)
    }

    fn connect(&self, _: &str, _: u16) -> impl Future<Output = io::Result<Self::Stream>> + Send {
        let kind = self.kind;
        async move { Err(io::Error::new(kind, "the test's network fails")) }
    }
}

impl Env for Failing {
    type Fs = <RealEnv as Env>::Fs;
    type Net = FailingNet;

    fn now(&self) -> std::time::SystemTime {
        self.env.now()
    }

    fn fill_random(&self, buf: &mut [u8]) -> io::Result<()> {
        self.env.fill_random(buf)
    }

    fn fs(&self) -> &Self::Fs {
        self.env.fs()
    }

    fn net(&self) -> &Self::Net {
        &self.net
    }

    fn boot(&self) -> io::Result<Boot> {
        self.env.boot()
    }

    fn blocking<T, F>(&self, work: F) -> impl Future<Output = T> + Send
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        self.env.blocking(work)
    }
}

#[test]
fn a_connection_that_fails_says_how_by_the_error_of_the_system() {
    run(async {
        use io::ErrorKind as K;
        for (kind, expected) in [
            (K::ConnectionRefused, TransportKind::Unreachable),
            (K::NotFound, TransportKind::Unreachable),
            (K::AddrNotAvailable, TransportKind::Unreachable),
            (K::HostUnreachable, TransportKind::Unreachable),
            (K::NetworkUnreachable, TransportKind::Unreachable),
            (K::NetworkDown, TransportKind::Unreachable),
            (K::TimedOut, TransportKind::TimedOut),
            (K::PermissionDenied, TransportKind::Broken),
            (K::ConnectionReset, TransportKind::Broken),
        ] {
            let env = RealEnv::new();
            let failing = Failing {
                net: FailingNet {
                    net: env.net().clone(),
                    kind,
                },
                env,
            };
            let client = RemoteClient::new(&failing, "http://127.0.0.1:9/mono")
                .unwrap()
                .with_timeout(TIMEOUT);
            let answer =
                tokio::time::timeout(TIMEOUT + HANG, client.has_contents(&[ContentId::of(b"a")]))
                    .await
                    .unwrap();
            match answer {
                Err(Error::Transport(failure)) => assert_eq!(failure.kind, expected, "{kind:?}"),
                other => panic!("{kind:?}: {other:?}"),
            }
        }
    });
}

#[test]
fn an_error_of_the_framework_says_what_it_is() {
    run(async {
        let env = RealEnv::new();
        for (status, body, expected) in [
            (
                StatusCode::REQUEST_TIMEOUT,
                r#"{"code":"deadline_exceeded","message":"too late"}"#,
                TransportKind::TimedOut,
            ),
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                r#"{"code":"internal","message":"something broke"}"#,
                TransportKind::Rejected,
            ),
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                r#"{"code":"internal","message":"failed to decode: of the server"}"#,
                TransportKind::Malformed,
            ),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                r#"{"code":"unavailable","message":"later"}"#,
                TransportKind::Rejected,
            ),
        ] {
            let router = axum::Router::new().fallback(move || async move {
                response(status, "application/json", body.as_bytes().to_vec())
            });
            let server = common::Server::with_router(&env, router).await;
            let failure = failure(&env, server.port).await;
            assert_eq!(failure.kind, expected, "{body}: {failure}");
            server.stop().await;
        }
    });
}

/// A server whose every answer is `answer`, until it is dropped.
async fn answering(env: &RealEnv, answer: fn() -> axum::response::Response) -> common::Server {
    let router = axum::Router::new().fallback(move || async move { answer() });
    common::Server::with_router(env, router).await
}

/// An answer of `status`, of the type `content_type`, holding `body`.
fn response(
    status: StatusCode,
    content_type: &'static str,
    body: Vec<u8>,
) -> axum::response::Response {
    let mut response = axum::response::Response::new(axum::body::Body::from(body));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    response
}

#[test]
fn an_answer_that_does_not_decode_is_malformed() {
    run(async {
        let env = RealEnv::new();
        let server = answering(&env, || {
            response(StatusCode::OK, "application/proto", vec![0xff, 0xff, 0xff])
        })
        .await;
        let failure = failure(&env, server.port).await;
        assert_eq!(failure.kind, TransportKind::Malformed, "{failure}");
    });
}

#[test]
fn an_answer_of_the_wrong_shape_is_malformed() {
    run(async {
        let env = RealEnv::new();
        // An empty message: no answer for each id asked.
        let server = answering(&env, || {
            response(StatusCode::OK, "application/proto", Vec::new())
        })
        .await;
        let failure = failure(&env, server.port).await;
        assert_eq!(failure.kind, TransportKind::Malformed, "{failure}");
        // A root tree of no bytes: not an id.
        let client = server.client(&env, "mono");
        match client.root_tree(ChangesetId::of(b"x")).await {
            Err(Error::Transport(Transport {
                kind: TransportKind::Malformed,
                ..
            })) => {}
            other => panic!("{other:?}"),
        }
    });
}

#[test]
fn a_file_with_files_inside_it_is_malformed_and_says_why() {
    run(async {
        let env = RealEnv::new();
        let answers: [fn() -> axum::response::Response; 3] = [
            || file_entry(1, 0),
            || file_entry(0, 1),
            || file_entry(2, 3),
        ];
        for (n, answer) in answers.into_iter().enumerate() {
            let answer = answering(&env, answer).await;
            let client = answer.client(&env, "mono");
            let path = urd_types::path::RepoPath::new("f").unwrap();
            match client.entry(ChangesetId::of(b"x"), &path).await {
                Err(Error::Transport(failure)) => {
                    assert_eq!(failure.kind, TransportKind::Malformed);
                    assert_eq!(
                        failure.detail,
                        "entry: a file with files or directories inside it"
                    );
                }
                other => panic!("answer {n}: {other:?}"),
            }
            answer.stop().await;
        }
    });
}

/// The answer to `Entry` of a regular file with `files` files and `dirs` directories
/// inside it.
fn file_entry(files: u64, dirs: u64) -> axum::response::Response {
    use urd_proto::v1 as pb;
    let answer = pb::EntryResponse {
        entry: buffa::MessageField::some(pb::Entry {
            name: "f".to_owned(),
            kind: buffa::EnumValue::Known(pb::EntryKind::ENTRY_KIND_REGULAR),
            id: vec![7; 32],
            size: 3,
            files,
            dirs,
            ..Default::default()
        }),
        ..Default::default()
    };
    response(StatusCode::OK, "application/proto", answer.encode_to_vec())
}

#[test]
fn an_error_whose_code_does_not_go_with_it_is_malformed() {
    run(async {
        let env = RealEnv::new();
        let server = answering(&env, || {
            // An unknown changeset, said with the code of a refusal.
            let detail = pe::RepoError {
                error: Some(pe::repo_error::Error::Unknown(vec![7; 32])),
                ..Default::default()
            };
            let value =
                base64::engine::general_purpose::STANDARD_NO_PAD.encode(detail.encode_to_vec());
            let body = format!(
                r#"{{"code":"invalid_argument","message":"no","details":[{{"type":"{}","value":"{value}"}}]}}"#,
                urd_proto::ERROR_DETAIL
            );
            response(StatusCode::BAD_REQUEST, "application/json", body.into_bytes())
        })
        .await;
        let failure = failure(&env, server.port).await;
        assert_eq!(failure.kind, TransportKind::Malformed, "{failure}");
    });
}

/// The port of the server in the simulation.
const PORT: u16 = 7700;

/// A simulation of a server whose repository takes a second for each call, and of a client
/// that calls it once; `fault` is done to the network a moment into the call. Gives the
/// client's answer, as text.
fn simulated(seed: u64, fault: fn(&mut Sim<'_>)) -> String {
    let mut sim = Sim::new(seed);
    sim.host("server", |env| async move {
        let slow = Arc::new(Fails::slow(
            Error::Unknown(ChangesetId::of(b"x")),
            Duration::from_secs(1),
        ));
        let listener = env.net().bind(PORT).await?;
        let router = urd_rpc::router(move |_: &str| Some(Arc::clone(&slow)));
        urd_rpc::serve(listener, router, std::future::pending()).await;
        Ok(())
    })
    .unwrap();
    let answer = Arc::new(std::sync::Mutex::new(String::new()));
    let kept = Arc::clone(&answer);
    sim.client("client", |env| async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        let client = RemoteClient::new(&env, &format!("http://server:{PORT}/mono"))
            .map_err(io::Error::other)?
            .with_timeout(Duration::from_secs(5));
        let answer = client.reference(&RefName::new("main").unwrap()).await;
        *kept.lock().unwrap() = format!("{answer:?}");
        Ok(())
    })
    .unwrap();
    let mut faulted = false;
    while !sim.step().unwrap() {
        if !faulted && sim.elapsed() > Duration::from_millis(300) {
            fault(&mut sim);
            faulted = true;
        }
    }
    assert!(
        sim.elapsed() < Duration::from_secs(6),
        "{:?}",
        sim.elapsed()
    );
    answer.lock().unwrap().clone()
}

#[test]
fn in_the_simulation_a_server_that_crashes_during_a_call_breaks_it() {
    for seed in 0..4 {
        let answer = simulated(seed, |sim| sim.crash("server").unwrap());
        assert!(
            answer.starts_with("Err(Transport(Transport { kind: Broken"),
            "{answer}"
        );
    }
}

#[test]
fn in_the_simulation_a_split_network_times_the_call_out() {
    for seed in 0..4 {
        let answer = simulated(seed, |sim| sim.partition("server", "client").unwrap());
        assert!(
            answer.starts_with("Err(Transport(Transport { kind: TimedOut"),
            "{answer}"
        );
    }
}

#[test]
fn in_the_simulation_a_call_without_a_fault_is_answered() {
    let answer = simulated(0, |_| {});
    assert!(answer.starts_with("Err(Unknown("), "{answer}");
}
