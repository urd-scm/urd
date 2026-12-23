//! Fetches through the daemon: each object read upstream once, however many ask for it at
//! once, and never again once the daemon holds it.

use std::collections::BTreeSet;

use urd_auth::Op;
use urd_rpc::Trees;
use urd_store::MemObjects;

use crate::common::{Daemon, Guarded, counted, holds_all, mono, options};
use crate::rpc::trees::{Shape, random_tree};
use crate::rpc::{Scratch, run};

#[test]
fn fifty_clients_fetching_one_tree_at_once_have_each_object_read_upstream_once() {
    run(async {
        let scratch = Scratch::new();
        let made = random_tree(
            11,
            Shape {
                depth: 3,
                width: 10,
                file: 4_000,
            },
        );
        let guarded = Guarded::start(&made).await;
        let token = guarded.token(mono(), Op::Read);
        let daemon = Daemon::start(&guarded.env, &scratch.dir.join("node"), options()).await;
        let url = guarded.url("mono");
        // All at once, each a client of its own, over a connection of its own.
        let fetches = (0..50).map(|_| {
            let objects = daemon.client(&url).with_token(&token).objects();
            let root = made.root;
            async move {
                let into = MemObjects::new();
                objects.fetch(root, &into, Trees::Auto).await.unwrap();
                into
            }
        });
        for fetched in futures_util::future::join_all(fetches).await {
            holds_all(&fetched, &made).await;
        }
        let read = counted(guarded.store.take());
        let twice: Vec<_> = read.iter().filter(|(_, times)| **times > 1).collect();
        assert!(twice.is_empty(), "read upstream more than once: {twice:?}");
        assert_eq!(
            read.keys().copied().collect::<BTreeSet<_>>(),
            made.objects.keys().copied().collect::<BTreeSet<_>>()
        );
        daemon.stop().await;
        guarded.server.stop().await;
    });
}

#[test]
fn a_tree_the_daemon_holds_is_fetched_again_without_reading_upstream() {
    run(async {
        let scratch = Scratch::new();
        let made = random_tree(12, Shape::default());
        let guarded = Guarded::start(&made).await;
        let token = guarded.token(mono(), Op::Read);
        let dir = scratch.dir.join("node");
        let daemon = Daemon::start(&guarded.env, &dir, options()).await;
        let url = guarded.url("mono");
        for trees in [Trees::Expand, Trees::Levels, Trees::Auto] {
            let into = MemObjects::new();
            let objects = daemon.client(&url).with_token(&token).objects();
            objects.fetch(made.root, &into, trees).await.unwrap();
            holds_all(&into, &made).await;
        }
        let first = guarded.store.take();
        assert_eq!(first.len(), made.objects.len(), "the first fetch reads all");
        // Kept across a restart of the daemon: the cache is on disk.
        daemon.stop().await;
        let daemon = Daemon::start(&guarded.env, &dir, options()).await;
        for trees in [Trees::Expand, Trees::Levels] {
            let into = MemObjects::new();
            let objects = daemon.client(&url).with_token(&token).objects();
            objects.fetch(made.root, &into, trees).await.unwrap();
            holds_all(&into, &made).await;
        }
        assert_eq!(guarded.store.take(), [], "nothing read upstream again");
        daemon.stop().await;
        guarded.server.stop().await;
    });
}

#[test]
fn objects_the_server_lacks_are_named_missing_through_the_daemon() {
    run(async {
        let scratch = Scratch::new();
        let made = random_tree(13, Shape::default());
        let guarded = Guarded::start(&made).await;
        let token = guarded.token(mono(), Op::Read);
        let daemon = Daemon::start(&guarded.env, &scratch.dir.join("node"), options()).await;
        let objects = daemon
            .client(&guarded.url("mono"))
            .with_token(&token)
            .objects();
        let held = *made.contents.keys().next().unwrap();
        let lacking = urd_types::object::ObjectType::Content.hash(b"held by nobody");
        for _ in 0..2 {
            let mut answer = objects.get(&[held, lacking]).await.unwrap();
            let (mut given, mut missing) = (Vec::new(), Vec::new());
            while let Some(part) = answer.next().await.unwrap() {
                given.extend(part.objects.into_iter().map(|object| object.id));
                missing.extend(part.missing);
            }
            assert_eq!((given, missing), (vec![held], vec![lacking]));
        }
        daemon.stop().await;
        guarded.server.stop().await;
    });
}
