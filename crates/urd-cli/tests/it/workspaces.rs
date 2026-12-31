//! Workspaces of a local repository: made, listed, shown, logged and deleted; the working
//! copy switched between them, refused over changes, with exactly the files of the new head
//! after; `urd undo` and `urd restore` with the files following; and a ref promoted,
//! forward only, a lost race answered with the ref as it is.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::Value;
use support::spy::{Spy, Trick};
use support::{Ran, identity, in_sim, init, remove, snapshot, symlink, urd, write};
use urd_cli::commands::promote;
use urd_cli::repo;
use urd_cli::repository::Location;
use urd_cli::{Code, Exit};
use urd_engine::{Moves, RefName, RefRules, RepoApi};
use urd_env::sim::SimEnv;
use urd_env::{EntryKind, Env, Fs};

/// Runs `args` in `/w` as Ada, and checks that it succeeded.
async fn ok(env: &SimEnv, args: &[&str]) -> String {
    let ran = urd(env, Path::new("/w"), &identity(), args).await;
    assert_eq!(ran.exit, Exit::Ok, "urd {args:?}: {ran:?}");
    ran.out
}

/// Runs `args` in `/w` as Ada.
async fn ran(env: &SimEnv, args: &[&str]) -> Ran {
    urd(env, Path::new("/w"), &identity(), args).await
}

/// The document `json`.
fn doc(json: &str) -> Value {
    serde_json::from_str(json).unwrap_or_else(|error| panic!("{error}: {json}"))
}

/// Checks that `ran` failed as a program reads it, with `code` and `exit`.
fn failed(ran: &Ran, code: &str, exit: Exit) -> Value {
    assert_eq!(ran.exit, exit, "{ran:?}");
    let found = doc(&ran.out);
    assert_eq!(found["code"], code, "{ran:?}");
    found
}

/// The files of the working copy `/w`, without the repository's own directory.
async fn files(env: &SimEnv) -> BTreeMap<PathBuf, Vec<u8>> {
    snapshot(env, Path::new("/w"))
        .await
        .into_iter()
        .filter(|(path, _)| !path.starts_with(".urd"))
        .collect()
}

