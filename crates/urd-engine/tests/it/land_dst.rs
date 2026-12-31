//! A thousand agents landing at once on one ref, in the simulation, under faults; the rules
//! of landing checked after every step.
//!
//! One host runs a repository of `urd-local` that defers durability to barriers, as a
//! server's do (its metadata a group of one voter in the runs that say so, as a server's
//! is, the group opened again at each restart), the engine over it with the merge by lines
//! and the rules of its attributes file, a lander that lands what waits in batches as a
//! server's does (one transaction per round, then a barrier, then the answers), and the
//! agents. Each agent loops: it makes a workspace at the ref's head or keeps the one its
//! last land left, reads the files it is going to change at its base, writes a stack of one
//! to three changesets, and lands it. The paths are drawn so that most lands are disjoint,
//! some share directories with others, some change a manifest of two hundred lines (each
//! its own line: the lands merge, unless two lines touch), some add to a changelog whose
//! rule is `union` (they merge), some bump a version file (they clash), and some bump or
//! pin a tool in a small file (two ways of one line clash). An agent refused for the tools
//! alone settles as a person would: it syncs onto the ref, keeps the ref's line, and lands
//! again from the same workspace, so that the server learns the resolution, in a task of
//! its own beside the lander, and later lands that meet the same clash are settled by it. A
//! few agents run codemods, which all change one tool's line from the ref's first
//! changeset, bumping or pinning it: the same clash, met again and again, that the server
//! settles once it has learned it. A few stacks hold a merge, or a snapshot made known by
//! hand, and must be refused; some land squashed.
//!
//! The faults, seeded: the host's power cut at any moment (keeping a prefix of each file's
//! writes, or any subset) and its software restarted, failed syncs (the repository stops
//! until it is opened again, as a server's does), slow syncs, a full disk; lands sent again
//! after a timeout while the first is in flight, sent twice at once, or sent late as if the
//! first send was lost; and each agent's clock off by up to an hour, which its changesets'
//! times show.
//!
//! **Checked after every step** (each batch the lander answers, each opening of the
//! repository, each answer an agent gets), against a model kept outside the simulated disk:
//!
//! 1. every land answered as landed is in the ref's log, as answered, after any crash, from
//!    the moment it is answered: each entry checked once stays there, byte for byte;
//! 2. the ref is at the end of its log, and each entry follows the one before: it names the
//!    version and the head before it, and its first changeset's parent is that head;
//! 3. the files of each changeset landed are the model's: the base, plus
//!    each landed stack's changes, plus the merges recorded; a file the stack and what landed
//!    since its base both changed is merged, never overwritten, and a file is merged only if
//!    both changed it; the tree of each changeset landed holds the model's file at each path
//!    it changes, and the head's whole tree is compared now and then and at the end;
//! 4. no snapshot and no merge reaches the ref: each changeset landed has
//!    one parent and is no snapshot, and the stacks that hold one are refused;
//! 5. no land is applied twice: each changeset lands once, each change id is once in the
//!    ref's history;
//! 6. every merged file was merged by the step the log records: the merge is replayed with
//!    the ladder from the versions the agent read, wrote, and found on the ref;
//! 7. a refused land is never partly visible: none of its changesets lands, unless the same
//!    stack is sent again (a copy of it, or its agent's after a power cut), when what the ref
//!    learned since may settle the clash; each path it was refused for really clashes with
//!    what landed since its base; what the server remembers of it holds the stack's sides,
//!    and a version of the ref's since the stack's base;
//! 8. a resolution is only ever learned from a file that landed on the ref: each one the ref
//!    keeps is what took a clash's place in a file a workspace landed after it was refused
//!    for that file, as the model learns it again from the sides it knows (read before the
//!    log at each step, so that the land it came from is checked by then); and a land
//!    settled by one (step `known`) replays with resolutions the lands before it taught, as
//!    the model learns them again: not with those the ref keeps when the land is checked,
//!    since the ref keeps the last it learned of a clash, and a land may have taught the
//!    same clash settled another way meanwhile;
//! 9. the copies of one land get the first one's answer: two copies on their way at once get
//!    one answer, whatever it is, and a copy sent once another landed gets what it got, unless
//!    its own fate is unknown;
//! 10. every object the ref names is in the permanent store, read with no workspace's
//!     context: each changeset landed, the record of its tree, and its tree whole, below
//!     what it shares with its parent's; the agents write their stacks in their
//!     workspaces' bubbles, which a land promotes;
//!
//! and at the end, the rules of the whole state (`common::rules`).
//!
//! A failing seed prints how to run it alone, in the build profile it ran in: debug and
//! release builds do not run a seed the same. `URD_LAND_DST_SEEDS` sets how many seeds the
//! sweep tries, `URD_LAND_DST_AGENTS` and `URD_LAND_DST_LANDS` the size of each run.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

