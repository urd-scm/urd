//! Answers through a client at their edges are the repository's own, field by field: a page
//! that ends before the last item says so; the rest of a page of history keeps what it
//! excludes; more changesets, or commits of a source, start with some digits than an answer
//! names; the changes of a changeset and the files that differ come with their kinds, their
//! copies and both their sides; and why a tree has no git id comes for every reason. Regions
//! a repository can't hold, two of one id, or a change that holds another region than its
//! own, are a wrong answer.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

mod common;

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;

use common::fake::Fails;
use common::{MemEngine, Repo, Server, changeset, content, encoded, path, run, write};
use urd_derive::{KeptDamage, KeptKey, KeptProblem, NoGitTree};
use urd_engine::{
    Error, Found, FoundMapped, Moves, RefName, RefRules, RepoApi, SourceId, SourceIdPrefix,
    SourceName, Tag, WorkspaceName,
};
use urd_env::RealEnv;
use urd_types::Hash;
use urd_types::changeset::{Changeset, FileChange, FileKind};
use urd_types::id::{ChangesetId, ContentId, IdPrefix};

/// Makes `changesets` in `repo`, in order, the head of `default` moving to each: their ids.
/// Their contents are those of [`content`] numbered 0 to 9.
async fn make(repo: &MemEngine<RealEnv>, changesets: &[Changeset]) -> Vec<ChangesetId> {
    repo.put_contents((0..10).map(content).collect())
        .await
        .unwrap();
    let workspace = WorkspaceName::default_workspace();
    let mut ids = Vec::new();
    for changeset in changesets {
        let (bytes, id) = encoded(changeset);
        let version = repo
            .workspace(&workspace)
            .await
            .unwrap()
            .map_or(0, |workspace| workspace.version);
        repo.create_changesets(&workspace, vec![bytes], version)
            .await
            .unwrap();
        ids.push(id);
    }
    ids
}

/// The change that writes the contents numbered `n` as a file of `kind`, copied from
/// `copy_from` if given.
fn write_as(n: u64, kind: FileKind, copy_from: Option<(&str, ChangesetId)>) -> FileChange {
    let bytes = content(n);
    FileChange::Change {
        content: ContentId::of(&bytes),
        size: bytes.len() as u64,
        kind,
        copy_from: copy_from.map(|(from, at)| (path(from), at)),
    }
}

/// `answer`, as text.
fn text<T: std::fmt::Debug>(answer: &T) -> String {
    format!("{answer:?}")
}

