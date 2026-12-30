//! The stores of the regions of a repository: each in `regions/<id>/`, made by the first put
//! in its region and never by a read, its index under a prefix of its own, surviving a close
//! and a crash, read by a repository open for reading without a write; and the public
//! namespace as it was. A disk that fails fails the call, which says what failed.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use std::cell::Cell;
use std::error::Error as _;
use std::path::{Path, PathBuf};

use support::{HOST, Machine, in_sim, init, mark, open, repo};
use urd_env::sim::{DiskFaults, SimEnv};
use urd_env::{EntryKind, Env, File as _, Fs, OpenOptions};
use urd_local::{CallError, Local, OBJECT_INDEX_PREFIX, Options, REGION_INDEX_PREFIX, REGIONS_DIR};
use urd_meta::{KeyRange, MetaBackend};
use urd_store::contract;
use urd_store::{Namespace, ObjectBackend, Put, RegionId, StoreError, Stored};
use urd_types::object::ObjectType;

fn region(id: &str) -> Namespace {
    Namespace::Region(RegionId::new(id).unwrap())
}

/// A content of `len` bytes that depends on `n`.
fn content(n: u8, len: usize) -> (urd_types::Hash, Vec<u8>) {
    let bytes = vec![n; len];
    (ObjectType::Content.hash(&bytes), bytes)
}

/// Whether `path` is a directory on the disk of `env`.
fn is_dir(env: &SimEnv, path: &Path) -> bool {
    env.fs()
        .metadata(path)
        .is_ok_and(|found| found.kind == EntryKind::Dir)
}

/// How many keys of the metadata store start with `prefix`.
async fn keys_under<M: MetaBackend>(meta: &M, prefix: &[u8]) -> usize {
    meta.scan(KeyRange::prefix(prefix), 10_000)
        .await
        .unwrap()
        .value
        .len()
}

#[test]
fn a_repository_keeps_each_region_apart() {
    in_sim(1, |env| async move {
        let made = Cell::new(0);
        contract::check_regions(async || {
            made.set(made.get() + 1);
            let dir = PathBuf::from(format!("/r{}", made.get()));
            Local::init(env.clone(), &dir, Options::default())
                .await
                .unwrap()
        })
        .await
        .unwrap();
    });
}

#[test]
fn a_region_is_made_by_its_first_put_never_by_a_read() {
    let mut machine = Machine::new(2);
    machine.run(|env| async move {
        let local = init(&env).await.unwrap();
        let (id, bytes) = content(1, 300);
        let a = region("a");
        assert_eq!(local.get_in(&a, id).await.unwrap(), None);
        assert!(!local.has_in(&a, id).await.unwrap());
        assert_eq!(local.frame_in(&a, id).await.unwrap(), None);
        assert!(!is_dir(&env, &repo().join(REGIONS_DIR)));
        // A public put makes no region.
        local
            .put(ObjectType::Content, id, bytes.clone())
            .await
            .unwrap();
        assert!(!is_dir(&env, &repo().join(REGIONS_DIR)));
        assert_eq!(local.get_in(&a, id).await.unwrap(), None);
        assert_eq!(
            local
                .put_in(&a, ObjectType::Content, id, bytes.clone())
                .await
                .unwrap(),
            Put::Stored
        );
        assert!(is_dir(&env, &repo().join(REGIONS_DIR).join("a")));
        assert!(!is_dir(&env, &repo().join(REGIONS_DIR).join("b")));
        // A tree is refused in a region before anything is made.
        let tree = ObjectType::Tree.hash(b"t");
        let refused = local
            .put_in(&region("b"), ObjectType::Tree, tree, b"t".to_vec())
            .await;
        assert!(matches!(refused, Err(StoreError::NotInRegion { .. })));
        assert!(!is_dir(&env, &repo().join(REGIONS_DIR).join("b")));
        local.close().await.unwrap();
    });
}