mod agent;
mod check;
mod server;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use urd_engine::{RefName, WorkspaceName};
use urd_env::sim::{CrashMode, DiskFaults, Sim, SimBuilder, SimRng};
use urd_types::id::{ChangeId, ChangesetId, ContentId};
use urd_types::path::RepoPath;

/// The host that runs the repository, its lander and its agents.
const HOST: &str = "repo";

/// The steps of a millisecond a power cut aimed at a barrier waits for one, at most.
const AIM_STEPS: usize = 2_000;

/// The agents of a run: a thousand.
const AGENTS: usize = 1_000;

/// The lands after which the agents of the run in CI stop, once a land was settled by a
/// resolution the server learned ([`Config::until_known`]): they finish what they sent,
/// within a few minutes of a debug build.
const LANDS: usize = 200;

/// How many times its lands a run that waits for a land settled by a resolution learned
/// lands at most: then it stops all the same, and the test that waited fails.
const UNTIL_KNOWN_AT_MOST: usize = 4;

/// The lands of the run at full size, in release, for a scheduled job: about 2 GB and three
/// minutes. The simulation's trace keeps every event, and the events grow faster than the
/// lands: ten thousand took more memory than a runner has.
const FULL: usize = 5_000;

/// The seed of the run in CI.
const SEED: u64 = 1;

/// The ref the agents land onto.
fn main_ref() -> RefName {
    RefName::new("main").unwrap()
}

/// What one run is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Config {
    pub(crate) seed: u64,
    /// The agents, landing at once.
    pub(crate) agents: usize,
    /// The lands answered as landed after which the agents stop.
    pub(crate) lands: usize,
    /// Whether the nemesis acts, and the agents lose and send again their lands.
    pub(crate) faults: bool,
    /// Whether the metadata of the repository is a group of one voter, as a server's is.
    pub(crate) group: bool,
    /// Whether the agents go on past `lands` until a land is settled by a resolution the
    /// server learned, up to [`UNTIL_KNOWN_AT_MOST`] times `lands`. When the codemods meet
    /// a clash the server learned depends on the pace of the rounds: a run that stops at a
    /// count of lands alone may stop before.
    pub(crate) until_known: bool,
}

impl Config {
    /// The run of `seed` with faults, of the size the environment says, or of `agents`
    /// agents and `lands` lands; over a group if `URD_LAND_DST_GROUP` is `1`.
    pub(crate) fn sized(seed: u64, agents: usize, lands: usize) -> Self {
        let number = |name: &str, default: usize| {
            std::env::var(name)
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(default)
        };
        Self {
            seed,
            agents: number("URD_LAND_DST_AGENTS", agents).max(1),
            lands: number("URD_LAND_DST_LANDS", lands),
            faults: true,
            group: number("URD_LAND_DST_GROUP", 0) == 1,
            until_known: false,
        }
    }

