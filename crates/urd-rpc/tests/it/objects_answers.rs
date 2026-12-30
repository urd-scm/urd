//! The client of the service of objects against what a server answers: an answer comes in
//! parts of about 8 MiB of objects; an object of the largest size comes, one larger is
//! refused; an answer that leaves out an object asked for, or gives the nodes of a tree out
//! of the order of their levels, is refused; an object two nodes name as of two types is
//! of the type and level it was first named with; an answer cut for its size says so. A fetch
//! reads the trees level by level when an expansion is cut for its size, and fails when it
//! fails otherwise; it asks for contents in calls of at most a call's ids and about 16 MiB;
//! a panic on its way is the caller's. What the client refuses before sending, and what
//! the server refuses of a call that gets there, at their bounds; and what the errors say.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;

use std::collections::BTreeMap;
use std::error::Error as _;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex};

use common::fake::Fails;
use common::trees::{Made, Shape, random_tree, whole};
use common::{Repo, Server, run};
use connectrpc::client::{ClientConfig, Http2Connection};
use connectrpc::{
    ConnectError, ErrorCode, RequestContext, Response, ServiceRequest, ServiceResult, ServiceStream,
};
use futures_util::FutureExt as _;
use futures_util::stream;
use urd_engine::{Error, MAX_CALL_BYTES, MAX_ITEMS, Refusal, Transport};
use urd_env::RealEnv;
use urd_proto::objects::v1 as po;
use urd_rpc::{
    BadAnswer, MAX_OBJECT_IDS, ObjectStore, ObjectsClient, ObjectsError, Part, ServiceOptions,
    Trees, Wrong,
};
use urd_store::{Call, Fault, Faulty, MemObjects, ObjectBackend, StoreError};
use urd_types::Hash;
use urd_types::changeset::{FileChange, FileChanges, FileKind};
use urd_types::frame::{self, Codec, Frame, MAX_PAYLOAD_LEN};
use urd_types::id::{ChangesetId, ContentId, TreeId, TreeShardId};
use urd_types::object::{Object as _, ObjectType};
use urd_types::path::Name;
use urd_types::shard::NewObject;
use urd_types::tree::{Entry, Tree, TreeRoot};

/// A server of objects that answers as it is told, from a store of its own.
struct Scripted {
    store: MemObjects,
    /// The messages every call of `Get` answers, in place of the frames asked for.
    get: Option<Vec<po::Frames>>,
    /// The frames of every expansion, in place of the trees under its root.
    expansion: Option<Vec<Vec<u8>>>,
    /// The error every expansion ends with at once.
    expand_fails: Option<ErrorCode>,
    /// The ids each call of `Get` named.
    calls: Mutex<Vec<Vec<Hash>>>,
}

impl Scripted {
    /// A server of the objects of `store`, as they are.
    fn new(store: MemObjects) -> Self {
        Self {
            store,
            get: None,
            expansion: None,
            expand_fails: None,
            calls: Mutex::new(Vec::new()),
        }
    }

    /// The number of ids of each call of `Get`, smallest first.
    fn sizes(&self) -> Vec<usize> {
        let mut sizes: Vec<usize> = self.calls.lock().unwrap().iter().map(Vec::len).collect();
        sizes.sort_unstable();
        sizes
    }
}

/// `messages`, as an answer.
fn answer(messages: Vec<Result<po::Frames, ConnectError>>) -> ServiceStream<po::Frames> {
    Box::pin(stream::iter(messages))
}

/// The id of the bytes `bytes`.
fn hash(bytes: &[u8]) -> Hash {
    Hash::from_bytes(bytes.try_into().unwrap())
}

#[allow(
    refining_impl_trait,
    reason = "each answer is of the call's own message"
)]
impl po::Objects for Scripted {
    async fn get(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, po::GetRequest>,
    ) -> ServiceResult<ServiceStream<po::Frames>> {
        let ids: Vec<Hash> = request.ids.iter().map(|id| hash(id)).collect();
        self.calls.lock().unwrap().push(ids.clone());
        if let Some(messages) = &self.get {
            return Response::ok(answer(messages.iter().cloned().map(Ok).collect()));
        }
        let mut message = po::Frames::default();
        for id in ids {
            match self.store.frame(id).await.unwrap() {
                Some(frame) => message.frames.push(frame),
                None => message.missing.push(id.as_bytes().to_vec()),
            }
        }
        Response::ok(answer(vec![Ok(message)]))
    }

