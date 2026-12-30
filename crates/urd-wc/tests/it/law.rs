//! The law of the cache: a cache changes nothing but the cost. For generated trees, edits
//! and bases, in the simulation, a status with any cache that an earlier status left gives
//! the changes and the problems of a status with an empty cache.
//!
//! The bases change between statuses: a commit makes the base what the disk holds, and a
//! status may be against an older commit instead of the head. Bases in memory give the same
//! token to the directories they share, as trees in a store do. The edits are of every sort:
//! contents, the executable bit alone, a file replaced by a directory and back, names added
//! and removed, ignore files of both kinds written, a directory emptied, links, repositories
//! made in a directory and unmade. The machine gives files ids or not, has the executable bit
//! or not, keeps times of one or two seconds, and the status takes the file system's clock or
//! not, on a system that can sync a whole file system or not, and follows git's rules or not,
//! switched on and off between statuses, with patterns from outside the tree that change from
//! one status to the next.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

use proptest::prelude::*;
use urd_env::sim::SimBuilder;
use urd_env::{EntryKind, Env, Fs};
use urd_wc::ignore::Patterns;
use urd_wc::{ExcludeNothing, GitRules, MemBase, Options, StatCache, Status};

use support::{Wc, epoch, oracle, remove_tree, sim_wc};

/// The paths the edits touch: files, directories, or both in turn; one in git's directory.
const PATHS: [&str; 10] = [
    "a", "b", "d/a", "d/b", "d/e/a", "e", "e/f", "l", "d/e", ".git/a",
];

/// Contents, several of one length, so that sizes often agree.
const CONTENTS: [&[u8]; 6] = [
    b"",
    b"one",
    b"two",
    b"six",
    b"seventeen bytes!!",
    b"SEVENTEEN BYTES!!",
];

/// Link targets.
const TARGETS: [&str; 4] = ["a", "d", "../b", "nowhere"];

/// Where ignore files go, and what they hold: patterns of every sort, and bytes that are
/// not UTF-8.
const IGNORE_DIRS: [&str; 3] = ["", "d", "d/e"];
const IGNORE_TEXTS: [&[u8]; 10] = [
    b"",
    b"a\n",
    b"*\n!b\n",
    b"e/\n",
    b"f\n/l\n",
    b"# a\nb\n",
    b"\xff\n",
    b"n/\n",
    b"!a\n",
    b"e\n!d/\n",
];

/// The names of ignore files the edits write: Urd's own, and git's.
const IGNORE_NAMES: [&str; 2] = [".urdignore", ".gitignore"];

/// What the patterns from outside the tree hold, with git's rules.
const OUTSIDE_TEXTS: [&str; 7] = ["", "a\n", "/b\n", "d/a\n", "n/\n", "!a\n", "e/\n"];

/// The directories that an edit empties.
const DIRS: [&str; 3] = ["d", "e", "d/e"];

/// The directories where an edit makes a repository, or unmakes it.
const NESTS: [&str; 4] = ["d", "e", "d/e", "n"];

/// How a repository is made in a directory: Urd's, git's as a directory, or git's as a
/// file, as in a worktree.
const NEST_KINDS: usize = 3;

/// Waits between edits: none, within the second, past it, past the settle time.
const WAITS: [Duration; 4] = [
    Duration::ZERO,
    Duration::from_millis(300),
    Duration::from_secs(3),
    Duration::from_secs(130),
];

#[derive(Clone, Debug)]
enum Edit {
    /// Writes a whole file, making its directories.
    Write(usize, usize),
    /// Writes over the start of a file, keeping its length if the content fits.
    Overwrite(usize, usize),
    Remove(usize),
    Rename(usize, usize),
    Link(usize, usize),
    Executable(usize, bool),
    /// Writes an ignore file of one of the two names, or removes it.
    Ignore(usize, usize, Option<usize>),
    /// Removes everything in a directory, and leaves it.
    Empty(usize),
    /// Makes a repository of one of the kinds in a directory, making the directory.
    Nest(usize, usize),
    /// Unmakes the repositories of a directory.
    Unnest(usize),
    Wait(usize),
}

