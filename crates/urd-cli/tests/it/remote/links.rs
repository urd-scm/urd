//! Working copies on a system that makes no links, as Windows for a user without the
//! privilege to make them: a clone writes each link as a file holding its target, says so
//! once, and records `checkout.links = false`; then the status is clean, sync and switch
//! work, and a commit stores the file as a link, with the target it holds.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;

use serde_json::Value;
use urd_auth::Token;
use urd_cli::Exit;
use urd_env::sim::SimEnv;
use urd_env::{EntryKind, Env, Fs};

use super::common::{files, ok, on_turmoil, person, urd, urd_in};
use super::server::sim_url;
use crate::support::{mkdir, snapshot, symlink, write};

/// A person's variables.
type Vars = BTreeMap<String, OsString>;

/// The document `json`.
fn doc(json: &str) -> Value {
    serde_json::from_str(json).unwrap_or_else(|error| panic!("{error}: {json}"))
}

/// What is at `path`, not followed.
fn kind(env: &SimEnv, path: &Path) -> EntryKind {
    env.fs().metadata(path).unwrap().kind
}

/// The text the working copy's own configuration holds, if it has one.
async fn config(env: &SimEnv, top: &Path) -> Option<String> {
    snapshot(env, &top.join(".urd"))
        .await
        .remove(Path::new("config.toml"))
        .map(|bytes| String::from_utf8(bytes).unwrap())
}

/// The kind and the text of the file `path` of the head of the working copy at `top`.
async fn stored(env: &SimEnv, top: &Path, vars: &Vars, path: &str) -> (String, String) {
    let cat = doc(&ok(env, top, vars, &["cat", &format!("@:{path}"), "--json"]).await);
    let text = |key: &str| cat[key].as_str().unwrap().to_owned();
    (text("kind"), text("text"))
}

/// Keeps `token` for the server of `url`, in the configuration `vars` names.
async fn login(env: &SimEnv, cwd: &Path, vars: &Vars, url: &str, token: &Token) {
    let ran = urd_in(
        env,
        cwd,
        vars,
        &["login", url, "--token"],
        token.as_str().as_bytes(),
    )
    .await;
    assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
}

