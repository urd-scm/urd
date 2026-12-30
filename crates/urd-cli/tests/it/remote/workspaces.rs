//! Workspaces on a server: one followed from two machines; written only by its owner or a
//! token that administers the repository, and read by all; put back by `urd undo` and
//! `urd restore`; switched between; a ref moved forward to the work of one by
//! `urd promote`; and their moves printed as they come by `urd ws watch`.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::future::Future;
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use urd_auth::{Op, Token};
use urd_cli::Exit;
use urd_env::Env;

use super::common::{files, ok, on_loopback, on_turmoil, person, urd, urd_in};
use super::server::{sim_url, token_of};
use crate::support::{Ran, call, mkdir, write};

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

/// The variables of another person, Bob, whose configuration folder is `home`.
fn bob(home: &Path, plain: bool) -> Vars {
    let mut vars = person(home, plain);
    vars.insert("URD_USER_NAME".to_owned(), OsString::from("Bob"));
    vars.insert(
        "URD_USER_EMAIL".to_owned(),
        OsString::from("bob@example.com"),
    );
    vars
}

/// Checks that `ran` failed as a program reads it, with `code` and `exit`.
fn failed(ran: &Ran, code: &str, exit: Exit) {
    assert_eq!(ran.exit, exit, "{ran:?}");
    assert_eq!(doc(&ran.out)["code"], code, "{ran:?}");
}

/// A repository with two files and one commit, made in `p` and published to `url`: `main`
/// at its head, and its working copy in a workspace of its own, `ada-p`.
async fn published<E: Env>(env: &E, p: &Path, vars: &Vars, url: &str) {
    mkdir(env, p).await;
    ok(env, p, vars, &["init"]).await;
    write(env, &p.join("README"), b"hello\n").await;
    write(env, &p.join("src").join("lib.rs"), b"pub fn one() {}\n").await;
    ok(env, p, vars, &["commit", "-m", "one"]).await;
    ok(env, p, vars, &["remote", "add", "origin", url]).await;
    let published = doc(&ok(env, p, vars, &["publish", "--json"]).await);
    assert_eq!(published["workspace"], "ada-p", "{published}");
    assert_eq!(published["reference"], "main", "{published}");
    let refs = ok(env, p, vars, &["refs"]).await;
    assert!(refs.trim_end().ends_with(" main"), "{refs}");
}

/// The head of the working copy at `top`, whole.
async fn head<E: Env>(env: &E, top: &Path, vars: &Vars) -> String {
    let shown = doc(&ok(env, top, vars, &["show", "--json"]).await);
    shown["changeset"]["id"].as_str().unwrap().to_owned()
}

