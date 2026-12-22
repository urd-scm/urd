//! The bounds of a repository hold through a client and a server: a call at a bound
//! succeeds, in binary and in JSON; one byte past it is refused as the engine refuses it,
//! whether the client stops it before it leaves or a client that checks nothing sends it
//! and the server reads it. Never a refusal of the framework.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

mod common;

use std::sync::Arc;

use base64::Engine as _;
use buffa::Message as _;
use common::{Repo, Server, run};
use connectrpc::ErrorCode;
use connectrpc::client::{ClientConfig, Http2Connection};
use urd_engine::{Annotation, MAX_CALL_BYTES, RefName, RepoApi, Tag, WorkspaceName};
use urd_env::RealEnv;
use urd_proto::v1 as pb;
use urd_proto::v1::error as pe;
use urd_rpc::Encoding;
use urd_types::id::ChangesetId;

/// The bytes of a call at the bound.
#[allow(clippy::cast_possible_truncation, reason = "64 MiB fits in a usize")]
const AT_BOUND: usize = MAX_CALL_BYTES as usize;

#[test]
fn contents_at_the_bound_are_put_and_one_byte_past_is_refused_as_the_engine_refuses_it() {
    run(async {
        let env = RealEnv::new();
        let local = Repo::new(env.clone()).await;
        let behind = Repo::new(env.clone()).await;
        let server = Server::start(&env, vec![("mono", Arc::clone(&behind.engine))]).await;
        let remote = server.client(&env, "mono");

        let at_bound = vec![vec![7_u8; AT_BOUND]];
        let expected = local.engine.put_contents(at_bound.clone()).await;
        assert!(expected.is_ok(), "{expected:?}");
        let answer = remote.put_contents(at_bound).await;
        assert_eq!(format!("{answer:?}"), format!("{expected:?}"));

        // Split in two, the same bytes: the bound is of the call, not of a content.
        let split = vec![
            vec![8_u8; AT_BOUND / 2],
            vec![9_u8; AT_BOUND - AT_BOUND / 2 + 1],
        ];
        let expected = local.engine.put_contents(split.clone()).await;
        assert!(expected.is_err(), "{expected:?}");
        let answer = remote.put_contents(split).await;
        assert_eq!(format!("{answer:?}"), format!("{expected:?}"));

        let nodes = vec![vec![0_u8; AT_BOUND + 1]];
        let expected = local.engine.put_change_lists(nodes.clone()).await;
        let answer = remote.put_change_lists(nodes).await;
        assert_eq!(format!("{answer:?}"), format!("{expected:?}"));
        server.stop().await;
    });
}

#[test]
fn a_call_at_the_bound_gets_there_in_json() {
    run(async {
        let env = RealEnv::new();
        let local = Repo::new(env.clone()).await;
        let behind = Repo::new(env.clone()).await;
        let server = Server::start(&env, vec![("mono", Arc::clone(&behind.engine))]).await;
        let remote = server.client(&env, "mono").with_encoding(Encoding::Json);
        let at_bound = vec![vec![3_u8; AT_BOUND]];
        let expected = local.engine.put_contents(at_bound.clone()).await;
        let answer = remote.put_contents(at_bound).await;
        assert!(answer.is_ok(), "{answer:?}");
        assert_eq!(format!("{answer:?}"), format!("{expected:?}"));
        server.stop().await;
    });
}

#[test]
fn the_server_refuses_a_call_past_the_bound_as_the_engine_does() {
    run(async {
        let env = RealEnv::new();
        let behind = Repo::new(env.clone()).await;
        let server = Server::start(&env, vec![("mono", Arc::clone(&behind.engine))]).await;
        // A client of the generated code alone, which checks nothing before it sends.
        let connection = Http2Connection::lazy_plaintext(
            format!("http://127.0.0.1:{}", server.port).parse().unwrap(),
        )
        .shared(16);
        let config = ClientConfig::new(server.url("mono").parse().unwrap())
            .with_default_max_message_size(urd_rpc::MAX_MESSAGE_BYTES);
        let client = pb::RepoClient::new(connection, config);
        let request = pb::PutContentsRequest {
            contents: vec![
                vec![1_u8; AT_BOUND / 2],
                vec![2_u8; AT_BOUND - AT_BOUND / 2 + 1],
            ],
            ..Default::default()
        };
        let error = client.put_contents(request).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidArgument, "{error:?}");
        let detail = error
            .details
            .iter()
            .find(|detail| detail.type_url.ends_with(urd_proto::ERROR_DETAIL))
            .expect("the repository's error");
        let bytes = base64::engine::general_purpose::STANDARD_NO_PAD
            .decode(detail.value.as_deref().unwrap().trim_end_matches('='))
            .unwrap();
        let repo_error = pe::RepoError::decode_from_slice(&bytes).unwrap();
        let Some(pe::repo_error::Error::Refused(refusal)) = repo_error.error else {
            panic!("{repo_error:?}");
        };
        let Some(pe::refusal::Refusal::TooManyBytes(too)) = refusal.refusal else {
            panic!("{refusal:?}");
        };
        assert_eq!((too.bytes, too.max), (MAX_CALL_BYTES + 1, MAX_CALL_BYTES));
        server.stop().await;
    });
}

#[test]
fn a_changeset_past_the_largest_object_reaches_the_engine_that_refuses_it() {
    run(async {
        let env = RealEnv::new();
        let local = Repo::new(env.clone()).await;
        let behind = Repo::new(env.clone()).await;
        let server = Server::start(&env, vec![("mono", Arc::clone(&behind.engine))]).await;
        let remote = server.client(&env, "mono");
        let batch = vec![vec![0_u8; AT_BOUND + 1]];
        let workspace = WorkspaceName::default_workspace();
        let expected = local
            .engine
            .create_changesets(&workspace, batch.clone(), 1)
            .await;
        assert!(expected.is_err(), "{expected:?}");
        let answer = remote.create_changesets(&workspace, batch, 1).await;
        assert_eq!(format!("{answer:?}"), format!("{expected:?}"));
        server.stop().await;
    });
}

#[test]
fn a_tag_too_large_is_refused_as_the_engine_refuses_it() {
    run(async {
        let env = RealEnv::new();
        let local = Repo::new(env.clone()).await;
        let behind = Repo::new(env.clone()).await;
        let server = Server::start(&env, vec![("mono", Arc::clone(&behind.engine))]).await;
        let remote = server.client(&env, "mono");
        let max = urd_meta::Limits::default().max_value_len;
        for len in [max - 200, max, max + 1, 3 * max] {
            let tag = Tag {
                changeset: ChangesetId::of(b"a stranger"),
                annotation: Some(Annotation {
                    tagger: None,
                    message: "m".repeat(len),
                    extra: std::collections::BTreeMap::new(),
                }),
            };
            let name = RefName::new("v1").unwrap();
            let expected = local.engine.make_tag(&name, tag.clone()).await;
            let answer = remote.make_tag(&name, tag).await;
            assert_eq!(format!("{answer:?}"), format!("{expected:?}"), "{len}");
        }
        server.stop().await;
    });
}
