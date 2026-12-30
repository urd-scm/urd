//! Git's own walks of a whole history, timed: what `urd import git` run again with nothing
//! new, and `urd import verify git`, are measured beside. Printed, not asserted, since a
//! machine shared with other work gives times that vary.
//!
//! They read the repository of git that `URD_IMPORT_BENCH_REPO` names, which they never
//! write to, and are skipped without it. Run them in a release build:
//!
//! ```sh
//! URD_IMPORT_BENCH_REPO=/path/to/the/repository \
//!   cargo test --release -p urd-cli --test it -- --ignored --nocapture walk_speed::
//! ```
//!
//! - `their_walk`: `git rev-list --all`, the commits of every reference;
//! - `their_walk_of_trees`: `git rev-list --all --format=%T`, which reads every commit for
//!   its tree.
//!
//! Each runs three times, its output thrown away.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "a measurement may panic on bad fixtures"
)]
#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "a measurement of real processes on the real clock"
)]

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Instant;

/// The repository of git, if one is named.
fn repository() -> Option<PathBuf> {
    let repo = std::env::var_os("URD_IMPORT_BENCH_REPO").map(PathBuf::from);
    if repo.is_none() {
        eprintln!("URD_IMPORT_BENCH_REPO is not set: nothing to measure");
    }
    repo
}

/// The load of the machine, as the system gives it.
fn load() -> String {
    std::fs::read_to_string("/proc/loadavg").map_or_else(
        |_| "unknown".to_owned(),
        |load| {
            load.split_whitespace()
                .take(3)
                .collect::<Vec<_>>()
                .join(" ")
        },
    )
}

/// Times `git rev-list` with `args` on the repository, three times.
fn walk(args: &[&str]) {
    let Some(repo) = repository() else { return };
    for run in 1..=3 {
        let mut git = Command::new("git");
        for (name, _) in std::env::vars_os() {
            if name
                .to_string_lossy()
                .to_ascii_uppercase()
                .starts_with("GIT_")
            {
                git.env_remove(name);
            }
        }
        git.env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_DIR", &repo)
            .args(["rev-list", "--all"])
            .args(args)
            .stdout(Stdio::null());
        let before = load();
        let start = Instant::now();
        let status = git.status().unwrap();
        let took = start.elapsed();
        assert!(status.success());
        println!(
            "rev-list --all {}: run {run}, {:.2} s, load before {before}, after {}",
            args.join(" "),
            took.as_secs_f64(),
            load()
        );
    }
}

#[test]
#[ignore = "a measurement, run by hand in release"]
fn their_walk() {
    walk(&[]);
}

#[test]
#[ignore = "a measurement, run by hand in release"]
fn their_walk_of_trees() {
    walk(&["--format=%T"]);
}
