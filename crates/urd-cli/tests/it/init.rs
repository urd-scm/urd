//! `urd init`: where it makes a repository, what it answers, and each way it fails, on the
//! simulated disk and on a real one.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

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
            "{{\"schema\":\"urd.init.v1\",\"top\":{},\"git\":null}}\n",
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

    // Inside a working copy, at any depth below its top: a repository of its own.
    let deep = under(&root, "w/a/b");
    mkdir(&env, &deep).await;
    let ran = urd(&env, &deep, &no_vars(), &["init", "--json"]).await;
    assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
    whole(&env, &top(&root, "w/a/b")).await;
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
fn a_repository_inside_a_working_copy_is_made() {
    let (ran, outer, inner) = in_sim(|env| async move {
        mkdir(&env, Path::new("/w")).await;
        assert_eq!(
            urd(&env, Path::new("/w"), &no_vars(), &["init"]).await.exit,
            Exit::Ok
        );
        let before = snapshot(&env, Path::new("/w/.urd")).await;
        // The directory need not exist: it is made.
        let ran = urd(
            &env,
            Path::new("/w"),
            &no_vars(),
            &["init", "a/b", "--json"],
        )
        .await;
        whole(&env, Path::new("/w/a/b")).await;
        // The outer repository is as it was.
        let outer = snapshot(&env, Path::new("/w/.urd")).await == before;
        // Each repository's commands find their own.
        let inner = urd(&env, Path::new("/w/a/b"), &no_vars(), &["status", "--json"]).await;
        (ran, outer, inner)
    });
    let inner_top = top(Path::new("/"), "w/a/b");
    assert_eq!(
        ran,
        answered(&format!(
            "{{\"schema\":\"urd.init.v1\",\"top\":{},\"git\":null}}\n",
            json(&inner_top)
        ))
    );
    assert!(outer);
    assert_eq!(
        inner,
        answered("{\"schema\":\"urd.status.v1\",\"head\":null,\"changes\":[],\"problems\":[]}\n")
    );
}

/// What `init` leaves of git's files and its configuration in the working copy `w`: the
/// lines of `.git/info/exclude`, and `.urd/config.toml`, if they are there.
async fn git_files<E: Env>(env: &E, w: &Path) -> (Option<String>, Option<String>) {
    let files = snapshot(env, w).await;
    let text = |path: PathBuf| {
        files
            .get(&path)
            .map(|bytes| String::from_utf8(bytes.clone()).unwrap())
    };
    (
        text(Path::new(".git").join("info").join("exclude")),
        text(Path::new(".urd").join("config.toml")),
    )
}

/// The configuration `init` writes in a git checkout.
const GIT_CONFIG: &str = "# Made by `urd init` in a git checkout: a status follows git's ignore \
                          rules too.\n[ignore]\ngit = true\n";

#[test]
fn in_a_git_checkout_init_follows_git_s_rules_and_excludes_its_directory() {
    // `.git/info/exclude` missing (as `git init --template=` leaves it), with other lines,
    // and with a last line that does not end.
    for (exclude, after) in [
        (None, "/.urd/\n"),
        (Some("# git's own\n*.o\n"), "# git's own\n*.o\n/.urd/\n"),
        (Some("*.o"), "*.o\n/.urd/\n"),
    ] {
        let (ran, files) = in_sim(move |env| async move {
            let w = Path::new("/w");
            mkdir(&env, &w.join(".git")).await;
            if let Some(text) = exclude {
                write(
                    &env,
                    &w.join(".git").join("info").join("exclude"),
                    text.as_bytes(),
                )
                .await;
            }
            let ran = urd(&env, w, &no_vars(), &["init"]).await;
            (ran, git_files(&env, w).await)
        });
        let w = top(Path::new("/"), "w");
        let (config, exclude_file) = (
            w.join(".urd").join("config.toml"),
            w.join(".git").join("info").join("exclude"),
        );
        assert_eq!(
            ran,
            answered(&format!(
                "made a repository in {}\nin a git checkout: it follows git's ignore rules \
                 (`ignore.git` in {})\nadded /.urd/ to {}\n",
                w.display(),
                config.display(),
                exclude_file.display()
            )),
            "{exclude:?}"
        );
        assert_eq!(
            files,
            (Some(after.to_owned()), Some(GIT_CONFIG.to_owned())),
            "{exclude:?}"
        );
    }
}

