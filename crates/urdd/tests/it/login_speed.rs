//! What a sign-in costs: the check of an SSH signature, Ed25519 and ECDSA P-256, under 1 ms;
//! and a whole sign-in on the loopback, a challenge then its signature, under 5 ms of the
//! server's time, which the time of both calls at the client bounds. Run by hand, built for
//! release:
//!
//! ```text
//! cargo test --release -p urdd --test it -- --ignored --nocapture login_speed::
//! ```
//!
//! It measures, and fails only if a call fails: timings on a shared machine vary too much
//! for a verdict.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]
#![allow(clippy::cast_precision_loss, reason = "timings, for a person to read")]
#![allow(clippy::disallowed_methods, reason = "a measure of real time")]

use crate::common;

use std::time::{Duration, Instant};

use common::keys::{TestKey, login_message};
use common::signin::{challenge, sign_in_with};
use common::{Running, folder_with, run};
use urd_auth::Op;
use urd_auth::ssh::{KeyLine, Signature};
use urd_env::RealEnv;
use urdd::Config;
use urdd::config::Login;
use urdd::users::{self, Access};

/// The median of `times`.
fn median(mut times: Vec<Duration>) -> Duration {
    times.sort_unstable();
    times[times.len() / 2]
}

/// Milliseconds, for a person.
fn ms(time: Duration) -> f64 {
    time.as_secs_f64() * 1000.0
}

/// Whether `time` is within `budget`.
fn within(time: Duration, budget: Duration) -> &'static str {
    if time <= budget { "within" } else { "OVER" }
}

/// A signature that `ssh-keygen` made, of the fixtures of `urd-auth`, and what it signs.
fn fixture(name: &str) -> (Signature, Vec<u8>) {
    let dir =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../urd-auth/tests/fixtures/ssh");
    let armored = std::fs::read_to_string(dir.join(format!("{name}.sig"))).unwrap();
    let message = std::fs::read(dir.join("message")).unwrap();
    (Signature::from_armored(&armored).unwrap(), message)
}

#[test]
#[ignore = "a measure, run by hand in release"]
fn the_check_of_a_signature() {
    let key = TestKey::new(7, "ada@laptop");
    let message = b"urd-login v1\nforge.example\nada\n00".to_vec();
    let armored = key.sign("urd-login", &message);
    let ed25519 = Signature::from_armored(&armored).unwrap();
    let mut cases = vec![("ssh-ed25519, sha512", ed25519, message)];
    for (name, file) in [
        ("ssh-ed25519 of ssh-keygen, sha256", "ed25519-sha256"),
        ("ecdsa-sha2-nistp256, sha512", "ecdsa"),
        ("ecdsa-sha2-nistp256, sha256", "ecdsa-sha256"),
    ] {
        let (signature, signed) = fixture(file);
        cases.push((name, signature, signed));
    }
    for (name, signature, message) in &cases {
        let namespace = signature.namespace().to_owned();
        let mut times = Vec::new();
        for _ in 0..1000 {
            let begun = Instant::now();
            signature.verify(&namespace, message).unwrap();
            times.push(begun.elapsed());
        }
        let median = median(times);
        println!(
            "check of a signature, {name:<34} median {:>7.3} ms   budget 1 ms: {}",
            ms(median),
            within(median, Duration::from_millis(1))
        );
    }
    // Reading the armored text and the key's line, as a sign-in does.
    let line: KeyLine = key.line().parse().unwrap();
    let mut times = Vec::new();
    for _ in 0..1000 {
        let begun = Instant::now();
        let read = Signature::from_armored(&armored).unwrap();
        assert_eq!(*read.key(), line.key);
        times.push(begun.elapsed());
    }
    println!(
        "reading an armored signature              median {:>7.3} ms",
        ms(median(times))
    );
}

#[test]
#[ignore = "a measure, run by hand in release"]
fn a_whole_sign_in_on_the_loopback() {
    run(async {
        let env = RealEnv::new();
        let config = Config {
            login: Login {
                per_second: 100_000,
                ..Login::default()
            },
            ..Config::default()
        };
        let (_scratch, dir) = folder_with(&config, &["mono"]).await;
        let key = TestKey::new(9, "ada@laptop");
        users::add(&env, &dir, "ada", "urdd").await.unwrap();
        users::add_key(
            &env,
            &dir,
            "ada",
            &key.line(),
            ["*".to_owned()].into(),
            None,
            "urdd",
        )
        .await
        .unwrap();
        users::grant(&env, &dir, "ada", "mono", Access::Op(Op::Write), "urdd")
            .await
            .unwrap();
        let running = Running::start_known(&dir).await;
        let client = running.bare_client("mono");
        let line = key.line();
        let (mut asked, mut signed, mut whole) = (Vec::new(), Vec::new(), Vec::new());
        for n in 0..300 {
            let begun = Instant::now();
            let given = challenge(&client, "ada", &line).await.unwrap();
            let challenged = begun.elapsed();
            let signature = key.sign(
                "urd-login",
                &login_message(&given.address, "ada", &given.challenge),
            );
            let begun = Instant::now();
            let answer = sign_in_with(&client, "ada", &given.challenge, &signature)
                .await
                .unwrap();
            let answered = begun.elapsed();
            assert_ne!(answer.token, "");
            // The first calls open the connection.
            if n >= 20 {
                asked.push(challenged);
                signed.push(answered);
                whole.push(challenged + answered);
            }
        }
        let (asked, signed, whole) = (median(asked), median(signed), median(whole));
        println!(
            "a challenge, at the client                median {:>7.3} ms",
            ms(asked)
        );
        println!(
            "a sign-in, at the client                  median {:>7.3} ms",
            ms(signed)
        );
        println!(
            "both, at the client, no signing           median {:>7.3} ms   budget 5 ms: {}",
            ms(whole),
            within(whole, Duration::from_millis(5))
        );
    });
}
