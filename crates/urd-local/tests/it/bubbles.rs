//! The stores of the bubbles of a repository: each namespace of a bubble in a folder of its
//! own under `bubbles/<id>/`, made by its first put and never by a read, its index under a
//! prefix of its own; a bubble dropped moves whole to `trash/<id>/`, a key of the metadata
//! store saying so, and comes back whole until it is removed. A power cut anywhere in a
//! drop, a restore or a removal never loses an object of a bubble that was not removed.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use support::{Machine, Object, in_sim, init, open, repo};
use urd_env::sim::{DiskFaults, SimEnv};
use urd_env::{EntryKind, Env, Fs};
use urd_local::{
    BUBBLE_INDEX_PREFIX, BUBBLE_TRASH_PREFIX, BUBBLES_DIR, Local, Options, RECORD_PREFIX, TRASH_DIR,
};
use urd_meta::{KeyRange, MetaBackend, Txn, Write};
use urd_store::contract;
use urd_store::{
    BubbleId, Namespace, ObjectBackend, Put, RegionId, SetOnce, StoreError, Stored,
    bubble_records_prefix,
};
use urd_types::object::ObjectType;

/// The bubble of the tests.
fn bubble() -> BubbleId {
    BubbleId::from_bytes([0x3c; 16])
}

/// The bubble's public part.
fn part() -> Namespace {
    Namespace::PUBLIC.in_bubble(bubble())
}

/// The namespace of the region `a` in the bubble.
fn region_part() -> Namespace {
    Namespace::Region(RegionId::new("a").unwrap()).in_bubble(bubble())
}

/// The folder of the bubble, out of the trash.
fn folder() -> PathBuf {
    repo().join(BUBBLES_DIR).join(bubble().to_string())
}

/// The folder of the bubble in the trash.
fn trashed() -> PathBuf {
    repo().join(TRASH_DIR).join(bubble().to_string())
}

/// Whether `path` is a directory on the disk of `env`.
fn is_dir(env: &SimEnv, path: &Path) -> bool {
    env.fs()
        .metadata(path)
        .is_ok_and(|found| found.kind == EntryKind::Dir)
}

/// How many keys of the metadata store start with `prefix`.
async fn keys_under<M: MetaBackend>(meta: &M, prefix: &[u8]) -> usize {
    meta.scan(KeyRange::prefix(prefix), 100_000)
        .await
        .unwrap()
        .value
        .len()
}

/// What every key of the indexes of the bubble's stores starts with.
fn index_prefix() -> Vec<u8> {
    [BUBBLE_INDEX_PREFIX, bubble().to_string().as_bytes(), b"/"].concat()
}

/// The objects of the tests: contents, which every namespace takes, with their
/// namespaces, the bubble's public part and the region's in it in turn.
fn objects(count: u64) -> Vec<(Namespace, Object)> {
    (0..count)
        .map(|n| {
            let bytes = Object::numbered(n, 1500).bytes;
            let object = Object {
                ty: ObjectType::Content,
                id: ObjectType::Content.hash(&bytes),
                bytes,
            };
            let ns = if n % 3 == 2 { region_part() } else { part() };
            (ns, object)
        })
        .collect()
}

/// Puts each of `objects` in its namespace.
async fn put_all<B: ObjectBackend>(store: &B, objects: &[(Namespace, Object)]) {
    for (ns, object) in objects {
        store
            .put_in(ns, object.ty, object.id, object.bytes.clone())
            .await
            .unwrap();
    }
}

/// Whether each of `objects` is in its namespace, with its bytes.
async fn holds_all<B: ObjectBackend>(store: &B, objects: &[(Namespace, Object)]) -> bool {
    for (ns, object) in objects {
        let found = store.get_in(ns, object.id).await.unwrap();
        let expected = Stored {
            ty: object.ty,
            bytes: object.bytes.clone(),
        };
        if found != Some(expected) {
            return false;
        }
    }
    true
}

#[test]
fn a_repository_keeps_bubbles_and_their_trash() {
    for defer in [false, true] {
        in_sim(1, move |env| async move {
            let made = Cell::new(0);
            contract::check_bubbles(async || {
                made.set(made.get() + 1);
                let dir = PathBuf::from(format!("/r{}", made.get()));
                let options = Options::default().with_defer(defer);
                Local::init(env.clone(), &dir, options).await.unwrap()
            })
            .await
            .unwrap();
        });
    }
}

