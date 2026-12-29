//! Unified diffs read by a real tool: `git apply` must turn the old file into the new one,
//! byte for byte.
//!
//! That tools read the format is only shown by a tool. Each case writes the old file into a
//! new temporary directory, outside any repository, and runs `git apply` on the diff, with
//! the two lines that name the file before it. The cases are the hand-written ones that have
//! a change, then a few dozen generated ones, the same on every run and every system.
//!
//! Git runs with no configuration of the system or the user, no attributes, and no variable
//! of its own from the environment, so that nothing rewrites line ends and what it does
//! depends on the diff alone. Inside a repository, its attributes could rewrite them: the
//! directory is its own ceiling, so git never looks above it for one.
//!
//! With no context, `git apply` is given `--unidiff-zero`, as a person applying such a diff
//! must: without it, git takes a hunk with no unchanged line after it to end the file. It
//! then refuses most such diffs, and puts a line inserted in the middle of a file at its
//! end.
//!
//! If git is not installed, the test says so on standard error and passes.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]
// This is the only test of the crate that touches the file system or starts a process: it
// needs a real tool reading real files. The workspace forbids both elsewhere.
#![allow(
    clippy::disallowed_methods,
    reason = "writes files and runs git, which nothing else in this crate does"
)]

use crate::unified_cases;

use std::fs;
use std::io::{self, Write as _};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

use unified_cases::CASES;
use urd_text::{Lines, unified};

/// A new directory under the system's temporary directory, removed when dropped. It holds
/// an empty file `config`, to stand for the user's configuration of git, and the directory
/// `work`, where git runs.
struct Scratch {
    dir: PathBuf,
}

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        loop {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("urd-text-{}-{n}", std::process::id()));
            match fs::create_dir(&dir) {
                Ok(()) => {
                    fs::create_dir(dir.join("work")).unwrap();
                    fs::write(dir.join("config"), b"").unwrap();
                    return Self { dir };
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => panic!("{}: {error}", dir.display()),
            }
        }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // A directory left behind in the temporary directory harms nothing.
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// What `git apply` makes of `before` with `diff`: the new file, or why git refused. `None`
/// if git is not installed.
fn git_apply(
    scratch: &Scratch,
    before: &[u8],
    diff: &[u8],
    context: u32,
) -> Option<Result<Vec<u8>, String>> {
    let file = scratch.dir.join("work").join("file");
    fs::write(&file, before).unwrap();
    let patch = [&b"--- a/file\n+++ b/file\n"[..], diff].concat();

    let mut git = Command::new("git");
    // Nothing from the machine: no variable of git's own, no configuration of the system or
    // the user, no attributes, and no repository above the directory.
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
        .env("GIT_CONFIG_GLOBAL", scratch.dir.join("config"))
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("HOME", &scratch.dir)
        .env("XDG_CONFIG_HOME", &scratch.dir)
        .env("GIT_CEILING_DIRECTORIES", &scratch.dir)
        .current_dir(scratch.dir.join("work"))
        // Line ends as they are, and no warning about the spaces at the end of a line.
        .args(["-c", "core.autocrlf=false", "apply", "--whitespace=nowarn"]);
    if context == 0 {
        git.arg("--unidiff-zero");
    }
    git.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match git.spawn() {
        Ok(child) => child,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
        Err(error) => panic!("git: {error}"),
    };
    // Git reads the whole diff before it writes anything, so nothing waits on the outputs.
    let wrote = child.stdin.take().unwrap().write_all(&patch);
    let output = child.wait_with_output().unwrap();
    if !output.status.success() || wrote.is_err() {
        return Some(Err(format!(
            "git apply: {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim_end()
        )));
    }
    Some(fs::read(&file).map_err(|error| format!("the file after git apply: {error}")))
}

