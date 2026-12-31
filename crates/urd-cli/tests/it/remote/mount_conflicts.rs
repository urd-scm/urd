//! Conflicts a workspace holds, in a virtual working copy, as in a materialized one: a sync
//! in a mount has the server rebase the stack and hold what doesn't settle; the mount shows
//! the bytes a materialized clone writes, its status lists the conflicted paths apart, a
//! commit of them is refused, `urd resolve` settles them in the changeset that holds them,
//! and the stack lands. The daemon keeps its record of them across its restarts, and
//! finishes at its start a move a crash cut, its conflicts with it.
//!
//! They mount through the kernel, as the tests of `mounts` do, and are skipped or fail as
//! those are without `/dev/fuse` and `fusermount3`.

#![allow(
    clippy::disallowed_methods,
    reason = "the tests look at a mount through the kernel, as a program does"
)]

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;
use urd_cli::Exit;
use urd_engine::{RepoApi as _, WorkspaceName};
use urd_env::RealEnv;

use super::common::{ok, person, urd, urd_in};
use super::mounts::{Process, Vars, blocking, doc, failed, mounting, on_mounts, up, workspace_of};
use super::node::with;
use super::server::Running;
use crate::support::{mkdir, write};

/// The lines both sides start from.
const BASE: &[u8] = b"1\n2\n3\n4\n5\n";

/// What both working copies show at `notes.txt` once the sync held it.
const MARKERS: &[u8] =
    b"<<<<<<< ours\nuno\n||||||| base\n1\n=======\nONE\n>>>>>>> theirs\n2\n3\n4\n5\n";

/// The bytes of the file at `path`, read through the kernel; `None` if there is none.
async fn read(path: &Path) -> Option<Vec<u8>> {
    let path = path.to_path_buf();
    blocking(move || fs::read(path).ok()).await
}

/// Writes `bytes` at `path`, through the kernel.
async fn put(path: &Path, bytes: &[u8]) {
    let (path, bytes) = (path.to_path_buf(), bytes.to_vec());
    blocking(move || fs::write(path, bytes).unwrap()).await;
}

/// The conflicted paths of the document of a status, each with its kind, form and state.
fn listed(status: &Value) -> Vec<(String, String, String, String)> {
    status["conflicts"]
        .as_array()
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .map(|entry| {
            let word = |name: &str| entry[name].as_str().unwrap().to_owned();
            (word("path"), word("kind"), word("form"), word("state"))
        })
        .collect()
}

/// The conflicts of [`stacked`] once held, as a status lists them.
fn unresolved() -> Vec<(String, String, String, String)> {
    let entry = |path: &str, kind: &str, form: &str| {
        let words = [path, kind, form, "unresolved"].map(ToOwned::to_owned);
        (
            words[0].clone(),
            words[1].clone(),
            words[2].clone(),
            words[3].clone(),
        )
    };
    vec![
        entry("data.bin", "binary", "sides"),
        entry("notes.txt", "both-changed", "markers"),
    ]
}

/// A repository whose `main` holds `notes.txt` ([`BASE`]) and a binary file, published to
/// `server`; the materialized clone `a` changed both and landed; the virtual clone `b`,
/// mounted by the daemon whose folder `vars` names, changed both too and committed in its
/// workspace, not synced: the name of its workspace.
async fn stacked(env: &RealEnv, root: &Path, vars: &Vars, server: &Running) -> String {
    let url = server.url();
    let p = root.join("p");
    mkdir(env, &p).await;
    ok(env, &p, vars, &["init"]).await;
    write(env, &p.join("notes.txt"), BASE).await;
    write(env, &p.join("data.bin"), b"\0base").await;
    ok(env, &p, vars, &["commit", "-m", "one"]).await;
    ok(env, &p, vars, &["remote", "add", "origin", &url]).await;
    let token = server.write.as_str().as_bytes();
    let login = urd_in(env, &p, vars, &["login", "origin", "--token"], token).await;
    assert_eq!(login.exit, Exit::Ok, "{login:?}");
    ok(env, &p, vars, &["publish"]).await;
    let cloned = doc(&ok(env, root, vars, &["clone", &url, "b", "--json"]).await);
    let workspace = cloned["workspace"].as_str().unwrap().to_owned();
    let a = root.join("a");
    ok(env, root, vars, &["clone", "--materialized", &url, "a"]).await;
    write(env, &a.join("notes.txt"), b"ONE\n2\n3\n4\n5\n").await;
    write(env, &a.join("data.bin"), b"\0theirs").await;
    ok(env, &a, vars, &["commit", "-m", "theirs"]).await;
    ok(env, &a, vars, &["land"]).await;
    let b = root.join("b");
    put(&b.join("notes.txt"), b"uno\n2\n3\n4\n5\n").await;
    put(&b.join("data.bin"), b"\0ours").await;
    ok(env, &b, vars, &["commit", "-m", "ours"]).await;
    workspace
}

