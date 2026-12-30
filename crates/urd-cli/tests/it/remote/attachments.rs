//! Attachments on a server: each set by the user of its token, whatever name the person
//! configured; those of a workspace written by its owner or an admin, those of a change by
//! any writer, those of the repository by an admin; listed by `urd attachments` and
//! `urd show` for any reader; redacted by an admin alone, its bytes then read by no one.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;

use serde_json::{Value, json};
use urd_auth::{Op, Token};
use urd_cli::Exit;
use urd_env::Env;

use super::common::{ok, on_loopback, person, urd, urd_in};
use super::server::token_of;
use crate::support::{mkdir, write};

/// A person's variables.
type Vars = BTreeMap<String, OsString>;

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

/// The document `json`.
fn doc(json: &str) -> Value {
    serde_json::from_str(json).unwrap_or_else(|error| panic!("{error}: {json}"))
}

/// The variables of `user`, whose configuration is under `root`, with a token of the server
/// that allows `op` kept for `url`.
async fn logged_in<E: Env>(
    env: &E,
    root: &Path,
    dir: &Path,
    url: &str,
    user: &str,
    op: Op,
) -> Vars {
    let vars = person(&root.join(user), false);
    let token = token_of(env, dir, user, op).await;
    login(env, root, &vars, url, &token).await;
    vars
}

/// The code of the failure of `args`, run by `vars` in `cwd`, which must fail.
async fn refused<E: Env>(env: &E, cwd: &Path, vars: &Vars, args: &[&str]) -> Value {
    let ran = urd(env, cwd, vars, args).await;
    assert_ne!(ran.exit, Exit::Ok, "{ran:?}");
    serde_json::from_str(&ran.out).unwrap_or_else(|error| panic!("{error}: {ran:?}"))
}

#[test]
fn attachments_on_a_server_are_the_token_users_written_per_subject_and_redacted_by_an_admin() {
    on_loopback(|env, root, server| async move {
        let url = server.url();
        mkdir(&env, &root).await;
        let ada = logged_in(&env, &root, &server.dir, &url, "ada", Op::Write).await;
        let bob = logged_in(&env, &root, &server.dir, &url, "bob", Op::Write).await;
        let reader = logged_in(&env, &root, &server.dir, &url, "eve", Op::Read).await;
        let grace = logged_in(&env, &root, &server.dir, &url, "grace", Op::Admin).await;
        let p = root.join("p");
        mkdir(&env, &p).await;
        ok(&env, &p, &ada, &["init"]).await;
        write(&env, &p.join("src").join("lib.rs"), b"pub fn one() {}\n").await;
        ok(&env, &p, &ada, &["commit", "-m", "one"]).await;
        ok(&env, &p, &ada, &["remote", "add", "origin", &url]).await;
        ok(&env, &p, &ada, &["publish"]).await;
        let files = root.join("files");
        write(&env, &files.join("plan.md"), b"# plan\n").await;
        write(&env, &files.join("session.txt"), b"token=hunter2\n").await;
        let plan = files.join("plan.md");
        let plan = plan.to_str().unwrap();
        let session = files.join("session.txt");
        let session = session.to_str().unwrap();

        // Ada's plan, on the workspace of Ada's working copy: Ada's, by the token's user.
        let set = doc(&ok(&env, &p, &ada, &["attach", plan, "--json"]).await);
        assert_eq!(set["attachment"]["by"], "ada", "{set}");
        assert_eq!(
            set["attachment"]["subject"],
            json!({ "workspace": "ada-p" }),
            "{set}"
        );
        // Bob writes no attachment of Ada's workspace, nor of the repository.
        let failure = refused(
            &env,
            &p,
            &bob,
            &["attach", plan, "--workspace", "ada-p", "--json"],
        )
        .await;
        assert_eq!(failure["code"], "denied", "{failure}");
        let failure = refused(&env, &p, &bob, &["attach", plan, "--repo", "--json"]).await;
        assert_eq!(failure["code"], "denied", "{failure}");
        // Bob writes those of a change; a reader writes none.
        let change = [
            "attach", session, "--kind", "context", "--change", "@", "--json",
        ];
        let session_set = doc(&ok(&env, &p, &bob, &change).await);
        assert_eq!(session_set["attachment"]["by"], "bob", "{session_set}");
        let failure = refused(&env, &p, &reader, &change).await;
        assert_eq!(failure["code"], "denied", "{failure}");
        // An admin writes the repository's.
        let rules = ["attach", plan, "--kind", "rules", "--repo", "--json"];
        let rules = doc(&ok(&env, &p, &grace, &rules).await);
        assert_eq!(rules["attachment"]["by"], "grace", "{rules}");

        // Any reader lists them, and `urd show` too.
        let listed = ["attachments", "--change", "@", "--json"];
        let listed = doc(&ok(&env, &p, &reader, &listed).await);
        assert_eq!(
            listed["attachments"],
            json!([session_set["attachment"].clone()])
        );
        let shown = doc(&ok(&env, &p, &reader, &["show", "--json"]).await);
        assert_eq!(shown["attachments"], listed["attachments"]);
        let text = ok(&env, &p, &reader, &["show"]).await;
        assert!(text.contains("attachments of the change"), "{text}");
        let back = ["attach", "--show", "session.txt", "--change", "@"];
        assert_eq!(ok(&env, &p, &reader, &back).await, "token=hunter2\n");

        // Redacted by an admin alone; then no one reads the bytes.
        let redact = [
            "attach",
            "--redact",
            "session.txt",
            "--change",
            "@",
            "--reason",
            "a token",
            "--json",
        ];
        let failure = refused(&env, &p, &bob, &redact).await;
        assert_eq!(failure["code"], "denied", "{failure}");
        let redacted = doc(&ok(&env, &p, &grace, &redact).await);
        assert_eq!(
            redacted["redaction"]["contents"][0]["fate"], "deleted",
            "{redacted}"
        );
        let back = ["attach", "--show", "session.txt", "--change", "@", "--json"];
        let failure = refused(&env, &p, &reader, &back).await;
        assert_eq!(
            failure["details"]["reason"], "no-such-attachment",
            "{failure}"
        );
        let listed = ["attachments", "--change", "@", "--json"];
        let listed = doc(&ok(&env, &p, &reader, &listed).await);
        assert_eq!(listed["attachments"], json!([]));
        server.stop().await;
    });
}

