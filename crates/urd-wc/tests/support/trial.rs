//! The trial: a working copy on one simulated machine with one-second times (and, for one
//! seed in four, no executable bit), whose system tells its boot and its files' ids or not,
//! and whose command takes the file system's clock or not, on a system that syncs a whole
//! file system or not, with times of two seconds for odd seeds then ([`Setup`]), under a
//! person who edits it, an operating system that writes back what she wrote, a command that
//! asks for its status, and a seeded nemesis.
//!
//! - The *user* edits files from the seed, in bursts with pauses between: creates,
//!   overwrites (with the same length), truncates, renames, removes, makes links, flips the
//!   executable bit, writes several files of one length at once, renames one of those over
//!   another, turns a directory into a file and back, empties a directory, writes or removes
//!   ignore files of both names (`.urdignore`, `.gitignore`), and git's exclusions and her
//!   global file, which name files and directories, include again and anchor; and she makes a
//!   repository in a directory (Urd's, git's as a directory or as a file) and unmakes it. She
//!   often edits the same file again and again.
//! - The *system* stands for the operating system: every 5 to 20 seconds it syncs every
//!   file and directory, so each change is on the disk within some thirty seconds. Nothing
//!   else syncs the user's files.
//! - The *command* runs whenever the machine starts, before she edits anything, then at
//!   times from the seed, half of them right after an edit: it loads the cache, asks for
//!   the status and saves the cache, with no sync. Most times it asks the user to wait
//!   meanwhile; sometimes it commits, and the base becomes what the disk holds, the head; and
//!   sometimes it asks for the status against an older commit, which records nothing of
//!   that base in the cache.
//! - The *nemesis* cuts the power in both crash modes, at times from the seed or right
//!   after the user's next overwrite, restarts the process, makes the disk fail for a
//!   while, and flips bytes of the cache file.
//!
//! On a machine whose command follows git's rules, the command reads git's exclusions and
//! the global file before each status, and gives their patterns to it.
//!
//! The invariants, checked by the machine as it goes:
//! - every status that completes while no edit is in flight equals the truth, which the
//!   trial computes by reading every file of the simulated disk itself, in one piece of
//!   blocking work: its changes, and as its problems the repositories that nothing leaves
//!   out;
//! - a status never fails while the disk is healthy;
//! - the cache loads as the last one saved, or one whose save was under way or failed, or
//!   as an empty one only if none was saved yet or a byte of it was flipped since; after a
//!   power cut since the last save, as any one ever saved, or an empty one, as a save syncs
//!   nothing;
//! - at the end, with everything settled, a status reads no file but the ignore files; on a
//!   system that can't tell its boot, it trusts none.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::sync::Notify;

use urd_env::sim::{CrashMode, DiskFaults, Sim, SimBuilder, SimEnv, SimError, SimRng, Trace};
use urd_env::{EntryKind, Env, File, Fs, OpenOptions};
use urd_types::path::RepoPath;
use urd_wc::ignore::Patterns;
use urd_wc::{
    Bug, ExcludeNothing, FileState, GitRules, MemBase, Options, ProblemKind, StatCache, Status,
};

use super::{epoch, oracle};

/// The name of the simulated machine.
const HOST: &str = "machine";
/// The working copy.
const ROOT: &str = "/wc";
/// Its administrative directory, and the cache in it.
const ADMIN: &str = ".urd";
const CACHE: &str = "/wc/.urd/cache";

/// How long the nemesis acts, in simulated time.
pub(crate) const CHAOS: Duration = Duration::from_hours(1);

/// The paths the user edits: files, links, and paths that are a directory at times.
const PATHS: [&str; 16] = [
    "f1", "f2", "g~", "c", "x", "l1", "a/f1", "a/f2", "a/g~", "a/l2", "a/b/f1", "a/b/f3", "c/f1",
    "c/f2", "tmp/f1", "tmp/f2",
];
/// Where the user writes several files at once: `gen` only so, as a generator does.
const DIRS: [&str; 5] = ["", "a", "a/b", "tmp", "gen"];
const GEN: usize = 4;
/// The paths that are a file at times and a directory at others.
const SWAPS: [&str; 3] = ["c", "x", "a/b"];
/// The directories the user empties.
const EMPTIED: [&str; 4] = ["a", "a/b", "tmp", "gen"];
/// Where the user writes ignore files, of which names, and what they hold: lines that the
/// comparison of the tests reads (see [`oracle::Rules`]).
const IGNORED: [&str; 2] = ["", "a"];
const IGNORE_NAMES: [&str; 2] = [".urdignore", ".gitignore"];
const IGNORE_TEXTS: [&str; 9] = [
    "",
    "f2\n",
    "l1\n",
    "f1\nl1\n",
    "# f2\nf2\n",
    "!f2\n",
    "n\n",
    "!f1\nc/\n",
    "/f2\n!l1\n",
];
/// Git's exclusions and the user's global file, and what they hold.
const OUTSIDE: [&str; 2] = ["/wc/.git/info/exclude", "/home/global"];
const OUTSIDE_TEXTS: [&str; 8] = [
    "", "f2\n", "/f1\n", "!f2\n", "a/f2\n", "n/\n", "f1\nl1\n", "!f1\n",
];
/// Where the user makes a repository, and how many kinds she makes: Urd's, git's as a
/// directory, and git's as a file.
const NESTS: [&str; 4] = ["n", "c", "a/b", "tmp"];
const NEST_KINDS: usize = 3;
/// The targets of the user's links: files, directories, and nothing.
const TARGETS: [&str; 6] = ["f1", "a", "a/b", "../f2", "b", "nowhere"];
/// The lengths of what the user writes: several cross a sector.
const LENS: [usize; 6] = [0, 5, 100, 511, 700, 1100];

