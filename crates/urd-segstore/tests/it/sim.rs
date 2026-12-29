//! The store in the simulation, case by case: each case of recovery built on purpose,
//! fail-stop after injected disk errors and on a full disk, and group commit.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use crate::support;

use std::cell::RefCell;
use std::io;
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

use support::{
    DIR, HOST, Machine, Object, disk_with_syncs_of, segment_bytes, segment_path, write_file,
};
use tokio::task::JoinSet;
use tokio::time::Instant;
use urd_env::sim::{CrashMode, DirSync, DiskFaults, SimBuilder, SimEnv};
use urd_env::{Env, File, Fs, OpenOptions};
use urd_segstore::{
    Corruption, Damage, Options, Put, Recovery, SegStore, StoreError, Stored, scan, segment,
};
use urd_types::frame::{self, Codec, Frame, FrameError};

type Held = Rc<RefCell<Option<SegStore<SimEnv>>>>;

async fn open(env: SimEnv, options: Options) -> (SegStore<SimEnv>, Recovery) {
    SegStore::open(env, Path::new(DIR), options).await.unwrap()
}

fn held(holder: &Held) -> SegStore<SimEnv> {
    holder.borrow().clone().unwrap()
}

/// Whether `error` is a disk error of the kind `kind`.
fn is_io(error: &StoreError, kind: io::ErrorKind) -> bool {
    matches!(error, StoreError::Io(e) if e.kind() == kind)
}

#[test]
fn a_torn_tail_is_cut_and_the_segment_stays_active() {
    let (a, b, c) = (
        Object::numbered(1, 100),
        Object::numbered(2, 600),
        Object::numbered(3, 300),
    );
    let good = segment_bytes(1, &[&a.frame(), &b.frame()]);
    let next = c.frame();
    let tails = [
        ("part of a magic", next[..2].to_vec()),
        ("a frame header cut short", next[..30].to_vec()),
        ("a payload cut short", next[..200].to_vec()),
        ("a checksum cut short", next[..next.len() - 1].to_vec()),
        ("a tail of zeros", vec![0; 700]),
        (
            "a frame cut short, then zeros",
            [&next[..100], &[0; 300]].concat(),
        ),
    ];
    for (seed, (kind, tail)) in (0..).zip(tails) {
        let mut machine = Machine::new(seed, DiskFaults::default());
        let bytes = [good.clone(), tail.clone()].concat();
        let objects = [a.clone(), b.clone()];
        let new = c.clone();
        let report = machine.run(move |env| async move {
            write_file(&env, segment_path(1), bytes).await.unwrap();
            let (store, report) = open(env, Options::default()).await;
            for object in &objects {
                assert_eq!(store.get(object.id).await.unwrap(), Some(object.stored()));
            }
            assert_eq!(new.put(&store).await.unwrap(), Put::Stored);
            report
        });
        assert_eq!(report.torn, tail.len() as u64, "{kind}");
        assert_eq!(report.damaged, [], "{kind}");
        assert_eq!(report.active, Some(1), "{kind}");
        assert_eq!((report.objects, report.removed), (2, None), "{kind}");
        // The tail is gone, and the next frame took its place.
        let expected = [good.clone(), next.clone()].concat();
        assert_eq!(machine.file(&segment_path(1)).unwrap(), expected, "{kind}");

        machine.crash();
        let report = machine.run(|env| async move { open(env, Options::default()).await.1 });
        assert_eq!(report.objects, 3, "{kind}");
        assert_eq!((report.torn, report.damaged.len()), (0, 0), "{kind}");
    }
}

#[test]
fn a_torn_first_frame_is_cut_back_to_the_header() {
    let a = Object::numbered(1, 600);
    let frame = a.frame();
    let header = segment::header(1).to_vec();
    let tails = [
        ("part of a magic", frame[..2].to_vec()),
        ("a payload cut short", frame[..300].to_vec()),
        ("a tail of zeros", vec![0; 700]),
    ];
    for (seed, (kind, tail)) in (0..).zip(tails) {
        let mut machine = Machine::new(seed, DiskFaults::default());
        let bytes = [header.clone(), tail.clone()].concat();
        let new = a.clone();
        let report = machine.run(move |env| async move {
            write_file(&env, segment_path(1), bytes).await.unwrap();
            let (store, report) = open(env, Options::default()).await;
            assert_eq!(new.put(&store).await.unwrap(), Put::Stored);
            report
        });
        assert_eq!(report.torn, tail.len() as u64, "{kind}");
        assert_eq!((report.active, report.removed), (Some(1), None), "{kind}");
        assert_eq!((report.objects, report.damaged.len()), (0, 0), "{kind}");
        // The header stays, and the frame follows it.
        let expected = [header.clone(), frame.clone()].concat();
        assert_eq!(machine.file(&segment_path(1)).unwrap(), expected, "{kind}");

        machine.crash();
        assert_eq!(got(&mut machine, &[&a]), [Some(a.bytes.clone())], "{kind}");
    }
}