    /// The same run, going on until a land is settled by a resolution learned.
    pub(crate) fn until_known(self) -> Self {
        Self {
            until_known: true,
            ..self
        }
    }

    /// The command that runs this seed alone.
    /// The command that runs it alone. A seed runs the same in one build profile only: the
    /// command builds as this run was built.
    fn replay(&self) -> String {
        let release = match Build::now() {
            Build::Debug => "",
            Build::Release => " --release",
        };
        format!(
            "URD_LAND_DST_SEED={} URD_LAND_DST_AGENTS={} URD_LAND_DST_LANDS={} \
             URD_LAND_DST_GROUP={} cargo test{release} -p urd-engine --test it land_dst::replay \
             -- --ignored --exact --nocapture",
            self.seed,
            self.agents,
            self.lands,
            u8::from(self.group)
        )
    }
}

/// Where the run is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Phase {
    /// The first boot makes the repository, its ref and its first changeset.
    #[default]
    Setup,
    /// The agents land; the nemesis acts.
    Running,
    /// Enough lands: the agents finish the lands they sent, and start none.
    Draining,
    /// The last boot, after a last power cut on a healed disk, checks everything.
    Finishing,
    /// Checked.
    Done,
}

/// What a run counted.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Stats {
    /// Lands answered as landed, refused for a clash, and refused as they had to be (a
    /// merge or a snapshot in the stack).
    pub(crate) landed: usize,
    pub(crate) refused: usize,
    pub(crate) refused_planted: usize,
    /// Lands answered landed whose stack was squashed, and that merged files.
    pub(crate) squashed: usize,
    pub(crate) merged_lands: usize,
    /// Stacks lost to a crash before they were sent, or whose workspace a crash took back.
    pub(crate) lost_stacks: usize,
    /// Lands sent in each fault: a second copy after a timeout, two at once, a first send
    /// lost; and the answers that left the land unknown, so that it was sent again.
    pub(crate) resent: usize,
    pub(crate) duplicated: usize,
    pub(crate) lost_sends: usize,
    pub(crate) unknown: usize,
    /// Power cuts that waited for a barrier in flight.
    pub(crate) aimed_cuts: usize,
    /// Answers `busy`, sent again; and for the lands that merged, how many `busy` each got
    /// before it landed.
    pub(crate) busy: usize,
    pub(crate) busy_before_merged: BTreeMap<usize, usize>,
    /// Calls of the agents that failed (other than lands), for the disk or the repository
    /// stopped.
    pub(crate) failed_calls: usize,
    /// The batches the lander landed, by their size.
    pub(crate) batches: BTreeMap<usize, usize>,
    /// The faults the nemesis made.
    pub(crate) power_cuts: usize,
    pub(crate) restarts: usize,
    pub(crate) sync_faults: usize,
    pub(crate) slow_syncs: usize,
    pub(crate) full_disks: usize,
    /// Barriers that failed, and the openings of the repository.
    pub(crate) failed_barriers: usize,
    pub(crate) boots: usize,
    /// The checks: steps (each a read of the log's new entries and of the ref), entries of
    /// the log and lands checked, changesets landed checked, merges replayed, files of trees
    /// compared with the model, whole trees compared, answers and refusals checked, and the
    /// recoveries checked after an opening.
    pub(crate) steps: usize,
    pub(crate) entries: usize,
    pub(crate) lands_checked: usize,
    pub(crate) changesets_checked: usize,
    pub(crate) merges_replayed: usize,
    pub(crate) files_compared: usize,
    pub(crate) trees_compared: usize,
    pub(crate) answers_checked: usize,
    /// Pairs of copies of one land whose answers were compared (invariant 9).
    pub(crate) copies_checked: usize,
    pub(crate) refusals_checked: usize,
    pub(crate) recoveries: usize,
    /// Lands one copy of which was refused for clashes, and a later one landed.
    pub(crate) refused_then_landed: usize,
    /// Codemods made; lands refused for the tools that the agent settled and sent again,
    /// and the records of refusals it read.
    pub(crate) codemods: usize,
    pub(crate) settled: usize,
    pub(crate) records_read: usize,
    /// The runs of the task that learns, the resolutions it kept, and its runs that failed.
    pub(crate) learn_runs: usize,
    pub(crate) learned: usize,
    pub(crate) learn_failures: usize,
    /// Lands with a file settled by a resolution the ref learned; the resolutions checked,
    /// each time they were read, and the most the ref kept at once.
    pub(crate) known_lands: usize,
    pub(crate) known_checked: usize,
    pub(crate) known_kept: usize,
}

