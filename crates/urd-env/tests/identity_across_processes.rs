//! What `urd_env::RealEnv` says of the machine from one process to the next: the test starts
//! this test binary again, as other processes that report what they see, and compares.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use std::fmt::Write as _;
use std::io::Write as _;

use urd_env::{Env, RealEnv};

/// What starts each line that the other process reports.
const REPORT: &str = "urd-env identity:";

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut out, byte| {
        write!(out, "{byte:02x}").unwrap();
        out
    })
}

/// What this process sees: its boot, or why it has none.
fn seen_here() -> Vec<String> {
    let boot = match RealEnv::new().boot() {
        Ok(boot) => hex(&boot.to_bytes()),
        Err(err) => format!("none: {:?}", err.kind()),
    };
    vec![format!("boot {boot}")]
}

#[test]
#[ignore = "run by the tests across processes, in another process"]
fn report_identity() {
    let mut out = std::io::stdout();
    for line in seen_here() {
        writeln!(out, "{REPORT} {line}").unwrap();
    }
    out.flush().unwrap();
}

/// What another process, this test binary running [`report_identity`], sees.
#[allow(
    clippy::disallowed_methods,
    reason = "the test compares what two processes see, so it starts one"
)]
fn seen_in_another_process() -> Vec<String> {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "report_identity", "--ignored", "--nocapture"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    // The test harness may print on the same line before the test does.
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .filter_map(|line| line.split_once(REPORT))
        .map(|(_, seen)| seen.trim().to_owned())
        .collect()
}

#[test]
fn processes_one_after_the_other_see_the_same_boot() {
    let here = seen_here();
    let first = seen_in_another_process();
    let second = seen_in_another_process();
    assert_eq!(first, here, "another process");
    assert_eq!(second, here, "a process after it");
}
