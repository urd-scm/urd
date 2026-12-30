//! `urd status` on a repository without history: what it answers, for a person and for a
//! program, where it is run from, the problems it reports, and the stat cache it keeps. The
//! scenarios against a head are with `urd commit`.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use std::path::{Path, PathBuf};
use std::time::Duration;

use support::{
    answered, executable, failed_json, identity, in_sim, init, json, line, mkdir, no_vars, on_real,
    symlink, under, urd, write,
};
use urd_cli::git::IgnoreRules;
use urd_cli::repository::Location;
use urd_cli::{Exit, repo};
use urd_env::{Env, Fs};
use urd_types::id::ContentId;

/// The entry of a file added with `bytes`, of `kind`, as a document writes it.
fn added(path: &str, bytes: &[u8], kind: &str) -> String {
    format!(
        "{{\"path\":\"{path}\",\"change\":\"added\",\"was\":null,\"now\":{{\"content\":\"{}\",\
         \"size\":{},\"kind\":\"{kind}\"}}}}",
        ContentId::of(bytes),
        bytes.len()
    )
}

async fn scenarios<E: Env>(env: E, root: PathBuf) {
    let w = under(&root, "w");
    init(&env, &w).await;

    // Nothing yet.
    assert_eq!(
        urd(&env, &w, &no_vars(), &["status"]).await,
        answered("no changes\n")
    );
    assert_eq!(
        urd(&env, &w, &no_vars(), &["status", "--json"]).await,
        answered("{\"schema\":\"urd.status.v1\",\"head\":null,\"changes\":[],\"problems\":[]}\n")
    );

    // A file, an executable in a directory, a link.
    write(&env, &under(&w, "f"), b"hello\n").await;
    write(&env, &under(&w, "dir/run.sh"), b"#!/bin/sh\n").await;
    executable(&env, &under(&w, "dir/run.sh"), true).await;
    let linked = symlink(&env, Path::new("f"), &under(&w, "link")).await;
    // Where the system keeps no executable bit, a new file is regular.
    let run_kind = if cfg!(windows) && root != Path::new("/") {
        "regular"
    } else {
        "executable"
    };
    let mut changes = vec![
        added("dir/run.sh", b"#!/bin/sh\n", run_kind),
        added("f", b"hello\n", "regular"),
    ];
    if linked {
        changes.push(added("link", b"f", "symlink"));
    }
    let document = format!(
        "{{\"schema\":\"urd.status.v1\",\"head\":null,\"changes\":[{}],\"problems\":[]}}\n",
        changes.join(",")
    );
    assert_eq!(
        urd(&env, &w, &no_vars(), &["status", "--json"]).await,
        answered(&document)
    );
    let mut text = line('A', &["dir", "run.sh"]) + &line('A', &["f"]);
    if linked {
        text += &line('A', &["link"]);
    }
    assert_eq!(
        urd(&env, &w, &no_vars(), &["status"]).await,
        answered(&text)
    );

    // From a directory below the top: paths for a person from there, in JSON from the top.
    let dir = under(&w, "dir");
    let mut text = line('A', &["run.sh"]) + &line('A', &["..", "f"]);
    if linked {
        text += &line('A', &["..", "link"]);
    }
    assert_eq!(
        urd(&env, &dir, &no_vars(), &["status"]).await,
        answered(&text)
    );
    assert_eq!(
        urd(&env, &dir, &no_vars(), &["status", "--json"]).await,
        answered(&document)
    );

    // From outside, with -R.
    let mut text = line('A', &["w", "dir", "run.sh"]) + &line('A', &["w", "f"]);
    if linked {
        text += &line('A', &["w", "link"]);
    }
    assert_eq!(
        urd(&env, &root, &no_vars(), &["-R", "w", "status"]).await,
        answered(&text)
    );
}

