//! The questions on history, by hand: changesets found by the first digits of their ids,
//! each answer and each error exact.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

mod common;

use std::collections::BTreeMap;

use common::{MemEngine, Repo, changeset, default_ws, encoded, run};
use urd_engine::state::INDEX_PREFIX;
use urd_engine::{Damage, Error, Found, MAX_MATCHES, RepoApi};
use urd_meta::{MetaBackend, Txn, Write};
use urd_types::Hash;
use urd_types::id::{ChangesetId, IdPrefix};

fn prefix(text: &str) -> IdPrefix {
    text.parse().unwrap()
}

/// Creates the changesets `batch` on the default workspace, in calls of a thousand, and
/// gives their ids.
async fn create_all(
    engine: &MemEngine,
    batch: Vec<urd_types::changeset::Changeset>,
) -> Vec<ChangesetId> {
    let mut ids = Vec::new();
    for chunk in batch.chunks(1_000) {
        let version = engine
            .workspace(&default_ws())
            .await
            .unwrap()
            .unwrap()
            .version;
        let bytes = chunk.iter().map(|c| encoded(c).0).collect();
        engine
            .create_changesets(&default_ws(), bytes, version)
            .await
            .unwrap();
        ids.extend(chunk.iter().map(|c| encoded(c).1));
    }
    ids
}

/// A repository of `count` roots that change no file, each at its own time.
async fn roots(count: i64) -> (Repo, Vec<ChangesetId>) {
    let repo = Repo::new().await;
    let batch = (0..count)
        .map(|millis| changeset(&[], BTreeMap::new(), millis))
        .collect();
    let ids = create_all(&repo.engine, batch).await;
    (repo, ids)
}

/// What [`RepoApi::find_changesets`] must answer for `prefix` among `ids`, by filtering them
/// all.
fn expected(ids: &[ChangesetId], prefix: &IdPrefix) -> Found {
    let mut matches: Vec<_> = ids
        .iter()
        .copied()
        .filter(|id| prefix.matches(&id.hash()))
        .collect();
    matches.sort();
    match matches.len() {
        0 => Found::None,
        1 => Found::One(matches[0]),
        n => Found::Several {
            first: matches[..n.min(MAX_MATCHES)].to_vec(),
            more: n > MAX_MATCHES,
        },
    }
}

/// The text of the first `digits` hex digits of `hash`.
fn digits_of(hash: &Hash, digits: usize) -> String {
    hash.to_string()[..digits].to_owned()
}

#[test]
fn every_prefix_of_one_two_and_three_digits_finds_what_filtering_finds() {
    run(async {
        let (repo, ids) = roots(4_096).await;
        // How many prefixes of each length gave each number of matches.
        let mut counts: BTreeMap<(usize, usize), usize> = BTreeMap::new();
        for digits in 1..=3 {
            for n in 0..16_usize.pow(u32::try_from(digits).unwrap()) {
                let text = format!("{n:0digits$x}");
                let prefix = prefix(&text);
                let found = repo.engine.find_changesets(&prefix).await.unwrap();
                assert_eq!(found, expected(&ids, &prefix), "{text}");
                let matches = ids.iter().filter(|id| prefix.matches(&id.hash())).count();
                *counts.entry((digits, matches)).or_default() += 1;
            }
        }
        eprintln!("(digits, matches): prefixes {counts:?}");
        // One digit: hundreds each. Three: none, one or a few.
        assert!(
            counts
                .keys()
                .all(|&(digits, n)| digits != 1 || n > MAX_MATCHES + 1)
        );
        for n in [0, 1, 2] {
            assert!(
                counts.contains_key(&(3, n)),
                "no prefix of 3 digits with {n}"
            );
        }
        // Two digits, about 16 each: exactly ten, and exactly eleven, are among them.
        assert!(
            counts.contains_key(&(2, MAX_MATCHES)),
            "none of exactly ten"
        );
        assert!(
            counts.contains_key(&(2, MAX_MATCHES + 1)),
            "none of exactly eleven"
        );
    });
}

#[test]
fn exactly_ten_matches_are_all_given_and_eleven_say_there_are_more() {
    run(async {
        let (repo, ids) = roots(4_096).await;
        let with = |count: usize| {
            (0..256)
                .map(|n| prefix(&format!("{n:02x}")))
                .find(|p| ids.iter().filter(|id| p.matches(&id.hash())).count() == count)
                .unwrap()
        };
        let ten = with(10);
        let Found::Several { first, more } = repo.engine.find_changesets(&ten).await.unwrap()
        else {
            panic!("not several");
        };
        assert_eq!((first.len(), more), (10, false));
        let eleven = with(11);
        let Found::Several { first, more } = repo.engine.find_changesets(&eleven).await.unwrap()
        else {
            panic!("not several");
        };
        let mut all: Vec<_> = ids
            .iter()
            .copied()
            .filter(|id| eleven.matches(&id.hash()))
            .collect();
        all.sort();
        assert_eq!(first, all[..10]);
        assert!(more);
    });
}

