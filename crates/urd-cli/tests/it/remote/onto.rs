//! The ref a workspace works toward, on a server: recorded by `urd ws new --from` a ref and
//! by `urd clone`, given by `urd ws new --onto`, changed by `urd ws set-onto` (its owner's,
//! as every write of a workspace); and the ref `urd sync` and `urd land` go onto without
//! `--onto`, each answer saying where it came from.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;

use serde_json::Value;
use urd_auth::{Op, Token};
use urd_cli::Exit;
use urd_engine::{RefName, RefRules, RepoApi as _};
use urd_env::Env;
use urd_types::id::ChangesetId;

use super::common::{files, ok, on_loopback, person, urd, urd_in};
use super::server::{Running, token_of};
use crate::support::{Ran, mkdir, write};

/// A person's variables.
type Vars = BTreeMap<String, OsString>;

/// The document `json`.
fn doc(json: &str) -> Value {
    serde_json::from_str(json).unwrap_or_else(|error| panic!("{error}: {json}"))
}

fn reference(name: &str) -> RefName {
    RefName::new(name).unwrap()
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

/// Checks that `ran` failed as a program reads it, with `code` and `exit`.
fn failed(ran: &Ran, code: &str, exit: Exit) {
    assert_eq!(ran.exit, exit, "{ran:?}");
    assert_eq!(doc(&ran.out)["code"], code, "{ran:?}");
}

/// A repository whose first changeset is `main`'s head and `release`'s, published from
/// `root/p` to `server` by Ada, logged in in `root` with a token that writes; that changeset.
async fn published<E: Env>(env: &E, root: &Path, vars: &Vars, server: &Running) -> ChangesetId {
    let url = server.url();
    mkdir(env, root).await;
    login(env, root, vars, &url, &server.write).await;
    let p = root.join("p");
    mkdir(env, &p).await;
    ok(env, &p, vars, &["init"]).await;
    write(env, &p.join("README"), b"hello\n").await;
    ok(env, &p, vars, &["commit", "-m", "one"]).await;
    ok(env, &p, vars, &["remote", "add", "origin", &url]).await;
    ok(env, &p, vars, &["publish"]).await;
    let client = server.client();
    let one = client
        .reference(&reference("main"))
        .await
        .unwrap()
        .unwrap()
        .head;
    client
        .make_ref(&reference("release"), one, RefRules::default())
        .await
        .unwrap();
    one
}

/// The head of the ref `name` on `server`.
async fn head_of(server: &Running, name: &str) -> ChangesetId {
    server
        .client()
        .reference(&reference(name))
        .await
        .unwrap()
        .unwrap()
        .head
}

#[test]
fn a_workspace_made_from_a_ref_syncs_and_lands_onto_it_unless_told_otherwise() {
    on_loopback(|env, root, server| async move {
        let vars = person(&root.join("home"), false);
        let url = server.url();
        let one = published(&env, &root, &vars, &server).await;
        let (a, b) = (root.join("a"), root.join("b"));
        ok(&env, &root, &vars, &["clone", "--materialized", &url, "a"]).await;
        ok(&env, &root, &vars, &["clone", "--materialized", &url, "b"]).await;

        // A clone's workspace is made for `main`, the ref it starts from.
        let shown = doc(&ok(&env, &a, &vars, &["ws", "show", "--json"]).await);
        assert_eq!(shown["onto"], "main", "{shown}");

        // Made from `release`: the workspace records it.
        let made = doc(&ok(
            &env,
            &a,
            &vars,
            &["ws", "new", "w", "--from", "release", "--json"],
        )
        .await);
        assert_eq!(made["onto"], "release", "{made}");
        assert_eq!(made["head"], one.to_string(), "{made}");
        let text = ok(&env, &a, &vars, &["ws", "show", "w"]).await;
        assert!(text.contains("onto      release\n"), "{text}");
        ok(&env, &a, &vars, &["switch", "w"]).await;
        write(&env, &a.join("work.txt"), b"work\n").await;
        ok(&env, &a, &vars, &["commit", "-m", "work"]).await;
        let synced = doc(&ok(&env, &a, &vars, &["sync", "--json"]).await);
        assert_eq!(synced["toward"], "release", "{synced}");
        assert_eq!(synced["toward_from"], "workspace", "{synced}");
        assert_eq!(synced.get("onto"), None, "{synced}");

        // `--onto main` still wins, for a sync as for a land: a workspace made from
        // `release` in the other working copy, its stack landed onto `main`.
        ok(&env, &b, &vars, &["ws", "new", "v", "--from", "release"]).await;
        ok(&env, &b, &vars, &["switch", "v"]).await;
        write(&env, &b.join("other.txt"), b"other\n").await;
        ok(&env, &b, &vars, &["commit", "-m", "other"]).await;
        let synced = doc(&ok(&env, &b, &vars, &["sync", "--onto", "main", "--json"]).await);
        assert_eq!(synced["toward"], "main", "{synced}");
        assert_eq!(synced["toward_from"], "given", "{synced}");
        let landed = doc(&ok(&env, &b, &vars, &["land", "--onto", "main", "--json"]).await);
        assert_eq!(landed["reference"], "main", "{landed}");
        assert_eq!(landed["reference_from"], "given", "{landed}");
        let main = head_of(&server, "main").await;
        assert_ne!(main, one);
        assert_eq!(head_of(&server, "release").await, one);

        // A fix lands on `release` from a workspace of `main`, told so.
        ok(&env, &b, &vars, &["switch", "ada-b"]).await;
        write(&env, &b.join("fix.txt"), b"fix\n").await;
        ok(&env, &b, &vars, &["commit", "-m", "fix"]).await;
        let landed = doc(&ok(&env, &b, &vars, &["land", "--onto", "release", "--json"]).await);
        assert_eq!(landed["reference"], "release", "{landed}");
        assert_eq!(landed["reference_from"], "given", "{landed}");
        let fixed = head_of(&server, "release").await;

        // `urd sync` with no `--onto` rebases `w` onto `release`, and says why.
        let synced = doc(&ok(&env, &a, &vars, &["sync", "--json"]).await);
        assert_eq!(synced["onto"], "release", "{synced}");
        assert_eq!(synced["toward"], "release", "{synced}");
        assert_eq!(synced["toward_from"], "workspace", "{synced}");
        assert_eq!(synced["action"], "forward", "{synced}");
        assert_eq!(files(&env, &a).await[Path::new("fix.txt")], b"fix\n");
        let text = ok(&env, &a, &vars, &["sync"]).await;
        assert!(text.contains("up to date"), "{text}");

        // `urd land` with no `--onto` lands it on `release`, not `main`.
        let landed = doc(&ok(&env, &a, &vars, &["land", "--json"]).await);
        assert_eq!(landed["reference"], "release", "{landed}");
        assert_eq!(landed["reference_from"], "workspace", "{landed}");
        assert_eq!(landed["action"], "landed", "{landed}");
        let released = head_of(&server, "release").await;
        assert_ne!(released, fixed);
        assert!(server.client().is_ancestor(fixed, released).await.unwrap());
        assert_eq!(head_of(&server, "main").await, main);
        server.stop().await;
    });
}

#[test]
fn a_workspace_made_from_a_changeset_id_has_no_ref_and_goes_onto_main() {
    on_loopback(|env, root, server| async move {
        let vars = person(&root.join("home"), false);
        let url = server.url();
        let one = published(&env, &root, &vars, &server).await;
        let a = root.join("a");
        ok(&env, &root, &vars, &["clone", "--materialized", &url, "a"]).await;

        let id = one.to_string();
        let made = doc(&ok(
            &env,
            &a,
            &vars,
            &["ws", "new", "x", "--from", &id, "--json"],
        )
        .await);
        assert_eq!(made["onto"], Value::Null, "{made}");
        // Nor from an expression, though it starts at a ref.
        let line = ["ws", "new", "y", "--from", "release~0", "--json"];
        let made = doc(&ok(&env, &a, &vars, &line).await);
        assert_eq!(made["onto"], Value::Null, "{made}");
        let text = ok(&env, &a, &vars, &["ws", "show", "x"]).await;
        assert!(text.contains("onto      -\n"), "{text}");

        ok(&env, &a, &vars, &["switch", "x"]).await;
        write(&env, &a.join("work.txt"), b"work\n").await;
        ok(&env, &a, &vars, &["commit", "-m", "work"]).await;
        let synced = doc(&ok(&env, &a, &vars, &["sync", "--json"]).await);
        assert_eq!(synced["toward"], "main", "{synced}");
        assert_eq!(synced["toward_from"], "default", "{synced}");
        let landed = doc(&ok(&env, &a, &vars, &["land", "--json"]).await);
        assert_eq!(landed["reference"], "main", "{landed}");
        assert_eq!(landed["reference_from"], "default", "{landed}");
        assert_ne!(head_of(&server, "main").await, one);
        assert_eq!(head_of(&server, "release").await, one);
        server.stop().await;
    });
}

#[test]
fn ws_set_onto_changes_the_ref_for_its_owner_and_is_refused_to_others() {
    on_loopback(|env, root, server| async move {
        let vars = person(&root.join("home"), false);
        let url = server.url();
        published(&env, &root, &vars, &server).await;
        let a = root.join("a");
        ok(&env, &root, &vars, &["clone", "--materialized", &url, "a"]).await;

        // Given at the making, `--onto` wins over the ref `--from` names.
        let line = ["ws", "new", "y", "--onto", "release", "--json"];
        assert_eq!(doc(&ok(&env, &a, &vars, &line).await)["onto"], "release");
        let line = [
            "ws", "new", "z", "--from", "release", "--onto", "main", "--json",
        ];
        assert_eq!(doc(&ok(&env, &a, &vars, &line).await)["onto"], "main");
        let line = ["ws", "new", "n", "--onto", "nowhere", "--json"];
        failed(
            &urd(&env, &a, &vars, &line).await,
            "no-such-reference",
            Exit::Error,
        );

        // Changed by its owner: one move of its log.
        let before = doc(&ok(&env, &a, &vars, &["ws", "log", "--json"]).await);
        let line = ["ws", "set-onto", "ada-a", "release", "--json"];
        let set = doc(&ok(&env, &a, &vars, &line).await);
        assert_eq!(set["name"], "ada-a", "{set}");
        assert_eq!(set["onto"], "release", "{set}");
        assert_eq!(set["before"], "main", "{set}");
        let shown = doc(&ok(&env, &a, &vars, &["ws", "show", "--json"]).await);
        assert_eq!(shown["onto"], "release", "{shown}");
        assert_eq!(shown["version"], set["version"], "{shown}");
        let log = doc(&ok(&env, &a, &vars, &["ws", "log", "--json"]).await);
        let entries = log["entries"].as_array().unwrap();
        assert_eq!(
            entries.len(),
            before["entries"].as_array().unwrap().len() + 1,
            "{log}"
        );
        assert_eq!(entries[0]["cause"], "retargeted", "{log}");
        assert_eq!(entries[0]["before"], entries[0]["after"], "{log}");
        let listed = doc(&ok(&env, &a, &vars, &["ws", "list", "--json"]).await);
        let onto: BTreeMap<&str, &Value> = listed["workspaces"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| (entry["name"].as_str().unwrap(), &entry["onto"]))
            .collect();
        assert_eq!(onto["ada-a"], "release", "{listed}");
        assert_eq!(onto["y"], "release", "{listed}");
        assert_eq!(*onto["default"], Value::Null, "{listed}");
        let text = ok(&env, &a, &vars, &["ws", "set-onto", "ada-a", "release"]).await;
        assert!(text.contains("release already"), "{text}");
        // A ref that is not there: refused, and nothing changes.
        let line = ["ws", "set-onto", "ada-a", "nowhere", "--json"];
        failed(
            &urd(&env, &a, &vars, &line).await,
            "no-such-reference",
            Exit::Error,
        );

        // Bob writes the repository, but the workspace is Ada's; a reader writes nothing.
        let mut bob = person(&root.join("bob"), false);
        bob.insert("URD_USER_NAME".to_owned(), OsString::from("Bob"));
        let bobs = token_of(&env, &server.dir, "bob", Op::Write).await;
        login(&env, &root, &bob, &url, &bobs).await;
        let line = ["ws", "set-onto", "ada-a", "main", "--json"];
        let ran = urd(&env, &a, &bob, &line).await;
        failed(&ran, "denied", Exit::Rejected);
        assert!(ran.out.contains("ada-a is ada's"), "{ran:?}");
        let reader = person(&root.join("reader"), false);
        login(&env, &root, &reader, &url, &server.read).await;
        failed(
            &urd(&env, &a, &reader, &line).await,
            "denied",
            Exit::Rejected,
        );
        let shown = doc(&ok(&env, &a, &vars, &["ws", "show", "--json"]).await);
        assert_eq!(shown["onto"], "release", "{shown}");
        assert_eq!(shown["version"], set["version"], "{shown}");

        // Its new ref is the one a land goes onto, and the land says so.
        write(&env, &a.join("work.txt"), b"work\n").await;
        ok(&env, &a, &vars, &["commit", "-m", "work"]).await;
        let text = ok(&env, &a, &vars, &["land"]).await;
        assert!(
            text.contains("onto release (the workspace's ref)"),
            "{text}"
        );
        assert_ne!(
            head_of(&server, "release").await,
            head_of(&server, "main").await
        );
        server.stop().await;
    });
}
