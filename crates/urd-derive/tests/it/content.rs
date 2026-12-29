//! What a store knows of a content without reading it: the record of its size and its git
//! blob id, and the alias from that id to the content. Their keys and bytes, frozen; bad
//! bytes refused with their key; the size and both ids from one pass, as `urd-types` and
//! `urd-git` give each alone; a put in the order the rules need, which writes nothing the
//! second time; the healing of a content stored without its record; and the errors of a
//! record that its bytes contradict, of two contents with one git blob id, and of a store
//! that fails.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::common;

use std::future::Future;
use std::sync::{Arc, Mutex};

use common::{Counting, hex, run};
use proptest::prelude::*;
use urd_derive::{
    ALIAS_PREFIX, ContentError, ContentInfo, INFO_PREFIX, RecordError, RecordProblem, alias_key,
    blob_content, content_info, decode_alias, encode_alias, heal_info, healed_info, info_key,
    put_content,
};
use urd_git::oid::{Kind, Oid, oid};
use urd_store::{
    Fault, Faulty, MemObjects, ObjectBackend, ObjectBackendExt, Put, SetOnce, StoreError, Stored,
};
use urd_types::Hash;
use urd_types::cbor;
use urd_types::id::ContentId;
use urd_types::object::ObjectType;

/// The id git gives the blob `hello\n`, and the one of the empty blob.
const HELLO_GIT: &str = "ce013625030ba8dba906f756967f9e9ca394464a";
const EMPTY_GIT: &str = "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391";
/// The BLAKE3 of `hello\n`: the id of its contents.
const HELLO_ID: &str = "8e4c7c1b99dbfd50e7a95185fead5ee1448fa904a2fdd778eaf5f2dbfd629a99";

fn git(text: &str) -> Oid {
    Oid::from_hex(text.as_bytes()).unwrap()
}

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}

#[test]
fn the_keys_are_frozen() {
    assert_eq!(INFO_PREFIX, b"content/info/1/");
    assert_eq!(ALIAS_PREFIX, b"content/git/1/");
    let id = ContentId::of(b"hello\n");
    assert_eq!(id.hash().to_string(), HELLO_ID);
    assert_eq!(
        info_key(id),
        [b"content/info/1/".as_slice(), &unhex(HELLO_ID)].concat()
    );
    assert_eq!(
        alias_key(git(HELLO_GIT)),
        [b"content/git/1/".as_slice(), &unhex(HELLO_GIT)].concat()
    );
}

#[test]
fn an_info_is_frozen_with_its_git_id_and_without() {
    let (id, info) = ContentInfo::of(b"hello\n");
    assert_eq!(id, ContentId::of(b"hello\n"));
    assert_eq!(
        info,
        ContentInfo {
            size: 6,
            git: Some(git(HELLO_GIT))
        }
    );
    // {0: 6, 1: h'ce01…'}
    let bytes = info.to_bytes();
    assert_eq!(hex(&bytes), format!("a2000601{}{HELLO_GIT}", "54"));
    assert_eq!(ContentInfo::decode(&info_key(id), &bytes), Ok(info));

    let (_, empty) = ContentInfo::of(b"");
    assert_eq!(
        hex(&empty.to_bytes()),
        format!("a2000001{}{EMPTY_GIT}", "54")
    );

    // A content that collision detection refuses has no git id: the field is left out.
    let without = ContentInfo { size: 6, git: None };
    assert_eq!(hex(&without.to_bytes()), "a10006");
    assert_eq!(ContentInfo::decode(b"k", &without.to_bytes()), Ok(without));

    // A size in the shortest form CBOR has for it.
    let large = ContentInfo {
        size: 1 << 32,
        git: None,
    };
    assert_eq!(hex(&large.to_bytes()), "a1001b0000000100000000");
    assert_eq!(ContentInfo::decode(b"k", &large.to_bytes()), Ok(large));
}

#[test]
fn an_alias_is_the_32_bytes_of_the_content_id() {
    let id = ContentId::of(b"hello\n");
    let bytes = encode_alias(id);
    assert_eq!(hex(&bytes), HELLO_ID);
    assert_eq!(decode_alias(&alias_key(git(HELLO_GIT)), &bytes), Ok(id));
}