#[test]
fn init_run_again_adds_its_line_once_and_on_a_whole_repository_changes_nothing() {
    let (first, again, whole_again, files) = in_sim(|env| async move {
        let w = Path::new("/w");
        // As a cut left it: the key and the line written, the store not made.
        write(
            &env,
            &w.join(".git").join("info").join("exclude"),
            b"*.o\n/.urd/\n",
        )
        .await;
        write(
            &env,
            &w.join(".urd").join("config.toml"),
            GIT_CONFIG.as_bytes(),
        )
        .await;
        let first = urd(&env, w, &no_vars(), &["init", "--json"]).await;
        let files = git_files(&env, w).await;
        // Whole now: run again, it changes nothing, even where the line was taken out.
        write(&env, &w.join(".git").join("info").join("exclude"), b"*.o\n").await;
        let again = urd(&env, w, &no_vars(), &["init", "--json"]).await;
        let whole_again = git_files(&env, w).await;
        (first, again, whole_again, files)
    });
    let w = top(Path::new("/"), "w");
    let exclude = w.join(".git").join("info").join("exclude");
    assert_eq!(
        first,
        answered(&format!(
            "{{\"schema\":\"urd.init.v1\",\"top\":{},\"git\":{{\"ignore_rules\":true,\
             \"exclude\":{},\"added\":false}}}}\n",
            json(&w),
            json(&exclude)
        ))
    );
    assert_eq!(
        files,
        (
            Some("*.o\n/.urd/\n".to_owned()),
            Some(GIT_CONFIG.to_owned())
        )
    );
    assert_eq!(again.exit, Exit::Error, "{again:?}");
    assert!(again.out.contains("\"already-a-repository\""), "{again:?}");
    assert_eq!(
        whole_again,
        (Some("*.o\n".to_owned()), Some(GIT_CONFIG.to_owned()))
    );
}

#[test]
fn a_line_of_git_s_exclusions_that_ends_in_cr_is_the_line_init_adds() {
    // Written with CRLF line ends, as on Windows: `/.urd/` is there already.
    let (ran, files) = in_sim(|env| async move {
        let w = Path::new("/w");
        let exclude = w.join(".git").join("info").join("exclude");
        write(&env, &exclude, b"*.o\r\n/.urd/\r\n").await;
        let ran = urd(&env, w, &no_vars(), &["init", "--json"]).await;
        (ran, git_files(&env, w).await)
    });
    let document: serde_json::Value = serde_json::from_str(&ran.out).unwrap();
    assert_eq!(document["git"]["added"], false, "{ran:?}");
    assert_eq!(files.0.as_deref(), Some("*.o\r\n/.urd/\r\n"));
}

#[test]
fn a_configuration_there_before_keeps_its_word() {
    // Made by hand before `init`: what it says of git's rules stands; without a word, the
    // key is added after what it holds.
    for (before, after, follows) in [
        ("[ignore]\ngit = false\n", "[ignore]\ngit = false\n", false),
        (
            "[user]\nname = \"Ann\"\n",
            "[user]\nname = \"Ann\"\n\n[ignore]\ngit = true\n",
            true,
        ),
    ] {
        let (ran, files) = in_sim(move |env| async move {
            let w = Path::new("/w");
            mkdir(&env, &w.join(".git")).await;
            write(&env, &w.join(".urd").join("config.toml"), before.as_bytes()).await;
            let ran = urd(&env, w, &no_vars(), &["init", "--json"]).await;
            (ran, git_files(&env, w).await)
        });
        let document: serde_json::Value = serde_json::from_str(&ran.out).unwrap();
        assert_eq!(document["git"]["ignore_rules"], follows, "{ran:?}");
        assert_eq!(files.1.as_deref(), Some(after), "{before:?}");
    }
}

