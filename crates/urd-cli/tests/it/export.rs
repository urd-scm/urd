//! `urd export`: the stream of an imported history, given to `git fast-import`, makes the
//! commits, branches and tags its report predicts; `--report-only` writes no stream;
//! `--exact` fails before anything is written where a commit won't come back with its id;
//! `--report-file` writes a line of JSON for each commit that differs; a stream is never
//! written to a terminal; the report for a person counts each thing as what it is.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "the stream and the report are files of the real disk, which git reads"
)]

use crate::support;

use std::ffi::OsString;
use std::path::Path;

use serde_json::Value;
use support::git::{self, Repo, Small};
use support::{Ran, init, no_vars, on_real, run_on, urd, urd_raw};
use urd_cli::repository::Location;
use urd_cli::{Call, Exit};
use urd_engine::{RefName, RefRules, RepoApi as _};
use urd_env::RealEnv;

/// Runs `urd` with `args` in `w`, and reads its document.
async fn json(env: &RealEnv, w: &Path, args: &[&str]) -> (Exit, Value) {
    let mut args = args.to_vec();
    args.push("--json");
    let ran = urd(env, w, &no_vars(), &args).await;
    let document =
        serde_json::from_str(&ran.out).unwrap_or_else(|error| panic!("{error}: {ran:?}"));
    (ran.exit, document)
}

/// The small history with a branch `odd` on top of `master`: a commit with a header the
/// stream has no command for, which git won't give back with its id.
fn with_odd(scratch: &Path) -> (Small, String) {
    let small = git::small(scratch);
    let head = small.repo.id("HEAD");
    let tree = small.repo.id("HEAD^{tree}");
    let bytes = format!(
        "tree {tree}\nparent {head}\n\
         author A U Thor <author@example.com> 1600009000 +0100\n\
         committer C O Mitter <committer@example.com> 1600009000 +0100\n\
         x-odd a header the stream has no command for\n\nodd\n"
    );
    let odd = String::from_utf8(small.repo.run(
        &[
            "hash-object",
            "-t",
            "commit",
            "-w",
            "--stdin",
            "--literally",
        ],
        bytes.as_bytes(),
    ))
    .unwrap()
    .trim()
    .to_owned();
    small.repo.git(&["branch", "odd", &odd]);
    (small, odd)
}

/// A repository of Urd in `w` under `scratch`, holding what `urd import git` made of `src`.
async fn imported(env: &RealEnv, scratch: &Path, src: &Repo) -> std::path::PathBuf {
    let w = scratch.join("w");
    init(env, &w).await;
    let ran = urd(
        env,
        &w,
        &no_vars(),
        &["import", "git", src.dir.to_str().unwrap()],
    )
    .await;
    assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
    w
}

/// `git fast-import` of the stream in `file`, into a new bare repository `name`.
fn fast_import(scratch: &Path, name: &str, file: &Path) -> Repo {
    let back = git::init_bare(scratch, name);
    back.run(&["fast-import", "--quiet"], &std::fs::read(file).unwrap());
    back
}

/// The entry of `list` whose `key` is `value`.
fn entry<'a>(list: &'a Value, key: &str, value: &str) -> &'a Value {
    list.as_array()
        .unwrap()
        .iter()
        .find(|entry| entry[key] == value)
        .unwrap_or_else(|| panic!("no {key} {value} in {list}"))
}

#[test]
fn the_stream_given_to_git_makes_what_the_report_predicts() {
    if !git::available() {
        return;
    }
    on_real(|env, scratch| async move {
        let (small, odd) = with_odd(&scratch);
        let w = imported(&env, &scratch, &small.repo).await;
        let (exit, report) = json(&env, &w, &["export", "--report-only"]).await;
        assert_eq!(exit, Exit::Ok, "{report}");
        assert_eq!(report["schema"], "urd.export.v1");
        assert_eq!(
            report["commits"],
            serde_json::json!({"exported": 5, "exact": 4, "differ": 1, "made": 0})
        );
        assert_eq!(report["reasons"]["header"], 1);
        assert_eq!(report["output"], Value::Null);
        let odd_ref = entry(&report["refs"], "name", "odd");
        assert_eq!(odd_ref["original"], odd);
        assert_eq!(odd_ref["exact"], false);
        assert_eq!(entry(&report["refs"], "name", "main")["exact"], true);

        // The stream and the report file, for a person.
        let (stream, lines) = (scratch.join("s.stream"), scratch.join("r.jsonl"));
        let ran = urd(
            &env,
            &w,
            &no_vars(),
            &[
                "export",
                "--output",
                stream.to_str().unwrap(),
                "--report-file",
                lines.to_str().unwrap(),
            ],
        )
        .await;
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
        assert_eq!(ran.out, "", "the stream went to its file");
        let back = fast_import(&scratch, "back.git", &stream);
        let made = back.references();
        for out in report["refs"].as_array().unwrap() {
            let name = out["branch"].as_str().unwrap().to_owned();
            assert!(name.starts_with("refs/heads/"), "{name}");
            assert_eq!(
                made.get(&name),
                out["id"].as_str().map(str::to_owned).as_ref()
            );
        }
        for tag in report["tags"].as_array().unwrap() {
            let name = format!("refs/tags/{}", tag["name"].as_str().unwrap());
            assert_eq!(
                made.get(&name),
                tag["id"].as_str().map(str::to_owned).as_ref()
            );
        }
        // The commits that come back as they were, and the one that differs.
        for commit in &small.commits {
            assert!(back.has(commit), "{commit}");
        }
        assert!(!back.has(&odd));
        let text = std::fs::read_to_string(&lines).unwrap();
        let differ: Vec<Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(differ.len(), 1, "{text}");
        assert_eq!(differ[0]["original"], odd);
        assert_eq!(differ[0]["reason"], "header");
        assert!(back.has(differ[0]["id"].as_str().unwrap()));
        assert_eq!(made["refs/heads/odd"], differ[0]["id"].as_str().unwrap());

        // The report for a person: each count of what it counts.
        for line in [
            "commits: 5 exported: 4 exact, 1 differ, 0 made in Urd",
            "by reason: 1 header",
            "refs: 3 exported, 2 exact",
            "tags: 3 exported, 2 exact",
            "differs: ref odd",
            "differs: tag v3",
            &format!("{odd} ->"),
        ] {
            assert!(ran.err.contains(line), "{line:?} in {}", ran.err);
        }
    });
}

