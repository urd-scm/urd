//! Conflicts a workspace holds, in a materialized working copy: a file both sides changed
//! written with its sides between markers, a binary one as its sides beside it; listed apart
//! by `urd status`, and refused by `urd commit` until resolved.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;

use serde_json::Value;
use urd_auth::Token;
use urd_cli::Exit;
use urd_engine::{RefName, RepoApi, SyncOnto, SyncRequest, WorkspaceName};
use urd_env::Env;

use super::common::{files, ok, on_loopback, person, urd, urd_in};
use super::server::Running;
use crate::support::{mkdir, remove, write};

/// A person's variables.
type Vars = BTreeMap<String, OsString>;

/// The lines both sides start from.
const BASE: &[u8] = b"1\n2\n3\n4\n5\n";

/// The document `json`.
fn doc(json: &str) -> Value {
    serde_json::from_str(json).unwrap_or_else(|error| panic!("{error}: {json}"))
}

/// Keeps `token` for the server of `url`, in the configuration `vars` names.
async fn login<E: Env>(env: &E, cwd: &Path, vars: &Vars, url: &str, token: &Token) {
    let ran = urd_in(env, cwd, vars, &["login", url], token.as_str().as_bytes()).await;
    assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
}

/// Two clones `a` and `b` of a repository whose `main` holds `notes.txt` ([`BASE`]) and a
/// binary file: `a` changed both and landed, `b` changed both too and committed in its
/// workspace, `ada-b`, which the server then synced onto `main`, holding both files as
/// conflicts; `b` synced to it.
async fn conflicted<E: Env>(env: &E, root: &Path, vars: &Vars, server: &Running) {
    let url = server.url();
    mkdir(env, root).await;
    login(env, root, vars, &url, &server.write).await;
    let p = root.join("p");
    mkdir(env, &p).await;
    ok(env, &p, vars, &["init"]).await;
    write(env, &p.join("notes.txt"), BASE).await;
    write(env, &p.join("data.bin"), b"\0base").await;
    ok(env, &p, vars, &["commit", "-m", "one"]).await;
    ok(env, &p, vars, &["remote", "add", "origin", &url]).await;
    ok(env, &p, vars, &["publish"]).await;
    let (a, b) = (root.join("a"), root.join("b"));
    ok(env, root, vars, &["clone", "--materialized", &url, "a"]).await;
    ok(env, root, vars, &["clone", "--materialized", &url, "b"]).await;
    write(env, &a.join("notes.txt"), b"ONE\n2\n3\n4\n5\n").await;
    write(env, &a.join("data.bin"), b"\0theirs").await;
    ok(env, &a, vars, &["commit", "-m", "theirs"]).await;
    ok(env, &a, vars, &["land"]).await;
    write(env, &b.join("notes.txt"), b"uno\n2\n3\n4\n5\n").await;
    write(env, &b.join("data.bin"), b"\0ours").await;
    ok(env, &b, vars, &["commit", "-m", "ours"]).await;

    let client = server.client();
    let workspace = WorkspaceName::new("ada-b").unwrap();
    let version = client.workspace(&workspace).await.unwrap().unwrap().version;
    let synced = client
        .sync(SyncRequest {
            workspace,
            expected: version,
            onto: SyncOnto::Ref(RefName::new("main").unwrap()),
            committer: None,
        })
        .await
        .unwrap();
    assert_eq!(synced.conflicts.len(), 2, "{synced:?}");
    ok(env, &b, vars, &["sync"]).await;
}

#[test]
fn a_working_copy_writes_its_conflicts_lists_them_apart_and_commits_none() {
    on_loopback(|env, root, server| async move {
        let vars = person(&root.join("home"), false);
        conflicted(&env, &root, &vars, &server).await;
        let b = root.join("b");

        // Markers for the text, the sides beside it for the binary file.
        let written = files(&env, &b).await;
        assert_eq!(
            written[Path::new("notes.txt")],
            b"<<<<<<< ours\nuno\n||||||| base\n1\n=======\nONE\n>>>>>>> theirs\n2\n3\n4\n5\n"
        );
        assert!(!written.contains_key(Path::new("data.bin")), "{written:?}");
        assert_eq!(written[Path::new("data.bin.~ours")], b"\0ours");
        assert_eq!(written[Path::new("data.bin.~theirs")], b"\0theirs");

        // Listed apart, as written: no change.
        let status = doc(&ok(&env, &b, &vars, &["status", "--json"]).await);
        assert_eq!(status["changes"], serde_json::json!([]), "{status}");
        let conflicts = status["conflicts"].as_array().unwrap();
        let listed: Vec<(&str, &str, &str, &str)> = conflicts
            .iter()
            .map(|entry| {
                (
                    entry["path"].as_str().unwrap(),
                    entry["kind"].as_str().unwrap(),
                    entry["form"].as_str().unwrap(),
                    entry["state"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            listed,
            [
                ("data.bin", "binary", "sides", "unresolved"),
                ("notes.txt", "both-changed", "markers", "unresolved"),
            ]
        );
        let text = ok(&env, &b, &vars, &["status"]).await;
        assert!(
            text.contains("C  notes.txt  (conflict, both-changed"),
            "{text}"
        );
        assert!(text.contains("C  data.bin  (conflict, binary"), "{text}");

        // Settled in the files: resolved, and still not committed.
        write(&env, &b.join("notes.txt"), b"uno ONE\n2\n3\n4\n5\n").await;
        write(&env, &b.join("other.txt"), b"other\n").await;
        let status = doc(&ok(&env, &b, &vars, &["status", "--json"]).await);
        assert_eq!(status["conflicts"][1]["state"], "resolved", "{status}");
        assert_eq!(status["changes"][0]["path"], "other.txt", "{status}");
        assert_eq!(status["changes"].as_array().unwrap().len(), 1, "{status}");
        let ran = urd(&env, &b, &vars, &["commit", "-m", "x", "--json"]).await;
        assert_eq!(ran.exit, Exit::Conflict, "{ran:?}");
        let refused = doc(&ran.out);
        assert_eq!(refused["code"], "conflicted", "{refused}");
        assert_eq!(
            refused["details"]["paths"],
            serde_json::json!(["notes.txt"]),
            "{refused}"
        );
        // A side file removed is a change at its conflict too.
        remove(&env, &b.join("data.bin.~ours")).await;
        let line = ["commit", "-m", "x", "data.bin.~ours", "--json"];
        let ran = urd(&env, &b, &vars, &line).await;
        assert_eq!(ran.exit, Exit::Conflict, "{ran:?}");
        assert_eq!(
            doc(&ran.out)["details"]["paths"],
            serde_json::json!(["data.bin"]),
            "{ran:?}"
        );
        // Another path alone goes through.
        ok(&env, &b, &vars, &["commit", "-m", "other", "other.txt"]).await;
        let status = doc(&ok(&env, &b, &vars, &["status", "--json"]).await);
        assert_eq!(status["conflicts"].as_array().unwrap().len(), 2, "{status}");
        server.stop().await;
    });
}
