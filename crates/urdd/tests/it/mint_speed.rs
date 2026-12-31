//! What a mint costs: under 1 ms of the server's time. Measured two ways: the steps of the
//! server, in this process, as a mint takes them (the asking token checked, its mint right
//! of the repository, the user's file read, the rule, the token signed); and a whole call
//! on the loopback, at the client, which bounds the server's time from above. Run by hand,
//! built for release:
//!
//! ```text
//! cargo test --release -p urdd --test it -- --ignored --nocapture mint_speed::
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

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use common::signin::mint;
use common::{Running, folder_with, run};
use urd_auth::{MintedBy, Op, Repos, Target, Verifier};
use urd_env::{Env as _, RealEnv};
use urd_proto::auth::v1 as pa;
use urdd::users::{self, Access, UserName};
use urdd::{Config, RepoName, folder, minting, tokens};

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

/// How many mints each measure makes, after a few that warm the caches up.
const ROUNDS: usize = 2000;

#[test]
#[ignore = "a measure, run by hand in release"]
fn a_mint_on_the_server() {
    run(async {
        let env = RealEnv::new();
        let (_scratch, dir) = folder_with(&Config::default(), &["mono"]).await;
        users::add(&env, &dir, "bob", "urdd").await.unwrap();
        users::grant(&env, &dir, "bob", "mono", Access::Op(Op::Write), "urdd")
            .await
            .unwrap();
        let mono = Repos::One("mono".to_owned());
        let hour = Duration::from_hours(1);
        let forge = tokens::mint_right(&env, &dir, "forge", &[mono], hour)
            .await
            .unwrap();

        // The steps of the server, in this process.
        let key = folder::read_key(&env, &dir).await.unwrap();
        let verifier = Verifier::new(key.public());
        let bob = UserName::new("bob").unwrap();
        let asked: BTreeSet<RepoName> = [RepoName::new("mono").unwrap()].into();
        let mut times = Vec::new();
        for n in 0..ROUNDS + 20 {
            let begun = Instant::now();
            let now = env.now();
            let by = verifier.caller(forge.as_str(), now).unwrap();
            let mut covered = BTreeSet::new();
            for repo in &asked {
                if verifier
                    .check_mint(forge.as_str(), Target::Repo(repo.as_str()), now)
                    .is_ok()
                {
                    covered.insert(repo.clone());
                }
            }
            let user = users::read(&env, &dir, &bob).await.unwrap();
            let grants = minting::rights(user.as_ref(), &asked, &covered, Op::Write).unwrap();
            let maker = MintedBy {
                token: by.token,
                agent: None,
            };
            let rights = minting::minted(&bob, grants, maker, now + minting::MAX_TTL);
            let token = key.mint_rights(&env, &rights).unwrap();
            let elapsed = begun.elapsed();
            assert_ne!(token.as_str(), "");
            if n >= 20 {
                times.push(elapsed);
            }
        }
        let steps = median(times);
        println!(
            "a mint, the server's steps                median {:>7.3} ms   budget 1 ms: {}",
            ms(steps),
            within(steps, Duration::from_millis(1))
        );

        // A whole call on the loopback.
        let running = Running::start(&dir).await;
        let client = running.bare_client("mono").with_token(&forge);
        let request = pa::MintRequest {
            user: "bob".to_owned(),
            repositories: vec!["mono".to_owned()],
            op: "write".to_owned(),
            ..Default::default()
        };
        let mut times = Vec::new();
        for n in 0..ROUNDS + 20 {
            let begun = Instant::now();
            let answer = mint(&client, request.clone()).await.unwrap();
            let elapsed = begun.elapsed();
            assert_eq!(answer.grants.len(), 1);
            // The first calls open the connection.
            if n >= 20 {
                times.push(elapsed);
            }
        }
        let whole = median(times);
        println!(
            "a mint, at the client, on the loopback    median {:>7.3} ms   budget 1 ms: {}",
            ms(whole),
            within(whole, Duration::from_millis(1))
        );
        running.stop().await;
    });
}