#[test]
fn a_region_survives_a_close_with_its_index_under_its_own_prefix() {
    let mut machine = Machine::new(3);
    machine.run(|env| async move {
        let local = init(&env).await.unwrap();
        let (a, b) = (region("a"), region("b.2"));
        let objects: Vec<_> = (0..20).map(|n| content(n, 2000)).collect();
        for (n, (id, bytes)) in objects.iter().enumerate() {
            let ns = if n % 2 == 0 { &a } else { &b };
            local
                .put_in(ns, ObjectType::Content, *id, bytes.clone())
                .await
                .unwrap();
        }
        let (public, public_bytes) = content(99, 500);
        local
            .put(ObjectType::Content, public, public_bytes.clone())
            .await
            .unwrap();
        local.close().await.unwrap();

        let local = open(&env).await.unwrap();
        for (n, (id, bytes)) in objects.iter().enumerate() {
            let (ns, other) = if n % 2 == 0 { (&a, &b) } else { (&b, &a) };
            let stored = Stored {
                ty: ObjectType::Content,
                bytes: bytes.clone(),
            };
            assert_eq!(local.get_in(ns, *id).await.unwrap(), Some(stored));
            assert!(local.has_in(ns, *id).await.unwrap());
            assert!(!local.has_in(other, *id).await.unwrap());
            assert!(!local.has(*id).await.unwrap());
        }
        assert!(local.has(public).await.unwrap());
        assert!(!local.has_in(&a, public).await.unwrap());
        // Each index under its own prefix; the public one holds the public object alone.
        let meta = local.meta();
        assert!(keys_under(meta, &[REGION_INDEX_PREFIX, b"a/"].concat()).await > 0);
        assert!(keys_under(meta, &[REGION_INDEX_PREFIX, b"b.2/"].concat()).await > 0);
        let public_keys = keys_under(meta, OBJECT_INDEX_PREFIX).await;
        local.close().await.unwrap();
        assert!(public_keys > 0);
    });
}

#[test]
fn a_region_survives_a_crash() {
    let mut machine = Machine::new(4);
    let (id, bytes) = content(7, 3000);
    let kept = bytes.clone();
    machine.run(move |env| async move {
        let local = init(&env).await.unwrap();
        local
            .put_in(&region("a"), ObjectType::Content, id, kept)
            .await
            .unwrap();
        // Held open when the power goes: the store of the region never closed.
        std::mem::forget(local);
    });
    machine.crash();
    let found = machine.run(move |env| async move {
        // A reader repairs what the crash left, and reads the region's store, which scans
        // what follows its index's mark.
        let local = Local::open_reading(env.clone(), &repo(), Options::default())
            .await
            .unwrap();
        let read = local.get_in(&region("a"), id).await.unwrap();
        local.close().await.unwrap();
        let local = open(&env).await.unwrap();
        let again = local.get_in(&region("a"), id).await.unwrap();
        local.close().await.unwrap();
        assert_eq!(read, again);
        read
    });
    assert_eq!(
        found,
        Some(Stored {
            ty: ObjectType::Content,
            bytes
        })
    );
}

#[test]
fn a_repository_open_for_reading_reads_a_region_and_writes_nothing() {
    let mut machine = Machine::new(5);
    let (id, bytes) = content(3, 1000);
    let expected = Stored {
        ty: ObjectType::Content,
        bytes: bytes.clone(),
    };
    let found = machine.run(move |env| async move {
        let local = init(&env).await.unwrap();
        local
            .put_in(&region("a"), ObjectType::Content, id, bytes.clone())
            .await
            .unwrap();
        local.close().await.unwrap();
        mark(&env, "/before");
        let local = Local::open_reading(env.clone(), &repo(), Options::default())
            .await
            .unwrap();
        let found = local.get_in(&region("a"), id).await.unwrap();
        // A region never made is read as empty, and not made.
        assert_eq!(local.get_in(&region("b"), id).await.unwrap(), None);
        let refused = local
            .put_in(&region("a"), ObjectType::Content, id, bytes)
            .await
            .unwrap_err();
        let StoreError::Failed(cause) = &refused else {
            panic!("{refused:?}");
        };
        assert!(matches!(
            cause.downcast_ref::<CallError>(),
            Some(CallError::ReadOnly)
        ));
        local.close().await.unwrap();
        mark(&env, "/after");
        assert!(!is_dir(&env, &repo().join(REGIONS_DIR).join("b")));
        found
    });
    assert_eq!(found, Some(expected));
    let events = machine.disk_events(0);
    let at = |name: &str| support::find(&events, 0, &format!("create_dir_all {name}")).unwrap();
    let written: Vec<&String> = events[at("/before")..at("/after")]
        .iter()
        .filter(|event| {
            [
                "write ",
                "set_len ",
                "sync ",
                "sync_dir ",
                "rename ",
                "remove_",
            ]
            .iter()
            .any(|word| event.starts_with(word))
        })
        .collect();
    assert_eq!(written, Vec::<&String>::new());
}

