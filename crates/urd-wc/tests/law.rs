//! The law of the cache: a cache changes nothing but the cost. For generated trees, edits
//! and bases, in the simulation, a status with any cache that an earlier status left gives
//! the changes and the problems of a status with an empty cache.
//!
//! The bases change between statuses: a commit makes the base what the disk holds, and a
//! status may be against an older commit instead of the head. Bases in memory give the same
//! token to the directories they share, as trees in a store do. The edits are of every sort:
//! contents, the executable bit alone, a file replaced by a directory and back, names added
//! and removed, ignore files written, a directory emptied, links. The machine gives files
//! ids or not, has the executable bit or not, keeps times of one or two seconds, and the
//! status takes the file system's clock or not, on a system that can sync a whole file
//! system or not.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

mod support;

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

use proptest::prelude::*;
use urd_env::sim::SimBuilder;
use urd_env::{EntryKind, Env, Fs};
use urd_wc::{ExcludeNothing, MemBase, Options, StatCache, Status};

use support::{Wc, epoch, oracle, remove_tree, sim_wc};

/// The paths the edits touch: files, directories, or both in turn.
const PATHS: [&str; 9] = ["a", "b", "d/a", "d/b", "d/e/a", "e", "e/f", "l", "d/e"];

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
const IGNORE_TEXTS: [&[u8]; 7] = [
    b"",
    b"a\n",
    b"*\n!b\n",
    b"e/\n",
    b"f\n/l\n",
    b"# a\nb\n",
    b"\xff\n",
];

/// The directories that an edit empties.
const DIRS: [&str; 3] = ["d", "e", "d/e"];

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
    /// Writes an ignore file, or removes it.
    Ignore(usize, Option<usize>),
    /// Removes everything in a directory, and leaves it.
    Empty(usize),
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
        1 => (0..IGNORE_DIRS.len(), proptest::option::of(0..IGNORE_TEXTS.len()))
            .prop_map(|(d, t)| Edit::Ignore(d, t)),
        1 => (0..DIRS.len()).prop_map(Edit::Empty),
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
struct Setup {
    ids: bool,
    executable_bit: bool,
    two_seconds: bool,
    /// Whether statuses take the file system's clock, and whether it can be synced.
    clock: Option<bool>,
}

fn setup() -> impl Strategy<Value = Setup> {
    (
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        proptest::option::of(any::<bool>()),
    )
        .prop_map(|(ids, executable_bit, two_seconds, clock)| Setup {
            ids,
            executable_bit,
            two_seconds,
            clock,
        })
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
        Edit::Ignore(dir, text) => {
            let at = wc.at(IGNORE_DIRS[dir]).join(".urdignore");
            match text {
                Some(text) => fs
                    .create_dir_all(at.parent().unwrap())
                    .and_then(|()| support::write_file(fs, &at, IGNORE_TEXTS[text])),
                None => fs.remove_file(&at),
            }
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

/// Runs the case on a machine of `setup`: rounds of edits, each followed by what `then`
/// says, with a status that takes the cache an earlier status left that `pick` chooses,
/// and one with an empty cache. Returns what disagreed.
fn run(setup: Setup, first: Vec<Edit>, rounds: Vec<(Vec<Edit>, Then, usize)>) -> Vec<String> {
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
        let mut caches = vec![StatCache::new()];
        for (round, (edits, then, pick)) in rounds.iter().enumerate() {
            for edit in edits {
                apply(&wc, edit).await;
            }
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
            let mut cache = caches[pick % caches.len()].clone();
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
                    "round {round} ({then:?}, cache {}): with the cache\n{}\nwithout\n{}",
                    pick % caches.len(),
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
            caches.push(cache);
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
            (prop::collection::vec(edit(), 0..8), then(), any::<usize>()),
            1..8,
        ),
    ) {
        let found = run(setup, first, rounds);
        prop_assert!(found.is_empty(), "{}", found.join("\n"));
    }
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
        (vec![], Then::Commit, 0),
        (vec![Edit::Wait(3)], Then::Head, 1),
        (vec![], Then::Head, 2),
        (vec![Edit::Executable(2, true)], Then::Head, 3),
        (vec![Edit::Write(1, 1), Edit::Wait(3)], Then::Head, 4),
        (vec![Edit::Remove(4), Edit::Write(8, 5)], Then::Older(0), 5),
        (vec![Edit::Wait(3)], Then::Commit, 6),
        (vec![Edit::Empty(1), Edit::Wait(3)], Then::Head, 7),
        (vec![Edit::Ignore(0, Some(2))], Then::Older(1), 8),
        (vec![Edit::Wait(3)], Then::Head, 3),
        (vec![], Then::Head, 2),
    ];
    for ids in [true, false] {
        for clock in [None, Some(true), Some(false)] {
            let setup = Setup {
                ids,
                executable_bit: true,
                two_seconds: false,
                clock,
            };
            let found = run(setup, first.clone(), rounds.clone());
            assert!(found.is_empty(), "{setup:?}: {}", found.join("\n"));
        }
    }
}
