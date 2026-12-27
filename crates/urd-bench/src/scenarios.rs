//! The scenarios: for each, the same command for both tools, the check that both answer
//! the same thing, and the budget urd is held to.
//!
//! Every run is checked, not only the first: a bench that times a wrong answer is worse
//! than none. The two tools take turns, run by run, so that what disturbs the machine
//! disturbs both.

use std::collections::BTreeSet;
use std::path::Path;
use std::time::{Duration, SystemTime};

use serde::Serialize;

use crate::data::{self, CHANGED, Data, Shape, Tools, Version};
use crate::os::{self, Line, Ran};
use crate::{Failure, Options};

/// The names of the scenarios, in the order they run when none is named.
pub const DEFAULT: &[&str] = &[
    "start",
    "open",
    "log",
    "show",
    "cat",
    "ls",
    "status",
    "diff",
    "status-dirty",
    "status-fresh",
    "parallel",
    "parallel-commit",
    "settle-costs",
    "commit",
    "status-after-commit",
];

/// The scenarios that run only when named: they make large data of their own.
pub const NAMED_ONLY: &[&str] = &["open-size", "rebuild"];

/// The processes of the scenario `parallel`.
pub const PARALLEL: usize = 8;

/// What a scenario measured.
#[derive(Clone, Debug, Serialize)]
pub struct Row {
    /// The scenario.
    pub scenario: String,
    /// The command of git, as typed; empty where git has no part.
    pub git_line: String,
    /// The command of urd, as typed.
    pub urd_line: String,
    /// Git's times; `None` where git has no part.
    pub git: Option<Measure>,
    /// Urd's times.
    pub urd: Measure,
    /// Urd's median over git's.
    pub ratio: Option<f64>,
    /// The budget, in words; empty if there is none.
    pub budget: String,
    /// Whether urd keeps it; `None` if there is none.
    pub holds: Option<bool>,
    /// What else the scenario saw.
    pub notes: Vec<String>,
}

/// The times of one tool in a scenario.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Measure {
    /// The timed runs.
    pub runs: usize,
    /// The median, in milliseconds.
    pub median_ms: f64,
    /// The fastest, in milliseconds.
    pub min_ms: f64,
    /// The slowest, in milliseconds.
    pub max_ms: f64,
    /// The first run, before any other, in milliseconds: where it differs from the others.
    pub first_ms: Option<f64>,
    /// The processor time in user space, on average, in milliseconds, if the system tells.
    pub user_ms: Option<f64>,
    /// The processor time in the system, on average, in milliseconds, if the system tells.
    pub system_ms: Option<f64>,
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

impl Measure {
    fn of(times: &[Duration], cpu: Option<os::Cpu>) -> Self {
        let mut sorted = times.to_vec();
        sorted.sort();
        let runs = sorted.len();
        let median = match runs {
            0 => Duration::ZERO,
            n if n % 2 == 1 => sorted[n / 2],
            n => (sorted[n / 2 - 1] + sorted[n / 2]) / 2,
        };
        let count = u32::try_from(runs.max(1)).unwrap_or(u32::MAX);
        Self {
            runs,
            median_ms: ms(median),
            min_ms: sorted.first().copied().map_or(0.0, ms),
            max_ms: sorted.last().copied().map_or(0.0, ms),
            first_ms: None,
            user_ms: cpu.map(|cpu| ms(cpu.user / count)),
            system_ms: cpu.map(|cpu| ms(cpu.system / count)),
        }
    }
}

/// What a scenario runs on.
pub struct Ctx<'a> {
    /// The data.
    pub data: &'a Data,
    /// The tools.
    pub tools: &'a Tools,
    /// The options of the run.
    pub options: &'a Options,
}

/// The budget of a scenario.
#[derive(Clone, Copy, Debug)]
enum Budget {
    /// None: measured and reported.
    None,
    /// At most `ratio` times git's median, and at most `ms` milliseconds if given.
    Ratio { ratio: f64, ms: Option<f64> },
}

impl Budget {
    fn words(self) -> String {
        match self {
            Self::None => String::new(),
            Self::Ratio { ratio, ms: None } => format!("<= {ratio}x git"),
            Self::Ratio {
                ratio,
                ms: Some(ms),
            } => format!("<= {ratio}x git, <= {ms} ms"),
        }
    }

    fn holds(self, git: &Measure, urd: &Measure) -> Option<bool> {
        match self {
            Self::None => None,
            Self::Ratio { ratio, ms } => Some(
                urd.median_ms <= ratio * git.median_ms && ms.is_none_or(|ms| urd.median_ms <= ms),
            ),
        }
    }
}

/// A check of what both tools answered: `Err` with what differs.
type Check<'c> = &'c dyn Fn(&Ran, &Ran) -> Result<(), String>;

/// A check that a scenario keeps.
type OwnedCheck = Box<dyn Fn(&Ran, &Ran) -> Result<(), String>>;

/// Runs the scenario `name`.
///
/// # Errors
///
/// If a tool fails, the answers differ, or the disk fails.
pub fn run(ctx: &Ctx<'_>, name: &str) -> Result<Vec<Row>, Failure> {
    match name {
        "status-dirty" => status_dirty(ctx).map(one),
        "status-fresh" => status_fresh(ctx).map(one),
        "parallel" => parallel(ctx).map(one),
        "parallel-commit" => parallel_commit(ctx).map(one),
        "settle-costs" => settle_costs(ctx),
        "commit" => commit(ctx),
        "status-after-commit" => status_after_commit(ctx).map(one),
        "open-size" => open_size(ctx),
        "rebuild" => rebuild(ctx),
        _ => {
            let simple =
                simple(ctx, name).ok_or_else(|| Failure::Usage(format!("no scenario {name}")))?;
            if simple.settle {
                settle(ctx)?;
            }
            let row = compare(
                ctx,
                name,
                &simple.git,
                &simple.urd,
                &*simple.check,
                simple.budget,
                simple.writes,
            )?;
            Ok(one(row))
        }
    }
}

fn one(row: Row) -> Vec<Row> {
    vec![row]
}

/// A scenario that runs one command of each tool on the data as it is.
struct Simple {
    git: Line,
    urd: Line,
    check: OwnedCheck,
    budget: Budget,
    writes: Writes,
    /// Whether both tools bring their records of the working copy up to date first.
    settle: bool,
}