    async fn expand(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, po::ExpandRequest>,
    ) -> ServiceResult<ServiceStream<po::Frames>> {
        if let Some(code) = self.expand_fails {
            return Response::ok(answer(vec![Err(ConnectError::new(code, "as told"))]));
        }
        if let Some(frames) = &self.expansion {
            let message = po::Frames {
                frames: frames.clone(),
                ..Default::default()
            };
            return Response::ok(answer(vec![Ok(message)]));
        }
        let store = ObjectStore::new(self.store.clone());
        let root = hash(request.root);
        urd_rpc::expanded(store, root, request.depth, request.contents_up_to).await
    }

    fn has(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, po::HasRequest>,
    ) -> impl Future<Output = ServiceResult<po::HasResponse>> + Send {
        std::future::ready(Err(ConnectError::unimplemented("not told")))
    }

    fn put(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, po::PutRequest>,
    ) -> impl Future<Output = ServiceResult<po::PutResponse>> + Send {
        std::future::ready(Err(ConnectError::unimplemented("not told")))
    }
}

/// A server whose service of objects is `scripted`, and the client of its objects.
async fn serve(env: &RealEnv, scripted: &Arc<Scripted>) -> (Server, ObjectsClient) {
    let repo = Arc::new(Fails::new(Error::Unknown(ChangesetId::of(b"x"))));
    let router = urd_rpc::router_with_objects(
        move |_: &str| Some(Arc::clone(&repo)),
        Arc::clone(scripted),
        &ServiceOptions::default(),
    );
    let server = Server::with_router(env, router).await;
    let client = server.client(env, "mono").objects();
    (server, client)
}

/// Every part of an answer, read to its end.
async fn all(mut answer: urd_rpc::Answer) -> Result<Vec<Part>, ObjectsError> {
    let mut parts = Vec::new();
    while let Some(part) = answer.next().await? {
        parts.push(part);
    }
    Ok(parts)
}

/// The frame of the content `bytes`, compressed.
fn compressed(bytes: &[u8]) -> Vec<u8> {
    let payload = frame::compress(bytes, 3, usize::MAX).unwrap();
    let mut out = Vec::new();
    frame::encode(
        &Frame {
            id: ObjectType::Content.hash(bytes),
            tag: ObjectType::Content.tag(),
            codec: Codec::Zstd,
            raw_len: u32::try_from(bytes.len()).unwrap(),
            payload: &payload,
        },
        &mut out,
    )
    .unwrap();
    out
}

/// The wrong answer an answer read to its end gives.
fn refusal(result: Result<Vec<Part>, ObjectsError>) -> BadAnswer {
    match result {
        Err(ObjectsError::BadAnswer(bad)) => bad,
        other => panic!("not refused: {other:?}"),
    }
}

#[test]
fn an_answer_comes_in_parts_of_about_eight_mebibytes_of_objects() {
    run(async {
        let env = RealEnv::new();
        // Twenty contents of a mebibyte each, in one message of the server.
        let contents: Vec<Vec<u8>> = (0..20_u8).map(|n| vec![n; 1 << 20]).collect();
        let ids: Vec<Hash> = contents
            .iter()
            .map(|bytes| ObjectType::Content.hash(bytes))
            .collect();
        let mut scripted = Scripted::new(MemObjects::new());
        scripted.get = Some(vec![po::Frames {
            frames: contents.iter().map(|bytes| compressed(bytes)).collect(),
            ..Default::default()
        }]);
        let scripted = Arc::new(scripted);
        let (server, client) = serve(&env, &scripted).await;
        let parts = all(client.get(&ids).await.unwrap()).await.unwrap();
        let sizes: Vec<usize> = parts.iter().map(|part| part.objects.len()).collect();
        assert_eq!(sizes, [8, 8, 4]);
        let given: Vec<&Vec<u8>> = parts
            .iter()
            .flat_map(|part| &part.objects)
            .map(|object| &object.bytes)
            .collect();
        assert_eq!(given, contents.iter().collect::<Vec<_>>());
        server.stop().await;
    });
}