#[test]
fn pages_and_answers_at_their_edges_are_the_repository_s_own() {
    run(async {
        let env = RealEnv::new();
        let repo = Repo::new(env.clone()).await;
        let engine = &*repo.engine;
        // A line of four changesets; refs and tags at them.
        let mut line = Vec::new();
        let mut parents = Vec::new();
        for n in 0..4_u64 {
            let made = changeset(&parents, [(path("a"), write(&content(n)))].into(), 10);
            parents = vec![encoded(&made).1];
            line.push(made);
        }
        let ids = make(engine, &line).await;
        let anywhere = RefRules {
            moves: Moves::Anywhere,
        };
        for (n, name) in ["main", "next", "old"].into_iter().enumerate() {
            let name = RefName::new(name).unwrap();
            engine.make_ref(&name, ids[n], anywhere).await.unwrap();
        }
        for (n, name) in ["v1", "v2"].into_iter().enumerate() {
            let tag = Tag {
                changeset: ids[n],
                annotation: None,
            };
            engine
                .make_tag(&RefName::new(name).unwrap(), tag)
                .await
                .unwrap();
        }
        // Two hundred changesets more, of no line: more than ten of them start with one
        // digit.
        let (batch, roots): (Vec<_>, Vec<_>) = (0..200)
            .map(|n| encoded(&changeset(&[], BTreeMap::new(), 1000 + n)))
            .unzip();
        engine.put_changesets(batch).await.unwrap();
        let mut by_digit: BTreeMap<char, usize> = BTreeMap::new();
        for id in &roots {
            *by_digit
                .entry(id.to_string().chars().next().unwrap())
                .or_default() += 1;
        }
        let (digit, _) = by_digit.into_iter().max_by_key(|(_, n)| *n).unwrap();
        let prefix: IdPrefix = digit.to_string().parse().unwrap();
        // Twelve commits of a source whose ids start alike.
        let git = SourceName::new("git").unwrap();
        engine
            .declare_source(&git, Hash::from_bytes([1; 32]))
            .await
            .unwrap();
        let commits: Vec<(SourceId, ChangesetId)> = (0..12_u8)
            .map(|n| {
                let mut id = vec![0xab, n];
                id.resize(20, 7);
                (SourceId::new(id).unwrap(), roots[usize::from(n)])
            })
            .collect();
        engine.map_ids(&git, commits).await.unwrap();
        let alike: SourceIdPrefix = "ab".parse().unwrap();

        let server = Server::start(&env, vec![("mono", Arc::clone(&repo.engine))]).await;
        let remote = server.client(&env, "mono");
        for limit in 1..=3 {
            assert_eq!(
                text(&remote.refs(None, limit).await),
                text(&engine.refs(None, limit).await)
            );
            assert_eq!(
                text(&remote.tags(None, limit).await),
                text(&engine.tags(None, limit).await)
            );
        }
        assert!(engine.refs(None, 1).await.unwrap().more);
        assert!(engine.tags(None, 1).await.unwrap().more);
        // The rest of a page of history: what follows, less what it excludes.
        let local = engine.history(&[ids[3]], &[ids[0]], 1).await;
        let rest = local.as_ref().unwrap().rest.clone().unwrap();
        assert_eq!((rest.include, rest.exclude), (vec![ids[2]], vec![ids[0]]));
        assert_eq!(
            text(&remote.history(&[ids[3]], &[ids[0]], 1).await),
            text(&local)
        );
        // More matches than an answer names.
        let local = engine.find_changesets(&prefix).await;
        assert!(matches!(local, Ok(Found::Several { more: true, .. })));
        assert_eq!(text(&remote.find_changesets(&prefix).await), text(&local));
        let local = engine.find_mapped_ids(&git, &alike).await;
        assert!(matches!(local, Ok(FoundMapped::Several { more: true, .. })));
        assert_eq!(
            text(&remote.find_mapped_ids(&git, &alike).await),
            text(&local)
        );
        server.stop().await;
    });
}

#[test]
fn changes_and_files_that_differ_come_with_their_kinds_copies_and_sides() {
    run(async {
        let env = RealEnv::new();
        let repo = Repo::new(env.clone()).await;
        let engine = &*repo.engine;
        let root = changeset(
            &[],
            [
                (path("a"), write_as(0, FileKind::Regular, None)),
                (path("m"), write_as(1, FileKind::Regular, None)),
                (path("x"), write_as(2, FileKind::Executable, None)),
            ]
            .into(),
            1,
        );
        let (_, root_id) = encoded(&root);
        let child = changeset(
            &[root_id],
            [
                (path("a"), FileChange::Delete),
                (
                    path("b"),
                    write_as(0, FileKind::Executable, Some(("a", root_id))),
                ),
                (path("m"), write_as(3, FileKind::Symlink, None)),
                (path("x"), write_as(4, FileKind::Executable, None)),
            ]
            .into(),
            2,
        );
        let ids = make(engine, &[root, child]).await;
        let server = Server::start(&env, vec![("mono", Arc::clone(&repo.engine))]).await;
        let remote = server.client(&env, "mono");
        for limit in [1, 10] {
            assert_eq!(
                text(&remote.file_changes(ids[1], None, limit).await),
                text(&engine.file_changes(ids[1], None, limit).await)
            );
            assert_eq!(
                text(
                    &remote
                        .changed_files(Some(ids[0]), Some(ids[1]), None, limit)
                        .await
                ),
                text(
                    &engine
                        .changed_files(Some(ids[0]), Some(ids[1]), None, limit)
                        .await
                )
            );
        }
        let changed = engine
            .changed_files(Some(ids[0]), Some(ids[1]), None, 10)
            .await
            .unwrap();
        assert_eq!(changed.files.len(), 4, "{changed:?}");
        server.stop().await;
    });
}