#[test]
fn damage_followed_by_frames_seals_the_last_segment_as_it_is() {
    let (a, b, c) = (
        Object::numbered(1, 100),
        Object::numbered(2, 100),
        Object::numbered(3, 100),
    );
    let a_frame = a.frame();
    let mut flipped = a_frame.clone();
    flipped[60] ^= 0x10;
    let frame_len = a_frame.len() as u64;
    let cases = [
        (
            "zeros between two frames",
            segment_bytes(1, &[&a_frame, &[0; 100], &b.frame()]),
            Damage {
                segment: 1,
                offset: 16 + frame_len,
                len: 100,
            },
            vec![a.clone(), b.clone()],
        ),
        (
            "a flipped byte in a frame",
            segment_bytes(1, &[&flipped, &b.frame()]),
            Damage {
                segment: 1,
                offset: 16,
                len: frame_len,
            },
            vec![b.clone()],
        ),
    ];
    for (seed, (kind, bytes, damage, kept)) in (0..).zip(cases) {
        let mut machine = Machine::new(seed, DiskFaults::default());
        let (written, new) = (bytes.clone(), c.clone());
        let report = machine.run(move |env| async move {
            write_file(&env, segment_path(1), written).await.unwrap();
            let (store, report) = open(env, Options::default()).await;
            for object in &kept {
                assert_eq!(store.get(object.id).await.unwrap(), Some(object.stored()));
            }
            assert_eq!(new.put(&store).await.unwrap(), Put::Stored);
            assert_eq!(store.stats().segments, 2);
            report
        });
        assert_eq!(report.damaged, [damage], "{kind}");
        assert_eq!((report.active, report.torn), (None, 0), "{kind}");
        assert_eq!(machine.file(&segment_path(1)).unwrap(), bytes, "{kind}");
        assert_eq!(
            machine.file(&segment_path(2)).unwrap(),
            segment_bytes(2, &[&c.frame()]),
            "{kind}"
        );

        machine.crash();
        let report = machine.run(|env| async move { open(env, Options::default()).await.1 });
        assert_eq!(report.damaged, [damage], "{kind}");
        assert_eq!(report.active, Some(2), "{kind}");
    }
}

#[test]
fn a_last_segment_whose_creation_did_not_finish_is_removed() {
    let (a, b) = (Object::numbered(1, 100), Object::numbered(2, 100));
    let first = segment_bytes(1, &[&a.frame()]);
    let header = segment::header(2);
    let kinds = [
        ("empty", Vec::new()),
        ("part of a header", header[..5].to_vec()),
        ("a header of zeros", vec![0; 16]),
        ("zeros", vec![0; 40]),
    ];
    // Too small for two frames: the next put starts segment 2 again.
    let options = Options::default().with_segment_size(200);
    for (seed, (kind, unfinished)) in (0..).zip(kinds) {
        let mut machine = Machine::new(seed, DiskFaults::default());
        let (first, new, options) = (first.clone(), b.clone(), options.clone());
        let report = machine.run(move |env| async move {
            write_file(&env, segment_path(1), first).await.unwrap();
            write_file(&env, segment_path(2), unfinished).await.unwrap();
            let (store, report) = open(env, options).await;
            assert_eq!(new.put(&store).await.unwrap(), Put::Stored);
            report
        });
        assert_eq!(report.removed, Some(2), "{kind}");
        assert_eq!(report.active, Some(1), "{kind}");
        assert_eq!((report.objects, report.damaged.len()), (1, 0), "{kind}");
        assert_eq!(
            machine.file(&segment_path(2)).unwrap(),
            segment_bytes(2, &[&b.frame()]),
            "{kind}"
        );
    }
}

#[test]
fn a_segment_with_any_other_byte_is_kept_and_its_damage_reported() {
    let (a, b) = (Object::numbered(1, 100), Object::numbered(2, 100));

    // A header of zeros with a frame after it: no unfinished creation leaves that.
    let zero_header = [&[0; 16][..], &a.frame()].concat();
    let mut machine = Machine::new(1, DiskFaults::default());
    let (bytes, kept, new) = (zero_header.clone(), a.clone(), b.clone());
    let report = machine.run(move |env| async move {
        write_file(&env, segment_path(1), bytes).await.unwrap();
        let (store, report) = open(env, Options::default()).await;
        assert_eq!(store.get(kept.id).await.unwrap(), Some(kept.stored()));
        new.put(&store).await.unwrap();
        report
    });
    let header_damage = Damage {
        segment: 1,
        offset: 0,
        len: 16,
    };
    assert_eq!(report.removed, None);
    assert_eq!(report.damaged, [header_damage]);
    assert_eq!(report.active, None);
    assert_eq!(machine.file(&segment_path(1)).unwrap(), zero_header);
    assert!(machine.file(&segment_path(2)).is_some());

    // A segment shorter than its header, but not the last one.
    let mut machine = Machine::new(2, DiskFaults::default());
    let second = segment_bytes(2, &[&a.frame()]);
    let short = segment::header(1)[..5].to_vec();
    let report = machine.run(move |env| async move {
        write_file(&env, segment_path(1), short).await.unwrap();
        write_file(&env, segment_path(2), second).await.unwrap();
        open(env, Options::default()).await.1
    });
    let short_damage = Damage {
        segment: 1,
        offset: 0,
        len: 5,
    };
    assert_eq!(report.removed, None);
    assert_eq!(report.damaged, [short_damage]);
    assert_eq!((report.objects, report.active), (1, Some(2)));
}

