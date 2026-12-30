//! Refs, tags, the declarations of sources and their maps, by hand: each rule, and the
//! order of an import checked (contents, then changesets, then the map, then refs).

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use crate::common;

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use common::rules::check_rules;
use common::{Clock, EPOCH_MILLIS, Repo, changeset, encoded, refusal, run};
use urd_derive::{GraphRecord, RootTree, derive};
use urd_engine::state::{RefCause, RefMove, index_key, ref_log_prefix};
use urd_engine::{
    Annotation, Engine, Error, MAX_ENTRIES, MAX_ITEMS, MAX_PAGE, Moves, Ref, RefName, RefRules,
    Refusal, RepoApi, SourceId, SourceName, Tag, Tagger,
};
use urd_meta::{Entry, Key, KeyRange, MemMeta, MetaBackend, MetaError, Outcome, Read, Txn};
use urd_store::ObjectBackend;
use urd_types::Hash;
use urd_types::changeset::{Person, Timestamp};
use urd_types::id::ChangesetId;
use urd_types::object::ObjectType;

fn name(text: &str) -> RefName {
    RefName::new(text).unwrap()
}

fn source(text: &str) -> SourceName {
    SourceName::new(text).unwrap()
}

fn sid(bytes: &[u8]) -> SourceId {
    SourceId::new(bytes.to_vec()).unwrap()
}

fn stranger() -> ChangesetId {
    ChangesetId::from_hash(Hash::from_bytes([0xee; 32]))
}

fn config(byte: u8) -> Hash {
    Hash::from_bytes([byte; 32])
}

const FORWARD: RefRules = RefRules {
    moves: Moves::Forward,
    tested: None,
    approvals: None,
    strict: false,
    squash: false,
};

const ANYWHERE: RefRules = RefRules {
    moves: Moves::Anywhere,
    tested: None,
    approvals: None,
    strict: false,
    squash: false,
};

/// Puts a line of `count` changesets on `parent`, numbered from `from`: their ids.
async fn line(repo: &Repo, parent: Option<ChangesetId>, from: i64, count: i64) -> Vec<ChangesetId> {
    let mut ids = Vec::new();
    let mut batch = Vec::new();
    let mut tip = parent;
    for n in from..from + count {
        let (bytes, id) = encoded(&changeset(
            &tip.into_iter().collect::<Vec<_>>(),
            BTreeMap::new(),
            n,
        ));
        batch.push(bytes);
        ids.push(id);
        tip = Some(id);
    }
    assert_eq!(repo.engine.put_changesets(batch).await.unwrap(), ids);
    ids
}

/// The log of the ref `ref_name`, read by its prefix.
async fn log(repo: &Repo, ref_name: &RefName) -> Vec<(u64, RefMove)> {
    let read = repo
        .meta
        .scan(KeyRange::prefix(&ref_log_prefix(ref_name)), usize::MAX)
        .await
        .unwrap();
    read.value
        .into_iter()
        .map(|(key, entry)| (entry.version, RefMove::decode(&key, &entry.value).unwrap()))
        .collect()
}

fn moved(before: Option<ChangesetId>, after: ChangesetId) -> RefMove {
    RefMove {
        before,
        after,
        millis: EPOCH_MILLIS,
        cause: if before.is_none() {
            RefCause::Made
        } else {
            RefCause::Moved
        },
    }
}

fn ref_moved<T: std::fmt::Debug>(result: Result<T, Error>) -> Option<Ref> {
    match result {
        Err(Error::RefMoved { now }) => now,
        other => panic!("not a lost race: {other:?}"),
    }
}

