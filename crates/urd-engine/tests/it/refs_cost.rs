//! What refs, tags, declarations and the map cost, counted in the calls of the stores; and
//! what a put of changesets costs next to a creation of the same.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::common;

use std::collections::BTreeMap;

use common::stores::{Counting, CountingMeta, InFlightMeta, Log, MetaLog};
use common::{Clock, build_changes, changeset, default_ws, encoded, path, run};
use urd_engine::{
    Engine, MAX_ENTRIES, Moves, RefName, RefRules, RepoApi, SourceId, SourceName, Tag,
};
use urd_meta::MemMeta;
use urd_store::MemObjects;
use urd_types::Hash;
use urd_types::changeset::{FileChange, FileKind};
use urd_types::id::{ChangesetId, ContentId};

type CountingEngine = Engine<Clock, Counting<MemObjects>, CountingMeta<InFlightMeta<MemMeta>>>;

struct Setup {
    engine: CountingEngine,
    objects: Counting<MemObjects>,
    meta: CountingMeta<InFlightMeta<MemMeta>>,
}

impl Setup {
    async fn new() -> Self {
        let objects = Counting::new(MemObjects::new());
        let meta = CountingMeta::new(InFlightMeta::new(MemMeta::new()));
        let (engine, _) = Engine::init(Clock::new(), objects.clone(), meta.clone())
            .await
            .unwrap();
        Self {
            engine,
            objects,
            meta,
        }
    }

    /// What the stores saw since the last call, and the most reads in flight at once.
    fn take(&self) -> (Log, MetaLog, usize) {
        (
            self.objects.take(),
            self.meta.take(),
            self.meta.inner.take_most(),
        )
    }
}

/// Puts a line of `count` changesets, in batches of a thousand: their ids.
async fn line(engine: &CountingEngine, count: i64) -> Vec<ChangesetId> {
    let mut ids = Vec::new();
    let mut batch = Vec::new();
    for n in 0..count {
        let parents: Vec<_> = ids.last().copied().into_iter().collect();
        let (bytes, id) = encoded(&changeset(&parents, BTreeMap::new(), n));
        batch.push(bytes);
        ids.push(id);
        if batch.len() == 1_000 {
            engine
                .put_changesets(std::mem::take(&mut batch))
                .await
                .unwrap();
        }
    }
    if !batch.is_empty() {
        engine.put_changesets(batch).await.unwrap();
    }
    ids
}

fn name(text: &str) -> RefName {
    RefName::new(text).unwrap()
}

/// The key of the record of the conflicts of changeset `id`.
fn conflicts_key(id: ChangesetId) -> Vec<u8> {
    let mut key = b"conflicted/1/".to_vec();
    key.extend_from_slice(id.hash().as_bytes());
    key
}

#[test]
fn a_ref_is_made_or_moved_in_one_transaction_and_read_in_one_read() {
    run(async {
        let setup = Setup::new().await;
        let engine = &setup.engine;
        let c = line(engine, 10_000).await;
        let main = name("release/main");
        setup.take();
        let made = engine
            .make_ref(&main, c[0], RefRules::default())
            .await
            .unwrap();
        let (objects, meta, _) = setup.take();
        eprintln!(
            "make: {} transactions, {} reads, {} object reads",
            meta.txns,
            meta.gets.len(),
            objects.gets.len()
        );
        assert_eq!(meta.txns, 1);
        // The look that the changeset is known: its index entry; and the record of its
        // conflicts, which no ref takes.
        assert_eq!((meta.gets.len(), meta.scans), (1, 0));
        assert_eq!(objects.gets, Vec::new());
        assert_eq!(objects.records, vec![conflicts_key(c[0])]);

        // Forward, the length of the history away: the graph records the question of
        // ancestry reads, and nothing else.
        engine.is_ancestor(c[0], c[9_999]).await.unwrap();
        let (asked, _, _) = setup.take();
        let moved = engine
            .move_ref(&main, c[9_999], made.version)
            .await
            .unwrap();
        let (objects, meta, _) = setup.take();
        eprintln!(
            "a forward move over 10,000 changesets: {} transactions, {} reads, {} graph \
             records ({} for the question alone)",
            meta.txns,
            meta.gets.len(),
            objects.records_of(b"derived/graph/"),
            asked.records_of(b"derived/graph/")
        );
        assert_eq!(meta.txns, 1);
        // The look that the target is known, the record of its conflicts, and the read of
        // the ref.
        assert_eq!((meta.gets.len(), meta.scans), (2, 0));
        assert_eq!(objects.records.first(), Some(&conflicts_key(c[9_999])));
        assert_eq!(objects.records.get(1..), Some(&asked.records[..]));
        assert!(objects.gets.is_empty() && objects.puts.is_empty());
        assert!(objects.records.len() <= 64, "{}", objects.records.len());

        // A ref that moves anywhere reads no graph record.
        let any = name("deploy");
        let rules = RefRules {
            moves: Moves::Anywhere,
            ..RefRules::default()
        };
        let made = engine.make_ref(&any, c[9_999], rules).await.unwrap();
        setup.take();
        engine.move_ref(&any, c[5], made.version).await.unwrap();
        let (objects, meta, _) = setup.take();
        assert_eq!((meta.txns, meta.gets.len()), (1, 2));
        assert_eq!(objects.records, vec![conflicts_key(c[5])]);

        // A read: one read of the metadata store.
        assert_eq!(engine.reference(&main).await.unwrap(), Some(moved));
        let (objects, meta, _) = setup.take();
        assert_eq!((meta.txns, meta.gets.len(), meta.scans), (0, 1, 0));
        assert!(objects.records.is_empty() && objects.gets.is_empty());
    });
}

