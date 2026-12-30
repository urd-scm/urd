//! Answers written in parts: a reader that goes away at any byte ends the command quietly;
//! a store that fails at any call leaves what was written, a prefix of the whole answer,
//! and follows it with the failure; a file that moves while `urd diff` reads it fails the
//! command with `changed-during-read`, and the next call works.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use support::{Failing, call, identity, in_sim, init, no_vars, urd, urd_raw, write};
use urd_cli::cli::{DiffArgs, LogArgs};
use urd_cli::commands::{diff, log};
use urd_cli::git::IgnoreRules;
use urd_cli::repository::Location;
use urd_cli::{Code, Exit, Parts, Stop, repo};
use urd_engine::Engine;
use urd_env::sim::SimEnv;
use urd_env::{Env, Fs};
use urd_store::{Fault, Faulty};

/// A repository at `/w` with three commits, and a file changed on disk since.
async fn three_commits(env: &SimEnv) -> PathBuf {
    let w = PathBuf::from("/w");
    init(env, &w).await;
    for (n, text) in ["one\n", "one\ntwo\n", "one\n2\nthree\n"]
        .iter()
        .enumerate()
    {
        write(env, &w.join("f"), text.as_bytes()).await;
        write(env, &w.join(format!("g{n}")), b"g\n").await;
        let ran = urd(
            env,
            &w,
            &identity(),
            &["commit", "-m", &format!("commit {n}")],
        )
        .await;
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
    }
    write(env, &w.join("f"), b"one\n2\n3\n").await;
    w
}

/// Runs `args` in `cwd` with standard output failing with `kind` after `room` bytes: the
/// exit code, and what standard error got.
async fn into_failing(
    env: &SimEnv,
    cwd: &Path,
    args: &[&str],
    room: usize,
    kind: io::ErrorKind,
) -> (Exit, String) {
    let mut out = Failing {
        room,
        kind,
        taken: Vec::new(),
    };
    let mut err = Vec::new();
    let exit = urd_cli::run(env.clone(), call(args, cwd, no_vars()), &mut out, &mut err).await;
    (exit, String::from_utf8(err).unwrap())
}

#[test]
fn a_reader_that_goes_away_at_any_byte_ends_the_command_quietly() {
    let lines: [&[&str]; 5] = [
        &["log"],
        &["diff"],
        &["diff", "--from", "@~2", "--to", "@"],
        &["show", "@~1"],
        &["cat", "@:f"],
    ];
    let tried = in_sim(|env| async move {
        let w = three_commits(&env).await;
        let mut tried = 0;
        for line in lines {
            let (exit, whole, err) = urd_raw(&env, &w, &no_vars(), line).await;
            assert_eq!((exit, err.as_str()), (Exit::Ok, ""), "{line:?}");
            assert!(!whole.is_empty(), "{line:?}");
            for room in 0..whole.len() {
                let ran = into_failing(&env, &w, line, room, io::ErrorKind::BrokenPipe).await;
                assert_eq!(
                    ran,
                    (Exit::Ok, String::new()),
                    "{line:?} after {room} bytes"
                );
                tried += 1;
            }
            // Another error of the output is a failure, wherever it happens.
            let (exit, err) =
                into_failing(&env, &w, line, whole.len() / 2, io::ErrorKind::StorageFull).await;
            assert_eq!(exit, Exit::Error, "{line:?}");
            assert!(
                err.starts_with("urd: can't write the answer: "),
                "{line:?}: {err}"
            );
        }
        tried
    });
    assert!(tried > 500, "{tried}");
}

/// Runs a person's `urd log` and `urd diff` through an engine whose store of objects fails
/// at its `n`-th call (`None`: never); gives, for each, the bytes written, standard error,
/// the exit code and the calls the store saw.
async fn failing_at(env: &SimEnv, w: &Path, n: Option<u64>) -> Vec<(Vec<u8>, String, Exit, u64)> {
    let location = Location::of_top(w.to_path_buf());
    let mut given = Vec::new();
    for command in ["log", "diff", "disk"] {
        let opened = repo::open(env, &location).await.unwrap();
        let objects = Faulty::new(opened.local.clone());
        let engine = Engine::open(env.clone(), objects.clone(), opened.local.meta().clone())
            .await
            .unwrap();
        if let Some(n) = n {
            objects.fail_nth(n, Fault::Before);
        }
        let mut out = Vec::new();
        let mut warnings = Vec::new();
        let written = {
            let mut parts = Parts::new(&mut out);
            if command == "log" {
                log::write(
                    &engine,
                    &location,
                    &LogArgs::default(),
                    &mut parts,
                    &mut warnings,
                )
                .await
            } else {
                {
                    let args = DiffArgs {
                        from: Some("@~2".to_owned()),
                        to: (command == "diff").then(|| "@".to_owned()),
                        ..DiffArgs::default()
                    };
                    let asked = diff::Asked {
                        after: None,
                        limit: None,
                        context: 3,
                    };
                    match diff::sides(&engine, &location, &args).await {
                        Ok(sides) => {
                            diff::write(
                                env,
                                &engine,
                                &location,
                                w,
                                sides,
                                &asked,
                                &IgnoreRules::urd(),
                                &mut parts,
                                &mut warnings,
                            )
                            .await
                        }
                        Err(failure) => Err(Stop::Failed(failure)),
                    }
                }
            }
        };
        let calls = objects.calls();
        opened.local.close().await.unwrap();
        let (mut ignored, mut err) = (Vec::new(), Vec::new());
        let exit = match written {
            Ok(()) => Exit::Ok,
            Err(Stop::Gone) => panic!("the output never goes away here"),
            Err(Stop::Failed(failure)) => {
                assert_eq!(failure.code, Code::Io, "{command} at {n:?}: {failure:?}");
                urd_cli::report(&failure, false, &mut ignored, &mut err)
            }
        };
        given.push((out, String::from_utf8(err).unwrap(), exit, calls));
    }
    given
}

