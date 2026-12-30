//! A working copy of a repository with regions, for people who read some of them and not
//! others. A folder a person doesn't read is left out of their working copy, never shown
//! deleted, and kept by their commits as it was; a change in a region they don't read, or
//! don't write, is refused before anything is sent, and stays on disk; the regions'
//! changes are followed at each sync; the views show a file they don't read as restricted;
//! and the export to git wants every region read.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use serde_json::Value;
use urd_auth::Op;
use urd_cli::Exit;
use urd_engine::{RefName, RepoApi as _};
use urd_env::{Env, Fs as _};
use urd_types::id::ChangesetId;
use urd_types::path::RepoPath;
use urd_types::tree::Entry;

use super::common::{files, ok, on_loopback, person, urd, urd_in};
use super::server::{Running, token_of};
use crate::support::{Ran, git, mkdir, remove, write};

/// A person's variables.
type Vars = BTreeMap<String, OsString>;

/// The people of a test: ada administers the repository, alice reads and writes the folder
/// `secret`, carol reads it, and bob does neither.
struct People {
    ada: Vars,
    alice: Vars,
    bob: Vars,
    carol: Vars,
}

/// The variables of `name`, logged in with a token of theirs for `op`, in a home of their
/// own under `root`.
async fn someone<E: Env>(env: &E, root: &Path, server: &Running, name: &str, op: Op) -> Vars {
    let vars = person(&root.join(format!("home-{name}")), false);
    let token = token_of(env, &server.dir, name, op).await;
    let login = ["login", &server.url(), "--token"];
    let ran = urd_in(env, root, &vars, &login, token.as_str().as_bytes()).await;
    assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
    vars
}

/// The repository on `server`, published by ada with a file in `src`, with the region
/// `secret` over the folder `secret`, which alice writes and carol reads; alice's working
/// copy at `root/alice`, following `main`, where she committed `secret/key.txt`.
async fn with_secret<E: Env>(env: &E, root: &Path, server: &Running) -> People {
    mkdir(env, root).await;
    let people = People {
        ada: someone(env, root, server, "ada", Op::Admin).await,
        alice: someone(env, root, server, "alice", Op::Write).await,
        bob: someone(env, root, server, "bob", Op::Write).await,
        carol: someone(env, root, server, "carol", Op::Write).await,
    };
    let (url, p) = (server.url(), root.join("ada"));
    mkdir(env, &p).await;
    ok(env, &p, &people.ada, &["init"]).await;
    write(env, &p.join("src").join("lib.rs"), b"pub fn one() {}\n").await;
    ok(env, &p, &people.ada, &["commit", "-m", "one"]).await;
    ok(env, &p, &people.ada, &["remote", "add", "origin", &url]).await;
    ok(env, &p, &people.ada, &["publish"]).await;
    readers(env, root, &people, &["carol"]).await;
    clone(env, root, &people.alice, &url, "alice").await;
    let a = root.join("alice");
    write(env, &a.join("secret").join("key.txt"), b"the key\n").await;
    ok(env, &a, &people.alice, &["commit", "-m", "a key"]).await;
    people
}

/// Sets the region `secret` over `secret`, alice its writer and `readers` its readers, as
/// ada, in her working copy under `root`.
async fn readers<E: Env>(env: &E, root: &Path, people: &People, readers: &[&str]) {
    let mut line = vec!["region", "set", "secret", "--folder", "secret"];
    for reader in readers {
        line.extend(["--read", reader]);
    }
    line.extend(["--write", "alice"]);
    ok(env, &root.join("ada"), &people.ada, &line).await;
}

/// Clones the repository at `url` into `root/name`, following `main`.
async fn clone<E: Env>(env: &E, root: &Path, vars: &Vars, url: &str, name: &str) {
    let line = ["clone", "--materialized", url, name, "--ref", "main"];
    ok(env, root, vars, &line).await;
}

/// The paths of the files of the working copy `top`, with `/` between names.
async fn listed<E: Env>(env: &E, top: &Path) -> Vec<String> {
    let mut paths = Vec::new();
    for path in files(env, top).await.into_keys() {
        if !is_dir(env, &top.join(&path)).await {
            let names: Vec<String> = path
                .components()
                .map(|name| name.as_os_str().to_string_lossy().into_owned())
                .collect();
            paths.push(names.join("/"));
        }
    }
    paths
}

/// Whether `path` is a directory.
async fn is_dir<E: Env>(env: &E, path: &Path) -> bool {
    let (fs, path) = (env.fs().clone(), path.to_path_buf());
    env.blocking(move || fs.metadata(&path))
        .await
        .is_ok_and(|found| found.kind == urd_env::EntryKind::Dir)
}

