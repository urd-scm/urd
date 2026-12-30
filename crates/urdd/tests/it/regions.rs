//! The regions of a served repository: set, removed and logged by an admin token alone,
//! kept across a restart; the contents of a region read and written by its people alone,
//! whatever the token allows; and a region's store that a removal left without its record
//! dropped when the server opens the repository.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;

use std::time::Duration;

use common::{Running, changeset, commit, default_workspace, encoded, folder_with, run};
use urd_auth::{Op, Repos};
use urd_engine::{ChangesetRefusal, Error, Refusal, Region, RepoApi, Transport, TransportKind};
use urd_env::RealEnv;
use urd_local::{Local, Options as LocalOptions};
use urd_rpc::RemoteClient;
use urd_store::{Namespace, ObjectBackend, RegionId};
use urd_types::id::ContentId;
use urd_types::object::ObjectType;
use urd_types::path::RepoPath;
use urdd::{Config, folder, tokens};

fn id(text: &str) -> RegionId {
    RegionId::new(text).unwrap()
}

fn hr() -> Namespace {
    Namespace::Region(id("hr"))
}

/// The region of the tests: `people`, read by ada, written by grace.
fn people() -> Region {
    Region::new(id("hr"), RepoPath::new("people").unwrap())
        .reading(["ada"])
        .writing(["grace"])
}

/// A client of `mono` on `server`, with a token of the data folder `dir` for `user` that
/// allows `op`.
async fn client(server: &Running, dir: &std::path::Path, user: &str, op: Op) -> RemoteClient {
    let token = tokens::mint(
        &RealEnv::new(),
        dir,
        user,
        &Repos::One("mono".to_owned()),
        op,
        Duration::from_hours(1),
    )
    .await
    .unwrap();
    server.bare_client("mono").with_token(&token)
}

/// The kind of the failure of a call that failed on its way.
fn kind<T: std::fmt::Debug>(result: Result<T, Error>) -> TransportKind {
    match result {
        Err(Error::Transport(Transport { kind, .. })) => kind,
        other => panic!("not a failure on the way: {other:?}"),
    }
}

/// The refusal of a call.
fn refused<T: std::fmt::Debug>(result: Result<T, Error>) -> Refusal {
    match result {
        Err(Error::Refused(refusal)) => refusal,
        other => panic!("not a refusal: {other:?}"),
    }
}

#[test]
fn the_regions_are_kept_across_a_restart_and_checked_for_each_caller() {
    run(async {
        let (_scratch, dir) = folder_with(&Config::default(), &["mono"]).await;
        let server = Running::start(&dir).await;
        let root = client(&server, &dir, "root", Op::Admin).await;
        let grace = client(&server, &dir, "grace", Op::Write).await;
        let bob = client(&server, &dir, "bob", Op::Write).await;
        let ada = client(&server, &dir, "ada", Op::Read).await;

        // A write token manages no region; an admin token does.
        assert_eq!(
            kind(grace.set_region(&people()).await),
            TransportKind::Denied
        );
        root.set_region(&people()).await.unwrap();

        // Its writer writes it; anyone else, even with a token that writes, does not.
        let secret = b"wages\n".to_vec();
        grace
            .put_contents_in(&hr(), vec![secret.clone()])
            .await
            .unwrap();
        let (bytes, head) = encoded(&changeset(&[], "people/pay.csv", &secret, 1_000));
        let version = grace
            .workspace(&default_workspace())
            .await
            .unwrap()
            .map_or(0, |workspace| workspace.version);
        assert_eq!(
            refused(bob.put_contents_in(&hr(), vec![secret.clone()]).await),
            Refusal::NotWriter { region: id("hr") }
        );
        match refused(
            bob.create_changesets(&default_workspace(), vec![bytes.clone()], version)
                .await,
        ) {
            Refusal::Changeset { why, .. } => assert!(
                matches!(*why, ChangesetRefusal::NotWriter { .. }),
                "{why:?}"
            ),
            other => panic!("{other:?}"),
        }
        let created = grace
            .create_changesets(&default_workspace(), vec![bytes], version)
            .await
            .unwrap();
        assert_eq!(created.head, head);

        // Its readers read it, its writer among them; anyone else, an admin too, does not.
        let id_of = ContentId::of(&secret);
        for reader in [&ada, &grace] {
            assert_eq!(
                reader.read_content_in(&hr(), id_of).await.unwrap(),
                Some(secret.clone())
            );
        }
        for other in [&bob, &root] {
            assert_eq!(
                refused(other.read_content_in(&hr(), id_of).await),
                Refusal::NotReader { region: id("hr") }
            );
        }
        assert_eq!(bob.read_content(id_of).await.unwrap(), None);

        // Across a restart: the record, its log, and the checks.
        server.stop().await;
        let server = Running::start(&dir).await;
        let root = client(&server, &dir, "root", Op::Admin).await;
        let ada = client(&server, &dir, "ada", Op::Read).await;
        let bob = client(&server, &dir, "bob", Op::Read).await;
        assert_eq!(
            bob.region(&id("hr")).await.unwrap(),
            Some(people().normalized())
        );
        let log = root.region_log(None, None, 10).await.unwrap();
        assert_eq!(log.changes.len(), 1);
        assert_eq!(log.changes[0].by.as_deref(), Some("root"));
        assert_eq!(
            ada.read_content_in(&hr(), id_of).await.unwrap(),
            Some(secret.clone())
        );
        assert!(matches!(
            refused(bob.read_content_in(&hr(), id_of).await),
            Refusal::NotReader { .. }
        ));

        // Removed, the region's contents are public: every reader reads them.
        assert_eq!(
            kind(
                client(&server, &dir, "grace", Op::Write)
                    .await
                    .remove_region(&id("hr"))
                    .await
            ),
            TransportKind::Denied
        );
        root.remove_region(&id("hr")).await.unwrap();
        assert_eq!(bob.read_content(id_of).await.unwrap(), Some(secret));
        let log = root.region_log(Some(&id("hr")), None, 10).await.unwrap();
        assert_eq!(log.changes.len(), 2);
        assert!(log.changes[1].after.is_none());
        server.stop().await;
    });
}

