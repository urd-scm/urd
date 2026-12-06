//! `urd init`: where it makes a repository, what it answers, and each way it fails, on the
//! simulated disk and on a real one.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

mod support;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use support::{
    answered, failed_json, in_sim, json, mkdir, on_real, snapshot, under, urd, vars, write,
};
use urd_cli::repository::Location;
use urd_cli::{Exit, repo};
use urd_env::{EntryKind, Env, Fs};
use urd_local::{Local, Options};
use urd_meta::{KeyRange, MetaBackend};

/// The top of a working copy at `relative` under `root`, as `init` names it: joined to the
/// working directory, its names kept.
fn top(root: &Path, relative: &str) -> PathBuf {
    under(root, relative).components().collect()
}

fn no_vars() -> BTreeMap<String, OsString> {
    BTreeMap::new()
}

/// Checks that a whole repository is at `top`: its directories, and that it opens.
async fn whole<E: Env>(env: &E, top: &Path) {
    let location = Location::of_top(top.to_path_buf());
    let (fs, wc) = (env.fs().clone(), repo::wc_dir(&location));
    let kind = env.blocking(move || fs.metadata(&wc)).await.unwrap().kind;
    assert_eq!(kind, EntryKind::Dir);
    let opened = repo::open(env, &location).await;
    let Ok(opened) = opened else {
        panic!("{} does not open: {:?}", top.display(), opened.err());
    };
    opened.local.close().await.unwrap();
}

/// What the working copy at `top` holds, its repository included: every file and
/// directory, with what each holds; but for the metadata store's file, whose bytes change
/// when it is opened, what the store holds, each key with its value and version.
async fn held<E: Env>(env: &E, top: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut found = snapshot(env, top).await;
    let file = Path::new(".urd")
        .join("store")
        .join("meta")
        .join("meta.redb");
    let store = repo::store_dir(&Location::of_top(top.to_path_buf()));
    let local = Local::open(env.clone(), &store, Options::default())
        .await
        .unwrap();
    let entries = local
        .meta()
        .scan(KeyRange::all(), usize::MAX)
        .await
        .unwrap()
        .value;
    local.close().await.unwrap();
    let mut dump = Vec::new();
    for (key, entry) in entries {
        dump.extend(format!("{key:?} {:?} {}\n", entry.value, entry.version).into_bytes());
    }
    assert!(found.insert(file, dump).is_some());
    found
}

/// The scenarios on either disk, under `root`.
async fn scenarios<E: Env>(env: E, root: PathBuf) {
    // In an empty directory, the working directory.
    let w = under(&root, "w");
    mkdir(&env, &w).await;
    let ran = urd(&env, &w, &no_vars(), &["init"]).await;
    let made = top(&root, "w");
    assert_eq!(
        ran,
        answered(&format!("made a repository in {}\n", made.display()))
    );
    whole(&env, &made).await;

    // In a new directory, with its parents, named from the working directory.
    let x = under(&root, "x");
    mkdir(&env, &x).await;
    let ran = urd(&env, &x, &no_vars(), &["init", "new/deeper", "--json"]).await;
    let made = top(&root, "x/new/deeper");
    assert_eq!(
        ran,
        answered(&format!(
            "{{\"schema\":\"urd.init.v1\",\"top\":{}}}\n",
            json(&made)
        ))
    );
    whole(&env, &made).await;

    // Named by -R, when no directory is given.
    let ran = urd(&env, &x, &no_vars(), &["-R", "other", "init", "--json"]).await;
    assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
    whole(&env, &top(&root, "x/other")).await;

    // Twice: it fails, and changes nothing.
    let before = held(&env, &w).await;
    let ran = urd(&env, &w, &no_vars(), &["init"]).await;
    assert_eq!(ran.exit, Exit::Error, "{ran:?}");
    assert!(
        ran.err.starts_with("urd: ") && ran.err.contains("is a repository already"),
        "{ran:?}"
    );
    assert_eq!(held(&env, &w).await, before);

    // Inside a working copy, at any depth below its top.
    let deep = under(&root, "w/a/b");
    mkdir(&env, &deep).await;
    let ran = urd(&env, &deep, &no_vars(), &["init", "--json"]).await;
    assert_eq!(ran.exit, Exit::Error, "{ran:?}");
    let document: serde_json::Value = serde_json::from_str(&ran.out).unwrap();
    assert_eq!(document["code"], "inside-repository");
    assert_eq!(held(&env, &w).await.len(), before.len() + 2);
}

