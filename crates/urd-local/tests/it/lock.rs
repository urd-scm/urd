//! The lock of a repository: taken before anything else is read, held until the close or
//! the last clone, waited for if asked, freed by a crash, and freed only once both stores
//! are closed. Shared by the openings for reading, alone for every other.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use support::{
    Machine, Object, find, hold, in_sim, init, lock_events, lock_file_events, mark, open,
    open_reading, remove_tree, repo, runtime, scratch_dir,
};
use tokio::time::Instant;
use urd_env::sim::{EventKind, SimEnv};
use urd_env::{LockKind, RealEnv};
use urd_local::{Bug, LOCK_RETRY, Local, OpenError, Options};
use urd_store::{ObjectBackend, Stored};

type Held = Rc<RefCell<Option<Local<SimEnv>>>>;

/// A wait for the lock as long as a command's.
const LONG_WAIT: Duration = Duration::from_secs(5);

fn lock_path() -> String {
    repo().join("lock").display().to_string()
}

fn is_busy(error: &OpenError) -> bool {
    matches!(error, OpenError::Busy { lock } if *lock == repo().join("lock"))
}

fn waiting(wait: Duration) -> Options {
    Options::default().with_lock_wait(wait)
}

#[test]
fn a_second_open_while_the_first_holds_the_lock_is_busy_at_once() {
    in_sim(1, |env| async move {
        let first = init(&env).await.unwrap();
        let start = Instant::now();
        let error = open(&env).await.unwrap_err();
        assert!(is_busy(&error), "{error:?}");
        let error = init(&env).await.unwrap_err();
        assert!(is_busy(&error), "{error:?}");
        let took = start.elapsed();
        assert!(took < Duration::from_millis(10), "{took:?}");
        first.close().await.unwrap();
        open(&env).await.unwrap().close().await.unwrap();
    });
}

#[test]
fn with_a_wait_an_open_succeeds_once_the_holder_closes() {
    in_sim(1, |env| async move {
        let first = init(&env).await.unwrap();
        let start = Instant::now();
        let closing = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(120)).await;
            first.close().await.unwrap();
        });
        let second = Local::open(env.clone(), &repo(), waiting(Duration::from_secs(1)))
            .await
            .unwrap();
        let took = start.elapsed();
        closing.await.unwrap();
        // Tried at 0, 50, 100 and 150 ms.
        assert!(
            took >= 3 * LOCK_RETRY && took < 3 * LOCK_RETRY + Duration::from_millis(10),
            "{took:?}"
        );
        second.close().await.unwrap();
    });
}

#[test]
fn with_a_wait_an_open_fails_after_exactly_the_wait() {
    let mut machine = Machine::new(1);
    let holder: Held = Rc::default();
    let keep = holder.clone();
    machine.run(move |env| async move {
        *keep.borrow_mut() = Some(init(&env).await.unwrap());
    });
    for (wait, tries) in [(30, 2), (50, 2), (230, 6), (0, 1)] {
        let wait = Duration::from_millis(wait);
        let from = machine.events();
        let took = machine.run(move |env| async move {
            let start = Instant::now();
            let error = Local::open(env, &repo(), waiting(wait)).await.unwrap_err();
            assert!(is_busy(&error), "{error:?}");
            start.elapsed()
        });
        assert!(
            took >= wait && took < wait + Duration::from_millis(5),
            "a wait of {wait:?} took {took:?}"
        );
        let tried = machine
            .disk_events(from)
            .iter()
            .filter(|event| event.starts_with(&format!("lock {} ", lock_path())))
            .count();
        assert_eq!(tried, tries, "a wait of {wait:?}");
    }
    assert!(holder.borrow().is_some());
}

#[test]
fn a_crash_or_a_restart_frees_the_lock() {
    let mut machine = Machine::new(1);
    for lose in ["crash", "restart"] {
        let holder: Held = Rc::default();
        let keep = holder.clone();
        machine.run(move |env| async move {
            let local = match open(&env).await {
                Err(OpenError::NotARepository { .. }) => init(&env).await,
                other => other,
            };
            *keep.borrow_mut() = Some(local.unwrap());
            assert!(is_busy(&open(&env).await.unwrap_err()));
        });
        if lose == "crash" {
            machine.crash();
        } else {
            machine.restart();
        }
        drop(holder);
        machine.run(|env| async move { open(&env).await.unwrap().close().await.unwrap() });
    }
}

