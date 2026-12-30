//! The map of a source found by a prefix of an id: the same answers over the stores in
//! memory and over a repository of `urd-local`, at the edges of the key space, for a source
//! with no map, and for two sources whose ids start alike; one scan of a few keys,
//! whatever the size of the map; and a key or an entry that is wrong is damage.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use crate::common;

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use common::stores::CountingMeta;
use common::{Clock, changeset, encoded, run};
use urd_engine::state::map_prefix;
use urd_engine::{
    Damage, Engine, Error, FoundMapped, MAX_BATCH, MAX_ENTRIES, MAX_MATCHES, RepoApi, SourceId,
    SourceIdPrefix, SourceName,
};
use urd_env::sim::{SimBuilder, SimEnv};
use urd_local::{Local, Options};
use urd_meta::{MemMeta, MetaBackend, Txn, Write};
use urd_store::MemObjects;
use urd_types::Hash;
use urd_types::id::ChangesetId;

fn source(text: &str) -> SourceName {
    SourceName::new(text).unwrap()
}

fn sid(bytes: &[u8]) -> SourceId {
    SourceId::new(bytes.to_vec()).unwrap()
}

/// The id of a git commit whose 20 bytes are `first`, then `rest` repeated.
fn git_id(first: &[u8], rest: u8) -> SourceId {
    let mut bytes = first.to_vec();
    bytes.resize(20, rest);
    sid(&bytes)
}

fn prefix(text: &str) -> SourceIdPrefix {
    text.parse().unwrap()
}

/// Makes `count` root changesets known, numbered from `from`: their ids.
async fn roots<A: RepoApi>(api: &A, from: i64, count: i64) -> Vec<ChangesetId> {
    let (batch, ids): (Vec<_>, Vec<_>) = (from..from + count)
        .map(|n| encoded(&changeset(&[], BTreeMap::new(), n)))
        .unzip();
    for (bytes, ids) in batch.chunks(MAX_BATCH).zip(ids.chunks(MAX_BATCH)) {
        assert_eq!(api.put_changesets(bytes.to_vec()).await.unwrap(), ids);
    }
    ids
}

/// Declares `source` and maps each of `ids` to a changeset of its own: the entries, in the
/// order of ids.
async fn mapped<A: RepoApi>(
    api: &A,
    source: &SourceName,
    ids: &[SourceId],
    from: i64,
) -> Vec<(SourceId, ChangesetId)> {
    api.declare_source(source, Hash::from_bytes([1; 32]))
        .await
        .unwrap();
    let changesets = roots(api, from, i64::try_from(ids.len()).unwrap()).await;
    let mut entries: Vec<(SourceId, ChangesetId)> = ids.iter().cloned().zip(changesets).collect();
    for chunk in entries.chunks(MAX_ENTRIES) {
        api.map_ids(source, chunk.to_vec()).await.unwrap();
    }
    entries.sort();
    entries
}

/// What the lookup must answer for `prefix` among `entries`, by filtering them.
fn expected(entries: &[(SourceId, ChangesetId)], prefix: &SourceIdPrefix) -> FoundMapped {
    let mut found: Vec<(SourceId, ChangesetId)> = entries
        .iter()
        .filter(|(id, _)| id.to_string().starts_with(&prefix.to_string()))
        .cloned()
        .collect();
    found.sort();
    match found.len() {
        0 => FoundMapped::None,
        1 => {
            let (id, changeset) = found.remove(0);
            FoundMapped::One(id, changeset)
        }
        n => {
            found.truncate(MAX_MATCHES);
            FoundMapped::Several {
                first: found,
                more: n > MAX_MATCHES,
            }
        }
    }
}