#[test]
fn the_scenarios_on_the_simulated_disk() {
    in_sim(|env| scenarios(env, PathBuf::from("/")));
}

#[test]
fn the_scenarios_on_a_real_disk() {
    on_real(scenarios);
}

#[test]
fn a_whole_repository_is_refused() {
    let (ran, json_ran) = in_sim(|env| async move {
        let w = Path::new("/w");
        mkdir(&env, w).await;
        assert_eq!(urd(&env, w, &no_vars(), &["init"]).await.exit, Exit::Ok);
        let ran = urd(&env, w, &no_vars(), &["init"]).await;
        let json_ran = urd(&env, Path::new("/"), &no_vars(), &["init", "w", "--json"]).await;
        (ran, json_ran)
    });
    let made = top(Path::new("/"), "w");
    let err = format!(
        "urd: {} is a repository already\nhint: `urd status` shows what changed in it\n",
        made.display()
    );
    assert_eq!(
        ran,
        support::Ran {
            exit: Exit::Error,
            out: String::new(),
            err: err.clone(),
        }
    );
    let document = format!(
        "{{\"schema\":\"urd.error.v1\",\"code\":\"already-a-repository\",\"exit\":1,\
         \"message\":{},\"hint\":\"`urd status` shows what changed in it\",\
         \"details\":{{\"top\":{}}}}}",
        serde_json::to_string(&format!("{} is a repository already", made.display())).unwrap(),
        json(&made)
    );
    assert_eq!(json_ran, failed_json(Exit::Error, &document, &err));
}

#[test]
fn a_repository_inside_a_working_copy_is_refused() {
    let ran = in_sim(|env| async move {
        mkdir(&env, Path::new("/w")).await;
        assert_eq!(
            urd(&env, Path::new("/w"), &no_vars(), &["init"]).await.exit,
            Exit::Ok
        );
        // The directory need not exist: it would be made.
        urd(
            &env,
            Path::new("/w"),
            &no_vars(),
            &["init", "a/b", "--json"],
        )
        .await
    });
    let (inner, outer) = (top(Path::new("/"), "w/a/b"), top(Path::new("/"), "w"));
    let message = format!(
        "{} is inside the working copy of the repository in {}",
        inner.display(),
        outer.display()
    );
    let hint = "a working copy can't hold another: make the repository elsewhere";
    let document = format!(
        "{{\"schema\":\"urd.error.v1\",\"code\":\"inside-repository\",\"exit\":1,\
         \"message\":{},\"hint\":\"{hint}\",\"details\":{{\"top\":{},\"outer\":{}}}}}",
        serde_json::to_string(&message).unwrap(),
        json(&inner),
        json(&outer)
    );
    let err = format!("urd: {message}\nhint: {hint}\n");
    assert_eq!(ran, failed_json(Exit::Error, &document, &err));
}

