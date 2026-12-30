//! `urd export git PATH`: an imported history written to a repository of git as git's own
//! objects comes back whole, every commit, tag and branch at the id it had, the commit the
//! stream can't carry included; the repository is made bare if missing; run again with
//! more history, only what is new is written; a history made in Urd is written as
//! `git_commit` makes its commits, and the answer says so; below a commit the target has at
//! another id, the commits that differ are listed for a person, the first twenty; what is
//! not a repository of git, and a name or an id that does not read, is refused.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "the repositories written to are on the real disk, which git reads"
)]

use crate::support;

use std::path::Path;

use serde_json::Value;
use support::git::{self, Repo, Small};
use support::{init, no_vars, on_real, urd};
use urd_cli::Exit;
use urd_cli::repository::Location;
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
/// stream has no command for.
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

/// The repository of git at `dir`, seen through the support's git.
fn repo_at(scratch: &Path, dir: &Path) -> Repo {
    git::at(scratch, dir)
}

/// Every object `repo` holds.
fn objects(repo: &Repo) -> Vec<String> {
    let out = repo.git(&[
        "cat-file",
        "--batch-all-objects",
        "--batch-check=%(objectname)",
    ]);
    String::from_utf8(out)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

#[test]
fn every_commit_tag_and_branch_comes_back_at_its_id() {
    if !git::available() {
        return;
    }
    on_real(|env, scratch| async move {
        let (small, odd) = with_odd(&scratch);
        let w = imported(&env, &scratch, &small.repo).await;
        let target = scratch.join("target.git");
        let path = target.to_str().unwrap();
        let (exit, doc) = json(
            &env,
            &w,
            &[
                "export",
                "git",
                path,
                "--ref",
                "main=master",
                "--ref",
                "topic",
                "--ref",
                "odd",
                "--tag",
                "v1",
                "--tag",
                "v2",
                "--tag",
                "v3",
            ],
        )
        .await;
        assert_eq!(exit, Exit::Ok, "{doc}");
        assert_eq!(doc["schema"], "urd.export-git.v1");
        assert_eq!(doc["created"], true);
        assert_eq!(
            doc["commits"],
            serde_json::json!({"exported": 5, "exact": 5, "differ": 0, "made": 0})
        );
        assert_eq!(doc["written"]["commits"], 5);
        assert_eq!(doc["written"]["tags"], 2);
        assert_eq!(doc["missing"], serde_json::json!([]));
        assert_eq!(doc["packs"].as_array().unwrap().len(), 1);
        let back = repo_at(&scratch, &target);
        let made = back.references();
        let theirs = small.repo.references();
        for name in [
            "refs/heads/master",
            "refs/heads/topic",
            "refs/heads/odd",
            "refs/tags/v1",
            "refs/tags/v2",
            "refs/tags/v3",
        ] {
            assert_eq!(made.get(name), theirs.get(name), "{name}");
        }
        assert_eq!(made.len(), 6, "{made:?}");
        for commit in small.commits.iter().chain([&odd]) {
            assert!(back.has(commit), "{commit}");
        }
        back.git(&["fsck", "--strict", "--no-dangling"]);
        // Its HEAD names the branch `main` became.
        assert_eq!(
            String::from_utf8(back.git(&["symbolic-ref", "HEAD"])).unwrap(),
            "refs/heads/master\n"
        );

        // For a person.
        let again = scratch.join("again.git");
        let ran = urd(
            &env,
            &w,
            &no_vars(),
            &["export", "git", again.to_str().unwrap()],
        )
        .await;
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
        for line in [
            "commits: 5 exported: 5 exact, 0 differ, 0 made in Urd",
            "written: 5 commits",
            "refs: 3 set, 3 exact",
            "tags: 3 set, 3 exact",
        ] {
            assert!(ran.out.contains(line), "{line:?} in {}", ran.out);
        }
    });
}

#[test]
fn run_again_with_more_history_only_what_is_new_is_written() {
    if !git::available() {
        return;
    }
    on_real(|env, scratch| async move {
        let small = git::small(&scratch);
        let w = imported(&env, &scratch, &small.repo).await;
        let target = scratch.join("target.git");
        let path = target.to_str().unwrap();
        let (exit, first) = json(&env, &w, &["export", "git", path, "--ref", "topic"]).await;
        assert_eq!(exit, Exit::Ok, "{first}");
        assert_eq!(first["written"]["commits"], 2);
        let back = repo_at(&scratch, &target);
        let before = objects(&back);

        // The commits of `topic` are found by the map of the import: they are not gone
        // through again, nor written.
        let (exit, second) = json(&env, &w, &["export", "git", path, "--ref", "main=master"]).await;
        assert_eq!(exit, Exit::Ok, "{second}");
        assert_eq!(second["created"], false);
        assert_eq!(second["commits"]["exported"], 2, "{second}");
        assert_eq!(second["written"]["commits"], 2);
        let after = objects(&back);
        assert_eq!(
            after.len() as u64,
            before.len() as u64
                + second["written"]["commits"].as_u64().unwrap()
                + second["written"]["trees"].as_u64().unwrap()
                + second["written"]["blobs"].as_u64().unwrap()
        );
        assert_eq!(
            back.references()["refs/heads/master"],
            small.repo.id("master")
        );

        // Once more: nothing is written, nothing moves.
        let (exit, third) = json(&env, &w, &["export", "git", path, "--ref", "main=master"]).await;
        assert_eq!(exit, Exit::Ok, "{third}");
        assert_eq!(third["commits"]["exported"], 0, "{third}");
        assert_eq!(third["packs"], serde_json::json!([]));
        assert_eq!(objects(&back), after);
    });
}

#[test]
fn a_history_made_here_is_written_as_git_commit_makes_it() {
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
        let target = scratch.join("made.git");
        let (exit, doc) = json(&env, &w, &["export", "git", target.to_str().unwrap()]).await;
        assert_eq!(exit, Exit::Ok, "{doc}");
        assert_eq!(
            doc["commits"],
            serde_json::json!({"exported": 1, "exact": 0, "differ": 0, "made": 1})
        );
        assert_eq!(doc["refs"][0]["original"], Value::Null);
        let back = repo_at(&scratch, &target);
        assert_eq!(
            back.references()["refs/heads/main"],
            doc["refs"][0]["id"].as_str().unwrap()
        );
        back.git(&["fsck", "--strict", "--no-dangling"]);
        // The stream gives the same id.
        let stream = scratch.join("made.stream");
        let (exit, streamed) =
            json(&env, &w, &["export", "--output", stream.to_str().unwrap()]).await;
        assert_eq!(exit, Exit::Ok, "{streamed}");
        assert_eq!(streamed["refs"][0]["id"], doc["refs"][0]["id"]);

        // For a person, it says that such a commit has no id to keep.
        let again = scratch.join("again.git");
        let ran = urd(
            &env,
            &w,
            &no_vars(),
            &["export", "git", again.to_str().unwrap()],
        )
        .await;
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
        assert!(ran.out.contains("1 made in Urd"), "{}", ran.out);
        assert!(ran.out.contains("no id to keep"), "{}", ran.out);
    });
}