#[test]
fn an_object_of_the_largest_size_comes_and_one_larger_is_refused() {
    run(async {
        let env = RealEnv::new();
        let largest = vec![5_u8; MAX_PAYLOAD_LEN as usize];
        let id = ObjectType::Content.hash(&largest);
        let mut scripted = Scripted::new(MemObjects::new());
        scripted.get = Some(vec![po::Frames {
            frames: vec![compressed(&largest)],
            ..Default::default()
        }]);
        let (server, client) = serve(&env, &Arc::new(scripted)).await;
        let parts = all(client.get(&[id]).await.unwrap()).await.unwrap();
        assert_eq!(parts[0].objects[0].bytes, largest);
        server.stop().await;
        drop(largest);

        // A frame that says its object is a byte larger, of an id asked for.
        let id = ObjectType::Content.hash(b"larger");
        let mut larger = Vec::new();
        frame::encode(
            &Frame {
                id,
                tag: ObjectType::Content.tag(),
                codec: Codec::Zstd,
                raw_len: MAX_PAYLOAD_LEN + 1,
                payload: b"not unpacked",
            },
            &mut larger,
        )
        .unwrap();
        let mut scripted = Scripted::new(MemObjects::new());
        scripted.get = Some(vec![po::Frames {
            frames: vec![larger],
            ..Default::default()
        }]);
        let (server, client) = serve(&env, &Arc::new(scripted)).await;
        let bad = refusal(all(client.get(&[id]).await.unwrap()).await);
        assert_eq!(
            bad,
            BadAnswer {
                id: Some(id),
                wrong: Wrong::Payload("too large".to_owned()),
            }
        );
        server.stop().await;
    });
}

#[test]
fn an_answer_that_leaves_out_an_object_asked_for_is_refused() {
    run(async {
        let env = RealEnv::new();
        let given = b"given".to_vec();
        let left = ObjectType::Content.hash(b"left out");
        let mut scripted = Scripted::new(MemObjects::new());
        scripted.get = Some(vec![po::Frames {
            frames: vec![compressed(&given)],
            ..Default::default()
        }]);
        let (server, client) = serve(&env, &Arc::new(scripted)).await;
        let ids = [ObjectType::Content.hash(&given), left];
        let bad = refusal(all(client.get(&ids).await.unwrap()).await);
        assert_eq!(
            bad,
            BadAnswer {
                id: Some(left),
                wrong: Wrong::LeftOut,
            }
        );
        server.stop().await;
    });
}

/// A root with the directories `a` and `b`, `a` with the directory `c`: their frames by
/// name, and the root's id.
fn nested() -> (BTreeMap<&'static str, Vec<u8>>, TreeId) {
    let file = |text: &[u8]| Entry::File {
        content: ContentId::of(text),
        size: text.len() as u64,
        kind: FileKind::Regular,
    };
    let mut frames = BTreeMap::new();
    let mut keep = |name: &'static str, tree: &Tree| {
        let id = tree.build(|object| {
            frames.insert(name, whole(object.hash, object.ty, &object.bytes));
        });
        Entry::Dir {
            tree: id,
            rollup: tree.rollup(),
        }
    };
    let mut c = Tree::default();
    c.entries.insert(Name::new("f").unwrap(), file(b"in c"));
    let mut a = Tree::default();
    a.entries.insert(Name::new("c").unwrap(), keep("c", &c));
    let mut b = Tree::default();
    b.entries.insert(Name::new("g").unwrap(), file(b"in b"));
    let mut root = Tree::default();
    root.entries.insert(Name::new("a").unwrap(), keep("a", &a));
    root.entries.insert(Name::new("b").unwrap(), keep("b", &b));
    let Entry::Dir { tree, .. } = keep("root", &root) else {
        unreachable!()
    };
    (frames, tree)
}

