//! The real program, run once as a process: what it reads of the process reaches the
//! library, and its exit code is the library's.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

mod support;

use std::path::Path;
use std::process::{Command, Output};

#[allow(
    clippy::disallowed_methods,
    reason = "this test runs the program as a process, which is what it tests"
)]
fn urd(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_urd"))
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn version_exits_zero_and_prints_the_version() {
    let output = urd(&["version"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!("urd {}\n", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn a_line_that_does_not_parse_exits_one() {
    let output = urd(&["nonsense"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .starts_with("urd: unrecognized subcommand 'nonsense'")
    );
}

/// Runs the program in `dir` with `args`, the variable `TZ` set to `zone`, and an identity.
#[allow(
    clippy::disallowed_methods,
    reason = "this test runs the program as a process, which is what it tests"
)]
fn urd_in_zone(dir: &Path, args: &[&str], zone: &str) -> Output {
    let output = Command::new(env!("CARGO_BIN_EXE_urd"))
        .args(args)
        .current_dir(dir)
        .env("TZ", zone)
        .env("URD_USER_NAME", "Ada Lovelace")
        .env("URD_USER_EMAIL", "ada@example.com")
        // No file of the person running the tests.
        .env("URD_CONFIG", dir.join("no-such-config.toml"))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    output
}

/// A commit by the program in a new repository, `TZ` set to `zone`: what it wrote on
/// standard error, and the offset from UTC its changeset recorded.
fn commit_in_zone(zone: &'static str) -> (String, i16) {
    support::on_real(|env, dir| async move {
        urd_in_zone(&dir, &["init"], zone);
        support::write(&env, &dir.join("f"), b"f").await;
        let output = urd_in_zone(&dir, &["commit", "-m", "zoned"], zone);
        let head = support::head(&env, &dir).await.unwrap();
        let made = support::changeset(&env, &dir, head).await;
        (
            String::from_utf8(output.stderr).unwrap(),
            made.author_time.offset_minutes,
        )
    })
}

/// The program reads the time zone, and a commit records its offset.
#[test]
fn a_commit_records_the_offset_of_the_local_time_zone() {
    // A rule of POSIX: two and a half hours east of UTC, all year.
    assert_eq!(commit_in_zone("ABC-02:30"), (String::new(), 150));
}

/// A time zone the program can't read: UTC, with a warning.
#[test]
fn an_unknown_time_zone_is_utc_with_a_warning() {
    assert_eq!(
        commit_in_zone("Nowhere/Nothing"),
        (
            "warning: the local time zone is unknown: the time of the changeset is recorded \
             in UTC\n"
                .to_owned(),
            0
        )
    );
}

#[test]
fn json_reaches_standard_output() {
    let output = urd(&["--json", "nonsense"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let document: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(document["code"], "usage");
}
