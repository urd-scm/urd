//! New versions of changesets, from the command line, with a materialized working copy:
//! `urd commit --amend` of the head, of some paths, of the message alone, and `--into` a
//! changeset lower in the stack, named by a revision or by the start of its change id,
//! those above rebased; refused with nothing to amend, for a changeset of the ref or of
//! another workspace, and for a file a changeset above changed; undone by `urd undo`; and
//! the versions of a change, as `urd show --versions` lists them.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use std::path::{Path, PathBuf};

use serde_json::Value;
use support::{Ran, identity, in_sim, init, urd, write};
use urd_cli::Exit;
use urd_cli::repo;
use urd_cli::repository::Location;
use urd_engine::{RefName, RefRules, RepoApi};
use urd_env::sim::SimEnv;

/// Runs `args` in `/w` as Ada, and checks that it succeeded.
async fn ok(env: &SimEnv, args: &[&str]) -> String {
    let ran = urd(env, Path::new("/w"), &identity(), args).await;
    assert_eq!(ran.exit, Exit::Ok, "urd {args:?}: {ran:?}");
    ran.out
}

/// Runs `args` in `/w` as Ada.
async fn ran(env: &SimEnv, args: &[&str]) -> Ran {
    urd(env, Path::new("/w"), &identity(), args).await
}

/// The document `json`.
fn doc(json: &str) -> Value {
    serde_json::from_str(json).unwrap_or_else(|error| panic!("{error}: {json}"))
}

/// Checks that `ran` failed as a program reads it, with `code` and `exit`.
fn failed(ran: &Ran, code: &str, exit: Exit) -> Value {
    assert_eq!(ran.exit, exit, "{ran:?}");
    let found = doc(&ran.out);
    assert_eq!(found["code"], code, "{ran:?}");
    found
}

/// The changeset `revision` as `urd show --json` gives it.
async fn shown(env: &SimEnv, revision: &str) -> Value {
    doc(&ok(env, &["show", revision, "--json"]).await)["changeset"].clone()
}

/// The head of the working copy, whole.
async fn head(env: &SimEnv) -> String {
    shown(env, "@").await["id"].as_str().unwrap().to_owned()
}

/// The bytes of the file at `path` in the changeset `revision`.
async fn cat(env: &SimEnv, revision: &str, path: &str) -> String {
    ok(env, &["cat", &format!("{revision}:{path}")]).await
}

/// Writes `files` over the working copy, commits them as `message`, and gives the head.
async fn commit(env: &SimEnv, files: &[(&str, &str)], message: &str) -> String {
    for (path, bytes) in files {
        write(env, &Path::new("/w").join(path), bytes.as_bytes()).await;
    }
    ok(env, &["commit", "-m", message]).await;
    head(env).await
}