/// The disk events between the marks `/start` and `/end`.
fn between_marks(machine: &Machine, from: usize) -> Vec<String> {
    let events = machine.disk_events(from);
    let start = find(&events, 0, "create_dir_all /start ").unwrap();
    let end = find(&events, start, "create_dir_all /end ").unwrap();
    events[start + 1..end].to_vec()
}

/// Checks that in `events`, the lock of the repository is freed once, after the last event
/// on the metadata store's file.
fn freed_after_the_stores(events: &[String]) {
    let unlock = format!("unlock {} ", lock_path());
    let freed: Vec<usize> = (0..events.len())
        .filter(|&i| events[i].starts_with(&unlock))
        .collect();
    assert_eq!(freed.len(), 1, "{events:#?}");
    let meta = repo().join("meta").display().to_string();
    let last_store = events.iter().rposition(|event| event.contains(&meta));
    assert!(
        last_store.is_some_and(|last| last < freed[0]),
        "{events:#?}"
    );
}

#[test]
fn close_frees_the_lock_only_once_both_stores_are_closed() {
    let mut machine = Machine::new(1);
    let from = machine.events();
    machine.run(|env| async move {
        let local = init(&env).await.unwrap();
        let object = Object::numbered(1, 100);
        local.put(object.ty, object.id, object.bytes).await.unwrap();
        local
            .set_record(b"k".to_vec(), b"v".to_vec())
            .await
            .unwrap();
        mark(&env, "/start");
        local.close().await.unwrap();
        mark(&env, "/end");
    });
    freed_after_the_stores(&between_marks(&machine, from));
}

#[test]
fn dropping_every_clone_frees_the_lock_once_both_stores_are_closed() {
    let mut machine = Machine::new(1);
    let from = machine.events();
    machine.run(|env| async move {
        let local = init(&env).await.unwrap();
        let clone = local.clone();
        let object = Object::numbered(1, 100);
        local.put(object.ty, object.id, object.bytes).await.unwrap();
        clone
            .set_record(b"k".to_vec(), b"v".to_vec())
            .await
            .unwrap();
        mark(&env, "/start");
        drop(local);
        assert!(is_busy(&open(&env).await.unwrap_err()));
        drop(clone);
        let again = Local::open(env.clone(), &repo(), waiting(Duration::from_secs(1)))
            .await
            .unwrap();
        mark(&env, "/end");
        again.close().await.unwrap();
    });
    let events = between_marks(&machine, from);
    let lock = format!("lock {} ", lock_path());
    let taken = events
        .iter()
        .rposition(|event| event.starts_with(&lock))
        .unwrap();
    freed_after_the_stores(&events[..taken]);
}

#[test]
fn the_lock_is_taken_before_anything_else_in_the_directory_is_read() {
    let mut machine = Machine::new(1);
    let from = machine.events();
    machine.run(|env| async move {
        mark(&env, "/start");
        init(&env).await.unwrap().close().await.unwrap();
        mark(&env, "/middle");
        open(&env).await.unwrap().close().await.unwrap();
        mark(&env, "/end");
    });
    let events = machine.disk_events(from);
    let start = find(&events, 0, "create_dir_all /start ").unwrap();
    let middle = find(&events, start, "create_dir_all /middle ").unwrap();
    let end = find(&events, middle, "create_dir_all /end ").unwrap();
    let inside = format!("{}", repo().join("x").display());
    let inside = inside.trim_end_matches('x');
    for (what, from, to) in [("init", start, middle), ("open", middle, end)] {
        // The turnstile first, then the lock itself, before anything else.
        let first_inside = (from..to).find(|&i| events[i].contains(inside)).unwrap();
        assert!(
            events[first_inside].starts_with(&format!("lock {} exclusive", turnstile_path())),
            "{what}: {:#?}",
            &events[from..to]
        );
        let first_else = (from..to)
            .find(|&i| events[i].contains(inside) && !on_turnstile(&events[i]))
            .unwrap();
        assert!(
            events[first_else].starts_with(&format!("lock {} exclusive", lock_path())),
            "{what}: {:#?}",
            &events[from..to]
        );
    }
}

