//! Namespaces over the wire: `Get`, `Has` and `Put` in the namespace a call names, the
//! public one when it names none; `Expand` with the contents of the public namespace and of
//! the regions it lists, each read from the namespace of its path; the calls on contents of
//! the repository's service the same; and a region the repository does not have refused
//! with `not_found`, naming it, as every region is by a server that keeps none. An
//! expansion through regions gives what one without them gives, at every depth and size.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use common::trees::{Shape, random_tree, whole};
use common::{MemEngine, Server, Stores, changeset, content, encoded, path, run, write};
use urd_derive::ContentInfo;
use urd_engine::{Engine, Error, Initialised, Refusal, Region, RegionMap, RepoApi};
use urd_env::RealEnv;
use urd_meta::MemMeta;
use urd_rpc::{ObjectsClient, ObjectsError, Part, Wrong};
use urd_store::{MemObjects, Namespace, ObjectBackend, RegionId};
use urd_types::Hash;
use urd_types::changeset::FileChange;
use urd_types::id::{ContentId, TreeId};
use urd_types::object::ObjectType;

fn id(text: &str) -> RegionId {
    RegionId::new(text).unwrap()
}

fn region(text: &str) -> Namespace {
    Namespace::Region(id(text))
}

/// The regions of the tests: `hr` protects `people`, `pay` protects `people/pay`.
fn regions() -> RegionMap {
    RegionMap::new()
        .with(Region::new(id("hr"), path("people")))
        .with(Region::new(id("pay"), path("people/pay")))
}

/// The files of the changeset served, by path: the bytes of each. `people/team` and
/// `src/team` are the same tree, at a path in `hr` and at a public one.
fn files() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("README", content(1)),
        ("people/ada.txt", content(2)),
        ("people/pay/2026.csv", content(3)),
        ("people/team/x.txt", content(4)),
        ("src/team/x.txt", content(4)),
        ("src/main.rs", content(5)),
    ]
}

/// Two repositories served with their stores of objects: `mono`, with the regions of
/// [`regions`] and a changeset of [`files`], each content in the namespace of its path;
/// and `plain`, without regions.
struct Served {
    env: RealEnv,
    objects: MemObjects,
    engine: Arc<MemEngine<RealEnv>>,
    plain: Arc<MemEngine<RealEnv>>,
    root: TreeId,
    server: Server,
}

impl Served {
    async fn start() -> Self {
        let env = RealEnv::new();
        let objects = MemObjects::new();
        let (engine, made) = Engine::init(env.clone(), objects.clone(), MemMeta::new())
            .await
            .unwrap();
        assert_eq!(made, Initialised::Made);
        for region in regions().regions() {
            engine.set_region(region).await.unwrap();
        }
        let engine = Arc::new(engine);
        let mut changes: BTreeMap<_, FileChange> = BTreeMap::new();
        for (file, bytes) in files() {
            let ns = regions().namespace_of(&path(file));
            engine
                .put_contents_in(&ns, vec![bytes.clone()])
                .await
                .unwrap();
            changes.insert(path(file), write(&bytes));
        }
        let (bytes, head) = encoded(&changeset(&[], changes, 1_767_225_600_000));
        let workspace = urd_engine::WorkspaceName::default_workspace();
        let created = engine
            .create_changesets(&workspace, vec![bytes], 1)
            .await
            .unwrap();
        assert_eq!(created.head, head);
        let root = engine.root_tree(head).await.unwrap();
        let plain_objects = MemObjects::new();
        let (plain, _) = Engine::init(env.clone(), plain_objects.clone(), MemMeta::new())
            .await
            .unwrap();
        let plain = Arc::new(plain);
        let stores = Stores::new(vec![
            ("mono", Arc::clone(&engine), objects.clone()),
            ("plain", Arc::clone(&plain), plain_objects),
        ]);
        let server = Server::with_router(&env, urd_rpc::router(stores)).await;
        Self {
            env,
            objects,
            engine,
            plain,
            root,
            server,
        }
    }

    fn objects(&self, name: &str) -> ObjectsClient {
        self.server.client(&self.env, name).objects()
    }
}

/// The id of the contents of the file `file` of [`files`].
fn of(file: &str) -> Hash {
    let (_, bytes) = files().into_iter().find(|(f, _)| *f == file).unwrap();
    ContentId::of(&bytes).hash()
}

