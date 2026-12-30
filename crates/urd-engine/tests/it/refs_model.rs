//! Refs, tags, sources and their maps against a model: plain maps, which know nothing of
//! stores. Random calls (refs made, moved forward and back, sent twice, raced from an old
//! version; names that clash as directories; tags made twice; entries written twice with
//! the same and another changeset; sources declared again with another hash) give what the
//! model gives, and every log of a ref, read by its prefix, is the model's.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use crate::common;

use std::collections::BTreeMap;
use std::sync::Mutex;

use common::history::History;
use common::rules::check_rules;
use common::{MemEngine, Repo, changeset, encoded, run};
use proptest::prelude::*;
use proptest::test_runner::{TestRng, TestRunner};
use urd_engine::state::{RefCause, RefMove, ref_log_prefix};
use urd_engine::{
    Annotation, Error, MAX_PAGE, Moves, Ref, RefName, RefRules, RefsPage, Refusal, RepoApi,
    SourceId, SourceName, Tag, TagChangesetsPage, Tagger, TagsPage,
};
use urd_meta::{KeyRange, MetaBackend};
use urd_types::Hash;
use urd_types::changeset::{Person, Timestamp};
use urd_types::id::ChangesetId;

/// Names that start each other, and directories of each other.
const NAMES: &[&str] = &[
    "a",
    "a/b",
    "a/b/c",
    "ab",
    "a-b",
    "b",
    "b/a",
    "main",
    "release",
    "release/1",
];
const SOURCES: &[&str] = &["git", "svn", "git-2"];

#[derive(Clone, Debug)]
enum Pick {
    /// A known changeset, by its place among them.
    Known(usize),
    /// A changeset no one made.
    Stranger,
}

#[derive(Clone, Debug)]
enum Expected {
    Current,
    /// The version before a move of the ref, or 1 if none.
    Stale,
    Zero,
}

#[derive(Clone, Debug)]
enum Op {
    /// Makes a line of changesets known on a known one, or as a new root.
    Grow {
        on: Option<usize>,
        count: usize,
    },
    MakeRef {
        name: usize,
        at: Pick,
        anywhere: bool,
    },
    MoveRef {
        name: usize,
        to: Pick,
        expected: Expected,
    },
    ReadRef(usize),
    Refs {
        after: Option<usize>,
        limit: usize,
    },
    MakeTag {
        name: usize,
        at: Pick,
        note: Option<u8>,
    },
    ReadTag(usize),
    Tags {
        after: Option<usize>,
        limit: usize,
    },
    Declare {
        source: usize,
        config: u8,
    },
    Declaration(usize),
    Map {
        source: usize,
        entries: Vec<(u8, Pick)>,
    },
    Mapped {
        source: usize,
        ids: Vec<u8>,
    },
}

fn pick() -> impl Strategy<Value = Pick> {
    prop_oneof![
        12 => (0..64_usize).prop_map(Pick::Known),
        1 => Just(Pick::Stranger),
    ]
}

fn op() -> impl Strategy<Value = Op> {
    let name = || 0..NAMES.len();
    let after = || prop::option::of(0..NAMES.len());
    prop_oneof![
        3 => (prop::option::of(0..64_usize), 1..4_usize)
            .prop_map(|(on, count)| Op::Grow { on, count }),
        6 => (name(), pick(), prop::bool::weighted(0.3))
            .prop_map(|(name, at, anywhere)| Op::MakeRef { name, at, anywhere }),
        8 => (
            name(),
            pick(),
            prop_oneof![
                6 => Just(Expected::Current),
                2 => Just(Expected::Stale),
                1 => Just(Expected::Zero),
            ]
        )
            .prop_map(|(name, to, expected)| Op::MoveRef { name, to, expected }),
        2 => name().prop_map(Op::ReadRef),
        2 => (after(), 0..5_usize).prop_map(|(after, limit)| Op::Refs { after, limit }),
        5 => (name(), pick(), prop::option::weighted(0.4, 0..3_u8))
            .prop_map(|(name, at, note)| Op::MakeTag { name, at, note }),
        2 => name().prop_map(Op::ReadTag),
        2 => (after(), 0..5_usize).prop_map(|(after, limit)| Op::Tags { after, limit }),
        3 => (0..SOURCES.len(), 0..2_u8)
            .prop_map(|(source, config)| Op::Declare { source, config }),
        1 => (0..SOURCES.len()).prop_map(Op::Declaration),
        6 => (
            0..SOURCES.len(),
            prop::collection::vec((0..6_u8, pick()), 0..4)
        )
            .prop_map(|(source, entries)| Op::Map { source, entries }),
        2 => (0..SOURCES.len(), prop::collection::vec(0..7_u8, 0..4))
            .prop_map(|(source, ids)| Op::Mapped { source, ids }),
    ]
}