/// The path of the turnstile of the lock, as the trace shows it.
fn turnstile_path() -> String {
    repo().join("intent").display().to_string()
}

/// Whether `event` takes or frees the turnstile of the lock.
fn on_turnstile(event: &str) -> bool {
    let path = turnstile_path();
    event.starts_with(&format!("lock {path} ")) || event.starts_with(&format!("unlock {path} "))
}

#[test]
fn a_refused_open_touches_neither_store() {
    for bug in [None, Some(Bug::StoresBeforeLock)] {
        let mut machine = Machine::new(1);
        let holder: Held = Rc::default();
        let keep = holder.clone();
        let from = machine.events();
        machine.run(move |env| async move {
            let local = init(&env).await.unwrap();
            let object = Object::numbered(1, 100);
            local.put(object.ty, object.id, object.bytes).await.unwrap();
            local
                .set_record(b"k".to_vec(), b"v".to_vec())
                .await
                .unwrap();
            *keep.borrow_mut() = Some(local);
            mark(&env, "/start");
            let options = bug.map_or_else(Options::default, |bug| Options::default().with_bug(bug));
            let error = Local::open(env.clone(), &repo(), options)
                .await
                .unwrap_err();
            // The bug may fail otherwise: what counts is what it touched.
            assert!(bug.is_some() || is_busy(&error), "{error:?}");
            mark(&env, "/end");
        });
        let events = between_marks(&machine, from);
        // The lock and its turnstile, and nothing else.
        let lock = format!("lock {} ", lock_path());
        let touched: Vec<&String> = events
            .iter()
            .filter(|e| !e.starts_with(&lock) && !on_turnstile(e))
            .collect();
        match bug {
            None => assert_eq!(touched, Vec::<&String>::new()),
            Some(bug) => assert!(!touched.is_empty(), "{bug:?} is not caught"),
        }
        drop(holder);
    }
}

#[test]
fn two_openings_for_reading_hold_the_lock_at_once() {
    let mut machine = Machine::new(1);
    let from = machine.events();
    let object = Object::numbered(1, 100);
    let expected = Some(Stored {
        ty: object.ty,
        bytes: object.bytes.clone(),
    });
    let found = machine.run(move |env| async move {
        let local = init(&env).await.unwrap();
        local.put(object.ty, object.id, object.bytes).await.unwrap();
        local.close().await.unwrap();
        mark(&env, "/start");
        let first = open_reading(&env).await.unwrap();
        let second = open_reading(&env).await.unwrap();
        // Both answer while both are open.
        let found = (
            first.get(object.id).await.unwrap(),
            second.get(object.id).await.unwrap(),
        );
        first.close().await.unwrap();
        second.close().await.unwrap();
        mark(&env, "/end");
        found
    });
    assert_eq!(found, (expected.clone(), expected));
    let locks: Vec<String> = lock_events(&between_marks(&machine, from))
        .into_iter()
        .map(|(_, said)| said)
        .collect();
    assert_eq!(
        locks,
        [
            "lock shared taken",
            "lock shared taken",
            "unlock shared",
            "unlock shared"
        ]
    );
}

#[test]
fn an_open_or_an_init_while_a_reader_holds_the_lock_is_busy_or_waits() {
    in_sim(1, |env| async move {
        init(&env).await.unwrap().close().await.unwrap();
        let reader = open_reading(&env).await.unwrap();
        let start = Instant::now();
        let error = open(&env).await.unwrap_err();
        assert!(is_busy(&error), "{error:?}");
        let error = init(&env).await.unwrap_err();
        assert!(is_busy(&error), "{error:?}");
        assert!(start.elapsed() < Duration::from_millis(10));
        let start = Instant::now();
        let closing = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(120)).await;
            reader.close().await.unwrap();
        });
        let writer = Local::open(env.clone(), &repo(), waiting(Duration::from_secs(1)))
            .await
            .unwrap();
        let took = start.elapsed();
        closing.await.unwrap();
        // Tried at 0, 50, 100 and 150 ms.
        assert!(
            took >= 3 * LOCK_RETRY && took < 3 * LOCK_RETRY + Duration::from_millis(10),
            "{took:?}"
        );
        writer.close().await.unwrap();
    });
}