/// Every part of an answer, read to its end.
async fn all(mut answer: urd_rpc::Answer) -> Result<Vec<Part>, ObjectsError> {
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
                assert!(given.insert(object.id, part.namespace.clone()).is_none());
            } else {
                assert_eq!(part.namespace, Namespace::Public, "{:?}", object.ty);
            }
        }
        missing.extend_from_slice(&part.missing);
    }
    missing.sort();
    (given, missing)
}

/// The refusal of a call in `region`, which the repository does not have.
fn unknown(region: &str) -> Refusal {
    Refusal::UnknownRegion { region: id(region) }
}

/// The refusal in the failure of a call of the service of objects.
fn refusal_of<T: std::fmt::Debug>(result: Result<T, ObjectsError>) -> Refusal {
    match result {
        Err(ObjectsError::Remote(Error::Refused(refusal))) => refusal,
        other => panic!("not a refusal: {other:?}"),
    }
}

/// The parts of the answer of a call, or its failure: before the answer, or on its way.
async fn read(answer: Result<urd_rpc::Answer, ObjectsError>) -> Result<Vec<Part>, ObjectsError> {
    all(answer?).await
}

#[test]
fn get_and_has_answer_from_the_namespace_asked_alone() {
    run(async {
        let served = Served::start().await;
        let client = served.objects("mono");
        let (open, secret, pay) = (
            of("README"),
            of("people/ada.txt"),
            of("people/pay/2026.csv"),
        );
        let ids = [open, secret, pay];

        // A client that names no region: the public namespace, as before.
        let parts = all(client.get(&ids).await.unwrap()).await.unwrap();
        let (given, missing) = contents(&parts);
        assert_eq!(given, BTreeMap::from([(open, Namespace::Public)]));
        let mut expected = vec![secret, pay];
        expected.sort();
        assert_eq!(missing, expected);
        assert_eq!(client.has(&ids).await.unwrap(), [true, false, false]);

        // In `hr`: its contents alone, in parts of its namespace.
        let parts = all(client.get_in(&region("hr"), &ids).await.unwrap())
            .await
            .unwrap();
        assert!(parts.iter().all(|part| part.namespace == region("hr")));
        let (given, missing) = contents(&parts);
        assert_eq!(given, BTreeMap::from([(secret, region("hr"))]));
        let mut expected = vec![open, pay];
        expected.sort();
        assert_eq!(missing, expected);
        assert_eq!(
            client.has_in(&region("hr"), &ids).await.unwrap(),
            [false, true, false]
        );
        assert_eq!(
            client.has_in(&region("pay"), &ids).await.unwrap(),
            [false, false, true]
        );
        // Nodes of trees are public.
        let root = served.root.hash();
        assert_eq!(client.has(&[root]).await.unwrap(), [true]);
        assert_eq!(
            client.has_in(&region("hr"), &[root]).await.unwrap(),
            [false]
        );
        served.server.stop().await;
    });
}

#[test]
fn expand_gives_the_contents_of_the_public_namespace_and_of_the_regions_listed() {
    run(async {
        let served = Served::start().await;
        let client = served.objects("mono");
        let up_to = Some(1 << 20);
        let (secret, pay, team) = (
            of("people/ada.txt"),
            of("people/pay/2026.csv"),
            of("src/team/x.txt"),
        );
        let public = [of("README"), of("src/main.rs"), team];

        // No region listed: the public contents, and those of the regions missing. The
        // contents of `team/x.txt` are public at `src/team`, though met first in `hr`.
        let parts = all(client.expand(served.root, None, up_to).await.unwrap())
            .await
            .unwrap();
        let (given, missing) = contents(&parts);
        let expected: BTreeMap<_, _> = public.iter().map(|id| (*id, Namespace::Public)).collect();
        assert_eq!(given, expected);
        let mut withheld = vec![secret, pay];
        withheld.sort();
        assert_eq!(missing, withheld);

        // `hr` listed: its contents from its namespace; `pay`'s still missing.
        let parts = all(client
            .expand_in(served.root, None, up_to, &[id("hr")])
            .await
            .unwrap())
        .await
        .unwrap();
        let (given, missing) = contents(&parts);
        assert_eq!(given.get(&secret), Some(&region("hr")));
        assert_eq!(missing, [pay]);
        assert_eq!(given.len(), 4);
        assert!(given.contains_key(&team));

        // Both listed: every content.
        let parts = all(client
            .expand_in(served.root, None, up_to, &[id("hr"), id("pay")])
            .await
            .unwrap())
        .await
        .unwrap();
        let (given, missing) = contents(&parts);
        assert_eq!(missing, Vec::<Hash>::new());
        assert_eq!(given.get(&pay), Some(&region("pay")));
        assert_eq!(given.len(), 5);

        // Without contents: the trees alone, whatever is listed.
        let parts = all(client
            .expand_in(served.root, None, None, &[id("hr")])
            .await
            .unwrap())
        .await
        .unwrap();
        let (given, missing) = contents(&parts);
        assert!(given.is_empty() && missing.is_empty());
        served.server.stop().await;
    });
}

