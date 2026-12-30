//! What a command writes, on the simulated disk: a command that only reads writes no byte
//! and syncs nothing, in the repository or anywhere else, once the repository was closed
//! cleanly and the working copy has settled.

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

use support::{identity, init, mkdir, no_vars, urd, write};
use urd_cli::git::IgnoreRules;
use urd_cli::repository::Location;
use urd_cli::{Exit, repo};
use urd_env::sim::{EventKind, SimBuilder, SimEnv, Trace};

/// Runs `test` as the one client of a simulation, and gives what it returned and the trace.
/// A tick is 100 ms: the test sleeps minutes for its files to settle.
fn traced<T: 'static>(
    test: impl FnOnce(SimEnv) -> std::pin::Pin<Box<dyn Future<Output = T>>>,
) -> (T, Trace) {
    let mut sim = SimBuilder::new(13)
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

/// The events between the marks `from` and `to` that change the disk or wait on it, their
/// paths written with `/` on every system.
fn writes_between(trace: &Trace, from: &str, to: &str) -> Vec<String> {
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
    disk[at(from)..at(to)]
        .iter()
        .filter(|detail| {
            [
                "write ",
                "set_len ",
                "sync ",
                "sync_dir ",
                "sync_fs ",
                "rename ",
                "remove_",
                "create_dir_all /w",
            ]
            .iter()
            .any(|word| detail.starts_with(word))
        })
        .cloned()
        .collect()
}

/// How many times the stat cache was saved between the marks `from` and `to`: each save
/// renames its new file into place.
fn cache_saves(trace: &Trace, from: &str, to: &str) -> usize {
    writes_between(trace, from, to)
        .iter()
        .filter(|detail| detail.starts_with("rename /w/.urd/wc/stat-cache.tmp"))
        .count()
}

/// How many files of the working copy were opened between the marks `from` and `to`: the
/// files a status read.
fn files_read(trace: &Trace, from: &str, to: &str) -> usize {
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
    disk[at(from)..at(to)]
        .iter()
        .filter(|detail| detail.starts_with("open /w/d"))
        .count()
}

/// A status right after ten files were edited reads them, after it took the file system's
/// clock from `.urd/wc/clock`; it syncs the file system once, and saves the stat cache, as
/// its entries vouch for the files at once. It writes nothing else. The statuses after it,
/// at once and once the files settled, read none of them, and write nothing.
#[test]
fn a_status_saves_the_stat_cache_only_when_it_gains_something() {
    let ((answers, trusted), trace) = traced(|env| {
        Box::pin(async move {
            let w = PathBuf::from("/w");
            init(&env, &w).await;
            let names: Vec<String> = (0..20).map(|n| format!("d{}/f{n:02}", n % 4)).collect();
            for name in &names {
                write(&env, &support::under(&w, name), name.as_bytes()).await;
            }
            tokio::time::sleep(Duration::from_secs(300)).await;
            let ran = urd(&env, &w, &identity(), &["commit", "-m", "first"]).await;
            assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
            for name in &names[..10] {
                write(&env, &support::under(&w, name), b"edited").await;
            }
            let mut answers = Vec::new();
            for mark in ["fresh", "again"] {
                mkdir(&env, &Path::new("/marks").join(format!("{mark}-before"))).await;
                answers.push(urd(&env, &w, &no_vars(), &["status"]).await.out);
                mkdir(&env, &Path::new("/marks").join(format!("{mark}-after"))).await;
            }
            tokio::time::sleep(Duration::from_secs(300)).await;
            for mark in ["settled", "after"] {
                mkdir(&env, &Path::new("/marks").join(format!("{mark}-before"))).await;
                answers.push(urd(&env, &w, &no_vars(), &["status"]).await.out);
                mkdir(&env, &Path::new("/marks").join(format!("{mark}-after"))).await;
            }
            let location = Location::of_top(w);
            let opened = repo::open_reading(&env, &location).await.unwrap();
            let mut warnings = Vec::new();
            let scanned = repo::scan(
                &env,
                &opened.engine,
                &location,
                &IgnoreRules::urd(),
                &mut warnings,
            )
            .await
            .unwrap();
            opened.local.close().await.unwrap();
            (answers, scanned.status.stats)
        })
    });
    for answer in &answers {
        assert_eq!(answer.lines().count(), 10, "{answer}");
    }
    assert_eq!(cache_saves(&trace, "fresh-before", "fresh-after"), 1);
    assert_eq!(files_read(&trace, "fresh-before", "fresh-after"), 10);
    // Only the clock, the sync of the file system, and the stat cache.
    let written = writes_between(&trace, "fresh-before", "fresh-after");
    let clock = "/w/.urd/wc/clock";
    let ours = |detail: &&String| {
        detail.starts_with(&format!("write {clock} "))
            || detail.starts_with(&format!("sync_fs {clock} "))
            || detail.contains("/w/.urd/wc/stat-cache")
            || detail.starts_with("sync_dir /w/.urd/wc ")
    };
    assert!(written.iter().all(|detail| ours(&detail)), "{written:#?}");
    let syncs = written
        .iter()
        .filter(|detail| detail.starts_with("sync_fs "));
    assert_eq!(syncs.count(), 1, "{written:#?}");
    for mark in ["again", "settled", "after"] {
        let (from, to) = (format!("{mark}-before"), format!("{mark}-after"));
        assert_eq!(files_read(&trace, &from, &to), 0, "{mark}");
        assert_eq!(
            writes_between(&trace, &from, &to),
            Vec::<String>::new(),
            "{mark}"
        );
    }
    assert_eq!((trusted.read, trusted.trusted), (0, 20), "{trusted:?}");
}

/// Where the system can't sync a whole file system, a status of files edited just before
/// writes the clock, and saves no stat cache: the files wait to settle, and are read again
/// until they do. Then a status reads them once more and saves the cache once.
#[test]
fn where_a_file_system_cannot_be_synced_files_wait_to_settle() {
    let mut sim = SimBuilder::new(13)
        .tick(Duration::from_millis(100))
        .duration(Duration::from_secs(3600))
        .sync_fs(false)
        .build();
    sim.client("test", |env| async move {
        let w = PathBuf::from("/w");
        init(&env, &w).await;
        for n in 0..4 {
            write(&env, &w.join(format!("d{n}")), b"first").await;
        }
        tokio::time::sleep(Duration::from_secs(300)).await;
        let ran = urd(&env, &w, &identity(), &["commit", "-m", "first"]).await;
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
        for n in 0..4 {
            write(&env, &w.join(format!("d{n}")), b"again").await;
        }
        for mark in ["fresh", "again"] {
            mkdir(&env, &Path::new("/marks").join(format!("{mark}-before"))).await;
            let ran = urd(&env, &w, &no_vars(), &["status"]).await;
            assert_eq!(ran.out.lines().count(), 4, "{ran:?}");
            mkdir(&env, &Path::new("/marks").join(format!("{mark}-after"))).await;
        }
        tokio::time::sleep(Duration::from_secs(300)).await;
        for mark in ["settled", "after"] {
            mkdir(&env, &Path::new("/marks").join(format!("{mark}-before"))).await;
            urd(&env, &w, &no_vars(), &["status"]).await;
            mkdir(&env, &Path::new("/marks").join(format!("{mark}-after"))).await;
        }
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
    let trace = sim.trace();
    let expected = [
        ("fresh", 4, 0),
        ("again", 4, 0),
        ("settled", 4, 1),
        ("after", 0, 0),
    ];
    for (mark, read, saves) in expected {
        let (from, to) = (format!("{mark}-before"), format!("{mark}-after"));
        assert_eq!(files_read(&trace, &from, &to), read, "{mark}");
        assert_eq!(cache_saves(&trace, &from, &to), saves, "{mark}");
    }
    let clock = writes_between(&trace, "again-before", "again-after");
    assert!(
        clock
            .iter()
            .any(|detail| detail.starts_with("write /w/.urd/wc/clock ")),
        "{clock:#?}"
    );
}

/// The command lines that only read, each with a name for its marks.
const READING: &[(&str, &[&str])] = &[
    ("log", &["log", "--limit", "10"]),
    ("log-json", &["log", "--json"]),
    ("show", &["show", "@"]),
    ("show-json", &["show", "--json"]),
    ("cat", &["cat", "@:d/a"]),
    ("ls", &["ls", "@"]),
    ("ls-recursive", &["ls", "--recursive", "--json"]),
    ("status", &["status"]),
    ("status-json", &["status", "--json"]),
    ("diff", &["diff"]),
    ("diff-json", &["diff", "--json"]),
    ("diff-trees", &["diff", "--from", "@~1", "--to", "@"]),
];

#[test]
fn a_command_that_only_reads_writes_nothing_and_syncs_nothing() {
    let (exits, trace) = traced(|env| {
        Box::pin(async move {
            let w = PathBuf::from("/w");
            init(&env, &w).await;
            for name in ["d/a", "d/b", "e/c", "f"] {
                write(&env, &w.join(name), name.as_bytes()).await;
            }
            let ran = urd(&env, &w, &identity(), &["commit", "-m", "first"]).await;
            assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
            write(&env, &w.join("d").join("a"), b"changed").await;
            // Long enough for every file to settle, so that a status has nothing to save.
            tokio::time::sleep(Duration::from_secs(300)).await;
            let ran = urd(&env, &w, &identity(), &["commit", "-m", "second"]).await;
            assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
            let ran = urd(&env, &w, &no_vars(), &["status"]).await;
            assert_eq!(ran.out, "no changes\n", "{ran:?}");
            let mut exits = Vec::new();
            for (name, line) in READING {
                mkdir(&env, &Path::new("/marks").join(format!("{name}-before"))).await;
                let ran = urd(&env, &w, &no_vars(), line).await;
                mkdir(&env, &Path::new("/marks").join(format!("{name}-after"))).await;
                exits.push((*name, ran.exit, ran.err));
            }
            exits
        })
    });
    for (name, exit, err) in exits {
        assert_eq!(exit, Exit::Ok, "{name}: {err}");
        let writes = writes_between(&trace, &format!("{name}-before"), &format!("{name}-after"));
        assert_eq!(writes, Vec::<String>::new(), "{name}");
    }
}
