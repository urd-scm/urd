//! The cache file: a shortcut, never a source of truth. Missing, cut short, damaged or
//! foreign, it is an empty cache; a save syncs nothing, and a crash while it is saved leaves
//! the old one or the new, or after a power cut, also none, of another boot all the same.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use urd_env::sim::{DiskFaults, SimBuilder, SimEnv};
use urd_env::{Env, File, Fs, OpenOptions};
use urd_wc::{Bug, ExcludeNothing, Options, StatCache};

use support::{Machine, Wc, base, file, in_sim, sim_wc, with_real_wc};

/// A cache that describes three files of `wc`.
async fn some_cache<E: Env>(wc: &Wc<E>) -> StatCache {
    wc.write("a", b"a");
    wc.write("d/b", b"b");
    wc.write("d/c", b"c");
    let mut cache = StatCache::new();
    let old = base(&[("a", file(b"a"))]);
    wc.status(&old, &ExcludeNothing, &mut cache).await;
    assert_eq!(cache.len(), 3);
    cache
}

/// Writes `bytes` to the file at `path`, replacing it.
fn put<E: Env>(env: &E, path: &Path, bytes: &[u8]) {
    let options = OpenOptions {
        truncate: true,
        ..OpenOptions::create()
    };
    let file = env.fs().open(path, &options).unwrap();
    file.write_all_at(bytes, 0).unwrap();
}

fn get<E: Env>(env: &E, path: &Path) -> Vec<u8> {
    let file = env.fs().open(path, &OpenOptions::read_only()).unwrap();
    let mut bytes = vec![0; usize::try_from(file.len().unwrap()).unwrap()];
    file.read_exact_at(&mut bytes, 0).unwrap();
    bytes
}

/// Every damage to a saved cache file loads as an empty cache, on any `Env`.
async fn damage_is_an_empty_cache<E: Env>(wc: &Wc<E>) {
    let path = wc.at("cache");
    assert!(
        StatCache::load(&wc.env, &path).await.unwrap().is_empty(),
        "a missing file is an empty cache"
    );
    let cache = some_cache(wc).await;
    cache.save(&wc.env, &path).await.unwrap();
    assert_eq!(StatCache::load(&wc.env, &path).await.unwrap(), cache);
    let good = get(&wc.env, &path);

    let mut damaged: Vec<(String, Vec<u8>)> = Vec::new();
    for len in [
        0,
        1,
        8,
        12,
        20,
        good.len() / 2,
        good.len() - 32,
        good.len() - 1,
    ] {
        damaged.push((format!("cut at {len}"), good[..len].to_vec()));
    }
    for at in (0..good.len()).step_by(7) {
        let mut flipped = good.clone();
        flipped[at] ^= 0x01;
        damaged.push((format!("byte {at} flipped"), flipped));
    }
    let mut longer = good.clone();
    longer.extend_from_slice(b"more");
    damaged.push(("longer".to_owned(), longer));
    damaged.push(("foreign".to_owned(), b"not a cache at all".to_vec()));
    let mut other_version = good.clone();
    other_version[8] = 9;
    damaged.push(("of another version".to_owned(), other_version));
    damaged.push(("zeros".to_owned(), vec![0; good.len()]));

    for (what, bytes) in damaged {
        put(&wc.env, &path, &bytes);
        let loaded = StatCache::load(&wc.env, &path).await.unwrap();
        assert!(loaded.is_empty(), "{what}: {} entries", loaded.len());
    }

    // With the deliberate bug, a file cut short keeps the blocks before the cut: the root's,
    // of `a`, not that of `d`.
    put(&wc.env, &path, &good[..good.len() - 40]);
    let partial = StatCache::load_with_bug(&wc.env, &path, Bug::TrustDamagedCache)
        .await
        .unwrap();
    assert_eq!(partial.len(), 1);
}

#[test]
fn a_damaged_cut_or_foreign_file_is_an_empty_cache_in_the_simulation() {
    in_sim(SimBuilder::new(1), |env| async move {
        damage_is_an_empty_cache(&sim_wc(env)).await;
    });
}

#[test]
fn a_damaged_cut_or_foreign_file_is_an_empty_cache_on_the_real_disk() {
    with_real_wc(|wc| async move { damage_is_an_empty_cache(&wc).await });
}

#[test]
fn only_a_disk_error_is_an_error() {
    let mut machine = Machine::new(SimBuilder::new(1));
    machine.run(|env| async move {
        let wc = sim_wc(env);
        some_cache(&wc)
            .await
            .save(&wc.env, &wc.at("cache"))
            .await
            .unwrap();
        let not_a_file = StatCache::new().save(&wc.env, Path::new("/")).await;
        assert_eq!(not_a_file.unwrap_err().kind(), io::ErrorKind::InvalidInput);
    });
    machine.set_faults(DiskFaults {
        read_error: 1.0,
        ..DiskFaults::default()
    });
    machine.run(|env| async move {
        assert!(StatCache::load(&env, Path::new("/wc/cache")).await.is_err());
    });
}

/// What happened to a save of a new cache over an old one that the system had written back,
/// cut `steps` steps into it by a power cut (`power`) or by a restart of the process alone:
/// the two caches, what `load` found after, and what a status with it then read and
/// trusted of the files of the working copy, all unchanged since the old one.
struct Cut {
    old: StatCache,
    new: StatCache,
    found: StatCache,
    /// Whether the cache found was read in the machine's boot of the status after.
    same_boot: bool,
    read: u64,
    trusted: u64,
}

