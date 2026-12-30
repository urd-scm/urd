//! The rules of a transaction, as fixed cases on the store in memory: conditions, outcomes,
//! validation, revisions, versions, appends and scans.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use std::ops::Bound;

use urd_meta::{
    Cond, Entry, InvalidTxn, KeyRange, Limits, MemMeta, MetaBackend, MetaError, Outcome, Part, Txn,
    Write, append_key,
};

fn put(key: &[u8], value: &[u8]) -> Write {
    Write::Put(key.to_vec(), value.to_vec())
}

fn delete(key: &[u8]) -> Write {
    Write::Delete(key.to_vec())
}

fn append(prefix: &[u8], value: &[u8]) -> Write {
    Write::Append {
        prefix: prefix.to_vec(),
        value: value.to_vec(),
    }
}

fn absent(key: &[u8]) -> Cond {
    Cond::Absent(key.to_vec())
}

fn version_eq(key: &[u8], version: u64) -> Cond {
    Cond::VersionEq(key.to_vec(), version)
}

fn writes(writes: Vec<Write>) -> Txn {
    Txn::new(Vec::new(), writes)
}

fn committed(revision: u64) -> Outcome {
    Outcome::Committed { revision }
}

fn conflict(failed: &[usize]) -> Outcome {
    Outcome::Conflict {
        failed: failed.to_vec(),
    }
}

async fn entry(meta: &MemMeta, key: &[u8]) -> Option<Entry> {
    meta.get(key).await.unwrap().value
}

async fn all(meta: &MemMeta) -> Vec<(Vec<u8>, Entry)> {
    meta.scan(KeyRange::all(), usize::MAX).await.unwrap().value
}

async fn revision(meta: &MemMeta) -> u64 {
    meta.get(b"any").await.unwrap().revision
}

fn invalid(result: Result<Outcome, MetaError>) -> InvalidTxn {
    match result {
        Err(MetaError::Invalid(why)) => why,
        other => panic!("expected an invalid transaction, got {other:?}"),
    }
}

// ----- conditions -----

#[tokio::test]
async fn absent_holds_for_a_missing_key_and_fails_for_a_present_one() {
    let meta = MemMeta::new();
    let first = Txn::new(vec![absent(b"k")], vec![put(b"k", b"1")]);
    assert_eq!(meta.txn(first.clone()).await.unwrap(), committed(1));
    assert_eq!(meta.txn(first).await.unwrap(), conflict(&[0]));
    assert_eq!(
        entry(&meta, b"k").await,
        Some(Entry {
            value: b"1".to_vec(),
            version: 1
        })
    );
}

#[tokio::test]
async fn version_eq_holds_only_for_the_version_the_key_has() {
    let meta = MemMeta::new();
    meta.txn(writes(vec![put(b"k", b"1")])).await.unwrap();
    meta.txn(writes(vec![put(b"other", b"x")])).await.unwrap();

    let stale = Txn::new(vec![version_eq(b"k", 2)], vec![put(b"k", b"2")]);
    assert_eq!(meta.txn(stale).await.unwrap(), conflict(&[0]));
    let fresh = Txn::new(vec![version_eq(b"k", 1)], vec![put(b"k", b"2")]);
    assert_eq!(meta.txn(fresh).await.unwrap(), committed(3));
    assert_eq!(entry(&meta, b"k").await.unwrap().version, 3);
}

#[tokio::test]
async fn version_eq_fails_for_a_missing_key_whatever_the_version() {
    let meta = MemMeta::new();
    for version in [0, 1, u64::MAX] {
        let txn = Txn::new(vec![version_eq(b"k", version)], vec![put(b"k", b"v")]);
        assert_eq!(meta.txn(txn).await.unwrap(), conflict(&[0]));
    }
    assert_eq!(revision(&meta).await, 0);
}

#[tokio::test]
async fn a_conflict_reports_every_failed_condition_and_changes_nothing() {
    let meta = MemMeta::new();
    meta.txn(writes(vec![put(b"a", b"1"), put(b"b", b"1")]))
        .await
        .unwrap();
    let before = all(&meta).await;
    let txn = Txn::new(
        vec![
            version_eq(b"a", 1), // holds
            absent(b"a"),        // fails
            absent(b"c"),        // holds
            version_eq(b"b", 7), // fails
            version_eq(b"c", 1), // fails
        ],
        vec![put(b"a", b"2"), delete(b"b"), append(b"log/", b"x")],
    );
    assert_eq!(meta.txn(txn).await.unwrap(), conflict(&[1, 3, 4]));
    assert_eq!(all(&meta).await, before);
    assert_eq!(revision(&meta).await, 1);
}

