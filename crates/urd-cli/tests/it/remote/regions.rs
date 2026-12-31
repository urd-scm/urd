//! Regions on a server: a folder whose files only its people read and write, set, listed,
//! shown, logged and removed by `urd region`; changed only with a token that administers
//! the repository; made over a folder with files in history, copying it, waited for.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;

use serde_json::{Value, json};
use urd_auth::{Op, Token};
use urd_cli::Exit;
use urd_env::Env;

use super::common::{ok, on_loopback, person, urd, urd_in};
use super::server::token_of;
use crate::support::{Ran, mkdir, write};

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

/// Checks that `ran` failed as a program reads it, with `code` and `exit`, and gives its
/// document.
fn failed(ran: &Ran, code: &str, exit: Exit) -> Value {
    assert_eq!(ran.exit, exit, "{ran:?}");
    let failure = doc(&ran.out);
    assert_eq!(failure["code"], code, "{ran:?}");
    failure
}

/// A repository with a file in `src`, made in `p` and published to `url`, its working copy
/// following a workspace on the server.
async fn published<E: Env>(env: &E, p: &Path, vars: &Vars, url: &str) {
    mkdir(env, p).await;
    ok(env, p, vars, &["init"]).await;
    write(env, &p.join("src").join("lib.rs"), b"pub fn one() {}\n").await;
    ok(env, p, vars, &["commit", "-m", "one"]).await;
    ok(env, p, vars, &["remote", "add", "origin", url]).await;
    ok(env, p, vars, &["publish"]).await;
}

/// The region `hr` over `people`, as the documents write it, read by `readers` and written
/// by `writers`.
fn hr(readers: &[&str], writers: &[&str]) -> Value {
    json!({"id": "hr", "folder": "people", "readers": readers, "writers": writers, "state": "active"})
}

/// The changes of the log `log`, without what a run can't fix: when each was made, and
/// the sequence, which only grows.
fn changes(log: &Value) -> Vec<Value> {
    let changes = log["changes"].as_array().unwrap();
    let sequences: Vec<u64> = changes
        .iter()
        .map(|change| change["sequence"].as_u64().unwrap())
        .collect();
    assert!(sequences.is_sorted(), "{log}");
    changes
        .iter()
        .map(|change| {
            let mut change = change.clone();
            let fields = change.as_object_mut().unwrap();
            assert!(fields.remove("millis").unwrap().as_i64().unwrap() > 0);
            fields.remove("sequence");
            change
        })
        .collect()
}

/// `entry` as the document of the schema `schema`.
fn with_schema(entry: &Value, schema: &str) -> Value {
    let mut document = entry.clone();
    document["schema"] = json!(schema);
    document
}

/// Checks the log of the regions at `p`, after `hr` was made as `made`, changed to
/// `changed`, then removed, and another region made between the last two.
async fn the_log_keeps_every_change<E: Env>(
    env: &E,
    p: &Path,
    vars: &Vars,
    made: &Value,
    changed: &Value,
) {
    let log = doc(&ok(env, p, vars, &["region", "log", "hr", "--json"]).await);
    assert_eq!(log["schema"], "urd.region-log.v1");
    assert_eq!(log["more"], false);
    let by = |before: &Value, after: &Value| json!({"by": "ada", "id": "hr", "before": before, "after": after});
    assert_eq!(
        changes(&log),
        [
            by(&Value::Null, made),
            by(made, changed),
            by(changed, &Value::Null)
        ]
    );
    // Every region's, a page at a time.
    let page = doc(&ok(env, p, vars, &["region", "log", "--limit", "2", "--json"]).await);
    assert_eq!(page["more"], true, "{page}");
    let last = page["changes"][1]["sequence"].as_u64().unwrap().to_string();
    let after = ["region", "log", "--after", &last, "--json"];
    let rest = doc(&ok(env, p, vars, &after).await);
    assert_eq!(changes(&page).len() + changes(&rest).len(), 4, "{rest}");
    assert_eq!(rest["more"], false, "{rest}");
    let text = ok(env, p, vars, &["region", "log"]).await;
    assert_eq!(text.lines().count(), 4, "{text}");
    let last = text.lines().last().unwrap();
    assert!(last.contains("ada  removed hr"), "{text}");
}