/// The sides of a file a land was refused for, as the agent knows them and read what the
/// server remembered: its base, its stack's, and the ref's it clashed with.
#[derive(Clone, Debug)]
pub(crate) struct RefusedSides {
    pub(crate) base: Vec<u8>,
    pub(crate) ours: Vec<u8>,
    pub(crate) theirs: Vec<u8>,
}

/// A changeset an agent made: what it changes, as the model reads it.
#[derive(Clone, Debug)]
pub(crate) struct Made {
    /// Each path it changes: the content written, or `None` for a deletion.
    pub(crate) changes: BTreeMap<RepoPath, Option<ContentId>>,
    /// For each shared file it changes (the manifest, the changelog, the version): what the
    /// agent read at its base, and what it wrote.
    pub(crate) shared: BTreeMap<RepoPath, SharedFile>,
    pub(crate) change_id: ChangeId,
}

/// A shared file a changeset changes: the bytes at the stack's base, the bytes written, and
/// for the manifest the line changed.
#[derive(Clone, Debug)]
pub(crate) struct SharedFile {
    pub(crate) base: Vec<u8>,
    pub(crate) ours: Vec<u8>,
    pub(crate) line: Option<usize>,
}

/// What a stack is meant to be answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Meant {
    /// Landed, or refused for a clash.
    Land,
    /// Refused: it holds a merge.
    Merge,
    /// Refused: it holds a snapshot.
    Snapshot,
}

/// A stack an agent made, by its top.
#[derive(Clone, Debug)]
pub(crate) struct Stack {
    pub(crate) agent: usize,
    pub(crate) workspace: WorkspaceName,
    /// The changeset it was made on, in the ref's history.
    pub(crate) base: ChangesetId,
    /// Its changesets, oldest first.
    pub(crate) ids: Vec<ChangesetId>,
    pub(crate) meant: Meant,
}

/// What the run keeps outside the simulated disk, which the agents, the lander, the
/// checks and the nemesis share.
#[derive(Debug, Default)]
pub(crate) struct Record {
    pub(crate) config: Option<Config>,
    pub(crate) phase: Phase,
    /// Whether a barrier is in flight on the host.
    pub(crate) syncing: bool,
    /// The first changeset of the ref, once made durable.
    pub(crate) base: Option<ChangesetId>,
    pub(crate) agents: Vec<agent::State>,
    /// Every changeset the agents made, and every stack by its top.
    pub(crate) made: BTreeMap<ChangesetId, Made>,
    pub(crate) stacks: BTreeMap<ChangesetId, Stack>,
    /// The changesets of stacks refused: none may land, unless the stack is sent again.
    pub(crate) refused: BTreeSet<ChangesetId>,
    /// Answers the agents got, to be checked against the model once it holds them.
    pub(crate) answers: Vec<check::Answer>,
    /// The files of each workspace's refused lands, by workspace and path, until the
    /// workspace lands.
    pub(crate) refusals: BTreeMap<String, BTreeMap<RepoPath, RefusedSides>>,
    pub(crate) model: check::Model,
    pub(crate) violations: Vec<String>,
    pub(crate) stats: Stats,
    /// The real time of each round, which the simulated run never reads.
    pub(crate) rounds: Rounds,
}

