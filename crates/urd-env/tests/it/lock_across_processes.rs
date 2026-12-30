//! File locks of `urd_env::RealEnv` between processes: the test starts this test binary
//! again, as another process that takes a lock and holds it, and kills it.

#![allow(clippy::unwrap_used, reason = "test helpers may panic on bad fixtures")]

use std::fmt::Write as _;
use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::time::Duration;

use urd_env::{EntryKind, Env, Fs, LockKind, RealEnv};

/// What the other process prints once it holds the lock.
const HELD: &str = "urd-env: the lock is held";

/// A new, empty directory under the system's temporary directory, removed by [`remove_tree`].
fn scratch_dir(env: &RealEnv) -> PathBuf {
    let mut name = String::from("urd-env-lock-");
    for byte in env.random_u64().unwrap().to_le_bytes() {
        write!(name, "{byte:02x}").unwrap();
    }
    let dir = std::env::temp_dir().join(name);
    env.fs().create_dir_all(&dir).unwrap();
    dir
}

fn remove_tree(env: &RealEnv, dir: &Path) {
    for entry in env.fs().read_dir(dir).unwrap() {
        assert_eq!(entry.kind, EntryKind::File);
        env.fs().remove_file(&dir.join(&entry.name)).unwrap();
    }
    env.fs().remove_dir(dir).unwrap();
}

fn word(kind: LockKind) -> &'static str {
    match kind {
        LockKind::Shared => "shared",
        LockKind::Exclusive => "exclusive",
    }
}

/// The name the test harness knows the test `name` of this file by: its path in the test
/// program, whose modules the files are.
fn test_path(name: &str) -> String {
    let module = module_path!()
        .split_once("::")
        .map_or("", |(_, module)| module);
    format!("{module}::{name}")
}

/// Starts another process, this test binary running [`hold_a_lock`], and returns once it
/// holds the lock of `path` as `kind`. It holds it until it is killed, or its input closes.
#[allow(
    clippy::disallowed_methods,
    reason = "the lock exists for other processes, so the test starts one"
)]
fn start_holder(path: &Path, kind: LockKind) -> Child {
    let mut holder = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &test_path("hold_a_lock"),
            "--ignored",
            "--nocapture",
        ])
        .env("URD_ENV_LOCK_PATH", path)
        .env("URD_ENV_LOCK_KIND", word(kind))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    // The test harness may print on the same line before the test does.
    let output = BufReader::new(holder.stdout.take().unwrap());
    let held = output.lines().any(|line| line.unwrap().contains(HELD));
    let ended = (!held).then(|| holder.wait().unwrap());
    assert!(held, "the other process ended without the lock: {ended:?}");
    holder
}

#[test]
#[ignore = "run by the tests across processes, in another process"]
fn hold_a_lock() {
    let path = PathBuf::from(std::env::var_os("URD_ENV_LOCK_PATH").unwrap());
    let kind = match std::env::var("URD_ENV_LOCK_KIND").unwrap().as_str() {
        "shared" => LockKind::Shared,
        _ => LockKind::Exclusive,
    };
    let lock = RealEnv::new().fs().try_lock(&path, kind).unwrap();
    assert!(lock.is_some(), "refused to the other process");
    let mut out = std::io::stdout();
    writeln!(out, "{HELD}").unwrap();
    out.flush().unwrap();
    // Until killed, or until the test that started this process goes.
    let _ = std::io::stdin().lines().count();
    drop(lock);
}

/// Tries the lock of `path` as `kind` until it is granted, for at most `limit`, and says
/// after how many tries.
fn granted_within(env: &RealEnv, path: &Path, kind: LockKind, limit: Duration) -> Option<u32> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    runtime.block_on(async {
        let start = tokio::time::Instant::now();
        let mut tries = 0;
        while start.elapsed() < limit {
            tries += 1;
            if env.fs().try_lock(path, kind).unwrap().is_some() {
                return Some(tries);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        None
    })
}

#[test]
fn a_lock_is_refused_while_another_process_holds_it_and_granted_once_that_process_is_killed() {
    let env = RealEnv::new();
    let dir = scratch_dir(&env);
    let path = dir.join("lock");
    let mut holder = start_holder(&path, LockKind::Exclusive);
    for kind in [LockKind::Exclusive, LockKind::Shared] {
        let refused = env.fs().try_lock(&path, kind).unwrap();
        assert!(refused.is_none(), "{} granted", word(kind));
    }
    assert!(
        env.fs()
            .try_lock(&dir.join("other"), LockKind::Exclusive)
            .unwrap()
            .is_some(),
        "another file is free"
    );

    holder.kill().unwrap();
    holder.wait().unwrap();
    // Windows releases the locks of a process that ended "when resources allow".
    let tries = granted_within(&env, &path, LockKind::Exclusive, Duration::from_secs(30));
    assert!(tries.is_some(), "still refused after the holder was killed");
    println!("granted at try {}", tries.unwrap());
    remove_tree(&env, &dir);
}

#[test]
fn a_shared_lock_of_another_process_admits_only_shared_holders() {
    let env = RealEnv::new();
    let dir = scratch_dir(&env);
    let path = dir.join("lock");
    let mut holder = start_holder(&path, LockKind::Shared);
    let shared = env.fs().try_lock(&path, LockKind::Shared).unwrap();
    assert!(shared.is_some(), "shared refused");
    let exclusive = env.fs().try_lock(&path, LockKind::Exclusive).unwrap();
    assert!(exclusive.is_none(), "exclusive granted");
    drop(shared);

    holder.kill().unwrap();
    holder.wait().unwrap();
    let tries = granted_within(&env, &path, LockKind::Exclusive, Duration::from_secs(30));
    assert!(tries.is_some(), "still refused after the holder was killed");
    remove_tree(&env, &dir);
}
