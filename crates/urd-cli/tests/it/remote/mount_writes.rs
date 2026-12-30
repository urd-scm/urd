//! Virtual working copies as full working copies: a commit in one is the changeset a
//! materialized clone makes of the same changes, of every change or of some paths, and
//! leaves the working copy on it; a commit the server refuses leaves the mount as it was; a
//! sync brings what another working copy committed, merging the local changes, with the
//! clashes in its answer and markers in the files, and the kernel shows the new files at
//! once, to a file held open too; a sync settles what conflicts it can by the repository's
//! attributes file, the commands the user allows, the syntax trees of a file in a language
//! it knows, and what it learned from a person's commit in the same file; a switch moves to
//! another workspace or a ref, keeping the changes; a diff is a materialized clone's,
//! against the head, another changeset, or between two; and a crash of the daemon during a
//! commit leaves the working copy on the base the server's head says; an amend folds the
//! changes of some paths into the head or a changeset below it, the others left.
//!
//! They mount through the kernel, as the tests of `mounts` do, and are skipped or fail as
//! those are without `/dev/fuse` and `fusermount3`.

#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "the tests look at a mount through the kernel, as a program does, and start and \
              kill a daemon as a process"
)]

use std::fmt::Write as _;
use std::fs;
use std::future::Future;
use std::io;
use std::os::unix::fs::FileExt as _;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use serde_json::Value;
use urd_cli::Exit;
use urd_engine::{RefName, RepoApi as _, WorkspaceName};
use urd_env::{Boot, Env, RealEnv};

use super::common::{ok, person, urd};
use super::mounts::{
    Process, SPEED_CHANGED, SPEED_FILES, SPEED_FOLDERS, Vars, blocking, change, changes, doc,
    failed, is_mounted, mounting, on_mounts, speed_tree, spread, timed, up, workspace_of,
};
use super::node::{published, with};
use super::server::Running;

/// The real world, with a clock stopped at one time and randomness that always draws the
/// same bytes: two commits of the same changes on the same parent, by the same person,
/// make the same changeset.
#[derive(Clone)]
struct Fixed {
    env: RealEnv,
    now: SystemTime,
}

impl Fixed {
    fn new(env: &RealEnv) -> Self {
        Self {
            env: env.clone(),
            now: env.now(),
        }
    }
}

impl Env for Fixed {
    type Fs = <RealEnv as Env>::Fs;
    type Net = <RealEnv as Env>::Net;

    fn now(&self) -> SystemTime {
        self.now
    }

    fn fill_random(&self, buf: &mut [u8]) -> io::Result<()> {
        buf.fill(0x5a);
        Ok(())
    }

    fn fs(&self) -> &Self::Fs {
        self.env.fs()
    }

    fn net(&self) -> &Self::Net {
        self.env.net()
    }

    fn boot(&self) -> io::Result<Boot> {
        self.env.boot()
    }

    fn blocking<T, F>(&self, work: F) -> impl Future<Output = T> + Send
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        self.env.blocking(work)
    }
}