#[test]
fn an_admin_sets_lists_shows_logs_and_removes_a_region() {
    on_loopback(|env, root, server| async move {
        let url = server.url();
        let ada = person(&root.join("home"), false);
        let p = root.join("p");
        mkdir(&env, &root).await;
        let admin = token_of(&env, &server.dir, "ada", Op::Admin).await;
        login(&env, &root, &ada, &url, &admin).await;
        published(&env, &p, &ada, &url).await;

        // A writer is a reader too; the lists may repeat the flag or join with commas.
        let set = [
            "region",
            "set",
            "hr",
            "--folder",
            "people",
            "--read",
            "bob",
            "--write",
            "grace,ada",
            "--json",
        ];
        let made = hr(&["ada", "bob", "grace"], &["ada", "grace"]);
        let set = doc(&ok(&env, &p, &ada, &set).await);
        assert_eq!(set, with_schema(&made, "urd.region-set.v1"));
        assert_eq!(
            ok(&env, &p, &ada, &["region", "show", "hr"]).await,
            "region   hr\nfolder   people\nreaders  ada, bob, grace\nwriters  ada, grace\n\
             state    active\n"
        );
        let shown = doc(&ok(&env, &p, &ada, &["region", "show", "hr", "--json"]).await);
        assert_eq!(shown, with_schema(&made, "urd.region-show.v1"));

        // Its people change; a second region joins it in the list, in the order of ids.
        let again = [
            "region", "set", "hr", "--folder", "people", "--write", "ada",
        ];
        ok(&env, &p, &ada, &again).await;
        let changed = hr(&["ada"], &["ada"]);
        let eng = ["region", "set", "eng", "--folder", "work/eng"];
        ok(&env, &p, &ada, &eng).await;
        let eng = json!({"id": "eng", "folder": "work/eng", "readers": [], "writers": [], "state": "active"});
        assert_eq!(
            doc(&ok(&env, &p, &ada, &["region", "list", "--json"]).await),
            json!({"schema": "urd.region-list.v1", "regions": [eng, changed]})
        );
        assert_eq!(
            ok(&env, &p, &ada, &["region", "list"]).await,
            "eng  work/eng  read: -  write: -\nhr   people    read: ada  write: ada\n"
        );

        // Removed, its files are public; the log keeps every change, and who made it.
        assert_eq!(
            doc(&ok(&env, &p, &ada, &["region", "remove", "hr", "--json"]).await),
            json!({"schema": "urd.region-remove.v1", "id": "hr"})
        );
        the_log_keeps_every_change(&env, &p, &ada, &made, &changed).await;
        server.stop().await;
    });
}

#[test]
fn a_region_over_a_folder_with_history_copies_it_and_is_waited_for() {
    on_loopback(|env, root, server| async move {
        let url = server.url();
        let ada = person(&root.join("home"), false);
        let p = root.join("p");
        mkdir(&env, &root).await;
        let admin = token_of(&env, &server.dir, "ada", Op::Admin).await;
        login(&env, &root, &ada, &url, &admin).await;
        published(&env, &p, &ada, &url).await;
        // History under `docs`, landed: what a workspace has not landed is in its bubble,
        // and goes to the regions as they are when it lands.
        write(&env, &p.join("docs").join("a.md"), b"a\n").await;
        ok(&env, &p, &ada, &["commit", "-m", "notes"]).await;
        ok(&env, &p, &ada, &["land"]).await;
        write(&env, &p.join("src").join("lib.rs"), b"pub fn two() {}\n").await;
        ok(&env, &p, &ada, &["commit", "-m", "two"]).await;

        // Waited for, it is active: its history copied.
        let set = [
            "region", "set", "code", "--folder", "src", "--read", "ada", "--wait", "--json",
        ];
        let set = doc(&ok(&env, &p, &ada, &set).await);
        assert_eq!(set["state"], "active", "{set}");
        assert!(set.get("progress").is_none(), "{set}");
        let text = ok(&env, &p, &ada, &["region", "show", "code"]).await;
        assert!(text.ends_with("state    active\n"), "{text}");
        // The log has the step, by no one.
        let log = doc(&ok(&env, &p, &ada, &["region", "log", "code", "--json"]).await);
        let changes = changes(&log);
        assert_eq!(changes.len(), 2, "{log}");
        assert_eq!(changes[0]["after"]["state"], "copying", "{log}");
        assert_eq!(changes[1]["by"], Value::Null, "{log}");
        assert_eq!(changes[1]["after"]["state"], "active", "{log}");
        let text = ok(&env, &p, &ada, &["region", "log", "code"]).await;
        assert!(
            text.lines().last().unwrap().ends_with("-  code is active"),
            "{text}"
        );

        // Not waited for, it says that the copy goes on.
        let set = ["region", "set", "notes", "--folder", "docs"];
        let text = ok(&env, &p, &ada, &set).await;
        assert!(text.contains("in the background"), "{text}");
        server.stop().await;
    });
}

