//! The watch of refs: the heads of the refs asked for, as they are, then every move the
//! server makes, each once and in order; a beat while nothing moves; a watcher too slow to
//! keep up is ended with `resource_exhausted`, never left behind in silence; a server
//! without a feed answers that it serves no watch.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use common::{Repo, Server, Stores, changeset, content, encoded, path, run, write};
use urd_engine::{Error, Moves, Ref, RefName, RefRules, RepoApi, Transport, TransportKind};
use urd_env::RealEnv;
use urd_rpc::{MOVES_BEHIND, RefFeed, RefPart, RefWatch, RemoteClient};
use urd_store::MemObjects;
use urd_types::id::ChangesetId;

fn name(text: &str) -> RefName {
    RefName::new(text).unwrap()
}

const FORWARD: RefRules = RefRules {
    moves: Moves::Forward,
    tested: None,
    approvals: None,
    strict: false,
    squash: false,
};

/// A repository `mono` served with the feed of its refs.
struct Watched {
    server: Server,
    feed: RefFeed,
    client: RemoteClient,
}

impl Watched {
    async fn start() -> Self {
        let env = RealEnv::new();
        let repo = Repo::new(env.clone()).await;
        let stores = Stores::new(vec![("mono", Arc::clone(&repo.engine), MemObjects::new())]);
        let feed = stores.feed("mono");
        let server = Server::with_router(&env, urd_rpc::router(stores)).await;
        let client = server.client(&env, "mono");
        Self {
            server,
            feed,
            client,
        }
    }

    /// A changeset made known to the repository, child of `parent`, writing the file
    /// numbered `n`.
    async fn known(&self, parent: Option<ChangesetId>, n: u64) -> ChangesetId {
        self.client.put_contents(vec![content(n)]).await.unwrap();
        let changes = BTreeMap::from([(path(&format!("f{n}")), write(&content(n)))]);
        let parents: Vec<ChangesetId> = parent.into_iter().collect();
        let (bytes, id) = encoded(&changeset(&parents, changes, i64::try_from(n).unwrap()));
        assert_eq!(self.client.put_changesets(vec![bytes]).await.unwrap(), [id]);
        id
    }
}

/// The parts of `watch` until one is current: the heads, by name; a ref watched by name that
/// does not exist is given as none, and left out.
async fn heads(watch: &mut RefWatch) -> BTreeMap<RefName, Ref> {
    let mut heads = BTreeMap::new();
    let mut given = std::collections::BTreeSet::new();
    loop {
        let part = watch.next().await.unwrap().expect("the watch ended");
        for (name, now) in part.refs {
            assert!(given.insert(name.clone()), "a head twice");
            if let Some(now) = now {
                heads.insert(name, now);
            }
        }
        if part.current {
            return heads;
        }
    }
}

/// The next part of `watch` that is not a beat.
async fn next_move(watch: &mut RefWatch) -> RefPart {
    loop {
        let part = watch.next().await.unwrap().expect("the watch ended");
        assert!(!part.current, "current twice");
        if !part.refs.is_empty() {
            return part;
        }
    }
}

