//! `urd commit`, and `urd status` against a head: each kind of change recorded, the
//! changeset made, where the command is run from, and the status after it.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use std::time::Duration;

use support::spy::{Spy, Trick};
use support::{
    answered, executable, head, identity, init, line, no_vars, remove, symlink, under, urd, write,
};
use urd_cli::commands::commit;
use urd_cli::git::IgnoreRules;
use urd_cli::repository::Location;
use urd_cli::{Exit, repo};
use urd_engine::{RepoApi, Workspace, WorkspaceName};
use urd_env::{Env, Fs};
use urd_types::changeset::Person;
use urd_types::id::ContentId;

/// The entry of a change as a document writes it: `was` and `now` are each the bytes and
/// the kind of the file, if there is one.
fn change(path: &str, was: Option<(&[u8], &str)>, now: Option<(&[u8], &str)>) -> String {
    let state = |state: Option<(&[u8], &str)>| match state {
        None => "null".to_owned(),
        Some((bytes, kind)) => format!(
            "{{\"content\":\"{}\",\"size\":{},\"kind\":\"{kind}\"}}",
            ContentId::of(bytes),
            bytes.len()
        ),
    };
    let word = match (was, now) {
        (None, _) => "added",
        (_, None) => "removed",
        _ => "modified",
    };
    format!(
        "{{\"path\":\"{path}\",\"change\":\"{word}\",\"was\":{},\"now\":{}}}",
        state(was),
        state(now)
    )
}

/// The answer of a commit that made `id` on `parents`, as a document.
fn committed(id: &str, parents: &[&str], counts: (u64, u64, u64)) -> String {
    let parents: Vec<String> = parents.iter().map(|id| format!("\"{id}\"")).collect();
    format!(
        "{{\"schema\":\"urd.commit.v1\",\"changeset\":\"{id}\",\"parents\":[{}],\"added\":{},\
         \"modified\":{},\"removed\":{}}}\n",
        parents.join(","),
        counts.0,
        counts.1,
        counts.2
    )
}

async fn scenarios<E: Env>(env: E, root: PathBuf) {
    let me = identity();
    let w = under(&root, "w");
    init(&env, &w).await;
    // Where the system keeps no executable bit, the kind of a new file is regular, and a
    // tracked file keeps its kind.
    let keeps_bit = !cfg!(windows) || root == Path::new("/");

    write(&env, &under(&w, "f"), b"hello\n").await;
    write(&env, &under(&w, "dir/run.sh"), b"#!/bin/sh\n").await;
    executable(&env, &under(&w, "dir/run.sh"), true).await;
    let linked = symlink(&env, Path::new("f"), &under(&w, "link")).await;
    write(&env, &under(&w, "g"), b"a file\n").await;
    write(&env, &under(&w, "dir2/x"), b"in a directory\n").await;
    let first = urd(&env, &w, &me, &["commit", "-m", "first", "--json"]).await;
    let one = head(&env, &w).await.unwrap().to_string();
    let added = if linked { 5 } else { 4 };
    assert_eq!(first, answered(&committed(&one, &[], (added, 0, 0))));

    // Clean, against the new head.
    assert_eq!(
        urd(&env, &w, &no_vars(), &["status"]).await,
        answered("no changes\n")
    );
    assert_eq!(
        urd(&env, &w, &no_vars(), &["status", "--json"]).await,
        answered(&format!(
            "{{\"schema\":\"urd.status.v1\",\"head\":\"{one}\",\"changes\":[],\"problems\":[]}}\n"
        ))
    );

    edit_each_kind(&env, &w, keeps_bit, linked).await;
    let (changes, text) = each_kind(keeps_bit, linked);
    assert_eq!(
        urd(&env, &w, &no_vars(), &["status"]).await,
        answered(&text)
    );
    assert_eq!(
        urd(&env, &w, &no_vars(), &["status", "--json"]).await,
        answered(&format!(
            "{{\"schema\":\"urd.status.v1\",\"head\":\"{one}\",\"changes\":[{}],\"problems\":[]}}\n",
            changes.join(",")
        ))
    );

    // The second commit, from a directory below the top, with two paragraphs: its parent is
    // the first.
    let second = urd(
        &env,
        &under(&w, "g"),
        &me,
        &["commit", "-m", "second  ", "-m", "with a body\n"],
    )
    .await;
    let two = head(&env, &w).await.unwrap();
    let modified = if keeps_bit { 2 } else { 1 };
    let removed = if linked { 3 } else { 2 };
    assert_eq!(
        second,
        answered(&format!(
            "committed {}: 3 added, {modified} modified, {removed} removed\n",
            &two.to_string()[..12]
        ))
    );
    let made = support::changeset(&env, &w, two).await;
    let parents: Vec<String> = made.parents.iter().map(ToString::to_string).collect();
    assert_eq!(parents, std::slice::from_ref(&one));
    assert_eq!(made.message, "second\n\nwith a body");
    assert_eq!(made.author.name, "Ada Lovelace");
    assert_eq!(made.author.email, "ada@example.com");
    assert_eq!(
        urd(&env, &w, &no_vars(), &["status"]).await,
        answered("no changes\n")
    );

    // From outside the working copy, with -R.
    write(&env, &under(&w, "g/h"), b"changed from outside\n").await;
    let third = urd(
        &env,
        &root,
        &me,
        &["-R", "w", "commit", "-m", "third", "--json"],
    )
    .await;
    let three = head(&env, &w).await.unwrap().to_string();
    assert_eq!(
        third,
        answered(&committed(&three, &[&two.to_string()], (0, 1, 0)))
    );
    assert_eq!(
        urd(&env, &w, &no_vars(), &["status"]).await,
        answered("no changes\n")
    );

    // Nothing left to commit.
    let none = urd(&env, &w, &me, &["commit", "-m", "again"]).await;
    assert_eq!(none.exit, Exit::Error, "{none:?}");
}