#[test]
fn only_the_commits_that_differ_are_listed_for_a_person_the_first_twenty() {
    if !git::available() {
        return;
    }
    on_real(|env, scratch| async move {
        let small = git::small(&scratch);
        small.repo.git(&["checkout", "-q", "topic"]);
        for n in 0..22 {
            small
                .repo
                .git(&["commit", "-q", "--allow-empty", "-m", &format!("more {n}")]);
        }
        // The branch `HEAD` is on becomes the ref `main`.
        small.repo.git(&["checkout", "-q", "master"]);
        let w = imported(&env, &scratch, &small.repo).await;
        let (first, merge) = (&small.commits[0], &small.commits[3]);
        // The target has the first commit of `topic` as another commit, as after a rewrite:
        // every commit after it differs.
        let rewritten = "0123456789abcdef0123456789abcdef01234567";
        let listed = |out: &str| out.lines().filter(|line| line.contains(" -> ")).count();

        // On `master`, after the commits the target has: `second`, as it was, not listed;
        // the merge, of the rewritten commit, listed.
        let target = scratch.join("master.git");
        let ran = urd(
            &env,
            &w,
            &no_vars(),
            &[
                "export",
                "git",
                target.to_str().unwrap(),
                "--ref",
                "main=master",
                "--has",
                &format!("topic~22={rewritten}"),
                "--has",
                &format!("v1={first}"),
            ],
        )
        .await;
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
        assert!(
            ran.out
                .contains("commits: 2 exported: 1 exact, 1 differ, 0 made in Urd\n"),
            "{}",
            ran.out
        );
        assert!(ran.out.contains("\ncommits that differ:\n"), "{}", ran.out);
        assert_eq!(listed(&ran.out), 1, "{}", ran.out);
        assert!(ran.out.contains(&format!("\n  {merge} -> ")), "{}", ran.out);

        // On `topic`, the 22 commits after the rewritten one: the first 20 are listed.
        let target = scratch.join("topic.git");
        let ran = urd(
            &env,
            &w,
            &no_vars(),
            &[
                "export",
                "git",
                target.to_str().unwrap(),
                "--ref",
                "topic",
                "--has",
                &format!("topic~22={rewritten}"),
            ],
        )
        .await;
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
        assert!(
            ran.out
                .contains("commits: 22 exported: 0 exact, 22 differ, 0 made in Urd\n"),
            "{}",
            ran.out
        );
        assert!(
            ran.out.contains("\ncommits that differ, the first 20:\n"),
            "{}",
            ran.out
        );
        assert_eq!(listed(&ran.out), 20, "{}", ran.out);
    });
}

#[test]
fn what_is_not_a_repository_and_what_does_not_read_are_refused() {
    if !git::available() {
        return;
    }
    on_real(|env, scratch| async move {
        let small = git::small(&scratch);
        let w = imported(&env, &scratch, &small.repo).await;
        let plain = scratch.join("plain");
        support::write(&env, &plain.join("file"), b"x").await;
        let target = scratch.join("target.git");
        let path = target.to_str().unwrap();
        let (exit, doc) = json(&env, &w, &["export", "git", plain.to_str().unwrap()]).await;
        assert_eq!(exit, Exit::Error, "{doc}");
        assert_eq!(doc["code"], "not-a-git-repository", "{doc}");
        for (args, code) in [
            (vec!["--has", "nothing"], "usage"),
            (vec!["--ref", "nowhere"], "no-such-reference"),
            (vec!["--tag", "nowhere"], "no-such-reference"),
            (vec!["--ref", "Bad"], "usage"),
        ] {
            let mut line = vec!["export", "git", path];
            line.extend(args.iter().copied());
            let (exit, doc) = json(&env, &w, &line).await;
            assert_eq!(exit, Exit::Error, "{args:?}: {doc}");
            assert_eq!(doc["code"], code, "{args:?}: {doc}");
        }
        // Refused before it knew what to write, the export made no repository.
        assert!(!target.exists());
        // The options of the stream are not those of `export git`.
        let (exit, doc) = json(&env, &w, &["export", "git", path, "--report-only"]).await;
        assert_eq!(exit, Exit::Error, "{doc}");
        assert_eq!(doc["code"], "usage");
    });
}