fn stranger() -> ChangesetId {
    ChangesetId::from_hash(Hash::from_bytes([0xee; 32]))
}

fn name(n: usize) -> RefName {
    RefName::new(NAMES[n]).unwrap()
}

fn source(n: usize) -> SourceName {
    SourceName::new(SOURCES[n]).unwrap()
}

/// The id numbered `n`: a few bytes, sometimes a git commit id's 20.
fn sid(n: u8) -> SourceId {
    let len = if n.is_multiple_of(2) {
        20
    } else {
        1 + usize::from(n)
    };
    SourceId::new(vec![n; len]).unwrap()
}

fn tag_of(at: ChangesetId, note: Option<u8>) -> Tag {
    Tag {
        changeset: at,
        annotation: note.map(|n| Annotation {
            // Note 0 has no tagger, as git's oldest tags.
            tagger: (n > 0).then(|| Tagger {
                person: Person {
                    name: "Ada".into(),
                    email: String::new(),
                },
                time: Timestamp {
                    millis: i64::from(n),
                    offset_minutes: -60,
                },
            }),
            message: format!("note {n}"),
            extra: BTreeMap::from([("n".to_owned(), vec![n])]),
        }),
    }
}

/// The naive repository.
#[derive(Default)]
struct Model {
    /// The known changesets, in the order they became known, and their parents.
    known: Vec<ChangesetId>,
    history: History,
    /// The number of the next changeset made: its time, so that no two are alike.
    next: i64,
    refs: BTreeMap<String, Ref>,
    /// The moves of each ref: the head before, the head after.
    logs: BTreeMap<String, Vec<(Option<ChangesetId>, ChangesetId)>>,
    /// The version of each ref before its last move.
    before: BTreeMap<String, u64>,
    tags: BTreeMap<String, Tag>,
    sources: BTreeMap<String, Hash>,
    map: BTreeMap<(String, SourceId), ChangesetId>,
}

impl Model {
    fn pick(&self, pick: &Pick) -> ChangesetId {
        match *pick {
            Pick::Known(i) if !self.known.is_empty() => self.known[i % self.known.len()],
            _ => stranger(),
        }
    }

    fn is_known(&self, id: ChangesetId) -> bool {
        self.history.contains(id)
    }

    /// A name of `set` that clashes with `name` as a directory: one of its directories,
    /// shortest first, else the first below it.
    fn clash<T>(set: &BTreeMap<String, T>, name: &RefName) -> Option<RefName> {
        if let Some(dir) = name.dirs().find(|dir| set.contains_key(*dir)) {
            return Some(RefName::new(dir).unwrap());
        }
        let below = format!("{name}/");
        set.range(below.clone()..)
            .next()
            .filter(|(other, _)| other.starts_with(&below))
            .map(|(other, _)| RefName::new(other.clone()).unwrap())
    }
}

/// How many times each kind of outcome was seen.
type Seen = Mutex<BTreeMap<&'static str, usize>>;

fn note(seen: &Seen, kind: &'static str) {
    *seen.lock().unwrap().entry(kind).or_default() += 1;
}

/// Compares a refusal or a lost race of the engine with the model's.
fn same_error<T: std::fmt::Debug>(found: Result<T, Error>, expected: &Error) {
    match (found, expected) {
        (Err(Error::Refused(found)), Error::Refused(expected)) => assert_eq!(found, *expected),
        (Err(Error::RefMoved { now: found }), Error::RefMoved { now }) => {
            assert_eq!(found, *now);
        }
        (found, expected) => panic!("{found:?}, not {expected:?}"),
    }
}