#[test]
fn a_header_that_names_another_segment_is_damage_and_its_frames_still_count() {
    let (a, b, c) = (
        Object::numbered(1, 100),
        Object::numbered(2, 100),
        Object::numbered(3, 100),
    );
    let misnamed = segment_bytes(7, &[&a.frame(), &b.frame()]);
    let mut machine = Machine::new(1, DiskFaults::default());
    let (bytes, kept, new) = (misnamed.clone(), [a, b], c);
    let report = machine.run(move |env| async move {
        write_file(&env, segment_path(1), bytes).await.unwrap();
        let (store, report) = open(env, Options::default()).await;
        for object in &kept {
            assert_eq!(store.get(object.id).await.unwrap(), Some(object.stored()));
        }
        assert_eq!(new.put(&store).await.unwrap(), Put::Stored);
        report
    });
    let header_damage = Damage {
        segment: 1,
        offset: 0,
        len: 16,
    };
    assert_eq!(report.damaged, [header_damage]);
    assert_eq!((report.objects, report.active), (2, None));
    assert_eq!(machine.file(&segment_path(1)).unwrap(), misnamed);
    assert!(machine.file(&segment_path(2)).is_some());
}

#[test]
fn corruption_in_a_sealed_segment_is_left_as_it_is_and_reported() {
    // Frames of 202 bytes, three to a segment: four segments.
    let options = Options::default().with_segment_size(800);
    let objects: Vec<Object> = (0..12).map(|n| Object::numbered(n, 150)).collect();
    let mut hits = 0;
    for seed in 0..12 {
        let mut machine = Machine::new(seed, DiskFaults::default());
        let (all, opts) = (objects.clone(), options.clone());
        machine.run(move |env| async move {
            let (store, _) = open(env, opts).await;
            for object in &all {
                object.put(&store).await.unwrap();
            }
        });
        let before = machine.file(&segment_path(1)).unwrap();
        let at = machine
            .sim
            .corrupt(HOST, &segment_path(1))
            .unwrap()
            .unwrap();
        let after = machine.file(&segment_path(1)).unwrap();
        // The object whose frame holds the flipped byte, if any.
        let hit = scan::scan(&before[16..])
            .objects
            .iter()
            .find(|found| found.offset + 16 <= at && at < found.end() + 16)
            .map(|found| found.id);
        hits += usize::from(hit.is_some());

        machine.restart();
        let (all, opts) = (objects.clone(), options.clone());
        let (report, got) = machine.run(move |env| async move {
            let (store, report) = open(env, opts).await;
            let mut got = Vec::new();
            for object in &all {
                got.push(store.get(object.id).await.unwrap());
            }
            (report, got)
        });
        assert_eq!(
            machine.file(&segment_path(1)).unwrap(),
            after,
            "seed {seed}"
        );
        assert_eq!(report.damaged.len(), 1, "seed {seed}");
        let damage = report.damaged[0];
        assert_eq!(damage.segment, 1, "seed {seed}");
        assert!(
            damage.offset <= at && at < damage.offset + damage.len,
            "seed {seed}: {damage:?} doesn't hold the byte at {at}"
        );
        assert_eq!(report.active, Some(4), "seed {seed}");
        for (object, got) in objects.iter().zip(got) {
            if Some(object.id) == hit {
                assert_eq!(got, None, "seed {seed}");
            } else {
                assert_eq!(got, Some(object.stored()), "seed {seed}");
            }
        }
    }
    assert!(hits > 0, "no flip hit a frame");
}