#[tokio::test]
async fn conditions_are_checked_against_the_state_before_the_transaction() {
    // The transaction's own writes don't count for its conditions.
    let meta = MemMeta::new();
    let txn = Txn::new(
        vec![absent(b"k"), absent(b"j")],
        vec![put(b"k", b"1"), put(b"j", b"1")],
    );
    assert_eq!(meta.txn(txn).await.unwrap(), committed(1));
}

// ----- revisions and versions -----

#[tokio::test]
async fn the_revision_counts_only_the_commits_that_write() {
    let meta = MemMeta::new();
    assert_eq!(revision(&meta).await, 0);
    // Nothing to write: committed at the current revision, which doesn't move.
    assert_eq!(meta.txn(Txn::default()).await.unwrap(), committed(0));
    let check = Txn::new(vec![absent(b"k")], Vec::new());
    assert_eq!(meta.txn(check.clone()).await.unwrap(), committed(0));

    assert_eq!(
        meta.txn(writes(vec![put(b"k", b"1")])).await.unwrap(),
        committed(1)
    );
    assert_eq!(meta.txn(check).await.unwrap(), conflict(&[0]));
    assert_eq!(meta.txn(Txn::default()).await.unwrap(), committed(1));
    // Deleting a missing key is a write: it commits, and takes a revision.
    assert_eq!(
        meta.txn(writes(vec![delete(b"missing")])).await.unwrap(),
        committed(2)
    );
    assert_eq!(revision(&meta).await, 2);
    assert!(entry(&meta, b"missing").await.is_none());
}

#[tokio::test]
async fn every_write_of_a_transaction_carries_its_revision() {
    let meta = MemMeta::new();
    meta.txn(writes(vec![put(b"a", b"0")])).await.unwrap();
    let outcome = meta
        .txn(writes(vec![
            put(b"a", b"1"),
            put(b"b", b"1"),
            append(b"log/", b"x"),
        ]))
        .await
        .unwrap();
    assert_eq!(outcome, committed(2));
    for (_, entry) in all(&meta).await {
        assert_eq!(entry.version, 2);
    }
}

#[tokio::test]
async fn a_key_deleted_and_created_again_gets_a_new_higher_version() {
    let meta = MemMeta::new();
    meta.txn(writes(vec![put(b"k", b"1")])).await.unwrap();
    meta.txn(writes(vec![delete(b"k")])).await.unwrap();
    assert_eq!(entry(&meta, b"k").await, None);
    let recreate = Txn::new(vec![absent(b"k")], vec![put(b"k", b"1")]);
    assert_eq!(meta.txn(recreate).await.unwrap(), committed(3));
    assert_eq!(entry(&meta, b"k").await.unwrap().version, 3);
    // The old version is gone for good: a condition on it fails.
    let old = Txn::new(vec![version_eq(b"k", 1)], vec![delete(b"k")]);
    assert_eq!(meta.txn(old).await.unwrap(), conflict(&[0]));
}

#[tokio::test]
async fn reads_report_the_revision_they_saw() {
    let meta = MemMeta::new();
    meta.txn(writes(vec![put(b"a", b"1")])).await.unwrap();
    meta.txn(writes(vec![put(b"b", b"1")])).await.unwrap();
    assert_eq!(meta.get(b"a").await.unwrap().revision, 2);
    assert_eq!(meta.get(b"none").await.unwrap().revision, 2);
    assert_eq!(meta.scan(KeyRange::all(), 0).await.unwrap().revision, 2);
}

// ----- appends -----

#[tokio::test]
async fn an_append_puts_its_value_after_the_prefix_and_the_new_revision() {
    let meta = MemMeta::new();
    meta.txn(writes(vec![put(b"x", b"")])).await.unwrap();
    let outcome = meta
        .txn(writes(vec![append(b"log/", b"first")]))
        .await
        .unwrap();
    assert_eq!(outcome, committed(2));
    let key = append_key(b"log/", 2);
    assert_eq!(key, b"log/\0\0\0\0\0\0\0\x02");
    assert_eq!(
        entry(&meta, &key).await,
        Some(Entry {
            value: b"first".to_vec(),
            version: 2
        })
    );
}

