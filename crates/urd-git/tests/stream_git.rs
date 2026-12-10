//! Git itself as the authority on the stream: what `git fast-export` writes is read, written
//! back, and given to `git fast-import`, which must make the very same objects; and what the
//! writer writes, git reads as it was meant.
//!
//! Each test runs git in a new temporary directory of its own, on bare repositories made
//! there, with no configuration of the system or the user. Histories are made by git from
//! streams this file writes by hand (not with the writer under test), drawn from a fixed
//! seed: the same on every run and every system.
//!
//! If git is not installed, each test says so on standard error and passes, unless the
//! variable `CI` is set: there, a test that could not ask git fails.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]
// Like the other tests against git: it writes files and runs git, which nothing else in this
// crate does.
#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "writes files and runs git, which nothing else in this crate does"
)]

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, BufReader, Read as _, Write as _};
use std::path::PathBuf;
use std::process::{Command as Process, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

use urd_git::oid::Oid;
use urd_git::stream::{
    Alias, Blob, Change, Command, Commit, CommitIsh, Data, DataRef, DateFormat, Feature,
    HashAlgorithm, Ident, Mark, Modify, Path, ReadError, Reader, RefName, Reset, Revision,
    Signature, SignatureFormat, Tag, Text, Writer,
};
use urd_git::tree::EntryKind;

/// A new directory under the system's temporary directory, removed when dropped, holding an
/// empty file `config` that stands for the user's configuration, where bare repositories are
/// made.
struct Git {
    dir: PathBuf,
}

impl Git {
    fn new() -> Option<Self> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = loop {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("urd-stream-{}-{n}", std::process::id()));
            match fs::create_dir(&dir) {
                Ok(()) => break dir,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => panic!("{}: {error}", dir.display()),
            }
        };
        fs::write(dir.join("config"), b"").unwrap();
        let git = Self { dir };
        match git.command("none").arg("--version").output() {
            Ok(output) => {
                assert!(output.status.success(), "git --version: {output:?}");
                Some(git)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                assert!(
                    std::env::var_os("CI").is_none(),
                    "git is not installed, and CI is set: the streams must be shown to git"
                );
                eprintln!("git is not installed: the streams were not shown to git");
                None
            }
            Err(error) => panic!("git: {error}"),
        }
    }

    /// Git in the directory, on the repository `repo`, with nothing from the machine.
    fn command(&self, repo: &str) -> Process {
        let mut git = Process::new("git");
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
            .env("GIT_DIR", self.dir.join(repo))
            .current_dir(&self.dir)
            // On Windows, git refuses paths with control bytes, quotes or backslashes, which
            // its file system can't hold; on Windows and macOS, `git init` finds a file system
            // that ignores case, and git then takes two names that differ by case for one.
            // Both hold even in a repository with no files: these are bare, and the paths
            // are tested the same on every system.
            .args([
                "-c",
                "core.protectNTFS=false",
                "-c",
                "core.ignoreCase=false",
            ]);
        git
    }

    /// A new bare repository.
    fn init(&self, repo: &str) {
        let output = self
            .command(repo)
            .args(["init", "-q", "--bare", repo])
            .output()
            .unwrap();
        assert!(output.status.success(), "git init: {output:?}");
    }

    /// Runs git on `repo` with `stdin` as its input, and gives what it says.
    fn run(&self, repo: &str, args: &[&str], stdin: &[u8]) -> Output {
        // The input goes through a file: git may write before it has read it all.
        let input = self.dir.join("stdin");
        fs::write(&input, stdin).unwrap();
        self.command(repo)
            .args(args)
            .stdin(Stdio::from(File::open(&input).unwrap()))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .unwrap()
    }

    /// As [`run`](Self::run), checking that git succeeds; gives its output.
    fn ok(&self, repo: &str, args: &[&str], stdin: &[u8]) -> Vec<u8> {
        let output = self.run(repo, args, stdin);
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    /// A new repository made by `git fast-import` from `stream`.
    fn import(&self, repo: &str, stream: &[u8]) {
        self.init(repo);
        self.ok(repo, &["fast-import", "--quiet"], stream);
    }

    /// Whether `git fast-import` takes `stream`, into a new repository.
    fn takes(&self, repo: &str, stream: &[u8]) -> bool {
        self.init(repo);
        self.run(repo, &["fast-import", "--quiet"], stream)
            .status
            .success()
    }

    /// Every reference of `repo` and the id it holds.
    fn refs(&self, repo: &str) -> BTreeMap<String, String> {
        let out = self.ok(
            repo,
            &["for-each-ref", "--format=%(refname) %(objectname)"],
            b"",
        );
        String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|line| {
                let (name, id) = line.split_once(' ').unwrap();
                (name.to_owned(), id.to_owned())
            })
            .collect()
    }
}