#[test]
fn a_watch_gives_the_heads_then_every_move_in_order() {
    run(async {
        let watched = Watched::start().await;
        let first = watched.known(None, 1).await;
        let main = watched
            .client
            .make_ref(&name("main"), first, FORWARD)
            .await
            .unwrap();
        let other = watched
            .client
            .make_ref(&name("other"), first, FORWARD)
            .await
            .unwrap();
        let mut all = watched.client.watch_refs(&[]).await.unwrap();
        let mut one = watched.client.watch_refs(&[name("main")]).await.unwrap();
        assert_eq!(
            heads(&mut all).await,
            BTreeMap::from([(name("main"), main.clone()), (name("other"), other)])
        );
        assert_eq!(
            heads(&mut one).await,
            BTreeMap::from([(name("main"), main.clone())])
        );
        let mut head = first;
        let mut version = main.version;
        let mut expected = Vec::new();
        for n in 2..20 {
            let next = watched.known(Some(head), n).await;
            let moved = watched
                .client
                .move_ref(&name("main"), next, version)
                .await
                .unwrap();
            (head, version) = (next, moved.version);
            expected.push(moved);
        }
        let made = watched
            .client
            .make_ref(&name("late"), first, FORWARD)
            .await
            .unwrap();
        // Every move of `main`, in order: the watch of `main` alone never gives `late`.
        let mut seen = Vec::new();
        while seen.len() < expected.len() {
            for (moved, now) in next_move(&mut one).await.refs {
                assert_eq!(moved, name("main"));
                seen.push(now.unwrap());
            }
        }
        assert_eq!(seen, expected);
        // The watch of every ref may join the moves of a ref it was slow to send: never
        // out of order, and the last one is there.
        let mut last = BTreeMap::new();
        while last.get(&name("late")) != Some(&made) || last.get(&name("main")) != expected.last() {
            for (moved, now) in next_move(&mut all).await.refs {
                let now = now.unwrap();
                let version = now.version;
                if let Some(before) = last.insert(moved, now) {
                    assert!(before.version < version);
                }
            }
        }
        assert_eq!(watched.feed.watchers(), 2);
        drop((all, one));
        watched.server.stop().await;
    });
}

#[test]
fn a_watch_of_a_ref_that_does_not_exist_gives_it_once_made() {
    run(async {
        let watched = Watched::start().await;
        let mut watch = watched.client.watch_refs(&[name("main")]).await.unwrap();
        assert!(heads(&mut watch).await.is_empty());
        let first = watched.known(None, 1).await;
        let made = watched
            .client
            .make_ref(&name("main"), first, FORWARD)
            .await
            .unwrap();
        let part = next_move(&mut watch).await;
        assert_eq!(part.refs, [(name("main"), Some(made))]);
        drop(watch);
        watched.server.stop().await;
    });
}

#[test]
fn a_watcher_too_slow_to_keep_up_is_ended_with_resource_exhausted() {
    // On one thread, the server takes no move while the feed is told them: the watcher is
    // behind by all of them, whatever the speed of the machine.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let watched = Watched::start().await;
        let first = watched.known(None, 1).await;
        let made = watched
            .client
            .make_ref(&name("main"), first, FORWARD)
            .await
            .unwrap();
        let mut watch = watched.client.watch_refs(&[]).await.unwrap();
        heads(&mut watch).await;
        // Moves the watcher does not read, past what is kept for it, told to the feed as
        // the server would, with no pause between them: the watch must end, not lose them.
        let mut now = made.clone();
        for _ in 0..(MOVES_BEHIND * 8) {
            now.version += 1;
            watched.feed.moved(&name("main"), &now);
        }
        let ended = loop {
            match watch.next().await {
                Ok(Some(_)) => {}
                Ok(None) => panic!("the watch ended without saying why"),
                Err(error) => break error,
            }
        };
        assert!(
            matches!(&ended, Error::Transport(Transport { detail, .. }) if detail.contains("resource_exhausted")),
            "{ended:?}"
        );
        // A watcher that keeps up is not ended.
        let mut again = watched.client.watch_refs(&[]).await.unwrap();
        assert_eq!(heads(&mut again).await[&name("main")], made);
        // A watch lasts until it is ended: the server waits for its calls at its stop.
        drop(again);
        watched.server.stop().await;
    });
}

#[test]
fn a_silent_watch_gets_a_beat() {
    run(async {
        let watched = Watched::start().await;
        let mut watch = watched
            .client
            .watch_refs(&[])
            .await
            .unwrap()
            .with_silence(urd_rpc::WATCH_BEAT + Duration::from_secs(10));
        heads(&mut watch).await;
        let start = tokio::time::Instant::now();
        let beat = watch.next().await.unwrap().unwrap();
        assert!(beat.refs.is_empty() && !beat.current);
        assert!(start.elapsed() + Duration::from_secs(1) >= urd_rpc::WATCH_BEAT);
        drop(watch);
        watched.server.stop().await;
    });
}