#[test]
fn odd_and_even_prefixes_and_a_whole_id() {
    run(async {
        let (repo, ids) = roots(64).await;
        let id = ids[17];
        let hash = id.hash();
        // Every length of the id's text finds it, alone once the prefix is long enough.
        for digits in 1..=64 {
            let prefix = prefix(&digits_of(&hash, digits));
            let found = repo.engine.find_changesets(&prefix).await.unwrap();
            assert_eq!(found, expected(&ids, &prefix), "{digits} digits");
            if digits >= 8 {
                assert_eq!(found, Found::One(id), "{digits} digits");
            }
        }
        // Upper case is the same prefix.
        let upper = prefix(&digits_of(&hash, 9).to_uppercase());
        assert_eq!(
            repo.engine.find_changesets(&upper).await.unwrap(),
            Found::One(id)
        );

        // An odd prefix names the ids whose next half byte is anything: its last digit
        // with each of the sixteen after it.
        let text = digits_of(&hash, 7);
        let low = format!("{text}0");
        let high = format!("{text}f");
        assert_eq!(prefix(&text).first(), prefix(&low).first());
        assert_eq!(prefix(&text).last(), prefix(&high).last());

        // A whole id that is no changeset's, and a prefix that matches nothing.
        let mut other = *hash.as_bytes();
        other[31] ^= 1;
        let other = Hash::from_bytes(other);
        assert_eq!(
            repo.engine
                .find_changesets(&prefix(&other.to_string()))
                .await
                .unwrap(),
            Found::None
        );
        let unused = (0..4096)
            .map(|n| format!("{n:03x}"))
            .find(|t| ids.iter().all(|id| !id.hash().to_string().starts_with(t)))
            .unwrap();
        assert_eq!(
            repo.engine.find_changesets(&prefix(&unused)).await.unwrap(),
            Found::None
        );
    });
}

#[test]
fn an_odd_prefix_finds_ids_whose_next_digit_is_any() {
    run(async {
        let (repo, ids) = roots(4_096).await;
        // The ids that share a prefix of 3 digits, and differ in the fourth.
        let mut by_three: BTreeMap<String, Vec<ChangesetId>> = BTreeMap::new();
        for &id in &ids {
            by_three
                .entry(digits_of(&id.hash(), 3))
                .or_default()
                .push(id);
        }
        let (text, mut shared) = by_three
            .into_iter()
            .find(|(_, ids)| {
                ids.len() >= 2
                    && ids
                        .iter()
                        .any(|id| digits_of(&id.hash(), 4) != digits_of(&ids[0].hash(), 4))
            })
            .unwrap();
        shared.sort();
        let found = repo.engine.find_changesets(&prefix(&text)).await.unwrap();
        assert_eq!(
            found,
            Found::Several {
                first: shared.clone(),
                more: false
            },
            "{text}"
        );
    });
}

#[test]
fn a_repository_without_history_finds_nothing() {
    run(async {
        let repo = Repo::new().await;
        for text in ["0", "f", "ab", "123", &"e".repeat(64)] {
            assert_eq!(
                repo.engine.find_changesets(&prefix(text)).await.unwrap(),
                Found::None,
                "{text}"
            );
        }
    });
}

#[test]
fn a_key_of_the_index_that_is_no_id_is_damage() {
    run(async {
        let (repo, ids) = roots(4).await;
        let first = ids[0].hash().as_bytes()[0];
        // An entry of the index whose key is one byte short of an id, among the ids of the
        // first digit of `first`.
        let mut key = INDEX_PREFIX.to_vec();
        key.extend_from_slice(&ids[0].hash().as_bytes()[..31]);
        repo.meta
            .txn(Txn::new(
                Vec::new(),
                vec![Write::Put(key.clone(), Vec::new())],
            ))
            .await
            .unwrap();
        let text = format!("{:x}", first >> 4);
        let error = repo
            .engine
            .find_changesets(&prefix(&text))
            .await
            .unwrap_err();
        match &error {
            Error::Damaged(damage) => {
                assert!(matches!(&**damage, Damage::IndexKey { key: found } if *found == key));
            }
            other => panic!("not damage: {other:?}"),
        }
        assert!(!error.is_retry());
        assert_eq!(
            error.to_string(),
            format!(
                "the repository is damaged: the key \"{}\" of the index of changesets is not \
                 that of an id",
                key.escape_ascii()
            )
        );
        // The full id is not among the keys the short one shares a range with.
        assert_eq!(
            repo.engine
                .find_changesets(&prefix(&ids[1].hash().to_string()))
                .await
                .unwrap(),
            Found::One(ids[1])
        );
    });
}
