//! The service of objects: `Get` gives each object asked once, as its frame, in parts of
//! about a mebibyte of frames, and names the ones the repository lacks; `Expand` gives
//! every node under a root, each after the node that names it, down to a depth, with the
//! contents up to a size, and refuses to name more objects than it gives; `Has` gives a bit
//! per id, each at its place; `Put` stores
//! contents, chunks and nodes of lists of file changes, and refuses
//! anything else, or any frame that is not the object it names, storing nothing of the
//! call. The client checks every frame it is given, and refuses one that is not what it
//! asked for, naming it.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use crate::common;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use common::trees::{Made, Shape, Spoil, Tampered, random_tree, whole};
use common::{Repo, Scratch, Server, content, run};
use urd_engine::{Engine, Error, RepoApi, TransportKind};
use urd_env::{Env, Net, RealEnv};
use urd_rpc::{MAX_OBJECT_IDS, ObjectsClient, ObjectsError, Part, Protocol, Wrong};
use urd_store::ObjectBackend;
use urd_types::Hash;
use urd_types::changeset::{FileChange, FileChanges};
use urd_types::frame::{self, Codec, Frame};
use urd_types::id::{ChangesetId, ContentId, TreeId};
use urd_types::object::{Object as _, ObjectType};
use urd_types::path::RepoPath;

/// A repository `mono` served with its store of objects, which holds `made`.
struct Served {
    env: RealEnv,
    repo: Repo<RealEnv>,
    server: Server,
}

impl Served {
    async fn start(made: &Made) -> Self {
        let env = RealEnv::new();
        let repo = Repo::new(env.clone()).await;
        made.put_into(&repo.objects).await;
        let server = Server::with_objects(
            &env,
            vec![("mono", Arc::clone(&repo.engine), repo.objects.clone())],
        )
        .await;
        Self { env, repo, server }
    }

    fn objects(&self) -> ObjectsClient {
        self.server.client(&self.env, "mono").objects()
    }
}

/// A tree of a few hundred objects.
fn sample() -> Made {
    random_tree(
        7,
        Shape {
            depth: 2,
            width: 6,
            file: 2_000,
        },
    )
}

/// Every part of an answer, read to its end.
async fn all(mut answer: urd_rpc::Answer) -> Result<Vec<Part>, ObjectsError> {
    let mut parts = Vec::new();
    while let Some(part) = answer.next().await? {
        parts.push(part);
    }
    Ok(parts)
}

/// Objects by id: their types and their bytes.
type Objects = BTreeMap<Hash, (ObjectType, Vec<u8>)>;

/// The objects of `parts`, by id, each once; and the ids named missing.
fn gathered(parts: &[Part]) -> (Objects, Vec<Hash>) {
    let mut objects = BTreeMap::new();
    let mut missing = Vec::new();
    for part in parts {
        for object in &part.objects {
            let before = objects.insert(object.id, (object.ty, object.bytes.clone()));
            assert!(before.is_none(), "{} given twice", object.id);
        }
        missing.extend_from_slice(&part.missing);
    }
    (objects, missing)
}

#[test]
fn get_gives_each_object_asked_once_and_names_the_ones_the_repository_lacks() {
    run(async {
        let made = sample();
        let served = Served::start(&made).await;
        let absent = ObjectType::Content.hash(b"absent");
        let mut ids: Vec<Hash> = made.objects.keys().copied().collect();
        ids.push(absent);
        // An id asked twice is answered once.
        ids.push(made.root.hash());
        for protocol in [Protocol::Connect, Protocol::Grpc, Protocol::GrpcWeb] {
            let client = served
                .server
                .client(&served.env, "mono")
                .with_protocol(protocol)
                .objects();
            let parts = all(client.get(&ids).await.unwrap()).await.unwrap();
            let (objects, missing) = gathered(&parts);
            assert_eq!(objects, made.objects, "{protocol:?}");
            assert_eq!(missing, [absent], "{protocol:?}");
        }
        // Nothing asked: an answer of no part.
        let none = all(served.objects().get(&[]).await.unwrap()).await.unwrap();
        assert!(none.is_empty(), "{none:?}");
        served.server.stop().await;
    });
}