#[test]
fn every_reason_a_tree_has_no_git_id_comes_back_as_itself() {
    let damaged = |key, problem| NoGitTree::Damaged {
        changeset: ChangesetId::of(b"damaged"),
        damage: KeptDamage { key, problem },
    };
    let reasons = [
        NoGitTree::NoBlobId {
            path: path("d/f"),
            content: ContentId::of(b"refused"),
        },
        NoGitTree::Collision {
            path: b"d/e".to_vec(),
        },
        NoGitTree::Clash {
            outside: b"d/kept".to_vec(),
            path: path("d/kept/f"),
        },
        damaged(KeptKey::Outside, KeptProblem::Layout),
        damaged(KeptKey::Modes, KeptProblem::Item(1)),
        damaged(KeptKey::Modes, KeptProblem::Order(2)),
        damaged(KeptKey::Outside, KeptProblem::NotKept(3)),
        damaged(KeptKey::Modes, KeptProblem::Nested(4)),
    ];
    run(async {
        let env = RealEnv::new();
        let repos: Vec<(String, Arc<Fails>)> = reasons
            .iter()
            .enumerate()
            .map(|(i, why)| {
                let repo =
                    Fails::new(Error::Unknown(ChangesetId::of(b"x"))).with_no_git_tree(why.clone());
                (format!("r{i}"), Arc::new(repo))
            })
            .collect();
        let server = Server::start(
            &env,
            repos
                .iter()
                .map(|(name, repo)| (name.as_str(), Arc::clone(repo)))
                .collect(),
        )
        .await;
        for (i, why) in reasons.iter().enumerate() {
            let answer = server
                .client(&env, &format!("r{i}"))
                .git_tree(ChangesetId::of(b"at"))
                .await;
            assert_eq!(answer.unwrap(), Err(why.clone()));
        }
        server.stop().await;
    });
}

/// A server of regions that answers as it is told: its list, and its log, whatever is asked.
struct ToldRegions {
    list: urd_proto::regions::v1::ListResponse,
    log: urd_proto::regions::v1::LogResponse,
}

#[allow(
    refining_impl_trait,
    reason = "each answer is of the call's own message"
)]
impl urd_proto::regions::v1::Regions for ToldRegions {
    fn list(
        &self,
        _: connectrpc::RequestContext,
        _: connectrpc::ServiceRequest<'_, urd_proto::regions::v1::ListRequest>,
    ) -> impl Future<Output = connectrpc::ServiceResult<urd_proto::regions::v1::ListResponse>> + Send
    {
        std::future::ready(connectrpc::Response::ok(self.list.clone()))
    }

    fn show(
        &self,
        _: connectrpc::RequestContext,
        _: connectrpc::ServiceRequest<'_, urd_proto::regions::v1::ShowRequest>,
    ) -> impl Future<Output = connectrpc::ServiceResult<urd_proto::regions::v1::ShowResponse>> + Send
    {
        std::future::ready(Err(connectrpc::ConnectError::unimplemented("not told")))
    }

    fn set(
        &self,
        _: connectrpc::RequestContext,
        _: connectrpc::ServiceRequest<'_, urd_proto::regions::v1::SetRequest>,
    ) -> impl Future<Output = connectrpc::ServiceResult<urd_proto::regions::v1::SetResponse>> + Send
    {
        std::future::ready(Err(connectrpc::ConnectError::unimplemented("not told")))
    }

    fn remove(
        &self,
        _: connectrpc::RequestContext,
        _: connectrpc::ServiceRequest<'_, urd_proto::regions::v1::RemoveRequest>,
    ) -> impl Future<Output = connectrpc::ServiceResult<urd_proto::regions::v1::RemoveResponse>> + Send
    {
        std::future::ready(Err(connectrpc::ConnectError::unimplemented("not told")))
    }