/// The paths the status of the working copy lists.
async fn pending(env: &SimEnv) -> Vec<String> {
    let status = doc(&ok(env, &["status", "--json"]).await);
    status["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|change| change["path"].as_str().unwrap().to_owned())
        .collect()
}

/// Makes the ref `main` at `at`.
async fn main_at(env: &SimEnv, at: &str) {
    let location = Location::of_top(PathBuf::from("/w"));
    let opened = repo::open(env, &location).await.unwrap();
    opened
        .engine
        .make_ref(
            &RefName::new("main").unwrap(),
            at.parse().unwrap(),
            RefRules::default(),
        )
        .await
        .unwrap();
    opened.local.close().await.unwrap();
}

#[test]
fn an_amend_of_the_head_folds_the_changes_in_and_keeps_the_change_id() {
    in_sim(|env: SimEnv| async move {
        init(&env, Path::new("/w")).await;
        let one = commit(&env, &[("a", "a\n"), ("b", "b\n")], "one").await;
        let change = shown(&env, &one).await["change_id"].clone();

        // Nothing changed and no message: nothing to amend.
        let nothing = ran(&env, &["commit", "--amend", "--json"]).await;
        let found = failed(&nothing, "nothing-to-commit", Exit::Error);
        assert_eq!(found["details"]["head"], one.as_str(), "{found}");

        // Two files changed, one of them named: it is folded in, the other stays.
        write(&env, Path::new("/w/a"), b"a two\n").await;
        write(&env, Path::new("/w/b"), b"b two\n").await;
        let amended = doc(&ok(&env, &["commit", "--amend", "a", "--json"]).await);
        assert_eq!(amended["schema"], "urd.amend.v1", "{amended}");
        assert_eq!(amended["workspace"], "default", "{amended}");
        assert_eq!(amended["old"], one.as_str(), "{amended}");
        assert_ne!(amended["new"], one.as_str(), "{amended}");
        assert_eq!(amended["head"], amended["new"], "{amended}");
        assert_eq!(amended["change_id"], change, "{amended}");
        assert_eq!(amended["modified"], 1, "{amended}");
        assert_eq!(amended["rebased"], Value::Array(Vec::new()), "{amended}");
        let two = head(&env).await;
        assert_eq!(amended["new"], two.as_str());
        let made = shown(&env, &two).await;
        assert_eq!(made["change_id"], change, "{made}");
        assert_eq!(made["message"], "one", "{made}");
        assert_eq!(made["parents"], Value::Array(Vec::new()), "{made}");
        assert_eq!(cat(&env, "@", "a").await, "a two\n");
        assert_eq!(cat(&env, "@", "b").await, "b\n");
        assert_eq!(pending(&env).await, ["b"]);

        // A new message alone; the text says what changed.
        let text = ok(&env, &["commit", "--amend", "-m", "one, better", "a"]).await;
        let three = head(&env).await;
        assert_eq!(
            text,
            format!(
                "amended {} as {}: 0 added, 0 modified, 0 removed\n",
                &two[..12],
                &three[..12]
            )
        );
        assert_eq!(shown(&env, "@").await["message"], "one, better");
        assert_eq!(pending(&env).await, ["b"]);

        // The same message again: nothing changes.
        let same = doc(&ok(
            &env,
            &["commit", "--amend", "-m", "one, better", "a", "--json"],
        )
        .await);
        assert_eq!(same["old"], same["new"], "{same}");
        assert_eq!(head(&env).await, three);
    });
}

#[test]
fn an_amend_into_a_lower_changeset_rebases_those_above_and_keeps_their_change_ids() {
    in_sim(|env: SimEnv| async move {
        init(&env, Path::new("/w")).await;
        let base = commit(&env, &[("README", "base\n")], "base").await;
        main_at(&env, &base).await;
        let one = commit(&env, &[("x", "x\n")], "one").await;
        let two = commit(&env, &[("y", "y\n")], "two").await;
        let three = commit(&env, &[("z", "z\n")], "three").await;
        let change = |id: String| {
            let env = env.clone();
            async move {
                shown(&env, &id).await["change_id"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            }
        };
        let (c1, c2, c3) = (
            change(one.clone()).await,
            change(two.clone()).await,
            change(three.clone()).await,
        );

        // Into the first of the stack, by the start of its change id.
        write(&env, Path::new("/w/x"), b"x two\n").await;
        let line = ["commit", "--amend", "--into", &c1[..8], "--json"];
        let amended = doc(&ok(&env, &line).await);
        assert_eq!(amended["old"], one.as_str(), "{amended}");
        assert_eq!(amended["change_id"], c1.as_str(), "{amended}");
        let rebased = amended["rebased"].as_array().unwrap();
        assert_eq!(rebased.len(), 2, "{amended}");
        assert_eq!(rebased[0]["old"], two.as_str(), "{amended}");
        assert_eq!(rebased[1]["old"], three.as_str(), "{amended}");
        assert_eq!(amended["head"], rebased[1]["new"], "{amended}");
        let top = head(&env).await;
        assert_eq!(amended["head"], top.as_str());
        assert_eq!(pending(&env).await, Vec::<String>::new());
        assert_eq!(cat(&env, "@~2", "x").await, "x two\n");
        assert_eq!(cat(&env, "@", "z").await, "z\n");
        assert_eq!(change(top.clone()).await, c3);
        assert_eq!(shown(&env, "@~1").await["change_id"], c2.as_str());
        assert_eq!(shown(&env, "@~3").await["id"], base.as_str());

        // A file a changeset above changed: refused, nothing moves.
        write(&env, Path::new("/w/y"), b"y two\n").await;
        let line = ["commit", "--amend", "--into", "@~2", "--json"];
        let clash = ran(&env, &line).await;
        let found = failed(&clash, "rebase-conflict", Exit::Conflict);
        assert_eq!(found["details"]["conflicts"][0]["path"], "y", "{found}");
        assert_eq!(head(&env).await, top);
        assert_eq!(pending(&env).await, ["y"]);
        // Into the changeset that made it, by its id: it goes.
        let into = shown(&env, "@~1").await["id"].as_str().unwrap().to_owned();
        let line = ["commit", "--amend", "--into", &into, "--json"];
        let amended = doc(&ok(&env, &line).await);
        assert_eq!(amended["rebased"].as_array().unwrap().len(), 1, "{amended}");
        assert_eq!(cat(&env, "@~1", "y").await, "y two\n");

        // The ref's changesets are not amended.
        let line = [
            "commit",
            "--amend",
            "-m",
            "base again",
            "--into",
            &base[..12],
            "--json",
        ];
        let refused = ran(&env, &line).await;
        let found = failed(&refused, "not-in-stack", Exit::Error);
        assert_eq!(found["details"]["changeset"], base.as_str(), "{found}");
        assert_eq!(found["details"]["reference"], "main", "{found}");
    });
}

#[test]
fn an_undo_after_an_amend_puts_the_old_head_back_and_the_log_says_why() {
    in_sim(|env: SimEnv| async move {
        init(&env, Path::new("/w")).await;
        let one = commit(&env, &[("a", "a\n")], "one").await;
        ok(&env, &["commit", "--amend", "-m", "one, better"]).await;
        let two = head(&env).await;
        ok(&env, &["undo"]).await;
        assert_eq!(head(&env).await, one);
        let log = doc(&ok(&env, &["ws", "log", "--json"]).await);
        let entries = log["entries"].as_array().unwrap();
        assert_eq!(entries[0]["cause"], "undone", "{log}");
        assert_eq!(entries[0]["after"], one.as_str(), "{log}");
        assert_eq!(entries[1]["cause"], "amended", "{log}");
        assert_eq!(entries[1]["after"], two.as_str(), "{log}");
        assert_eq!(entries[0]["restored"], entries[2]["version"], "{log}");
        let text = ok(&env, &["ws", "log"]).await;
        assert!(text.contains("amended"), "{text}");
        assert!(
            text.contains(&format!("undone {}", entries[2]["version"])),
            "{text}"
        );
    });
}

#[test]
fn the_versions_of_a_change_list_its_commit_and_amends_in_order() {
    in_sim(|env: SimEnv| async move {
        init(&env, Path::new("/w")).await;
        let base = commit(&env, &[("README", "base\n")], "base").await;
        let one = commit(&env, &[("a", "a\n")], "one").await;
        commit(&env, &[("b", "b\n")], "two").await;
        write(&env, Path::new("/w/a"), b"a two\n").await;
        ok(&env, &["commit", "--amend", "--into", "@~1"]).await;
        ok(&env, &["commit", "--amend", "-m", "two, better"]).await;

        // The first changeset: its commit, then its amend.
        let listed = doc(&ok(&env, &["show", "@~1", "--versions", "--json"]).await);
        assert_eq!(listed["schema"], "urd.versions.v1", "{listed}");
        let versions = listed["versions"].as_array().unwrap();
        let causes: Vec<&str> = versions
            .iter()
            .map(|v| v["cause"].as_str().unwrap())
            .collect();
        assert_eq!(causes, ["commit", "amend"], "{listed}");
        assert_eq!(versions[0]["changeset"], one.as_str(), "{listed}");
        assert_eq!(versions[0]["from"], Value::Null, "{listed}");
        assert_eq!(versions[1]["from"], one.as_str(), "{listed}");
        assert_eq!(versions[1]["changeset"], listed["changeset"], "{listed}");
        assert_eq!(listed["more"], false, "{listed}");

        // The second: its commit, its rebase, then its amend.
        let listed = doc(&ok(&env, &["show", "--versions", "--json"]).await);
        let versions = listed["versions"].as_array().unwrap();
        let causes: Vec<&str> = versions
            .iter()
            .map(|v| v["cause"].as_str().unwrap())
            .collect();
        assert_eq!(causes, ["commit", "rebase", "amend"], "{listed}");
        assert_eq!(
            versions[2]["changeset"],
            head(&env).await.as_str(),
            "{listed}"
        );
        let text = ok(&env, &["show", "--versions"]).await;
        let change = listed["change_id"].as_str().unwrap();
        assert!(
            text.starts_with(&format!("versions of the change {change}:\n")),
            "{text}"
        );
        assert_eq!(text.lines().count(), 4, "{text}");
        assert!(text.lines().nth(3).unwrap().starts_with("* "), "{text}");
        // Never amended: its commit alone.
        let listed = doc(&ok(&env, &["show", &base, "--versions", "--json"]).await);
        assert_eq!(listed["versions"].as_array().unwrap().len(), 1, "{listed}");
    });
}
