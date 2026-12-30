//! One server speaks Connect, in binary and in JSON, gRPC and gRPC-Web: a put, a read and a
//! question on history give the same answers in each, and the same refusal. A client names
//! its repository by a URL over HTTP or HTTPS, or says why the URL names none, and turns to
//! another repository of the same server.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;

use std::sync::Arc;

use common::{Repo, Server, changeset, content, encoded, path, run, write};
use urd_engine::{RepoApi, WorkspaceName};
use urd_env::RealEnv;
use urd_rpc::{Encoding, Protocol, RemoteClient};
use urd_types::id::ContentId;

/// The answers of a put, a read, a creation, a question on history and a refused call,
/// as text.
async fn answers(repo: &impl RepoApi) -> Vec<String> {
    let workspace = WorkspaceName::default_workspace();
    let root = changeset(&[], [(path("a/b"), write(&content(1)))].into(), 5);
    let (bytes, id) = encoded(&root);
    let version = repo.workspace(&workspace).await.unwrap().unwrap().version;
    vec![
        format!(
            "{:?}",
            repo.put_contents(vec![content(1), content(2)]).await
        ),
        format!("{:?}", repo.read_content(ContentId::of(&content(2))).await),
        format!(
            "{:?}",
            repo.create_changesets(&workspace, vec![bytes], version)
                .await
        ),
        format!("{:?}", repo.history(&[id], &[], 10).await),
        format!("{:?}", repo.list_dir(id, Some(&path("a")), None, 10).await),
        format!("{:?}", repo.history(&[id], &[], 0).await),
    ]
}

#[test]
fn every_protocol_and_encoding_gives_the_same_answers() {
    run(async {
        let env = RealEnv::new();
        let local = Repo::new(env.clone()).await;
        let expected = answers(&*local.engine).await;
        for protocol in [Protocol::Connect, Protocol::Grpc, Protocol::GrpcWeb] {
            for encoding in [Encoding::Binary, Encoding::Json] {
                let behind = Repo::new(env.clone()).await;
                let server = Server::start(&env, vec![("mono", Arc::clone(&behind.engine))]).await;
                let remote: RemoteClient = server
                    .client(&env, "mono")
                    .with_protocol(protocol)
                    .with_encoding(encoding);
                let answers = answers(&remote).await;
                assert_eq!(answers, expected, "{protocol:?} {encoding:?}");
                server.stop().await;
            }
        }
    });
}

#[test]
fn a_url_names_a_repository_over_http_or_https_or_says_why_not() {
    run(async {
        let env = RealEnv::new();
        for url in ["http://example.com/mono", "https://example.com/mono"] {
            assert!(RemoteClient::new(&env, url).is_ok(), "{url}");
        }
        let error = RemoteClient::new(&env, "ftp://example.com/mono").unwrap_err();
        assert_eq!(
            error.to_string(),
            "\"ftp://example.com/mono\" can't name a repository: only http and https URLs \
             are served"
        );
    });
}

#[test]
fn a_client_turned_to_another_repository_calls_it_in_its_protocol() {
    run(async {
        let env = RealEnv::new();
        let mono = Repo::new(env.clone()).await;
        let web = Repo::new(env.clone()).await;
        web.engine.put_contents(vec![content(1)]).await.unwrap();
        let server = Server::start(
            &env,
            vec![
                ("mono", Arc::clone(&mono.engine)),
                ("web", Arc::clone(&web.engine)),
            ],
        )
        .await;
        let id = ContentId::of(&content(1));
        let client = server.client(&env, "mono");
        assert_eq!(client.has_contents(&[id]).await.unwrap(), [false]);
        for protocol in [Protocol::Connect, Protocol::Grpc, Protocol::GrpcWeb] {
            let turned = client.clone().with_protocol(protocol).at("web").unwrap();
            assert_eq!(turned.has_contents(&[id]).await.unwrap(), [true]);
        }
        server.stop().await;
    });
}
