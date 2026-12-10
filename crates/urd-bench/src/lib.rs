//! A bench of urd against git: the same repositories made for both, the same commands timed
//! on both, as processes, on the same machine in the same run.
//!
//! Urd is meant for large projects in which many agents run many short commands, so what a
//! command costs is part of what it is. Absolute times move from one machine to another;
//! the ratio to git, measured in the same run on the same data, moves much less. So every
//! budget here is a ratio to git's same command.
//!
//! ```text
//! cargo build --release -p urd-cli -p urd-bench
//! target/release/urd-bench [SCENARIO]... [--files N] [--history N] [--runs N] [--warmup N]
//!                          [--json] [--urd PATH] [--git PATH] [--dir PATH] [--sizes MB,...]
//! ```
//!
//! # What it does
//!
//! 1. **The data, made once** in `--dir` (by default `bench/` in the target directory of
//!    the build): a git repository and an urd repository with the same `--files` files and
//!    a line of `--history` changesets, the last of which changes ten files (see [`data`]).
//!    It is made again only for another shape, and copied for each run, so that a run may
//!    change it.
//! 2. **The answers, checked**: each scenario runs the command of each tool and checks that
//!    both answer the same thing (the same entries of a log, the same files in a patch, the
//!    same bytes, the same status) at every run, warm-up runs included. Answers that differ
//!    stop the bench: a bench that times a wrong answer is worse than none.
//! 3. **The times**: after `--warmup` runs of each, `--runs` runs of each, the two tools
//!    taking turns; the median, the fastest and the slowest, and on Linux the processor
//!    time in user space and in the system, from the counts the system keeps of the
//!    children a process waited for.
//! 4. **A table** (or with `--json` one JSON document): per scenario, git's median and
//!    urd's, the ratio, the budget and whether urd keeps it.
//!
//! Both tools run as they are installed: `git` on the path, and the `urd` built beside
//! this program (the same build, the same profile), or the one `--urd` names. Each is cut
//! off from the user's configuration: git sees no configuration of the system or of the
//! user and none of its variables, urd sees none of its own; both run in the C locale, in
//! UTC. What they write is read through a pipe and kept only to be checked.
//!
//! # The scenarios
//!
//! | Scenario | Git | Urd | Budget |
//! |---|---|---|---|
//! | `start` | `git --version` | `urd --version` | none |
//! | `open` | `git log -1` | `urd log --limit 1` | none: the fixed cost of an open |
//! | `log` | `git log -10` | `urd log --limit 10` | 2x git, 10 ms, writes nothing |
//! | `show` | `git show HEAD` | `urd show @` | 2x git, 10 ms, writes nothing |
//! | `cat` | `git cat-file -p HEAD:PATH` | `urd cat @:PATH` | 2x git, 10 ms, writes nothing |
//! | `ls` | `git ls-tree HEAD` | `urd ls @` | 2x git, 10 ms, writes nothing |
//! | `status` | `git status` | `urd status` | 2x git, writes nothing |
//! | `diff` | `git diff` | `urd diff` | 2x git, writes nothing |
//! | `status-dirty` | `git status` | `urd status` | 2x git, writes the clock at most: ten files written just before |
//! | `status-fresh` | `git status` | `urd status` | none, but writes the clock at most after its first run: every file written just before |
//! | `parallel` | 8 `git status` at once | 8 `urd status` at once | none |
//! | `parallel-commit` | | `urd commit` started right after 8 `urd status` at once, in a copy of the data, against the same commit alone | none: how long it waited, against the lock's wait |
//! | `settle-costs` | | `sync -f`, a mark of the file system's clock | none: what a sooner trust would cost |
//! | `commit` | `git commit -a`, as installed: it syncs nothing | `urd commit` | 2x git: ten files written just before |
//! | `commit-git-fsync` | `git -c core.fsync=all commit -a`: it syncs what it writes | the same runs of `urd commit` | 2x git; a row of `commit`, which makes both |
//! | `status-after-commit` | `git status` | `urd status` | 1.3x urd's next status: the first after a commit of ten files in five directories |
//! | `open-size` | | `urd log --limit 1` on larger stores (`--sizes`) | none; runs only when named |
//! | `rebuild` | | on the same stores, the index removed before each run: `urd log --limit 1` (scans every segment, writes nothing), `urd commit` with nothing to commit (scans, and writes the index again); and that commit with the index there | none, but the log writes nothing; runs only when named |
//!
//! "Writes nothing" is checked on the files of `.urd`: their lengths and times, before and
//! after the timed runs. "The clock at most" lets urd write `.urd/wc/clock` alone, which a
//! status writes before it reads files written just before.
//!
//! # In the tests
//!
//! A test runs the bench at tiny sizes, one run, to check the answers on every system; its
//! times say nothing, and nothing judges them. The bench's own times are only worth
//! something on a quiet machine: a build running beside it slows git as much as urd, but
//! not by the same ratio.
//!
//! # What it leaves to others
//!
//! It makes no claim about servers, networks or a virtual file system; it times the local
//! commands of a working copy and its repository on one disk.