/// What the user leaves out: backup files, and directories named `tmp`.
fn filter(path: &RepoPath, is_dir: bool) -> bool {
    path.name().ends_with('~') || (is_dir && path.name() == "tmp")
}

const fn ms(millis: u64) -> Duration {
    Duration::from_millis(millis)
}

/// The disk when nothing is wrong: an operation takes 10 to 100 µs, a sync 1 to 5 ms.
fn healthy() -> DiskFaults {
    DiskFaults {
        min_latency: Duration::from_micros(10),
        max_latency: Duration::from_micros(100),
        min_sync_latency: ms(1),
        max_sync_latency: ms(5),
        ..DiskFaults::default()
    }
}

/// Where the trial is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Phase {
    /// The nemesis acts, and everyone works.
    #[default]
    Chaos,
    /// The user stopped; the command waits for everything to settle, then checks.
    Finishing,
    /// The last check is done.
    Checked,
}

/// What the trial knows, outside the simulated disk.
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent facts of the trial, each a flag"
)]
struct Log {
    user: SimRng,
    command: SimRng,
    system: SimRng,
    bug: Bug,
    setup: Setup,
    /// The base the statuses compare with: the last commit, the head.
    base: MemBase,
    /// The commits before it, the oldest first.
    history: Vec<MemBase>,
    /// An edit is in flight.
    editing: bool,
    /// The command asked the user to wait.
    quiet: bool,
    /// Edits made, and who waits for the next one.
    edits: u64,
    edited: Arc<Notify>,
    /// Overwrites done, for the nemesis.
    overwrites: u64,
    /// The path the user last edited, and where she last wrote several files at once.
    last: usize,
    generated: usize,
    /// The cache last saved.
    saved: Option<StatCache>,
    /// Caches whose save began since, and may have reached the disk.
    attempts: Vec<StatCache>,
    /// Every cache whose save began, since the start.
    ever: Vec<StatCache>,
    /// The power was cut since the last save that completed: the file may be any cache
    /// saved before, or none.
    cut_since_save: bool,
    /// A byte of the cache file was flipped since the last save.
    flipped: bool,
    /// How many times the disk broke, and how many times it healed: it has faults while
    /// they differ.
    breaks: u64,
    heals: u64,
    phase: Phase,
    statuses: u64,
    checked: u64,
    read: u64,
    trusted: u64,
    /// Directories found level with the base again.
    level: u64,
    crashes: u64,
    flips: u64,
    commits: u64,
    /// Statuses against an older commit.
    others: u64,
    /// Statuses checked while a repository was in the working copy, not left out.
    nested: u64,
    violations: Vec<String>,
}

type Shared = Arc<Mutex<Log>>;

fn lock(log: &Shared) -> MutexGuard<'_, Log> {
    log.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What a trial did.
pub(crate) struct Outcome {
    pub(crate) trace: Trace,
    /// What broke the invariants, in order.
    pub(crate) violations: Vec<String>,
    pub(crate) statuses: u64,
    /// Statuses compared with the truth.
    pub(crate) checked: u64,
    pub(crate) read: u64,
    pub(crate) trusted: u64,
    pub(crate) level: u64,
    pub(crate) crashes: u64,
    pub(crate) flips: u64,
    pub(crate) commits: u64,
    pub(crate) others: u64,
    /// Statuses checked while a repository was in the working copy, not left out.
    pub(crate) nested: u64,
    pub(crate) simulated: Duration,
}

/// What the machine's system tells, whether the command takes the file system's clock, and
/// whether it follows git's rules.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Setup {
    /// Its boot.
    pub(crate) boots: bool,
    /// The ids of its files.
    pub(crate) ids: bool,
    /// The clock of the file system, and the sync of a whole one.
    pub(crate) clock: Clock,
    /// Git's rules.
    pub(crate) git: bool,
}

/// Whether the command's statuses take the file system's clock from a clock file, and
/// whether the system syncs a whole file system.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Clock {
    /// No clock file: files wait to settle.
    None,
    /// A clock file, on a system that syncs a whole file system, as Linux.
    Synced,
    /// A clock file, on a system that can't sync a whole file system, as macOS and Windows.
    Unsynced,
}

impl Setup {
    /// Both, as Linux, macOS and Windows do, and no clock file, nor git's rules.
    pub(crate) const DEFAULT: Self = Self {
        boots: true,
        ids: true,
        clock: Clock::None,
        git: false,
    };

    /// Both, with a clock file, on a system that syncs a whole file system: what the command
    /// line does on Linux.
    pub(crate) const CLOCKED: Self = Self {
        clock: Clock::Synced,
        ..Self::DEFAULT
    };

    /// The default, in a git checkout.
    pub(crate) const GIT: Self = Self {
        git: true,
        ..Self::DEFAULT
    };