/// The bytes of the file at `path`, from `top`, with `/` between names.
async fn read<E: Env>(env: &E, top: &Path, path: &str) -> Option<Vec<u8>> {
    let at: PathBuf = path.split('/').collect();
    files(env, top).await.remove(&at)
}

/// The document `json`.
fn doc(json: &str) -> Value {
    serde_json::from_str(json).unwrap_or_else(|error| panic!("{error}: {json}"))
}

/// Checks that `ran` failed with `code` and `exit`, and gives its document.
fn failed(ran: &Ran, code: &str, exit: Exit) -> Value {
    assert_eq!(ran.exit, exit, "{ran:?}");
    let failure = doc(&ran.out);
    assert_eq!(failure["code"], code, "{ran:?}");
    failure
}

/// The head of `main` on `server`, and its first parent.
async fn main_and_parent(server: &Running) -> (ChangesetId, ChangesetId) {
    let client = server.client();
    let main = RefName::new("main").unwrap();
    let head = client.reference(&main).await.unwrap().unwrap().head;
    let changeset = client.changesets(&[head]).await.unwrap().remove(0).unwrap();
    (head, changeset.parents[0])
}

#[test]
fn a_folder_one_does_not_read_is_left_out_of_the_working_copy_and_kept_by_its_commits() {
    on_loopback(|env, root, server| async move {
        let people = with_secret(&env, &root, &server).await;
        let url = server.url();
        let (a, b) = (root.join("alice"), root.join("bob"));
        assert_eq!(listed(&env, &a).await, ["secret/key.txt", "src/lib.rs"]);

        // Bob's clone has no `secret`, and shows nothing deleted; carol's has it.
        clone(&env, &root, &people.bob, &url, "bob").await;
        assert_eq!(listed(&env, &b).await, ["src/lib.rs"]);
        assert_eq!(ok(&env, &b, &people.bob, &["status"]).await, "no changes\n");
        clone(&env, &root, &people.carol, &url, "carol").await;
        let c = root.join("carol");
        let key = read(&env, &c, "secret/key.txt").await;
        assert_eq!(key.as_deref(), Some(&b"the key\n"[..]));

        // Alice changes the key; bob syncs, and still has nothing of it.
        write(&env, &a.join("secret").join("key.txt"), b"the key, again\n").await;
        ok(&env, &a, &people.alice, &["commit", "-m", "again"]).await;
        ok(&env, &b, &people.bob, &["sync"]).await;
        assert_eq!(listed(&env, &b).await, ["src/lib.rs"]);
        assert_eq!(ok(&env, &b, &people.bob, &["status"]).await, "no changes\n");

        // Bob commits elsewhere: the server's tree keeps `secret` as it was.
        write(&env, &b.join("src").join("bob.rs"), b"pub fn bob() {}\n").await;
        ok(&env, &b, &people.bob, &["commit", "-m", "bob's"]).await;
        let (head, parent) = main_and_parent(&server).await;
        let client = server.client();
        let secret = RepoPath::new("secret").unwrap();
        let now = client.entry(head, &secret).await.unwrap();
        assert!(matches!(now, Some(Entry::Dir { .. })), "{now:?}");
        assert_eq!(now, client.entry(parent, &secret).await.unwrap());

        // Alice syncs bob's commit: her `secret` is whole.
        ok(&env, &a, &people.alice, &["sync"]).await;
        assert_eq!(
            listed(&env, &a).await,
            ["secret/key.txt", "src/bob.rs", "src/lib.rs"]
        );
        let key = read(&env, &a, "secret/key.txt").await;
        assert_eq!(key.as_deref(), Some(&b"the key, again\n"[..]));
        assert_eq!(
            ok(&env, &a, &people.alice, &["status"]).await,
            "no changes\n"
        );
        server.stop().await;
    });
}

