//! Repositories inside others: `init` makes one anywhere, the outer status reports it as a
//! problem until an ignore line leaves it out, the outer commit refuses it meanwhile, and
//! each repository's commands work in it.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

mod support;

use std::path::Path;

use support::{Ran, identity, in_sim, mkdir, no_vars, shown, urd, write};
use urd_cli::Exit;

/// The document of a status of no change, whose head is unknown here, and whose problems
/// are `problems`, as JSON.
fn problems_of(ran: &Ran) -> serde_json::Value {
    assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
    let document: serde_json::Value = serde_json::from_str(&ran.out).unwrap();
    document["problems"].clone()
}

/// The paths of the changes of a status's document.
fn changed(ran: &Ran) -> Vec<String> {
    let document: serde_json::Value = serde_json::from_str(&ran.out).unwrap();
    document["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|change| change["path"].as_str().unwrap().to_owned())
        .collect()
}

const NESTED: &str = "a repository of its own, which is not looked into: an ignore line leaves it \
                      out";

#[test]
fn a_repository_inside_another_is_the_outer_s_problem_until_it_is_ignored() {
    in_sim(|env| async move {
        let (w, inner) = (Path::new("/w"), Path::new("/w/inner"));
        mkdir(&env, w).await;
        assert_eq!(urd(&env, w, &no_vars(), &["init"]).await.exit, Exit::Ok);
        write(&env, &w.join("a"), b"a").await;
        let ran = urd(&env, w, &identity(), &["commit", "-m", "outer"]).await;
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");

        // Made from the outer working copy, inside it.
        let ran = urd(&env, w, &no_vars(), &["init", "inner"]).await;
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
        write(&env, &inner.join("x"), b"x").await;
        write(&env, &inner.join("d").join("y"), b"y").await;

        // The outer status: a problem, and nothing of what is inside.
        let ran = urd(&env, w, &no_vars(), &["status", "--json"]).await;
        assert_eq!(
            problems_of(&ran),
            serde_json::json!([
                {"path": "inner", "exact": true, "problem": "nested-repository"}
            ])
        );
        assert_eq!(changed(&ran), Vec::<String>::new());
        let ran = urd(&env, w, &no_vars(), &["status"]).await;
        assert_eq!(ran.out, format!("!  inner: {NESTED}\n"));
        // From inside the inner working copy, the paths are from there.
        let ran = urd(&env, &inner.join("d"), &no_vars(), &["-R", "/w", "status"]).await;
        assert_eq!(ran.out, format!("!  {}: {NESTED}\n", shown(&[".."])));

        // The outer commit refuses it.
        let ran = urd(&env, w, &identity(), &["commit", "-m", "no", "--json"]).await;
        assert_eq!(ran.exit, Exit::Error, "{ran:?}");
        let document: serde_json::Value = serde_json::from_str(&ran.out).unwrap();
        assert_eq!(document["code"], "problems");
        assert_eq!(
            document["details"]["problems"],
            serde_json::json!([
                {"path": "inner", "exact": true, "problem": "nested-repository"}
            ])
        );

        // The inner repository's commands find it, and see only its own files.
        let ran = urd(&env, inner, &no_vars(), &["status", "--json"]).await;
        assert_eq!(changed(&ran), ["d/y", "x"]);
        assert_eq!(problems_of(&ran), serde_json::json!([]));
        let ran = urd(&env, inner, &identity(), &["commit", "-m", "inner"]).await;
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
        let ran = urd(&env, &inner.join("d"), &no_vars(), &["log", "--json"]).await;
        let log: serde_json::Value = serde_json::from_str(&ran.out).unwrap();
        assert_eq!(log["changesets"].as_array().unwrap().len(), 1, "{ran:?}");

        // Left out by an ignore line, it is nothing; the outer commit goes on.
        write(&env, &w.join(".urdignore"), b"inner/\n").await;
        let ran = urd(&env, w, &no_vars(), &["status", "--json"]).await;
        assert_eq!(problems_of(&ran), serde_json::json!([]));
        assert_eq!(changed(&ran), [".urdignore"]);
        let ran = urd(&env, w, &identity(), &["commit", "-m", "ignore it"]).await;
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
    });
}

#[test]
fn with_git_s_rules_a_git_checkout_inside_is_a_repository_too() {
    in_sim(|env| async move {
        let w = Path::new("/w");
        mkdir(&env, &w.join(".git")).await;
        assert_eq!(urd(&env, w, &no_vars(), &["init"]).await.exit, Exit::Ok);
        write(&env, &w.join("clone").join(".git").join("HEAD"), b"ref").await;
        write(&env, &w.join("clone").join("a"), b"a").await;
        write(&env, &w.join("worktree").join(".git"), b"gitdir: /x\n").await;
        write(&env, &w.join("worktree").join("a"), b"a").await;
        let ran = urd(&env, w, &no_vars(), &["status", "--json"]).await;
        assert_eq!(
            problems_of(&ran),
            serde_json::json!([
                {"path": "clone", "exact": true, "problem": "nested-repository"},
                {"path": "worktree", "exact": true, "problem": "nested-repository"}
            ])
        );
        // The outer's own `.git` is left out.
        assert_eq!(changed(&ran), Vec::<String>::new());
        write(&env, &w.join(".gitignore"), b"/clone/\n/worktree\n").await;
        let ran = urd(&env, w, &no_vars(), &["status", "--json"]).await;
        assert_eq!(problems_of(&ran), serde_json::json!([]));
        assert_eq!(changed(&ran), [".gitignore"]);
    });
}
