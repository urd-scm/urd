//! A frame spoilt upstream, in the simulation: the daemon refuses it, never keeps it, and
//! never serves it, however often it is asked for.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use urd_env::sim::{SimBuilder, SimEnv};
use urd_env::{Env, Net};
use urd_local::Local;
use urd_rpc::{ObjectsError, Trees};
use urd_store::{MemObjects, ObjectBackend};
use urd_types::Hash;

use crate::common::{Daemon, options};
use crate::rpc::trees::{Made, Shape, Spoil, Tampered, random_tree};
use crate::rpc::{Repo, Stores};

/// The port of the server in the simulation.
const PORT: u16 = 7700;

/// The software of the server's host: the objects of `made`, with the frames of `spoilt`
/// spoilt as each says, served without tokens.
async fn serve(env: SimEnv, made: Made, spoilt: BTreeMap<Hash, Spoil>) -> io::Result<()> {
    let store = MemObjects::new();
    made.put_into(&store).await;
    let tampered = Tampered {
        inner: store,
        spoilt: Arc::new(spoilt),
    };
    let repo = Repo::new(env.clone()).await;
    let router = urd_rpc::router(Stores::new(vec![("mono", repo.engine, tampered)]));
    let listener = env.net().bind(PORT).await?;
    urd_rpc::serve(listener, router, std::future::pending()).await;
    Ok(())
}

/// What the client found: the errors of the fetches through the daemon, and whether its
/// cache held the spoilt object after.
#[derive(Debug, Default)]
struct Found {
    errors: Vec<String>,
    cached: Option<bool>,
    others_cached: usize,
}

#[test]
fn a_frame_spoilt_upstream_is_refused_never_kept_and_never_served() {
    for spoil in [Spoil::Hash, Spoil::OtherId, Spoil::Garbage] {
        let made = random_tree(21, Shape::default());
        let spoilt_id = *made.contents.keys().nth(3).unwrap();
        let mut sim = SimBuilder::new(21)
            .tick(Duration::from_millis(1))
            .duration(Duration::from_secs(600))
            .build();
        let served = made.clone();
        sim.host("server", move |env| {
            serve(env, served.clone(), BTreeMap::from([(spoilt_id, spoil)]))
        })
        .unwrap();
        let found = Rc::new(RefCell::new(Found::default()));
        let out = Rc::clone(&found);
        let root = made.root;
        let others: Vec<Hash> = made
            .objects
            .keys()
            .copied()
            .filter(|id| *id != spoilt_id)
            .collect();
        sim.client("test", move |env| async move {
            let dir = Path::new("/node");
            let daemon = Daemon::start(&env, dir, options()).await;
            let url = format!("http://server:{PORT}/mono");
            for _ in 0..3 {
                let into = MemObjects::new();
                let fetched = daemon
                    .client(&url)
                    .objects()
                    .fetch(root, &into, Trees::Auto)
                    .await;
                match fetched {
                    Err(ObjectsError::Remote(error)) => {
                        out.borrow_mut().errors.push(error.to_string());
                    }
                    other => panic!("{spoil:?}: a spoilt frame went through: {other:?}"),
                }
                assert!(!into.has(spoilt_id).await.unwrap());
                // Asked for alone, it is refused too, and never served from the cache.
                let objects = daemon.client(&url).objects();
                let mut answer = objects.get(&[spoilt_id]).await.unwrap();
                assert!(answer.next().await.is_err(), "{spoil:?}: served");
            }
            daemon.stop().await;
            let cache = urd_node::repo_cache_dir(dir, &format!("http://server:{PORT}"), "mono");
            let local = Local::open_reading(env.clone(), &cache, urd_local::Options::default())
                .await
                .unwrap();
            out.borrow_mut().cached = Some(local.has(spoilt_id).await.unwrap());
            let mut held = 0;
            for id in &others {
                if local.has(*id).await.unwrap() {
                    held += 1;
                }
            }
            out.borrow_mut().others_cached = held;
            local.close().await.unwrap();
            Ok(())
        })
        .unwrap();
        sim.run().unwrap();
        let found = found.borrow();
        assert_eq!(found.cached, Some(false), "{spoil:?}: kept in the cache");
        assert_eq!(found.errors.len(), 3, "{spoil:?}");
        for error in &found.errors {
            assert!(error.contains("wrong answer"), "{spoil:?}: {error}");
        }
        // The rest of the tree was fetched and kept: the trees at least.
        assert!(
            found.others_cached >= made.trees.len(),
            "{spoil:?}: {found:?}"
        );
    }
}