#[test]
fn get_of_more_ids_than_a_call_takes_is_refused() {
    run(async {
        let served = Served::start(&sample()).await;
        let ids: Vec<Hash> = (0..=MAX_OBJECT_IDS)
            .map(|n| ObjectType::Content.hash(&n.to_le_bytes()))
            .collect();
        let refused = served.objects().get(&ids).await.err().unwrap();
        assert!(
            matches!(&refused, ObjectsError::Remote(Error::Refused(_))),
            "{refused:?}"
        );
        assert!(served.objects().has(&ids).await.is_err());
        // At the bound, the call goes through.
        let parts = all(served.objects().get(&ids[..MAX_OBJECT_IDS]).await.unwrap())
            .await
            .unwrap();
        assert_eq!(gathered(&parts).1.len(), MAX_OBJECT_IDS);
        served.server.stop().await;
    });
}

#[test]
fn has_gives_a_bit_per_id_in_their_order() {
    run(async {
        let made = sample();
        let served = Served::start(&made).await;
        let mut ids = Vec::new();
        let mut expected = Vec::new();
        for (n, id) in made.objects.keys().enumerate() {
            ids.push(*id);
            expected.push(true);
            if n % 3 == 0 {
                ids.push(ObjectType::Tree.hash(&n.to_le_bytes()));
                expected.push(false);
            }
        }
        assert_eq!(served.objects().has(&ids).await.unwrap(), expected);
        assert_eq!(served.objects().has(&[]).await.unwrap(), Vec::<bool>::new());
        // One held among many that are not, at each place.
        let held = *made.objects.keys().next().unwrap();
        for place in 0..20 {
            let mut ids: Vec<Hash> = (0..20_u8).map(|n| ObjectType::Content.hash(&[n])).collect();
            ids[place] = held;
            let bits = served.objects().has(&ids).await.unwrap();
            let expected: Vec<bool> = (0..20).map(|n| n == place).collect();
            assert_eq!(bits, expected, "{place}");
        }
        served.server.stop().await;
    });
}

#[test]
fn an_answer_comes_in_parts_of_about_a_mebibyte_of_frames() {
    run(async {
        let made = random_tree(
            9,
            Shape {
                depth: 2,
                width: 8,
                file: 40_000,
            },
        );
        let served = Served::start(&made).await;
        let ids: Vec<Hash> = made.objects.keys().copied().collect();
        let parts = all(served.objects().get(&ids).await.unwrap())
            .await
            .unwrap();
        assert!(parts.len() > 1, "{} parts", parts.len());
        for (n, part) in parts.iter().enumerate() {
            let sizes: Vec<usize> = part
                .objects
                .iter()
                .map(|object| object.frame.len())
                .collect();
            let (last, before) = sizes.split_last().unwrap();
            let before: usize = before.iter().sum();
            // A part ends once it holds a mebibyte: the last part may hold less.
            assert!(before < urd_rpc::PART_BYTES, "part {n}: {sizes:?}");
            if n + 1 < parts.len() {
                assert!(before + last >= urd_rpc::PART_BYTES, "part {n}: {sizes:?}");
            }
        }
        served.server.stop().await;
    });
}

/// The ids of `parts` in the order they came, checking that each node came after the node
/// that names it.
fn in_order(made: &Made, parts: &[Part]) -> Vec<Hash> {
    let mut seen = BTreeSet::from([made.root.hash()]);
    let mut order = Vec::new();
    for object in parts.iter().flat_map(|part| &part.objects) {
        assert!(
            seen.contains(&object.id),
            "{} came before the node that names it",
            object.id
        );
        order.push(object.id);
        // What a node names may come after it.
        if matches!(object.ty, ObjectType::Tree | ObjectType::TreeShard) {
            seen.extend(made.names(object.id));
        }
    }
    order
}