/// A directory of the head listed by the id its parent's listing gave is the directory at
/// its path, never another of the same name: twenty directories at the top, more than a
/// status lists at once, the first of them holding a directory named as the last.
#[test]
fn a_directory_is_listed_at_its_path_not_by_its_name() {
    let answer = in_sim(|env| async move {
        let w = PathBuf::from("/w");
        init(&env, &w).await;
        for d in 0..20 {
            let name = format!("d{d:02}");
            write(&env, &w.join(&name).join("f"), name.as_bytes()).await;
        }
        write(&env, &w.join("d00").join("d19").join("g"), b"nested").await;
        let ran = urd(&env, &w, &identity(), &["commit", "-m", "first"]).await;
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
        urd(&env, &w, &no_vars(), &["status"]).await
    });
    assert_eq!(answer.exit, Exit::Ok, "{answer:?}");
    assert_eq!(answer.out, "no changes\n");
}

#[test]
fn the_scenarios_on_the_simulated_disk() {
    in_sim(|env| scenarios(env, PathBuf::from("/")));
}

#[test]
fn the_scenarios_on_a_real_disk() {
    on_real(scenarios);
}

/// An ignore file that can't be applied, and a name too long for a repository.
#[test]
fn problems_as_text_and_as_json() {
    let long = "n".repeat(300);
    let name = long.clone();
    let (text, document) = in_sim(|env| async move {
        let w = Path::new("/w");
        init(&env, w).await;
        write(&env, &w.join(".urdignore"), b"\xff\n").await;
        write(&env, &w.join(&name), b"x").await;
        let text = urd(&env, w, &no_vars(), &["status"]).await;
        let document = urd(&env, w, &no_vars(), &["status", "--json"]).await;
        (text, document)
    });
    let expected = format!(
        "{{\"schema\":\"urd.status.v1\",\"head\":null,\"changes\":[{}],\"problems\":[\
         {{\"path\":\".urdignore\",\"exact\":true,\"problem\":\"ignore-not-utf8\"}},\
         {{\"path\":\"{long}\",\"exact\":true,\"problem\":\"invalid-name\",\
         \"reason\":\"name-too-long\"}}]}}\n",
        added(".urdignore", b"\xff\n", "regular")
    );
    assert_eq!(document, answered(&expected));
    let expected = format!(
        "A  .urdignore\n\
         !  .urdignore: an ignore file that is not UTF-8: none of its lines apply\n\
         !  {long}: the name can't be in a repository: component of 300 bytes at byte 0, \
         more than 255\n"
    );
    assert_eq!(text, answered(&expected));
}

/// A name that is not UTF-8 is written with replacement characters, and said so.
#[cfg(unix)]
#[test]
fn a_name_that_is_not_utf8() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;

    let (text, document) = in_sim(|env| async move {
        let w = Path::new("/w");
        init(&env, w).await;
        write(&env, &w.join("d").join(OsStr::from_bytes(b"caf\xe9")), b"x").await;
        let text = urd(&env, w, &no_vars(), &["status"]).await;
        let document = urd(&env, w, &no_vars(), &["status", "--json"]).await;
        (text, document)
    });
    assert_eq!(
        document,
        answered(
            "{\"schema\":\"urd.status.v1\",\"head\":null,\"changes\":[],\"problems\":[\
             {\"path\":\"d/caf\u{fffd}\",\"exact\":false,\"problem\":\"not-utf8\"}]}\n"
        )
    );
    assert_eq!(text, answered("!  d/caf\u{fffd}: the name is not UTF-8\n"));
}

/// A socket, on a real disk: a problem, never a change.
#[cfg(unix)]
#[test]
fn a_special_file_on_a_real_disk() {
    let ran = on_real(|env, root| async move {
        let w = root.join("w");
        init(&env, &w).await;
        let _socket = std::os::unix::net::UnixListener::bind(w.join("app.sock")).unwrap();
        urd(&env, &w, &no_vars(), &["status", "--json"]).await
    });
    assert_eq!(
        ran,
        answered(
            "{\"schema\":\"urd.status.v1\",\"head\":null,\"changes\":[],\"problems\":[\
             {\"path\":\"app.sock\",\"exact\":true,\"problem\":\"special\"}]}\n"
        )
    );
}