    /// Every setup, the default first. Without a boot nothing is trusted, so the clock is
    /// tried only with one; git's rules are tried with and without ids.
    pub(crate) const ALL: [Self; 9] = [
        Self::DEFAULT,
        Self {
            boots: false,
            ..Self::DEFAULT
        },
        Self {
            ids: false,
            ..Self::DEFAULT
        },
        Self {
            boots: false,
            ids: false,
            ..Self::DEFAULT
        },
        Self::CLOCKED,
        Self {
            ids: false,
            ..Self::CLOCKED
        },
        Self {
            clock: Clock::Unsynced,
            ..Self::DEFAULT
        },
        Self::GIT,
        Self {
            ids: false,
            git: true,
            ..Self::CLOCKED
        },
    ];

    /// The step of the times of its disk, for `seed`: a second, or, with a clock file, two
    /// for odd seeds, as FAT keeps.
    fn grain(self, seed: u64) -> Duration {
        if self.clock != Clock::None && seed % 2 == 1 {
            Duration::from_secs(2)
        } else {
            Duration::from_secs(1)
        }
    }
}

/// The clock file of the command, in the administrative directory.
const CLOCK: &str = "/wc/.urd/clock";

/// Runs the trial for `seed`, on a machine of `setup`, with `bug` switched on.
pub(crate) fn trial(seed: u64, setup: Setup, bug: Bug) -> Result<Outcome, SimError> {
    let mut sim = SimBuilder::new(seed)
        .epoch(epoch())
        .mtime_granularity(setup.grain(seed))
        .executable_bit(seed % 4 != 3)
        .boot_ids(setup.boots)
        .file_ids(setup.ids)
        .sync_fs(setup.clock != Clock::Unsynced)
        .tick(ms(1_000))
        .duration(Duration::from_hours(2))
        .build();
    let log: Shared = Arc::new(Mutex::new(Log {
        user: sim.rng("user"),
        command: sim.rng("command"),
        system: sim.rng("system"),
        bug,
        setup,
        base: MemBase::new(),
        history: Vec::new(),
        editing: false,
        quiet: false,
        edits: 0,
        edited: Arc::new(Notify::new()),
        overwrites: 0,
        last: 0,
        generated: 0,
        saved: None,
        attempts: Vec::new(),
        ever: Vec::new(),
        cut_since_save: false,
        flipped: false,
        heals: 0,
        breaks: 0,
        phase: Phase::Chaos,
        statuses: 0,
        checked: 0,
        read: 0,
        trusted: 0,
        level: 0,
        crashes: 0,
        flips: 0,
        commits: 0,
        others: 0,
        nested: 0,
        violations: Vec::new(),
    }));
    let shared = log.clone();
    sim.host(HOST, move |env| machine(env, shared.clone()))?;
    sim.set_disk_faults(HOST, healthy())?;

    nemesis(&mut sim, &log)?;

    {
        let mut log = lock(&log);
        log.phase = Phase::Finishing;
        log.heals = log.breaks;
    }
    sim.set_disk_faults(HOST, healthy())?;
    sim.restart(HOST)?;
    let deadline = sim.elapsed() + Duration::from_mins(30);
    while lock(&log).phase != Phase::Checked && sim.elapsed() < deadline {
        sim.step()?;
        if !sim.is_running(HOST)? {
            sim.restart(HOST)?;
        }
    }
    let mut log = lock(&log);
    if log.phase != Phase::Checked {
        log.violations
            .push("the last check never finished".to_owned());
    }
    Ok(Outcome {
        trace: sim.trace(),
        violations: std::mem::take(&mut log.violations),
        statuses: log.statuses,
        checked: log.checked,
        read: log.read,
        trusted: log.trusted,
        level: log.level,
        crashes: log.crashes,
        flips: log.flips,
        commits: log.commits,
        others: log.others,
        nested: log.nested,
        simulated: sim.elapsed(),
    })
}

/// The software of the machine: the system, the user and the command.
async fn machine(env: SimEnv, log: Shared) -> io::Result<()> {
    {
        let mut log = lock(&log);
        // The edit and the quiet of the last life, if any, ended with it.
        log.editing = false;
        log.quiet = false;
    }
    let fs = env.fs().clone();
    env.blocking(move || {
        fs.create_dir_all(&Path::new(ROOT).join(ADMIN))?;
        fs.create_dir_all(Path::new("/home"))?;
        fs.sync_dir(Path::new("/"))?;
        fs.sync_dir(Path::new(ROOT))
    })
    .await?;
    // When the machine starts again, she first asks what it holds.
    run(&env, &log, true, false, false).await;
    tokio::spawn(system(env.clone(), log.clone()));
    tokio::spawn(user(env.clone(), log.clone()));
    command(env, log).await
}

/// Every 5 to 20 seconds, syncs every file and directory.
async fn system(env: SimEnv, log: Shared) {
    loop {
        let wait = lock(&log).system.duration(ms(5_000), ms(20_000));
        tokio::time::sleep(wait).await;
        let fs = env.fs().clone();
        env.blocking(move || sync_all(&fs, Path::new("/"))).await;
    }
}

/// Syncs what it can under `dir`, `dir` included: an error skips one thing only.
fn sync_all<F: Fs>(fs: &F, dir: &Path) {
    if let Ok(entries) = fs.read_dir(dir) {
        for entry in entries {
            let path = dir.join(&entry.name);
            match entry.kind {
                EntryKind::Dir => sync_all(fs, &path),
                EntryKind::File => {
                    if let Ok(file) = fs.open(&path, &OpenOptions::read_write()) {
                        let _ = file.sync_data();
                    }
                }
                EntryKind::Symlink | EntryKind::Other => {}
            }
        }
    }
    let _ = fs.sync_dir(dir);
}