/// The scenario `name`, if it is one that runs one command of each tool.
fn simple(ctx: &Ctx<'_>, name: &str) -> Option<Simple> {
    let data = ctx.data;
    let git = |args: &[&str]| ctx.tools.git(data, &data.git, args);
    let urd = |args: &[&str]| ctx.tools.urd(data, &data.urd, args);
    let read_only = Budget::Ratio {
        ratio: 2.0,
        ms: Some(10.0),
    };
    let twice = Budget::Ratio {
        ratio: 2.0,
        ms: None,
    };
    let path = Shape::path(data.shape.quiet_file());
    let (git, urd, check, budget): (Line, Line, OwnedCheck, Budget) = match name {
        "start" => (
            git(&["--version"]),
            urd(&["--version"]),
            Box::new(|_: &Ran, _: &Ran| Ok(())),
            Budget::None,
        ),
        "open" => (
            git(&["log", "-1"]),
            urd(&["log", "--limit", "1"]),
            Box::new(|g: &Ran, u: &Ran| same_log(g, u, 1)),
            Budget::None,
        ),
        "log" => (
            git(&["log", "-10"]),
            urd(&["log", "--limit", "10"]),
            Box::new(|g: &Ran, u: &Ran| same_log(g, u, 10)),
            read_only,
        ),
        "show" => (
            git(&["show", "HEAD"]),
            urd(&["show", "@"]),
            Box::new(|g: &Ran, u: &Ran| same_patch(g, u, CHANGED)),
            read_only,
        ),
        "cat" => (
            git(&["cat-file", "-p", &format!("HEAD:{path}")]),
            urd(&["cat", &format!("@:{path}")]),
            Box::new(same_bytes),
            read_only,
        ),
        "ls" => (
            git(&["ls-tree", "HEAD"]),
            urd(&["ls", "@"]),
            Box::new(same_listing),
            read_only,
        ),
        "status" => (
            git(&["status"]),
            urd(&["status"]),
            Box::new(|g: &Ran, u: &Ran| same_status(g, u, &BTreeSet::new())),
            twice,
        ),
        "diff" => (
            git(&["diff"]),
            urd(&["diff"]),
            Box::new(|g: &Ran, u: &Ran| same_patch(g, u, 0)),
            twice,
        ),
        _ => return None,
    };
    Some(Simple {
        git,
        urd,
        check,
        budget,
        writes: if name == "start" {
            Writes::Any
        } else {
            Writes::None
        },
        settle: matches!(name, "status" | "diff"),
    })
}

/// What a scenario lets urd write in its repository.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Writes {
    /// Anything.
    Any,
    /// Nothing: the scenario notes whether a timed run wrote, and the budget fails if one
    /// did.
    None,
    /// The clock file at most, which a status writes before it reads files written just
    /// before, and on a system that can't sync a whole file system writes at every run: the
    /// scenario notes what was written, and the budget fails if anything else was, the stat
    /// cache included.
    TheClockAtMost,
}

impl Writes {
    /// Whether urd kept to this rule, having written the files `written` of its repository
    /// (`clock` is the clock file, as they are shown), and the note that says so.
    fn judge(self, written: &[String], clock: &str) -> (bool, Option<String>) {
        match self {
            Self::Any => (true, None),
            Self::None | Self::TheClockAtMost if written.is_empty() => {
                (true, Some("urd wrote nothing in .urd".to_owned()))
            }
            Self::TheClockAtMost if written.iter().all(|path| path == clock) => {
                (true, Some("urd wrote only the clock in .urd".to_owned()))
            }
            Self::None | Self::TheClockAtMost => (
                false,
                Some(format!("urd wrote in .urd: {}", written.join(", "))),
            ),
        }
    }
}

/// Runs both tools once for the answers, then the warm-up runs, then the timed runs, each
/// checked; gives the row.
fn compare(
    ctx: &Ctx<'_>,
    name: &str,
    git: &Line,
    urd: &Line,
    check: Check<'_>,
    budget: Budget,
    writes: Writes,
) -> Result<Row, Failure> {
    let (first_git, first_urd) = (data::must(git)?, data::must(urd)?);
    checked(name, check, &first_git, &first_urd)?;
    for _ in 1..ctx.options.warmup {
        checked(name, check, &data::must(git)?, &data::must(urd)?)?;
    }
    let store = ctx.data.urd.join(".urd");
    let clock = store.join("wc").join("clock");
    let before = os::looks(&store).map_err(|error| Failure::io("look at", &store, error))?;
    let (mut git_times, mut urd_times) = (Vec::new(), Vec::new());
    let (mut git_cpu, mut urd_cpu) = (Some(os::Cpu::default()), Some(os::Cpu::default()));
    for _ in 0..ctx.options.runs {
        let (g, u) = (data::must(git)?, data::must(urd)?);
        checked(name, check, &g, &u)?;
        git_times.push(g.wall);
        urd_times.push(u.wall);
        git_cpu = add_cpu(git_cpu, g.cpu);
        urd_cpu = add_cpu(urd_cpu, u.cpu);
    }
    let after = os::looks(&store).map_err(|error| Failure::io("look at", &store, error))?;
    let written: Vec<String> = after
        .iter()
        .filter(|(path, look)| before.get(*path) != Some(look))
        .map(|(path, _)| shown(path, &store))
        .chain(
            before
                .keys()
                .filter(|path| !after.contains_key(*path))
                .map(|path| shown(path, &store)),
        )
        .collect();
    let mut row = row(name, git, urd, Some(&git_times), &urd_times, budget);
    if let Some(measure) = row.git.as_mut() {
        set_cpu(measure, git_cpu, git_times.len());
    }
    set_cpu(&mut row.urd, urd_cpu, urd_times.len());
    let (kept, note) = writes.judge(&written, &shown(&clock, &store));
    row.notes.extend(note);
    if !kept {
        row.holds = row.holds.map(|_| false);
    }
    Ok(row)
}

