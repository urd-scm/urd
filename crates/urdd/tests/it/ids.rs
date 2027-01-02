//! Repositories by permanent id: a folder of repositories by name is converted at its first
//! start, once, and imported into its directory, and a start cut anywhere is finished by
//! the next; a repository is made with its name and its first grants whole or not at all,
//! whatever the cut, and what a failure leaves is gone once the folder is started again;
//! the users name repositories by id.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;

use std::path::{Path, PathBuf};

use common::cut::{Cut, CutEnv, copy_dir, entries, files, repo_ids};
use common::keys::TestKey;
use common::{Scratch, folder_with, read_file, run, write_file};
use urd_auth::Op;
use urd_env::{Env, Fs, RealEnv};
use urdd::making::{self, MakeError, Making};
use urdd::registry::{self, Record, Registry, RepoId};
use urdd::users::{self, UserName};
use urdd::{Config, FolderError, RepoName, folder};

/// The repositories of the folder of before ids, each with what it holds beside its stores.
const OLD: [&str; 4] = [
    "mono",
    "team/web",
    "team/app",
    // A name that reads as an id: still a name.
    "00ff10a0b1c2d3e4f5a6b7c8d9e0f1a2",
];

/// A data folder as a version of before ids left it: each repository of [`OLD`] in the
/// directory of its name, with no record, a file `mark` in it that tells which it is; and
/// the user `ada`, whose file names repositories by name, one of them not there.
async fn old_folder() -> (Scratch, PathBuf) {
    let scratch = Scratch::new();
    let dir = scratch.dir.join("data");
    let env = RealEnv::new();
    folder::init(&env, &dir, &Config::default()).await.unwrap();
    let repos = dir.join(folder::REPOS_DIR);
    for name in OLD {
        let id = RepoId::draw(&env).unwrap();
        let record = Record::first(id, RepoName::new(name).unwrap(), false, "", 0);
        urdd::older::repo(&env, &dir, &record).await.unwrap();
        let from = folder::repo_dir(&dir, id);
        let to = RepoName::new(name).unwrap().dir_in(&repos);
        env.fs()
            .remove_file(&from.join(registry::RECORD_FILE))
            .unwrap();
        write_file(&from.join("mark"), name.as_bytes());
        env.fs().create_dir_all(to.parent().unwrap()).unwrap();
        env.fs().rename(&from, &to).unwrap();
    }
    let key = TestKey::new(1, "ada@laptop").line();
    env.fs().create_dir_all(&users::users_dir(&dir)).unwrap();
    write_file(
        &users::users_dir(&dir).join("ada.toml"),
        format!(
            "users = [\"team/app\"]\n\n[grants]\n\"*\" = \"read\"\nmono = \"write\"\n\
             \"team/web\" = \"admin\"\ngone = \"write\"\n\n[[keys]]\nkey = \"{key}\"\n\
             scope = [\"team/web\", \"mono\", \"gone\"]\n"
        )
        .as_bytes(),
    );
    (scratch, dir)
}

/// Checks that the data folder `dir` is the folder of [`old_folder`] converted: each
/// repository of [`OLD`] by id, whole, with its mark; nothing else in `repos/` and `tmp/`;
/// `ada` by ids, without the repository that is not there.
async fn assert_converted(dir: &Path) {
    let env = RealEnv::new();
    let registry = Registry::load(&env, dir).await.unwrap();
    let (listed, _) = registry.list((None, usize::MAX), false, |_| true);
    let mut names: Vec<&str> = listed.iter().map(|e| e.record.name.as_str()).collect();
    names.sort_unstable();
    let mut old = OLD.to_vec();
    old.sort_unstable();
    assert_eq!(names, old);
    let mut ids: Vec<String> = listed.iter().map(|e| e.record.id.to_string()).collect();
    ids.sort_unstable();
    assert_eq!(repo_ids(dir), ids);
    assert_eq!(entries(&dir.join(folder::TMP_DIR)), Vec::<String>::new());
    for entry in &listed {
        let at = folder::repo_dir(dir, entry.record.id);
        assert_eq!(
            read_file(&at.join("mark")).unwrap(),
            entry.record.name.as_str().as_bytes()
        );
        assert!(read_file(&at.join(folder::STORE_DIR).join("format")).is_ok());
        assert!(!entry.record.public);
        assert_eq!(entry.record.made_by, "");
    }
    let ada = users::read(&env, dir, &UserName::new("ada").unwrap())
        .await
        .unwrap()
        .unwrap();
    let grants: Vec<(&str, Op)> = ada.grants.iter().map(|(r, op)| (r.as_str(), *op)).collect();
    assert_eq!(
        grants,
        [
            ("*", Op::Read),
            ("mono", Op::Write),
            ("team/web", Op::Admin)
        ]
    );
    assert_eq!(ada.users.iter().collect::<Vec<_>>(), ["team/app"]);
    assert_eq!(
        ada.keys[0].scope.iter().collect::<Vec<_>>(),
        ["mono", "team/web"]
    );
    // The file is left as it was, read no more, with a note beside it.
    let text =
        String::from_utf8(read_file(&users::users_dir(dir).join("ada.toml")).unwrap()).unwrap();
    assert!(text.contains("\"team/web\" = \"admin\""), "{text}");
    assert!(read_file(&users::users_dir(dir).join("README")).is_ok());
    assert!(read_file(&dir.join("imported")).is_ok());
}

