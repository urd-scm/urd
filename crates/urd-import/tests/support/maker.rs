//! Histories made by git itself, drawn from a seed: its index, `write-tree` and
//! `commit-tree` make every tree and commit, but for signed commits and merged tags,
//! written by hand since signing needs a key. Each history holds merges, several roots,
//! executable files, links, files that become directories and the reverse, directories
//! removed whole, submodules added, moved and removed, empty files, names with spaces and
//! letters beyond ASCII, commits with an `encoding`, and now and then a commit of many
//! files, whose changes are sharded.
//!
//! [`references`] adds branches and tags: lightweight and annotated, a tag of a tag, a tag
//! without a tagger and a signed one written by hand, tags of a blob and of a tree, names
//! that are no names of Urd's, and `HEAD` on one of the branches.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use urd_git::oid::{Kind, Oid, oid};

use super::{Rng, Scratch};

/// The names paths are made of: spaces, letters beyond ASCII, and names that sort around a
/// directory `a` differently in git and in Urd (`a-b` and `a.b` before `a/` in git, after
/// everything in `a/` in Urd).
const NAMES: [&str; 10] = [
    "a", "b", "a b", "été", "日本", "a.b", "a-b", "z", "sub", "d",
];

/// The modes of files.
const FILE_MODES: [&str; 3] = ["100644", "100755", "120000"];

/// Zones, east and west.
const ZONES: [&str; 6] = ["+0000", "-0700", "+0530", "+1400", "-1200", "+0100"];

/// What a history did, counted over every seed, so that a test can't stop covering any.
#[derive(Default, Debug)]
pub struct Seen {
    pub merges: usize,
    pub roots: usize,
    pub executables: usize,
    pub links: usize,
    pub empty_files: usize,
    pub file_to_dir: usize,
    pub dir_to_file: usize,
    pub dirs_removed: usize,
    pub gitlinks_added: usize,
    pub gitlinks_moved: usize,
    pub gitlinks_removed: usize,
    pub encodings: usize,
    pub signed: usize,
    pub sharded: usize,
    pub outside: usize,
    pub branches: usize,
    pub lightweight_tags: usize,
    pub annotated_tags: usize,
    pub tags_of_tags: usize,
    pub tags_without_tagger: usize,
    pub signed_tags: usize,
    pub tags_of_blobs_or_trees: usize,
    pub unnamed: usize,
}

/// The entries of a tree: path, then mode and id.
pub type State = BTreeMap<String, (&'static str, Oid)>;

/// Makes a history in a bare repository with git.
struct Maker<'a> {
    scratch: &'a Scratch,
    repo: PathBuf,
    rng: Rng,
    blobs: Vec<Oid>,
    empty_blob: Oid,
    /// Each commit made, with its tree's entries.
    commits: Vec<(Oid, State)>,
    seen: &'a mut Seen,
}

/// Runs `git`, `stdin` on its input, and gives what it wrote, after checking it succeeded.
fn run(mut git: Command, stdin: &[u8]) -> Vec<u8> {
    use std::io::Write as _;
    git.stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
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
        "{git:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn id(out: &[u8]) -> Oid {
    Oid::from_hex(out.trim_ascii()).unwrap()
}

/// Git on `repo`.
fn git_in(scratch: &Scratch, repo: &Path) -> Command {
    let mut git = scratch.git();
    git.env("GIT_DIR", repo);
    git
}

