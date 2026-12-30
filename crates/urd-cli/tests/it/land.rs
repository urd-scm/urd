//! `urd land` in a local repository: a stack landed as it is onto a ref that did not move,
//! and rebased onto one that did, the working copy at the landed changeset after with the
//! files of the ref's work; a clash refused as `conflict`, naming the path and what landed;
//! a stack squashed; and what a land refuses before anything lands.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::Value;
use support::{Ran, identity, in_sim, init, snapshot, urd, write};
use urd_cli::Exit;
use urd_cli::repo;
use urd_cli::repository::Location;
use urd_engine::{RefName, RefRules, RepoApi};
use urd_env::sim::SimEnv;

async fn ok(env: &SimEnv, args: &[&str]) -> String {
    let ran = urd(env, Path::new("/w"), &identity(), args).await;
    assert_eq!(ran.exit, Exit::Ok, "urd {args:?}: {ran:?}");
    ran.out
}

async fn ran(env: &SimEnv, args: &[&str]) -> Ran {
    urd(env, Path::new("/w"), &identity(), args).await
}

fn doc(json: &str) -> Value {
    serde_json::from_str(json).unwrap_or_else(|error| panic!("{error}: {json}"))
}

fn failed(ran: &Ran, code: &str, exit: Exit) -> Value {
    assert_eq!(ran.exit, exit, "{ran:?}");
    let found = doc(&ran.out);
    assert_eq!(found["code"], code, "{ran:?}");
    found
}

async fn files(env: &SimEnv) -> BTreeMap<PathBuf, Vec<u8>> {
    snapshot(env, Path::new("/w"))
        .await
        .into_iter()
        .filter(|(path, _)| !path.starts_with(".urd"))
        .collect()
}

async fn head(env: &SimEnv) -> String {
    doc(&ok(env, &["show", "--json"]).await)["changeset"]["id"]
        .as_str()
        .unwrap()
        .to_owned()
}

/// The head of the ref `main`.
async fn main_head(env: &SimEnv) -> String {
    let location = Location::of_top(PathBuf::from("/w"));
    let opened = repo::open(env, &location).await.unwrap();
    let now = opened
        .engine
        .reference(&RefName::new("main").unwrap())
        .await
        .unwrap()
        .unwrap();
    opened.local.close().await.unwrap();
    now.head.to_string()
}

/// A repository in `/w` with one commit, `main` made at it: its id.
async fn repository(env: &SimEnv) -> String {
    init(env, Path::new("/w")).await;
    write(env, Path::new("/w/README"), b"one\n").await;
    ok(env, &["commit", "-m", "one"]).await;
    let one = head(env).await;
    let location = Location::of_top(PathBuf::from("/w"));
    let opened = repo::open(env, &location).await.unwrap();
    opened
        .engine
        .make_ref(
            &RefName::new("main").unwrap(),
            one.parse().unwrap(),
            RefRules::default(),
        )
        .await
        .unwrap();
    opened.local.close().await.unwrap();
    one
}

#[test]
fn a_stack_lands_as_it_is_then_another_rebased_with_the_files_of_the_ref_after() {
    in_sim(|env: SimEnv| async move {
        let one = repository(&env).await;
        // Two workspaces at the first commit, each with work of its own.
        ok(&env, &["ws", "new", "left", "--from", &one]).await;
        ok(&env, &["ws", "new", "right", "--from", &one]).await;
        ok(&env, &["switch", "left"]).await;
        write(&env, Path::new("/w/left.txt"), b"left\n").await;
        ok(&env, &["commit", "-m", "left one"]).await;
        write(&env, Path::new("/w/left.txt"), b"left two\n").await;
        ok(&env, &["commit", "-m", "left two"]).await;
        let left = head(&env).await;

        // Onto a ref that did not move: as it is.
        let landed = doc(&ok(&env, &["land", "--json"]).await);
        assert_eq!(landed["schema"], "urd.land.v1", "{landed}");
        assert_eq!(landed["workspace"], "left", "{landed}");
        assert_eq!(landed["reference"], "main", "{landed}");
        assert_eq!(landed["action"], "landed", "{landed}");
        assert_eq!(landed["before"], one.as_str(), "{landed}");
        assert_eq!(landed["after"], left.as_str(), "{landed}");
        let pairs = landed["landed"].as_array().unwrap();
        assert_eq!(pairs.len(), 2, "{landed}");
        assert!(pairs.iter().all(|pair| pair["original"] == pair["landed"]));
        assert_eq!(landed["to"], left.as_str(), "{landed}");
        assert_eq!(main_head(&env).await, left);
        assert_eq!(ok(&env, &["status"]).await, "no changes\n");
        // Again: up to date.
        let again = ok(&env, &["land"]).await;
        assert_eq!(
            again,
            format!("left: up to date with main at {}\n", &left[..12])
        );

        // Onto a ref that moved: rebased, and the files of the ref's work come.
        ok(&env, &["switch", "right"]).await;
        write(&env, Path::new("/w/right.txt"), b"right\n").await;
        ok(&env, &["commit", "-m", "right"]).await;
        let right = head(&env).await;
        assert!(!files(&env).await.contains_key(Path::new("left.txt")));
        let text = ok(&env, &["land"]).await;
        assert!(
            text.starts_with("right: landed 1 changeset onto main, rebased: main at "),
            "{text}"
        );
        assert!(
            text.contains("the working copy moved there: 1 files written, 0 removed"),
            "{text}"
        );
        let now = main_head(&env).await;
        assert_ne!(now, right);
        assert_eq!(head(&env).await, now);
        let after = files(&env).await;
        assert_eq!(after[Path::new("left.txt")], b"left two\n");
        assert_eq!(after[Path::new("right.txt")], b"right\n");
        assert_eq!(after[Path::new("README")], b"one\n");
        assert_eq!(ok(&env, &["status"]).await, "no changes\n");
        // The changeset landed keeps its author and message, committed by the repository.
        let shown = doc(&ok(&env, &["show", "--json"]).await);
        assert_eq!(shown["changeset"]["message"], "right", "{shown}");
        assert_eq!(shown["changeset"]["parents"][0], left.as_str(), "{shown}");
    });
}

