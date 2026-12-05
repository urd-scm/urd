//! The cache file: a shortcut, never a source of truth. Missing, cut short, damaged or
//! foreign, it is an empty cache; a crash while it is saved leaves the old one or the new.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

mod support;

use std::io;
use std::path::{Path, PathBuf};

use urd_env::sim::{DiskFaults, SimBuilder, SimEnv};
use urd_env::{Env, File, Fs, OpenOptions};
use urd_wc::{Bug, ExcludeNothing, StatCache};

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

    // With the deliberate bug, a file cut short keeps what came before the cut.
    put(&wc.env, &path, &good[..good.len() - 40]);
    let partial = StatCache::load_with_bug(&wc.env, &path, Bug::TrustDamagedCache)
        .await
        .unwrap();
    assert_eq!(partial.len(), 2);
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

/// What `load` finds after the power is cut `steps` steps into a save of a new cache over
/// an old one, with `bug`; and the two caches.
fn crash_during_save(steps: u64, bug: Bug) -> (StatCache, StatCache, StatCache) {
    let mut machine = Machine::new(SimBuilder::new(steps));
    let path = PathBuf::from("/wc/.urd/cache");
    let at = path.clone();
    let (old, new) = machine.run(move |env: SimEnv| async move {
        let wc = sim_wc(env);
        wc.mkdir(".urd");
        let old = some_cache(&wc).await;
        old.save(&wc.env, &at).await.unwrap();
        wc.write("e", b"e");
        let mut new = old.clone();
        wc.status(&base(&[]), &ExcludeNothing, &mut new).await;
        assert_ne!(new, old);
        (old, new)
    });
    // Slow syncs, so that the save spans several steps of the simulation.
    machine.set_faults(DiskFaults {
        min_sync_latency: std::time::Duration::from_millis(25),
        max_sync_latency: std::time::Duration::from_millis(25),
        ..DiskFaults::default()
    });
    let (saving, at) = (new.clone(), path.clone());
    machine.start(move |env: SimEnv| async move {
        saving.save_with_bug(&env, &at, bug).await.unwrap();
    });
    for _ in 0..steps {
        machine.sim.step().unwrap();
    }
    machine.crash();
    let found =
        machine.run(move |env: SimEnv| async move { StatCache::load(&env, &path).await.unwrap() });
    (old, new, found)
}

#[test]
fn a_crash_during_a_save_leaves_the_old_cache_or_the_new() {
    let mut seen = (false, false);
    for steps in 0..12 {
        let (old, new, found) = crash_during_save(steps, Bug::None);
        assert!(found == old || found == new, "after {steps} steps");
        seen.0 |= found == old;
        seen.1 |= found == new;
    }
    assert_eq!(
        seen,
        (true, true),
        "the crashes fell on both sides of the rename"
    );
    let lost = (0..12).any(|steps| {
        let (old, new, found) = crash_during_save(steps, Bug::SaveWithoutSync);
        found != old && found != new
    });
    assert!(
        lost,
        "a save that doesn't sync before its rename went unseen"
    );
}