#[test]
fn an_expansion_that_gives_a_node_after_one_of_a_deeper_level_is_refused() {
    run(async {
        let env = RealEnv::new();
        let (frames, root) = nested();
        for (order, refused) in [
            (["root", "a", "b", "c"], None),
            (["root", "b", "a", "c"], None),
            (["root", "a", "c", "b"], Some("b")),
        ] {
            let mut scripted = Scripted::new(MemObjects::new());
            scripted.expansion = Some(order.iter().map(|name| frames[name].clone()).collect());
            let (server, client) = serve(&env, &Arc::new(scripted)).await;
            let answer = all(client.expand(root, None, None).await.unwrap()).await;
            match refused {
                None => assert_eq!(answer.unwrap().len(), 1, "{order:?}"),
                Some(name) => {
                    let bad = refusal(answer);
                    let (frame, _) = frame::decode(&frames[name]).unwrap();
                    assert_eq!((bad.id, bad.wrong), (Some(frame.id), Wrong::Order));
                }
            }
            server.stop().await;
        }
    });
}

/// The frames of an expansion in which two nodes name one tree, `x`, as of two types: a
/// directory names it as a directory, of the level below; then a sharded directory of its
/// own level names it as one of its shards. Then the frames of the nodes of that level, of
/// another directory below, `y`, and of `x`; and the root's id.
fn named_as_two_types() -> (Vec<Vec<u8>>, TreeId) {
    /// Builds `tree`, keeping the frames of its nodes in `frames`: its id, and its nodes.
    fn build(tree: &Tree, frames: &mut BTreeMap<Hash, Vec<u8>>) -> (TreeId, Vec<NewObject>) {
        let mut built = Vec::new();
        let id = tree.build(|object| built.push(object));
        for object in &built {
            frames.insert(object.hash, whole(object.hash, object.ty, &object.bytes));
        }
        (id, built)
    }
    let file = |n: usize| Entry::File {
        content: ContentId::of(&n.to_le_bytes()),
        size: 8,
        kind: FileKind::Regular,
    };
    let mut frames: BTreeMap<Hash, Vec<u8>> = BTreeMap::new();
    let dir = |id: TreeId, tree: &Tree| Entry::Dir {
        tree: id,
        rollup: tree.rollup(),
    };
    let mut x = Tree::default();
    x.entries.insert(Name::new("in-x").unwrap(), file(1));
    let (x_id, _) = build(&x, &mut frames);
    let mut y = Tree::default();
    y.entries.insert(Name::new("in-y").unwrap(), file(2));
    let (y_id, _) = build(&y, &mut frames);
    let mut d = Tree::default();
    d.entries.insert(Name::new("x").unwrap(), dir(x_id, &x));
    d.entries.insert(Name::new("y").unwrap(), dir(y_id, &y));
    let (d_id, _) = build(&d, &mut frames);
    // A large directory, cut into shards; its first shard's pointer then names `x`.
    let mut large = Tree::default();
    for n in 0..400 {
        large
            .entries
            .insert(Name::new(format!("f{n:03}")).unwrap(), file(n));
    }
    let (large_id, built) = build(&large, &mut frames);
    let TreeRoot::Sharded {
        level,
        mut pointers,
    } = TreeRoot::from_bytes(&built.last().unwrap().bytes).unwrap()
    else {
        panic!("a directory of 400 files is not cut into shards");
    };
    assert_eq!(built.last().unwrap().hash, large_id.hash());
    pointers[0].shard = TreeShardId::from_hash(x_id.hash());
    let shards: Vec<Hash> = pointers[1..]
        .iter()
        .map(|pointer| pointer.shard.hash())
        .collect();
    let t = TreeRoot::Sharded { level, pointers };
    let t_bytes = t.to_bytes();
    let t_id = TreeId::from_hash(ObjectType::Tree.hash(&t_bytes));
    frames.insert(t_id.hash(), whole(t_id.hash(), ObjectType::Tree, &t_bytes));
    let mut root = Tree::default();
    root.entries.insert(Name::new("d").unwrap(), dir(d_id, &d));
    root.entries.insert(
        Name::new("t").unwrap(),
        Entry::Dir {
            tree: t_id,
            rollup: t.rollup(),
        },
    );
    let (root_id, _) = build(&root, &mut frames);
    let mut order = vec![root_id.hash(), d_id.hash(), t_id.hash()];
    order.extend(shards);
    order.extend([y_id.hash(), x_id.hash()]);
    (order.iter().map(|id| frames[id].clone()).collect(), root_id)
}