/// The files of the data folder `dir`, but those of its directory, which each opening of
/// it writes.
fn files_but_directory(dir: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    let mut all = files(dir);
    all.retain(|path, _| !path.starts_with("cluster/"));
    all
}

#[test]
fn a_folder_of_repositories_by_name_is_converted_at_its_first_start_once() {
    run(async {
        let (_scratch, dir) = old_folder().await;
        let env = RealEnv::new();
        Registry::load(&env, &dir).await.unwrap();
        assert_converted(&dir).await;
        // Again: nothing to do, nothing changed.
        let before = files_but_directory(&dir);
        Registry::load(&env, &dir).await.unwrap();
        assert_eq!(files_but_directory(&dir), before);
        // And the server starts on it, its repositories reached by name.
        let server = common::Running::start(&dir).await;
        let names = server.admin().list().await.unwrap();
        let mut old = OLD.map(str::to_owned).to_vec();
        old.sort_unstable();
        assert_eq!(names, old);
        server.stop().await;
    });
}

#[test]
fn a_conversion_cut_anywhere_is_finished_by_the_next_start() {
    run(async {
        let (scratch, old) = old_folder().await;
        let mut cuts = 0;
        for n in 0.. {
            let dir = scratch.dir.join(format!("cut-{n}"));
            copy_dir(&old, &dir);
            let cut = CutEnv::new(Cut::From(n));
            let started = Registry::load(&cut, &dir).await;
            if !cut.fs.reached() {
                started.unwrap();
                break;
            }
            Registry::load(&RealEnv::new(), &dir).await.unwrap();
            assert_converted(&dir).await;
            cuts += 1;
        }
        assert!(cuts > 20, "{cuts} cuts");
    });
}

#[test]
fn two_records_of_one_name_stop_the_start() {
    run(async {
        let scratch = Scratch::new();
        let dir = scratch.dir.join("data");
        let env = RealEnv::new();
        folder::init(&env, &dir, &Config::default()).await.unwrap();
        let id = RepoId::draw(&env).unwrap();
        let record = Record::first(id, RepoName::new("mono").unwrap(), false, "", 0);
        urdd::older::repo(&env, &dir, &record).await.unwrap();
        let twin = "0123456789abcdef0123456789abcdef";
        let at = dir.join(folder::REPOS_DIR).join(twin);
        copy_dir(&folder::repo_dir(&dir, id), &at);
        let record = at.join(registry::RECORD_FILE);
        let text = String::from_utf8(read_file(&record).unwrap()).unwrap();
        write_file(&record, text.replace(&id.to_string(), twin).as_bytes());
        let error = Registry::load(&env, &dir).await.unwrap_err();
        assert!(
            matches!(&error, FolderError::Invalid { why, .. } if why.contains("named \"mono\"")),
            "{error:?}"
        );
        // A record whose id is not its directory's name stops it too.
        write_file(&record, text.as_bytes());
        let error = Registry::load(&env, &dir).await.unwrap_err();
        assert!(
            matches!(&error, FolderError::Invalid { why, .. } if why.contains("is there already")),
            "{error:?}"
        );
    });
}

/// A folder with the repository `mono` and the users `ada` and `bob`.
async fn folder_of_two() -> (Scratch, PathBuf) {
    let (scratch, dir) = folder_with(&Config::default(), &["mono"]).await;
    let env = RealEnv::new();
    for name in ["ada", "bob"] {
        users::add(&env, &dir, name, users::PROGRAM).await.unwrap();
    }
    (scratch, dir)
}

/// `web`, private, with `ada` writing and `bob` reading, made by `forge`.
fn web() -> Making {
    Making {
        name: RepoName::new("web").unwrap(),
        public: false,
        grants: vec![
            (UserName::new("ada").unwrap(), Op::Write),
            (UserName::new("bob").unwrap(), Op::Read),
        ],
        by: "forge".to_owned(),
    }
}

