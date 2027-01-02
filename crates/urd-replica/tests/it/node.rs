//! A store node: what it keeps survives a power cut once answered, a frame that fails its
//! check is refused, a repository never named is never made, and hints are kept and
//! handed back.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use crate::support::{Object, in_sim, node, repo};
use urd_env::sim::{CrashMode, DiskFaults, SimBuilder};
use urd_env::{Env, Fs};
use urd_local::Options;
use urd_meta::{MetaBackend as _, Txn, Write};
use urd_replica::{
    BoardTransport, Request, Response, StoreNode, StoreService, Switchboard, Transport,
};
use urd_store::{Namespace, Put, StoreError};
use urd_types::frame::{self, Codec, Frame};

/// A frame of `object`, whole.
fn whole(object: &Object) -> Arc<[u8]> {
    let frame = Frame {
        id: object.id,
        tag: object.ty.tag(),
        codec: Codec::None,
        raw_len: u32::try_from(object.bytes.len()).unwrap(),
        payload: &object.bytes,
    };
    let mut out = Vec::new();
    frame::encode(&frame, &mut out).unwrap();
    out.into()
}

/// The object a frame holds.
fn object_of(bytes: &[u8]) -> Vec<u8> {
    let (frame, _) = frame::decode(bytes).unwrap();
    frame.unpack().unwrap().into_owned()
}

/// Writes `objects` to node 1, each object then a record, until a call fails: notes in
/// `answered` each write whose object and record were both answered.
async fn write_until_cut(
    caller: BoardTransport,
    objects: Vec<Object>,
    answered: Rc<RefCell<Vec<usize>>>,
) {
    // Until the node is up.
    tokio::time::sleep(Duration::from_millis(2)).await;
    for (at, object) in objects.iter().enumerate() {
        let frames = vec![whole(object)];
        let ns = Namespace::PUBLIC.clone();
        let request = Request::Put {
            repo: repo(),
            ns,
            frames,
            hint: None,
        };
        let Ok(Response::Put(answers)) = caller.call(node(1), request).await else {
            break;
        };
        assert!(matches!(answers[..], [Ok(Put::Stored)]), "{answers:?}");
        let records = vec![(format!("key {at}").into_bytes(), vec![1])];
        let request = Request::SetRecords {
            repo: repo(),
            records,
            provisional: false,
        };
        if !matches!(
            caller.call(node(1), request).await,
            Ok(Response::Set(Ok(_)))
        ) {
            break;
        }
        answered.borrow_mut().push(at);
    }
}

/// Reads back from node 1 the objects and records of the writes `done`.
async fn read_back(reader: BoardTransport, objects: Vec<Object>, done: Vec<usize>) {
    tokio::time::sleep(Duration::from_millis(50)).await;
    let ids = done.iter().map(|&at| objects[at].id).collect();
    let request = Request::Get {
        repo: repo(),
        ns: Namespace::PUBLIC.clone(),
        ids,
    };
    let Ok(Response::Frames(frames)) = reader.call(node(1), request).await else {
        panic!("no answer");
    };
    for (frame, at) in frames.iter().zip(&done) {
        let frame = frame.as_ref().unwrap().as_ref();
        assert_eq!(
            frame.map(|f| object_of(f)),
            Some(objects[*at].bytes.clone()),
            "object {at}"
        );
    }
    let keys: Vec<Vec<u8>> = done
        .iter()
        .map(|at| format!("key {at}").into_bytes())
        .collect();
    let request = Request::GetRecords { repo: repo(), keys };
    let Ok(Response::Records(values)) = reader.call(node(1), request).await else {
        panic!("no answer");
    };
    for (value, at) in values.iter().zip(&done) {
        let value = value.as_ref().map(|held| held.value.as_slice());
        assert_eq!(value, Some(&[1][..]), "record {at}");
    }
}

#[test]
fn what_a_node_answered_survives_a_power_cut() {
    for mode in [CrashMode::Prefix, CrashMode::AnySubset] {
        let mut sim = SimBuilder::new(41)
            .duration(Duration::from_secs(600))
            .build();
        let board = Switchboard::new();
        let served = board.clone();
        sim.host("node", move |env| {
            let board = served.clone();
            async move {
                let store = StoreNode::open(env, node(1), Path::new("/n"), Options::default())
                    .await
                    .unwrap();
                urd_replica::serve(board.attach(node(1)), StoreService::new(store)).await;
                Ok(())
            }
        })
        .unwrap();
        let faults = DiskFaults {
            crash_mode: mode,
            ..DiskFaults::default()
        };
        sim.set_disk_faults("node", faults).unwrap();
        let objects: Vec<Object> = (0..20).map(|n| Object::numbered(n, 300)).collect();
        let answered: Rc<RefCell<Vec<usize>>> = Rc::default();
        let writer = write_until_cut(
            board.transport(node(100)),
            objects.clone(),
            answered.clone(),
        );
        sim.client("writer", move |_env| async move {
            writer.await;
            Ok(())
        })
        .unwrap();
        // Cut the power while the writer writes: once 8 writes were answered, in the next.
        while answered.borrow().len() < 8 {
            sim.step().unwrap();
        }
        sim.step().unwrap();
        let done = answered.borrow().clone();
        sim.crash("node").unwrap();
        board.detach(node(1));
        sim.restart("node").unwrap();
        let reader = read_back(board.transport(node(100)), objects, done);
        sim.client("reader", move |_env| async move {
            reader.await;
            Ok(())
        })
        .unwrap();
        sim.run().unwrap();
    }
}