#[test]
fn a_store_held_by_another_is_in_use() {
    let (ran, waited) = in_sim(|env| async move {
        let w = Path::new("/w");
        mkdir(&env, w).await;
        assert_eq!(urd(&env, w, &no_vars(), &["init"]).await.exit, Exit::Ok);
        let store = repo::store_dir(&Location::of_top(w.to_path_buf()));
        let held = Local::open(env.clone(), &store, Options::default())
            .await
            .unwrap();
        let start = tokio::time::Instant::now();
        let ran = urd(&env, w, &no_vars(), &["init", "--json"]).await;
        let waited = start.elapsed();
        held.close().await.unwrap();
        (ran, waited)
    });
    assert!(
        waited >= repo::LOCK_WAIT && waited < repo::LOCK_WAIT * 2,
        "{waited:?}"
    );
    let lock = top(Path::new("/"), "w")
        .join(".urd")
        .join("store")
        .join("lock");
    let message = format!(
        "the repository is in use: another command holds its lock, {}",
        lock.display()
    );
    let hint = "try again once the other command is done";
    let document = format!(
        "{{\"schema\":\"urd.error.v1\",\"code\":\"in-use\",\"exit\":4,\"message\":{},\
         \"hint\":\"{hint}\",\"details\":{{\"lock\":{}}}}}",
        serde_json::to_string(&message).unwrap(),
        json(&lock)
    );
    let err = format!("urd: {message}\nhint: {hint}\n");
    assert_eq!(ran, failed_json(Exit::Retry, &document, &err));
}

#[test]
fn a_store_of_a_later_version_is_an_unknown_format() {
    let ran = in_sim(|env| async move {
        let format = Path::new("/w").join(".urd").join("store").join("format");
        write(&env, &format, b"urd-local 9\n").await;
        urd(&env, Path::new("/w"), &no_vars(), &["init", "--json"]).await
    });
    let file = Path::new("/w").join(".urd").join("store").join("format");
    let message = format!(
        "can't open the repository: {} holds \"urd-local 9\\n\", not \"urd-local 1\\n\": the \
         repository may have been made by a later version of Urd",
        file.display()
    );
    let hint = "a later version of urd made it: use that version";
    let document = format!(
        "{{\"schema\":\"urd.error.v1\",\"code\":\"unknown-format\",\"exit\":1,\"message\":{},\
         \"hint\":\"{hint}\",\"details\":{{\"file\":{},\"found\":\"urd-local 9\\\\n\"}}}}",
        serde_json::to_string(&message).unwrap(),
        json(&file)
    );
    let err = format!("urd: {message}\nhint: {hint}\n");
    assert_eq!(ran, failed_json(Exit::Error, &document, &err));
}

#[test]
fn a_store_that_lost_a_part_is_damaged() {
    let ran = in_sim(|env| async move {
        let w = Path::new("/w");
        mkdir(&env, w).await;
        assert_eq!(urd(&env, w, &no_vars(), &["init"]).await.exit, Exit::Ok);
        let meta = w.join(".urd").join("store").join("meta").join("meta.redb");
        let fs = env.fs().clone();
        env.blocking(move || fs.remove_file(&meta)).await.unwrap();
        urd(&env, w, &no_vars(), &["init", "--json"]).await
    });
    let file = Path::new("/w")
        .join(".urd")
        .join("store")
        .join("meta")
        .join("meta.redb");
    let message = format!(
        "the repository is damaged: {} is missing: the repository lost one of its stores",
        file.display()
    );
    let document = format!(
        "{{\"schema\":\"urd.error.v1\",\"code\":\"damaged-repository\",\"exit\":1,\
         \"message\":{},\"hint\":null,\"details\":{{\"path\":{}}}}}",
        serde_json::to_string(&message).unwrap(),
        json(&file)
    );
    let err = format!("urd: {message}\n");
    assert_eq!(ran, failed_json(Exit::Error, &document, &err));
}

#[test]
fn the_variable_names_the_directory_when_nothing_else_does() {
    let made = in_sim(|env| async move {
        mkdir(&env, Path::new("/w")).await;
        let named = vars(&[("URD_REPOSITORY", "v")]);
        let ran = urd(&env, Path::new("/w"), &named, &["init", "--json"]).await;
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
        let document: serde_json::Value = serde_json::from_str(&ran.out).unwrap();
        // A directory named on the line wins over it.
        let ran = urd(&env, Path::new("/w"), &named, &["init", "d", "--json"]).await;
        let other: serde_json::Value = serde_json::from_str(&ran.out).unwrap();
        (document["top"].clone(), other["top"].clone())
    });
    let expected =
        |relative| serde_json::Value::String(top(Path::new("/"), relative).display().to_string());
    assert_eq!(made, (expected("w/v"), expected("w/d")));
}
