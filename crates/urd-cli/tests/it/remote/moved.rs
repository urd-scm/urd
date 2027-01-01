//! A repository renamed on its server, and one purged: a clone by its old name works and says,
//! once, where it moved and how to follow it, as does a switch to a workspace; `urd remote
//! set-url` follows it, and the note
//! ends; a sync after the purge says the server holds no such repository.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;

use urd_auth::{Op, Token};
use urd_cli::Exit;
use urd_env::Env;
use urd_proto::repos::v1 as pr;
use urd_rpc::RemoteClient;

use super::common::{ok, on_loopback, person, urd, urd_in};
use super::server::token;
use crate::support::{mkdir, write};

/// A person's variables.
type Vars = BTreeMap<String, OsString>;

/// Keeps `token` for the server of `url`, in the configuration `vars` names.
async fn login<E: Env>(env: &E, cwd: &Path, vars: &Vars, url: &str, token: &Token) {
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

/// Renames the repository `name` of `client`'s server `new_name`.
async fn rename(client: &RemoteClient, name: &str, new_name: &str) {
    let request = pr::RenameRequest {
        name: name.to_owned(),
        new_name: new_name.to_owned(),
        ..Default::default()
    };
    client
        .call_server_with(|connection, config, options| async move {
            pr::ReposClient::new(connection, config)
                .rename_with_options(request, options)
                .await
                .map(drop)
        })
        .await
        .unwrap();
}

/// Purges the repository `name` of `client`'s server.
async fn purge(client: &RemoteClient, name: &str) {
    let request = pr::PurgeRequest {
        name: name.to_owned(),
        confirm: name.to_owned(),
        ..Default::default()
    };
    client
        .call_server_with(|connection, config, options| async move {
            pr::ReposClient::new(connection, config)
                .purge_with_options(request, options)
                .await
                .map(drop)
        })
        .await
        .unwrap();
}

/// How many times `text` says the repository moved.
fn moved_notes(text: &str) -> usize {
    text.matches("the repository moved to").count()
}

#[test]
fn a_clone_by_an_old_name_works_and_says_once_where_the_repository_moved() {
    on_loopback(|env, root, server| async move {
        let url = server.url();
        let ada = person(&root.join("home"), false);
        let p = root.join("p");
        mkdir(&env, &p).await;
        login(&env, &root, &ada, &url, &server.write).await;
        ok(&env, &p, &ada, &["init"]).await;
        write(&env, &p.join("README"), b"hello\n").await;
        ok(&env, &p, &ada, &["commit", "-m", "base"]).await;
        ok(&env, &p, &ada, &["remote", "add", "origin", &url]).await;
        ok(&env, &p, &ada, &["publish", "--ref", "main"]).await;
        let admin = token(&env, &server.dir, Op::Admin).await;
        let client = RemoteClient::new(&env, &url).unwrap().with_token(&admin);
        rename(&client, "mono", "team/mono").await;

        // The clone by the old name works, and says where it moved, once.
        let line = ["clone", "--materialized", &url, "v"];
        let ran = urd(&env, &root, &ada, &line).await;
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
        let new_url = format!("http://127.0.0.1:{}/team/mono", server.port);
        assert_eq!(moved_notes(&ran.err), 1, "{ran:?}");
        assert!(
            ran.err.contains("the repository moved to team/mono"),
            "{ran:?}"
        );
        assert!(
            ran.err
                .contains(&format!("urd remote set-url origin {new_url}")),
            "{ran:?}"
        );
        let v = root.join("v");
        let ran = urd(&env, &v, &ada, &["log"]).await;
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
        assert!(ran.out.contains("base"), "{ran:?}");
        assert_eq!(moved_notes(&ran.err), 1, "{ran:?}");
        // A switch to a workspace reads in that workspace, with a client of its own that
        // hears the same answers: still once.
        ok(&env, &v, &ada, &["ws", "new", "topic"]).await;
        let ran = urd(&env, &v, &ada, &["switch", "topic"]).await;
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
        assert_eq!(moved_notes(&ran.err), 1, "{ran:?}");

        // Followed, the note ends.
        let changed = ok(&env, &v, &ada, &["remote", "set-url", "origin", &new_url]).await;
        assert!(changed.contains(&new_url), "{changed}");
        let listed = ok(&env, &v, &ada, &["remote", "list"]).await;
        assert!(listed.contains(&new_url), "{listed}");
        let ran = urd(&env, &v, &ada, &["sync"]).await;
        assert_eq!(ran.exit, Exit::Ok, "{ran:?}");
        assert_eq!(moved_notes(&ran.err), 0, "{ran:?}");

        // A remote that is not there is named.
        let ran = urd(
            &env,
            &v,
            &ada,
            &["remote", "set-url", "nothing", &new_url, "--json"],
        )
        .await;
        assert_eq!(ran.exit, Exit::Error, "{ran:?}");
        assert!(ran.out.contains(r#""code":"unknown-remote""#), "{ran:?}");

        // Purged: a sync says the server holds no such repository.
        purge(&client, "team/mono").await;
        let ran = urd(&env, &v, &ada, &["sync", "--json"]).await;
        assert_eq!(ran.exit, Exit::Error, "{ran:?}");
        assert!(ran.out.contains("no-repository"), "{ran:?}");
        server.stop().await;
    });
}