#[test]
fn a_tag_and_a_declaration_are_read_in_one_read() {
    run(async {
        let setup = Setup::new().await;
        let engine = &setup.engine;
        let c = line(engine, 2).await;
        let tag = Tag {
            changeset: c[1],
            annotation: None,
        };
        let git = SourceName::new("git").unwrap();
        setup.take();
        engine.make_tag(&name("v1"), tag.clone()).await.unwrap();
        let (_, meta, _) = setup.take();
        assert_eq!((meta.txns, meta.gets.len()), (1, 1));
        engine
            .declare_source(&git, Hash::from_bytes([1; 32]))
            .await
            .unwrap();
        let (_, meta, _) = setup.take();
        assert_eq!((meta.txns, meta.gets.len()), (1, 1));
        // Declared again with the same hash: a read, nothing written.
        engine
            .declare_source(&git, Hash::from_bytes([1; 32]))
            .await
            .unwrap();
        let (_, meta, _) = setup.take();
        assert_eq!((meta.txns, meta.gets.len()), (0, 1));

        assert_eq!(engine.tag(&name("v1")).await.unwrap(), Some(tag));
        let (objects, meta, _) = setup.take();
        assert_eq!((meta.txns, meta.gets.len(), meta.scans), (0, 1, 0));
        assert!(objects.records.is_empty() && objects.gets.is_empty());
        assert!(engine.declaration(&git).await.unwrap().is_some());
        let (objects, meta, _) = setup.take();
        assert_eq!((meta.txns, meta.gets.len(), meta.scans), (0, 1, 0));
        assert!(objects.records.is_empty() && objects.gets.is_empty());
    });
}

#[test]
fn a_page_of_refs_or_tags_is_one_scan_of_the_page() {
    run(async {
        let setup = Setup::new().await;
        let engine = &setup.engine;
        let c = line(engine, 1).await[0];
        for n in 0..300 {
            let n = name(&format!("r/{n:03}"));
            engine.make_ref(&n, c, RefRules::default()).await.unwrap();
            let tag = Tag {
                changeset: c,
                annotation: None,
            };
            engine.make_tag(&n, tag).await.unwrap();
        }
        for (after, limit) in [(None, 10), (Some("r/100"), 25), (Some("r/290"), 50)] {
            let after = after.map(name);
            setup.take();
            let page = engine.refs(after.as_ref(), limit).await.unwrap();
            let (_, meta, _) = setup.take();
            assert_eq!((meta.scans, meta.gets.len(), meta.txns), (1, 0, 0));
            assert!(meta.scanned <= limit + 1, "{meta:?}");
            assert_eq!(page.refs.len().min(limit), page.refs.len());
            let page = engine.tags(after.as_ref(), limit).await.unwrap();
            let (_, meta, _) = setup.take();
            assert_eq!((meta.scans, meta.gets.len(), meta.txns), (1, 0, 0));
            assert!(meta.scanned <= limit + 1, "{meta:?}");
            assert!(page.tags.len() <= limit);
        }
    });
}

