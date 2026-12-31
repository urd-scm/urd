//! What a mint costs: under 1 ms of the server's time. Measured two ways: the steps of the
//! server, in this process, as a mint takes them (the asking token checked, its mint right
//! of the repository, the user's file read, the rule, the token signed and its id read);
//! and whole calls on the loopback, at the client: a mint, calls refused at each step
//! before it, and a call of the same shape of another service, for comparison. Run by hand,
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

use common::signin::{self, mint};
use common::{Running, folder_with, run};
use urd_auth::{MintedBy, Op, Repos, Target, Verifier};
use urd_env::{Env as _, RealEnv};
use urd_proto::auth::v1 as pa;
use urd_rpc::RemoteClient;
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

/// The median time of `call`, which answers if `answers`, or is refused.
async fn timed<F, E>(mut call: impl FnMut() -> F, answers: bool) -> Duration
where
    F: Future<Output = Result<(), E>>,
    E: std::fmt::Debug,
{
    let mut times = Vec::new();
    for n in 0..ROUNDS + 20 {
        let begun = Instant::now();
        let answer = call().await;
        let elapsed = begun.elapsed();
        assert_eq!(answer.is_ok(), answers, "{answer:?}");
        // The first calls open the connection.
        if n >= 20 {
            times.push(elapsed);
        }
    }
    median(times)
}

/// The median time of a mint of `request` by `client`, which mints if `minted`, or is refused.
async fn calls(client: &RemoteClient, request: &pa::MintRequest, minted: bool) -> Duration {
    // Never the token, in a failure's words: the answer is dropped.
    timed(
        move || async move { mint(client, request.clone()).await.map(drop) },
        minted,
    )
    .await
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
            assert_eq!(grants.len(), 1);
            let maker = MintedBy {
                token: by.token,
                agent: None,
            };
            let scope = asked.intersection(&covered).cloned().collect();
            let person = minting::minted(&bob, &scope, Op::Write, maker, now + minting::MAX_TTL);
            let token = key.mint_person(&env, &person).unwrap();
            let id = token.ids().unwrap();
            let elapsed = begun.elapsed();
            assert_eq!(id.len(), 1);
            if n >= 20 {
                times.push(elapsed);
            }
        }
        let steps = median(times);
        println!(
            "a mint, the server's steps                 median {:>7.3} ms   budget 1 ms: {}",
            ms(steps),
            within(steps, Duration::from_millis(1))
        );

        // A whole call on the loopback, and calls refused at each step before it: at once,
        // for no token; once the token is checked, for an operation no mint gives; once the
        // user is read, for a user that is not.
        let running = Running::start(&dir).await;
        let client = running.bare_client("mono").with_token(&forge);
        let request = pa::MintRequest {
            user: "bob".to_owned(),
            repositories: vec!["mono".to_owned()],
            op: "write".to_owned(),
            ..Default::default()
        };
        let whole = calls(&client, &request, true).await;
        let floor = calls(&running.bare_client("mono"), &request, false).await;
        let admin = pa::MintRequest {
            op: "admin".to_owned(),
            ..request.clone()
        };
        let checked = calls(&client, &admin, false).await;
        let nobody = pa::MintRequest {
            user: "nobody".to_owned(),
            ..request.clone()
        };
        let read = calls(&client, &nobody, false).await;
        // A call of the same shape that answers: a token checked, a user's file read, a
        // short answer.
        let admin = running.client("mono");
        let shown = timed(
            || async { signin::show(&admin, "bob").await.map(drop) },
            true,
        )
        .await;
        for (what, time) in [
            ("a call refused at once, for no token", floor),
            ("refused once the token is checked", checked),
            ("refused once the user is read", read),
            ("a mint, at the client, on the loopback", whole),
            ("a user shown, for comparison", shown),
        ] {
            println!("{what:<42} median {:>7.3} ms", ms(time));
        }
        let server = whole.saturating_sub(floor);
        println!(
            "a mint, the server's part of the call      median {:>7.3} ms   budget 1 ms: {}",
            ms(server),
            within(server, Duration::from_millis(1))
        );
        running.stop().await;
    });
}
