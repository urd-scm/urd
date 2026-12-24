//! What the daemon holds of a repository is held apart from what it holds of every other
//! repository of the same server: a cache of its own, in a folder of its own, which no call
//! to another repository reads.

use std::sync::Arc;

use urd_env::{Env, Fs, RealEnv};
use urd_rpc::{Answer, ObjectsError, Part, Trees};
use urd_store::MemObjects;
use urd_types::Hash;

use crate::common::{Daemon, holds_all, options};
use crate::rpc::trees::{Counting, Shape, random_tree};
use crate::rpc::{Repo, Scratch, Server, Stores, run};

/// Every part of an answer, read to its end.
async fn all(mut answer: Answer) -> Result<Vec<Part>, ObjectsError> {
    let mut parts = Vec::new();
    while let Some(part) = answer.next().await? {
        parts.push(part);
    }
    Ok(parts)
}

/// The ids given in `parts`, and those named missing, each sorted.
fn given(parts: &[Part]) -> (Vec<Hash>, Vec<Hash>) {
    let mut objects: Vec<Hash> = parts
        .iter()
        .flat_map(|part| part.objects.iter().map(|object| object.id))
        .collect();
    let mut missing: Vec<Hash> = parts.iter().flat_map(|part| part.missing.clone()).collect();
    objects.sort();
    missing.sort();
    (objects, missing)
}

#[test]
fn two_repositories_of_a_server_share_nothing_the_daemon_holds() {
    run(async {
        let scratch = Scratch::new();
        let made = random_tree(41, Shape::default());
        let env = RealEnv::new();
        // `mono` holds the tree; `other`, on the same server, holds none of it.
        let (mono_store, other_store) = (
            Counting::new(MemObjects::new()),
            Counting::new(MemObjects::new()),
        );
        made.put_into(&mono_store).await;
        let (mono, other) = (Repo::new(env.clone()).await, Repo::new(env.clone()).await);
        let stores = Stores::new(vec![
            ("mono", Arc::clone(&mono.engine), mono_store.clone()),
            ("other", Arc::clone(&other.engine), other_store.clone()),
        ]);
        let server = Server::with_router(&env, urd_rpc::router(stores)).await;
        let node_dir = scratch.dir.join("node");
        let daemon = Daemon::start(&env, &node_dir, options()).await;
        let origin = format!("http://127.0.0.1:{}", server.port);

        let into = MemObjects::new();
        daemon
            .client(&server.url("mono"))
            .objects()
            .fetch(made.root, &into, Trees::Auto)
            .await
            .unwrap();
        holds_all(&into, &made).await;
        let root = made.root.hash();
        assert!(daemon.view.holds(&origin, "mono", root).await);
        assert_eq!(mono_store.take().len(), made.objects.len());

        // A call `other`'s server accepts makes the caller trusted there; yet the daemon
        // serves it nothing it holds of `mono`.
        let through = daemon.client(&server.url("other")).objects();
        assert_eq!(through.has(&[root]).await.unwrap(), [false]);
        let mut ids: Vec<Hash> = made.objects.keys().copied().collect();
        ids.sort();
        let (objects, missing) = given(&all(through.get(&ids).await.unwrap()).await.unwrap());
        assert_eq!(objects, Vec::<Hash>::new());
        assert_eq!(missing, ids);
        let (objects, missing) = given(
            &all(through
                .expand(made.root, None, Some(1 << 20))
                .await
                .unwrap())
            .await
            .unwrap(),
        );
        assert_eq!((objects, missing), (Vec::new(), vec![root]));
        let content = urd_types::id::ContentId::from_hash(*made.contents.keys().next().unwrap());
        let repo = daemon.client(&server.url("other"));
        assert_eq!(
            urd_engine::RepoApi::read_content(&repo, content)
                .await
                .unwrap(),
            None
        );
        assert!(!daemon.view.holds(&origin, "other", root).await);
        // Nothing of `mono` read for them, upstream or from the daemon's cache of it.
        assert_eq!(mono_store.take(), Vec::<Hash>::new());

        // Each in a folder of its own.
        daemon.stop().await;
        let (mono_dir, other_dir) = (
            urd_node::repo_cache_dir(&node_dir, &origin, "mono"),
            urd_node::repo_cache_dir(&node_dir, &origin, "other"),
        );
        assert_ne!(mono_dir, other_dir);
        assert!(env.fs().metadata(&mono_dir).is_ok());
        assert!(env.fs().metadata(&other_dir).is_ok());
        server.stop().await;
    });
}
