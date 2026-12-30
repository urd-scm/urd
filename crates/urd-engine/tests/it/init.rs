//! Making the state of a repository, and opening it.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use crate::common;

use common::{Clock, EPOCH_MILLIS, Repo, default_ws, dump, run};
use urd_engine::state::{Cause, Move, encode_head};
use urd_engine::{Engine, Initialised, OpenError, RepoApi, Workspace};
use urd_meta::{Cond, MemMeta, MetaBackend, Outcome, Txn, Write, append_key};
use urd_store::MemObjects;

#[test]
fn init_writes_the_format_the_default_workspace_and_its_first_move() {
    run(async {
        let repo = Repo::new().await;
        // The first transaction of the store has revision 1.
        let made = Move {
            before: None,
            after: None,
            millis: EPOCH_MILLIS,
            cause: Cause::Made,
            by: None,
            previous: None,
        };
        assert_eq!(
            repo.dump().await,
            [
                (b"engine/format".to_vec(), b"1".to_vec(), 1),
                (b"ws/default".to_vec(), vec![0xa0], 1),
                (append_key(b"wslog/default/", 1), made.encode(), 1),
            ]
        );
        assert_eq!(
            repo.engine.workspace(&default_ws()).await.unwrap(),
            Some(Workspace {
                head: None,
                version: 1
            })
        );
    });
}

#[test]
fn init_again_changes_nothing_and_says_it_was_there() {
    run(async {
        let repo = Repo::new().await;
        let before = repo.dump().await;
        repo.clock.set(EPOCH_MILLIS + 1000);
        let (engine, found) =
            Engine::init(repo.clock.clone(), repo.objects.clone(), repo.meta.clone())
                .await
                .unwrap();
        assert_eq!(found, Initialised::WasThere);
        assert_eq!(repo.dump().await, before);
        assert_eq!(
            engine.workspace(&default_ws()).await.unwrap(),
            Some(Workspace {
                head: None,
                version: 1
            })
        );
    });
}

#[test]
fn open_finds_what_init_made() {
    run(async {
        let repo = Repo::new().await;
        let engine = Engine::open(repo.clock.clone(), repo.objects.clone(), repo.meta.clone())
            .await
            .unwrap();
        assert_eq!(
            engine.workspace(&default_ws()).await.unwrap(),
            Some(Workspace {
                head: None,
                version: 1
            })
        );
    });
}

#[test]
fn open_on_empty_stores_says_they_are_not_initialised_and_writes_nothing() {
    run(async {
        let meta = MemMeta::new();
        let opened = Engine::open(Clock::new(), MemObjects::new(), meta.clone()).await;
        assert!(matches!(opened.unwrap_err(), OpenError::NotInitialised));
        assert_eq!(dump(&meta).await, []);
    });
}

/// The format found, in `error`, which must say the format is unknown.
fn unknown(error: OpenError) -> Vec<u8> {
    match error {
        OpenError::UnknownFormat { found } => found,
        other => panic!("not an unknown format: {other:?}"),
    }
}

async fn put_format(meta: &MemMeta, value: &[u8]) {
    let txn = Txn::new(
        vec![Cond::Absent(b"engine/format".to_vec())],
        vec![Write::Put(b"engine/format".to_vec(), value.to_vec())],
    );
    assert!(matches!(
        meta.txn(txn).await.unwrap(),
        Outcome::Committed { .. }
    ));
}

#[test]
fn another_format_is_refused_with_what_was_found_by_open_and_by_init() {
    run(async {
        let meta = MemMeta::new();
        put_format(&meta, b"2").await;
        let before = dump(&meta).await;
        let opened = Engine::open(Clock::new(), MemObjects::new(), meta.clone()).await;
        assert_eq!(unknown(opened.unwrap_err()), b"2");
        let made = Engine::init(Clock::new(), MemObjects::new(), meta.clone()).await;
        let error = made.unwrap_err();
        assert_eq!(
            error.to_string(),
            "the state of the engine is of an unknown format, \"2\""
        );
        assert_eq!(unknown(error), b"2");
        assert_eq!(dump(&meta).await, before);
    });
}

#[test]
fn a_format_is_its_exact_bytes() {
    run(async {
        // Each starts like format 1, or is it with a byte more or less: none is format 1.
        for value in [&b"10"[..], b"1 ", b"1\0", b" 1", b""] {
            let meta = MemMeta::new();
            put_format(&meta, value).await;
            let opened = Engine::open(Clock::new(), MemObjects::new(), meta.clone()).await;
            assert_eq!(unknown(opened.unwrap_err()), value, "{value:?}");
            let made = Engine::init(Clock::new(), MemObjects::new(), meta).await;
            assert_eq!(unknown(made.unwrap_err()), value, "{value:?}");
        }
    });
}

#[test]
fn an_unknown_format_is_cut_to_64_bytes() {
    run(async {
        let meta = MemMeta::new();
        put_format(&meta, &[b'x'; 100]).await;
        let opened = Engine::open(Clock::new(), MemObjects::new(), meta).await;
        assert_eq!(unknown(opened.unwrap_err()), [b'x'; 64]);
    });
}

#[test]
fn a_clock_before_the_epoch_is_written_as_a_negative_time() {
    run(async {
        let (clock, meta) = (Clock::new(), MemMeta::new());
        clock.set(-1500);
        Engine::init(clock, MemObjects::new(), meta.clone())
            .await
            .unwrap();
        let state = dump(&meta).await;
        let made = Move {
            before: None,
            after: None,
            millis: -1500,
            cause: Cause::Made,
            by: None,
            previous: None,
        };
        assert_eq!(state[2].1, made.encode());
        assert_eq!(state[1].1, encode_head(None));
    });
}
