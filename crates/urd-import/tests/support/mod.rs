//! What the tests share: repositories of git made in temporary directories, with nothing of
//! the machine's configuration, and histories drawn from a seed.
//!
//! If git is not installed, a test says so on standard error and passes, unless the
//! variable `CI` is set: there, a test that could not ask git fails.

#![allow(
    dead_code,
    unreachable_pub,
    reason = "each test file uses its own part of the support"
)]
#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "the tests make repositories with git, on a real disk"
)]
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

pub mod maker;
pub mod model;

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

use urd_git::oid::{Kind, Oid, oid};
use urd_git::tree::{EntryKind, build};
use urd_import::memory::MemoryRepository;
use urd_import::source::{CommitParents, Head};

/// A new directory under the system's temporary directory, removed when dropped, holding an
/// empty file `config` that stands for the user's configuration.
pub struct Scratch {
    pub dir: PathBuf,
}

impl Scratch {
    /// A new directory, or `None` if git is not installed (which fails the test when `CI`
    /// is set).
    pub fn new() -> Option<Self> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = loop {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("urd-import-{}-{n}", std::process::id()));
            match fs::create_dir(&dir) {
                Ok(()) => break dir,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => panic!("{}: {error}", dir.display()),
            }
        };
        fs::write(dir.join("config"), b"").unwrap();
        let scratch = Self { dir };
        match scratch.git().arg("--version").output() {
            Ok(output) => {
                assert!(output.status.success(), "git --version: {output:?}");
                Some(scratch)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // A machine without git skips the test; continuous integration must not, or
                // the test would pass there without having run.
                assert!(
                    std::env::var_os("CI").is_none(),
                    "git is not installed, and CI is set: the reader must be shown to git"
                );
                eprintln!("git is not installed: the reader was not tried");
                None
            }
            Err(error) => panic!("git: {error}"),
        }
    }

    /// A path in the directory.
    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    /// Git, in the directory, with nothing from the machine: no variable of git's own, no
    /// configuration of the system or the user, and no repository above the directory.
    pub fn git(&self) -> Command {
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
            .env("LC_ALL", "C")
            .current_dir(&self.dir)
            .args([
                "-c",
                "core.autocrlf=false",
                "-c",
                "gc.auto=0",
                "-c",
                "maintenance.auto=false",
            ]);
        git
    }

    /// Runs git on the repository `repo` with these arguments, `stdin` on its standard
    /// input.
    pub fn run_in(&self, repo: &Path, args: &[impl AsRef<OsStr>], stdin: &[u8]) -> Output {
        let mut git = self.git();
        git.env("GIT_DIR", repo)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = git.spawn().unwrap();
        // Written by another thread, so that git may write as much as it likes before it
        // has read its whole input.
        let mut input = child.stdin.take().unwrap();
        let stdin = stdin.to_vec();
        let writer = std::thread::spawn(move || {
            let _ = input.write_all(&stdin);
        });
        let output = child.wait_with_output().unwrap();
        writer.join().unwrap();
        output
    }

    /// What git writes on its standard output, after checking that it succeeded.
    pub fn ok_in(&self, repo: &Path, args: &[impl AsRef<OsStr>], stdin: &[u8]) -> Vec<u8> {
        let output = self.run_in(repo, args, stdin);
        assert!(
            output.status.success(),
            "git {:?}: {}",
            args.iter().map(AsRef::as_ref).collect::<Vec<_>>(),
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    /// A new bare repository `name` in the directory, its references in `format`.
    pub fn init_bare(&self, name: &str, format: RefFormat) -> PathBuf {
        let repo = self.path(name);
        let output = self
            .git()
            .args(["init", "-q", "--bare"])
            .arg(format!("--ref-format={}", format.name()))
            .arg(&repo)
            .output()
            .unwrap();
        assert!(output.status.success(), "git init: {output:?}");
        repo
    }

    /// Writes `objects` into `repo` as they are, and checks that git gives each the id that
    /// `urd-git` gives it.
    pub fn write_objects(&self, repo: &Path, objects: &[(Kind, Vec<u8>)]) {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let files = self.path(&format!("objects-{n}"));
        fs::create_dir(&files).unwrap();
        for kind in [Kind::Blob, Kind::Tree, Kind::Commit, Kind::Tag] {
            let mut paths = Vec::new();
            let mut expected = Vec::new();
            for (i, (_, bytes)) in objects.iter().enumerate().filter(|(_, o)| o.0 == kind) {
                let file = files.join(format!("{i}"));
                fs::write(&file, bytes).unwrap();
                paths.extend_from_slice(file.to_str().unwrap().as_bytes());
                paths.push(b'\n');
                expected.push(oid(kind, bytes).unwrap());
            }
            if expected.is_empty() {
                continue;
            }
            let out = self.ok_in(
                repo,
                &[
                    "hash-object",
                    "-w",
                    "--literally",
                    "--no-filters",
                    "-t",
                    kind.name(),
                    "--stdin-paths",
                ],
                &paths,
            );
            assert_eq!(ids(&out), expected, "the ids git gave the objects");
        }
        fs::remove_dir_all(&files).unwrap();
    }

    /// Sets the references and `HEAD` of `history` in `repo`.
    pub fn set_references(&self, repo: &Path, history: &History) {
        let mut updates = Vec::new();
        for (name, target) in &history.references {
            if let Target::Id(id) = target {
                updates.extend_from_slice(b"create ");
                updates.extend_from_slice(name);
                updates.extend_from_slice(format!(" {id}\n").as_bytes());
            }
        }
        self.ok_in(repo, &["update-ref", "--stdin"], &updates);
        for (name, target) in &history.references {
            if let Target::Symbolic(to) = target {
                self.ok_in(
                    repo,
                    &[
                        "symbolic-ref",
                        std::str::from_utf8(name).unwrap(),
                        std::str::from_utf8(to).unwrap(),
                    ],
                    b"",
                );
            }
        }
        match &history.head {
            Head::Symbolic(to) => {
                self.ok_in(
                    repo,
                    &["symbolic-ref", "HEAD", std::str::from_utf8(to).unwrap()],
                    b"",
                );
            }
            Head::Detached(id) => {
                self.ok_in(
                    repo,
                    &["update-ref", "--no-deref", "HEAD", &id.to_string()],
                    b"",
                );
            }
        }
    }

    /// Every object of `repo` and of its alternates, as git lists them: id, kind and size.
    pub fn all_objects(&self, repo: &Path) -> Vec<(Oid, Kind, u64)> {
        let out = self.ok_in(
            repo,
            &[
                "cat-file",
                "--batch-all-objects",
                "--batch-check=%(objectname) %(objecttype) %(objectsize)",
            ],
            b"",
        );
        out.split(|&b| b == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| {
                let fields: Vec<&[u8]> = line.split(|&b| b == b' ').collect();
                let kind = Kind::from_name(fields[1]).unwrap();
                let size = std::str::from_utf8(fields[2]).unwrap().parse().unwrap();
                (Oid::from_hex(fields[0]).unwrap(), kind, size)
            })
            .collect()
    }

    /// The bytes of the object `id` of `repo`, as `git cat-file` gives them.
    pub fn cat(&self, repo: &Path, kind: Kind, id: Oid) -> Vec<u8> {
        self.ok_in(repo, &["cat-file", kind.name(), &id.to_string()], b"")
    }

    /// The commits `git rev-list --parents` lists from `reach`, leaving out `leave_out`,
    /// with their parents, in its order.
    pub fn rev_list(&self, repo: &Path, reach: &[Oid], leave_out: &[Oid]) -> Vec<CommitParents> {
        let mut input = String::new();
        for id in reach {
            writeln!(input, "{id}").unwrap();
        }
        for id in leave_out {
            writeln!(input, "^{id}").unwrap();
        }
        let out = self.ok_in(
            repo,
            &["rev-list", "--parents", "--stdin"],
            input.as_bytes(),
        );
        out.split(|&b| b == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| {
                let mut ids = line
                    .split(|&b| b == b' ')
                    .map(|id| Oid::from_hex(id).unwrap());
                CommitParents {
                    id: ids.next().unwrap(),
                    parents: ids.collect(),
                }
            })
            .collect()
    }
}

/// A program that stands for git, on Unix, named `name` in `scratch`: it answers
/// `git version` as git 2.56.1 does, `rev-parse` as git does at the top of the bare
/// repository `dir`, and any other command with `otherwise`, a command of the shell.
#[cfg(unix)]
pub fn fake_git(scratch: &Scratch, name: &str, dir: &Path, otherwise: &str) -> PathBuf {
    let text = format!(
        "#!/bin/sh\ncase \"$*\" in\nversion) printf 'git version 2.56.1\\n' ;;\n*rev-parse*) printf '%s\\nsha1\\nfalse\\ninfo/grafts\\nfalse\\n\\n.\\n' '{}' ;;\n*) {otherwise} ;;\nesac\n",
        dir.display()
    );
    script(scratch, name, &text)
}

/// A program of the shell, on Unix, named `name` in `scratch`, whose text is `text`.
///
/// Another process writes it: a program can't start while any process has its file open
/// for writing ("text file busy"), and a process that another thread of this one starts
/// holds, for a moment, a copy of what this one has open.
#[cfg(unix)]
pub fn script(scratch: &Scratch, name: &str, text: &str) -> PathBuf {
    let program = scratch.path(name);
    let mut writer = Command::new("sh")
        .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(&program)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    writer
        .stdin
        .take()
        .unwrap()
        .write_all(text.as_bytes())
        .unwrap();
    assert!(writer.wait().unwrap().success());
    program
}

/// The path of the loose object `id` in `repo`.
pub fn loose(repo: &Path, id: Oid) -> PathBuf {
    let hex = id.to_string();
    repo.join("objects").join(&hex[..2]).join(&hex[2..])
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // A directory left behind in the temporary directory harms nothing.
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// The ids, one per line, that git wrote.
pub fn ids(out: &[u8]) -> Vec<Oid> {
    out.split(|&b| b == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| Oid::from_hex(line).unwrap())
        .collect()
}

/// How a repository keeps its references.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefFormat {
    /// A file per reference, and `packed-refs`.
    Files,
    /// Reference tables.
    Reftable,
}

impl RefFormat {
    fn name(self) -> &'static str {
        match self {
            Self::Files => "files",
            Self::Reftable => "reftable",
        }
    }
}