#[test]
fn a_repository_whose_making_did_not_finish_is_incomplete() {
    let ran = in_sim(|env| async move {
        mkdir(&env, Path::new("/w/.urd")).await;
        urd(&env, Path::new("/w"), &no_vars(), &["status", "--json"]).await
    });
    let dir = Path::new("/w").join(".urd");
    let message = format!(
        "the repository in {} is incomplete: its making did not finish",
        dir.display()
    );
    let hint = format!(
        "run `urd init` again in {} to finish it",
        Path::new("/w").display()
    );
    let document = format!(
        "{{\"schema\":\"urd.error.v1\",\"code\":\"incomplete-repository\",\"exit\":1,\
         \"message\":{},\"hint\":{},\"details\":{{\"dir\":{}}}}}",
        serde_json::to_string(&message).unwrap(),
        serde_json::to_string(&hint).unwrap(),
        json(&dir)
    );
    let err = format!("urd: {message}\nhint: {hint}\n");
    assert_eq!(ran, failed_json(Exit::Error, &document, &err));
}

#[test]
fn outside_a_repository() {
    let ran = in_sim(|env| async move {
        mkdir(&env, Path::new("/w")).await;
        urd(&env, Path::new("/w"), &no_vars(), &["status"]).await
    });
    assert_eq!(ran.exit, Exit::Error);
    assert!(ran.err.starts_with("urd: not in a repository"), "{ran:?}");
}

/// The cache is saved after a status that read files, and spares reading them at the next,
/// once they have settled; a status that changed nothing does not save it again.
#[test]
fn the_stat_cache_spares_reading_settled_files() {
    let (first, second, saved) = in_sim(|env| async move {
        let w = Path::new("/w");
        init(&env, w).await;
        for name in ["a", "b", "c"] {
            write(&env, &w.join("d").join(name), name.as_bytes()).await;
        }
        // Long enough for every file to settle before it is read.
        tokio::time::sleep(Duration::from_secs(300)).await;
        let location = Location::of_top(w.to_path_buf());
        let first = scan(&env, &location).await;
        let cache = repo::wc_dir(&location).join(repo::STAT_CACHE_FILE);
        let (fs, at) = (env.fs().clone(), cache.clone());
        let saved = env
            .blocking(move || fs.metadata(&at))
            .await
            .unwrap()
            .modified;
        tokio::time::sleep(Duration::from_secs(1)).await;
        let second = scan(&env, &location).await;
        let (fs, at) = (env.fs().clone(), cache);
        let again = env
            .blocking(move || fs.metadata(&at))
            .await
            .unwrap()
            .modified;
        (first, second, saved == again)
    });
    assert_eq!((first.read, first.trusted), (3, 0));
    assert_eq!((second.read, second.trusted), (0, 3));
    assert!(saved, "a status that changed nothing saved the cache");
}

/// A stat cache that can't be saved is a warning: the status answers all the same.
#[test]
fn a_cache_that_can_not_be_saved_is_a_warning() {
    let ran = in_sim(|env| async move {
        let w = Path::new("/w");
        init(&env, w).await;
        write(&env, &w.join("f"), b"f").await;
        // The directory of the cache is gone.
        let (fs, wc) = (env.fs().clone(), w.join(".urd").join("wc"));
        env.blocking(move || fs.remove_dir(&wc)).await.unwrap();
        urd(&env, w, &no_vars(), &["status"]).await
    });
    assert_eq!((ran.exit, ran.out.as_str()), (Exit::Ok, "A  f\n"));
    let cache = Path::new("/w").join(".urd").join("wc").join("stat-cache");
    let start = format!("warning: can't save the stat cache {}: ", cache.display());
    assert!(ran.err.starts_with(&start), "{ran:?}");
    assert!(
        ran.err
            .ends_with(": the next status reads the files again\n"),
        "{ran:?}"
    );
    assert_eq!(ran.err.lines().count(), 1, "{ran:?}");
}

/// What a status of the working copy at `location` did.
async fn scan<E: Env>(env: &E, location: &Location) -> urd_wc::Stats {
    let opened = repo::open(env, location).await.unwrap();
    let mut warnings = Vec::new();
    let scanned = repo::scan(
        env,
        &opened.engine,
        location,
        &IgnoreRules::urd(),
        &mut warnings,
    )
    .await;
    opened.local.close().await.unwrap();
    assert_eq!(warnings, Vec::<String>::new());
    scanned.unwrap().status.stats
}
