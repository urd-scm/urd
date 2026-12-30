//! The tags as names and changesets only: the same names and changesets as the full
//! question, in the same pages, over the stores in memory and over a repository of
//! `urd-local`; a value whose head is not a tag's refused as damage, never read as another
//! changeset; and one scan of the page and one more key.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use crate::common;

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use common::stores::CountingMeta;
use common::{Clock, changeset, encoded, run};
use urd_engine::state::{StateProblem, decode_tag_changeset, encode_tag, tag_key};
use urd_engine::{
    Annotation, Damage, Engine, Error, MAX_BATCH, MAX_PAGE, RefName, Refusal, RepoApi, Tag,
    TagChangesetsPage, Tagger,
};
use urd_env::sim::{SimBuilder, SimEnv};
use urd_local::{Local, Options};
use urd_meta::{MemMeta, MetaBackend, Outcome, Txn, Write};
use urd_store::MemObjects;
use urd_types::Hash;
use urd_types::changeset::{Person, Timestamp};
use urd_types::id::ChangesetId;

fn name(text: &str) -> RefName {
    RefName::new(text).unwrap()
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

/// The tag `n` at `at`: lightweight, annotated by a tagger, annotated by none, or annotated
/// with a large `extra`, as an import keeps the whole tag of git.
fn tag(n: usize, at: ChangesetId) -> Tag {
    let annotation = |tagger: Option<Tagger>, extra: BTreeMap<String, Vec<u8>>| Annotation {
        tagger,
        message: format!("tag {n}\n\nwith a body"),
        extra,
    };
    let tagger = Tagger {
        person: Person {
            name: "Tess".to_owned(),
            email: "tess@example.com".to_owned(),
        },
        time: Timestamp {
            millis: 1_000_000 + i64::try_from(n).unwrap(),
            offset_minutes: -60,
        },
    };
    let annotation = match n % 4 {
        0 => None,
        1 => Some(annotation(Some(tagger), BTreeMap::new())),
        2 => Some(annotation(None, BTreeMap::new())),
        _ => Some(annotation(
            Some(tagger),
            BTreeMap::from([
                (
                    "import.git.raw".to_owned(),
                    vec![u8::try_from(n % 251).unwrap(); 2000],
                ),
                ("import.git.sha1".to_owned(), vec![0x54; 21]),
            ]),
        )),
    };
    Tag {
        changeset: at,
        annotation,
    }
}

/// The names of the tags made: of one part and of several, sorting before and after one
/// another as bytes do (`a` before `a-b` before `a/b`: `-` is 0x2d, `/` 0x2f).
fn names(count: usize) -> Vec<RefName> {
    (0..count)
        .map(|n| match n % 3 {
            0 => name(&format!("v{n:03}")),
            1 => name(&format!("release/{n:03}")),
            _ => name(&format!("r-{n:03}.x")),
        })
        .collect()
}

/// Makes `count` tags over a few changesets: their names and changesets, in the order of
/// names.
async fn tags<A: RepoApi>(api: &A, count: usize) -> Vec<(RefName, ChangesetId)> {
    let at = roots(api, 0, 7).await;
    let mut made = Vec::new();
    for (n, tag_name) in names(count).into_iter().enumerate() {
        let made_at = at[n % at.len()];
        api.make_tag(&tag_name, tag(n, made_at)).await.unwrap();
        made.push((tag_name, made_at));
    }
    made.sort();
    made
}

/// What the full question gives, as names and changesets.
async fn full<A: RepoApi>(api: &A, after: Option<&RefName>, limit: usize) -> TagChangesetsPage {
    let page = api.tags(after, limit).await.unwrap();
    TagChangesetsPage {
        tags: page
            .tags
            .into_iter()
            .map(|(name, tag)| (name, tag.changeset))
            .collect(),
        more: page.more,
    }
}

/// Every page of `limit`, from the start: the tags, in order.
async fn walk<A: RepoApi>(api: &A, limit: usize) -> Vec<(RefName, ChangesetId)> {
    let mut found = Vec::new();
    let mut after: Option<RefName> = None;
    loop {
        let page = api.tag_changesets(after.as_ref(), limit).await.unwrap();
        assert!(page.tags.len() <= limit.min(MAX_PAGE), "{limit}");
        found.extend(page.tags.iter().cloned());
        match page.tags.last() {
            Some((last, _)) if page.more => after = Some(last.clone()),
            _ => {
                assert!(!page.more, "a page that says more follow ends the walk");
                return found;
            }
        }
    }
}

/// The rules of the question, through `api`: the same on every backend.
async fn contract<A: RepoApi>(api: &A) {
    // A repository with no tag.
    let empty = api.tag_changesets(None, 10).await.unwrap();
    assert_eq!(empty, TagChangesetsPage::default());
    let made = tags(api, 40).await;
    // Every start: none, each name, and names between and beyond them.
    let mut starts: Vec<Option<RefName>> = vec![None];
    starts.extend(made.iter().map(|(name, _)| Some(name.clone())));
    starts
        .extend(["a", "r", "r-0", "release", "release/0", "v", "zz"].map(|text| Some(name(text))));
    for after in &starts {
        for limit in [1, 2, 3, 7, 39, 40, 41, MAX_PAGE, MAX_PAGE + 1] {
            let light = api.tag_changesets(after.as_ref(), limit).await.unwrap();
            assert_eq!(
                light,
                full(api, after.as_ref(), limit).await,
                "{after:?} {limit}"
            );
        }
    }
    // Paged at every size, the pages give every tag once, in order.
    for limit in [1, 2, 3, 5, 13, 40, MAX_PAGE] {
        assert_eq!(walk(api, limit).await, made, "pages of {limit}");
    }
    let first = api.tag_changesets(None, 1).await.unwrap();
    assert_eq!(
        first,
        TagChangesetsPage {
            tags: vec![made[0].clone()],
            more: true,
        }
    );
    let last = &made[made.len() - 1].0;
    assert_eq!(
        api.tag_changesets(Some(last), 5).await.unwrap(),
        TagChangesetsPage::default()
    );
    match api.tag_changesets(None, 0).await {
        Err(Error::Refused(Refusal::ZeroLimit)) => {}
        other => panic!("a limit of 0: {other:?}"),
    }
}

#[test]
fn the_tags_as_changesets_are_those_of_the_full_question_in_memory() {
    run(async {
        let (engine, _) = Engine::init(Clock::new(), MemObjects::new(), MemMeta::new())
            .await
            .unwrap();
        contract(&engine).await;
    });
}

#[test]
fn the_tags_as_changesets_are_those_of_the_full_question_on_disk() {
    let mut sim = SimBuilder::new(13)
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
        local.close().await.unwrap();
        // Opened again, it answers the same.
        let local = Local::open(env.clone(), Path::new("/repo"), Options::default())
            .await
            .unwrap();
        let engine = Engine::open(env.clone(), local.clone(), local.meta().clone())
            .await
            .unwrap();
        assert_eq!(walk(&engine, 3).await, walk(&engine, MAX_PAGE).await);
        assert_eq!(walk(&engine, 3).await.len(), 40);
        local.close().await.unwrap();
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
}

#[test]
fn a_page_is_one_scan_of_the_page_and_one_more_key() {
    run(async {
        let meta = CountingMeta::new(MemMeta::new());
        let (engine, _) = Engine::init(Clock::new(), MemObjects::new(), meta.clone())
            .await
            .unwrap();
        tags(&engine, 30).await;
        for limit in [1, 10, 29, 30, MAX_PAGE] {
            meta.take();
            let page = engine.tag_changesets(None, limit).await.unwrap();
            let log = meta.take();
            assert_eq!(page.tags.len(), limit.min(30));
            assert_eq!((log.scans, log.gets.len(), log.txns), (1, 0, 0), "{limit}");
            assert!(log.scanned <= limit + 1, "{limit}: {log:?}");
        }
    });
}

/// The bytes of a tag at `id`, with no annotation: `{0: id}`.
fn plain(id: [u8; 32]) -> Vec<u8> {
    encode_tag(&Tag {
        changeset: ChangesetId::from_hash(Hash::from_bytes(id)),
        annotation: None,
    })
}

/// The bytes of a tag at `id`, annotated.
fn annotated(id: [u8; 32]) -> Vec<u8> {
    encode_tag(&tag(1, ChangesetId::from_hash(Hash::from_bytes(id))))
}

#[test]
fn the_head_of_a_value_is_read_as_the_full_read_reads_it() {
    let key = b"tag/x";
    for (bytes, id) in [
        (plain([7; 32]), [7; 32]),
        (annotated([9; 32]), [9; 32]),
        (
            encode_tag(&tag(3, ChangesetId::from_hash(Hash::from_bytes([3; 32])))),
            [3; 32],
        ),
    ] {
        assert_eq!(
            decode_tag_changeset(key, &bytes),
            Ok(ChangesetId::from_hash(Hash::from_bytes(id)))
        );
        assert_eq!(
            urd_engine::state::decode_tag(key, &bytes).map(|tag| tag.changeset),
            decode_tag_changeset(key, &bytes)
        );
    }
}

/// Values that are no tag's, each with why: none may be read as a changeset.
fn damaged() -> Vec<(&'static str, Vec<u8>)> {
    let plain = plain([7; 32]);
    let annotated = annotated([9; 32]);
    let mut not_canonical_head = vec![0xa1, 0x00, 0x59, 0x00, 0x20];
    not_canonical_head.extend([7; 32]);
    let mut short_id = vec![0xa1, 0x00, 0x58, 0x1f];
    short_id.extend([7; 31]);
    let mut text_id = vec![0xa1, 0x00, 0x78, 0x20];
    text_id.extend([b'a'; 32]);
    let mut second_key = annotated.clone();
    second_key[36] = 0x02;
    let mut not_a_map = annotated.clone();
    not_a_map[37] = 0x40;
    let mut first_key = plain.clone();
    first_key[1] = 0x01;
    let mut three = annotated.clone();
    three[0] = 0xa3;
    let mut trailing = plain.clone();
    trailing.push(0x00);
    vec![
        ("empty", Vec::new()),
        ("not a map", vec![0x40]),
        ("an array", [&[0x81][..], &plain[1..]].concat()),
        ("an empty map", vec![0xa0]),
        ("a map of three", three),
        (
            "an indefinite map",
            [&[0xbf][..], &plain[1..], &[0xff][..]].concat(),
        ),
        ("the first key not 0", first_key),
        ("an id of 31 bytes", short_id),
        ("an id as text", text_id),
        ("a head not the shortest", not_canonical_head),
        ("cut in the id", plain[..20].to_vec()),
        ("cut after the head", plain[..3].to_vec()),
        ("a byte after the one field", trailing),
        ("a second key not 1", second_key),
        ("an annotation that is not a map", not_a_map),
        ("an annotation missing", annotated[..37].to_vec()),
    ]
}

#[test]
fn a_value_that_is_no_tag_is_refused_as_the_full_read_refuses_it() {
    for (why, bytes) in damaged() {
        let found = decode_tag_changeset(b"tag/x", &bytes);
        let Err(error) = found else {
            panic!("{why}: read as {found:?}");
        };
        assert_eq!(error.key, b"tag/x", "{why}");
        // The full read refuses it too.
        assert!(
            urd_engine::state::decode_tag(b"tag/x", &bytes).is_err(),
            "{why}"
        );
    }
    // What the light read names, at the edges.
    let mut short_id = vec![0xa1, 0x00, 0x58, 0x1f];
    short_id.extend([7; 31]);
    assert_eq!(
        decode_tag_changeset(b"k", &short_id).unwrap_err().problem,
        StateProblem::Malformed(0)
    );
    assert_eq!(
        decode_tag_changeset(b"k", &[0x40]).unwrap_err().problem,
        StateProblem::NotAMap
    );
}

#[test]
fn a_damaged_tag_in_a_page_is_damage_naming_its_key() {
    run(async {
        let meta = MemMeta::new();
        let (engine, _) = Engine::init(Clock::new(), MemObjects::new(), meta.clone())
            .await
            .unwrap();
        tags(&engine, 6).await;
        for (why, bytes) in damaged() {
            let key = tag_key(&name("m/damaged"));
            let written = meta
                .txn(Txn::new(Vec::new(), vec![Write::Put(key.clone(), bytes)]))
                .await
                .unwrap();
            assert!(matches!(written, Outcome::Committed { .. }));
            for limit in [1, MAX_PAGE] {
                // The damaged tag is in the page: from the start, or right after `a`.
                let after = (limit == 1).then(|| name("m"));
                match engine.tag_changesets(after.as_ref(), limit).await {
                    Err(Error::Damaged(damage)) => assert!(
                        matches!(&*damage, Damage::State(error) if error.key == key),
                        "{why}: {damage:?}"
                    ),
                    other => panic!("{why}: {other:?}"),
                }
            }
            // A page that does not reach it reads as before.
            let after = engine
                .tag_changesets(Some(&name("m/damaged")), 2)
                .await
                .unwrap();
            assert_eq!(after.tags.len(), 2, "{why}");
        }
    });
}

#[test]
fn an_annotation_damaged_after_its_head_is_left_to_the_full_read() {
    run(async {
        let meta = MemMeta::new();
        let (engine, _) = Engine::init(Clock::new(), MemObjects::new(), meta.clone())
            .await
            .unwrap();
        let at = roots(&engine, 0, 1).await[0];
        // A valid head, then an annotation whose message is not text: the changeset is
        // read where the full read reads it, and the full read refuses the tag.
        let mut bytes = encode_tag(&tag(1, at));
        let message = bytes
            .windows(5)
            .position(|window| window == b"tag 1")
            .unwrap();
        bytes[message] = 0xff;
        let key = tag_key(&name("v1"));
        meta.txn(Txn::new(Vec::new(), vec![Write::Put(key.clone(), bytes)]))
            .await
            .unwrap();
        let page = engine.tag_changesets(None, 10).await.unwrap();
        assert_eq!(page.tags, [(name("v1"), at)]);
        match engine.tags(None, 10).await {
            Err(Error::Damaged(damage)) => {
                assert!(matches!(&*damage, Damage::State(error) if error.key == key));
            }
            other => panic!("the full read: {other:?}"),
        }
    });
}
