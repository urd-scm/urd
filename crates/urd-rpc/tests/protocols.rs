//! One server speaks Connect, in binary and in JSON, gRPC and gRPC-Web: a put, a read and a
//! question on history give the same answers in each, and the same refusal.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

mod common;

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