fn shown(path: &Path, base: &Path) -> String {
    path.strip_prefix(base)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

fn add_cpu(total: Option<os::Cpu>, one: Option<os::Cpu>) -> Option<os::Cpu> {
    let (total, one) = (total?, one?);
    Some(os::Cpu {
        user: total.user + one.user,
        system: total.system + one.system,
    })
}

fn set_cpu(measure: &mut Measure, cpu: Option<os::Cpu>, runs: usize) {
    let count = u32::try_from(runs.max(1)).unwrap_or(u32::MAX);
    measure.user_ms = cpu.map(|cpu| ms(cpu.user / count));
    measure.system_ms = cpu.map(|cpu| ms(cpu.system / count));
}

fn row(
    name: &str,
    git: &Line,
    urd: &Line,
    git_times: Option<&[Duration]>,
    urd_times: &[Duration],
    budget: Budget,
) -> Row {
    let git_measure = git_times.map(|times| Measure::of(times, None));
    let urd_measure = Measure::of(urd_times, None);
    let ratio = git_measure
        .as_ref()
        .filter(|git| git.median_ms > 0.0)
        .map(|git| urd_measure.median_ms / git.median_ms);
    let holds = git_measure
        .as_ref()
        .and_then(|git| budget.holds(git, &urd_measure));
    Row {
        scenario: name.to_owned(),
        git_line: git_times.map_or_else(String::new, |_| git.shown()),
        urd_line: urd.shown(),
        git: git_measure,
        urd: urd_measure,
        ratio,
        budget: budget.words(),
        holds,
        notes: Vec::new(),
    }
}

fn checked(name: &str, check: Check<'_>, git: &Ran, urd: &Ran) -> Result<(), Failure> {
    check(git, urd).map_err(|why| Failure::Answers {
        scenario: name.to_owned(),
        why,
    })
}

/// Lines of `text` that start with `prefix`, without it.
fn lines_after<'t>(text: &'t str, prefix: &str) -> Vec<&'t str> {
    text.lines()
        .filter_map(|line| line.strip_prefix(prefix))
        .collect()
}

/// Both logs show `count` changesets, with the same messages in the same order.
fn same_log(git: &Ran, urd: &Ran, count: usize) -> Result<(), String> {
    let (g, u) = (git.out_text(), urd.out_text());
    let git_entries = lines_after(&g, "commit ").len();
    let urd_entries = lines_after(&u, "changeset ").len();
    if git_entries != count || urd_entries != count {
        return Err(format!(
            "git shows {git_entries} entries, urd {urd_entries}, not {count}"
        ));
    }
    let (git_messages, urd_messages) = (lines_after(&g, "    "), lines_after(&u, "    "));
    if git_messages != urd_messages {
        return Err(format!(
            "the messages differ: git {git_messages:?}, urd {urd_messages:?}"
        ));
    }
    Ok(())
}

/// Both patches change the same `count` files.
fn same_patch(git: &Ran, urd: &Ran, count: usize) -> Result<(), String> {
    let (g, u) = (git.out_text(), urd.out_text());
    let git_files: BTreeSet<&str> = lines_after(&g, "diff --git ").into_iter().collect();
    let urd_files: BTreeSet<&str> = lines_after(&u, "diff --git ").into_iter().collect();
    if git_files.len() != count || git_files != urd_files {
        return Err(format!(
            "the patches differ, or change other than {count} files: git {git_files:?}, urd \
             {urd_files:?}"
        ));
    }
    if count == 0 && (!git.out.is_empty() || !urd.out.is_empty()) {
        return Err("a patch of nothing is not empty".to_owned());
    }
    Ok(())
}

/// Both print the same bytes.
fn same_bytes(git: &Ran, urd: &Ran) -> Result<(), String> {
    if git.out != urd.out || git.out.is_empty() {
        return Err(format!(
            "the bytes differ: git {:?}, urd {:?}",
            git.out_text(),
            urd.out_text()
        ));
    }
    Ok(())
}

/// Both list the same names at the root.
fn same_listing(git: &Ran, urd: &Ran) -> Result<(), String> {
    let g = git.out_text();
    let u = urd.out_text();
    let git_names: Vec<&str> = g
        .lines()
        .filter_map(|line| line.split_once('\t').map(|(_, name)| name))
        .collect();
    let urd_names: Vec<&str> = u
        .lines()
        .map(|line| line.strip_suffix('/').unwrap_or(line))
        .collect();
    if git_names != urd_names || git_names.is_empty() {
        return Err(format!(
            "the listings differ: git {git_names:?}, urd {urd_names:?}"
        ));
    }
    Ok(())
}

/// Both see exactly the files `modified` as modified, and nothing else.
fn same_status(git: &Ran, urd: &Ran, modified: &BTreeSet<String>) -> Result<(), String> {
    let g = git.out_text();
    let u = urd.out_text();
    let git_modified: BTreeSet<String> = g
        .lines()
        .filter_map(|line| line.trim_start().strip_prefix("modified:"))
        .map(|path| path.trim().to_owned())
        .collect();
    let urd_modified: BTreeSet<String> = lines_after(&u, "M  ")
        .into_iter()
        // A path for a person has the system's separator: a backslash on Windows.
        .map(|path| path.replace('\\', "/"))
        .collect();
    let urd_clean = if modified.is_empty() {
        u == "no changes\n"
    } else {
        u.lines().count() == modified.len()
    };
    let git_clean = !modified.is_empty() || g.contains("nothing to commit");
    if git_modified != *modified || urd_modified != *modified || !urd_clean || !git_clean {
        return Err(format!(
            "the statuses differ from {modified:?}: git {g:?}, urd {u:?}"
        ));
    }
    Ok(())
}

/// Brings both tools' records of the working copy up to date, untimed: after a copy, every
/// file is another file to both.
fn settle(ctx: &Ctx<'_>) -> Result<(), Failure> {
    let data = ctx.data;
    data::must(&ctx.tools.git(data, &data.git, &["status"]))?;
    data::must(&ctx.tools.urd(data, &data.urd, &["status"]))?;
    Ok(())
}

/// The paths of the files a scenario changes.
fn changed_paths(shape: Shape) -> BTreeSet<String> {
    shape.changed().into_iter().map(Shape::path).collect()
}

/// Writes the files a scenario changes, at `version`, in both working copies, with `time`.
fn write_changed(data: &Data, version: Version, time: Option<SystemTime>) -> Result<(), Failure> {
    for top in [&data.git, &data.urd] {
        for index in data.shape.changed() {
            data::write_file(top, data.shape, index, version, time)?;
        }
    }
    Ok(())
}

/// A time well in the past, for files that must have settled again.
fn past() -> SystemTime {
    os::wall_clock() - Duration::from_hours(24)
}

