//! A land through a server: the watch of its ref hears of the move, once for the
//! transaction, before the caller has the answer; what the server answers is what landed;
//! and a land the repository refuses comes back to the caller as the same refusal.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;

use std::collections::BTreeMap;
use std::sync::Arc;

use common::{Frozen, Repo, Server, Stores, changeset, content, encoded, path, run, write};
use urd_engine::{
    Conflict, ConflictKind, Error, LandMergedFile, LandRefusal, LandRequest, NoSyntax, RefName,
    RefRules, Refusal, RepoApi, Step, WorkspaceName,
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
    let info = client
        .make_workspace(&ws(name), Some(base), None)
        .await
        .unwrap();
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
                agent: None,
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
                agent: None,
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
            Some(rebased.after.clone())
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
        assert_eq!(seen, [landed.after.clone(), rebased.after.clone()]);

        // A land sent again answers the same, and tells the watch nothing new.
        let again = client
            .land(LandRequest {
                workspace: ws("w2"),
                expected: second_version,
                onto: name("main"),
                squash: false,
                message: None,
                agent: None,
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
                agent: None,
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
                agent: None,
            })
            .await
            .unwrap_err();
        let Error::Refused(Refusal::Land(mut why)) = refused else {
            panic!("{refused:?}");
        };
        // The context crosses the wire: the changeset that touched the path, read.
        let LandRefusal::Conflicts(conflicts) = why.as_mut() else {
            panic!("{why:?}");
        };
        let context = conflicts[0].context.take().unwrap();
        let whys: Vec<_> = context.why.iter().map(|other| other.id).collect();
        assert_eq!(whys, vec![landed.after.head]);
        assert_eq!(
            *why,
            LandRefusal::Conflicts(vec![Conflict {
                path: path("a"),
                kind: ConflictKind::BothChanged,
                landed: vec![landed.after.head],
                tried: Vec::new(),
                context: None,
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
                agent: None,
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
                agent: None,
            })
            .await
            .unwrap_err();
        assert!(matches!(stale, Error::Moved { now: Some(_) }), "{stale:?}");
        server.stop().await;
    });
}

/// Makes the workspace `name` at `base` on `client` with one changeset that writes each of
/// `files`: its version.
async fn work_on(
    client: &RemoteClient,
    name: &str,
    base: ChangesetId,
    files: &[(&str, &[u8])],
    millis: i64,
) -> u64 {
    let info = client
        .make_workspace(&ws(name), Some(base), None)
        .await
        .unwrap();
    client
        .put_contents(files.iter().map(|(_, bytes)| bytes.to_vec()).collect())
        .await
        .unwrap();
    let changes = files
        .iter()
        .map(|(file, bytes)| (path(file), write(bytes)))
        .collect();
    let bytes = encoded(&changeset(&[base], changes, millis)).0;
    client
        .create_changesets(&ws(name), vec![bytes], info.version)
        .await
        .unwrap()
        .version
}

fn onto_main(name: &str, expected: u64) -> LandRequest {
    LandRequest {
        workspace: ws(name),
        expected,
        onto: RefName::new("main").unwrap(),
        squash: false,
        message: None,
        agent: None,
    }
}

#[test]
fn a_land_the_server_merged_names_the_files_and_steps_and_a_refusal_the_steps_tried() {
    run(async {
        let env = RealEnv::new();
        let repo = Repo::new(Frozen(env.clone())).await;
        let engine = Arc::new((*repo.engine).clone().with_merger(Arc::new(NoSyntax)));
        let server = Server::start(&env, vec![("mono", engine)]).await;
        let client = server.client(&env, "mono");
        let rules: &[u8] = b"CHANGES union\n";
        let (lines, log): (&[u8], &[u8]) = (b"1\n2\n3\n4\n5\n", b"a\nc\n");
        client
            .put_contents(vec![rules.to_vec(), lines.to_vec(), log.to_vec()])
            .await
            .unwrap();
        let changes = [
            (path(".urdattributes"), write(rules)),
            (path("f"), write(lines)),
            (path("CHANGES"), write(log)),
        ]
        .into_iter()
        .collect();
        let root_bytes = encoded(&changeset(&[], changes, 1)).0;
        let root = client.put_changesets(vec![root_bytes]).await.unwrap()[0];
        client
            .make_ref(&name("main"), root, RefRules::default())
            .await
            .unwrap();
        let first = work_on(
            &client,
            "w1",
            root,
            &[("f", b"1\n2\n3\n4\nfive\n"), ("CHANGES", b"a\nb1\nc\n")],
            2,
        )
        .await;
        let second = work_on(
            &client,
            "w2",
            root,
            &[("f", b"one\n2\n3\n4\n5\n"), ("CHANGES", b"a\nb2\nc\n")],
            3,
        )
        .await;
        let third = work_on(&client, "w3", root, &[("f", b"1\n2\n3\n4\nFIVE\n")], 4).await;
        let landed = client.land(onto_main("w1", first)).await.unwrap();
        assert_eq!(landed.merged, []);
        let merged = client.land(onto_main("w2", second)).await.unwrap();
        assert_eq!(
            merged.merged,
            vec![
                LandMergedFile {
                    path: path("CHANGES"),
                    step: Some(Step::Union),
                },
                LandMergedFile {
                    path: path("f"),
                    step: None,
                },
            ]
        );
        let refused = client.land(onto_main("w3", third)).await.unwrap_err();
        let Error::Refused(Refusal::Land(mut why)) = refused else {
            panic!("{refused:?}");
        };
        let LandRefusal::Conflicts(conflicts) = why.as_mut() else {
            panic!("{why:?}");
        };
        assert!(conflicts[0].context.take().is_some());
        assert_eq!(
            *why,
            LandRefusal::Conflicts(vec![Conflict {
                path: path("f"),
                kind: ConflictKind::BothChanged,
                landed: vec![merged.after.head, landed.after.head],
                tried: vec![Step::Realign, Step::Known],
                context: None,
            }])
        );
        server.stop().await;
    });
}
