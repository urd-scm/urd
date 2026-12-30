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

use crate::ignore_cases;
use crate::ignore_trees;
use crate::support;

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use proptest::prelude::*;
use proptest::sample::Index;
use proptest::test_runner::{Config, TestRunner};
use urd_env::{EntryKind, Env, Fs, RealEnv};
use urd_types::path::Name;
use urd_wc::ignore::Patterns;
use urd_wc::{Change, ExcludeNothing, GitRules, MemBase, Options, StatCache, Status};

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

/// A tree for git's rules: `.gitignore` files at several depths, `.urdignore` files on top,
/// git's own exclusions and the user's global file.
#[derive(Clone, Debug)]
struct GitCase {
    tree: Tree,
    /// The `.urdignore` files, each by its directory (`""`: the root), with its bytes.
    own: BTreeMap<String, Vec<u8>>,
    /// What `.git/info/exclude` holds.
    exclude: Vec<u8>,
    /// What the user's global file holds.
    global: Vec<u8>,
    /// Whether git's configuration names the global file (`core.excludesFile`), or git finds
    /// it where it looks without one.
    named: bool,
}

/// The directories of `tree`: the root (`""`) and each one above a file.
fn dirs_of(tree: &Tree) -> Vec<String> {
    let mut dirs = vec![String::new()];
    for (path, _) in &tree.files {
        let mut at = path.as_str();
        while let Some((dir, _)) = at.rsplit_once('/') {
            if !dirs.iter().any(|known| known == dir) {
                dirs.push(dir.to_owned());
            }
            at = dir;
        }
    }
    dirs
}

/// The lines of `text` each with its `!` turned: what it leaves out, included again, and the
/// reverse. Blank lines and comments as they are.
fn turned(text: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for line in without_bom(text).split_inclusive(|&byte| byte == b'\n') {
        match line.first() {
            Some(b'!') => out.extend_from_slice(&line[1..]),
            None | Some(b'\n' | b'\r' | b'#') => out.extend_from_slice(line),
            Some(_) => {
                out.push(b'!');
                out.extend_from_slice(line);
            }
        }
    }
    out
}

fn git_case() -> impl Strategy<Value = GitCase> {
    (
        ignore_trees::tree(".gitignore", 24),
        prop::collection::vec(
            (any::<Index>(), ignore_trees::ignore_text(), any::<bool>()),
            0..4,
        ),
        ignore_trees::ignore_text(),
        ignore_trees::ignore_text(),
        any::<bool>(),
    )
        .prop_map(|(tree, own, exclude, global, named)| {
            let dirs = dirs_of(&tree);
            // Half of them say the reverse of their directory's `.gitignore`: then which of
            // the two decides first shows.
            let own = own
                .into_iter()
                .map(|(at, text, reverse)| {
                    let dir = at.get(&dirs).clone();
                    let gitignore = tree
                        .files
                        .iter()
                        .find(|(path, _)| *path == in_dir(&dir, ".gitignore"));
                    match gitignore {
                        Some((_, bytes)) if reverse => (dir, turned(bytes)),
                        _ => (dir, text),
                    }
                })
                .collect();
            GitCase {
                tree,
                own,
                exclude,
                global,
                named,
            }
        })
}

/// The path of the file `name` in the directory `dir` (`""`: the root).
fn in_dir(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}

/// `text` without the byte order mark at its start, if it has one.
fn without_bom(text: &[u8]) -> &[u8] {
    text.strip_prefix("\u{feff}".as_bytes()).unwrap_or(text)
}

/// The files under `root`, each by its path with `/`, but git's directory at the root.
fn files_under(env: &RealEnv, root: &Path) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let mut todo = vec![String::new()];
    while let Some(dir) = todo.pop() {
        let at = dir
            .split('/')
            .filter(|name| !name.is_empty())
            .fold(root.to_path_buf(), |at, name| at.join(name));
        for entry in env.fs().read_dir(&at).unwrap() {
            let name = entry.name.to_str().unwrap();
            if dir.is_empty() && name == ".git" {
                continue;
            }
            let path = in_dir(&dir, name);
            if entry.kind == EntryKind::Dir {
                todo.push(path);
            } else {
                found.insert(path);
            }
        }
    }
    found
}

