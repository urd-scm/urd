//! The time of a publish, of a clone and of a status in a clone, beside git's: a history of
//! 1,000 changesets over 10,000 files, made by urd and by git in two working directories, then
//! published to a server on the loopback and pushed to a bare repository over `file://`,
//! then cloned from each. Printed, not asserted, since a machine shared with other work
//! gives times that vary. Run it in a release build:
//!
//! ```sh
//! cargo test --release -p urd-cli --test remote speed -- --ignored --nocapture
//! ```

#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "a measurement of real processes on the real clock"
)]

use std::path::Path;
use std::time::{Duration, Instant};

use urd_cli::Exit;
use urd_env::RealEnv;

use crate::common::{ok, on_loopback, person, urd, urd_in};
use crate::support::git;

/// The files of the first changeset.
const FILES: usize = 10_000;

/// The changesets.
const CHANGESETS: usize = 1_000;

/// The files each changeset after the first writes.
const WRITTEN: usize = 10;

/// The text of the file `n` at the version `version`.
fn text(n: usize, version: usize) -> String {
    format!("file {n}, version {version}\n").repeat(16 + n % 64)
}

/// The path of the file `n`, under `top`.
fn path(top: &Path, n: usize) -> std::path::PathBuf {
    top.join(format!("d{:02}", n % 100))
        .join(format!("f{n:05}.txt"))
}

/// The median of `times`.
fn median(mut times: Vec<Duration>) -> Duration {
    times.sort_unstable();
    times[times.len() / 2]
}

/// The time `work` takes.
fn time<T>(work: impl FnOnce() -> T) -> (T, Duration) {
    let start = Instant::now();
    let value = work();
    (value, start.elapsed())
}

/// The median time of `runs` statuses of the working copy `top`, after two to warm it.
async fn status_time(
    env: &RealEnv,
    top: &Path,
    vars: &std::collections::BTreeMap<String, std::ffi::OsString>,
    runs: usize,
) -> Duration {
    for _ in 0..2 {
        ok(env, top, vars, &["status"]).await;
        // Files settle once the file system's clock is past them.
        tokio::time::sleep(Duration::from_millis(1100)).await;
    }
    let mut times = Vec::with_capacity(runs);
    for _ in 0..runs {
        let start = Instant::now();
        let out = ok(env, top, vars, &["status"]).await;
        times.push(start.elapsed());
        assert_eq!(out, "no changes\n");
    }
    median(times)
}

#[test]
#[ignore = "a measurement: run it in a release build"]
fn speed_of_publish_clone_and_status_beside_git() {
    if !git::available() {
        return;
    }
    on_loopback(|env, root, server| async move {
        let vars = person(&root.join("home"), false);
        let scratch = root.join("git");
        std::fs::create_dir_all(&scratch).unwrap();
        let repo = git::init(&scratch, "g");
        let a = root.join("a");
        std::fs::create_dir_all(&a).unwrap();
        ok(&env, &a, &vars, &["init"]).await;
        let (mut urd_commits, mut git_commits) = (Duration::ZERO, Duration::ZERO);
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        for changeset in 0..CHANGESETS {
            let files: Vec<usize> = if changeset == 0 {
                (0..FILES).collect()
            } else {
                (0..WRITTEN)
                    .map(|_| {
                        seed ^= seed << 13;
                        seed ^= seed >> 7;
                        seed ^= seed << 17;
                        usize::try_from(seed % FILES as u64).unwrap()
                    })
                    .collect()
            };
            for &n in &files {
                for top in [&a, &repo.dir] {
                    let at = path(top, n);
                    std::fs::create_dir_all(at.parent().unwrap()).unwrap();
                    std::fs::write(&at, text(n, changeset)).unwrap();
                }
            }
            let message = format!("changeset {changeset}");
            let start = Instant::now();
            ok(&env, &a, &vars, &["commit", "-m", &message]).await;
            urd_commits += start.elapsed();
            let ((), took) = time(|| {
                repo.git(&["add", "-A"]);
                repo.git(&["commit", "-q", "-m", &message]);
            });
            git_commits += took;
        }
        println!(
            "made {CHANGESETS} changesets of {FILES} files: urd {urd_commits:?}, git {git_commits:?}"
        );
        let local_status = status_time(&env, &a, &vars, 21).await;

        // Published, and pushed.
        ok(&env, &a, &vars, &["remote", "add", "origin", &server.url()]).await;
        let login = urd_in(
            &env,
            &a,
            &vars,
            &["login", "origin"],
            server.write.as_str().as_bytes(),
        )
        .await;
        assert_eq!(login.exit, Exit::Ok);
        let start = Instant::now();
        let published = urd(&env, &a, &vars, &["publish", "--json"]).await;
        let publish = start.elapsed();
        assert_eq!(published.exit, Exit::Ok, "{published:?}");
        let bare = git::init_bare(&scratch, "bare.git");
        let url = format!("file://{}", bare.dir.display());
        let ((), push) = time(|| {
            repo.git(&["push", "-q", &url, "master"]);
        });
        println!(
            "publish: urd {publish:?}, git push over file:// {push:?}: {}",
            published.out.trim()
        );

        // Cloned from each.
        let start = Instant::now();
        ok(
            &env,
            &root,
            &vars,
            &["clone", "--materialized", &server.url(), "b"],
        )
        .await;
        let clone = start.elapsed();
        let ((), git_clone) = time(|| {
            repo.git(&[
                "clone",
                "-q",
                &url,
                &scratch.join("c").display().to_string(),
            ]);
        });
        println!("clone: urd {clone:?}, git clone over file:// {git_clone:?}");

        let remote_status = status_time(&env, &root.join("b"), &vars, 21).await;
        println!(
            "status with nothing changed: local {local_status:?}, in a clone {remote_status:?}"
        );
        server.stop().await;
    });
}