#[test]
fn an_object_two_nodes_name_as_of_two_types_is_of_the_type_and_level_first_named() {
    run(async {
        let env = RealEnv::new();
        let (frames, root) = named_as_two_types();
        let mut scripted = Scripted::new(MemObjects::new());
        scripted.expansion = Some(frames.clone());
        let (server, client) = serve(&env, &Arc::new(scripted)).await;
        let parts = all(client.expand(root, None, None).await.unwrap())
            .await
            .unwrap();
        let given: usize = parts.iter().map(|part| part.objects.len()).sum();
        assert_eq!(given, frames.len());
        server.stop().await;
    });
}

#[test]
fn an_answer_cut_for_its_size_says_so_and_one_that_fails_otherwise_does_not() {
    run(async {
        let env = RealEnv::new();
        for (code, exhausted) in [
            (ErrorCode::ResourceExhausted, true),
            (ErrorCode::Internal, false),
            (ErrorCode::Unavailable, false),
        ] {
            let mut scripted = Scripted::new(MemObjects::new());
            scripted.expand_fails = Some(code);
            let (server, client) = serve(&env, &Arc::new(scripted)).await;
            let root = TreeId::from_hash(ObjectType::Tree.hash(b"a root"));
            let mut answer = client.expand(root, None, None).await.unwrap();
            assert!(!answer.exhausted());
            let failed = answer.next().await;
            assert!(
                matches!(failed, Err(ObjectsError::Remote(_))),
                "{code:?}: {failed:?}"
            );
            assert_eq!(answer.exhausted(), exhausted, "{code:?}");
            server.stop().await;
        }
    });
}

/// Every object of `made` that `store` holds, checked: whether it holds them all.
async fn holds_all<B: ObjectBackend>(store: &B, made: &Made) -> bool {
    for (id, (ty, bytes)) in &made.objects {
        match store.get(*id).await.unwrap() {
            Some(stored) => assert_eq!((&stored.ty, &stored.bytes), (ty, bytes), "{id}"),
            None => return false,
        }
    }
    true
}

/// A store that holds `made`.
async fn holding(made: &Made) -> MemObjects {
    let store = MemObjects::new();
    made.put_into(&store).await;
    store
}

#[test]
fn a_fetch_reads_the_trees_level_by_level_when_an_expansion_is_cut_for_its_size() {
    run(async {
        let env = RealEnv::new();
        let made = random_tree(
            3,
            Shape {
                depth: 2,
                width: 6,
                file: 2_000,
            },
        );
        let mut scripted = Scripted::new(holding(&made).await);
        scripted.expand_fails = Some(ErrorCode::ResourceExhausted);
        let (server, client) = serve(&env, &Arc::new(scripted)).await;
        let store = MemObjects::new();
        let fetched = client
            .fetch(made.root, &store, Trees::Expand)
            .await
            .unwrap();
        assert!(holds_all(&store, &made).await);
        // The expansion, a round a level of nodes, and one for the contents.
        assert_eq!(
            fetched.round_trips,
            1 + made.node_levels() + 1,
            "{fetched:?}"
        );
        server.stop().await;

        // An expansion that fails otherwise fails the fetch.
        let mut scripted = Scripted::new(holding(&made).await);
        scripted.expand_fails = Some(ErrorCode::Internal);
        let (server, client) = serve(&env, &Arc::new(scripted)).await;
        let store = MemObjects::new();
        let failed = client.fetch(made.root, &store, Trees::Expand).await;
        assert!(
            matches!(failed, Err(ObjectsError::Remote(Error::Transport(_)))),
            "{failed:?}"
        );
        assert_eq!(store.counts().objects, 0);
        server.stop().await;
    });
}

