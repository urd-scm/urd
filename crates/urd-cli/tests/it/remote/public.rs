//! A public repository, cloned and read by someone who never signed in: the clone follows
//! `main` with its files written, `urd log` reads its history, `urd sync` brings what lands
//! after; a commit is refused for want of a token. While the repository is private, the
//! same clone is refused, asking for a token, and makes nothing.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use urd_auth::{Op, Token};
use urd_cli::Exit;
use urd_env::{Env, Fs as _};
use urd_proto::repos::v1 as pr;
use urd_rpc::RemoteClient;

use super::common::{files, ok, on_loopback, person, urd, urd_in};
use super::server::{REPO, token};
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

/// Makes the repository public, with `client`'s token.
async fn make_public(client: &RemoteClient) {
    let request = pr::SetPublicRequest {
        name: REPO.to_owned(),
        public: true,
        ..Default::default()
    };
    client
        .call_server_with(|connection, config, options| async move {
            pr::ReposClient::new(connection, config)
                .set_public_with_options(request, options)
                .await
                .map(drop)
        })
        .await
        .unwrap();
}

#[test]
fn a_public_repository_is_cloned_and_read_with_no_sign_in() {
    on_loopback(|env, root, server| async move {
        let url = server.url();
        let publisher = person(&root.join("home"), false);
        let visitor = person(&root.join("visitor"), false);
        let (p, v) = (root.join("p"), root.join("v"));
        mkdir(&env, &root).await;
        login(&env, &root, &publisher, &url, &server.write).await;
        mkdir(&env, &p).await;
        ok(&env, &p, &publisher, &["init"]).await;
        write(&env, &p.join("README"), b"hello\n").await;
        ok(&env, &p, &publisher, &["commit", "-m", "base"]).await;
        ok(&env, &p, &publisher, &["remote", "add", "origin", &url]).await;
        ok(&env, &p, &publisher, &["publish", "--ref", "main"]).await;

        // Private: refused, asking for a token, and nothing made.
        let line = ["clone", "--materialized", &url, "v", "--json"];
        let ran = urd(&env, &root, &visitor, &line).await;
        assert_eq!(ran.exit, Exit::Error, "{ran:?}");
        assert!(ran.out.contains(r#""code":"unauthenticated""#), "{ran:?}");
        assert!(env.fs().metadata(&v).is_err(), "{ran:?}");

        let admin = token(&env, &server.dir, Op::Admin).await;
        make_public(&RemoteClient::new(&env, &url).unwrap().with_token(&admin)).await;
        ok(
            &env,
            &root,
            &visitor,
            &["clone", "--materialized", &url, "v"],
        )
        .await;
        let readme = BTreeMap::from([(PathBuf::from("README"), b"hello\n".to_vec())]);
        assert_eq!(files(&env, &v).await, readme);
        let log = ok(&env, &v, &visitor, &["log"]).await;
        assert!(log.contains("base"), "{log}");

        // What lands after comes with a sync.
        write(&env, &p.join("NEWS"), b"news\n").await;
        ok(&env, &p, &publisher, &["commit", "-m", "news"]).await;
        ok(&env, &v, &visitor, &["sync"]).await;
        assert_eq!(files(&env, &v).await.len(), 2);

        // A commit asks for a token, and leaves the change to commit.
        write(&env, &v.join("README"), b"changed\n").await;
        let ran = urd(&env, &v, &visitor, &["commit", "-m", "mine", "--json"]).await;
        assert_eq!(ran.exit, Exit::Error, "{ran:?}");
        assert!(ran.out.contains(r#""code":"unauthenticated""#), "{ran:?}");
        assert!(ran.out.contains("urd login"), "{ran:?}");
        let status = ok(&env, &v, &visitor, &["status"]).await;
        assert!(status.contains("README"), "{status}");
        server.stop().await;
    });
}