#[tokio::test]
async fn the_entries_of_a_log_come_in_the_order_of_their_commits() {
    // Past 255 and 65,535 commits, a little-endian or unpadded number would sort wrong.
    let meta = MemMeta::new();
    let mut expected = Vec::new();
    for i in 0..70_000_u32 {
        let txn = if i % 3 == 0 {
            writes(vec![append(b"log/", &i.to_be_bytes())])
        } else {
            writes(vec![put(b"noise", &i.to_be_bytes())])
        };
        let Outcome::Committed { revision } = meta.txn(txn).await.unwrap() else {
            panic!("conflict without conditions");
        };
        if i % 3 == 0 {
            expected.push((revision, i.to_be_bytes().to_vec()));
        }
    }
    let log = meta
        .scan(KeyRange::prefix(b"log/"), usize::MAX)
        .await
        .unwrap()
        .value;
    let found: Vec<(u64, Vec<u8>)> = log
        .into_iter()
        .map(|(key, entry)| {
            assert_eq!(key, append_key(b"log/", entry.version));
            (entry.version, entry.value)
        })
        .collect();
    assert_eq!(found, expected);
}

#[tokio::test]
async fn appends_to_different_prefixes_in_one_transaction_share_its_revision() {
    let meta = MemMeta::new();
    let outcome = meta
        .txn(writes(vec![append(b"a/", b"1"), append(b"b/", b"2")]))
        .await
        .unwrap();
    assert_eq!(outcome, committed(1));
    assert!(entry(&meta, &append_key(b"a/", 1)).await.is_some());
    assert!(entry(&meta, &append_key(b"b/", 1)).await.is_some());
}

#[tokio::test]
async fn an_append_may_go_with_trimming_older_entries_of_its_log() {
    let meta = MemMeta::new();
    meta.txn(writes(vec![append(b"log/", b"old")]))
        .await
        .unwrap();
    let trim = writes(vec![
        delete(&append_key(b"log/", 1)),
        append(b"log/", b"new"),
    ]);
    assert_eq!(meta.txn(trim).await.unwrap(), committed(2));
    let log = meta
        .scan(KeyRange::prefix(b"log/"), usize::MAX)
        .await
        .unwrap()
        .value;
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].0, append_key(b"log/", 2));
}

#[tokio::test]
async fn an_append_whose_key_another_write_names_is_invalid_when_it_commits() {
    let meta = MemMeta::new();
    meta.txn(writes(vec![put(b"x", b"")])).await.unwrap();
    // The next revision is 2, so the append would write the key that the put names.
    let clash = writes(vec![
        put(&append_key(b"log/", 2), b"p"),
        append(b"log/", b"a"),
    ]);
    assert_eq!(clash.validate(&Limits::default()), Ok(()));
    assert_eq!(
        invalid(meta.txn(clash).await),
        InvalidTxn::KeyWrittenTwice {
            first: 0,
            second: 1
        }
    );
    assert_eq!(revision(&meta).await, 1);
    assert_eq!(all(&meta).await.len(), 1);
}

// ----- validation -----

#[tokio::test]
async fn keys_must_be_between_one_and_the_longest_allowed() {
    let meta = MemMeta::new();
    let long = vec![b'k'; 1025];
    let longest = vec![b'k'; 1024];
    let cases = [
        (
            Txn::new(vec![absent(b"")], Vec::new()),
            Part::Condition(0),
            0,
        ),
        (writes(vec![put(b"", b"v")]), Part::Write(0), 0),
        (writes(vec![put(b"a", b""), delete(b"")]), Part::Write(1), 0),
        (
            Txn::new(vec![absent(b"a"), version_eq(&long, 1)], Vec::new()),
            Part::Condition(1),
            1025,
        ),
        (writes(vec![put(&long, b"v")]), Part::Write(0), 1025),
    ];
    for (txn, at, len) in cases {
        assert_eq!(
            invalid(meta.txn(txn).await),
            InvalidTxn::KeyLength { at, len, max: 1024 }
        );
    }
    assert_eq!(revision(&meta).await, 0);
    assert_eq!(
        meta.txn(Txn::new(vec![absent(&longest)], vec![put(&longest, b"v")]))
            .await
            .unwrap(),
        committed(1)
    );
}