/// What a reference holds.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Target {
    /// An id.
    Id(Oid),
    /// The name of another reference.
    Symbolic(Vec<u8>),
}

/// A history drawn from a seed: its objects, its references and `HEAD`.
#[derive(Clone, Debug)]
pub struct History {
    /// Every object, with its bytes.
    pub objects: Vec<(Kind, Vec<u8>)>,
    /// The commits, parents first.
    pub commits: Vec<Oid>,
    /// The ids worth walking from or leaving out: commits, tags, a tree, a blob.
    pub ends: Vec<Oid>,
    /// The references, by whole name.
    pub references: Vec<(Vec<u8>, Target)>,
    /// What `HEAD` is.
    pub head: Head,
}

impl History {
    /// The repository in memory that holds this history.
    pub fn memory(&self) -> MemoryRepository {
        let mut memory = MemoryRepository::new();
        for (kind, bytes) in &self.objects {
            memory.insert(*kind, bytes.clone()).unwrap();
        }
        for (name, target) in &self.references {
            match target {
                Target::Id(id) => memory.set_reference(name.clone(), *id),
                Target::Symbolic(to) => memory.set_symbolic_reference(name.clone(), to.clone()),
            }
        }
        memory.set_head(self.head.clone());
        memory
    }

    /// Every id of the history.
    pub fn ids(&self) -> BTreeSet<Oid> {
        self.objects
            .iter()
            .map(|(kind, bytes)| oid(*kind, bytes).unwrap())
            .collect()
    }
}