/// An edit of the user.
#[derive(Clone, Debug)]
enum Edit {
    Write {
        path: usize,
        len: usize,
        seed: u64,
    },
    /// Writes over the whole file, keeping its length.
    Overwrite {
        path: usize,
        seed: u64,
    },
    Truncate {
        path: usize,
        len: usize,
    },
    /// Renames a file or a link.
    Rename {
        from: usize,
        to: usize,
    },
    Remove {
        path: usize,
    },
    Link {
        target: usize,
        path: usize,
    },
    Executable {
        path: usize,
        on: bool,
    },
    /// Writes two files of one length in one directory, at once.
    Generate {
        dir: usize,
        len: usize,
        seed: u64,
    },
    /// Turns a directory into a file, or a file into a directory with a file.
    Swap {
        path: usize,
        seed: u64,
    },
    /// Renames `f2` over `f1` in a directory, as an editor saves a file.
    Replace {
        dir: usize,
    },
    /// Removes everything in a directory, and leaves it.
    Empty {
        dir: usize,
    },
    /// Writes an ignore file of one of the names, or removes it.
    Ignore {
        name: usize,
        dir: usize,
        text: Option<usize>,
    },
    /// Writes git's exclusions or the global file, or removes it.
    Outside {
        which: usize,
        text: Option<usize>,
    },
    /// Makes a repository of one of the kinds in a directory, with a file beside it.
    Nest {
        dir: usize,
        kind: usize,
        seed: u64,
    },
    /// Unmakes the repositories of a directory.
    Unnest {
        dir: usize,
    },
}

impl Edit {
    /// An edit from `rng`. Most of the time it is to the path she last edited, as a person
    /// saves one file again and again; `generated` is where she last wrote several files at
    /// once. She replaces a file there, or in `gen`, where only a generator writes, so that
    /// what she replaces has often had the time to settle.
    fn draw(rng: &mut SimRng, last: usize, generated: usize) -> Self {
        let path = if rng.chance(0.7) {
            last
        } else {
            rng.index(PATHS.len())
        };
        let len = LENS[rng.index(LENS.len())];
        let seed = rng.next_u64();
        match rng.below(54) {
            0..=8 => Self::Write { path, len, seed },
            9..=19 => Self::Overwrite { path, seed },
            20..=21 => Self::Truncate { path, len },
            // Half the time within one directory, over a file that may well have been
            // written at the same time, with as many bytes.
            22..=28 => Self::Rename {
                from: path,
                to: if rng.chance(0.5) {
                    let siblings: Vec<usize> = (0..PATHS.len())
                        .filter(|&other| parent(PATHS[other]) == parent(PATHS[path]))
                        .collect();
                    siblings[rng.index(siblings.len())]
                } else {
                    rng.index(PATHS.len())
                },
            },
            29..=30 => Self::Remove { path },
            31..=34 => Self::Link {
                target: rng.index(TARGETS.len()),
                path,
            },
            35..=36 => Self::Executable {
                path,
                on: rng.chance(0.5),
            },
            37..=44 => Self::Generate {
                dir: rng.index(DIRS.len()),
                len,
                seed,
            },
            45..=46 => Self::Swap {
                path: rng.index(SWAPS.len()),
                seed,
            },
            47 => {
                if rng.chance(0.3) {
                    Self::Empty {
                        dir: rng.index(EMPTIED.len()),
                    }
                } else {
                    Self::Ignore {
                        name: rng.index(IGNORE_NAMES.len()),
                        dir: rng.index(IGNORED.len()),
                        text: rng.chance(0.8).then(|| rng.index(IGNORE_TEXTS.len())),
                    }
                }
            }
            48..=49 => Self::Replace {
                dir: if rng.chance(0.5) { GEN } else { generated },
            },
            50 => Self::Nest {
                dir: rng.index(NESTS.len()),
                kind: rng.index(NEST_KINDS),
                seed,
            },
            51 => Self::Unnest {
                dir: rng.index(NESTS.len()),
            },
            _ => Self::Outside {
                which: rng.index(OUTSIDE.len()),
                text: rng.chance(0.8).then(|| rng.index(OUTSIDE_TEXTS.len())),
            },
        }
    }
}

/// The directory of `path`, `""` at the root.
fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

/// `len` bytes from `seed`.
fn bytes(seed: u64, len: usize) -> Vec<u8> {
    // Spread, so that seeds one apart give other bytes: xorshift must not start at zero.
    let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x.to_le_bytes()[0]
        })
        .collect()
}

fn at(path: &str) -> PathBuf {
    path.split('/')
        .filter(|name| !name.is_empty())
        .fold(PathBuf::from(ROOT), |out, name| out.join(name))
}

fn write<F: Fs>(fs: &F, path: &Path, data: &[u8]) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs.create_dir_all(dir)?;
    }
    let options = OpenOptions {
        truncate: true,
        ..OpenOptions::create()
    };
    fs.open(path, &options)?.write_all_at(data, 0)
}