#[test]
fn a_change_in_a_region_one_does_not_read_or_write_is_refused_and_kept() {
    on_loopback(|env, root, server| async move {
        let people = with_secret(&env, &root, &server).await;
        let url = server.url();
        clone(&env, &root, &people.bob, &url, "bob").await;
        clone(&env, &root, &people.carol, &url, "carol").await;
        let (b, c) = (root.join("bob"), root.join("carol"));

        // Bob makes a file in `secret`: his status says it is restricted.
        write(&env, &b.join("secret").join("x"), b"mine\n").await;
        let status = doc(&ok(&env, &b, &people.bob, &["status", "--json"]).await);
        let change = &status["changes"][0];
        assert_eq!(change["path"], "secret/x", "{status}");
        assert_eq!(change["change"], "added", "{status}");
        assert_eq!(change["restricted"], true, "{status}");
        assert_eq!(change["region"], "secret", "{status}");
        assert_eq!(status["changes"].as_array().unwrap().len(), 1, "{status}");
        let text = ok(&env, &b, &people.bob, &["status"]).await;
        assert!(
            text.contains("restricted") && text.contains("secret"),
            "{text}"
        );

        // His commit is refused, naming the region; the file stays, and a sync leaves it.
        let ran = urd(&env, &b, &people.bob, &["commit", "-m", "x", "--json"]).await;
        let refused = failed(&ran, "denied", Exit::Rejected);
        assert!(
            refused["message"].as_str().unwrap().contains("secret"),
            "{refused}"
        );
        let (head, _) = main_and_parent(&server).await;
        ok(&env, &b, &people.bob, &["sync"]).await;
        assert_eq!(main_and_parent(&server).await.0, head, "nothing was made");
        assert_eq!(listed(&env, &b).await, ["secret/x", "src/lib.rs"]);

        // Carol reads `secret` but doesn't write it: her change there is refused too.
        write(&env, &c.join("secret").join("key.txt"), b"carol's key\n").await;
        let status = doc(&ok(&env, &c, &people.carol, &["status", "--json"]).await);
        let change = &status["changes"][0];
        assert_eq!(change["path"], "secret/key.txt", "{status}");
        assert_eq!(change["change"], "modified", "{status}");
        assert_eq!(change["region"], "secret", "{status}");
        assert_eq!(change.get("restricted"), None, "{status}");
        let ran = urd(&env, &c, &people.carol, &["commit", "-m", "k", "--json"]).await;
        let refused = failed(&ran, "denied", Exit::Rejected);
        assert!(
            refused["message"].as_str().unwrap().contains("secret"),
            "{refused}"
        );
        let key = read(&env, &c, "secret/key.txt").await;
        assert_eq!(key.as_deref(), Some(&b"carol's key\n"[..]));
        assert_eq!(main_and_parent(&server).await.0, head, "nothing was made");
        server.stop().await;
    });
}

#[test]
fn the_changes_of_the_regions_are_followed_at_each_sync() {
    on_loopback(|env, root, server| async move {
        let people = with_secret(&env, &root, &server).await;
        clone(&env, &root, &people.bob, &server.url(), "bob").await;
        let b = root.join("bob");

        // Bob made a reader: his next sync writes `secret`.
        readers(&env, &root, &people, &["carol", "bob"]).await;
        ok(&env, &b, &people.bob, &["sync"]).await;
        let key = read(&env, &b, "secret/key.txt").await;
        assert_eq!(key.as_deref(), Some(&b"the key\n"[..]));
        assert_eq!(ok(&env, &b, &people.bob, &["status"]).await, "no changes\n");

        // No longer one: the next removes it.
        readers(&env, &root, &people, &["carol"]).await;
        ok(&env, &b, &people.bob, &["sync"]).await;
        assert_eq!(listed(&env, &b).await, ["src/lib.rs"]);
        assert_eq!(ok(&env, &b, &people.bob, &["status"]).await, "no changes\n");

        // A reader again, he changes the key; no longer one, his change is kept, and said.
        readers(&env, &root, &people, &["carol", "bob"]).await;
        ok(&env, &b, &people.bob, &["sync"]).await;
        write(&env, &b.join("secret").join("key.txt"), b"bob's key\n").await;
        readers(&env, &root, &people, &["carol"]).await;
        let ran = urd(&env, &b, &people.bob, &["sync"]).await;
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
        assert!(ran.err.contains("secret/key.txt"), "{ran:?}");
        let key = read(&env, &b, "secret/key.txt").await;
        assert_eq!(key.as_deref(), Some(&b"bob's key\n"[..]));
        let status = doc(&ok(&env, &b, &people.bob, &["status", "--json"]).await);
        assert_eq!(status["changes"][0]["path"], "secret/key.txt", "{status}");
        assert_eq!(status["changes"][0]["restricted"], true, "{status}");
        server.stop().await;
    });
}

