//! What a status and a commit cost on a large working copy, in the simulation: files read,
//! calls to the engine, syncs.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use std::cell::RefCell;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use support::spy::{Spy, Trick};
use support::{identity, init, mkdir, urd};
use urd_cli::commands::commit::{self, What};
use urd_cli::git::IgnoreRules;
use urd_cli::repository::Location;
use urd_cli::{Exit, repo};
use urd_engine::{MAX_CALL_BYTES, MAX_ITEMS};
use urd_env::sim::{EventKind, SimBuilder, SimEnv, Trace};
use urd_env::{Env, File, Fs, OpenOptions};
use urd_types::changeset::Person;

/// The directories of the large working copy, and the files in each. The simulated disk
/// slows down as it holds more files (each close of a file looks at every file), so the
/// working copy is a thousand files: what is counted here is per call, per directory or
/// fixed, not per file.
const DIRS: usize = 50;
const FILES_PER_DIR: usize = 20;

/// Writes the large working copy in `w`: `DIRS` directories of `FILES_PER_DIR` small files,
/// each with its own contents.
async fn large(env: &SimEnv, w: &Path) {
    files(env, w, DIRS * FILES_PER_DIR).await;
}

/// Writes `count` small files in `w`, `FILES_PER_DIR` to a directory, each with its own
/// contents.
async fn files<E: Env>(env: &E, w: &Path, count: usize) {
    let (fs, w) = (env.fs().clone(), w.to_path_buf());
    env.blocking(move || {
        for d in 0..count.div_ceil(FILES_PER_DIR) {
            let dir = w.join(format!("d{d:03}"));
            fs.create_dir_all(&dir)?;
            for f in 0..FILES_PER_DIR.min(count - d * FILES_PER_DIR) {
                let file = fs.open(&dir.join(format!("f{f:02}")), &OpenOptions::create())?;
                file.write_all_at(format!("file {d} {f}\n").as_bytes(), 0)?;
                file.sync_data()?;
            }
            fs.sync_dir(&dir)?;
        }
        fs.sync_dir(&w)
    })
    .await
    .unwrap();
}

/// Leaves a mark in the trace: the making of the directory `name`.
async fn mark(env: &SimEnv, name: &str) {
    mkdir(env, &Path::new("/marks").join(name)).await;
}

/// The disk events of `trace` between the marks `from` and `to`, their paths written with
/// `/` on every system (Windows shows a path joined to `/w` as `/w\name`).
fn between(trace: &Trace, from: &str, to: &str) -> Vec<String> {
    let disk: Vec<String> = trace
        .events()
        .iter()
        .filter(|event| event.kind == EventKind::Disk)
        .map(|event| event.detail.replace('\\', "/"))
        .collect();
    let at = |name: &str| {
        let start = format!("create_dir_all /marks/{name}");
        disk.iter()
            .position(|detail| detail.starts_with(&start))
            .unwrap_or_else(|| panic!("no mark {name} in the trace"))
    };
    disk[at(from)..at(to)].to_vec()
}

/// Runs `test` as the one client of a simulation, and gives what it returned and the trace.
/// A tick is 100 ms: the test sleeps minutes for its files to settle.
fn traced<T: 'static>(
    test: impl FnOnce(SimEnv) -> std::pin::Pin<Box<dyn Future<Output = T>>>,
) -> (T, Trace) {
    let mut sim = SimBuilder::new(11)
        .tick(Duration::from_millis(100))
        .duration(Duration::from_secs(3600))
        .build();
    let out = Rc::new(RefCell::new(None));
    let result = out.clone();
    sim.client("test", move |env| {
        let run = test(env);
        async move {
            *result.borrow_mut() = Some(run.await);
            Ok(())
        }
    })
    .unwrap();
    sim.run().unwrap();
    let trace = sim.trace();
    (out.borrow_mut().take().unwrap(), trace)
}