/// Makes each kind of change in `w`: a file added, one modified, its bit changed (where the
/// system keeps one), a link removed (where there is one), a file that becomes a directory,
/// a directory that becomes a file.
async fn edit_each_kind<E: Env>(env: &E, w: &Path, keeps_bit: bool, linked: bool) {
    write(env, &under(w, "f"), b"hello again\n").await;
    if keeps_bit {
        executable(env, &under(w, "dir/run.sh"), false).await;
    }
    if linked {
        remove(env, &under(w, "link")).await;
    }
    remove(env, &under(w, "g")).await;
    write(env, &under(w, "g/h"), b"now below\n").await;
    remove(env, &under(w, "dir2/x")).await;
    remove(env, &under(w, "dir2")).await;
    write(env, &under(w, "dir2"), b"now a file\n").await;
    write(env, &under(w, "new.txt"), b"new\n").await;
}

/// What a status says of the changes of [`edit_each_kind`]: the entries of its document,
/// and its text.
fn each_kind(keeps_bit: bool, linked: bool) -> (Vec<String>, String) {
    let mut changes = Vec::new();
    let mut text = String::new();
    if keeps_bit {
        changes.push(change(
            "dir/run.sh",
            Some((b"#!/bin/sh\n", "executable")),
            Some((b"#!/bin/sh\n", "regular")),
        ));
        text += &line('M', &["dir", "run.sh"]);
    }
    changes.push(change("dir2", None, Some((b"now a file\n", "regular"))));
    text += &line('A', &["dir2"]);
    changes.push(change(
        "dir2/x",
        Some((b"in a directory\n", "regular")),
        None,
    ));
    text += &line('D', &["dir2", "x"]);
    changes.push(change(
        "f",
        Some((b"hello\n", "regular")),
        Some((b"hello again\n", "regular")),
    ));
    text += &line('M', &["f"]);
    changes.push(change("g", Some((b"a file\n", "regular")), None));
    text += &line('D', &["g"]);
    changes.push(change("g/h", None, Some((b"now below\n", "regular"))));
    text += &line('A', &["g", "h"]);
    if linked {
        changes.push(change("link", Some((b"f", "symlink")), None));
        text += &line('D', &["link"]);
    }
    changes.push(change("new.txt", None, Some((b"new\n", "regular"))));
    text += &line('A', &["new.txt"]);
    (changes, text)
}

#[test]
fn the_scenarios_on_the_simulated_disk() {
    support::in_sim(|env| scenarios(env, PathBuf::from("/")));
}

#[test]
fn the_scenarios_on_a_real_disk() {
    support::on_real(scenarios);
}