#[test]
fn expand_gives_every_node_after_the_node_that_names_it_down_to_a_depth() {
    run(async {
        let made = random_tree(
            11,
            Shape {
                depth: 3,
                width: 6,
                file: 2_000,
            },
        );
        let served = Served::start(&made).await;
        let client = served.objects();
        for depth in [None, Some(0), Some(1), Some(2)] {
            for contents in [None, Some(0), Some(500), Some(u64::MAX)] {
                let answer = client.expand(made.root, depth, contents).await.unwrap();
                let parts = all(answer).await.unwrap();
                let order = in_order(&made, &parts);
                let (objects, missing) = gathered(&parts);
                assert_eq!(missing, []);
                let expected = made.closure(depth, contents);
                let got: BTreeSet<Hash> = objects.keys().copied().collect();
                assert_eq!(got, expected, "depth {depth:?}, contents {contents:?}");
                // The same request, the same answer, in the same order.
                let again = all(client.expand(made.root, depth, contents).await.unwrap())
                    .await
                    .unwrap();
                assert_eq!(in_order(&made, &again), order);
            }
        }
        served.server.stop().await;
    });
}

#[test]
fn expand_of_more_objects_than_an_expansion_gives_is_refused_for_its_size() {
    use futures_util::StreamExt as _;
    use urd_types::changeset::FileKind;
    use urd_types::path::Name;
    use urd_types::tree::{Entry, Tree};

    run(async {
        // A directory of as many files as an expansion gives, each of contents of its own,
        // which the store need not hold: they are counted as they are named, before any is
        // read.
        let mut tree = Tree::default();
        for n in 0..urd_rpc::MAX_EXPANDED {
            tree.entries.insert(
                Name::new(format!("f{n:06}")).unwrap(),
                Entry::File {
                    content: ContentId::of(&n.to_le_bytes()),
                    size: 8,
                    kind: FileKind::Regular,
                },
            );
        }
        let store = urd_store::MemObjects::new();
        let mut built = Vec::new();
        let root = tree.build(|object| built.push(object));
        for object in built {
            store
                .put(object.ty, object.hash, object.bytes)
                .await
                .unwrap();
        }
        let objects = urd_rpc::ObjectStore::new(store);
        let mut answer = urd_rpc::expanded(objects, root.hash(), None, Some(u64::MAX))
            .await
            .unwrap()
            .body;
        let mut refused = None;
        while let Some(frames) = answer.next().await {
            if let Err(error) = frames {
                refused = Some(error);
                break;
            }
        }
        let error = refused.expect("an expansion past its size given whole");
        assert_eq!(
            error.code,
            connectrpc::ErrorCode::ResourceExhausted,
            "{error:?}"
        );
    });
}

#[test]
fn expand_of_a_root_the_repository_lacks_names_it_and_of_a_content_is_refused() {
    run(async {
        let made = sample();
        let served = Served::start(&made).await;
        let client = served.objects();
        let absent = TreeId::from_hash(ObjectType::Tree.hash(b"absent"));
        let parts = all(client.expand(absent, None, None).await.unwrap())
            .await
            .unwrap();
        let (objects, missing) = gathered(&parts);
        assert!(objects.is_empty());
        assert_eq!(missing, [absent.hash()]);

        let content = *made.contents.keys().next().unwrap();
        let refused = match client.expand(TreeId::from_hash(content), None, None).await {
            Ok(answer) => all(answer).await.err().unwrap(),
            Err(error) => error,
        };
        assert!(
            matches!(
                &refused,
                ObjectsError::Remote(Error::Transport(transport))
                    if transport.kind == TransportKind::Rejected
            ),
            "{refused:?}"
        );
        served.server.stop().await;
    });
}