/// A commit of a thousand small new files, then a status of the same files.
#[test]
fn a_large_commit_syncs_little_and_the_status_after_reads_nothing() {
    let ((stats, listings, dirs), trace) = traced(|env| {
        Box::pin(async move {
            let w = PathBuf::from("/w");
            init(&env, &w).await;
            large(&env, &w).await;
            // Long enough for every file to settle before the commit reads it.
            tokio::time::sleep(Duration::from_secs(300)).await;
            mark(&env, "commit").await;
            let ran = urd(&env, &w, &identity(), &["commit", "-m", "large"]).await;
            assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
            mark(&env, "status").await;
            let location = Location::of_top(w);
            let opened = repo::open(&env, &location).await.unwrap();
            let spy = Spy::new(&opened.engine, Trick::None);
            let mut warnings = Vec::new();
            let scanned = repo::scan(&env, &spy, &location, &IgnoreRules::urd(), &mut warnings)
                .await
                .unwrap();
            opened.local.close().await.unwrap();
            mark(&env, "end").await;
            assert_eq!(scanned.status.changes, []);
            let calls = spy.calls();
            (
                scanned.status.stats,
                (calls.list_dir, calls.list_tree),
                DIRS,
            )
        })
    });

    // The status after: no file read, one listing of each directory of the base: the top
    // by its changeset, each directory by the id the top's listing gave.
    assert_eq!(stats.read, 0, "{stats:?}");
    assert_eq!(stats.trusted, (DIRS * FILES_PER_DIR) as u64);
    assert_eq!(listings, (1, dirs as u64));

    // The commit: a fixed number of syncs, whatever the number of files and directories, as
    // everything is held back until the close, which is the barrier. Of the store: one as
    // the metadata store opens; one each time its file grows, as `redb` syncs a file that
    // grows, three times here for the records of the thousand contents and the index's
    // entries; at the close, the segment, which the commit made, and its directory, then the
    // metadata store's closing commit in two phases, its new length (the close shrinks the
    // file here) and its header marked clean. Measured: 11; the stat cache's save syncs nothing.
    // (Before the barrier: 94, one per directory and more.)
    let events = between(&trace, "commit", "status");
    let syncs: Vec<&String> = events
        .iter()
        .filter(|detail| detail.starts_with("sync ") || detail.starts_with("sync_dir "))
        .collect();
    println!(
        "syncs of a commit of {} files: {}: {syncs:#?}",
        DIRS * FILES_PER_DIR,
        syncs.len()
    );
    let store = syncs
        .iter()
        .filter(|sync| sync.contains("/w/.urd/store"))
        .count();
    assert!(store <= 11, "{store} syncs of the store");
    // A commit puts all its contents in one call, and its change lists in another. With no
    // sync to wait for, the store of objects may write the first content of a call before
    // the others are queued: a call is one or two groups, each one write.
    let writes: Vec<&String> = events
        .iter()
        .filter(|detail| detail.starts_with("write /w/.urd/store/objects/"))
        .collect();
    let puts = writes.len();
    assert!(
        (1..=3 + DIRS + 2).contains(&puts),
        "{puts} writes of objects: {writes:#?}"
    );
}

/// A repository in `w` with a history of one commit of a hundred files in five directories,
/// then ten of them edited, two in each directory, and settled.
async fn ten_files_edited(env: &SimEnv, w: &Path) {
    init(env, w).await;
    files(env, w, 5 * FILES_PER_DIR).await;
    tokio::time::sleep(Duration::from_secs(300)).await;
    let ran = urd(env, w, &identity(), &["commit", "-m", "first"]).await;
    assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
    for d in 0..5 {
        for f in 0..2 {
            let path = w.join(format!("d{d:03}")).join(format!("f{f:02}"));
            support::write(env, &path, format!("edited {d} {f}\n").as_bytes()).await;
        }
    }
    tokio::time::sleep(Duration::from_secs(300)).await;
}

/// The syncs among the disk events `events`, each with the call that makes it: the name of
/// the last mark before it, a call through a marking spy (`call-<n>-<name>`) or a step of
/// the test.
fn syncs_by_call(events: &[String]) -> Vec<(String, String)> {
    let mut call = String::new();
    let mut syncs = Vec::new();
    for event in events {
        if let Some(mark) = event.strip_prefix("create_dir_all /marks/") {
            let name = mark.split(' ').next().unwrap();
            call = match name.strip_prefix("call-") {
                Some(numbered) => numbered.split_once('-').unwrap().1.to_owned(),
                None => name.to_owned(),
            };
        } else if event.starts_with("sync ") || event.starts_with("sync_dir ") {
            let sync = event.split(" ->").next().unwrap().to_owned();
            syncs.push((call.clone(), sync));
        }
    }
    syncs
}

