//! What a repository on a server reads through its cache: what the cache lacks is asked of
//! the server, the object asked for found among what comes, and kept in the cache, where it
//! is read again with the server gone; what it is sent goes to the server.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;

use urd_cli::repo::{self, Access};
use urd_cli::repository::Location;
use urd_cli::{Context, Exit, System, Vars};
use urd_engine::RepoApi;
use urd_env::RealEnv;
use urd_types::id::{ChangesetId, ContentId};
use urd_types::object::Object as _;
use urd_types::path::RepoPath;
use urd_types::tree::Entry;

use super::common::{ok, on_loopback, person, urd_in};
use crate::support::{mkdir, write};

/// A command's context in `top`, with `vars`.
fn context(env: &RealEnv, top: &Path, vars: &BTreeMap<String, OsString>) -> Context<RealEnv> {
    Context::new(
        env.clone(),
        top.to_path_buf(),
        Vars::new(vars.clone(), System::CURRENT),
    )
}

/// Checks that the changeset `head` of the working copy at `top` has the file `dir/f`,
/// holding `new`, read for a command that reads.
async fn has_the_new_file(
    env: &RealEnv,
    top: &Path,
    vars: &BTreeMap<String, OsString>,
    head: ChangesetId,
) {
    let mut context = context(env, top, vars);
    let location = Location::of_top(top.to_path_buf());
    let opened = repo::open_api(&mut context, &location, Access::Reading)
        .await
        .unwrap();
    let entry = opened
        .engine
        .entry(head, &RepoPath::new("dir/f").unwrap())
        .await
        .unwrap();
    assert!(
        matches!(entry, Some(Entry::File { content, .. }) if content == ContentId::of(b"new\n")),
        "{entry:?}"
    );
    let found = opened.engine.changesets(&[head]).await.unwrap();
    assert_eq!(found[0].as_ref().unwrap().parents.len(), 1);
    let (closed, warnings) = opened.finish().await;
    closed.unwrap();
    assert_eq!(warnings, Vec::<String>::new());
}

#[test]
fn what_the_cache_lacks_is_read_from_the_server_and_kept() {
    on_loopback(|env, root, server| async move {
        let vars = person(&root.join("home"), false);
        let (a, b) = (root.join("a"), root.join("b"));
        mkdir(&env, &a).await;
        ok(&env, &a, &vars, &["init"]).await;
        write(&env, &a.join("README"), b"hello\n").await;
        ok(&env, &a, &vars, &["commit", "-m", "one"]).await;
        ok(&env, &a, &vars, &["remote", "add", "origin", &server.url()]).await;
        let token = server.write.as_str().as_bytes();
        let ran = urd_in(&env, &a, &vars, &["login", "origin", "--token"], token).await;
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
        ok(&env, &a, &vars, &["publish"]).await;
        ok(
            &env,
            &root,
            &vars,
            &["clone", "--materialized", &server.url(), "b"],
        )
        .await;
        // A commit made after the clone: its trees are on the server alone. Landed, as the
        // work of a workspace is another's to read once it lands.
        write(&env, &a.join("dir").join("f"), b"new\n").await;
        ok(&env, &a, &vars, &["commit", "-m", "two"]).await;
        ok(&env, &a, &vars, &["land"]).await;
        let head = {
            let mut context = context(&env, &a, &vars);
            let location = Location::of_top(a.clone());
            let opened = repo::open_api(&mut context, &location, Access::Reading)
                .await
                .unwrap();
            let head = opened.remote().unwrap().checkout().base.unwrap();
            opened.finish().await.0.unwrap();
            head
        };

        has_the_new_file(&env, &b, &vars, head).await;

        // A changeset the server holds already, sent again: its id.
        let mut context = context(&env, &b, &vars);
        let location = Location::of_top(b.clone());
        let opened = repo::open_api(&mut context, &location, Access::Reading)
            .await
            .unwrap();
        let changeset = opened
            .engine
            .changesets(&[head])
            .await
            .unwrap()
            .remove(0)
            .unwrap();
        let made = opened
            .engine
            .put_changesets(vec![changeset.to_bytes()])
            .await
            .unwrap();
        assert_eq!(made, [head]);
        opened.finish().await.0.unwrap();

        // What was read is in the cache.
        server.stop().await;
        has_the_new_file(&env, &b, &vars, head).await;
    });
}