/// The real time the lander's calls took, each a batch of rounds: those with no member
/// back from merging its files, and those with some.
#[derive(Debug, Default)]
pub(crate) struct Rounds {
    pub(crate) plain: Vec<Duration>,
    pub(crate) back: Vec<Duration>,
}

impl Rounds {
    /// How many of `times`, their median and their 99th percentile, in microseconds.
    fn line(times: &[Duration]) -> String {
        let mut times = times.to_vec();
        times.sort_unstable();
        let at = |part: usize| {
            times
                .get((times.len() * part / 100).min(times.len().saturating_sub(1)))
                .map_or(0, Duration::as_micros)
        };
        format!("{} (p50 {} µs, p99 {} µs)", times.len(), at(50), at(99))
    }

    /// The rounds with no member back and those with some, for a person.
    fn summary(&self) -> String {
        format!(
            "rounds with no member back from merging {}, with some {}",
            Self::line(&self.plain),
            Self::line(&self.back)
        )
    }
}

impl Record {
    pub(crate) fn config(&self) -> Config {
        self.config.unwrap()
    }

    pub(crate) fn violation(&mut self, what: String) {
        if self.violations.len() < 100 {
            self.violations.push(what);
        }
    }

    /// Whether the agents landed what the run asks for, and, if it waits for one, a land
    /// settled by a resolution learned, or as many lands as it waits for at most.
    pub(crate) fn enough(&self) -> bool {
        let config = self.config();
        let (landed, known) = (self.stats.landed, self.stats.known_lands);
        landed >= config.lands
            && (!config.until_known || known >= 1 || landed >= config.lands * UNTIL_KNOWN_AT_MOST)
    }
}

pub(crate) type Shared = Arc<Mutex<Record>>;

pub(crate) fn lock(record: &Mutex<Record>) -> MutexGuard<'_, Record> {
    record.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn lock_rng(rng: &Mutex<SimRng>) -> MutexGuard<'_, SimRng> {
    rng.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What a run found.
#[derive(Debug)]
pub(crate) struct Outcome {
    pub(crate) violations: Vec<String>,
    pub(crate) stats: Stats,
    pub(crate) digest: [u8; 32],
    pub(crate) events: usize,
    pub(crate) simulated: Duration,
    pub(crate) rounds: Rounds,
}

/// The disk when nothing is wrong: an operation takes 10 to 100 µs, a sync 1 to 4 ms.
fn healthy() -> DiskFaults {
    DiskFaults {
        min_latency: Duration::from_micros(10),
        max_latency: Duration::from_micros(100),
        min_sync_latency: Duration::from_millis(1),
        max_sync_latency: Duration::from_millis(4),
        ..DiskFaults::default()
    }
}

/// Runs `config`.
pub(crate) fn run(config: Config) -> Outcome {
    let mut sim = SimBuilder::new(config.seed)
        .duration(Duration::from_hours(24))
        .tick(Duration::from_millis(1))
        .build();
    let record: Shared = Arc::default();
    {
        let mut record = lock(&record);
        record.config = Some(config);
        record.agents = (0..config.agents)
            .map(|_| agent::State::default())
            .collect();
    }
    let rng = Arc::new(Mutex::new(sim.rng("agents")));
    let host = Arc::clone(&record);
    sim.host(HOST, move |env| {
        server::host(env, Arc::clone(&host), Arc::clone(&rng))
    })
    .unwrap();
    sim.set_disk_faults(HOST, healthy()).unwrap();
    while lock(&record).phase == Phase::Setup {
        assert!(sim.step().unwrap(), "the simulation ended in its setup");
    }
    nemesis(&mut sim, &record);
    finish(&mut sim, &record);
    let simulated = sim.elapsed();
    let trace = sim.trace();
    let mut record = lock(&record);
    Outcome {
        violations: std::mem::take(&mut record.violations),
        stats: record.stats.clone(),
        digest: trace.digest(),
        events: trace.len(),
        simulated,
        rounds: std::mem::take(&mut record.rounds),
    }
}