#[test]
fn a_region_is_changed_only_by_an_admin_and_only_by_the_rules_of_regions() {
    on_loopback(|env, root, server| async move {
        let url = server.url();
        let ada = person(&root.join("home"), false);
        let p = root.join("p");
        mkdir(&env, &root).await;
        let admin = token_of(&env, &server.dir, "ada", Op::Admin).await;
        login(&env, &root, &ada, &url, &admin).await;
        published(&env, &p, &ada, &url).await;
        let set = ["region", "set", "hr", "--folder", "people", "--json"];
        ok(&env, &p, &ada, &set).await;

        // Over the folder of another; another folder for a region; a name no token can
        // carry: each refused, nothing changed.
        let other = ["region", "set", "people", "--folder", "people", "--json"];
        let refused = failed(
            &urd(&env, &p, &ada, &other).await,
            "rejected",
            Exit::Rejected,
        );
        assert_eq!(refused["details"]["reason"], "folder-taken", "{refused}");
        let moved = ["region", "set", "hr", "--folder", "staff", "--json"];
        let refused = failed(
            &urd(&env, &p, &ada, &moved).await,
            "rejected",
            Exit::Rejected,
        );
        assert_eq!(refused["details"]["reason"], "folder-fixed", "{refused}");
        assert_eq!(refused["details"]["path"], "people", "{refused}");
        let bad = [
            "region", "set", "hr", "--folder", "people", "--read", "a\tb", "--json",
        ];
        let refused = failed(&urd(&env, &p, &ada, &bad).await, "rejected", Exit::Rejected);
        assert_eq!(refused["details"]["reason"], "bad-user", "{refused}");
        let none = failed(
            &urd(&env, &p, &ada, &["region", "show", "pay", "--json"]).await,
            "no-such-region",
            Exit::Error,
        );
        assert_eq!(none["details"]["region"], "pay", "{none}");
        failed(
            &urd(&env, &p, &ada, &["region", "remove", "pay", "--json"]).await,
            "no-such-region",
            Exit::Error,
        );

        // A token that only writes reads the regions, and changes none.
        login(&env, &root, &ada, &url, &server.write).await;
        let listed = doc(&ok(&env, &p, &ada, &["region", "list", "--json"]).await);
        assert_eq!(listed["regions"], json!([hr(&[], &[])]), "{listed}");
        failed(&urd(&env, &p, &ada, &set).await, "denied", Exit::Rejected);
        failed(
            &urd(&env, &p, &ada, &["region", "remove", "hr", "--json"]).await,
            "denied",
            Exit::Rejected,
        );
        server.stop().await;
    });
}

#[test]
fn a_local_repository_has_no_regions_to_change() {
    on_loopback(|env, root, server| async move {
        let ada = person(&root.join("home"), false);
        let p = root.join("p");
        mkdir(&env, &p).await;
        ok(&env, &p, &ada, &["init"]).await;
        for line in [
            &["region", "list", "--json"][..],
            &["region", "set", "hr", "--folder", "people", "--json"],
            &["region", "show", "hr", "--json"],
            &["region", "log", "--json"],
            &["region", "remove", "hr", "--json"],
        ] {
            failed(&urd(&env, &p, &ada, line).await, "not-remote", Exit::Error);
        }
        server.stop().await;
    });
}