/// A generator of numbers from a seed: splitmix64.
#[derive(Clone, Debug)]
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// A number below `n`, which is not 0.
    pub fn below(&mut self, n: usize) -> usize {
        usize::try_from(self.next() % n as u64).unwrap()
    }

    /// True `p` times in a hundred.
    pub fn percent(&mut self, p: usize) -> bool {
        self.below(100) < p
    }

    /// Any element of `items`, which is not empty.
    pub fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.below(items.len())]
    }

    /// Bytes of any value, line feeds and zeros among them.
    pub fn bytes(&mut self, len: usize) -> Vec<u8> {
        (0..len)
            .map(|_| match self.below(8) {
                0 => b'\n',
                1 => 0,
                _ => self.next().to_le_bytes()[0],
            })
            .collect()
    }
}

/// A random id that no object of a test has.
pub fn absent_id(rng: &mut Rng) -> Oid {
    let mut bytes = [0; 20];
    for byte in &mut bytes {
        *byte = rng.next().to_le_bytes()[0];
    }
    Oid::from_sha1(bytes)
}

/// The line of a person at `time`.
fn person(role: &str, time: u64) -> String {
    format!("{role} A U Thor <author@example.com> {time} +0000")
}

/// A history drawn from `seed`: merges, several roots, octopus merges, annotated tags, a tag
/// of a tag, of a tree and of a blob, references to a tree and to a blob, a symbolic
/// reference, `HEAD` symbolic, unborn or detached, commits older than their parents in one
/// history in three, and, if `unusual_names`, names of references that are not UTF-8.
#[allow(
    clippy::too_many_lines,
    reason = "one history, drawn step by step in the order of its parts"
)]
pub fn history(seed: u64, unusual_names: bool) -> History {
    let mut rng = Rng::new(seed);
    let skewed = seed.is_multiple_of(3);
    let mut objects: Vec<(Kind, Vec<u8>)> = Vec::new();
    let put = |objects: &mut Vec<(Kind, Vec<u8>)>, kind: Kind, bytes: Vec<u8>| {
        let id = oid(kind, &bytes).unwrap();
        if !objects.iter().any(|(k, b)| *k == kind && *b == bytes) {
            objects.push((kind, bytes));
        }
        id
    };
    let mut blobs = Vec::new();
    for i in 0..=rng.below(4) {
        let mut bytes = format!("blob {seed} {i}\n").into_bytes();
        let len = rng.below(300);
        bytes.extend(rng.bytes(len));
        blobs.push(put(&mut objects, Kind::Blob, bytes));
    }
    // An empty blob, sometimes.
    if rng.percent(30) {
        blobs.push(put(&mut objects, Kind::Blob, Vec::new()));
    }
    let mut trees = Vec::new();
    let mut commits: Vec<Oid> = Vec::new();
    let count = 1 + rng.below(30);
    for i in 0..count {
        // A new blob now and then, as a file that changes.
        if rng.percent(60) {
            let mut bytes = format!("file {seed} {i}\n").into_bytes();
            let len = rng.below(200);
            bytes.extend(rng.bytes(len));
            blobs.push(put(&mut objects, Kind::Blob, bytes));
        }
        let mut entries = Vec::new();
        for f in 0..=rng.below(4) {
            entries.push((
                EntryKind::File,
                format!("f{f}").into_bytes(),
                rng.pick(&blobs),
            ));
        }
        if rng.percent(40) {
            let inner = build([(EntryKind::File, b"g".to_vec(), rng.pick(&blobs))]).unwrap();
            let inner = put(&mut objects, Kind::Tree, inner);
            trees.push(inner);
            entries.push((EntryKind::Directory, b"d".to_vec(), inner));
        }
        let tree = put(&mut objects, Kind::Tree, build(entries).unwrap());
        trees.push(tree);
        let mut parents = Vec::new();
        if i > 0 {
            let wanted = match rng.below(10) {
                // Another root.
                0 => 0,
                1..=6 => 1,
                7 | 8 => 2,
                // An octopus.
                _ => 3 + rng.below(3),
            };
            for _ in 0..wanted {
                // The recent commits, more often.
                let back = 1 + rng.below(i.min(5)) + if rng.percent(20) { rng.below(i) } else { 0 };
                let parent = commits[i - back.min(i)];
                if !parents.contains(&parent) {
                    parents.push(parent);
                }
            }
        }
        // Times grow with the history, as clocks that agree make them; in one history in
        // three, clocks disagree, and a commit may be older than its parents.
        let time = if skewed && rng.percent(30) {
            1_600_000_000 + rng.below(60 * count) as u64
        } else {
            1_600_000_000 + 60 * i as u64
        };
        let mut bytes = format!("tree {tree}\n");
        for parent in &parents {
            writeln!(bytes, "parent {parent}").unwrap();
        }
        write!(
            bytes,
            "{}\n{}\n\ncommit {i} of {seed}\n",
            person("author", time),
            person("committer", time)
        )
        .unwrap();
        commits.push(put(&mut objects, Kind::Commit, bytes.into_bytes()));
    }
    let tag = |objects: &mut Vec<(Kind, Vec<u8>)>, target: Oid, kind: Kind, name: &str| {
        let bytes = format!(
            "object {target}\ntype {kind}\ntag {name}\n{}\n\ntag {name}\n",
            person("tagger", 1_700_000_000)
        );
        let id = oid(Kind::Tag, bytes.as_bytes()).unwrap();
        objects.push((Kind::Tag, bytes.into_bytes()));
        id
    };
    let mut references: Vec<(Vec<u8>, Target)> = Vec::new();
    let mut ends = Vec::new();
    // Branches, the last commit always among them.
    let tip = commits[count - 1];
    references.push((b"refs/heads/main".to_vec(), Target::Id(tip)));
    for b in 0..rng.below(4) {
        let at = rng.pick(&commits);
        references.push((format!("refs/heads/b{b}").into_bytes(), Target::Id(at)));
        ends.push(at);
    }
    // Annotated tags of commits, a light tag, a tag of a tag.
    let mut tags = Vec::new();
    for t in 0..rng.below(3) {
        let at = rng.pick(&commits);
        let id = tag(&mut objects, at, Kind::Commit, &format!("v{t}"));
        references.push((format!("refs/tags/v{t}").into_bytes(), Target::Id(id)));
        tags.push(id);
        ends.push(id);
    }
    if rng.percent(50) {
        let at = rng.pick(&commits);
        references.push((b"refs/tags/light".to_vec(), Target::Id(at)));
    }
    if let Some(&inner) = tags.first() {
        let id = tag(&mut objects, inner, Kind::Tag, "outer");
        references.push((b"refs/tags/outer".to_vec(), Target::Id(id)));
        ends.push(id);
        if rng.percent(50) {
            // A tag of a tag of a tag, not referenced.
            ends.push(tag(&mut objects, id, Kind::Tag, "outermost"));
        }
    }
    // A tree and a blob, referenced, and tagged.
    let tree = rng.pick(&trees);
    let blob = rng.pick(&blobs);
    references.push((b"refs/x/tree".to_vec(), Target::Id(tree)));
    references.push((b"refs/x/blob".to_vec(), Target::Id(blob)));
    let tree_tag = tag(&mut objects, tree, Kind::Tree, "tree");
    let blob_tag = tag(&mut objects, blob, Kind::Blob, "blob");
    references.push((b"refs/tags/tree".to_vec(), Target::Id(tree_tag)));
    references.push((b"refs/tags/blob".to_vec(), Target::Id(blob_tag)));
    ends.extend([tree, blob, tree_tag, blob_tag]);
    if unusual_names {
        // Latin-1, and a byte that no UTF-8 holds.
        references.push((
            b"refs/heads/caf\xe9".to_vec(),
            Target::Id(rng.pick(&commits)),
        ));
        references.push((
            b"refs/tags/\xff\xfe".to_vec(),
            Target::Id(rng.pick(&commits)),
        ));
    }
    if rng.percent(50) {
        references.push((
            b"refs/remotes/origin/HEAD".to_vec(),
            Target::Symbolic(b"refs/heads/main".to_vec()),
        ));
    }
    references.sort();
    let head = match rng.below(3) {
        0 => Head::Symbolic(b"refs/heads/main".to_vec()),
        1 => Head::Symbolic(b"refs/heads/unborn".to_vec()),
        _ => Head::Detached(rng.pick(&commits)),
    };
    ends.extend(commits.iter().copied());
    History {
        objects,
        commits,
        ends,
        references,
        head,
    }
}

/// Whether every commit of `walk` comes after all of its parents that the walk holds, and
/// no commit comes twice.
pub fn parents_first(walk: &[CommitParents]) -> bool {
    let mut seen = BTreeSet::new();
    let all: BTreeSet<Oid> = walk.iter().map(|commit| commit.id).collect();
    for commit in walk {
        if commit
            .parents
            .iter()
            .any(|parent| all.contains(parent) && !seen.contains(parent))
        {
            return false;
        }
        if !seen.insert(commit.id) {
            return false;
        }
    }
    true
}