fn remove_tree<F: Fs>(fs: &F, path: &Path) -> io::Result<()> {
    if fs.metadata(path)?.kind == EntryKind::Dir {
        for entry in fs.read_dir(path)? {
            remove_tree(fs, &path.join(&entry.name))?;
        }
        fs.remove_dir(path)
    } else {
        fs.remove_file(path)
    }
}

/// Applies `edit`, as a person would: what the system refuses is not done.
fn apply<F: Fs>(fs: &F, edit: &Edit) -> io::Result<()> {
    match *edit {
        Edit::Write { path, len, seed } => write(fs, &at(PATHS[path]), &bytes(seed, len)),
        Edit::Overwrite { path, seed } => {
            let file = fs.open(&at(PATHS[path]), &OpenOptions::read_write())?;
            let len = usize::try_from(file.len()?).unwrap_or(0);
            file.write_all_at(&bytes(seed, len), 0)
        }
        Edit::Truncate { path, len } => fs
            .open(&at(PATHS[path]), &OpenOptions::read_write())?
            .set_len(len as u64),
        Edit::Rename { from, to } => {
            let from = at(PATHS[from]);
            if fs.metadata(&from)?.kind == EntryKind::Dir {
                return Ok(());
            }
            fs.rename(&from, &at(PATHS[to]))
        }
        Edit::Remove { path } => remove_tree(fs, &at(PATHS[path])),
        // In place of a file or a link.
        Edit::Link { target, path } => {
            let path = at(PATHS[path]);
            match fs.metadata(&path).map(|found| found.kind) {
                Ok(EntryKind::Dir) => return Ok(()),
                Ok(_) => fs.remove_file(&path)?,
                Err(_) => {
                    if let Some(dir) = path.parent() {
                        fs.create_dir_all(dir)?;
                    }
                }
            }
            fs.symlink(Path::new(TARGETS[target]), &path)
        }
        Edit::Executable { path, on } => fs.set_executable(&at(PATHS[path]), on),
        Edit::Generate { dir, len, seed } => {
            let dir = at(DIRS[dir]);
            write(fs, &dir.join("f1"), &bytes(seed, len))?;
            write(fs, &dir.join("f2"), &bytes(seed.wrapping_add(1), len))
        }
        Edit::Swap { path, seed } => {
            let path = at(SWAPS[path]);
            match fs.metadata(&path).map(|found| found.kind) {
                Ok(EntryKind::Dir) => {
                    remove_tree(fs, &path)?;
                    write(fs, &path, &bytes(seed, 5))
                }
                Ok(_) => {
                    fs.remove_file(&path)?;
                    write(fs, &path.join("f1"), &bytes(seed, 5))
                }
                Err(_) => write(fs, &path.join("f2"), &bytes(seed, 100)),
            }
        }
        Edit::Replace { dir } => {
            let dir = at(DIRS[dir]);
            fs.rename(&dir.join("f2"), &dir.join("f1"))
        }
        Edit::Empty { dir } => {
            let dir = at(EMPTIED[dir]);
            for entry in fs.read_dir(&dir)? {
                remove_tree(fs, &dir.join(&entry.name))?;
            }
            Ok(())
        }
        Edit::Ignore { name, dir, text } => {
            let path = at(IGNORED[dir]).join(IGNORE_NAMES[name]);
            match text {
                Some(text) => write(fs, &path, IGNORE_TEXTS[text].as_bytes()),
                None => fs.remove_file(&path),
            }
        }
        Edit::Outside { which, text } => {
            let path = Path::new(OUTSIDE[which]);
            match text {
                Some(text) => write(fs, path, OUTSIDE_TEXTS[text].as_bytes()),
                None => fs.remove_file(path),
            }
        }
        Edit::Nest { dir, kind, seed } => {
            let dir = at(NESTS[dir]);
            write(fs, &dir.join("f1"), &bytes(seed, 5))?;
            match kind {
                0 => write(fs, &dir.join(".urd").join("config.toml"), b""),
                1 => write(
                    fs,
                    &dir.join(".git").join("HEAD"),
                    b"ref: refs/heads/main\n",
                ),
                _ => write(fs, &dir.join(".git"), b"gitdir: ../.git/worktrees/n\n"),
            }
        }
        Edit::Unnest { dir } => {
            let dir = at(NESTS[dir]);
            for name in [".urd", ".git"] {
                match remove_tree(fs, &dir.join(name)) {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    done => done?,
                }
            }
            Ok(())
        }
    }
}

/// Edits in bursts, an edit every 20 ms to 2 s, with pauses of 20 s to 200 s
/// between, during which what she wrote settles; and never while the command asked her to
/// wait.
async fn user(env: SimEnv, log: Shared) {
    loop {
        let (wait, edit) = {
            let mut log = lock(&log);
            let wait = if log.user.chance(0.1) {
                log.user.duration(ms(20_000), ms(200_000))
            } else {
                log.user.duration(ms(20), ms(2_000))
            };
            let (last, generated) = (log.last, log.generated);
            let edit = Edit::draw(&mut log.user, last, generated);
            match edit {
                Edit::Write { path, .. }
                | Edit::Overwrite { path, .. }
                | Edit::Truncate { path, .. }
                | Edit::Rename { to: path, .. }
                | Edit::Remove { path }
                | Edit::Link { path, .. }
                | Edit::Executable { path, .. } => log.last = path,
                Edit::Generate { dir, .. } => log.generated = dir,
                Edit::Swap { .. }
                | Edit::Replace { .. }
                | Edit::Empty { .. }
                | Edit::Ignore { .. }
                | Edit::Outside { .. }
                | Edit::Nest { .. }
                | Edit::Unnest { .. } => {}
            }
            (wait, edit)
        };
        tokio::time::sleep(wait).await;
        loop {
            {
                let mut log = lock(&log);
                if log.phase != Phase::Chaos {
                    return;
                }
                if !log.quiet {
                    log.editing = true;
                    break;
                }
            }
            tokio::time::sleep(ms(100)).await;
        }
        let fs = env.fs().clone();
        let overwrite = matches!(edit, Edit::Overwrite { .. });
        let done = env.blocking(move || apply(&fs, &edit)).await.is_ok();
        let mut log = lock(&log);
        log.editing = false;
        log.edits += 1;
        log.overwrites += u64::from(overwrite && done);
        log.edited.notify_waiters();
    }
}