impl Drop for Git {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Item {
    Command(Command),
    Data(Vec<u8>, bool),
}

fn data_error(error: io::Error) -> ReadError {
    *error.into_inner().unwrap().downcast::<ReadError>().unwrap()
}

fn read(stream: &[u8]) -> Vec<Item> {
    let mut reader = Reader::new(BufReader::new(stream));
    let mut items = Vec::new();
    let mut next = || -> Result<bool, ReadError> {
        let Some(command) = reader.next_command()? else {
            return Ok(false);
        };
        items.push(Item::Command(command));
        if let Some(mut data) = reader.data() {
            let mut bytes = Vec::new();
            data.read_to_end(&mut bytes).map_err(data_error)?;
            items.push(Item::Data(bytes, data.finish()?));
        }
        Ok(true)
    };
    loop {
        match next() {
            Ok(true) => {}
            Ok(false) => break,
            Err(error) => panic!("{error}"),
        }
    }
    items
}

fn write(items: &[Item]) -> Vec<u8> {
    let mut writer = Writer::new(Vec::new());
    for item in items {
        match item {
            Item::Command(command) => writer.command(command).unwrap(),
            Item::Data(bytes, line_feed) => {
                writer.data(bytes.len() as u64, &mut &bytes[..]).unwrap();
                if *line_feed {
                    writer.line_feed().unwrap();
                }
            }
        }
    }
    writer.finish().unwrap()
}

/// Numbers from a seed: splitmix64.
struct Draw(u64);

impl Draw {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        usize::try_from(self.next() % n as u64).unwrap()
    }

    fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
}

/// A path as the stream takes it, quoted and escaped in octal for every byte but plain
/// letters, written here by hand rather than by the writer under test.
fn quoted(path: &[u8]) -> String {
    let mut out = String::from("\"");
    for &byte in path {
        if byte.is_ascii_alphanumeric() || b" ./_-".contains(&byte) {
            out.push(char::from(byte));
        } else {
            write!(out, "\\{byte:03o}").unwrap();
        }
    }
    out.push('"');
    out
}

/// The paths of the histories: spaces, quotes, tabs, backslashes, bytes above 127, and
/// directories. No path is both a file and a directory.
const PATHS: [&[u8]; 12] = [
    b"a",
    b"b c",
    b"d/e",
    b"d/f g",
    b"\"q\"",
    b"t\tab",
    b"uni\xc3\xa9",
    b"back\\slash",
    b"x/y/z",
    b"lnk",
    b"sp ace/in dir/f",
    b"ctl\x01\x7f",
];

/// The people of the histories: with a name, an empty name and no name.
const PEOPLE: [&str; 4] = [
    "A U Thor <a@example.com>",
    "\u{c9}lodie <e@example.com>",
    " <empty@example.com>",
    "<none@example.com>",
];