/// `bytes` as a value of an info, refused with `problem`.
fn refused_info(bytes: &[u8], problem: RecordProblem) {
    let key = info_key(ContentId::of(b"hello\n"));
    let error = ContentInfo::decode(&key, bytes).unwrap_err();
    assert_eq!(
        error,
        RecordError {
            key: key.clone(),
            problem
        },
        "{}",
        hex(bytes)
    );
    // The message names the key.
    let shown = error.to_string();
    assert!(shown.contains("content/info/1/"), "{shown}");
}

fn cbor_error(bytes: &[u8]) -> RecordProblem {
    RecordProblem::Cbor(cbor::decode(bytes).unwrap_err())
}

#[test]
fn bad_bytes_of_an_info_are_refused_with_their_key() {
    let git20 = unhex(HELLO_GIT);
    let with = |head: &str, tail: &[u8]| [unhex(head), tail.to_vec()].concat();
    // Not CBOR, or not canonical: empty, cut short, a size in a longer form than it needs,
    // keys out of order, a key twice, bytes after the map.
    for bytes in [
        Vec::new(),
        unhex("a2000601"),
        unhex("a1001806"),
        unhex("a201000006"),
        unhex("a200060006"),
        unhex("a1000600"),
    ] {
        refused_info(&bytes, cbor_error(&bytes));
    }
    refused_info(&unhex("06"), RecordProblem::NotAMap);
    refused_info(&unhex("8106"), RecordProblem::NotAMap);
    // A field missing, unknown, or of the wrong type or length. The fields this version
    // knows are looked at in order, then what is left is unknown.
    refused_info(&unhex("a0"), RecordProblem::MissingField(0));
    refused_info(&with("a10154", &git20), RecordProblem::MissingField(0));
    refused_info(&unhex("a10520"), RecordProblem::MissingField(0));
    refused_info(&unhex("a2000602f5"), RecordProblem::UnknownField(2));
    refused_info(&unhex("a200060520"), RecordProblem::UnknownField(5));
    refused_info(
        &[with("a3000601", &[0x54]), git20.clone(), unhex("0200")].concat(),
        RecordProblem::UnknownField(2),
    );
    refused_info(&unhex("a10040"), RecordProblem::Malformed(0));
    refused_info(&unhex("a10020"), RecordProblem::Malformed(0));
    refused_info(&unhex("a2000601f5"), RecordProblem::Malformed(1));
    refused_info(&unhex("a200060106"), RecordProblem::Malformed(1));
    refused_info(&unhex("a20006016141"), RecordProblem::Malformed(1));
    refused_info(
        &[with("a2000601", &[0x53]), git20[..19].to_vec()].concat(),
        RecordProblem::Malformed(1),
    );
    refused_info(
        &[with("a2000601", &[0x55]), git20.clone(), vec![0]].concat(),
        RecordProblem::Malformed(1),
    );
}

#[test]
fn an_alias_of_another_length_than_an_id_is_refused_with_its_key() {
    let key = alias_key(git(HELLO_GIT));
    for len in [0, 1, 20, 31, 33, 64] {
        let error = decode_alias(&key, &vec![7; len]).unwrap_err();
        assert_eq!(
            error,
            RecordError {
                key: key.clone(),
                problem: RecordProblem::WrongLength(len)
            }
        );
        assert!(error.to_string().contains("content/git/1/"), "{error}");
    }
}

/// Bytes of `len`, all different from those of another length.
fn bytes_of(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| u8::try_from((i * 31 + usize::from(seed)) % 251).unwrap())
        .collect()
}

proptest! {
    #[test]
    fn the_size_and_both_ids_come_from_one_pass_as_each_alone_gives_them(
        len in prop_oneof![0_usize..300, 65_000_usize..66_000, 130_000_usize..132_000],
        seed in any::<u8>(),
    ) {
        let bytes = bytes_of(len, seed);
        let (id, info) = ContentInfo::of(&bytes);
        prop_assert_eq!(id, ContentId::of(&bytes));
        prop_assert_eq!(info.size, len as u64);
        prop_assert_eq!(info.git, Some(oid(Kind::Blob, &bytes).unwrap()));
        let key = info_key(id);
        prop_assert_eq!(ContentInfo::decode(&key, &info.to_bytes()), Ok(info));
    }
}

/// A write a store saw.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Written {
    Object(Hash),
    Record(Vec<u8>),
}