/// The rules of the lookup, through `api`: the same on every backend.
async fn contract<A: RepoApi>(api: &A) {
    let git = source("git");
    // Ids at both ends of the key space, either side of its middle, and ids of other
    // lengths: one byte, two, and the longest.
    let ids = [
        git_id(&[], 0x00),
        git_id(&[0x00], 0x01),
        git_id(&[0x7f], 0xff),
        git_id(&[0x80], 0x00),
        git_id(&[0xff], 0xfe),
        git_id(&[], 0xff),
        sid(&[0xab]),
        sid(&[0xab, 0xcd]),
        sid(&[0xab; 64]),
    ];
    let entries = mapped(api, &git, &ids, 0).await;

    // Sources beside it, whose ids start as its own do: one whose name sorts before it
    // (`gis`), one that its name starts (`git-x`, `git.x`, `gitx`), one after it (`giu`).
    let mut others = Vec::new();
    for (n, name) in ["gis", "git-x", "git.x", "gitx", "giu"].iter().enumerate() {
        let other = source(name);
        let start = 100 * (i64::try_from(n).unwrap() + 1);
        others.push((other.clone(), mapped(api, &other, &ids, start).await));
    }
    // A source declared with no map, and one never declared.
    api.declare_source(&source("empty"), Hash::from_bytes([2; 32]))
        .await
        .unwrap();

    let texts: Vec<String> = [
        "0", "00", "000", "0000", "00000", "0001", "7", "7f", "7fff", "8", "80", "800", "f", "ff",
        "fff", "ffff", "fffe", "a", "ab", "abc", "abcd", "abcd0", "ac", "1", "e",
    ]
    .iter()
    .map(|text| (*text).to_owned())
    .chain(ids.iter().map(ToString::to_string))
    .chain([
        "ff".repeat(19) + "fe",
        "ff".repeat(20) + "0",
        "ab".repeat(64),
    ])
    .collect();
    for text in &texts {
        let asked = prefix(text);
        let found = api.find_mapped_ids(&git, &asked).await.unwrap();
        assert_eq!(found, expected(&entries, &asked), "git, {text}");
        for (other, entries) in &others {
            let found = api.find_mapped_ids(other, &asked).await.unwrap();
            // Each source answers its own ids, with its own changesets.
            assert_eq!(found, expected(entries, &asked), "{other}, {text}");
        }
        for nothing in ["empty", "never"] {
            assert_eq!(
                api.find_mapped_ids(&source(nothing), &asked).await.unwrap(),
                FoundMapped::None,
                "{nothing}, {text}"
            );
        }
    }
    // A whole id is one, with the changeset it became; a prefix of the shortest id finds
    // the longer ones that start with it too, in the order of their bytes: the shortest
    // first.
    let whole = git_id(&[], 0xff);
    let became = entries.iter().find(|(id, _)| *id == whole).unwrap().1;
    assert_eq!(
        api.find_mapped_ids(&git, &prefix(&whole.to_string()))
            .await
            .unwrap(),
        FoundMapped::One(whole, became)
    );
    let FoundMapped::Several { first, more } =
        api.find_mapped_ids(&git, &prefix("ab")).await.unwrap()
    else {
        panic!("several ids start with ab");
    };
    assert!(!more);
    assert_eq!(
        first.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>(),
        [sid(&[0xab]), sid(&[0xab; 64]), sid(&[0xab, 0xcd])]
    );
}

/// Ten ids that start alike are all given; eleven, the first ten and that more follow.
async fn many<A: RepoApi>(api: &A) {
    // Ten ids start with `12340` (`123400` to `123409`), and one more with `1234`.
    let ids: Vec<SourceId> = (0..u8::try_from(MAX_MATCHES).unwrap())
        .chain([0x10])
        .map(|n| git_id(&[0x12, 0x34, n], 0x00))
        .collect();
    let entries = mapped(api, &source("many"), &ids, 1000).await;
    let ten = api
        .find_mapped_ids(&source("many"), &prefix("12340"))
        .await
        .unwrap();
    assert_eq!(
        ten,
        FoundMapped::Several {
            first: entries[..10].to_vec(),
            more: false,
        }
    );
    let eleven = api
        .find_mapped_ids(&source("many"), &prefix("1234"))
        .await
        .unwrap();
    assert_eq!(
        eleven,
        FoundMapped::Several {
            first: entries[..MAX_MATCHES].to_vec(),
            more: true,
        }
    );
}

