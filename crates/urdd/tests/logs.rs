//! The log: one line per call, with its repository, its method, its duration, its outcome
//! and the bytes in and out, whatever answered it.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

mod common;

use std::io;
use std::sync::{Arc, Mutex, PoisonError};

use common::{Running, folder_with, run};
use urd_engine::RepoApi;
use urd_env::RealEnv;
use urd_types::id::ContentId;
use urdd::{AdminClient, Config};

/// What the log wrote.
#[derive(Clone, Default)]
struct Written(Arc<Mutex<Vec<u8>>>);

impl io::Write for Written {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Written {
    /// The lines of the calls, so far.
    fn calls(&self) -> Vec<String> {
        let bytes = self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        String::from_utf8(bytes)
            .unwrap()
            .lines()
            .filter(|line| line.contains("urdd::call"))
            .map(str::to_owned)
            .collect()
    }
}

#[test]
fn each_call_is_one_line() {
    let written = Written::default();
    let sink = written.clone();
    tracing_subscriber::fmt()
        .with_writer(move || sink.clone())
        .with_max_level(tracing::Level::INFO)
        .init();
    run(async {
        let (_scratch, dir) = folder_with(&Config::default(), &["mono"]).await;
        let server = Running::start(&dir).await;
        let repo = server.client("mono");
        repo.has_contents(&[ContentId::of(b"a"), ContentId::of(b"b")])
            .await
            .unwrap();
        repo.read_content(ContentId::of(b"nothing")).await.unwrap();
        drop(server.client("nope").has_contents(&[]).await.unwrap_err());
        let admin =
            AdminClient::new(&RealEnv::new(), &format!("127.0.0.1:{}", server.admin_port)).unwrap();
        admin.list().await.unwrap();
        server.stop().await;
    });
    let lines = written.calls();
    assert_eq!(lines.len(), 4, "{lines:#?}");
    let has = |line: &str, parts: &[&str]| {
        for part in parts {
            assert!(line.contains(part), "{part:?} missing from {line}");
        }
    };
    has(
        &lines[0],
        &[
            "repo=\"mono\"",
            "method=\"HasContents\"",
            "outcome=\"ok\"",
            "ms=",
            "bytes_in=",
            "bytes_out=",
        ],
    );
    has(&lines[1], &["method=\"ReadContent\"", "outcome=\"ok\""]);
    has(
        &lines[2],
        &[
            "repo=\"nope\"",
            "method=\"HasContents\"",
            "outcome=\"not_found\"",
        ],
    );
    has(
        &lines[3],
        &[
            "repo=\"-\"",
            "method=\"ListRepositories\"",
            "outcome=\"ok\"",
        ],
    );
    // The bytes of the first request: two ids of 32 bytes, each with a tag and a length.
    assert!(lines[0].contains("bytes_in=68"), "{}", lines[0]);
}