async fn grow(engine: &MemEngine, model: &mut Model, on: Option<usize>, count: usize) {
    let mut tip =
        on.and_then(|i| (!model.known.is_empty()).then(|| model.known[i % model.known.len()]));
    let mut batch = Vec::new();
    let mut ids = Vec::new();
    for _ in 0..count {
        let parents: Vec<_> = tip.into_iter().collect();
        let (bytes, id) = encoded(&changeset(&parents, BTreeMap::new(), model.next));
        model.next += 1;
        assert!(model.history.add(id, &parents));
        batch.push(bytes);
        ids.push(id);
        tip = Some(id);
    }
    assert_eq!(engine.put_changesets(batch).await.unwrap(), ids);
    model.known.extend(ids);
}

async fn make_ref(
    engine: &MemEngine,
    model: &mut Model,
    seen: &Seen,
    n: usize,
    at: ChangesetId,
    anywhere: bool,
) {
    let (key, ref_name) = (NAMES[n].to_owned(), name(n));
    let rules = RefRules {
        moves: if anywhere {
            Moves::Anywhere
        } else {
            Moves::Forward
        },
        ..RefRules::default()
    };
    let found = engine.make_ref(&ref_name, at, rules.clone()).await;
    let expected = if !model.is_known(at) {
        Err(Error::Refused(Refusal::UnknownChangeset(at)))
    } else if let Some(now) = model.refs.get(&key).cloned() {
        if now.head == at && now.rules == rules {
            Ok(now)
        } else {
            Err(Error::RefMoved { now: Some(now) })
        }
    } else if let Some(other) = Model::clash(&model.refs, &ref_name) {
        Err(Error::Refused(Refusal::RefClash {
            name: ref_name,
            other,
        }))
    } else {
        let made = found.unwrap();
        assert_eq!((made.head, made.rules.clone()), (at, rules));
        note(seen, "make: made");
        model.refs.insert(key.clone(), made);
        model.logs.insert(key, vec![(None, at)]);
        return;
    };
    note(
        seen,
        match &expected {
            Ok(_) => "make: sent twice",
            Err(Error::RefMoved { .. }) => "make: there with another head",
            Err(Error::Refused(Refusal::UnknownChangeset(_))) => "make: unknown changeset",
            Err(_) => "make: a clash",
        },
    );
    match expected {
        Ok(now) => assert_eq!(found.unwrap(), now),
        Err(error) => same_error(found, &error),
    }
}

async fn move_ref(
    engine: &MemEngine,
    model: &mut Model,
    seen: &Seen,
    n: usize,
    to: ChangesetId,
    expected: &Expected,
) {
    let (key, ref_name) = (NAMES[n].to_owned(), name(n));
    let now = model.refs.get(&key).cloned();
    let version = match (expected, &now) {
        (Expected::Zero, _) | (_, None) => 0,
        (Expected::Current, Some(now)) => now.version,
        (Expected::Stale, Some(_)) => model.before.get(&key).copied().unwrap_or(1),
    };
    let found = engine.move_ref(&ref_name, to, version).await;
    let answer = match now {
        _ if !model.is_known(to) => Err(Error::Refused(Refusal::UnknownChangeset(to))),
        None => Err(Error::RefMoved { now: None }),
        Some(now) if now.head == to => Ok(now),
        Some(now) if now.version != version => Err(Error::RefMoved { now: Some(now) }),
        Some(now)
            if now.rules.moves == Moves::Forward && !model.history.is_ancestor(now.head, to) =>
        {
            Err(Error::Refused(Refusal::NotForward {
                name: ref_name,
                head: now.head,
                to,
            }))
        }
        Some(now) => {
            let moved = found.unwrap();
            assert_eq!((moved.head, moved.rules.clone()), (to, now.rules.clone()));
            assert!(moved.version > now.version);
            note(
                seen,
                if now.rules.moves == Moves::Forward {
                    "move: forward"
                } else {
                    "move: anywhere"
                },
            );
            model.before.insert(key.clone(), now.version);
            model.refs.insert(key.clone(), moved);
            model.logs.get_mut(&key).unwrap().push((Some(now.head), to));
            return;
        }
    };
    note(
        seen,
        match &answer {
            Ok(_) => "move: there already",
            Err(Error::RefMoved { now: None }) => "move: no such ref",
            Err(Error::RefMoved { .. }) => "move: a lost race",
            Err(Error::Refused(Refusal::UnknownChangeset(_))) => "move: unknown changeset",
            Err(_) => "move: not forward",
        },
    );
    match answer {
        Ok(now) => assert_eq!(found.unwrap(), now),
        Err(error) => same_error(found, &error),
    }
}

