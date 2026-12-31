//! The limits of a server: past the calls in flight, in all or on one connection, past the
//! bytes of requests being read, a call is refused at once with `resource_exhausted`; past
//! its time, it is cut with `deadline_exceeded`. None hangs, and a cut call leaves the
//! repository as a call that failed may.
//!
//! Calls are held in flight by requests that declare a body and never send it: the server
//! takes their permits when it reads their headers, and waits for the rest. A request that
//! declares no length counts for the bytes of it read so far. Calls with no token count by
//! their address too.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]
#![allow(
    clippy::disallowed_types,
    reason = "the streams of the real network are tokio's, which these requests write to"
)]

use crate::common;

use std::future::Future;
use std::time::Duration;

use common::{Running, folder_with, raw, run};
use tokio::io::AsyncWriteExt;
use urd_engine::{Error, RepoApi, TransportKind};
use urd_env::{Env, Net, RealEnv};
use urd_types::id::ContentId;
use urdd::{Config, Limits};

/// How long a test waits for what must come at once, before it calls it a hang.
const HANG: Duration = Duration::from_secs(10);

/// A data folder with the repository `mono`, served with `limits`.
async fn served(limits: Limits) -> (common::Scratch, std::path::PathBuf, Running) {
    let config = Config {
        limits,
        ..Config::default()
    };
    let (scratch, dir) = folder_with(&config, &["mono"]).await;
    let server = Running::start(&dir).await;
    (scratch, dir, server)
}

