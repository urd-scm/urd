//! What a land costs, counted in the calls of the stores: a stack of five changesets, a
//! stack of one, and a batch of 64 stacks of one, each changeset writing a file of its own,
//! landed onto a ref 100 changesets past the base of their workspaces, then 10,000, each
//! time through an engine opened anew.
//!
//! The first land of an engine walks the graph from the head to the stack's base, through
//! the skips of the graph records: its reads grow with the logarithm of the distance, and
//! nothing else does. The lands after it make the same calls of each kind at both
//! distances: what they read of the graph, the lands before them read or made. A land in a
//! batch makes no more calls than a land alone. Each bound is asserted beside what was
//! measured.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]
#![allow(
    clippy::cast_precision_loss,
    reason = "counts of calls, divided for a person to read"
)]

use crate::common;

use std::fmt;

use common::stores::{Counting, CountingMeta, Log, MetaLog};
use common::{Clock, changeset, default_ws, encoded, path, run, write};
use urd_engine::{
    Engine, LandMember, LandRequest, Landed, RefName, RefRules, RepoApi, WorkspaceName,
};
use urd_meta::MemMeta;
use urd_store::MemObjects;
use urd_types::id::ChangesetId;

type CountingEngine = Engine<Clock, Counting<MemObjects>, CountingMeta<MemMeta>>;

/// The members of the batch.
const BATCH: usize = 64;

/// The changesets of the longer stack.
const LONG: usize = 5;

/// The distances the stacks land from, in changesets the ref made since their base.
const NEAR: usize = 100;
const FAR: usize = 10_000;

/// The calls of each kind the stores saw.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Calls {
    /// Objects read.
    gets: usize,
    /// Objects written.
    puts: usize,
    /// Objects looked for.
    has: usize,
    /// Calls that read one record.
    record_reads: usize,
    /// Calls that read several records together.
    records_reads: usize,
    /// Calls that write one record.
    record_writes: usize,
    /// Calls that write several records together.
    records_writes: usize,
    /// Calls that read one key of the metadata.
    meta_gets: usize,
    /// Calls that read several keys of the metadata together.
    meta_get_manys: usize,
    /// Scans of the metadata.
    scans: usize,
    /// Transactions of the metadata.
    txns: usize,
    /// Graph records read, together or not: what the questions of ancestry read.
    graph_records: usize,
    /// Objects read in the bubbles of the workspaces, found there or not: a round of lands
    /// looks in the bubbles of all its members.
    bubble_gets: usize,
}

impl Calls {
    fn of(log: &Log, meta: &MetaLog) -> Self {
        Self {
            gets: log.gets.len(),
            puts: log.puts.len(),
            has: log.has,
            record_reads: log.record_calls,
            records_reads: log.records_calls,
            record_writes: log.set_record_calls,
            records_writes: log.set_records_calls,
            meta_gets: meta.gets.len() - meta.many_keys,
            meta_get_manys: meta.get_manys,
            scans: meta.scans,
            txns: meta.txns,
            graph_records: log.records_of(b"derived/graph/"),
            bubble_gets: log.bubble_gets,
        }
    }

    /// Each kind, by name, in order; the graph records and the reads in bubbles last, which
    /// are not calls of their own.
    fn kinds(&self) -> [(&'static str, usize); 13] {
        [
            ("object reads", self.gets),
            ("object writes", self.puts),
            ("object looks", self.has),
            ("record reads", self.record_reads),
            ("reads of several records", self.records_reads),
            ("record writes", self.record_writes),
            ("writes of several records", self.records_writes),
            ("metadata reads", self.meta_gets),
            ("metadata reads of several keys", self.meta_get_manys),
            ("metadata scans", self.scans),
            ("metadata transactions", self.txns),
            ("graph records read", self.graph_records),
            ("object reads in bubbles", self.bubble_gets),
        ]
    }

    /// The calls, all kinds together.
    fn total(&self) -> usize {
        self.kinds().iter().take(11).map(|(_, count)| count).sum()
    }
}

impl fmt::Debug for Calls {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} calls:", self.total())?;
        for (name, count) in self.kinds() {
            if count != 0 {
                write!(f, " {name} {count},")?;
            }
        }
        Ok(())
    }
}

struct Setup {
    engine: CountingEngine,
    objects: Counting<MemObjects>,
    meta: CountingMeta<MemMeta>,
    main: RefName,
    /// The base of every workspace: the ref's first head.
    base: ChangesetId,
    /// The changesets the history wrote, to number the next.
    grown: usize,
    /// The changesets the ref made since the base: the history's and those landed.
    distance: usize,
}