#[test]
fn a_bubble_is_made_by_its_first_put_in_folders_and_keys_of_its_own() {
    let mut machine = Machine::new(2);
    machine.run(|env| async move {
        let local = init(&env).await.unwrap();
        let put = objects(3);
        let (_, first) = &put[0];
        assert_eq!(local.get_in(&part(), first.id).await.unwrap(), None);
        assert!(!local.has_in(&region_part(), first.id).await.unwrap());
        assert!(!is_dir(&env, &repo().join(BUBBLES_DIR)));
        put_all(&local, &put).await;
        assert!(is_dir(&env, &folder().join("objects")));
        assert!(is_dir(&env, &folder().join("regions").join("a")));
        // A tree goes in the bubble's public part, never in a region's.
        let tree = ObjectType::Tree.hash(b"t");
        let refused = local
            .put_in(&region_part(), ObjectType::Tree, tree, b"t".to_vec())
            .await;
        assert!(matches!(refused, Err(StoreError::NotInRegion { .. })));
        local.close().await.unwrap();
        let local = open(&env).await.unwrap();
        assert!(holds_all(&local, &put).await);
        assert!(keys_under(local.meta(), &index_prefix()).await > 0);
        // The public store holds none of them.
        for (_, object) in &put {
            assert!(!local.has(object.id).await.unwrap());
        }
        assert!(local.bubble_bytes(&bubble()).await.unwrap() >= 3 * 1500);
        local.close().await.unwrap();
    });
}

#[test]
fn a_bubble_made_ready_holds_nothing_and_its_first_put_finds_its_store() {
    let mut machine = Machine::new(4);
    machine.run(|env| async move {
        let local = init(&env).await.unwrap();
        local.make_bubble(&bubble()).await.unwrap();
        let put = objects(1);
        let (_, first) = &put[0];
        // A call in the bubble waits for its making, aside.
        assert!(!local.has_in(&part(), first.id).await.unwrap());
        assert!(is_dir(&env, &folder().join("objects")));
        put_all(&local, &put).await;
        assert!(holds_all(&local, &put).await);
        // In the trash, it is not made again.
        local.drop_bubbles(&[bubble()]).await.unwrap();
        let refused = local.make_bubble(&bubble()).await;
        assert!(
            matches!(refused, Err(StoreError::InTrash { .. })),
            "{refused:?}"
        );
        assert!(!is_dir(&env, &folder()));
        local.close().await.unwrap();
    });
}

/// A bubble made ready, in a repository that defers or not, has its first segment
/// durably, with its folder's entry: a power cut right after leaves it, so the first put
/// in it starts no segment, and its barrier syncs no folder.
#[test]
fn a_bubble_made_ready_has_its_first_segment_durably() {
    for defer in [false, true] {
        let mut machine = Machine::new(6);
        machine.run(move |env| async move {
            let options = Options::default().with_defer(defer);
            let local = Local::init(env.clone(), &repo(), options).await.unwrap();
            local.make_bubble(&bubble()).await.unwrap();
            // Made aside: a call in the bubble waits for it.
            let (_, first) = &objects(1)[0];
            assert!(!local.has_in(&part(), first.id).await.unwrap());
            // Held open when the power goes.
            std::mem::forget(local);
        });
        machine.crash();
        let put = objects(2);
        let segments = machine.run(move |env| async move {
            let segments = env.fs().read_dir(&folder().join("objects")).unwrap();
            let options = Options::default().with_defer(defer);
            let local = Local::open(env.clone(), &repo(), options).await.unwrap();
            put_all(&local, &put).await;
            local.barrier().await.unwrap();
            assert!(holds_all(&local, &put).await);
            local.close().await.unwrap();
            segments.len()
        });
        assert_eq!(segments, 1, "defer {defer}");
    }
}