/// Whether the disk had faults at any time since `mark`, its `(breaks, heals)` then.
fn faulty_since(log: &Log, mark: (u64, u64)) -> bool {
    mark.0 != mark.1 || log.breaks != mark.0
}

/// What the truth of the trial is: the files a status must report, and the repositories it
/// must report as problems.
type Truth = (BTreeMap<RepoPath, FileState>, BTreeSet<RepoPath>);

/// The bytes of the file at `path`, as text; `None` if there is none. To be called inside
/// one piece of blocking work.
fn read_text<F: Fs>(fs: &F, path: &Path) -> io::Result<Option<String>> {
    let file = match fs.open(path, &OpenOptions::read_only()) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut bytes = vec![0; usize::try_from(file.len()?).unwrap_or(0)];
    file.read_exact_at(&mut bytes, 0)?;
    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
}

/// The texts of git's exclusions and of the global file, the files a command that follows
/// git's rules reads before a status: empty where there is none.
fn outside_texts<F: Fs>(fs: &F) -> io::Result<Vec<String>> {
    OUTSIDE
        .iter()
        .map(|path| Ok(read_text(fs, Path::new(path))?.unwrap_or_default()))
        .collect()
}

/// The truth about the working copy, read in one piece of blocking work: what the disk
/// holds, as a status must see it against `base`, with the filter and the ignore files if
/// `filtered`, or everything but the repositories in it; with git's rules if `git`. `None`
/// if the disk failed.
async fn truth(env: &SimEnv, base: &MemBase, filtered: bool, git: bool) -> Option<Truth> {
    let (fs, base) = (env.fs().clone(), base.clone());
    env.blocking(move || {
        let mut rules = oracle::Rules {
            git,
            ..oracle::Rules::default()
        };
        let filter: &dyn urd_wc::Filter = if filtered {
            rules.names.push(".urdignore".to_owned());
            if git {
                rules.names.push(".gitignore".to_owned());
                rules.outside = outside_texts(&fs).ok()?;
            }
            &filter
        } else {
            &ExcludeNothing
        };
        oracle::truth_with(&fs, Path::new(ROOT), &base, filter, ADMIN, &rules).ok()
    })
    .await
}

/// Runs the command at times from the seed, until the last check is done: half the time,
/// as a person does, within 300 ms of an edit.
async fn command(env: SimEnv, log: Shared) -> io::Result<()> {
    loop {
        let (wait, after_edit, quiet, commit, other, phase) = {
            let mut log = lock(&log);
            let after_edit = log.command.chance(0.5);
            let wait = if after_edit {
                log.command.duration(Duration::ZERO, ms(300))
            } else {
                log.command.duration(ms(1_000), ms(30_000))
            };
            let quiet = log.command.chance(0.7);
            let commit = log.command.chance(0.1);
            let other = log.command.chance(0.15);
            (wait, after_edit, quiet, commit, other, log.phase)
        };
        match phase {
            Phase::Chaos => {}
            Phase::Finishing => return finish(&env, &log).await,
            Phase::Checked => return Ok(()),
        }
        if after_edit {
            // The next edit, if it comes within half a minute.
            let edited = Arc::clone(&lock(&log).edited);
            let _ = tokio::time::timeout(ms(30_000), edited.notified()).await;
        }
        tokio::time::sleep(wait).await;
        if quiet {
            lock(&log).quiet = true;
            while lock(&log).editing {
                tokio::time::sleep(ms(10)).await;
            }
        }
        run(&env, &log, quiet, commit, other).await;
        lock(&log).quiet = false;
    }
}

/// Loads the cache, and checks what it found.
async fn load(env: &SimEnv, log: &Shared) -> Option<StatCache> {
    let bug = lock(log).bug;
    let cache = StatCache::load_with_bug(env, Path::new(CACHE), bug)
        .await
        .ok()?;
    let mut log = lock(log);
    let known = log.saved.as_ref() == Some(&cache)
        || log.attempts.contains(&cache)
        || log.cut_since_save && log.ever.contains(&cache);
    let empty_allowed = log.saved.is_none() || log.flipped || log.cut_since_save;
    if !(known || cache.is_empty() && empty_allowed) {
        let what = format!(
            "status {}: the cache loaded with {} entries is none that was saved",
            log.statuses,
            cache.len()
        );
        log.violations.push(what);
    }
    Some(cache)
}