#[test]
fn where_the_system_makes_no_links_a_clone_writes_files_that_stand_for_them() {
    on_turmoil(11, |env, minted| async move {
        let (token, _) = minted.wait().await;
        let root = Path::new("/w");
        let vars = person(&root.join("home"), true);
        let url = sim_url();
        let (p, a, b) = (root.join("p"), root.join("a"), root.join("b"));
        mkdir(&env, root).await;
        login(&env, root, &vars, &url, &token).await;

        // A repository with a link, published where links are made.
        mkdir(&env, &p).await;
        ok(&env, &p, &vars, &["init"]).await;
        write(&env, &p.join("README"), b"hello\n").await;
        write(&env, &p.join("src").join("lib.rs"), b"pub fn one() {}\n").await;
        assert!(symlink(&env, Path::new("src/lib.rs"), &p.join("lib")).await);
        ok(&env, &p, &vars, &["commit", "-m", "one"]).await;
        ok(&env, &p, &vars, &["remote", "add", "origin", &url]).await;
        ok(&env, &p, &vars, &["publish"]).await;
        assert_eq!(
            config(&env, &p).await.map(|text| text.contains("checkout")),
            Some(false)
        );

        // From now on, the system makes no links.
        env.fs().refuse_links(true).unwrap();
        let cloned = urd(&env, root, &vars, &["clone", "--materialized", &url, "a"]).await;
        assert_eq!(cloned.exit, Exit::Ok, "{cloned:?}");
        let said: Vec<&str> = cloned
            .err
            .lines()
            .filter(|line| line.contains("links"))
            .collect();
        assert_eq!(said.len(), 1, "{cloned:?}");
        assert!(said[0].starts_with("warning: "), "{cloned:?}");
        assert!(said[0].contains("`checkout.links = false`"), "{cloned:?}");
        assert_eq!(kind(&env, &a.join("lib")), EntryKind::File);
        assert_eq!(files(&env, &a).await, files(&env, &p).await);
        let recorded = config(&env, &a).await.unwrap();
        assert!(
            recorded.ends_with("\n\n[checkout]\nlinks = false\n"),
            "{recorded}"
        );
        assert!(recorded.contains("[remote.origin]"), "{recorded}");
        // Clean, and again once the cache vouches for the files.
        assert_eq!(ok(&env, &a, &vars, &["status"]).await, "no changes\n");
        assert_eq!(ok(&env, &a, &vars, &["status"]).await, "no changes\n");

        // A second working copy of the same workspace, on the same system.
        let cloned = urd(
            &env,
            root,
            &vars,
            &["clone", "--materialized", &url, "b", "--workspace", "ada-a"],
        )
        .await;
        assert_eq!(cloned.exit, Exit::Ok, "{cloned:?}");
        assert!(
            cloned.err.contains("`checkout.links = false`"),
            "{cloned:?}"
        );
        assert_eq!(ok(&env, &b, &vars, &["status"]).await, "no changes\n");

        // The file's text edited: the link changed its target, and a commit stores it so.
        write(&env, &b.join("lib"), b"README").await;
        let status = doc(&ok(&env, &b, &vars, &["status", "--json"]).await);
        let change = &status["changes"][0];
        assert_eq!(change["path"], "lib", "{status}");
        assert_eq!(change["was"]["kind"], "symlink", "{status}");
        assert_eq!(change["now"]["kind"], "symlink", "{status}");
        let diff = urd(&env, &b, &vars, &["diff"]).await;
        assert_eq!(diff.exit, Exit::Ok, "{diff:?}");
        assert!(diff.out.contains("+README"), "{diff:?}");
        assert!(!diff.out.contains("100644"), "a link both sides: {diff:?}");
        ok(&env, &b, &vars, &["commit", "-m", "two"]).await;
        assert_eq!(
            stored(&env, &b, &vars, "lib").await,
            ("symlink".to_owned(), "README".to_owned())
        );
        assert_eq!(ok(&env, &b, &vars, &["status"]).await, "no changes\n");

        // A syncs: the file holds the new target, nothing said again, and it is clean.
        let synced = urd(&env, &a, &vars, &["sync", "--json"]).await;
        assert_eq!(synced.exit, Exit::Ok, "{synced:?}");
        assert_eq!(doc(&synced.out)["action"], "forward", "{synced:?}");
        assert!(!synced.err.contains("links"), "{synced:?}");
        assert_eq!(files(&env, &a).await, files(&env, &b).await);
        assert_eq!(kind(&env, &a.join("lib")), EntryKind::File);
        assert_eq!(ok(&env, &a, &vars, &["status"]).await, "no changes\n");
        assert_eq!(config(&env, &a).await.unwrap(), recorded);

        // A switches to P's workspace and back: the file follows the link each time.
        ok(&env, &a, &vars, &["switch", "ada-p"]).await;
        assert_eq!(files(&env, &a).await, files(&env, &p).await);
        assert_eq!(ok(&env, &a, &vars, &["status"]).await, "no changes\n");
        ok(&env, &a, &vars, &["switch", "ada-a"]).await;
        assert_eq!(files(&env, &a).await, files(&env, &b).await);
        assert_eq!(ok(&env, &a, &vars, &["status"]).await, "no changes\n");

        // Where links are made again, P follows A's workspace: a link to the new target.
        env.fs().refuse_links(false).unwrap();
        ok(&env, &p, &vars, &["switch", "ada-a"]).await;
        assert_eq!(kind(&env, &p.join("lib")), EntryKind::Symlink);
        assert_eq!(
            env.fs().read_link(&p.join("lib")).unwrap(),
            Path::new("README")
        );
        assert_eq!(ok(&env, &p, &vars, &["status"]).await, "no changes\n");
    });
}
