//! Git sees nothing of the caller that would change what it gives: no variable of git's
//! own from the caller's environment, no configuration of the user, no replace reference.
//!
//! The caller's environment is a process's own: the test runs itself again as a child
//! process, with git's variables and a configuration of the user set for it, and the child
//! reads a repository that the parent made.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "the tests make repositories with git, on a real disk, and run themselves again"
)]

use crate::support;

use std::path::{Path, PathBuf};
use std::process::Command;

use support::{RefFormat, Scratch, history};
use urd_git::oid::{Kind, oid};
use urd_import::git::GitRepository;
use urd_import::source::{CommitParents, ObjectReader, Repository};

/// The variable that tells a run of this test that it is the child, and where the
/// repository is.
const CHILD: &str = "URD_IMPORT_TEST_CHILD";

/// The seed of the history both runs know.
const SEED: u64 = 41;

/// The name the test harness knows the test `name` of this file by: its path in the test
/// program, whose modules the files are.
fn test_path(name: &str) -> String {
    let module = module_path!()
        .split_once("::")
        .map_or("", |(_, module)| module);
    format!("{module}::{name}")
}

/// Runs the test `name` of this file again, as a child process, with `vars` set; checks
/// that it passed.
fn run_as_child(name: &str, dir: &Path, vars: &[(&str, &std::ffi::OsStr)]) {
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &test_path(name),
            "--nocapture",
            "--test-threads",
            "1",
        ])
        .env(CHILD, dir)
        .envs(vars.iter().copied())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "the child run failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "the child run did not run the test: {}",
        String::from_utf8_lossy(&output.stdout)
    );
}

/// What the child checks: the repository of [`SEED`] is read whole and right.
fn check_as_child(repo: &Path) {
    let history = history(SEED, false);
    let git = GitRepository::open(repo).unwrap();
    let memory = history.memory();
    assert_eq!(git.references().unwrap(), memory.references().unwrap());
    assert_eq!(git.head().unwrap(), history.head);
    let ids: Vec<_> = history.ids().into_iter().collect();
    let by_git: Vec<_> = git
        .reader()
        .unwrap()
        .read_many(ids.clone(), u64::MAX)
        .collect::<Result<_, _>>()
        .unwrap();
    let in_memory: Vec<_> = memory
        .reader()
        .unwrap()
        .read_many(ids, u64::MAX)
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(by_git, in_memory);
    let walk: Vec<CommitParents> = git
        .commits(&history.commits, &[])
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(walk.len(), history.commits.len());
}

#[test]
fn the_callers_git_variables_do_not_reach_git() {
    if let Some(dir) = std::env::var_os(CHILD) {
        check_as_child(&PathBuf::from(dir).join("r.git"));
        return;
    }
    let Some(scratch) = Scratch::new() else {
        return;
    };
    let history = history(SEED, false);
    let repo = scratch.init_bare("r.git", RefFormat::Files);
    scratch.write_objects(&repo, &history.objects);
    scratch.set_references(&repo, &history);
    // A repository elsewhere, which the variables point to.
    let other = scratch.init_bare("other.git", RefFormat::Files);
    let nowhere = scratch.path("nowhere");
    run_as_child(
        "the_callers_git_variables_do_not_reach_git",
        &scratch.dir,
        &[
            ("GIT_DIR", other.as_os_str()),
            ("GIT_COMMON_DIR", other.as_os_str()),
            ("GIT_OBJECT_DIRECTORY", nowhere.as_os_str()),
            ("GIT_ALTERNATE_OBJECT_DIRECTORIES", nowhere.as_os_str()),
            ("GIT_NAMESPACE", "elsewhere".as_ref()),
            ("GIT_REPLACE_REF_BASE", "refs/heads/".as_ref()),
            ("GIT_CONFIG_PARAMETERS", "'core.bare'='false'".as_ref()),
            ("GIT_CONFIG_COUNT", "1".as_ref()),
            ("GIT_CONFIG_KEY_0", "core.repositoryformatversion".as_ref()),
            ("GIT_CONFIG_VALUE_0", "99".as_ref()),
            ("GIT_INDEX_FILE", nowhere.as_os_str()),
            ("GIT_WORK_TREE", nowhere.as_os_str()),
        ],
    );
}