/// Asks git and a status with git's rules which files of the case that the base lacks each
/// leaves in, and which it leaves out. How many files the base lacks, and how many of them
/// git leaves out; or what disagreed.
fn compare_with_git_status(
    scratch: &mut Scratch,
    runtime: &tokio::runtime::Runtime,
    case: &GitCase,
) -> Result<(usize, usize), String> {
    let (mine, theirs) = write_git_case(scratch, case);
    let (untracked, ignored, other_lines) = git_status_of(scratch, &theirs);
    let status = status_with_git_rules(scratch, runtime, case, &mine);
    let mut added = BTreeSet::new();
    let mut changed = Vec::new();
    for change in &status.changes {
        match change {
            Change::Added { path, .. } => {
                added.insert(path.to_string());
            }
            change => changed.push(change),
        }
    }
    let new: BTreeSet<String> = files_under(&scratch.env, &mine)
        .into_iter()
        .filter(|path| !case.tree.base.contains(path))
        .collect();
    let left_out: BTreeSet<String> = new.difference(&added).cloned().collect();
    if added == untracked
        && left_out == ignored
        && changed.is_empty()
        && other_lines.is_empty()
        && status.problems.is_empty()
    {
        return Ok((new.len(), left_out.len()));
    }
    let mut report = case_report(case);
    let only = |one: &BTreeSet<String>, other: &BTreeSet<String>| {
        one.difference(other).cloned().collect::<Vec<_>>()
    };
    writeln!(
        report,
        "added by the status alone: {:?}",
        only(&added, &untracked)
    )
    .unwrap();
    writeln!(
        report,
        "untracked for git alone: {:?}",
        only(&untracked, &added)
    )
    .unwrap();
    writeln!(
        report,
        "left out by the status alone: {:?}",
        only(&left_out, &ignored)
    )
    .unwrap();
    writeln!(
        report,
        "ignored by git alone: {:?}",
        only(&ignored, &left_out)
    )
    .unwrap();
    write!(
        report,
        "other changes: {changed:?}; git's other lines: {other_lines:?}; problems: {:?}",
        status.problems
    )
    .unwrap();
    Err(report)
}

/// Writes the case twice, in new directories: as a status of Urd sees it, and as git sees
/// the same rules, in a new repository of git's whose index holds the base. In one
/// directory, Urd's own file decides before `.gitignore`, and in one file the last line that
/// matches decides: so git's `.gitignore` there is the tree's followed by the lines of
/// `.urdignore`. The global file is where git's configuration names it, or where git looks
/// without a word of it. The two directories.
fn write_git_case(scratch: &mut Scratch, case: &GitCase) -> (PathBuf, PathBuf) {
    let (mine, theirs) = (scratch.tree(), scratch.tree());
    let mut gitignores: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for (path, bytes) in &case.tree.files {
        scratch.write(&mine, path, bytes);
        match path.strip_suffix(".gitignore") {
            Some(dir) if dir.is_empty() || dir.ends_with('/') => {
                gitignores.insert(dir.trim_end_matches('/').to_owned(), bytes.clone());
            }
            _ => scratch.write(&theirs, path, bytes),
        }
    }
    for (dir, own) in &case.own {
        scratch.write(&mine, &in_dir(dir, ".urdignore"), own);
        scratch.write(&theirs, &in_dir(dir, ".urdignore"), own);
        // Where the tree has no `.gitignore`, an empty one: the same paths on both sides.
        if !gitignores.contains_key(dir) {
            scratch.write(&mine, &in_dir(dir, ".gitignore"), b"");
            gitignores.insert(dir.clone(), Vec::new());
        }
    }
    for (dir, text) in &gitignores {
        let mut text = text.clone();
        if let Some(own) = case.own.get(dir) {
            text.push(b'\n');
            text.extend_from_slice(without_bom(own));
        }
        scratch.write(&theirs, &in_dir(dir, ".gitignore"), &text);
    }
    scratch
        .git(&theirs, &["init", "-q", "--template="], b"")
        .unwrap();
    for root in [&mine, &theirs] {
        scratch.write(root, ".git/info/exclude", &case.exclude);
    }
    let global = scratch.dir.join("global");
    let xdg = scratch.dir.join("git").join("ignore");
    let (config, written, other) = if case.named {
        // Quoted, with each `\` of a path of Windows escaped.
        let value = global.display().to_string().replace('\\', "\\\\");
        let config = format!("[core]\n\texcludesFile = \"{value}\"\n");
        (config, &global, &xdg)
    } else {
        (String::new(), &xdg, &global)
    };
    scratch
        .env
        .fs()
        .create_dir_all(xdg.parent().unwrap())
        .unwrap();
    write_file(
        scratch.env.fs(),
        &scratch.dir.join("config"),
        config.as_bytes(),
    )
    .unwrap();
    write_file(scratch.env.fs(), written, &case.global).unwrap();
    // The file git does not read here leaves out everything: it must not count.
    write_file(scratch.env.fs(), other, b"*\n").unwrap();
    if !case.tree.base.is_empty() {
        let mut input = Vec::new();
        for path in &case.tree.base {
            input.extend_from_slice(path.as_bytes());
            input.push(0);
        }
        scratch
            .git(&theirs, &["update-index", "--add", "-z", "--stdin"], &input)
            .unwrap();
    }
    (mine, theirs)
}