/// `status` with 10 files written just before: urd reads them, git too. Where the system
/// syncs a whole file system, urd's first status (untimed) takes the file system's clock and
/// saves its stat cache, and the timed ones trust the ten files and write nothing; elsewhere
/// each reads them again and writes the clock, and none rewrites the stat cache.
fn status_dirty(ctx: &Ctx<'_>) -> Result<Row, Failure> {
    let data = ctx.data;
    settle(ctx)?;
    write_changed(data, Version::Edited(0), None)?;
    let modified = changed_paths(data.shape);
    let row = compare(
        ctx,
        "status-dirty",
        &ctx.tools.git(data, &data.git, &["status"]),
        &ctx.tools.urd(data, &data.urd, &["status"]),
        &|g, u| same_status(g, u, &modified),
        Budget::Ratio {
            ratio: 2.0,
            ms: None,
        },
        Writes::TheClockAtMost,
    );
    write_changed(data, Version::Head, Some(past()))?;
    settle(ctx)?;
    row
}

/// `status` with every file's time set to now: git reads every file once; so does urd where
/// the system syncs a whole file system, at its first status, which takes the file system's
/// clock and syncs once, and elsewhere at every status until they settle. No budget; the
/// timed runs, after the first, may write the clock and nothing else.
fn status_fresh(ctx: &Ctx<'_>) -> Result<Row, Failure> {
    let data = ctx.data;
    settle(ctx)?;
    touch_all(data, os::wall_clock())?;
    let git = ctx.tools.git(data, &data.git, &["status"]);
    let urd = ctx.tools.urd(data, &data.urd, &["status"]);
    let none = BTreeSet::new();
    let check = |g: &Ran, u: &Ran| same_status(g, u, &none);
    // The first run of each, right after the files were written: git reads every file then.
    let (first_git, first_urd) = (data::must(&git)?, data::must(&urd)?);
    checked("status-fresh", &check, &first_git, &first_urd)?;
    let start = os::now();
    let mut row = compare(
        ctx,
        "status-fresh",
        &git,
        &urd,
        &check,
        Budget::None,
        Writes::TheClockAtMost,
    )?;
    let took = os::since(start);
    if let Some(git) = row.git.as_mut() {
        git.first_ms = Some(ms(first_git.wall));
    }
    row.urd.first_ms = Some(ms(first_urd.wall));
    row.notes.push(format!(
        "every file written {:.0} s or less before each run",
        took.as_secs_f64() + 1.0
    ));
    touch_all(data, past())?;
    settle(ctx)?;
    Ok(row)
}

/// Sets the time of every file of both working copies to `time`.
fn touch_all(data: &Data, time: SystemTime) -> Result<(), Failure> {
    for top in [&data.git, &data.urd] {
        for index in 0..data.shape.files {
            let path = top.join(Shape::path(index));
            os::set_modified(&path, time)
                .map_err(|error| Failure::io("set the time of", &path, error))?;
        }
    }
    Ok(())
}

/// [`PARALLEL`] `status` at once in one repository, for each tool. No budget.
fn parallel(ctx: &Ctx<'_>) -> Result<Row, Failure> {
    let data = ctx.data;
    settle(ctx)?;
    let git = ctx.tools.git(data, &data.git, &["status"]);
    let urd = ctx.tools.urd(data, &data.urd, &["status"]);
    let none = BTreeSet::new();
    let (mut git_times, mut urd_times) = (Vec::new(), Vec::new());
    let runs = ctx.options.warmup.max(1) - 1 + ctx.options.runs;
    for run in 0..runs {
        let (git_ran, git_took) = together(&git)?;
        let (urd_ran, urd_took) = together(&urd)?;
        for (g, u) in git_ran.iter().zip(&urd_ran) {
            if !g.ok || !u.ok {
                return Err(Failure::Answers {
                    scenario: "parallel".to_owned(),
                    why: format!(
                        "a status failed: git {:?} {}, urd {:?} {}",
                        g.code,
                        g.err_text().trim(),
                        u.code,
                        u.err_text().trim()
                    ),
                });
            }
            checked("parallel", &|g, u| same_status(g, u, &none), g, u)?;
        }
        if run + 1 + ctx.options.runs > runs {
            git_times.push(git_took);
            urd_times.push(urd_took);
        }
    }
    let mut row = row(
        "parallel",
        &git,
        &urd,
        Some(&git_times),
        &urd_times,
        Budget::None,
    );
    row.notes
        .push(format!("{PARALLEL} at once; the time of the whole batch"));
    Ok(row)
}

/// `urd commit` of [`CHANGED`] files started right after [`PARALLEL`] `urd status` at once,
/// in a copy of urd's data, against the same commit alone: how long a command that writes
/// waits for commands that read together. Urd alone, as a git commit among statuses may
/// fail where they hold its index; no budget, but the wait is told against the lock's.
fn parallel_commit(ctx: &Ctx<'_>) -> Result<Row, Failure> {
    let data = urd_copy(ctx, "parallel-commit")?;
    let status = ctx.tools.urd(&data, &data.urd, &["status"]);
    let commit = ctx
        .tools
        .urd(&data, &data.urd, &["commit", "-m", "ten files"]);
    data::must(&status)?;
    let statuses = vec![status.clone(); PARALLEL];
    let (mut alone, mut among, mut batches) = (Vec::new(), Vec::new(), Vec::new());
    let runs = ctx.options.warmup + ctx.options.runs;
    for run in 0..runs {
        let n = u32::try_from(2 * run + 1).unwrap_or(u32::MAX);
        write_urd_changed(&data, Version::Edited(n))?;
        let one = data::must(&commit)?;
        ten_committed(&one)?;
        write_urd_changed(&data, Version::Edited(n.saturating_add(1)))?;
        let (ran, others) = os::run_among(&commit, &statuses).map_err(|error| Failure::Tool {
            line: commit.shown(),
            why: error.to_string(),
        })?;
        for (line, done) in std::iter::once((&commit, &ran)).chain(statuses.iter().zip(&others)) {
            if !done.ok {
                return Err(Failure::Tool {
                    line: line.shown(),
                    why: format!("exit {:?}: {}", done.code, done.err_text().trim()),
                });
            }
        }
        ten_committed(&ran)?;
        if run >= ctx.options.warmup {
            alone.push(one.wall);
            among.push(ran.wall);
            batches.extend(others.iter().map(|other| other.wall).max());
        }
    }
    if let Some(root) = data.urd.parent() {
        os::remove_tree(root).map_err(|error| Failure::io("remove", root, error))?;
    }
    let line = format!("{} among {PARALLEL} `{}`", commit.shown(), status.shown());
    let mut row = solo("parallel-commit", &line, &among);
    let (alone, batches) = (Measure::of(&alone, None), Measure::of(&batches, None));
    row.notes.push(format!(
        "the same commit alone: median {:.2} ms; so it waited about {:.2} ms for the \
         statuses, whose batch took {:.2} ms; a command waits {} s for the lock",
        alone.median_ms,
        row.urd.median_ms - alone.median_ms,
        batches.median_ms,
        urd_cli::repo::LOCK_WAIT.as_secs()
    ));
    Ok(row)
}