pub mod data;
pub mod os;
pub mod scenarios;

use std::fmt::{self, Write as _};
use std::io;
use std::path::{Path, PathBuf};

use serde::Serialize;

pub use scenarios::{Measure, Row};

/// What a run of the bench is asked.
#[derive(Clone, Debug, PartialEq)]
pub struct Options {
    /// The scenarios, in order.
    pub scenarios: Vec<String>,
    /// The files of the data.
    pub files: usize,
    /// The changesets of the data.
    pub history: usize,
    /// The timed runs of each tool per scenario.
    pub runs: usize,
    /// The runs of each tool before the timed ones; the first checks the answers.
    pub warmup: usize,
    /// One JSON document instead of a table.
    pub json: bool,
    /// The `urd` to run.
    pub urd: PathBuf,
    /// The `git` to run.
    pub git: PathBuf,
    /// Where the data is made.
    pub dir: PathBuf,
    /// The sizes of the stores of `open-size` and `rebuild`, in MiB.
    pub sizes: Vec<u64>,
}

/// Why the bench stopped.
#[derive(Debug)]
pub enum Failure {
    /// The command line is wrong.
    Usage(String),
    /// The disk failed.
    Io {
        /// What was being done, with the path.
        what: String,
        /// What the system said.
        error: io::Error,
    },
    /// A tool failed where it must succeed.
    Tool {
        /// Its command line.
        line: String,
        /// What it said.
        why: String,
    },
    /// The library of urd failed while the data was made.
    Urd(String),
    /// The two tools answered differently.
    Answers {
        /// The scenario.
        scenario: String,
        /// What differs.
        why: String,
    },
}

impl Failure {
    /// A failure of the disk while doing `what` to `path`.
    pub fn io(what: &str, path: &Path, error: io::Error) -> Self {
        Self::Io {
            what: format!("{what} {}", path.display()),
            error,
        }
    }

    /// The exit code of the bench for it: 2 when the answers differ, 1 otherwise.
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::Answers { .. } => 2,
            _ => 1,
        }
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(why) => write!(f, "usage: {why}"),
            Self::Io { what, error } => write!(f, "can't {what}: {error}"),
            Self::Tool { line, why } => write!(f, "`{line}` failed: {why}"),
            Self::Urd(why) => write!(f, "urd failed while the data was made: {why}"),
            Self::Answers { scenario, why } => {
                write!(f, "the answers differ in {scenario}: {why}")
            }
        }
    }
}

impl std::error::Error for Failure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { error, .. } => Some(error),
            _ => None,
        }
    }
}

/// The help of the command line.
pub const USAGE: &str = "\
urd-bench [SCENARIO]... [OPTIONS]

Times the same commands of urd and git on the same repositories.