#[test]
fn a_frame_that_fails_its_checks_is_an_error_never_data() {
    let a = Object::numbered(1, 400);

    // A byte flipped while the store runs.
    let mut checked = 0;
    for seed in 0..10 {
        let mut machine = Machine::new(seed, DiskFaults::default());
        let holder: Held = Rc::default();
        let (keep, object) = (holder.clone(), a.clone());
        machine.run(move |env| async move {
            let (store, _) = open(env, Options::default()).await;
            object.put(&store).await.unwrap();
            *keep.borrow_mut() = Some(store);
        });
        let at = machine
            .sim
            .corrupt(HOST, &segment_path(1))
            .unwrap()
            .unwrap();
        let id = a.id;
        let got = machine.run(move |_env| async move { held(&holder).get(id).await });
        if at < 16 {
            // The segment's header: the frame is intact.
            assert_eq!(got.unwrap(), Some(a.stored()), "seed {seed}");
        } else {
            checked += 1;
            assert!(
                matches!(
                    got,
                    Err(StoreError::Corrupt {
                        why: Corruption::Frame(FrameError::Checksum),
                        segment: 1,
                        offset: 16,
                        ..
                    })
                ),
                "seed {seed}: {got:?}"
            );
        }
    }
    assert!(checked > 0);

    // Rewritten by hand, with good checksums: another object's frame, then a frame that
    // names the object but holds other bytes.
    let b = Object::numbered(2, 400);
    let lie = {
        let frame = Frame {
            id: a.id,
            tag: a.ty.tag(),
            codec: Codec::None,
            raw_len: 400,
            payload: &b.bytes,
        };
        let mut out = Vec::new();
        frame::encode(&frame, &mut out).unwrap();
        out
    };
    let mut machine = Machine::new(1, DiskFaults::default());
    let (object, other) = (a.clone(), b.frame());
    let got = machine.run(move |env| async move {
        let (store, _) = open(env.clone(), Options::default()).await;
        object.put(&store).await.unwrap();
        let mut got = Vec::new();
        for frame in [other, lie] {
            let fs = env.fs().clone();
            env.blocking(move || {
                let file = fs.open(&segment_path(1), &OpenOptions::read_write())?;
                file.write_all_at(&frame, 16)
            })
            .await
            .unwrap();
            got.push(store.get(object.id).await);
        }
        got
    });
    assert!(
        matches!(
            got[0],
            Err(StoreError::Corrupt {
                why: Corruption::OtherFrame,
                ..
            })
        ),
        "{:?}",
        got[0]
    );
    assert!(
        matches!(
            got[1],
            Err(StoreError::Corrupt {
                why: Corruption::Hash,
                ..
            })
        ),
        "{:?}",
        got[1]
    );
}

#[test]
fn an_object_held_only_in_a_frame_this_version_cannot_read_is_unsupported() {
    let (a, b) = (Object::numbered(1, 100), Object::numbered(2, 100));
    let compressed = {
        let frame = Frame {
            id: a.id,
            tag: a.ty.tag(),
            codec: Codec::ZstdDict,
            raw_len: 100,
            payload: b"no dictionary here",
        };
        let mut out = Vec::new();
        frame::encode(&frame, &mut out).unwrap();
        out
    };
    let bytes = segment_bytes(1, &[&compressed, &b.frame()]);
    let mut machine = Machine::new(1, DiskFaults::default());
    let (object, other) = (a.clone(), b.clone());
    let report = machine.run(move |env| async move {
        write_file(&env, segment_path(1), bytes).await.unwrap();
        let (store, report) = open(env, Options::default()).await;
        assert!(matches!(
            store.get(object.id).await,
            Err(StoreError::Unsupported { id }) if id == object.id
        ));
        assert!(!store.contains(object.id).await.unwrap());
        assert_eq!(store.get(other.id).await.unwrap(), Some(other.stored()));
        // Stored in a frame it can read, the object is back.
        assert_eq!(object.put(&store).await.unwrap(), Put::Stored);
        assert_eq!(store.get(object.id).await.unwrap(), Some(object.stored()));
        report
    });
    assert_eq!((report.foreign, report.objects, report.frames), (1, 1, 1));
    assert_eq!(report.damaged, []);
    assert_eq!(report.active, Some(1));
}

/// Opens a store and puts `a`, then breaks the disk with `faults` and puts `b`. Checks that
/// the put fails, that every later call fails as the store is poisoned, and returns the
/// machine with its disk healed, after a process restart, and the error of the put.
fn fail_while(faults: DiskFaults, a: &Object, b: &Object) -> (Machine, StoreError) {
    let mut machine = Machine::new(1, DiskFaults::default());
    let holder: Held = Rc::default();
    let (keep, object) = (holder.clone(), a.clone());
    machine.run(move |env| async move {
        let (store, _) = open(env, Options::default()).await;
        object.put(&store).await.unwrap();
        *keep.borrow_mut() = Some(store);
    });
    machine.set_faults(faults);
    let (first, second) = (a.clone(), b.clone());
    let error = machine.run(move |_env| async move {
        let store = held(&holder);
        let error = second.put(&store).await.unwrap_err();
        assert!(matches!(
            second.put(&store).await,
            Err(StoreError::Poisoned(_))
        ));
        let other = Object::numbered(99, 10);
        assert!(matches!(
            other.put(&store).await,
            Err(StoreError::Poisoned(_))
        ));
        assert!(matches!(
            store.get(first.id).await,
            Err(StoreError::Poisoned(_))
        ));
        // Memory still answers.
        assert!(store.contains(first.id).await.unwrap());
        // Closing a poisoned store stops it all the same.
        store.close().await;
        assert!(matches!(store.get(first.id).await, Err(StoreError::Closed)));
        error
    });
    machine.set_faults(DiskFaults::default());
    machine.restart();
    (machine, error)
}