impl Maker<'_> {
    /// Git on the repository.
    fn git(&self) -> Command {
        git_in(self.scratch, &self.repo)
    }

    /// A random path of one to three names, or a deep one.
    fn path(&mut self) -> String {
        if self.rng.percent(10) {
            return "d/e/f/g/h".to_owned();
        }
        let depth = 1 + self.rng.below(3);
        (0..depth)
            .map(|_| self.rng.pick(&NAMES))
            .collect::<Vec<_>>()
            .join("/")
    }

    /// Puts `path` in `state`, as git's index takes it: what was at a directory above it,
    /// and what was below it, go.
    fn put(state: &mut State, path: &str, mode: &'static str, id: Oid) -> (bool, bool) {
        let mut file_to_dir = false;
        let mut at = 0;
        while let Some(slash) = path[at..].find('/') {
            let above = &path[..at + slash];
            file_to_dir |= state.remove(above).is_some();
            at += slash + 1;
        }
        let below = format!("{path}/");
        let before = state.len();
        state.retain(|p, _| !p.starts_with(&below));
        let dir_to_file = state.len() != before;
        state.insert(path.to_owned(), (mode, id));
        (file_to_dir, dir_to_file)
    }

    /// Changes `state` at random, a few times.
    fn change(&mut self, state: &mut State) {
        for _ in 0..=self.rng.below(4) {
            match self.rng.below(12) {
                0..=4 => {
                    let path = self.path();
                    let mode = self.rng.pick(&FILE_MODES);
                    let blob = if self.rng.percent(15) {
                        self.empty_blob
                    } else {
                        self.rng.pick(&self.blobs)
                    };
                    let (file_to_dir, dir_to_file) = Self::put(state, &path, mode, blob);
                    self.seen.file_to_dir += usize::from(file_to_dir);
                    self.seen.dir_to_file += usize::from(dir_to_file);
                    self.seen.executables += usize::from(mode == "100755");
                    self.seen.links += usize::from(mode == "120000");
                    self.seen.empty_files += usize::from(blob == self.empty_blob);
                }
                5 => {
                    // A file removed.
                    let paths: Vec<String> = state.keys().cloned().collect();
                    if !paths.is_empty() {
                        state.remove(&paths[self.rng.below(paths.len())]);
                    }
                }
                6 => {
                    // A directory removed whole.
                    let dirs: Vec<String> = state
                        .keys()
                        .filter_map(|p| p.split_once('/').map(|(dir, _)| dir.to_owned()))
                        .collect();
                    if !dirs.is_empty() {
                        let dir = format!("{}/", dirs[self.rng.below(dirs.len())]);
                        state.retain(|p, _| !p.starts_with(&dir));
                        self.seen.dirs_removed += 1;
                    }
                }
                7 => {
                    // A file that becomes a directory.
                    let files: Vec<String> = state.keys().cloned().collect();
                    if !files.is_empty() {
                        let file = &files[self.rng.below(files.len())];
                        let path = format!("{file}/{}", self.rng.pick(&NAMES));
                        let blob = self.rng.pick(&self.blobs);
                        let (file_to_dir, _) = Self::put(state, &path, "100644", blob);
                        self.seen.file_to_dir += usize::from(file_to_dir);
                    }
                }
                8 => {
                    // A directory that becomes a file.
                    let dirs: Vec<String> = state
                        .keys()
                        .filter_map(|p| p.rsplit_once('/').map(|(dir, _)| dir.to_owned()))
                        .collect();
                    if !dirs.is_empty() {
                        let dir = dirs[self.rng.below(dirs.len())].clone();
                        let blob = self.rng.pick(&self.blobs);
                        let (_, dir_to_file) = Self::put(state, &dir, "100644", blob);
                        self.seen.dir_to_file += usize::from(dir_to_file);
                    }
                }
                9 => {
                    // A submodule added: a commit of this history, or of none.
                    let path = self.path();
                    let commit = if self.commits.is_empty() || self.rng.percent(50) {
                        super::absent_id(&mut self.rng)
                    } else {
                        self.commits[self.rng.below(self.commits.len())].0
                    };
                    Self::put(state, &path, "160000", commit);
                    self.seen.gitlinks_added += 1;
                }
                10 => {
                    // A submodule moved.
                    let links: Vec<(String, Oid)> = state
                        .iter()
                        .filter(|(_, (mode, _))| *mode == "160000")
                        .map(|(p, (_, id))| (p.clone(), *id))
                        .collect();
                    if !links.is_empty() {
                        let (from, id) = links[self.rng.below(links.len())].clone();
                        state.remove(&from);
                        let to = self.path();
                        Self::put(state, &to, "160000", id);
                        self.seen.gitlinks_moved += 1;
                    }
                }
                _ => {
                    // A submodule removed.
                    let links: Vec<String> = state
                        .iter()
                        .filter(|(_, (mode, _))| *mode == "160000")
                        .map(|(p, _)| p.clone())
                        .collect();
                    if !links.is_empty() {
                        state.remove(&links[self.rng.below(links.len())]);
                        self.seen.gitlinks_removed += 1;
                    }
                }
            }
        }
    }

    /// Git's tree of `state`, made by git from an index.
    fn write_tree(&self, state: &State) -> Oid {
        let index = self.scratch.path("index");
        let _ = std::fs::remove_file(&index);
        let mut lines = String::new();
        for (path, (mode, id)) in state {
            writeln!(lines, "{mode} {id}\t{path}").unwrap();
        }
        let mut git = self.git();
        git.env("GIT_INDEX_FILE", &index)
            .args(["update-index", "--index-info"]);
        run(git, lines.as_bytes());
        let mut git = self.git();
        git.env("GIT_INDEX_FILE", &index).arg("write-tree");
        id(&run(git, b""))
    }

    /// A line of a person, its time drawn at random.
    fn person(&mut self) -> (String, String, String) {
        let names = [
            ("A U Thor", "author@example.com"),
            ("Ève Été", "eve@example.com"),
        ];
        let (name, email) = self.rng.pick(&names);
        let time = 1_000_000_000 + self.rng.below(1_000_000_000);
        let zone = self.rng.pick(&ZONES);
        (name.to_owned(), email.to_owned(), format!("@{time} {zone}"))
    }

    /// A signed commit, or one with a merged tag, written by hand: signing needs a key.
    fn by_hand(
        &mut self,
        tree: Oid,
        parents: &[Oid],
        (author, author_email, author_date): (&str, &str, &str),
        (committer, committer_email, committer_date): (&str, &str, &str),
        message: &[u8],
    ) -> Oid {
        let mut bytes = format!("tree {tree}\n");
        for parent in parents {
            writeln!(bytes, "parent {parent}").unwrap();
        }
        let time = |date: &str| date.trim_start_matches('@').to_owned();
        writeln!(
            bytes,
            "author {author} <{author_email}> {}",
            time(author_date)
        )
        .unwrap();
        writeln!(
            bytes,
            "committer {committer} <{committer_email}> {}",
            time(committer_date)
        )
        .unwrap();
        if self.rng.percent(50) {
            bytes.push_str(
                "gpgsig -----BEGIN SSH SIGNATURE-----\n U1NIU0lHAAAAAQAAADMAAAALc3NoLWVkMjU1MTkAAAAg\n \n -----END SSH SIGNATURE-----\n",
            );
        } else {
            bytes.push_str(
                "mergetag object 0123456789abcdef0123456789abcdef01234567\n type commit\n tag v1\n tagger A U Thor <a@example.com> 1600000000 +0000\n \n a tag\n",
            );
        }
        bytes.push('\n');
        let mut bytes = bytes.into_bytes();
        bytes.extend_from_slice(message);
        self.seen.signed += 1;
        let mut git = self.git();
        git.args(["hash-object", "-t", "commit", "-w", "--stdin"]);
        id(&run(git, &bytes))
    }

    /// Makes the next commit.
    fn commit(&mut self, i: usize) {
        let made = self.commits.len();
        let mut parents: Vec<Oid> = Vec::new();
        if made > 0 && !self.rng.percent(8) {
            let first = made - 1 - self.rng.below(made.min(3));
            parents.push(self.commits[first].0);
            if self.rng.percent(25) {
                // A merge, now and then an octopus.
                for _ in 0..if self.rng.percent(20) { 2 } else { 1 } {
                    let other = self.commits[self.rng.below(made)].0;
                    if !parents.contains(&other) {
                        parents.push(other);
                    }
                }
            }
        }
        self.seen.merges += usize::from(parents.len() > 1);
        self.seen.roots += usize::from(parents.is_empty());
        let mut state = parents
            .first()
            .and_then(|p| self.commits.iter().find(|(id, _)| id == p))
            .map_or_else(State::new, |(_, state)| state.clone());
        if self.rng.percent(4) {
            // Many files at once: their changes are sharded.
            for f in 0..1500 {
                let blob = self.rng.pick(&self.blobs);
                Self::put(&mut state, &format!("many/f{f:04}"), "100644", blob);
            }
        } else {
            self.change(&mut state);
        }
        let tree = self.write_tree(&state);

        let (author, author_email, author_date) = self.person();
        let (committer, committer_email, committer_date) = match self.rng.below(5) {
            // The same line.
            0 | 1 => (author.clone(), author_email.clone(), author_date.clone()),
            // The same but for the zone.
            2 => {
                let time = author_date.split(' ').next().unwrap();
                let zone = self.rng.pick(&ZONES);
                (
                    author.clone(),
                    author_email.clone(),
                    format!("{time} {zone}"),
                )
            }
            _ => self.person(),
        };
        let mut message =
            format!("commit {i}\n\nwith a body of {} lines\n", self.rng.below(5)).into_bytes();
        if self.rng.percent(10) {
            message.clear();
        }
        let id = match self.rng.below(10) {
            0 => self.by_hand(
                tree,
                &parents,
                (&author, &author_email, &author_date),
                (&committer, &committer_email, &committer_date),
                &message,
            ),
            n => {
                let mut git = self.git();
                if n == 1 {
                    // A message in Latin-1, as its header says.
                    git.args(["-c", "i18n.commitEncoding=ISO-8859-1"]);
                    message.extend_from_slice(b"caf\xe9\n");
                    self.seen.encodings += 1;
                }
                git.env("GIT_AUTHOR_NAME", &author)
                    .env("GIT_AUTHOR_EMAIL", &author_email)
                    .env("GIT_AUTHOR_DATE", &author_date)
                    .env("GIT_COMMITTER_NAME", &committer)
                    .env("GIT_COMMITTER_EMAIL", &committer_email)
                    .env("GIT_COMMITTER_DATE", &committer_date)
                    .args(["commit-tree", &tree.to_string()]);
                for parent in &parents {
                    git.args(["-p", &parent.to_string()]);
                }
                git.args(["-F", "-"]);
                id(&run(git, &message))
            }
        };
        self.commits.push((id, state));
    }
}