#[cfg(unix)]
#[test]
fn the_users_configuration_does_not_reach_git() {
    use std::fs;

    use urd_import::error::Error;

    if let Some(dir) = std::env::var_os(CHILD) {
        // Git sees the repository as another user's: had it read the user's
        // configuration, which trusts every directory, it would read it.
        let dir = PathBuf::from(dir);
        match GitRepository::open_with(dir.join("other-owner-git"), dir.join("r.git")) {
            Err(Error::Refused { message, .. }) => {
                assert!(message.contains("dubious ownership"), "{message}");
            }
            other => panic!("{other:?}"),
        }
        return;
    }
    let Some(scratch) = Scratch::new() else {
        return;
    };
    let repo = scratch.init_bare("r.git", RefFormat::Files);
    scratch.write_objects(&repo, &history(SEED, false).objects);
    let program = support::script(
        &scratch,
        "other-owner-git",
        "#!/bin/sh\nGIT_TEST_ASSUME_DIFFERENT_OWNER=1 exec git \"$@\"\n",
    );
    let home = scratch.path("home");
    fs::create_dir_all(home.join("git")).unwrap();
    let trust_all = "[safe]\n\tdirectory = *\n";
    fs::write(home.join(".gitconfig"), trust_all).unwrap();
    fs::write(home.join("git").join("config"), trust_all).unwrap();
    // The configuration is the user's: with it, git reads the repository.
    let output = Command::new(&program)
        .args(["-C"])
        .arg(&repo)
        .args(["rev-parse", "--absolute-git-dir"])
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &home)
        .env_remove("GIT_CONFIG_GLOBAL")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    run_as_child(
        "the_users_configuration_does_not_reach_git",
        &scratch.dir,
        &[
            ("HOME", home.as_os_str()),
            ("XDG_CONFIG_HOME", home.as_os_str()),
        ],
    );
}

#[test]
fn a_replaced_object_is_read_as_it_is_stored() {
    let Some(scratch) = Scratch::new() else {
        return;
    };
    let repo = scratch.init_bare("r.git", RefFormat::Files);
    let tree = Vec::new();
    let tree_id = oid(Kind::Tree, &tree).unwrap();
    let commit = |parent: Option<urd_git::oid::Oid>, message: &str| {
        let mut bytes = format!("tree {tree_id}\n");
        if let Some(parent) = parent {
            bytes.push_str("parent ");
            bytes.push_str(&parent.to_string());
            bytes.push('\n');
        }
        bytes.push_str("author A <a@x> 1 +0000\ncommitter A <a@x> 1 +0000\n\n");
        bytes.push_str(message);
        bytes.into_bytes()
    };
    let first = commit(None, "first\n");
    let first_id = oid(Kind::Commit, &first).unwrap();
    let second = commit(Some(first_id), "second\n");
    let second_id = oid(Kind::Commit, &second).unwrap();
    // A stand-in for the second commit, without a parent.
    let stand_in = commit(None, "stand-in\n");
    let blob = b"as stored\n".to_vec();
    let other_blob = b"as replaced\n".to_vec();
    let objects = vec![
        (Kind::Tree, tree),
        (Kind::Commit, first),
        (Kind::Commit, second.clone()),
        (Kind::Commit, stand_in.clone()),
        (Kind::Blob, blob.clone()),
        (Kind::Blob, other_blob.clone()),
    ];
    scratch.write_objects(&repo, &objects);
    let blob_id = oid(Kind::Blob, &blob).unwrap();
    for (id, by) in [
        (second_id, oid(Kind::Commit, &stand_in).unwrap()),
        (blob_id, oid(Kind::Blob, &other_blob).unwrap()),
    ] {
        scratch.ok_in(&repo, &["replace", &id.to_string(), &by.to_string()], b"");
    }
    // Git itself gives the replacement.
    assert_eq!(scratch.cat(&repo, Kind::Blob, blob_id), other_blob);

    let git = GitRepository::open(&repo).unwrap();
    let mut reader = git.reader().unwrap();
    assert_eq!(
        reader
            .read(blob_id, u64::MAX)
            .unwrap()
            .unwrap()
            .bytes
            .unwrap(),
        blob
    );
    assert_eq!(
        reader
            .read(second_id, u64::MAX)
            .unwrap()
            .unwrap()
            .bytes
            .unwrap(),
        second
    );
    let walk: Vec<CommitParents> = git
        .commits(&[second_id], &[])
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        walk,
        vec![
            CommitParents {
                id: first_id,
                parents: vec![]
            },
            CommitParents {
                id: second_id,
                parents: vec![first_id]
            },
        ]
    );
}