/// The syncs of a commit of ten files, each with the call that makes it: the commit of
/// `urd commit`, through a spy that marks each call of the engine in the trace, then its
/// close, which is its barrier.
#[test]
fn the_syncs_of_a_commit_of_ten_files_each_with_its_call() {
    let ((), trace) = traced(|env| {
        Box::pin(async move {
            let w = PathBuf::from("/w");
            ten_files_edited(&env, &w).await;
            let location = Location::of_top(w.clone());
            mark(&env, "open").await;
            let opened = repo::open_deferred(&env, &location).await.unwrap();
            let count = std::sync::atomic::AtomicUsize::new(0);
            let marker = env.clone();
            let marks = Box::new(move |call: &str| {
                let n = count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let name = format!("call-{n}-{call}");
                marker
                    .fs()
                    .create_dir_all(&Path::new("/marks").join(name))
                    .unwrap();
            });
            let spy = Spy::marking(&opened.engine, marks);
            let what = What {
                message: "ten".to_owned(),
                author: Person {
                    name: "Ada Lovelace".to_owned(),
                    email: "ada@example.com".to_owned(),
                },
                agent: None,
                offset: Some(0),
                only: Vec::new(),
            };
            let mut warnings = Vec::new();
            let rules = IgnoreRules::urd();
            let made = commit::commit(&env, &spy, &location, &w, what, &rules, &mut warnings).await;
            made.unwrap();
            mark(&env, "close").await;
            opened.local.close().await.unwrap();
            mark(&env, "end").await;
        })
    });
    let syncs = syncs_by_call(&between(&trace, "open", "end"));
    let (meta, segment) = (
        "sync /w/.urd/store/meta/meta.redb",
        "sync /w/.urd/store/objects/0000000000000001.seg",
    );
    let shown: Vec<(&str, &str)> = syncs
        .iter()
        .map(|(call, sync)| (call.as_str(), sync.as_str()))
        .collect();
    let mut expected = vec![
        // Opening the repository for writing: the metadata store marks its file in use.
        ("open", meta),
        // The status saves the stat cache, which syncs nothing.
        // The contents, the changeset and its tree are put, their records set, the head
        // moved, all held back: no commit is made durable. But the metadata store's file
        // grows for the records of the changeset, and `redb` syncs a file that grows, so
        // that its length is durable before any header names it; it writes no header.
        ("create_changesets", meta),
        // The close is the barrier: it syncs the segment, then the metadata store's own
        // close commits what it held back with the index's entries and the state of its
        // allocator, in two phases, and marks its header clean, one sync more.
        ("close", segment),
    ];
    expected.extend([("close", meta); 3]);
    assert_eq!(shown, expected, "{shown:#?}");
}

/// A commit of ten files edited in a repository that has a history: the syncs it makes,
/// each shown with what it syncs.
#[test]
fn a_commit_of_ten_files_makes_few_syncs() {
    let ((), trace) = traced(|env| {
        Box::pin(async move {
            let w = PathBuf::from("/w");
            ten_files_edited(&env, &w).await;
            mark(&env, "commit").await;
            let ran = urd(&env, &w, &identity(), &["commit", "-m", "ten"]).await;
            assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
            mark(&env, "end").await;
        })
    });
    let events = between(&trace, "commit", "end");
    let is_sync = |detail: &String| detail.starts_with("sync ") || detail.starts_with("sync_dir ");
    let syncs: Vec<String> = events
        .iter()
        .filter(|detail| is_sync(detail))
        .map(|detail| detail.split(" ->").next().unwrap().to_owned())
        .collect();
    println!("syncs of a commit of ten files: {}", syncs.len());
    for sync in &syncs {
        println!("  {sync}");
    }
    // Of the store: one at the opening, one as the metadata store's file grows, and four at
    // the close, which is the barrier: the segment, then the metadata store's closing commit
    // in two phases and its header marked clean. Measured: 6. The stat cache's save syncs nothing.
    let store: Vec<&String> = syncs
        .iter()
        .filter(|sync| sync.contains("/w/.urd/store"))
        .collect();
    assert!(
        store.len() <= 6,
        "{} syncs of the store: {store:#?}",
        store.len()
    );
    // The opening and the status come before the stat cache is saved, which syncs nothing.
    let objects = events
        .iter()
        .take_while(|detail| !detail.contains("stat-cache"))
        .filter(|detail| is_sync(detail))
        .filter(|sync| sync.contains("/store/objects") || sync.contains("/store "))
        .count();
    assert_eq!(objects, 0, "syncs of the opening: {syncs:#?}");
    assert!(
        events.iter().any(|detail| detail.contains("stat-cache")),
        "the stat cache was saved"
    );
    assert!(
        !syncs.iter().any(|sync| sync.contains("/wc")),
        "the stat cache's save synced: {syncs:#?}"
    );
}