/// Runs `args` in `w`, standard output a terminal or not: the exit, what went to standard
/// output as bytes, and standard error.
async fn on_terminal(env: &RealEnv, w: &Path, args: &[&str], terminal: bool) -> Ran {
    let call = Call {
        args: args.iter().map(OsString::from).collect(),
        cwd: w.to_path_buf(),
        vars: no_vars(),
        stdout_is_terminal: terminal,
        stderr_is_terminal: false,
        utc_offset: || Some(0),
        stdin: urd_cli::Stdin::empty(),
    };
    run_on(env.clone(), call).await
}

#[test]
fn a_stream_goes_to_standard_output_never_to_a_terminal() {
    if !git::available() {
        return;
    }
    on_real(|env, scratch| async move {
        let small = git::small(&scratch);
        let w = imported(&env, &scratch, &small.repo).await;
        let (exit, out, err) = urd_raw(&env, &w, &no_vars(), &["export"]).await;
        assert_eq!(exit, Exit::Ok, "{err}");
        assert!(
            out.starts_with(b"feature done\n"),
            "{}",
            String::from_utf8_lossy(&out)
        );
        assert!(out.ends_with(b"done\n"));
        assert!(err.contains("commits: 4 exported"), "{err}");
        let file = scratch.join("out.stream");
        std::fs::write(&file, &out).unwrap();
        let back = fast_import(&scratch, "back.git", &file);
        assert!(back.has(&small.commits[3]));

        let ran = on_terminal(&env, &w, &["export"], true).await;
        assert_eq!(ran.exit, Exit::Error, "{ran:?}");
        assert_eq!(ran.out, "");
        assert!(ran.err.contains("terminal"), "{}", ran.err);
        // With a file, or no stream, a terminal is no matter.
        let ran = on_terminal(&env, &w, &["export", "--report-only"], true).await;
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
        assert_eq!(ran.out, "");
        assert!(ran.err.contains("commits: 4 exported"), "{}", ran.err);

        // For a program, the stream goes to a file.
        let (exit, doc) = json(&env, &w, &["export"]).await;
        assert_eq!(exit, Exit::Error, "{doc}");
        assert_eq!(doc["code"], "usage");
        let file = scratch.join("json.stream");
        let (exit, doc) = json(&env, &w, &["export", "--output", file.to_str().unwrap()]).await;
        assert_eq!(exit, Exit::Ok, "{doc}");
        assert_eq!(doc["output"], file.to_str().unwrap());
        assert_eq!(std::fs::read(&file).unwrap(), out);
    });
}