/// The longest a run may take in simulated time: past it, the agents are stuck.
const LIMIT: Duration = Duration::from_hours(6);

/// Cuts the power, restarts, and makes syncs fail, slow, or the disk full, at moments of the
/// seed, until the agents landed what the run asks for and ended.
fn nemesis(sim: &mut Sim<'_>, record: &Shared) {
    let shared = record;
    let faults = lock(record).config().faults;
    let mut rng = sim.rng("nemesis");
    let mut disk = healthy();
    loop {
        let done = {
            let record = lock(record);
            record.phase >= Phase::Draining && record.agents.iter().all(agent::State::finished)
        };
        if done {
            return;
        }
        if sim.elapsed() > LIMIT {
            lock(record).violation(format!(
                "the agents did not land in {LIMIT:?} of simulated time"
            ));
            return;
        }
        let pause = rng.duration(Duration::from_millis(50), Duration::from_millis(800));
        sim.run_for(pause).unwrap();
        if !faults {
            continue;
        }
        let mut record = lock(record);
        match rng.below(40) {
            0..=2 => {
                disk.crash_mode = if rng.chance(0.5) {
                    CrashMode::Prefix
                } else {
                    CrashMode::AnySubset
                };
                record.stats.power_cuts += 1;
                let aimed = rng.chance(0.5);
                drop(record);
                // Half the cuts wait for a barrier in flight: what a round applied, not yet
                // durable, its answers held back.
                if aimed {
                    for _ in 0..AIM_STEPS {
                        if lock(shared).syncing {
                            lock(shared).stats.aimed_cuts += 1;
                            break;
                        }
                        sim.step().unwrap();
                    }
                }
                sim.set_disk_faults(HOST, disk.clone()).unwrap();
                sim.crash(HOST).unwrap();
                sim.restart(HOST).unwrap();
                continue;
            }
            3 => {
                record.stats.restarts += 1;
                drop(record);
                sim.restart(HOST).unwrap();
                continue;
            }
            4 | 5 => {
                record.stats.sync_faults += 1;
                disk.sync_error = [0.01, 0.05, 0.3][rng.index(3)];
            }
            6 | 7 => {
                record.stats.slow_syncs += 1;
                let slow = rng.duration(Duration::from_millis(20), Duration::from_millis(300));
                disk.min_sync_latency = slow / 2;
                disk.max_sync_latency = slow;
            }
            8 => {
                record.stats.full_disks += 1;
                disk.capacity = Some(0);
            }
            9..=15 => {
                disk = DiskFaults {
                    crash_mode: disk.crash_mode,
                    ..healthy()
                };
            }
            _ => continue,
        }
        drop(record);
        sim.set_disk_faults(HOST, disk.clone()).unwrap();
    }
}

/// Heals the disk, cuts the power one last time, and waits for the last boot to check
/// everything.
fn finish(sim: &mut Sim<'_>, record: &Shared) {
    lock(record).phase = Phase::Finishing;
    let disk = DiskFaults {
        crash_mode: CrashMode::AnySubset,
        ..healthy()
    };
    sim.set_disk_faults(HOST, disk).unwrap();
    sim.crash(HOST).unwrap();
    sim.restart(HOST).unwrap();
    let deadline = sim.elapsed() + Duration::from_secs(3600);
    while lock(record).phase != Phase::Done {
        if sim.elapsed() > deadline {
            lock(record).violation("the last boot never checked the repository".to_owned());
            return;
        }
        sim.step().unwrap();
    }
}