fn edit() -> impl Strategy<Value = Edit> {
    let path = 0..PATHS.len();
    prop_oneof![
        3 => (path.clone(), 0..CONTENTS.len()).prop_map(|(p, c)| Edit::Write(p, c)),
        3 => (path.clone(), 0..CONTENTS.len()).prop_map(|(p, c)| Edit::Overwrite(p, c)),
        1 => path.clone().prop_map(Edit::Remove),
        2 => (path.clone(), path.clone()).prop_map(|(a, b)| Edit::Rename(a, b)),
        1 => (0..TARGETS.len(), path.clone()).prop_map(|(t, p)| Edit::Link(t, p)),
        1 => (path, any::<bool>()).prop_map(|(p, x)| Edit::Executable(p, x)),
        2 => (
            0..IGNORE_NAMES.len(),
            0..IGNORE_DIRS.len(),
            proptest::option::of(0..IGNORE_TEXTS.len())
        )
            .prop_map(|(n, d, t)| Edit::Ignore(n, d, t)),
        1 => (0..DIRS.len()).prop_map(Edit::Empty),
        1 => (0..NESTS.len(), 0..NEST_KINDS).prop_map(|(d, k)| Edit::Nest(d, k)),
        1 => (0..NESTS.len()).prop_map(Edit::Unnest),
        3 => (0..WAITS.len()).prop_map(Edit::Wait),
    ]
}

/// What happens after the edits of a round.
#[derive(Clone, Debug)]
enum Then {
    /// A status against the head.
    Head,
    /// A commit, then a status against the head, the new commit.
    Commit,
    /// A status against the commit this many back from the head.
    Older(usize),
}

fn then() -> impl Strategy<Value = Then> {
    prop_oneof![
        4 => Just(Then::Head),
        2 => Just(Then::Commit),
        2 => (0..4_usize).prop_map(Then::Older),
    ]
}

/// The machine of a case.
#[derive(Clone, Copy, Debug)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent facts of the machine, each a flag"
)]
struct Setup {
    ids: bool,
    executable_bit: bool,
    two_seconds: bool,
    /// Whether statuses take the file system's clock, and whether it can be synced.
    clock: Option<bool>,
    /// Whether statuses may follow git's rules: those of a round that gives patterns from
    /// outside the tree do, the others don't, as where the key is set and removed by hand.
    git: bool,
}

fn setup() -> impl Strategy<Value = Setup> {
    (
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        proptest::option::of(any::<bool>()),
        any::<bool>(),
    )
        .prop_map(|(ids, executable_bit, two_seconds, clock, git)| Setup {
            ids,
            executable_bit,
            two_seconds,
            clock,
            git,
        })
}

/// The patterns from outside the tree of a status, by their indices in [`OUTSIDE_TEXTS`]:
/// with git's rules, or none, without them.
type Outside = Option<(usize, usize)>;

fn outside() -> impl Strategy<Value = Outside> {
    proptest::option::weighted(0.8, (0..OUTSIDE_TEXTS.len(), 0..OUTSIDE_TEXTS.len()))
}