/// A status of a thousand settled files, with the cache warm, lists nothing of the base;
/// after ten files are edited in five directories, it lists those five, by their ids; after
/// their commit, the top and those five; then nothing again. A status against the changeset
/// before lists the base only where it differs, and leaves the cache as it was for the head.
#[test]
fn a_status_lists_the_base_only_where_the_working_copy_or_the_base_changed() {
    let (listings, trace) = traced(|env| {
        Box::pin(async move {
            let w = PathBuf::from("/w");
            init(&env, &w).await;
            large(&env, &w).await;
            tokio::time::sleep(Duration::from_secs(300)).await;
            let ran = urd(&env, &w, &identity(), &["commit", "-m", "large"]).await;
            assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
            let location = Location::of_top(w.clone());
            let first = support::head(&env, &w).await;
            let mut listings = vec![status_listings(&env, &location, None).await];
            mark(&env, "warm").await;
            listings.push(status_listings(&env, &location, None).await);
            mark(&env, "warm-end").await;
            for d in 0..5 {
                for f in 0..2 {
                    let path = w.join(format!("d{:03}", d * 7)).join(format!("f{f:02}"));
                    support::write(&env, &path, format!("edited {d} {f}\n").as_bytes()).await;
                }
            }
            tokio::time::sleep(Duration::from_secs(300)).await;
            listings.push(status_listings(&env, &location, None).await);
            listings.push(status_listings(&env, &location, None).await);
            let ran = urd(&env, &w, &identity(), &["commit", "-m", "ten"]).await;
            assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
            listings.push(status_listings(&env, &location, None).await);
            listings.push(status_listings(&env, &location, None).await);
            listings.push(status_listings(&env, &location, first).await);
            listings.push(status_listings(&env, &location, None).await);
            listings
        })
    });
    assert_eq!(
        listings,
        [
            // The first after the commit records the tree's ids; then nothing is listed.
            (1, DIRS as u64, 0),
            (0, 0, 0),
            // Ten files edited in five directories: those five, each time.
            (0, 5, 10),
            (0, 5, 10),
            // Their commit: the top and the five; then nothing.
            (1, 5, 0),
            (0, 0, 0),
            // Against the changeset before: the top and the five, which differ.
            (1, 5, 10),
            // And against the head again, nothing more than before.
            (0, 0, 0),
        ]
    );
    // The warm status, from the trace: a listing of each directory, no file opened, nothing
    // written.
    let events = between(&trace, "warm", "warm-end");
    let listed = events
        .iter()
        .filter(|detail| detail.starts_with("read_dir_with_metadata /w"))
        .count();
    assert_eq!(listed, DIRS + 1, "{events:#?}");
    let files = events
        .iter()
        .filter(|detail| detail.starts_with("open /w/d"))
        .count();
    assert_eq!(files, 0, "{events:#?}");
    let written = events.iter().filter(|detail| {
        ["write /w", "rename ", "sync", "remove_"]
            .iter()
            .any(|word| detail.starts_with(word))
    });
    assert_eq!(written.count(), 0, "{events:#?}");
}

/// The listings of the base that a status of the working copy at `location` made, against
/// `base` if given, else against the head: by path, by id, and the changes it found.
async fn status_listings<E: Env>(
    env: &E,
    location: &Location,
    base: Option<urd_types::id::ChangesetId>,
) -> (u64, u64, usize) {
    let opened = repo::open_reading(env, location).await.unwrap();
    let spy = Spy::new(&opened.engine, Trick::None);
    let mut warnings = Vec::new();
    let rules = IgnoreRules::urd();
    let status = match base {
        Some(base) => {
            repo::scan_against(env, &spy, location, Some(base), &rules, &mut warnings).await
        }
        None => repo::scan(env, &spy, location, &rules, &mut warnings)
            .await
            .map(|scanned| scanned.status),
    };
    opened.local.close().await.unwrap();
    let calls = spy.calls();
    (
        calls.list_dir,
        calls.list_tree,
        status.unwrap().changes.len(),
    )
}