/// A copy of urd's side of the data, under the name `name` in the bench's directory, for a
/// scenario that changes its history.
fn urd_copy(ctx: &Ctx<'_>, name: &str) -> Result<Data, Failure> {
    let root = ctx
        .options
        .dir
        .join(format!("{name}-{}", ctx.data.shape.name()));
    let copy = Data {
        shape: ctx.data.shape,
        git: ctx.data.git.clone(),
        urd: root.join("urd"),
        home: root.join("home"),
    };
    os::remove_tree(&root).map_err(|error| Failure::io("remove", &root, error))?;
    os::make_dir(&root).map_err(|error| Failure::io("make", &root, error))?;
    for (from, to) in [(&ctx.data.urd, &copy.urd), (&ctx.data.home, &copy.home)] {
        os::copy_tree(from, to).map_err(|error| Failure::io("copy", from, error))?;
    }
    Ok(copy)
}

/// Writes the files a scenario changes, at `version`, in urd's working copy only.
fn write_urd_changed(data: &Data, version: Version) -> Result<(), Failure> {
    for index in data.shape.changed() {
        data::write_file(&data.urd, data.shape, index, version, None)?;
    }
    Ok(())
}

/// Checks that `urd commit` committed the [`CHANGED`] files a scenario changes.
fn ten_committed(ran: &Ran) -> Result<(), Failure> {
    let said = ran.out_text();
    if !said.contains(&format!("0 added, {CHANGED} modified, 0 removed")) {
        return Err(Failure::Answers {
            scenario: "parallel-commit".to_owned(),
            why: format!("urd committed {said:?}"),
        });
    }
    Ok(())
}

fn together(line: &Line) -> Result<(Vec<Ran>, Duration), Failure> {
    let lines = vec![line.clone(); PARALLEL];
    os::run_together(&lines).map_err(|error| Failure::Tool {
        line: line.shown(),
        why: error.to_string(),
    })
}

/// `commit` of 10 files changed just before, each run: `git commit -a` against `urd
/// commit`. Git twice: as installed, which syncs nothing, and with `core.fsync=all`, which
/// syncs what it writes, as urd does; each on files of its own, the same urd times against
/// both. Two rows.
fn commit(ctx: &Ctx<'_>) -> Result<Vec<Row>, Failure> {
    let data = ctx.data;
    settle(ctx)?;
    let git = ctx
        .tools
        .git(data, &data.git, &["commit", "-q", "-a", "-m", "ten files"]);
    let git_synced = ctx.tools.git(
        data,
        &data.git,
        &[
            "-c",
            "core.fsync=all",
            "commit",
            "-q",
            "-a",
            "-m",
            "ten files",
        ],
    );
    let git_count = ctx
        .tools
        .git(data, &data.git, &["show", "--stat", "--format=", "HEAD"]);
    let urd = ctx
        .tools
        .urd(data, &data.urd, &["commit", "-m", "ten files"]);
    let (mut git_times, mut synced_times, mut urd_times) = (Vec::new(), Vec::new(), Vec::new());
    let mut cpu = [Some(os::Cpu::default()); 3];
    let runs = ctx.options.warmup + ctx.options.runs;
    let git_files = format!("{CHANGED} files changed");
    let git_counted = |line: &Line| -> Result<(), Failure> {
        let stat = data::must(&git_count)?.out_text();
        if stat.contains(&git_files) {
            return Ok(());
        }
        Err(Failure::Answers {
            scenario: "commit".to_owned(),
            why: format!("`{}` committed {stat:?}", line.shown()),
        })
    };
    for run in 0..runs {
        let n = u32::try_from(2 * run + 1).unwrap_or(u32::MAX);
        write_changed(data, Version::Edited(n), None)?;
        let (g, u) = (data::must(&git)?, data::must(&urd)?);
        git_counted(&git)?;
        let urd_said = u.out_text();
        if !urd_said.contains(&format!("0 added, {CHANGED} modified, 0 removed")) {
            return Err(Failure::Answers {
                scenario: "commit".to_owned(),
                why: format!("urd committed {urd_said:?}"),
            });
        }
        for index in data.shape.changed() {
            data::write_file(&data.git, data.shape, index, Version::Edited(n + 1), None)?;
        }
        let s = data::must(&git_synced)?;
        git_counted(&git_synced)?;
        if run >= ctx.options.warmup {
            git_times.push(g.wall);
            synced_times.push(s.wall);
            urd_times.push(u.wall);
            for (total, ran) in cpu.iter_mut().zip([g.cpu, s.cpu, u.cpu]) {
                *total = add_cpu(*total, ran);
            }
        }
    }
    let budget = Budget::Ratio {
        ratio: 2.0,
        ms: None,
    };
    let mut rows = Vec::new();
    for (name, line, times, git_cpu, note) in [
        (
            "commit",
            &git,
            &git_times,
            cpu[0],
            "git as installed, which syncs nothing",
        ),
        (
            "commit-git-fsync",
            &git_synced,
            &synced_times,
            cpu[1],
            "git with core.fsync=all, which syncs what it writes; the same urd runs",
        ),
    ] {
        let mut row = row(name, line, &urd, Some(times), &urd_times, budget);
        if let Some(measure) = row.git.as_mut() {
            set_cpu(measure, git_cpu, times.len());
        }
        set_cpu(&mut row.urd, cpu[2], urd_times.len());
        row.notes.push(format!(
            "{CHANGED} files written just before each commit; {note}"
        ));
        rows.push(row);
    }
    Ok(rows)
}