/// A working copy at `/wc` whose files settle in a second.
fn quick_wc(env: SimEnv) -> Wc<SimEnv> {
    let mut wc = sim_wc(env);
    wc.options = Options::default().with_settle(Duration::from_secs(1));
    wc
}

fn cut_during_save(steps: u64, power: bool) -> Cut {
    let mut machine = Machine::new(SimBuilder::new(steps));
    let path = PathBuf::from("/wc/.urd/cache");
    let at = path.clone();
    let (old, new) = machine.run(move |env: SimEnv| async move {
        let wc = quick_wc(env);
        wc.mkdir(".urd");
        // Long ago, and written back by the system: the files settle, and the cache of them.
        let settle = || async {
            tokio::time::sleep(Duration::from_secs(2)).await;
            support::sync_tree(wc.env.fs(), Path::new("/")).unwrap();
        };
        for path in ["a", "d/b", "d/c"] {
            wc.write(path, path.as_bytes());
        }
        settle().await;
        let mut old = StatCache::new();
        wc.status(&base(&[]), &ExcludeNothing, &mut old).await;
        old.save(&wc.env, &at).await.unwrap();
        wc.write("e", b"e");
        settle().await;
        let mut new = old.clone();
        wc.status(&base(&[]), &ExcludeNothing, &mut new).await;
        assert_eq!((old.len(), new.len()), (3, 4));
        (old, new)
    });
    // Slow operations, so that the save spans several steps of the simulation.
    machine.set_faults(DiskFaults {
        min_latency: Duration::from_millis(5),
        max_latency: Duration::from_millis(5),
        ..DiskFaults::default()
    });
    let (saving, at) = (new.clone(), path.clone());
    machine.start(move |env: SimEnv| async move {
        saving.save(&env, &at).await.unwrap();
    });
    for _ in 0..steps {
        machine.sim.step().unwrap();
    }
    if power {
        machine.crash();
    } else {
        machine.sim.restart(support::HOST).unwrap();
    }
    machine.set_faults(DiskFaults::default());
    let (found, same_boot, stats) = machine.run(move |env: SimEnv| async move {
        let found = StatCache::load(&env, &path).await.unwrap();
        let wc = quick_wc(env);
        let mut cache = found.clone();
        let status = wc.status(&base(&[]), &ExcludeNothing, &mut cache).await;
        (
            found.clone(),
            found.boot() == wc.env.boot().ok(),
            status.stats,
        )
    });
    Cut {
        old,
        new,
        found,
        same_boot,
        read: stats.read,
        trusted: stats.trusted,
    }
}

#[test]
fn a_power_cut_during_a_save_leaves_the_old_cache_the_new_or_none_and_none_vouches() {
    let (mut old, mut new, mut none) = (false, false, false);
    for steps in 0..16 {
        let cut = cut_during_save(steps, true);
        let found = &cut.found;
        assert!(
            *found == cut.old || *found == cut.new || found.is_empty(),
            "after {steps} steps"
        );
        // Whatever the file holds, it is of another boot, and vouches for nothing.
        assert!(!cut.same_boot, "after {steps} steps");
        assert_eq!((cut.read, cut.trusted), (4, 0), "after {steps} steps");
        old |= *found == cut.old;
        new |= *found == cut.new;
        none |= found.is_empty();
    }
    assert!(old && new, "the cuts fell on both sides of the rename");
    println!("seen: the old cache {old}, the new {new}, none {none}");
}

#[test]
fn a_crash_of_the_process_during_a_save_leaves_the_old_cache_or_the_new() {
    let mut seen = (false, false);
    for steps in 0..16 {
        let cut = cut_during_save(steps, false);
        assert!(
            cut.found == cut.old || cut.found == cut.new,
            "after {steps} steps"
        );
        // The same boot: it vouches for the files it describes, all unchanged.
        assert!(cut.same_boot);
        assert_eq!(cut.read + cut.trusted, 4, "after {steps} steps");
        assert!(cut.trusted >= 3, "after {steps} steps: {}", cut.trusted);
        seen.0 |= cut.found == cut.old;
        seen.1 |= cut.found == cut.new;
    }
    assert_eq!(
        seen,
        (true, true),
        "the cuts fell on both sides of the save"
    );
}

/// A save makes no sync: neither of its file nor of its directory.
#[test]
fn a_save_syncs_nothing() {
    let mut machine = Machine::new(SimBuilder::new(1));
    let cache = machine.run(|env: SimEnv| async move {
        let wc = sim_wc(env);
        wc.mkdir(".urd");
        some_cache(&wc).await
    });
    let start = machine.sim.trace().events().len();
    let saved = cache.clone();
    machine.run(move |env: SimEnv| async move {
        saved.save(&env, Path::new("/wc/.urd/cache")).await.unwrap();
    });
    let events: Vec<String> = machine.sim.trace().events()[start..]
        .iter()
        .map(|event| event.detail.replace('\\', "/"))
        .collect();
    assert!(
        events.iter().all(|event| !event.starts_with("sync")),
        "{events:#?}"
    );
    assert!(
        events
            .iter()
            .any(|event| event.starts_with("rename /wc/.urd/cache.tmp /wc/.urd/cache ")),
        "{events:#?}"
    );
    let loaded = machine.run(|env: SimEnv| async move {
        StatCache::load(&env, Path::new("/wc/.urd/cache"))
            .await
            .unwrap()
    });
    assert_eq!(loaded, cache);
}
