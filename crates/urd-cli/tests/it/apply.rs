//! Changesets the repository makes, from the command line, with a materialized working
//! copy: `urd revert` and `urd graft` of a changeset onto the workspace, merged where the
//! head changed its files, refused over conflicts and changes, the files following; and
//! `urd commit-files` on the workspace followed, the files following, and on another, made
//! where it starts.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use serde_json::Value;
use support::{Ran, identity, in_sim, init, snapshot, urd, vars, write};
use urd_cli::Exit;
use urd_env::sim::SimEnv;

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

/// The variables of Bob, another person.
fn bob() -> BTreeMap<String, OsString> {
    vars(&[
        ("URD_USER_NAME", "Bob"),
        ("URD_USER_EMAIL", "bob@example.com"),
    ])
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

/// What [`files`] gives for a directory.
const DIR: &str = "dir";

/// The files `pairs`, as [`files`] gives them, directories included.
fn tree(pairs: &[(&str, &str)]) -> BTreeMap<PathBuf, Vec<u8>> {
    pairs
        .iter()
        .map(|(path, bytes)| (PathBuf::from(path), bytes.as_bytes().to_vec()))
        .collect()
}

/// What the working copy holds at `path`.
async fn file(env: &SimEnv, path: &str) -> String {
    let found = files(env).await;
    let bytes = found
        .get(Path::new(path))
        .unwrap_or_else(|| panic!("no {path}"));
    String::from_utf8(bytes.clone()).unwrap()
}

/// The changeset `revision` as `urd show --json` gives it.
async fn shown(env: &SimEnv, revision: &str) -> Value {
    doc(&ok(env, &["show", revision, "--json"]).await)["changeset"].clone()
}

/// The head of the working copy, whole.
async fn head(env: &SimEnv) -> String {
    shown(env, "@").await["id"].as_str().unwrap().to_owned()
}

/// Commits `files`, written over the working copy, as `message`, by the person of `who`,
/// and gives the head.
async fn commit_as(
    env: &SimEnv,
    who: &BTreeMap<String, OsString>,
    files: &[(&str, &str)],
    message: &str,
) -> String {
    for (path, bytes) in files {
        write(env, &Path::new("/w").join(path), bytes.as_bytes()).await;
    }
    let committed = urd(env, Path::new("/w"), who, &["commit", "-m", message]).await;
    assert_eq!(committed.exit, Exit::Ok, "{committed:?}");
    head(env).await
}

/// Commits `files` as Ada, as [`commit_as`] does.
async fn commit(env: &SimEnv, files: &[(&str, &str)], message: &str) -> String {
    commit_as(env, &identity(), files, message).await
}

#[test]
fn a_revert_takes_a_change_back_under_later_ones_and_the_files_follow() {
    in_sim(|env: SimEnv| async move {
        init(&env, Path::new("/w")).await;
        commit(&env, &[("a", "1\n2\n3\n"), ("b", "one\n")], "one").await;
        let two = commit(&env, &[("a", "1\ntwo\n3\n")], "two").await;
        let three = commit(&env, &[("b", "one\nmore\n")], "three").await;

        // `a`, which only `two` changed since: its change is taken back whole.
        let reverted = doc(&ok(&env, &["revert", &two, "--json"]).await);
        assert_eq!(reverted["schema"], "urd.revert.v1", "{reverted}");
        assert_eq!(reverted["workspace"], "default", "{reverted}");
        assert_eq!(reverted["reverted"], two.as_str(), "{reverted}");
        assert_eq!(reverted["from"], three.as_str(), "{reverted}");
        assert_eq!(reverted["to"], reverted["changeset"], "{reverted}");
        assert_eq!(reverted["merged"], Value::Array(Vec::new()), "{reverted}");
        assert_eq!(reverted["written"], 1, "{reverted}");
        assert_eq!(reverted["removed"], 0, "{reverted}");
        assert_eq!(
            files(&env).await,
            tree(&[("a", "1\n2\n3\n"), ("b", "one\nmore\n")])
        );
        assert_eq!(ok(&env, &["status"]).await, "no changes\n");
        let made = shown(&env, "@").await;
        assert_eq!(
            made["message"],
            format!("Revert \"two\"\n\nThis reverts changeset {two}."),
            "{made}"
        );
        assert_eq!(made["author"]["name"], "Ada Lovelace", "{made}");
        assert_eq!(made["parents"][0], reverted["from"], "{made}");

        // A file the head changed again, apart from the lines taken back: merged.
        let four = commit(&env, &[("a", "1\n2\n3\nfour\n")], "four").await;
        commit(&env, &[("a", "zero\n1\n2\n3\nfour\n")], "five").await;
        let text = ok(&env, &["revert", &four]).await;
        assert!(text.starts_with("default: reverted "), "{text}");
        assert!(text.contains("\nmerged a\n"), "{text}");
        assert_eq!(file(&env, "a").await, "zero\n1\n2\n3\n");

        // The same lines changed since: a conflict, named, and nothing changes.
        let seven = commit(&env, &[("a", "zero\n1\ndeux\n3\n")], "seven").await;
        let eight = commit(&env, &[("a", "zero\n1\nzwei\n3\n")], "eight").await;
        let before = files(&env).await;
        let refused = failed(
            &ran(&env, &["revert", &seven, "--json"]).await,
            "merge-conflicts",
            Exit::Conflict,
        );
        let details = &refused["details"];
        assert_eq!(details["conflicts"][0]["path"], "a", "{refused}");
        assert_eq!(details["conflicts"][0]["kind"], "content", "{refused}");
        assert_eq!(details["more"], false, "{refused}");
        let said = ran(&env, &["revert", &seven]).await;
        assert!(said.err.contains("can't merge a ("), "{said:?}");
        assert_eq!(files(&env).await, before);
        assert_eq!(head(&env).await, eight);

        // Over changes, or against a parent the changeset doesn't have: refused.
        failed(
            &ran(&env, &["revert", &two, "--parent", "2", "--json"]).await,
            "no-such-parent",
            Exit::Error,
        );
        write(&env, Path::new("/w/b"), b"changed\n").await;
        failed(
            &ran(&env, &["revert", &two, "--json"]).await,
            "uncommitted-changes",
            Exit::Error,
        );
        assert_eq!(head(&env).await, eight);
    });
}

#[test]
fn a_graft_applies_a_change_again_keeps_its_author_and_message_and_says_where_from() {
    in_sim(|env: SimEnv| async move {
        init(&env, Path::new("/w")).await;
        commit(&env, &[("a", "1\n2\n3\n")], "one").await;
        ok(&env, &["ws", "new", "topic"]).await;
        ok(&env, &["switch", "topic"]).await;
        let fix = commit_as(&env, &bob(), &[("a", "1\nfix\n3\n")], "fix\n\nof line 2").await;
        ok(&env, &["switch", "default"]).await;
        let later = commit(&env, &[("b", "later\n")], "later").await;

        let grafted = doc(&ok(&env, &["graft", &fix, "--json"]).await);
        assert_eq!(grafted["schema"], "urd.graft.v1", "{grafted}");
        assert_eq!(grafted["workspace"], "default", "{grafted}");
        assert_eq!(grafted["grafted"], fix.as_str(), "{grafted}");
        assert_eq!(grafted["from"], later.as_str(), "{grafted}");
        assert_eq!(grafted["written"], 1, "{grafted}");
        assert_eq!(
            files(&env).await,
            tree(&[("a", "1\nfix\n3\n"), ("b", "later\n")])
        );
        assert_eq!(ok(&env, &["status"]).await, "no changes\n");
        let original = shown(&env, &fix).await;
        let made = shown(&env, "@").await;
        assert_eq!(made["author"], original["author"], "{made}");
        assert_eq!(made["author_time"], original["author_time"], "{made}");
        assert_eq!(made["message"], original["message"], "{made}");
        assert_eq!(made["parents"][0], later.as_str(), "{made}");
        assert_ne!(made["change_id"], original["change_id"], "{made}");
        let text = ok(&env, &["show"]).await;
        assert!(
            text.contains(&format!("\ngrafted   {}\n", &fix[..12])),
            "{text}"
        );
        assert!(text.contains("author    Bob <bob@example.com>"), "{text}");

        // A head that changed the same lines: a conflict, and nothing changes.
        ok(&env, &["undo"]).await;
        let mine = commit(&env, &[("a", "1\nmine\n3\n")], "mine").await;
        let refused = failed(
            &ran(&env, &["graft", &fix, "--json"]).await,
            "merge-conflicts",
            Exit::Conflict,
        );
        assert_eq!(refused["details"]["conflicts"][0]["path"], "a", "{refused}");
        assert_eq!(head(&env).await, mine);
        assert_eq!(file(&env, "a").await, "1\nmine\n3\n");
    });
}

#[test]
#[allow(clippy::too_many_lines, reason = "one story, told in order")]
fn commit_files_commits_on_the_workspace_followed_and_on_others_without_their_files() {
    in_sim(|env: SimEnv| async move {
        init(&env, Path::new("/w")).await;
        let one = commit(
            &env,
            &[("README", "hello\n"), ("src/lib.rs", "fn a() {}\n")],
            "one",
        )
        .await;
        write(&env, Path::new("/in/new.txt"), b"new\n").await;

        // On the workspace the working copy follows: its files follow.
        let committed = doc(&ok(
            &env,
            &[
                "commit-files",
                "--put",
                "notes/new.txt=/in/new.txt",
                "--delete",
                "README",
                "--copy",
                "src/lib.rs=src/copy.rs",
                "-m",
                "by a bot",
                "--json",
            ],
        )
        .await);
        assert_eq!(committed["schema"], "urd.commit-files.v1", "{committed}");
        assert_eq!(committed["workspace"], "default", "{committed}");
        assert_eq!(committed["parent"], one.as_str(), "{committed}");
        assert_eq!(committed["put"], 1, "{committed}");
        assert_eq!(committed["deleted"], 1, "{committed}");
        assert_eq!(committed["copied"], 1, "{committed}");
        assert_eq!(committed["moved"], true, "{committed}");
        assert_eq!(committed["written"], 2, "{committed}");
        assert_eq!(committed["removed"], 1, "{committed}");
        assert_eq!(
            files(&env).await,
            tree(&[
                ("notes", DIR),
                ("notes/new.txt", "new\n"),
                ("src", DIR),
                ("src/copy.rs", "fn a() {}\n"),
                ("src/lib.rs", "fn a() {}\n"),
            ])
        );
        assert_eq!(ok(&env, &["status"]).await, "no changes\n");
        let made = shown(&env, "@").await;
        assert_eq!(made["id"], committed["changeset"], "{made}");
        assert_eq!(made["message"], "by a bot", "{made}");
        assert_eq!(made["author"]["name"], "Ada Lovelace", "{made}");
        let head_now = head(&env).await;

        // On another workspace, made where it starts: the files stay.
        let text = ok(
            &env,
            &[
                "commit-files",
                "--workspace",
                "side",
                "--put",
                "x=/in/new.txt",
                "-m",
                "side",
            ],
        )
        .await;
        assert!(text.starts_with("side: committed "), "{text}");
        assert!(!text.contains("working copy"), "{text}");
        let based = doc(&ok(
            &env,
            &[
                "commit-files",
                "--workspace",
                "based",
                "--base",
                &one,
                "--put",
                "x=/in/new.txt",
                "-m",
                "based",
                "--json",
            ],
        )
        .await);
        assert_eq!(based["parent"], one.as_str(), "{based}");
        assert_eq!(based["moved"], false, "{based}");
        assert_eq!(head(&env).await, head_now);
        assert_eq!(file(&env, "notes/new.txt").await, "new\n");
        // Without `--base`, and no ref `main`: the first changeset of a line of its own.
        let side = doc(&ok(&env, &["ws", "show", "side", "--json"]).await);
        let side_head = side["head"].as_str().unwrap().to_owned();
        assert_eq!(
            shown(&env, &side_head).await["parents"],
            Value::Array(Vec::new())
        );

        // Refused: a base for a workspace that is there, an edit that does not read, a
        // copy from a path the head lacks, changes in the working copy it would move.
        failed(
            &ran(
                &env,
                &[
                    "commit-files",
                    "--workspace",
                    "side",
                    "--base",
                    &one,
                    "--delete",
                    "x",
                    "-m",
                    "m",
                    "--json",
                ],
            )
            .await,
            "workspace-exists",
            Exit::Error,
        );
        failed(
            &ran(
                &env,
                &["commit-files", "--put", "README", "-m", "m", "--json"],
            )
            .await,
            "usage",
            Exit::Error,
        );
        failed(
            &ran(
                &env,
                &["commit-files", "--copy", "nowhere=x", "-m", "m", "--json"],
            )
            .await,
            "no-such-path",
            Exit::Error,
        );
        write(&env, Path::new("/w/src/lib.rs"), b"changed\n").await;
        failed(
            &ran(
                &env,
                &[
                    "commit-files",
                    "--delete",
                    "src/copy.rs",
                    "-m",
                    "m",
                    "--json",
                ],
            )
            .await,
            "uncommitted-changes",
            Exit::Error,
        );
        assert_eq!(head(&env).await, head_now);
    });
}