#[test]
fn exact_fails_before_anything_is_written_and_passes_where_all_comes_back() {
    if !git::available() {
        return;
    }
    on_real(|env, scratch| async move {
        let (small, odd) = with_odd(&scratch);
        let w = imported(&env, &scratch, &small.repo).await;
        let file = scratch.join("exact.stream");
        let path = file.to_str().unwrap();
        let (exit, doc) = json(&env, &w, &["export", "--exact", "--output", path]).await;
        assert_eq!(exit, Exit::Error, "{doc}");
        assert_eq!(doc["code"], "not-exact");
        assert_eq!(doc["details"]["commits"], 1);
        assert_eq!(doc["details"]["refs"], 1);
        assert_eq!(doc["details"]["tags"], 1);
        assert!(!file.exists(), "nothing written");
        let ran = urd(&env, &w, &no_vars(), &["export", "--exact"]).await;
        assert_eq!(ran.exit, Exit::Error, "{ran:?}");
        assert_eq!(ran.out, "", "nothing written");
        assert!(ran.err.contains(&format!("{odd} ->")), "{}", ran.err);

        // The branches and tags that come back whole, `main` as the branch git had.
        let (exit, doc) = json(
            &env,
            &w,
            &[
                "export",
                "--exact",
                "--output",
                path,
                "--ref",
                "main=master",
                "--ref",
                "topic",
                "--tag",
                "v1",
                "--tag",
                "v2",
            ],
        )
        .await;
        assert_eq!(exit, Exit::Ok, "{doc}");
        assert_eq!(doc["commits"]["exact"], 4);
        let back = fast_import(&scratch, "exact.git", &file);
        let made = back.references();
        let theirs = small.repo.references();
        for name in [
            "refs/heads/master",
            "refs/heads/topic",
            "refs/tags/v1",
            "refs/tags/v2",
        ] {
            assert_eq!(made.get(name), theirs.get(name), "{name}");
        }

        // A branch of git may hold `=`, a name of Urd never does: the first `=` ends the name.
        let (exit, doc) = json(
            &env,
            &w,
            &["export", "--report-only", "--ref", "main=release=1"],
        )
        .await;
        assert_eq!(exit, Exit::Ok, "{doc}");
        assert_eq!(doc["refs"][0]["name"], "main");
        assert_eq!(doc["refs"][0]["branch"], "refs/heads/release=1");
        assert_eq!(made.len(), 4, "{made:?}");
    });
}

#[test]
fn what_the_target_has_is_not_written() {
    if !git::available() {
        return;
    }
    on_real(|env, scratch| async move {
        let small = git::small(&scratch);
        let w = imported(&env, &scratch, &small.repo).await;
        let (exit, all) = json(&env, &w, &["export", "--report-only", "--ref", "main"]).await;
        assert_eq!(exit, Exit::Ok, "{all}");
        assert_eq!(all["commits"]["exported"], 4);
        // The first commit, by its changeset's id, which the target has as it was.
        let changeset = {
            let (_, doc) = json(&env, &w, &["export", "--report-only", "--tag", "v1"]).await;
            doc["tags"][0]["changeset"].as_str().unwrap().to_owned()
        };
        let has = format!("{changeset}={}", small.commits[0]);
        let (exit, part) = json(
            &env,
            &w,
            &["export", "--report-only", "--ref", "main", "--has", &has],
        )
        .await;
        assert_eq!(exit, Exit::Ok, "{part}");
        assert_eq!(part["commits"]["exported"], 3);
        assert_eq!(part["refs"][0]["id"], small.commits[3]);

        let bad_id = format!("{changeset}=0123");
        for (args, code) in [
            (vec!["--has", "nothing"], "usage"),
            (vec!["--has", &bad_id], "usage"),
            (vec!["--ref", "nowhere"], "no-such-reference"),
            (vec!["--tag", "nowhere"], "no-such-reference"),
            (vec!["--ref", "Bad"], "usage"),
        ] {
            let mut line = vec!["export", "--report-only"];
            line.extend(args.iter().copied());
            let (exit, doc) = json(&env, &w, &line).await;
            assert_eq!(exit, Exit::Error, "{args:?}: {doc}");
            assert_eq!(doc["code"], code, "{args:?}: {doc}");
        }
    });
}

#[test]
fn a_history_made_here_is_exported_its_trees_derived_on_the_way() {
    if !git::available() {
        return;
    }
    on_real(|env, scratch| async move {
        let w = scratch.join("w");
        init(&env, &w).await;
        support::write(&env, &w.join("a.txt"), b"a\n").await;
        let ran = urd(
            &env,
            &w,
            &support::identity(),
            &["commit", "-m", "made here"],
        )
        .await;
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
        let head = support::head(&env, &w).await.unwrap();
        {
            let opened = urd_cli::repo::open(&env, &Location::of_top(w.clone()))
                .await
                .unwrap();
            opened
                .engine
                .make_ref(&RefName::new("main").unwrap(), head, RefRules::default())
                .await
                .unwrap();
            opened.local.close().await.unwrap();
        }
        // Twice: git's tree of the changeset is derived and stored by the first.
        for _ in 0..2 {
            let file = scratch.join("made.stream");
            let (exit, doc) = json(&env, &w, &["export", "--output", file.to_str().unwrap()]).await;
            assert_eq!(exit, Exit::Ok, "{doc}");
            assert_eq!(
                doc["commits"],
                serde_json::json!({"exported": 1, "exact": 0, "differ": 0, "made": 1})
            );
            assert_eq!(doc["refs"][0]["original"], Value::Null);
            let back = fast_import(&scratch, "made.git", &file);
            assert_eq!(
                back.references()["refs/heads/main"],
                doc["refs"][0]["id"].as_str().unwrap()
            );
            std::fs::remove_dir_all(&back.dir).unwrap();
        }
    });
}
