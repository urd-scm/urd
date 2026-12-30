//! What checking a token costs a call: the check itself, and a small read through the
//! loopback with and without one. Run by hand, built for release:
//!
//! ```text
//! cargo test --release -p urd-rpc --test it -- --ignored --nocapture auth_speed::
//! ```
//!
//! It prints each timing against its budget: a check of a token seen before at most 50 µs,
//! its first check in a second too, and a small read with a token within 10% of the same
//! read without. It measures, and fails
//! only if a call fails: timings on a shared machine vary too much for a verdict.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]
#![allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "timings in microseconds, for a person to read"
)]

use crate::common;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use common::{Repo, Server, changeset, content, encoded, path, write};
use tokio::time::Instant;
use urd_auth::{Call, Grant, Narrowing, Op, Repos, RootKey, Target, Token, Verifier};
use urd_engine::{RefName, RefRules, RepoApi, WorkspaceName};
use urd_env::{Env, RealEnv};
use urd_rpc::{Guard, RemoteClient, ServiceOptions};

/// The duration at `quantile` of sorted `durations`.
fn at(durations: &[Duration], quantile: f64) -> Duration {
    let index = ((durations.len() - 1) as f64 * quantile).round() as usize;
    durations[index]
}

fn micros(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1e6
}

/// Times `check` `times` times: each duration, sorted.
fn times(times: usize, mut check: impl FnMut()) -> Vec<Duration> {
    let mut durations = Vec::with_capacity(times);
    for _ in 0..times {
        let start = Instant::now();
        check();
        durations.push(start.elapsed());
    }
    durations.sort();
    durations
}

/// Prints the median and the 99th percentile of `durations`, against `budget` if it has one.
fn report(what: &str, durations: &[Duration], budget: Option<Duration>) {
    let (median, high) = (at(durations, 0.5), at(durations, 0.99));
    let verdict = budget.map_or_else(String::new, |budget| {
        format!(
            "budget {:>6.1} µs   {}",
            micros(budget),
            if median <= budget { "ok" } else { "OVER" }
        )
    });
    println!(
        "{what:<40} median {:>8.1} µs   p99 {:>8.1} µs   {verdict}",
        micros(median),
        micros(high),
    );
}

/// A key, and a token of it that writes `mono` for an hour.
fn minted(env: &RealEnv) -> (RootKey, Token) {
    let key = RootKey::generate(env).unwrap();
    let grant = Grant {
        user: "ada".to_owned(),
        repos: Repos::One("mono".to_owned()),
        op: Op::Write,
        expires: env.now() + Duration::from_hours(1),
    };
    let token = key.mint(env, &grant).unwrap();
    (key, token)
}

#[test]
#[ignore = "a measure, run by hand in release"]
fn what_a_check_costs() {
    let env = RealEnv::new();
    let (key, token) = minted(&env);
    let narrowed = token.narrow(&env, &[Narrowing::AtMost(Op::Read)]).unwrap();
    let call = Call {
        target: Target::Repo("mono"),
        op: Op::Read,
    };
    let budget = Some(Duration::from_micros(50));

    // A token never seen: its signature verified, then its checks run.
    let first = times(200, || {
        let verifier = Verifier::new(key.public());
        verifier.check(token.as_str(), &call, env.now()).unwrap();
    });
    report("a token never seen", &first, None);
    // Seen before, but in another second: its checks run again.
    let verifier = Verifier::new(key.public());
    let mut second = env.now();
    let each_second = times(2_000, || {
        second += Duration::from_secs(1);
        verifier.check(token.as_str(), &call, second).unwrap();
    });
    report("a token seen, in a new second", &each_second, budget);
    let verifier = Verifier::new(key.public());
    verifier.check(token.as_str(), &call, env.now()).unwrap();
    let seen = times(20_000, || {
        verifier.check(token.as_str(), &call, env.now()).unwrap();
    });
    report("a token seen before", &seen, budget);
    verifier.check(narrowed.as_str(), &call, env.now()).unwrap();
    let seen = times(20_000, || {
        verifier.check(narrowed.as_str(), &call, env.now()).unwrap();
    });
    report("a narrowed token seen before", &seen, budget);
    let writing = Call {
        target: Target::Repo("mono"),
        op: Op::Write,
    };
    let refused = times(20_000, || {
        verifier
            .check(narrowed.as_str(), &writing, env.now())
            .unwrap_err();
    });
    report("a narrowed token refused a write", &refused, budget);
}

#[test]
#[ignore = "a measure, run by hand in release"]
fn what_a_check_costs_a_small_read() {
    let env = RealEnv::new();
    let (key, token) = minted(&env);
    common::run(async {
        let repo = Repo::new(env.clone()).await;
        let main = RefName::new("main").unwrap();
        let root = changeset(&[], [(path("a"), write(&content(1)))].into(), 0);
        repo.engine.put_contents(vec![content(1)]).await.unwrap();
        let (bytes, id) = encoded(&root);
        repo.engine
            .create_changesets(&WorkspaceName::default_workspace(), vec![bytes], 1)
            .await
            .unwrap();
        repo.engine
            .make_ref(&main, id, RefRules::default())
            .await
            .unwrap();

        let open = Server::start(&env, vec![("mono", Arc::clone(&repo.engine))]).await;
        let verifier = Arc::new(Verifier::new(key.public()));
        let options = ServiceOptions::default()
            .with_interceptor(Arc::new(Guard::repositories(env.clone(), verifier)));
        let engine = Arc::clone(&repo.engine);
        let repos: BTreeMap<String, _> = [("mono".to_owned(), engine)].into();
        let router = urd_rpc::router_with(move |name: &str| repos.get(name).cloned(), &options);
        let checked = Server::with_router(&env, router).await;
        let without = open.client(&env, "mono");
        let with = checked.client(&env, "mono").with_token(&token);

        // In turns, so that what the machine does meanwhile weighs on both alike.
        let read = |client: &RemoteClient| {
            let (client, main) = (client.clone(), main.clone());
            async move {
                let start = Instant::now();
                client.reference(&main).await.unwrap().unwrap();
                start.elapsed()
            }
        };
        for _ in 0..200 {
            read(&without).await;
            read(&with).await;
        }
        let (mut open_times, mut checked_times) = (Vec::new(), Vec::new());
        for _ in 0..5_000 {
            open_times.push(read(&without).await);
            checked_times.push(read(&with).await);
        }
        open_times.sort();
        checked_times.sort();
        let (bare, guarded) = (at(&open_times, 0.5), at(&checked_times, 0.5));
        let apart = (guarded.as_secs_f64() / bare.as_secs_f64() - 1.0) * 100.0;
        println!(
            "a small read, no token {:>8.1} µs   with a token {:>8.1} µs   {apart:>+5.1}%   \
             budget 10%   {}",
            micros(bare),
            micros(guarded),
            if apart <= 10.0 { "ok" } else { "OVER" }
        );
        println!(
            "                p99    {:>8.1} µs                {:>8.1} µs",
            micros(at(&open_times, 0.99)),
            micros(at(&checked_times, 0.99))
        );
        open.stop().await;
        checked.stop().await;
    });
}
