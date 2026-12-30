//! Repositories of git made by git itself, for the commands that import and export: a
//! small history with branches, tags and a merge, a long line of commits, and git run on
//! them as the tests need.

#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "git runs as a process, on files of the real disk"
)]

use std::cell::Cell;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Git, with nothing of the machine's: no variable of git's own, no configuration of the
/// system or the user, a fixed identity, and the time `time` for what it records.
pub fn command(scratch: &Path, time: u64) -> Command {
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
    let date = format!("{time} +0100");
    git.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", scratch.join("gitconfig"))
        .env("HOME", scratch)
        .env("XDG_CONFIG_HOME", scratch)
        .env("GIT_CEILING_DIRECTORIES", scratch)
        .env("GIT_AUTHOR_NAME", "A U Thor")
        .env("GIT_AUTHOR_EMAIL", "author@example.com")
        .env("GIT_COMMITTER_NAME", "C O Mitter")
        .env("GIT_COMMITTER_EMAIL", "committer@example.com")
        .env("GIT_AUTHOR_DATE", &date)
        .env("GIT_COMMITTER_DATE", &date)
        .env("LC_ALL", "C")
        .args([
            "-c",
            "core.autocrlf=false",
            "-c",
            "gc.auto=0",
            "-c",
            "maintenance.auto=false",
            "-c",
            "advice.nestedTag=false",
            "-c",
            "commit.gpgSign=false",
            "-c",
            "tag.gpgSign=false",
        ]);
    git
}

/// Whether git is installed. A machine without it skips the tests that need it; continuous
/// integration must not.
pub fn available() -> bool {
    match Command::new("git").arg("--version").output() {
        Ok(output) => output.status.success(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            assert!(
                std::env::var_os("CI").is_none(),
                "git is not installed, and CI is set"
            );
            eprintln!("git is not installed: the test was not run");
            false
        }
        Err(error) => panic!("git: {error}"),
    }
}

/// A repository of git, and the scratch directory it lives in.
pub struct Repo {
    /// The scratch directory, which holds git's configuration of the user (empty).
    pub scratch: PathBuf,
    /// The repository: the top of its working directory, or a bare repository.
    pub dir: PathBuf,
    /// The time of the next thing git records.
    time: Cell<u64>,
}