/// Makes the history of `seed` in a new repository; gives the repository and its commits.
pub fn make(scratch: &Scratch, seed: u64, tally: &mut Seen) -> (PathBuf, Vec<Oid>) {
    let repo = scratch.path(&format!("history-{seed}.git"));
    let output = scratch
        .git()
        .args(["init", "-q", "--bare"])
        .arg(&repo)
        .output()
        .unwrap();
    assert!(output.status.success(), "git init: {output:?}");
    let mut rng = Rng::new(seed);
    let mut objects = vec![(Kind::Blob, Vec::new())];
    for b in 0..6 {
        let len = rng.below(80);
        let mut bytes = format!("blob {b} of {seed}\n").into_bytes();
        bytes.extend(rng.bytes(len));
        objects.push((Kind::Blob, bytes));
    }
    scratch.write_objects(&repo, &objects);
    let ids: Vec<Oid> = objects
        .iter()
        .map(|(kind, bytes)| oid(*kind, bytes).unwrap())
        .collect();
    let mut maker = Maker {
        scratch,
        repo,
        rng,
        empty_blob: ids[0],
        blobs: ids[1..].to_vec(),
        commits: Vec::new(),
        seen: tally,
    };
    let count = 15 + maker.rng.below(15);
    for i in 0..count {
        maker.commit(i);
    }
    let commits = maker.commits.iter().map(|(id, _)| *id).collect();
    (maker.repo, commits)
}

