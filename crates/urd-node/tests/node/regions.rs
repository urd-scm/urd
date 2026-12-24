//! Namespaces through the daemon: what a call names in a region is asked of the server in
//! that region, kept in the cache in it, and served from it alone; an expansion that lists
//! regions is relayed from the server each time; and a region the server refuses is refused
//! the same.

use std::collections::BTreeMap;
use std::sync::Arc;

use urd_engine::{Engine, Error, Refusal, Region, RegionMap, RepoApi, WorkspaceName};
use urd_env::RealEnv;
use urd_local::Local;
use urd_meta::MemMeta;
use urd_rpc::{Answer, ObjectsClient, ObjectsError, Part};
use urd_store::{MemObjects, Namespace, ObjectBackend, RegionId};
use urd_types::Hash;
use urd_types::changeset::FileChange;
use urd_types::id::{ContentId, TreeId};
use urd_types::object::ObjectType;

use crate::common::{Daemon, options};
use crate::rpc::{Scratch, Server, Stores, changeset, content, encoded, path, run, write};

fn id(text: &str) -> RegionId {
    RegionId::new(text).unwrap()
}

fn region(text: &str) -> Namespace {
    Namespace::Region(id(text))
}

/// The files of the changeset served, by path: `people` is in `hr`, `people/pay` in `pay`.
fn files() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("README", content(1)),
        ("people/ada.txt", content(2)),
        ("people/pay/2026.csv", content(3)),
        ("src/main.rs", content(5)),
    ]
}

/// The id of the contents of the file `file` of [`files`].
fn of(file: &str) -> Hash {
    let (_, bytes) = files().into_iter().find(|(f, _)| *f == file).unwrap();
    ContentId::of(&bytes).hash()
}

/// A server of `mono`, with the regions `hr` and `pay` and a changeset of [`files`], each
/// content in the namespace of its path; the root tree of that changeset.
async fn served(env: &RealEnv) -> (Server, TreeId) {
    let regions = RegionMap::new()
        .with(Region::new(id("hr"), path("people")))
        .with(Region::new(id("pay"), path("people/pay")));
    let objects = MemObjects::new();
    let (engine, _) = Engine::init(env.clone(), objects.clone(), MemMeta::new())
        .await
        .unwrap();
    for region in regions.regions() {
        engine.set_region(region).await.unwrap();
    }
    let engine = Arc::new(engine);
    let mut changes: BTreeMap<_, FileChange> = BTreeMap::new();
    for (file, bytes) in files() {
        let ns = regions.namespace_of(&path(file));
        engine
            .put_contents_in(&ns, vec![bytes.clone()])
            .await
            .unwrap();
        changes.insert(path(file), write(&bytes));
    }
    let (bytes, head) = encoded(&changeset(&[], changes, 1_767_225_600_000));
    engine
        .create_changesets(&WorkspaceName::default_workspace(), vec![bytes], 1)
        .await
        .unwrap();
    let root = engine.root_tree(head).await.unwrap();
    let stores = Stores::new(vec![("mono", engine, objects)]).with_regions("mono", regions);
    (
        Server::with_router(env, urd_rpc::router(stores)).await,
        root,
    )
}

/// Every part of an answer, read to its end; or the failure on its way.
async fn all(answer: Result<Answer, ObjectsError>) -> Result<Vec<Part>, ObjectsError> {
    let mut answer = answer?;
    let mut parts = Vec::new();
    while let Some(part) = answer.next().await? {
        parts.push(part);
    }
    Ok(parts)
}

/// The contents given in `parts`, with the namespace of each, and the ids named missing.
fn contents(parts: &[Part]) -> (BTreeMap<Hash, Namespace>, Vec<Hash>) {
    let mut given = BTreeMap::new();
    let mut missing = Vec::new();
    for part in parts {
        for object in &part.objects {
            if object.ty == ObjectType::Content {
                given.insert(object.id, part.namespace.clone());
            } else {
                assert_eq!(part.namespace, Namespace::Public, "{:?}", object.ty);
            }
        }
        missing.extend_from_slice(&part.missing);
    }
    missing.sort();
    (given, missing)
}

/// The contents an expansion of `root` through `objects` gives, listing `regions`, and the
/// ids it names missing.
async fn expanded(
    objects: &ObjectsClient,
    root: TreeId,
    regions: &[RegionId],
) -> (BTreeMap<Hash, Namespace>, Vec<Hash>) {
    let parts = all(objects.expand_in(root, None, Some(1 << 20), regions).await)
        .await
        .unwrap();
    contents(&parts)
}

