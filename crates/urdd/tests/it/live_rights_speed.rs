//! What reading a person's rights at each call costs: under 5 µs added to a call. Measured
//! two ways: the check of a token, in this process, for a token of written rights and for a
//! person's token of a sign-in, both seen before, in a second and a version of the people
//! already checked, the first in its second, and the first after the people change; and a
//! small read on the loopback, at the client, one call with each token in turn. Run by hand,
//! built for release:
//!
//! ```text
//! cargo test --release -p urdd --test it -- --ignored --nocapture live_rights_speed::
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

use common::keys::TestKey;
use common::signin::sign_in;
use common::{Running, folder_with, run};
use urd_auth::{Call, Op, Repos, Rights, Target, Token, Verifier};
use urd_engine::RepoApi;
use urd_env::{Env as _, RealEnv};
use urdd::roster::Roster;
use urdd::users::{self, Access};
use urdd::{Config, folder};

/// How many times each measure runs, after a few that warm the caches up.
const ROUNDS: usize = 20_000;

/// The median of `times`.
fn median(mut times: Vec<Duration>) -> Duration {
    times.sort_unstable();
    times[times.len() / 2]
}

/// Microseconds, for a person.
fn us(time: Duration) -> f64 {
    time.as_secs_f64() * 1e6
}

/// Whether `time` is within `budget`.
fn within(time: Duration, budget: Duration) -> &'static str {
    if time <= budget { "within" } else { "OVER" }
}

/// The median time of `step`.
fn timed(rounds: usize, mut step: impl FnMut()) -> Duration {
    let mut times = Vec::with_capacity(rounds);
    for n in 0..rounds + 100 {
        let begun = Instant::now();
        step();
        let elapsed = begun.elapsed();
        if n >= 100 {
            times.push(elapsed);
        }
    }
    median(times)
}

/// A folder with `mono`, and ada, who writes it and signs in with `key`.
async fn folder(key: &TestKey) -> (common::Scratch, std::path::PathBuf) {
    let env = RealEnv::new();
    let (scratch, dir) = folder_with(&Config::default(), &["mono"]).await;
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
    (scratch, dir)
}

/// A token of written rights of ada, as one made before rights were read at each call.
async fn written(dir: &std::path::Path) -> Token {
    let env = RealEnv::new();
    let rights = Rights {
        user: "ada".to_owned(),
        grants: vec![(Repos::One("mono".to_owned()), Op::Write)],
        users: vec![],
        mint: vec![],
        manage: Vec::new(),
        create: false,
        by: None,
        expires: env.now() + Duration::from_hours(1),
    };
    folder::read_key(&env, dir)
        .await
        .unwrap()
        .mint_rights(&env, &rights)
        .unwrap()
}

#[test]
#[ignore = "a measure, run by hand in release"]
fn the_check_of_a_persons_token() {
    run(async {
        let env = RealEnv::new();
        let key = TestKey::new(9, "ada@laptop");
        let (_scratch, dir) = folder(&key).await;
        let running = Running::start_known(&dir).await;
        let person: Token = sign_in(&running.bare_client("mono"), "ada", &key)
            .await
            .unwrap()
            .token
            .parse()
            .unwrap();
        let written = written(&dir).await;
        running.stop().await;

        let roster = Roster::load(&env, &dir).await.unwrap();
        let verifier = Verifier::new(urdd::tokens::public_key(&env, &dir).await.unwrap())
            .with_people(roster.clone());
        // As the server checks a call, having found its repository: by its name and its id.
        let registry = urdd::registry::Registry::load(&env, &dir).await.unwrap();
        let mut id = String::new();
        let call = Call {
            target: common::found(&registry, Target::Repo("mono"), &mut id),
            op: Op::Write,
        };
        let now = env.now();
        let check = |token: &Token| {
            verifier.check(token.as_str(), &call, now).unwrap();
        };
        let before = timed(ROUNDS, || check(&written));
        let after = timed(ROUNDS, || check(&person));
        // Each check the first in its second: the engine run, with the rights read before.
        let mut second = 0;
        let mut cold = |token: &Token| {
            second += 1;
            let at = now + Duration::from_secs(second);
            verifier.check(token.as_str(), &call, at).unwrap();
        };
        let written_cold = timed(ROUNDS / 10, || cold(&written));
        let person_cold = timed(ROUNDS / 10, || cold(&person));
        // Each check the first after a change of the people, by hand: the rights read
        // again, and the engine run. The change and the look at it are not timed.
        let file = dir.join(users::USERS_DIR).join("ada.toml");
        let (one, two) = (common::read_file(&file).unwrap(), {
            let mut more = common::read_file(&file).unwrap();
            more.extend_from_slice(b"# changed\n");
            more
        });
        let mut times = Vec::new();
        for n in 0..ROUNDS / 10 {
            common::write_file(&file, if n % 2 == 0 { &two } else { &one });
            roster.look(&env, &dir).await.unwrap();
            let begun = Instant::now();
            check(&person);
            times.push(begun.elapsed());
        }
        let changed = median(times);
        let added = after.saturating_sub(before);
        for (what, time) in [
            ("a check of a token of written rights", before),
            ("a check of a person's token", after),
            ("written rights, the first in its second", written_cold),
            ("a person's, the first in its second", person_cold),
            ("a person's, the first after a change", changed),
        ] {
            println!("{what:<44} median {:>8.3} µs", us(time));
        }
        println!(
            "added to a check by the people             median {:>8.3} µs   budget 5 µs: {}",
            us(added),
            within(added, Duration::from_micros(5))
        );
    });
}

#[test]
#[ignore = "a measure, run by hand in release"]
fn a_small_read_on_the_loopback() {
    run(async {
        let key = TestKey::new(9, "ada@laptop");
        let (_scratch, dir) = folder(&key).await;
        let running = Running::start_known(&dir).await;
        let person: Token = sign_in(&running.bare_client("mono"), "ada", &key)
            .await
            .unwrap()
            .token
            .parse()
            .unwrap();
        let written = written(&dir).await;
        // One call with each token in turn, so that both meet the same machine.
        let clients =
            [&written, &person].map(|token| running.bare_client("mono").with_token(token));
        let mut times = [Vec::new(), Vec::new()];
        for n in 0..4000 + 100 {
            for (client, times) in clients.iter().zip(&mut times) {
                let begun = Instant::now();
                client.caller().await.unwrap();
                if n >= 100 {
                    times.push(begun.elapsed());
                }
            }
        }
        let results = times.map(median);
        for (what, time) in ["written rights", "a person's token"].iter().zip(results) {
            println!("a small read, {what:<30} median {:>8.3} µs", us(time));
        }
        let added = results[1].saturating_sub(results[0]);
        println!(
            "added to a small read by the people        median {:>8.3} µs   budget 5 µs: {}",
            us(added),
            within(added, Duration::from_micros(5))
        );
        running.stop().await;
    });
}