/// A node of a list of file changes, and its bytes.
fn change_list() -> Vec<u8> {
    let changes: BTreeMap<RepoPath, FileChange> = (0..3_000)
        .map(|n| {
            (
                common::path(&format!("big/f{n:05}")),
                common::write(&content(n)),
            )
        })
        .collect();
    let mut nodes = Vec::new();
    let parent = ChangesetId::from_hash(ObjectType::Changeset.hash(b"a parent"));
    FileChanges::build(&[parent], &changes, |node| nodes.push(node.bytes)).unwrap();
    nodes.pop().unwrap()
}

/// The frame of `bytes` as an object of type `ty`, compressed.
fn compressed(ty: ObjectType, bytes: &[u8]) -> Vec<u8> {
    let payload = frame::compress(bytes, 3, usize::MAX).unwrap();
    let mut out = Vec::new();
    frame::encode(
        &Frame {
            id: ty.hash(bytes),
            tag: ty.tag(),
            codec: Codec::Zstd,
            raw_len: u32::try_from(bytes.len()).unwrap(),
            payload: &payload,
        },
        &mut out,
    )
    .unwrap();
    out
}

#[test]
fn put_stores_contents_chunks_and_nodes_of_lists_of_file_changes() {
    run(async {
        let served = Served::start(&Made::default()).await;
        let client = served.objects();
        let content = b"some contents\n".repeat(50);
        let chunk = b"a chunk of a large file".to_vec();
        let list = change_list();
        let frames = vec![
            whole(
                ObjectType::Content.hash(&content),
                ObjectType::Content,
                &content,
            ),
            compressed(ObjectType::Chunk, &chunk),
            whole(
                ObjectType::FileChangeList.hash(&list),
                ObjectType::FileChangeList,
                &list,
            ),
        ];
        client.put(frames.clone()).await.unwrap();
        let store = &served.repo.objects;
        for (ty, bytes) in [
            (ObjectType::Content, &content),
            (ObjectType::Chunk, &chunk),
            (ObjectType::FileChangeList, &list),
        ] {
            let stored = store.get(ty.hash(bytes)).await.unwrap().unwrap();
            assert_eq!((stored.ty, &stored.bytes), (ty, bytes));
        }
        // A content put so has its info, as one put through the repository.
        let info = served
            .repo
            .engine
            .content_infos(&[ContentId::of(&content)])
            .await
            .unwrap();
        assert_eq!(info[0].as_ref().unwrap().size, content.len() as u64);
        // Again: nothing more is stored.
        let before = served.repo.counts();
        client.put(frames).await.unwrap();
        assert_eq!(served.repo.counts(), before);
        served.server.stop().await;
    });
}

#[test]
fn put_refuses_a_wrong_frame_a_tree_or_a_changeset_and_stores_nothing_of_the_call() {
    run(async {
        let made = sample();
        let served = Served::start(&Made::default()).await;
        let client = served.objects();
        let good = b"good contents".to_vec();
        let good_frame = whole(ObjectType::Content.hash(&good), ObjectType::Content, &good);
        let other_bytes = whole(
            ObjectType::Content.hash(b"one thing"),
            ObjectType::Content,
            b"another thing",
        );
        let changeset = common::changeset(&[], BTreeMap::new(), 0).to_bytes();
        let bad = [
            ("a hash that is not its id", other_bytes),
            ("a tree", made.frame(made.root.hash())),
            (
                "a changeset",
                whole(
                    ObjectType::Changeset.hash(&changeset),
                    ObjectType::Changeset,
                    &changeset,
                ),
            ),
            ("garbage", b"not a frame".to_vec()),
            (
                "a node of a list of file changes that is not one",
                whole(
                    ObjectType::FileChangeList.hash(b"x"),
                    ObjectType::FileChangeList,
                    b"x",
                ),
            ),
        ];
        let before = served.repo.counts();
        for (what, frame) in bad {
            let refused = client
                .put(vec![good_frame.clone(), frame])
                .await
                .err()
                .unwrap_or_else(|| panic!("{what} taken"));
            assert!(
                matches!(&refused, ObjectsError::Remote(_)),
                "{what}: {refused:?}"
            );
            assert_eq!(served.repo.counts(), before, "{what}: something stored");
        }
        served.server.stop().await;
    });
}