#[test]
fn a_ref_is_made_at_a_known_changeset_with_its_rules_and_its_log() {
    run(async {
        let repo = Repo::new().await;
        let engine = &repo.engine;
        let c = line(&repo, None, 0, 2).await;
        let main = name("main");
        assert_eq!(engine.reference(&main).await.unwrap(), None);
        let made = engine.make_ref(&main, c[0], FORWARD).await.unwrap();
        assert_eq!((made.head, made.rules.clone()), (c[0], FORWARD));
        assert!(made.version > 1);
        assert_eq!(engine.reference(&main).await.unwrap(), Some(made.clone()));
        assert_eq!(log(&repo, &main).await, [(made.version, moved(None, c[0]))]);
        // Sent twice: the ref as it is.
        assert_eq!(engine.make_ref(&main, c[0], FORWARD).await.unwrap(), made);
        // Made at another head, or with other rules, by someone else first.
        assert_eq!(
            ref_moved(engine.make_ref(&main, c[1], FORWARD).await),
            Some(made.clone())
        );
        assert_eq!(
            ref_moved(engine.make_ref(&main, c[0], ANYWHERE).await),
            Some(made.clone())
        );
        assert_eq!(log(&repo, &main).await.len(), 1);
        let anywhere = engine
            .make_ref(&name("release/1.0"), c[1], ANYWHERE)
            .await
            .unwrap();
        assert_eq!(anywhere.rules, ANYWHERE);
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

#[test]
fn a_ref_moves_forward_under_its_version_and_logs_each_move() {
    run(async {
        let repo = Repo::new().await;
        let engine = &repo.engine;
        let c = line(&repo, None, 0, 3).await;
        let side = line(&repo, Some(c[0]), 10, 1).await[0];
        let main = name("main");
        let made = engine.make_ref(&main, c[0], FORWARD).await.unwrap();
        repo.clock.set(EPOCH_MILLIS + 5);
        let to_2 = engine.move_ref(&main, c[2], made.version).await.unwrap();
        assert_eq!((to_2.head, to_2.rules.clone()), (c[2], FORWARD));
        assert!(to_2.version > made.version);
        assert_eq!(engine.reference(&main).await.unwrap(), Some(to_2.clone()));
        let mut second = moved(Some(c[0]), c[2]);
        second.millis = EPOCH_MILLIS + 5;
        assert_eq!(
            log(&repo, &main).await,
            [(made.version, moved(None, c[0])), (to_2.version, second)]
        );
        // Back, or aside: not forward.
        for to in [c[1], side, c[0]] {
            assert_eq!(
                refusal(engine.move_ref(&main, to, to_2.version).await),
                Refusal::NotForward {
                    name: main.clone(),
                    head: c[2],
                    to
                }
            );
        }
        // Where it is: no move, at the version expected or at an older one (sent twice).
        assert_eq!(
            engine.move_ref(&main, c[2], to_2.version).await.unwrap(),
            to_2
        );
        assert_eq!(
            engine.move_ref(&main, c[2], made.version).await.unwrap(),
            to_2
        );
        // Elsewhere from an older version, or version 0: the lost race.
        assert_eq!(
            ref_moved(engine.move_ref(&main, c[1], made.version).await),
            Some(to_2.clone())
        );
        assert_eq!(
            ref_moved(engine.move_ref(&main, c[1], 0).await),
            Some(to_2.clone())
        );
        // No such ref.
        assert_eq!(
            ref_moved(engine.move_ref(&name("nope"), c[1], 1).await),
            None
        );
        assert_eq!(log(&repo, &main).await.len(), 2);

        // A ref that moves anywhere goes back and aside.
        let any = name("deploy/prod");
        let made = engine.make_ref(&any, c[2], ANYWHERE).await.unwrap();
        let back = engine.move_ref(&any, c[0], made.version).await.unwrap();
        let aside = engine.move_ref(&any, side, back.version).await.unwrap();
        assert_eq!(aside.head, side);
        assert_eq!(log(&repo, &any).await.len(), 3);
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

#[test]
fn the_order_of_an_import_is_checked() {
    run(async {
        let repo = Repo::new().await;
        let engine = &repo.engine;
        let c = line(&repo, None, 0, 1).await;
        let main = name("main");
        // A ref can't be made or moved to a changeset that is not known.
        assert_eq!(
            refusal(engine.make_ref(&main, stranger(), FORWARD).await),
            Refusal::UnknownChangeset(stranger())
        );
        assert_eq!(engine.reference(&main).await.unwrap(), None);
        let made = engine.make_ref(&main, c[0], ANYWHERE).await.unwrap();
        assert_eq!(
            refusal(engine.move_ref(&main, stranger(), made.version).await),
            Refusal::UnknownChangeset(stranger())
        );
        // Nor a tag.
        let tag = Tag {
            changeset: stranger(),
            annotation: None,
        };
        assert_eq!(
            refusal(engine.make_tag(&name("v1"), tag).await),
            Refusal::UnknownChangeset(stranger())
        );
        assert_eq!(engine.tag(&name("v1")).await.unwrap(), None);
        // The entries of a source not declared.
        let git = source("git");
        assert_eq!(
            refusal(engine.map_ids(&git, vec![(sid(b"a"), c[0])]).await),
            Refusal::Undeclared {
                source: git.clone()
            }
        );
        // An entry for a changeset not known, and the batch is not written.
        engine.declare_source(&git, config(1)).await.unwrap();
        let entries = vec![(sid(b"a"), c[0]), (sid(b"b"), stranger())];
        assert_eq!(
            refusal(engine.map_ids(&git, entries).await),
            Refusal::MapUnknown {
                index: 1,
                id: sid(b"b"),
                changeset: stranger()
            }
        );
        assert_eq!(engine.mapped_ids(&git, &[sid(b"a")]).await.unwrap(), [None]);
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

#[test]
fn no_name_is_the_directory_of_another() {
    run(async {
        let repo = Repo::new().await;
        let engine = &repo.engine;
        let c = line(&repo, None, 0, 1).await[0];
        let clash = |n: &str, other: &str| Refusal::RefClash {
            name: name(n),
            other: name(other),
        };
        engine.make_ref(&name("a"), c, FORWARD).await.unwrap();
        assert_eq!(
            refusal(engine.make_ref(&name("a/b"), c, FORWARD).await),
            clash("a/b", "a")
        );
        assert_eq!(
            refusal(engine.make_ref(&name("a/b/c"), c, FORWARD).await),
            clash("a/b/c", "a")
        );
        engine.make_ref(&name("x/y/z"), c, FORWARD).await.unwrap();
        for (n, other) in [("x", "x/y/z"), ("x/y", "x/y/z"), ("x/y/z/w", "x/y/z")] {
            assert_eq!(
                refusal(engine.make_ref(&name(n), c, FORWARD).await),
                clash(n, other)
            );
        }
        // Beside each other, and names that start others without being their directories.
        for n in ["x/q", "x/y/q", "ab", "a-b", "a.b", "x-y"] {
            engine.make_ref(&name(n), c, FORWARD).await.unwrap();
        }
        // Refs and tags are separate sets, each with the same rule.
        let tag = Tag {
            changeset: c,
            annotation: None,
        };
        engine.make_tag(&name("a/b"), tag.clone()).await.unwrap();
        engine.make_tag(&name("x"), tag.clone()).await.unwrap();
        assert_eq!(
            refusal(engine.make_tag(&name("a"), tag.clone()).await),
            Refusal::TagClash {
                name: name("a"),
                other: name("a/b")
            }
        );
        assert_eq!(
            refusal(engine.make_tag(&name("x/y"), tag).await),
            Refusal::TagClash {
                name: name("x/y"),
                other: name("x")
            }
        );
        let state = check_rules(&repo.objects, &repo.meta).await.unwrap();
        assert_eq!(state.refs.len(), 8);
        assert_eq!(state.tags.len(), 2);
    });
}

#[test]
fn the_log_of_a_ref_holds_its_moves_only() {
    run(async {
        let repo = Repo::new().await;
        let engine = &repo.engine;
        let c = line(&repo, None, 0, 3).await;
        // Names that start each other: each log, read by its prefix, is its own.
        let names = ["a", "ab", "a-b", "a.b", "a/c"];
        for n in names {
            let n = name(n);
            if n.as_str() == "a/c" {
                // `a` is a ref: `a/c` can't be one; its prefix still reads nothing of `a`.
                assert_eq!(log(&repo, &n).await, Vec::<(u64, RefMove)>::new());
                continue;
            }
            let made = engine.make_ref(&n, c[0], FORWARD).await.unwrap();
            engine.move_ref(&n, c[1], made.version).await.unwrap();
        }
        for n in ["a", "ab", "a-b", "a.b"] {
            let found = log(&repo, &name(n)).await;
            assert_eq!(found.len(), 2, "{n}: {found:?}");
            assert_eq!(found[1].1, moved(Some(c[0]), c[1]));
        }
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

#[test]
fn refs_and_tags_are_listed_in_pages_by_name() {
    run(async {
        let repo = Repo::new().await;
        let engine = &repo.engine;
        let c = line(&repo, None, 0, 1).await[0];
        let all = ["a", "a-b", "b/c", "main", "release/1"];
        for n in all.iter().rev() {
            engine.make_ref(&name(n), c, FORWARD).await.unwrap();
            let tag = Tag {
                changeset: c,
                annotation: None,
            };
            engine.make_tag(&name(n), tag).await.unwrap();
        }
        let refs = |after: Option<&str>, limit: usize| {
            let after = after.map(name);
            async move {
                let page = engine.refs(after.as_ref(), limit).await.unwrap();
                let names: Vec<String> = page.refs.iter().map(|(n, _)| n.to_string()).collect();
                (names, page.more)
            }
        };
        assert_eq!(refs(None, 2).await, (vec!["a".into(), "a-b".into()], true));
        assert_eq!(
            refs(Some("a-b"), 2).await,
            (vec!["b/c".into(), "main".into()], true)
        );
        // The last page exactly full says nothing follows.
        assert_eq!(
            refs(Some("b/c"), 2).await,
            (vec!["main".into(), "release/1".into()], false)
        );
        assert_eq!(refs(Some("release/1"), 2).await, (Vec::new(), false));
        // After a name that is no ref.
        assert_eq!(
            refs(Some("b"), 10).await,
            (vec!["b/c".into(), "main".into(), "release/1".into()], false)
        );
        let every: Vec<String> = all.iter().map(|n| (*n).to_owned()).collect();
        assert_eq!(refs(None, usize::MAX).await, (every.clone(), false));
        assert_eq!(refusal(engine.refs(None, 0).await), Refusal::ZeroLimit);
        // A ref of the page is the ref read alone.
        let page = engine.refs(Some(&name("a-b")), 1).await.unwrap();
        assert_eq!(
            Some(page.refs[0].1.clone()),
            engine.reference(&name("b/c")).await.unwrap()
        );
        let tags = engine.tags(Some(&name("a")), 3).await.unwrap();
        let names: Vec<String> = tags.tags.iter().map(|(n, _)| n.to_string()).collect();
        assert_eq!(names, ["a-b", "b/c", "main"]);
        assert!(tags.more);
        assert_eq!(tags.tags[0].1.changeset, c);
        assert_eq!(refusal(engine.tags(None, 0).await), Refusal::ZeroLimit);
        assert_eq!(MAX_PAGE, 1000);
    });
}

fn annotated(changeset: ChangesetId, message: &str) -> Tag {
    Tag {
        changeset,
        annotation: Some(Annotation {
            tagger: Some(Tagger {
                person: Person {
                    name: "Ada".into(),
                    email: "ada@example.com".into(),
                },
                time: Timestamp {
                    millis: 1_000,
                    offset_minutes: 120,
                },
            }),
            message: message.into(),
            extra: BTreeMap::from([("import.git.sha1".to_owned(), vec![7; 20])]),
        }),
    }
}

#[test]
fn a_tag_is_made_once() {
    run(async {
        let repo = Repo::new().await;
        let engine = &repo.engine;
        let c = line(&repo, None, 0, 2).await;
        let v1 = name("v1.0");
        let plain = Tag {
            changeset: c[0],
            annotation: None,
        };
        engine.make_tag(&v1, plain.clone()).await.unwrap();
        assert_eq!(engine.tag(&v1).await.unwrap(), Some(plain.clone()));
        // The same again: success. Another value: refused, naming what is there.
        engine.make_tag(&v1, plain.clone()).await.unwrap();
        for other in [
            annotated(c[0], "first"),
            Tag {
                changeset: c[1],
                annotation: None,
            },
        ] {
            assert_eq!(
                refusal(engine.make_tag(&v1, other).await),
                Refusal::TagExists {
                    name: v1.clone(),
                    there: Box::new(plain.clone())
                }
            );
        }
        assert_eq!(engine.tag(&v1).await.unwrap(), Some(plain));
        let v2 = name("v2.0");
        engine
            .make_tag(&v2, annotated(c[1], "second"))
            .await
            .unwrap();
        assert_eq!(
            engine.tag(&v2).await.unwrap(),
            Some(annotated(c[1], "second"))
        );
        assert_eq!(
            refusal(engine.make_tag(&v2, annotated(c[1], "other")).await),
            Refusal::TagExists {
                name: v2.clone(),
                there: Box::new(annotated(c[1], "second"))
            }
        );
        assert_eq!(engine.tag(&name("v3")).await.unwrap(), None);
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

#[test]
fn an_annotated_tag_may_have_no_tagger() {
    run(async {
        let repo = Repo::new().await;
        let engine = &repo.engine;
        let c = line(&repo, None, 0, 1).await[0];
        // As git's oldest tags: an object, a type, a name and a message, no tagger line.
        let mut untagged = annotated(c, "Test-release for wider distribution.\n");
        untagged.annotation.as_mut().unwrap().tagger = None;
        let v0 = name("v0.99");
        engine.make_tag(&v0, untagged.clone()).await.unwrap();
        assert_eq!(engine.tag(&v0).await.unwrap(), Some(untagged.clone()));
        engine.make_tag(&v0, untagged.clone()).await.unwrap();
        // With a tagger it is another tag.
        assert_eq!(
            refusal(
                engine
                    .make_tag(&v0, annotated(c, "Test-release for wider distribution.\n"))
                    .await
            ),
            Refusal::TagExists {
                name: v0.clone(),
                there: Box::new(untagged.clone())
            }
        );
        let page = engine.tags(None, 10).await.unwrap();
        assert_eq!(page.tags, [(v0, untagged)]);
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

#[test]
fn a_tag_larger_than_a_value_of_the_metadata_store_is_refused() {
    run(async {
        let repo = Repo::new().await;
        let engine = &repo.engine;
        let c = line(&repo, None, 0, 1).await[0];
        let max = urd_meta::Limits::default().max_value_len;
        let mut tag = annotated(c, "");
        let extra = &mut tag.annotation.as_mut().unwrap().extra;
        extra.insert("import.git.raw".into(), vec![b'x'; max]);
        let len = urd_engine::state::encode_tag(&tag).len();
        assert_eq!(
            refusal(engine.make_tag(&name("big"), tag.clone()).await),
            Refusal::TagTooLarge { len, max }
        );
        assert_eq!(engine.tag(&name("big")).await.unwrap(), None);
        // Just within it.
        let extra = &mut tag.annotation.as_mut().unwrap().extra;
        extra.insert("import.git.raw".into(), vec![b'x'; max - (len - max)]);
        assert_eq!(urd_engine::state::encode_tag(&tag).len(), max);
        engine.make_tag(&name("big"), tag.clone()).await.unwrap();
        assert_eq!(engine.tag(&name("big")).await.unwrap(), Some(tag));
    });
}

#[test]
fn a_source_is_declared_once_with_the_hash_of_its_configuration() {
    run(async {
        let repo = Repo::new().await;
        let engine = &repo.engine;
        let git = source("git");
        assert_eq!(engine.declaration(&git).await.unwrap(), None);
        engine.declare_source(&git, config(1)).await.unwrap();
        assert_eq!(engine.declaration(&git).await.unwrap(), Some(config(1)));
        engine.declare_source(&git, config(1)).await.unwrap();
        assert_eq!(
            refusal(engine.declare_source(&git, config(2)).await),
            Refusal::SourceDeclared {
                source: git.clone(),
                recorded: config(1)
            }
        );
        assert_eq!(engine.declaration(&git).await.unwrap(), Some(config(1)));
        let svn = source("svn");
        engine.declare_source(&svn, config(2)).await.unwrap();
        assert_eq!(engine.declaration(&svn).await.unwrap(), Some(config(2)));
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

#[test]
fn an_entry_is_set_once() {
    run(async {
        let repo = Repo::new().await;
        let engine = &repo.engine;
        let c = line(&repo, None, 0, 3).await;
        let git = source("git");
        engine.declare_source(&git, config(1)).await.unwrap();
        engine
            .map_ids(&git, vec![(sid(b"a"), c[0]), (sid(b"b"), c[1])])
            .await
            .unwrap();
        let ids = [sid(b"a"), sid(b"b"), sid(b"z"), sid(b"a")];
        assert_eq!(
            engine.mapped_ids(&git, &ids).await.unwrap(),
            [Some(c[0]), Some(c[1]), None, Some(c[0])]
        );
        // Again, the same: success.
        engine
            .map_ids(&git, vec![(sid(b"b"), c[1]), (sid(b"a"), c[0])])
            .await
            .unwrap();
        // Another changeset: refused, and nothing of the batch is written.
        assert_eq!(
            refusal(
                engine
                    .map_ids(&git, vec![(sid(b"c"), c[2]), (sid(b"a"), c[1])])
                    .await
            ),
            Refusal::MapConflict {
                index: 1,
                id: sid(b"a"),
                mapped: c[0],
                given: c[1]
            }
        );
        assert_eq!(engine.mapped_ids(&git, &[sid(b"c")]).await.unwrap(), [None]);
        // Twice in one batch: the same is one entry, another is refused.
        engine
            .map_ids(&git, vec![(sid(b"e"), c[0]), (sid(b"e"), c[0])])
            .await
            .unwrap();
        assert_eq!(
            refusal(
                engine
                    .map_ids(&git, vec![(sid(b"d"), c[0]), (sid(b"d"), c[1])])
                    .await
            ),
            Refusal::MapConflict {
                index: 1,
                id: sid(b"d"),
                mapped: c[0],
                given: c[1]
            }
        );
        // The maps of two sources are apart.
        let svn = source("svn");
        engine.declare_source(&svn, config(2)).await.unwrap();
        engine.map_ids(&svn, vec![(sid(b"a"), c[2])]).await.unwrap();
        assert_eq!(
            engine.mapped_ids(&svn, &[sid(b"a")]).await.unwrap(),
            [Some(c[2])]
        );
        assert_eq!(
            engine.mapped_ids(&git, &[sid(b"a")]).await.unwrap(),
            [Some(c[0])]
        );
        // Nothing to write.
        engine.map_ids(&git, Vec::new()).await.unwrap();
        let state = check_rules(&repo.objects, &repo.meta).await.unwrap();
        assert_eq!(state.map.len(), 4);
    });
}

#[test]
fn a_write_of_the_map_holds_at_most_its_bound_and_a_read_the_bound_of_a_call() {
    run(async {
        let repo = Repo::new().await;
        let engine = &repo.engine;
        let c = line(&repo, None, 0, 1).await[0];
        let git = source("git");
        engine.declare_source(&git, config(1)).await.unwrap();
        let entries = |count: usize| -> Vec<(SourceId, ChangesetId)> {
            (0..count)
                .map(|n| (sid(&(n as u64).to_be_bytes()), c))
                .collect()
        };
        assert_eq!(
            refusal(engine.map_ids(&git, entries(MAX_ENTRIES + 1)).await),
            Refusal::TooManyItems {
                count: MAX_ENTRIES + 1,
                max: MAX_ENTRIES
            }
        );
        // The largest batch is one transaction, within the metadata store's limits.
        engine.map_ids(&git, entries(MAX_ENTRIES)).await.unwrap();
        let ids: Vec<SourceId> = entries(MAX_ITEMS).into_iter().map(|(id, _)| id).collect();
        let found = engine.mapped_ids(&git, &ids).await.unwrap();
        assert_eq!(found.iter().filter(|f| f.is_some()).count(), MAX_ENTRIES);
        let more: Vec<SourceId> = entries(MAX_ITEMS + 1)
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(
            refusal(engine.mapped_ids(&git, &more).await),
            Refusal::TooManyItems {
                count: MAX_ITEMS + 1,
                max: MAX_ITEMS
            }
        );
    });
}

/// A metadata store whose transactions all answer that their first condition failed, and
/// apply nothing; and that counts them. Its reads are of the store below.
#[derive(Clone)]
struct Contrary {
    inner: MemMeta,
    txns: Arc<AtomicUsize>,
}

impl MetaBackend for Contrary {
    fn txn(&self, _: Txn) -> impl Future<Output = Result<Outcome, MetaError>> + Send {
        self.txns.fetch_add(1, Ordering::SeqCst);
        std::future::ready(Ok(Outcome::Conflict { failed: vec![0] }))
    }

    fn get(
        &self,
        key: &[u8],
    ) -> impl Future<Output = Result<Read<Option<Entry>>, MetaError>> + Send {
        self.inner.get(key)
    }

    fn scan(
        &self,
        range: KeyRange,
        limit: usize,
    ) -> impl Future<Output = Result<Read<Vec<(Key, Entry)>>, MetaError>> + Send {
        self.inner.scan(range, limit)
    }
}

#[test]
fn a_store_that_contradicts_itself_or_a_map_always_written_first_is_a_failure_to_retry() {
    run(async {
        let repo = Repo::new().await;
        let c = line(&repo, None, 0, 1).await[0];
        let git = source("git");
        repo.engine.declare_source(&git, config(1)).await.unwrap();
        let txns = Arc::new(AtomicUsize::new(0));
        let contrary = Contrary {
            inner: repo.meta.clone(),
            txns: txns.clone(),
        };
        let engine = Engine::open(Clock::new(), repo.objects.clone(), contrary)
            .await
            .unwrap();
        // A tag or a declaration said there to a condition, and absent to a read.
        let tag = Tag {
            changeset: c,
            annotation: None,
        };
        let found = engine.make_tag(&name("v1"), tag).await.unwrap_err();
        assert!(found.is_retry(), "{found:?}");
        let found = engine
            .declare_source(&source("svn"), config(2))
            .await
            .unwrap_err();
        assert!(found.is_retry(), "{found:?}");
        // A ref said there, and absent: no such ref.
        assert_eq!(
            ref_moved(engine.make_ref(&name("main"), c, FORWARD).await),
            None
        );
        // A write of a map that another write always passes: given up after some rounds.
        txns.store(0, Ordering::SeqCst);
        let found = engine
            .map_ids(&git, vec![(sid(b"a"), c)])
            .await
            .unwrap_err();
        assert!(found.is_retry(), "{found:?}");
        assert_eq!(txns.load(Ordering::SeqCst), 16);
    });
}

#[test]
fn a_changeset_known_without_its_index_entry_gets_it_once_named() {
    run(async {
        let repo = Repo::new().await;
        let engine = &repo.engine;
        // Stored and derived, and not indexed: what a crash between the two leaves.
        let mut ids = Vec::new();
        for n in 0..3 {
            let (bytes, id) = encoded(&changeset(&[], BTreeMap::new(), n));
            repo.objects
                .put(ObjectType::Changeset, id.hash(), bytes)
                .await
                .unwrap();
            derive::<RootTree, _>(&repo.objects, id).await.unwrap();
            derive::<GraphRecord, _>(&repo.objects, id).await.unwrap();
            ids.push(id);
        }
        let indexed = |id: ChangesetId| {
            let meta = repo.meta.clone();
            async move { meta.get(&index_key(id)).await.unwrap().value.is_some() }
        };
        assert!(!indexed(ids[0]).await);
        engine
            .make_ref(&name("main"), ids[0], FORWARD)
            .await
            .unwrap();
        let tag = Tag {
            changeset: ids[1],
            annotation: None,
        };
        engine.make_tag(&name("v1"), tag).await.unwrap();
        let git = source("git");
        engine.declare_source(&git, config(1)).await.unwrap();
        engine
            .map_ids(&git, vec![(sid(b"a"), ids[2])])
            .await
            .unwrap();
        for id in ids {
            assert!(indexed(id).await, "{id}");
        }
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}
