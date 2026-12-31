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
use urd_auth::{Op, Repos, Token};
use urd_engine::RepoApi;
use urd_env::RealEnv;
use urd_proto::auth::v1 as pa;
use urd_types::id::ContentId;
use urdd::users::{self, Access};
use urdd::{Config, Options, tokens};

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
    /// The lines written so far that hold `part`.
    fn lines_with(&self, part: &str) -> Vec<String> {
        let bytes = self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        String::from_utf8(bytes)
            .unwrap()
            .lines()
            .filter(|line| line.contains(part))
            .map(str::to_owned)
            .collect()
    }

    /// The lines of the calls, so far.
    fn calls(&self) -> Vec<String> {
        self.lines_with("urdd::call")
    }
}

/// The number that follows `key=` in `line`.
fn number(line: &str, key: &str) -> u64 {
    let after = line
        .split(&format!("{key}="))
        .nth(1)
        .unwrap_or_else(|| panic!("no {key} in {line}"));
    let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().unwrap()
}

#[test]
fn each_call_is_one_line() {
    let written = Written::default();
    let sink = written.clone();
    tracing_subscriber::fmt()
        .with_writer(move || sink.clone())
        .with_max_level(tracing::Level::INFO)
        .init();
    let mut minted = Vec::new();
    run(async {
        let (_scratch, dir) = folder_with(&Config::default(), &["mono"]).await;
        let server = Running::start(&dir).await;
        let repo = server.client("mono");
        repo.has_contents(&[ContentId::of(b"a"), ContentId::of(b"b")])
            .await
            .unwrap();
        repo.read_content(ContentId::of(b"nothing")).await.unwrap();
        drop(server.client("nope").has_contents(&[]).await.unwrap_err());
        server.admin().list().await.unwrap();
        server.stop().await;

        // A server of plain HTTP to the network says so at its start, and one on the
        // loopback does not.
        let config = Config {
            listen: "0.0.0.0:7700".parse().unwrap(),
            ..Config::default()
        };
        let (_scratch, dir) = folder_with(&config, &[]).await;
        let open = Running::start_with(
            &dir,
            Options {
                insecure_plain: true,
            },
        )
        .await;
        open.stop().await;
        minted.extend(mints().await);
    });
    let warnings = written.lines_with("--insecure-plain");
    assert_eq!(warnings.len(), 1, "{warnings:#?}");
    assert!(
        warnings[0].contains("serving plain HTTP on 0.0.0.0:"),
        "{}",
        warnings[0]
    );
    check_mints(&written, &minted);
    let lines: Vec<String> = written
        .calls()
        .into_iter()
        .filter(|line| !line.contains("method=\"Mint\""))
        .collect();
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
    assert_eq!(number(&lines[0], "bytes_in"), 68, "{}", lines[0]);
    // And of its answer: a byte for each id, with a tag and a length.
    assert_eq!(number(&lines[0], "bytes_out"), 4, "{}", lines[0]);
}

/// Has a token minted for bob by a token of the mint right of `mono`, and one refused: the
/// tokens, the minting one first.
async fn mints() -> Vec<Token> {
    let env = RealEnv::new();
    let (_scratch, dir) = folder_with(&Config::default(), &["mono"]).await;
    users::add(&env, &dir, "bob", users::PROGRAM).await.unwrap();
    users::grant(
        &env,
        &dir,
        "bob",
        "mono",
        Access::Op(Op::Write),
        users::PROGRAM,
    )
    .await
    .unwrap();
    let server = Running::start(&dir).await;
    let mono = Repos::One("mono".to_owned());
    let hour = std::time::Duration::from_hours(1);
    let forge = tokens::mint_right(&env, &dir, "forge", &[mono], hour)
        .await
        .unwrap();
    let client = server.bare_client("mono").with_token(&forge);
    let asked = |user: &str| pa::MintRequest {
        user: user.to_owned(),
        repositories: vec!["mono".to_owned()],
        op: "write".to_owned(),
        ..Default::default()
    };
    let answer = common::signin::mint(&client, asked("bob")).await.unwrap();
    let refused = common::signin::mint(&client, asked("nobody")).await;
    drop(common::signin::failure(refused));
    server.stop().await;
    vec![forge, answer.token.parse().unwrap()]
}

/// That the log of the mints of [`mints`] says who asked, for whom, what and until when, a
/// refusal why, and never a token.
fn check_mints(written: &Written, tokens: &[Token]) {
    let forge = tokens[0].ids().unwrap().remove(0);
    let bob = tokens[1].ids().unwrap().remove(0);
    let lines = written.lines_with("urdd::mint");
    assert_eq!(lines.len(), 2, "{lines:#?}");
    for (line, parts) in [
        (
            &lines[0],
            &[
                "INFO",
                "minted a token",
                &format!("by={forge}"),
                "by_user=forge",
                "user=bob",
                "grants=mono:write",
                "op=write",
                "expires=",
                &format!("id={bob}"),
            ][..],
        ),
        (
            &lines[1],
            &[
                "WARN",
                "refused a mint",
                &format!("by={forge}"),
                "by_user=forge",
                "user=\"nobody\"",
                "repositories=[\"mono\"]",
                "op=\"write\"",
                "why=there is no user nobody",
            ],
        ),
    ] {
        for part in parts {
            assert!(line.contains(part), "{part:?} missing from {line}");
        }
    }
    for token in tokens {
        assert!(
            written.lines_with(token.as_str()).is_empty(),
            "a token in the log"
        );
    }
}