/// The first `status` after a commit of ten files in five directories, at each run: both
/// tools commit, untimed, and their statuses are timed; urd's next status too, which its
/// first is held to: at most 1.4 times it, as the first lists the base's directories that
/// the commit changed, and no other, and writes the cache again (about 1.28 times the next,
/// measured; 1.3 was missed by noise alone). The commits stay in the data.
fn status_after_commit(ctx: &Ctx<'_>) -> Result<Row, Failure> {
    let data = ctx.data;
    settle(ctx)?;
    let message = "five directories";
    let git_commit = ctx
        .tools
        .git(data, &data.git, &["commit", "-q", "-a", "-m", message]);
    let urd_commit = ctx.tools.urd(data, &data.urd, &["commit", "-m", message]);
    let git = ctx.tools.git(data, &data.git, &["status"]);
    let urd = ctx.tools.urd(data, &data.urd, &["status"]);
    let none = BTreeSet::new();
    let check = |g: &Ran, u: &Ran| same_status(g, u, &none);
    let paired = data.shape.paired();
    let (mut git_times, mut urd_times, mut next_times) = (Vec::new(), Vec::new(), Vec::new());
    let runs = ctx.options.warmup + ctx.options.runs;
    for run in 0..runs {
        let n = u32::try_from(1000 + run).unwrap_or(u32::MAX);
        for top in [&data.git, &data.urd] {
            for &index in &paired {
                data::write_file(top, data.shape, index, Version::Edited(n), None)?;
            }
        }
        data::must(&git_commit)?;
        data::must(&urd_commit)?;
        let (g, u) = (data::must(&git)?, data::must(&urd)?);
        checked("status-after-commit", &check, &g, &u)?;
        let next = data::must(&urd)?;
        checked("status-after-commit", &check, &g, &next)?;
        if run >= ctx.options.warmup {
            git_times.push(g.wall);
            urd_times.push(u.wall);
            next_times.push(next.wall);
        }
    }
    let mut row = row(
        "status-after-commit",
        &git,
        &urd,
        Some(&git_times),
        &urd_times,
        Budget::None,
    );
    let next = Measure::of(&next_times, None);
    let ratio = row.urd.median_ms / next.median_ms.max(f64::MIN_POSITIVE);
    "<= 1.4x urd's next status".clone_into(&mut row.budget);
    row.holds = Some(ratio <= 1.4);
    row.notes.push(format!(
        "{} files committed in 5 directories just before each run; urd's next status: \
         median {:.2} ms, so {ratio:.2}x",
        paired.len(),
        next.median_ms
    ));
    Ok(row)
}

/// What a status would cost under each rule that could trust a file sooner than the
/// settled rule: one `syncfs` of the working copy's file system (`sync -f`, Linux only),
/// in three states of the disk; and a mark of the file system's clock, a small file
/// written and its time read back.
fn settle_costs(ctx: &Ctx<'_>) -> Result<Vec<Row>, Failure> {
    let data = ctx.data;
    let top = &data.urd;
    let mut rows = Vec::new();
    let wc = top.join(".urd").join("wc");
    let mark = os::clock_mark(&wc, ctx.options.runs.max(1) * 10)
        .map_err(|error| Failure::io("write in", &wc, error))?;
    let mut row = solo("clock-mark", "write a file, read its time", &[mark]);
    row.notes.push(
        "what a status pays to take the file system's clock, as git's racy check does".to_owned(),
    );
    rows.push(row);
    if !cfg!(target_os = "linux") {
        return Ok(rows);
    }
    let sync = Line {
        program: "sync".into(),
        args: vec!["-f".into(), top.clone().into()],
        cwd: top.clone(),
        set: Vec::new(),
        hide: Vec::new(),
    };
    let baseline = Line {
        program: "true".into(),
        args: Vec::new(),
        ..sync.clone()
    };
    let shape = data.shape;
    let states: [(&str, Vec<usize>); 3] = [
        ("syncfs-quiet", Vec::new()),
        ("syncfs-10-written", shape.changed()),
        ("syncfs-all-written", (0..shape.files).collect()),
    ];
    for (name, written) in states {
        let (mut times, mut base) = (Vec::new(), Vec::new());
        for run in 0..ctx.options.runs.max(1) {
            data::must(&sync)?;
            let n = u32::try_from(run).unwrap_or(u32::MAX);
            for &index in &written {
                data::write_file(top, shape, index, Version::Edited(n), None)?;
            }
            times.push(data::must(&sync)?.wall);
            base.push(data::must(&baseline)?.wall);
        }
        let head = |index| data::write_file(top, shape, index, Version::Head, Some(past()));
        written.iter().try_for_each(|&index| head(index))?;
        let written = written.len();
        let mut row = solo(name, &sync.shown(), &times);
        let start = Measure::of(&base, None);
        row.notes.push(format!(
            "after {written} files written; a process that does nothing takes {:.2} ms",
            start.median_ms
        ));
        rows.push(row);
    }
    settle(ctx)?;
    Ok(rows)
}

/// A row of a measure of urd's side alone, with no budget.
fn solo(name: &str, line: &str, times: &[Duration]) -> Row {
    Row {
        scenario: name.to_owned(),
        git_line: String::new(),
        urd_line: line.to_owned(),
        git: None,
        urd: Measure::of(times, None),
        ratio: None,
        budget: String::new(),
        holds: None,
        notes: Vec::new(),
    }
}

/// The time of an open (`urd log --limit 1`) on stores of the sizes asked, padded with
/// contents that no changeset names.
fn open_size(ctx: &Ctx<'_>) -> Result<Vec<Row>, Failure> {
    let mut rows = Vec::new();
    for &megabytes in &ctx.options.sizes {
        let data = data::padded(&ctx.options.dir, ctx.data, megabytes)?;
        let urd = ctx.tools.urd(&data, &data.urd, &["log", "--limit", "1"]);
        let mut times = Vec::new();
        for run in 0..ctx.options.warmup + ctx.options.runs {
            let ran = data::must(&urd)?;
            if run >= ctx.options.warmup {
                times.push(ran.wall);
            }
        }
        let mut row = solo(&format!("open-{megabytes}mb"), &urd.shown(), &times);
        let store = data.urd.join(".urd").join("store").join("objects");
        let bytes: u64 = os::looks(&store)
            .map_err(|error| Failure::io("look at", &store, error))?
            .values()
            .map(|look| look.len)
            .sum();
        row.notes
            .push(format!("store of objects: {} MiB", bytes >> 20));
        rows.push(row);
    }
    Ok(rows)
}

