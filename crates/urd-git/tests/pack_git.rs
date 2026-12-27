//! Packs shown to git: `git index-pack` takes what [`urd_git::pack`] writes, `git
//! verify-pack` lists each object written, in the order written, with its kind and size, and
//! `git cat-file` gives back its bytes, those written as deltas of others included. A pack
//! whose trailer is not over its bytes, or whose header says another number of objects, is
//! refused.
//!
//! Each test runs git in a new temporary directory of its own, on a bare repository made
//! there, with no configuration of the system or the user and no variable of its own from
//! the environment. If git is not installed, each test says so on standard error and passes,
//! unless the variable `CI` is set: there, a test that could not ask git fails.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "writes files and runs git, to show it the packs"
)]

use std::ffi::OsStr;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

use urd_git::delta::delta;
use urd_git::oid::{Kind, Oid, oid};
use urd_git::pack::{HEADER_LEN, Level, TRAILER_LEN, Writer, header};
use urd_git::tree::{EntryKind, build};

/// A new directory under the system's temporary directory, removed when dropped, holding an
/// empty file `config` that stands for the user's configuration, and a bare repository
/// `repo.git` in which git runs.
struct Git {
    dir: PathBuf,
}

impl Git {
    /// A new directory and repository, or `None` if git is not installed (which fails the
    /// test when `CI` is set).
    fn new() -> Option<Self> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = loop {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("urd-git-pack-{}-{n}", std::process::id()));
            match fs::create_dir(&dir) {
                Ok(()) => break dir,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => panic!("{}: {error}", dir.display()),
            }
        };
        fs::write(dir.join("config"), b"").unwrap();
        let git = Self { dir };
        match git
            .command()
            .args(["init", "-q", "--bare", "repo.git"])
            .output()
        {
            Ok(output) => {
                assert!(output.status.success(), "git init: {output:?}");
                Some(git)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                assert!(
                    std::env::var_os("CI").is_none(),
                    "git is not installed, and CI is set: the packs must be shown to git"
                );
                eprintln!("git is not installed: the packs were not shown to git");
                None
            }
            Err(error) => panic!("git: {error}"),
        }
    }

    /// Git, in the directory, with nothing from the machine.
    fn command(&self) -> Command {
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
            .env("GIT_DIR", self.dir.join("repo.git"))
            .current_dir(&self.dir);
        git
    }

    /// Runs git with these arguments, `stdin` on its standard input.
    fn run(&self, args: &[impl AsRef<OsStr>], stdin: &[u8]) -> Output {
        let mut git = self.command();
        git.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = git.spawn().unwrap();
        let mut input = child.stdin.take().unwrap();
        let stdin = stdin.to_vec();
        // Written by another thread: git may answer before it has read all of a pack.
        let writer = std::thread::spawn(move || {
            let _ = input.write_all(&stdin);
        });
        let output = child.wait_with_output().unwrap();
        writer.join().unwrap();
        output
    }

    /// What git writes on its standard output, after checking that it succeeded.
    fn ok(&self, args: &[impl AsRef<OsStr>], stdin: &[u8]) -> Vec<u8> {
        let output = self.run(args, stdin);
        assert!(
            output.status.success(),
            "git {:?}: {}",
            args.iter().map(AsRef::as_ref).collect::<Vec<_>>(),
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    /// The packs of the repository.
    fn packs(&self) -> Vec<PathBuf> {
        let dir = self.dir.join("repo.git/objects/pack");
        let mut packs: Vec<PathBuf> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension() == Some(OsStr::new("pack")))
            .collect();
        packs.sort();
        packs
    }
}