#[tokio::test]
async fn values_may_be_empty_and_at_most_the_longest_allowed() {
    let meta = MemMeta::new();
    let longest = vec![7; 1 << 20];
    let long = vec![7; (1 << 20) + 1];
    assert_eq!(
        invalid(
            meta.txn(writes(vec![put(b"a", b""), put(b"b", &long)]))
                .await
        ),
        InvalidTxn::ValueTooLong {
            at: 1,
            len: (1 << 20) + 1,
            max: 1 << 20
        }
    );
    assert_eq!(
        invalid(meta.txn(writes(vec![append(b"log/", &long)])).await),
        InvalidTxn::ValueTooLong {
            at: 0,
            len: (1 << 20) + 1,
            max: 1 << 20
        }
    );
    assert_eq!(
        meta.txn(writes(vec![put(b"a", b""), put(b"b", &longest)]))
            .await
            .unwrap(),
        committed(1)
    );
    assert_eq!(entry(&meta, b"a").await.unwrap().value, b"");
}

#[tokio::test]
async fn a_transaction_has_at_most_so_many_conditions_and_writes() {
    let meta = MemMeta::new();
    let keys: Vec<Vec<u8>> = (0..1025_u32).map(|i| i.to_be_bytes().to_vec()).collect();
    let txn = |conditions: usize, count: usize| {
        Txn::new(
            keys[..conditions].iter().map(|k| absent(k)).collect(),
            keys[..count - conditions]
                .iter()
                .map(|k| put(k, b""))
                .collect(),
        )
    };
    assert_eq!(
        invalid(meta.txn(txn(500, 1025)).await),
        InvalidTxn::TooManyOps {
            count: 1025,
            max: 1024
        }
    );
    assert_eq!(meta.txn(txn(500, 1024)).await.unwrap(), committed(1));
}

#[tokio::test]
async fn a_transaction_carries_at_most_so_many_bytes() {
    let meta = MemMeta::new();
    let value = vec![0; 1 << 20];
    // Four values of 1 MiB and their one-byte keys: 4 bytes too many.
    let too_large = writes(
        [b"a", b"b", b"c", b"d"]
            .iter()
            .map(|k| put(*k, &value))
            .collect(),
    );
    assert_eq!(too_large.size(), (4 << 20) + 4);
    assert_eq!(
        invalid(meta.txn(too_large).await),
        InvalidTxn::TooLarge {
            bytes: (4 << 20) + 4,
            max: 4 << 20
        }
    );
    let largest = writes(vec![
        put(b"a", &value),
        put(b"b", &value),
        put(b"c", &value),
        put(b"d", &value[4..]),
    ]);
    assert_eq!(largest.size(), 4 << 20);
    assert_eq!(meta.txn(largest).await.unwrap(), committed(1));
}

#[tokio::test]
async fn no_key_may_be_written_twice() {
    let meta = MemMeta::new();
    let cases = [
        (writes(vec![put(b"k", b"1"), put(b"k", b"2")]), 0, 1),
        (
            writes(vec![put(b"j", b""), put(b"k", b"1"), delete(b"k")]),
            1,
            2,
        ),
        (
            writes(vec![delete(b"k"), put(b"j", b""), delete(b"k")]),
            0,
            2,
        ),
        (
            writes(vec![append(b"log/", b"1"), append(b"log/", b"2")]),
            0,
            1,
        ),
    ];
    for (txn, first, second) in cases {
        assert_eq!(
            invalid(meta.txn(txn).await),
            InvalidTxn::KeyWrittenTwice { first, second }
        );
    }
    assert_eq!(revision(&meta).await, 0);
    // A condition and a write on one key are fine, and so are appends to prefixes of each
    // other: their keys differ in length.
    let fine = Txn::new(
        vec![absent(b"k")],
        vec![put(b"k", b""), append(b"log", b""), append(b"log/", b"")],
    );
    assert_eq!(meta.txn(fine).await.unwrap(), committed(1));
}