/// The objects a store opened on `machine` returns, in order.
fn got(machine: &mut Machine, objects: &[&Object]) -> Vec<Option<Vec<u8>>> {
    let ids: Vec<_> = objects.iter().map(|object| object.id).collect();
    machine.run(move |env| async move {
        let (store, _) = open(env, Options::default()).await;
        let mut got = Vec::new();
        for id in ids {
            got.push(store.get(id).await.unwrap().map(|stored| stored.bytes));
        }
        got
    })
}

#[test]
fn a_failed_write_stops_the_store_until_it_is_opened_again() {
    let (a, b) = (Object::numbered(1, 100), Object::numbered(2, 100));
    let faults = DiskFaults {
        write_error: 1.0,
        ..DiskFaults::default()
    };
    let (mut machine, error) = fail_while(faults, &a, &b);
    assert!(is_io(&error, io::ErrorKind::Other), "{error:?}");
    // The write changed nothing.
    assert_eq!(got(&mut machine, &[&a, &b]), [Some(a.bytes.clone()), None]);
}

#[test]
fn a_failed_sync_stops_the_store_until_it_is_opened_again() {
    let (a, b) = (Object::numbered(1, 100), Object::numbered(2, 100));
    let faults = DiskFaults {
        sync_error: 1.0,
        ..DiskFaults::default()
    };
    let (mut machine, error) = fail_while(faults, &a, &b);
    assert!(is_io(&error, io::ErrorKind::Other), "{error:?}");
    // The frame was written: recovery finds it, and makes it durable.
    let both = [Some(a.bytes.clone()), Some(b.bytes.clone())];
    assert_eq!(got(&mut machine, &[&a, &b]), both);
    machine.crash();
    assert_eq!(got(&mut machine, &[&a, &b]), both);
}

#[test]
fn a_full_disk_stops_the_store_until_it_is_opened_again() {
    let (a, b) = (Object::numbered(1, 100), Object::numbered(2, 1000));
    // Room for 50 more bytes once `a` is stored: not for `b`.
    let full = DiskFaults {
        capacity: Some(16 + 152 + 50),
        ..DiskFaults::default()
    };
    let (mut machine, error) = fail_while(full, &a, &b);
    assert!(is_io(&error, io::ErrorKind::StorageFull), "{error:?}");
    assert_eq!(got(&mut machine, &[&a, &b]), [Some(a.bytes.clone()), None]);
}

#[test]
fn a_failed_sync_of_a_new_segment_stops_the_store_and_recovery_finishes_the_segment() {
    let a = Object::numbered(1, 100);
    let mut machine = Machine::new(1, DiskFaults::default());
    let holder: Held = Rc::default();
    let keep = holder.clone();
    machine.run(move |env| async move {
        *keep.borrow_mut() = Some(open(env, Options::default()).await.0);
    });
    // The first put starts the first segment, and its sync fails.
    machine.set_faults(DiskFaults {
        sync_error: 1.0,
        ..DiskFaults::default()
    });
    let object = a.clone();
    machine.run(move |_env| async move {
        let store = held(&holder);
        let error = object.put(&store).await.unwrap_err();
        assert!(is_io(&error, io::ErrorKind::Other), "{error:?}");
        assert!(matches!(
            object.put(&store).await,
            Err(StoreError::Poisoned(_))
        ));
    });
    machine.set_faults(DiskFaults::default());
    machine.restart();
    let report = machine.run(|env| async move { open(env, Options::default()).await.1 });
    // The segment has its header: it is kept, and made durable.
    assert_eq!(
        (report.segments, report.active, report.removed),
        (1, Some(1), None)
    );
    machine.crash();
    let report = machine.run(|env| async move { open(env, Options::default()).await.1 });
    assert_eq!((report.segments, report.active), (1, Some(1)));
    assert_eq!(got(&mut machine, &[&a]), [None]);
}

