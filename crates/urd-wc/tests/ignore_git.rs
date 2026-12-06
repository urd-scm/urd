//! Ignore files read by git itself: what git leaves out of a tree, a status leaves out.
//!
//! The law of ignore files is what git does with a `.gitignore` that holds the same bytes.
//! Here git is asked, on the real disk, in a new temporary directory: first about each case
//! written by hand (`tests/ignore_cases`), then about generated trees.
//!
//! Git runs with no configuration of the system or the user, no variable of its own from the
//! environment, no repository above the directory, and `core.ignorecase=false`: patterns
//! match byte for byte, as they do in a status, on every system. It reads only the
//! `.gitignore` files of the tree (`--exclude-per-directory`), not the user's nor the
//! repository's own exclude files.
//!
//! If git is not installed, the tests say so and pass, except where `CI` is set: there they
//! fail, so that they never pass without having run.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "runs git, the one program that says what ignore files mean, and times it"
)]

mod ignore_cases;
mod ignore_trees;
mod support;

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use proptest::prelude::*;
use proptest::test_runner::{Config, TestRunner};
use urd_env::{Env, Fs, RealEnv};
use urd_types::path::Name;
use urd_wc::{Change, ExcludeNothing, MemBase, Options, StatCache};

use ignore_cases::{CASES, Case};
use ignore_trees::Tree;
use support::{remove_tree, write_file};

/// A new directory under the system's temporary directory, with an empty file `config` that
/// stands for the user's configuration of git.
struct Scratch {
    env: RealEnv,
    dir: PathBuf,
    /// How many trees were made in it.
    trees: usize,
}

impl Scratch {
    fn new() -> Self {
        let env = RealEnv::new();
        let mut name = String::from("urd-wc-git-");
        for byte in env.random_u64().unwrap().to_le_bytes() {
            write!(name, "{byte:02x}").unwrap();
        }
        let dir = std::env::temp_dir().join(name);
        env.fs().create_dir_all(&dir).unwrap();
        write_file(env.fs(), &dir.join("config"), b"").unwrap();
        Self { env, dir, trees: 0 }
    }

    /// A new empty directory for a tree.
    fn tree(&mut self) -> PathBuf {
        self.trees += 1;
        let root = self.dir.join(format!("t{}", self.trees));
        self.env.fs().create_dir_all(&root).unwrap();
        root
    }

    /// Writes `bytes` to the file `path` under `root`, making its directories.
    fn write(&self, root: &Path, path: &str, bytes: &[u8]) {
        let at = path
            .split('/')
            .fold(root.to_path_buf(), |at, name| at.join(name));
        self.env.fs().create_dir_all(at.parent().unwrap()).unwrap();
        write_file(self.env.fs(), &at, bytes).unwrap();
    }

    /// Runs git in `root` with `args`, giving it `input`: its output, or `None` if git is not
    /// installed. Fails if git fails.
    fn git(&self, root: &Path, args: &[&str], input: &[u8]) -> Option<Vec<u8>> {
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
            .env("GIT_CONFIG_GLOBAL", self.dir.join("config"))
            .env("HOME", &self.dir)
            .env("XDG_CONFIG_HOME", &self.dir)
            .env("GIT_CEILING_DIRECTORIES", &self.dir)
            .current_dir(root)
            .args([
                "-c",
                "core.ignorecase=false",
                "-c",
                "core.untrackedCache=false",
                "-c",
                "core.fsmonitor=false",
                "-c",
                "init.defaultBranch=main",
            ])
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = match git.spawn() {
            Ok(child) => child,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
            Err(error) => panic!("git: {error}"),
        };
        // Git reads all of its input before it writes much: nothing waits on the outputs.
        child.stdin.take().unwrap().write_all(input).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "git {args:?} in {}: {}: {}",
            root.display(),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim_end()
        );
        Some(output.stdout)
    }

    /// The files under `root` that git finds neither in its index nor left out by the
    /// `.gitignore` files of the tree, after a new repository is made there with the files
    /// `tracked` in its index. `None` if git is not installed.
    fn untracked(&self, root: &Path, tracked: &[String]) -> Option<BTreeSet<String>> {
        self.git(root, &["init", "-q", "--template="], b"")?;
        if !tracked.is_empty() {
            let mut input = Vec::new();
            for path in tracked {
                input.extend_from_slice(path.as_bytes());
                input.push(0);
            }
            self.git(root, &["update-index", "--add", "-z", "--stdin"], &input)?;
        }
        let listed = self.git(
            root,
            &[
                "ls-files",
                "-z",
                "--others",
                "--exclude-per-directory=.gitignore",
            ],
            b"",
        )?;
        Some(
            listed
                .split(|&byte| byte == 0)
                .filter(|path| !path.is_empty())
                .map(|path| String::from_utf8(path.to_vec()).unwrap())
                .collect(),
        )
    }

    fn remove(self) {
        remove_tree(self.env.fs(), &self.dir);
    }
}