#[test]
fn a_closed_repository_fails_calls_in_a_region() {
    let mut machine = Machine::new(6);
    machine.run(|env| async move {
        let local = init(&env).await.unwrap();
        let (id, bytes) = content(1, 10);
        local
            .put_in(&region("a"), ObjectType::Content, id, bytes.clone())
            .await
            .unwrap();
        local.close().await.unwrap();
        for error in [
            local.get_in(&region("a"), id).await.unwrap_err(),
            local.has_in(&region("b"), id).await.unwrap_err(),
            local
                .put_in(&region("c"), ObjectType::Content, id, bytes)
                .await
                .unwrap_err(),
        ] {
            let StoreError::Failed(cause) = &error else {
                panic!("{error:?}");
            };
            assert!(
                matches!(cause.downcast_ref::<CallError>(), Some(CallError::Closed)),
                "{error:?}"
            );
        }
    });
}

#[test]
fn a_repository_that_defers_makes_a_region_durable_at_its_barrier() {
    let mut machine = Machine::new(7);
    let (id, bytes) = content(5, 4000);
    let kept = bytes.clone();
    machine.run(move |env| async move {
        let options = Options::default().with_defer(true);
        let local = Local::init(env.clone(), &repo(), options).await.unwrap();
        local
            .put_in(&region("a"), ObjectType::Content, id, kept)
            .await
            .unwrap();
        local.barrier().await.unwrap();
        std::mem::forget(local);
    });
    machine.crash();
    let found = machine.run(move |env| async move {
        let local = open(&env).await.unwrap();
        let found = local.get_in(&region("a"), id).await.unwrap();
        local.close().await.unwrap();
        found
    });
    assert_eq!(
        found,
        Some(Stored {
            ty: ObjectType::Content,
            bytes
        })
    );
}

#[test]
fn a_drop_in_a_repository_that_defers_makes_what_came_before_it_durable_first() {
    let mut machine = Machine::new(9);
    let (id, bytes) = content(6, 2000);
    let kept = bytes.clone();
    machine.run(move |env| async move {
        let options = Options::default().with_defer(true);
        let local = Local::init(env.clone(), &repo(), options).await.unwrap();
        local
            .put_in(&region("a"), ObjectType::Content, id, kept.clone())
            .await
            .unwrap();
        local.barrier().await.unwrap();
        // What a removal writes before it drops the region: its contents copied out, and a
        // record that the region is gone.
        local.put(ObjectType::Content, id, kept).await.unwrap();
        local
            .set_record(b"gone/a".to_vec(), b"yes".to_vec())
            .await
            .unwrap();
        local
            .drop_region(&RegionId::new("a").unwrap())
            .await
            .unwrap();
        // A power cut: no barrier, no close.
        std::mem::forget(local);
    });
    machine.crash();
    let (public, record, held) = machine.run(move |env| async move {
        let local = open(&env).await.unwrap();
        let public = local.get(id).await.unwrap();
        let record = local.record(b"gone/a").await.unwrap();
        let held = local.regions_held().await.unwrap();
        local.close().await.unwrap();
        (public, record, held)
    });
    // What came before the drop is there (had it been lost, the region would be back in the
    // record without its folder), and the drop answered is whole.
    assert!(held.is_empty(), "{held:?}");
    assert_eq!(record, Some(b"yes".to_vec()));
    assert_eq!(
        public,
        Some(Stored {
            ty: ObjectType::Content,
            bytes
        })
    );
}