#[test]
fn closing_writes_the_puts_sent_before_and_refuses_every_later_call() {
    const PUTS: u64 = 16;
    let mut machine = Machine::new(1, disk_with_syncs_of(Duration::from_millis(5)));
    let from = machine.events();
    machine.run(|env| async move {
        let (store, _) = open(env.clone(), Options::default()).await;
        let mut puts = JoinSet::new();
        for n in 0..PUTS {
            let store = store.clone();
            puts.spawn(async move { Object::numbered(n, 100).put(&store).await });
        }
        // The puts are sent, and wait for the writer.
        tokio::time::sleep(Duration::from_millis(1)).await;
        store.close().await;
        env.fs().create_dir_all(Path::new("/closed")).unwrap();
        while let Some(put) = puts.join_next().await {
            assert_eq!(put.unwrap().unwrap(), Put::Stored);
        }
        let (stored, new) = (Object::numbered(0, 100), Object::numbered(PUTS, 100));
        assert!(matches!(new.put(&store).await, Err(StoreError::Closed)));
        assert!(matches!(stored.put(&store).await, Err(StoreError::Closed)));
        assert!(matches!(
            store.get(stored.id).await,
            Err(StoreError::Closed)
        ));
        // Closing again changes nothing.
        store.close().await;
        // Another store may open the directory now, and finds every object.
        env.fs().create_dir_all(Path::new("/reopening")).unwrap();
        let (again, report) = open(env, Options::default()).await;
        assert_eq!(report.objects, PUTS);
        assert_eq!(again.get(stored.id).await.unwrap(), Some(stored.stored()));
    });
    // Nothing touched the store between the end of the close and the next opening.
    let events = machine.disk_events(from);
    let closed = events
        .iter()
        .position(|event| event.starts_with("create_dir_all /closed "))
        .unwrap();
    let reopened = closed
        + events[closed..]
            .iter()
            .position(|event| event.starts_with("create_dir_all /reopening "))
            .unwrap();
    let touched: Vec<&String> = events[closed..reopened]
        .iter()
        .filter(|event| event.contains(DIR))
        .collect();
    assert_eq!(touched, Vec::<&String>::new());
    // Every put was durable when it was answered: a power cut keeps them all.
    machine.crash();
    let all: Vec<Object> = (0..PUTS).map(|n| Object::numbered(n, 100)).collect();
    let found = got(&mut machine, &all.iter().collect::<Vec<_>>());
    assert!(found.iter().all(Option::is_some), "{found:?}");
}

#[test]
fn puts_at_once_share_their_syncs() {
    const PUTS: u64 = 64;
    let mut machine = Machine::new(1, disk_with_syncs_of(Duration::from_millis(5)));
    let from = machine.events();
    machine.run(|env| async move {
        let (store, _) = open(env, Options::default()).await;
        let mut tasks = JoinSet::new();
        for n in 0..PUTS {
            let store = store.clone();
            tasks.spawn(async move { Object::numbered(n, 100).put(&store).await.unwrap() });
        }
        while let Some(put) = tasks.join_next().await {
            assert_eq!(put.unwrap(), Put::Stored);
        }
        assert_eq!(store.stats().objects, PUTS);
    });
    let syncs = machine
        .disk_events(from)
        .iter()
        .filter(|event| event.starts_with("sync ") && event.contains(".seg "))
        .count() as u64;
    println!("{PUTS} puts at once: {syncs} syncs");
    assert!(syncs * 8 <= PUTS, "{syncs} syncs for {PUTS} puts");
}

#[test]
fn a_put_of_an_object_whose_first_copy_is_being_synced_waits_for_that_sync() {
    let mut machine = Machine::new(1, disk_with_syncs_of(Duration::from_millis(50)));
    machine.run(|env| async move {
        let (store, _) = open(env, Options::default()).await;
        // The segment exists first, so that the next put is one write and one sync.
        Object::numbered(2, 10).put(&store).await.unwrap();
        let a = Object::numbered(1, 100);
        let start = Instant::now();
        let first = {
            let (store, a) = (store.clone(), a.clone());
            tokio::spawn(async move { (a.put(&store).await.unwrap(), start.elapsed()) })
        };
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(!store.contains(a.id).await.unwrap(), "not durable yet");
        let second = a.put(&store).await.unwrap();
        let second_at = start.elapsed();
        let (first, first_at) = first.await.unwrap();
        assert_eq!((first, second), (Put::Stored, Put::AlreadyPresent));
        assert!(
            second_at >= first_at && first_at >= Duration::from_millis(50),
            "answered after {second_at:?}, the first copy durable after {first_at:?}"
        );
    });
}

#[test]
fn reads_do_not_wait_for_appends() {
    let mut machine = Machine::new(1, disk_with_syncs_of(Duration::from_millis(50)));
    machine.run(|env| async move {
        let (store, _) = open(env, Options::default()).await;
        let a = Object::numbered(1, 100);
        a.put(&store).await.unwrap();
        let writing = {
            let store = store.clone();
            tokio::spawn(async move { Object::numbered(2, 100).put(&store).await.unwrap() })
        };
        tokio::time::sleep(Duration::from_millis(5)).await;
        let start = Instant::now();
        assert_eq!(store.get(a.id).await.unwrap(), Some(a.stored()));
        let read = start.elapsed();
        assert!(read < Duration::from_millis(10), "the read took {read:?}");
        assert!(!writing.is_finished());
        writing.await.unwrap();
    });
}

