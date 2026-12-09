//! Git itself as the authority on the git id an info holds: for contents of many sizes, it
//! is the id `git hash-object --stdin` gives their bytes.
//!
//! Git reads the bytes on its standard input, which it hashes as they are: no filter, no
//! conversion of line endings. It runs in the system's temporary directory, with no
//! variable of its own from the environment and no configuration of the system, so that no
//! repository around it is found.
//!
//! The contents are drawn from a fixed seed: the same on every run and every system. If git
//! is not installed, the test says so on standard error and passes, unless the variable `CI`
//! is set: there, a test that could not ask git fails.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]
// The only test of the crate that starts a process: it needs git itself. The workspace
// forbids it elsewhere.
#![allow(
    clippy::disallowed_methods,
    reason = "runs git, which nothing else in this crate does"
)]

use std::io::{self, Write as _};
use std::process::{Command, Stdio};

use proptest::collection::vec;
use proptest::prelude::*;
use proptest::strategy::ValueTree;
use proptest::test_runner::TestRunner;
use urd_derive::ContentInfo;
use urd_git::oid::Oid;

/// The id git gives the blob `bytes`, or `None` if git is not installed (which fails the
/// test when `CI` is set).
fn git_hash(bytes: &[u8]) -> Option<Oid> {
    let dir = std::env::temp_dir();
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
        .env("GIT_CEILING_DIRECTORIES", &dir)
        .current_dir(&dir)
        .args(["hash-object", "-t", "blob", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match git.spawn() {
        Ok(child) => child,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            // A machine without git skips the test; continuous integration must not, or the
            // test would pass there without having run.
            assert!(
                std::env::var_os("CI").is_none(),
                "git is not installed, and CI is set: the ids must be shown to git"
            );
            eprintln!("git is not installed: the ids were not shown to git");
            return None;
        }
        Err(error) => panic!("git: {error}"),
    };
    // Git reads its whole input before it writes its one line.
    child.stdin.take().unwrap().write_all(bytes).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "git hash-object: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    // One line: the id, then the end of the line, which may be `\r\n` on Windows.
    let line = output.stdout.trim_ascii_end();
    Some(Oid::from_hex(line).unwrap())
}

/// Contents of every size up to past one piece of the one pass, and some large ones.
fn contents() -> Vec<Vec<u8>> {
    let mut runner = TestRunner::deterministic();
    let small = vec(any::<u8>(), 0..300);
    let large = vec(any::<u8>(), 60_000..140_000);
    let mut contents = vec![
        Vec::new(),
        b"hello\n".to_vec(),
        b"no newline at the end".to_vec(),
        b"line\r\nendings\r\n".to_vec(),
        vec![0; 65_536],
    ];
    for _ in 0..48 {
        contents.push(small.new_tree(&mut runner).unwrap().current());
    }
    for _ in 0..8 {
        contents.push(large.new_tree(&mut runner).unwrap().current());
    }
    contents
}

#[test]
fn the_git_id_of_an_info_is_the_one_git_gives() {
    for bytes in contents() {
        let Some(theirs) = git_hash(&bytes) else {
            return;
        };
        let (_, info) = ContentInfo::of(&bytes);
        assert_eq!(info.git, Some(theirs), "{} bytes", bytes.len());
        assert_eq!(info.size, bytes.len() as u64);
    }
}