/// The changeset holds the identity, the time of the environment's clock with the call's
/// offset, a change id, and nothing else.
#[test]
fn the_changeset_holds_who_when_and_a_change_id() {
    let (made, before, after) = support::in_sim(|env| async move {
        let w = PathBuf::from("/w");
        init(&env, &w).await;
        write(&env, &w.join("f"), b"f").await;
        let millis = |env: &urd_env::sim::SimEnv| {
            env.now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis()
        };
        let before = millis(&env);
        let call = urd_cli::Call {
            utc_offset: || Some(-300),
            ..support::call(&["commit", "-m", "when"], &w, identity())
        };
        let ran = support::run_on(env.clone(), call).await;
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
        let after = millis(&env);
        let made = support::changeset(&env, &w, head(&env, &w).await.unwrap()).await;
        (made, before, after)
    });
    let at = u128::try_from(made.author_time.millis).unwrap();
    assert!(before <= at && at <= after, "{before} {at} {after}");
    assert_eq!(made.author_time.offset_minutes, -300);
    assert!(made.change_id.is_some());
    assert_eq!(made.committer, None);
    assert_eq!(made.commit_time, None);
    assert_eq!(made.message, "when");
    assert_eq!(made.provenance, None);
    assert!(!made.snapshot);
    assert!(made.extra.is_empty());
    assert_eq!(made.signature, None);
}

/// The time zone, asked for by a call that must not ask for it.
fn no_time_zone() -> Option<i16> {
    panic!("the time zone was asked for")
}

/// Only a commit asks for the time zone, to record it: every other command, and a line that
/// does not parse, starts without the cost of looking it up.
#[test]
fn only_a_commit_asks_for_the_time_zone() {
    support::in_sim(|env| async move {
        let w = PathBuf::from("/w");
        init(&env, &w).await;
        write(&env, &w.join("f"), b"f").await;
        let ran = urd(&env, &w, &identity(), &["commit", "-m", "one"]).await;
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
        write(&env, &w.join("f"), b"g").await;
        let lines: &[(&[&str], Exit)] = &[
            (&["init", "/v"], Exit::Ok),
            (&["status"], Exit::Ok),
            (&["diff"], Exit::Ok),
            (&["log"], Exit::Ok),
            (&["show"], Exit::Ok),
            (&["cat", "@:f"], Exit::Ok),
            (&["ls"], Exit::Ok),
            (&["version"], Exit::Ok),
            (&["--version"], Exit::Ok),
            (&["help", "commit"], Exit::Ok),
            (&["--help"], Exit::Ok),
            (&["no-such-command"], Exit::Error),
        ];
        for (args, exit) in lines {
            let call = urd_cli::Call {
                utc_offset: no_time_zone,
                ..support::call(args, &w, identity())
            };
            let ran = support::run_on(env.clone(), call).await;
            assert_eq!(ran.exit, *exit, "{args:?} {ran:?}");
        }
    });
}

/// The document of a failure with `code`, `exit`, `message`, `hint` and `details`, and the
/// text of standard error that goes with it.
fn failure_document(
    code: &str,
    exit: u8,
    message: &str,
    hint: Option<&str>,
    details: &str,
) -> (String, String) {
    let hint_json = hint.map_or("null".to_owned(), |hint| {
        serde_json::to_string(hint).unwrap()
    });
    let document = format!(
        "{{\"schema\":\"urd.error.v1\",\"code\":\"{code}\",\"exit\":{exit},\"message\":{},\
         \"hint\":{hint_json},\"details\":{details}}}",
        serde_json::to_string(message).unwrap()
    );
    let mut err = vec![format!("urd: {message}\n")];
    err.extend(
        hint.unwrap_or_default()
            .lines()
            .map(|line| format!("hint: {line}\n")),
    );
    let err = err.concat();
    (document, err)
}

#[test]
fn an_empty_message_is_refused_before_anything_else() {
    // Outside any repository, and without an identity: the message comes first.
    let ran = support::run(&["commit", "-m", " \n", "-m", "", "--json"]);
    let (document, err) = failure_document(
        "empty-message",
        1,
        "the message is empty",
        Some("give one with -m: each -m is a paragraph"),
        "{}",
    );
    assert_eq!(ran, support::failed_json(Exit::Error, &document, &err));
}