/// The names of the workspaces of the document of `urd ws list`.
fn names(listed: &Value) -> Vec<String> {
    listed["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["name"].as_str().unwrap().to_owned())
        .collect()
}

/// The head of the working copy, whole.
async fn head(env: &SimEnv) -> String {
    doc(&ok(env, &["show", "--json"]).await)["changeset"]["id"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[test]
fn workspaces_are_made_listed_shown_logged_and_deleted() {
    in_sim(|env: SimEnv| async move {
        init(&env, Path::new("/w")).await;
        write(&env, Path::new("/w/README"), b"one\n").await;
        ok(&env, &["commit", "-m", "one"]).await;
        let one = head(&env).await;

        // The working copy follows `default`, which the repository started with.
        let shown = doc(&ok(&env, &["ws", "show", "--json"]).await);
        assert_eq!(shown["schema"], "urd.ws-show.v1", "{shown}");
        assert_eq!(shown["name"], "default", "{shown}");
        assert_eq!(shown["owner"], Value::Null, "{shown}");
        assert_eq!(shown["head"], one.as_str(), "{shown}");
        assert_eq!(shown["followed"], true, "{shown}");

        // A new one, Ada's, at the head of the working copy.
        let made = doc(&ok(&env, &["ws", "new", "topic", "--json"]).await);
        assert_eq!(made["schema"], "urd.ws-new.v1", "{made}");
        assert_eq!(made["owner"], "Ada Lovelace", "{made}");
        assert_eq!(made["head"], one.as_str(), "{made}");
        assert_eq!(made["base"], one.as_str(), "{made}");
        let text = ok(&env, &["ws", "new", "empty", "--from", &one]).await;
        assert!(text.starts_with("made empty at "), "{text}");
        failed(
            &ran(&env, &["ws", "new", "topic", "--json"]).await,
            "workspace-exists",
            Exit::Error,
        );
        failed(
            &ran(&env, &["ws", "new", "other", "--from", "nowhere", "--json"]).await,
            Code::UnknownRevision.as_str(),
            Exit::Error,
        );

        // Listed, all or Ada's own, in pages.
        let listed = doc(&ok(&env, &["ws", "list", "--json"]).await);
        assert_eq!(names(&listed), ["default", "empty", "topic"], "{listed}");
        assert_eq!(listed["followed"], "default", "{listed}");
        let mine = doc(&ok(&env, &["ws", "list", "--mine", "--json"]).await);
        assert_eq!(names(&mine), ["empty", "topic"], "{mine}");
        let page = doc(&ok(
            &env,
            &["ws", "list", "--limit", "1", "--after", "default", "--json"],
        )
        .await);
        assert_eq!(
            (names(&page), &page["more"]),
            (vec!["empty".to_owned()], &Value::Bool(true))
        );
        let text = ok(&env, &["ws", "list"]).await;
        let marked: Vec<&str> = text.lines().filter(|line| line.starts_with('*')).collect();
        assert_eq!(marked.len(), 1, "{text}");
        assert!(marked[0].contains("default"), "{text}");

        // The log of `default`: made with the repository, then the commit.
        let logged = doc(&ok(&env, &["ws", "log", "--json"]).await);
        let causes: Vec<&str> = logged["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["cause"].as_str().unwrap())
            .collect();
        assert_eq!(causes, ["created", "made"], "{logged}");
        assert_eq!(logged["entries"][0]["after"], one.as_str(), "{logged}");
        let text = ok(&env, &["ws", "log", "topic"]).await;
        assert!(text.contains("made"), "{text}");

        // Deleted, but not the one followed.
        failed(
            &ran(&env, &["ws", "delete", "default", "--json"]).await,
            "followed",
            Exit::Error,
        );
        let deleted = doc(&ok(&env, &["ws", "delete", "topic", "--json"]).await);
        assert_eq!(deleted["name"], "topic", "{deleted}");
        let listed = doc(&ok(&env, &["ws", "list", "--json"]).await);
        assert_eq!(names(&listed), ["default", "empty"], "{listed}");
        failed(
            &ran(&env, &["ws", "show", "topic", "--json"]).await,
            "no-such-workspace",
            Exit::Error,
        );
        failed(
            &ran(&env, &["ws", "delete", "topic", "--json"]).await,
            "no-such-workspace",
            Exit::Error,
        );
    });
}

#[test]
fn a_workspace_expires_only_when_told_and_a_deleted_one_comes_back() {
    const DAY: i64 = 24 * 60 * 60 * 1000;
    in_sim(|env: SimEnv| async move {
        init(&env, Path::new("/w")).await;
        write(&env, Path::new("/w/README"), b"one\n").await;
        ok(&env, &["commit", "-m", "one"]).await;
        let one = head(&env).await;
        let now = i64::try_from(
            env.now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        )
        .unwrap();

        // None by default; one set on purpose, from now.
        let made = doc(&ok(&env, &["ws", "new", "topic", "--json"]).await);
        assert_eq!(made["expires"], Value::Null, "{made}");
        let made = doc(&ok(&env, &["ws", "new", "brief", "--expires", "30d", "--json"]).await);
        let expires = made["expires"].as_i64().unwrap();
        assert!(
            (now + 30 * DAY..now + 31 * DAY).contains(&expires),
            "{made}, from {now}"
        );
        let shown = doc(&ok(&env, &["ws", "show", "brief", "--json"]).await);
        assert_eq!(shown["expires"], expires, "{shown}");
        let text = ok(&env, &["ws", "show", "brief"]).await;
        assert!(text.contains("expires"), "{text}");

        // Set, then taken away.
        let set = doc(&ok(&env, &["ws", "set-expiry", "topic", "2w", "--json"]).await);
        assert_eq!(set["schema"], "urd.ws-set-expiry.v1", "{set}");
        let expires = set["expires"].as_i64().unwrap();
        assert!((now + 14 * DAY..now + 15 * DAY).contains(&expires), "{set}");
        let set = doc(&ok(&env, &["ws", "set-expiry", "topic", "never", "--json"]).await);
        assert_eq!(set["expires"], Value::Null, "{set}");
        let text = ok(&env, &["ws", "set-expiry", "brief", "never"]).await;
        assert!(text.contains("never"), "{text}");
        assert_eq!(
            ran(&env, &["ws", "set-expiry", "topic", "soon"]).await.exit,
            Exit::Error
        );
        failed(
            &ran(&env, &["ws", "set-expiry", "nowhere", "1d", "--json"]).await,
            "no-such-workspace",
            Exit::Error,
        );

        // The listing tells each one's size and last use, and keeps those unused long
        // enough. The workspace the repository was made with has no bubble, and so no
        // size.
        let listed = doc(&ok(&env, &["ws", "list", "--json"]).await);
        for entry in listed["workspaces"].as_array().unwrap() {
            let bubbled = entry["name"] != "default";
            assert_eq!(entry["bytes"].is_u64(), bubbled, "{listed}");
            assert!(entry["moved"].is_i64(), "{listed}");
        }
        let text = ok(&env, &["ws", "list"]).await;
        assert!(text.contains(" bytes  used "), "{text}");
        let unused = doc(&ok(&env, &["ws", "list", "--unused-for", "30d", "--json"]).await);
        assert_eq!(names(&unused), Vec::<String>::new(), "{unused}");
        let unused = doc(&ok(&env, &["ws", "list", "--unused-for", "0d", "--json"]).await);
        assert_eq!(names(&unused), ["brief", "default", "topic"], "{unused}");

        // Deleted, then brought back whole: its head, its owner.
        let deleted = ok(&env, &["ws", "delete", "topic"]).await;
        assert!(deleted.contains("urd ws undelete topic"), "{deleted}");
        let back = doc(&ok(&env, &["ws", "undelete", "topic", "--json"]).await);
        assert_eq!(back["schema"], "urd.ws-undelete.v1", "{back}");
        assert_eq!(back["name"], "topic", "{back}");
        assert_eq!(back["head"], one.as_str(), "{back}");
        assert_eq!(back["owner"], "Ada Lovelace", "{back}");
        let listed = doc(&ok(&env, &["ws", "list", "--json"]).await);
        assert_eq!(names(&listed), ["brief", "default", "topic"], "{listed}");
        // Once back, not again; a name never dropped, not at all.
        failed(
            &ran(&env, &["ws", "undelete", "topic", "--json"]).await,
            "workspace-exists",
            Exit::Error,
        );
        failed(
            &ran(&env, &["ws", "undelete", "nowhere", "--json"]).await,
            "no-such-workspace",
            Exit::Error,
        );
    });
}

#[test]
fn a_switch_is_refused_over_changes_and_leaves_exactly_the_files_of_the_new_head() {
    in_sim(|env: SimEnv| async move {
        init(&env, Path::new("/w")).await;
        write(&env, Path::new("/w/README"), b"one\n").await;
        write(&env, Path::new("/w/src/lib.rs"), b"pub fn one() {}\n").await;
        ok(&env, &["commit", "-m", "one"]).await;
        let at_one = files(&env).await;
        ok(&env, &["ws", "new", "other"]).await;
        write(&env, Path::new("/w/README"), b"two\n").await;
        write(&env, Path::new("/w/deep/er/file"), b"x\n").await;
        remove(&env, Path::new("/w/src/lib.rs")).await;
        remove(&env, Path::new("/w/src")).await;
        ok(&env, &["commit", "-m", "two"]).await;
        let at_two = files(&env).await;

        // Over changes: refused, naming them, and nothing moves.
        write(&env, Path::new("/w/README"), b"not committed\n").await;
        let refused = failed(
            &ran(&env, &["switch", "other", "--json"]).await,
            "uncommitted-changes",
            Exit::Error,
        );
        assert_eq!(refused["details"]["paths"], serde_json::json!(["README"]));
        let text = ran(&env, &["switch", "other"]).await;
        assert!(text.err.contains(": README"), "{text:?}");
        assert_eq!(files(&env).await[Path::new("README")], b"not committed\n");
        write(&env, Path::new("/w/README"), b"two\n").await;

        // Clean: exactly the files of the other head.
        let switched = doc(&ok(&env, &["switch", "other", "--json"]).await);
        assert_eq!(switched["schema"], "urd.switch.v1", "{switched}");
        assert_eq!(switched["workspace"], "other", "{switched}");
        assert_eq!(files(&env).await, at_one);
        assert_eq!(ok(&env, &["status"]).await, "no changes\n");
        assert_eq!(
            doc(&ok(&env, &["ws", "show", "--json"]).await)["name"],
            "other"
        );
        // A commit goes into the workspace followed.
        write(&env, Path::new("/w/three"), b"three\n").await;
        ok(&env, &["commit", "-m", "three"]).await;
        let at_three = files(&env).await;
        let other = doc(&ok(&env, &["ws", "show", "other", "--json"]).await);
        assert_eq!(other["head"], head(&env).await.as_str(), "{other}");

        // And back.
        let text = ok(&env, &["switch", "default"]).await;
        assert!(
            text.starts_with("following workspace default at "),
            "{text}"
        );
        assert_eq!(files(&env).await, at_two);
        ok(&env, &["switch", "other"]).await;
        assert_eq!(files(&env).await, at_three);
        failed(
            &ran(&env, &["switch", "nowhere", "--json"]).await,
            "no-such-workspace",
            Exit::Error,
        );
        failed(
            &ran(&env, &["switch", "--ref", "main", "--json"]).await,
            "not-remote",
            Exit::Error,
        );
    });
}

#[test]
fn undo_and_restore_put_the_workspace_back_with_the_files() {
    in_sim(|env: SimEnv| async move {
        init(&env, Path::new("/w")).await;
        write(&env, Path::new("/w/README"), b"one\n").await;
        ok(&env, &["commit", "-m", "one"]).await;
        let at_one = files(&env).await;
        let one = head(&env).await;
        write(&env, Path::new("/w/README"), b"two\n").await;
        write(&env, Path::new("/w/two"), b"two\n").await;
        ok(&env, &["commit", "-m", "two"]).await;
        let at_two = files(&env).await;

        let undone = doc(&ok(&env, &["undo", "--json"]).await);
        assert_eq!(undone["schema"], "urd.undo.v1", "{undone}");
        assert_eq!(undone["workspace"], "default", "{undone}");
        assert_eq!(undone["to"], one.as_str(), "{undone}");
        assert_eq!(files(&env).await, at_one);
        assert_eq!(ok(&env, &["status"]).await, "no changes\n");
        // An undo of the undo gives the head back.
        ok(&env, &["undo"]).await;
        assert_eq!(files(&env).await, at_two);

        // A restore of the version the repository started at: no changeset, no file.
        let logged = doc(&ok(&env, &["ws", "log", "--json"]).await);
        let entries = logged["entries"].as_array().unwrap();
        let made = entries.last().unwrap()["version"].as_u64().unwrap();
        let restored = doc(&ok(&env, &["restore", &made.to_string(), "--json"]).await);
        assert_eq!(restored["schema"], "urd.restore.v1", "{restored}");
        assert_eq!(restored["to"], Value::Null, "{restored}");
        assert!(files(&env).await.is_empty());
        failed(
            &ran(&env, &["restore", "999999", "--json"]).await,
            "no-such-version",
            Exit::Error,
        );

        // A workspace whose log holds only its making has nothing to undo.
        ok(&env, &["ws", "new", "fresh", "--from", &one]).await;
        ok(&env, &["switch", "fresh"]).await;
        assert_eq!(files(&env).await, at_one);
        failed(
            &ran(&env, &["undo", "--json"]).await,
            "nothing-to-undo",
            Exit::Error,
        );
        // Nor over changes.
        write(&env, Path::new("/w/README"), b"changed\n").await;
        failed(
            &ran(&env, &["restore", &made.to_string(), "--json"]).await,
            "uncommitted-changes",
            Exit::Error,
        );
    });
}

/// What is at `path`, not followed.
async fn kind(env: &SimEnv, path: &str) -> EntryKind {
    let (fs, path) = (env.fs().clone(), Path::new("/w").join(path));
    env.blocking(move || fs.metadata(&path)).await.unwrap().kind
}

/// The repository's own configuration, if it has one.
async fn config(env: &SimEnv) -> Option<String> {
    snapshot(env, Path::new("/w/.urd"))
        .await
        .remove(Path::new("config.toml"))
        .map(|bytes| String::from_utf8(bytes).unwrap())
}

#[test]
fn where_the_system_makes_no_links_a_switch_or_an_undo_writes_files_that_stand_for_them() {
    in_sim(|env: SimEnv| async move {
        init(&env, Path::new("/w")).await;
        write(&env, Path::new("/w/README"), b"one\n").await;
        assert!(symlink(&env, Path::new("README"), Path::new("/w/lib")).await);
        ok(&env, &["commit", "-m", "one"]).await;
        let at_one = files(&env).await;
        ok(&env, &["ws", "new", "other"]).await;
        remove(&env, Path::new("/w/lib")).await;
        assert!(symlink(&env, Path::new("src/two"), Path::new("/w/lib")).await);
        ok(&env, &["commit", "-m", "two"]).await;
        let at_two = files(&env).await;
        assert_eq!(config(&env).await, None);

        // The system makes no links from now on: the link is written as a file holding its
        // target, said once, and the configuration made to say so.
        env.fs().refuse_links(true).unwrap();
        let switched = ran(&env, &["switch", "other"]).await;
        assert_eq!(switched.exit, Exit::Ok, "{switched:?}");
        let said: Vec<&str> = switched
            .err
            .lines()
            .filter(|line| line.contains("links"))
            .collect();
        assert_eq!(said.len(), 1, "{switched:?}");
        assert!(said[0].starts_with("warning: "), "{switched:?}");
        assert!(said[0].contains("`checkout.links = false`"), "{switched:?}");
        assert_eq!(kind(&env, "lib").await, EntryKind::File);
        assert_eq!(files(&env).await, at_one);
        let recorded = config(&env).await.unwrap();
        assert!(
            recorded.ends_with("[checkout]\nlinks = false\n"),
            "{recorded}"
        );
        assert_eq!(ok(&env, &["status"]).await, "no changes\n");

        // Back, then an undo of the last commit: the file follows the link, said no more.
        let back = ran(&env, &["switch", "default"]).await;
        assert_eq!(back.exit, Exit::Ok, "{back:?}");
        assert!(!back.err.contains("links"), "{back:?}");
        assert_eq!(files(&env).await, at_two);
        assert_eq!(ok(&env, &["status"]).await, "no changes\n");
        let undone = ran(&env, &["undo"]).await;
        assert_eq!(undone.exit, Exit::Ok, "{undone:?}");
        assert!(!undone.err.contains("links"), "{undone:?}");
        assert_eq!(files(&env).await, at_one);
        assert_eq!(kind(&env, "lib").await, EntryKind::File);
        assert_eq!(ok(&env, &["status"]).await, "no changes\n");
        assert_eq!(config(&env).await.unwrap(), recorded);

        // Where the configuration says links are made, the file is a change of kind.
        write(
            &env,
            Path::new("/w/.urd/config.toml"),
            b"[checkout]\nlinks = true\n",
        )
        .await;
        let status = doc(&ok(&env, &["status", "--json"]).await);
        assert_eq!(status["changes"][0]["path"], "lib", "{status}");
        assert_eq!(status["changes"][0]["now"]["kind"], "regular", "{status}");
    });
}

#[test]
fn where_the_system_makes_no_links_a_configuration_that_says_something_of_them_stands() {
    in_sim(|env: SimEnv| async move {
        init(&env, Path::new("/w")).await;
        assert!(symlink(&env, Path::new("one"), Path::new("/w/lib")).await);
        ok(&env, &["commit", "-m", "one"]).await;
        ok(&env, &["ws", "new", "other"]).await;
        remove(&env, Path::new("/w/lib")).await;
        assert!(symlink(&env, Path::new("two"), Path::new("/w/lib")).await);
        ok(&env, &["commit", "-m", "two"]).await;

        // A table `checkout` without `links`, or `links = true`: left as it is, and said.
        for (text, said, at, to) in [
            (
                "[checkout]\nother = 1\n",
                "has a table `checkout` without `links`",
                "two",
                "other",
            ),
            (
                "[checkout]\nlinks = true\n",
                "`checkout.links = true`",
                "one",
                "default",
            ),
        ] {
            // The link of the head, made while the system makes links, then no more.
            env.fs().refuse_links(false).unwrap();
            remove(&env, Path::new("/w/lib")).await;
            assert!(symlink(&env, Path::new(at), Path::new("/w/lib")).await);
            env.fs().refuse_links(true).unwrap();
            write(&env, Path::new("/w/.urd/config.toml"), text.as_bytes()).await;
            let switched = ran(&env, &["switch", to]).await;
            assert_eq!(switched.exit, Exit::Ok, "{switched:?}");
            let lines: Vec<&str> = switched
                .err
                .lines()
                .filter(|line| line.contains("links"))
                .collect();
            assert_eq!(lines.len(), 1, "{switched:?}");
            assert!(lines[0].contains(said), "{switched:?}");
            assert_eq!(config(&env).await.as_deref(), Some(text));
            assert_eq!(kind(&env, "lib").await, EntryKind::File);
        }
    });
}

#[test]
fn promote_moves_a_ref_forward_only() {
    in_sim(|env: SimEnv| async move {
        init(&env, Path::new("/w")).await;
        write(&env, Path::new("/w/README"), b"one\n").await;
        ok(&env, &["commit", "-m", "one"]).await;
        let one = head(&env).await;
        let location = Location::of_top(PathBuf::from("/w"));
        let main = RefName::new("main").unwrap();
        {
            let opened = repo::open(&env, &location).await.unwrap();
            let at = one.parse().unwrap();
            let rules = RefRules {
                moves: Moves::Forward,
                ..RefRules::default()
            };
            opened.engine.make_ref(&main, at, rules).await.unwrap();
            opened.local.close().await.unwrap();
        }
        write(&env, Path::new("/w/README"), b"two\n").await;
        ok(&env, &["commit", "-m", "two"]).await;
        let two = head(&env).await;

        let promoted = doc(&ok(&env, &["promote", "main", "@", "--json"]).await);
        assert_eq!(promoted["schema"], "urd.promote.v1", "{promoted}");
        assert_eq!(
            (&promoted["action"], &promoted["from"], &promoted["to"]),
            (
                &Value::from("moved"),
                &Value::from(one.as_str()),
                &Value::from(two.as_str())
            )
        );
        let text = ok(&env, &["promote", "main", "@"]).await;
        assert_eq!(text, format!("main: up to date at {}\n", &two[..12]));
        let refused = failed(
            &ran(&env, &["promote", "main", &one, "--json"]).await,
            "not-forward",
            Exit::Rejected,
        );
        assert_eq!(refused["details"]["head"], two.as_str(), "{refused}");
        assert_eq!(refused["details"]["to"], one.as_str(), "{refused}");
        failed(
            &ran(&env, &["promote", "nothing", "@", "--json"]).await,
            "no-such-reference",
            Exit::Error,
        );

        // A move another makes first: answered with the ref as it is, and left there.
        write(&env, Path::new("/w/README"), b"three\n").await;
        ok(&env, &["commit", "-m", "three"]).await;
        let three = head(&env).await;
        let opened = repo::open(&env, &location).await.unwrap();
        let spy = Spy::new(&opened.engine, Trick::RefRace);
        let lost = promote::promote(&spy, &location, &main, "@")
            .await
            .unwrap_err();
        assert_eq!(lost.code, Code::RefMoved);
        assert_eq!(lost.code.exit(), Exit::Conflict);
        let now = opened.engine.reference(&main).await.unwrap().unwrap();
        assert_ne!(now.head.to_string(), three);
        let json = serde_json::to_value(&*lost.details).unwrap();
        assert_eq!(json["reference"], "main", "{json}");
        assert_eq!(json["head"], now.head.to_string(), "{json}");
        opened.local.close().await.unwrap();
    });
}