/// A random history as a stream for `git fast-import`, with merges, several roots,
/// executable files, links, gitlinks, removals, renames, copies, annotated and light tags,
/// a signed tag and a signed commit, notes, and messages in another encoding.
#[expect(clippy::too_many_lines, reason = "one history, step by step")]
fn history(seed: u64) -> Vec<u8> {
    let mut draw = Draw(seed);
    let mut out = Vec::new();
    let mut mark = 0u64;
    let branches = ["refs/heads/main", "refs/heads/topic", "refs/heads/other"];
    // Per branch: its last commit's mark, and its files: path, mode, contents.
    let mut tips: [Option<u64>; 3] = [None; 3];
    let mut files: [BTreeMap<&[u8], (&str, String)>; 3] = Default::default();
    let mut commits = Vec::new();
    let mut time = 1_600_000_000u64;
    let count = 12 + draw.below(12);
    for i in 0..count {
        let b = draw.below(3);
        // Blobs first, some marked here and named by mark, others given inline.
        let mut changes = String::new();
        for _ in 0..=draw.below(4) {
            let path = *draw.pick(&PATHS);
            let existing: Vec<&[u8]> = files[b].keys().copied().collect();
            match draw.below(10) {
                0 if !existing.is_empty() => {
                    let gone = *draw.pick(&existing);
                    files[b].remove(gone);
                    writeln!(changes, "D {}", quoted(gone)).unwrap();
                }
                1 if !existing.is_empty() => {
                    let source = *draw.pick(&existing);
                    if source != path {
                        let entry = files[b].remove(source).unwrap();
                        files[b].insert(path, entry);
                        writeln!(changes, "R {} {}", quoted(source), quoted(path)).unwrap();
                    }
                }
                2 if !existing.is_empty() => {
                    let source = *draw.pick(&existing);
                    if source != path {
                        let entry = files[b][source].clone();
                        files[b].insert(path, entry);
                        writeln!(changes, "C {} {}", quoted(source), quoted(path)).unwrap();
                    }
                }
                3 => {
                    let id = format!("{:016x}{:016x}{:08x}", draw.next(), draw.next(), i);
                    files[b].insert(path, ("160000", id.clone()));
                    writeln!(changes, "M 160000 {id} {}", quoted(path)).unwrap();
                }
                n => {
                    let mode = *draw.pick(&["100644", "100644", "100755", "120000"]);
                    let contents = format!("{} {}\n", seed, draw.below(5));
                    files[b].insert(path, (mode, contents.clone()));
                    if n % 2 == 0 {
                        mark += 1;
                        write!(
                            out,
                            "blob\nmark :{mark}\ndata {}\n{contents}\n",
                            contents.len()
                        )
                        .unwrap();
                        writeln!(changes, "M {mode} :{mark} {}", quoted(path)).unwrap();
                    } else {
                        write!(
                            changes,
                            "M {mode} inline {}\ndata {}\n{contents}",
                            quoted(path),
                            contents.len()
                        )
                        .unwrap();
                    }
                }
            }
        }
        if draw.one_in(8) {
            // Every file removed, then some given again.
            files[b].clear();
            changes.push_str("deleteall\n");
            files[b].insert(b"a", ("100644", "again\n".to_owned()));
            changes.push_str("M 100644 inline a\ndata 6\nagain\n");
        }
        mark += 1;
        time += 1 + draw.below(100_000) as u64;
        let zone = draw.pick(&["+0000", "-0500", "+0530", "+1400", "-1200"]);
        if tips[b].is_none() {
            writeln!(out, "reset {}", branches[b]).unwrap();
        }
        writeln!(out, "commit {}\nmark :{mark}", branches[b]).unwrap();
        if draw.one_in(3) {
            writeln!(out, "author {} {} {zone}", draw.pick(&PEOPLE), time - 50).unwrap();
        }
        writeln!(out, "committer {} {time} {zone}", draw.pick(&PEOPLE)).unwrap();
        if draw.one_in(6) {
            let signature = "-----BEGIN PGP SIGNATURE-----\n\nc2ln\n-----END PGP SIGNATURE-----";
            write!(
                out,
                "gpgsig sha1 openpgp\ndata {}\n{signature}\n",
                signature.len()
            )
            .unwrap();
        }
        let message: Vec<u8> = if draw.one_in(5) {
            out.extend_from_slice(b"encoding ISO-8859-1\n");
            b"caf\xe9\n".to_vec()
        } else {
            draw.pick(&[
                &b"subject\n"[..],
                b"no line feed",
                b"two\n\nparagraphs\n",
                b"",
            ])
            .to_vec()
        };
        writeln!(out, "data {}", message.len()).unwrap();
        out.extend_from_slice(&message);
        if let Some(tip) = tips[b] {
            write!(out, "\nfrom :{tip}").unwrap();
        }
        out.push(b'\n');
        let others: Vec<u64> = (0..3).filter(|&o| o != b).filter_map(|o| tips[o]).collect();
        if !others.is_empty() && tips[b].is_some() && draw.one_in(3) {
            writeln!(out, "merge :{}", draw.pick(&others)).unwrap();
        }
        out.extend_from_slice(changes.as_bytes());
        out.push(b'\n');
        tips[b] = Some(mark);
        commits.push(mark);

        if draw.one_in(4) {
            writeln!(out, "reset refs/tags/light{i}\nfrom :{mark}\n").unwrap();
        }
        if draw.one_in(4) {
            let signed = if draw.one_in(2) {
                "-----BEGIN PGP SIGNATURE-----\n\nc2ln\n-----END PGP SIGNATURE-----\n"
            } else {
                ""
            };
            let message = format!("release {i}\n{signed}");
            let tagged = mark;
            mark += 1;
            write!(
                out,
                "tag v{i}\nmark :{mark}\nfrom :{tagged}\ntagger {} {time} {zone}\ndata {}\n\
                 {message}\n",
                draw.pick(&PEOPLE),
                message.len()
            )
            .unwrap();
            if draw.one_in(2) {
                // A tag of that tag.
                write!(
                    out,
                    "tag outer{i}\nfrom :{mark}\ntagger {} {time} {zone}\ndata 6\nouter\n\n",
                    draw.pick(&PEOPLE),
                )
                .unwrap();
            }
        }
    }
    // Notes on some of the commits, given inline and by mark.
    let mut notes = String::new();
    for &commit in commits.iter().step_by(3) {
        writeln!(notes, "N inline :{commit}\ndata 5\nnote\n").unwrap();
    }
    mark += 1;
    write!(
        out,
        "blob\nmark :{mark}\ndata 4\nnote\ncommit refs/notes/commits\n\
         committer N <n@example.com> {time} +0000\ndata 0\nN :{mark} :{}\n{notes}\n",
        commits[0]
    )
    .unwrap();
    out
}