/// What `git status` says of its checkout at `theirs`: the files it finds untracked, those
/// it leaves out (an ignored directory standing for every file in it), and its lines of any
/// other kind.
fn git_status_of(
    scratch: &Scratch,
    theirs: &Path,
) -> (BTreeSet<String>, BTreeSet<String>, Vec<String>) {
    let listed = scratch
        .git(
            theirs,
            &[
                "status",
                "--porcelain=v2",
                "-z",
                "--ignored",
                "--untracked-files=all",
            ],
            b"",
        )
        .unwrap();
    let (mut untracked, mut ignored, mut other_lines) =
        (BTreeSet::new(), BTreeSet::new(), Vec::new());
    for entry in listed
        .split(|&byte| byte == 0)
        .filter(|entry| !entry.is_empty())
    {
        let entry = String::from_utf8(entry.to_vec()).unwrap();
        if let Some(path) = entry.strip_prefix("? ") {
            untracked.insert(path.to_owned());
        } else if let Some(path) = entry.strip_prefix("! ") {
            ignored.insert(path.to_owned());
        } else if entry.starts_with("1 A. ") {
            // A file of the index, which no commit holds yet, the same on the disk: the
            // base's.
        } else {
            other_lines.push(entry);
        }
    }
    let on_disk = files_under(&scratch.env, theirs);
    let ignored: BTreeSet<String> = on_disk
        .iter()
        .filter(|path| {
            ignored.iter().any(|entry| match entry.strip_suffix('/') {
                Some(dir) => path.starts_with(&format!("{dir}/")),
                None => *path == entry,
            })
        })
        .cloned()
        .collect();
    (untracked, ignored, other_lines)
}

/// The status of the case's tree at `mine` against its base, with git's rules: the patterns
/// of its exclusions, then of its global file.
fn status_with_git_rules(
    scratch: &Scratch,
    runtime: &tokio::runtime::Runtime,
    case: &GitCase,
    mine: &Path,
) -> Status {
    let held = MemBase::from_files(
        case.tree
            .files
            .iter()
            .filter(|(path, _)| case.tree.base.contains(path))
            .map(|(path, bytes)| (support::p(path), support::file(bytes))),
    )
    .unwrap();
    let rules = GitRules::new()
        .with_patterns(Patterns::parse(std::str::from_utf8(&case.exclude).unwrap()))
        .with_patterns(Patterns::parse(std::str::from_utf8(&case.global).unwrap()));
    let options = Options::default()
        .with_settle(Duration::ZERO)
        .with_git_rules(rules);
    runtime
        .block_on(urd_wc::status(
            &scratch.env,
            mine,
            &held,
            &ExcludeNothing,
            &mut StatCache::new(),
            &options,
        ))
        .unwrap()
}

/// The case, as a report of a disagreement shows it.
fn case_report(case: &GitCase) -> String {
    let mut report = String::new();
    for (path, bytes) in &case.tree.files {
        let tracked = if case.tree.base.contains(path) {
            " (base)"
        } else {
            ""
        };
        write!(report, "{path}{tracked}").unwrap();
        if path.ends_with(".gitignore") {
            write!(report, ": {:?}", String::from_utf8_lossy(bytes)).unwrap();
        }
        report.push('\n');
    }
    for (dir, own) in &case.own {
        writeln!(
            report,
            "{}: {:?}",
            in_dir(dir, ".urdignore"),
            String::from_utf8_lossy(own)
        )
        .unwrap();
    }
    writeln!(
        report,
        "exclude: {:?}\nglobal ({}): {:?}",
        String::from_utf8_lossy(&case.exclude),
        if case.named {
            "named"
        } else {
            "where git looks"
        },
        String::from_utf8_lossy(&case.global)
    )
    .unwrap();
    report
}

#[test]
fn with_git_s_rules_a_status_leaves_out_what_git_status_leaves_out() {
    let mut scratch = Scratch::new();
    let probe = scratch.tree();
    if scratch.git(&probe, &["--version"], b"").is_none() {
        scratch.remove();
        without_git("the generated trees with git's rules");
        return;
    }
    let scratch = RefCell::new(scratch);
    let runtime = support::runtime();
    let reach = RefCell::new((0, 0, 0));
    let started = Instant::now();
    let config = Config {
        cases: TREES,
        failure_persistence: None,
        ..Config::default()
    };
    let result = TestRunner::new(config).run(&git_case(), |case| {
        match compare_with_git_status(&mut scratch.borrow_mut(), &runtime, &case) {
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
        "git status was asked about {TREES} generated trees with git's rules, in {:.1?}: it \
         left out {left_out} of their {new} files that the base lacks, in {trees} of the trees",
        started.elapsed()
    );
    if let Err(failure) = result {
        panic!("{failure}");
    }
    assert!(
        trees * 2 >= TREES as usize,
        "{trees} trees left anything out"
    );
    assert!(
        left_out * 8 >= new && left_out * 8 <= new * 7,
        "{left_out} files left out of {new}"
    );
}