/// A materialized clone `m`, in `root`, of the workspace `workspace` of `server`: its top.
async fn materialized(
    env: &RealEnv,
    root: &Path,
    vars: &Vars,
    (server, workspace): (&Running, &str),
) -> PathBuf {
    let url = server.url();
    let line = [
        "clone",
        "--materialized",
        &url,
        "m",
        "--workspace",
        workspace,
    ];
    ok(env, root, vars, &line).await;
    root.join("m")
}

/// Checks that the working copy at `top` shows the conflicts of [`stacked`] as a
/// materialized working copy writes them.
async fn shows_them(top: &Path) {
    assert_eq!(read(&top.join("notes.txt")).await.as_deref(), Some(MARKERS));
    assert_eq!(read(&top.join("data.bin")).await, None);
    let ours = read(&top.join("data.bin.~ours")).await;
    assert_eq!(ours.as_deref(), Some(&b"\0ours"[..]));
    let theirs = read(&top.join("data.bin.~theirs")).await;
    assert_eq!(theirs.as_deref(), Some(&b"\0theirs"[..]));
}

#[test]
fn a_sync_in_a_mount_holds_conflicts_shown_listed_refused_and_resolved_as_in_a_checkout() {
    on_mounts("conflicts", |env, root, server| async move {
        let vars = person(&root.join("home"), false);
        let node = root.join("node");
        let daemon = mounting(&env, &node, &vars).await;
        let vars = with(&vars, &[("URD_NODE_DIR", &node)]);
        let workspace = stacked(&env, &root, &vars, &server).await;
        let b = root.join("b");

        // Onto a ref that is not there: refused, and nothing moves.
        let ran = urd(&env, &b, &vars, &["sync", "--onto", "nowhere", "--json"]).await;
        assert_eq!(doc(&ran.out)["code"], "no-such-reference", "{ran:?}");
        assert_eq!(
            read(&b.join("notes.txt")).await.unwrap(),
            b"uno\n2\n3\n4\n5\n"
        );

        // The server rebased the stack onto main, and held what didn't settle.
        let line = ["sync", "--onto", "main", "--json"];
        let synced = doc(&ok(&env, &b, &vars, &line).await);
        assert_eq!(synced["onto"], "main", "{synced}");
        assert_eq!(synced["held"].as_array().unwrap().len(), 2, "{synced}");
        let head = synced["to"].as_str().unwrap().to_owned();

        // The bytes a materialized clone of the workspace writes.
        shows_them(&b).await;
        let m = materialized(&env, &root, &vars, (&server, &workspace)).await;
        shows_them(&m).await;

        // Listed apart, as a checkout lists them: no change.
        let status = doc(&ok(&env, &b, &vars, &["status", "--json"]).await);
        assert_eq!(status["changes"], serde_json::json!([]), "{status}");
        assert_eq!(listed(&status), unresolved(), "{status}");
        let checkout = doc(&ok(&env, &m, &vars, &["status", "--json"]).await);
        assert_eq!(
            status["conflicts"], checkout["conflicts"],
            "{status} {checkout}"
        );
        let why = &status["conflicts"][1]["why"][0];
        assert_eq!(why["message"], "theirs", "{status}");
        let text = ok(&env, &b, &vars, &["status"]).await;
        assert!(
            text.contains("C  notes.txt  (conflict, both-changed"),
            "{text}"
        );
        assert!(text.contains("C  data.bin  (conflict, binary"), "{text}");

        // Settled in the file, another change beside: a commit of it refused.
        put(&b.join("notes.txt"), b"uno ONE\n2\n3\n4\n5\n").await;
        put(&b.join("other.txt"), b"other\n").await;
        let status = doc(&ok(&env, &b, &vars, &["status", "--json"]).await);
        assert_eq!(status["conflicts"][1]["state"], "resolved", "{status}");
        assert_eq!(status["changes"].as_array().unwrap().len(), 1, "{status}");
        let ran = urd(&env, &b, &vars, &["commit", "-m", "x", "--json"]).await;
        let refused = failed(&ran, "conflicted", Exit::Conflict);
        assert_eq!(
            refused["details"]["paths"],
            serde_json::json!(["notes.txt"])
        );
        let ran = urd(&env, &b, &vars, &["commit", "--amend", "--json"]).await;
        failed(&ran, "conflicted", Exit::Conflict);

        // What an agent reads first, with why the other side changed them.
        let list = doc(&ok(&env, &b, &vars, &["resolve", "--list", "--json"]).await);
        assert_eq!(list["schema"], "urd.conflicts.v1", "{list}");
        let text = &list["conflicts"][1];
        assert_eq!(text["path"], "notes.txt", "{list}");
        assert_eq!(text["changeset"], head.as_str(), "{list}");
        assert_eq!(text["state"], "resolved", "{list}");
        assert_eq!(text["why"][0]["message"], "theirs", "{list}");
        assert_eq!(text["hunks"][0]["theirs_text"], "ONE\n", "{list}");

        // A side taken, the other left as it is not named.
        let line = ["resolve", "--take", "theirs", "data.bin", "--json"];
        let left = failed(
            &urd(&env, &b, &vars, &line).await,
            "conflicts-left",
            Exit::Conflict,
        );
        assert_eq!(left["details"]["resolved"], serde_json::json!(["data.bin"]));
        assert_eq!(left["details"]["left"], serde_json::json!(["notes.txt"]));
        assert_eq!(
            read(&b.join("data.bin")).await.as_deref(),
            Some(&b"\0theirs"[..])
        );
        assert_eq!(read(&b.join("data.bin.~ours")).await, None);
        assert_eq!(read(&b.join("data.bin.~theirs")).await, None);
        let ran = urd(&env, &b, &vars, &["resolve", "kept.txt", "--json"]).await;
        assert_eq!(doc(&ran.out)["code"], "no-such-path", "{ran:?}");
        let resolved = doc(&ok(&env, &b, &vars, &["resolve", "--json"]).await);
        assert_eq!(resolved["schema"], "urd.resolve.v1", "{resolved}");
        assert_eq!(resolved["resolved"][0]["path"], "notes.txt", "{resolved}");
        assert_eq!(resolved["resolved"][0]["taken"], "file", "{resolved}");
        assert_eq!(resolved["left"], serde_json::json!([]), "{resolved}");
        let status = doc(&ok(&env, &b, &vars, &["status", "--json"]).await);
        assert_eq!(status.get("conflicts"), None, "{status}");
        assert_eq!(status["head"], resolved["head"], "{status}");
        assert_eq!(status["changes"][0]["path"], "other.txt", "{status}");
        let notes = read(&b.join("notes.txt")).await;
        assert_eq!(notes.as_deref(), Some(&b"uno ONE\n2\n3\n4\n5\n"[..]));

        // The stack lands as it is.
        ok(&env, &b, &vars, &["commit", "-m", "other"]).await;
        ok(&env, &b, &vars, &["land"]).await;
        let a = root.join("a");
        ok(&env, &a, &vars, &["switch", "--ref", "main"]).await;
        assert_eq!(
            fs::read(a.join("notes.txt")).unwrap(),
            b"uno ONE\n2\n3\n4\n5\n"
        );
        assert_eq!(fs::read(a.join("data.bin")).unwrap(), b"\0theirs");
        assert_eq!(fs::read(a.join("other.txt")).unwrap(), b"other\n");
        ok(&env, &root, &vars, &["unmount", "b", "--discard"]).await;
        daemon.stop().await;
    });
}