/// Saves the cache.
async fn save(env: &SimEnv, log: &Shared, cache: StatCache) {
    {
        let mut log = lock(log);
        log.attempts.push(cache.clone());
        if !log.ever.contains(&cache) {
            log.ever.push(cache.clone());
        }
    }
    if cache.save(env, Path::new(CACHE)).await.is_ok() {
        let mut log = lock(log);
        log.saved = Some(cache);
        log.attempts.clear();
        log.flipped = false;
        log.cut_since_save = false;
    }
}

/// The options of the command's status on a machine of `setup`, with `bug`: with git's
/// rules, git's exclusions and the global file read once before it, as a command does.
/// `None` if they could not be read, which is a violation on a disk healthy since `mark`.
async fn options_of(
    env: &SimEnv,
    log: &Shared,
    setup: Setup,
    bug: Bug,
    mark: (u64, u64),
) -> Option<Options> {
    let options = Options::default().with_bug(bug);
    let options = match setup.clock {
        Clock::None => options,
        Clock::Synced | Clock::Unsynced => options.with_clock_file(Path::new(CLOCK)),
    };
    if !setup.git {
        return Some(options);
    }
    let fs = env.fs().clone();
    let Ok(texts) = env.blocking(move || outside_texts(&fs)).await else {
        let mut log = lock(log);
        if !faulty_since(&log, mark) {
            let what = format!(
                "status {}: git's files failed on a healthy disk",
                log.statuses
            );
            log.violations.push(what);
        }
        return None;
    };
    let rules = texts.iter().fold(GitRules::new(), |rules, text| {
        rules.with_patterns(Patterns::parse(text))
    });
    Some(options.with_git_rules(rules))
}