impl Setup {
    async fn new() -> Self {
        let objects = Counting::new(MemObjects::new());
        let meta = CountingMeta::new(MemMeta::new());
        let (engine, _) = Engine::init(Clock::new(), objects.clone(), meta.clone())
            .await
            .unwrap();
        let readme = b"read me\n".to_vec();
        engine.put_contents(vec![readme.clone()]).await.unwrap();
        let root = changeset(&[], [(path("README"), write(&readme))].into(), 0);
        let (bytes, base) = encoded(&root);
        let version = engine
            .workspace(&default_ws())
            .await
            .unwrap()
            .unwrap()
            .version;
        engine
            .create_changesets(&default_ws(), vec![bytes], version)
            .await
            .unwrap();
        let main = RefName::new("main").unwrap();
        engine
            .make_ref(&main, base, RefRules::default())
            .await
            .unwrap();
        Self {
            engine,
            objects,
            meta,
            main,
            base,
            grown: 0,
            distance: 0,
        }
    }

    /// What the stores saw since the last call.
    fn take(&self) -> Calls {
        let log = self.objects.take();
        Calls::of(&log, &self.meta.take())
    }

    /// Makes the workspace `name` at the base, with a stack of `len` changesets each writing
    /// a file of its own in the folder `phase`: the request to land it onto the ref.
    async fn stack(&self, phase: &str, name: &str, len: usize) -> LandRequest {
        let engine = &self.engine;
        let workspace = WorkspaceName::new(format!("{phase}-{name}")).unwrap();
        let info = engine
            .make_workspace(&workspace, Some(self.base), None)
            .await
            .unwrap();
        let mut parent = self.base;
        let mut contents = Vec::new();
        let mut changesets = Vec::new();
        for n in 0..len {
            let bytes = format!("{name} {n}\n").into_bytes();
            let file = path(&format!("{phase}/{name}/c{n}"));
            let (encoded, id) =
                encoded(&changeset(&[parent], [(file, write(&bytes))].into(), 1_000));
            contents.push(bytes);
            changesets.push(encoded);
            parent = id;
        }
        engine.put_contents(contents).await.unwrap();
        let created = engine
            .create_changesets(&workspace, changesets, info.version)
            .await
            .unwrap();
        LandRequest {
            workspace,
            expected: created.version,
            onto: self.main.clone(),
            squash: false,
            message: None,
            agent: None,
        }
    }

    /// Moves the ref `count` changesets on, each writing a file of the history.
    async fn grow(&mut self, count: usize) {
        let engine = &self.engine;
        let now = engine.reference(&self.main).await.unwrap().unwrap();
        let mut parent = now.head;
        let mut contents = Vec::new();
        let mut changesets = Vec::new();
        for n in self.grown..self.grown + count {
            let bytes = format!("history {n}\n").into_bytes();
            let file = path(&format!("history/{:02}/f{n:05}", n % 100));
            let millis = i64::try_from(n).unwrap();
            let (encoded, id) = encoded(&changeset(
                &[parent],
                [(file, write(&bytes))].into(),
                millis,
            ));
            contents.push(bytes);
            changesets.push(encoded);
            parent = id;
        }
        self.grown += count;
        self.distance += count;
        for chunk in contents.chunks(1_000) {
            engine.put_contents(chunk.to_vec()).await.unwrap();
        }
        for chunk in changesets.chunks(1_000) {
            engine.put_changesets(chunk.to_vec()).await.unwrap();
        }
        engine
            .move_ref(&self.main, parent, now.version)
            .await
            .unwrap();
    }

    /// Lands `request`, a stack of `len` changesets, alone: what it cost.
    async fn alone(&mut self, request: LandRequest, len: usize) -> Calls {
        self.take();
        let landed = self.engine.land(request).await.unwrap();
        let calls = self.take();
        landed_rebased(&landed, len);
        self.distance += len;
        calls
    }

    /// Lands `requests`, stacks of one, in one batch: what it cost, all together.
    async fn batch(&mut self, requests: Vec<LandRequest>) -> Calls {
        let count = requests.len();
        let members = requests
            .into_iter()
            .map(|request| LandMember::new(self.engine.clone(), request))
            .collect();
        self.take();
        let answers = self.engine.land_batch(&self.main, members).await;
        let calls = self.take();
        for answer in answers {
            let landed = answer.answer().unwrap().unwrap();
            landed_rebased(&landed, 1);
        }
        self.distance += count;
        calls
    }
}

/// Checks that `landed` landed a stack of `len` changesets, each rebased.
fn landed_rebased(landed: &Landed, len: usize) {
    assert_eq!(landed.landed.len(), len, "{landed:?}");
    assert!(
        landed
            .landed
            .iter()
            .all(|(original, made)| original != made),
        "{landed:?}"
    );
}

