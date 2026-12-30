//! The bounds of a repository hold through a client and a server: a call at a bound
//! succeeds, in binary and in JSON; one byte past it is refused as the engine refuses it,
//! whether the client stops it before it leaves or a client that checks nothing sends it
//! and the server reads it. Never a refusal of the framework. A call the client stops never
//! leaves it, and one at the bound always does.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;

use std::sync::Arc;

use base64::Engine as _;
use buffa::Message as _;
use common::fake::Fails;
use common::{Repo, Server, run};
use connectrpc::ErrorCode;
use connectrpc::client::{ClientConfig, Http2Connection};
use urd_engine::state::encode_tag;
use urd_engine::{
    Annotation, Error, MAX_BATCH, MAX_CALL_BYTES, MAX_ENTRIES, MAX_ITEMS, MAX_RANGE, Oid, RefName,
    Refusal, RepoApi, SourceId, SourceName, Tag, WorkspaceName,
};
use urd_env::RealEnv;
use urd_proto::v1 as pb;
use urd_proto::v1::error as pe;
use urd_rpc::Encoding;
use urd_types::id::{ChangesetId, ContentId};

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

/// What the repository behind the server of [`stopped_or_sent`] answers every call: a call
/// answered so was sent.
fn sent() -> Error {
    Error::Unknown(ChangesetId::of(b"the call was sent"))
}

/// The error of `answer`, as text.
fn error<T: std::fmt::Debug>(answer: Result<T, Error>) -> String {
    format!("{:?}", answer.unwrap_err())
}

/// A tag whose bytes, as a repository keeps them, are `len` long.
fn tag_of(len: usize) -> Tag {
    let tag = |message: usize| Tag {
        changeset: ChangesetId::of(b"a stranger"),
        annotation: Some(Annotation {
            tagger: None,
            message: "m".repeat(message),
            extra: std::collections::BTreeMap::new(),
        }),
    };
    let mut message = len;
    loop {
        let made = encode_tag(&tag(message)).len();
        if made == len {
            return tag(message);
        }
        message = message + len - made;
    }
}

#[test]
#[allow(clippy::too_many_lines, reason = "one bound after another")]
fn a_call_past_a_bound_never_leaves_the_client_and_one_at_it_does() {
    run(async {
        let env = RealEnv::new();
        let local = Repo::new(env.clone()).await;
        let server = Server::start(&env, vec![("mono", Arc::new(Fails::new(sent())))]).await;
        let remote = server.client(&env, "mono");
        let sent = format!("{:?}", sent());
        let engine = &local.engine;

        // History: as many changesets as a side takes, and the limit, in the order a
        // repository checks them.
        let ids = |n: usize| vec![ChangesetId::of(b"a stranger"); n];
        let at = MAX_RANGE;
        for (include, exclude, limit) in [
            (at + 1, 0, 1),
            (0, at + 1, 1),
            (at + 2, at + 1, 1),
            (at, at + 1, 1),
            (at + 1, at, 0),
        ] {
            let (include, exclude) = (ids(include), ids(exclude));
            let expected = engine.history(&include, &exclude, limit).await;
            let answer = remote.history(&include, &exclude, limit).await;
            assert_eq!(error(answer), error(expected), "{limit}");
        }
        for (include, exclude, limit) in [(at, at, 1), (at, 0, 0)] {
            let answer = remote.history(&ids(include), &ids(exclude), limit).await;
            assert_eq!(error(answer), sent);
        }

        // Lists of ids.
        for n in [MAX_ITEMS, MAX_ITEMS + 1] {
            let contents = vec![ContentId::of(b"a content"); n];
            let blobs = vec![Oid::from_sha1([7; 20]); n];
            let source = SourceName::new("git").unwrap();
            let sources = vec![SourceId::new(vec![7; 20]).unwrap(); n];
            let changesets = ids(n);
            let answers = [
                (
                    error(remote.has_contents(&contents).await),
                    engine.has_contents(&contents).await.map(|_| ()),
                ),
                (
                    error(remote.content_infos(&contents).await),
                    engine.content_infos(&contents).await.map(|_| ()),
                ),
                (
                    error(remote.contents_of_git_blobs(&blobs).await),
                    engine.contents_of_git_blobs(&blobs).await.map(|_| ()),
                ),
                (
                    error(remote.mapped_ids(&source, &sources).await),
                    engine.mapped_ids(&source, &sources).await.map(|_| ()),
                ),
                (
                    error(remote.changesets(&changesets).await),
                    engine.changesets(&changesets).await.map(|_| ()),
                ),
            ];
            for (i, (answer, expected)) in answers.into_iter().enumerate() {
                if n == MAX_ITEMS {
                    assert_eq!(answer, sent, "call {i}");
                } else {
                    assert_eq!(answer, error(expected), "call {i}");
                }
            }
        }

        // Items to put: as many as a call takes, and their bytes.
        for n in [MAX_ITEMS, MAX_ITEMS + 1] {
            let items = vec![Vec::new(); n];
            let answer = error(remote.put_contents(items.clone()).await);
            let lists = error(remote.put_change_lists(items.clone()).await);
            if n == MAX_ITEMS {
                assert_eq!((answer, lists), (sent.clone(), sent.clone()));
            } else {
                let expected = error(engine.put_contents(items).await);
                assert_eq!((&answer, &lists), (&expected, &expected));
            }
        }
        let past = vec![vec![0_u8; AT_BOUND + 1]];
        let expected = Error::Refused(Refusal::TooManyBytes {
            bytes: MAX_CALL_BYTES + 1,
            max: MAX_CALL_BYTES,
        });
        assert_eq!(
            error(remote.put_contents(past).await),
            format!("{expected:?}")
        );

        // Batches of changesets: none, and as many as a batch takes.
        let workspace = WorkspaceName::default_workspace();
        for n in [0, MAX_BATCH + 1] {
            let batch = vec![b"no changeset".to_vec(); n];
            let expected = error(engine.put_changesets(batch.clone()).await);
            let created = error(remote.create_changesets(&workspace, batch.clone(), 1).await);
            let put = error(remote.put_changesets(batch).await);
            assert_eq!((&created, &put), (&expected, &expected), "{n}");
        }
        let batch = vec![b"no changeset".to_vec(); MAX_BATCH];
        assert_eq!(error(remote.put_changesets(batch.clone()).await), sent);
        assert_eq!(
            error(remote.create_changesets(&workspace, batch, 1).await),
            sent
        );

        // A tag that fits in a value of a repository's state, and one byte more.
        let max = urd_meta::Limits::default().max_value_len;
        let name = RefName::new("v1").unwrap();
        assert_eq!(error(remote.make_tag(&name, tag_of(max)).await), sent);
        let expected = engine.make_tag(&name, tag_of(max + 1)).await;
        let answer = remote.make_tag(&name, tag_of(max + 1)).await;
        assert_eq!(error(answer), error(expected));

        // Entries of a map.
        let source = SourceName::new("git").unwrap();
        let entries = |n: usize| -> Vec<(SourceId, ChangesetId)> {
            (0..n)
                .map(|i| {
                    let id = SourceId::new(u32::try_from(i).unwrap().to_be_bytes().to_vec());
                    (id.unwrap(), ChangesetId::of(b"a stranger"))
                })
                .collect()
        };
        assert_eq!(
            error(remote.map_ids(&source, entries(MAX_ENTRIES)).await),
            sent
        );
        let expected = engine.map_ids(&source, entries(MAX_ENTRIES + 1)).await;
        let answer = remote.map_ids(&source, entries(MAX_ENTRIES + 1)).await;
        assert_eq!(error(answer), error(expected));
        server.stop().await;
    });
}