/// Says that git is missing, and fails if `CI` is set: there the comparison must run.
fn without_git(what: &str) {
    assert!(
        std::env::var_os("CI").is_none(),
        "git is not installed, and CI is set: {what} must be compared with git"
    );
    eprintln!("git is not installed: {what} were not compared with git");
}

/// Whether a file can be named `name` here. Linux takes any name; elsewhere, only names
/// that every system takes are tried: Windows refuses some characters, and drops a space or
/// a dot at the end of a name.
fn can_name(name: &str) -> bool {
    if cfg!(target_os = "linux") {
        return true;
    }
    let reserved = ["con", "prn", "aux", "nul"];
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_graphic() && !br#"\:*?"<>|"#.contains(&byte) || byte == b' ')
        && !name.starts_with(' ')
        && !name.ends_with([' ', '.'])
        && !reserved.contains(&name.to_ascii_lowercase().as_str())
}

/// `name` as the plain text of a pattern: with `\` before each byte that would mean more.
fn escaped(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        if matches!(c, '\\' | '*' | '?' | '[' | ' ') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// What git says of the case: whether it leaves its path out. `None` if git is not
/// installed.
///
/// The case's path is made in a new tree, as a file or as a directory holding a file `z`,
/// with a `.gitignore` at the root holding the case's text and then lines that include again
/// each directory above the path, and the file `z`: they match nothing else, so the case's
/// lines alone decide for its path, as they do in [`urd_wc::ignore::Patterns::decide`].
fn git_leaves_out(scratch: &mut Scratch, case: &Case) -> Option<bool> {
    let root = scratch.tree();
    let mut text = format!("{}\n", case.text);
    let names: Vec<&str> = case.path.split('/').collect();
    for depth in 1..names.len() {
        writeln!(text, "!/{}/", escaped(&names[..depth].join("/"))).unwrap();
    }
    let probe = if case.dir {
        let probe = format!("{}/z", case.path);
        writeln!(text, "!/{}", escaped(&probe)).unwrap();
        probe
    } else {
        case.path.to_owned()
    };
    scratch.write(&root, ".gitignore", text.as_bytes());
    scratch.write(&root, &probe, b"x");
    let untracked = scratch.untracked(&root, &[])?;
    Some(!untracked.contains(&probe))
}

#[test]
fn git_gives_the_answers_of_the_cases_written_by_hand() {
    let mut scratch = Scratch::new();
    let (mut asked, mut skipped, mut wrong) = (0, 0, Vec::new());
    for case in CASES {
        // The lines that include again are written whole only for names without line ends.
        let in_lines = case.dir || case.path.contains('/');
        let plain = |name: &str| !in_lines || !name.contains(['\r', '\n']);
        if !case
            .path
            .split('/')
            .all(|name| can_name(name) && plain(name))
        {
            skipped += 1;
            continue;
        }
        let Some(left_out) = git_leaves_out(&mut scratch, case) else {
            scratch.remove();
            without_git("the cases written by hand");
            return;
        };
        asked += 1;
        if left_out != (case.says == Some(true)) {
            wrong.push(format!(
                "{}: git {} {:?} (a {}) with {:?}",
                case.rule,
                if left_out { "leaves out" } else { "keeps" },
                case.path,
                if case.dir { "directory" } else { "file" },
                case.text
            ));
        }
    }
    scratch.remove();
    eprintln!(
        "git was asked about {asked} cases ({skipped} have names this system refuses), and \
         disagreed on {}",
        wrong.len()
    );
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// How many generated trees git is asked about.
const TREES: u32 = 256;

/// Writes `tree` in a new directory, and asks git and a status which files are there that
/// its base lacks and its `.gitignore` files leave in. How many files the base lacks, and
/// how many of them git leaves out; or what disagreed.
fn compare_with_git(
    scratch: &mut Scratch,
    runtime: &tokio::runtime::Runtime,
    tree: &Tree,
) -> Result<(usize, usize), String> {
    let root = scratch.tree();
    for (path, bytes) in &tree.files {
        scratch.write(&root, path, bytes);
    }
    let by_git = scratch.untracked(&root, &tree.base).unwrap();
    let base = MemBase::from_files(
        tree.files
            .iter()
            .filter(|(path, _)| tree.base.contains(path))
            .map(|(path, bytes)| (support::p(path), support::file(bytes))),
    )
    .unwrap();
    let options = Options::default()
        .with_settle(Duration::ZERO)
        .with_admin_dir(&Name::new(".git").unwrap())
        .with_ignore_file(&Name::new(".gitignore").unwrap());
    let status = runtime
        .block_on(urd_wc::status(
            &scratch.env,
            &root,
            &base,
            &ExcludeNothing,
            &mut StatCache::new(),
            &options,
        ))
        .unwrap();
    let mut added = BTreeSet::new();
    let mut other = Vec::new();
    for change in &status.changes {
        match change {
            Change::Added { path, .. } => {
                added.insert(path.to_string());
            }
            change => other.push(change),
        }
    }
    if added == by_git && other.is_empty() && status.problems.is_empty() {
        let new = tree.files.len() - tree.base.len();
        return Ok((new, new - by_git.len()));
    }
    let mut report = String::new();
    for (path, bytes) in &tree.files {
        let tracked = if tree.base.contains(path) {
            " (base)"
        } else {
            ""
        };
        write!(report, "{path}{tracked}").unwrap();
        if path.rsplit('/').next() == Some(".gitignore") {
            write!(report, ": {:?}", String::from_utf8_lossy(bytes)).unwrap();
        }
        report.push('\n');
    }
    let only = |one: &BTreeSet<String>, other: &BTreeSet<String>| {
        one.difference(other).cloned().collect::<Vec<_>>()
    };
    writeln!(
        report,
        "added by the status alone: {:?}",
        only(&added, &by_git)
    )
    .unwrap();
    writeln!(report, "listed by git alone: {:?}", only(&by_git, &added)).unwrap();
    write!(
        report,
        "other changes: {other:?}; problems: {:?}",
        status.problems
    )
    .unwrap();
    Err(report)
}

#[test]
fn a_status_leaves_out_what_git_leaves_out() {
    let mut scratch = Scratch::new();
    let probe = scratch.tree();
    if scratch.git(&probe, &["--version"], b"").is_none() {
        scratch.remove();
        without_git("the generated trees");
        return;
    }
    // The runner takes a test that does not change what it holds.
    let scratch = RefCell::new(scratch);
    let runtime = support::runtime();
    // Files the base lacks, how many of them git left out, and in how many trees.
    let reach = RefCell::new((0, 0, 0));
    let started = Instant::now();
    let config = Config {
        cases: TREES,
        failure_persistence: None,
        ..Config::default()
    };
    let result = TestRunner::new(config).run(&ignore_trees::tree(".gitignore", 24), |tree| {
        match compare_with_git(&mut scratch.borrow_mut(), &runtime, &tree) {
            Ok((new, left_out)) => {
                let mut reach = reach.borrow_mut();
                reach.0 += new;
                reach.1 += left_out;
                reach.2 += usize::from(left_out > 0);
                Ok(())
            }
            Err(disagreement) => Err(TestCaseError::fail(disagreement)),
        }
    });
    scratch.into_inner().remove();
    let (new, left_out, trees) = reach.into_inner();
    eprintln!(
        "git was asked about {TREES} generated trees, in {:.1?}: it left out {left_out} of \
         their {new} files that the base lacks, in {trees} of the trees",
        started.elapsed()
    );
    if let Err(failure) = result {
        panic!("{failure}");
    }
    // The trees reach the rules: git leaves out files in many of them, and keeps many. (It
    // leaves out about a quarter of the files, in about half of the trees.)
    assert!(
        trees * 4 >= TREES as usize,
        "{trees} trees left anything out"
    );
    assert!(
        left_out * 8 >= new && left_out * 8 <= new * 7,
        "{left_out} files left out of {new}"
    );
}