/// Runs `git apply` on the diff of each case, and fails with every case it got wrong. Says
/// on standard error how many diffs it tried, or that git is not installed.
fn check_with_git<'c>(cases: impl IntoIterator<Item = (String, &'c [u8], &'c [u8], u32)>) {
    let scratch = Scratch::new();
    let (mut tried, mut wrong) = (0, Vec::new());
    for (what, before, after, context) in cases {
        let diff = unified(
            &Lines::new(before).unwrap(),
            &Lines::new(after).unwrap(),
            context,
        )
        .to_bytes();
        let Some(applied) = git_apply(&scratch, before, &diff, context) else {
            // A machine without git skips the test; continuous integration must not, or
            // the test would pass there without having run.
            assert!(
                std::env::var_os("CI").is_none(),
                "git is not installed, and CI is set: the diffs must be given to git apply"
            );
            eprintln!("git is not installed: the diffs were not given to git apply");
            return;
        };
        tried += 1;
        if applied.as_deref() != Ok(after) {
            wrong.push(format!(
                "{what} (context {context})\n  before {}\n  after  {}\n  diff   {}\n  git    {}",
                before.escape_ascii(),
                after.escape_ascii(),
                diff.escape_ascii(),
                match &applied {
                    Ok(bytes) => format!("gave {}", bytes.escape_ascii()),
                    Err(why) => why.clone(),
                }
            ));
        }
    }
    eprintln!(
        "git apply took {tried} diffs, and got {} wrong",
        wrong.len()
    );
    assert!(wrong.is_empty(), "{}", wrong.join("\n\n"));
}

#[test]
fn git_applies_the_hand_written_diffs() {
    check_with_git(
        CASES
            .iter()
            .filter(|case| case.before != case.after)
            .map(|case| (case.what.to_owned(), case.before, case.after, case.context)),
    );
}

/// What a line holds before its newline. `a\r` makes a line that ends with `\r\n`.
const BODIES: [&[u8]; 7] = [b"a", b"b", b"c", b"a\r", b"", b"  b", b"\xff"];

/// splitmix64: a fixed stream of well-mixed numbers, so that the cases are the same on
/// every run and every system.
struct Numbers(u64);

impl Numbers {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        let z = z ^ (z >> 31);
        usize::try_from(z % u64::try_from(n).unwrap()).unwrap()
    }
}

/// The file made of the lines `picks` (indexes into [`BODIES`]), with or without a
/// newline after the last one.
fn build(picks: &[usize], final_newline: bool) -> Vec<u8> {
    let mut bytes = Vec::new();
    for &pick in picks {
        bytes.extend_from_slice(BODIES[pick]);
        bytes.push(b'\n');
    }
    if !final_newline {
        bytes.pop();
    }
    bytes
}

#[test]
fn git_applies_generated_diffs() {
    const CASES: usize = 60;
    const CONTEXTS: [u32; 5] = [0, 1, 2, 3, u32::MAX];

    let mut numbers = Numbers(0x0d1f);
    let mut files = Vec::new();
    while files.len() < CASES {
        let picks: Vec<usize> = (0..numbers.below(16))
            .map(|_| numbers.below(BODIES.len()))
            .collect();
        // A few edits: at a position, delete up to two lines, insert up to two.
        let mut edited = picks.clone();
        for _ in 0..=numbers.below(4) {
            let at = numbers.below(edited.len() + 1);
            let end = (at + numbers.below(3)).min(edited.len());
            let insert: Vec<usize> = (0..numbers.below(3))
                .map(|_| numbers.below(BODIES.len()))
                .collect();
            edited.splice(at..end, insert);
        }
        let before = build(&picks, numbers.below(4) != 0);
        let after = build(&edited, numbers.below(4) != 0);
        if before != after {
            let context = CONTEXTS[files.len() % CONTEXTS.len()];
            files.push((before, after, context));
        }
    }
    check_with_git(
        files
            .iter()
            .enumerate()
            .map(|(i, (before, after, context))| {
                (
                    format!("generated case {i}"),
                    &before[..],
                    &after[..],
                    *context,
                )
            }),
    );
}