/// A store that logs its writes in order.
#[derive(Clone)]
struct Ordered {
    inner: MemObjects,
    log: Arc<Mutex<Vec<Written>>>,
}

impl Ordered {
    fn new() -> Self {
        Self {
            inner: MemObjects::new(),
            log: Arc::default(),
        }
    }

    fn take(&self) -> Vec<Written> {
        std::mem::take(&mut *self.log.lock().unwrap())
    }
}

impl ObjectBackend for Ordered {
    fn put(
        &self,
        ty: ObjectType,
        id: Hash,
        bytes: Vec<u8>,
    ) -> impl Future<Output = Result<Put, StoreError>> + Send {
        self.log.lock().unwrap().push(Written::Object(id));
        self.inner.put(ty, id, bytes)
    }

    fn get(&self, id: Hash) -> impl Future<Output = Result<Option<Stored>, StoreError>> + Send {
        self.inner.get(id)
    }

    fn has(&self, id: Hash) -> impl Future<Output = Result<bool, StoreError>> + Send {
        self.inner.has(id)
    }

    fn set_record(
        &self,
        key: Vec<u8>,
        value: Vec<u8>,
    ) -> impl Future<Output = Result<SetOnce, StoreError>> + Send {
        self.log.lock().unwrap().push(Written::Record(key.clone()));
        self.inner.set_record(key, value)
    }

    fn record(
        &self,
        key: &[u8],
    ) -> impl Future<Output = Result<Option<Vec<u8>>, StoreError>> + Send {
        self.inner.record(key)
    }
}

#[test]
fn a_content_is_put_then_its_info_then_its_alias() {
    run(async {
        let store = Ordered::new();
        let id = put_content(&store, b"hello\n".to_vec()).await.unwrap();
        assert_eq!(id, ContentId::of(b"hello\n"));
        assert_eq!(
            store.take(),
            [
                Written::Object(id.hash()),
                Written::Record(info_key(id)),
                Written::Record(alias_key(git(HELLO_GIT))),
            ]
        );
        assert_eq!(
            store.inner.get_content(id).await.unwrap(),
            Some(b"hello\n".to_vec())
        );
        assert_eq!(
            content_info(&store, id).await.unwrap(),
            Some(ContentInfo::of(b"hello\n").1)
        );
        assert_eq!(
            blob_content(&store, git(HELLO_GIT)).await.unwrap(),
            Some(id)
        );
    });
}

#[test]
fn a_content_put_again_is_found_with_its_records_and_nothing_is_written() {
    run(async {
        let store = Counting::new(MemObjects::new());
        put_content(&store, b"hello\n".to_vec()).await.unwrap();
        let first = store.take();
        // Its info is looked for, then the content and both records are written.
        assert_eq!(
            (first.records, first.puts.len(), first.set_records),
            (1, 1, 2)
        );
        let id = put_content(&store, b"hello\n".to_vec()).await.unwrap();
        assert_eq!(id, ContentId::of(b"hello\n"));
        let again = store.take();
        // Its info and its alias are read, and nothing is written.
        assert_eq!(
            (again.records, again.puts.len(), again.set_records),
            (2, 0, 0)
        );
        assert_eq!(again.gets, []);
    });
}

#[test]
fn an_info_without_its_alias_gets_it_when_the_content_is_put_again() {
    run(async {
        let store = Counting::new(MemObjects::new());
        let (id, info) = ContentInfo::of(b"hello\n");
        store.put_content(b"hello\n".to_vec()).await.unwrap();
        store
            .set_record(info_key(id), info.to_bytes())
            .await
            .unwrap();
        store.take();
        put_content(&store, b"hello\n".to_vec()).await.unwrap();
        let log = store.take();
        // The content is not put again; only the alias is written.
        assert_eq!((log.puts.len(), log.set_records), (0, 1));
        assert_eq!(
            blob_content(&store, git(HELLO_GIT)).await.unwrap(),
            Some(id)
        );
    });
}