/// In a repository whose metadata is a group of one voter, deferring durability, what the
/// stores of bubbles wrote is synced before any entry of the group's log becomes durable,
/// and by a barrier: after a power cut, a transaction answered after puts in a bubble, as
/// one that names the last of them, finds every one of them, and so do puts answered
/// before a barrier.
#[test]
fn over_a_group_no_entry_of_the_log_is_durable_before_the_objects_of_bubbles_put_before_it() {
    for barrier in [false, true] {
        let mut machine = Machine::new(12);
        let put = objects(6);
        let kept = put.clone();
        machine.run(move |env| async move {
            let options = Options::default().with_group(1).with_defer(true);
            let local = Local::init(env.clone(), &repo(), options).await.unwrap();
            put_all(&local, &kept).await;
            if barrier {
                local.barrier().await.unwrap();
            } else {
                let (_, last) = kept.last().unwrap();
                let names = Write::Put(b"names".to_vec(), last.id.as_bytes().to_vec());
                local
                    .meta()
                    .txn(Txn::new(Vec::new(), vec![names]))
                    .await
                    .unwrap();
            }
            // Held open when the power goes.
            std::mem::forget(local);
        });
        machine.crash();
        let (named, held) = machine.run(move |env| async move {
            let local = Local::open(env.clone(), &repo(), Options::default())
                .await
                .unwrap();
            assert!(local.is_group());
            let named = local.meta().get(b"names").await.unwrap().value.is_some();
            let held = holds_all(&local, &put).await;
            local.close().await.unwrap();
            (named, held)
        });
        assert_eq!(named, !barrier, "barrier {barrier}");
        assert!(held, "barrier {barrier}: an object of a bubble was lost");
    }
}

/// The public part of the bubble numbered `n`.
fn part_of(n: u8) -> Namespace {
    Namespace::PUBLIC.in_bubble(BubbleId::from_bytes([n; 16]))
}

#[test]
fn past_its_bound_a_repository_closes_the_stores_least_used_and_opens_them_again_whole() {
    for defer in [false, true] {
        let mut machine = Machine::new(5);
        let put: Vec<(Namespace, Object)> = (0..6u8)
            .map(|n| (part_of(n + 1), objects(1)[0].1.clone()))
            .chain((0..6u8).map(|n| (part_of(n + 1), Object::numbered(u64::from(n), 900))))
            .collect();
        let kept = put.clone();
        machine.run(move |env| async move {
            let options = Options::default().with_defer(defer).with_open_bubbles(2);
            let local = Local::init(env.clone(), &repo(), options).await.unwrap();
            put_all(&local, &kept).await;
            assert!(
                local.open_bubble_stores() <= 2,
                "{}",
                local.open_bubble_stores()
            );
            // Each closed store opens again, whole, as a call needs it.
            assert!(holds_all(&local, &kept).await);
            assert!(local.open_bubble_stores() <= 2);
            local.barrier().await.unwrap();
            // Held open when the power goes: the stores closed were synced as they closed,
            // and the barrier made the others durable.
            std::mem::forget(local);
        });
        machine.crash();
        let held = machine.run(move |env| async move {
            let local = Local::open(env.clone(), &repo(), Options::default())
                .await
                .unwrap();
            let held = holds_all(&local, &put).await;
            local.close().await.unwrap();
            held
        });
        assert!(
            held,
            "defer {defer}: a store closed past the bound lost objects"
        );
    }
}

#[test]
fn bubbles_opened_ahead_at_once_are_those_made_out_of_the_trash_within_the_bound() {
    for defer in [false, true] {
        let mut machine = Machine::new(6);
        let put: Vec<(Namespace, Object)> = (0..4u8)
            .map(|n| (part_of(n + 1), Object::numbered(u64::from(n), 900)))
            .collect();
        machine.run(move |env| async move {
            let local = Local::init(env.clone(), &repo(), options_of(defer, 5))
                .await
                .unwrap();
            put_all(&local, &put).await;
            local.barrier().await.unwrap();
            local.drop_bubbles(&[bubble_of(4)]).await.unwrap();
            local.close().await.unwrap();

            // Opened again: none open, until asked. Bubble 5 was never put in, and 4 is in
            // the trash: both passed over, and neither gets a folder.
            let local = Local::open(env.clone(), &repo(), options_of(defer, 5))
                .await
                .unwrap();
            assert_eq!(local.open_bubble_stores(), 0);
            let asked: Vec<BubbleId> = (1..=5).map(bubble_of).collect();
            local.open_bubbles(&asked).await.unwrap();
            assert_eq!(local.open_bubble_stores(), 3);
            for n in [4, 5] {
                let dir = repo().join(BUBBLES_DIR).join(bubble_of(n).to_string());
                assert!(!is_dir(&env, &dir), "bubble {n} has a folder");
            }
            assert!(holds_all(&local, &put[..3]).await);
            assert!(
                !local
                    .has_in(&part_of(4), put[3].1.id)
                    .await
                    .unwrap_or(false)
            );
            local.close().await.unwrap();

            // Never past the bound: those no call took for the longest close.
            let local = Local::open(env.clone(), &repo(), options_of(defer, 2))
                .await
                .unwrap();
            local.open_bubbles(&asked).await.unwrap();
            assert_eq!(local.open_bubble_stores(), 2);
            assert!(holds_all(&local, &put[..3]).await);
            assert!(local.open_bubble_stores() <= 2);
            local.close().await.unwrap();
        });
    }
}