/// A tree of `n` files, each of `size` bytes, all different.
fn wide(n: usize, size: usize) -> Made {
    let mut made = Made::default();
    let mut tree = Tree::default();
    for i in 0..n {
        let mut bytes = format!("{i:08}").into_bytes();
        bytes.resize(size.max(8), b'.');
        let content = ContentId::of(&bytes);
        let entry = Entry::File {
            content,
            size: bytes.len() as u64,
            kind: FileKind::Regular,
        };
        tree.entries
            .insert(Name::new(format!("f{i:05}")).unwrap(), entry);
        made.contents.insert(content.hash(), bytes.len() as u64);
        made.objects
            .insert(content.hash(), (ObjectType::Content, bytes));
    }
    let mut nodes = Vec::new();
    made.root = tree.build(|object| nodes.push(object));
    for object in nodes {
        made.trees.insert(object.hash);
        made.objects.insert(object.hash, (object.ty, object.bytes));
    }
    made
}

#[test]
fn a_fetch_asks_for_contents_in_calls_of_at_most_a_call_s_ids_and_about_sixteen_mebibytes() {
    run(async {
        let env = RealEnv::new();
        for (made, calls) in [
            // More small contents than a call names.
            (wide(MAX_OBJECT_IDS + 4, 8), vec![4, MAX_OBJECT_IDS]),
            // Contents of 6 MiB: a call ends once it asks for 16 MiB or more.
            (wide(5, 6 << 20), vec![2, 3]),
        ] {
            let scripted = Arc::new(Scripted::new(holding(&made).await));
            let (server, client) = serve(&env, &scripted).await;
            let store = MemObjects::new();
            let fetched = client
                .fetch(made.root, &store, Trees::Expand)
                .await
                .unwrap();
            assert!(holds_all(&store, &made).await);
            assert_eq!(scripted.sizes(), calls, "{fetched:?}");
            server.stop().await;
        }
    });
}

#[test]
fn a_panic_on_the_way_of_a_fetch_is_the_caller_s() {
    run(async {
        let env = RealEnv::new();
        let made = random_tree(5, Shape::default());
        let scripted = Arc::new(Scripted::new(holding(&made).await));
        let (server, client) = serve(&env, &scripted).await;
        let store = Faulty::new(MemObjects::new());
        store.fail_when(Fault::Before, u64::MAX, |call| {
            assert!(
                !matches!(
                    call,
                    Call::Put {
                        ty: ObjectType::Content,
                        ..
                    }
                ),
                "a store that cannot take a content"
            );
            false
        });
        let fetch = client.fetch(made.root, &store, Trees::Expand);
        let ended = AssertUnwindSafe(fetch).catch_unwind().await;
        assert!(ended.is_err(), "not a panic: {:?}", ended.unwrap());
        server.stop().await;
    });
}

