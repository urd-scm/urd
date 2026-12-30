//! For random trees and random edits, on a disk with one-second times: a status with any
//! cache it wrote itself earlier equals a status with an empty cache, and both equal the
//! comparison of the tests, which reads every file.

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
use urd_types::changeset::FileKind;
use urd_wc::{ExcludeNothing, FileState, MemBase, StatCache};

use support::{Wc, epoch, oracle, remove_tree, sim_wc};

/// The paths the edits touch: files, directories, or both in turn.
const PATHS: [&str; 8] = ["a", "b", "d/a", "d/b", "d/e/a", "e", "e/f", "l"];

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
        3 => (0..WAITS.len()).prop_map(Edit::Wait),
    ]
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
        Edit::Wait(wait) => {
            tokio::time::sleep(WAITS[wait]).await;
            Ok(())
        }
    };
}

/// The base: some of the files that the first edits made, some with other contents.
fn base_from(
    truth: &std::collections::BTreeMap<urd_types::path::RepoPath, FileState>,
    pick: u64,
) -> MemBase {
    let mut base = MemBase::new();
    for (i, (path, state)) in truth.iter().enumerate() {
        match (pick >> (2 * (i % 32))) & 3 {
            0 => {}
            1 => {
                let other = FileState::of(b"other", FileKind::Regular);
                base.insert(path.clone(), other).unwrap();
            }
            _ => base.insert(path.clone(), *state).unwrap(),
        }
    }
    base
}

/// Runs the case: the first edits, a base from them, then rounds of edits, each followed
/// by a status with the cache kept since the start, one with an empty cache, and the
/// comparison. Returns what disagreed.
fn run(first: Vec<Edit>, pick: u64, rounds: Vec<Vec<Edit>>) -> Vec<String> {
    let found = Rc::new(RefCell::new(Vec::new()));
    let out = found.clone();
    let mut sim = SimBuilder::new(pick)
        .epoch(epoch())
        .mtime_granularity(Duration::from_secs(1))
        .tick(Duration::from_millis(100))
        .duration(Duration::from_hours(24))
        .build();
    sim.client("c", move |env| async move {
        let wc = sim_wc(env);
        for edit in &first {
            apply(&wc, edit).await;
        }
        let fs = wc.env.fs().clone();
        let empty = MemBase::new();
        let truth = oracle::truth(&fs, &wc.root, &empty, &ExcludeNothing, ".urd").unwrap();
        let base = base_from(&truth, pick);
        let mut cache = StatCache::new();
        for (round, edits) in rounds.iter().enumerate() {
            for edit in edits {
                apply(&wc, edit).await;
            }
            let cached = wc.status(&base, &ExcludeNothing, &mut cache).await;
            let fresh = wc
                .status(&base, &ExcludeNothing, &mut StatCache::new())
                .await;
            let truth = oracle::truth(&fs, &wc.root, &base, &ExcludeNothing, ".urd").unwrap();
            let expected = oracle::changes(&base, &truth);
            if cached.changes != expected || fresh.changes != expected {
                out.borrow_mut().push(format!(
                    "round {round}: expected {expected:#?}\ncached {:#?}\nfresh {:#?}",
                    cached.changes, fresh.changes
                ));
            }
            if !cached.problems.is_empty() || !fresh.problems.is_empty() {
                out.borrow_mut()
                    .push(format!("round {round}: problems {:?}", cached.problems));
            }
        }
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
    found.take()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn a_cached_status_equals_an_uncached_one_and_the_truth(
        first in prop::collection::vec(edit(), 1..16),
        pick in any::<u64>(),
        rounds in prop::collection::vec(prop::collection::vec(edit(), 0..8), 1..6),
    ) {
        let found = run(first, pick, rounds);
        prop_assert!(found.is_empty(), "{}", found.join("\n"));
    }
}

#[test]
fn the_edits_reach_the_cases_that_matter() {
    // A fixed case: once `a` and `b`, of one size and one second, are settled and cached,
    // `b` is renamed over `a`; then `d/a` is written twice in one second around a status.
    let first = vec![Edit::Write(0, 1), Edit::Write(1, 2), Edit::Write(2, 4)];
    let rounds = vec![
        vec![Edit::Wait(3)],
        vec![Edit::Rename(1, 0)],
        vec![Edit::Wait(3), Edit::Overwrite(2, 3)],
        vec![Edit::Wait(1), Edit::Overwrite(2, 1), Edit::Wait(3)],
        vec![Edit::Link(1, 1), Edit::Executable(2, true)],
    ];
    let found = run(first, u64::MAX, rounds);
    assert!(found.is_empty(), "{}", found.join("\n"));
}