/// Applies `edit`, as a person would: what the system refuses is not done.
async fn apply<E: Env>(wc: &Wc<E>, edit: &Edit) {
    let fs = wc.env.fs();
    let _ = match *edit {
        Edit::Write(path, content) => {
            let at = wc.at(PATHS[path]);
            fs.create_dir_all(at.parent().unwrap())
                .and_then(|()| support::write_file(fs, &at, CONTENTS[content]))
        }
        Edit::Overwrite(path, content) => {
            support::overwrite_file(fs, &wc.at(PATHS[path]), CONTENTS[content])
        }
        Edit::Remove(path) => {
            let at = wc.at(PATHS[path]);
            if fs
                .metadata(&at)
                .is_ok_and(|found| found.kind == EntryKind::Dir)
            {
                remove_tree(fs, &at);
                Ok(())
            } else {
                fs.remove_file(&at)
            }
        }
        Edit::Rename(from, to) => fs.rename(&wc.at(PATHS[from]), &wc.at(PATHS[to])),
        Edit::Link(target, path) => fs.symlink(Path::new(TARGETS[target]), &wc.at(PATHS[path])),
        Edit::Executable(path, on) => fs.set_executable(&wc.at(PATHS[path]), on),
        Edit::Ignore(name, dir, text) => {
            let at = wc.at(IGNORE_DIRS[dir]).join(IGNORE_NAMES[name]);
            match text {
                Some(text) => fs
                    .create_dir_all(at.parent().unwrap())
                    .and_then(|()| support::write_file(fs, &at, IGNORE_TEXTS[text])),
                None => fs.remove_file(&at),
            }
        }
        Edit::Nest(dir, kind) => {
            let at = wc.at(NESTS[dir]);
            match kind {
                0 => fs
                    .create_dir_all(&at.join(".urd"))
                    .and_then(|()| support::write_file(fs, &at.join(".urd").join("x"), b"x")),
                1 => fs
                    .create_dir_all(&at.join(".git"))
                    .and_then(|()| support::write_file(fs, &at.join(".git").join("HEAD"), b"h")),
                _ => fs
                    .create_dir_all(&at)
                    .and_then(|()| support::write_file(fs, &at.join(".git"), b"gitdir: x\n")),
            }
        }
        Edit::Unnest(dir) => {
            let at = wc.at(NESTS[dir]);
            for name in [".urd", ".git"] {
                let path = at.join(name);
                match fs.metadata(&path).map(|found| found.kind) {
                    Ok(EntryKind::Dir) => remove_tree(fs, &path),
                    Ok(_) => {
                        let _ = fs.remove_file(&path);
                    }
                    Err(_) => {}
                }
            }
            Ok(())
        }
        Edit::Empty(dir) => {
            let at = wc.at(DIRS[dir]);
            if let Ok(entries) = fs.read_dir(&at) {
                for entry in entries {
                    let path = at.join(&entry.name);
                    if entry.kind == EntryKind::Dir {
                        remove_tree(fs, &path);
                    } else {
                        let _ = fs.remove_file(&path);
                    }
                }
            }
            Ok(())
        }
        Edit::Wait(wait) => {
            tokio::time::sleep(WAITS[wait]).await;
            Ok(())
        }
    };
}

/// The changes and the problems of `status`: what the law compares.
fn answer(status: &Status) -> String {
    format!("{:#?}\n{:#?}", status.changes, status.problems)
}

/// A round of a case: its edits, what follows them, which earlier cache the status takes,
/// and the patterns from outside the tree, with git's rules.
type Round = (Vec<Edit>, Then, usize, Outside);

/// The options of a status of a round, from `options`: git's rules with the patterns
/// `outside` from outside the tree, if `git`.
fn round_options(options: &Options, git: bool, outside: Outside) -> Options {
    let Some((exclude, global)) = outside.filter(|_| git) else {
        return options.clone();
    };
    let rules = GitRules::new()
        .with_patterns(Patterns::parse(OUTSIDE_TEXTS[exclude]))
        .with_patterns(Patterns::parse(OUTSIDE_TEXTS[global]));
    options.clone().with_git_rules(rules)
}

