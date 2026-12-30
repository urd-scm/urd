//! The bench at tiny sizes, one timed run: every scenario checks that git and urd answer the
//! same thing. Nothing timed is judged: these times say nothing.
//!
//! The bench runs the `urd` built beside it, which a build of the whole workspace makes. If
//! it is missing, or git is not installed, the test fails when the variable `CI` is set,
//! and passes with a message otherwise.
//!
//! The data goes to the system's temporary directory, not to the build's: the repositories
//! the bench makes must not be inside the working copy of another urd repository, which
//! `urd init` refuses, and a source tree tracked by urd itself holds one.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "runs the bench, which runs git and urd as processes on a real disk"
)]

use std::path::PathBuf;
use std::process::Command;

/// The `urd` beside the bench, if there is one; else why the test can't run.
fn urd() -> Result<PathBuf, String> {
    let bench = PathBuf::from(env!("CARGO_BIN_EXE_urd-bench"));
    let urd = bench.with_file_name(format!("urd{}", std::env::consts::EXE_SUFFIX));
    if !urd.exists() {
        return Err(format!(
            "no urd at {}: build the workspace, or `cargo build -p urd-cli`",
            urd.display()
        ));
    }
    if Command::new("git").arg("--version").output().is_err() {
        return Err("git is not installed".to_owned());
    }
    Ok(urd)
}

/// A directory of its own for the data of the test `name`, outside the source tree, empty.
/// A test that passes removes it; one that fails leaves it to look at.
fn data_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("urd-bench-{name}-{}", std::process::id()));
    if dir.exists() {
        std::fs::remove_dir_all(&dir).unwrap();
    }
    dir
}

#[test]
fn every_scenario_answers_the_same_with_both_tools() {
    let urd = match urd() {
        Ok(urd) => urd,
        Err(why) if std::env::var_os("CI").is_some() => panic!("{why}"),
        Err(why) => {
            println!("not run: {why}");
            return;
        }
    };
    let dir = data_dir("bench");
    let output = Command::new(env!("CARGO_BIN_EXE_urd-bench"))
        .args([
            "--files",
            "50",
            "--history",
            "20",
            "--runs",
            "1",
            "--warmup",
            "1",
        ])
        .arg("--json")
        .arg("--dir")
        .arg(&dir)
        .arg("--urd")
        .arg(&urd)
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{err}");
    std::fs::remove_dir_all(&dir).unwrap();
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let rows = report["rows"].as_array().unwrap();
    let scenarios: Vec<&str> = rows
        .iter()
        .map(|row| row["scenario"].as_str().unwrap())
        .collect();
    for scenario in [
        "start",
        "open",
        "log",
        "show",
        "cat",
        "ls",
        "status",
        "diff",
        "status-dirty",
        "status-fresh",
        "parallel",
        "clock-mark",
        "commit",
        "commit-git-fsync",
    ] {
        assert!(scenarios.contains(&scenario), "{scenario}: {scenarios:?}");
    }
    for row in rows {
        assert_eq!(row["urd"]["runs"], 1, "{row}");
        if row["git"].is_object() {
            assert_eq!(row["git"]["runs"], 1, "{row}");
        }
    }
    // A reading command wrote nothing in the repository, whatever its time.
    for row in rows {
        let notes = row["notes"].to_string();
        assert!(!notes.contains("urd wrote in .urd"), "{row}");
    }
}

#[test]
fn the_scenarios_of_larger_stores_run_at_a_tiny_size() {
    let urd = match urd() {
        Ok(urd) => urd,
        Err(why) if std::env::var_os("CI").is_some() => panic!("{why}"),
        Err(why) => {
            println!("not run: {why}");
            return;
        }
    };
    let dir = data_dir("bench-sizes");
    let output = Command::new(env!("CARGO_BIN_EXE_urd-bench"))
        .args(["open-size", "rebuild", "--sizes", "1"])
        .args([
            "--files",
            "50",
            "--history",
            "20",
            "--runs",
            "1",
            "--warmup",
            "1",
        ])
        .arg("--json")
        .arg("--dir")
        .arg(&dir)
        .arg("--urd")
        .arg(&urd)
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{err}");
    std::fs::remove_dir_all(&dir).unwrap();
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let rows = report["rows"].as_array().unwrap();
    let scenarios: Vec<&str> = rows
        .iter()
        .map(|row| row["scenario"].as_str().unwrap())
        .collect();
    assert_eq!(
        scenarios,
        [
            "open-1mb",
            "rebuild-read-1mb",
            "rebuild-write-1mb",
            "indexed-write-1mb"
        ]
    );
    // A command that reads wrote nothing, though the index was missing.
    let read = &rows[1];
    let notes = read["notes"].to_string();
    assert!(notes.contains("urd wrote nothing in .urd"), "{read}");
    assert_ne!(read["holds"], false, "{read}");
}

#[test]
fn a_commit_among_statuses_runs_at_a_tiny_size() {
    let urd = match urd() {
        Ok(urd) => urd,
        Err(why) if std::env::var_os("CI").is_some() => panic!("{why}"),
        Err(why) => {
            println!("not run: {why}");
            return;
        }
    };
    let dir = data_dir("bench-among");
    let output = Command::new(env!("CARGO_BIN_EXE_urd-bench"))
        .arg("parallel-commit")
        .args([
            "--files",
            "50",
            "--history",
            "20",
            "--runs",
            "2",
            "--warmup",
            "1",
        ])
        .arg("--json")
        .arg("--dir")
        .arg(&dir)
        .arg("--urd")
        .arg(&urd)
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{err}");
    std::fs::remove_dir_all(&dir).unwrap();
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let rows = report["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    let row = &rows[0];
    assert_eq!(row["scenario"], "parallel-commit", "{row}");
    assert_eq!(row["urd"]["runs"], 2, "{row}");
    assert!(row["git"].is_null(), "{row}");
    let notes = row["notes"].to_string();
    assert!(notes.contains("the same commit alone"), "{row}");
}

#[test]
fn a_scenario_that_does_not_exist_is_refused() {
    let output = Command::new(env!("CARGO_BIN_EXE_urd-bench"))
        .arg("no-such-scenario")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("no scenario no-such-scenario"));
}
