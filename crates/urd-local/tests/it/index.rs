//! The index of the store of objects, kept in the repository's metadata store: an opening
//! after a clean close reads no frame and writes nothing to the store of objects, one after
//! a crash reads only what follows the index's mark, and a reading after a crash finds the
//! repair wrote the index.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use support::{Machine, Object, init, mark, open, repo};
use urd_env::sim::SimEnv;
use urd_local::{Local, OBJECT_INDEX_PREFIX, Options};
use urd_meta::{KeyRange, MetaBackend};
use urd_store::{ObjectBackend, Stored};

/// The disk events between the marks `from` and `to`.
fn between(machine: &Machine, from: &str, to: &str) -> Vec<String> {
    let events = machine.disk_events(0);
    let at = |name: &str| support::find(&events, 0, &format!("create_dir_all {name}")).unwrap();
    events[at(from)..at(to)].to_vec()
}

/// The events of `events` that change or wait on the store of objects.
fn object_writes(events: &[String]) -> Vec<String> {
    let objects = repo().join("objects").display().to_string();
    events
        .iter()
        .filter(|event| event.contains(&objects))
        .filter(|event| {
            ["write ", "set_len ", "sync ", "sync_dir ", "remove_"]
                .iter()
                .any(|word| event.starts_with(word))
        })
        .cloned()
        .collect()
}

/// The bytes read of segments in `events`, but frame headers.
fn frame_bytes_read(events: &[String]) -> u64 {
    events
        .iter()
        .filter(|event| event.starts_with("read ") && event.contains(".seg @"))
        .map(|event| {
            let len = event.split(" +").nth(1).unwrap();
            len.split_whitespace()
                .next()
                .unwrap()
                .parse::<u64>()
                .unwrap()
        })
        .filter(|&len| len > urd_types::frame::HEADER_LEN as u64)
        .sum()
}

async fn put(local: &Local<SimEnv>, object: &Object) {
    local
        .put(object.ty, object.id, object.bytes.clone())
        .await
        .unwrap();
}

async fn found(local: &Local<SimEnv>, objects: &[Object]) {
    for object in objects {
        let stored = Stored {
            ty: object.ty,
            bytes: object.bytes.clone(),
        };
        assert_eq!(local.get(object.id).await.unwrap(), Some(stored));
        assert!(local.has(object.id).await.unwrap());
    }
}

#[test]
fn after_a_clean_close_an_opening_reads_no_frame_and_writes_no_object() {
    let objects: Vec<Object> = (0..12).map(|n| Object::numbered(n, 400)).collect();
    let mut machine = Machine::new(1);
    let all = objects.clone();
    machine.run(move |env| async move {
        let local = init(&env).await.unwrap();
        for object in &all {
            put(&local, object).await;
        }
        local.close().await.unwrap();
        // The index is in the metadata store, under its prefix.
        let local = open(&env).await.unwrap();
        let keys = local
            .meta()
            .scan(KeyRange::prefix(OBJECT_INDEX_PREFIX), 100)
            .await
            .unwrap();
        assert!(keys.value.len() > all.len(), "{} keys", keys.value.len());
        local.close().await.unwrap();
        mark(&env, "/writing");
        let local = open(&env).await.unwrap();
        mark(&env, "/opened");
        found(&local, &all).await;
        local.close().await.unwrap();
        mark(&env, "/reading");
        let local = Local::open_reading(env.clone(), &repo(), Options::default())
            .await
            .unwrap();
        mark(&env, "/read");
        found(&local, &all).await;
        local.close().await.unwrap();
        mark(&env, "/end");
    });
    let writing = between(&machine, "/writing", "/opened");
    assert_eq!(object_writes(&writing), Vec::<String>::new());
    assert_eq!(frame_bytes_read(&writing), 0);
    let reading = between(&machine, "/reading", "/read");
    assert_eq!(frame_bytes_read(&reading), 0);
}

#[test]
fn after_a_crash_an_opening_reads_only_what_follows_the_mark_and_the_repair_writes_it() {
    let first: Vec<Object> = (0..6).map(|n| Object::numbered(n, 400)).collect();
    let later: Vec<Object> = (6..10).map(|n| Object::numbered(n, 400)).collect();
    let mut machine = Machine::new(2);
    let (before, after) = (first.clone(), later.clone());
    machine.run(move |env| async move {
        let local = init(&env).await.unwrap();
        for object in &before {
            put(&local, object).await;
        }
        local.close().await.unwrap();
        let local = open(&env).await.unwrap();
        for object in &after {
            put(&local, object).await;
        }
        // Held open when the power goes.
        std::mem::forget(local);
    });
    machine.crash();
    let all: Vec<Object> = first.iter().chain(&later).cloned().collect();
    machine.run(move |env| async move {
        mark(&env, "/repairing");
        let local = Local::open_reading(env.clone(), &repo(), Options::default())
            .await
            .unwrap();
        mark(&env, "/repaired");
        found(&local, &all).await;
        local.close().await.unwrap();
        mark(&env, "/reading");
        let local = Local::open_reading(env.clone(), &repo(), Options::default())
            .await
            .unwrap();
        mark(&env, "/read");
        found(&local, &all).await;
        local.close().await.unwrap();
        mark(&env, "/end");
    });
    // The repair read the four frames that follow the mark as it opened for writing, and
    // nothing before the mark; its close wrote their entries, so that its opening for
    // reading read them no more.
    let framing = (urd_types::frame::HEADER_LEN + urd_types::frame::TRAILER_LEN) as u64;
    let frames: u64 = later
        .iter()
        .map(|object| framing + object.bytes.len() as u64)
        .sum();
    let repair = between(&machine, "/repairing", "/repaired");
    assert_eq!(frame_bytes_read(&repair), frames);
    // The repair wrote the entries: the reading after reads no frame.
    let reading = between(&machine, "/reading", "/read");
    assert_eq!(frame_bytes_read(&reading), 0);
}
