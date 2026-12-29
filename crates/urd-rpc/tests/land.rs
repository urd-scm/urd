//! A land through a server: the watch of its ref hears of the move, once for the
//! transaction, before the caller has the answer; what the server answers is what landed;
//! and a land the repository refuses comes back to the caller as the same refusal.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;

use common::{Frozen, Repo, Server, Stores, changeset, content, encoded, path, run, write};
use urd_engine::{
    Conflict, ConflictKind, Error, LandRefusal, LandRequest, RefName, RefRules, Refusal, RepoApi,
    WorkspaceName,
};
use urd_env::RealEnv;
use urd_rpc::RemoteClient;
use urd_store::MemObjects;
use urd_types::id::ChangesetId;

fn name(text: &str) -> RefName {
    RefName::new(text).unwrap()
}

fn ws(text: &str) -> WorkspaceName {
    WorkspaceName::new(text).unwrap()
}

/// A changeset made known on `client`, child of `parent`, writing `file` with the content
/// numbered `n`.
async fn known(client: &RemoteClient, parent: Option<ChangesetId>, file: &str, n: u64) -> Vec<u8> {
    client.put_contents(vec![content(n)]).await.unwrap();
    let changes = BTreeMap::from([(path(file), write(&content(n)))]);
    let parents: Vec<ChangesetId> = parent.into_iter().collect();
    encoded(&changeset(&parents, changes, i64::try_from(n).unwrap())).0
}

/// Makes the workspace `name` at `base` on `client` and creates one changeset on it that
/// writes `file`: the changeset, and the workspace's version.
async fn work(
    client: &RemoteClient,
    name: &str,
    base: ChangesetId,
    file: &str,
    n: u64,
) -> (ChangesetId, u64) {
    let info = client.make_workspace(&ws(name), Some(base)).await.unwrap();
    let bytes = known(client, Some(base), file, n).await;
    let created = client
        .create_changesets(&ws(name), vec![bytes], info.version)
        .await
        .unwrap();
    (created.head, created.version)
}

#[test]
fn a_land_through_a_server_is_told_to_the_watch_of_its_ref_and_answers_what_landed() {
    run(async {
        let env = RealEnv::new();
        let repo = Repo::new(Frozen(env.clone())).await;
        let stores = Stores::new(vec![("mono", Arc::clone(&repo.engine), MemObjects::new())]);
        let server = Server::with_router(&env, urd_rpc::router(stores)).await;
        let client = server.client(&env, "mono");
        let root_bytes = known(&client, None, "a", 1).await;
        let root = client.put_changesets(vec![root_bytes]).await.unwrap()[0];
        client
            .make_ref(&name("main"), root, RefRules::default())
            .await
            .unwrap();
        let mut watch = client.watch_refs(&[name("main")]).await.unwrap();
        while !watch.next().await.unwrap().unwrap().current {}

        // One workspace lands as it is; another, made at the same base, is rebased.
        let (first, first_version) = work(&client, "w1", root, "b", 2).await;
        let (second, second_version) = work(&client, "w2", root, "c", 3).await;
        let landed = client
            .land(LandRequest {
                workspace: ws("w1"),
                expected: first_version,
                onto: name("main"),
                squash: false,
                message: None,
            })
            .await
            .unwrap();
        assert_eq!(landed.landed, [(first, first)]);
        assert_eq!(landed.after.head, first);
        let rebased = client
            .land(LandRequest {
                workspace: ws("w2"),
                expected: second_version,
                onto: name("main"),
                squash: false,
                message: None,
            })
            .await
            .unwrap();
        assert_eq!(rebased.landed.len(), 1);
        assert_eq!(rebased.landed[0].0, second);
        assert_ne!(rebased.landed[0].1, second);
        assert_eq!(rebased.before, landed.after);
        // The server's answer is the engine's own.
        assert_eq!(
            client.reference(&name("main")).await.unwrap(),
            Some(rebased.after)
        );
        assert_eq!(
            client.workspace(&ws("w2")).await.unwrap(),
            Some(rebased.workspace)
        );

        // Each move, in order, once.
        let mut seen = Vec::new();
        while seen.len() < 2 {
            let part = watch.next().await.unwrap().unwrap();
            for (moved, now) in part.refs {
                assert_eq!(moved, name("main"));
                seen.push(now.unwrap());
            }
        }
        assert_eq!(seen, [landed.after, rebased.after]);

        // A land sent again answers the same, and tells the watch nothing new.
        let again = client
            .land(LandRequest {
                workspace: ws("w2"),
                expected: second_version,
                onto: name("main"),
                squash: false,
                message: None,
            })
            .await
            .unwrap();
        assert_eq!(again, rebased);
        drop(watch);
        server.stop().await;
    });
}

#[test]
fn a_land_the_repository_refuses_comes_back_as_the_same_refusal() {
    run(async {
        let env = RealEnv::new();
        let repo = Repo::new(Frozen(env.clone())).await;
        let server = Server::start(&env, vec![("mono", Arc::clone(&repo.engine))]).await;
        let client = server.client(&env, "mono");
        let root_bytes = known(&client, None, "a", 1).await;
        let root = client.put_changesets(vec![root_bytes]).await.unwrap()[0];
        client
            .make_ref(&name("main"), root, RefRules::default())
            .await
            .unwrap();
        let (_, first_version) = work(&client, "w1", root, "a", 2).await;
        let (_, second_version) = work(&client, "w2", root, "a", 3).await;
        let landed = client
            .land(LandRequest {
                workspace: ws("w1"),
                expected: first_version,
                onto: name("main"),
                squash: false,
                message: None,
            })
            .await
            .unwrap();
        let refused = client
            .land(LandRequest {
                workspace: ws("w2"),
                expected: second_version,
                onto: name("main"),
                squash: false,
                message: None,
            })
            .await
            .unwrap_err();
        let Error::Refused(Refusal::Land(why)) = refused else {
            panic!("{refused:?}");
        };
        assert_eq!(
            *why,
            LandRefusal::Conflicts(vec![Conflict {
                path: path("a"),
                kind: ConflictKind::BothChanged,
                landed: vec![landed.after.head],
                tried: Vec::new(),
            }])
        );
        // A ref that is not there, and a version that is not the workspace's.
        let missing = client
            .land(LandRequest {
                workspace: ws("w2"),
                expected: second_version,
                onto: name("nowhere"),
                squash: false,
                message: None,
            })
            .await
            .unwrap_err();
        assert!(
            matches!(missing, Error::RefMoved { now: None }),
            "{missing:?}"
        );
        let stale = client
            .land(LandRequest {
                workspace: ws("w2"),
                expected: second_version + 1,
                onto: name("main"),
                squash: false,
                message: None,
            })
            .await
            .unwrap_err();
        assert!(matches!(stale, Error::Moved { now: Some(_) }), "{stale:?}");
        server.stop().await;
    });
}