#[test]
fn the_daemon_asks_keeps_and_serves_each_namespace_apart() {
    run(async {
        let scratch = Scratch::new();
        let env = RealEnv::new();
        let (server, root) = served(&env).await;
        let node_dir = scratch.dir.join("node");
        let daemon = Daemon::start(&env, &node_dir, options()).await;
        let through = daemon.client(&server.url("mono")).objects();
        let (secret, pay) = (of("people/ada.txt"), of("people/pay/2026.csv"));
        let public = [of("README"), of("src/main.rs")];

        // Asked in `hr`, given from it; asked publicly, missing, before and after the
        // daemon holds it in `hr`.
        let parts = all(through.get(&[secret]).await).await.unwrap();
        assert_eq!(contents(&parts), (BTreeMap::new(), vec![secret]));
        for _ in 0..2 {
            let parts = all(through.get_in(&region("hr"), &[secret]).await)
                .await
                .unwrap();
            assert_eq!(
                contents(&parts),
                (BTreeMap::from([(secret, region("hr"))]), vec![])
            );
            let parts = all(through.get(&[secret]).await).await.unwrap();
            assert_eq!(contents(&parts), (BTreeMap::new(), vec![secret]));
        }
        assert_eq!(
            through.has_in(&region("hr"), &[secret, pay]).await.unwrap(),
            [true, false]
        );
        assert_eq!(through.has(&[secret]).await.unwrap(), [false]);

        // An expansion of the public namespace alone, relayed then answered from the cache:
        // the regions' contents missing both times.
        let mut withheld = vec![secret, pay];
        withheld.sort();
        let expected: BTreeMap<_, _> = public.iter().map(|id| (*id, Namespace::Public)).collect();
        for _ in 0..2 {
            assert_eq!(
                expanded(&through, root, &[]).await,
                (expected.clone(), withheld.clone())
            );
        }
        // One that lists `hr`, relayed each time: its contents from it, `pay`'s missing.
        let mut with_hr = expected.clone();
        with_hr.insert(secret, region("hr"));
        for _ in 0..2 {
            assert_eq!(
                expanded(&through, root, &[id("hr")]).await,
                (with_hr.clone(), vec![pay])
            );
        }
        // And the public one still withholds what the daemon now holds in `hr`.
        assert_eq!(
            expanded(&through, root, &[]).await,
            (expected.clone(), withheld.clone())
        );

        // The contents read through the repository's calls, the same.
        let repo = daemon.client(&server.url("mono"));
        let pay_id = ContentId::from_hash(pay);
        for _ in 0..2 {
            assert_eq!(
                repo.read_content_in(&region("pay"), pay_id).await.unwrap(),
                Some(content(3))
            );
            assert_eq!(repo.read_content(pay_id).await.unwrap(), None);
        }

        // A region the server does not have is refused as it refuses it, naming it.
        let unknown = Refusal::UnknownRegion { region: id("nope") };
        for failed in [
            all(through.get_in(&region("nope"), &[secret]).await)
                .await
                .map(drop),
            through.has_in(&region("nope"), &[secret]).await.map(drop),
            all(through.expand_in(root, None, None, &[id("nope")]).await)
                .await
                .map(drop),
        ] {
            match failed {
                Err(ObjectsError::Remote(Error::Refused(refusal))) => {
                    assert_eq!(refusal, unknown);
                }
                other => panic!("not refused: {other:?}"),
            }
        }

        // The cache of `mono` holds each content in the namespace it came from.
        daemon.stop().await;
        let origin = format!("http://127.0.0.1:{}", server.port);
        let dir = urd_node::repo_cache_dir(&node_dir, &origin, "mono");
        let cache = Local::open_reading(env.clone(), &dir, urd_local::Options::default())
            .await
            .unwrap();
        assert!(cache.has_in(&region("hr"), secret).await.unwrap());
        assert!(cache.has_in(&region("pay"), pay).await.unwrap());
        assert!(!cache.has(secret).await.unwrap());
        assert!(!cache.has(pay).await.unwrap());
        assert!(cache.has(public[0]).await.unwrap());
        cache.close().await.unwrap();
        server.stop().await;
    });
}