/// Two machines of one person, one workspace: A clones, in a workspace of its own, and
/// commits; B clones that workspace, has A's commit, and commits; A syncs and has B's.
/// `main` never moves.
async fn two_machines<E: Env>(env: &E, root: &Path, url: &str, token: &Token, plain: bool) {
    let vars = person(&root.join("home"), plain);
    let (p, a, b) = (root.join("p"), root.join("a"), root.join("b"));
    mkdir(env, root).await;
    login(env, root, &vars, url, token).await;
    published(env, &p, &vars, url).await;
    let refs = ok(env, &p, &vars, &["refs"]).await;

    // A clones: a workspace of its own, at the head of `main`, followed.
    let cloned = doc(&ok(
        env,
        root,
        &vars,
        &["clone", "--materialized", url, "a", "--json"],
    )
    .await);
    assert_eq!(cloned["workspace"], "ada-a", "{cloned}");
    assert_eq!(cloned.get("reference"), None, "{cloned}");
    assert_eq!(files(env, &a).await, files(env, &p).await);
    let shown = doc(&ok(env, &a, &vars, &["ws", "show", "--json"]).await);
    assert_eq!(shown["name"], "ada-a", "{shown}");
    assert_eq!(shown["owner"], "ada", "{shown}");
    assert_eq!(shown["followed"], true, "{shown}");
    write(env, &a.join("README"), b"hello from a\n").await;
    write(env, &a.join("src").join("a.rs"), b"pub fn a() {}\n").await;
    ok(env, &a, &vars, &["commit", "-m", "two"]).await;

    // B follows A's workspace: it has A's commit, and commits on it.
    ok(
        env,
        root,
        &vars,
        &["clone", "--materialized", url, "b", "--workspace", "ada-a"],
    )
    .await;
    assert_eq!(files(env, &b).await, files(env, &a).await);
    assert_eq!(
        ok(env, &b, &vars, &["log", "--json"]).await,
        ok(env, &a, &vars, &["log", "--json"]).await
    );
    write(env, &b.join("src").join("b.rs"), b"pub fn b() {}\n").await;
    ok(env, &b, &vars, &["commit", "-m", "three"]).await;

    // A commits no more where B moved the workspace: it syncs first, and has B's commit.
    let synced = doc(&ok(env, &a, &vars, &["sync", "--json"]).await);
    assert_eq!(synced["workspace"], "ada-a", "{synced}");
    assert_eq!(synced["action"], "forward", "{synced}");
    assert_eq!(files(env, &a).await, files(env, &b).await);
    assert_eq!(
        ok(env, &a, &vars, &["log", "--json"]).await,
        ok(env, &b, &vars, &["log", "--json"]).await
    );
    assert_eq!(ok(env, &a, &vars, &["status"]).await, "no changes\n");
    let synced = doc(&ok(env, &a, &vars, &["sync", "--json"]).await);
    assert_eq!(synced["action"], "up-to-date", "{synced}");

    // The workspace's log: made, then the two commits, newest first.
    let logged = doc(&ok(env, &a, &vars, &["ws", "log", "--json"]).await);
    let causes: Vec<&str> = logged["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["cause"].as_str().unwrap())
        .collect();
    assert_eq!(causes, ["created", "created", "made"], "{logged}");
    // Refs move by promotion only.
    assert_eq!(ok(env, &a, &vars, &["refs"]).await, refs);
}

#[test]
fn two_machines_follow_one_workspace_on_the_loopback() {
    on_loopback(|env, root, server| async move {
        two_machines(&env, &root, &server.url(), &server.write, false).await;
        server.stop().await;
    });
}

#[test]
fn two_machines_follow_one_workspace_in_the_simulation() {
    on_turmoil(5, |env, minted| async move {
        let (write, _) = minted.wait().await;
        two_machines(&env, Path::new("/w"), &sim_url(), &write, true).await;
    });
}

#[test]
fn a_commit_that_lost_the_race_for_a_workspace_names_it_and_tells_to_sync() {
    on_loopback(|env, root, server| async move {
        let vars = person(&root.join("home"), false);
        let url = server.url();
        mkdir(&env, &root).await;
        login(&env, &root, &vars, &url, &server.write).await;
        published(&env, &root.join("p"), &vars, &url).await;
        let (a, b) = (root.join("a"), root.join("b"));
        ok(&env, &root, &vars, &["clone", "--materialized", &url, "a"]).await;
        ok(
            &env,
            &root,
            &vars,
            &["clone", "--materialized", &url, "b", "--workspace", "ada-a"],
        )
        .await;
        write(&env, &a.join("README"), b"from a\n").await;
        ok(&env, &a, &vars, &["commit", "-m", "a"]).await;

        write(&env, &b.join("README"), b"from b\n").await;
        let ran = urd(&env, &b, &vars, &["commit", "-m", "b", "--json"]).await;
        failed(&ran, "workspace-moved", Exit::Conflict);
        let refused = doc(&ran.out);
        assert_eq!(refused["details"]["workspace"], "ada-a", "{refused}");
        assert!(
            refused["hint"].as_str().unwrap().contains("urd sync"),
            "{refused}"
        );
        server.stop().await;
    });
}

#[test]
fn another_user_reads_a_workspace_but_only_its_owner_or_an_admin_writes_it() {
    on_loopback(|env, root, server| async move {
        let url = server.url();
        let ada = person(&root.join("home"), false);
        let bob_vars = bob(&root.join("bob"), false);
        let (a, b) = (root.join("a"), root.join("b"));
        mkdir(&env, &root).await;
        login(&env, &root, &ada, &url, &server.write).await;
        published(&env, &root.join("p"), &ada, &url).await;
        ok(&env, &root, &ada, &["clone", "--materialized", &url, "a"]).await;
        write(&env, &a.join("README"), b"from ada\n").await;
        ok(&env, &a, &ada, &["commit", "-m", "two"]).await;

        // Bob reads Ada's workspace: its files, its log.
        let bobs = token_of(&env, &server.dir, "bob", Op::Write).await;
        login(&env, &root, &bob_vars, &url, &bobs).await;
        ok(
            &env,
            &root,
            &bob_vars,
            &["clone", "--materialized", &url, "b", "--workspace", "ada-a"],
        )
        .await;
        assert_eq!(files(&env, &b).await, files(&env, &a).await);
        ok(&env, &b, &bob_vars, &["ws", "log"]).await;
        let listed = doc(&ok(&env, &b, &bob_vars, &["ws", "list", "--json"]).await);
        let names: Vec<&str> = listed["workspaces"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"ada-a"), "{listed}");
        let mine = doc(&ok(&env, &b, &bob_vars, &["ws", "list", "--mine", "--json"]).await);
        assert_eq!(mine["workspaces"], Value::Array(Vec::new()), "{mine}");

        // But he can't commit into it, undo it or delete it: each refusal names Ada.
        write(&env, &b.join("README"), b"from bob\n").await;
        let ran = urd(&env, &b, &bob_vars, &["commit", "-m", "bob", "--json"]).await;
        failed(&ran, "denied", Exit::Rejected);
        assert!(ran.out.contains("ada-a is ada's"), "{ran:?}");
        write(&env, &b.join("README"), b"from ada\n").await;
        let ran = urd(&env, &b, &bob_vars, &["undo", "--json"]).await;
        failed(&ran, "denied", Exit::Rejected);
        assert!(ran.out.contains("ada's"), "{ran:?}");
        let ran = urd(&env, &b, &bob_vars, &["ws", "delete", "ada-p", "--json"]).await;
        failed(&ran, "denied", Exit::Rejected);
        assert!(ran.out.contains("ada-p is ada's"), "{ran:?}");
        // Nothing moved.
        assert_eq!(files(&env, &b).await, files(&env, &a).await);
        let shown = doc(&ok(&env, &a, &ada, &["ws", "show", "--json"]).await);
        let log = doc(&ok(&env, &a, &ada, &["ws", "log", "--json"]).await);
        assert_eq!(log["entries"].as_array().unwrap().len(), 2, "{log}");

        // `default`, which the repository started with, has no owner: any writer writes it.
        let c = root.join("c");
        ok(
            &env,
            &root,
            &bob_vars,
            &[
                "clone",
                "--materialized",
                &url,
                "c",
                "--workspace",
                "default",
            ],
        )
        .await;
        write(&env, &c.join("bob"), b"bob\n").await;
        ok(&env, &c, &bob_vars, &["commit", "-m", "bob's"]).await;

        // A token that administers the repository does all three.
        let admin = token_of(&env, &server.dir, "root", Op::Admin).await;
        login(&env, &root, &bob_vars, &url, &admin).await;
        write(&env, &b.join("README"), b"from the admin\n").await;
        ok(&env, &b, &bob_vars, &["commit", "-m", "admin"]).await;
        let undone = doc(&ok(&env, &b, &bob_vars, &["undo", "--json"]).await);
        assert_eq!(undone["to"], shown["head"], "{undone}");
        assert_eq!(files(&env, &b).await, files(&env, &a).await);
        ok(&env, &b, &bob_vars, &["ws", "delete", "ada-p"]).await;
        let log = doc(&ok(&env, &a, &ada, &["ws", "log", "--json"]).await);
        let by: Vec<&str> = log["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["by"].as_str().unwrap())
            .collect();
        assert_eq!(by, ["root", "root", "ada", "ada"], "{log}");
        server.stop().await;
    });
}

#[test]
fn undo_and_restore_put_the_workspace_back_with_the_files_and_an_undo_is_undone() {
    on_loopback(|env, root, server| async move {
        let vars = person(&root.join("home"), false);
        let url = server.url();
        let a = root.join("a");
        mkdir(&env, &root).await;
        login(&env, &root, &vars, &url, &server.write).await;
        published(&env, &root.join("p"), &vars, &url).await;
        ok(&env, &root, &vars, &["clone", "--materialized", &url, "a"]).await;
        let one = files(&env, &a).await;
        let made = doc(&ok(&env, &a, &vars, &["ws", "show", "--json"]).await)["version"].clone();
        write(&env, &a.join("README"), b"two\n").await;
        write(&env, &a.join("new"), b"new\n").await;
        ok(&env, &a, &vars, &["commit", "-m", "two"]).await;
        let two = files(&env, &a).await;

        // Refused over changes, naming them; nothing moves.
        write(&env, &a.join("README"), b"not committed\n").await;
        let ran = urd(&env, &a, &vars, &["undo", "--json"]).await;
        failed(&ran, "uncommitted-changes", Exit::Error);
        assert_eq!(doc(&ran.out)["details"]["paths"][0], "README", "{ran:?}");
        write(&env, &a.join("README"), b"two\n").await;

        // An undo puts the head back, the files with it.
        let undone = doc(&ok(&env, &a, &vars, &["undo", "--json"]).await);
        assert_eq!(undone["workspace"], "ada-a", "{undone}");
        assert_eq!(files(&env, &a).await, one);
        assert_eq!(ok(&env, &a, &vars, &["status"]).await, "no changes\n");
        // An undo of the undo gives the head back.
        ok(&env, &a, &vars, &["undo"]).await;
        assert_eq!(files(&env, &a).await, two);
        // A restore takes any version's head.
        let restored = doc(&ok(&env, &a, &vars, &["restore", &made.to_string(), "--json"]).await);
        assert_eq!(restored["restored"], made, "{restored}");
        assert_eq!(files(&env, &a).await, one);
        let ran = urd(&env, &a, &vars, &["restore", "999999", "--json"]).await;
        failed(&ran, "no-such-version", Exit::Error);
        let log = doc(&ok(&env, &a, &vars, &["ws", "log", "--json"]).await);
        let causes: Vec<&str> = log["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["cause"].as_str().unwrap())
            .collect();
        assert_eq!(
            causes,
            ["restored", "undone", "undone", "created", "made"],
            "{log}"
        );
        server.stop().await;
    });
}

#[test]
fn a_switch_is_refused_over_changes_and_leaves_exactly_the_new_heads_files() {
    on_loopback(|env, root, server| async move {
        let vars = person(&root.join("home"), false);
        let url = server.url();
        let a = root.join("a");
        mkdir(&env, &root).await;
        login(&env, &root, &vars, &url, &server.write).await;
        published(&env, &root.join("p"), &vars, &url).await;
        ok(&env, &root, &vars, &["clone", "--materialized", &url, "a"]).await;
        let at_main = files(&env, &a).await;
        write(&env, &a.join("README"), b"elsewhere\n").await;
        write(&env, &a.join("deep").join("er").join("file"), b"x\n").await;
        crate::support::remove(&env, &a.join("src").join("lib.rs")).await;
        crate::support::remove(&env, &a.join("src")).await;
        ok(&env, &a, &vars, &["commit", "-m", "elsewhere"]).await;
        let elsewhere = files(&env, &a).await;

        // Another workspace, at main's head: a switch over changes is refused, naming them.
        ok(&env, &a, &vars, &["ws", "new", "other", "--from", "main"]).await;
        write(&env, &a.join("README"), b"not committed\n").await;
        let ran = urd(&env, &a, &vars, &["switch", "other", "--json"]).await;
        failed(&ran, "uncommitted-changes", Exit::Error);
        assert_eq!(doc(&ran.out)["details"]["paths"][0], "README", "{ran:?}");
        let ran = urd(&env, &a, &vars, &["switch", "other"]).await;
        assert!(ran.err.contains("README"), "{ran:?}");
        write(&env, &a.join("README"), b"elsewhere\n").await;

        // Clean, it switches: exactly the files of the other head.
        let switched = doc(&ok(&env, &a, &vars, &["switch", "other", "--json"]).await);
        assert_eq!(switched["workspace"], "other", "{switched}");
        assert_eq!(files(&env, &a).await, at_main);
        assert_eq!(ok(&env, &a, &vars, &["status"]).await, "no changes\n");
        let shown = doc(&ok(&env, &a, &vars, &["ws", "show", "--json"]).await);
        assert_eq!(shown["name"], "other", "{shown}");
        // And back, and to a ref.
        ok(&env, &a, &vars, &["switch", "ada-a"]).await;
        assert_eq!(files(&env, &a).await, elsewhere);
        let switched = doc(&ok(&env, &a, &vars, &["switch", "--ref", "main", "--json"]).await);
        assert_eq!(switched["reference"], "main", "{switched}");
        assert_eq!(files(&env, &a).await, at_main);
        let ran = urd(&env, &a, &vars, &["undo", "--json"]).await;
        failed(&ran, "not-a-workspace", Exit::Error);
        let ran = urd(&env, &a, &vars, &["switch", "nowhere", "--json"]).await;
        failed(&ran, "no-such-workspace", Exit::Error);
        server.stop().await;
    });
}

#[test]
fn promote_moves_a_ref_forward_only_and_needs_a_token_that_writes() {
    on_loopback(|env, root, server| async move {
        let vars = person(&root.join("home"), false);
        let url = server.url();
        let a = root.join("a");
        mkdir(&env, &root).await;
        login(&env, &root, &vars, &url, &server.write).await;
        published(&env, &root.join("p"), &vars, &url).await;
        ok(&env, &root, &vars, &["clone", "--materialized", &url, "a"]).await;
        let first = head(&env, &a, &vars).await;
        write(&env, &a.join("README"), b"two\n").await;
        ok(&env, &a, &vars, &["commit", "-m", "two"]).await;
        let two = head(&env, &a, &vars).await;

        // A token that reads is refused, and the ref stays.
        login(&env, &root, &vars, &url, &server.read).await;
        let ran = urd(&env, &a, &vars, &["promote", "main", "@", "--json"]).await;
        failed(&ran, "denied", Exit::Rejected);
        login(&env, &root, &vars, &url, &server.write).await;

        // Forward: it moves.
        let promoted = doc(&ok(&env, &a, &vars, &["promote", "main", "@", "--json"]).await);
        assert_eq!(promoted["action"], "moved", "{promoted}");
        assert_eq!(promoted["from"], first.as_str(), "{promoted}");
        assert_eq!(promoted["to"], two.as_str(), "{promoted}");
        let shown = doc(&ok(&env, &a, &vars, &["show", "main", "--json"]).await);
        assert_eq!(shown["changeset"]["id"], two.as_str(), "{shown}");
        let again = doc(&ok(&env, &a, &vars, &["promote", "main", "@", "--json"]).await);
        assert_eq!(again["action"], "up-to-date", "{again}");

        // Sideways, from a workspace made at the first changeset: refused, and it stays.
        ok(&env, &a, &vars, &["ws", "new", "side", "--from", &first]).await;
        ok(&env, &a, &vars, &["switch", "side"]).await;
        write(&env, &a.join("side"), b"side\n").await;
        ok(&env, &a, &vars, &["commit", "-m", "side"]).await;
        let ran = urd(&env, &a, &vars, &["promote", "main", "@", "--json"]).await;
        failed(&ran, "not-forward", Exit::Rejected);
        assert_eq!(doc(&ran.out)["details"]["head"], two.as_str(), "{ran:?}");
        // Back, to the first changeset: refused too.
        let ran = urd(&env, &a, &vars, &["promote", "main", &first, "--json"]).await;
        failed(&ran, "not-forward", Exit::Rejected);
        let shown = doc(&ok(&env, &a, &vars, &["show", "main", "--json"]).await);
        assert_eq!(shown["changeset"]["id"], two.as_str(), "{shown}");
        let ran = urd(&env, &a, &vars, &["promote", "nothing", "@", "--json"]).await;
        failed(&ran, "no-such-reference", Exit::Error);
        server.stop().await;
    });
}

#[test]
fn stacks_land_from_two_clones_the_second_rebased_and_another_user_can_t_land_a_workspace_not_theirs()
 {
    on_loopback(|env, root, server| async move {
        let url = server.url();
        let ada = person(&root.join("home"), false);
        let bob_vars = bob(&root.join("bob"), false);
        let (a, b) = (root.join("a"), root.join("b"));
        mkdir(&env, &root).await;
        login(&env, &root, &ada, &url, &server.write).await;
        published(&env, &root.join("p"), &ada, &url).await;
        let one = head(&env, &root.join("p"), &ada).await;
        ok(&env, &root, &ada, &["clone", "--materialized", &url, "a"]).await;
        ok(&env, &root, &ada, &["clone", "--materialized", &url, "b"]).await;
        write(&env, &a.join("a.txt"), b"from a\n").await;
        ok(&env, &a, &ada, &["commit", "-m", "a"]).await;
        let at_a = head(&env, &a, &ada).await;
        write(&env, &b.join("b.txt"), b"from b\n").await;
        ok(&env, &b, &ada, &["commit", "-m", "b"]).await;
        let at_b = head(&env, &b, &ada).await;

        // The first lands as it is.
        let landed = doc(&ok(&env, &a, &ada, &["land", "--json"]).await);
        assert_eq!(landed["schema"], "urd.land.v1", "{landed}");
        assert_eq!(landed["workspace"], "ada-a", "{landed}");
        assert_eq!(landed["before"], one.as_str(), "{landed}");
        assert_eq!(landed["after"], at_a.as_str(), "{landed}");
        assert_eq!(landed["to"], at_a.as_str(), "{landed}");
        assert_eq!(ok(&env, &a, &ada, &["status"]).await, "no changes\n");

        // The second is rebased onto it, and its working copy has the first's file.
        let landed = doc(&ok(&env, &b, &ada, &["land", "--json"]).await);
        let pairs = landed["landed"].as_array().unwrap();
        assert_eq!(pairs.len(), 1, "{landed}");
        assert_eq!(pairs[0]["original"], at_b.as_str(), "{landed}");
        assert_ne!(pairs[0]["landed"], at_b.as_str(), "{landed}");
        assert_eq!(landed["before"], at_a.as_str(), "{landed}");
        assert_eq!(landed["after"], pairs[0]["landed"], "{landed}");
        assert_eq!(landed["written"], 1, "{landed}");
        let kept = files(&env, &b).await;
        assert_eq!(kept[Path::new("a.txt")], b"from a\n");
        assert_eq!(kept[Path::new("b.txt")], b"from b\n");
        assert_eq!(ok(&env, &b, &ada, &["status"]).await, "no changes\n");
        let refs = ok(&env, &b, &ada, &["refs"]).await;
        assert!(
            refs.contains(&landed["after"].as_str().unwrap()[..12]),
            "{refs}"
        );
        // A sync of the first, whose stack landed as it was, has the server rebase its
        // workspace onto main, which moved since: it is at the second's work now.
        let synced = doc(&ok(&env, &a, &ada, &["sync", "--json"]).await);
        assert_eq!(synced["from"], at_a.as_str(), "{synced}");
        assert_eq!(synced["onto"], "main", "{synced}");
        assert_eq!(synced["to"], landed["after"], "{synced}");

        // Bob follows Ada's workspace, and can't land it.
        let bobs = token_of(&env, &server.dir, "bob", Op::Write).await;
        login(&env, &root, &bob_vars, &url, &bobs).await;
        ok(
            &env,
            &root,
            &bob_vars,
            &["clone", "--materialized", &url, "c", "--workspace", "ada-b"],
        )
        .await;
        let ran = urd(&env, &root.join("c"), &bob_vars, &["land", "--json"]).await;
        failed(&ran, "denied", Exit::Rejected);
        assert!(ran.out.contains("ada-b is ada's"), "{ran:?}");
        server.stop().await;
    });
}

#[test]
fn a_land_the_server_merged_names_the_files_and_a_clash_it_left_the_steps_tried() {
    on_loopback(|env, root, server| async move {
        let url = server.url();
        let ada = person(&root.join("home"), false);
        mkdir(&env, &root).await;
        login(&env, &root, &ada, &url, &server.write).await;
        // A repository whose first changeset holds a list the rules merge as a union, and
        // lines anyone may change.
        let first = root.join("p");
        mkdir(&env, &first).await;
        ok(&env, &first, &ada, &["init"]).await;
        write(&env, &first.join(".urdattributes"), b"CHANGES union\n").await;
        write(&env, &first.join("CHANGES"), b"a\nc\n").await;
        write(&env, &first.join("notes.txt"), b"1\n2\n3\n4\n5\n").await;
        ok(&env, &first, &ada, &["commit", "-m", "one"]).await;
        ok(&env, &first, &ada, &["remote", "add", "origin", &url]).await;
        ok(&env, &first, &ada, &["publish"]).await;
        let (a, b, c, d) = (
            root.join("a"),
            root.join("b"),
            root.join("c"),
            root.join("d"),
        );
        for name in ["a", "b", "c", "d"] {
            ok(&env, &root, &ada, &["clone", "--materialized", &url, name]).await;
        }
        write(&env, &a.join("CHANGES"), b"a\nb1\nc\n").await;
        write(&env, &a.join("notes.txt"), b"one\n2\n3\n4\n5\n").await;
        ok(&env, &a, &ada, &["commit", "-m", "a"]).await;
        ok(&env, &a, &ada, &["land"]).await;

        // Both changed both files: the server merges them.
        write(&env, &b.join("CHANGES"), b"a\nb2\nc\n").await;
        write(&env, &b.join("notes.txt"), b"1\n2\n3\n4\nfive\n").await;
        ok(&env, &b, &ada, &["commit", "-m", "b"]).await;
        let landed = doc(&ok(&env, &b, &ada, &["land", "--json"]).await);
        assert_eq!(
            landed["merged_on_server"],
            serde_json::json!([
                {"path": "CHANGES", "step": "union"},
                {"path": "notes.txt", "step": null},
            ]),
            "{landed}"
        );
        let kept = files(&env, &b).await;
        assert_eq!(kept[Path::new("CHANGES")], b"a\nb1\nb2\nc\n");
        assert_eq!(kept[Path::new("notes.txt")], b"one\n2\n3\n4\nfive\n");

        // The same line changed on both sides: a conflict, with the steps tried, and what a
        // sync may settle more.
        write(&env, &c.join("notes.txt"), b"ONE\n2\n3\n4\n5\n").await;
        ok(&env, &c, &ada, &["commit", "-m", "c"]).await;
        let ran = urd(&env, &c, &ada, &["land", "--json"]).await;
        failed(&ran, "conflict", Exit::Conflict);
        let refused = doc(&ran.out);
        let conflicts = &refused["details"]["conflicts"];
        assert_eq!(conflicts[0]["path"], "notes.txt", "{refused}");
        assert_eq!(conflicts[0]["kind"], "both-changed", "{refused}");
        assert_eq!(
            conflicts[0]["tried"],
            serde_json::json!(["re-align", "known"]),
            "{refused}"
        );
        assert!(
            refused["hint"].as_str().unwrap().contains("urd sync"),
            "{refused}"
        );
        let text = urd(&env, &c, &ada, &["land"]).await;
        assert!(text.err.contains("urd sync"), "{text:?}");

        // In text, the files merged and their steps.
        write(&env, &d.join("CHANGES"), b"a\nb3\nc\n").await;
        ok(&env, &d, &ada, &["commit", "-m", "d"]).await;
        let text = ok(&env, &d, &ada, &["land"]).await;
        assert!(
            text.contains("\nmerged on the server: CHANGES (union)\n"),
            "{text}"
        );
        assert_eq!(
            files(&env, &d).await[Path::new("CHANGES")],
            b"a\nb1\nb2\nb3\nc\n"
        );
        server.stop().await;
    });
}

/// What a command that runs until it is stopped writes, as it writes it.
#[derive(Clone, Default)]
struct Written {
    bytes: Arc<Mutex<Vec<u8>>>,
    /// Told at each write.
    wrote: Arc<tokio::sync::Notify>,
}

impl Written {
    /// What it holds.
    fn text(&self) -> String {
        String::from_utf8(self.bytes.lock().unwrap().clone()).unwrap()
    }

    /// Its first `count` lines, once it holds them.
    async fn lines(&self, count: usize) -> Vec<String> {
        let enough = async {
            loop {
                // Made before the look, it is woken by a write after it.
                let wrote = self.wrote.notified();
                if self.text().matches('\n').count() >= count {
                    return;
                }
                wrote.await;
            }
        };
        tokio::time::timeout(Duration::from_secs(30), enough)
            .await
            .unwrap_or_else(|_| panic!("not {count} lines in 30 s: {:?}", self.text()));
        self.text().lines().take(count).map(str::to_owned).collect()
    }
}

impl io::Write for Written {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.bytes.lock().unwrap().extend_from_slice(buf);
        self.wrote.notify_waiters();
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Runs the line `args` in `cwd`, with `vars`, while `meanwhile` runs with what it writes;
/// stops it when `meanwhile` ends, as a person does, and gives what `meanwhile` gave.
async fn watching<E: Env, T, F: Future<Output = T>>(
    env: &E,
    cwd: &Path,
    vars: &Vars,
    args: &[&str],
    meanwhile: impl FnOnce(Written) -> F,
) -> T {
    let (written, errors) = (Written::default(), Written::default());
    let (mut out, mut err) = (written.clone(), errors.clone());
    let run = urd_cli::run(
        env.clone(),
        call(args, cwd, vars.clone()),
        &mut out,
        &mut err,
    );
    tokio::select! {
        exit = run => panic!("urd {args:?} ended, {exit:?}: {}{}", written.text(), errors.text()),
        value = meanwhile(written.clone()) => value,
    }
}

#[test]
fn a_watch_prints_the_workspace_then_each_move_as_it_comes_until_stopped() {
    on_loopback(|env, root, server| async move {
        let vars = person(&root.join("home"), false);
        let url = server.url();
        let (p, a) = (root.join("p"), root.join("a"));
        mkdir(&env, &root).await;
        login(&env, &root, &vars, &url, &server.write).await;
        published(&env, &p, &vars, &url).await;
        ok(&env, &root, &vars, &["clone", "--materialized", &url, "a"]).await;
        let shown = doc(&ok(&env, &a, &vars, &["ws", "show", "--json"]).await);
        let name = shown["name"].as_str().unwrap().to_owned();
        let (env_, a_, vars_) = (&env, &a, &vars);
        // The working copy's workspace, for a program: as it is, then a commit, then an
        // undo, each as it comes.
        let lines = watching(
            &env,
            &a,
            &vars,
            &["ws", "watch", "--json"],
            |written| async move {
                written.lines(1).await;
                write(env_, &a_.join("README"), b"two\n").await;
                ok(env_, a_, vars_, &["commit", "-m", "two"]).await;
                written.lines(2).await;
                ok(env_, a_, vars_, &["undo"]).await;
                written.lines(3).await
            },
        )
        .await;
        let docs: Vec<Value> = lines.iter().map(|line| doc(line)).collect();
        assert!(
            docs.iter()
                .all(|doc| doc["schema"] == "urd.ws.move.v1" && doc["workspace"] == name.as_str()),
            "{docs:#?}"
        );
        assert_eq!(docs[0]["kind"], "now", "{docs:#?}");
        assert_eq!(docs[0]["exists"], true);
        assert_eq!(docs[0]["reset"], false);
        assert_eq!(docs[0]["version"], shown["version"]);
        assert_eq!(docs[0]["head"], shown["head"]);
        assert_eq!(docs[1]["kind"], "move", "{docs:#?}");
        assert_eq!(docs[1]["cause"], "created");
        assert_eq!(docs[1]["before"], shown["head"]);
        assert_eq!(docs[2]["cause"], "undone", "{docs:#?}");
        assert_eq!(docs[2]["restored"], shown["version"]);
        assert_eq!(docs[2]["after"], shown["head"]);
        assert!(docs[1]["version"].as_u64() < docs[2]["version"].as_u64());
        // Workspaces named, for a person: one that is not there is none, at 0.
        let lines = watching(
            &env,
            &p,
            &vars,
            &["ws", "watch", &name, "nobody"],
            |written| async move { written.lines(2).await },
        )
        .await;
        assert!(
            lines[0].starts_with(&format!("{name}  ")) && lines[0].ends_with("  now"),
            "{lines:?}"
        );
        assert_eq!(lines[1], "nobody         0  -  none", "{lines:?}");
        // A local repository tells no moves.
        let local = root.join("local");
        mkdir(&env, &local).await;
        ok(&env, &local, &vars, &["init"]).await;
        failed(
            &urd(&env, &local, &vars, &["ws", "watch", "--json"]).await,
            "not-remote",
            Exit::Error,
        );
        server.stop().await;
    });
}