#[test]
fn the_views_show_a_file_one_does_not_read_as_restricted() {
    on_loopback(|env, root, server| async move {
        let people = with_secret(&env, &root, &server).await;
        clone(&env, &root, &people.bob, &server.url(), "bob").await;
        let (a, b) = (root.join("alice"), root.join("bob"));
        let cat = ["cat", "main:secret/key.txt"];

        // Alice reads the key in its region; bob is told it is restricted.
        assert_eq!(ok(&env, &a, &people.alice, &cat).await, "the key\n");
        let text = ok(&env, &b, &people.bob, &cat).await;
        assert!(
            text.contains("restricted") && text.contains("secret/key.txt"),
            "{text}"
        );
        let shown = doc(&ok(
            &env,
            &b,
            &people.bob,
            &["cat", "main:secret/key.txt", "--json"],
        )
        .await);
        assert_eq!(shown["restricted"], true, "{shown}");
        assert_eq!(shown["size"], 8, "{shown}");
        assert!(shown["content"].is_string(), "{shown}");
        assert_eq!(shown.get("text"), None, "{shown}");

        // So are the diff and the changeset that added it.
        let (head, parent) = main_and_parent(&server).await;
        let (head, parent) = (head.to_string(), parent.to_string());
        let diff = ["diff", "--from", &parent, "--to", &head];
        let patch = ok(&env, &a, &people.alice, &diff).await;
        assert!(patch.contains("+the key"), "{patch}");
        let patch = ok(&env, &b, &people.bob, &diff).await;
        assert!(patch.contains("secret/key.txt"), "{patch}");
        assert!(patch.contains("Restricted"), "{patch}");
        assert!(!patch.contains("the key"), "{patch}");
        let json = ["diff", "--from", &parent, "--to", &head, "--json"];
        let page = doc(&ok(&env, &b, &people.bob, &json).await);
        assert_eq!(page["changes"][0]["restricted"], true, "{page}");
        let shown = ok(&env, &b, &people.bob, &["show", &head]).await;
        assert!(shown.contains("Restricted"), "{shown}");
        server.stop().await;
    });
}

#[test]
fn an_export_to_git_wants_every_region_read() {
    if !git::available() {
        return;
    }
    on_loopback(|env, root, server| async move {
        let people = with_secret(&env, &root, &server).await;
        clone(&env, &root, &people.bob, &server.url(), "bob").await;
        let (a, b) = (root.join("alice"), root.join("bob"));

        // Bob doesn't read `secret`: refused before anything is written.
        let target = root.join("bob.git");
        let line = ["export", "git", target.to_str().unwrap(), "--json"];
        let refused = failed(
            &urd(&env, &b, &people.bob, &line).await,
            "denied",
            Exit::Rejected,
        );
        assert!(
            refused["message"].as_str().unwrap().contains("secret"),
            "{refused}"
        );
        assert!(!is_dir(&env, &target).await);

        // Alice does: the ids are those of the same history without the region.
        let target = root.join("alice.git");
        let line = ["export", "git", target.to_str().unwrap(), "--json"];
        let with = doc(&ok(&env, &a, &people.alice, &line).await);
        let remove = ["region", "remove", "secret"];
        ok(&env, &root.join("ada"), &people.ada, &remove).await;
        let target = root.join("plain.git");
        let line = ["export", "git", target.to_str().unwrap(), "--json"];
        let without = doc(&ok(&env, &a, &people.alice, &line).await);
        assert_eq!(with["refs"], without["refs"], "{with}\n{without}");
        assert_eq!(with["written"], without["written"], "{with}\n{without}");
        server.stop().await;
    });
}

#[test]
fn a_region_set_is_followed_at_once_where_it_is_set_and_at_a_refused_commit_elsewhere() {
    on_loopback(|env, root, server| async move {
        let people = with_secret(&env, &root, &server).await;
        clone(&env, &root, &people.bob, &server.url(), "bob").await;
        let (p, b) = (root.join("ada"), root.join("bob"));

        // Ada makes a region over `notes` in her working copy, which follows it at once:
        // her commit there sends its contents to the region.
        let set = [
            "region", "set", "notes", "--folder", "notes", "--write", "ada,bob",
        ];
        ok(&env, &p, &people.ada, &set).await;
        write(&env, &p.join("notes").join("a.txt"), b"a note\n").await;
        ok(&env, &p, &people.ada, &["commit", "-m", "a note"]).await;
        assert_eq!(ok(&env, &p, &people.ada, &["status"]).await, "no changes\n");

        // Bob's working copy knew nothing of it: his commit there is refused, as made for
        // the regions of before, and nothing is lost; his working copy follows them.
        let (head, _) = main_and_parent(&server).await;
        write(&env, &b.join("notes").join("b.txt"), b"bob's note\n").await;
        let ran = urd(&env, &b, &people.bob, &["commit", "-m", "b", "--json"]).await;
        let refused = failed(&ran, "regions-changed", Exit::Conflict);
        assert!(
            refused["hint"].as_str().unwrap().contains("commit again"),
            "{refused}"
        );
        assert_eq!(main_and_parent(&server).await.0, head, "nothing was made");
        let note = read(&env, &b, "notes/b.txt").await;
        assert_eq!(note.as_deref(), Some(&b"bob's note\n"[..]));

        // His commit run again goes through.
        ok(&env, &b, &people.bob, &["commit", "-m", "b"]).await;
        assert_eq!(ok(&env, &b, &people.bob, &["status"]).await, "no changes\n");
        assert_ne!(main_and_parent(&server).await.0, head);
        server.stop().await;
    });
}