#[test]
fn a_commit_without_a_message_is_a_usage_failure() {
    let ran = support::run(&["commit", "--json"]);
    let (document, err) = failure_document(
        "usage",
        1,
        // The frame keeps the first line of what the parser says: the argument is in the
        // details.
        "the following required arguments were not provided:",
        Some("`urd help commit` tells what it accepts"),
        "{\"problem\":\"missing-argument\",\"argument\":\"--message <MESSAGE>\",\"value\":null,\
         \"suggestions\":[]}",
    );
    assert_eq!(ran, support::failed_json(Exit::Error, &document, &err));
}

#[test]
fn nothing_to_commit() {
    let (empty, clean, id) = support::in_sim(|env| async move {
        let w = Path::new("/w");
        init(&env, w).await;
        let empty = urd(&env, w, &identity(), &["commit", "-m", "x", "--json"]).await;
        write(&env, &w.join("f"), b"f").await;
        let ran = urd(&env, w, &identity(), &["commit", "-m", "x"]).await;
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
        let clean = urd(&env, w, &identity(), &["commit", "-m", "x", "--json"]).await;
        (empty, clean, head(&env, w).await.unwrap().to_string())
    });
    let (document, err) = failure_document(
        "nothing-to-commit",
        1,
        "nothing to commit: the working copy holds no file",
        None,
        "{\"head\":null}",
    );
    assert_eq!(empty, support::failed_json(Exit::Error, &document, &err));
    let (document, err) = failure_document(
        "nothing-to-commit",
        1,
        "nothing to commit: no file differs from the head",
        None,
        &format!("{{\"head\":\"{id}\"}}"),
    );
    assert_eq!(clean, support::failed_json(Exit::Error, &document, &err));
}

/// Without an identity, a commit fails before it looks at the working copy.
#[test]
fn a_commit_without_an_identity_does_no_work() {
    let (ran, cache) = support::in_sim(|env| async move {
        let w = Path::new("/w");
        init(&env, w).await;
        write(&env, &w.join("f"), b"f").await;
        let ran = urd(&env, w, &no_vars(), &["commit", "-m", "x", "--json"]).await;
        let cache = w.join(".urd").join("wc").join("stat-cache");
        let fs = env.fs().clone();
        let found = env.blocking(move || fs.metadata(&cache)).await;
        (ran, found.is_ok())
    });
    let (document, err) = failure_document(
        "no-identity",
        1,
        "no identity to record: user.name is not set; user.email is not set",
        Some(
            "no file of configuration is known: name one with the variable URD_CONFIG, and \
             write these two lines in it, with your own name and email:\n    \
             user.name = \"Your Name\"\n    user.email = \"you@example.com\"",
        ),
        "{\"missing\":[\"user.name\",\"user.email\"],\"file\":null}",
    );
    assert_eq!(ran, support::failed_json(Exit::Error, &document, &err));
    // No status ran: no cache was saved.
    assert!(!cache);
}

/// A problem in the working copy stops the commit, and is listed as a status lists it, from
/// where the command runs.
#[test]
fn a_problem_stops_the_commit() {
    let long = "n".repeat(300);
    let name = long.clone();
    let (ran, moved) = support::in_sim(|env| async move {
        let w = Path::new("/w");
        init(&env, w).await;
        write(&env, &w.join("f"), b"f").await;
        write(&env, &w.join("d").join(&name), b"x").await;
        let ran = urd(
            &env,
            &w.join("d"),
            &identity(),
            &["commit", "-m", "x", "--json"],
        )
        .await;
        (ran, head(&env, w).await)
    });
    assert_eq!(moved, None);
    let hint = format!(
        "!  {long}: the name can't be in a repository: component of 300 bytes at byte 0, \
         more than 255\nfix each, or leave it out with an ignore file, then commit again"
    );
    let (document, err) = failure_document(
        "problems",
        1,
        "can't commit: 1 problem in the working copy",
        Some(&hint),
        &format!(
            "{{\"problems\":[{{\"path\":\"d/{long}\",\"exact\":true,\
             \"problem\":\"invalid-name\",\"reason\":\"name-too-long\"}}]}}"
        ),
    );
    assert_eq!(ran, support::failed_json(Exit::Error, &document, &err));
}