/// What the lands of each kind cost at one distance.
#[derive(Debug, PartialEq, Eq)]
struct Costs {
    one: Calls,
    long: Calls,
    batch: Calls,
}

/// The lands of one distance: a stack of one changeset, one of [`LONG`], and [`BATCH`] of
/// one, each writing files in a folder of the distance's own, so that the trees the lands
/// read have the same shapes at both distances.
struct Requests {
    one: LandRequest,
    long: LandRequest,
    batch: Vec<LandRequest>,
}

impl Requests {
    async fn new(setup: &Setup, phase: &str) -> Self {
        let mut batch = Vec::with_capacity(BATCH);
        for member in 0..BATCH {
            batch.push(setup.stack(phase, &format!("b{member}"), 1).await);
        }
        Self {
            one: setup.stack(phase, "one", 1).await,
            long: setup.stack(phase, "long", LONG).await,
            batch,
        }
    }

    /// Lands, at the ref as it is, through an engine opened anew (a server just started,
    /// which kept nothing), the longer stack, the stack of one changeset, then the batch:
    /// what each cost. The longer stack is the first land of the engine, which walks the
    /// history from the head; the stack of one lands beside what the longer one landed, as
    /// each member of the batch lands beside what those before it landed.
    async fn land(self, setup: &mut Setup) -> Costs {
        setup.engine = Engine::open(Clock::new(), setup.objects.clone(), setup.meta.clone())
            .await
            .unwrap();
        let long = setup.alone(self.long, LONG).await;
        let one = setup.alone(self.one, 1).await;
        let batch = setup.batch(self.batch).await;
        Costs { one, long, batch }
    }
}

#[test]
fn a_land_makes_the_same_calls_however_far_the_ref_moved_since_its_base() {
    run(async {
        let mut setup = Setup::new().await;
        // Every stack is made at the base first, as the clients of a server make theirs.
        let near = Requests::new(&setup, "near").await;
        let far = Requests::new(&setup, "far").await;
        setup.grow(NEAR).await;
        let near = near.land(&mut setup).await;
        setup.grow(FAR - setup.distance).await;
        assert_eq!(setup.distance, FAR);
        let far = far.land(&mut setup).await;

        for (what, near, far, members) in [
            ("a stack of one changeset", near.one, far.one, 1),
            ("a stack of five changesets", near.long, far.long, 1),
            ("a batch of 64 stacks of one", near.batch, far.batch, BATCH),
        ] {
            eprintln!("{what}, {NEAR} behind: {near:?}");
            eprintln!("{what}, {FAR} behind: {far:?}");
            if members > 1 {
                eprintln!(
                    "  a land of it: {:.1} calls, {:.1} graph records",
                    near.total() as f64 / members as f64,
                    near.graph_records as f64 / members as f64
                );
            }
        }

        // A land in a batch makes no more calls of any kind than a land alone, but for the
        // objects it writes: the trees its file needs, and the folder of 64 lands that the
        // batch makes splits into shards.
        assert!(
            far.batch.total() <= BATCH * far.one.total(),
            "a land in a batch makes more calls than one alone: {} for {BATCH} against {} alone",
            far.batch.total(),
            far.one.total()
        );
        for (far_batch, alone) in far.batch.kinds().iter().zip(far.one.kinds()) {
            if alone.0 == "object writes" {
                continue;
            }
            assert!(
                far_batch.1 <= BATCH * alone.1,
                "a land in a batch makes more {} than one alone: {} for {BATCH} against {} \
                 alone",
                alone.0,
                far_batch.1,
                alone.1
            );
        }
        // None grows with the history once the engine landed something: what a land
        // reads of the graph, the one before it read or made.
        assert_eq!(near.one, far.one, "a stack of one changeset");
        assert_eq!(near.batch, far.batch, "a batch of 64 stacks of one");
        // The first land of an engine walks from the head to the stack's base, through the
        // skips of the graph records: at most three reads for each doubling of the
        // distance, beside its own changesets' two. Nothing else grows.
        for (distance, long) in [(NEAR, &near.long), (FAR, &far.long)] {
            let bound = 2 * LONG + 3 * distance.ilog2() as usize + 3;
            assert!(
                long.graph_records <= bound,
                "the first land of an engine, {distance} behind, read {} graph records, more \
                 than {bound}",
                long.graph_records
            );
        }
        let walked = far.long.graph_records - near.long.graph_records;
        let mut near_long = near.long;
        near_long.graph_records += walked;
        near_long.record_reads += walked;
        assert_eq!(
            near_long, far.long,
            "the first land of an engine, beside the graph records of its walk"
        );
    });
}