/// Runs `config`, prints what it did, and fails with how to run it alone if a rule broke.
#[allow(
    clippy::disallowed_methods,
    reason = "the run's real time, printed for a person"
)]
fn checked(config: Config) -> Outcome {
    let begun = std::time::Instant::now();
    let outcome = run(config);
    let wall = begun.elapsed();
    eprintln!(
        "seed {}: {} agents, {} lands asked: {:?} simulated, {:.1} s real, {} events; {}; {:#?}",
        config.seed,
        config.agents,
        config.lands,
        outcome.simulated,
        wall.as_secs_f64(),
        outcome.events,
        outcome.rounds.summary(),
        outcome.stats
    );
    summarize(config, &outcome, wall);
    assert!(
        outcome.violations.is_empty(),
        "seed {} broke the rules of landing:\n{}\nRun it alone with:\n{}",
        config.seed,
        outcome.violations.join("\n"),
        config.replay()
    );
    outcome
}

/// Adds a line of the run to the job's summary, when `GITHUB_STEP_SUMMARY` names one.
#[allow(
    clippy::disallowed_types,
    reason = "the job's summary, a file of the runner outside any environment of the engine"
)]
fn summarize(config: Config, outcome: &Outcome, wall: Duration) {
    use std::io::Write as _;
    let Ok(path) = std::env::var("GITHUB_STEP_SUMMARY") else {
        return;
    };
    let stats = &outcome.stats;
    let line = format!(
        "- seed {}, {} agents: {} landed, {} refused for clashes and {} as they had to be, {} \
         merged, {} answered busy (the lands that merged, by the busy answers each got first: \
         {:?}), {} settled by a resolution learned ({} learned); {} power cuts ({} at a \
         barrier), {} restarts, {} failed barriers; {} entries, {} lands and {} answers \
         checked, {} pairs of copies of a land compared, {} merges replayed; {:.0} s simulated, \
         {:.0} s real; {}; broken rules: {}\n",
        config.seed,
        config.agents,
        stats.landed,
        stats.refused,
        stats.refused_planted,
        stats.merged_lands,
        stats.busy,
        stats.busy_before_merged,
        stats.known_lands,
        stats.learned,
        stats.power_cuts,
        stats.aimed_cuts,
        stats.restarts,
        stats.failed_barriers,
        stats.entries,
        stats.lands_checked,
        stats.answers_checked,
        stats.copies_checked,
        stats.merges_replayed,
        outcome.simulated.as_secs_f64(),
        wall.as_secs_f64(),
        outcome.rounds.summary(),
        outcome.violations.len(),
    );
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(path)
    {
        drop(file.write_all(line.as_bytes()));
    }
}

/// Fails unless the run did each thing it is meant to: landed, refused, merged, squashed,
/// and, with faults, lived through each of them.
fn did_enough(config: Config, stats: &Stats) {
    let enough = stats.landed >= config.lands
        && stats.refused >= 1
        && stats.merged_lands >= 1
        && stats.squashed >= 1
        && stats.steps >= 1
        && stats.recoveries >= 1;
    let faults = !config.faults
        || (stats.power_cuts >= 1
            && stats.resent + stats.duplicated + stats.lost_sends >= 1
            && stats.sync_faults + stats.slow_syncs + stats.full_disks >= 1);
    assert!(
        enough && faults,
        "seed {} did too little: {stats:#?}",
        config.seed
    );
}

#[test]
fn a_thousand_agents_land_at_once_under_faults_and_each_step_keeps_the_rules() {
    let config = Config::sized(SEED, AGENTS, LANDS).until_known();
    let outcome = checked(config);
    did_enough(config, &outcome.stats);
    // The codemods met a clash the server had learned, and it settled it.
    let stats = &outcome.stats;
    assert!(
        stats.learned >= 1 && stats.known_lands >= 1,
        "no land was settled by a resolution learned: {stats:#?}"
    );
}

#[test]
fn a_thousand_agents_land_at_once_over_a_group_under_faults_and_each_step_keeps_the_rules() {
    let config = Config {
        group: true,
        ..Config::sized(SEED, AGENTS, LANDS)
    };
    let outcome = checked(config);
    did_enough(config, &outcome.stats);
}

