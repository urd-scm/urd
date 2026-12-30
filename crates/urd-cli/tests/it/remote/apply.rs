//! Changesets a server makes: `urd revert` and `urd graft` in a materialized clone, the
//! server reading the trees and the files following; `urd commit-files` without a working
//! copy, by the repository's URL, and in the clone on the workspace it follows; a clone
//! whose workspace another moved meanwhile told to sync.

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

/// The head of the working copy at `top`, whole.
async fn head<E: Env>(env: &E, top: &Path, vars: &Vars) -> String {
    let shown = doc(&ok(env, top, vars, &["show", "--json"]).await);
    shown["changeset"]["id"].as_str().unwrap().to_owned()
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
    head(env, top, vars).await
}

#[test]
#[allow(clippy::too_many_lines, reason = "one story, told in order")]
fn a_server_makes_reverts_grafts_and_commits_of_files() {
    on_loopback(|env, root, server| async move {
        let vars = person(&root.join("home"), false);
        let url = server.url();
        let (p, a) = (root.join("p"), root.join("a"));
        mkdir(&env, &root).await;
        login(&env, &root, &vars, &url, &server.write).await;
        mkdir(&env, &p).await;
        ok(&env, &p, &vars, &["init"]).await;
        commit(&env, &p, &vars, &[("README", "hello\n")], "one").await;
        ok(&env, &p, &vars, &["remote", "add", "origin", &url]).await;
        ok(&env, &p, &vars, &["publish"]).await;
        ok(&env, &root, &vars, &["clone", "--materialized", &url, "a"]).await;

        // A revert in the clone: the server merges, the files follow.
        let two = commit(&env, &a, &vars, &[("README", "hello\nmore\n")], "two").await;
        commit(&env, &a, &vars, &[("src/lib.rs", "fn a() {}\n")], "three").await;
        let reverted = doc(&ok(&env, &a, &vars, &["revert", &two, "--json"]).await);
        assert_eq!(reverted["workspace"], "ada-a", "{reverted}");
        assert_eq!(reverted["reverted"], two.as_str(), "{reverted}");
        assert_eq!(
            files(&env, &a).await.get(Path::new("README")),
            Some(&b"hello\n".to_vec())
        );
        assert_eq!(ok(&env, &a, &vars, &["status"]).await, "no changes\n");
        let shown = doc(&ok(&env, &a, &vars, &["ws", "show", "--json"]).await);
        assert_eq!(shown["head"], reverted["changeset"], "{shown}");

        // Files committed without a working copy, on a workspace made at `main`.
        write(&env, &root.join("in").join("x"), b"from a bot\n").await;
        let committed = doc(&ok(
            &env,
            &root,
            &vars,
            &[
                "commit-files",
                "--url",
                &url,
                "--workspace",
                "ada-bot",
                "--put",
                "x=in/x",
                "-m",
                "by a bot",
                "--json",
            ],
        )
        .await);
        assert_eq!(committed["workspace"], "ada-bot", "{committed}");
        assert_eq!(committed["moved"], false, "{committed}");
        let main = doc(&ok(&env, &a, &vars, &["show", "main", "--json"]).await);
        assert_eq!(committed["parent"], main["changeset"]["id"], "{committed}");

        // Grafted onto the clone's workspace, author and message kept.
        let bot = committed["changeset"].as_str().unwrap().to_owned();
        let grafted = doc(&ok(&env, &a, &vars, &["graft", &bot, "--json"]).await);
        assert_eq!(grafted["grafted"], bot.as_str(), "{grafted}");
        assert_eq!(
            files(&env, &a).await.get(Path::new("x")),
            Some(&b"from a bot\n".to_vec())
        );
        let made = doc(&ok(&env, &a, &vars, &["show", "--json"]).await);
        assert_eq!(made["changeset"]["message"], "by a bot", "{made}");
        assert_eq!(made["changeset"]["committer"]["name"], "urd", "{made}");

        // On the workspace the clone follows, from the clone: the files follow, and the
        // clone commits on after it.
        write(&env, &root.join("in").join("y"), b"y\n").await;
        let in_clone = doc(&ok(
            &env,
            &a,
            &vars,
            &["commit-files", "--put", "y=../in/y", "-m", "y", "--json"],
        )
        .await);
        assert_eq!(in_clone["moved"], true, "{in_clone}");
        assert_eq!(
            files(&env, &a).await.get(Path::new("y")),
            Some(&b"y\n".to_vec())
        );
        let four = commit(&env, &a, &vars, &[("README", "hello\nfour\n")], "four").await;

        // Moved by another meanwhile: told to sync, and the revert after the sync goes.
        ok(
            &env,
            &root,
            &vars,
            &[
                "commit-files",
                "--url",
                &url,
                "--workspace",
                "ada-a",
                "--delete",
                "x",
                "-m",
                "meanwhile",
            ],
        )
        .await;
        let lost = urd(&env, &a, &vars, &["revert", &four, "--json"]).await;
        assert_eq!(lost.exit, Exit::Conflict, "{lost:?}");
        let lost = doc(&lost.out);
        assert_eq!(lost["code"], "workspace-moved", "{lost}");
        assert!(
            lost["hint"].as_str().unwrap().contains("urd sync"),
            "{lost}"
        );
        ok(&env, &a, &vars, &["sync"]).await;
        ok(&env, &a, &vars, &["revert", &four]).await;
        let at = files(&env, &a).await;
        assert_eq!(at.get(Path::new("README")), Some(&b"hello\n".to_vec()));
        assert_eq!(at.get(Path::new("x")), None);
        server.stop().await;
    });
}
