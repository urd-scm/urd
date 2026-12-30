//! The time of a put of a thousand contents of 10 KiB on the real disk, over `urd-local`:
//! through the engine, with their records, and the same contents put alone, joined as the
//! engine put them before it wrote records; beside git's `hash-object -w --stdin-paths` of
//! the same contents, as files, in a new git repository.
//!
//! A measurement, run by hand in a release build:
//! `cargo test --release -p urd-engine --test it -- --ignored --nocapture put_time::`. Each
//! measure runs 13 times, each in a new repository under the temporary directory of the
//! tests in `target/`; the first 3 warm up, and the median of the other 10 is given.
//!
//! Git runs with nothing from the machine: no variable of its own, no configuration of the
//! system or the user, and no repository above the directory. If it is not installed, its
//! side is left out.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "a measurement, which may panic on a failure"
)]
#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "a measurement of the real time on the real disk, beside git: it reads the real \
              clock, writes files and runs git, which the engine never does"
)]

use std::fs;
use std::future::{Future, poll_fn};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{Command, Stdio};
use std::task::Poll;
use std::time::{Duration, Instant};

use urd_derive::ContentInfo;
use urd_engine::{Engine, RepoApi};
use urd_env::RealEnv;
use urd_local::{Local, Options};
use urd_store::ObjectBackendExt;
use urd_types::id::ContentId;

/// The contents put: a thousand of 10 KiB, each its own.
fn contents() -> Vec<Vec<u8>> {
    (0..1_000_u32)
        .map(|n| {
            (0..10_240_u32)
                .map(|i| u8::try_from((n.wrapping_mul(7_919) ^ i.wrapping_mul(31)) % 251).unwrap())
                .collect()
        })
        .collect()
}

/// Runs `futures` at the same time in this task, as the engine joins its calls.
async fn join_all<F: Future>(futures: impl IntoIterator<Item = F>) -> Vec<F::Output> {
    let mut running: Vec<Option<Pin<Box<F>>>> =
        futures.into_iter().map(|f| Some(Box::pin(f))).collect();
    let mut outputs: Vec<Option<F::Output>> = running.iter().map(|_| None).collect();
    poll_fn(|cx| {
        let mut pending = false;
        for (slot, output) in running.iter_mut().zip(outputs.iter_mut()) {
            let Some(future) = slot else { continue };
            match future.as_mut().poll(cx) {
                Poll::Ready(value) => {
                    *output = Some(value);
                    *slot = None;
                }
                Poll::Pending => pending = true,
            }
        }
        if pending {
            Poll::Pending
        } else {
            Poll::Ready(())
        }
    })
    .await;
    outputs.into_iter().flatten().collect()
}

/// A new, empty directory under the temporary directory of the tests.
fn fresh(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("put-time")
        .join(name);
    if dir.exists() {
        fs::remove_dir_all(&dir).unwrap();
    }
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// The median of the last 10 of 13 runs of `run`, which gives the time it measured.
fn median(mut run: impl FnMut(usize) -> Duration) -> Duration {
    let mut times: Vec<Duration> = (0..13).map(&mut run).skip(3).collect();
    times.sort();
    (times[4] + times[5]) / 2
}

/// The time of a put of `contents` into a new repository of `urd-local`, with their records
/// through the engine, or alone.
fn urd_put(contents: &[Vec<u8>], records: bool, run: usize) -> Duration {
    let dir = fresh(&format!("urd-{records}-{run}"));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let env = RealEnv::new();
        let local = Local::init(env.clone(), &dir.join("repo"), Options::default())
            .await
            .unwrap();
        let (engine, _) = Engine::init(env, local.clone(), local.meta().clone())
            .await
            .unwrap();
        let contents = contents.to_vec();
        let start = Instant::now();
        if records {
            engine.put_contents(contents).await.unwrap();
        } else {
            for put in join_all(contents.into_iter().map(|bytes| local.put_content(bytes))).await {
                put.unwrap();
            }
        }
        let time = start.elapsed();
        local.close().await.unwrap();
        time
    })
}

/// Git, in `dir`, with nothing from the machine.
fn git(dir: &Path) -> Command {
    let mut git = Command::new("git");
    for (name, _) in std::env::vars_os() {
        if name
            .to_string_lossy()
            .to_ascii_uppercase()
            .starts_with("GIT_")
        {
            git.env_remove(name);
        }
    }
    git.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", dir.join("config"))
        .env("HOME", dir)
        .env("XDG_CONFIG_HOME", dir)
        .env("GIT_CEILING_DIRECTORIES", dir)
        .current_dir(dir);
    git
}

/// The time of `git hash-object -w --stdin-paths` of `contents`, written as files, into a
/// new repository; `None` if git is not installed.
fn git_put(contents: &[Vec<u8>], run: usize) -> Option<Duration> {
    let dir = fresh(&format!("git-{run}"));
    fs::write(dir.join("config"), b"").unwrap();
    let files = dir.join("files");
    fs::create_dir(&files).unwrap();
    let mut paths = String::new();
    for (n, bytes) in contents.iter().enumerate() {
        let path = files.join(format!("f{n:04}"));
        fs::write(&path, bytes).unwrap();
        paths.push_str(path.to_str().unwrap());
        paths.push('\n');
    }
    let init = git(&dir).args(["init", "-q", "repo"]).status().ok()?;
    assert!(init.success());
    let start = Instant::now();
    let mut child = git(&dir)
        .args(["-C", "repo", "hash-object", "-w", "--stdin-paths"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(paths.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    let time = start.elapsed();
    assert!(output.status.success());
    assert_eq!(output.stdout.len(), 41 * contents.len());
    Some(time)
}

#[test]
#[ignore = "a measurement, run by hand"]
fn the_time_of_a_put_of_a_thousand_contents_of_10_kib() {
    let contents = contents();
    let with = median(|run| urd_put(&contents, true, run));
    let without = median(|run| urd_put(&contents, false, run));
    // Where the difference goes: the git id beside the content's id, in the one pass.
    let hashed = |hash: &dyn Fn(&[u8])| {
        median(|_| {
            let start = Instant::now();
            for bytes in &contents {
                hash(bytes);
            }
            start.elapsed()
        })
    };
    let ids = hashed(&|bytes| {
        std::hint::black_box(ContentId::of(bytes));
    });
    let one_pass = hashed(&|bytes| {
        std::hint::black_box(ContentInfo::of(bytes));
    });
    println!("a put of 1,000 contents of 10 KiB, median of 10 after 3:");
    println!("  with their records:    {with:?}");
    println!("  without their records: {without:?}");
    println!("  of which hashing: their ids alone {ids:?}, with their git ids {one_pass:?}");
    if git_put(&contents, 99).is_some() {
        let git = median(|run| git_put(&contents, run).unwrap());
        println!("  git hash-object -w --stdin-paths: {git:?}");
        println!(
            "  with records / git: {:.2}",
            with.as_secs_f64() / git.as_secs_f64()
        );
    }
    fs::remove_dir_all(Path::new(env!("CARGO_TARGET_TMPDIR")).join("put-time")).unwrap();
}