#[test]
fn the_same_seed_runs_the_same_twice_over_a_group() {
    let config = Config {
        group: true,
        ..Config::sized(2, 50, 150)
    };
    let first = run(config);
    let second = run(config);
    assert!(first.violations.is_empty(), "{:#?}", first.violations);
    assert_eq!(
        (first.events, first.digest),
        (second.events, second.digest),
        "seed {}: the same seed ran differently",
        config.seed
    );
    assert_eq!(first.stats, second.stats);
}

#[test]
fn the_same_seed_runs_the_same_twice_byte_for_byte() {
    let config = Config::sized(2, 50, 150);
    let first = run(config);
    let second = run(config);
    assert!(first.violations.is_empty(), "{:#?}", first.violations);
    assert_eq!(
        (first.events, first.digest),
        (second.events, second.digest),
        "seed {}: the same seed ran differently",
        config.seed
    );
    assert_eq!(first.stats, second.stats);
}

/// A build profile: a seed runs the same in one profile only.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Build {
    Debug,
    Release,
}

impl Build {
    /// The profile of this build.
    fn now() -> Self {
        if cfg!(debug_assertions) {
            Self::Debug
        } else {
            Self::Release
        }
    }
}

/// The seeds that found bugs, with the agents and the lands each ran, and the build profile
/// each ran in: each is a test, in that profile.
const FOUND: &[(u64, usize, usize, Build)] = &[
    // One copy of a codemod's land refused for its clash, a later copy landed by the
    // resolution the server learned in between; the agent took that for a broken rule.
    (7, 100, 400, Build::Debug),
    // A power cut took back the settling of a refused land, and the agent sent the refused
    // stack again, which a learned resolution settled; the model held it refused for good.
    (3, 100, 400, Build::Debug),
    // The tools changed and changed back since a stack's base: the land rightly took the
    // stack's side with nothing to merge, and the model called it a lost update.
    (108, 200, 2_000, Build::Release),
    // One round landed a settling land whose file taught a clash settled one way, then a
    // land whose same clash, its sides swapped, the resolution learned before settled the
    // other way; the server learned the new one before the round was checked, and the model
    // replayed the land with it.
    (116, 200, 2_000, Build::Release),
];

#[test]
fn the_seeds_that_found_bugs_keep_the_rules() {
    for &(seed, agents, lands, build) in FOUND {
        if build != Build::now() {
            continue;
        }
        let config = Config {
            seed,
            agents,
            lands,
            faults: true,
            group: false,
            until_known: false,
        };
        checked(config);
    }
}

#[test]
#[ignore = "five thousand lands, for a scheduled job in release"]
fn at_full_size() {
    let seed = std::env::var("URD_LAND_DST_SEED")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(SEED);
    let config = Config::sized(seed, AGENTS, FULL);
    let outcome = checked(config);
    did_enough(config, &outcome.stats);
}

#[test]
#[ignore = "many seeds, for a scheduled job: URD_LAND_DST_SEEDS sets how many"]
fn a_sweep_of_seeds() {
    let seeds: u64 = std::env::var("URD_LAND_DST_SEEDS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(20);
    for seed in 100..100 + seeds {
        // Every other seed over a group.
        let config = Config {
            group: seed % 2 == 1,
            ..Config::sized(seed, 200, 2_000)
        };
        let outcome = checked(config);
        did_enough(config, &outcome.stats);
    }
}

#[test]
#[ignore = "runs alone the seed that URD_LAND_DST_SEED names"]
fn replay() {
    let seed = std::env::var("URD_LAND_DST_SEED")
        .expect("URD_LAND_DST_SEED names the seed to run")
        .parse()
        .expect("a seed is a number");
    // As the run in CI, whose command it is; a seed of the sweep runs the same up to its
    // last land, and may go on after it.
    checked(Config::sized(seed, AGENTS, LANDS).until_known());
}