#[tokio::test]
async fn an_append_prefix_leaves_room_for_the_revision() {
    let meta = MemMeta::new();
    assert_eq!(
        invalid(meta.txn(writes(vec![append(&[b'p'; 1017], b"")])).await),
        InvalidTxn::PrefixTooLong {
            at: 0,
            len: 1017,
            max: 1016
        }
    );
    assert_eq!(
        meta.txn(writes(vec![append(&[b'p'; 1016], b"")]))
            .await
            .unwrap(),
        committed(1)
    );
    // An empty prefix is fine: the key is the revision alone.
    assert_eq!(
        meta.txn(writes(vec![append(b"", b"")])).await.unwrap(),
        committed(2)
    );
    assert!(entry(&meta, &2_u64.to_be_bytes()).await.is_some());
}

#[tokio::test]
async fn an_invalid_transaction_is_refused_even_when_a_condition_fails() {
    // Validation comes first: the transaction is never checked against the state.
    let meta = MemMeta::new();
    meta.txn(writes(vec![put(b"k", b"")])).await.unwrap();
    let txn = Txn::new(vec![absent(b"k")], vec![put(b"", b"")]);
    assert!(matches!(
        meta.txn(txn).await,
        Err(MetaError::Invalid(InvalidTxn::KeyLength { .. }))
    ));
}

#[tokio::test]
async fn the_limits_are_options() {
    let limits = Limits {
        max_key_len: 4,
        max_value_len: 2,
        max_ops: 2,
        max_txn_bytes: 9,
    };
    let meta = MemMeta::with_limits(limits);
    assert!(matches!(
        meta.txn(writes(vec![put(b"abcde", b"")])).await,
        Err(MetaError::Invalid(InvalidTxn::KeyLength {
            len: 5,
            max: 4,
            ..
        }))
    ));
    assert!(matches!(
        meta.txn(writes(vec![put(b"a", b"xyz")])).await,
        Err(MetaError::Invalid(InvalidTxn::ValueTooLong { max: 2, .. }))
    ));
    assert!(matches!(
        meta.txn(Txn::new(
            vec![absent(b"a")],
            vec![put(b"b", b""), put(b"c", b"")]
        ))
        .await,
        Err(MetaError::Invalid(InvalidTxn::TooManyOps { max: 2, .. }))
    ));
    assert!(matches!(
        meta.txn(writes(vec![put(b"abcd", b"xy"), put(b"efgh", b"")]))
            .await,
        Err(MetaError::Invalid(InvalidTxn::TooLarge {
            bytes: 10,
            max: 9
        }))
    ));
    assert!(matches!(
        meta.txn(writes(vec![append(b"", b"")])).await,
        Err(MetaError::Invalid(InvalidTxn::PrefixTooLong { max: 0, .. }))
    ));
    assert_eq!(
        meta.txn(writes(vec![put(b"abcd", b"xy"), put(b"efg", b"")]))
            .await
            .unwrap(),
        committed(1)
    );
}

// ----- scans -----

async fn store_with(keys: &[&[u8]]) -> MemMeta {
    let meta = MemMeta::new();
    for key in keys {
        meta.txn(writes(vec![put(key, key)])).await.unwrap();
    }
    meta
}

fn keys(found: &[(Vec<u8>, Entry)]) -> Vec<&[u8]> {
    found.iter().map(|(key, _)| key.as_slice()).collect()
}

#[tokio::test]
async fn a_scan_returns_entries_in_bytewise_key_order() {
    let meta = store_with(&[b"b", b"a\xff", b"a", b"B", b"\x00", b"ab", b"a\x00"]).await;
    let found = all(&meta).await;
    assert_eq!(
        keys(&found),
        [&b"\x00"[..], b"B", b"a", b"a\x00", b"ab", b"a\xff", b"b"]
    );
    for (key, entry) in &found {
        assert_eq!(&entry.value, key);
    }
}

#[tokio::test]
async fn a_scan_stops_at_its_limit() {
    let meta = store_with(&[b"a", b"b", b"c", b"d"]).await;
    let scan = |limit| meta.scan(KeyRange::all(), limit);
    assert_eq!(keys(&scan(0).await.unwrap().value), Vec::<&[u8]>::new());
    assert_eq!(keys(&scan(2).await.unwrap().value), [b"a", b"b"]);
    assert_eq!(keys(&scan(4).await.unwrap().value).len(), 4);
    assert_eq!(keys(&scan(9).await.unwrap().value).len(), 4);
}

