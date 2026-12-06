//! The real program, run once as a process: what it reads of the process reaches the
//! library, and its exit code is the library's.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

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

#[test]
fn json_reaches_standard_output() {
    let output = urd(&["--json", "nonsense"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let document: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(document["code"], "usage");
}