impl Repo {
    /// Git in the repository, with these arguments, `stdin` on its input: what it wrote on
    /// its output, once it succeeded.
    pub fn run(&self, args: &[&str], stdin: &[u8]) -> Vec<u8> {
        let time = self.time.get();
        self.time.set(time + 60);
        let mut git = command(&self.scratch, time);
        git.current_dir(&self.dir)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = git.spawn().unwrap();
        let mut input = child.stdin.take().unwrap();
        let stdin = stdin.to_vec();
        let writer = std::thread::spawn(move || {
            let _ = input.write_all(&stdin);
        });
        let output = child.wait_with_output().unwrap();
        writer.join().unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    /// Git in the repository, with these arguments.
    pub fn git(&self, args: &[&str]) -> Vec<u8> {
        self.run(args, b"")
    }

    /// What git's revision `revision` is, in hex.
    pub fn id(&self, revision: &str) -> String {
        String::from_utf8(self.git(&["rev-parse", "--verify", "-q", revision]))
            .unwrap()
            .trim()
            .to_owned()
    }

    /// Writes the file `name` of the working directory with `text`, and commits every
    /// change with `message`.
    pub fn commit(&self, name: &str, text: &str, message: &str) -> String {
        std::fs::write(self.dir.join(name), text).unwrap();
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", message]);
        self.id("HEAD")
    }

    /// Every reference, by whole name, with the id it holds.
    pub fn references(&self) -> BTreeMap<String, String> {
        String::from_utf8(self.git(&["for-each-ref", "--format=%(objectname) %(refname)"]))
            .unwrap()
            .lines()
            .map(|line| {
                let (id, name) = line.split_once(' ').unwrap();
                (name.to_owned(), id.to_owned())
            })
            .collect()
    }

    /// Whether the repository has the object `id`.
    pub fn has(&self, id: &str) -> bool {
        let mut git = command(&self.scratch, 0);
        git.current_dir(&self.dir)
            .args(["cat-file", "-e", id])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        git.status().unwrap().success()
    }
}

/// A new repository of git with a working directory, `name` under `scratch`, its branch
/// `master`.
pub fn init(scratch: &Path, name: &str) -> Repo {
    std::fs::write(scratch.join("gitconfig"), b"").unwrap();
    let dir = scratch.join(name);
    let repo = Repo {
        scratch: scratch.to_path_buf(),
        dir: scratch.to_path_buf(),
        time: Cell::new(1_600_000_000),
    };
    repo.git(&["init", "-q", "-b", "master", name]);
    Repo { dir, ..repo }
}

/// The repository of git at `dir`, made by another than these helpers, git run on it with
/// the configuration of `scratch`.
pub fn at(scratch: &Path, dir: &Path) -> Repo {
    std::fs::write(scratch.join("gitconfig"), b"").unwrap();
    Repo {
        scratch: scratch.to_path_buf(),
        dir: dir.to_path_buf(),
        time: Cell::new(1_600_000_000),
    }
}

/// A new bare repository of git, `name` under `scratch`.
pub fn init_bare(scratch: &Path, name: &str) -> Repo {
    std::fs::write(scratch.join("gitconfig"), b"").unwrap();
    let repo = Repo {
        scratch: scratch.to_path_buf(),
        dir: scratch.to_path_buf(),
        time: Cell::new(1_600_000_000),
    };
    repo.git(&["init", "-q", "--bare", "-b", "master", name]);
    Repo {
        dir: scratch.join(name),
        ..repo
    }
}

/// What [`small`] made.
pub struct Small {
    pub repo: Repo,
    /// The commits, in the order made: `first`, `topic`, `second`, `merge`.
    pub commits: Vec<String>,
}

/// A small history in `src` under `scratch`, made by git: a first commit, a branch `topic`
/// off it, a second commit on `master`, and the merge of `topic` into `master` (where
/// `HEAD` is); a branch `Feature` at the first commit, whose name Urd can't take; a
/// lightweight tag `v1` at the first commit, an annotated tag `v2` at the merge, and `v3`,
/// a tag of `v2`.
pub fn small(scratch: &Path) -> Small {
    let repo = init(scratch, "src");
    let first = repo.commit("a.txt", "a\n", "first");
    repo.git(&["tag", "v1"]);
    repo.git(&["checkout", "-q", "-b", "topic"]);
    let topic = repo.commit("b.txt", "b\n", "on topic");
    repo.git(&["checkout", "-q", "master"]);
    let second = repo.commit("c.txt", "c\n", "second");
    repo.git(&["merge", "-q", "--no-ff", "-m", "merge topic", "topic"]);
    let merge = repo.id("HEAD");
    repo.git(&["tag", "-a", "-m", "version 2", "v2"]);
    repo.git(&["tag", "-a", "-m", "the tag of a tag", "v3", "v2"]);
    repo.git(&["branch", "Feature", &first]);
    Small {
        repo,
        commits: vec![first, topic, second, merge],
    }
}

/// A line of `count` commits in the bare repository `name` under `scratch`, on `master`,
/// each writing one of sixteen files, made by `git fast-import`; a tag `end` on the last.
pub fn line(scratch: &Path, name: &str, count: usize) -> Repo {
    let repo = init_bare(scratch, name);
    let mut stream = String::from("feature done\n");
    for i in 0..count {
        let text = format!("version {i}\n");
        write!(
            stream,
            "commit refs/heads/master\nmark :{}\n\
             author A U Thor <author@example.com> {} +0000\n\
             committer C O Mitter <committer@example.com> {} +0000\n\
             data {}\ncommit {i}\n",
            i + 1,
            1_600_000_000 + i,
            1_600_000_000 + i,
            format!("commit {i}\n").len()
        )
        .unwrap();
        if i > 0 {
            writeln!(stream, "from :{i}").unwrap();
        }
        write!(
            stream,
            "M 100644 inline d{}/f{}\ndata {}\n{text}\n",
            i % 4,
            i % 16,
            text.len()
        )
        .unwrap();
    }
    writeln!(stream, "reset refs/tags/end\nfrom :{count}\n\ndone").unwrap();
    repo.run(&["fast-import", "--quiet"], stream.as_bytes());
    repo
}
