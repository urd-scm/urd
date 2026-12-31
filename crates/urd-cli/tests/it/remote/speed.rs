//! The time of a publish, of a clone and of a status in a clone, beside git's: a history of
//! 1,000 changesets over 10,000 files, made by urd and by git in two working directories, then
//! published to a server on the loopback and pushed to a bare repository over `file://`,
//! then cloned from each. And the time of the work in a workspace on the server: a commit
//! of 100 files, a switch between two workspaces whose heads differ in 1,000 files beside
//! `git switch` between two branches, and a page of the list of 10,000 workspaces. And a land
//! of 10 new files onto a ref 1,000 changesets past their base, the working copy following,
//! beside `git pull --rebase` and `git push` of the same commit. Printed,
//! not asserted, since a machine shared with other work gives times that vary. Run it in a
//! release build:
//!
//! ```sh
//! cargo test --release -p urd-cli --test it remote::speed:: -- --ignored --nocapture
//! ```

#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "a measurement of real processes on the real clock"
)]

use std::path::Path;
use std::time::{Duration, Instant};

use urd_cli::Exit;
use urd_engine::{RepoApi, WorkspaceName};
use urd_env::RealEnv;

use super::common::{ok, on_loopback, person, urd, urd_in};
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
            &["login", "origin", "--token"],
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

/// The files of the repository the work in workspaces is measured in.
const WS_FILES: usize = 5_000;

/// The files a commit into a workspace changes.
const COMMITTED: usize = 100;

/// The files the heads of two workspaces differ in.
const SWITCHED: usize = 1_000;

/// The workspaces of the list.
const LISTED: usize = 10_000;

/// Writes each file `n` of `files` at `version` in each of `tops`.
fn write_files(tops: &[&Path], files: &[usize], version: usize) {
    for top in tops {
        for &n in files {
            let at = path(top, n);
            std::fs::create_dir_all(at.parent().unwrap()).unwrap();
            std::fs::write(&at, text(n, version)).unwrap();
        }
    }
}

#[test]
#[ignore = "a measurement: run it in a release build"]
fn speed_of_commit_switch_and_list_in_workspaces_on_a_server() {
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
        write_files(&[&a, &repo.dir], &(0..WS_FILES).collect::<Vec<_>>(), 0);
        ok(&env, &a, &vars, &["commit", "-m", "one"]).await;
        repo.git(&["add", "-A"]);
        repo.git(&["commit", "-q", "-m", "one"]);
        ok(&env, &a, &vars, &["remote", "add", "origin", &server.url()]).await;
        let login = urd_in(
            &env,
            &a,
            &vars,
            &["login", "origin", "--token"],
            server.write.as_str().as_bytes(),
        )
        .await;
        assert_eq!(login.exit, Exit::Ok);
        ok(&env, &a, &vars, &["publish"]).await;

        // Commits of 100 changed files into the workspace on the server.
        let mut times = Vec::new();
        for round in 1..=11 {
            let files: Vec<_> = (0..COMMITTED)
                .map(|k| (round * COMMITTED + k) % WS_FILES)
                .collect();
            write_files(&[&a], &files, round);
            let message = format!("round {round}");
            let start = Instant::now();
            ok(&env, &a, &vars, &["commit", "-m", &message]).await;
            times.push(start.elapsed());
        }
        println!(
            "commit of {COMMITTED} files into a workspace on the server: p50 {:?} (budget 500 ms)",
            median(times)
        );

        // Two workspaces whose heads differ in 1,000 files, and two branches of git.
        ok(&env, &a, &vars, &["ws", "new", "other"]).await;
        ok(&env, &a, &vars, &["switch", "other"]).await;
        repo.git(&["switch", "-q", "-c", "other"]);
        write_files(&[&a, &repo.dir], &(0..SWITCHED).collect::<Vec<_>>(), 100);
        ok(&env, &a, &vars, &["commit", "-m", "other"]).await;
        repo.git(&["add", "-A"]);
        repo.git(&["commit", "-q", "-m", "other"]);
        let (mut urd_times, mut git_times) = (Vec::new(), Vec::new());
        for round in 0..11 {
            let (workspace, branch) = if round % 2 == 0 {
                ("ada-a", "master")
            } else {
                ("other", "other")
            };
            let start = Instant::now();
            ok(&env, &a, &vars, &["switch", workspace]).await;
            urd_times.push(start.elapsed());
            let (_, took) = time(|| repo.git(&["switch", "-q", branch]));
            git_times.push(took);
        }
        let (switch, git_switch) = (median(urd_times), median(git_times));
        println!(
            "switch across {SWITCHED} files: urd {switch:?}, git {git_switch:?}, {:.2}× (budget 1.5×)",
            switch.as_secs_f64() / git_switch.as_secs_f64()
        );

        // A page of the list of 10,000 workspaces.
        let client = server.client();
        for n in 0..LISTED {
            let name = WorkspaceName::new(format!("w{n:05}")).unwrap();
            client.make_workspace(&name, None, None).await.unwrap();
        }
        let (mut documents, mut pages) = (Vec::new(), Vec::new());
        for _ in 0..11 {
            let start = Instant::now();
            ok(&env, &a, &vars, &["ws", "list", "--json"]).await;
            documents.push(start.elapsed());
            let start = Instant::now();
            ok(&env, &a, &vars, &["ws", "list", "--limit", "100"]).await;
            pages.push(start.elapsed());
        }
        println!(
            "a page of {LISTED} workspaces: document {:?}, text {:?} (budget 50 ms)",
            median(documents),
            median(pages)
        );
        server.stop().await;
    });
}