/// Runs the case on a machine of `setup`: rounds of edits, each followed by what `then`
/// says, with a status that takes the cache an earlier status left that `pick` chooses,
/// and one with an empty cache. Returns what disagreed.
fn run(setup: Setup, first: Vec<Edit>, rounds: Vec<Round>) -> Vec<String> {
    let found = Rc::new(RefCell::new(Vec::new()));
    let out = found.clone();
    let grain = Duration::from_secs(if setup.two_seconds { 2 } else { 1 });
    let mut sim = SimBuilder::new(u64::from(setup.ids) + 2 * u64::from(setup.two_seconds))
        .epoch(epoch())
        .mtime_granularity(grain)
        .file_ids(setup.ids)
        .executable_bit(setup.executable_bit)
        .sync_fs(setup.clock != Some(false))
        .tick(Duration::from_millis(100))
        .duration(Duration::from_hours(24))
        .build();
    sim.client("c", move |env| async move {
        let mut wc = sim_wc(env);
        wc.mkdir(".urd");
        let options = match setup.clock {
            Some(_) => Options::default().with_clock_file(Path::new("/wc/.urd/clock")),
            None => Options::default(),
        };
        wc.options = options.clone();
        for edit in &first {
            apply(&wc, edit).await;
        }
        let fs = wc.env.fs().clone();
        // The commits, the head last.
        let mut commits = vec![MemBase::new()];
        // Every cache a status left.
        let mut kept = vec![StatCache::new()];
        for (round, (edits, then, pick, outside)) in rounds.iter().enumerate() {
            for edit in edits {
                apply(&wc, edit).await;
            }
            let options = round_options(&options, setup.git, *outside);
            let (base, head) = match *then {
                Then::Head => (commits[commits.len() - 1].clone(), true),
                Then::Commit => {
                    let all =
                        oracle::truth(&fs, &wc.root, &MemBase::new(), &ExcludeNothing, ".urd")
                            .unwrap();
                    let Ok(base) = MemBase::from_files(all) else {
                        continue;
                    };
                    commits.push(base.clone());
                    (base, true)
                }
                Then::Older(back) => (
                    commits[commits.len() - 1 - back.min(commits.len() - 1)].clone(),
                    false,
                ),
            };
            let options = if head {
                options.clone().against_head()
            } else {
                options.clone()
            };
            let mut cache = kept[pick % kept.len()].clone();
            let cached = urd_wc::status(
                &wc.env,
                &wc.root,
                &base,
                &ExcludeNothing,
                &mut cache,
                &options,
            )
            .await
            .unwrap();
            let fresh = urd_wc::status(
                &wc.env,
                &wc.root,
                &base,
                &ExcludeNothing,
                &mut StatCache::new(),
                &options,
            )
            .await
            .unwrap();
            if answer(&cached) != answer(&fresh) {
                out.borrow_mut().push(format!(
                    "round {round} ({then:?}, cache {}, outside {outside:?}): with the \
                     cache\n{}\nwithout\n{}",
                    pick % kept.len(),
                    answer(&cached),
                    answer(&fresh)
                ));
            }
            // Through its file, now and then, as a command would keep it.
            if round % 3 == 2 {
                let path = Path::new("/wc/.urd/cache");
                cache.save(&wc.env, path).await.unwrap();
                cache = StatCache::load(&wc.env, path).await.unwrap();
            }
            kept.push(cache);
        }
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
    found.take()
}

/// The cases the law is tried on: `URD_WC_LAW_CASES`, or 64.
fn cases() -> u32 {
    std::env::var("URD_WC_LAW_CASES")
        .ok()
        .and_then(|cases| cases.parse().ok())
        .unwrap_or(64)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(cases()))]

    #[test]
    fn a_status_with_any_earlier_cache_answers_as_one_with_none(
        setup in setup(),
        first in prop::collection::vec(edit(), 1..16),
        rounds in prop::collection::vec(
            (prop::collection::vec(edit(), 0..8), then(), any::<usize>(), outside()),
            1..8,
        ),
    ) {
        let found = run(setup, first, rounds);
        prop_assert!(found.is_empty(), "{}", found.join("\n"));
    }
}

