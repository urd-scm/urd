//! What a remote repository refuses, and says why: a call without a token, or with one that
//! only reads; a sync over changes, or across histories that went separate ways. And what
//! it still answers once its server is gone.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;

use urd_auth::Token;
use urd_cli::Exit;
use urd_env::Env;

use super::common::{files, ok, on_loopback, person, urd, urd_in};
use crate::support::{Ran, mkdir, write};

/// A repository in `a` with one commit, whose remote `origin` is `url`.
async fn made<E: Env>(env: &E, a: &Path, vars: &BTreeMap<String, OsString>, url: &str) {
    mkdir(env, a).await;
    ok(env, a, vars, &["init"]).await;
    write(env, &a.join("README"), b"hello\n").await;
    ok(env, a, vars, &["commit", "-m", "one"]).await;
    ok(env, a, vars, &["remote", "add", "origin", url]).await;
}

/// Keeps `token` for the remote `origin` of the repository in `dir`.
async fn login<E: Env>(env: &E, dir: &Path, vars: &BTreeMap<String, OsString>, token: &Token) {
    let ran = urd_in(
        env,
        dir,
        vars,
        &["login", "origin", "--token"],
        token.as_str().as_bytes(),
    )
    .await;
    assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
}

/// Checks that `ran` failed with `code` and `exit`, telling to log in.
fn refused_for_token(ran: &Ran, code: &str, exit: Exit) {
    assert_eq!(ran.exit, exit, "{ran:?}");
    assert!(ran.out.contains(&format!(r#""code":"{code}""#)), "{ran:?}");
    assert!(ran.out.contains("urd login"), "{ran:?}");
}

#[test]
fn a_publish_without_a_token_or_with_one_that_reads_is_refused_with_the_servers_reason() {
    on_loopback(|env, root, server| async move {
        let vars = person(&root.join("home"), false);
        let a = root.join("a");
        made(&env, &a, &vars, &server.url()).await;

        let ran = urd(&env, &a, &vars, &["publish", "--json"]).await;
        refused_for_token(&ran, "unauthenticated", Exit::Error);

        login(&env, &a, &vars, &server.read).await;
        let ran = urd(&env, &a, &vars, &["publish", "--json"]).await;
        refused_for_token(&ran, "denied", Exit::Rejected);
        // The repository stays local, whole.
        assert_eq!(ok(&env, &a, &vars, &["status"]).await, "no changes\n");
        let listed = ok(&env, &a, &vars, &["remote", "list"]).await;
        assert!(!listed.contains("(server)"), "{listed}");

        login(&env, &a, &vars, &server.write).await;
        ok(&env, &a, &vars, &["publish"]).await;
        server.stop().await;
    });
}

#[test]
fn a_commit_without_a_token_or_with_one_that_reads_is_refused_and_changes_nothing() {
    on_loopback(|env, root, server| async move {
        let vars = person(&root.join("home"), false);
        let a = root.join("a");
        made(&env, &a, &vars, &server.url()).await;
        login(&env, &a, &vars, &server.write).await;
        ok(&env, &a, &vars, &["publish"]).await;
        let log = ok(&env, &a, &vars, &["log", "--json"]).await;
        write(&env, &a.join("README"), b"changed\n").await;

        ok(&env, &a, &vars, &["logout", "origin"]).await;
        let ran = urd(&env, &a, &vars, &["commit", "-m", "two", "--json"]).await;
        refused_for_token(&ran, "unauthenticated", Exit::Error);

        login(&env, &a, &vars, &server.read).await;
        let ran = urd(&env, &a, &vars, &["commit", "-m", "two", "--json"]).await;
        refused_for_token(&ran, "denied", Exit::Rejected);

        // Still the one commit, and the change still there to commit.
        assert_eq!(ok(&env, &a, &vars, &["log", "--json"]).await, log);
        let status = ok(&env, &a, &vars, &["status"]).await;
        assert!(status.contains("README"), "{status}");
        login(&env, &a, &vars, &server.write).await;
        ok(&env, &a, &vars, &["commit", "-m", "two"]).await;
        server.stop().await;
    });
}

#[test]
fn a_sync_over_changes_is_refused_and_leaves_them() {
    on_loopback(|env, root, server| async move {
        let vars = person(&root.join("home"), false);
        let (a, b) = (root.join("a"), root.join("b"));
        made(&env, &a, &vars, &server.url()).await;
        login(&env, &a, &vars, &server.write).await;
        ok(&env, &a, &vars, &["publish"]).await;
        ok(
            &env,
            &root,
            &vars,
            &["clone", "--materialized", &server.url(), "b"],
        )
        .await;
        write(&env, &b.join("README"), b"from b\n").await;
        ok(&env, &b, &vars, &["commit", "-m", "two"]).await;

        write(&env, &a.join("README"), b"not committed\n").await;
        let ran = urd(&env, &a, &vars, &["sync", "--json"]).await;
        assert_eq!(ran.exit, Exit::Error, "{ran:?}");
        assert!(
            ran.out.contains(r#""code":"uncommitted-changes""#),
            "{ran:?}"
        );
        let kept = files(&env, &a).await;
        assert_eq!(kept[Path::new("README")], b"not committed\n");
        server.stop().await;
    });
}

#[test]
fn a_sync_across_histories_that_went_separate_ways_is_refused() {
    on_loopback(|env, root, server| async move {
        let vars = person(&root.join("home"), false);
        let (a, b) = (root.join("a"), root.join("b"));
        made(&env, &a, &vars, &server.url()).await;
        login(&env, &a, &vars, &server.write).await;
        ok(&env, &a, &vars, &["publish", "--ref", "main"]).await;
        ok(
            &env,
            &root,
            &vars,
            &[
                "clone",
                "--materialized",
                &server.url(),
                "b",
                "--ref",
                "main",
            ],
        )
        .await;
        write(&env, &b.join("README"), b"from b\n").await;
        ok(&env, &b, &vars, &["commit", "-m", "two"]).await;

        // A commit on what `main` was: it is made, and `main` stays where b put it.
        write(&env, &a.join("other"), b"from a\n").await;
        let ran = urd(&env, &a, &vars, &["commit", "-m", "elsewhere"]).await;
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
        assert!(ran.err.contains("`main` moved on the server"), "{ran:?}");
        let before = files(&env, &a).await;

        let ran = urd(&env, &a, &vars, &["sync", "--json"]).await;
        assert_eq!(ran.exit, Exit::Conflict, "{ran:?}");
        assert!(ran.out.contains(r#""code":"diverged""#), "{ran:?}");
        assert_eq!(files(&env, &a).await, before);
        // Neither side lost anything.
        let refs_b = ok(&env, &b, &vars, &["refs"]).await;
        assert_eq!(ok(&env, &a, &vars, &["refs"]).await, refs_b);
        server.stop().await;
    });
}

#[test]
fn without_its_server_a_repository_still_reads_what_its_cache_holds() {
    on_loopback(|env, root, server| async move {
        let vars = person(&root.join("home"), false);
        let a = root.join("a");
        made(&env, &a, &vars, &server.url()).await;
        login(&env, &a, &vars, &server.write).await;
        ok(&env, &a, &vars, &["publish"]).await;
        let shown = ok(&env, &a, &vars, &["show", "--json"]).await;
        let at = shown
            .split(r#""id":""#)
            .nth(1)
            .and_then(|rest| rest.get(..64))
            .unwrap()
            .to_ascii_uppercase();
        server.stop().await;

        // An id in upper case names no ref: the cache answers alone.
        let cat = ok(&env, &a, &vars, &["cat", &format!("{at}:README")]).await;
        assert_eq!(cat, "hello\n");
        assert_eq!(ok(&env, &a, &vars, &["status"]).await, "no changes\n");

        // What only the server knows fails, saying so.
        let ran = urd(&env, &a, &vars, &["refs", "--json"]).await;
        assert_eq!(ran.exit, Exit::Retry, "{ran:?}");
        assert!(ran.out.contains(r#""code":"unreachable""#), "{ran:?}");
        assert!(ran.out.contains("cache"), "{ran:?}");
    });
}

#[test]
fn a_commit_whose_ref_cant_be_made_stays_on_the_server_and_says_why() {
    on_loopback(|env, root, server| async move {
        let vars = person(&root.join("home"), false);
        let (a, b) = (root.join("a"), root.join("b"));
        made(&env, &a, &vars, &server.url()).await;
        login(&env, &a, &vars, &server.write).await;
        ok(&env, &a, &vars, &["publish", "--ref", "topic/x"]).await;
        let out = ok(
            &env,
            &root,
            &vars,
            &[
                "clone",
                "--materialized",
                "--ref",
                "topic",
                &server.url(),
                "b",
            ],
        )
        .await;
        assert!(out.contains("it has no topic yet"), "{out}");

        // A ref `topic` can't be made beside `topic/x`.
        write(&env, &b.join("README"), b"from b\n").await;
        let ran = urd(&env, &b, &vars, &["commit", "-m", "two"]).await;
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
        let warning = ran
            .err
            .lines()
            .find(|line| line.starts_with("warning: "))
            .unwrap_or_default();
        assert!(
            warning.starts_with(
                "warning: the commit is on the server, but `topic` could not be moved to it: "
            ) && warning.contains("topic/x")
                && warning.ends_with("; `urd sync` moves it"),
            "{ran:?}"
        );
        server.stop().await;
    });
}