/// The names branches and tags are drawn from: names of Urd's, and some that are not
/// (upper case, a letter beyond ASCII).
const REFERENCE_NAMES: [&str; 9] = [
    "main",
    "topic/x",
    "fix-42",
    "v1.0",
    "release/2",
    "Upper",
    "caf\u{e9}",
    "w",
    "deep/a/b",
];

/// Writes the tag object of `bytes` by hand, as git takes it whatever it holds.
fn write_tag(scratch: &Scratch, repo: &Path, bytes: &[u8]) -> Oid {
    let mut git = git_in(scratch, repo);
    git.args(["hash-object", "-t", "tag", "-w", "--literally", "--stdin"]);
    id(&run(git, bytes))
}

/// The bytes of a tag of `object`, of kind `kind`, named `name`, with a tagger unless
/// `tagger` is false, signed if `signed`.
fn tag_bytes(object: Oid, kind: Kind, name: &str, tagger: bool, signed: bool) -> Vec<u8> {
    let mut bytes = format!("object {object}\ntype {}\ntag {name}\n", kind.name());
    if tagger {
        bytes.push_str("tagger T Agger <tagger@example.com> 1300000000 -0130\n");
    }
    bytes.push_str("\nthe tag ");
    bytes.push_str(name);
    bytes.push('\n');
    if signed {
        bytes.push_str(
            "-----BEGIN PGP SIGNATURE-----\n\niQEzBAABCAAdFiEE\n=abcd\n-----END PGP SIGNATURE-----\n",
        );
    }
    bytes.into_bytes()
}