/// What an opening costs when the index of the store of objects is missing, on stores of
/// the sizes asked: the index is removed before each run. A command that only reads
/// (`urd log --limit 1`) scans every segment in memory, and must write nothing; a command
/// that writes (`urd commit` with nothing to commit) scans every segment and writes the
/// index again as it closes. The same commit with the index there, for the difference.
fn rebuild(ctx: &Ctx<'_>) -> Result<Vec<Row>, Failure> {
    let mut rows = Vec::new();
    for &megabytes in &ctx.options.sizes {
        let data = data::padded(&ctx.options.dir, ctx.data, megabytes)?;
        let log = ctx.tools.urd(&data, &data.urd, &["log", "--limit", "1"]);
        let commit = ctx
            .tools
            .urd(&data, &data.urd, &["commit", "-m", "nothing"]);
        let store = data.urd.join(".urd");
        let clock = store.join("wc").join("clock");
        let (mut read, mut written, mut kept) = (Vec::new(), Vec::new(), Vec::new());
        let mut wrote = Vec::new();
        for run in 0..ctx.options.warmup + ctx.options.runs {
            data::remove_index(&data.urd)?;
            let before =
                os::looks(&store).map_err(|error| Failure::io("look at", &store, error))?;
            let ran = data::must(&log)?;
            let after = os::looks(&store).map_err(|error| Failure::io("look at", &store, error))?;
            wrote.extend(changed(&before, &after, &store));
            let rebuilt = {
                data::remove_index(&data.urd)?;
                nothing_to_commit(&commit)?
            };
            let indexed = nothing_to_commit(&commit)?;
            if run >= ctx.options.warmup {
                read.push(ran.wall);
                written.push(rebuilt);
                kept.push(indexed);
            }
        }
        let mut row = solo(&format!("rebuild-read-{megabytes}mb"), &log.shown(), &read);
        let (holds, note) = Writes::None.judge(&wrote, &shown(&clock, &store));
        row.notes.extend(note);
        if !holds {
            row.holds = Some(false);
        }
        row.notes
            .push("the index removed before each run: every segment scanned".to_owned());
        rows.push(row);
        let mut row = solo(
            &format!("rebuild-write-{megabytes}mb"),
            &commit.shown(),
            &written,
        );
        row.notes
            .push("the index removed before each run: scanned, and written again".to_owned());
        rows.push(row);
        let mut row = solo(
            &format!("indexed-write-{megabytes}mb"),
            &commit.shown(),
            &kept,
        );
        row.notes
            .push("the same commit, the index there".to_owned());
        rows.push(row);
        let objects: u64 = os::looks(&store.join("store").join("objects"))
            .map_err(|error| Failure::io("look at", &store, error))?
            .values()
            .map(|look| look.len)
            .sum();
        for row in rows.iter_mut().rev().take(3) {
            row.notes
                .push(format!("store of objects: {} MiB", objects >> 20));
        }
    }
    Ok(rows)
}

/// The files of `store` that differ between `before` and `after`, as they are shown.
fn changed(
    before: &std::collections::BTreeMap<std::path::PathBuf, os::Look>,
    after: &std::collections::BTreeMap<std::path::PathBuf, os::Look>,
    store: &Path,
) -> Vec<String> {
    after
        .iter()
        .filter(|(path, look)| before.get(*path) != Some(look))
        .map(|(path, _)| shown(path, store))
        .chain(
            before
                .keys()
                .filter(|path| !after.contains_key(*path))
                .map(|path| shown(path, store)),
        )
        .collect()
}

