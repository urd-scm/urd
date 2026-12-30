//! Two people on one server, their working copies following `main`: a repository with
//! history published, cloned by another, who commits and moves `main`; the first syncs and
//! has the commit. Over the loopback and in the simulation.

use std::path::Path;

use urd_auth::Token;
use urd_cli::Exit;
use urd_env::Env;

use super::common::{files, ok, on_loopback, on_turmoil, person, urd_in};
use super::server::sim_url;
use crate::support::{executable, mkdir, write};

/// The whole story, in `root`, against the repository at `url`, with `token`; `plain` for a
/// server off the loopback.
async fn two_people<E: Env>(env: &E, root: &Path, url: &str, token: &Token, plain: bool) {
    let a = root.join("a");
    let b = root.join("b");
    let vars = person(&root.join("home"), plain);

    // A repository with history, made here.
    mkdir(env, &a).await;
    ok(env, &a, &vars, &["init"]).await;
    write(env, &a.join("README"), b"hello\n").await;
    write(env, &a.join("src").join("lib.rs"), b"pub fn one() {}\n").await;
    write(env, &a.join("bin").join("run"), b"#!/bin/sh\necho run\n").await;
    executable(env, &a.join("bin").join("run"), true).await;
    ok(env, &a, &vars, &["commit", "-m", "one"]).await;
    write(env, &a.join("README"), b"hello again\n").await;
    write(env, &a.join("docs").join("guide.md"), b"# Guide\n").await;
    ok(env, &a, &vars, &["commit", "-m", "two"]).await;
    let log = ok(env, &a, &vars, &["log", "--json"]).await;
    let tree = ok(env, &a, &vars, &["ls", "--recursive", "--json"]).await;

    // Published: the same ids and the same trees, now read from the server, with `main`
    // made at the head.
    ok(env, &a, &vars, &["remote", "add", "origin", url]).await;
    let login = urd_in(
        env,
        &a,
        &vars,
        &["login", "origin", "--token"],
        token.as_str().as_bytes(),
    )
    .await;
    assert_eq!(login.exit, Exit::Ok, "{login:?}");
    ok(env, &a, &vars, &["publish", "--ref", "main"]).await;
    let log = log.replacen(r#""refs":[]"#, r#""refs":["main"]"#, 1);
    assert_eq!(ok(env, &a, &vars, &["log", "--json"]).await, log);
    assert_eq!(
        ok(env, &a, &vars, &["ls", "--recursive", "--json"]).await,
        tree
    );
    let refs = ok(env, &a, &vars, &["refs"]).await;
    assert!(refs.trim_end().ends_with(" main"), "{refs}");
    assert_eq!(ok(env, &a, &vars, &["status"]).await, "no changes\n");

    // A second folder clones it, commits, and moves `main`.
    ok(
        env,
        root,
        &vars,
        &["clone", "--materialized", url, "b", "--ref", "main"],
    )
    .await;
    assert_eq!(files(env, &b).await, files(env, &a).await);
    assert_eq!(ok(env, &b, &vars, &["status"]).await, "no changes\n");
    assert_eq!(ok(env, &b, &vars, &["log", "--json"]).await, log);
    write(env, &b.join("README"), b"hello from b\n").await;
    write(env, &b.join("src").join("two.rs"), b"pub fn two() {}\n").await;
    ok(env, &b, &vars, &["commit", "-m", "three"]).await;
    let moved = ok(env, &b, &vars, &["log", "--json"]).await;
    assert_ne!(moved, log);

    // The first syncs, and has the commit, its files and its history.
    ok(env, &a, &vars, &["sync"]).await;
    assert_eq!(files(env, &a).await, files(env, &b).await);
    assert_eq!(ok(env, &a, &vars, &["log", "--json"]).await, moved);
    assert_eq!(ok(env, &a, &vars, &["status"]).await, "no changes\n");
    assert_eq!(
        ok(env, &a, &vars, &["refs"]).await,
        ok(env, &b, &vars, &["refs"]).await
    );
}

#[test]
fn two_people_work_through_a_server_on_the_loopback() {
    on_loopback(|env, root, server| async move {
        two_people(&env, &root, &server.url(), &server.write, false).await;
        server.stop().await;
    });
}

#[test]
fn two_people_work_through_a_server_in_the_simulation() {
    on_turmoil(3, |env, minted| async move {
        let (write, _) = minted.wait().await;
        two_people(&env, Path::new("/w"), &sim_url(), &write, true).await;
    });
}