/// The files of the repository lands are timed in: about as many as git's own.
const LAND_FILES: usize = 5_000;

/// How many changesets the ref moves past the base of the stacks that land.
const AHEAD: usize = 1_000;

/// The changesets landed at a time while the ref moves ahead, within the longest stack.
const STEP: usize = 250;

/// The clones that land once each, and the clones of git that push once each.
const LANDS: usize = 5;

/// The new files of each land.
const LANDED: usize = 10;

#[test]
#[ignore = "a measurement: run it in a release build"]
fn speed_of_land_beside_git_pull_rebase_and_push() {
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
        write_files(&[&a, &repo.dir], &(0..LAND_FILES).collect::<Vec<_>>(), 0);
        ok(&env, &a, &vars, &["commit", "-m", "one"]).await;
        repo.git(&["add", "-A"]);
        repo.git(&["commit", "-q", "-m", "one"]);
        ok(&env, &a, &vars, &["remote", "add", "origin", &server.url()]).await;
        let login = urd_in(
            &env,
            &a,
            &vars,
            &["login", "origin", "--token"],
            server.write.as_str().as_bytes(),
        )
        .await;
        assert_eq!(login.exit, Exit::Ok);
        ok(&env, &a, &vars, &["publish"]).await;
        let bare = git::init_bare(&scratch, "bare.git");
        let url = format!("file://{}", bare.dir.display());
        repo.git(&["push", "-q", &url, "master"]);

        // The working copies that land, made at the first head.
        for n in 0..LANDS {
            let name = format!("b{n}");
            ok(
                &env,
                &root,
                &vars,
                &["clone", "--materialized", &server.url(), &name],
            )
            .await;
            let clone = scratch.join(format!("c{n}")).display().to_string();
            repo.git(&["clone", "-q", &url, &clone]);
        }

        // The ref moves on: changesets of ten files drawn at random, landed as they come.
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        for changeset in 1..=AHEAD {
            let files: Vec<usize> = (0..WRITTEN)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    usize::try_from(seed % LAND_FILES as u64).unwrap()
                })
                .collect();
            write_files(&[&a, &repo.dir], &files, changeset);
            let message = format!("changeset {changeset}");
            ok(&env, &a, &vars, &["commit", "-m", &message]).await;
            repo.git(&["add", "-A"]);
            repo.git(&["commit", "-q", "-m", &message]);
            if changeset % STEP == 0 {
                ok(&env, &a, &vars, &["land"]).await;
            }
        }
        repo.git(&["push", "-q", &url, "master"]);

        // Each working copy commits new files on the first head, and lands them.
        let (mut lands, mut pushes) = (Vec::new(), Vec::new());
        let mut written = Vec::new();
        for n in 0..LANDS {
            let (b, c) = (root.join(format!("b{n}")), scratch.join(format!("c{n}")));
            for top in [&b, &c] {
                for k in 0..LANDED {
                    let at = top
                        .join("new")
                        .join(format!("{n}"))
                        .join(format!("f{k}.txt"));
                    std::fs::create_dir_all(at.parent().unwrap()).unwrap();
                    std::fs::write(&at, format!("new file {n} {k}\n")).unwrap();
                }
            }
            ok(&env, &b, &vars, &["commit", "-m", "new files"]).await;
            let clone = git::at(&scratch, &c);
            clone.git(&["add", "-A"]);
            clone.git(&["commit", "-q", "-m", "new files"]);

            let start = Instant::now();
            let landed = ok(&env, &b, &vars, &["land", "--json"]).await;
            lands.push(start.elapsed());
            let landed: serde_json::Value = serde_json::from_str(&landed).unwrap();
            written.push(landed["written"].as_u64().unwrap());
            let ((), took) = time(|| {
                clone.git(&["pull", "-q", "--rebase", "origin", "master"]);
                clone.git(&["push", "-q", "origin", "HEAD:master"]);
            });
            pushes.push(took);
        }
        let (land, push) = (median(lands.clone()), median(pushes.clone()));
        println!(
            "land of {LANDED} new files {AHEAD} changesets behind, the working copy following \
             ({written:?} files written): urd land {land:?} of {lands:?} (budget 150 ms), git pull \
             --rebase and push {push:?} of {pushes:?}, {:.2}×",
            land.as_secs_f64() / push.as_secs_f64()
        );
        server.stop().await;
    });
}
