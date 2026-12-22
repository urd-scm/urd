//! When the network fails, or the server is not one, a call fails with
//! [`Error::Transport`], never a panic, and never later than the client's timeout: nothing
//! listens; the server goes away in the middle of a call, or resets it; the answer is
//! garbage, or of the wrong shape, or an error whose code does not go with it; no answer
//! comes. Over the loopback, then in the simulation, where the server's host crashes or the
//! network splits during a call.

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

mod common;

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
use urd_env::{Env, Listener, Net, RealEnv};
use urd_proto::v1::error as pe;
use urd_rpc::RemoteClient;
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