#[test]
fn a_clash_is_a_conflict_that_names_the_path_and_what_landed_and_nothing_moves() {
    in_sim(|env: SimEnv| async move {
        let one = repository(&env).await;
        ok(&env, &["ws", "new", "left", "--from", &one]).await;
        ok(&env, &["ws", "new", "right", "--from", &one]).await;
        ok(&env, &["switch", "left"]).await;
        write(&env, Path::new("/w/README"), b"left\n").await;
        ok(&env, &["commit", "-m", "left"]).await;
        let left = head(&env).await;
        ok(&env, &["land"]).await;
        ok(&env, &["switch", "right"]).await;
        write(&env, Path::new("/w/README"), b"right\n").await;
        ok(&env, &["commit", "-m", "right"]).await;
        let right = head(&env).await;

        let refused = failed(
            &ran(&env, &["land", "--json"]).await,
            "conflict",
            Exit::Conflict,
        );
        let details = &refused["details"];
        assert_eq!(details["workspace"], "right", "{refused}");
        assert_eq!(details["reference"], "main", "{refused}");
        assert_eq!(
            details["conflicts"],
            serde_json::json!([{
                "path": "README",
                "kind": "both-changed",
                "other": null,
                "landed": [left],
                "tried": [],
            }]),
            "{refused}"
        );
        let text = ran(&env, &["land"]).await;
        assert_eq!(text.exit, Exit::Conflict);
        assert!(text.err.contains("at 1 path: README"), "{text:?}");
        // A repository that merges nothing: a sync would settle nothing more.
        assert!(!text.err.contains("urd sync"), "{text:?}");
        // Nothing moved.
        assert_eq!(main_head(&env).await, left);
        assert_eq!(head(&env).await, right);
        assert_eq!(files(&env).await[Path::new("README")], b"right\n");
    });
}

#[test]
fn a_stack_squashed_lands_as_one_changeset_with_the_message_given() {
    in_sim(|env: SimEnv| async move {
        let one = repository(&env).await;
        ok(&env, &["ws", "new", "topic", "--from", &one]).await;
        ok(&env, &["switch", "topic"]).await;
        for n in 0..3 {
            write(&env, Path::new(&format!("/w/f{n}")), b"x\n").await;
            ok(&env, &["commit", "-m", &format!("step {n}")]).await;
        }
        let landed = doc(&ok(
            &env,
            &["land", "--squash", "-m", "Topic", "-m", "In one.", "--json"],
        )
        .await);
        assert_eq!(landed["squashed"], true, "{landed}");
        assert_eq!(landed["landed"].as_array().unwrap().len(), 3, "{landed}");
        let shown = doc(&ok(&env, &["show", "--json"]).await);
        assert_eq!(shown["changeset"]["message"], "Topic\n\nIn one.", "{shown}");
        assert_eq!(shown["changeset"]["parents"][0], one.as_str(), "{shown}");
        assert_eq!(files(&env).await.len(), 4);
        // A message without --squash is a mistake of the line.
        failed(
            &ran(&env, &["land", "-m", "x", "--json"]).await,
            "usage",
            Exit::Error,
        );
    });
}

#[test]
fn a_land_is_refused_over_changes_and_onto_a_ref_that_is_not_there() {
    in_sim(|env: SimEnv| async move {
        let one = repository(&env).await;
        ok(&env, &["ws", "new", "topic", "--from", &one]).await;
        ok(&env, &["switch", "topic"]).await;
        write(&env, Path::new("/w/a"), b"a\n").await;
        ok(&env, &["commit", "-m", "a"]).await;
        write(&env, Path::new("/w/a"), b"not committed\n").await;
        let refused = failed(
            &ran(&env, &["land", "--json"]).await,
            "uncommitted-changes",
            Exit::Error,
        );
        assert_eq!(refused["details"]["paths"], serde_json::json!(["a"]));
        write(&env, Path::new("/w/a"), b"a\n").await;
        let refused = failed(
            &ran(&env, &["land", "--onto", "nowhere", "--json"]).await,
            "no-such-reference",
            Exit::Error,
        );
        assert_eq!(refused["details"]["name"], "nowhere", "{refused}");
        assert_eq!(main_head(&env).await, one);
    });
}