#[test]
fn a_server_without_a_feed_serves_no_watch() {
    run(async {
        let env = RealEnv::new();
        let repo = Repo::new(env.clone()).await;
        let server = Server::start(&env, vec![("mono", Arc::clone(&repo.engine))]).await;
        let refused = server.client(&env, "mono").watch_refs(&[]).await;
        let error = match refused {
            Ok(mut watch) => watch.next().await.unwrap_err(),
            Err(error) => error,
        };
        assert!(
            matches!(
                &error,
                Error::Transport(Transport {
                    kind: TransportKind::Rejected,
                    detail,
                }) if detail.contains("unimplemented")
            ),
            "{error:?}"
        );
        let missing = server.client(&env, "none").watch_refs(&[]).await;
        let error = match missing {
            Ok(mut watch) => watch.next().await.unwrap_err(),
            Err(error) => error,
        };
        assert!(
            matches!(
                error,
                Error::Transport(Transport {
                    kind: TransportKind::NoRepository,
                    ..
                })
            ),
            "{error:?}"
        );
        server.stop().await;
    });
}

#[test]
fn a_bad_watch_is_refused() {
    run(async {
        let watched = Watched::start().await;
        let names: Vec<RefName> = (0..=urd_engine::MAX_ITEMS)
            .map(|n| name(&format!("r{n}")))
            .collect();
        let refused = watched.client.watch_refs(&names).await;
        let error = match refused {
            Ok(mut watch) => watch.next().await.unwrap_err(),
            Err(error) => error,
        };
        assert!(
            matches!(error, Error::Refused(_) | Error::Transport(_)),
            "{error:?}"
        );
        watched.server.stop().await;
    });
}

#[test]
fn a_change_of_the_rules_of_a_ref_comes_to_its_watch_with_every_rule() {
    run(async {
        let watched = Watched::start().await;
        let first = watched.known(None, 1).await;
        let made = watched
            .client
            .make_ref(&name("main"), first, FORWARD)
            .await
            .unwrap();
        let mut watch = watched.client.watch_refs(&[name("main")]).await.unwrap();
        assert_eq!(heads(&mut watch).await[&name("main")], made);
        let rules = RefRules {
            moves: Moves::Forward,
            tested: Some(Box::new(urd_engine::Tested {
                kind: urd_engine::AttestationKind::new("ci").unwrap(),
                by: vec!["ci-bot".to_owned(), "ci-mac".to_owned()],
            })),
            approvals: Some(Box::new(urd_engine::Approvals {
                count: 2,
                kind: urd_engine::AttestationKind::approval(),
                paths: vec![path("src")],
                approvers: vec!["bob".to_owned()],
                refuse_self: true,
                by: vec![
                    urd_engine::ApproveBy {
                        user: None,
                        approver: urd_engine::Approver::Either,
                        models: vec![
                            urd_types::agent::ModelPattern::new("example,base,1.0+").unwrap(),
                        ],
                    },
                    urd_engine::ApproveBy {
                        user: Some("bob".to_owned()),
                        approver: urd_engine::Approver::Person,
                        models: Vec::new(),
                    },
                ],
                counting: urd_engine::Counting::PerPerson,
            })),
            strict: true,
            squash: true,
        };
        let set = watched
            .client
            .set_ref_rules(&name("main"), rules.clone(), made.version)
            .await
            .unwrap();
        assert_eq!(set.rules, rules);
        let part = next_move(&mut watch).await;
        assert_eq!(part.refs, [(name("main"), Some(set.clone()))]);
        // A watch started now gives them with the head.
        let mut again = watched.client.watch_refs(&[]).await.unwrap();
        assert_eq!(heads(&mut again).await[&name("main")], set);
        drop((watch, again));
        watched.server.stop().await;
    });
}