/// What `failure` gives as the document and the text of a command run with `--json`.
fn reported(failure: &urd_cli::Failure) -> support::Ran {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let exit = urd_cli::report(failure, true, &mut out, &mut err);
    support::Ran {
        exit,
        out: String::from_utf8(out).unwrap(),
        err: String::from_utf8(err).unwrap(),
    }
}

/// What a commit records besides the files, in the tests that call it through a spy.
fn what(message: &str) -> commit::What {
    commit::What {
        message: message.to_owned(),
        author: Person {
            name: "Ada Lovelace".to_owned(),
            email: "ada@example.com".to_owned(),
        },
        agent: None,
        offset: Some(0),
        only: Vec::new(),
    }
}

/// A commit through `trick`, after a first commit made as usual: what it gave, the head and
/// version of the workspace before it and after it.
fn commit_through(
    trick: Trick,
) -> (
    Result<commit::Commit, urd_cli::Failure>,
    Workspace,
    Workspace,
) {
    support::in_sim(|env| async move {
        let w = PathBuf::from("/w");
        init(&env, &w).await;
        write(&env, &w.join("a"), b"a").await;
        let ran = urd(&env, &w, &identity(), &["commit", "-m", "first"]).await;
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
        write(&env, &w.join("b"), b"b").await;
        let location = Location::of_top(w.clone());
        let opened = repo::open(&env, &location).await.unwrap();
        let name = WorkspaceName::default_workspace();
        let before = opened.engine.workspace(&name).await.unwrap().unwrap();
        let spy = Spy::new(&opened.engine, trick);
        let mut warnings = Vec::new();
        let rules = IgnoreRules::urd();
        let made = commit::commit(
            &env,
            &spy,
            &location,
            &w,
            what("second"),
            &rules,
            &mut warnings,
        )
        .await;
        let after = opened.engine.workspace(&name).await.unwrap().unwrap();
        opened.local.close().await.unwrap();
        (made, before, after)
    })
}

/// Another creation that moves the workspace between the status and the creation of a
/// commit: the commit fails, and the head is the other's.
#[test]
fn a_workspace_moved_during_the_commit() {
    let (made, before, after) = commit_through(Trick::Race);
    let failure = made.unwrap_err();
    let head = after.head.unwrap().to_string();
    assert_ne!(after.head, before.head);
    let (document, err) = failure_document(
        "workspace-moved",
        2,
        &format!(
            "the workspace default moved during the commit: it is at version {}, at {}, not at \
             version {}",
            after.version,
            &head[..12],
            before.version
        ),
        Some("see what changed with `urd status`, then commit again"),
        &format!(
            "{{\"workspace\":\"default\",\"expected\":{},\"now\":{{\"head\":\"{head}\",\
             \"version\":{}}}}}",
            before.version, after.version
        ),
    );
    assert_eq!(
        reported(&failure),
        support::failed_json(Exit::Conflict, &document, &err)
    );
}

/// A store that fails under the engine during a commit is a failure of the disk, `io`, with
/// its kind and the store's directory: not a damaged repository, as trying again may work.
/// The head did not move.
#[test]
fn a_store_that_fails_during_the_commit_is_an_io_failure() {
    let (made, before, after) = commit_through(Trick::StoreFails);
    assert_eq!(after, before);
    let ran = reported(&made.unwrap_err());
    assert_eq!(ran.exit, Exit::Error, "{ran:?}");
    let document: serde_json::Value = serde_json::from_str(&ran.out).unwrap();
    assert_eq!(document["code"], "io", "{ran:?}");
    assert_eq!(document["details"]["kind"], "permission-denied", "{ran:?}");
    let store = Path::new("/w").join(".urd").join("store");
    assert_eq!(
        document["details"]["path"],
        store.to_string_lossy().as_ref(),
        "{ran:?}"
    );
    let message = document["message"].as_str().unwrap();
    assert!(
        message.starts_with("the repository's store failed: "),
        "{ran:?}"
    );
}

/// Each commit draws a change id of its own: a change id is chosen when a change is first
/// made.
#[test]
fn each_commit_has_a_change_id_of_its_own() {
    let ids = support::in_sim(|env| async move {
        let w = PathBuf::from("/w");
        init(&env, &w).await;
        let mut ids = Vec::new();
        for name in ["a", "b", "c"] {
            write(&env, &w.join(name), name.as_bytes()).await;
            let ran = urd(&env, &w, &identity(), &["commit", "-m", name]).await;
            assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
            let head = head(&env, &w).await.unwrap();
            ids.push(support::changeset(&env, &w, head).await.change_id);
        }
        ids
    });
    assert!(ids.iter().all(Option::is_some), "{ids:?}");
    assert_eq!(ids.iter().collect::<BTreeSet<_>>().len(), 3, "{ids:?}");
}