#[test]
fn a_dropped_region_leaves_no_folder_no_index_and_no_record() {
    let mut machine = Machine::new(8);
    machine.run(|env| async move {
        let local = init(&env).await.unwrap();
        let (a, b) = (region("a"), region("b"));
        let Namespace::Region(id_a) = a.clone() else {
            unreachable!()
        };
        let objects: Vec<_> = (0..6).map(|n| content(n, 1500)).collect();
        for (id, bytes) in &objects {
            for ns in [&a, &b] {
                local
                    .put_in(ns, ObjectType::Content, *id, bytes.clone())
                    .await
                    .unwrap();
            }
        }
        let record = [&urd_store::region_records_prefix(&id_a)[..], b"info/1/x"].concat();
        local
            .set_record(record.clone(), b"held".to_vec())
            .await
            .unwrap();
        assert_eq!(
            local.regions_held().await.unwrap(),
            [RegionId::new("a").unwrap(), RegionId::new("b").unwrap()]
        );
        local.drop_region(&id_a).await.unwrap();
        let dir = repo().join(REGIONS_DIR);
        assert!(!is_dir(&env, &dir.join("a")));
        assert!(!is_dir(&env, &dir.join(".a")));
        assert!(is_dir(&env, &dir.join("b")));
        let meta = local.meta();
        assert_eq!(
            keys_under(meta, &[REGION_INDEX_PREFIX, b"a/"].concat()).await,
            0
        );
        assert_eq!(local.record(&record).await.unwrap(), None);
        local.close().await.unwrap();

        let local = open(&env).await.unwrap();
        assert_eq!(
            local.regions_held().await.unwrap(),
            [RegionId::new("b").unwrap()]
        );
        for (id, _) in &objects {
            assert!(!local.has_in(&a, *id).await.unwrap());
            assert!(local.has_in(&b, *id).await.unwrap());
        }
        // Made again by a put, empty but for it.
        let (id, bytes) = &objects[0];
        local
            .put_in(&a, ObjectType::Content, *id, bytes.clone())
            .await
            .unwrap();
        assert!(!local.has_in(&a, objects[1].0).await.unwrap());
        local.close().await.unwrap();
    });
}

#[test]
fn a_drop_stopped_half_way_is_named_held_and_finished_by_a_drop_again() {
    let mut machine = Machine::new(9);
    machine.run(|env| async move {
        let local = init(&env).await.unwrap();
        let (a, id_a) = (region("a"), RegionId::new("a").unwrap());
        let (id, bytes) = content(4, 2000);
        local
            .put_in(&a, ObjectType::Content, id, bytes)
            .await
            .unwrap();
        local.close().await.unwrap();
        // Stopped once the folder was set aside: named by the folder and the keys.
        let dir = repo().join(REGIONS_DIR);
        env.fs().rename(&dir.join("a"), &dir.join(".a")).unwrap();
        let local = open(&env).await.unwrap();
        assert_eq!(
            local.regions_held().await.unwrap(),
            std::slice::from_ref(&id_a)
        );
        assert!(!local.has_in(&a, id).await.unwrap());
        local.drop_region(&id_a).await.unwrap();
        assert!(!is_dir(&env, &dir.join(".a")));
        assert_eq!(
            keys_under(local.meta(), &[REGION_INDEX_PREFIX, b"a/"].concat()).await,
            0
        );
        assert_eq!(local.regions_held().await.unwrap(), Vec::<RegionId>::new());
        local.close().await.unwrap();
    });
}