async fn make_tag(engine: &MemEngine, model: &mut Model, seen: &Seen, n: usize, tag: Tag) {
    let (key, tag_name) = (NAMES[n].to_owned(), name(n));
    let found = engine.make_tag(&tag_name, tag.clone()).await;
    let expected = if !model.is_known(tag.changeset) {
        Err(Refusal::UnknownChangeset(tag.changeset))
    } else if let Some(there) = model.tags.get(&key) {
        if *there == tag {
            Ok(())
        } else {
            Err(Refusal::TagExists {
                name: tag_name,
                there: Box::new(there.clone()),
            })
        }
    } else if let Some(other) = Model::clash(&model.tags, &tag_name) {
        Err(Refusal::TagClash {
            name: tag_name,
            other,
        })
    } else {
        found.unwrap();
        note(seen, "tag: made");
        if tag.annotation.as_ref().is_some_and(|a| a.tagger.is_none()) {
            note(seen, "tag: made with no tagger");
        }
        model.tags.insert(key, tag);
        return;
    };
    note(
        seen,
        match &expected {
            Ok(()) => "tag: made again",
            Err(Refusal::UnknownChangeset(_)) => "tag: unknown changeset",
            Err(Refusal::TagExists { .. }) => "tag: another there",
            Err(_) => "tag: a clash",
        },
    );
    match expected {
        Ok(()) => found.unwrap(),
        Err(refusal) => same_error(found, &Error::Refused(refusal)),
    }
}

async fn declare(engine: &MemEngine, model: &mut Model, seen: &Seen, n: usize, config: Hash) {
    let found = engine.declare_source(&source(n), config).await;
    match model.sources.get(SOURCES[n]) {
        None => {
            found.unwrap();
            note(seen, "declare: made");
            model.sources.insert(SOURCES[n].to_owned(), config);
        }
        Some(&recorded) if recorded == config => {
            found.unwrap();
            note(seen, "declare: again");
        }
        Some(&recorded) => {
            note(seen, "declare: another hash");
            let refusal = Refusal::SourceDeclared {
                source: source(n),
                recorded,
            };
            same_error(found, &Error::Refused(refusal));
        }
    }
}

async fn map(
    engine: &MemEngine,
    model: &mut Model,
    seen: &Seen,
    n: usize,
    entries: Vec<(SourceId, ChangesetId)>,
) {
    let found = engine.map_ids(&source(n), entries.clone()).await;
    let key = SOURCES[n].to_owned();
    let refusal = if model.sources.contains_key(&key) {
        let mut batch: BTreeMap<SourceId, ChangesetId> = BTreeMap::new();
        let mut refusal = None;
        for (index, (id, changeset)) in entries.iter().enumerate() {
            let mapped = model
                .map
                .get(&(key.clone(), id.clone()))
                .or_else(|| batch.get(id))
                .copied();
            match mapped {
                Some(mapped) if mapped == *changeset => {}
                Some(mapped) => {
                    refusal = Some(Refusal::MapConflict {
                        index,
                        id: id.clone(),
                        mapped,
                        given: *changeset,
                    });
                    break;
                }
                None if !model.is_known(*changeset) => {
                    refusal = Some(Refusal::MapUnknown {
                        index,
                        id: id.clone(),
                        changeset: *changeset,
                    });
                    break;
                }
                None => {
                    batch.insert(id.clone(), *changeset);
                }
            }
        }
        if refusal.is_none() {
            note(
                seen,
                if batch.is_empty() {
                    "map: nothing new"
                } else {
                    "map: written"
                },
            );
            model
                .map
                .extend(batch.into_iter().map(|(id, c)| ((key.clone(), id), c)));
        }
        refusal
    } else {
        Some(Refusal::Undeclared { source: source(n) })
    };
    match refusal {
        None => found.unwrap(),
        Some(refusal) => {
            note(
                seen,
                match refusal {
                    Refusal::Undeclared { .. } => "map: undeclared",
                    Refusal::MapConflict { .. } => "map: another changeset",
                    _ => "map: unknown changeset",
                },
            );
            same_error(found, &Error::Refused(refusal));
        }
    }
}

