//! Conflicts a workspace holds, in a materialized working copy: a file both sides changed
//! written with its sides between markers, a binary one as its sides beside it; listed apart
//! by `urd status`, with why the other side changed them as the server keeps it for every
//! working copy of the workspace, and refused by `urd commit` until resolved; and the ref
//! `urd sync` has the server rebase onto.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;

use serde_json::Value;
use urd_auth::Token;
use urd_cli::Exit;
use urd_engine::{RepoApi as _, WorkspaceName};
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

/// Two clones `a` and `b` of a repository whose `main` holds `notes.txt` ([`BASE`]) and a
/// binary file: `a` changed both and landed, `b` changed both too and committed in its
/// workspace, `ada-b`; then `urd sync` in `b` had the server rebase it onto `main`, holding
/// both files as conflicts, and moved `b` there: its answer.
async fn conflicted<E: Env>(env: &E, root: &Path, vars: &Vars, server: &Running) -> Value {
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

    let synced = doc(&ok(env, &b, vars, &["sync", "--json"]).await);
    // The server rebased the workspace onto main, and held what didn't settle.
    assert_eq!(synced["onto"], "main", "{synced}");
    assert_eq!(synced["action"], "forward", "{synced}");
    let held: Vec<(&str, &str)> = synced["held"]
        .as_array()
        .unwrap_or_else(|| panic!("{synced}"))
        .iter()
        .map(|held| {
            (
                held["path"].as_str().unwrap(),
                held["kind"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        held,
        [("data.bin", "binary"), ("notes.txt", "both-changed")]
    );
    synced
}

/// Checks that the head of the working copy `b` of [`conflicted`] marks its conflicted
/// paths in `urd show` and `urd diff`, never skipping them.
async fn marked<E: Env>(env: &E, b: &Path, vars: &Vars) {
    // The head's changeset holds both: marked in a comparison, never skipped.
    let shown = doc(&ok(env, b, vars, &["show", "--json"]).await);
    let marked: Vec<&str> = shown["conflicted"]
        .as_array()
        .unwrap_or_else(|| panic!("{shown}"))
        .iter()
        .map(|entry| entry["path"].as_str().unwrap())
        .collect();
    assert_eq!(marked, ["data.bin", "notes.txt"]);
    assert!(
        shown["conflicted"][1]["now"]["conflict"].is_string(),
        "{shown}"
    );
    assert_eq!(shown["conflicted"][1]["was"]["kind"], "regular", "{shown}");
    let line = ["diff", "--from", "ref#main", "--to", "@", "--json"];
    let compared = doc(&ok(env, b, vars, &line).await);
    assert_eq!(compared["conflicted"], shown["conflicted"], "{compared}");
    let text = ok(env, b, vars, &["show"]).await;
    assert!(text.contains("Conflicted path a/notes.txt ("), "{text}");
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

        marked(&env, &b, &vars).await;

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

        // One side taken, the markers put back: one conflict left.
        let markers = written[Path::new("notes.txt")].clone();
        write(&env, &b.join("notes.txt"), &markers).await;
        let line = ["resolve", "--take", "ours", "data.bin", "--json"];
        let ran = urd(&env, &b, &vars, &line).await;
        assert_eq!(ran.exit, Exit::Conflict, "{ran:?}");
        let left = doc(&ran.out);
        assert_eq!(left["code"], "conflicts-left", "{left}");
        assert_eq!(left["details"]["resolved"], serde_json::json!(["data.bin"]));
        assert_eq!(left["details"]["left"], serde_json::json!(["notes.txt"]));
        let now = files(&env, &b).await;
        assert_eq!(now[Path::new("data.bin")], b"\0ours");
        assert!(!now.contains_key(Path::new("data.bin.~ours")), "{now:?}");
        assert!(!now.contains_key(Path::new("data.bin.~theirs")), "{now:?}");
        // Taken as it is, markers and all.
        let resolved = doc(&ok(&env, &b, &vars, &["resolve", "--force", "--json"]).await);
        assert_eq!(resolved["resolved"][0]["path"], "notes.txt", "{resolved}");
        assert_eq!(resolved["left"], serde_json::json!([]), "{resolved}");
        let status = doc(&ok(&env, &b, &vars, &["status", "--json"]).await);
        assert_eq!(status.get("conflicts"), None, "{status}");
        assert_eq!(status["changes"], serde_json::json!([]), "{status}");
        assert_eq!(files(&env, &b).await[Path::new("notes.txt")], markers);
        server.stop().await;
    });
}

#[test]
fn urd_resolve_lists_the_conflicts_with_their_context_amends_their_changeset_and_lands() {
    on_loopback(|env, root, server| async move {
        let vars = person(&root.join("home"), false);
        let synced = conflicted(&env, &root, &vars, &server).await;
        let b = root.join("b");
        let head = synced["to"].as_str().unwrap().to_owned();

        // What an agent reads to resolve them: the context the sync answered.
        let list = doc(&ok(&env, &b, &vars, &["resolve", "--list", "--json"]).await);
        assert_eq!(list["schema"], "urd.conflicts.v1", "{list}");
        let conflicts = list["conflicts"].as_array().unwrap();
        assert_eq!(conflicts.len(), 2, "{list}");
        let (binary, text) = (&conflicts[0], &conflicts[1]);
        assert_eq!(binary["path"], "data.bin");
        assert_eq!(binary["form"], "sides");
        assert_eq!(binary["hunks"], serde_json::json!([]));
        assert_eq!(text["path"], "notes.txt");
        assert_eq!(text["changeset"], head.as_str(), "{text}");
        assert_eq!(text["state"], "unresolved");
        assert!(text["base"]["content"].is_string(), "{text}");
        assert_eq!(
            text["hunks"],
            serde_json::json!([{
                "base": [0, 1],
                "ours": [0, 1],
                "theirs": [0, 1],
                "ours_text": "uno\n",
                "theirs_text": "ONE\n",
                "cut": false,
            }]),
            "{text}"
        );
        assert_eq!(text["why"][0]["message"], "theirs", "{text}");
        let listed = ok(&env, &b, &vars, &["resolve", "--list"]).await;
        assert!(listed.contains("notes.txt"), "{listed}");
        assert!(listed.contains("theirs"), "{listed}");

        // Markers left: nothing taken.
        let ran = urd(&env, &b, &vars, &["resolve", "--json"]).await;
        assert_eq!(ran.exit, Exit::Conflict, "{ran:?}");
        let left = doc(&ran.out);
        assert_eq!(left["code"], "conflicts-left", "{left}");
        assert_eq!(left["details"]["resolved"], serde_json::json!([]));
        assert_eq!(
            left["details"]["left"],
            serde_json::json!(["data.bin", "notes.txt"])
        );

        write(&env, &b.join("notes.txt"), b"uno ONE\n2\n3\n4\n5\n").await;
        // The other, though settled in its file, is still left until named.
        let ran = urd(
            &env,
            &b,
            &vars,
            &["resolve", "--take", "theirs", "data.bin"],
        )
        .await;
        assert_eq!(ran.exit, Exit::Conflict, "{ran:?}");
        assert!(ran.err.contains("notes.txt"), "{ran:?}");
        let ran = urd(&env, &b, &vars, &["resolve", "kept.txt", "--json"]).await;
        assert_eq!(doc(&ran.out)["code"], "no-such-path", "{ran:?}");
        let resolved = doc(&ok(&env, &b, &vars, &["resolve", "--json"]).await);
        assert_eq!(resolved["schema"], "urd.resolve.v1", "{resolved}");
        assert_eq!(resolved["resolved"][0]["path"], "notes.txt", "{resolved}");
        // The changeset that held it, as the side taken before left it.
        let holder = &resolved["resolved"][0]["changeset"];
        assert_eq!(&resolved["amended"][0]["old"], holder, "{resolved}");
        assert_ne!(holder, head.as_str(), "{resolved}");
        let list = doc(&ok(&env, &b, &vars, &["resolve", "--list", "--json"]).await);
        assert_eq!(list["conflicts"], serde_json::json!([]), "{list}");
        let now = files(&env, &b).await;
        assert_eq!(now[Path::new("data.bin")], b"\0theirs");
        assert_eq!(now[Path::new("notes.txt")], b"uno ONE\n2\n3\n4\n5\n");

        ok(&env, &b, &vars, &["land"]).await;
        let a = root.join("a");
        ok(&env, &a, &vars, &["switch", "--ref", "main"]).await;
        let landed = files(&env, &a).await;
        assert_eq!(landed[Path::new("notes.txt")], b"uno ONE\n2\n3\n4\n5\n");
        assert_eq!(landed[Path::new("data.bin")], b"\0theirs");
        server.stop().await;
    });
}

#[test]
fn another_working_copy_of_the_workspace_reads_why_from_the_server() {
    on_loopback(|env, root, server| async move {
        let vars = person(&root.join("home"), false);
        let synced = conflicted(&env, &root, &vars, &server).await;
        let workspace = synced["workspace"].as_str().unwrap();
        let url = server.url();

        // Another working copy of the same workspace, which held nothing itself: why the
        // other side changed each path is what the first one's sync kept on the server.
        let line = [
            "clone",
            "--materialized",
            "--workspace",
            workspace,
            &url,
            "c",
        ];
        ok(&env, &root, &vars, &line).await;
        let c = root.join("c");
        let list = doc(&ok(&env, &c, &vars, &["resolve", "--list", "--json"]).await);
        let conflicts = list["conflicts"].as_array().unwrap();
        let whys: Vec<(&str, &str)> = conflicts
            .iter()
            .map(|entry| {
                (
                    entry["path"].as_str().unwrap(),
                    entry["why"][0]["message"].as_str().unwrap_or("none"),
                )
            })
            .collect();
        assert_eq!(whys, [("data.bin", "theirs"), ("notes.txt", "theirs")]);
        let first = &conflicts[1]["why"][0];
        assert_eq!(first["author"], "Ada Lovelace <ada@example.com>", "{list}");
        assert_eq!(conflicts[1]["why"].as_array().unwrap().len(), 1, "{list}");
        let listed = ok(&env, &c, &vars, &["resolve", "--list"]).await;
        assert!(listed.contains("theirs changed it in"), "{listed}");

        // A status says it too, in both working copies.
        for top in [&c, &root.join("b")] {
            let status = doc(&ok(&env, top, &vars, &["status", "--json"]).await);
            assert_eq!(
                status["conflicts"][1]["why"][0]["message"], "theirs",
                "{status}"
            );
        }
        let text = ok(&env, &c, &vars, &["status"]).await;
        assert!(text.contains("theirs changed it in"), "{text}");

        // Once resolved there, the other one lists it no more, nor its why: the other keeps
        // its own, which the amend carried to the new head.
        let line = ["resolve", "--take", "theirs", "data.bin"];
        let ran = urd(&env, &c, &vars, &line).await;
        assert_eq!(ran.exit, Exit::Conflict, "{ran:?}");
        ok(&env, &root.join("b"), &vars, &["sync"]).await;
        let list = doc(&ok(
            &env,
            &root.join("b"),
            &vars,
            &["resolve", "--list", "--json"],
        )
        .await);
        let paths: Vec<&str> = list["conflicts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["path"].as_str().unwrap())
            .collect();
        assert_eq!(paths, ["notes.txt"], "{list}");
        assert_eq!(
            list["conflicts"][0]["why"][0]["message"], "theirs",
            "{list}"
        );
        server.stop().await;
    });
}

#[test]
fn urd_sync_onto_a_ref_rebases_there_and_refuses_a_ref_that_is_not_there() {
    on_loopback(|env, root, server| async move {
        let vars = person(&root.join("home"), false);
        let url = server.url();
        mkdir(&env, &root).await;
        login(&env, &root, &vars, &url, &server.write).await;
        let p = root.join("p");
        mkdir(&env, &p).await;
        ok(&env, &p, &vars, &["init"]).await;
        write(&env, &p.join("notes.txt"), BASE).await;
        ok(&env, &p, &vars, &["commit", "-m", "one"]).await;
        ok(&env, &p, &vars, &["remote", "add", "origin", &url]).await;
        ok(&env, &p, &vars, &["publish"]).await;
        let client = server.client();
        let main = urd_engine::RefName::new("main").unwrap();
        let release = urd_engine::RefName::new("release").unwrap();
        let one = client.reference(&main).await.unwrap().unwrap().head;
        client
            .make_ref(&release, one, urd_engine::RefRules::default())
            .await
            .unwrap();

        // A fix lands on `release`, and work is committed in another workspace.
        let (a, b) = (root.join("a"), root.join("b"));
        ok(&env, &root, &vars, &["clone", "--materialized", &url, "a"]).await;
        ok(&env, &root, &vars, &["clone", "--materialized", &url, "b"]).await;
        write(&env, &a.join("fix.txt"), b"fix\n").await;
        ok(&env, &a, &vars, &["commit", "-m", "fix"]).await;
        ok(&env, &a, &vars, &["land", "--onto", "release"]).await;
        let fixed = client.reference(&release).await.unwrap().unwrap().head;
        write(&env, &b.join("work.txt"), b"work\n").await;
        ok(&env, &b, &vars, &["commit", "-m", "work"]).await;

        // A ref that is not there: refused, and nothing moves.
        let ran = urd(&env, &b, &vars, &["sync", "--onto", "nowhere", "--json"]).await;
        assert_eq!(ran.exit, Exit::Error, "{ran:?}");
        let refused = doc(&ran.out);
        assert_eq!(refused["code"], "no-such-reference", "{refused}");
        assert!(!files(&env, &b).await.contains_key(Path::new("fix.txt")));

        // Onto `release`: the server rebases the workspace there, and says so.
        let synced = doc(&ok(&env, &b, &vars, &["sync", "--onto", "release", "--json"]).await);
        assert_eq!(synced["onto"], "release", "{synced}");
        assert_eq!(synced["action"], "forward", "{synced}");
        let now = files(&env, &b).await;
        assert_eq!(now[Path::new("fix.txt")], b"fix\n");
        assert_eq!(now[Path::new("work.txt")], b"work\n");
        let head: urd_types::id::ChangesetId = synced["to"].as_str().unwrap().parse().unwrap();
        // Asked in the workspace, whose work only it reads until it lands.
        let workspace = WorkspaceName::new(synced["workspace"].as_str().unwrap()).unwrap();
        let inside = client.in_workspace(&workspace);
        assert!(inside.is_ancestor(fixed, head).await.unwrap());
        let text = ok(&env, &b, &vars, &["sync", "--onto", "release"]).await;
        assert!(text.contains("up to date"), "{text}");
        // Without it, onto `main`, which holds nothing the stack lacks.
        let synced = doc(&ok(&env, &b, &vars, &["sync", "--json"]).await);
        assert_eq!(synced.get("onto"), None, "{synced}");
        assert_eq!(synced["action"], "up-to-date", "{synced}");

        // A working copy that follows a ref has no stack to rebase.
        let line = ["clone", "--materialized", "--ref", "main", &url, "m"];
        ok(&env, &root, &vars, &line).await;
        let line = ["sync", "--onto", "release", "--json"];
        let ran = urd(&env, &root.join("m"), &vars, &line).await;
        assert_eq!(doc(&ran.out)["code"], "usage", "{ran:?}");
        server.stop().await;
    });
}

/// The time of `urd resolve` of 3 conflicted files against that of `urd commit --amend` of
/// the same 3 files, in a working copy of a server on the loopback: the medians of 9 rounds,
/// each a land on `main` and a sync that holds the 3 files as conflicts. Printed, not
/// asserted, as a shared machine gives times that vary. Run it in a release build:
///
/// ```sh
/// cargo test --release -p urd-cli --test it remote::conflicts::resolve_speed -- --ignored --nocapture
/// ```
#[test]
#[ignore = "a measurement: run it in a release build, with --nocapture"]
#[allow(clippy::disallowed_methods, reason = "a measurement on the real clock")]
fn resolve_speed_of_three_files_against_an_amend() {
    on_loopback(|env, root, server| async move {
        let vars = person(&root.join("home"), false);
        let url = server.url();
        login(&env, &root, &vars, &url, &server.write).await;
        let p = root.join("p");
        mkdir(&env, &p).await;
        ok(&env, &p, &vars, &["init"]).await;
        let names = ["f0", "f1", "f2"];
        for name in names {
            write(&env, &p.join(name), BASE).await;
        }
        ok(&env, &p, &vars, &["commit", "-m", "one"]).await;
        ok(&env, &p, &vars, &["remote", "add", "origin", &url]).await;
        ok(&env, &p, &vars, &["publish"]).await;
        let (a, b) = (root.join("a"), root.join("b"));
        ok(&env, &root, &vars, &["clone", "--materialized", &url, "a"]).await;
        ok(&env, &root, &vars, &["clone", "--materialized", &url, "b"]).await;
        let (mut resolves, mut amends) = (Vec::new(), Vec::new());
        for round in 0..9 {
            let text = |side: &str| format!("{side}{round}\n2\n3\n4\n5\n").into_bytes();
            ok(&env, &a, &vars, &["sync"]).await;
            for name in names {
                write(&env, &a.join(name), &text("a")).await;
            }
            ok(&env, &a, &vars, &["commit", "-m", "theirs"]).await;
            ok(&env, &a, &vars, &["land"]).await;
            for name in names {
                write(&env, &b.join(name), &text("b")).await;
            }
            ok(&env, &b, &vars, &["commit", "-m", "ours"]).await;
            let synced = doc(&ok(&env, &b, &vars, &["sync", "--json"]).await);
            assert_eq!(synced["held"].as_array().unwrap().len(), 3, "{synced}");

            for name in names {
                write(&env, &b.join(name), &text("ab")).await;
            }
            let start = std::time::Instant::now();
            ok(&env, &b, &vars, &["resolve", "f0", "f1", "f2"]).await;
            resolves.push(start.elapsed());
            for name in names {
                write(&env, &b.join(name), &text("abc")).await;
            }
            let start = std::time::Instant::now();
            ok(&env, &b, &vars, &["commit", "--amend", "f0", "f1", "f2"]).await;
            amends.push(start.elapsed());
            ok(&env, &b, &vars, &["land"]).await;
        }
        for (what, times) in [("resolve", &mut resolves), ("amend", &mut amends)] {
            times.sort();
            println!(
                "{what} of 3 files: median {:?}, fastest {:?}, slowest {:?}",
                times[times.len() / 2],
                times[0],
                times[times.len() - 1]
            );
        }
        server.stop().await;
    });
}
