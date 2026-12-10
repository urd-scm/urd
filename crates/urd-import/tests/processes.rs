//! No process of git outlives what started it: after many readers and walks opened and
//! dropped, halfway or after an error, none of their processes is running.
//!
//! Two checks, each where the system allows it:
//!
//! - on Unix, each process is looked for by its id as soon as its reader is dropped: the
//!   system must not know it any more, not even as a process that ended and was not waited
//!   for;
//! - on every system, the repository is renamed once everything is dropped. Each process
//!   of git runs in the repository's directory, and Windows does not rename a directory
//!   in which a process runs: so the rename fails there if any process of git, or any
//!   process git started, is still running. (On Unix the rename always succeeds: the first
//!   check is the one that counts there.)

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "the tests make repositories with git, on a real disk"
)]

mod support;

use std::fs;
use std::path::Path;

use support::{RefFormat, Scratch, history};
use urd_git::oid::{Kind, Oid, oid};
use urd_import::error::Error;
use urd_import::git::GitRepository;
use urd_import::source::{ObjectReader, Repository};

/// Checks that the process `id` is gone, on the systems that can tell.
fn gone(id: u32) {
    #[cfg(unix)]
    {
        let pid = rustix::process::Pid::from_raw(i32::try_from(id).unwrap()).unwrap();
        // Signal 0 is sent to no one: it only asks whether the process exists. A process
        // that ended and was not waited for still exists.
        let found = rustix::process::test_kill_process(pid);
        assert_eq!(
            found,
            Err(rustix::io::Errno::SRCH),
            "process {id} is still there"
        );
    }
    #[cfg(not(unix))]
    let _ = id;
}

/// Renames `repo` and back: fails on Windows while a process runs in it.
fn no_process_runs_in(repo: &Path) {
    let aside = repo.with_extension("aside");
    fs::rename(repo, &aside)
        .unwrap_or_else(|error| panic!("a process still runs in {}: {error}", repo.display()));
    fs::rename(&aside, repo).unwrap();
}

#[test]
fn a_thousand_readers_opened_and_dropped_leave_no_process() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    let repo = scratch.init_bare("r.git", RefFormat::Files);
    let history = history(31, false);
    scratch.write_objects(&repo, &history.objects);
    let ids: Vec<Oid> = history
        .objects
        .iter()
        .map(|(kind, bytes)| oid(*kind, bytes).unwrap())
        .collect();
    let source = GitRepository::open(&repo).unwrap();
    for round in 0..1000 {
        let mut reader = source.reader().unwrap();
        let id = reader.process_id();
        match round % 4 {
            // Opened and dropped at once.
            0 => {}
            // One object read.
            1 => assert!(reader.read(ids[0], u64::MAX).unwrap().is_some()),
            // Many asked, few taken: answers still in the pipe.
            2 => assert_eq!(reader.read_many(ids.clone(), u64::MAX).take(1).count(), 1),
            // Everything read.
            _ => assert_eq!(reader.read_many(ids.clone(), 0).count(), ids.len()),
        }
        drop(reader);
        gone(id);
    }
    drop(source);
    no_process_runs_in(&repo);
}

#[test]
fn walks_dropped_at_any_point_leave_no_process() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    let repo = scratch.init_bare("r.git", RefFormat::Files);
    let history = history(32, false);
    scratch.write_objects(&repo, &history.objects);
    let source = GitRepository::open(&repo).unwrap();
    for taken in [0, 1, 2, usize::MAX] {
        for _ in 0..20 {
            let mut walk = source.commits(&history.commits, &[]).unwrap();
            let id = walk.process_id();
            for _ in walk.by_ref().take(taken) {}
            drop(walk);
            gone(id);
        }
    }
    drop(source);
    no_process_runs_in(&repo);
}

#[test]
fn readers_dropped_after_an_error_leave_no_process() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    let repo = scratch.init_bare("r.git", RefFormat::Files);
    let good = b"the bytes git has\n".to_vec();
    let other = b"the bytes the id was made from\n".to_vec();
    scratch.write_objects(&repo, &[(Kind::Blob, good.clone())]);
    let good_id = oid(Kind::Blob, &good).unwrap();
    let wrong_id = oid(Kind::Blob, &other).unwrap();
    let to = support::loose(&repo, wrong_id);
    fs::create_dir_all(to.parent().unwrap()).unwrap();
    fs::copy(support::loose(&repo, good_id), &to).unwrap();
    let source = GitRepository::open(&repo).unwrap();
    for _ in 0..50 {
        let mut reader = source.reader().unwrap();
        let id = reader.process_id();
        assert!(matches!(
            reader.read(wrong_id, u64::MAX),
            Err(Error::HashMismatch { .. })
        ));
        drop(reader);
        gone(id);
    }
    // A walk that fails.
    let absent = Oid::from_hex(b"4444444444444444444444444444444444444444").unwrap();
    for _ in 0..20 {
        assert!(matches!(
            source.commits(&[absent], &[]).map(|_| ()),
            Err(Error::Missing(_))
        ));
    }
    drop(source);
    no_process_runs_in(&repo);
}

/// A process that neither reads nor writes, as git computing a long walk before it writes
/// anything, is stopped when its reader is dropped, not waited for until it ends.
#[cfg(unix)]
#[test]
fn a_process_that_neither_reads_nor_writes_is_stopped_on_drop() {
    use std::os::unix::fs::PermissionsExt as _;
    use std::sync::mpsc;
    use std::time::Duration;

    let Some(scratch) = Scratch::new() else {
        return;
    };
    // It answers `rev-parse` as git does, and then waits a thousand seconds, reading and
    // writing nothing, in place of the shell (so killing it stops the wait).
    let program = scratch.path("idle-git");
    fs::write(
        &program,
        format!(
            "#!/bin/sh\ncase \"$*\" in\n*rev-parse*) printf '%s\\nsha1\\nfalse\\ninfo/grafts\\n' '{}' ;;\n*) exec sleep 1000 ;;\nesac\n",
            scratch.dir.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    let source = GitRepository::open_with(&program, scratch.path("anywhere")).unwrap();
    let reader = source.reader().unwrap();
    let id = reader.process_id();
    let (dropped, done) = mpsc::channel();
    std::thread::spawn(move || {
        drop(reader);
        let _ = dropped.send(());
    });
    assert!(
        done.recv_timeout(Duration::from_secs(30)).is_ok(),
        "the reader was not dropped in 30 seconds: its process was waited for, not stopped"
    );
    gone(id);
}