    fn log(
        &self,
        _: connectrpc::RequestContext,
        _: connectrpc::ServiceRequest<'_, urd_proto::regions::v1::LogRequest>,
    ) -> impl Future<Output = connectrpc::ServiceResult<urd_proto::regions::v1::LogResponse>> + Send
    {
        std::future::ready(connectrpc::Response::ok(self.log.clone()))
    }
}

#[test]
fn regions_no_repository_holds_and_a_change_of_another_region_are_wrong_answers() {
    use urd_proto::regions::v1 as pr;

    let region = |id: &str, folder: &str| pr::Region {
        id: id.to_owned(),
        folder: folder.to_owned(),
        state: buffa::EnumValue::Known(pr::RegionState::REGION_STATE_ACTIVE),
        ..Default::default()
    };
    let change = |id: &str, before: Option<pr::Region>, after: Option<pr::Region>| pr::Change {
        sequence: 1,
        millis: 1,
        id: id.to_owned(),
        before: before.map_or_else(buffa::MessageField::none, buffa::MessageField::some),
        after: after.map_or_else(buffa::MessageField::none, buffa::MessageField::some),
        ..Default::default()
    };
    let malformed = |answer: Result<String, Error>| match answer {
        Err(Error::Transport(transport)) => {
            assert_eq!(
                transport.kind,
                urd_engine::TransportKind::Malformed,
                "{transport:?}"
            );
        }
        other => panic!("a wrong answer taken: {other:?}"),
    };
    run(async {
        let env = RealEnv::new();
        let told = |list: Vec<pr::Region>, log: Vec<pr::Change>| ToldRegions {
            list: pr::ListResponse {
                regions: list,
                ..Default::default()
            },
            log: pr::LogResponse {
                changes: log,
                ..Default::default()
            },
        };
        let cases = [
            // What a repository holds: taken.
            (
                told(
                    vec![region("hr", "people"), region("ops", "deploy")],
                    vec![change("hr", None, Some(region("hr", "people")))],
                ),
                true,
            ),
            // Two regions of one id, over two folders.
            (
                told(
                    vec![region("hr", "people"), region("hr", "deploy")],
                    Vec::new(),
                ),
                false,
            ),
            // Two regions over one folder.
            (
                told(
                    vec![region("hr", "people"), region("ops", "people")],
                    Vec::new(),
                ),
                false,
            ),
        ];
        for (n, (regions, taken)) in cases.into_iter().enumerate() {
            let router = axum::Router::new().nest_service(
                "/mono",
                connectrpc::ConnectRpcService::new(pr::RegionsServer::new(regions)),
            );
            let server = Server::with_router(&env, router).await;
            let client = server.client(&env, "mono");
            let answer = client
                .region_access()
                .await
                .map(|access| format!("{access:?}"));
            if taken {
                assert!(answer.is_ok(), "{n}: {answer:?}");
            } else {
                malformed(answer);
            }
            server.stop().await;
        }
        // A change that holds a region of another id, before or after it, or holds none.
        let changes = [
            change("hr", Some(region("ops", "deploy")), None),
            change("hr", None, Some(region("ops", "deploy"))),
            change(
                "hr",
                Some(region("hr", "people")),
                Some(region("ops", "deploy")),
            ),
            change("hr", None, None),
        ];
        for wrong in changes {
            let router = axum::Router::new().nest_service(
                "/mono",
                connectrpc::ConnectRpcService::new(pr::RegionsServer::new(told(
                    Vec::new(),
                    vec![wrong.clone()],
                ))),
            );
            let server = Server::with_router(&env, router).await;
            let client = server.client(&env, "mono");
            let answer = client
                .region_log(None, None, 10)
                .await
                .map(|page| format!("{page:?}"));
            malformed(answer);
            server.stop().await;
        }
    });
}