/// What `git fast-export` writes of `repo`: every reference, the original ids, signatures and
/// encodings kept as they are, tags marked (without which git stops at a tag of a tag), and
/// `options`.
fn export(git: &Git, repo: &str, options: &[&str]) -> Vec<u8> {
    let mut args = vec![
        "fast-export",
        "--all",
        "--show-original-ids",
        "--signed-tags=verbatim",
        "--signed-commits=verbatim",
        "--reencode=no",
        "--mark-tags",
    ];
    args.extend(options);
    git.ok(repo, &args, b"")
}

/// The references of a repository, and the ids they hold.
type Refs = BTreeMap<String, String>;

/// What a stream holds, among what the round trip must keep.
fn seen(items: &[Item]) -> Vec<&'static str> {
    let mut seen = Vec::new();
    for item in items {
        let Item::Command(command) = item else {
            continue;
        };
        let what: &[&'static str] = match command {
            Command::Commit(commit) => {
                let mut what = vec![];
                if !commit.merges.is_empty() {
                    what.push("merge");
                }
                if commit.from.is_none() {
                    what.push("root");
                }
                if !commit.signatures.is_empty() {
                    what.push("signature");
                }
                if commit.encoding.is_some() {
                    what.push("encoding");
                }
                if commit
                    .author
                    .as_ref()
                    .is_some_and(|a| a.name() == Some(b""))
                {
                    what.push("empty name");
                }
                seen.extend(what);
                &[]
            }
            Command::Change(Change::Modify(modify)) => match modify.mode() {
                EntryKind::Executable => &["executable"],
                EntryKind::Symlink => &["link"],
                EntryKind::Gitlink => &["gitlink"],
                _ => &[],
            },
            Command::Change(Change::Delete(_)) => &["delete"],
            Command::Change(Change::Rename { .. }) => &["rename"],
            Command::Change(Change::Copy { .. }) => &["copy"],
            Command::Change(Change::DeleteAll) => &["deleteall"],
            Command::Tag(tag)
                if tag
                    .message
                    .bytes
                    .ends_with(b"-----END PGP SIGNATURE-----\n") =>
            {
                &["signed tag"]
            }
            Command::Tag(_) => &["tag"],
            // Git writes a tag of a tag after a reset of its name to the null id.
            Command::Reset(Reset {
                from: Some(CommitIsh::Id(id)),
                ..
            }) if id.is_null() => &["tag of a tag"],
            Command::Reset(reset) if reset.branch.as_bytes().starts_with(b"refs/tags/") => {
                &["light tag"]
            }
            _ => &[],
        };
        seen.extend(what);
    }
    seen
}