/// Asks for a status, with the cache, and checks it against the truth if no edit could
/// be in flight. Returns it, if it completed and was checked.
async fn status_checked(
    env: &SimEnv,
    log: &Shared,
    cache: &mut StatCache,
    quiet: bool,
    other: Option<usize>,
) -> Option<Status> {
    let (base, bug, edits, mark, setup) = {
        let mut log = lock(log);
        log.statuses += 1;
        let base = match other {
            Some(back) => log.history[log.history.len() - 1 - back].clone(),
            None => log.base.clone(),
        };
        (base, log.bug, log.edits, (log.breaks, log.heals), log.setup)
    };
    let options = options_of(env, log, setup, bug, mark).await?;
    // Only the head is recorded.
    let options = if other.is_none() {
        options.against_head()
    } else {
        options
    };
    let found = urd_wc::status(env, Path::new(ROOT), &base, &filter, cache, &options).await;
    let status = match found {
        Ok(status) => status,
        Err(error) => {
            let mut log = lock(log);
            if !faulty_since(&log, mark) {
                let what = format!("status {}: failed on a healthy disk: {error}", log.statuses);
                log.violations.push(what);
            }
            return None;
        }
    };
    {
        let mut log = lock(log);
        log.read += status.stats.read;
        log.trusted += status.stats.trusted;
        log.level += status.stats.level;
    }
    if !quiet || lock(log).edits != edits {
        return None;
    }
    let (truth, nested) = truth(env, &base, true, setup.git).await?;
    // The base's files below a repository are not looked at: not reported removed.
    let mut expected = oracle::changes(&base, &truth);
    expected.retain(|change| {
        let path = change.path().as_str();
        !nested.iter().any(|dir| {
            path.strip_prefix(dir.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
        })
    });
    let problems: BTreeSet<RepoPath> = status
        .problems
        .iter()
        .filter(|problem| problem.kind == ProblemKind::NestedRepository)
        .filter_map(urd_wc::Problem::path)
        .collect();
    let mut log = lock(log);
    log.checked += 1;
    log.nested += u64::from(!nested.is_empty());
    if status.changes != expected || problems != nested || status.problems.len() != nested.len() {
        let wrong: Vec<String> = status
            .changes
            .iter()
            .filter(|change| !expected.contains(change))
            .map(|change| format!("{change:?}"))
            .collect();
        let missed: Vec<String> = expected
            .iter()
            .filter(|change| !status.changes.contains(change))
            .map(|change| format!("{change:?}"))
            .collect();
        // When, as the trace counts time: from the start of the simulation.
        let at = env.now().duration_since(epoch()).unwrap_or_default();
        let what = format!(
            "status {} at {at:?}, against {}: wrong {wrong:?}, missed {missed:?}, problems \
             {:?}, repositories {nested:?}",
            log.statuses,
            other.map_or_else(|| "the head".to_owned(), |back| format!("{back} back")),
            status.problems
        );
        log.violations.push(what);
    }
    Some(status)
}

/// One run of the command.
async fn run(env: &SimEnv, log: &Shared, quiet: bool, commit: bool, other: bool) {
    let Some(mut cache) = load(env, log).await else {
        return;
    };
    // An older commit, how far back.
    let other = {
        let mut log = lock(log);
        let commits = log.history.len();
        let other = (other && commits > 0).then(|| log.command.index(commits));
        log.others += u64::from(other.is_some());
        other
    };
    let checked = status_checked(env, log, &mut cache, quiet, other).await;
    if checked.is_some() && commit && other.is_none() {
        // The base becomes everything the disk holds, ignored files included, but the
        // repositories in it.
        let (base, git) = {
            let log = lock(log);
            (log.base.clone(), log.setup.git)
        };
        if let Some((all, _)) = truth(env, &base, false, git).await
            && let Ok(base) = MemBase::from_files(all)
        {
            let mut log = lock(log);
            let before = std::mem::replace(&mut log.base, base);
            log.history.push(before);
            log.commits += 1;
        }
    }
    save(env, log, cache).await;
}

/// The end: once everything has settled, a status that is right, then one that reads
/// nothing but the ignore files, or, on a system that can't tell its boot, trusts nothing.
async fn finish(env: &SimEnv, log: &Shared) -> io::Result<()> {
    lock(log).quiet = true;
    while lock(log).editing {
        tokio::time::sleep(ms(10)).await;
    }
    tokio::time::sleep(Options::DEFAULT_SETTLE + Duration::from_secs(30)).await;
    let Some(mut cache) = load(env, log).await else {
        return Err(io::Error::other("the last load failed"));
    };
    if status_checked(env, log, &mut cache, true, None)
        .await
        .is_none()
    {
        lock(log)
            .violations
            .push("the last status but one failed".to_owned());
    }
    save(env, log, cache.clone()).await;
    let boots = lock(log).setup.boots;
    match status_checked(env, log, &mut cache, true, None).await {
        // Nothing but the ignore files, which are read at every status.
        Some(status) if boots && status.stats.read == status.stats.ignore_files => {}
        Some(status) if !boots && status.stats.trusted == 0 => {}
        Some(status) => {
            let what = format!(
                "the last status read {} files, {} of them ignore files, and trusted {}",
                status.stats.read, status.stats.ignore_files, status.stats.trusted
            );
            lock(log).violations.push(what);
        }
        None => lock(log)
            .violations
            .push("the last status failed".to_owned()),
    }
    lock(log).phase = Phase::Checked;
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Undo {
    Restart,
    HealDisk,
}

/// Cuts the power of the machine, if it runs, in a crash mode from `rng`.
fn cut(sim: &mut Sim<'_>, log: &Shared, rng: &mut SimRng) -> Result<(), SimError> {
    let crash_mode = if rng.chance(0.5) {
        CrashMode::AnySubset
    } else {
        CrashMode::Prefix
    };
    let faults = DiskFaults {
        crash_mode,
        ..sim.disk_faults(HOST)?
    };
    sim.set_disk_faults(HOST, faults)?;
    if sim.is_running(HOST)? {
        sim.crash(HOST)?;
        let mut log = lock(log);
        log.crashes += 1;
        log.cut_since_save = true;
    }
    Ok(())
}

/// Acts for [`CHAOS`], from the seed.
fn nemesis(sim: &mut Sim<'_>, log: &Shared) -> Result<(), SimError> {
    let mut rng = sim.rng("nemesis");
    let mut undo: Vec<(Duration, Undo)> = Vec::new();
    // The overwrites the user had made when the nemesis chose to cut the power after the
    // next one.
    let mut armed: Option<u64> = None;
    let end = sim.elapsed() + CHAOS;
    let mut next = sim.elapsed() + rng.duration(ms(5_000), ms(60_000));
    while sim.elapsed() < end {
        sim.step()?;
        let now = sim.elapsed();

        // An overwrite since the nemesis armed: the power is cut before the system can
        // write it back.
        if let Some(seen) = armed
            && lock(log).overwrites > seen
        {
            armed = None;
            cut(sim, log, &mut rng)?;
        }

        // A machine that is down, crashed or stopped by a disk error, comes back.
        let scheduled = undo.iter().any(|&(_, action)| action == Undo::Restart);
        if !scheduled && !sim.is_running(HOST)? {
            undo.push((now + rng.duration(ms(1_000), ms(10_000)), Undo::Restart));
        }
        let mut i = 0;
        while i < undo.len() {
            if undo[i].0 <= now {
                let (_, action) = undo.remove(i);
                match action {
                    Undo::Restart => sim.restart(HOST)?,
                    Undo::HealDisk => {
                        sim.set_disk_faults(HOST, healthy())?;
                        let mut log = lock(log);
                        log.heals = log.breaks;
                    }
                }
            } else {
                i += 1;
            }
        }

        if now < next {
            continue;
        }
        next = now + rng.duration(ms(5_000), ms(60_000));
        match rng.below(16) {
            // The power is cut.
            0..=4 => cut(sim, log, &mut rng)?,
            // The process restarts.
            5..=7 => {
                if sim.is_running(HOST)? {
                    sim.restart(HOST)?;
                }
            }
            // The disk fails some of its operations, for a while.
            8..=11 => {
                let faults = DiskFaults {
                    read_error: 0.02,
                    write_error: 0.05,
                    sync_error: 0.1,
                    ..healthy()
                };
                sim.set_disk_faults(HOST, faults)?;
                lock(log).breaks += 1;
                undo.retain(|&(_, action)| action != Undo::HealDisk);
                undo.push((now + rng.duration(ms(1_000), ms(10_000)), Undo::HealDisk));
            }
            // A byte of the cache file flips.
            12..=13 => {
                let flipped = sim.corrupt(HOST, Path::new(CACHE))?;
                let mut log = lock(log);
                log.flipped |= flipped.is_some();
                log.flips += u64::from(flipped.is_some());
            }
            // The power will be cut right after the user's next overwrite.
            _ => {
                if armed.is_none() {
                    armed = Some(lock(log).overwrites);
                }
            }
        }
    }
    Ok(())
}