#[test]
fn a_store_that_fails_at_any_call_leaves_a_prefix_and_the_failure() {
    let (whole, cut, partial) = in_sim(|env| async move {
        let w = three_commits(&env).await;
        let whole = failing_at(&env, &w, None).await;
        let mut cut = 0;
        let mut partial = 0;
        for (index, (out, err, exit, calls)) in whole.iter().enumerate() {
            assert_eq!((err.as_str(), *exit), ("", Exit::Ok));
            assert_ne!(out.len(), 0);
            for n in 0..*calls {
                let (failed_out, failed_err, failed_exit, _) =
                    failing_at(&env, &w, Some(n)).await.swap_remove(index);
                assert_eq!(failed_exit, Exit::Error, "call {n} of command {index}");
                assert!(out.starts_with(&failed_out), "call {n} of command {index}");
                assert!(
                    failed_err.starts_with("urd: the repository's store failed: "),
                    "{failed_err}"
                );
                cut += 1;
                if !failed_out.is_empty() {
                    partial += 1;
                }
            }
        }
        (whole, cut, partial)
    });
    assert_eq!(whole.len(), 3);
    // Some failures came after a part was written.
    assert!(cut > 10 && partial > 0, "{cut} {partial}");
}

#[test]
fn a_file_that_moves_during_a_diff() {
    let (ran, next) = support::in_slow_sim(|env| async move {
        let w = PathBuf::from("/w");
        init(&env, &w).await;
        let names = ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "z"];
        for name in names {
            write(&env, &w.join(name), name.as_bytes()).await;
        }
        let ran = urd(&env, &w, &identity(), &["commit", "-m", "x"]).await;
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
        for name in names {
            write(&env, &w.join(name), format!("{name} again").as_bytes()).await;
        }
        let cache = w.join(".urd").join("wc").join("stat-cache");
        let (fs, at) = (env.fs().clone(), cache.clone());
        env.blocking(move || fs.remove_file(&at)).await.unwrap();
        let watcher = async {
            // Once the status saved the cache, the diff reads the files it found changed,
            // in the order of paths: `z` comes last.
            loop {
                let (fs, at) = (env.fs().clone(), cache.clone());
                if env.blocking(move || fs.metadata(&at)).await.is_ok() {
                    break;
                }
                tokio::time::sleep(Duration::from_micros(100)).await;
            }
            write(&env, &w.join("z"), b"moved").await;
        };
        let none = no_vars();
        let (ran, ()) = tokio::join!(urd_raw(&env, &w, &none, &["diff"]), watcher);
        let next = urd(&env, &w, &no_vars(), &["diff"]).await;
        (ran, next)
    });
    let (exit, out, err) = ran;
    assert_eq!(exit, Exit::Retry);
    assert_eq!(
        err,
        "urd: z changed while the diff read it\nhint: run the command again\n"
    );
    // What was written before stays: the patches of the files read before `z`.
    let out = String::from_utf8(out).unwrap();
    assert!(out.starts_with("diff --git a/a b/a\n"), "{out}");
    assert!(!out.contains("a/z"), "{out}");
    assert_eq!(next.exit, Exit::Ok, "{next:?}");
    assert!(
        next.out.ends_with("+moved\n\\ No newline at end of file\n"),
        "{next:?}"
    );
}

#[test]
fn a_document_of_the_disk_is_the_status_alone() {
    // A document reads no file but what the status reads: it sees the file as it is.
    let ran = in_sim(|env| async move {
        let w = PathBuf::from("/w");
        init(&env, &w).await;
        write(&env, &w.join("z"), b"z").await;
        let ran = urd(&env, &w, &identity(), &["commit", "-m", "x"]).await;
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
        write(&env, &w.join("z"), b"moved").await;
        urd(&env, &w, &no_vars(), &["diff", "--json"]).await
    });
    let document: serde_json::Value = serde_json::from_str(&ran.out).unwrap();
    assert_eq!(document["changes"][0]["path"], "z", "{ran:?}");
    assert_eq!(document["changes"][0]["now"]["size"], 5, "{ran:?}");
}
