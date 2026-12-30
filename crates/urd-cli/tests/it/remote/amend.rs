//! New versions of changesets a server makes: `urd commit --amend` of the head and `--into`
//! a changeset lower in the stack of a materialized clone, the server rebasing those above
//! and the clone's checkout following; refused for a changeset of `main`, and told to sync
//! where another moved the workspace meanwhile; the versions of the change listed by the
//! server.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;

use serde_json::Value;
use urd_auth::Token;
use urd_cli::Exit;
use urd_env::Env;

use super::common::{files, ok, on_loopback, person, urd, urd_in};
use crate::support::{mkdir, write};

/// A person's variables.
type Vars = BTreeMap<String, OsString>;

/// The document `json`.
fn doc(json: &str) -> Value {
    serde_json::from_str(json).unwrap_or_else(|error| panic!("{error}: {json}"))
}

/// Keeps `token` for the server of `url`, in the configuration `vars` names.
async fn login<E: Env>(env: &E, cwd: &Path, vars: &Vars, url: &str, token: &Token) {
    let ran = urd_in(
        env,
        cwd,
        vars,
        &["login", url, "--token"],
        token.as_str().as_bytes(),
    )
    .await;
    assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
}

/// The changeset `revision` of the working copy at `top`, as `urd show --json` gives it.
async fn shown<E: Env>(env: &E, top: &Path, vars: &Vars, revision: &str) -> Value {
    doc(&ok(env, top, vars, &["show", revision, "--json"]).await)["changeset"].clone()
}

/// Commits `files`, written over the working copy at `top`, as `message`, and gives the
/// head.
async fn commit<E: Env>(
    env: &E,
    top: &Path,
    vars: &Vars,
    files: &[(&str, &str)],
    message: &str,
) -> String {
    for (path, bytes) in files {
        write(env, &top.join(path), bytes.as_bytes()).await;
    }
    ok(env, top, vars, &["commit", "-m", message]).await;
    let head = shown(env, top, vars, "@").await;
    head["id"].as_str().unwrap().to_owned()
}

#[test]
fn a_server_amends_the_head_and_lower_in_the_stack_of_a_clone() {
    on_loopback(|env, root, server| async move {
        let vars = person(&root.join("home"), false);
        let url = server.url();
        let (p, a) = (root.join("p"), root.join("a"));
        mkdir(&env, &root).await;
        login(&env, &root, &vars, &url, &server.write).await;
        mkdir(&env, &p).await;
        ok(&env, &p, &vars, &["init"]).await;
        let base = commit(&env, &p, &vars, &[("README", "hello\n")], "base").await;
        ok(&env, &p, &vars, &["remote", "add", "origin", &url]).await;
        ok(&env, &p, &vars, &["publish"]).await;
        ok(&env, &root, &vars, &["clone", "--materialized", &url, "a"]).await;

        // The head, amended on the server: the clone's checkout follows.
        let one = commit(&env, &a, &vars, &[("x", "x\n")], "one").await;
        let two = commit(&env, &a, &vars, &[("y", "y\n")], "two").await;
        write(&env, &a.join("y"), b"y two\n").await;
        let amended = doc(&ok(&env, &a, &vars, &["commit", "--amend", "--json"]).await);
        assert_eq!(amended["workspace"], "ada-a", "{amended}");
        assert_eq!(amended["old"], two.as_str(), "{amended}");
        assert_eq!(ok(&env, &a, &vars, &["status"]).await, "no changes\n");
        let ws = doc(&ok(&env, &a, &vars, &["ws", "show", "--json"]).await);
        assert_eq!(ws["head"], amended["new"], "{ws}");

        // Lower: the server rebases the head onto the new version.
        write(&env, &a.join("x"), b"x two\n").await;
        let line = [
            "commit",
            "--amend",
            "--into",
            &one,
            "-m",
            "one, better",
            "--json",
        ];
        let lower = doc(&ok(&env, &a, &vars, &line).await);
        assert_eq!(lower["old"], one.as_str(), "{lower}");
        let rebased = lower["rebased"].as_array().unwrap();
        assert_eq!(rebased.len(), 1, "{lower}");
        assert_eq!(rebased[0]["old"], amended["new"], "{lower}");
        assert_eq!(ok(&env, &a, &vars, &["status"]).await, "no changes\n");
        let ws = doc(&ok(&env, &a, &vars, &["ws", "show", "--json"]).await);
        assert_eq!(ws["head"], lower["head"], "{ws}");
        let below = shown(&env, &a, &vars, "@~1").await;
        assert_eq!(below["message"], "one, better", "{below}");
        assert_eq!(below["id"], lower["new"], "{below}");
        assert_eq!(
            files(&env, &a).await.get(Path::new("x")),
            Some(&b"x two\n".to_vec())
        );
        // The clone commits on after it.
        commit(&env, &a, &vars, &[("z", "z\n")], "three").await;

        // The versions the server keeps.
        let line = ["show", "@~2", "--versions", "--json"];
        let listed = doc(&ok(&env, &a, &vars, &line).await);
        let causes: Vec<&str> = listed["versions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|version| version["cause"].as_str().unwrap())
            .collect();
        assert_eq!(causes, ["commit", "amend"], "{listed}");
        assert_eq!(listed["versions"][1]["by"], "ada", "{listed}");

        // `main`'s changesets are not amended.
        let line = ["commit", "--amend", "-m", "no", "--into", &base, "--json"];
        let refused = urd(&env, &a, &vars, &line).await;
        assert_eq!(refused.exit, Exit::Error, "{refused:?}");
        assert_eq!(doc(&refused.out)["code"], "not-in-stack", "{refused:?}");

        // Moved by another meanwhile: told to sync, and the amend after the sync goes.
        let line = [
            "commit-files",
            "--url",
            &url,
            "--workspace",
            "ada-a",
            "--delete",
            "z",
            "-m",
            "meanwhile",
        ];
        ok(&env, &root, &vars, &line).await;
        let lost = urd(
            &env,
            &a,
            &vars,
            &["commit", "--amend", "-m", "late", "--json"],
        )
        .await;
        assert_eq!(lost.exit, Exit::Conflict, "{lost:?}");
        let lost = doc(&lost.out);
        assert_eq!(lost["code"], "workspace-moved", "{lost}");
        ok(&env, &a, &vars, &["sync"]).await;
        ok(&env, &a, &vars, &["commit", "--amend", "-m", "late"]).await;
        assert_eq!(shown(&env, &a, &vars, "@").await["message"], "late");
        server.stop().await;
    });
}