#[tokio::test]
async fn a_scan_covers_its_range_and_nothing_else() {
    let meta = store_with(&[b"a", b"b", b"c", b"d"]).await;
    let range = |start, end| KeyRange::new(start, end);
    let b = || b"b".to_vec();
    let d = || b"d".to_vec();
    let cases = [
        (
            range(Bound::Included(b()), Bound::Excluded(d())),
            &[b"b", b"c"][..],
        ),
        (
            range(Bound::Excluded(b()), Bound::Included(d())),
            &[b"c", b"d"],
        ),
        (range(Bound::Unbounded, Bound::Included(b())), &[b"a", b"b"]),
        (range(Bound::Excluded(b()), Bound::Unbounded), &[b"c", b"d"]),
    ];
    for (range, expected) in cases {
        let found = meta.scan(range.clone(), usize::MAX).await.unwrap().value;
        assert_eq!(keys(&found), expected, "{range:?}");
    }
}

#[tokio::test]
async fn a_scan_of_an_empty_or_inverted_range_finds_nothing() {
    let meta = store_with(&[b"a", b"b", b"c"]).await;
    let b = || b"b".to_vec();
    let a = || b"a".to_vec();
    let empty = [
        KeyRange::new(Bound::Included(b()), Bound::Included(a())),
        KeyRange::new(Bound::Included(b()), Bound::Excluded(b())),
        KeyRange::new(Bound::Excluded(b()), Bound::Excluded(b())),
        KeyRange::new(Bound::Excluded(b()), Bound::Included(b())),
        KeyRange::new(Bound::Excluded(b()), Bound::Excluded(b"b\0".to_vec())),
    ];
    for range in empty {
        let found = meta.scan(range.clone(), usize::MAX).await.unwrap().value;
        assert!(found.is_empty(), "{range:?}");
    }
}

#[tokio::test]
async fn a_prefix_range_holds_the_keys_that_start_with_the_prefix() {
    let meta = store_with(&[
        b"a",
        b"a/",
        b"a/x",
        b"a/\xff\xff",
        b"a0",
        b"b",
        b"\xff",
        b"\xff\xff",
        b"\xff\x00",
    ])
    .await;
    let scan = |prefix: &'static [u8]| meta.scan(KeyRange::prefix(prefix), usize::MAX);
    assert_eq!(
        keys(&scan(b"a/").await.unwrap().value),
        [&b"a/"[..], b"a/x", b"a/\xff\xff"]
    );
    assert_eq!(
        keys(&scan(b"\xff").await.unwrap().value),
        [&b"\xff"[..], b"\xff\x00", b"\xff\xff"]
    );
    assert_eq!(keys(&scan(b"").await.unwrap().value).len(), 9);
    assert_eq!(
        KeyRange::prefix(b"a\xff").end,
        Bound::Excluded(b"b".to_vec())
    );
    assert_eq!(KeyRange::prefix(b"\xff\xff").end, Bound::Unbounded);
}

#[tokio::test]
async fn scans_continue_after_the_last_key_they_found() {
    let names: Vec<Vec<u8>> = (0..10_u8).map(|i| vec![b'k', i]).collect();
    let refs: Vec<&[u8]> = names.iter().map(Vec::as_slice).collect();
    let meta = store_with(&refs).await;
    meta.txn(writes(vec![put(b"j", b""), put(b"l", b"")]))
        .await
        .unwrap();
    let mut range = KeyRange::prefix(b"k");
    let mut found = Vec::new();
    loop {
        let page = meta.scan(range.clone(), 3).await.unwrap().value;
        let Some((last, _)) = page.last() else { break };
        range = range.after(last);
        found.extend(page.into_iter().map(|(key, _)| key));
    }
    assert_eq!(found, names);
}

#[test]
fn a_range_knows_its_keys() {
    let range = KeyRange::new(
        Bound::Excluded(b"b".to_vec()),
        Bound::Included(b"d".to_vec()),
    );
    assert!(!range.contains(b"b"));
    assert!(range.contains(b"b\0"));
    assert!(range.contains(b"d"));
    assert!(!range.contains(b"d\0"));
    // After a key before the range, the range is unchanged; after one in it, it starts there.
    assert_eq!(range.after(b"a"), range);
    assert_eq!(range.after(b"c").start, Bound::Excluded(b"c".to_vec()));
    assert!(KeyRange::all().contains(b""));
}
