//! The directory of a repository: its layout and its format mark, where records live, what
//! `open` and `init` make of directories that are no repository or another one, and that
//! the names it does not own are left alone.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use std::path::{Path, PathBuf};

use support::{Machine, Object, find, in_sim, init, is_io, listing, mark, open, repo, write};
use urd_env::{EntryKind, Env, Fs};
use urd_local::{CallError, FORMAT_MARK, Local, OpenError, Options, RECORD_PREFIX};
use urd_meta::{KeyRange, MetaBackend, MetaError, Txn, Write};
use urd_store::{MAX_KEY_LEN, MAX_VALUE_LEN, ObjectBackend, Put, SetOnce, StoreError};
use urd_types::frame::{self, Codec, Frame};

fn format_file() -> PathBuf {
    repo().join("format")
}

/// The cause of a failure of a call, which must be one.
fn cause(error: &StoreError) -> &CallError {
    match error {
        StoreError::Failed(cause) => cause.downcast_ref::<CallError>().unwrap(),
        other => panic!("not a failure: {other:?}"),
    }
}

#[test]
fn a_new_repository_holds_its_mark_its_lock_and_its_two_stores() {
    let mut machine = Machine::new(1);
    let names = machine.run(|env| async move {
        init(&env).await.unwrap().close().await.unwrap();
        listing(env.fs(), &repo())
            .into_iter()
            .map(|(path, kind, _)| (path, kind))
            .collect::<Vec<_>>()
    });
    // The names are stored: they never change.
    let expected = [
        (PathBuf::from("format"), EntryKind::File),
        (PathBuf::from("intent"), EntryKind::File),
        (PathBuf::from("lock"), EntryKind::File),
        (PathBuf::from("meta"), EntryKind::Dir),
        (Path::new("meta").join("meta.redb"), EntryKind::File),
        (PathBuf::from("objects"), EntryKind::Dir),
    ];
    assert_eq!(names, expected);
    assert_eq!(FORMAT_MARK, b"urd-local 1\n");
    assert_eq!(machine.file(&format_file()).unwrap(), b"urd-local 1\n");
    assert_eq!(machine.file(&repo().join("lock")).unwrap(), b"");
    assert_eq!(machine.file(&repo().join("intent")).unwrap(), b"");
}

#[test]
fn a_record_lives_under_once_and_its_key() {
    in_sim(1, |env| async move {
        let local = init(&env).await.unwrap();
        assert_eq!(RECORD_PREFIX, b"once/");
        local
            .set_record(b"k".to_vec(), b"v".to_vec())
            .await
            .unwrap();
        let all = local.meta().scan(KeyRange::all(), 10).await.unwrap().value;
        let keys: Vec<&[u8]> = all.iter().map(|(key, _)| key.as_slice()).collect();
        assert_eq!(keys, [b"once/k".as_slice()]);
        assert_eq!(all[0].1.value, b"v");
        // What the metadata store holds there is the record, whoever wrote it.
        let put = Txn::new(
            Vec::new(),
            vec![Write::Put(b"once/m".to_vec(), b"w".to_vec())],
        );
        local.meta().txn(put).await.unwrap();
        assert_eq!(local.record(b"m").await.unwrap(), Some(b"w".to_vec()));
        let again = local.set_record(b"m".to_vec(), b"w".to_vec()).await;
        assert_eq!(again.unwrap(), SetOnce::Same);
        local.close().await.unwrap();
    });
}

#[test]
fn the_longest_key_and_the_largest_value_of_a_record_fit() {
    let mut machine = Machine::new(1);
    let (key, value) = (vec![b'k'; MAX_KEY_LEN], vec![7; MAX_VALUE_LEN]);
    let (k, v) = (key.clone(), value.clone());
    machine.run(|env| async move {
        let local = init(&env).await.unwrap();
        let set = local.set_record(k.clone(), v.clone()).await;
        assert_eq!(set.unwrap(), SetOnce::Stored);
        assert_eq!(local.set_record(k.clone(), v).await.unwrap(), SetOnce::Same);
        let longer = [k.as_slice(), b"k"].concat();
        let refused = local.set_record(longer, Vec::new()).await;
        assert!(
            matches!(refused, Err(StoreError::InvalidKey { .. })),
            "{refused:?}"
        );
    });
    machine.crash();
    let found = machine.run(move |env| async move { open(&env).await.unwrap().record(&key).await });
    assert_eq!(found.unwrap(), Some(value));
}

#[test]
fn open_finds_no_repository_in_a_missing_or_empty_directory_or_one_without_format() {
    in_sim(1, |env| async move {
        let not_a_repository = |error: OpenError| match error {
            OpenError::NotARepository { dir } => assert_eq!(dir, repo()),
            other => panic!("{other:?}"),
        };
        not_a_repository(open(&env).await.unwrap_err());
        // Nothing was made.
        assert!(env.fs().metadata(&repo()).is_err());
        mark(&env, "/repo");
        not_a_repository(open(&env).await.unwrap_err());
        // A repository without its mark: everything else is there.
        init(&env).await.unwrap().close().await.unwrap();
        env.fs().remove_file(&format_file()).unwrap();
        not_a_repository(open(&env).await.unwrap_err());
        // And `init` finishes it.
        init(&env).await.unwrap().close().await.unwrap();
        open(&env).await.unwrap().close().await.unwrap();
    });
}