/// The round trip of `repo`: its stream exported with `options`, read and written here,
/// then imported by git into a new repository, beside git's own stream imported into
/// another. Gives the references of both, and what the stream held.
fn round_trip(git: &Git, repo: &str, options: &[&str]) -> (Refs, Refs, Vec<&'static str>) {
    let stream = export(git, repo, options);
    let items = read(&stream);
    let seen = seen(&items);
    let written = write(&items);
    assert_eq!(read(&written), items, "the writer's stream read back");
    let ours = format!("{repo}-ours");
    let theirs = format!("{repo}-theirs");
    git.import(&ours, &written);
    git.import(&theirs, &stream);
    (git.refs(&ours), git.refs(&theirs), seen)
}

#[test]
fn a_round_trip_through_the_reader_and_the_writer_keeps_every_id() {
    let Some(git) = Git::new() else { return };
    let mut all_seen = std::collections::BTreeSet::new();
    for seed in 0..6 {
        let repo = format!("h{seed}.git");
        git.import(&repo, &history(seed));
        let original = git.refs(&repo);
        assert!(original.len() > 3, "{original:?}");
        for options in [&[][..], &["-M", "-C"], &["--full-tree"]] {
            let (ours, theirs, seen) = round_trip(&git, &repo, options);
            assert_eq!(ours, theirs, "seed {seed}, {options:?}");
            // Git's own round trip changes a tag of a tag: it writes the inner tag again under
            // the outer tag's name, and makes another inner object of it. Nothing else.
            let changed: Vec<(&String, &String, Option<&String>)> = original
                .iter()
                .filter(|(name, id)| ours.get(*name) != Some(id))
                .filter(|(name, _)| !name.starts_with("refs/tags/outer"))
                .map(|(name, id)| (name, id, ours.get(name)))
                .collect();
            assert!(changed.is_empty(), "seed {seed}, {options:?}: {changed:?}");
            assert_eq!(ours.len(), original.len());
            all_seen.extend(seen);
        }
    }
    // The histories hold all that the round trip must keep.
    let expected = [
        "merge",
        "root",
        "signature",
        "encoding",
        "empty name",
        "executable",
        "link",
        "gitlink",
        "delete",
        "rename",
        "copy",
        "deleteall",
        "signed tag",
        "tag",
        "light tag",
        "tag of a tag",
    ];
    let missing: Vec<&&str> = expected.iter().filter(|w| !all_seen.contains(*w)).collect();
    assert!(missing.is_empty(), "never in the streams: {missing:?}");
}

#[test]
fn the_round_trip_changes_only_what_git_s_own_changes() {
    let Some(git) = Git::new() else { return };
    let repo = "odd.git";
    git.import(repo, &history(99));
    let hash = |kind: &str, bytes: &[u8]| {
        let out = git.ok(
            repo,
            &["hash-object", "-w", "--literally", "-t", kind, "--stdin"],
            bytes,
        );
        String::from_utf8(out).unwrap().trim().to_owned()
    };
    let refs = git.refs(repo);
    let main = &refs["refs/heads/main"];
    let tree = String::from_utf8(git.ok(repo, &["rev-parse", &format!("{main}^{{tree}}")], b""))
        .unwrap()
        .trim()
        .to_owned();
    let person = "A U Thor <a@example.com> 1700000000 +0100";
    // What git's own round trip does not keep: a commit with no message, with an unknown
    // header, with a NUL in its message, and the merge of a signed tag, whose `mergetag`
    // header the stream has no command for.
    let tag = hash(
        "tag",
        format!("object {main}\ntype commit\ntag t\ntagger {person}\n\nt\n").as_bytes(),
    );
    let no_message = hash(
        "commit",
        format!("tree {tree}\nparent {main}\nauthor {person}\ncommitter {person}\n").as_bytes(),
    );
    let unknown = hash(
        "commit",
        format!("tree {tree}\nparent {no_message}\nauthor {person}\ncommitter {person}\nx-header v\n\nm\n")
            .as_bytes(),
    );
    let nul = hash(
        "commit",
        format!(
            "tree {tree}\nparent {unknown}\nauthor {person}\ncommitter {person}\n\nnul\0here\n"
        )
        .as_bytes(),
    );
    let merge = hash(
        "commit",
        format!(
            "tree {tree}\nparent {nul}\nparent {main}\nauthor {person}\ncommitter {person}\n\
             mergetag object {main}\n type commit\n tag t\n tagger {person}\n \n t\n\nmerge\n"
        )
        .as_bytes(),
    );
    git.ok(
        repo,
        &["update-ref", "--stdin"],
        format!("update refs/heads/odd {merge}\nupdate refs/tags/t {tag}\n").as_bytes(),
    );
    let original = git.refs(repo);
    for options in [&[][..], &["-M", "-C"], &["--full-tree"]] {
        let (ours, theirs, _) = round_trip(&git, repo, options);
        assert_eq!(ours, theirs, "{options:?}");
        // Only the odd branch differs from the original, besides the tags of tags.
        let changed: Vec<&String> = original
            .iter()
            .filter(|(name, id)| ours.get(*name) != Some(id))
            .filter(|(name, _)| !name.starts_with("refs/tags/outer"))
            .map(|(name, _)| name)
            .collect();
        assert_eq!(changed, ["refs/heads/odd"], "{options:?}");
    }
}