#[test]
fn a_new_segment_is_durable_in_its_directory_before_it_takes_a_frame() {
    // Frames of 152 bytes, one to a segment.
    let options = Options::default().with_segment_size(300);
    let mut machine = Machine::new(1, DiskFaults::default());
    let from = machine.events();
    machine.run(move |env| async move {
        let (store, _) = open(env, options).await;
        for n in 0..4 {
            Object::numbered(n, 100).put(&store).await.unwrap();
        }
        assert_eq!(store.stats().segments, 4);
    });
    let events = machine.disk_events(from);
    let dir = Path::new(DIR).display().to_string();
    for number in 1..=4 {
        let path = segment_path(number).display().to_string();
        let find = |after: usize, what: &str| {
            events[after..]
                .iter()
                .position(|event| event.starts_with(what))
                .map_or_else(
                    || panic!("segment {number}: no {what:?} after event {after}"),
                    |i| after + i,
                )
        };
        let created = find(0, &format!("open {path} rwn -> ok"));
        let header = find(created, &format!("write {path} @0 +16 "));
        let synced = find(header, &format!("sync {path} -> ok"));
        let entry = find(synced, &format!("sync_dir {dir} -> ok"));
        let first_frame = find(created, &format!("write {path} @16 "));
        assert!(entry < first_frame, "segment {number}: {events:#?}");
    }
}

/// Where the store is made in the tests of a power cut while it is made: several
/// directories deep, none of them there before.
const DEEP: &str = "/srv/urd/objects";

/// What a boot of a host that makes a store in [`DEEP`] saw.
#[derive(Clone, Debug, Default)]
struct Making {
    /// Whether the store's directory was there before the opening.
    there: bool,
    /// What a get of the object returned, once the opening had.
    found: Option<Result<Option<Stored>, String>>,
    /// Whether the put of the object, after the first opening, was answered.
    answered: bool,
}

/// What each boot saw, when a host opens a store in [`DEEP`] and puts `object` at its first
/// boot, and the power is cut after `steps` steps, under `dir_sync` and `mode`.
fn cut_while_making(
    dir_sync: DirSync,
    mode: CrashMode,
    seed: u64,
    steps: u64,
    object: &Object,
) -> Vec<Making> {
    let mut sim = SimBuilder::new(seed).dir_sync(dir_sync).build();
    let boots: Rc<RefCell<Vec<Making>>> = Rc::default();
    let (record, object) = (boots.clone(), object.clone());
    sim.host(HOST, move |env: SimEnv| {
        let (record, object) = (record.clone(), object.clone());
        async move {
            let first = record.borrow().is_empty();
            let there = env.fs().metadata(Path::new(DEEP)).is_ok();
            record.borrow_mut().push(Making {
                there,
                ..Making::default()
            });
            let set = |found| record.borrow_mut().last_mut().unwrap().found = Some(found);
            let opened = SegStore::open(env.clone(), Path::new(DEEP), Options::default()).await;
            let store = match opened {
                Ok((store, _)) => store,
                Err(error) => {
                    set(Err(error.to_string()));
                    return std::future::pending().await;
                }
            };
            set(store
                .get(object.id)
                .await
                .map_err(|error| error.to_string()));
            if first && object.put(&store).await.is_ok() {
                record.borrow_mut().last_mut().unwrap().answered = true;
            }
            std::future::pending().await
        }
    })
    .unwrap();
    // Every operation lasts a step (1 ms) or more, so a step ends between any two operations
    // of a blocking work: a cut after each step cuts every work between each pair of its
    // operations.
    let faults = DiskFaults {
        crash_mode: mode,
        min_latency: Duration::from_millis(1),
        max_latency: Duration::from_millis(1),
        min_sync_latency: Duration::from_millis(1),
        max_sync_latency: Duration::from_millis(2),
        ..DiskFaults::default()
    };
    sim.set_disk_faults(HOST, faults).unwrap();
    for _ in 0..steps {
        sim.step().unwrap();
    }
    sim.crash(HOST).unwrap();
    sim.restart(HOST).unwrap();
    let deadline = sim.elapsed() + Duration::from_secs(5);
    while boots.borrow().len() < 2 || boots.borrow()[1].found.is_none() {
        assert!(sim.elapsed() < deadline, "the store never opened again");
        sim.step().unwrap();
    }
    boots.take()
}

#[test]
fn a_store_made_in_new_directories_survives_a_power_cut_at_any_moment() {
    // Each directory made for the store is an entry of its parent, which a disk whose
    // directories sync on their own keeps only once the parent is synced. A cut at every
    // step of the first boot, until one comes after its put was answered: a store whose
    // opening returned is there after the cut, with what it acknowledged.
    let object = Object::numbered(0, 100);
    let (mut opening, mut opened, mut acknowledged) = (0, 0, 0);
    for dir_sync in [DirSync::Journal, DirSync::Own] {
        for mode in [CrashMode::Prefix, CrashMode::AnySubset] {
            for seed in 0..8 {
                for steps in 1.. {
                    let boots = cut_while_making(dir_sync, mode, seed, steps, &object);
                    let context =
                        format!("{dir_sync:?}, {mode:?}, seed {seed}, cut after {steps} steps");
                    let (first, second) = (&boots[0], &boots[1]);
                    let found = match &second.found {
                        Some(Ok(found)) => found,
                        other => panic!("{context}: the store didn't open again: {other:?}"),
                    };
                    assert!(
                        found.is_none() || found == &Some(object.stored()),
                        "{context}: found {found:?}"
                    );
                    if first.found.is_some() {
                        assert!(second.there, "{context}: the store made is gone: {boots:?}");
                    }
                    if first.answered {
                        assert_eq!(
                            found,
                            &Some(object.stored()),
                            "{context}: the acknowledged object is lost"
                        );
                        acknowledged += 1;
                        break;
                    }
                    if first.found.is_some() {
                        opened += 1;
                    } else {
                        opening += 1;
                    }
                    assert!(steps < 1000, "{context}: the put was never answered");
                }
            }
        }
    }
    println!(
        "cuts while the store opened: {opening}, after it opened: {opened}, after its first \
         put: {acknowledged}"
    );
    assert!(opening > 0 && opened > 0 && acknowledged > 0);
}