#[test]
fn what_the_errors_of_objects_say() {
    let id = ObjectType::Content.hash(b"x");
    let other = ObjectType::Content.hash(b"y");
    let wrongs = [
        (
            Wrong::Undecodable("why".to_owned()),
            "bytes that don't decode: why",
        ),
        (Wrong::NotAsked, "an object not asked for"),
        (Wrong::Repeated, "an object given twice"),
        (Wrong::Type, "an object of the wrong type"),
        (
            Wrong::Payload("why".to_owned()),
            "a payload that does not unpack: why",
        ),
        (Wrong::Hash, "bytes that don't hash to the id"),
        (
            Wrong::Node("why".to_owned()),
            "a node of a tree that does not read: why",
        ),
        (
            Wrong::Order,
            "a node of the trees out of the order of their levels",
        ),
        (Wrong::LeftOut, "an object neither given nor named missing"),
    ];
    for (wrong, text) in wrongs {
        assert_eq!(wrong.to_string(), text);
        let bad = BadAnswer {
            id: None,
            wrong: wrong.clone(),
        };
        assert_eq!(
            bad.to_string(),
            format!("the server gave a wrong answer: {text}")
        );
        let bad = BadAnswer {
            id: Some(id),
            wrong,
        };
        assert_eq!(
            bad.to_string(),
            format!("the server gave a wrong answer for {id}: {text}")
        );
    }
    let remote = Error::Unknown(ChangesetId::of(b"z"));
    let bad = BadAnswer {
        id: Some(id),
        wrong: Wrong::Hash,
    };
    let store = StoreError::InvalidKey { len: 0 };
    let errors = [
        (
            ObjectsError::Remote(remote.clone()),
            remote.to_string(),
            true,
        ),
        (ObjectsError::BadAnswer(bad.clone()), bad.to_string(), true),
        (
            ObjectsError::Missing(vec![id]),
            format!("the repository lacks the object {id}"),
            false,
        ),
        (
            ObjectsError::Missing(vec![id, other]),
            format!("the repository lacks 2 objects, {id} among them"),
            false,
        ),
        (
            ObjectsError::Missing(Vec::new()),
            "the repository lacks objects".to_owned(),
            false,
        ),
        (
            ObjectsError::Store(store.clone()),
            format!("the store fetched into failed: {store}"),
            true,
        ),
    ];
    for (error, text, caused) in errors {
        assert_eq!(error.to_string(), text);
        assert_eq!(
            error.source().map(ToString::to_string),
            caused.then(|| match &error {
                ObjectsError::Remote(error) => error.to_string(),
                ObjectsError::BadAnswer(bad) => bad.to_string(),
                ObjectsError::Store(error) => error.to_string(),
                _ => unreachable!(),
            }),
            "{text}"
        );
    }
}

/// The frame of an object of type `ty` whose payload, compressed, says it unpacks to `raw`
/// bytes: what a client weighs a call by, from the header alone.
fn claiming(ty: ObjectType, raw: u32) -> Vec<u8> {
    let mut out = Vec::new();
    frame::encode(
        &Frame {
            id: ty.hash(&raw.to_le_bytes()),
            tag: ty.tag(),
            codec: Codec::Zstd,
            raw_len: raw,
            payload: b"not unpacked",
        },
        &mut out,
    )
    .unwrap();
    out
}

#[test]
fn a_put_past_a_bound_never_leaves_the_client_and_one_at_it_does() {
    run(async {
        let env = RealEnv::new();
        // A server without a store of objects: a call that gets there is refused for that.
        let repo = Arc::new(Fails::new(Error::Unknown(ChangesetId::of(b"x"))));
        let server = Server::start(&env, vec![("mono", repo)]).await;
        let client = server.client(&env, "mono").objects();
        let sent = |result: Result<(), ObjectsError>| match result {
            Err(ObjectsError::Remote(Error::Transport(Transport { detail, .. }))) => {
                detail.contains("unimplemented")
            }
            _ => false,
        };
        let refused = |result: Result<(), ObjectsError>| match result {
            Err(ObjectsError::Remote(Error::Refused(refusal))) => refusal,
            other => panic!("not refused: {other:?}"),
        };
        assert!(sent(client.put(vec![Vec::new(); MAX_ITEMS]).await));
        assert_eq!(
            refused(client.put(vec![Vec::new(); MAX_ITEMS + 1]).await),
            Refusal::TooManyItems {
                count: MAX_ITEMS + 1,
                max: MAX_ITEMS,
            }
        );
        let half = u32::try_from(MAX_CALL_BYTES / 2).unwrap();
        let at = vec![
            claiming(ObjectType::Content, half),
            claiming(ObjectType::Chunk, half),
        ];
        assert!(sent(client.put(at).await));
        let past = vec![
            claiming(ObjectType::Content, half),
            claiming(ObjectType::Chunk, half + 1),
        ];
        assert_eq!(
            refused(client.put(past).await),
            Refusal::TooManyBytes {
                bytes: MAX_CALL_BYTES + 1,
                max: MAX_CALL_BYTES,
            }
        );
        server.stop().await;
    });
}