/// A stream with every command and part the writer writes, and git must read as meant: the
/// paths it holds, the people, the notes, an alias used later.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one stream, then what git made of it"
)]
fn git_reads_what_the_writer_writes_as_it_was_meant() {
    let Some(git) = Git::new() else { return };
    let mark = |n| Mark::new(n).unwrap();
    let text = |t: &[u8]| Text::new(t).unwrap();
    let person = |name: Option<&[u8]>, email: &[u8]| {
        Ident::new(name, email, b"1700000000 +0130", DateFormat::Raw).unwrap()
    };
    // Every byte but NUL and `/` in some path, and spaces where an unquoted path would end.
    let mut paths: Vec<Vec<u8>> = (1u8..=255)
        .filter(|&b| b != b'/')
        .collect::<Vec<u8>>()
        .chunks(16)
        .map(|chunk| [b"p", chunk].concat())
        .collect();
    paths.extend([
        b"a b".to_vec(),
        b"dir/sub dir/f".to_vec(),
        b" lead".to_vec(),
        b"trail ".to_vec(),
        b"\"quoted\"".to_vec(),
        b"#hash".to_vec(),
    ]);
    let mut items = vec![
        Item::Command(Command::Feature(Feature::new(b"done", None).unwrap())),
        Item::Command(Command::Option(text(b"git quiet"))),
        Item::Command(Command::Blob(Blob {
            mark: Some(mark(1)),
            original_oid: Some(text(b"anything at all")),
        })),
        Item::Data(b"contents\n".to_vec(), true),
    ];
    let commit = |branch: &str, mark_n: u64, message: &[u8], from: Option<CommitIsh>| Commit {
        branch: RefName::new(branch).unwrap(),
        mark: Some(mark(mark_n)),
        original_oid: None,
        author: Some(person(None, b"no-name@x")),
        committer: person(Some(b""), b"empty-name@x"),
        signatures: vec![],
        encoding: None,
        message: Data {
            bytes: message.to_vec(),
            line_feed: false,
        },
        from,
        merges: vec![],
    };
    items.push(Item::Command(Command::Commit(Box::new(Commit {
        signatures: vec![Signature {
            algorithm: HashAlgorithm::Sha1,
            format: Some(SignatureFormat::OpenPgp),
            data: Data {
                bytes: b"-----BEGIN PGP SIGNATURE-----\n\nc2ln\n-----END PGP SIGNATURE-----"
                    .to_vec(),
                line_feed: true,
            },
        }],
        encoding: Some(text(b"ISO-8859-1")),
        ..commit("refs/heads/main", 2, b"caf\xe9", None)
    }))));
    for (i, path) in paths.iter().enumerate() {
        let path = Path::new(path.clone()).unwrap();
        let (mode, data) = match i % 3 {
            0 => (EntryKind::File, DataRef::Mark(mark(1))),
            1 => (EntryKind::Executable, DataRef::Inline),
            _ => (EntryKind::Symlink, DataRef::Inline),
        };
        items.push(Item::Command(Command::Change(Change::Modify(
            Modify::new(mode, data, path).unwrap(),
        ))));
        if data == DataRef::Inline {
            items.push(Item::Data(format!("inline {i}").into_bytes(), i % 2 == 0));
        }
    }
    items.extend([
        Item::Command(Command::Alias(Alias {
            mark: mark(3),
            to: CommitIsh::Mark(mark(2)),
        })),
        Item::Command(Command::Commit(Box::new(commit(
            "refs/heads/main",
            4,
            b"second\n",
            Some(CommitIsh::Mark(mark(3))),
        )))),
        Item::Command(Command::Change(Change::Rename {
            source: Path::new(b"a b".to_vec()).unwrap(),
            destination: Path::new(b"renamed \"x\"".to_vec()).unwrap(),
        })),
        Item::Command(Command::Change(Change::Copy {
            source: Path::new(b"dir/sub dir".to_vec()).unwrap(),
            destination: Path::new(b"copy of\tdir".to_vec()).unwrap(),
        })),
        Item::Command(Command::Change(Change::Delete(
            Path::new(b" lead".to_vec()).unwrap(),
        ))),
        Item::Command(Command::Checkpoint),
        Item::Command(Command::Progress(text(b"half way"))),
        Item::Command(Command::Commit(Box::new(commit(
            "refs/notes/commits",
            5,
            b"notes",
            None,
        )))),
        Item::Command(Command::Change(Change::Note {
            data: DataRef::Inline,
            commit: CommitIsh::Mark(mark(2)),
        })),
        Item::Data(b"a note".to_vec(), false),
        Item::Command(Command::Change(Change::Note {
            data: DataRef::Mark(mark(1)),
            commit: CommitIsh::Revision(Revision::new("refs/heads/main").unwrap()),
        })),
        Item::Command(Command::Tag(Box::new(Tag {
            name: RefName::new("v1").unwrap(),
            mark: None,
            from: CommitIsh::Mark(mark(4)),
            original_oid: Some(text(b"x")),
            tagger: None,
            message: Data {
                bytes: b"no tagger".to_vec(),
                line_feed: true,
            },
        }))),
        Item::Command(Command::Reset(Reset {
            branch: RefName::new("refs/tags/light").unwrap(),
            from: Some(CommitIsh::Mark(mark(2))),
        })),
        Item::Command(Command::Done),
    ]);
    let stream = write(&items);
    git.import("w.git", &stream);

    // The first commit holds every path, as given.
    let listed = git.ok(
        "w.git",
        &["ls-tree", "-r", "-z", "--name-only", "refs/tags/light"],
        b"",
    );
    let mut found: Vec<&[u8]> = listed
        .split(|&b| b == 0)
        .filter(|p| !p.is_empty())
        .collect();
    found.sort_unstable();
    let mut expected: Vec<&[u8]> = paths.iter().map(Vec::as_slice).collect();
    expected.sort_unstable();
    assert_eq!(found, expected);
    // The second has the renamed, copied and removed paths, and comes from the first by
    // the alias.
    let listed = git.ok(
        "w.git",
        &["ls-tree", "-r", "-z", "--name-only", "main"],
        b"",
    );
    let found: Vec<&[u8]> = listed.split(|&b| b == 0).collect();
    assert!(found.contains(&&b"renamed \"x\""[..]));
    assert!(found.contains(&&b"copy of\tdir/f"[..]));
    assert!(found.contains(&&b"dir/sub dir/f"[..]));
    assert!(!found.contains(&&b" lead"[..]) && !found.contains(&&b"a b"[..]));
    let parent = git.ok("w.git", &["rev-parse", "main^", "refs/tags/light"], b"");
    let parent = String::from_utf8(parent).unwrap();
    let ids: Vec<&str> = parent.lines().collect();
    assert_eq!(ids[0], ids[1]);
    // The people, the signature, the encoding and the message, as written.
    let first = git.ok("w.git", &["cat-file", "commit", "refs/tags/light"], b"");
    let first = String::from_utf8_lossy(&first);
    assert!(
        first.contains("\nauthor  <no-name@x> 1700000000 +0130\n"),
        "{first}"
    );
    assert!(first.contains("\ncommitter  <empty-name@x> 1700000000 +0130\n"));
    assert!(first.contains("\nencoding ISO-8859-1\ngpgsig -----BEGIN PGP SIGNATURE-----\n \n c2ln\n -----END PGP SIGNATURE-----\n\ncaf"));
    // The notes, by mark and by name.
    let notes = git.ok("w.git", &["notes", "list"], b"");
    assert_eq!(String::from_utf8(notes).unwrap().lines().count(), 2);
    let tag = git.ok("w.git", &["cat-file", "tag", "v1"], b"");
    assert!(
        String::from_utf8(tag)
            .unwrap()
            .ends_with("tag v1\n\nno tagger")
    );
}