/// The bubble numbered `n`.
fn bubble_of(n: u8) -> BubbleId {
    BubbleId::from_bytes([n; 16])
}

/// Makes ready the public part of the bubble numbered `n`, and waits for it as a call in
/// the bubble does: how long it took.
async fn made_ready(local: &Local<SimEnv>, n: u8) -> Duration {
    let start = tokio::time::Instant::now();
    local.make_bubble(&bubble_of(n)).await.unwrap();
    let (_, first) = &objects(1)[0];
    assert!(!local.has_in(&part_of(n), first.id).await.unwrap());
    start.elapsed()
}

/// The store of a bubble made while another's is made waits behind no other opening: an
/// opening takes the right to open shared, and the guard of its own store alone. On a disk
/// whose syncs take 10 ms, two made at once are ready about as soon as one made alone.
#[test]
fn a_bubble_made_beside_another_waits_behind_no_other_opening() {
    let faults = DiskFaults {
        min_sync_latency: Duration::from_millis(10),
        max_sync_latency: Duration::from_millis(10),
        ..DiskFaults::default()
    };
    let mut machine = Machine::with_faults(7, faults);
    machine.run(|env| async move {
        let local = Local::init(env.clone(), &repo(), options_of(true, 8))
            .await
            .unwrap();
        // The folder of every bubble made first.
        made_ready(&local, 4).await;
        let alone = made_ready(&local, 1).await;
        let (one, other) = tokio::join!(made_ready(&local, 2), made_ready(&local, 3));
        assert!(
            one.max(other) < alone * 3 / 2,
            "alone {alone:?}, beside another {one:?} and {other:?}"
        );
        local.close().await.unwrap();
    });
}

/// The options of the tests: deferring or not, with at most `open` stores of bubbles open.
fn options_of(defer: bool, open: usize) -> Options {
    Options::default().with_defer(defer).with_open_bubbles(open)
}

#[test]
fn a_bubble_survives_a_crash_and_is_read_by_a_reader_that_writes_nothing() {
    let mut machine = Machine::new(3);
    let put = objects(6);
    let kept = put.clone();
    machine.run(move |env| async move {
        let local = init(&env).await.unwrap();
        put_all(&local, &kept).await;
        // Held open when the power goes.
        std::mem::forget(local);
    });
    machine.crash();
    let (read, again) = machine.run(move |env| async move {
        let reader = Local::open_reading(env.clone(), &repo(), Options::default())
            .await
            .unwrap();
        let read = holds_all(&reader, &put).await;
        let refused = reader.drop_bubbles(&[bubble()]).await;
        assert!(refused.is_err(), "{refused:?}");
        reader.close().await.unwrap();
        let local = open(&env).await.unwrap();
        let again = holds_all(&local, &put).await;
        local.close().await.unwrap();
        (read, again)
    });
    assert!(read && again);
}

