//! What a making of a repository costs, and a read of a public repository with no token:
//! a making, its first grants and its record included, under 50 ms; a read with no token
//! no slower than the same read with a token. Measured as whole calls on the loopback, at
//! the client. Run by hand, built for release:
//!
//! ```text
//! cargo test --release -p urdd --test it -- --ignored --nocapture making_speed::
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

use common::signin::create_repo;
use common::{Running, folder_with, run};
use urd_auth::{Op, Repos};
use urd_engine::RepoApi;
use urd_env::RealEnv;
use urdd::users;
use urdd::{Config, tokens};

/// The calls measured, after those that open the connection.
const ROUNDS: usize = 200;

/// The makings measured.
const MAKINGS: usize = 50;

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

#[test]
#[ignore = "a measure, run by hand: see the module's documentation"]
fn a_making_and_a_read_with_no_token() {
    run(async {
        let (_scratch, dir) = folder_with(&Config::default(), &[]).await;
        let env = RealEnv::new();
        for user in ["ada", "bob"] {
            users::add(&env, &dir, user, "urdd").await.unwrap();
        }
        let running = Running::start_known(&dir).await;
        let admin = running.client("open");
        let mut makings = Vec::new();
        for n in 0..MAKINGS {
            let name = format!("made/{n}");
            let begun = Instant::now();
            create_repo(&admin, &name, false, &[("ada", "write"), ("bob", "read")])
                .await
                .unwrap();
            makings.push(begun.elapsed());
        }
        let making = median(makings);
        let budget = Duration::from_millis(50);
        println!(
            "a making, two first grants: {:.2} ms, {} the budget of {:.0} ms",
            ms(making),
            within(making, budget),
            ms(budget)
        );
        create_repo(&admin, "open", true, &[]).await.unwrap();
        let token = tokens::mint(
            &env,
            &dir,
            "ada",
            &Repos::One("open".to_owned()),
            Op::Read,
            Duration::from_hours(1),
        )
        .await
        .unwrap();
        let signed = running.bare_client("open").with_token(&token);
        let visitor = running.bare_client("open");
        let mut times = (Vec::new(), Vec::new());
        for n in 0..ROUNDS + 20 {
            let begun = Instant::now();
            visitor.refs(None, 10).await.unwrap();
            let anonymous = begun.elapsed();
            let begun = Instant::now();
            signed.refs(None, 10).await.unwrap();
            if n >= 20 {
                times.0.push(anonymous);
                times.1.push(begun.elapsed());
            }
        }
        let (anonymous, signed) = (median(times.0), median(times.1));
        println!(
            "a read of a public repository: {:.3} ms with no token, {:.3} ms with one: {}",
            ms(anonymous),
            ms(signed),
            if anonymous <= signed {
                "no slower"
            } else {
                "SLOWER"
            }
        );
    });
}