#[test]
fn a_server_without_a_store_of_objects_answers_that_it_has_none() {
    run(async {
        let env = RealEnv::new();
        let repo = Repo::new(env.clone()).await;
        let server = Server::start(&env, vec![("mono", Arc::clone(&repo.engine))]).await;
        let client = server.client(&env, "mono").objects();
        let refused = client.has(&[ObjectType::Content.hash(b"x")]).await;
        assert!(
            matches!(&refused, Err(ObjectsError::Remote(Error::Transport(transport)))
                if transport.detail.contains("unimplemented")),
            "{refused:?}"
        );
        server.stop().await;
    });
}

#[test]
fn the_client_refuses_a_frame_that_is_not_the_object_asked_for_and_names_it() {
    run(async {
        let made = sample();
        let env = RealEnv::new();
        let repo = Repo::new(env.clone()).await;
        made.put_into(&repo.objects).await;
        let contents: Vec<Hash> = made.contents.keys().copied().take(3).collect();
        let spoilt = BTreeMap::from([
            (contents[0], Spoil::Hash),
            (contents[1], Spoil::OtherId),
            (contents[2], Spoil::Garbage),
        ]);
        let store = Tampered {
            inner: repo.objects.clone(),
            spoilt: Arc::new(spoilt),
        };
        let server =
            Server::with_objects(&env, vec![("mono", Arc::clone(&repo.engine), store)]).await;
        let client = server.client(&env, "mono").objects();
        let refusal = |result: Result<Vec<Part>, ObjectsError>| match result {
            Err(ObjectsError::BadAnswer(bad)) => bad,
            other => panic!("not refused: {other:?}"),
        };
        let bad = refusal(all(client.get(&[contents[0]]).await.unwrap()).await);
        assert_eq!((bad.id, bad.wrong), (Some(contents[0]), Wrong::Hash));
        let bad = refusal(all(client.get(&[contents[1]]).await.unwrap()).await);
        assert_eq!(bad.wrong, Wrong::NotAsked);
        assert_ne!(bad.id, Some(contents[1]));
        let bad = refusal(all(client.get(&[contents[2]]).await.unwrap()).await);
        assert!(matches!(bad.wrong, Wrong::Undecodable(_)), "{bad:?}");
        // An expansion that comes to a spoilt content refuses it as well.
        let refused = all(client
            .expand(made.root, None, Some(u64::MAX))
            .await
            .unwrap())
        .await;
        assert!(
            matches!(refused, Err(ObjectsError::BadAnswer(_))),
            "{refused:?}"
        );
        // The good ones still come.
        let good: Vec<Hash> = made.contents.keys().copied().skip(3).collect();
        let parts = all(client.get(&good).await.unwrap()).await.unwrap();
        assert_eq!(gathered(&parts).0.len(), good.len());
        server.stop().await;
    });
}

/// The body of the answer to a Connect call of `Get` for `ids` on `mono` at `port`, read
/// as it came, over HTTP/1.1.
async fn raw_get(env: &RealEnv, port: u16, ids: &[Hash]) -> Vec<u8> {
    use buffa::Message as _;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let request = urd_proto::objects::v1::GetRequest {
        ids: ids.iter().map(|id| id.as_bytes().to_vec()).collect(),
        ..Default::default()
    }
    .encode_to_vec();
    let mut body = vec![0];
    body.extend_from_slice(&u32::try_from(request.len()).unwrap().to_be_bytes());
    body.extend_from_slice(&request);
    let mut stream = env.net().connect("127.0.0.1", port).await.unwrap();
    let head = format!(
        "POST /mono/urd.objects.v1.Objects/Get HTTP/1.1\r\nHost: localhost\r\n\
         Content-Type: application/connect+proto\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.write_all(&body).await.unwrap();
    let mut answer = Vec::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        stream.read_to_end(&mut answer),
    )
    .await
    .unwrap()
    .unwrap();
    answer
}