/// Runs `commit`, which must find nothing to commit, and gives its time.
fn nothing_to_commit(commit: &Line) -> Result<Duration, Failure> {
    let ran = os::run(commit).map_err(|error| Failure::Tool {
        line: commit.shown(),
        why: error.to_string(),
    })?;
    if ran.ok || !ran.err_text().contains("nothing to commit") {
        return Err(Failure::Tool {
            line: commit.shown(),
            why: format!(
                "it must find nothing to commit: exit {:?}: {}",
                ran.code,
                ran.err_text().trim()
            ),
        });
    }
    Ok(ran.wall)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn ran(out: &str) -> Ran {
        Ran {
            ok: true,
            code: Some(0),
            out: out.as_bytes().to_vec(),
            err: Vec::new(),
            wall: Duration::ZERO,
            cpu: None,
        }
    }

    const GIT_LOG: &str =
        "commit 1\nAuthor: B\nDate: x\n\n    last\n\ncommit 2\nAuthor: B\n\n    empty 3\n";
    const URD_LOG: &str =
        "changeset 1\nauthor B\n\n    last\n\nchangeset 2\nparents x\n\n    empty 3\n";

    fn measure(median_ms: f64) -> Measure {
        Measure::of(&[Duration::from_secs_f64(median_ms / 1000.0)], None)
    }

    #[test]
    fn a_budget_holds_within_its_ratio_and_its_milliseconds() {
        let read_only = Budget::Ratio {
            ratio: 2.0,
            ms: Some(10.0),
        };
        let git = measure(4.0);
        assert_eq!(read_only.holds(&git, &measure(8.0)), Some(true));
        // Past the ratio, or past the milliseconds within the ratio.
        assert_eq!(read_only.holds(&git, &measure(9.0)), Some(false));
        assert_eq!(read_only.holds(&measure(6.0), &measure(11.0)), Some(false));
        let twice = Budget::Ratio {
            ratio: 2.0,
            ms: None,
        };
        assert_eq!(twice.holds(&measure(60.0), &measure(110.0)), Some(true));
        assert_eq!(Budget::None.holds(&git, &measure(1000.0)), None);
    }

    #[test]
    fn what_urd_wrote_in_its_repository_is_judged_by_what_the_scenario_lets_it_write() {
        let clock = "wc/clock";
        let nothing: &[String] = &[];
        let meta = ["meta/meta.redb".to_owned()];
        let cache = ["wc/stat-cache".to_owned()];
        let ticked = [clock.to_owned()];
        let both = [clock.to_owned(), cache[0].clone()];
        assert_eq!(Writes::Any.judge(&both, clock), (true, None));
        let (kept, note) = Writes::None.judge(nothing, clock);
        assert_eq!(
            (kept, note.as_deref()),
            (true, Some("urd wrote nothing in .urd"))
        );
        let (kept, note) = Writes::None.judge(&meta, clock);
        assert_eq!(
            (kept, note.as_deref()),
            (false, Some("urd wrote in .urd: meta/meta.redb"))
        );
        // A status that reads files written just before may write the clock, and only it.
        let (kept, note) = Writes::None.judge(&ticked, clock);
        assert_eq!(
            (kept, note.as_deref()),
            (false, Some("urd wrote in .urd: wc/clock"))
        );
        let (kept, note) = Writes::TheClockAtMost.judge(nothing, clock);
        assert_eq!(
            (kept, note.as_deref()),
            (true, Some("urd wrote nothing in .urd"))
        );
        let (kept, note) = Writes::TheClockAtMost.judge(&ticked, clock);
        assert_eq!(
            (kept, note.as_deref()),
            (true, Some("urd wrote only the clock in .urd"))
        );
        for other in [&cache[..], &both, &meta] {
            let (kept, note) = Writes::TheClockAtMost.judge(other, clock);
            let expected = format!("urd wrote in .urd: {}", other.join(", "));
            assert_eq!((kept, note), (false, Some(expected)), "{other:?}");
        }
    }

    #[test]
    fn logs_of_the_same_messages_answer_the_same() {
        assert_eq!(same_log(&ran(GIT_LOG), &ran(URD_LOG), 2), Ok(()));
        // Another count, another message, another order.
        assert!(same_log(&ran(GIT_LOG), &ran(URD_LOG), 3).is_err());
        let other = URD_LOG.replace("empty 3", "empty 4");
        assert!(same_log(&ran(GIT_LOG), &ran(&other), 2).is_err());
        let swapped = "changeset 2\n\n    empty 3\n\nchangeset 1\n\n    last\n";
        assert!(same_log(&ran(GIT_LOG), &ran(swapped), 2).is_err());
    }

    #[test]
    fn patches_of_the_same_files_answer_the_same() {
        let git = "diff --git a/x b/x\nindex 1..2 100644\n--- a/x\n+++ b/x\n";
        let urd = "diff --git a/x b/x\n--- a/x\n+++ b/x\n";
        assert_eq!(same_patch(&ran(git), &ran(urd), 1), Ok(()));
        let other = "diff --git a/y b/y\n";
        assert!(same_patch(&ran(git), &ran(other), 1).is_err());
        assert!(same_patch(&ran(git), &ran(urd), 2).is_err());
        // Nothing changed: both empty, and nothing else.
        assert_eq!(same_patch(&ran(""), &ran(""), 0), Ok(()));
        assert!(same_patch(&ran(""), &ran("\n"), 0).is_err());
    }

    #[test]
    fn listings_bytes_and_statuses_answer_the_same_only_when_they_do() {
        let git = "040000 tree 1\td000\n100644 blob 2\tf\n";
        assert_eq!(same_listing(&ran(git), &ran("d000/\nf\n")), Ok(()));
        assert!(same_listing(&ran(git), &ran("d000/\n")).is_err());
        assert!(same_listing(&ran(""), &ran("")).is_err());
        assert_eq!(same_bytes(&ran("a\n"), &ran("a\n")), Ok(()));
        assert!(same_bytes(&ran("a\n"), &ran("b\n")).is_err());
        let clean = "On branch main\nnothing to commit, working tree clean\n";
        let none = BTreeSet::new();
        assert_eq!(
            same_status(&ran(clean), &ran("no changes\n"), &none),
            Ok(())
        );
        assert!(same_status(&ran(clean), &ran("M  x\n"), &none).is_err());
        let dirty = "Changes not staged for commit:\n\tmodified:   d/x\n\tmodified:   d/y\n";
        let two: BTreeSet<String> = ["d/x".to_owned(), "d/y".to_owned()].into();
        assert_eq!(
            same_status(&ran(dirty), &ran("M  d/x\nM  d/y\n"), &two),
            Ok(())
        );
        assert!(same_status(&ran(dirty), &ran("M  d/x\n"), &two).is_err());
        assert!(same_status(&ran(dirty), &ran("M  d/x\nM  d/y\nA  z\n"), &two).is_err());
        // Paths with the separator of Windows.
        let windows = "M  d\\x\nM  d\\y\n";
        assert_eq!(same_status(&ran(dirty), &ran(windows), &two), Ok(()));
    }

    /// Answers that differ stop a scenario at its first run: nothing is timed.
    #[test]
    fn answers_that_differ_stop_the_scenario_before_any_timing() {
        if os::run(&git_line(&["--version"])).is_err() {
            assert!(std::env::var_os("CI").is_none(), "git is not installed");
            return;
        }
        let data = Data {
            shape: Shape {
                files: 10,
                history: 2,
            },
            git: PathBuf::from("no-such-dir"),
            urd: PathBuf::from("no-such-dir"),
            home: PathBuf::from("no-such-dir"),
        };
        let tools = Tools {
            git: "git".into(),
            urd: "git".into(),
        };
        let options = Options {
            scenarios: Vec::new(),
            files: 10,
            history: 2,
            runs: 3,
            warmup: 1,
            json: false,
            urd: "git".into(),
            git: "git".into(),
            dir: PathBuf::from("no-such-dir"),
            sizes: Vec::new(),
        };
        let ctx = Ctx {
            data: &data,
            tools: &tools,
            options: &options,
        };
        let same = compare(
            &ctx,
            "same",
            &git_line(&["--version"]),
            &git_line(&["--version"]),
            &|g, u| same_bytes(g, u),
            Budget::None,
            Writes::Any,
        )
        .unwrap();
        assert_eq!(same.urd.runs, 3);
        let differ = compare(
            &ctx,
            "differ",
            &git_line(&["--version"]),
            &git_line(&["--version", "--build-options"]),
            &|g, u| same_bytes(g, u),
            Budget::None,
            Writes::Any,
        );
        assert!(
            matches!(&differ, Err(Failure::Answers { scenario, .. }) if scenario == "differ"),
            "{differ:?}"
        );
    }

    fn git_line(args: &[&str]) -> Line {
        Line {
            program: "git".into(),
            args: args.iter().map(Into::into).collect(),
            cwd: PathBuf::from("."),
            set: vec![("GIT_CONFIG_NOSYSTEM".to_owned(), "1".into())],
            hide: vec!["GIT_"],
        }
    }
}