/// The names of a page of `set` after `after`, of `limit`, and whether more follow.
fn page<T: Clone>(
    set: &BTreeMap<String, T>,
    after: Option<usize>,
    limit: usize,
) -> (Vec<(RefName, T)>, bool) {
    let all: Vec<(RefName, T)> = set
        .iter()
        .filter(|(name, _)| after.is_none_or(|a| name.as_str() > NAMES[a]))
        .map(|(name, value)| (RefName::new(name.clone()).unwrap(), value.clone()))
        .collect();
    let limit = limit.min(MAX_PAGE);
    (all.iter().take(limit).cloned().collect(), all.len() > limit)
}

/// Compares a page found with a limit of `limit` with the model's `page`: refused for a
/// limit of 0.
fn same_page<T: PartialEq + std::fmt::Debug>(found: Result<T, Error>, limit: usize, page: &T) {
    if limit == 0 {
        same_error(found, &Error::Refused(Refusal::ZeroLimit));
    } else {
        assert_eq!(found.unwrap(), *page);
    }
}

async fn check(ops: Vec<Op>, seen: &Seen) {
    let repo = Repo::new().await;
    let engine: &MemEngine = &repo.engine;
    let mut model = Model::default();
    grow(engine, &mut model, None, 3).await;
    for op in ops {
        match op {
            Op::Grow { on, count } => grow(engine, &mut model, on, count).await,
            Op::MakeRef { name, at, anywhere } => {
                let at = model.pick(&at);
                make_ref(engine, &mut model, seen, name, at, anywhere).await;
            }
            Op::MoveRef { name, to, expected } => {
                let to = model.pick(&to);
                move_ref(engine, &mut model, seen, name, to, &expected).await;
            }
            Op::ReadRef(n) => {
                let found = engine.reference(&name(n)).await.unwrap();
                assert_eq!(found, model.refs.get(NAMES[n]).cloned());
            }
            Op::Refs { after, limit } => {
                let found = engine.refs(after.map(name).as_ref(), limit).await;
                let (refs, more) = page(&model.refs, after, limit);
                if limit > 0 && more {
                    note(seen, "refs: more");
                }
                same_page(found, limit, &RefsPage { refs, more });
            }
            Op::MakeTag { name, at, note } => {
                let tag = tag_of(model.pick(&at), note);
                make_tag(engine, &mut model, seen, name, tag).await;
            }
            Op::ReadTag(n) => {
                let found = engine.tag(&name(n)).await.unwrap();
                assert_eq!(found, model.tags.get(NAMES[n]).cloned());
            }
            Op::Tags { after, limit } => {
                let found = engine.tags(after.map(name).as_ref(), limit).await;
                let light = engine.tag_changesets(after.map(name).as_ref(), limit).await;
                let (tags, more) = page(&model.tags, after, limit);
                if limit > 0 && more {
                    note(seen, "tags: more");
                }
                // The tags as names and changesets only: the same page.
                let changesets = tags
                    .iter()
                    .map(|(name, tag)| (name.clone(), tag.changeset))
                    .collect();
                same_page(
                    light,
                    limit,
                    &TagChangesetsPage {
                        tags: changesets,
                        more,
                    },
                );
                same_page(found, limit, &TagsPage { tags, more });
            }
            Op::Declare { source, config } => {
                let config = Hash::from_bytes([config; 32]);
                declare(engine, &mut model, seen, source, config).await;
            }
            Op::Declaration(n) => {
                let found = engine.declaration(&source(n)).await.unwrap();
                assert_eq!(found, model.sources.get(SOURCES[n]).copied());
            }
            Op::Map { source, entries } => {
                let entries = entries
                    .iter()
                    .map(|(id, at)| (sid(*id), model.pick(at)))
                    .collect();
                map(engine, &mut model, seen, source, entries).await;
            }
            Op::Mapped { source: n, ids } => {
                let ids: Vec<SourceId> = ids.into_iter().map(sid).collect();
                let found = engine.mapped_ids(&source(n), &ids).await.unwrap();
                let expected: Vec<_> = ids
                    .iter()
                    .map(|id| model.map.get(&(SOURCES[n].to_owned(), id.clone())).copied())
                    .collect();
                assert_eq!(found, expected);
            }
        }
    }
    check_end(&repo, &model).await;
}

