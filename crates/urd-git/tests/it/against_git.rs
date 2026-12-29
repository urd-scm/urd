//! Git itself as the authority: the ids, trees, commits, tags and findings of this crate
//! compared with what `git` makes and says.
//!
//! Each test runs git in a new temporary directory of its own, on a bare repository made
//! there, with no configuration of the system or the user and no variable of its own from
//! the environment. Objects go in and out of git as bytes, on standard input and standard
//! output or in files hashed as they are (`--no-filters`), so nothing converts line endings.
//! Only ids, bytes and exit codes are compared, never the wording of git's messages.
//!
//! The generated cases are drawn from a fixed seed: the same on every run and every system.
//!
//! If git is not installed, each test says so on standard error and passes, unless the
//! variable `CI` is set: there, a test that could not ask git fails.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]
// This is the only test of the crate that touches the file system or starts a process: it
// needs git itself. The workspace forbids both elsewhere.
#![allow(
    clippy::disallowed_methods,
    reason = "writes files and runs git, which nothing else in this crate does"
)]

use std::borrow::Cow;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Write as _};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

use proptest::collection::{btree_map, vec};
use proptest::prelude::*;
use proptest::strategy::ValueTree;
use proptest::test_runner::TestRunner;
use urd_git::commit::Commit;
use urd_git::headed::Header;
use urd_git::oid::{Kind, Oid, oid};
use urd_git::person::Person;
use urd_git::tag::Tag;
use urd_git::tree::{self, Entry, EntryKind, build, check, compare};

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
            let dir = std::env::temp_dir().join(format!("urd-git-{}-{n}", std::process::id()));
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
                // A machine without git skips the test; continuous integration must not, or
                // the test would pass there without having run.
                assert!(
                    std::env::var_os("CI").is_none(),
                    "git is not installed, and CI is set: the objects must be shown to git"
                );
                eprintln!("git is not installed: the objects were not shown to git");
                None
            }
            Err(error) => panic!("git: {error}"),
        }
    }

    /// Git, in the directory, with nothing from the machine: no variable of git's own, no
    /// configuration of the system or the user, and no repository above the directory.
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
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env("HOME", &self.dir)
            .env("XDG_CONFIG_HOME", &self.dir)
            .env("GIT_CEILING_DIRECTORIES", &self.dir)
            .env("GIT_DIR", self.dir.join("repo.git"))
            .current_dir(&self.dir)
            .args(["-c", "core.autocrlf=false"]);
        git
    }

    /// Runs git with these arguments and variables, `stdin` on its standard input.
    fn run(&self, args: &[impl AsRef<OsStr>], vars: &[(&str, &str)], stdin: &[u8]) -> Output {
        let mut git = self.command();
        git.args(args)
            .envs(vars.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = git.spawn().unwrap();
        // Git reads its whole input before it writes much: the inputs here are small, and
        // what git writes of them fits in the pipe.
        child.stdin.take().unwrap().write_all(stdin).unwrap();
        child.wait_with_output().unwrap()
    }

    /// What git writes on its standard output, after checking that it succeeded.
    fn ok(&self, args: &[impl AsRef<OsStr>], vars: &[(&str, &str)], stdin: &[u8]) -> Vec<u8> {
        let output = self.run(args, vars, stdin);
        assert!(
            output.status.success(),
            "git {:?}: {}",
            args.iter().map(AsRef::as_ref).collect::<Vec<_>>(),
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    /// Writes `bytes` into the repository as an object of kind `kind`, as they are.
    fn write(&self, kind: Kind, bytes: &[u8]) -> Oid {
        let out = self.ok(
            &[
                "hash-object",
                "-w",
                "--literally",
                "-t",
                kind.name(),
                "--stdin",
            ],
            &[],
            bytes,
        );
        ids(&out)[0]
    }

    /// The ids git gives the objects of kind `kind` whose bytes are `objects`, hashed from
    /// files, with `--literally` or not.
    fn hash_files(&self, kind: Kind, objects: &[Vec<u8>], literally: bool) -> Vec<Oid> {
        let mut args: Vec<PathBuf> = ["hash-object", "--no-filters", "-t", kind.name()]
            .map(PathBuf::from)
            .to_vec();
        if literally {
            args.push("--literally".into());
        }
        for (i, bytes) in objects.iter().enumerate() {
            let file = self.dir.join(format!("o{i}"));
            fs::write(&file, bytes).unwrap();
            args.push(file);
        }
        ids(&self.ok(&args, &[], b""))
    }
}

impl Drop for Git {
    fn drop(&mut self) {
        // A directory left behind in the temporary directory harms nothing.
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// The ids, one per line, that git wrote.
fn ids(out: &[u8]) -> Vec<Oid> {
    out.split(|&b| b == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| Oid::from_hex(line).unwrap())
        .collect()
}

/// A value of `strategy`, drawn from `runner`.
fn draw<S: Strategy>(runner: &mut TestRunner, strategy: &S) -> S::Value {
    strategy.new_tree(runner).unwrap().current()
}

/// Bytes rich in the bytes of the formats of objects.
fn format_bytes() -> impl Strategy<Value = Vec<u8>> {
    vec(
        prop_oneof![
            3 => prop::sample::select(b" \n\0a1<>+-".to_vec()),
            2 => any::<u8>(),
        ],
        0..300,
    )
}

/// A name of a person that git writes as it is given: no byte that git drops from either
/// end of a name, none of `<`, `>` and the newline.
fn person_name() -> impl Strategy<Value = Vec<u8>> {
    vec(
        prop_oneof![
            4 => prop::sample::select(b"abcXYZ".to_vec()),
            1 => prop::sample::select(b" .,'-".to_vec()),
            1 => prop::sample::select(vec![0xc3, 0xa9]),
        ],
        0..6,
    )
    .prop_map(|middle| [&b"N"[..], &middle, b"n"].concat())
}

/// A person that git's own checks accept: a time from the epoch on, a zone of four digits.
fn person() -> impl Strategy<Value = Person<'static>> {
    (
        person_name(),
        "[a-z]{1,5}@[a-z]{1,5}\\.[a-z]{2,3}",
        0i64..1 << 40,
        -(99 * 60 + 59)..=99 * 60 + 59,
    )
        .prop_map(|(name, email, seconds, minutes)| {
            Person::new(&name, email.as_bytes(), seconds, minutes).unwrap()
        })
}

fn oid_strategy() -> impl Strategy<Value = Oid> {
    any::<[u8; 20]>()
        .prop_filter("not the null id", |b| *b != [0; 20])
        .prop_map(Oid::from_sha1)
}

/// Names whose orders in a tree differ by kind: `a`, `a.b`, `a-b`, `a0`, names that are
/// prefixes of others, and bytes above 127.
fn tree_name() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        3 => prop::sample::select(vec![
            &b"a"[..], b"a.b", b"a-b", b"a0", b"ab", b"a.", b"a-", b"b", b"a b", b"\xc3\xa9",
            b"\xff", b"a\xff", b"z", b"A",
        ])
        .prop_map(<[u8]>::to_vec),
        2 => vec(prop::sample::select(b"ab.-0\xff\x01".to_vec()), 1..4),
    ]
    .prop_filter("a name git refuses", |name| {
        !matches!(&name[..], b"." | b"..")
    })
}

fn entry_kind() -> impl Strategy<Value = EntryKind> {
    prop_oneof![
        3 => Just(EntryKind::Directory),
        3 => Just(EntryKind::File),
        1 => Just(EntryKind::Executable),
        1 => Just(EntryKind::Symlink),
        1 => Just(EntryKind::Gitlink),
    ]
}

/// Entries of distinct names, one at least, in no order. Half the time they hold a directory
/// and a name that starts with its name then a byte that comes before `/`: git sorts the two
/// otherwise than their bytes.
fn tree_entries() -> impl Strategy<Value = Vec<(EntryKind, Vec<u8>, Oid)>> {
    let pair = (
        tree_name(),
        prop::sample::select(vec![&b"."[..], b"-", b" ", b".b", b"-0", b"\x01"]),
        entry_kind(),
        oid_strategy(),
        oid_strategy(),
    );
    (
        btree_map(tree_name(), (entry_kind(), oid_strategy()), 1..10),
        proptest::option::of(pair),
    )
        .prop_map(|(mut map, pair)| {
            if let Some((dir, after, kind, dir_oid, oid)) = pair {
                map.insert([&dir[..], after].concat(), (kind, oid));
                map.insert(dir, (EntryKind::Directory, dir_oid));
            }
            map.into_iter().map(|(n, (k, o))| (k, n, o)).collect()
        })
}

#[test]
fn ids_are_gits_for_any_bytes() {
    let Some(git) = Git::new() else { return };
    let mut runner = TestRunner::deterministic();
    for kind in [Kind::Blob, Kind::Tree, Kind::Commit, Kind::Tag] {
        let objects: Vec<Vec<u8>> = (0..40)
            .map(|_| draw(&mut runner, &format_bytes()))
            .collect();
        let ours: Vec<Oid> = objects.iter().map(|o| oid(kind, o).unwrap()).collect();
        // Git refuses most of these bytes as commits, trees or tags, unless told to hash
        // them as they are.
        assert_eq!(git.hash_files(kind, &objects, true), ours, "{kind}");
        if kind == Kind::Blob {
            assert_eq!(git.hash_files(kind, &objects, false), ours);
        }
    }
}

#[test]
fn ids_are_gits_for_valid_objects() {
    let Some(git) = Git::new() else { return };
    let mut runner = TestRunner::deterministic();

    let trees: Vec<Vec<u8>> = (0..30)
        .map(|_| build(draw(&mut runner, &tree_entries())).unwrap())
        .collect();

    let parents = vec(oid_strategy(), 0..4);
    let rest = vec(
        (
            prop::sample::select(vec![&b"gpgsig"[..], b"mergetag", b"x-unknown"]),
            vec(any::<u8>().prop_filter("no NUL", |b| *b != 0), 0..40),
        ),
        0..3,
    );
    let message = proptest::option::of(vec(any::<u8>().prop_filter("no NUL", |b| *b != 0), 0..60));
    let commits: Vec<Vec<u8>> = (0..30)
        .map(|_| {
            let rest: Vec<Header<'static>> = draw(&mut runner, &rest)
                .into_iter()
                .map(|(name, value)| Header::new(name, &value).unwrap().into_owned())
                .collect();
            let message = draw(&mut runner, &message).map(Cow::Owned);
            Commit::new(
                draw(&mut runner, &oid_strategy()),
                &draw(&mut runner, &parents),
                &draw(&mut runner, &person()),
                &draw(&mut runner, &person()),
                rest,
                message,
            )
            .to_bytes()
        })
        .collect();

    let tags: Vec<Vec<u8>> = (0..30)
        .map(|i| {
            let kind = [Kind::Blob, Kind::Tree, Kind::Commit, Kind::Tag][i % 4];
            Tag::new(
                draw(&mut runner, &oid_strategy()),
                kind,
                format!("v{i}").as_bytes(),
                Some(&draw(&mut runner, &person())),
                vec![],
                draw(&mut runner, &message).map(Cow::Owned),
            )
            .to_bytes()
        })
        .collect();

    // Without `--literally`: git checks each object as it would one of its own, and
    // refuses the command if any fails.
    for (kind, objects) in [
        (Kind::Tree, &trees),
        (Kind::Commit, &commits),
        (Kind::Tag, &tags),
    ] {
        let ours: Vec<Oid> = objects.iter().map(|o| oid(kind, o).unwrap()).collect();
        assert_eq!(git.hash_files(kind, objects, false), ours, "{kind}");
    }
}

/// The input of `git mktree -z` for a tree of these entries.
fn mktree_input(entries: &[(EntryKind, Vec<u8>, Oid)]) -> Vec<u8> {
    let mut input = Vec::new();
    for (kind, name, oid) in entries {
        input.extend_from_slice(kind.mode());
        input.push(b' ');
        input.extend_from_slice(kind.object_kind().name().as_bytes());
        input.push(b' ');
        input.extend_from_slice(oid.to_string().as_bytes());
        input.push(b'\t');
        input.extend_from_slice(name);
        input.push(0);
    }
    input
}

#[test]
fn trees_built_here_are_those_git_mktree_makes() {
    let Some(git) = Git::new() else { return };
    let mut runner = TestRunner::deterministic();
    let cases: Vec<Vec<(EntryKind, Vec<u8>, Oid)>> = (0..200)
        .map(|_| draw(&mut runner, &tree_entries()))
        .collect();

    // In git's order, a directory `a` follows `a.b` and `a-b`, and a file `a` precedes
    // them: the cases must often sort otherwise than by bytes, or they would not test it.
    let differ = cases
        .iter()
        .filter(|entries| {
            let mut by_git: Vec<_> = entries.iter().collect();
            by_git.sort_by(|a, b| {
                compare(
                    &a.1,
                    a.0 == EntryKind::Directory,
                    &b.1,
                    b.0 == EntryKind::Directory,
                )
            });
            let mut by_bytes = by_git.clone();
            by_bytes.sort_by(|a, b| a.1.cmp(&b.1));
            by_git != by_bytes
        })
        .count();
    assert!(
        differ >= 80,
        "git's order differs from the bytes' in {differ} of 200"
    );

    // One git for all the trees, each ended by an empty line (a NUL with `-z`).
    let mut input = Vec::new();
    for entries in &cases {
        input.extend(mktree_input(entries));
        input.push(0);
    }
    let theirs = ids(&git.ok(&["mktree", "-z", "--missing", "--batch"], &[], &input));
    let ours: Vec<Oid> = cases
        .iter()
        .map(|entries| oid(Kind::Tree, &build(entries.clone()).unwrap()).unwrap())
        .collect();
    assert_eq!(theirs.len(), cases.len());
    for ((entries, theirs), ours) in cases.iter().zip(&theirs).zip(&ours) {
        assert_eq!(theirs, ours, "{entries:?}");
    }
}

#[test]
fn modes_mean_what_git_reads_in_them() {
    let Some(git) = Git::new() else { return };
    let blob = git.write(Kind::Blob, b"hello\n");
    let modes: [&[u8]; 20] = [
        b"40000", b"100644", b"100755", b"120000", b"160000", b"100664", b"100600", b"100611",
        b"100700", b"100711", b"040000", b"0100644", b"40755", b"120777", b"160644", b"1040000",
        b"0", b"644", b"140000", b"777777",
    ];
    let names: Vec<String> = (0..modes.len()).map(|i| format!("n{i:02}")).collect();
    let entries: Vec<Entry<'_>> = modes
        .iter()
        .zip(&names)
        .map(|(mode, name)| Entry::new(mode, name.as_bytes(), blob).unwrap())
        .collect();
    let tree = git.write(Kind::Tree, &tree::write(&entries));
    // `git ls-tree` shows each mode as git reads it, in six octal digits; it reads a mode it
    // does not know as a gitlink.
    let out = git.ok(&["ls-tree".to_owned(), tree.to_string()], &[], b"");
    let shown: Vec<u32> = out
        .split(|&b| b == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| u32::from_str_radix(std::str::from_utf8(&line[..6]).unwrap(), 8).unwrap())
        .collect();
    let ours: Vec<u32> = entries
        .iter()
        .map(|e| {
            let mode = e.mode().kind().map_or(&b"160000"[..], EntryKind::mode);
            u32::from_str_radix(std::str::from_utf8(mode).unwrap(), 8).unwrap()
        })
        .collect();
    assert_eq!(shown, ours);
}

#[test]
fn commits_made_by_git_say_what_was_asked() {
    let Some(git) = Git::new() else { return };
    let tree = git.write(Kind::Tree, b"");
    // Name, email, the date git is given, then the seconds and the zone it must write.
    let authors: [(&str, &str, &str, i64, &str); 5] = [
        (
            "A U Thor",
            "author@example.com",
            "1700000000 +0100",
            1_700_000_000,
            "+0100",
        ),
        (
            "\u{c9}lodie Caf\u{e9}",
            "e@x.fr",
            "@4294967296 -0730",
            1 << 32,
            "-0730",
        ),
        ("Ng", "n@g", "1234567890 +0545", 1_234_567_890, "+0545"),
        ("Z", "z@z", "@2147483648 -1200", 1 << 31, "-1200"),
        ("O'Neil, Jr", "o@x", "@1 +1400", 1, "+1400"),
    ];
    // Git keeps a message as it is given if it is UTF-8 (it rewrites one that is not, read
    // as Latin-1: the tests by hand hold such messages).
    let messages: [&[u8]; 5] = [
        b"A message\n",
        b"No newline at the end",
        b"Windows\r\nlines\r\n",
        "Caf\u{e9} \u{2014} \u{1f600}\n\nSecond paragraph\n".as_bytes(),
        b"",
    ];
    let mut made: Vec<Oid> = Vec::new();
    for (i, ((name, email, date, seconds, zone), message)) in
        authors.iter().zip(messages).enumerate()
    {
        // Several parents: up to three of the commits made before.
        let parents: Vec<Oid> = made.iter().rev().take(i.min(3)).copied().collect();
        let mut args = vec!["commit-tree".to_owned(), tree.to_string()];
        for parent in &parents {
            args.extend(["-p".to_owned(), parent.to_string()]);
        }
        let committer_date = format!("@{} -0500", seconds + 100);
        let vars = [
            ("GIT_AUTHOR_NAME", *name),
            ("GIT_AUTHOR_EMAIL", *email),
            ("GIT_AUTHOR_DATE", *date),
            ("GIT_COMMITTER_NAME", "C O Mitter"),
            ("GIT_COMMITTER_EMAIL", "committer@example.com"),
            ("GIT_COMMITTER_DATE", &committer_date),
        ];
        let id = ids(&git.ok(&args, &vars, message))[0];
        let bytes = git.ok(
            &["cat-file".to_owned(), "commit".to_owned(), id.to_string()],
            &[],
            b"",
        );

        let commit = Commit::parse(&bytes).unwrap();
        assert!(commit.is_regular(), "{:?}", commit.irregularities());
        assert_eq!(commit.tree(), Some(tree));
        assert_eq!(commit.parents(), parents);
        let author = commit.author().unwrap();
        assert_eq!(author.name(), name.as_bytes());
        assert_eq!(author.email(), email.as_bytes());
        assert_eq!(author.seconds(), *seconds);
        assert_eq!(author.zone(), zone.as_bytes());
        assert!(author.is_canonical());
        let committer = commit.committer().unwrap();
        assert_eq!(committer.name(), b"C O Mitter");
        assert_eq!(committer.seconds(), seconds + 100);
        assert_eq!(committer.minutes_east(), -300);
        assert_eq!(commit.message(), Some(message));

        // Written back, and made again from what it says, it is the commit git made.
        assert_eq!(commit.to_bytes(), bytes);
        assert_eq!(commit.oid(), Ok(id));
        let again = Commit::new(
            tree,
            &parents,
            &Person::new(
                name.as_bytes(),
                email.as_bytes(),
                *seconds,
                author.minutes_east(),
            )
            .unwrap(),
            &committer,
            vec![],
            Some(Cow::Borrowed(message)),
        );
        assert_eq!(again.oid(), Ok(id));
        made.push(id);
    }
}

#[test]
fn tags_made_here_are_those_git_mktag_makes() {
    let Some(git) = Git::new() else { return };
    let tree = git.write(Kind::Tree, b"");
    let blob = git.write(Kind::Blob, b"hello\n");
    let tagger = Person::new(b"T A Gger", b"t@example.com", 1_700_000_050, 0).unwrap();
    let mut targets = vec![(blob, Kind::Blob), (tree, Kind::Tree)];
    let mut made = Vec::new();
    for (i, message) in [&b"Release\n"[..], b"", b"Two\n\nparagraphs\n"]
        .into_iter()
        .enumerate()
    {
        for &(object, kind) in &targets {
            let tag = Tag::new(
                object,
                kind,
                format!("v{i}-{kind}").as_bytes(),
                Some(&tagger),
                vec![],
                Some(Cow::Borrowed(message)),
            );
            // Git checks the tag as strictly as its own, and that the object is there and
            // of that kind.
            let id = ids(&git.ok(&["mktag"], &[], &tag.to_bytes()))[0];
            assert_eq!(tag.oid(), Ok(id));
            let bytes = git.ok(
                &["cat-file".to_owned(), "tag".to_owned(), id.to_string()],
                &[],
                b"",
            );
            assert_eq!(bytes, tag.to_bytes());
            made.push(id);
        }
        // A tag of the last tag, next.
        targets.push((made[made.len() - 1], Kind::Tag));
    }
}

#[test]
fn people_read_as_git_reads_them() {
    let Some(git) = Git::new() else { return };
    let tree = git.write(Kind::Tree, b"");
    // Lines git does not write, but reads: zeros before the time, `-0000`, broken zones.
    let lines: [&[u8]; 8] = [
        b"A <a> 1700000000 +0100",
        b"A <a> 1700000000 -0000",
        b"A <a> 1700000000 +051800",
        b"A <a> 1700000000 +0575",
        b"A <a> 1700000000 +1",
        b"A <a> 0017 +0000",
        b"A <a> 4294967296 -1130",
        b"A <a> 9999999999 -0001",
    ];
    for line in lines {
        let person = Person::parse(line).unwrap();
        let bytes = [
            format!("tree {tree}\nauthor ").as_bytes(),
            line,
            b"\ncommitter ",
            line,
            b"\n\nm\n",
        ]
        .concat();
        let id = git.write(Kind::Commit, &bytes);
        // The seconds, then the offset of the zone as hours and minutes.
        let out = git.ok(
            &[
                "show".to_owned(),
                "-s".to_owned(),
                "--format=%at %aI".to_owned(),
                id.to_string(),
            ],
            &[],
            b"",
        );
        let out = String::from_utf8(out).unwrap();
        let (seconds, date) = out.trim().split_once(' ').unwrap();
        assert_eq!(seconds.parse::<i64>().unwrap(), person.seconds(), "{out}");
        // UTC is `Z`; any other offset is a sign, hours, `:` and minutes, at the end.
        let minutes = if date.ends_with('Z') {
            0
        } else {
            let at = date.rfind(['+', '-']).unwrap();
            let (hours, mins) = date[at + 1..].split_once(':').unwrap();
            let value = hours.parse::<i32>().unwrap() * 60 + mins.parse::<i32>().unwrap();
            if date.as_bytes()[at] == b'-' {
                -value
            } else {
                value
            }
        };
        assert_eq!(
            minutes,
            person.minutes_east(),
            "{}: {out}",
            line.escape_ascii()
        );
    }
}

/// Whether `git fsck --strict` finds nothing to say of a repository that holds this tree
/// and the objects it names. What git only warns of in a tree counts: the warnings it
/// prints but does not count as errors are made errors here.
fn fsck_accepts(entries: &[Case<'_>]) -> Option<(bool, Vec<u8>)> {
    let git = Git::new()?;
    let blob = git.write(Kind::Blob, b"hello\n");
    let tree = git.write(Kind::Tree, b"");
    let entries: Vec<Entry<'_>> = entries
        .iter()
        .map(|&(mode, name, target)| {
            let oid = match target {
                Target::Blob => blob,
                Target::Tree => tree,
                Target::Commit => "1f3a0e4b8d2c6a9f5e7b3d1c0a2b4c6d8e0f1a2b".parse().unwrap(),
                Target::Null => Oid::from_sha1([0; 20]),
            };
            Entry::new(mode, name, oid).unwrap()
        })
        .collect();
    let bytes = tree::write(&entries);
    git.write(Kind::Tree, &bytes);
    let output = git.run(
        &[
            "-c",
            "fsck.badFilemode=error",
            "-c",
            "fsck.gitattributesSymlink=error",
            "-c",
            "fsck.gitignoreSymlink=error",
            "-c",
            "fsck.mailmapSymlink=error",
            "fsck",
            "--strict",
            "--no-dangling",
        ],
        &[],
        b"",
    );
    Some((output.status.success(), bytes))
}

/// What an entry of a tree shown to git names: a blob or a tree that the repository holds, a
/// commit of another repository, or the null id.
#[derive(Clone, Copy)]
enum Target {
    Blob,
    Tree,
    Commit,
    Null,
}

/// An entry of a tree shown to git: its mode, its name, what it names.
type Case<'n> = (&'n [u8], &'n [u8], Target);

/// An entry of a tree shown to git.
fn e<'n>(mode: &'n [u8], name: &'n [u8], target: Target) -> Case<'n> {
    (mode, name, target)
}

#[test]
fn a_tree_is_regular_when_git_fsck_accepts_it() {
    use Target::{Blob, Commit, Null, Tree};
    let long = vec![b'x'; 4097];
    let longest = vec![b'x'; 4096];
    let cases: Vec<Vec<Case<'_>>> = vec![
        vec![],
        vec![e(b"100644", b"a", Blob), e(b"40000", b"b", Tree)],
        vec![
            e(b"100644", b"a.b", Blob),
            e(b"40000", b"a", Tree),
            e(b"100644", b"a0", Blob),
        ],
        vec![e(b"100644", b"a", Blob), e(b"100644", b"a.b", Blob)],
        vec![
            e(b"100755", b"x", Blob),
            e(b"120000", b"y", Blob),
            e(b"160000", b"z", Commit),
        ],
        vec![e(b"100644", b"\xc3\xa9\xff", Blob)],
        vec![
            e(b"100644", b".gitignore", Blob),
            e(b"100644", b".gitmodules-not", Blob),
        ],
        vec![e(b"100644", &longest, Blob)],
        // Out of order, and twice.
        vec![e(b"100644", b"b", Blob), e(b"100644", b"a", Blob)],
        vec![e(b"40000", b"a", Tree), e(b"100644", b"a.b", Blob)],
        vec![e(b"100644", b"a", Blob), e(b"100644", b"a", Blob)],
        vec![
            e(b"100644", b"a", Blob),
            e(b"100644", b"a.b", Blob),
            e(b"40000", b"a", Tree),
        ],
        // Names.
        vec![e(b"100644", b"", Blob)],
        vec![e(b"100644", b"a/b", Blob)],
        vec![e(b"40000", b".", Tree)],
        vec![e(b"40000", b"..", Tree)],
        vec![e(b"40000", b".git", Tree)],
        vec![e(b"40000", b".GIT", Tree)],
        vec![e(b"40000", b".git. ", Tree)],
        vec![e(b"40000", b"git~1", Tree)],
        vec![e(b"40000", b".g\xe2\x80\x8cit", Tree)],
        vec![e(b"100644", &long, Blob)],
        // Modes.
        vec![e(b"100664", b"a", Blob)],
        vec![e(b"100600", b"a", Blob)],
        vec![e(b"040000", b"a", Tree)],
        vec![e(b"40755", b"a", Tree)],
        vec![e(b"644", b"a", Blob)],
        // The null id.
        vec![e(b"100644", b"a", Null)],
        // Links where git reads a file.
        vec![e(b"120000", b".gitmodules", Blob)],
        vec![e(b"120000", b".GitModules. ", Blob)],
        vec![e(b"120000", b"gitmod~1", Blob)],
        vec![e(b"120000", b"gi7eba~9", Blob)],
        vec![e(b"120000", b".gitattributes", Blob)],
        vec![e(b"120000", b".gitignore", Blob)],
        vec![e(b"120000", b".mailmap", Blob)],
    ];
    let mut wrong = Vec::new();
    for entries in &cases {
        let Some((accepted, bytes)) = fsck_accepts(entries) else {
            return;
        };
        let found = check(&tree::parse(&bytes).unwrap());
        if accepted != found.is_empty() {
            wrong.push(format!(
                "git fsck accepts: {accepted}; check: {found:?}; {}",
                bytes.escape_ascii()
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Where `check` and git part: a mode longer than git's fsck reads. It keeps the last 16
/// bits of a mode, so that `1040000` is the directory `40000` to it, which it accepts. It is
/// not what git writes: a tree that holds it is not made again from what it means, and
/// `check` reports it.
#[test]
fn a_mode_fsck_cuts_short_is_reported_though_fsck_accepts_it() {
    for case in [
        e(b"1040000", b"a", Target::Tree),
        e(b"1100644", b"a", Target::Blob),
    ] {
        let Some((accepted, bytes)) = fsck_accepts(&[case]) else {
            return;
        };
        assert!(accepted, "{}", case.0.escape_ascii());
        assert_eq!(
            check(&tree::parse(&bytes).unwrap()),
            [tree::Irregularity::NonCanonicalMode { index: 0 }]
        );
    }
}