#[test]
fn an_opening_for_reading_while_a_writer_holds_the_lock_is_busy_or_waits() {
    in_sim(1, |env| async move {
        let writer = init(&env).await.unwrap();
        let start = Instant::now();
        let error = open_reading(&env).await.unwrap_err();
        assert!(is_busy(&error), "{error:?}");
        assert!(start.elapsed() < Duration::from_millis(10));
        let start = Instant::now();
        let closing = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(120)).await;
            writer.close().await.unwrap();
        });
        let reader = Local::open_reading(env.clone(), &repo(), waiting(Duration::from_secs(1)))
            .await
            .unwrap();
        let took = start.elapsed();
        closing.await.unwrap();
        assert!(
            took >= 3 * LOCK_RETRY && took < 3 * LOCK_RETRY + Duration::from_millis(10),
            "{took:?}"
        );
        reader.close().await.unwrap();
    });
}

#[test]
fn an_opening_for_reading_takes_the_lock_shared_before_anything_else_is_read() {
    let mut machine = Machine::new(1);
    let from = machine.events();
    machine.run(|env| async move {
        init(&env).await.unwrap().close().await.unwrap();
        mark(&env, "/start");
        open_reading(&env).await.unwrap().close().await.unwrap();
        mark(&env, "/end");
    });
    let events = between_marks(&machine, from);
    let inside = format!("{}", repo().join("x").display());
    let inside = inside.trim_end_matches('x');
    // The turnstile first, then the lock itself, before anything else.
    let first_inside = events.iter().find(|event| event.contains(inside)).unwrap();
    assert!(
        first_inside.starts_with(&format!("lock {} shared", turnstile_path())),
        "{events:#?}"
    );
    let first_else = events
        .iter()
        .find(|event| event.contains(inside) && !on_turnstile(event))
        .unwrap();
    assert!(
        first_else.starts_with(&format!("lock {} shared", lock_path())),
        "{events:#?}"
    );
}

/// How long each of four readers holds the repository open, in milliseconds: unequal, so
/// that they come and go out of step, and one of them nearly always holds the lock.
const READS: [u64; 4] = [23, 31, 37, 43];

/// The disk events of the machine from `from` on, with their times.
fn timed_events(machine: &Machine, from: usize) -> Vec<(Duration, String)> {
    machine
        .sim
        .trace()
        .events()
        .iter()
        .skip(from)
        .filter(|event| event.kind == EventKind::Disk)
        .map(|event| (event.at, event.detail.clone()))
        .collect()
}

