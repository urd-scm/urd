//! The answers of the daemon's service of objects: the frames of a `Get` in parts of about
//! [`PART_BYTES`], none empty, whether flown upstream or read from the cache; an expansion
//! the cache holds only the trees of answered by the server; and an expansion of a root the
//! server lacks naming the root missing, whether the daemon trusts the caller yet or not.

use std::collections::BTreeSet;
use std::sync::Arc;

use urd_env::RealEnv;
use urd_rpc::{Answer, PART_BYTES, Trees};
use urd_store::{MemObjects, ObjectBackend as _};
use urd_types::Hash;
use urd_types::id::TreeId;
use urd_types::object::ObjectType;

use crate::common::{Daemon, holds_all, options};
use crate::rpc::trees::{Counting, Rng, Shape, random_tree};
use crate::rpc::{Repo, Scratch, Server, Stores, run};

/// The number of objects of each part of `answer`, read to its end, and the ids given and
/// named missing.
async fn parts(mut answer: Answer) -> (Vec<usize>, BTreeSet<Hash>, Vec<Hash>) {
    let (mut sizes, mut given, mut missing) = (Vec::new(), BTreeSet::new(), Vec::new());
    while let Some(part) = answer.next().await.unwrap() {
        sizes.push(part.objects.len() + part.missing.len());
        given.extend(part.objects.iter().map(|object| object.id));
        missing.extend(part.missing);
    }
    (sizes, given, missing)
}

/// `len` bytes that don't compress, from `seed`.
fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut rng = Rng::new(seed);
    let mut bytes = Vec::with_capacity(len + 8);
    while bytes.len() < len {
        bytes.extend_from_slice(&rng.next().to_le_bytes());
    }
    bytes.truncate(len);
    bytes
}

#[test]
fn a_get_is_answered_in_parts_of_about_a_megabyte_none_empty() {
    run(async {
        let scratch = Scratch::new();
        let env = RealEnv::new();
        // Four contents of 60% of a part each: two make a part. And small ones.
        let store = MemObjects::new();
        let mut large = Vec::new();
        for seed in 1..=4 {
            let bytes = noise(seed, PART_BYTES * 3 / 5);
            let id = ObjectType::Content.hash(&bytes);
            store.put(ObjectType::Content, id, bytes).await.unwrap();
            large.push(id);
        }
        let mut small = Vec::new();
        for text in ["one", "two", "three"] {
            let id = ObjectType::Content.hash(text.as_bytes());
            store
                .put(ObjectType::Content, id, text.as_bytes().to_vec())
                .await
                .unwrap();
            small.push(id);
        }
        let absent = ObjectType::Content.hash(b"absent");
        let repo = Repo::new(env.clone()).await;
        let stores = Stores::new(vec![("mono", Arc::clone(&repo.engine), store)]);
        let server = Server::with_router(&env, urd_rpc::router(stores)).await;
        let daemon = Daemon::start(&env, &scratch.dir.join("node"), options()).await;
        let objects = daemon.client(&server.url("mono")).objects();
        // Flown upstream, then read from the cache: the same parts each time.
        for _ in 0..2 {
            let (sizes, given, missing) = parts(objects.get(&large).await.unwrap()).await;
            assert_eq!(sizes, [2, 2]);
            assert_eq!(given, large.iter().copied().collect());
            assert_eq!(missing, []);
            // The small ones, and one the server lacks, in a part of their own.
            let asked = [small[0], absent, small[1], small[2]];
            let (sizes, given, missing) = parts(objects.get(&asked).await.unwrap()).await;
            assert_eq!(sizes, [4]);
            assert_eq!(given, small.iter().copied().collect());
            assert_eq!(missing, [absent]);
        }
        daemon.stop().await;
        server.stop().await;
    });
}

#[test]
fn an_expansion_with_contents_is_asked_of_the_server_when_the_cache_holds_its_trees_alone() {
    run(async {
        let scratch = Scratch::new();
        let env = RealEnv::new();
        let made = random_tree(51, Shape::default());
        let store = Counting::new(MemObjects::new());
        made.put_into(&store).await;
        let repo = Repo::new(env.clone()).await;
        let stores = Stores::new(vec![("mono", Arc::clone(&repo.engine), store.clone())]);
        let server = Server::with_router(&env, urd_rpc::router(stores)).await;
        let daemon = Daemon::start(&env, &scratch.dir.join("node"), options()).await;
        let objects = daemon.client(&server.url("mono")).objects();

        // Every tree, without contents: the daemon holds that expansion whole.
        let trees = made.closure(None, None);
        let (_, given, missing) = parts(objects.expand(made.root, None, None).await.unwrap()).await;
        assert_eq!((given, missing), (trees.clone(), vec![]));
        assert_eq!(store.take().len(), trees.len());
        // To a depth, with the contents: not what it holds, so asked of the server.
        let depth = Some(made.node_depth());
        let up_to = Some(1 << 20);
        let all = made.closure(depth, up_to);
        assert!(all.len() > trees.len());
        for _ in 0..2 {
            let (_, given, missing) =
                parts(objects.expand(made.root, depth, up_to).await.unwrap()).await;
            assert_eq!((given, missing), (all.clone(), vec![]));
        }
        assert_eq!(store.take().len(), all.len());
        // And it holds every object now.
        let into = MemObjects::new();
        objects.fetch(made.root, &into, Trees::Auto).await.unwrap();
        holds_all(&into, &made).await;
        assert_eq!(store.take(), Vec::<Hash>::new());
        daemon.stop().await;
        server.stop().await;
    });
}

#[test]
fn an_expansion_of_a_root_the_server_lacks_names_the_root_missing_trusted_or_not() {
    run(async {
        let scratch = Scratch::new();
        let env = RealEnv::new();
        let repo = Repo::new(env.clone()).await;
        let stores = Stores::new(vec![("mono", Arc::clone(&repo.engine), MemObjects::new())]);
        let server = Server::with_router(&env, urd_rpc::router(stores)).await;
        let daemon = Daemon::start(&env, &scratch.dir.join("node"), options()).await;
        let objects = daemon.client(&server.url("mono")).objects();
        let absent = ObjectType::Tree.hash(b"a tree the server never had");
        // First by a caller the daemon doesn't trust yet, so it asks the server whether it
        // holds the root; then trusted, as the server answered, so relayed.
        for _ in 0..2 {
            let answer = objects
                .expand(TreeId::from_hash(absent), None, None)
                .await
                .unwrap();
            let (sizes, given, missing) = parts(answer).await;
            assert_eq!(sizes, [1]);
            assert_eq!(given, BTreeSet::new());
            assert_eq!(missing, [absent]);
        }
        daemon.stop().await;
        server.stop().await;
    });
}