#[test]
fn a_batch_is_carried_up_to_twice_a_call_in_binary_and_up_to_a_call_in_json() {
    run(async {
        let env = RealEnv::new();
        let server = Server::start(&env, vec![("mono", Arc::new(Fails::new(sent())))]).await;
        let sent = format!("{:?}", sent());
        let too_many = |bytes: u64, max: u64| {
            format!("{:?}", Error::Refused(Refusal::TooManyBytes { bytes, max }))
        };
        // In binary, a batch of twice a call's bytes gets there, in a message of a little
        // more: the repository refuses it as it would in the caller's process. One byte
        // more never leaves.
        let remote = server.client(&env, "mono");
        let batch = vec![vec![1_u8; AT_BOUND], vec![2_u8; AT_BOUND]];
        assert_eq!(error(remote.put_changesets(batch).await), sent);
        let batch = vec![vec![1_u8; AT_BOUND], vec![2_u8; AT_BOUND + 1]];
        assert_eq!(
            error(remote.put_changesets(batch).await),
            too_many(2 * MAX_CALL_BYTES + 1, 2 * MAX_CALL_BYTES)
        );
        // In JSON, a byte past a call's never leaves.
        let remote = remote.with_encoding(Encoding::Json);
        let batch = vec![
            vec![1_u8; AT_BOUND / 2],
            vec![2_u8; AT_BOUND - AT_BOUND / 2 + 1],
        ];
        assert_eq!(
            error(remote.put_changesets(batch).await),
            too_many(MAX_CALL_BYTES + 1, MAX_CALL_BYTES)
        );
        server.stop().await;
    });
}

#[test]
fn the_server_reads_no_message_past_the_bound_of_a_message() {
    run(async {
        let env = RealEnv::new();
        let server = Server::start(&env, vec![("mono", Arc::new(Fails::new(sent())))]).await;
        // From a client that would send it, the repository never sees it.
        let connection = Http2Connection::lazy_plaintext(
            format!("http://127.0.0.1:{}", server.port).parse().unwrap(),
        )
        .shared(16);
        let config = ClientConfig::new(server.url("mono").parse().unwrap())
            .with_default_max_message_size(2 * urd_rpc::MAX_MESSAGE_BYTES);
        let client = pb::RepoClient::new(connection, config);
        let request = pb::PutContentsRequest {
            contents: vec![vec![3_u8; urd_rpc::MAX_MESSAGE_BYTES]],
            ..Default::default()
        };
        let refused = client.put_contents(request).await.unwrap_err();
        assert_eq!(refused.code, ErrorCode::ResourceExhausted, "{refused:?}");
        server.stop().await;
    });
}