#[test]
fn frames_go_out_as_the_store_holds_them_compressed_or_not() {
    run(async {
        let made = sample();
        let env = RealEnv::new();
        let scratch = Scratch::new();
        let options = urd_local::Options::default().with_defer(true);
        let local = urd_local::Local::init(env.clone(), &scratch.dir, options)
            .await
            .unwrap();
        made.put_into(&local).await;
        let repo = Repo::new(env.clone()).await;
        let server = Server::with_objects(
            &env,
            vec![("mono", Arc::clone(&repo.engine), local.clone())],
        )
        .await;
        let ids: Vec<Hash> = made.objects.keys().copied().collect();
        let answer = raw_get(&env, server.port, &ids).await;
        // Every frame in the bytes of the answer.
        let mut sent = BTreeSet::new();
        let mut at = 0;
        while let Some(found) = answer[at..].windows(4).position(|w| w == frame::MAGIC) {
            at += found;
            match frame::decode(&answer[at..]) {
                Ok((_, used)) => {
                    sent.insert(answer[at..at + used].to_vec());
                    at += used;
                }
                Err(_) => at += 1,
            }
        }
        let mut codecs = BTreeSet::new();
        for id in &ids {
            let held = local.frame(*id).await.unwrap().unwrap();
            codecs.insert(format!("{:?}", frame::decode(&held).unwrap().0.codec));
            assert!(
                sent.contains(&held),
                "the frame of {id} is not sent as the store holds it"
            );
        }
        assert_eq!(codecs.len(), 2, "{codecs:?}");
        // And the client reads them back, decompressed and checked.
        let client = server.client(&env, "mono").objects();
        let parts = all(client.get(&ids).await.unwrap()).await.unwrap();
        assert_eq!(gathered(&parts).0, made.objects);
        server.stop().await;
        local.close().await.unwrap();
    });
}

#[test]
fn a_content_put_compressed_is_kept_in_the_frame_it_came_in() {
    run(async {
        let env = RealEnv::new();
        let scratch = Scratch::new();
        let local =
            urd_local::Local::init(env.clone(), &scratch.dir, urd_local::Options::default())
                .await
                .unwrap();
        let meta = local.meta().clone();
        let (engine, _) = Engine::init(env.clone(), local.clone(), meta)
            .await
            .unwrap();
        let engine = Arc::new(engine);
        let server =
            Server::with_objects(&env, vec![("mono", Arc::clone(&engine), local.clone())]).await;
        // Compressed at a level the store would not choose: kept, it is these bytes.
        let content: Vec<u8> = (0..4_000_u64)
            .flat_map(|n| format!("line {n}: {}\n", n.wrapping_mul(7_919) % 1_009).into_bytes())
            .collect();
        let id = ContentId::of(&content);
        let payload = frame::compress(&content, 19, usize::MAX).unwrap();
        assert_ne!(
            Some(&payload),
            frame::compress(&content, 3, usize::MAX).as_ref(),
            "the store's own level gives the same bytes: the test proves nothing"
        );
        let sent = {
            let mut out = Vec::new();
            frame::encode(
                &Frame {
                    id: id.hash(),
                    tag: ObjectType::Content.tag(),
                    codec: Codec::Zstd,
                    raw_len: u32::try_from(content.len()).unwrap(),
                    payload: &payload,
                },
                &mut out,
            )
            .unwrap();
            out
        };
        let client = server.client(&env, "mono").objects();
        client.put(vec![sent.clone()]).await.unwrap();
        assert_eq!(local.frame(id.hash()).await.unwrap(), Some(sent));
        // With its info and its alias, as a content put through the repository.
        let info = engine.content_infos(&[id]).await.unwrap()[0].unwrap();
        assert_eq!(info.size, content.len() as u64);
        let git = info.git.unwrap();
        assert_eq!(
            engine.contents_of_git_blobs(&[git]).await.unwrap(),
            vec![Some(id)]
        );
        server.stop().await;
        local.close().await.unwrap();
    });
}