#[test]
fn a_content_stored_without_its_info_is_healed_where_it_is_met() {
    run(async {
        let store = Counting::new(MemObjects::new());
        let bytes = bytes_of(70_000, 3);
        let (id, info) = ContentInfo::of(&bytes);
        // Put straight into the store, as a crash between the content and its info leaves it.
        store.put_content(bytes.clone()).await.unwrap();
        assert_eq!(content_info(&store, id).await.unwrap(), None);
        assert_eq!(blob_content(&store, info.git.unwrap()).await.unwrap(), None);
        store.take();

        assert_eq!(healed_info(&store, id).await.unwrap(), Some(info));
        let log = store.take();
        // Read once, whole; its info and its alias written.
        assert_eq!(log.gets, [id.hash()]);
        assert_eq!(log.set_records, 2);
        assert_eq!(content_info(&store, id).await.unwrap(), Some(info));
        assert_eq!(
            blob_content(&store, info.git.unwrap()).await.unwrap(),
            Some(id)
        );

        // Healed, it is not read again.
        store.take();
        assert_eq!(healed_info(&store, id).await.unwrap(), Some(info));
        let log = store.take();
        assert_eq!((log.gets.len(), log.set_records, log.records), (0, 0, 1));

        // The healing step alone, on a content without its info, does the same.
        let other = bytes_of(10, 4);
        let (other_id, other_info) = ContentInfo::of(&other);
        store.put_content(other).await.unwrap();
        assert_eq!(heal_info(&store, other_id).await.unwrap(), Some(other_info));
        assert_eq!(
            content_info(&store, other_id).await.unwrap(),
            Some(other_info)
        );
    });
}

#[test]
fn a_content_not_stored_has_no_info_and_nothing_is_written() {
    run(async {
        let store = Counting::new(MemObjects::new());
        let id = ContentId::of(b"nowhere");
        assert_eq!(content_info(&store, id).await.unwrap(), None);
        assert_eq!(healed_info(&store, id).await.unwrap(), None);
        assert_eq!(heal_info(&store, id).await.unwrap(), None);
        let missing = oid(Kind::Blob, b"nowhere").unwrap();
        assert_eq!(blob_content(&store, missing).await.unwrap(), None);
        let log = store.take();
        assert_eq!((log.puts.len(), log.set_records), (0, 0));
    });
}

/// A store where the alias of the git id of `hello\n` names other contents, as a second
/// content with that git id would find it: SHA-1 broken past its detection.
async fn collided() -> (MemObjects, ContentId) {
    let store = MemObjects::new();
    let holder = put_content(&store, b"other\n".to_vec()).await.unwrap();
    store
        .set_record(alias_key(git(HELLO_GIT)), encode_alias(holder))
        .await
        .unwrap();
    (store, holder)
}

#[test]
fn two_contents_with_one_git_id_are_an_error_that_names_both() {
    run(async {
        let (store, holder) = collided().await;
        let (id, info) = ContentInfo::of(b"hello\n");
        let error = put_content(&store, b"hello\n".to_vec()).await.unwrap_err();
        let ContentError::GitCollision {
            blob,
            holder: found,
            content,
        } = &error
        else {
            panic!("another error: {error:?}");
        };
        assert_eq!((*blob, *found, *content), (git(HELLO_GIT), holder, id));
        let shown = error.to_string();
        for named in [HELLO_GIT.to_owned(), holder.to_string(), id.to_string()] {
            assert!(shown.contains(&named), "{shown} does not name {named}");
        }
        // The content stays stored with its info; the alias stays with the first.
        assert!(store.has(id.hash()).await.unwrap());
        assert_eq!(content_info(&store, id).await.unwrap(), Some(info));
        assert_eq!(
            blob_content(&store, git(HELLO_GIT)).await.unwrap(),
            Some(holder)
        );
        // Put again: the same error, and nothing more written.
        let again = put_content(&store, b"hello\n".to_vec()).await.unwrap_err();
        assert!(matches!(again, ContentError::GitCollision { .. }));
    });
}

#[test]
fn healing_a_content_whose_git_id_another_holds_gives_its_info_and_leaves_the_alias() {
    run(async {
        let (store, holder) = collided().await;
        let (id, info) = ContentInfo::of(b"hello\n");
        store.put_content(b"hello\n".to_vec()).await.unwrap();
        assert_eq!(healed_info(&store, id).await.unwrap(), Some(info));
        assert_eq!(content_info(&store, id).await.unwrap(), Some(info));
        assert_eq!(
            blob_content(&store, git(HELLO_GIT)).await.unwrap(),
            Some(holder)
        );
    });
}