#[test]
fn a_dropped_bubble_is_in_the_trash_after_a_restart_and_comes_back_whole() {
    let mut machine = Machine::new(4);
    let put = objects(9);
    let kept = put.clone();
    machine.run(move |env| async move {
        let local = init(&env).await.unwrap();
        put_all(&local, &kept).await;
        let record = [&bubble_records_prefix(&bubble())[..], b"tree/1"].concat();
        let set = local.set_record(record, b"kept".to_vec()).await.unwrap();
        assert_eq!(set, SetOnce::Stored);
        local.drop_bubbles(&[bubble()]).await.unwrap();
        assert!(!is_dir(&env, &folder()));
        assert!(is_dir(&env, &trashed().join("objects")));
        local.close().await.unwrap();
    });
    machine.restart();
    machine.run(move |env| async move {
        let local = open(&env).await.unwrap();
        assert_eq!(local.bubbles_in_trash().await.unwrap(), vec![bubble()]);
        let (ns, object) = &put[0];
        assert!(matches!(
            local.get_in(ns, object.id).await,
            Err(StoreError::InTrash { .. })
        ));
        // A put never makes a new folder beside the one in the trash.
        let refused = local
            .put_in(ns, object.ty, object.id, object.bytes.clone())
            .await;
        assert!(matches!(refused, Err(StoreError::InTrash { .. })));
        assert!(!is_dir(&env, &folder()));
        assert!(local.restore_bubble(&bubble()).await.unwrap());
        assert!(holds_all(&local, &put).await);
        assert!(!is_dir(&env, &trashed()));
        let record = [&bubble_records_prefix(&bubble())[..], b"tree/1"].concat();
        assert_eq!(local.record(&record).await.unwrap(), Some(b"kept".to_vec()));
        local.close().await.unwrap();
    });
}

#[test]
fn a_removed_bubble_leaves_no_folder_no_index_no_record_and_no_key() {
    let mut machine = Machine::new(5);
    machine.run(|env| async move {
        let local = init(&env).await.unwrap();
        let put = objects(9);
        put_all(&local, &put).await;
        let record = [&bubble_records_prefix(&bubble())[..], b"tree/1"].concat();
        local
            .set_record(record.clone(), b"kept".to_vec())
            .await
            .unwrap();
        local.close().await.unwrap();
        let local = open(&env).await.unwrap();
        local.drop_bubbles(&[bubble()]).await.unwrap();
        local.remove_bubbles(&[bubble()]).await.unwrap();
        assert!(!is_dir(&env, &folder()));
        assert!(!is_dir(&env, &trashed()));
        assert_eq!(keys_under(local.meta(), &index_prefix()).await, 0);
        assert_eq!(keys_under(local.meta(), BUBBLE_TRASH_PREFIX).await, 0);
        let records = [RECORD_PREFIX, &bubble_records_prefix(&bubble())].concat();
        assert_eq!(keys_under(local.meta(), &records).await, 0);
        assert_eq!(local.bubble_bytes(&bubble()).await.unwrap(), 0);
        assert!(!local.restore_bubble(&bubble()).await.unwrap());
        // The bubble's id may serve again: a put makes it anew.
        let (ns, object) = &put[0];
        let again = local
            .put_in(ns, object.ty, object.id, object.bytes.clone())
            .await;
        assert_eq!(again.unwrap(), Put::Stored);
        local.close().await.unwrap();
    });
}

#[test]
fn a_drop_in_a_repository_that_defers_is_durable_with_what_came_before_it() {
    let mut machine = Machine::new(6);
    let put = objects(6);
    let kept = put.clone();
    machine.run(move |env| async move {
        let options = Options::default().with_defer(true);
        let local = Local::init(env.clone(), &repo(), options).await.unwrap();
        // Not covered by a barrier: the drop makes them durable before the folder moves.
        put_all(&local, &kept).await;
        local
            .set_record(b"ws/dropped".to_vec(), b"yes".to_vec())
            .await
            .unwrap();
        local.drop_bubbles(&[bubble()]).await.unwrap();
        // A power cut: no barrier, no close.
        std::mem::forget(local);
    });
    machine.crash();
    machine.run(move |env| async move {
        let local = open(&env).await.unwrap();
        assert_eq!(
            local.record(b"ws/dropped").await.unwrap(),
            Some(b"yes".to_vec())
        );
        assert_eq!(local.bubbles_in_trash().await.unwrap(), vec![bubble()]);
        assert!(local.restore_bubble(&bubble()).await.unwrap());
        assert!(holds_all(&local, &put).await);
        local.close().await.unwrap();
    });
}

/// What a script of the power-cut tests does once its bubble holds its objects.
#[derive(Clone, Copy, Debug)]
enum Step {
    Drop,
    Restore,
    Remove,
}