Scenarios (all but open-size and rebuild when none is named):
  start open log show cat ls status diff status-dirty status-fresh parallel
  parallel-commit settle-costs commit status-after-commit open-size rebuild

Options:
  --files N      files in the working copy (10000)
  --history N    changesets in the history, at least 2 (10000)
  --runs N       timed runs of each tool per scenario (20)
  --warmup N     runs of each tool before, the first checking the answers (3)
  --json         one JSON document instead of a table
  --urd PATH     the urd to run (the one beside this program)
  --git PATH     the git to run (git, on the path)
  --dir PATH     where the data is made (bench/ in this program's target directory)
  --sizes MB,..  the sizes of the stores of open-size and rebuild (10,100,1000)
";

/// Reads the command line `args`, without the program's name.
///
/// # Errors
///
/// [`Failure::Usage`] if it is wrong.
pub fn parse(args: &[String]) -> Result<Options, Failure> {
    let exe =
        os::current_exe().map_err(|error| Failure::io("find", Path::new("urd-bench"), error))?;
    let beside = exe.parent().map_or_else(PathBuf::new, Path::to_path_buf);
    // A test's program lives in `deps/` below the profile's directory.
    let profile = if beside.ends_with("deps") {
        beside.parent().map_or_else(PathBuf::new, Path::to_path_buf)
    } else {
        beside
    };
    let target = profile
        .parent()
        .map_or_else(PathBuf::new, Path::to_path_buf);
    let mut options = Options {
        scenarios: Vec::new(),
        files: 10_000,
        history: 10_000,
        runs: 20,
        warmup: 3,
        json: false,
        urd: profile.join(format!("urd{}", std::env::consts::EXE_SUFFIX)),
        git: PathBuf::from("git"),
        dir: target.join("bench"),
        sizes: vec![10, 100, 1000],
    };
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let mut value = |name: &str| {
            args.next()
                .cloned()
                .ok_or_else(|| Failure::Usage(format!("{name} needs a value")))
        };
        let number = |name: &str, text: String| {
            text.parse::<usize>()
                .map_err(|_| Failure::Usage(format!("{name} takes a number, not {text}")))
        };
        match arg.as_str() {
            "--files" => options.files = number(arg, value(arg)?)?,
            "--history" => options.history = number(arg, value(arg)?)?,
            "--runs" => options.runs = number(arg, value(arg)?)?,
            "--warmup" => options.warmup = number(arg, value(arg)?)?,
            "--json" => options.json = true,
            "--urd" => options.urd = PathBuf::from(value(arg)?),
            "--git" => options.git = PathBuf::from(value(arg)?),
            "--dir" => options.dir = PathBuf::from(value(arg)?),
            "--sizes" => {
                options.sizes = value(arg)?
                    .split(',')
                    .map(|size| {
                        size.parse().map_err(|_| {
                            Failure::Usage(format!("--sizes takes numbers, not {size}"))
                        })
                    })
                    .collect::<Result<_, _>>()?;
            }
            "-h" | "--help" => return Err(Failure::Usage(USAGE.to_owned())),
            name if name.starts_with('-') => {
                return Err(Failure::Usage(format!("no option {name}\n\n{USAGE}")));
            }
            name if scenarios::DEFAULT.contains(&name) || scenarios::NAMED_ONLY.contains(&name) => {
                options.scenarios.push(name.to_owned());
            }
            name => return Err(Failure::Usage(format!("no scenario {name}\n\n{USAGE}"))),
        }
    }
    if options.scenarios.is_empty() {
        options.scenarios = scenarios::DEFAULT
            .iter()
            .map(|&name| name.to_owned())
            .collect();
    }
    // The tools run in other directories than this one.
    for path in [&mut options.dir, &mut options.urd] {
        *path = os::absolute(path).map_err(|error| Failure::io("find", path, error))?;
    }
    Ok(options)
}