#[test]
fn an_info_that_the_bytes_of_its_content_contradict_is_an_error() {
    run(async {
        let store = MemObjects::new();
        let (id, info) = ContentInfo::of(b"hello\n");
        let wrong = ContentInfo {
            size: 7,
            git: info.git,
        };
        store.put_content(b"hello\n".to_vec()).await.unwrap();
        store
            .set_record(info_key(id), wrong.to_bytes())
            .await
            .unwrap();
        let error = put_content(&store, b"hello\n".to_vec()).await.unwrap_err();
        assert!(
            matches!(
                error,
                ContentError::WrongInfo { content, stored, actual }
                    if content == id && stored == wrong && actual == info
            ),
            "{error:?}"
        );
        assert!(error.to_string().contains(&id.to_string()), "{error}");
    });
}

#[test]
fn damaged_records_are_errors_that_name_their_keys() {
    run(async {
        let store = MemObjects::new();
        let id = ContentId::of(b"hello\n");
        store.set_record(info_key(id), vec![0x06]).await.unwrap();
        let expected = ContentError::Record(RecordError {
            key: info_key(id),
            problem: RecordProblem::NotAMap,
        });
        for error in [
            content_info(&store, id).await.unwrap_err(),
            healed_info(&store, id).await.unwrap_err(),
            put_content(&store, b"hello\n".to_vec()).await.unwrap_err(),
        ] {
            assert_eq!(error.to_string(), expected.to_string());
        }

        store
            .set_record(alias_key(git(EMPTY_GIT)), vec![1; 31])
            .await
            .unwrap();
        let error = blob_content(&store, git(EMPTY_GIT)).await.unwrap_err();
        assert!(
            matches!(
                &error,
                ContentError::Record(RecordError { key, problem: RecordProblem::WrongLength(31) })
                    if *key == alias_key(git(EMPTY_GIT))
            ),
            "{error:?}"
        );
    });
}

#[test]
fn a_store_that_gives_other_bytes_for_a_content_is_an_error() {
    /// A store that gives the bytes of `hello\n` for every content asked.
    #[derive(Clone)]
    struct Lying(MemObjects);

    impl ObjectBackend for Lying {
        fn put(
            &self,
            ty: ObjectType,
            id: Hash,
            bytes: Vec<u8>,
        ) -> impl Future<Output = Result<Put, StoreError>> + Send {
            self.0.put(ty, id, bytes)
        }

        async fn get(&self, id: Hash) -> Result<Option<Stored>, StoreError> {
            Ok(self.0.get(id).await?.map(|stored| Stored {
                ty: stored.ty,
                bytes: b"hello\n".to_vec(),
            }))
        }

        fn has(&self, id: Hash) -> impl Future<Output = Result<bool, StoreError>> + Send {
            self.0.has(id)
        }

        fn set_record(
            &self,
            key: Vec<u8>,
            value: Vec<u8>,
        ) -> impl Future<Output = Result<SetOnce, StoreError>> + Send {
            self.0.set_record(key, value)
        }

        fn record(
            &self,
            key: &[u8],
        ) -> impl Future<Output = Result<Option<Vec<u8>>, StoreError>> + Send {
            self.0.record(key)
        }
    }

    run(async {
        let store = Lying(MemObjects::new());
        let id = store.0.put_content(b"other".to_vec()).await.unwrap();
        let error = healed_info(&store, id).await.unwrap_err();
        assert!(
            matches!(error, ContentError::WrongBytes { content, found }
                if content == id && found == ContentId::of(b"hello\n")),
            "{error:?}"
        );
        // Nothing was written from them.
        assert_eq!(content_info(&store, id).await.unwrap(), None);
    });
}

#[test]
fn a_store_that_fails_is_an_error_of_its_own() {
    run(async {
        let store = Faulty::new(MemObjects::new());
        for n in 0..4 {
            store.fail_nth(n, Fault::Before);
            let error = put_content(&store, b"hello\n".to_vec()).await.unwrap_err();
            assert!(
                matches!(error, ContentError::Store(StoreError::Failed(_))),
                "call {n}: {error:?}"
            );
        }
        // Each call failed in turn, before it happened: the fourth is the alias's.
        assert_eq!(store.faults(), 4);
        assert_eq!(
            put_content(&store, b"hello\n".to_vec()).await.unwrap(),
            ContentId::of(b"hello\n")
        );
    });
}