/// The paths of the changes of the document of a status.
fn paths(status: &Value) -> Vec<String> {
    status["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|change| change["path"].as_str().unwrap().to_owned())
        .collect()
}

/// The document of `urd status` in `top`, a mount: one that is not mounted fails the test
/// before the command looks for a working copy in the folders above it.
async fn status(env: &RealEnv, top: &Path, vars: &Vars) -> Value {
    assert!(is_mounted(top), "{} is not mounted", top.display());
    doc(&ok(env, top, vars, &["status", "--json"]).await)
}

/// The bytes of the file at `path`, read through the kernel.
async fn read(path: &Path) -> Vec<u8> {
    let path = path.to_path_buf();
    blocking(move || fs::read(path).unwrap()).await
}

/// Writes `bytes` at `path`, through the kernel.
async fn put(path: &Path, bytes: &[u8]) {
    let (path, bytes) = (path.to_path_buf(), bytes.to_vec());
    blocking(move || fs::write(path, bytes).unwrap()).await;
}

/// Writes `bytes` at `path`, through the kernel, and syncs the file, as a program does
/// whose write must outlive a crash of the daemon.
async fn put_synced(path: &Path, bytes: &[u8]) {
    let (path, bytes) = (path.to_path_buf(), bytes.to_vec());
    blocking(move || {
        fs::write(&path, bytes).unwrap();
        fs::File::open(&path).unwrap().sync_all().unwrap();
    })
    .await;
}

/// The head of the workspace `name` on `server`.
async fn head_of(server: &Running, name: &str) -> Option<String> {
    let name = WorkspaceName::new(name).unwrap();
    server
        .client()
        .workspace(&name)
        .await
        .unwrap()
        .unwrap()
        .head
        .map(|head| head.to_string())
}

/// Makes the same changes in the working copy `top` after those of [`change`] were
/// committed: the file it changed back as it was, the file it added changed, a file
/// changed, and one added.
fn change_again(top: &Path) {
    fs::write(
        top.join("dir1").join("file1.txt"),
        b"the file 1\na line of the file, the same in each\n",
    )
    .unwrap();
    fs::write(top.join("new").join("added.txt"), b"added\nchanged since\n").unwrap();
    let four = top.join("dir4").join("file4.txt");
    let mut text = fs::read(&four).unwrap();
    text.extend_from_slice(b"changed since\n");
    fs::write(&four, text).unwrap();
    fs::write(top.join("new").join("later.txt"), b"later\n").unwrap();
}

/// Changes the files of the virtual working copy `v` and the materialized one `m` again,
/// as [`change_again`] does, after a commit in each on the changeset `at`, then checks that
/// a diff against `at`, and between two changesets, is the same in both: a file changed
/// back to what it was in `at` differs in nothing, one changed since, or only by the commit,
/// does.
async fn the_same_diffs_against_changesets(
    env: &RealEnv,
    v: &Path,
    m: &Path,
    vars: &Vars,
    at: &str,
) {
    let (at_v, at_m) = (v.to_owned(), m.to_owned());
    blocking(move || {
        change_again(&at_v);
        change_again(&at_m);
    })
    .await;
    let lines: [&[&str]; 7] = [
        &["diff", "--from", at, "--json"],
        &["diff", "--from", "@~1", "--json"],
        &["diff", "--from", "@", "--json"],
        &["diff", "--from", at, "--to", "@", "--json"],
        &["diff", "--to", at, "--json"],
        &[
            "diff", "--from", at, "--after", "dir2", "--limit", "2", "--json",
        ],
        &["diff", "--from", "main", "--json"],
    ];
    for line in lines {
        let diff_v = doc(&ok(env, v, vars, line).await);
        assert_eq!(diff_v, doc(&ok(env, m, vars, line).await), "{line:?}");
    }
    let against = doc(&ok(env, v, vars, &["diff", "--from", at, "--json"]).await);
    assert_eq!(
        paths(&against),
        [
            "dir2/file2.txt",
            "dir3/file3.txt",
            "dir4/file4.txt",
            "link",
            "new/added.txt",
            "new/later.txt"
        ],
        "{against}"
    );
    assert_eq!(against["from"], at, "{against}");
    assert_eq!(against["to"], Value::Null, "{against}");
    let lines: [&[&str]; 3] = [
        &["diff", "--from", at],
        &["diff", "--from", at, "--to", "@"],
        &["diff", "--from", "@~1", "--limit", "3"],
    ];
    for line in lines {
        let patch_v = ok(env, v, vars, line).await;
        assert_eq!(patch_v, ok(env, m, vars, line).await, "{line:?}");
    }
    let patch = ok(env, v, vars, &["diff", "--from", at]).await;
    assert!(patch.contains("+changed since"), "{patch}");
    assert!(!patch.contains("a/dir1/file1.txt"), "{patch}");
}

#[test]
fn the_same_edits_make_the_same_changeset_and_diff_in_a_virtual_and_a_materialized_clone() {
    on_mounts("same", |env, root, server| async move {
        let vars = person(&root.join("home"), false);
        published(&env, &root.join("a"), &vars, &server, 30).await;
        let node = root.join("node");
        let daemon = mounting(&env, &node, &vars).await;
        let vars = with(&vars, &[("URD_NODE_DIR", &node)]);
        let url = server.url();
        // Each in a workspace of its own, made at the head of `main`.
        let cloned_v = doc(&ok(&env, &root, &vars, &["clone", &url, "v", "--json"]).await);
        let line = ["clone", &url, "m", "--materialized", "--json"];
        let cloned_m = doc(&ok(&env, &root, &vars, &line).await);
        assert_eq!(cloned_v["at"], cloned_m["at"]);
        assert_ne!(cloned_v["workspace"], cloned_m["workspace"]);
        let (v, m) = (root.join("v"), root.join("m"));
        let (at_v, at_m) = (v.clone(), m.clone());
        blocking(move || {
            change(&at_v);
            change(&at_m);
        })
        .await;

        // The same diff, for a program and for a person.
        let diff_v = doc(&ok(&env, &v, &vars, &["diff", "--json"]).await);
        let diff_m = doc(&ok(&env, &m, &vars, &["diff", "--json"]).await);
        assert_eq!(diff_v["schema"], "urd.diff.v1", "{diff_v}");
        assert_eq!(diff_v["changes"].as_array().unwrap().len(), 5, "{diff_v}");
        assert_eq!(diff_v, diff_m);
        let patch_v = ok(&env, &v, &vars, &["diff"]).await;
        assert_eq!(patch_v, ok(&env, &m, &vars, &["diff"]).await);
        assert!(patch_v.contains("+another text"), "{patch_v}");

        // The same changeset, its time and change id the same.
        let fixed = Fixed::new(&env);
        let line = ["commit", "-m", "the same edits", "--json"];
        let made_v = doc(&ok(&fixed, &v, &vars, &line).await);
        let made_m = doc(&ok(&fixed, &m, &vars, &line).await);
        assert_eq!(made_v["schema"], "urd.commit.v1", "{made_v}");
        assert_eq!(made_v, made_m);
        assert_eq!(made_v["parents"][0], cloned_v["at"]);
        assert_eq!(
            (&made_v["added"], &made_v["modified"], &made_v["removed"]),
            (&Value::from(2), &Value::from(2), &Value::from(1)),
            "{made_v}"
        );

        // Nothing is left to commit, and the working copy is on the changeset made.
        let after = status(&env, &v, &vars).await;
        assert_eq!(after["changes"], Value::Array(Vec::new()), "{after}");
        assert_eq!(after["head"], made_v["changeset"]);
        let workspace = cloned_v["workspace"].as_str().unwrap();
        assert_eq!(
            head_of(&server, workspace).await.as_deref(),
            made_v["changeset"].as_str()
        );
        let again = urd(&env, &v, &vars, &["commit", "-m", "again", "--json"]).await;
        failed(&again, "nothing-to-commit", Exit::Error);
        assert_eq!(
            read(&v.join("dir1").join("file1.txt")).await,
            b"another text\n"
        );

        // Against the changeset cloned, and between two, the same diff too.
        let at = cloned_v["at"].as_str().unwrap();
        the_same_diffs_against_changesets(&env, &v, &m, &vars, at).await;
        ok(&env, &root, &vars, &["unmount", "v", "--discard"]).await;
        assert!(!is_mounted(&v));
        daemon.stop().await;
    });
}

#[test]
fn a_commit_of_some_paths_leaves_the_others_and_a_refused_one_leaves_the_mount_as_it_was() {
    on_mounts("paths", |env, root, server| async move {
        let vars = person(&root.join("home"), false);
        published(&env, &root.join("a"), &vars, &server, 30).await;
        let node = root.join("node");
        let daemon = mounting(&env, &node, &vars).await;
        let vars = with(&vars, &[("URD_NODE_DIR", &node)]);
        let url = server.url();
        let cloned = doc(&ok(&env, &root, &vars, &["clone", &url, "v", "--json"]).await);
        let workspace = cloned["workspace"].as_str().unwrap().to_owned();
        let v = root.join("v");
        let at = v.clone();
        blocking(move || change(&at)).await;

        // A file and a folder, from the top.
        let line = ["commit", "-m", "some", "dir1/file1.txt", "new", "--json"];
        let some = doc(&ok(&env, &v, &vars, &line).await);
        assert_eq!((&some["added"], &some["modified"]), (&1.into(), &1.into()));
        assert_eq!(some["removed"], 0);
        let left = status(&env, &v, &vars).await;
        assert_eq!(
            paths(&left),
            ["dir2/file2.txt", "dir3/file3.txt", "link"],
            "{left}"
        );
        assert_eq!(left["head"], some["changeset"]);
        // A path from below the top; a path that holds no change commits nothing.
        let nothing = urd(&env, &v, &vars, &["commit", "-m", "x", "dir4", "--json"]).await;
        failed(&nothing, "nothing-to-commit", Exit::Error);
        let below = ["commit", "-m", "removed", "file2.txt", "--json"];
        let removed = doc(&ok(&env, &v.join("dir2"), &vars, &below).await);
        assert_eq!(removed["removed"], 1, "{removed}");
        assert_eq!(removed["parents"][0], some["changeset"]);
        let rest = doc(&ok(&env, &v, &vars, &["commit", "-m", "the rest", "--json"]).await);
        assert_eq!((&rest["added"], &rest["modified"]), (&1.into(), &1.into()));
        assert_eq!(
            status(&env, &v, &vars).await["changes"],
            Value::Array(Vec::new())
        );

        // What it committed is on the server: a materialized clone of its workspace has it.
        let line = [
            "clone",
            &url,
            "m",
            "--workspace",
            &workspace,
            "--materialized",
        ];
        ok(&env, &root, &vars, &line).await;
        let m = root.join("m");
        assert_eq!(
            fs::read(m.join("new").join("added.txt")).unwrap(),
            b"added\n"
        );
        assert_eq!(
            fs::read_link(m.join("link")).unwrap(),
            Path::new("dir1/file1.txt")
        );
        assert!(!m.join("dir2").join("file2.txt").exists());

        // The other moves the workspace: the commit is refused, and the mount keeps its
        // change, until a sync brings the other's and the commit goes through.
        fs::write(m.join("dir4").join("file4.txt"), b"from the other\n").unwrap();
        ok(&env, &m, &vars, &["commit", "-m", "the other's"]).await;
        let file5 = v.join("dir5").join("file5.txt");
        put(&file5, b"from the mount\n").await;
        let before = status(&env, &v, &vars).await;
        let refused = urd(&env, &v, &vars, &["commit", "-m", "late", "--json"]).await;
        failed(&refused, "workspace-moved", Exit::Conflict);
        let still = status(&env, &v, &vars).await;
        assert_eq!(changes(&still), changes(&before), "{still}");
        assert_eq!(still["head"], before["head"]);
        assert_eq!(read(&file5).await, b"from the mount\n");
        let synced = doc(&ok(&env, &v, &vars, &["sync", "--json"]).await);
        assert_eq!(synced["action"], "forward", "{synced}");
        assert_eq!(synced["conflicts"], Value::Array(Vec::new()), "{synced}");
        assert_eq!(
            read(&v.join("dir4").join("file4.txt")).await,
            b"from the other\n"
        );
        assert_eq!(paths(&status(&env, &v, &vars).await), ["dir5/file5.txt"]);
        ok(&env, &v, &vars, &["commit", "-m", "late"]).await;
        ok(&env, &m, &vars, &["sync"]).await;
        assert_eq!(
            fs::read(m.join("dir5").join("file5.txt")).unwrap(),
            b"from the mount\n"
        );
        ok(&env, &root, &vars, &["unmount", "v"]).await;
        daemon.stop().await;
    });
}

#[test]
fn an_amend_in_a_mount_folds_its_changes_into_the_head_or_lower_and_leaves_the_others() {
    on_mounts("amend", |env, root, server| async move {
        let vars = person(&root.join("home"), false);
        published(&env, &root.join("a"), &vars, &server, 30).await;
        let node = root.join("node");
        let daemon = mounting(&env, &node, &vars).await;
        let vars = with(&vars, &[("URD_NODE_DIR", &node)]);
        let url = server.url();
        ok(&env, &root, &vars, &["clone", &url, "v"]).await;
        let v = root.join("v");
        put(&v.join("one.txt"), b"one\n").await;
        ok(&env, &v, &vars, &["commit", "-m", "one"]).await;
        let one = status(&env, &v, &vars).await["head"]
            .as_str()
            .unwrap()
            .to_owned();
        put(&v.join("two.txt"), b"two\n").await;
        ok(&env, &v, &vars, &["commit", "-m", "two"]).await;
        let two = status(&env, &v, &vars).await["head"].clone();

        // The head, of one path: the other change stays.
        put(&v.join("two.txt"), b"two again\n").await;
        put(&v.join("other.txt"), b"other\n").await;
        let line = ["commit", "--amend", "two.txt", "--json"];
        let amended = doc(&ok(&env, &v, &vars, &line).await);
        assert_eq!(amended["mounted"], true, "{amended}");
        assert_eq!(amended["old"], two, "{amended}");
        assert_eq!(amended["modified"], 1, "{amended}");
        let left = status(&env, &v, &vars).await;
        assert_eq!(paths(&left), ["other.txt"], "{left}");
        assert_eq!(left["head"], amended["new"], "{left}");

        // Lower in the stack: the head rebased, the files as they were.
        put(&v.join("one.txt"), b"one again\n").await;
        let line = ["commit", "--amend", "--into", &one, "one.txt", "--json"];
        let lower = doc(&ok(&env, &v, &vars, &line).await);
        assert_eq!(lower["old"], one.as_str(), "{lower}");
        let rebased = lower["rebased"].as_array().unwrap();
        assert_eq!(rebased.len(), 1, "{lower}");
        assert_eq!(rebased[0]["old"], amended["new"], "{lower}");
        let left = status(&env, &v, &vars).await;
        assert_eq!(paths(&left), ["other.txt"], "{left}");
        assert_eq!(left["head"], lower["head"], "{left}");
        assert_eq!(read(&v.join("one.txt")).await, b"one again\n");
        assert_eq!(read(&v.join("two.txt")).await, b"two again\n");

        // A file a changeset above changed: refused, and nothing moves.
        put(&v.join("two.txt"), b"two thrice\n").await;
        let into = lower["new"].as_str().unwrap();
        let line = ["commit", "--amend", "--into", into, "two.txt", "--json"];
        let refused = urd(&env, &v, &vars, &line).await;
        failed(&refused, "rebase-conflict", Exit::Conflict);
        let still = status(&env, &v, &vars).await;
        assert_eq!(still["head"], lower["head"], "{still}");
        assert_eq!(paths(&still), ["other.txt", "two.txt"], "{still}");
        ok(&env, &root, &vars, &["unmount", "v", "--discard"]).await;
        daemon.stop().await;
    });
}

#[test]
fn a_sync_merges_local_changes_shows_clashes_and_the_kernel_reads_the_new_files_at_once() {
    on_mounts("sync", |env, root, server| async move {
        let vars = person(&root.join("home"), false);
        published(&env, &root.join("a"), &vars, &server, 30).await;
        let node = root.join("node");
        let daemon = mounting(&env, &node, &vars).await;
        let vars = with(&vars, &[("URD_NODE_DIR", &node)]);
        let url = server.url();
        let cloned = doc(&ok(&env, &root, &vars, &["clone", &url, "v", "--json"]).await);
        let workspace = cloned["workspace"].as_str().unwrap().to_owned();
        let line = [
            "clone",
            &url,
            "m",
            "--workspace",
            &workspace,
            "--materialized",
        ];
        ok(&env, &root, &vars, &line).await;
        let (v, m) = (root.join("v"), root.join("m"));

        // The mount reads two files, and holds one open; it changes a third.
        let (file1, file3) = (
            v.join("dir1").join("file1.txt"),
            v.join("dir3").join("file3.txt"),
        );
        let old1 = read(&file1).await;
        let held_at = file3.clone();
        let (held, old3) = blocking(move || {
            let held = fs::File::open(held_at).unwrap();
            let mut bytes = vec![0; 4096];
            let n = held.read_at(&mut bytes, 0).unwrap();
            bytes.truncate(n);
            (held, bytes)
        })
        .await;
        let token = status(&env, &v, &vars).await["token"]
            .as_str()
            .unwrap()
            .to_owned();
        put(&v.join("dir4").join("file4.txt"), b"local\n").await;

        // The other changes both files it read, adds one and removes one.
        fs::write(m.join("dir1").join("file1.txt"), b"new one\n").unwrap();
        fs::write(m.join("dir3").join("file3.txt"), b"new three\n").unwrap();
        fs::write(m.join("dir5").join("added.txt"), b"added there\n").unwrap();
        fs::remove_file(m.join("dir6").join("file6.txt")).unwrap();
        ok(&env, &m, &vars, &["commit", "-m", "the other's"]).await;

        let synced = doc(&ok(&env, &v, &vars, &["sync", "--json"]).await);
        assert_eq!(synced["schema"], "urd.sync.v1", "{synced}");
        assert_eq!(synced["action"], "forward", "{synced}");
        assert_eq!(synced["conflicts"], Value::Array(Vec::new()), "{synced}");
        assert_eq!(
            synced["to"].as_str(),
            head_of(&server, &workspace).await.as_deref()
        );
        // At once: the files read, the one held open, the new one, the one removed.
        assert_ne!(old1, b"new one\n");
        assert_eq!(read(&file1).await, b"new one\n");
        assert_ne!(old3, b"new three\n");
        let read_held = blocking(move || {
            let mut bytes = vec![0; 4096];
            let n = held.read_at(&mut bytes, 0).unwrap();
            bytes.truncate(n);
            bytes
        })
        .await;
        assert_eq!(read_held, b"new three\n");
        assert_eq!(read(&file3).await, b"new three\n");
        assert_eq!(
            read(&v.join("dir5").join("added.txt")).await,
            b"added there\n"
        );
        let gone = v.join("dir6").join("file6.txt");
        assert!(!blocking(move || gone.exists()).await);
        // The local change is kept, and is the only one since the token.
        let after = status(&env, &v, &vars).await;
        assert_eq!(paths(&after), ["dir4/file4.txt"], "{after}");
        let since = ["status", "--json", "--since", &token];
        let since = doc(&ok(&env, &v, &vars, &since).await);
        assert_eq!(since["complete"], true, "{since}");
        assert_eq!(paths(&since), ["dir4/file4.txt"], "{since}");

        clash(&env, &vars, &v, &m).await;
        ok(&env, &root, &vars, &["unmount", "v", "--discard"]).await;
        daemon.stop().await;
    });
}

/// Changes a file in the virtual working copy `v` and in the materialized one `m`, which
/// commits it; then checks that a sync of `v` gives the conflict in its answer and the
/// markers in the file, and that a sync again is up to date.
async fn clash(env: &RealEnv, vars: &Vars, v: &Path, m: &Path) {
    ok(env, m, vars, &["sync"]).await;
    let file0 = v.join("dir0").join("file0.txt");
    put(&file0, b"the mount's line\n").await;
    fs::write(m.join("dir0").join("file0.txt"), b"the other's line\n").unwrap();
    ok(env, m, vars, &["commit", "-m", "a clash"]).await;
    let clashed = doc(&ok(env, v, vars, &["sync", "--json"]).await);
    let conflicts = clashed["conflicts"].as_array().unwrap();
    assert_eq!(conflicts.len(), 1, "{clashed}");
    assert_eq!(conflicts[0]["path"], "dir0/file0.txt");
    assert_eq!(conflicts[0]["kind"], "markers");
    assert_eq!(conflicts[0]["local"]["size"], 17, "{clashed}");
    assert_eq!(conflicts[0]["other"]["size"], 17, "{clashed}");
    assert_eq!(conflicts[0]["base"]["kind"], "regular", "{clashed}");
    let text = String::from_utf8(read(&file0).await).unwrap();
    assert!(
        text.contains("<<<<<<< workspace\nthe mount's line\n"),
        "{text}"
    );
    assert!(
        text.contains("the other's line\n>>>>>>> incoming\n"),
        "{text}"
    );
    let line = ok(env, v, vars, &["sync"]).await;
    assert!(line.contains("up to date"), "{line}");
}

/// Writes `files`, each a path under `top` and its text, without the kernel's mount.
fn write_all(top: &Path, files: &[(&str, &str)]) {
    for (path, text) in files {
        fs::write(top.join(path), text).unwrap();
    }
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one working copy's merges, from the rules to what the daemon learned"
)]
fn a_sync_settles_conflicts_by_the_attributes_file_the_user_s_commands_and_what_it_learned() {
    on_mounts("ladder", |env, root, server| async move {
        let home = root.join("home");
        let vars = person(&home, false);
        // `expand` turns tabs into spaces and `cp` copies a file, on every Linux. Each
        // command is allowed whole: its program and every argument.
        fs::create_dir_all(&home).unwrap();
        fs::write(
            home.join("config.toml"),
            "[merge]\ncommands = [\"expand\", \"cp src.txt gen.txt\"]\n",
        )
        .unwrap();
        published(&env, &root.join("a"), &vars, &server, 7).await;
        let node = root.join("node");
        let daemon = mounting(&env, &node, &vars).await;
        // The commands are found on the path of the user who runs them.
        let search = std::path::PathBuf::from(std::env::var_os("PATH").unwrap());
        let vars = with(&vars, &[("URD_NODE_DIR", &node), ("PATH", &search)]);
        let url = server.url();
        let cloned = doc(&ok(&env, &root, &vars, &["clone", &url, "v", "--json"]).await);
        let workspace = cloned["workspace"].as_str().unwrap().to_owned();
        let line = [
            "clone",
            &url,
            "m",
            "--workspace",
            &workspace,
            "--materialized",
        ];
        ok(&env, &root, &vars, &line).await;
        let (v, m) = (root.join("v"), root.join("m"));
        write_all(
            &m,
            &[
                (
                    ".urdattributes",
                    "CHANGES union\n*.c format expand\n*.h format expand -t2\n\
                     gen.txt regenerate cp src.txt gen.txt\n\
                     stolen.txt regenerate cp secret.txt stolen.txt\n",
                ),
                ("CHANGES", "a\nz\n"),
                ("f.c", "{\n\tx;\n\ty;\n}\n"),
                ("f.h", "{\n\tx;\n\ty;\n}\n"),
                ("gen.txt", "g\n"),
                ("src.txt", "made again\n"),
                ("stolen.txt", "s\n"),
                ("secret.txt", "secret\n"),
                ("plain.txt", "p\nq\nr\n"),
                ("other.txt", "p\nq\nr\n"),
            ],
        );
        ok(&env, &m, &vars, &["commit", "-m", "the rules"]).await;
        ok(&env, &v, &vars, &["sync"]).await;

        // Both change each file.
        put(&v.join("CHANGES"), b"a\nmine\nz\n").await;
        put(&v.join("f.c"), b"{\n        x;\n        y;\n}\n").await;
        put(&v.join("f.h"), b"{\n        x;\n        y;\n}\n").await;
        put(&v.join("gen.txt"), b"mine\n").await;
        put(&v.join("stolen.txt"), b"mine\n").await;
        put(&v.join("plain.txt"), b"p\nQ1\nr\n").await;
        write_all(
            &m,
            &[
                ("CHANGES", "a\ntheirs\nz\n"),
                ("f.c", "{\n\tx;\n\ty2;\n}\n"),
                ("f.h", "{\n\tx;\n\ty2;\n}\n"),
                ("gen.txt", "theirs\n"),
                ("stolen.txt", "theirs\n"),
                ("plain.txt", "p\nQ2\nr\n"),
            ],
        );
        ok(&env, &m, &vars, &["commit", "-m", "theirs"]).await;
        let synced = doc(&ok(&env, &v, &vars, &["sync", "--json"]).await);
        // A formatter not allowed is skipped, and the steps after it go on: the syntax
        // trees of `f.h` settle it, with their change, as ours only spaced it again.
        let resolved = serde_json::json!([
            {"path": "CHANGES", "step": "union", "hunks": 1},
            {"path": "f.c", "step": "format", "hunks": 1},
            {"path": "f.h", "step": "syntax", "hunks": 1},
        ]);
        assert_eq!(synced["resolved"], resolved, "{synced}");
        let regenerated = serde_json::json!([
            {"path": "gen.txt", "command": ["cp", "src.txt", "gen.txt"], "ok": true},
        ]);
        assert_eq!(synced["regenerated"], regenerated, "{synced}");
        // The same program with one more argument, or with others, is not allowed: the
        // step is skipped, and the command named for the user to allow it.
        let refused = serde_json::json!([
            {"path": "f.h", "command": ["expand", "-t2"]},
            {"path": "stolen.txt", "command": ["cp", "secret.txt", "stolen.txt"]},
        ]);
        assert_eq!(synced["refused"], refused, "{synced}");
        let conflicts: Vec<_> = synced["conflicts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|conflict| (conflict["path"].clone(), conflict["kind"].clone()))
            .collect();
        let markers = |path: &str| (Value::from(path), Value::from("markers"));
        assert_eq!(
            conflicts,
            [markers("plain.txt"), markers("stolen.txt")],
            "{synced}"
        );
        assert!(read(&v.join("stolen.txt")).await.starts_with(b"<<<<<<<"));
        assert_eq!(read(&v.join("CHANGES")).await, b"a\nmine\ntheirs\nz\n");
        assert_eq!(
            read(&v.join("f.c")).await,
            b"{\n        x;\n        y2;\n}\n"
        );
        assert_eq!(read(&v.join("f.h")).await, b"{\n\tx;\n\ty2;\n}\n");
        assert_eq!(read(&v.join("gen.txt")).await, b"made again\n");

        // The person settles the conflicts left, and commits: the daemon learns how.
        put(&v.join("plain.txt"), b"p\nQ1\nQ2\nr\n").await;
        put(&v.join("stolen.txt"), b"mine\n").await;
        ok(&env, &v, &vars, &["commit", "-m", "settled"]).await;
        // The same conflict, in the same file, is settled as the person did; in another
        // file, it is left to the person, who may settle it otherwise there. A command not
        // allowed is named to the person.
        ok(&env, &m, &vars, &["sync"]).await;
        write_all(&m, &[("plain.txt", "p\nq\nr\n")]);
        ok(&env, &m, &vars, &["commit", "-m", "back"]).await;
        ok(&env, &v, &vars, &["sync"]).await;
        put(&v.join("plain.txt"), b"p\nQ1\nr\n").await;
        put(&v.join("other.txt"), b"p\nQ1\nr\n").await;
        put(&v.join("stolen.txt"), b"mine again\n").await;
        write_all(
            &m,
            &[
                ("plain.txt", "p\nQ2\nr\n"),
                ("other.txt", "p\nQ2\nr\n"),
                ("stolen.txt", "theirs again\n"),
            ],
        );
        ok(&env, &m, &vars, &["commit", "-m", "the same again"]).await;
        let text = ok(&env, &v, &vars, &["sync"]).await;
        assert!(
            text.contains("plain.txt: 1 conflict settled (known)"),
            "{text}"
        );
        assert!(!text.contains("other.txt: 1 conflict settled"), "{text}");
        assert!(
            text.contains(
                "stolen.txt: `cp secret.txt stolen.txt` not run, \
                 as `merge.commands` does not allow it"
            ),
            "{text}"
        );
        assert!(text.contains("2 conflicts: settle each"), "{text}");
        assert_eq!(read(&v.join("plain.txt")).await, b"p\nQ1\nQ2\nr\n");
        assert!(read(&v.join("other.txt")).await.starts_with(b"p\n<<<<<<<"));

        ok(&env, &root, &vars, &["unmount", "v", "--discard"]).await;
        daemon.stop().await;
    });
}

#[test]
fn a_sync_settles_by_syntax_trees_a_rust_file_where_both_sides_add_a_function_at_one_place() {
    on_mounts("syntax", |env, root, server| async move {
        let vars = person(&root.join("home"), false);
        published(&env, &root.join("a"), &vars, &server, 1).await;
        let node = root.join("node");
        let daemon = mounting(&env, &node, &vars).await;
        let vars = with(&vars, &[("URD_NODE_DIR", &node)]);
        let url = server.url();
        let cloned = doc(&ok(&env, &root, &vars, &["clone", &url, "v", "--json"]).await);
        let workspace = cloned["workspace"].as_str().unwrap().to_owned();
        let line = [
            "clone",
            &url,
            "m",
            "--workspace",
            &workspace,
            "--materialized",
        ];
        ok(&env, &root, &vars, &line).await;
        let (v, m) = (root.join("v"), root.join("m"));
        let one = "fn one() -> u32 {\n    1\n}\n";
        let (two, three) = (
            "fn two() -> u32 {\n    2\n}\n",
            "fn three() -> u32 {\n    3\n}\n",
        );
        write_all(&m, &[("lib.rs", one), ("notes.txt", one)]);
        ok(&env, &m, &vars, &["commit", "-m", "one"]).await;
        ok(&env, &v, &vars, &["sync"]).await;

        // Both add a function after the first: the line merge conflicts. In a file of no
        // language, the conflict is left.
        let ours = format!("{one}\n{two}");
        put(&v.join("lib.rs"), ours.as_bytes()).await;
        put(&v.join("notes.txt"), ours.as_bytes()).await;
        let theirs = format!("{one}\n{three}");
        write_all(&m, &[("lib.rs", &theirs), ("notes.txt", &theirs)]);
        ok(&env, &m, &vars, &["commit", "-m", "three"]).await;
        let synced = doc(&ok(&env, &v, &vars, &["sync", "--json"]).await);
        let resolved = serde_json::json!([
            {"path": "lib.rs", "step": "syntax", "hunks": 1},
        ]);
        assert_eq!(synced["resolved"], resolved, "{synced}");
        let conflicts: Vec<_> = synced["conflicts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|conflict| (conflict["path"].clone(), conflict["kind"].clone()))
            .collect();
        assert_eq!(
            conflicts,
            [(Value::from("notes.txt"), Value::from("markers"))],
            "{synced}"
        );
        let both = format!("{one}\n{two}\n{three}");
        assert_eq!(read(&v.join("lib.rs")).await, both.as_bytes());
        assert!(read(&v.join("notes.txt")).await.contains(&b'<'));

        ok(&env, &root, &vars, &["unmount", "v", "--discard"]).await;
        daemon.stop().await;
    });
}

#[test]
fn a_switch_moves_a_virtual_working_copy_to_another_workspace_or_a_ref_with_its_changes() {
    on_mounts("switch", |env, root, server| async move {
        let vars = person(&root.join("home"), false);
        published(&env, &root.join("a"), &vars, &server, 30).await;
        let node = root.join("node");
        let daemon = mounting(&env, &node, &vars).await;
        let vars = with(&vars, &[("URD_NODE_DIR", &node)]);
        let url = server.url();
        ok(&env, &root, &vars, &["clone", &url, "v"]).await;
        let other = doc(&ok(
            &env,
            &root,
            &vars,
            &["clone", &url, "m", "--materialized", "--json"],
        )
        .await);
        let other_name = other["workspace"].as_str().unwrap().to_owned();
        let (v, m) = (root.join("v"), root.join("m"));
        fs::write(
            m.join("dir2").join("file2.txt"),
            b"in the other workspace\n",
        )
        .unwrap();
        let made = doc(&ok(&env, &m, &vars, &["commit", "-m", "there", "--json"]).await);
        put(&v.join("dir4").join("file4.txt"), b"kept\n").await;

        let switched = doc(&ok(&env, &v, &vars, &["switch", &other_name, "--json"]).await);
        assert_eq!(switched["schema"], "urd.switch.v1", "{switched}");
        assert_eq!(switched["workspace"], other_name.as_str());
        assert_eq!(switched["to"], made["changeset"]);
        assert_eq!(
            switched["conflicts"],
            Value::Array(Vec::new()),
            "{switched}"
        );
        assert_eq!(
            read(&v.join("dir2").join("file2.txt")).await,
            b"in the other workspace\n"
        );
        let now = status(&env, &v, &vars).await;
        assert_eq!(now["head"], made["changeset"]);
        assert_eq!(paths(&now), ["dir4/file4.txt"]);
        // A commit goes to the workspace followed now.
        let committed = doc(&ok(&env, &v, &vars, &["commit", "-m", "here", "--json"]).await);
        assert_eq!(
            head_of(&server, &other_name).await.as_deref(),
            committed["changeset"].as_str()
        );

        // To a ref: back at the head of `main`, without the changes of the workspace.
        put(&v.join("dir6").join("file6.txt"), b"again kept\n").await;
        let to_main = doc(&ok(&env, &v, &vars, &["switch", "--ref", "main", "--json"]).await);
        assert_eq!(to_main["reference"], "main", "{to_main}");
        let main = server
            .client()
            .reference(&RefName::new("main").unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(to_main["to"], main.head.to_string());
        assert_ne!(
            read(&v.join("dir2").join("file2.txt")).await,
            b"in the other workspace\n"
        );
        assert_eq!(paths(&status(&env, &v, &vars).await), ["dir6/file6.txt"]);
        let ran = urd(&env, &v, &vars, &["switch", "nowhere", "--json"]).await;
        failed(&ran, "no-such-workspace", Exit::Error);
        ok(&env, &root, &vars, &["unmount", "v", "--discard"]).await;
        daemon.stop().await;
    });
}

/// The record that the daemon of the folder `node` keeps of the working copy `id`, as a
/// document.
fn record_path(node: &Path, id: &str) -> std::path::PathBuf {
    node.join("workspaces").join(id).join("record.json")
}

/// Adds to the record of the working copy `id` of the daemon of `node` that a commit of
/// `changeset` was under way: as a daemon that crashed before it heard back from the server
/// leaves it.
fn under_way(node: &Path, id: &str, changeset: &str) {
    let path = record_path(node, id);
    let mut record: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    record["pending"] = serde_json::json!({ "changeset": changeset });
    fs::write(&path, serde_json::to_vec_pretty(&record).unwrap()).unwrap();
}

#[test]
fn a_crash_of_the_daemon_during_a_commit_leaves_the_working_copy_where_the_server_s_head_says() {
    on_mounts("crashed", |env, root, server| async move {
        let home = root.join("home");
        let vars = person(&home, false);
        published(&env, &root.join("a"), &vars, &server, 12).await;
        let node = root.join("node");
        let mut daemon = Process::start(&env, &node, &home).await;
        let vars = with(&vars, &[("URD_NODE_DIR", &node)]);
        let url = server.url();
        let cloned = doc(&ok(&env, &root, &vars, &["clone", &url, "v", "--json"]).await);
        let workspace = cloned["workspace"].as_str().unwrap().to_owned();
        let v = root.join("v");
        let id = workspace_of(&v).await;

        // Killed as soon as the server takes the commit, or later if the commit is faster
        // than the look: either way, at its next start the working copy is where the
        // server's head is, and its status says what differs from there.
        put_synced(&v.join("dir1").join("file1.txt"), b"committed\n").await;
        status(&env, &v, &vars).await;
        let committing = urd(&env, &v, &vars, &["commit", "-m", "cut"]);
        tokio::pin!(committing);
        let base = cloned["at"].as_str().map(ToOwned::to_owned);
        let watched = async {
            for _ in 0..20_000 {
                if head_of(&server, &workspace).await != base {
                    break;
                }
                tokio::time::sleep(Duration::from_micros(200)).await;
            }
        };
        let finished = tokio::select! {
            ran = &mut committing => Some(ran),
            () = watched => None,
        };
        daemon.kill();
        if finished.is_none() {
            let _ = committing.await;
        }
        daemon = Process::start(&env, &node, &home).await;
        up(&env, &node, &v).await;
        let head = head_of(&server, &workspace).await;
        let now = status(&env, &v, &vars).await;
        assert_eq!(now["head"].as_str(), head.as_deref(), "{now}");
        if head == base {
            assert_eq!(paths(&now), ["dir1/file1.txt"], "{now}");
        } else {
            assert_eq!(now["changes"], Value::Array(Vec::new()), "{now}");
        }
        assert_eq!(
            read(&v.join("dir1").join("file1.txt")).await,
            b"committed\n"
        );

        // A commit the server took, the daemon dead before it moved: at its start it moves.
        put_synced(&v.join("dir2").join("file2.txt"), b"taken\n").await;
        let before = status(&env, &v, &vars).await;
        daemon.kill();
        let line = [
            "clone",
            &url,
            "m",
            "--workspace",
            &workspace,
            "--materialized",
        ];
        ok(&env, &root, &vars, &line).await;
        let m = root.join("m");
        fs::write(m.join("dir2").join("file2.txt"), b"taken\n").unwrap();
        let taken = doc(&ok(&env, &m, &vars, &["commit", "-m", "taken", "--json"]).await);
        let taken = taken["changeset"].as_str().unwrap().to_owned();
        under_way(&node, &id, &taken);
        daemon = Process::start(&env, &node, &home).await;
        up(&env, &node, &v).await;
        let now = status(&env, &v, &vars).await;
        assert_eq!(now["head"], taken.as_str(), "{now} {before}");
        assert_eq!(now["changes"], Value::Array(Vec::new()), "{now}");
        let record: Value =
            serde_json::from_slice(&fs::read(record_path(&node, &id)).unwrap()).unwrap();
        assert!(record.get("pending").is_none_or(Value::is_null), "{record}");

        // One it never took: the working copy stays, with its change.
        put_synced(&v.join("dir3").join("file3.txt"), b"never taken\n").await;
        let before = status(&env, &v, &vars).await;
        daemon.kill();
        under_way(&node, &id, &"7".repeat(64));
        daemon = Process::start(&env, &node, &home).await;
        up(&env, &node, &v).await;
        let now = status(&env, &v, &vars).await;
        assert_eq!(now["head"], before["head"], "{now}");
        assert_eq!(paths(&now), ["dir3/file3.txt"], "{now}");
        assert_eq!(
            read(&v.join("dir3").join("file3.txt")).await,
            b"never taken\n"
        );
        ok(&env, &root, &vars, &["unmount", "v", "--discard"]).await;
        drop(daemon);
    });
}

/// The path, from the top, of the file `n` of the measured tree.
fn speed_file(n: usize) -> String {
    format!("g{:02}/s{:04}/f{n:05}.txt", n % 50, n % SPEED_FOLDERS)
}

/// Writes `text` of `run` to the files `files` of the measured tree in `top`, through the
/// kernel for a mount.
async fn rewrite(top: &Path, files: impl Iterator<Item = usize> + Send + 'static, run: &str) {
    let (top, run) = (top.to_path_buf(), run.to_owned());
    blocking(move || {
        for n in files {
            fs::write(top.join(speed_file(n)), format!("{run} {n}\n")).unwrap();
        }
    })
    .await;
}

/// The files changed by the run `run` of a measured commit: [`SPEED_CHANGED`] of them,
/// spread over the tree.
fn changed_by(run: usize) -> impl Iterator<Item = usize> + Send + 'static {
    (0..SPEED_CHANGED).map(move |n| (n * (SPEED_FILES / SPEED_CHANGED) + run * 7) % SPEED_FILES)
}

/// Runs `git` with `args` in `dir`, with no configuration of the machine's or the user's,
/// and never above `ceiling`; how long it took.
async fn git(dir: &Path, ceiling: &Path, args: &[&str]) -> Duration {
    let (dir, ceiling) = (dir.to_path_buf(), ceiling.to_path_buf());
    let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    blocking(move || {
        let start = std::time::Instant::now();
        let out = Command::new("git")
            .args(&args)
            .current_dir(&dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CEILING_DIRECTORIES", &ceiling)
            .env("GIT_AUTHOR_NAME", "Ada Lovelace")
            .env("GIT_AUTHOR_EMAIL", "ada@example.com")
            .env("GIT_COMMITTER_NAME", "Ada Lovelace")
            .env("GIT_COMMITTER_EMAIL", "ada@example.com")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let took = start.elapsed();
        assert!(
            out.status.success(),
            "git {args:?} in {}: {}",
            dir.display(),
            String::from_utf8_lossy(&out.stderr)
        );
        took
    })
    .await
}

/// Prints the median, tenth and ninetieth hundredths of `times`, of `what` in each kind of
/// working copy.
fn report(what: &str, times: [(&str, Vec<Duration>); 3]) {
    let mut line = format!("{what}:");
    for (kind, times) in times {
        let runs = times.len();
        let (p50, p10, p90) = spread(times);
        let _ = write!(
            line,
            " {kind} {p50:?} (p10 {p10:?}, p90 {p90:?}; {runs} runs);"
        );
    }
    println!("{}", line.trim_end_matches(';'));
}

/// Times a new working copy: a virtual clone and a materialized one into `root`, each in a
/// workspace of its own, against a new worktree of the git repository `a`; the first of
/// each warms the daemon and the disk. Leaves `v0` to `v3` mounted.
async fn speed_new(env: &RealEnv, root: &Path, vars: &Vars, url: &str) {
    let clone = |dir: String, materialized: bool| {
        let mut line = vec!["clone".to_owned(), url.to_owned(), dir];
        if materialized {
            line.push("--materialized".to_owned());
        }
        timed(async move {
            let line: Vec<&str> = line.iter().map(String::as_str).collect();
            ok(env, root, vars, &line).await
        })
    };
    clone("v0".to_owned(), false).await;
    clone("full0".to_owned(), true).await;
    let a = root.join("a");
    let mut times: [(&str, Vec<Duration>); 3] = [
        ("virtual", Vec::new()),
        ("materialized", Vec::new()),
        ("git worktree", Vec::new()),
    ];
    for run in 1..=3 {
        times[0].1.push(clone(format!("v{run}"), false).await.1);
        times[1].1.push(clone(format!("full{run}"), true).await.1);
        let worktree = format!("../gw{run}");
        times[2]
            .1
            .push(git(&a, root, &["worktree", "add", "-q", &worktree]).await);
    }
    report("a new working copy", times);
    // The copies of the tree that the next steps don't use take the disk.
    for dir in ["full0", "full2", "full3", "gw1", "gw2", "gw3"] {
        fs::remove_dir_all(root.join(dir)).unwrap();
    }
    git(&a, root, &["worktree", "prune"]).await;
}

/// Times a status with [`SPEED_CHANGED`] changed files in the virtual working copy `v`, the
/// materialized one `full` and the git one `g`, thirty times; then a commit of them, and of
/// as many other files nine times more.
async fn speed_commit(env: &RealEnv, root: &Path, vars: &Vars, [v, full, g]: [&Path; 3]) {
    for top in [v, full, g] {
        rewrite(top, changed_by(0), "run 0").await;
    }
    let mut statuses: [(&str, Vec<Duration>); 3] = [
        ("virtual", Vec::new()),
        ("materialized", Vec::new()),
        ("git", Vec::new()),
    ];
    for _ in 0..30 {
        for (index, top) in [v, full].into_iter().enumerate() {
            let (out, time) = timed(ok(env, top, vars, &["status", "--json"])).await;
            assert_eq!(paths(&doc(&out)).len(), SPEED_CHANGED);
            statuses[index].1.push(time);
        }
        statuses[2]
            .1
            .push(git(g, root, &["status", "--porcelain"]).await);
    }
    report(&format!("a status with {SPEED_CHANGED} changes"), statuses);
    let mut commits: [(&str, Vec<Duration>); 3] = [
        ("virtual", Vec::new()),
        ("materialized", Vec::new()),
        ("git", Vec::new()),
    ];
    for run in 0..10 {
        if run > 0 {
            for top in [v, full, g] {
                rewrite(top, changed_by(run), &format!("run {run}")).await;
            }
        }
        let message = format!("run {run}");
        for (index, top) in [v, full].into_iter().enumerate() {
            let line = ["commit", "-m", &message, "--json"];
            let (out, time) = timed(ok(env, top, vars, &line)).await;
            assert_eq!(doc(&out)["modified"], SPEED_CHANGED, "{out}");
            commits[index].1.push(time);
        }
        commits[2]
            .1
            .push(git(g, root, &["commit", "-qam", &message]).await);
    }
    report(&format!("a commit of {SPEED_CHANGED} files"), commits);
}

/// Times a sync 100 changesets ahead of the virtual working copy `v4` and the materialized
/// one `full4`, which follow `main`, against `git pull` in `g2`, three times: `c`, and `gc`
/// in git, commit a file at a time on `main` in between.
async fn speed_sync(env: &RealEnv, root: &Path, vars: &Vars, url: &str) {
    for (dir, materialized) in [("v4", false), ("full4", true), ("c", true)] {
        let mut line = vec!["clone", url, dir, "--ref", "main"];
        if materialized {
            line.push("--materialized");
        }
        ok(env, root, vars, &line).await;
    }
    git(root, root, &["clone", "-q", "bare.git", "g2"]).await;
    git(root, root, &["clone", "-q", "bare.git", "gc"]).await;
    let [v, full, c, g, gc] = ["v4", "full4", "c", "g2", "gc"].map(|dir| root.join(dir));
    let mut syncs: [(&str, Vec<Duration>); 3] = [
        ("virtual", Vec::new()),
        ("materialized", Vec::new()),
        ("git pull", Vec::new()),
    ];
    for run in 0..3 {
        for n in 0..100 {
            let file = std::iter::once((run * 100 + n) * 797 % SPEED_FILES);
            let message = format!("sync {run} {n}");
            rewrite(&c, file.clone(), &message).await;
            ok(env, &c, vars, &["commit", "-m", &message]).await;
            rewrite(&gc, file, &message).await;
            git(&gc, root, &["commit", "-qam", &message]).await;
        }
        git(&gc, root, &["push", "-q", "origin", "main"]).await;
        for (index, top) in [&v, &full].into_iter().enumerate() {
            let (out, time) = timed(ok(env, top, vars, &["sync", "--json"])).await;
            assert_eq!(doc(&out)["action"], "forward", "{out}");
            syncs[index].1.push(time);
        }
        syncs[2]
            .1
            .push(git(&g, root, &["pull", "-q", "--ff-only"]).await);
        assert_eq!(paths(&status(env, &v, vars).await), Vec::<String>::new());
    }
    report("a sync 100 changesets ahead", syncs);
}

/// The times of the steps of a working copy on a generated tree of 80,000 files in 5,000
/// folders published to a server on the loopback, through a warm daemon: a new virtual
/// working copy, a status with 100 changes, a commit of 100 files, and a sync 100
/// changesets ahead; against a materialized clone and git (a new worktree, `git status`,
/// `git commit -a`, `git pull` from a bare repository on the disk). Printed, not asserted,
/// as a shared machine gives times that vary. Run it in a release build:
///
/// ```sh
/// cargo test --release -p urd-cli --test it remote::mount_writes::mount_speed_of_writes \
///   -- --ignored --nocapture
/// ```
#[test]
#[ignore = "a measurement: run it in a release build, with --nocapture"]
fn mount_speed_of_writes_a_new_workspace_a_status_a_commit_and_a_sync() {
    on_mounts("writes-speed", |env, root, server| async move {
        let vars = person(&root.join("home"), false);
        let a = root.join("a");
        speed_tree(&env, &a, &vars, &server).await;
        let node = root.join("node");
        let daemon = mounting(&env, &node, &vars).await;
        let vars = with(&vars, &[("URD_NODE_DIR", &node)]);
        let url = server.url();
        // The same tree in git: a repository of its own, its bare clone the server.
        fs::write(a.join(".gitignore"), ".urd\n").unwrap();
        git(&a, &root, &["init", "-q", "-b", "main"]).await;
        git(&a, &root, &["add", "-A"]).await;
        git(&a, &root, &["commit", "-qm", "the files"]).await;
        git(&root, &root, &["clone", "-q", "--bare", "a", "bare.git"]).await;
        git(&root, &root, &["clone", "-q", "bare.git", "g1"]).await;

        speed_new(&env, &root, &vars, &url).await;
        let [v, full, g] = ["v1", "full1", "g1"].map(|dir| root.join(dir));
        speed_commit(&env, &root, &vars, [&v, &full, &g]).await;
        speed_sync(&env, &root, &vars, &url).await;

        for top in ["v0", "v1", "v2", "v3", "v4"] {
            ok(&env, &root, &vars, &["unmount", top, "--discard"]).await;
        }
        daemon.stop().await;
    });
}

#[test]
fn a_land_from_a_mount_rebases_its_stack_and_the_kernel_reads_the_work_of_the_ref_at_once() {
    on_mounts("land", |env, root, server| async move {
        let vars = person(&root.join("home"), false);
        published(&env, &root.join("a"), &vars, &server, 14).await;
        let node = root.join("node");
        let daemon = mounting(&env, &node, &vars).await;
        let vars = with(&vars, &[("URD_NODE_DIR", &node)]);
        let url = server.url();
        ok(&env, &root, &vars, &["clone", &url, "v"]).await;
        ok(&env, &root, &vars, &["clone", &url, "m", "--materialized"]).await;
        let (v, m) = (root.join("v"), root.join("m"));
        let file1 = v.join("dir1").join("file1.txt");
        let old1 = read(&file1).await;

        // The materialized one lands first.
        fs::write(m.join("dir1").join("file1.txt"), b"from m\n").unwrap();
        ok(&env, &m, &vars, &["commit", "-m", "from m"]).await;
        ok(&env, &m, &vars, &["land"]).await;

        // The mount commits work of its own, then lands: rebased onto it.
        put(&v.join("dir2").join("file2.txt"), b"from v\n").await;
        ok(&env, &v, &vars, &["commit", "-m", "from v"]).await;
        let landed = doc(&ok(&env, &v, &vars, &["land", "--json"]).await);
        assert_eq!(landed["schema"], "urd.land.v1", "{landed}");
        assert_eq!(landed["action"], "landed", "{landed}");
        let pairs = landed["landed"].as_array().unwrap();
        assert_eq!(pairs.len(), 1, "{landed}");
        assert_ne!(pairs[0]["original"], pairs[0]["landed"], "{landed}");
        assert_eq!(landed["to"], pairs[0]["landed"], "{landed}");
        assert_eq!(landed["conflicts"], Value::Array(Vec::new()), "{landed}");
        // At once: the file the other landed, and its own.
        assert_ne!(old1, b"from m\n");
        assert_eq!(read(&file1).await, b"from m\n");
        assert_eq!(read(&v.join("dir2").join("file2.txt")).await, b"from v\n");
        let after = status(&env, &v, &vars).await;
        assert_eq!(paths(&after), Vec::<String>::new(), "{after}");
        ok(&env, &root, &vars, &["unmount", "v", "--discard"]).await;
        daemon.stop().await;
    });
}