/// Whether the data folder `dir`, started, holds `web` with its grants (`true`), or neither
/// (`false`); panics on anything between.
async fn web_is_there(dir: &Path) -> bool {
    let env = RealEnv::new();
    let registry = Registry::load(&env, dir).await.unwrap();
    assert_eq!(entries(&dir.join(folder::TMP_DIR)), Vec::<String>::new());
    let (listed, _) = registry.list((None, usize::MAX), false, |_| true);
    let mut ids: Vec<String> = listed.iter().map(|e| e.record.id.to_string()).collect();
    ids.sort_unstable();
    assert_eq!(repo_ids(dir), ids);
    let grant = |user: &str| {
        let user = UserName::new(user).unwrap();
        async move {
            let found = users::read(&RealEnv::new(), dir, &user)
                .await
                .unwrap()
                .unwrap();
            found.grants.get("web").copied()
        }
    };
    let (ada, bob) = (grant("ada").await, grant("bob").await);
    if let Some(entry) = registry.found("web") {
        assert_eq!((ada, bob), (Some(Op::Write), Some(Op::Read)));
        assert_eq!(entry.record.made_by, "forge");
        return true;
    }
    assert_eq!((ada, bob), (None, None));
    false
}

#[test]
fn a_repository_is_made_with_its_first_grants_or_not_at_all_whatever_the_cut() {
    run(async {
        let (scratch, folder) = folder_of_two().await;
        let (mut made, mut none) = (0, 0);
        for n in 0.. {
            let dir = scratch.dir.join(format!("cut-{n}"));
            copy_dir(&folder, &dir);
            let cut = CutEnv::new(Cut::From(n));
            let answer = making::make_on_folder(&cut, &dir, &web()).await;
            if !cut.fs.reached() {
                answer.unwrap();
                assert!(web_is_there(&dir).await);
                break;
            }
            // Answered made, it is: a cut past its transaction leaves only its marker,
            // which the next start removes.
            if answer.is_ok() || web_is_there(&dir).await {
                assert!(web_is_there(&dir).await, "cut at {n}");
                made += 1;
                continue;
            }
            none += 1;
            // Made again after the start: as if never tried.
            making::make_on_folder(&RealEnv::new(), &dir, &web())
                .await
                .unwrap();
            assert!(web_is_there(&dir).await, "cut at {n}");
        }
        // A cut once the marker is removed, in its sync, leaves it made.
        assert!(
            none > 20 && made >= 1,
            "{none} cuts left none, {made} left it made"
        );
    });
}

#[test]
fn a_failure_while_making_undoes_what_was_done() {
    run(async {
        let (scratch, folder) = folder_of_two().await;
        for n in 0.. {
            let dir = scratch.dir.join(format!("fail-{n}"));
            copy_dir(&folder, &dir);
            let before = repo_ids(&dir);
            let fail = CutEnv::new(Cut::Only(n));
            let answer = making::make_on_folder(&fail, &dir, &web()).await;
            if !fail.fs.reached() {
                answer.unwrap();
                break;
            }
            match answer {
                // A failure the making does not see: a sync of the start, which may fail.
                Ok(_) => assert!(web_is_there(&dir).await),
                // Made, or not, once the folder is started again: and if not, nothing of it
                // on the disk.
                Err(error) => {
                    if !web_is_there(&dir).await {
                        assert_eq!(repo_ids(&dir), before, "{n}: {error}");
                    }
                }
            }
        }
    });
}

#[test]
fn a_repeated_making_says_who_made_the_repository() {
    run(async {
        let (_scratch, dir) = folder_of_two().await;
        let env = RealEnv::new();
        let id = making::make_on_folder(&env, &dir, &web()).await.unwrap();
        let error = making::make_on_folder(&env, &dir, &web())
            .await
            .unwrap_err();
        assert!(
            matches!(&error, MakeError::Exists { id: found, made_by } if *found == id && made_by == "forge"),
            "{error:?}"
        );
        // A first grant of no user makes nothing.
        let mut nobody = web();
        nobody.name = RepoName::new("app").unwrap();
        nobody
            .grants
            .push((UserName::new("carol").unwrap(), Op::Read));
        let error = making::make_on_folder(&env, &dir, &nobody)
            .await
            .unwrap_err();
        assert!(
            matches!(&error, MakeError::NoUser(user) if user == "carol"),
            "{error:?}"
        );
        let registry = Registry::load(&env, &dir).await.unwrap();
        assert!(registry.get("app").is_none());
    });
}