#[test]
fn a_frame_whose_object_does_not_hash_to_its_id_is_refused() {
    in_sim(42, |env| async move {
        let store = StoreNode::open(env, node(1), Path::new("/n"), Options::default())
            .await
            .unwrap();
        let object = Object::numbered(1, 100);
        let mut wrong = whole(&Object::numbered(2, 100)).to_vec();
        // The frame of object 2, named as object 1, its checksum made again.
        let (frame, _) = frame::decode(&wrong).unwrap();
        let renamed = Frame {
            id: object.id,
            ..frame
        };
        let mut out = Vec::new();
        frame::encode(&renamed, &mut out).unwrap();
        wrong = out;
        let answers = store
            .put(
                &repo(),
                Namespace::PUBLIC,
                &[wrong.into(), whole(&object)],
                None,
            )
            .await
            .unwrap();
        assert!(
            matches!(answers[0], Err(StoreError::WrongId { .. })),
            "{:?}",
            answers[0]
        );
        assert!(matches!(answers[1], Ok(Put::Stored)), "{:?}", answers[1]);
        assert_eq!(
            store
                .has(&repo(), Namespace::PUBLIC, &[object.id])
                .await
                .unwrap(),
            [true]
        );
    });
}

#[test]
fn a_repository_never_written_is_never_made() {
    in_sim(43, |env| async move {
        let store = StoreNode::open(env.clone(), node(1), Path::new("/n"), Options::default())
            .await
            .unwrap();
        let id = Object::numbered(1, 10).id;
        let got = store.get(&repo(), Namespace::PUBLIC, &[id]).await.unwrap();
        assert!(matches!(got[..], [Ok(None)]), "{got:?}");
        assert_eq!(
            store.has(&repo(), Namespace::PUBLIC, &[id]).await.unwrap(),
            [false]
        );
        assert_eq!(
            store.records(&repo(), &[b"k".to_vec()]).await.unwrap(),
            [None]
        );
        assert_eq!(store.repositories().await.unwrap(), []);
        let made = env.fs().read_dir(&PathBuf::from("/n/repos")).unwrap();
        assert_eq!(made.len(), 0);
        store
            .set_records(&repo(), vec![(b"k".to_vec(), b"v".to_vec())], false)
            .await
            .unwrap();
        assert_eq!(store.repositories().await.unwrap(), [repo()]);
    });
}

#[test]
fn hints_are_kept_until_their_owner_takes_what_they_name() {
    in_sim(44, |env| async move {
        let board = Switchboard::new();
        let holder = StoreNode::open(env.clone(), node(1), Path::new("/h"), Options::default())
            .await
            .unwrap();
        let owner = StoreNode::open(env.clone(), node(2), Path::new("/o"), Options::default())
            .await
            .unwrap();
        let objects: Vec<Object> = (0..5).map(|n| Object::numbered(n, 200)).collect();
        let frames: Vec<Arc<[u8]>> = objects.iter().map(whole).collect();
        holder
            .put(&repo(), Namespace::PUBLIC, &frames, Some(node(2)))
            .await
            .unwrap();
        // A hint of a record, as an older version wrote them: records have none now.
        let local = holder.repository(&repo(), false).await.unwrap().unwrap();
        let mut old = b"hints/".to_vec();
        old.extend_from_slice(&2u64.to_be_bytes());
        old.push(b'r');
        old.extend_from_slice(&[5; 32]);
        let txn = Txn::new(Vec::new(), vec![Write::Put(old, b"a".to_vec())]);
        local.meta().txn(txn).await.unwrap();
        assert_eq!(
            holder
                .hints()
                .await
                .unwrap()
                .into_iter()
                .collect::<Vec<_>>(),
            [(node(2), 6)]
        );

        // The owner down: the hints of objects stay; the one of a record goes.
        let transport = board.transport(node(1));
        let passed = holder.hand_off(&transport).await.unwrap();
        assert_eq!(
            (passed.handed, passed.kept, passed.gone),
            (0, 5, 1),
            "{passed:?}"
        );
        assert_eq!(holder.hints().await.unwrap().values().sum::<u64>(), 5);

        // The owner up: it takes them, and the hints go.
        tokio::spawn(urd_replica::serve(
            board.attach(node(2)),
            StoreService::new(owner.clone()),
        ));
        let passed = holder.hand_off(&transport).await.unwrap();
        assert_eq!((passed.handed, passed.kept), (5, 0), "{passed:?}");
        assert!(holder.hints().await.unwrap().is_empty());
        let ids: Vec<_> = objects.iter().map(|o| o.id).collect();
        assert_eq!(
            owner.has(&repo(), Namespace::PUBLIC, &ids).await.unwrap(),
            [true; 5]
        );
        // The holder keeps its own copies.
        assert_eq!(
            holder.has(&repo(), Namespace::PUBLIC, &ids).await.unwrap(),
            [true; 5]
        );
    });
}