#[test]
fn open_refuses_any_other_format_and_says_what_it_found() {
    let long: Vec<u8> = FORMAT_MARK.iter().copied().cycle().take(100).collect();
    let cases: [(&str, &[u8], &[u8]); 6] = [
        ("another version", b"urd-local 2\n", b"urd-local 2\n"),
        (
            "the mark without its end of line",
            b"urd-local 1",
            b"urd-local 1",
        ),
        ("garbage", b"\xff\x00\x07", b"\xff\x00\x07"),
        ("an empty file", b"", b""),
        (
            "the mark twice",
            b"urd-local 1\nurd-local 1\n",
            b"urd-local 1\nurd-local 1\n",
        ),
        ("100 bytes", &long, &long[..64]),
    ];
    for (seed, (what, content, found)) in (0..).zip(cases) {
        let (content, expected) = (content.to_vec(), found.to_vec());
        in_sim(seed, move |env| async move {
            init(&env).await.unwrap().close().await.unwrap();
            write(env.fs(), &format_file(), &content);
            match open(&env).await.unwrap_err() {
                OpenError::UnknownFormat { file, found } => {
                    assert_eq!((file, found), (format_file(), expected.clone()), "{what}");
                }
                other => panic!("{what}: {other:?}"),
            }
            let message = open(&env).await.unwrap_err().to_string();
            let shown = expected.escape_ascii().to_string();
            assert!(message.contains(&shown), "{what}: {message}");
            // A repository of another format is a repository all the same.
            let again = init(&env).await.unwrap_err();
            assert!(
                matches!(again, OpenError::Exists { .. }),
                "{what}: {again:?}"
            );
        });
    }
}

#[test]
fn init_on_a_repository_fails_and_changes_nothing() {
    in_sim(1, |env| async move {
        let local = init(&env).await.unwrap();
        let object = Object::numbered(1, 100);
        local.put(object.ty, object.id, object.bytes).await.unwrap();
        local
            .set_record(b"k".to_vec(), b"v".to_vec())
            .await
            .unwrap();
        local.close().await.unwrap();
        let before = listing(env.fs(), &repo());
        match init(&env).await.unwrap_err() {
            OpenError::Exists { dir } => assert_eq!(dir, repo()),
            other => panic!("{other:?}"),
        }
        assert_eq!(listing(env.fs(), &repo()), before);
    });
}

#[test]
fn names_the_repository_does_not_own_are_left_alone() {
    let mut machine = Machine::new(1);
    let from = machine.events();
    let (before, after) = machine.run(|env| async move {
        write(env.fs(), &repo().join("cache"), b"a cache");
        write(env.fs(), &repo().join("wc").join("state"), b"a state");
        env.fs().create_dir_all(&repo().join("empty")).unwrap();
        let theirs = |env: &urd_env::sim::SimEnv| {
            listing(env.fs(), &repo())
                .into_iter()
                .filter(|(path, _, _)| ["cache", "wc", "empty"].iter().any(|n| path.starts_with(n)))
                .collect::<Vec<_>>()
        };
        let before = theirs(&env);
        mark(&env, "/start");
        let local = init(&env).await.unwrap();
        let object = Object::numbered(1, 100);
        local.put(object.ty, object.id, object.bytes).await.unwrap();
        local.close().await.unwrap();
        let local = open(&env).await.unwrap();
        local
            .set_record(b"k".to_vec(), b"v".to_vec())
            .await
            .unwrap();
        local.close().await.unwrap();
        mark(&env, "/end");
        (before, theirs(&env))
    });
    assert_eq!(before, after);
    assert_eq!(before.len(), 4, "{before:?}");
    // Not even read, nor listed.
    let events = machine.disk_events(from);
    let start = find(&events, 0, "create_dir_all /start ").unwrap();
    let end = find(&events, start, "create_dir_all /end ").unwrap();
    let theirs: Vec<String> = ["cache", "wc", "empty"]
        .iter()
        .map(|name| repo().join(name).display().to_string())
        .collect();
    let listed = format!("read_dir {} ", repo().display());
    let touched: Vec<&String> = events[start..end]
        .iter()
        .filter(|event| {
            event.starts_with(&listed) || theirs.iter().any(|name| event.contains(name.as_str()))
        })
        .collect();
    assert_eq!(touched, Vec::<&String>::new());
}

#[test]
fn init_makes_only_its_directory_and_needs_its_parent() {
    in_sim(1, |env| async move {
        let dir = Path::new("/a").join("repo");
        let error = Local::init(env.clone(), &dir, Options::default())
            .await
            .unwrap_err();
        assert!(
            is_io(&error, Path::new("/a"), std::io::ErrorKind::NotFound),
            "{error:?}"
        );
        assert!(env.fs().metadata(Path::new("/a")).is_err());
        mark(&env, "/a");
        Local::init(env.clone(), &dir, Options::default())
            .await
            .unwrap()
            .close()
            .await
            .unwrap();
    });
}