#[test]
fn the_history_of_an_attachment_on_a_server_is_read_by_any_reader_and_its_log_too() {
    on_loopback(|env, root, server| async move {
        let url = server.url();
        mkdir(&env, &root).await;
        let ada = logged_in(&env, &root, &server.dir, &url, "ada", Op::Write).await;
        let reader = logged_in(&env, &root, &server.dir, &url, "eve", Op::Read).await;
        let grace = logged_in(&env, &root, &server.dir, &url, "grace", Op::Admin).await;
        let p = root.join("p");
        mkdir(&env, &p).await;
        ok(&env, &p, &ada, &["init"]).await;
        write(&env, &p.join("src").join("lib.rs"), b"pub fn one() {}\n").await;
        ok(&env, &p, &ada, &["commit", "-m", "one"]).await;
        ok(&env, &p, &ada, &["remote", "add", "origin", &url]).await;
        ok(&env, &p, &ada, &["publish"]).await;
        let plan = root.join("files").join("plan.md");
        write(&env, &plan, b"# plan\n").await;
        let path = plan.to_str().unwrap();
        let attach = ["attach", path, "--change", "@", "--json"];
        let first = doc(&ok(&env, &p, &ada, &attach).await);
        write(&env, &plan, b"# plan\n\n1. more\n").await;
        let second = doc(&ok(&env, &p, &ada, &attach).await);
        let v1 = first["attachment"]["version"].as_u64().unwrap();
        let v2 = second["attachment"]["version"].as_u64().unwrap();

        // Any reader lists its versions and reads an old one back.
        let history = ["attach", "--history", "plan.md", "--change", "@", "--json"];
        let history = doc(&ok(&env, &p, &reader, &history).await);
        let numbers: Vec<u64> = history["versions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["version"].as_u64().unwrap())
            .collect();
        assert_eq!(numbers, [v2, v1], "{history}");
        assert_eq!(history["versions"][1]["by"], "ada", "{history}");
        let old = v1.to_string();
        let back = ["attach", "--show", "plan.md", "--at", &old, "--change", "@"];
        assert_eq!(ok(&env, &p, &reader, &back).await, "# plan\n");

        // Redacted by an admin: listed still, read back no more.
        let redact = [
            "attach", "--redact", "plan.md", "--change", "@", "--reason", "wrong", "--json",
        ];
        ok(&env, &p, &grace, &redact).await;
        let mut back = back.to_vec();
        back.push("--json");
        let failure = refused(&env, &p, &reader, &back).await;
        assert_eq!(failure["details"]["reason"], "redacted", "{failure}");
        let history = ["attach", "--history", "plan.md", "--change", "@"];
        let said = ok(&env, &p, &reader, &history).await;
        assert!(said.contains("redacted by grace: wrong"), "{said}");

        // The log, for any reader, names the version of each write.
        let log = doc(&ok(&env, &p, &reader, &["attachments", "--log", "--json"]).await);
        let entries = log["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 3, "{log}");
        assert_eq!(entries[0]["attachments"][0]["version"], v1, "{log}");
        assert_eq!(entries[2]["action"], "redacted", "{log}");
        server.stop().await;
    });
}
