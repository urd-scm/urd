//! How fast the stream is read and written, against git on the same work: printed, not
//! asserted, since a machine shared with other work gives times that vary. Each comparison
//! runs git and this crate back to back, in turn, and keeps the fastest of each, with the
//! load of the machine beside it. Run them in a release build:
//!
//! ```sh
//! URD_STREAM_BENCH_REPO=/path/to/git.git \
//!   cargo test --release -p urd-git --test it -- --ignored --nocapture --test-threads 1 \
//!     stream_speed::
//! ```
//!
//! The measure of a whole repository reads the repository `URD_STREAM_BENCH_REPO` names,
//! which it never writes to, and is skipped without it. Its streams and the repositories
//! made from them go in a folder of the build's (`CARGO_TARGET_TMPDIR`), removed after.
//! `URD_STREAM_BENCH_NO_IMPORT` leaves out the imports by git, which take the longest.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "a measurement may panic on bad fixtures"
)]
#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "a measurement of real processes, on a real disk and the real clock"
)]
#![allow(
    clippy::cast_precision_loss,
    reason = "counts and sizes shown as rates"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};
use std::time::{Duration, Instant};

use urd_git::commit::Commit as GitCommit;
use urd_git::headed::Header;
use urd_git::oid::Oid;
use urd_git::stream::{Command, Reader, Writer};
use urd_git::tree;

/// How many times each side runs.
const ROUNDS: usize = 2;

/// The load of the machine, as the system gives it.
fn load() -> String {
    fs::read_to_string("/proc/loadavg").map_or_else(
        |_| "unknown".to_owned(),
        |load| {
            load.split_whitespace()
                .take(3)
                .collect::<Vec<_>>()
                .join(" ")
        },
    )
}

/// The field `name` of this process's status, in MiB, if the system tells.
fn memory(name: &str) -> Option<f64> {
    let status = fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|line| line.starts_with(name))?;
    let kib: f64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kib / 1024.0)
}

/// So many units per second, in millions.
fn millions_per_second(count: u64, time: Duration) -> f64 {
    count as f64 / 1e6 / time.as_secs_f64()
}

/// What reading a stream to its end found.
#[derive(Default)]
struct Read_ {
    commands: u64,
    data_bytes: u64,
    /// The most the reader held at once.
    held: usize,
    /// Each commit's and tag's mark and original id, in the order of the stream.
    originals: Vec<(u64, Vec<u8>)>,
}

/// Reads `input` to its end, every data read through and dropped, or written to `writer`
/// if there is one.
fn pass(input: impl BufRead, mut writer: Option<&mut Writer<impl Write>>) -> Read_ {
    let mut reader = Reader::new(input);
    let mut found = Read_::default();
    while let Some(command) = reader.next_command().unwrap() {
        found.commands += 1;
        found.held = found.held.max(reader.held());
        match &command {
            Command::Commit(commit) => {
                if let (Some(mark), Some(original)) = (commit.mark, &commit.original_oid) {
                    found
                        .originals
                        .push((mark.get(), original.as_bytes().to_vec()));
                }
            }
            Command::Tag(tag) => {
                if let (Some(mark), Some(original)) = (tag.mark, &tag.original_oid) {
                    found
                        .originals
                        .push((mark.get(), original.as_bytes().to_vec()));
                }
            }
            _ => {}
        }
        if let Some(writer) = writer.as_deref_mut() {
            writer.command(&command).unwrap();
        }
        if let Some(mut data) = reader.data() {
            match writer.as_deref_mut() {
                Some(writer) => {
                    // A count is known for every data git writes; a delimited one would be
                    // held first.
                    let count = data.count().unwrap();
                    writer.data(count, &mut data).unwrap();
                    found.data_bytes += count;
                    // Whether the line feed followed is known once the data is read.
                    if data.finish().unwrap() {
                        writer.line_feed().unwrap();
                    }
                }
                None => loop {
                    let n = data.fill_buf().unwrap().len();
                    if n == 0 {
                        data.finish().unwrap();
                        break;
                    }
                    found.data_bytes += n as u64;
                    data.consume(n);
                },
            }
        }
        found.held = found.held.max(reader.held());
    }
    found
}