impl Drop for Git {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// An object of `git verify-pack -v`: its id, kind, size, and offset in the pack.
#[derive(Debug, PartialEq, Eq)]
struct Listed {
    id: Oid,
    kind: Kind,
    size: u64,
    offset: u64,
}

/// The objects `git verify-pack -v` lists of `pack`, in the order of their offsets.
fn verify_pack(git: &Git, pack: &Path) -> Vec<Listed> {
    let out = git.ok(
        &[
            OsStr::new("verify-pack"),
            OsStr::new("-v"),
            pack.as_os_str(),
        ],
        b"",
    );
    let mut listed: Vec<Listed> = String::from_utf8(out)
        .unwrap()
        .lines()
        .filter_map(|line| {
            // `<id> <kind> <size> <size in pack> <offset>`, for an object that is no delta.
            let fields: Vec<&str> = line.split_whitespace().collect();
            let kind = Kind::from_name(fields.get(1)?.as_bytes())?;
            Some(Listed {
                id: Oid::from_hex(fields[0].as_bytes()).ok()?,
                kind,
                size: fields[2].parse().unwrap(),
                offset: fields[4].parse().unwrap(),
            })
        })
        .collect();
    listed.sort_by_key(|listed| listed.offset);
    listed
}

/// Objects of every kind, the blobs of sizes at the edges of the bytes of an entry's
/// header, and one that compresses well.
fn objects() -> Vec<(Kind, Vec<u8>)> {
    let mut objects = Vec::new();
    for size in [0_usize, 1, 15, 16, 2047, 2048, (1 << 18) - 1, 1 << 18] {
        let bytes: Vec<u8> = (0..size)
            .map(|n| u8::try_from(n * 7 % 251).unwrap())
            .collect();
        objects.push((Kind::Blob, bytes));
    }
    objects.push((Kind::Blob, b"the same line again\n".repeat(5000)));
    let blob = oid(Kind::Blob, &objects[1].1).unwrap();
    let tree = build([(EntryKind::File, b"f".to_vec(), blob)]).unwrap();
    let tree_id = oid(Kind::Tree, &tree).unwrap();
    objects.push((Kind::Tree, tree));
    objects.push((Kind::Tree, Vec::new()));
    let commit = format!(
        "tree {tree_id}\nauthor A U Thor <a@example.com> 1500000000 +0000\ncommitter A U Thor <a@example.com> 1500000000 +0000\n\na commit\n"
    );
    let commit_id = oid(Kind::Commit, commit.as_bytes()).unwrap();
    objects.push((Kind::Commit, commit.into_bytes()));
    let tag = format!(
        "object {commit_id}\ntype commit\ntag v1\ntagger T Agger <t@example.com> 1500000000 +0000\n\na tag\n"
    );
    objects.push((Kind::Tag, tag.into_bytes()));
    objects
}

/// The pack of `objects`, at `level`.
fn pack_of(objects: &[(Kind, Vec<u8>)], level: Level) -> Vec<u8> {
    let count = u32::try_from(objects.len()).unwrap();
    let mut writer = Writer::new(Vec::new(), count, level).unwrap();
    for (kind, bytes) in objects {
        writer.object(*kind, bytes).unwrap();
    }
    writer.finish().unwrap().0
}

#[test]
fn git_indexes_a_pack_and_lists_what_was_written() {
    for level in [Level::new(0).unwrap(), Level::FAST, Level::DEFAULT] {
        let Some(git) = Git::new() else {
            return;
        };
        let objects = objects();
        let pack = pack_of(&objects, level);
        let out = git.ok(&["index-pack", "--stdin", "--fix-thin"], &pack);
        // `pack\t<checksum>`: the checksum is the pack's trailer.
        let trailer = pack[pack.len() - TRAILER_LEN..]
            .iter()
            .fold(String::new(), |mut text, b| {
                write!(text, "{b:02x}").unwrap();
                text
            });
        assert_eq!(
            String::from_utf8(out).unwrap(),
            format!("pack\t{trailer}\n")
        );
        let packs = git.packs();
        assert_eq!(packs.len(), 1);
        assert_eq!(
            fs::read(&packs[0]).unwrap(),
            pack,
            "git kept the pack as it is"
        );
        let listed = verify_pack(&git, &packs[0]);
        assert_eq!(listed.len(), objects.len());
        for ((kind, bytes), listed) in objects.iter().zip(&listed) {
            assert_eq!(listed.id, oid(*kind, bytes).unwrap());
            assert_eq!(listed.kind, *kind);
            assert_eq!(listed.size, bytes.len() as u64);
            let back = git.ok(&["cat-file", kind.name(), &listed.id.to_string()], b"");
            assert_eq!(&back, bytes, "the bytes of {}", listed.id);
        }
        assert_eq!(listed[0].offset, HEADER_LEN as u64);
        // Nothing is wrong with what is in the repository.
        git.ok(&["fsck", "--strict", "--no-dangling"], b"");
    }
}

#[test]
fn git_makes_each_delta_of_its_base_again() {
    let Some(git) = Git::new() else {
        return;
    };
    // A file in three versions, each a delta of the one before; a tree in two, the second
    // a delta of the first; and a delta whose base comes after it in the pack.
    let first: Vec<u8> = (0..2000)
        .flat_map(|n| format!("line {n}\n").into_bytes())
        .collect();
    let mut second = first.clone();
    second.splice(5000..5010, b"changed".iter().copied());
    let mut third = second.clone();
    third.extend_from_slice(b"a line at the end\n");
    let blob = |bytes: &[u8]| oid(Kind::Blob, bytes).unwrap();
    let tree_of = |f: &[u8]| {
        let mut entries: Vec<(EntryKind, Vec<u8>, Oid)> = ["a", "b", "c", "d"]
            .iter()
            .map(|name| (EntryKind::File, name.as_bytes().to_vec(), blob(&first)))
            .collect();
        entries.push((EntryKind::File, b"f".to_vec(), blob(f)));
        build(entries).unwrap()
    };
    let (tree_one, tree_two) = (tree_of(&first), tree_of(&second));
    let later = b"written whole after a delta of it\n".repeat(50);
    let mut before = later.clone();
    before.truncate(1000);
    let whole: Vec<(Kind, Vec<u8>)> =
        vec![(Kind::Blob, first.clone()), (Kind::Tree, tree_one.clone())];
    let deltas: Vec<(Kind, &[u8], &[u8])> = vec![
        (Kind::Blob, &first, &second),
        (Kind::Blob, &second, &third),
        (Kind::Tree, &tree_one, &tree_two),
        (Kind::Blob, &later, &before),
    ];
    let count = u32::try_from(whole.len() + deltas.len() + 1).unwrap();
    let mut writer = Writer::new(Vec::new(), count, Level::FAST).unwrap();
    for (kind, bytes) in &whole {
        writer.object(*kind, bytes).unwrap();
    }
    for (kind, base, target) in &deltas {
        let made = delta(base, target, target.len()).unwrap();
        writer.ref_delta(oid(*kind, base).unwrap(), &made).unwrap();
    }
    writer.object(Kind::Blob, &later).unwrap();
    let (pack, _) = writer.finish().unwrap();
    git.ok(&["index-pack", "--stdin", "--fix-thin"], &pack);
    let packs = git.packs();
    assert_eq!(packs.len(), 1);
    assert_eq!(
        fs::read(&packs[0]).unwrap(),
        pack,
        "git kept the pack as it is"
    );
    for (kind, _, target) in &deltas {
        let id = oid(*kind, target).unwrap();
        let back = git.ok(&["cat-file", kind.name(), &id.to_string()], b"");
        assert_eq!(back, *target, "the bytes of {id}");
    }
    // `verify-pack` says which objects are deltas, and of what.
    let out = git.ok(
        &[
            OsStr::new("verify-pack"),
            OsStr::new("-v"),
            packs[0].as_os_str(),
        ],
        b"",
    );
    let out = String::from_utf8(out).unwrap();
    let third_id = oid(Kind::Blob, &third).unwrap().to_string();
    let line = out
        .lines()
        .find(|line| line.starts_with(&third_id))
        .unwrap();
    let fields: Vec<&str> = line.split_whitespace().collect();
    // A blob, of a size in the pack that is the delta's, far under its own; its depth, 2,
    // and its base.
    assert_eq!(fields[1], "blob");
    assert!(fields[2].parse::<usize>().unwrap() < third.len() / 100);
    assert_eq!(fields[5], "2");
    assert_eq!(fields[6], oid(Kind::Blob, &second).unwrap().to_string());
    git.ok(&["fsck", "--strict", "--no-dangling"], b"");
}

#[test]
fn git_refuses_a_pack_whose_trailer_or_count_is_wrong() {
    let Some(git) = Git::new() else {
        return;
    };
    let objects = objects();
    let pack = pack_of(&objects, Level::FAST);
    // A trailer that is not the SHA-1 of the bytes before it.
    let mut wrong = pack.clone();
    let last = wrong.len() - 1;
    wrong[last] ^= 1;
    assert!(!git.run(&["index-pack", "--stdin"], &wrong).status.success());
    // A header that says one object more than the pack holds.
    let mut more = pack.clone();
    let count = u32::try_from(objects.len()).unwrap();
    more[..HEADER_LEN].copy_from_slice(&header(count + 1));
    assert!(!git.run(&["index-pack", "--stdin"], &more).status.success());
    assert!(git.packs().is_empty(), "nothing was kept");
    assert!(git.run(&["index-pack", "--stdin"], &pack).status.success());
}

#[test]
fn an_empty_pack_is_taken() {
    let Some(git) = Git::new() else {
        return;
    };
    let pack = pack_of(&[], Level::FAST);
    git.ok(&["index-pack", "--stdin"], &pack);
}