/// Runs the bubble through `steps` on a machine of `seed`, in a repository that defers if
/// `defer` says so, cutting the power after `cut` steps of the simulation (never, if the
/// script ends first). Then opens the repository again and checks that the bubble lost no
/// object, unless a removal was asked: it holds them all, or is in the trash and a restore
/// brings them all back, or, once a removal was asked, it may be removed, or being
/// removed, and a removal again finishes it. Returns whether the script ended.
fn cut_during(seed: u64, defer: bool, steps: &'static [Step], cut: usize) -> bool {
    // Each operation of the disk takes a tick or more: a cut after each tick stops the
    // script after each of them in turn.
    let faults = DiskFaults {
        min_latency: Duration::from_millis(1),
        max_latency: Duration::from_millis(1),
        min_sync_latency: Duration::from_millis(1),
        max_sync_latency: Duration::from_millis(1),
        ..DiskFaults::default()
    };
    let mut machine = Machine::with_faults(seed, faults);
    let put = objects(12);
    let kept = put.clone();
    let options = Options::default().with_defer(defer);
    let opened = options.clone();
    machine.run(move |env| async move {
        let local = Local::init(env.clone(), &repo(), opened).await.unwrap();
        put_all(&local, &kept).await;
        local.close().await.unwrap();
    });
    let opened = options.clone();
    let started = Rc::new(Cell::new(false));
    let start = started.clone();
    let ended = machine.run_steps(&started, cut, move |env| async move {
        let local = Local::open(env.clone(), &repo(), opened).await.unwrap();
        start.set(true);
        for step in steps {
            match step {
                Step::Drop => local.drop_bubbles(&[bubble()]).await.unwrap(),
                Step::Restore => assert!(local.restore_bubble(&bubble()).await.unwrap()),
                Step::Remove => local.remove_bubbles(&[bubble()]).await.unwrap(),
            }
        }
        local.close().await.unwrap();
    });
    machine.crash();
    let removal = steps.iter().any(|step| matches!(step, Step::Remove));
    machine.run(move |env| async move {
        let local = Local::open(env.clone(), &repo(), options).await.unwrap();
        let in_trash = local.bubbles_in_trash().await.unwrap().contains(&bubble());
        let restored = if in_trash {
            local.restore_bubble(&bubble()).await
        } else {
            Ok(false)
        };
        match restored {
            Ok(_) if holds_all(&local, &put).await => {}
            Ok(false) if removal && !in_trash => {
                // Removed whole: nothing of it is left.
                assert_eq!(local.bubble_bytes(&bubble()).await.unwrap(), 0);
            }
            Err(StoreError::BeingRemoved { .. }) if removal => {
                local.remove_bubbles(&[bubble()]).await.unwrap();
                assert_eq!(
                    local.bubbles_in_trash().await.unwrap(),
                    Vec::<BubbleId>::new()
                );
                assert_eq!(local.bubble_bytes(&bubble()).await.unwrap(), 0);
            }
            other => panic!(
                "seed {seed}, defer {defer}, {steps:?} cut after {cut} steps: in the trash \
                 {in_trash}, restored {other:?}, and the bubble lost objects"
            ),
        }
        local.close().await.unwrap();
    });
    ended
}

/// Cuts the power at every step of the simulation of each script in turn, until the
/// script ends before the cut.
fn cut_everywhere(defer: bool) {
    const SCRIPTS: [&[Step]; 3] = [
        &[Step::Drop],
        &[Step::Drop, Step::Restore],
        &[Step::Drop, Step::Remove],
    ];
    for (n, steps) in SCRIPTS.into_iter().enumerate() {
        let mut cut = 0;
        while !cut_during(10 + n as u64, defer, steps, cut) {
            cut += 1;
        }
        assert!(cut > 3, "{steps:?} took {cut} steps");
        println!("{steps:?}, defer {defer}: cut after each of {cut} steps");
    }
}

#[test]
fn a_power_cut_anywhere_in_a_drop_a_restore_or_a_removal_loses_no_object_kept() {
    cut_everywhere(false);
}

#[test]
fn a_power_cut_anywhere_in_a_repository_that_defers_loses_no_object_kept() {
    cut_everywhere(true);
}