#[test]
fn a_store_of_a_region_without_a_record_is_dropped_when_the_server_opens_the_repository() {
    run(async {
        let (_scratch, dir) = folder_with(&Config::default(), &["mono"]).await;
        let store = urdd::RepoName::new("mono")
            .unwrap()
            .dir_in(&dir.join(folder::REPOS_DIR))
            .join(folder::STORE_DIR);
        let env = RealEnv::new();
        // A namespace the repository has no region of: what a removal that stopped after its
        // record, with nothing in the log of it, leaves.
        let stray = b"left behind\n".to_vec();
        let local = Local::open(env.clone(), &store, LocalOptions::default())
            .await
            .unwrap();
        local
            .put_in(
                &Namespace::Region(id("stray")),
                ObjectType::Content,
                ContentId::of(&stray).hash(),
                stray,
            )
            .await
            .unwrap();
        assert_eq!(local.regions_held().await.unwrap(), [id("stray")]);
        local.close().await.unwrap();

        let server = Running::start(&dir).await;
        assert!(server.client("mono").regions().await.unwrap().is_empty());
        server.stop().await;
        let local = Local::open(env, &store, LocalOptions::default())
            .await
            .unwrap();
        assert_eq!(local.regions_held().await.unwrap(), []);
        local.close().await.unwrap();
    });
}

/// Asks `client` for the region `hr` until it is active, for a few seconds at most: the
/// server copies the history of its folder in the background.
async fn active(client: &RemoteClient) -> Region {
    for _ in 0..500 {
        let region = client.region(&id("hr")).await.unwrap().unwrap();
        if !region.state.is_copying() {
            return region;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the region is still copying");
}

#[test]
fn a_region_over_a_folder_with_history_is_copied_by_the_server_in_the_background() {
    run(async {
        let (_scratch, dir) = folder_with(&Config::default(), &["mono"]).await;
        let server = Running::start(&dir).await;
        let root = client(&server, &dir, "root", Op::Admin).await;
        let ada = client(&server, &dir, "ada", Op::Read).await;
        let bob = client(&server, &dir, "bob", Op::Read).await;
        let old = b"old wages\n".to_vec();
        let (head, version) = commit(&root, None, 1, "people/pay.csv", &old, 1_000).await;
        commit(
            &root,
            Some(head),
            version,
            "people/pay.csv",
            b"new\n",
            2_000,
        )
        .await;

        assert!(root.set_region(&people()).await.unwrap().state.is_copying());
        assert_eq!(active(&bob).await, people().normalized());
        assert_eq!(
            ada.read_content_in(&hr(), ContentId::of(&old))
                .await
                .unwrap(),
            Some(old.clone())
        );
        assert_eq!(bob.read_content(ContentId::of(&old)).await.unwrap(), None);
        server.stop().await;
    });
}

#[test]
fn a_copy_a_stop_cut_goes_on_when_the_server_opens_the_repository_again() {
    run(async {
        let (_scratch, dir) = folder_with(&Config::default(), &["mono"]).await;
        let store = urdd::RepoName::new("mono")
            .unwrap()
            .dir_in(&dir.join(folder::REPOS_DIR))
            .join(folder::STORE_DIR);
        let env = RealEnv::new();
        // A region set over a folder with history, and its copy not run: what a stop leaves
        // when it cuts the copy.
        let old = b"old wages\n".to_vec();
        let local = Local::open(env.clone(), &store, LocalOptions::default())
            .await
            .unwrap();
        let engine = urd_engine::Engine::open(env.clone(), local.clone(), local.meta().clone())
            .await
            .unwrap();
        commit(&engine, None, 1, "people/pay.csv", &old, 1_000).await;
        assert!(
            engine
                .set_region(&people())
                .await
                .unwrap()
                .state
                .is_copying()
        );
        drop(engine);
        local.close().await.unwrap();

        let server = Running::start(&dir).await;
        let bob = client(&server, &dir, "bob", Op::Read).await;
        assert_eq!(active(&bob).await, people().normalized());
        assert_eq!(bob.read_content(ContentId::of(&old)).await.unwrap(), None);
        let ada = client(&server, &dir, "ada", Op::Read).await;
        assert_eq!(
            ada.read_content_in(&hr(), ContentId::of(&old))
                .await
                .unwrap(),
            Some(old)
        );
        server.stop().await;
    });
}