#[test]
fn a_change_the_server_refuses_to_one_who_no_longer_writes_the_region_is_denied() {
    on_loopback(|env, root, server| async move {
        let people = with_secret(&env, &root, &server).await;
        let a = root.join("alice");

        // Alice no longer writes `secret`, but reads it; her working copy doesn't know yet.
        let set = [
            "region",
            "set",
            "secret",
            "--folder",
            "secret",
            "--read",
            "carol,alice",
        ];
        ok(&env, &root.join("ada"), &people.ada, &set).await;

        // Her removal of the key is refused by the server: denied, naming the region.
        let (head, _) = main_and_parent(&server).await;
        remove(&env, &a.join("secret").join("key.txt")).await;
        let ran = urd(
            &env,
            &a,
            &people.alice,
            &["commit", "-m", "no key", "--json"],
        )
        .await;
        let refused = failed(&ran, "denied", Exit::Rejected);
        let message = refused["message"].as_str().unwrap();
        assert!(message.contains("secret"), "{refused}");
        let hint = refused["hint"].as_str().unwrap();
        assert!(!hint.contains("fault of urd"), "{refused}");
        assert_eq!(main_and_parent(&server).await.0, head, "nothing was made");
        server.stop().await;
    });
}

#[test]
fn a_region_set_over_a_folder_with_history_is_left_out_at_the_next_sync_of_who_does_not_read_it() {
    on_loopback(|env, root, server| async move {
        let people = with_secret(&env, &root, &server).await;
        let url = server.url();
        clone(&env, &root, &people.bob, &url, "bob").await;
        let (a, b) = (root.join("alice"), root.join("bob"));
        assert_eq!(listed(&env, &b).await, ["src/lib.rs"]);

        // A region over `src`, which has history, that alice reads and writes: the server
        // copies its history, and meanwhile it is read as an active region is.
        let set = [
            "region", "set", "code", "--folder", "src", "--write", "alice",
        ];
        ok(&env, &root.join("ada"), &people.ada, &set).await;

        // Bob's next sync leaves it out, and shows nothing deleted; alice keeps it.
        ok(&env, &b, &people.bob, &["sync"]).await;
        assert_eq!(listed(&env, &b).await, Vec::<String>::new());
        assert_eq!(ok(&env, &b, &people.bob, &["status"]).await, "no changes\n");
        ok(&env, &a, &people.alice, &["sync"]).await;
        assert_eq!(listed(&env, &a).await, ["secret/key.txt", "src/lib.rs"]);

        // Bob commits elsewhere: the server's tree keeps `src` as it was.
        write(&env, &b.join("notes.txt"), b"bob's notes\n").await;
        ok(&env, &b, &people.bob, &["commit", "-m", "notes"]).await;
        let (head, parent) = main_and_parent(&server).await;
        let client = server.client();
        let src = RepoPath::new("src").unwrap();
        let now = client.entry(head, &src).await.unwrap();
        assert!(matches!(now, Some(Entry::Dir { .. })), "{now:?}");
        assert_eq!(now, client.entry(parent, &src).await.unwrap());

        // Alice syncs it, and commits in `src`: its contents go to the region.
        ok(&env, &a, &people.alice, &["sync"]).await;
        write(&env, &a.join("src").join("lib.rs"), b"pub fn two() {}\n").await;
        ok(&env, &a, &people.alice, &["commit", "-m", "two"]).await;
        assert_eq!(
            listed(&env, &a).await,
            ["notes.txt", "secret/key.txt", "src/lib.rs"]
        );
        // Bob's sync takes nothing of it.
        ok(&env, &b, &people.bob, &["sync"]).await;
        assert_eq!(listed(&env, &b).await, ["notes.txt"]);
        assert_eq!(ok(&env, &b, &people.bob, &["status"]).await, "no changes\n");
        server.stop().await;
    });
}