/// The record that the daemon of the folder `node` keeps of the working copy `id`.
fn record_of(node: &Path, id: &str) -> Value {
    let path = node.join("workspaces").join(id).join("record.json");
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

#[test]
fn a_mount_keeps_its_conflicts_across_restarts_and_finishes_a_move_a_crash_cut() {
    on_mounts("conflicts-crash", |env, root, server| async move {
        let home = root.join("home");
        let vars = person(&home, false);
        let node = root.join("node");
        let mut daemon = Process::start(&env, &node, &home).await;
        let vars = with(&vars, &[("URD_NODE_DIR", &node)]);
        let workspace = stacked(&env, &root, &vars, &server).await;
        let b = root.join("b");
        let id = workspace_of(&b).await;
        let before = doc(&ok(&env, &b, &vars, &["status", "--json"]).await);

        // The daemon dies once the server rebased the stack, before the mount moved: as
        // its move names in its record before it goes, the head, its tree, and the
        // conflicts there with why. A materialized clone of the workspace has the server
        // rebase it.
        daemon.kill();
        let m = materialized(&env, &root, &vars, (&server, &workspace)).await;
        ok(&env, &m, &vars, &["sync"]).await;
        // In the workspace, whose unlanded work only a call made in it reads.
        let name = WorkspaceName::new(&workspace).unwrap();
        let client = server.client().in_workspace(&name);
        let now = client.workspace(&name).await.unwrap().unwrap();
        let head = now.head.unwrap();
        let tree = client.root_tree(head).await.unwrap();
        let there = client.conflicts(head).await.unwrap();
        assert_eq!(there.len(), 2, "{there:?}");
        let lines: Vec<Value> = there
            .iter()
            .map(|kept| {
                let (path, conflict) = (&kept.path, kept.conflict);
                let why = if path.as_str() == "notes.txt" {
                    serde_json::json!([{
                        "changeset": "c".repeat(64),
                        "message": "theirs",
                        "author": "Ada <ada@example.com>",
                    }])
                } else {
                    serde_json::json!([])
                };
                serde_json::json!({
                    "path": path.as_str(),
                    "conflict": conflict.to_string(),
                    "why": why,
                })
            })
            .collect();
        let path = node.join("workspaces").join(&id).join("record.json");
        let mut record = record_of(&node, &id);
        record["pending"] = serde_json::json!({
            "changeset": head.to_string(),
            "root_tree": tree.to_string(),
            "version": now.version,
            "conflicts": lines,
        });
        fs::write(&path, serde_json::to_vec_pretty(&record).unwrap()).unwrap();

        // At its start, it finishes the move: the head, and its conflicts shown, with why
        // as its record says, or as the server keeps it where the record has none.
        daemon = Process::start(&env, &node, &home).await;
        up(&env, &node, &b).await;
        let status = doc(&ok(&env, &b, &vars, &["status", "--json"]).await);
        assert_ne!(status["head"], before["head"], "{status}");
        assert_eq!(status["head"], head.to_string().as_str(), "{status}");
        assert_eq!(listed(&status), unresolved(), "{status}");
        let kept = &status["conflicts"][1]["why"][0]["changeset"];
        assert_eq!(kept, "c".repeat(64).as_str(), "{status}");
        let asked = &status["conflicts"][0]["why"][0];
        assert_eq!(asked["message"], "theirs", "{status}");
        assert_ne!(asked["changeset"], "c".repeat(64).as_str(), "{status}");
        let list = doc(&ok(&env, &b, &vars, &["resolve", "--list", "--json"]).await);
        assert_eq!(list["conflicts"][0]["why"], status["conflicts"][0]["why"]);
        assert_eq!(status["changes"], serde_json::json!([]), "{status}");
        shows_them(&b).await;
        let record = record_of(&node, &id);
        assert!(record.get("pending").is_none_or(Value::is_null), "{record}");

        // Killed again, it keeps them, with why.
        put(&b.join("notes.txt"), b"uno ONE\n2\n3\n4\n5\n").await;
        ok(&env, &b, &vars, &["status"]).await;
        daemon.kill();
        daemon = Process::start(&env, &node, &home).await;
        up(&env, &node, &b).await;
        let status = doc(&ok(&env, &b, &vars, &["status", "--json"]).await);
        assert_eq!(status["conflicts"][0]["state"], "unresolved", "{status}");
        assert_eq!(status["conflicts"][1]["state"], "resolved", "{status}");
        let list = doc(&ok(&env, &b, &vars, &["resolve", "--list", "--json"]).await);
        assert_eq!(
            list["conflicts"][1]["why"][0]["message"], "theirs",
            "{list}"
        );
        ok(&env, &root, &vars, &["unmount", "b", "--discard"]).await;
        drop(daemon);
    });
}

/// Rewrites, with `change`, the record that the daemon of the folder `node` keeps of the
/// working copy `id`, behind its back.
fn rewrite(node: &Path, id: &str, change: impl FnOnce(&mut Value)) {
    let path = node.join("workspaces").join(id).join("record.json");
    let mut record = record_of(node, id);
    change(&mut record);
    fs::write(path, serde_json::to_vec_pretty(&record).unwrap()).unwrap();
}

/// What a status document, or a record, says of each conflict: its path, conflict, kind,
/// form and why.
fn said(conflicts: &Value) -> Vec<Value> {
    let fields = ["path", "conflict", "kind", "form", "why"];
    conflicts
        .as_array()
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .map(|entry| {
            let said = fields.map(|field| (field.to_owned(), entry[field].clone()));
            Value::Object(said.into_iter().collect())
        })
        .collect()
}

#[test]
fn a_mount_answers_the_conflicts_its_daemon_holds_and_keeps_on_disk_each_it_writes() {
    on_mounts("conflicts-held", |env, root, server| async move {
        let home = root.join("home");
        let vars = person(&home, false);
        let node = root.join("node");
        let mut daemon = Process::start(&env, &node, &home).await;
        let vars = with(&vars, &[("URD_NODE_DIR", &node)]);
        stacked(&env, &root, &vars, &server).await;
        let b = root.join("b");
        let id = workspace_of(&b).await;
        ok(&env, &b, &vars, &["sync", "--onto", "main"]).await;
        let before = doc(&ok(&env, &b, &vars, &["status", "--json"]).await);
        assert_eq!(listed(&before), unresolved(), "{before}");
        assert_eq!(
            said(&before["conflicts"]),
            said(&record_of(&node, &id)["conflicts"])
        );

        // The record changed behind the daemon's back: a status answers what it holds.
        rewrite(&node, &id, |record| {
            record["conflicts"][1]["why"][0]["message"] = "behind its back".into();
            record["conflicts"].as_array_mut().unwrap().remove(0);
        });
        let status = doc(&ok(&env, &b, &vars, &["status", "--json"]).await);
        assert_eq!(status["conflicts"], before["conflicts"], "{status}");

        // The resolved rule, as the file changes: its markers gone, back as shown, others.
        let edits: [(&[u8], &str); 4] = [
            (b"uno ONE\n2\n3\n4\n5\n", "resolved"),
            (MARKERS, "unresolved"),
            (
                b"<<<<<<< ours\nuno\n=======\nONE\n>>>>>>> theirs\n",
                "unresolved",
            ),
            (b"uno ONE\n2\n3\n4\n5\n", "resolved"),
        ];
        for (bytes, state) in edits {
            put(&b.join("notes.txt"), bytes).await;
            let status = doc(&ok(&env, &b, &vars, &["status", "--json"]).await);
            assert_eq!(status["conflicts"][1]["state"], state, "{status}");
            assert_eq!(status["conflicts"][0]["state"], "unresolved", "{status}");
        }

        // A write of the daemon's keeps on disk what it holds then, and holds what it wrote.
        let line = ["resolve", "--take", "theirs", "data.bin", "--json"];
        let ran = urd(&env, &b, &vars, &line).await;
        failed(&ran, "conflicts-left", Exit::Conflict);
        let status = doc(&ok(&env, &b, &vars, &["status", "--json"]).await);
        let kept = record_of(&node, &id);
        assert_eq!(
            said(&status["conflicts"]),
            said(&kept["conflicts"]),
            "{kept}"
        );
        assert_eq!(
            said(&status["conflicts"]),
            said(&before["conflicts"])[1..],
            "{status}"
        );
        assert_eq!(status["conflicts"][0]["state"], "resolved", "{status}");

        // Started again, it answers the record it finds, changed while it was stopped.
        daemon.kill();
        rewrite(&node, &id, |record| {
            record["conflicts"][0]["why"][0]["message"] = "while it was stopped".into();
        });
        daemon = Process::start(&env, &node, &home).await;
        up(&env, &node, &b).await;
        let again = doc(&ok(&env, &b, &vars, &["status", "--json"]).await);
        assert_eq!(
            said(&again["conflicts"]),
            said(&record_of(&node, &id)["conflicts"])
        );
        let why = &again["conflicts"][0]["why"][0]["message"];
        assert_eq!(why, "while it was stopped", "{again}");
        assert_eq!(again["conflicts"][0]["state"], "resolved", "{again}");
        assert_eq!(again["changes"], status["changes"], "{again}");
        ok(&env, &root, &vars, &["unmount", "b", "--discard"]).await;
        drop(daemon);
    });
}

#[test]
fn a_status_in_a_mount_asks_the_server_no_why_its_daemon_was_told_there_is_none() {
    on_mounts("conflicts-why", |env, root, server| async move {
        let vars = person(&root.join("home"), false);
        let node = root.join("node");
        let daemon = mounting(&env, &node, &vars).await;
        let vars = with(&vars, &[("URD_NODE_DIR", &node)]);
        let url = server.url();
        let p = root.join("p");
        mkdir(&env, &p).await;
        ok(&env, &p, &vars, &["init"]).await;
        // One more than a sync gives why for: the server keeps none for one.
        let many = urd_engine::MAX_CONTEXT_FILES + 1;
        let name = |index: usize| format!("w{index:03}.txt");
        for index in 0..many {
            write(&env, &p.join(name(index)), BASE).await;
        }
        ok(&env, &p, &vars, &["commit", "-m", "one"]).await;
        ok(&env, &p, &vars, &["remote", "add", "origin", &url]).await;
        let token = server.write.as_str().as_bytes();
        let login = urd_in(&env, &p, &vars, &["login", "origin", "--token"], token).await;
        assert_eq!(login.exit, Exit::Ok, "{login:?}");
        ok(&env, &p, &vars, &["publish"]).await;
        let (a, b) = (root.join("a"), root.join("b"));
        ok(&env, &root, &vars, &["clone", "--materialized", &url, "a"]).await;
        ok(&env, &root, &vars, &["clone", &url, "b"]).await;
        for index in 0..many {
            write(&env, &a.join(name(index)), b"ONE\n2\n3\n4\n5\n").await;
            put(&b.join(name(index)), b"uno\n2\n3\n4\n5\n").await;
        }
        ok(&env, &a, &vars, &["commit", "-m", "theirs"]).await;
        ok(&env, &a, &vars, &["land"]).await;
        ok(&env, &b, &vars, &["commit", "-m", "ours"]).await;
        let synced = doc(&ok(&env, &b, &vars, &["sync", "--json"]).await);
        assert_eq!(synced["held"].as_array().unwrap().len(), many, "{synced}");
        let before = doc(&ok(&env, &b, &vars, &["status", "--json"]).await);
        let conflicts = before["conflicts"].as_array().unwrap();
        let without = conflicts.iter().filter(|entry| entry.get("why").is_none());
        assert_eq!(without.count(), 1, "{before}");

        // The server gone, a status answers the same, and says nothing is unknown.
        server.stop().await;
        let ran = urd(&env, &b, &vars, &["status", "--json"]).await;
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
        assert_eq!(ran.err, "", "{ran:?}");
        let status = doc(&ran.out);
        assert_eq!(status["conflicts"], before["conflicts"], "{status}");
        ok(&env, &root, &vars, &["unmount", "b", "--discard"]).await;
        daemon.stop().await;
    });
}

/// The times of 11 runs of `urd status` in each of `tops`, taken in turns, after one run
/// in each not timed: what runs meanwhile, on the machine or in the test's server, weighs
/// on both alike.
async fn timed_status(
    env: &RealEnv,
    tops: [&Path; 2],
    vars: &Vars,
) -> [Vec<std::time::Duration>; 2] {
    for top in tops {
        ok(env, top, vars, &["status"]).await;
    }
    let mut times = [Vec::with_capacity(11), Vec::with_capacity(11)];
    for _ in 0..11 {
        for (top, times) in tops.iter().zip(&mut times) {
            let start = std::time::Instant::now();
            ok(env, top, vars, &["status"]).await;
            times.push(start.elapsed());
        }
    }
    times
}

/// The median, fastest and slowest of `times`.
fn spread(mut times: Vec<std::time::Duration>) -> String {
    times.sort();
    format!(
        "median {:?}, fastest {:?}, slowest {:?}",
        times[times.len() / 2],
        times[0],
        times[times.len() - 1]
    )
}

/// The path of the `index`th of the 300 files of the speed test, under `top`.
fn many(top: &Path, index: usize) -> PathBuf {
    top.join(format!("dir{}", index % 10))
        .join(format!("file{index}"))
}

/// The times of `urd status` in the mount `b` of the speed test holding its 300 files as
/// conflicts against `c`, on `main`, holding none: `a`, a materialized clone, landed a
/// change of each on `main` and `b` committed another before it synced. Its conflicts
/// resolved, `b` lands, in round `round`.
async fn status_of_many(
    env: &RealEnv,
    [a, b, c]: [&Path; 3],
    vars: &Vars,
    round: usize,
) -> [Vec<std::time::Duration>; 2] {
    let text = |side: &str, index: usize| format!("{side}{round} {index}\n").into_bytes();
    ok(env, a, vars, &["sync"]).await;
    for index in 0..300 {
        write(env, &many(a, index), &text("a", index)).await;
    }
    ok(env, a, vars, &["commit", "-m", "theirs"]).await;
    ok(env, a, vars, &["land"]).await;
    for index in 0..300 {
        put(&many(b, index), &text("b", index)).await;
    }
    ok(env, b, vars, &["commit", "-m", "ours"]).await;
    let synced = doc(&ok(env, b, vars, &["sync", "--json"]).await);
    assert_eq!(synced["held"].as_array().unwrap().len(), 300, "{synced}");
    ok(env, c, vars, &["sync"]).await;
    let times = timed_status(env, [b, c], vars).await;
    for index in 0..300 {
        put(&many(b, index), &text("ab", index)).await;
    }
    ok(env, b, vars, &["resolve"]).await;
    ok(env, b, vars, &["land"]).await;
    times
}

/// The times, in a virtual working copy, of `urd resolve` of 3 conflicted files against
/// `urd commit --amend` of the same 3 files, and of `urd status` of the mount holding the 3
/// conflicts against another mount of the same daemon, on `main`, holding none; then of the
/// first, its conflicts resolved, against the other again, which tells what the first costs
/// with no conflict. 9 rounds, each a land on `main` and a sync that holds the 3 files as
/// conflicts; then 9 rounds of `urd status` of the first holding 300 conflicts against the
/// other ([`status_of_many`]). Printed, not asserted, as a shared machine gives times that
/// vary. Run it in a release build:
///
/// ```sh
/// cargo test --release -p urd-cli --test it remote::mount_conflicts::mount_resolve_speed -- --ignored --nocapture
/// ```
#[test]
#[ignore = "a measurement: run it in a release build, with --nocapture"]
fn mount_resolve_speed_of_three_files_against_an_amend_and_status_with_and_without() {
    on_mounts("conflicts-speed", |env, root, server| async move {
        let vars = person(&root.join("home"), false);
        let node = root.join("node");
        let daemon = mounting(&env, &node, &vars).await;
        let vars = with(&vars, &[("URD_NODE_DIR", &node)]);
        let url = server.url();
        let p = root.join("p");
        mkdir(&env, &p).await;
        ok(&env, &p, &vars, &["init"]).await;
        let names = ["f0", "f1", "f2"];
        for name in names {
            write(&env, &p.join(name), BASE).await;
        }
        for index in 0..300 {
            let line = format!("the file {index}\n");
            write(&env, &many(&p, index), line.as_bytes()).await;
        }
        ok(&env, &p, &vars, &["commit", "-m", "one"]).await;
        ok(&env, &p, &vars, &["remote", "add", "origin", &url]).await;
        let token = server.write.as_str().as_bytes();
        let login = urd_in(&env, &p, &vars, &["login", "origin", "--token"], token).await;
        assert_eq!(login.exit, Exit::Ok, "{login:?}");
        ok(&env, &p, &vars, &["publish"]).await;
        let (a, b, c) = (root.join("a"), root.join("b"), root.join("c"));
        ok(&env, &root, &vars, &["clone", "--materialized", &url, "a"]).await;
        ok(&env, &root, &vars, &["clone", &url, "b"]).await;
        ok(&env, &root, &vars, &["clone", &url, "c"]).await;
        let (mut resolves, mut amends) = (Vec::new(), Vec::new());
        let (mut holding, mut settled) = (Vec::new(), Vec::new());
        let (mut after, mut beside) = (Vec::new(), Vec::new());
        for round in 0..9 {
            let text = |side: &str| format!("{side}{round}\n2\n3\n4\n5\n").into_bytes();
            ok(&env, &a, &vars, &["sync"]).await;
            for name in names {
                write(&env, &a.join(name), &text("a")).await;
            }
            ok(&env, &a, &vars, &["commit", "-m", "theirs"]).await;
            ok(&env, &a, &vars, &["land"]).await;
            for name in names {
                put(&b.join(name), &text("b")).await;
            }
            ok(&env, &b, &vars, &["commit", "-m", "ours"]).await;
            let synced = doc(&ok(&env, &b, &vars, &["sync", "--json"]).await);
            assert_eq!(synced["held"].as_array().unwrap().len(), 3, "{synced}");
            ok(&env, &c, &vars, &["sync"]).await;
            let [with, without] = timed_status(&env, [&b, &c], &vars).await;
            holding.extend(with);
            settled.extend(without);

            for name in names {
                put(&b.join(name), &text("ab")).await;
            }
            let start = std::time::Instant::now();
            ok(&env, &b, &vars, &["resolve", "f0", "f1", "f2"]).await;
            resolves.push(start.elapsed());
            let [with, without] = timed_status(&env, [&b, &c], &vars).await;
            after.extend(with);
            beside.extend(without);
            for name in names {
                put(&b.join(name), &text("abc")).await;
            }
            let start = std::time::Instant::now();
            ok(&env, &b, &vars, &["commit", "--amend", "f0", "f1", "f2"]).await;
            amends.push(start.elapsed());
            ok(&env, &b, &vars, &["land"]).await;
        }
        println!("mount: resolve of 3 files: {}", spread(resolves));
        println!("mount: amend of 3 files: {}", spread(amends));
        println!("mount: status holding 3 conflicts: {}", spread(holding));
        println!("mount: status holding none: {}", spread(settled));
        println!("mount: status resolved: {}", spread(after));
        println!("mount: status of the other beside: {}", spread(beside));
        let (mut holding, mut settled) = (Vec::new(), Vec::new());
        for round in 0..9 {
            let [with, without] = status_of_many(&env, [&a, &b, &c], &vars, round).await;
            holding.extend(with);
            settled.extend(without);
        }
        println!("mount: status holding 300 conflicts: {}", spread(holding));
        println!("mount: status holding none: {}", spread(settled));
        ok(&env, &root, &vars, &["unmount", "b", "--discard"]).await;
        ok(&env, &root, &vars, &["unmount", "c", "--discard"]).await;
        daemon.stop().await;
    });
}