#[test]
fn in_a_git_worktree_the_line_goes_to_the_common_directory() {
    // `.git` is a file, as in a worktree of git: its directory is the main checkout's.
    let (ran, files) = in_sim(|env| async move {
        let main = Path::new("/main");
        let w = Path::new("/w");
        let worktree = main.join(".git").join("worktrees").join("w");
        write(&env, &worktree.join("commondir"), b"../..\n").await;
        write(&env, &w.join(".git"), b"gitdir: /main/.git/worktrees/w\n").await;
        let ran = urd(&env, w, &no_vars(), &["init", "--json"]).await;
        (ran, git_files(&env, main).await)
    });
    let document: serde_json::Value = serde_json::from_str(&ran.out).unwrap();
    assert_eq!(document["git"]["ignore_rules"], true, "{ran:?}");
    assert_eq!(document["git"]["added"], true, "{ran:?}");
    // `..` taken by names, from the worktree's directory as `.git` names it.
    let exclude = Path::new("/main/.git/worktrees/w")
        .components()
        .take(3)
        .collect::<PathBuf>()
        .join("info")
        .join("exclude");
    assert_eq!(
        document["git"]["exclude"],
        exclude.display().to_string(),
        "{ran:?}"
    );
    assert_eq!(files.0.as_deref(), Some("/.urd/\n"));
}

#[test]
fn elsewhere_init_says_nothing_of_git() {
    let (ran, files) = in_sim(|env| async move {
        let w = Path::new("/w");
        mkdir(&env, w).await;
        // A `.git` above the top does not count: only one in it.
        mkdir(&env, Path::new("/.git")).await;
        let ran = urd(&env, w, &no_vars(), &["init"]).await;
        (ran, git_files(&env, w).await)
    });
    assert_eq!(
        ran,
        answered(&format!(
            "made a repository in {}\n",
            top(Path::new("/"), "w").display()
        ))
    );
    assert_eq!(files, (None, None));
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
fn a_store_a_server_holds_is_in_use_by_the_server() {
    let (served, left) = in_sim(|env| async move {
        let w = Path::new("/w");
        mkdir(&env, w).await;
        assert_eq!(urd(&env, w, &no_vars(), &["init"]).await.exit, Exit::Ok);
        let location = Location::of_top(w.to_path_buf());
        let held = Local::open(env.clone(), &repo::store_dir(&location), Options::default())
            .await
            .unwrap();
        // The server's lock beside the store, held as long as the server holds the store.
        let served = location.dir.join(repo::SERVED_FILE);
        let lock = env
            .fs()
            .try_lock(&served, urd_env::LockKind::Exclusive)
            .unwrap()
            .unwrap();
        let by_server = urd(&env, w, &no_vars(), &["init", "--json"]).await;
        // A server gone leaves the file, unlocked: the store busy is another command's.
        drop(lock);
        let by_other = urd(&env, w, &no_vars(), &["log"]).await;
        held.close().await.unwrap();
        (by_server, by_other)
    });
    let lock = top(Path::new("/"), "w")
        .join(".urd")
        .join("store")
        .join("lock");
    let message = format!(
        "the repository is served by urdd, which holds it open: its lock is {}",
        lock.display()
    );
    let hint = "reach it through the server, or stop the server to use it here";
    let document = format!(
        "{{\"schema\":\"urd.error.v1\",\"code\":\"in-use\",\"exit\":4,\"message\":{},\
         \"hint\":\"{hint}\",\"details\":{{\"lock\":{}}}}}",
        serde_json::to_string(&message).unwrap(),
        json(&lock)
    );
    let err = format!("urd: {message}\nhint: {hint}\n");
    assert_eq!(served, failed_json(Exit::Retry, &document, &err));
    assert_eq!(left.exit, Exit::Retry);
    assert!(
        left.err
            .starts_with("urd: the repository is in use: another command holds its lock"),
        "{}",
        left.err
    );
}

#[test]
fn a_store_of_a_later_version_is_an_unknown_format() {
    let ran = in_sim(|env| async move {
        let format = Path::new("/w").join(".urd").join("store").join("format");
        write(&env, &format, b"urd-local 9\n").await;
        urd(&env, Path::new("/w"), &no_vars(), &["init", "--json"]).await
    });
    let file = top(Path::new("/"), "w/.urd/store/format");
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
    let file = top(Path::new("/"), "w/.urd/store/meta/meta.redb");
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
