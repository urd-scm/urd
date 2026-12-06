//! Two commands at once on one repository, in the simulation: the second waits for the lock
//! of the first, up to its limit.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

mod support;

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use support::{Ran, identity, init, no_vars, urd, write};
use urd_cli::Exit;
use urd_cli::repo::LOCK_WAIT;
use urd_env::sim::{DiskFaults, SimBuilder, SimEnv};

/// A commit of `files` new files on a disk whose every operation takes `latency`, and a
/// status started while it runs: what each gave, and when each ended, from the start of the
/// commit.
fn commit_and_status(files: usize, latency: Duration) -> ((Ran, Duration), (Ran, Duration)) {
    let mut sim = SimBuilder::new(5)
        .duration(Duration::from_secs(3600))
        .build();
    let out = Rc::new(RefCell::new(None));
    let result = out.clone();
    sim.client("test", move |env: SimEnv| async move {
        let w = PathBuf::from("/w");
        init(&env, &w).await;
        for n in 0..files {
            write(&env, &w.join(format!("f{n:03}")), format!("{n}").as_bytes()).await;
        }
        // The disk turns slow: the test sets it from the next step.
        tokio::time::sleep(Duration::from_millis(10)).await;
        let start = tokio::time::Instant::now();
        let first = async {
            let ran = urd(&env, &w, &identity(), &["commit", "-m", "slow"]).await;
            (ran, start.elapsed())
        };
        let second = async {
            // Once the commit holds the lock.
            tokio::time::sleep(Duration::from_millis(500)).await;
            let ran = urd(&env, &w, &no_vars(), &["status", "--json"]).await;
            (ran, start.elapsed())
        };
        *result.borrow_mut() = Some(tokio::join!(first, second));
        Ok(())
    })
    .unwrap();
    sim.step().unwrap();
    let mut slowed = false;
    while !sim.step().unwrap() {
        if !slowed && sim.elapsed() > Duration::from_millis(1) {
            // Set once the files are written: the setup runs in the first steps, on a fast
            // disk, as nothing sleeps there.
            sim.set_disk_faults(
                "test",
                DiskFaults {
                    min_latency: latency,
                    max_latency: latency,
                    min_sync_latency: latency,
                    max_sync_latency: latency,
                    ..DiskFaults::default()
                },
            )
            .unwrap();
            slowed = true;
        }
    }
    out.borrow_mut().take().unwrap()
}

#[test]
fn the_second_command_waits_for_the_first_and_succeeds() {
    let ((commit, committed), (status, answered)) =
        commit_and_status(10, Duration::from_millis(10));
    println!("the commit ended at {committed:?}, the status at {answered:?}");
    assert_eq!(commit.exit, Exit::Ok, "{commit:?}");
    assert_eq!(status.exit, Exit::Ok, "{status:?}");
    // The commit held the lock past the start of the status, 500 ms in, and let it go
    // within the wait of the status.
    assert!(committed > Duration::from_millis(500));
    assert!(committed < Duration::from_millis(500) + LOCK_WAIT);
    assert!(answered > committed);
    // The status saw the commit: no change.
    assert!(status.out.contains("\"changes\":[]"), "{status:?}");
}

#[test]
fn the_second_command_gives_up_after_the_wait() {
    let ((commit, committed), (status, answered)) =
        commit_and_status(10, Duration::from_millis(40));
    println!("the commit ended at {committed:?}, the status at {answered:?}");
    assert_eq!(commit.exit, Exit::Ok, "{commit:?}");
    assert!(committed > LOCK_WAIT + Duration::from_millis(500));
    // The status gave up after its wait, before the commit ended.
    assert!(answered >= Duration::from_millis(500) + LOCK_WAIT);
    assert!(answered < committed);
    let lock = Path::new("/w").join(".urd").join("store").join("lock");
    let message = format!(
        "the repository is in use: another command holds its lock, {}",
        lock.display()
    );
    let hint = "try again once the other command is done";
    let document = format!(
        "{{\"schema\":\"urd.error.v1\",\"code\":\"in-use\",\"exit\":4,\"message\":{},\
         \"hint\":\"{hint}\",\"details\":{{\"lock\":{}}}}}",
        serde_json::to_string(&message).unwrap(),
        support::json(&lock)
    );
    assert_eq!(
        status,
        support::failed_json(
            Exit::Retry,
            &document,
            &format!("urd: {message}\nhint: {hint}\n")
        )
    );
}