#[test]
fn a_writer_among_readers_that_keep_coming_gets_in_behind_the_turnstile() {
    let mut machine = Machine::new(1);
    let from = machine.events();
    let (waited, reads) = machine.run(|env| async move {
        init(&env).await.unwrap().close().await.unwrap();
        mark(&env, "/start");
        let stop = Instant::now() + Duration::from_secs(3);
        let mut readers = Vec::new();
        for ms in READS {
            let env = env.clone();
            readers.push(tokio::spawn(async move {
                let mut reads = 0;
                while Instant::now() < stop {
                    let local = Local::open_reading(env.clone(), &repo(), waiting(LONG_WAIT))
                        .await
                        .unwrap();
                    tokio::time::sleep(Duration::from_millis(ms)).await;
                    local.close().await.unwrap();
                    reads += 1;
                }
                reads
            }));
        }
        // A commit, half a second in.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let start = Instant::now();
        let writer = Local::open(env.clone(), &repo(), waiting(LONG_WAIT))
            .await
            .unwrap();
        let waited = start.elapsed();
        let object = Object::numbered(1, 100);
        writer
            .put(object.ty, object.id, object.bytes)
            .await
            .unwrap();
        writer.close().await.unwrap();
        let mut reads = Vec::new();
        for reader in readers {
            reads.push(reader.await.unwrap());
        }
        (waited, reads)
    });
    // Well within its wait: once at the turnstile, it waits for the readers already past it.
    assert!(waited < Duration::from_millis(150), "{waited:?}");
    // The readers went on, before and after.
    assert!(reads.iter().all(|&reads| reads > 20), "{reads:?}");
    let events = timed_events(&machine, from);
    let at = |start: usize, said: &str| {
        (start..events.len())
            .find(|&i| events[i].1.starts_with(said))
            .unwrap_or_else(|| panic!("no {said:?} from event {start}"))
    };
    let start = at(0, "create_dir_all /start ");
    let turnstile = at(
        start,
        &format!("lock {} exclusive -> taken", turnstile_path()),
    );
    let taken = at(
        turnstile,
        &format!("lock {} exclusive -> taken", lock_path()),
    );
    let freed = at(taken, &format!("unlock {} exclusive", lock_path()));
    // At most one reader's command once it holds the turnstile, and one retry.
    let held = events[taken].0.saturating_sub(events[turnstile].0);
    println!(
        "the writer waited {waited:?}, {held:?} of it holding the turnstile; the readers \
         read {reads:?} times"
    );
    let longest = Duration::from_millis(READS[3]);
    assert!(held <= longest + LOCK_RETRY, "{held:?}");
    // No reader took the lock from the moment the writer held the turnstile until it freed
    // the lock.
    let shared = format!("lock {} shared -> taken", lock_path());
    let slipped: Vec<&(Duration, String)> = events[turnstile..freed]
        .iter()
        .filter(|(_, event)| event.starts_with(&shared))
        .collect();
    assert_eq!(slipped, Vec::<&(Duration, String)>::new());
}

#[test]
fn a_writer_holds_the_turnstile_until_it_holds_the_lock_and_a_reader_only_passes_it() {
    let mut machine = Machine::new(1);
    let from = machine.events();
    machine.run(|env| async move {
        mark(&env, "/start");
        init(&env).await.unwrap().close().await.unwrap();
        mark(&env, "/reading");
        open_reading(&env).await.unwrap().close().await.unwrap();
        mark(&env, "/writing");
        open(&env).await.unwrap().close().await.unwrap();
        mark(&env, "/end");
    });
    let events = machine.disk_events(from);
    let marks: Vec<usize> = ["/start", "/reading", "/writing", "/end"]
        .iter()
        .map(|name| find(&events, 0, &format!("create_dir_all {name} ")).unwrap())
        .collect();
    let writer = [
        "lock intent exclusive taken",
        "lock lock exclusive taken",
        "unlock intent exclusive",
        "unlock lock exclusive",
    ];
    let reader = [
        "lock intent shared taken",
        "unlock intent shared",
        "lock lock shared taken",
        "unlock lock shared",
    ];
    for (what, from, to, expected) in [
        ("init", marks[0], marks[1], writer),
        ("open_reading", marks[1], marks[2], reader),
        ("open", marks[2], marks[3], writer),
    ] {
        let found = lock_file_events(&events[from..to]);
        let said: Vec<&str> = found.iter().map(|(_, said)| said.as_str()).collect();
        assert_eq!(said, expected, "{what}: {:#?}", &events[from..to]);
        // Freed at once: the writer as soon as it holds the lock, the reader as soon as it
        // passed.
        assert_eq!(
            found[1].0 + 1,
            found[2].0,
            "{what}: {:#?}",
            &events[from..to]
        );
    }
}