#[test]
fn names_of_references_are_those_git_takes() {
    let Some(git) = Git::new() else { return };
    let names = [
        "main",
        "refs/heads/main",
        "a/b.c",
        "a.b/c",
        "\u{e9}",
        "a@b",
        "a}b",
        "@x",
        "a./b",
        "",
        "@",
        "a..b",
        "a/.b",
        ".a",
        "a/",
        "/a",
        "a//b",
        "a.lock",
        "a.lock/b",
        "a.",
        "a@{b",
        "a b",
        "a~b",
        "a^b",
        "a:b",
        "a\\b",
        "a*b",
        "a?b",
        "a[b",
        "a\x7fb",
        "a\tb",
        "x/@",
        "lock",
        ".lock",
        "a/b.lock.c",
        "a{b",
        "a-",
        "HEAD",
        "@{",
        "a..",
        "a\u{a0}b",
    ];
    let mut wrong = Vec::new();
    for name in names {
        let output = git.run("none", &["check-ref-format", "--allow-onelevel", name], b"");
        if output.status.success() != RefName::new(name).is_ok() {
            wrong.push(format!("{name:?}: git {}", output.status.success()));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn dates_are_those_git_takes() {
    let Some(git) = Git::new() else { return };
    let dates: [&str; 18] = [
        "0 +0000",
        "1700000000 +0100",
        "1 +1400",
        "1 -1400",
        "1 +1401",
        "1 +051800",
        "1 +00001400",
        "1 -0",
        "1 0000",
        "x +0000",
        "1 +00a0",
        "1",
        "1 ",
        "1 +",
        "1 +0000 ",
        "-1 +0000",
        "- +0000",
        "4294967295 +0000",
    ];
    let mut wrong = Vec::new();
    for (format, check) in [
        ("raw", DateFormat::Raw),
        ("raw-permissive", DateFormat::RawPermissive),
    ] {
        for (i, date) in dates.iter().enumerate() {
            let stream = format!(
                "feature date-format={format}\ncommit refs/heads/a\ncommitter C <c> {date}\ndata 0\n"
            );
            let took = git.takes(&format!("d-{format}-{i}.git"), stream.as_bytes());
            if took != check.check(date.as_bytes()).is_ok() {
                wrong.push(format!("{format} {date:?}: git {took}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn git_refuses_a_comment_before_a_feature_as_the_reader_does() {
    let Some(git) = Git::new() else { return };
    let stream = b"# a comment\nfeature done\ndone\n";
    assert!(!git.takes("c.git", stream));
    let mut reader = Reader::new(&stream[..]);
    assert!(reader.next_command().is_err());
}

#[test]
fn an_id_of_any_case_is_one_id() {
    // A full id read in upper case is the same id, written in lower case: git reads both.
    let Some(git) = Git::new() else { return };
    git.import("u.git", &history(7));
    let refs = git.refs("u.git");
    let main = refs["refs/heads/main"].to_ascii_uppercase();
    let stream = format!("reset refs/heads/copy\nfrom {main}\n");
    let items = read(stream.as_bytes());
    let id: Oid = main.parse().unwrap();
    assert_eq!(
        items,
        [Item::Command(Command::Reset(Reset {
            branch: RefName::new("refs/heads/copy").unwrap(),
            from: Some(CommitIsh::Id(id)),
        }))]
    );
    let written = write(&items);
    assert!(
        String::from_utf8(written.clone())
            .unwrap()
            .contains(&refs["refs/heads/main"])
    );
    git.ok("u.git", &["fast-import", "--quiet"], &written);
    assert_eq!(
        git.refs("u.git")["refs/heads/copy"],
        refs["refs/heads/main"]
    );
}
