//! What the changes of a repository's life cost: a rename, a delete and a restore, each
//! under 50 ms, a delete closing the repository it held open; a purge answered once it
//! began, the rest done after. And a read of a repository by its name, and by an old name,
//! which the server finds once per call. Measured as whole calls on the loopback, at the
//! client, the median of 20. Run by hand, built for release:
//!
//! ```text
//! cargo test --release -p urdd --test it -- --ignored --nocapture lifecycle_speed::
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

use common::signin::{create_repo, delete_repo, purge_repo, rename_repo, restore_repo};
use common::{Running, folder_with, run};
use urd_engine::RepoApi;
use urdd::Config;

/// The changes measured of each kind.
const ROUNDS: usize = 20;

/// The reads measured, after those that open the connection.
const READS: usize = 200;

/// The median of `times`.
fn median(mut times: Vec<Duration>) -> Duration {
    times.sort_unstable();
    times[times.len() / 2]
}

/// Milliseconds, for a person.
fn ms(time: Duration) -> f64 {
    time.as_secs_f64() * 1000.0
}

/// Prints the median of `times`, the times of `what`, against `budget` if there is one.
fn report(what: &str, times: Vec<Duration>, budget: Option<Duration>) {
    let time = median(times);
    match budget {
        Some(budget) => println!(
            "{what}: {:.2} ms, {} the budget of {:.0} ms",
            ms(time),
            if time <= budget { "within" } else { "OVER" },
            ms(budget)
        ),
        None => println!("{what}: {:.3} ms", ms(time)),
    }
}

#[test]
#[ignore = "a measure, run by hand: see the module's documentation"]
fn a_rename_a_delete_a_restore_and_a_purge() {
    run(async {
        let (_scratch, dir) = folder_with(&Config::default(), &["mono"]).await;
        let running = Running::start_known(&dir).await;
        let admin = running.client("mono");
        let (mut renames, mut deletes, mut restores, mut purges) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        for n in 0..ROUNDS {
            let (name, new_name) = (format!("life/{n}"), format!("moved/{n}"));
            create_repo(&admin, &name, false, &[]).await.unwrap();
            // Open, as a repository in use is.
            running.client(&name).refs(None, 1).await.unwrap();
            let begun = Instant::now();
            rename_repo(&admin, &name, &new_name).await.unwrap();
            renames.push(begun.elapsed());
            let begun = Instant::now();
            delete_repo(&admin, &new_name).await.unwrap();
            deletes.push(begun.elapsed());
            let begun = Instant::now();
            restore_repo(&admin, &new_name).await.unwrap();
            restores.push(begun.elapsed());
            running.client(&new_name).refs(None, 1).await.unwrap();
            let begun = Instant::now();
            purge_repo(&admin, &new_name, &new_name).await.unwrap();
            purges.push(begun.elapsed());
        }
        let budget = Some(Duration::from_millis(50));
        report("a rename of an open repository", renames, budget);
        report("a delete, the repository closed", deletes, budget);
        report("a restore", restores, budget);
        report("a purge, answered once it began", purges, None);
        create_repo(&admin, "web", false, &[]).await.unwrap();
        rename_repo(&admin, "web", "site").await.unwrap();
        let (by_name, by_old) = (running.client("site"), running.client("web"));
        let mut reads = (Vec::new(), Vec::new());
        for n in 0..READS + 20 {
            let begun = Instant::now();
            by_name.refs(None, 10).await.unwrap();
            let named = begun.elapsed();
            let begun = Instant::now();
            by_old.refs(None, 10).await.unwrap();
            if n >= 20 {
                reads.0.push(named);
                reads.1.push(begun.elapsed());
            }
        }
        report("a read by the name", reads.0, None);
        report("a read by an old name", reads.1, None);
        running.stop().await;
    });
}