#[test]
fn a_thousand_new_entries_are_one_transaction_and_a_thousand_read_one_batch_of_reads() {
    run(async {
        let setup = Setup::new().await;
        let engine = &setup.engine;
        let c = line(engine, 1_000).await;
        let git = SourceName::new("git").unwrap();
        engine
            .declare_source(&git, Hash::from_bytes([1; 32]))
            .await
            .unwrap();
        let entries: Vec<(SourceId, ChangesetId)> = c
            .iter()
            .enumerate()
            .map(|(n, &id)| {
                (
                    SourceId::new((n as u64).to_be_bytes().to_vec()).unwrap(),
                    id,
                )
            })
            .collect();
        assert_eq!(entries.len(), MAX_ENTRIES);
        setup.take();
        engine.map_ids(&git, entries.clone()).await.unwrap();
        let (objects, meta, in_flight) = setup.take();
        eprintln!(
            "1,000 new entries: {} transactions, {} reads, at most {in_flight} at once",
            meta.txns,
            meta.gets.len()
        );
        assert_eq!(meta.txns, 1);
        // The declaration, then the entries at the same time, then the index entries of
        // their changesets at the same time.
        assert_eq!(meta.gets.len(), 1 + 2 * 1_000);
        assert!(in_flight >= 1_000, "{in_flight}");
        assert!(objects.records.is_empty() && objects.gets.is_empty());

        let ids: Vec<SourceId> = entries.iter().map(|(id, _)| id.clone()).collect();
        let found = engine.mapped_ids(&git, &ids).await.unwrap();
        let (objects, meta, in_flight) = setup.take();
        assert_eq!(found, c.iter().copied().map(Some).collect::<Vec<_>>());
        assert_eq!((meta.txns, meta.scans, meta.gets.len()), (0, 0, 1_000));
        assert_eq!(in_flight, 1_000);
        assert_eq!(objects.records, Vec::<Vec<u8>>::new());

        // Written again: read, and nothing written.
        engine.map_ids(&git, entries).await.unwrap();
        let (_, meta, _) = setup.take();
        assert_eq!((meta.txns, meta.gets.len()), (0, 1 + 1_000));
    });
}

/// The contents numbered `n`.
fn content(n: u64) -> Vec<u8> {
    format!("contents {n}\n").into_bytes()
}

fn write(n: u64) -> FileChange {
    let bytes = content(n);
    FileChange::Change {
        content: ContentId::of(&bytes),
        size: bytes.len() as u64,
        kind: FileKind::Regular,
        copy_from: None,
    }
}

#[test]
fn a_put_costs_what_a_creation_costs_less_the_move_of_its_head() {
    run(async {
        let created = Setup::new().await;
        let put = Setup::new().await;
        // A tree of 1,000 files, then batches of changesets of one changed file each.
        let base: BTreeMap<_, _> = (0..1_000)
            .map(|i| (path(&format!("d{:02}/f{i:03}", i % 37)), write(i)))
            .collect();
        let contents: Vec<_> = (0..2_000).map(content).collect();
        let (file_changes, nodes) = build_changes(&[], &base);
        for setup in [&created, &put] {
            for chunk in contents.chunks(1_000) {
                setup.engine.put_contents(chunk.to_vec()).await.unwrap();
            }
            let nodes = nodes.iter().map(|node| node.bytes.clone()).collect();
            setup.engine.put_change_lists(nodes).await.unwrap();
        }
        let mut root = changeset(&[], BTreeMap::new(), 0);
        root.file_changes = file_changes;
        let mut tip = None;
        let mut version = 1;
        let mut batches = vec![vec![root]];
        for b in 0..5 {
            let mut batch = Vec::new();
            for i in 0..20 {
                let n = 1_000 + b * 20 + i;
                let at = path(&format!("d{:02}/f{:03}", n % 37, n % 1_000));
                let parent = batch
                    .last()
                    .map(|made| encoded(made).1)
                    .or(tip)
                    .unwrap_or_else(|| encoded(&batches[0][0]).1);
                batch.push(changeset(
                    &[parent],
                    [(at, write(n))].into(),
                    i64::try_from(n).unwrap(),
                ));
            }
            tip = batch.last().map(|made| encoded(made).1);
            batches.push(batch);
        }
        for batch in batches {
            let bytes: Vec<_> = batch.iter().map(|made| encoded(made).0).collect();
            created.take();
            put.take();
            let head = created
                .engine
                .create_changesets(&default_ws(), bytes.clone(), version)
                .await
                .unwrap();
            version = head.version;
            let ids = put.engine.put_changesets(bytes).await.unwrap();
            assert_eq!(ids.last(), Some(&head.head));
            let (created_objects, created_meta, _) = created.take();
            let (put_objects, put_meta, _) = put.take();
            eprintln!(
                "a batch of {}: created, {} transactions and {} reads of the state; put, {} \
                 and {}",
                ids.len(),
                created_meta.txns,
                created_meta.gets.len(),
                put_meta.txns,
                put_meta.gets.len()
            );
            // The same reads and writes of objects and records.
            assert_eq!(put_objects.gets, created_objects.gets);
            assert_eq!(put_objects.puts, created_objects.puts);
            assert_eq!(put_objects.records, created_objects.records);
            assert_eq!(put_objects.set_records, created_objects.set_records);
            // And of the state, less the read of the workspace and the move of its head.
            assert_eq!(put_meta.txns + 1, created_meta.txns);
            assert_eq!(put_meta.gets.len() + 1, created_meta.gets.len());
            assert_eq!(put_meta.scans, created_meta.scans);
        }
    });
}