#[test]
fn open_refuses_a_repository_that_lost_a_store_and_makes_none() {
    let lost = [
        repo().join("objects"),
        repo().join("meta").join("meta.redb"),
    ];
    for path in lost {
        let gone = path.clone();
        in_sim(1, move |env| async move {
            init(&env).await.unwrap().close().await.unwrap();
            if gone.ends_with("objects") {
                env.fs().remove_dir(&gone).unwrap();
            } else {
                env.fs().remove_file(&gone).unwrap();
            }
            match open(&env).await.unwrap_err() {
                OpenError::MissingStore { path } => assert_eq!(path, gone),
                other => panic!("{other:?}"),
            }
            assert!(env.fs().metadata(&gone).is_err(), "{gone:?} was made again");
        });
    }
}

#[test]
fn a_store_that_does_not_open_keeps_its_own_error() {
    in_sim(1, |env| async move {
        init(&env).await.unwrap().close().await.unwrap();
        let file = repo().join("meta").join("meta.redb");
        write(env.fs(), &file, &[0x5a; 5000]);
        match open(&env).await.unwrap_err() {
            OpenError::Meta {
                file: at,
                half_made,
                error,
            } => {
                assert_eq!((at, half_made), (file, false));
                assert!(matches!(error, MetaError::Corrupt(_)), "{error:?}");
            }
            other => panic!("{other:?}"),
        }
        // The lock is free again.
        let error = open(&env).await.unwrap_err();
        assert!(matches!(error, OpenError::Meta { .. }), "{error:?}");
    });
}

#[test]
fn after_close_every_call_fails() {
    in_sim(1, |env| async move {
        let local = init(&env).await.unwrap();
        let object = Object::numbered(1, 100);
        let (ty, id, bytes) = (object.ty, object.id, object.bytes.clone());
        local.put(ty, id, bytes.clone()).await.unwrap();
        local
            .set_record(b"k".to_vec(), b"v".to_vec())
            .await
            .unwrap();
        let other = local.clone();
        local.close().await.unwrap();
        for local in [&local, &other] {
            let errors = [
                local.put(ty, id, bytes.clone()).await.unwrap_err(),
                local.get(id).await.unwrap_err(),
                local.has(id).await.unwrap_err(),
                local
                    .set_record(b"k".to_vec(), b"v".to_vec())
                    .await
                    .unwrap_err(),
                local.record(b"k").await.unwrap_err(),
            ];
            for error in &errors {
                assert!(matches!(cause(error), CallError::Closed), "{error:?}");
            }
            let read = local.meta().get(b"once/k").await;
            assert!(matches!(read, Err(MetaError::Closed)), "{read:?}");
        }
        other.close().await.unwrap();
        // The lock is free, and the repository whole.
        let local = open(&env).await.unwrap();
        assert_eq!(local.put(ty, id, bytes).await.unwrap(), Put::AlreadyThere);
        assert_eq!(local.record(b"k").await.unwrap(), Some(b"v".to_vec()));
        local.close().await.unwrap();
    });
}

#[test]
fn a_put_with_a_wrong_id_is_refused_before_the_disk() {
    let mut machine = Machine::new(1);
    let from = machine.events();
    machine.run(|env| async move {
        let local = init(&env).await.unwrap();
        let (a, b) = (Object::numbered(1, 100), Object::numbered(2, 100));
        mark(&env, "/start");
        let refused = local.put(a.ty, b.id, a.bytes).await;
        mark(&env, "/end");
        assert!(
            matches!(refused, Err(StoreError::WrongId { .. })),
            "{refused:?}"
        );
        assert!(!local.has(b.id).await.unwrap());
    });
    let events = machine.disk_events(from);
    let start = find(&events, 0, "create_dir_all /start ").unwrap();
    let end = find(&events, start, "create_dir_all /end ").unwrap();
    assert_eq!(end, start + 1, "{:?}", &events[start..=end]);
}

#[test]
fn a_frame_whose_tag_is_no_type_is_damage_not_an_absent_object() {
    in_sim(1, |env| async move {
        init(&env).await.unwrap().close().await.unwrap();
        let payload = b"from a later version".to_vec();
        // No type, no domain: any id.
        let id = urd_types::Hash::from_bytes([0xab; urd_types::Hash::LEN]);
        let mut segment = urd_segstore::segment::header(1).to_vec();
        let frame = Frame {
            id,
            tag: 0xee,
            codec: Codec::None,
            raw_len: u32::try_from(payload.len()).unwrap(),
            payload: &payload,
        };
        frame::encode(&frame, &mut segment).unwrap();
        let path = repo()
            .join("objects")
            .join(urd_segstore::segment::file_name(1));
        write(env.fs(), &path, &segment);
        let local = open(&env).await.unwrap();
        let got = local.get(id).await;
        let error = got.unwrap_err();
        assert!(matches!(cause(&error), CallError::Objects(_)), "{error:?}");
        assert!(!local.has(id).await.unwrap());
        local.close().await.unwrap();
    });
}