/// A status reads each directory of the head page after page, to its end: with pages of two
/// entries, the top's three take two listings by path and the five of `d` three by its id,
/// and the status is clean.
#[test]
fn a_directory_of_the_head_is_listed_page_after_page() {
    let (changes, listings) = support::in_sim(|env| async move {
        let w = PathBuf::from("/w");
        init(&env, &w).await;
        for name in ["x", "y", "d/a", "d/b", "d/c", "d/e", "d/f"] {
            write(&env, &under(&w, name), name.as_bytes()).await;
        }
        let ran = urd(&env, &w, &identity(), &["commit", "-m", "first"]).await;
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
        let location = Location::of_top(w.clone());
        let opened = repo::open(&env, &location).await.unwrap();
        let spy = Spy::new(&opened.engine, Trick::SmallPages);
        let mut warnings = Vec::new();
        let scanned = repo::scan(&env, &spy, &location, &IgnoreRules::urd(), &mut warnings)
            .await
            .unwrap();
        opened.local.close().await.unwrap();
        let calls = spy.calls();
        (scanned.status.changes, (calls.list_dir, calls.list_tree))
    });
    assert_eq!(changes, []);
    assert_eq!(listings, (2, 3));
}

/// Contents that never reached the engine: it refuses the changeset that names them, and
/// says which path.
#[test]
fn a_changeset_the_engine_refuses() {
    let (made, before, after) = commit_through(Trick::Drop);
    assert_eq!(after, before);
    let failure = made.unwrap_err();
    let ran = reported(&failure);
    let document: serde_json::Value = serde_json::from_str(&ran.out).unwrap();
    let id = document["details"]["changeset"]
        .as_str()
        .unwrap()
        .to_owned();
    let content = ContentId::of(b"b");
    let (document, err) = failure_document(
        "rejected",
        3,
        &format!(
            "the repository refused the changeset: changeset 0 of the batch, {id}: `b` names \
             contents {content}, which are missing"
        ),
        Some("this is a fault of urd: the working copy and the repository are as they were"),
        &format!("{{\"reason\":\"missing-content\",\"changeset\":\"{id}\",\"path\":\"b\"}}"),
    );
    assert_eq!(ran, support::failed_json(Exit::Rejected, &document, &err));
}

/// A file that changes between the status and the read of its contents: the commit fails,
/// the head does not move, and the next commit records the file as it is.
#[test]
fn a_file_that_moves_during_a_commit() {
    let (ran, moved, next) = support::in_slow_sim(|env| async move {
        let w = PathBuf::from("/w");
        init(&env, &w).await;
        for name in ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "z"] {
            write(&env, &w.join(name), name.as_bytes()).await;
        }
        let cache = w.join(".urd").join("wc").join("stat-cache");
        let watcher = async {
            // Once the status saved the cache, the commit reads the contents, in the order
            // of paths: `z` comes last.
            loop {
                let (fs, at) = (env.fs().clone(), cache.clone());
                if env.blocking(move || fs.metadata(&at)).await.is_ok() {
                    break;
                }
                tokio::time::sleep(Duration::from_micros(100)).await;
            }
            write(&env, &w.join("z"), b"changed").await;
        };
        let me = identity();
        let (ran, ()) = tokio::join!(
            urd(&env, &w, &me, &["commit", "-m", "x", "--json"]),
            watcher
        );
        let moved = head(&env, &w).await;
        let next = urd(&env, &w, &identity(), &["commit", "-m", "x"]).await;
        (ran, moved, next)
    });
    let (document, err) = failure_document(
        "changed-during-read",
        4,
        "z changed while the commit read it",
        Some("run the command again"),
        "{\"path\":\"z\"}",
    );
    assert_eq!(ran, support::failed_json(Exit::Retry, &document, &err));
    assert_eq!(moved, None);
    assert_eq!(next.exit, Exit::Ok, "{next:?}");
}