#[test]
fn the_rules_hold_in_memory() {
    run(async {
        let (engine, _) = Engine::init(Clock::new(), MemObjects::new(), MemMeta::new())
            .await
            .unwrap();
        contract(&engine).await;
        many(&engine).await;
    });
}

#[test]
fn the_rules_hold_over_a_repository_on_disk() {
    let mut sim = SimBuilder::new(11)
        .duration(Duration::from_secs(3600))
        .build();
    sim.client("test", |env: SimEnv| async move {
        let local = Local::init(env.clone(), Path::new("/repo"), Options::default())
            .await
            .unwrap();
        let (engine, _) = Engine::init(env.clone(), local.clone(), local.meta().clone())
            .await
            .unwrap();
        contract(&engine).await;
        many(&engine).await;
        local.close().await.unwrap();
        // Opened again, it answers the same.
        let local = Local::open(env.clone(), Path::new("/repo"), Options::default())
            .await
            .unwrap();
        let engine = Engine::open(env.clone(), local.clone(), local.meta().clone())
            .await
            .unwrap();
        let found = engine
            .find_mapped_ids(&source("git"), &prefix("ab"))
            .await
            .unwrap();
        assert!(matches!(found, FoundMapped::Several { more: false, .. }));
        local.close().await.unwrap();
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
}

#[test]
fn a_lookup_is_one_scan_of_a_few_keys_whatever_the_size_of_the_map() {
    run(async {
        let meta = CountingMeta::new(MemMeta::new());
        let (engine, _) = Engine::init(Clock::new(), MemObjects::new(), meta.clone())
            .await
            .unwrap();
        // Five thousand ids, of which every one starts with a byte of its own number.
        let ids: Vec<SourceId> = (0..5_000_u32)
            .map(|n| git_id(&n.to_be_bytes(), 0x5a))
            .collect();
        let entries = mapped(&engine, &source("git"), &ids, 0).await;
        for text in ["0", "00", "0000", "00000", "000013", "00001388", "ff"] {
            meta.take();
            let found = engine
                .find_mapped_ids(&source("git"), &prefix(text))
                .await
                .unwrap();
            let log = meta.take();
            assert_eq!(found, expected(&entries, &prefix(text)), "{text}");
            assert_eq!((log.scans, log.gets.len(), log.txns), (1, 0, 0), "{text}");
            assert!(log.scanned <= MAX_MATCHES + 1, "{text}: {log:?}");
        }
    });
}

#[test]
fn a_wrong_key_or_entry_of_the_map_is_damage() {
    run(async {
        let meta = MemMeta::new();
        let (engine, _) = Engine::init(Clock::new(), MemObjects::new(), meta.clone())
            .await
            .unwrap();
        let git = source("git");
        mapped(&engine, &git, &[git_id(&[0x10], 0)], 0).await;
        // An entry whose value is not a changeset's id.
        let wrong = [&map_prefix(&git)[..], &[0x20; 20]].concat();
        // A key whose id is longer than an id can be.
        let long = [&map_prefix(&git)[..], &[0x30; 65]].concat();
        let written = meta
            .txn(Txn::new(
                Vec::new(),
                vec![
                    Write::Put(wrong.clone(), b"no".to_vec()),
                    Write::Put(
                        long.clone(),
                        urd_engine::state::encode_mapped(ChangesetId::from_hash(Hash::from_bytes(
                            [9; 32],
                        ))),
                    ),
                ],
            ))
            .await
            .unwrap();
        assert!(matches!(written, urd_meta::Outcome::Committed { .. }));
        match engine.find_mapped_ids(&git, &prefix("20")).await {
            Err(Error::Damaged(damage)) => {
                assert!(
                    matches!(&*damage, Damage::State(error) if error.key == wrong),
                    "{damage:?}"
                );
            }
            other => panic!("not damage: {other:?}"),
        }
        match engine.find_mapped_ids(&git, &prefix("3")).await {
            Err(Error::Damaged(damage)) => {
                assert!(
                    matches!(&*damage, Damage::MapKey { key } if *key == long),
                    "{damage:?}"
                );
            }
            other => panic!("not damage: {other:?}"),
        }
        // The rest of the map is read as before.
        assert!(matches!(
            engine.find_mapped_ids(&git, &prefix("1")).await.unwrap(),
            FoundMapped::One(..)
        ));
    });
}

#[test]
fn the_sources_and_the_whole_of_a_map_read_a_page_at_a_time() {
    run(async {
        let (engine, _) = Engine::init(Clock::new(), MemObjects::new(), MemMeta::new())
            .await
            .unwrap();
        assert_eq!(engine.sources().await.unwrap(), []);
        let (git, other) = (source("git"), source("git-other"));
        let ids: Vec<SourceId> = (0..2_500_u32).map(|n| sid(&n.to_be_bytes())).collect();
        let entries = mapped(&engine, &git, &ids, 0).await;
        // A source whose name starts as the other's: none of its entries in the other's map.
        let others = mapped(&engine, &other, &ids[..3], 10_000).await;
        engine
            .declare_source(&source("empty"), Hash::from_bytes([2; 32]))
            .await
            .unwrap();
        let sources = engine.sources().await.unwrap();
        assert_eq!(
            sources,
            vec![
                (source("empty"), Hash::from_bytes([2; 32])),
                (git.clone(), Hash::from_bytes([1; 32])),
                (other.clone(), Hash::from_bytes([1; 32])),
            ]
        );

        for limit in [1, 7, MAX_ENTRIES, MAX_ENTRIES + 5] {
            let mut read = Vec::new();
            let mut after: Option<SourceId> = None;
            loop {
                let (page, more) = engine.map_page(&git, after.as_ref(), limit).await.unwrap();
                assert!(page.len() <= limit.min(MAX_ENTRIES));
                after = page.last().map(|(id, _)| id.clone());
                read.extend(page);
                if !more {
                    break;
                }
            }
            assert_eq!(read, entries, "a page of {limit}");
        }
        let (page, more) = engine.map_page(&other, None, 10).await.unwrap();
        assert_eq!((page, more), (others.clone(), false));
        // A page of exactly what is left: nothing more.
        let (page, more) = engine.map_page(&other, None, 3).await.unwrap();
        assert_eq!((page, more), (others, false));
        let (page, more) = engine.map_page(&source("empty"), None, 10).await.unwrap();
        assert_eq!((page.len(), more), (0, false));
        let (page, more) = engine
            .map_page(&git, Some(&entries[2_498].0), 10)
            .await
            .unwrap();
        assert_eq!((page, more), (vec![entries[2_499].clone()], false));
    });
}

#[test]
fn more_sources_than_a_page_holds_are_read_whole() {
    run(async {
        let (engine, _) = Engine::init(Clock::new(), MemObjects::new(), MemMeta::new())
            .await
            .unwrap();
        let mut declared: Vec<(SourceName, Hash)> = (0..=MAX_ENTRIES)
            .map(|n| (source(&format!("s{n:04}")), Hash::from_bytes([3; 32])))
            .collect();
        for (name, config) in &declared {
            engine.declare_source(name, *config).await.unwrap();
        }
        assert_eq!(engine.sources().await.unwrap(), declared);
        // Exactly a page of them.
        let (engine, _) = Engine::init(Clock::new(), MemObjects::new(), MemMeta::new())
            .await
            .unwrap();
        declared.pop();
        for (name, config) in &declared {
            engine.declare_source(name, *config).await.unwrap();
        }
        assert_eq!(engine.sources().await.unwrap(), declared);
    });
}