/// A changeset on `parent` writing `files`, at `millis`: its bytes, its contents put.
async fn work(
    engine: &CountingEngine,
    parent: ChangesetId,
    files: &[(&str, &[u8])],
    millis: i64,
) -> Vec<u8> {
    engine
        .put_contents(files.iter().map(|(_, bytes)| bytes.to_vec()).collect())
        .await
        .unwrap();
    let made = changeset(
        &[parent],
        files
            .iter()
            .map(|(at, bytes)| (path(at), write(bytes)))
            .collect(),
        millis,
    );
    encoded(&made).0
}

/// Makes the workspace `name` at `base` with a changeset writing `files`: the request to
/// land it onto `main`.
async fn made_at(
    engine: &CountingEngine,
    name: &str,
    base: ChangesetId,
    files: &[(&str, &[u8])],
    millis: i64,
) -> LandRequest {
    let workspace = WorkspaceName::new(name).unwrap();
    let info = engine
        .make_workspace(&workspace, Some(base), None)
        .await
        .unwrap();
    let bytes = work(engine, base, files, millis).await;
    let created = engine
        .create_changesets(&workspace, vec![bytes], info.version)
        .await
        .unwrap();
    LandRequest {
        workspace,
        expected: created.version,
        onto: RefName::new("main").unwrap(),
        squash: false,
        message: None,
        agent: None,
    }
}

/// A land of a workspace whose earlier land was refused for a file its stack and the ref
/// both changed makes the calls a land of a workspace never refused makes: the records of
/// the refusal are read with the records of the land, and go in its transaction. What the
/// server learns from them, it learns once the land is answered, in calls of its own.
#[test]
fn a_land_with_records_of_a_refusal_makes_the_calls_of_a_land_without() {
    run(async {
        let objects = Counting::new(MemObjects::new());
        let meta = CountingMeta::new(MemMeta::new());
        let (engine, _) = Engine::init(Clock::new(), objects.clone(), meta.clone())
            .await
            .unwrap();
        let engine = engine.with_merger(std::sync::Arc::new(urd_engine::NoSyntax));
        let take = || Calls::of(&objects.take(), &meta.take());
        let main = RefName::new("main").unwrap();
        let file = |fifth: &str, last: &str| {
            format!("a\nb\nc\nd\n{fifth}\nf\ng\nh\ni\n{last}\n").into_bytes()
        };
        let (base, ours, theirs) = (file("e", "j"), file("e w", "j"), file("e main", "j"));
        engine.put_contents(vec![base.clone()]).await.unwrap();
        let root = changeset(&[], [(path("f"), write(&base))].into(), 0);
        let (bytes, root_id) = encoded(&root);
        engine.put_changesets(vec![bytes]).await.unwrap();
        engine
            .make_ref(&main, root_id, RefRules::default())
            .await
            .unwrap();
        let w = made_at(&engine, "w", root_id, &[("f", &ours)], 1).await;
        let bytes = work(&engine, root_id, &[("f", &theirs)], 2).await;
        let moved = engine.put_changesets(vec![bytes]).await.unwrap()[0];
        let version = engine.reference(&main).await.unwrap().unwrap().version;
        engine.move_ref(&main, moved, version).await.unwrap();
        // Refused: the conflict is kept for the workspace.
        assert!(engine.land(w.clone()).await.is_err());
        // A land first, which pays the walk of an engine's first land.
        let u = made_at(&engine, "u", moved, &[("u", b"u\n")], 3).await;
        engine.land(u).await.unwrap();

        // The workspace synced and settled lands: counted.
        let head = engine.reference(&main).await.unwrap().unwrap().head;
        let settled = file("e main", "j of w");
        let bytes = work(&engine, head, &[("f", &settled)], 4).await;
        let created = engine
            .create_changesets(&w.workspace, vec![bytes], w.expected)
            .await
            .unwrap();
        take();
        engine
            .land(LandRequest {
                expected: created.version,
                ..w
            })
            .await
            .unwrap();
        let with = take();
        // A workspace never refused lands the same way: counted.
        let head = engine.reference(&main).await.unwrap().unwrap().head;
        let v = made_at(&engine, "v", head, &[("v", b"v\n")], 5).await;
        take();
        engine.land(v).await.unwrap();
        let without = take();
        eprintln!("a land with records of a refusal: {with:?}");
        eprintln!("a land without: {without:?}");
        assert_eq!(with, without, "a land with records, and one without");
        // What the server learns, apart.
        assert_eq!(engine.learn().await.unwrap().kept, 1);
        eprintln!("learning from it: {:?}", take());
    });
}
