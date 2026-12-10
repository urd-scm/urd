//! Repositories of git in temporary directories, with nothing of the machine's
//! configuration, for the tests that take git itself as the authority on its trees.
//!
//! If git is not installed, a test says so on standard error and passes, unless the
//! variable `CI` is set: there, a test that could not ask git fails.

#![allow(
    dead_code,
    unreachable_pub,
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers, each test file uses a part of them, and they may panic on bad fixtures"
)]
#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "the tests make repositories with git, on a real disk"
)]

use std::ffi::OsStr;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

use urd_git::oid::Oid;

/// A new directory under the system's temporary directory, removed when dropped, with a
/// bare repository in it.
pub struct Scratch {
    pub dir: PathBuf,
    pub repo: PathBuf,
}

impl Scratch {
    /// A new directory with a bare repository, or `None` if git is not installed (which
    /// fails the test when `CI` is set).
    pub fn new() -> Option<Self> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = loop {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("urd-derive-{}-{n}", std::process::id()));
            match fs::create_dir(&dir) {
                Ok(()) => break dir,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => panic!("{}: {error}", dir.display()),
            }
        };
        fs::write(dir.join("config"), b"").unwrap();
        let repo = dir.join("repo.git");
        let scratch = Self { dir, repo };
        match scratch.git().arg("--version").output() {
            Ok(output) => assert!(output.status.success(), "git --version: {output:?}"),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // A machine without git skips the test; continuous integration must not, or
                // the test would pass there without having run.
                assert!(
                    std::env::var_os("CI").is_none(),
                    "git is not installed, and CI is set: the trees must be shown to git"
                );
                eprintln!("git is not installed: the trees were not shown to git");
                return None;
            }
            Err(error) => panic!("git: {error}"),
        }
        let output = scratch
            .git()
            .args(["init", "-q", "--bare"])
            .arg(&scratch.repo)
            .output()
            .unwrap();
        assert!(output.status.success(), "git init: {output:?}");
        Some(scratch)
    }

    /// Git, with nothing from the machine: no variable of git's own, no configuration of
    /// the system or the user, no repository above the directory; on the bare repository.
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
            .env("GIT_DIR", &self.repo)
            .env("GIT_AUTHOR_NAME", "A U Thor")
            .env("GIT_AUTHOR_EMAIL", "author@example.com")
            .env("GIT_AUTHOR_DATE", "@1600000000 +0000")
            .env("GIT_COMMITTER_NAME", "A U Thor")
            .env("GIT_COMMITTER_EMAIL", "author@example.com")
            .env("GIT_COMMITTER_DATE", "@1600000000 +0000")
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

    /// Runs git with `args`, `stdin` on its input, and gives what it wrote, after checking
    /// that it succeeded.
    pub fn run(&self, args: &[impl AsRef<OsStr>], stdin: &[u8]) -> Vec<u8> {
        self.run_with(self.git(), args, stdin)
    }

    /// As [`run`](Self::run), with the command `git` made by the caller.
    pub fn run_with(&self, mut git: Command, args: &[impl AsRef<OsStr>], stdin: &[u8]) -> Vec<u8> {
        git.args(args)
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
        assert!(
            output.status.success(),
            "git {:?}: {}",
            args.iter().map(AsRef::as_ref).collect::<Vec<_>>(),
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    /// The one id git wrote.
    pub fn id(out: &[u8]) -> Oid {
        Oid::from_hex(out.trim_ascii()).unwrap()
    }

    /// Writes the blobs `blobs` into the repository; gives their ids, as git gives them.
    pub fn blobs(&self, blobs: &[Vec<u8>]) -> Vec<Oid> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let files = self.dir.join(format!("blobs-{n}"));
        fs::create_dir(&files).unwrap();
        let mut paths = String::new();
        for (i, bytes) in blobs.iter().enumerate() {
            let file = files.join(i.to_string());
            fs::write(&file, bytes).unwrap();
            writeln!(paths, "{}", file.to_str().unwrap()).unwrap();
        }
        let out = self.run(
            &["hash-object", "-w", "--no-filters", "--stdin-paths"],
            paths.as_bytes(),
        );
        fs::remove_dir_all(&files).unwrap();
        out.split(|&b| b == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| Oid::from_hex(line.trim_ascii()).unwrap())
            .collect()
    }

    /// The tree git's index writes for `entries`, `(mode, id, path)`, each put with `git
    /// update-index --cacheinfo`: the way git makes a tree with a gitlink.
    pub fn index_tree(&self, entries: &[(&str, Oid, &str)]) -> Oid {
        let index = self.dir.join("index");
        let _ = fs::remove_file(&index);
        let mut args: Vec<String> = vec!["update-index".into(), "--add".into()];
        for (mode, id, path) in entries {
            args.push("--cacheinfo".into());
            args.push(format!("{mode},{id},{path}"));
        }
        let mut git = self.git();
        git.env("GIT_INDEX_FILE", &index);
        self.run_with(git, &args, b"");
        let mut git = self.git();
        git.env("GIT_INDEX_FILE", &index);
        Self::id(&self.run_with(git, &["write-tree"], b""))
    }

    /// The tree git's index writes for the lines `lines` of `git update-index
    /// --index-info` (`<mode> <id>\t<path>`).
    pub fn index_info_tree(&self, lines: &[u8]) -> Oid {
        let index = self.dir.join("index");
        let _ = fs::remove_file(&index);
        let mut git = self.git();
        git.env("GIT_INDEX_FILE", &index);
        self.run_with(git, &["update-index", "--index-info"], lines);
        let mut git = self.git();
        git.env("GIT_INDEX_FILE", &index);
        Self::id(&self.run_with(git, &["write-tree"], b""))
    }

    /// The tree `git mktree` makes of `entries`, `(mode, kind, id, name)`: git sorts them
    /// and writes each mode as the number it reads.
    pub fn mktree(&self, entries: &[(&str, &str, Oid, &[u8])]) -> Oid {
        let mut input = Vec::new();
        for (mode, kind, id, name) in entries {
            input.extend_from_slice(format!("{mode} {kind} {id}\t").as_bytes());
            input.extend_from_slice(name);
            input.push(0);
        }
        Self::id(&self.run(&["mktree", "-z", "--missing"], &input))
    }

    /// Writes `bytes` as a tree, as they are, with `git hash-object --literally`: for a
    /// tree `git mktree` can't make (a mode with a leading zero, which it writes as the
    /// number it reads).
    pub fn literal_tree(&self, bytes: &[u8]) -> Oid {
        Self::id(&self.run(
            &["hash-object", "-t", "tree", "-w", "--literally", "--stdin"],
            bytes,
        ))
    }

    /// A commit of `tree` with `parents`.
    pub fn commit(&self, tree: Oid, parents: &[Oid], message: &str) -> Oid {
        let mut args = vec!["commit-tree".to_owned(), tree.to_string()];
        for parent in parents {
            args.push("-p".to_owned());
            args.push(parent.to_string());
        }
        args.push("-m".to_owned());
        args.push(message.to_owned());
        Self::id(&self.run(&args, b""))
    }

    /// The trees the commits `commits` name, as `git rev-parse <commit>^{tree}` gives them.
    pub fn trees_of(&self, commits: &[Oid]) -> Vec<Oid> {
        let mut args = vec!["rev-parse".to_owned()];
        args.extend(commits.iter().map(|commit| format!("{commit}^{{tree}}")));
        let out = self.run(&args, b"");
        out.split(|&b| b == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| Oid::from_hex(line.trim_ascii()).unwrap())
            .collect()
    }

    /// The path of a file in the directory.
    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    /// The repository.
    pub fn repo(&self) -> &Path {
        &self.repo
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // A directory left behind in the temporary directory harms nothing.
        let _ = fs::remove_dir_all(&self.dir);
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
    pub fn pick<T: Clone>(&mut self, items: &[T]) -> T {
        items[self.below(items.len())].clone()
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

    /// An id no object of a test has.
    pub fn absent_id(&mut self) -> Oid {
        let mut bytes = [0; 20];
        for byte in &mut bytes {
            *byte = self.next().to_le_bytes()[0];
        }
        Oid::from_sha1(bytes)
    }
}