#[test]
fn put_stores_in_the_namespace_named_and_only_contents_and_chunks_there() {
    run(async {
        let served = Served::start().await;
        let client = served.objects("mono");
        let bytes = content(40);
        let id = ContentId::of(&bytes).hash();
        let frame = whole(id, ObjectType::Content, &bytes);
        client.put_in(&region("hr"), vec![frame]).await.unwrap();
        assert!(served.objects.has_in(&region("hr"), id).await.unwrap());
        assert!(!served.objects.has(id).await.unwrap());
        // With its records there: the repository knows its size in `hr`.
        let (_, info) = ContentInfo::of(&bytes);
        assert_eq!(
            served
                .engine
                .content_infos_in(&region("hr"), &[ContentId::of(&bytes)])
                .await
                .unwrap(),
            [Some(info)]
        );

        let chunk = b"a chunk".to_vec();
        let chunk_id = ObjectType::Chunk.hash(&chunk);
        client
            .put_in(
                &region("pay"),
                vec![whole(chunk_id, ObjectType::Chunk, &chunk)],
            )
            .await
            .unwrap();
        assert!(
            served
                .objects
                .has_in(&region("pay"), chunk_id)
                .await
                .unwrap()
        );
        assert!(!served.objects.has(chunk_id).await.unwrap());

        // A node of a list of file changes is public alone: refused in a region, and nothing
        // of the call stored.
        // Refused for its namespace, before its bytes are read.
        let list_bytes = b"not read".to_vec();
        let list_id = ObjectType::FileChangeList.hash(&list_bytes);
        let other = content(41);
        let other_id = ContentId::of(&other).hash();
        let refused = client
            .put_in(
                &region("hr"),
                vec![
                    whole(other_id, ObjectType::Content, &other),
                    whole(list_id, ObjectType::FileChangeList, &list_bytes),
                ],
            )
            .await
            .unwrap_err();
        assert!(refused.to_string().contains("frame 1"), "{refused}");
        assert!(
            !served
                .objects
                .has_in(&region("hr"), other_id)
                .await
                .unwrap()
        );
        served.server.stop().await;
    });
}

#[test]
fn a_region_the_repository_does_not_have_is_refused_naming_it() {
    run(async {
        let served = Served::start().await;
        let some = of("README");
        for (name, asked) in [("mono", "ops"), ("plain", "hr")] {
            let client = served.objects(name);
            let ns = region(asked);
            assert_eq!(
                refusal_of(read(client.get_in(&ns, &[some]).await).await),
                unknown(asked)
            );
            assert_eq!(
                refusal_of(client.has_in(&ns, &[some]).await),
                unknown(asked)
            );
            let bytes = content(50);
            let frame = whole(ContentId::of(&bytes).hash(), ObjectType::Content, &bytes);
            assert_eq!(
                refusal_of(client.put_in(&ns, vec![frame]).await),
                unknown(asked)
            );
            assert_eq!(
                refusal_of(
                    read(
                        client
                            .expand_in(served.root, None, None, &[id(asked)])
                            .await
                    )
                    .await
                ),
                unknown(asked)
            );
            let error = read(client.get_in(&ns, &[some]).await).await.unwrap_err();
            assert!(error.to_string().contains(asked), "{error}");
        }
        // The repository's service the same: a server's engine knows only its regions.
        let remote = served.server.client(&served.env, "plain");
        let error = remote
            .put_contents_in(&region("hr"), vec![content(51)])
            .await
            .unwrap_err();
        assert!(matches!(&error, Error::Refused(refusal) if *refusal == unknown("hr")));
        assert_eq!(error.to_string(), "refused: no region hr in the repository");
        assert_eq!(
            served
                .plain
                .has_contents(&[ContentId::of(&content(51))])
                .await
                .unwrap(),
            [false]
        );
        served.server.stop().await;
    });
}