#[test]
fn the_edits_reach_the_cases_of_git_s_rules_and_nested_repositories() {
    // Settled and recorded level with git's rules; then a repository made in a directory
    // the base holds, and in a new one, left out or not; git's ignore files written; the
    // patterns from outside the tree changed between statuses; each time against the head,
    // a commit, and an older commit.
    let first = vec![
        Edit::Write(0, 1),
        Edit::Write(2, 2),
        Edit::Write(4, 4),
        Edit::Write(9, 3),
        Edit::Ignore(1, 0, Some(1)),
        Edit::Wait(3),
    ];
    let rounds = vec![
        (vec![], Then::Commit, 0, Some((0, 1))),
        (vec![Edit::Wait(3)], Then::Head, 1, Some((0, 1))),
        (vec![], Then::Head, 2, Some((0, 1))),
        (vec![], Then::Head, 3, Some((0, 0))),
        (
            vec![Edit::Nest(0, 0), Edit::Wait(3)],
            Then::Head,
            4,
            Some((0, 1)),
        ),
        (vec![Edit::Nest(3, 2)], Then::Head, 5, Some((4, 0))),
        // The key taken out, then set again: no git's rules for a status.
        (vec![], Then::Head, 6, None),
        (vec![], Then::Head, 7, Some((0, 0))),
        (
            vec![Edit::Unnest(0), Edit::Wait(3)],
            Then::Older(0),
            7,
            Some((0, 1)),
        ),
        (
            vec![Edit::Nest(1, 1), Edit::Ignore(1, 0, Some(3))],
            Then::Head,
            8,
            Some((3, 0)),
        ),
        (vec![Edit::Wait(3)], Then::Commit, 9, Some((0, 0))),
        (vec![], Then::Head, 3, None),
        (vec![], Then::Head, 3, Some((2, 5))),
    ];
    for git in [true, false] {
        for ids in [true, false] {
            let setup = Setup {
                ids,
                executable_bit: true,
                two_seconds: false,
                clock: None,
                git,
            };
            let found = run(setup, first.clone(), rounds.clone());
            assert!(found.is_empty(), "{setup:?}: {}", found.join("\n"));
        }
    }
}

#[test]
fn an_ignore_file_not_in_utf_8_is_a_problem_with_a_cache_that_saw_none() {
    // A status with no ignore file; then Urd's ignore file written in bytes that are not
    // UTF-8, and git's beside it, ignoring everything but one name; a status with git's rules
    // takes the cache of the first.
    let setup = Setup {
        ids: false,
        executable_bit: false,
        two_seconds: false,
        clock: None,
        git: true,
    };
    let first = vec![Edit::Executable(0, false)];
    let rounds = vec![
        (vec![], Then::Head, 0, None),
        (
            vec![Edit::Ignore(0, 0, Some(6)), Edit::Ignore(1, 0, Some(2))],
            Then::Head,
            1,
            Some((0, 0)),
        ),
    ];
    let found = run(setup, first, rounds);
    assert!(found.is_empty(), "{}", found.join("\n"));
}

#[test]
fn the_edits_reach_the_cases_that_matter() {
    // Settled and recorded level; then the executable bit alone, a name added, a file
    // replaced by a directory, a directory emptied, and an ignore file that hides a file the
    // base lacks; each time against the head, a commit, and an older commit.
    let first = vec![
        Edit::Write(0, 1),
        Edit::Write(2, 2),
        Edit::Write(4, 4),
        Edit::Write(6, 3),
        Edit::Wait(3),
    ];
    let rounds = vec![
        (vec![], Then::Commit, 0, None),
        (vec![Edit::Wait(3)], Then::Head, 1, None),
        (vec![], Then::Head, 2, None),
        (vec![Edit::Executable(2, true)], Then::Head, 3, None),
        (vec![Edit::Write(1, 1), Edit::Wait(3)], Then::Head, 4, None),
        (
            vec![Edit::Remove(4), Edit::Write(8, 5)],
            Then::Older(0),
            5,
            None,
        ),
        (vec![Edit::Wait(3)], Then::Commit, 6, None),
        (vec![Edit::Empty(1), Edit::Wait(3)], Then::Head, 7, None),
        (vec![Edit::Ignore(0, 0, Some(2))], Then::Older(1), 8, None),
        (vec![Edit::Wait(3)], Then::Head, 3, None),
        (vec![], Then::Head, 2, None),
    ];
    for ids in [true, false] {
        for clock in [None, Some(true), Some(false)] {
            let setup = Setup {
                ids,
                executable_bit: true,
                two_seconds: false,
                clock,
                git: false,
            };
            let found = run(setup, first.clone(), rounds.clone());
            assert!(found.is_empty(), "{setup:?}: {}", found.join("\n"));
        }
    }
}