#[test]
fn the_server_refuses_a_put_past_a_bound_and_takes_one_at_it() {
    run(async {
        let env = RealEnv::new();
        let repo = Repo::new(env.clone()).await;
        let server = Server::with_objects(
            &env,
            vec![("mono", Arc::clone(&repo.engine), repo.objects.clone())],
        )
        .await;
        // A client of the generated code alone, which checks nothing before it sends.
        let connection = Http2Connection::lazy_plaintext(
            format!("http://127.0.0.1:{}", server.port).parse().unwrap(),
        )
        .shared(16);
        let config = ClientConfig::new(server.url("mono").parse().unwrap())
            .with_default_max_message_size(urd_rpc::MAX_MESSAGE_BYTES);
        let raw = po::ObjectsClient::new(connection, config);
        let put = |frames: Vec<Vec<u8>>| {
            let raw = raw.clone();
            async move {
                let request = po::PutRequest {
                    frames,
                    ..Default::default()
                };
                raw.put(request).await.map(|_| ())
            }
        };
        let refused = |result: Result<(), ConnectError>| {
            let error = result.unwrap_err();
            assert_eq!(error.code, ErrorCode::InvalidArgument, "{error:?}");
            error.message.unwrap_or_default()
        };
        // As many frames as a call takes, and one more.
        let frames: Vec<Vec<u8>> = (0..=MAX_ITEMS)
            .map(|n| {
                whole(
                    ObjectType::Content.hash(&n.to_le_bytes()),
                    ObjectType::Content,
                    &n.to_le_bytes(),
                )
            })
            .collect();
        put(frames[..MAX_ITEMS].to_vec()).await.unwrap();
        let message = refused(put(frames).await);
        assert!(message.contains("1025"), "{message}");
        // As many bytes as a call takes, and one more.
        let half = vec![0_u8; usize::try_from(MAX_CALL_BYTES / 2).unwrap()];
        let mut other = half.clone();
        other[0] = 1;
        put(vec![compressed(&half), compressed(&other)])
            .await
            .unwrap();
        other.push(2);
        let message = refused(put(vec![compressed(&half), compressed(&other)]).await);
        assert!(
            message.contains(&(MAX_CALL_BYTES + 1).to_string()),
            "{message}"
        );
        server.stop().await;
    });
}

/// A node of a list of file changes.
fn change_list() -> Vec<u8> {
    let changes: BTreeMap<_, FileChange> = (0..3_000)
        .map(|n| {
            (
                common::path(&format!("big/f{n:05}")),
                common::write(&common::content(n)),
            )
        })
        .collect();
    let mut nodes = Vec::new();
    let parent = ChangesetId::from_hash(ObjectType::Changeset.hash(b"a parent"));
    FileChanges::build(&[parent], &changes, |node| nodes.push(node.bytes)).unwrap();
    nodes.pop().unwrap()
}

#[test]
fn contents_and_lists_of_file_changes_are_put_through_the_repository_and_chunks_are_not() {
    run(async {
        let env = RealEnv::new();
        let marker = Error::Unknown(ChangesetId::of(b"through the repository"));
        let store = MemObjects::new();
        let server = Server::with_objects(
            &env,
            vec![("mono", Arc::new(Fails::new(marker.clone())), store.clone())],
        )
        .await;
        let client = server.client(&env, "mono").objects();
        let list = change_list();
        let list = whole(
            ObjectType::FileChangeList.hash(&list),
            ObjectType::FileChangeList,
            &list,
        );
        let content = compressed(b"a content");
        for frame in [list, content] {
            let answer = client.put(vec![frame]).await;
            assert_eq!(
                format!("{answer:?}"),
                format!("{:?}", Err::<(), _>(ObjectsError::Remote(marker.clone())))
            );
        }
        let chunk = b"a chunk".to_vec();
        let id = ObjectType::Chunk.hash(&chunk);
        client
            .put(vec![whole(id, ObjectType::Chunk, &chunk)])
            .await
            .unwrap();
        assert_eq!(store.get(id).await.unwrap().unwrap().bytes, chunk);
        server.stop().await;
    });
}