/// Checks the state the calls left: every log of a ref, read by its prefix as a reader
/// would, is the model's; the rules of the state hold; the refs and tags are the model's.
async fn check_end(repo: &Repo, model: &Model) {
    for (key, moves) in &model.logs {
        let prefix = ref_log_prefix(&RefName::new(key.clone()).unwrap());
        let read = repo
            .meta
            .scan(KeyRange::prefix(&prefix), usize::MAX)
            .await
            .unwrap();
        let found: Vec<(Option<ChangesetId>, ChangesetId)> = read
            .value
            .iter()
            .map(|(k, entry)| {
                let moved = RefMove::decode(k, &entry.value).unwrap();
                let cause = if moved.before.is_none() {
                    RefCause::Made
                } else {
                    RefCause::Moved
                };
                assert_eq!(moved.cause, cause);
                (moved.before, moved.after)
            })
            .collect();
        assert_eq!(&found, moves, "the log of {key}");
    }
    let state = check_rules(&repo.objects, &repo.meta).await.unwrap();
    let refs: BTreeMap<String, Ref> = state
        .refs
        .into_iter()
        .map(|(name, (head, rules, version))| {
            (
                name,
                Ref {
                    head,
                    rules,
                    version,
                },
            )
        })
        .collect();
    assert_eq!(refs, model.refs);
    assert_eq!(state.tags, model.tags);
}

/// Every outcome the model must see.
const KINDS: &[&str] = &[
    "make: made",
    "make: sent twice",
    "make: there with another head",
    "make: unknown changeset",
    "make: a clash",
    "move: forward",
    "move: anywhere",
    "move: there already",
    "move: no such ref",
    "move: a lost race",
    "move: unknown changeset",
    "move: not forward",
    "refs: more",
    "tag: made",
    "tag: made with no tagger",
    "tag: made again",
    "tag: unknown changeset",
    "tag: another there",
    "tag: a clash",
    "tags: more",
    "declare: made",
    "declare: again",
    "declare: another hash",
    "map: written",
    "map: nothing new",
    "map: undeclared",
    "map: another changeset",
    "map: unknown changeset",
];

#[test]
fn refs_tags_and_maps_answer_as_the_model() {
    let config = ProptestConfig {
        cases: 96,
        ..ProptestConfig::default()
    };
    let ops = prop::collection::vec(op(), 10..60);
    // Every outcome must come, and a rare one can't be left to chance: the cases that must
    // show each are drawn from a fixed seed, the same on every machine and every run. Then as
    // many cases drawn at random check the model further.
    let fixed = TestRng::deterministic_rng(config.rng_algorithm);
    let fixed = TestRunner::new_with_rng(config.clone(), fixed);
    let (seen, others) = (Seen::default(), Seen::default());
    for (mut runner, seen) in [(fixed, &seen), (TestRunner::new(config), &others)] {
        let result = runner.run(&ops, |ops| {
            run(check(ops, seen));
            Ok(())
        });
        if let Err(error) = result {
            panic!("{error}");
        }
    }
    let seen = seen.lock().unwrap();
    eprintln!("the outcomes: {seen:#?}");
    for kind in KINDS {
        assert!(seen.contains_key(kind), "never: {kind}");
    }
}