#[test]
fn the_calls_on_contents_of_the_repository_name_their_namespace() {
    run(async {
        let served = Served::start().await;
        let remote = served.server.client(&served.env, "mono");
        let hr = region("hr");
        let bytes = content(60);
        let id = ContentId::of(&bytes);
        assert_eq!(
            remote
                .put_contents_in(&hr, vec![bytes.clone()])
                .await
                .unwrap(),
            [id]
        );
        assert_eq!(remote.has_contents_in(&hr, &[id]).await.unwrap(), [true]);
        assert_eq!(remote.has_contents(&[id]).await.unwrap(), [false]);
        assert_eq!(
            remote.read_content_in(&hr, id).await.unwrap(),
            Some(bytes.clone())
        );
        assert_eq!(remote.read_content(id).await.unwrap(), None);
        assert_eq!(
            remote.read_content_in(&region("pay"), id).await.unwrap(),
            None
        );
        let (_, info) = ContentInfo::of(&bytes);
        assert_eq!(
            remote.content_infos_in(&hr, &[id]).await.unwrap(),
            [Some(info)]
        );
        assert_eq!(remote.content_infos(&[id]).await.unwrap(), [None]);
        let blob = info.git.unwrap();
        assert_eq!(
            remote.contents_of_git_blobs_in(&hr, &[blob]).await.unwrap(),
            [Some(id)]
        );
        assert_eq!(remote.contents_of_git_blobs(&[blob]).await.unwrap(), [None]);
        // A client that names no region works as before.
        let open = content(61);
        let open_id = ContentId::of(&open);
        assert_eq!(
            remote.put_contents(vec![open.clone()]).await.unwrap(),
            [open_id]
        );
        assert_eq!(remote.read_content(open_id).await.unwrap(), Some(open));
        assert_eq!(
            remote.has_contents_in(&hr, &[open_id]).await.unwrap(),
            [false]
        );
        served.server.stop().await;
    });
}

#[test]
fn a_part_of_a_namespace_not_asked_for_is_a_wrong_answer() {
    assert_eq!(
        Wrong::Namespace(Some("hr".to_owned())).to_string(),
        "a part of the region \"hr\", not asked for or not of contents"
    );
    assert_eq!(
        Wrong::Namespace(None).to_string(),
        "a part of the public namespace not asked for"
    );
}

/// Stores the nodes of `tree` in `store`: its id.
async fn stored<B: ObjectBackend>(store: &B, tree: &urd_types::tree::Tree) -> TreeId {
    let mut built = Vec::new();
    let id = tree.build(|object| built.push(object));
    for object in built {
        store
            .put(object.ty, object.hash, object.bytes)
            .await
            .unwrap();
    }
    id
}