async fn open_reading(env: SimEnv) -> (SegStore<SimEnv>, Recovery) {
    SegStore::open_reading(env, Path::new(DIR), Options::default())
        .await
        .unwrap()
}

/// Makes the directory `path`: an event to find in the trace.
async fn mark(env: &SimEnv, path: &str) {
    let (fs, path) = (env.fs().clone(), Path::new(path).to_path_buf());
    env.blocking(move || fs.create_dir_all(&path))
        .await
        .unwrap();
}

/// The events of the machine's trace between the marks `from` and `to` that change the
/// disk or wait on it.
fn writes_between(machine: &Machine, from: &str, to: &str) -> Vec<String> {
    let trace = machine.sim.trace();
    let events = trace.events();
    let at = |name: &str| {
        let start = format!("create_dir_all {name}");
        events
            .iter()
            .position(|event| event.detail.starts_with(&start))
            .unwrap()
    };
    events[at(from)..at(to)]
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
            .any(|word| event.detail.starts_with(word))
        })
        .map(ToString::to_string)
        .collect()
}

#[test]
fn a_store_opened_for_reading_reads_every_object_and_writes_nothing() {
    let (a, b, c) = (
        Object::numbered(1, 100),
        Object::numbered(2, 600),
        Object::numbered(3, 300),
    );
    let mut machine = Machine::new(1, DiskFaults::default());
    let (objects, new) = ([a.clone(), b.clone()], c.clone());
    machine.run(move |env| async move {
        let (store, _) = open(env.clone(), Options::default()).await;
        for object in &objects {
            object.put(&store).await.unwrap();
        }
        store.close().await;
        mark(&env, "/before").await;
        let (reader, report) = open_reading(env.clone()).await;
        assert_eq!((report.objects, report.active), (2, None));
        for object in &objects {
            assert!(reader.contains(object.id).await.unwrap());
            assert_eq!(reader.get(object.id).await.unwrap(), Some(object.stored()));
        }
        assert!(matches!(new.put(&reader).await, Err(StoreError::ReadOnly)));
        reader.close().await;
        mark(&env, "/after").await;
        // The store opens for writing after, as it was, and takes the put.
        let (store, _) = open(env, Options::default()).await;
        assert_eq!(new.put(&store).await.unwrap(), Put::Stored);
        store.close().await;
    });
    assert_eq!(
        writes_between(&machine, "/before", "/after"),
        Vec::<String>::new()
    );
}

#[test]
fn a_store_opened_for_reading_leaves_a_torn_tail_and_an_unfinished_segment_as_they_are() {
    let (a, b, c) = (
        Object::numbered(1, 100),
        Object::numbered(2, 600),
        Object::numbered(3, 300),
    );
    let next = c.frame();
    let first = segment_bytes(1, &[&a.frame(), &b.frame(), &next[..200]]);
    let mut machine = Machine::new(2, DiskFaults::default());
    let (objects, bytes) = ([a.clone(), b.clone()], first.clone());
    let reports = machine.run(move |env| async move {
        write_file(&env, segment_path(1), bytes).await.unwrap();
        write_file(&env, segment_path(2), vec![0; 40])
            .await
            .unwrap();
        mark(&env, "/before").await;
        let (reader, read) = open_reading(env.clone()).await;
        for object in &objects {
            assert_eq!(reader.get(object.id).await.unwrap(), Some(object.stored()));
        }
        reader.close().await;
        mark(&env, "/after").await;
        // The open for writing repairs both, as ever.
        let (store, written) = open(env, Options::default()).await;
        store.close().await;
        (read, written)
    });
    let (read, written) = reports;
    assert_eq!(
        writes_between(&machine, "/before", "/after"),
        Vec::<String>::new()
    );
    // Read: the two objects, the torn tail left in place as damage, nothing removed.
    assert_eq!((read.objects, read.torn, read.removed), (2, 0, None));
    assert_eq!(
        read.damaged,
        [Damage {
            segment: 1,
            offset: first.len() as u64 - 200,
            len: 200
        }]
    );
    // Written: the tail cut, the unfinished segment removed.
    assert_eq!((written.torn, written.removed), (200, Some(2)));
}