/// A request to `server` that declares a body of `declared` bytes, and sends none: a call
/// held in flight until the stream is dropped, or its time runs out. Its token is good, so
/// that the server goes on to wait for its body.
async fn stalled(server: &Running, declared: u64) -> tokio::net::TcpStream {
    let mut stream = RealEnv::new()
        .net()
        .connect("127.0.0.1", server.port)
        .await
        .unwrap();
    let head = format!(
        "POST /mono/urd.repo.v1.Repo/HasContents HTTP/1.1\r\nhost: x\r\n\
         authorization: Bearer {}\r\n\
         content-type: application/proto\r\ncontent-length: {declared}\r\n\r\n",
        server.token.as_str()
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    stream
}

/// A request to `server` of a read of the public repository `open`, with no token, that
/// declares a body and sends none: held in flight as [`stalled`] holds its call.
async fn stalled_without_token(server: &Running) -> tokio::net::TcpStream {
    let mut stream = RealEnv::new()
        .net()
        .connect("127.0.0.1", server.port)
        .await
        .unwrap();
    let head = "POST /open/urd.repo.v1.Repo/HasContents HTTP/1.1\r\nhost: x\r\n\
                content-type: application/proto\r\ncontent-length: 100\r\n\r\n";
    stream.write_all(head.as_bytes()).await.unwrap();
    stream
}

/// Whether the server answered on `stream`, or closed it: a held call that was refused.
async fn answered(stream: &mut tokio::net::TcpStream) -> bool {
    let mut byte = [0];
    tokio::time::timeout(
        Duration::from_millis(20),
        tokio::io::AsyncReadExt::read(stream, &mut byte),
    )
    .await
    .is_ok()
}

/// Whether `error` is the refusal of a limit.
fn exhausted(error: &Error) -> bool {
    matches!(
        error,
        Error::Transport(transport)
            if transport.kind == TransportKind::Rejected
                && transport.detail.contains("resource_exhausted")
    )
}

/// Calls `call` until it gives what `wanted` accepts, for at most [`HANG`].
async fn until<T, F, Fut>(what: &str, mut call: F, wanted: impl Fn(&T) -> bool) -> T
where
    F: FnMut() -> Fut,
    Fut: Future<Output = T>,
{
    let deadline = tokio::time::Instant::now() + HANG;
    loop {
        let answer = call().await;
        if wanted(&answer) {
            return answer;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{what}: not within {HANG:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[test]
fn calls_past_the_limit_are_refused_at_once() {
    run(async {
        let (_scratch, _dir, server) = served(Limits {
            calls: 2,
            ..Limits::default()
        })
        .await;
        let repo = server.client("mono");
        repo.has_contents(&[]).await.unwrap();
        let mut held = [stalled(&server, 100).await, stalled(&server, 100).await];
        // Once both are in flight, a third call is refused, and at once. A call that asks
        // before a held one is read takes its place, and the held one is refused: it is sent
        // again.
        let deadline = tokio::time::Instant::now() + HANG;
        loop {
            let start = tokio::time::Instant::now();
            let answer = repo.has_contents(&[]).await;
            if matches!(&answer, Err(error) if exhausted(error))
                && start.elapsed() < Duration::from_secs(2)
            {
                break;
            }
            for stream in &mut held {
                if answered(stream).await {
                    *stream = stalled(&server, 100).await;
                }
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "a call past the limit refused: not within {HANG:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        drop(held);
        // Their permits come back with them.
        let _taken = until(
            "calls taken again",
            || repo.has_contents(&[]),
            Result::is_ok,
        )
        .await;
        server.stop().await;
    });
}

#[test]
fn calls_past_the_limit_of_a_connection_are_refused() {
    run(async {
        let (_scratch, _dir, server) = served(Limits {
            calls_per_connection: 1,
            ..Limits::default()
        })
        .await;
        let repo = server.client("mono");
        let other = server.client("mono");
        repo.has_contents(&[]).await.unwrap();
        // A large call holds the one slot of its connection for a while. It may come while a
        // small call holds the slot, and be refused itself: it is sent again until it gets in.
        let contents: Vec<Vec<u8>> = (0..16_u8).map(|n| vec![n; 1 << 20]).collect();
        let large = tokio::spawn({
            let repo = repo.clone();
            async move {
                loop {
                    match repo.put_contents(contents.clone()).await {
                        Err(error) if exhausted(&error) => tokio::task::yield_now().await,
                        answer => return answer,
                    }
                }
            }
        });
        let (mut refused, mut answered_elsewhere) = (0, 0);
        while !large.is_finished() {
            match repo.has_contents(&[]).await {
                Ok(_) => {}
                Err(error) if exhausted(&error) => refused += 1,
                Err(error) => panic!("not a refusal of the limit: {error:?}"),
            }
            // Another connection has slots of its own.
            other.has_contents(&[]).await.unwrap();
            answered_elsewhere += 1;
        }
        large.await.unwrap().unwrap();
        assert!(refused > 0, "no call refused beside the large one");
        assert!(answered_elsewhere > 0);
        server.stop().await;
    });
}

#[test]
fn bytes_past_the_limit_are_refused() {
    run(async {
        let (_scratch, _dir, server) = served(Limits {
            request_bytes: 1 << 20,
            ..Limits::default()
        })
        .await;
        let repo = server.client("mono");
        // More than the server ever reads at once: refused before its body is read.
        let answer = raw(
            server.port,
            b"POST /mono/urd.repo.v1.Repo/HasContents HTTP/1.1\r\nhost: x\r\n\
              content-type: application/proto\r\ncontent-length: 2097152\r\n\r\n",
            HANG,
        )
        .await;
        assert!(answer.starts_with("HTTP/1.1 429"), "{answer}");
        assert!(answer.contains("resource_exhausted"), "{answer}");

        // Three quarters of the bytes held: a request of 600 KiB does not fit, a small one
        // does. A large one that comes before the held one is read holds its bytes, and the
        // held one is refused: it is sent again.
        let mut held = stalled(&server, 768 << 10).await;
        let large = || repo.put_contents(vec![vec![7; 600 << 10]]);
        let deadline = tokio::time::Instant::now() + HANG;
        while !matches!(large().await, Err(error) if exhausted(&error)) {
            if answered(&mut held).await {
                held = stalled(&server, 768 << 10).await;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "a large request refused: not within {HANG:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        repo.has_contents(&[ContentId::of(b"x")]).await.unwrap();
        drop(held);
        let _taken = until("the bytes taken again", large, Result::is_ok).await;
        server.stop().await;
    });
}

#[test]
fn a_call_is_cut_at_its_time_limit() {
    run(async {
        let (_scratch, _dir, server) = served(Limits {
            call_time: Duration::from_millis(300),
            calls: 1,
            ..Limits::default()
        })
        .await;
        let start = tokio::time::Instant::now();
        let mut held = stalled(&server, 100).await;
        let mut answer = Vec::new();
        tokio::time::timeout(
            HANG,
            tokio::io::AsyncReadExt::read_to_end(&mut held, &mut answer),
        )
        .await
        .expect("the call hung past its time limit")
        .unwrap();
        let took = start.elapsed();
        let answer = String::from_utf8_lossy(&answer);
        assert!(answer.starts_with("HTTP/1.1 504"), "{answer}");
        assert!(answer.contains("deadline_exceeded"), "{answer}");
        assert!(took >= Duration::from_millis(250), "cut after {took:?}");
        // Its permit came back: the one call the server takes is free.
        server.client("mono").has_contents(&[]).await.unwrap();
        server.stop().await;
    });
}

#[test]
fn a_stop_waits_for_the_calls_in_flight_and_answers_them() {
    run(async {
        let (_scratch, _dir, server) = served(Limits {
            calls: 1,
            call_time: Duration::from_secs(600),
            stop_time: Duration::from_secs(600),
            ..Limits::default()
        })
        .await;
        // The body of a request that asks for one content.
        let id = ContentId::of(b"x");
        let mut body = vec![0x0a, 32];
        body.extend_from_slice(id.hash().as_bytes());
        let declared = body.len() as u64;
        // A call held in flight: once the server has read its head, it holds the one call
        // the server takes, and another is refused.
        let repo = server.client("mono");
        let mut held = stalled(&server, declared).await;
        let deadline = tokio::time::Instant::now() + HANG;
        while !matches!(repo.has_contents(&[]).await, Err(error) if exhausted(&error)) {
            if answered(&mut held).await {
                held = stalled(&server, declared).await;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "a call held in flight: not within {HANG:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // The stop waits for it.
        let mut stopping = server.stopping();
        let early = tokio::time::timeout(Duration::from_millis(500), &mut stopping).await;
        assert!(
            early.is_err(),
            "the stop ended with a call in flight: {early:?}"
        );
        // Its body sent, the call is answered, then the stop ends.
        held.write_all(&body).await.unwrap();
        let answer = answer(&mut held).await;
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
        tokio::time::timeout(HANG, stopping)
            .await
            .expect("the stop hung once the call was answered")
            .unwrap()
            .unwrap();
    });
}

#[test]
fn a_call_cut_midway_leaves_the_repository_as_a_failed_call_may() {
    run(async {
        let (_scratch, dir, server) = served(Limits {
            call_time: Duration::from_millis(100),
            ..Limits::default()
        })
        .await;
        let repo = server.client("mono").with_timeout(Duration::from_secs(60));
        // 60 MiB: far longer to read and store than the time limit.
        let contents: Vec<Vec<u8>> = (0..60_u32)
            .map(|n| {
                let mut bytes = n.to_le_bytes().repeat(1 << 18);
                bytes.truncate(1 << 20);
                bytes
            })
            .collect();
        let ids: Vec<ContentId> = contents.iter().map(|bytes| ContentId::of(bytes)).collect();
        let answer = repo.put_contents(contents.clone()).await;
        match &answer {
            Ok(answered) => assert_eq!(answered, &ids),
            Err(Error::Transport(transport)) => {
                assert_eq!(transport.kind, TransportKind::TimedOut, "{transport}");
            }
            Err(other) => panic!("neither an answer nor the time limit: {other:?}"),
        }
        // Each content is there whole, or not at all; now and after a restart.
        let check = |repo: urd_rpc::RemoteClient| {
            let (ids, contents) = (ids.clone(), contents.clone());
            async move {
                let held = repo.has_contents(&ids).await.unwrap();
                for ((id, bytes), held) in ids.iter().zip(&contents).zip(&held) {
                    if *held {
                        let read = repo.read_content(*id).await.unwrap();
                        assert_eq!(read.as_deref(), Some(&bytes[..]), "{id}");
                    }
                }
                held.iter().filter(|held| **held).count()
            }
        };
        let before = check(server.client("mono")).await;
        server.stop().await;
        let server = Running::start(&dir).await;
        let after = check(server.client("mono")).await;
        assert_eq!(before, after);
        if answer.is_ok() {
            assert_eq!(after, ids.len());
        }
        eprintln!(
            "the call was {}; {after} of {} contents stored",
            if answer.is_ok() { "answered" } else { "cut" },
            ids.len()
        );
        server.stop().await;
    });
}

/// A request to `server` of a body of unknown length, sent in chunks: its head, and no
/// chunk yet. Its token is good, so that the server goes on to read its body.
async fn chunked(server: &Running) -> tokio::net::TcpStream {
    let mut stream = RealEnv::new()
        .net()
        .connect("127.0.0.1", server.port)
        .await
        .unwrap();
    let head = format!(
        "POST /mono/urd.repo.v1.Repo/HasContents HTTP/1.1\r\nhost: x\r\n\
         authorization: Bearer {}\r\n\
         content-type: application/proto\r\ntransfer-encoding: chunked\r\n\
         connection: close\r\n\r\n",
        server.token.as_str()
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    stream
}

/// A request to `server` of a body of unknown length, of which `bytes` are sent, and no
/// more: a call in flight that holds the bytes read of it.
async fn holding(server: &Running, bytes: usize) -> tokio::net::TcpStream {
    let mut stream = chunked(server).await;
    for chunk in vec![0x55; bytes].chunks(64 << 10) {
        let head = format!("{:x}\r\n", chunk.len());
        stream.write_all(head.as_bytes()).await.unwrap();
        stream.write_all(chunk).await.unwrap();
        stream.write_all(b"\r\n").await.unwrap();
    }
    stream
}

/// The answer on `stream`, read until the server closes it or [`HANG`] passes.
async fn answer(stream: &mut tokio::net::TcpStream) -> String {
    let mut answer = Vec::new();
    let _ = tokio::time::timeout(
        HANG,
        tokio::io::AsyncReadExt::read_to_end(stream, &mut answer),
    )
    .await;
    String::from_utf8_lossy(&answer).into_owned()
}

#[test]
fn many_calls_that_declare_no_length_are_served_side_by_side() {
    run(async {
        // Room for three requests of the most a server reads, and no more.
        let (_scratch, _dir, server) = served(Limits {
            request_bytes: 3 * urd_rpc::MAX_MESSAGE_BYTES as u64,
            ..Limits::default()
        })
        .await;
        let mut held = Vec::new();
        for _ in 0..16 {
            held.push(chunked(&server).await);
        }
        // All in flight at once: a call that declares a length still gets in.
        let repo = server.client("mono");
        repo.has_contents(&[ContentId::of(b"x")]).await.unwrap();
        // Each ends its body, a request that asks after one content, and is answered.
        let request = {
            let id = ContentId::of(b"x");
            let mut message = vec![0x0a, 32];
            message.extend_from_slice(id.hash().as_bytes());
            message
        };
        for stream in &mut held {
            let chunk = format!("{:x}\r\n", request.len());
            stream.write_all(chunk.as_bytes()).await.unwrap();
            stream.write_all(&request).await.unwrap();
            stream.write_all(b"\r\n0\r\n\r\n").await.unwrap();
        }
        for stream in &mut held {
            let answer = answer(stream).await;
            assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
        }
        server.stop().await;
    });
}

#[test]
fn a_call_that_declares_no_length_is_refused_once_its_bytes_pass_the_limit() {
    run(async {
        let (_scratch, _dir, server) = served(Limits {
            request_bytes: 1 << 20,
            ..Limits::default()
        })
        .await;
        // The bytes read of a body count while its call is in flight: three quarters of
        // the limit sent, a request of 600 KiB does not fit, a small one does.
        let repo = server.client("mono");
        let large = || repo.put_contents(vec![vec![7; 600 << 10]]);
        repo.has_contents(&[]).await.unwrap();
        let mut held = holding(&server, 768 << 10).await;
        let deadline = tokio::time::Instant::now() + HANG;
        loop {
            if matches!(large().await, Err(error) if exhausted(&error)) {
                break;
            }
            // The large call came before the held body was read: if the held one was
            // refused while the large one held its bytes, it is sent again.
            let mut byte = [0];
            let answered = tokio::time::timeout(
                Duration::from_millis(20),
                tokio::io::AsyncReadExt::read(&mut held, &mut byte),
            )
            .await;
            if answered.is_ok() {
                held = holding(&server, 768 << 10).await;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "a large request refused: not within {HANG:?}"
            );
        }
        repo.has_contents(&[ContentId::of(b"x")]).await.unwrap();
        drop(held);
        let _taken = until("the bytes taken again", large, Result::is_ok).await;

        let (mut reading, mut writing) = chunked(&server).await.into_split();
        // The answer is read as it comes, while the body is still being written: a server
        // that closes a connection with bytes it has not read resets it, and on some
        // systems a reset drops what the client had not read yet.
        let answered = tokio::spawn(async move {
            let mut answer = Vec::new();
            let _ = tokio::time::timeout(
                HANG,
                tokio::io::AsyncReadExt::read_to_end(&mut reading, &mut answer),
            )
            .await;
            String::from_utf8_lossy(&answer).into_owned()
        });
        // Two MiB, in chunks of 64 KiB: the server stops reading past its MiB. Writes may
        // fail once it has answered and closed.
        let chunk = vec![0x55; 64 << 10];
        for _ in 0..32 {
            let size = format!("{:x}\r\n", chunk.len());
            if writing.write_all(size.as_bytes()).await.is_err()
                || writing.write_all(&chunk).await.is_err()
                || writing.write_all(b"\r\n").await.is_err()
            {
                break;
            }
        }
        let _ = writing.write_all(b"0\r\n\r\n").await;
        let answer = answered.await.unwrap();
        assert!(answer.starts_with("HTTP/1.1 429"), "{answer}");
        assert!(answer.contains("resource_exhausted"), "{answer}");
        // Its bytes came back.
        let _taken = until("the bytes taken again", large, Result::is_ok).await;
        server.stop().await;
    });
}

#[test]
fn a_client_that_sends_its_whole_body_before_it_reads_gets_the_refusal_on_a_connection_not_reset() {
    run(async {
        let (_scratch, _dir, server) = served(Limits {
            request_bytes: 1 << 20,
            ..Limits::default()
        })
        .await;
        // Two MiB, in chunks of 64 KiB, and the end of the body, before a byte of the answer
        // is read: the server refuses the call past its MiB, and reads the rest of what comes
        // before it closes. Had it closed with bytes unread, it would have reset the
        // connection: the writes after would fail, and on some systems the answer not read
        // yet would be dropped.
        let mut stream = chunked(&server).await;
        let chunk = vec![0x55; 64 << 10];
        for _ in 0..32 {
            let size = format!("{:x}\r\n", chunk.len());
            stream.write_all(size.as_bytes()).await.unwrap();
            stream.write_all(&chunk).await.unwrap();
            stream.write_all(b"\r\n").await.unwrap();
        }
        stream.write_all(b"0\r\n\r\n").await.unwrap();
        let mut answer = Vec::new();
        tokio::time::timeout(
            HANG,
            tokio::io::AsyncReadExt::read_to_end(&mut stream, &mut answer),
        )
        .await
        .unwrap()
        .unwrap();
        let answer = String::from_utf8_lossy(&answer);
        assert!(answer.starts_with("HTTP/1.1 429"), "{answer}");
        assert!(answer.contains("resource_exhausted"), "{answer}");
        // A reset sent as the server closed would have come by now.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let reset = stream.take_error().unwrap();
        assert!(reset.is_none(), "{reset:?}");
        server.stop().await;
    });
}

#[test]
fn calls_with_no_token_past_the_limit_of_their_address_are_refused() {
    run(async {
        let (_scratch, _dir, server) = served(Limits {
            calls_without_token_per_address: 1,
            ..Limits::default()
        })
        .await;
        common::signin::create_repo(&server.client("mono"), "open", true, &[])
            .await
            .unwrap();
        let visitor = server.bare_client("open");
        visitor.has_contents(&[]).await.unwrap();
        let mut held = stalled_without_token(&server).await;
        // Once it is in flight, another call with no token from the address is refused;
        // one with a token is not.
        let deadline = tokio::time::Instant::now() + HANG;
        loop {
            if matches!(visitor.has_contents(&[]).await, Err(error) if exhausted(&error)) {
                break;
            }
            if answered(&mut held).await {
                held = stalled_without_token(&server).await;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "a call with no token refused: not within {HANG:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        server.client("open").has_contents(&[]).await.unwrap();
        drop(held);
        let _taken = until(
            "a call with no token taken again",
            || visitor.has_contents(&[]),
            Result::is_ok,
        )
        .await;
        server.stop().await;
    });
}