#[test]
#[ignore = "a measurement: run it in a release build, see the top of the file"]
fn blobs_of_256_mib() {
    const LEN: usize = 256 << 20;
    const BLOBS: usize = 2;
    let mut stream = Vec::with_capacity(BLOBS * (LEN + 64));
    for i in 0..BLOBS {
        stream.extend(format!("blob\nmark :{}\ndata {LEN}\n", i + 1).bytes());
        // Lines of a hundred bytes, as text has.
        stream.extend((0..LEN).map(|at| if at % 100 == 99 { b'\n' } else { b'x' }));
        stream.push(b'\n');
    }
    let total = (BLOBS * LEN) as u64;
    for (name, buffer) in [("one slice", 0), ("a buffer of 64 KiB", 64 << 10)] {
        let mut best = Duration::MAX;
        let mut held = 0;
        for _ in 0..ROUNDS * 2 {
            let start = Instant::now();
            let found = if buffer == 0 {
                pass(&stream[..], None::<&mut Writer<io::Sink>>)
            } else {
                pass(
                    BufReader::with_capacity(buffer, &stream[..]),
                    None::<&mut Writer<io::Sink>>,
                )
            };
            best = best.min(start.elapsed());
            assert_eq!(found.data_bytes, total);
            held = held.max(found.held);
        }
        println!(
            "read {BLOBS} blobs of 256 MiB from {name}: {:.2} GB/s, the reader holding at most \
             {held} bytes (load {})",
            total as f64 / 1e9 / best.as_secs_f64(),
            load()
        );
    }
    let mut best = Duration::MAX;
    for _ in 0..ROUNDS * 2 {
        let start = Instant::now();
        let mut writer = Writer::new(io::sink());
        pass(
            BufReader::with_capacity(64 << 10, &stream[..]),
            Some(&mut writer),
        );
        writer.finish().unwrap();
        best = best.min(start.elapsed());
    }
    println!(
        "read and written again: {:.2} GB/s (load {})",
        total as f64 / 1e9 / best.as_secs_f64(),
        load()
    );
}

#[test]
#[ignore = "a measurement: run it in a release build, see the top of the file"]
fn small_commits() {
    const COMMITS: u64 = 100_000;
    let mut stream = Vec::new();
    for i in 0..COMMITS {
        let blob = 2 * i + 1;
        let commit = blob + 1;
        let from = if i == 0 {
            String::new()
        } else {
            format!("from :{}\n", commit - 2)
        };
        stream.extend(
            format!(
                "blob\nmark :{blob}\ndata 12\nfile {i:07}\ncommit refs/heads/main\n\
                 mark :{commit}\nauthor A U Thor <a@example.com> {} +0100\n\
                 committer C O Mitter <c@example.com> {} +0100\ndata 15\nchange {i:07}\n\
                 {from}M 100644 :{blob} dir/{}/file.txt\n\n",
                1_600_000_000 + i,
                1_600_000_000 + i,
                i % 100
            )
            .bytes(),
        );
    }
    let mut best = Duration::MAX;
    let mut commands = 0;
    for _ in 0..ROUNDS * 2 {
        let start = Instant::now();
        commands = pass(&stream[..], None::<&mut Writer<io::Sink>>).commands;
        best = best.min(start.elapsed());
    }
    assert_eq!(commands, 3 * COMMITS);
    println!(
        "read {COMMITS} small commits, {commands} commands: {:.2} million commands/s, \
         {:.0} MB/s (load {})",
        millions_per_second(commands, best),
        stream.len() as f64 / 1e6 / best.as_secs_f64(),
        load()
    );
    let mut best = Duration::MAX;
    for _ in 0..ROUNDS * 2 {
        let start = Instant::now();
        let mut writer = Writer::new(Vec::with_capacity(stream.len()));
        pass(&stream[..], Some(&mut writer));
        writer.finish().unwrap();
        best = best.min(start.elapsed());
    }
    println!(
        "read and written again: {:.2} million commands/s (load {})",
        millions_per_second(commands, best),
        load()
    );
}