#[test]
fn a_region_never_put_into_is_dropped_as_it_is_whether_or_not_another_was() {
    let mut machine = Machine::new(10);
    machine.run(|env| async move {
        // No region was ever made: there is no folder of regions.
        let local = init(&env).await.unwrap();
        let (id_a, id_b) = (RegionId::new("a").unwrap(), RegionId::new("b").unwrap());
        local.drop_region(&id_a).await.unwrap();
        assert!(!is_dir(&env, &repo().join(REGIONS_DIR)));
        // Another was: its store stays.
        let (id, bytes) = content(5, 1000);
        local
            .put_in(&region("b"), ObjectType::Content, id, bytes)
            .await
            .unwrap();
        local.drop_region(&id_a).await.unwrap();
        assert_eq!(
            local.regions_held().await.unwrap(),
            std::slice::from_ref(&id_b)
        );
        assert!(local.has_in(&region("b"), id).await.unwrap());
        local.close().await.unwrap();
    });
}

/// Makes a file at `path`, as something left there.
fn left(env: &SimEnv, path: &Path) {
    let file = env.fs().open(path, &OpenOptions::create_new()).unwrap();
    file.write_all_at(b"left", 0).unwrap();
}

/// The error of the repository a failure of the store gives.
fn cause(error: &StoreError) -> &CallError {
    match error {
        StoreError::Failed(cause) => cause.downcast_ref::<CallError>().unwrap(),
        other => panic!("not a failure of the store: {other:?}"),
    }
}

#[test]
fn a_disk_that_fails_to_read_the_regions_fails_the_calls_that_read_them_naming_what_failed() {
    let mut machine = Machine::new(11);
    let (id, bytes) = content(3, 1000);
    let local = machine.run(move |env| async move {
        let local = init(&env).await.unwrap();
        local
            .put_in(&region("a"), ObjectType::Content, id, bytes)
            .await
            .unwrap();
        local
    });
    let failing = DiskFaults {
        read_error: 1.0,
        ..DiskFaults::default()
    };
    machine.sim.set_disk_faults(HOST, failing).unwrap();
    let (held, read) = machine.run(move |_| async move {
        let held = local.regions_held().await;
        // The store of a region not opened yet: its folder is looked for first.
        let read = local.get_in(&region("b"), id).await;
        std::mem::forget(local);
        (held, read)
    });
    let error = held.unwrap_err();
    let why = cause(&error);
    assert!(matches!(why, CallError::RegionsDir(_)), "{why:?}");
    assert_eq!(
        why.to_string(),
        "the folder of the stores of the regions can't be read: injected read fault"
    );
    assert_eq!(why.source().unwrap().to_string(), "injected read fault");
    let error = read.unwrap_err();
    let why = cause(&error);
    assert!(
        matches!(why, CallError::Region { region, .. } if region.as_str() == "b"),
        "{why:?}"
    );
    assert_eq!(
        why.to_string(),
        "the store of objects of region b failed: disk error: injected read fault"
    );
    assert_eq!(
        why.source().unwrap().to_string(),
        "disk error: injected read fault"
    );
}

/// A repository with the store of region `b`, and an empty folder that a drop of region `a`
/// set aside and did not remove; with the faults `faults` on its disk from then on.
fn half_dropped(seed: u64, faults: DiskFaults) -> (Machine, Local<SimEnv>) {
    let mut machine = Machine::new(seed);
    let local = machine.run(|env| async move {
        let local = init(&env).await.unwrap();
        let (id, bytes) = content(6, 1000);
        local
            .put_in(&region("b"), ObjectType::Content, id, bytes)
            .await
            .unwrap();
        env.fs()
            .create_dir_all(&repo().join(REGIONS_DIR).join(".a"))
            .unwrap();
        local
    });
    machine.sim.set_disk_faults(HOST, faults).unwrap();
    (machine, local)
}