#[test]
fn the_turnstile_and_the_lock_share_one_wait() {
    let mut machine = Machine::new(1);
    machine.run(|env| async move {
        init(&env).await.unwrap().close().await.unwrap();
    });
    for reading in [false, true] {
        let from = machine.events();
        let took = machine.run(move |env| async move {
            // Another writer at the turnstile for 120 ms, and the lock held against this
            // opening for 400 ms.
            let turnstile = hold(&env, "intent", LockKind::Exclusive).await;
            let against = if reading {
                LockKind::Exclusive
            } else {
                LockKind::Shared
            };
            let lock = hold(&env, "lock", against).await;
            let freeing = async move {
                tokio::time::sleep(Duration::from_millis(120)).await;
                drop(turnstile);
                tokio::time::sleep(Duration::from_millis(280)).await;
                drop(lock);
            };
            let opening = async {
                let start = Instant::now();
                let wait = waiting(Duration::from_millis(230));
                let opened = if reading {
                    Local::open_reading(env.clone(), &repo(), wait).await
                } else {
                    Local::open(env.clone(), &repo(), wait).await
                };
                let error = opened.unwrap_err();
                assert!(is_busy(&error), "{error:?}");
                start.elapsed()
            };
            let (took, ()) = tokio::join!(opening, freeing);
            took
        });
        // One wait for both: the turnstile tried at 0, 50, 100 and 150 ms, where it is
        // taken; the lock at 150, 200 and 230 ms, when the wait is over.
        let wait = Duration::from_millis(230);
        assert!(
            took >= wait && took < wait + Duration::from_millis(5),
            "reading {reading}: {took:?}"
        );
        let tried = |name: &str| {
            let tries = format!("lock {} ", repo().join(name).display());
            machine
                .disk_events(from)
                .iter()
                .filter(|event| event.starts_with(&tries))
                .count()
        };
        // The test's own two holds are among them.
        assert_eq!(
            (tried("intent"), tried("lock")),
            (5, 4),
            "reading {reading}"
        );
    }
    machine.run(|env| async move { open(&env).await.unwrap().close().await.unwrap() });
}

#[test]
fn readers_share_the_lock_and_exclude_writers_on_a_real_disk() {
    let env = RealEnv::new();
    let scratch = scratch_dir(&env);
    let dir = scratch.join("repo");
    let busy = |opened: Result<Local<RealEnv>, OpenError>| {
        assert!(matches!(opened, Err(OpenError::Busy { .. })), "{opened:?}");
    };
    runtime().block_on(async {
        let reading = || Local::open_reading(env.clone(), &dir, Options::default());
        Local::init(env.clone(), &dir, Options::default())
            .await
            .unwrap()
            .close()
            .await
            .unwrap();
        // Two readers of one process, each through a handle of its own.
        let first = reading().await.unwrap();
        let second = reading().await.unwrap();
        busy(Local::open(env.clone(), &dir, Options::default()).await);
        busy(Local::init(env.clone(), &dir, Options::default()).await);
        first.close().await.unwrap();
        busy(Local::open(env.clone(), &dir, Options::default()).await);
        // A writer that waits gets in once the last reader closes.
        let writing = Local::open(env.clone(), &dir, waiting(Duration::from_secs(10)));
        let (writer, closed) = tokio::join!(writing, async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            second.close().await
        });
        closed.unwrap();
        let writer = writer.unwrap();
        // And a reader is busy while it holds the lock.
        busy(reading().await);
        writer.close().await.unwrap();
        reading().await.unwrap().close().await.unwrap();
    });
    remove_tree(&env, &scratch);
}

#[test]
fn two_opens_in_one_process_exclude_each_other_on_a_real_disk() {
    let env = RealEnv::new();
    let scratch = scratch_dir(&env);
    let dir = scratch.join("repo");
    runtime().block_on(async {
        let first = Local::init(env.clone(), &dir, Options::default())
            .await
            .unwrap();
        let busy = Local::open(env.clone(), &dir, Options::default()).await;
        assert!(matches!(busy, Err(OpenError::Busy { .. })), "{busy:?}");
        let waiting = Local::open(env.clone(), &dir, waiting(Duration::from_secs(10)));
        let (waited, closed) = tokio::join!(waiting, async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            first.close().await
        });
        closed.unwrap();
        waited.unwrap().close().await.unwrap();
    });
    remove_tree(&env, &scratch);
}