/// Adds branches and tags to the history `commits` of `repo`, drawn from the seed
/// `drawn_from`, and sets `HEAD` on a branch. Gives each reference made, by whole name, with
/// the id it holds.
pub fn references(
    scratch: &Scratch,
    repo: &Path,
    commits: &[Oid],
    drawn_from: u64,
    seen: &mut Seen,
) -> Vec<(String, Oid)> {
    let mut rng = Rng::new(drawn_from ^ 0x7a65);
    let mut references: BTreeMap<String, Oid> = BTreeMap::new();
    let pick = |rng: &mut Rng| commits[rng.below(commits.len())];
    // The last commit is always reached, so that every commit may be.
    references.insert("refs/heads/w".to_owned(), commits[commits.len() - 1]);
    for _ in 0..=rng.below(3) {
        let name = rng.pick(&REFERENCE_NAMES);
        if name.starts_with("deep") || name == "w" {
            continue;
        }
        references.insert(format!("refs/heads/{name}"), pick(&mut rng));
    }
    let blob = {
        let mut git = git_in(scratch, repo);
        git.args(["hash-object", "-w", "--stdin"]);
        id(&run(git, b"a blob a tag names\n"))
    };
    let tree = {
        let mut git = git_in(scratch, repo);
        git.args(["mktree"]);
        id(&run(git, b""))
    };
    for (n, name) in REFERENCE_NAMES.iter().enumerate() {
        let target = pick(&mut rng);
        let id = match rng.below(8) {
            // Lightweight.
            0 | 1 => {
                seen.lightweight_tags += 1;
                target
            }
            // Annotated, signed now and then.
            2 | 3 => {
                let signed = rng.percent(30);
                seen.annotated_tags += 1;
                seen.signed_tags += usize::from(signed);
                write_tag(
                    scratch,
                    repo,
                    &tag_bytes(target, Kind::Commit, name, true, signed),
                )
            }
            // A tag of a tag.
            4 => {
                let inner = write_tag(
                    scratch,
                    repo,
                    &tag_bytes(target, Kind::Commit, "inner", true, false),
                );
                seen.tags_of_tags += 1;
                write_tag(
                    scratch,
                    repo,
                    &tag_bytes(inner, Kind::Tag, name, true, false),
                )
            }
            // A tag without a tagger, as git's oldest.
            5 => {
                seen.tags_without_tagger += 1;
                write_tag(
                    scratch,
                    repo,
                    &tag_bytes(target, Kind::Commit, name, false, false),
                )
            }
            // A tag of a blob or of a tree, lightweight or not.
            6 => {
                seen.tags_of_blobs_or_trees += 1;
                let (object, kind) = if n % 2 == 0 {
                    (blob, Kind::Blob)
                } else {
                    (tree, Kind::Tree)
                };
                if rng.percent(50) {
                    object
                } else {
                    write_tag(scratch, repo, &tag_bytes(object, kind, name, true, false))
                }
            }
            _ => continue,
        };
        references.insert(format!("refs/tags/{name}"), id);
    }
    let mut updates = String::new();
    for (name, id) in &references {
        writeln!(updates, "create {name} {id}").unwrap();
        seen.branches += usize::from(name.starts_with("refs/heads/"));
        seen.unnamed += usize::from(name.contains("Upper") || name.contains('\u{e9}'));
    }
    let mut git = git_in(scratch, repo);
    git.args(["update-ref", "--stdin"]);
    run(git, updates.as_bytes());
    let branches: Vec<&String> = references
        .keys()
        .filter(|name| name.starts_with("refs/heads/"))
        .collect();
    let head = branches[rng.below(branches.len())];
    let mut git = git_in(scratch, repo);
    git.args(["symbolic-ref", "HEAD", head]);
    run(git, b"");
    references.into_iter().collect()
}