#[test]
fn a_drop_that_cannot_remove_the_folder_it_set_aside_or_make_that_durable_fails() {
    let id_a = RegionId::new("a").unwrap();
    let cases = [
        // The folder is not removed: it stays, named held.
        (
            DiskFaults {
                write_error: 1.0,
                ..DiskFaults::default()
            },
            false,
        ),
        // It is removed, but not durably.
        (
            DiskFaults {
                sync_error: 1.0,
                ..DiskFaults::default()
            },
            true,
        ),
    ];
    for (seed, (faults, removes)) in (12..).zip(cases) {
        let (mut machine, local) = half_dropped(seed, faults.clone());
        let (dropped, local) = machine.run({
            let id_a = id_a.clone();
            move |_| async move { (local.drop_region(&id_a).await, local) }
        });
        assert!(dropped.is_err(), "{faults:?}: {dropped:?}");
        machine
            .sim
            .set_disk_faults(HOST, DiskFaults::default())
            .unwrap();
        let id_a = id_a.clone();
        machine.run(move |env| async move {
            let aside = repo().join(REGIONS_DIR).join(".a");
            assert_eq!(is_dir(&env, &aside), !removes);
            let held = local.regions_held().await.unwrap();
            assert_eq!(held.contains(&id_a), !removes, "{held:?}");
            // Done again on a disk that works, it finishes.
            local.drop_region(&id_a).await.unwrap();
            assert!(!is_dir(&env, &aside));
            assert_eq!(
                local.regions_held().await.unwrap(),
                [RegionId::new("b").unwrap()]
            );
            local.close().await.unwrap();
        });
    }
}

#[test]
fn a_drop_removes_the_folder_it_set_aside_whatever_it_holds() {
    let mut machine = Machine::new(14);
    machine.run(|env| async move {
        let local = init(&env).await.unwrap();
        // What a drop of `a` set aside, with folders in it.
        let aside = repo().join(REGIONS_DIR).join(".a");
        env.fs().create_dir_all(&aside.join("sub/deeper")).unwrap();
        for file in ["f", "sub/g", "sub/deeper/h"] {
            left(&env, &aside.join(file));
        }
        let id_a = RegionId::new("a").unwrap();
        assert_eq!(
            local.regions_held().await.unwrap(),
            std::slice::from_ref(&id_a)
        );
        local.drop_region(&id_a).await.unwrap();
        assert!(!is_dir(&env, &aside));
        assert_eq!(local.regions_held().await.unwrap(), Vec::<RegionId>::new());
        local.close().await.unwrap();
    });
}

#[test]
fn a_drop_fails_rather_than_leave_what_it_cannot_list_in_the_place_it_sets_a_store_aside() {
    let mut machine = Machine::new(15);
    machine.run(|env| async move {
        let local = init(&env).await.unwrap();
        let (id, bytes) = content(8, 1000);
        local
            .put_in(&region("b"), ObjectType::Content, id, bytes)
            .await
            .unwrap();
        // A file where a drop of `a` sets its store aside: no folder to list and remove.
        let aside = repo().join(REGIONS_DIR).join(".a");
        left(&env, &aside);
        let id_a = RegionId::new("a").unwrap();
        let error = local.drop_region(&id_a).await.unwrap_err();
        assert!(
            matches!(cause(&error), CallError::Region { region, .. } if *region == id_a),
            "{error:?}"
        );
        assert!(env.fs().metadata(&aside).is_ok());
        local.close().await.unwrap();
    });
}

#[test]
fn a_drop_that_fails_names_the_write_that_failed_not_the_folder_it_left_full() {
    // On a disk whose writes fail half the time, a drop that empties the folder it set
    // aside fails at the file it can't remove, or at the folder: never because the folder
    // still holds that file.
    let mut failed = 0;
    for seed in 100..132 {
        let mut machine = Machine::new(seed);
        let local = machine.run(|env| async move {
            let local = init(&env).await.unwrap();
            let aside = repo().join(REGIONS_DIR).join(".a");
            env.fs().create_dir_all(&aside).unwrap();
            left(&env, &aside.join("f"));
            local
        });
        let faults = DiskFaults {
            write_error: 0.5,
            ..DiskFaults::default()
        };
        machine.sim.set_disk_faults(HOST, faults).unwrap();
        let dropped = machine.run(move |_| async move {
            let dropped = local.drop_region(&RegionId::new("a").unwrap()).await;
            std::mem::forget(local);
            dropped
        });
        if let Err(error) = dropped {
            failed += 1;
            let why = cause(&error).to_string();
            assert!(why.ends_with("injected write fault"), "seed {seed}: {why}");
        }
    }
    assert!(failed > 0);
}