/// What a run of the bench measured.
#[derive(Clone, Debug, Serialize)]
pub struct Report {
    /// The files of the data.
    pub files: usize,
    /// The changesets of the data.
    pub history: usize,
    /// The timed runs of each tool per scenario.
    pub runs: usize,
    /// The runs before them.
    pub warmup: usize,
    /// What `git --version` says.
    pub git_version: String,
    /// The urd that ran.
    pub urd: String,
    /// One row per scenario, or more for a scenario of several measures.
    pub rows: Vec<Row>,
}

/// Runs the bench as `options` say.
///
/// # Errors
///
/// If the data can't be made, a tool fails, or the answers differ.
pub fn run(options: &Options) -> Result<Report, Failure> {
    if !os::exists(&options.urd) {
        return Err(Failure::Usage(format!(
            "no urd at {}: build it first (`cargo build --release -p urd-cli`), or name one \
             with --urd",
            options.urd.display()
        )));
    }
    let tools = data::Tools {
        git: options.git.clone(),
        urd: options.urd.clone(),
    };
    let shape = data::Shape {
        files: options.files,
        history: options.history,
    };
    let data = data::prepare(&options.dir, shape, &tools)?;
    let version = data::must(&tools.git(&data, &data.git, &["--version"]))?;
    let ctx = scenarios::Ctx {
        data: &data,
        tools: &tools,
        options,
    };
    let mut rows = Vec::new();
    for name in &options.scenarios {
        eprintln!("{name}");
        rows.extend(scenarios::run(&ctx, name)?);
    }
    Ok(Report {
        files: options.files,
        history: options.history,
        runs: options.runs,
        warmup: options.warmup,
        git_version: version.out_text().trim().to_owned(),
        urd: options.urd.display().to_string(),
        rows,
    })
}

impl Report {
    /// The report as a table, for a person.
    pub fn table(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "{} files, {} changesets; median of {} runs after {}; {}; {}",
            self.files, self.history, self.runs, self.warmup, self.git_version, self.urd
        );
        let _ = writeln!(
            out,
            "{:<20} {:>10} {:>10} {:>7}  {:<26} holds",
            "scenario", "git ms", "urd ms", "ratio", "budget"
        );
        for row in &self.rows {
            let git = row
                .git
                .as_ref()
                .map_or_else(String::new, |git| format!("{:.2}", git.median_ms));
            let ratio = row
                .ratio
                .map_or_else(String::new, |ratio| format!("{ratio:.2}"));
            let holds = match row.holds {
                None => "",
                Some(true) => "yes",
                Some(false) => "NO",
            };
            let _ = writeln!(
                out,
                "{:<20} {:>10} {:>10.2} {:>7}  {:<26} {}",
                row.scenario, git, row.urd.median_ms, ratio, row.budget, holds
            );
        }
        out.push('\n');
        for row in &self.rows {
            let _ = writeln!(out, "{}:", row.scenario);
            if let Some(git) = &row.git {
                let _ = writeln!(out, "  git: {}  {}", row.git_line, detail(git));
            }
            let _ = writeln!(out, "  urd: {}  {}", row.urd_line, detail(&row.urd));
            for note in &row.notes {
                let _ = writeln!(out, "  {note}");
            }
        }
        out
    }

    /// The report as one JSON document, on one line.
    ///
    /// # Errors
    ///
    /// Never in practice: every field serializes.
    pub fn json(&self) -> serde_json::Result<String> {
        serde_json::to_string(self)
    }
}

fn detail(measure: &Measure) -> String {
    let mut text = format!("min {:.2}, max {:.2} ms", measure.min_ms, measure.max_ms);
    if let Some(first) = measure.first_ms {
        let _ = write!(text, ", first {first:.2} ms");
    }
    if let (Some(user), Some(system)) = (measure.user_ms, measure.system_ms) {
        let _ = write!(text, ", cpu user {user:.1} + system {system:.1} ms");
    }
    text
}