/// Git on the repository `dir`, with nothing of the machine's configuration.
fn git(dir: &Path) -> Process {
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
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("LC_ALL", "C")
        .env("GIT_DIR", dir);
    git
}

/// Runs `git` with `input` as its input and `output` as its output; gives the time.
fn timed(git: &mut Process, input: Option<&Path>, output: Option<&Path>) -> Duration {
    git.stdin(input.map_or_else(Stdio::null, |path| File::open(path).unwrap().into()))
        .stdout(output.map_or_else(Stdio::null, |path| File::create(path).unwrap().into()));
    let start = Instant::now();
    let status = git.status().unwrap();
    let time = start.elapsed();
    assert!(status.success(), "{git:?}");
    time
}

/// Every reference of the repository `dir`, and the id it holds.
fn refs(dir: &Path) -> BTreeMap<String, String> {
    let out = git(dir)
        .args(["for-each-ref", "--format=%(refname) %(objectname)"])
        .output()
        .unwrap();
    assert!(out.status.success());
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|line| {
            let (name, id) = line.split_once(' ').unwrap();
            (name.to_owned(), id.to_owned())
        })
        .collect()
}

/// The marks a `git fast-import` exported, and the id of each.
fn marks(path: &Path) -> BTreeMap<u64, String> {
    fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| {
            let (mark, id) = line.split_once(' ').unwrap();
            (mark[1..].parse().unwrap(), id.to_owned())
        })
        .collect()
}

/// Whether the tree `id` of `repo`, or a tree in it, holds a mode git no longer writes,
/// which `git fast-export` writes as the mode git writes now.
fn odd_modes(repo: &Path, id: Oid) -> bool {
    let out = git(repo)
        .args(["cat-file", "tree", &id.to_string()])
        .output()
        .unwrap();
    let entries = tree::parse(&out.stdout).unwrap();
    entries.iter().any(|entry| !entry.mode().is_canonical())
        || entries
            .iter()
            .filter(|entry| entry.is_dir())
            .any(|entry| odd_modes(repo, entry.oid()))
}

/// What makes a commit of `repo` that git's own round trip changes come out otherwise.
fn cause(repo: &Path, commit: &[u8], changed: &BTreeSet<Oid>) -> &'static str {
    let Ok(commit) = GitCommit::parse(commit) else {
        return "not read as a commit";
    };
    let names: Vec<&[u8]> = commit.rest().iter().map(Header::name).collect();
    if names.contains(&&b"mergetag"[..]) {
        "a `mergetag` header, which the stream has no command for"
    } else if names
        .iter()
        .any(|n| !matches!(*n, b"encoding" | b"gpgsig" | b"gpgsig-sha256"))
    {
        "a header the stream has no command for"
    } else if commit.message().is_none() {
        "no message: written back with an empty one"
    } else if commit.message().is_some_and(|m| m.contains(&0)) {
        "a NUL in the message, which git cuts it at"
    } else if !commit.is_regular() {
        "irregular"
    } else if commit.parents().iter().any(|p| changed.contains(p)) {
        "a parent changed"
    } else if commit.tree().is_some_and(|tree| odd_modes(repo, tree)) {
        "a mode git no longer writes in its tree, written as git writes it now"
    } else {
        "other"
    }
}