/// A commit whose new files hold contents the engine has reads none of them again, and puts
/// only the contents it lacks.
#[test]
fn a_commit_reads_no_contents_that_the_engine_has() {
    let ((first, second), trace) = traced(|env| {
        Box::pin(async move {
            let w = PathBuf::from("/w");
            init(&env, &w).await;
            for name in ["a", "b", "c"] {
                support::write(&env, &w.join("orig").join(name), name.as_bytes()).await;
            }
            tokio::time::sleep(Duration::from_secs(300)).await;
            let location = Location::of_top(w.clone());
            let first = commit_with_spy(&env, &location, "first").await;
            // Copies of what the engine has, and one new content.
            for name in ["a", "b", "c"] {
                support::write(&env, &w.join("copy").join(name), name.as_bytes()).await;
            }
            support::write(&env, &w.join("copy").join("d"), b"d").await;
            tokio::time::sleep(Duration::from_secs(300)).await;
            mark(&env, "second").await;
            let second = commit_with_spy(&env, &location, "second").await;
            mark(&env, "end").await;
            (first, second)
        })
    });
    // The first commit puts each of its three contents, once.
    assert_eq!((first.asked, first.put), (3, 3));
    // The second asks about its four, and puts the one the engine lacks.
    assert_eq!((second.asked, second.put), (4, 1));
    // Its reads of the working copy: the status reads each new file once, and the commit
    // reads the one content to put again, to check it: five in all.
    let reads = between(&trace, "second", "end")
        .iter()
        .filter(|detail| detail.starts_with("open /w/copy/"))
        .count();
    assert_eq!(reads, 5);
}

/// Several new files with the same contents: the engine is asked about it once, and the
/// commit reads it and puts it once.
#[test]
fn a_content_of_several_files_is_asked_read_and_put_once() {
    let (calls, trace) = traced(|env| {
        Box::pin(async move {
            let w = PathBuf::from("/w");
            init(&env, &w).await;
            for name in ["a", "b", "c"] {
                support::write(&env, &w.join("same").join(name), b"same").await;
            }
            tokio::time::sleep(Duration::from_secs(300)).await;
            mark(&env, "commit").await;
            let calls = commit_with_spy(&env, &Location::of_top(w), "copies").await;
            mark(&env, "end").await;
            calls
        })
    });
    assert_eq!((calls.asked, calls.put), (1, 1), "{calls:?}");
    // The status reads each new file once, and the commit reads the content again, once, to
    // check it.
    let reads = between(&trace, "commit", "end")
        .iter()
        .filter(|detail| detail.starts_with("open /w/same/"))
        .count();
    assert_eq!(reads, 4);
}

/// One content more than a call may hold: two calls, the first one full, which the engine
/// takes. On the real disk, as the simulated one slows down with many files.
#[test]
fn contents_one_more_than_a_call_holds_go_in_two_calls() {
    let calls = support::on_real(|env, dir| async move {
        let w = dir.join("w");
        init(&env, &w).await;
        files(&env, &w, MAX_ITEMS + 1).await;
        commit_with_spy(&env, &Location::of_top(w), "many").await
    });
    let max = MAX_ITEMS as u64;
    assert_eq!(
        (calls.put_contents, calls.put, calls.largest_put),
        (2, max + 1, max),
        "{calls:?}"
    );
}

/// Contents that fill a call to its bound of bytes, then one byte more: the engine takes the
/// full call, and the byte goes in a second one. On the real disk, to keep the contents out
/// of memory.
#[test]
fn contents_past_the_bound_of_bytes_go_in_a_second_call() {
    let calls = support::on_real(|env, dir| async move {
        let w = dir.join("w");
        init(&env, &w).await;
        let full = usize::try_from(MAX_CALL_BYTES).unwrap();
        support::write(&env, &w.join("a"), &vec![b'a'; full / 2]).await;
        support::write(&env, &w.join("b"), &vec![b'b'; full - full / 2]).await;
        support::write(&env, &w.join("c"), b"c").await;
        commit_with_spy(&env, &Location::of_top(w), "full").await
    });
    assert_eq!((calls.put_contents, calls.put), (2, 3), "{calls:?}");
    assert_eq!(calls.largest_put_bytes, MAX_CALL_BYTES, "{calls:?}");
}

/// A commit through the engine behind a [`Spy`]: the calls it made.
async fn commit_with_spy<E: Env>(
    env: &E,
    location: &Location,
    message: &str,
) -> support::spy::Calls {
    let opened = repo::open(env, location).await.unwrap();
    let spy = Spy::new(&opened.engine, Trick::None);
    let mut warnings = Vec::new();
    let what = What {
        message: message.to_owned(),
        author: Person {
            name: "Ada Lovelace".to_owned(),
            email: "ada@example.com".to_owned(),
        },
        agent: None,
        offset: Some(0),
        only: Vec::new(),
    };
    let rules = IgnoreRules::urd();
    let made = commit::commit(
        env,
        &spy,
        location,
        &location.top,
        what,
        &rules,
        &mut warnings,
    )
    .await;
    opened.local.close().await.unwrap();
    made.unwrap();
    spy.calls()
}