#[test]
fn a_directory_that_touches_no_region_is_walked_once_wherever_it_is_met() {
    use futures_util::StreamExt as _;
    use urd_types::changeset::FileKind;
    use urd_types::path::Name;
    use urd_types::tree::{Entry, Tree};

    run(async {
        let store = common::trees::Counting::new(MemObjects::new());
        let bytes = content(7);
        store
            .put(
                ObjectType::Content,
                ContentId::of(&bytes).hash(),
                bytes.clone(),
            )
            .await
            .unwrap();
        let dir = |tree: TreeId, of: &Tree| Entry::Dir {
            tree,
            rollup: of.rollup(),
        };
        // `lib/a/b/f`, one tree met at twenty public paths, `dir00/lib` to `dir19/lib`.
        let mut b = Tree::default();
        b.entries.insert(
            Name::new("f").unwrap(),
            Entry::File {
                content: ContentId::of(&bytes),
                size: bytes.len() as u64,
                kind: FileKind::Regular,
            },
        );
        let b_id = stored(&store, &b).await;
        let mut a = Tree::default();
        a.entries.insert(Name::new("b").unwrap(), dir(b_id, &b));
        let a_id = stored(&store, &a).await;
        let mut lib = Tree::default();
        lib.entries.insert(Name::new("a").unwrap(), dir(a_id, &a));
        let lib_id = stored(&store, &lib).await;
        let mut root = Tree::default();
        for n in 0..20 {
            let mut d = Tree::default();
            d.entries
                .insert(Name::new("lib").unwrap(), dir(lib_id, &lib));
            // Each `dirNN` its own tree: an empty file of its own name beside `lib`.
            d.entries.insert(
                Name::new(format!("own{n:02}")).unwrap(),
                Entry::File {
                    content: ContentId::of(b""),
                    size: 0,
                    kind: FileKind::Regular,
                },
            );
            let d_id = stored(&store, &d).await;
            root.entries
                .insert(Name::new(format!("dir{n:02}")).unwrap(), dir(d_id, &d));
        }
        let root = stored(&store, &root).await;
        store.take();

        // A repository with a region elsewhere: every node is still read once.
        let objects = urd_rpc::ObjectStore::new(store.clone()).with_regions(regions());
        let mut answer = urd_rpc::expanded(objects, root.hash(), None, Some(1 << 20))
            .await
            .unwrap()
            .body;
        while let Some(frames) = answer.next().await {
            frames.unwrap();
        }
        let read = store.take();
        let distinct: BTreeSet<_> = read.iter().collect();
        // The root, the twenty `dirNN`, `lib`, `a`, `b` and the one content of `f`.
        assert_eq!(distinct.len(), 25);
        assert_eq!(read.len(), distinct.len(), "a node read twice");
    });
}

#[test]
fn an_expansion_through_a_region_at_each_directory_gives_what_one_without_regions_gives() {
    use futures_util::StreamExt as _;
    use urd_types::tree::{self, Entry};

    run(async {
        // Large directories, cut into shards, at every depth.
        let made = random_tree(
            11,
            Shape {
                depth: 3,
                width: 6,
                file: 2_000,
            },
        );
        let store = MemObjects::new();
        made.put_into(&store).await;
        // A region over each directory of the root, whose namespace holds every content.
        let mut map = RegionMap::new();
        let mut listed = Vec::new();
        let read = |id: Hash| made.objects.get(&id).map(|(_, bytes)| bytes.clone());
        for (n, entry) in tree::entries(made.root, read).enumerate() {
            let (name, entry) = entry.unwrap();
            if matches!(entry, Entry::Dir { .. }) {
                let region = id(&format!("r{n}"));
                map = map.with(Region::new(region.clone(), path(name.as_str())));
                listed.push(region);
            }
        }
        assert!(listed.len() >= 3, "{listed:?}");
        for region in &listed {
            let ns = Namespace::Region(region.clone());
            for content in made.contents.keys() {
                let bytes = made.objects[content].1.clone();
                store
                    .put_in(&ns, ObjectType::Content, *content, bytes)
                    .await
                    .unwrap();
            }
        }
        // A size some file has exactly.
        let sizes: BTreeSet<u64> = made.contents.values().copied().collect();
        let exact = *sizes.iter().nth(sizes.len() / 2).unwrap();
        for depth in [None, Some(0), Some(1), Some(2)] {
            for up_to in [None, Some(0), Some(exact), Some(u64::MAX)] {
                let objects = urd_rpc::ObjectStore::new(store.clone()).with_regions(map.clone());
                let mut answer =
                    urd_rpc::expanded_in(objects, made.root.hash(), depth, up_to, listed.clone())
                        .await
                        .unwrap()
                        .body;
                let mut given = BTreeSet::new();
                while let Some(frames) = answer.next().await {
                    let frames = frames.unwrap();
                    assert!(
                        frames.missing.is_empty(),
                        "depth {depth:?}, up to {up_to:?}"
                    );
                    for frame in &frames.frames {
                        let (frame, _) = urd_types::frame::decode(frame).unwrap();
                        given.insert(frame.id);
                    }
                }
                assert_eq!(
                    given,
                    made.closure(depth, up_to),
                    "depth {depth:?}, contents up to {up_to:?}"
                );
            }
        }
    });
}