#[test]
#[ignore = "a measurement: run it in a release build, see the top of the file"]
#[expect(clippy::too_many_lines, reason = "one measurement, step by step")]
fn a_whole_repository() {
    let Some(repo) = std::env::var_os("URD_STREAM_BENCH_REPO").map(PathBuf::from) else {
        eprintln!("URD_STREAM_BENCH_REPO is not set: nothing to measure");
        return;
    };
    let version = git(&repo).arg("--version").output().unwrap().stdout;
    println!("{}", String::from_utf8_lossy(&version).trim());
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("stream-speed");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let theirs = dir.join("theirs.stream");
    let ours = dir.join("ours.stream");
    let export = [
        "fast-export",
        "--all",
        "--show-original-ids",
        "--signed-tags=verbatim",
        "--signed-commits=verbatim",
        "--reencode=no",
        // Without it, git stops at a tag of a tag (git.git has `v1.0rc6`).
        "--mark-tags",
    ];

    // Git's export, then reading it, reading and writing it to a file, and, to tell the
    // writer's cost from the disk's, reading and writing it to nothing and copying the file
    // as it is; in turn.
    let mut times = [Duration::MAX; 5];
    let mut found = Read_::default();
    for _ in 0..ROUNDS {
        let time = timed(git(&repo).args(export), None, Some(&theirs));
        times[0] = times[0].min(time);
        println!("  git fast-export: {time:.2?} (load {})", load());

        let start = Instant::now();
        found = pass(
            BufReader::with_capacity(128 << 10, File::open(&theirs).unwrap()),
            None::<&mut Writer<io::Sink>>,
        );
        let time = start.elapsed();
        times[1] = times[1].min(time);
        println!("  read: {time:.2?} (load {})", load());

        let start = Instant::now();
        let mut writer = Writer::new(BufWriter::with_capacity(
            128 << 10,
            File::create(&ours).unwrap(),
        ));
        pass(
            BufReader::with_capacity(128 << 10, File::open(&theirs).unwrap()),
            Some(&mut writer),
        );
        writer.finish().unwrap().flush().unwrap();
        let time = start.elapsed();
        times[2] = times[2].min(time);
        println!("  read and written: {time:.2?} (load {})", load());

        let start = Instant::now();
        let mut writer = Writer::new(io::sink());
        pass(
            BufReader::with_capacity(128 << 10, File::open(&theirs).unwrap()),
            Some(&mut writer),
        );
        writer.finish().unwrap();
        let time = start.elapsed();
        times[3] = times[3].min(time);
        println!(
            "  read and written to nothing: {time:.2?} (load {})",
            load()
        );

        let start = Instant::now();
        let copied = dir.join("copied.stream");
        let mut copy = BufWriter::with_capacity(128 << 10, File::create(&copied).unwrap());
        io::copy(
            &mut BufReader::with_capacity(128 << 10, File::open(&theirs).unwrap()),
            &mut copy,
        )
        .unwrap();
        copy.flush().unwrap();
        drop(copy);
        let time = start.elapsed();
        fs::remove_file(&copied).unwrap();
        times[4] = times[4].min(time);
        println!("  the file copied as it is: {time:.2?} (load {})", load());
    }
    let size = fs::metadata(&theirs).unwrap().len();
    let [e, read, written, to_nothing, copied] = times;
    println!(
        "controls: read and written to nothing {to_nothing:.2?} = {:.3} E; the file copied as \
         it is {copied:.2?} = {:.3} E",
        to_nothing.as_secs_f64() / e.as_secs_f64(),
        copied.as_secs_f64() / e.as_secs_f64()
    );
    println!(
        "stream: {:.0} MB, {} commands, {:.0} MB of data; the reader held at most {} bytes",
        size as f64 / 1e6,
        found.commands,
        found.data_bytes as f64 / 1e6,
        found.held
    );
    println!(
        "E (git fast-export) {e:.2?}; read {read:.2?} = {:.3} E; read and written {written:.2?} \
         = {:.3} E, so written {:.2?} = {:.3} E",
        read.as_secs_f64() / e.as_secs_f64(),
        written.as_secs_f64() / e.as_secs_f64(),
        written.saturating_sub(read),
        written.saturating_sub(read).as_secs_f64() / e.as_secs_f64()
    );
    if let (Some(peak), Some(now)) = (memory("VmHWM:"), memory("VmRSS:")) {
        println!("this process: peak {peak:.1} MiB, now {now:.1} MiB");
    }

    if std::env::var_os("URD_STREAM_BENCH_NO_IMPORT").is_some() {
        println!("URD_STREAM_BENCH_NO_IMPORT is set: no import");
        let _ = fs::remove_dir_all(&dir);
        return;
    }

    // `git fast-import` of git's stream and of the writer's, in turn, each into a new
    // repository.
    let mut imports = [Duration::MAX; 2];
    for round in 0..ROUNDS {
        for (side, stream) in [&theirs, &ours].into_iter().enumerate() {
            let target = dir.join(format!("import-{side}-{round}.git"));
            assert!(
                git(&target)
                    .args(["init", "-q", "--bare"])
                    .arg(&target)
                    .status()
                    .unwrap()
                    .success()
            );
            let marks = dir.join(format!("marks-{side}"));
            let time = timed(
                git(&target)
                    .args(["fast-import", "--quiet"])
                    .arg(format!("--export-marks={}", marks.display())),
                Some(stream),
                None,
            );
            imports[side] = imports[side].min(time);
            let name = ["git's stream", "the writer's"][side];
            println!("  git fast-import of {name}: {time:.2?} (load {})", load());
        }
    }
    println!(
        "git fast-import: of git's stream {:.2?}, of the writer's {:.2?} = {:.3}x",
        imports[0],
        imports[1],
        imports[1].as_secs_f64() / imports[0].as_secs_f64()
    );

    // The same ids from both streams; and which of the original's git's own round trip
    // changes, and why.
    let last = ROUNDS - 1;
    let from_theirs = refs(&dir.join(format!("import-0-{last}.git")));
    let from_ours = refs(&dir.join(format!("import-1-{last}.git")));
    assert_eq!(
        from_ours, from_theirs,
        "the writer's stream made other objects"
    );
    assert_eq!(marks(&dir.join("marks-0")), marks(&dir.join("marks-1")));
    let original = refs(&repo);
    let changed_refs = original
        .iter()
        .filter(|(name, id)| from_theirs.get(*name) != Some(id))
        .count();
    let missing: Vec<&String> = original
        .keys()
        .filter(|name| !from_theirs.contains_key(*name))
        .collect();
    println!(
        "references: {} in the original, {} kept the same id by both round trips, {changed_refs} \
         changed or missing ({missing:?} missing)",
        original.len(),
        original.len() - changed_refs
    );
    let new = marks(&dir.join("marks-0"));
    let mut changed: Vec<(Oid, String)> = found
        .originals
        .iter()
        .filter_map(|(mark, original)| {
            let new = new.get(mark)?;
            (new.as_bytes() != original.as_slice()).then(|| {
                (
                    Oid::from_hex(original).unwrap(),
                    String::from_utf8_lossy(original).into_owned(),
                )
            })
        })
        .collect();
    changed.sort();
    let changed_ids: BTreeSet<Oid> = changed.iter().map(|(id, _)| *id).collect();
    let mut causes: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    let mut input = String::new();
    for (_, hex) in &changed {
        input.push_str(hex);
        input.push('\n');
    }
    let mut cat = git(&repo)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = cat.stdin.take().unwrap();
    let feeder = std::thread::spawn(move || stdin.write_all(input.as_bytes()).unwrap());
    let mut output = BufReader::new(cat.stdout.take().unwrap());
    for (_, hex) in &changed {
        let mut header = String::new();
        output.read_line(&mut header).unwrap();
        let fields: Vec<&str> = header.split_whitespace().collect();
        let size: usize = fields[2].parse().unwrap();
        let mut bytes = vec![0; size + 1];
        output.read_exact(&mut bytes).unwrap();
        bytes.pop();
        let what = if fields[1] == "commit" {
            cause(&repo, &bytes, &changed_ids)
        } else {
            "a tag of a changed object, or itself changed"
        };
        causes.entry(what).or_default().push(hex.clone());
    }
    feeder.join().unwrap();
    assert!(cat.wait().unwrap().success());
    println!(
        "objects git's own round trip changes: {} of {} commits and tags",
        changed.len(),
        found.originals.len()
    );
    for (what, ids) in &causes {
        let shown: Vec<&String> = ids.iter().take(3).collect();
        println!("  {}: {what} (as {shown:?})", ids.len());
    }
    let _ = fs::remove_dir_all(&dir);
}
