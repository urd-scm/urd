//! Repositories inside others: `init` makes one anywhere, the outer status reports it as a
//! problem until an ignore line leaves it out, the outer commit refuses it meanwhile, and
//! each repository's commands work in it; in a virtual working copy inside another, which
//! is not mounted, they refuse, and leave the outer alone.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use support::{Ran, identity, in_sim, mkdir, no_vars, shown, snapshot, urd, write};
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

/// What the daemon whose folder is `/node` leaves in the folder of the working copy
/// `0123456789abcdef`, under its mount.
const MARKER: &str =
    r#"{"schema":"urd.unmounted.v1","workspace":"0123456789abcdef","node":"/node"}"#;

#[test]
fn in_a_virtual_working_copy_inside_another_that_is_not_mounted_commands_refuse() {
    in_sim(|env| async move {
        let (w, v) = (Path::new("/w"), Path::new("/w/v"));
        mkdir(&env, w).await;
        assert_eq!(urd(&env, w, &no_vars(), &["init"]).await.exit, Exit::Ok);
        write(&env, &w.join("a"), b"a").await;
        write(&env, &v.join(".urd").join("unmounted"), MARKER.as_bytes()).await;
        mkdir(&env, &v.join("made-meanwhile")).await;
        let mut vars = identity();
        vars.insert("URD_NODE_DIR".to_owned(), OsString::from("/node"));
        let before = snapshot(&env, w).await;

        // From its top and below, each command that needs the working copy refuses.
        let lines: [&[&str]; 5] = [
            &["status", "--json"],
            &["diff", "--json"],
            &["log", "--json"],
            &["ls", "--json"],
            &["commit", "-m", "not here", "--json"],
        ];
        for cwd in [v.to_path_buf(), v.join("made-meanwhile")] {
            for line in lines {
                let ran = urd(&env, &cwd, &vars, line).await;
                assert_eq!(ran.exit, Exit::Error, "{line:?}: {ran:?}");
                let failure: serde_json::Value = serde_json::from_str(&ran.out).unwrap();
                assert_eq!(failure["schema"], "urd.error.v1", "{ran:?}");
                assert_eq!(failure["code"], "not-mounted", "{ran:?}");
                assert_eq!(
                    failure["details"],
                    serde_json::json!({"top": "/w/v", "dir": "/node", "error": null}),
                    "{ran:?}"
                );
            }
        }
        // A person is told what it is, and how to bring it back.
        let ran = urd(&env, v, &vars, &["status"]).await;
        assert_eq!(ran.exit, Exit::Error, "{ran:?}");
        assert_eq!(ran.out, "");
        assert!(
            ran.err.contains("/w/v is a virtual working copy"),
            "{ran:?}"
        );
        assert!(ran.err.contains("not mounted"), "{ran:?}");
        assert!(ran.err.contains("`urd node`"), "{ran:?}");
        // The outer is as it was.
        assert_eq!(snapshot(&env, w).await, before);

        // The commands of the daemon work there; `urd unmount` asks the daemon that the
        // marker names.
        let ran = urd(&env, v, &vars, &["node", "status", "--json"]).await;
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
        let ran = urd(&env, v, &vars, &["unmount", "--json"]).await;
        assert_eq!(ran.exit, Exit::Error, "{ran:?}");
        let failure: serde_json::Value = serde_json::from_str(&ran.out).unwrap();
        assert_eq!(failure["code"], "no-daemon", "{ran:?}");
        assert_eq!(failure["details"]["dir"], "/node", "{ran:?}");

        // A marker that is not one a daemon writes is refused, as unreadable.
        let other = br#"{"schema":"urd.other.v1","workspace":"x","node":"/node"}"#;
        write(&env, &v.join(".urd").join("unmounted"), other).await;
        let ran = urd(&env, v, &vars, &["status", "--json"]).await;
        let failure: serde_json::Value = serde_json::from_str(&ran.out).unwrap();
        assert_eq!(failure["code"], "io", "{ran:?}");
    });
}

#[test]
fn init_in_a_virtual_working_copy_that_is_not_mounted_refuses_and_makes_nothing() {
    in_sim(|env| async move {
        let (w, v) = (Path::new("/w"), Path::new("/w/v"));
        mkdir(&env, w).await;
        write(&env, &v.join(".urd").join("unmounted"), MARKER.as_bytes()).await;
        mkdir(&env, &v.join("made-meanwhile")).await;
        let mut vars = identity();
        vars.insert("URD_NODE_DIR".to_owned(), OsString::from("/node"));
        let before = snapshot(&env, w).await;
        // As `init` names a top: in the system's own form.
        let top = v.components().collect::<PathBuf>().display().to_string();

        // At its top and below, from it or named from above: no repository is made under
        // its mount, beside the marker, or in a folder of it.
        let inits: [(&Path, &[&str]); 5] = [
            (v, &["init", "--json"]),
            (&v.join("made-meanwhile"), &["init", "--json"]),
            (w, &["init", "v", "--json"]),
            (w, &["init", "v/made-meanwhile/deeper", "--json"]),
            (Path::new("/"), &["init", "/w/v", "--json"]),
        ];
        for (cwd, line) in inits {
            let ran = urd(&env, cwd, &vars, line).await;
            assert_eq!(ran.exit, Exit::Error, "{line:?}: {ran:?}");
            let failure: serde_json::Value = serde_json::from_str(&ran.out).unwrap();
            assert_eq!(failure["code"], "not-mounted", "{line:?}: {ran:?}");
            assert_eq!(
                failure["details"],
                serde_json::json!({"top": top, "dir": "/node", "error": null}),
                "{line:?}: {ran:?}"
            );
        }
        assert_eq!(snapshot(&env, w).await, before);
        let ran = urd(&env, v, &vars, &["init"]).await;
        assert_eq!(ran.exit, Exit::Error, "{ran:?}");
        assert!(ran.err.contains("not mounted"), "{ran:?}");
        assert!(ran.err.contains("`urd node`"), "{ran:?}");

        // Around it, and beside it, a repository is made as anywhere.
        assert_eq!(urd(&env, w, &vars, &["init"]).await.exit, Exit::Ok);
        let beside = Path::new("/w/beside");
        mkdir(&env, beside).await;
        assert_eq!(urd(&env, beside, &vars, &["init"]).await.exit, Exit::Ok);
        let ran = urd(&env, v, &vars, &["init", "--json"]).await;
        let failure: serde_json::Value = serde_json::from_str(&ran.out).unwrap();
        assert_eq!(failure["code"], "not-mounted", "{ran:?}");
    });
}
