//! What a server learns from its ref's own history. A land refused for conflicts its merge
//! left is remembered for its workspace; once that workspace lands onto that ref with those
//! files settled, what took each conflict's place is learned for the ref, after the land is
//! answered; a later land onto the ref that meets the same conflict, in the same file, is
//! settled by it, at step 5, and its answer and the ref's log say `known`.
//!
//! Nothing is learned from a workspace that never lands, from a land onto another ref, from
//! a place the landed file does not show for certain, nor from a file the land did not
//! change; and nothing learned serves another ref or another repository. The records of a
//! workspace and the resolutions of a ref are bounded, the oldest going first. Learning never
//! holds a land back nor fails one, and a store that fails while it writes leaves no
//! resolution half written.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::expect_used,
    reason = "tests, which panic on a failure"
)]

use crate::common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use common::rules::check_rules;
use common::stores::{FaultyMeta, MetaFault};
use common::{Clock, EPOCH_MILLIS, changes, changeset, encoded, path, refusal, run, write};
use urd_engine::state::{
    RefLogEntry, RefusedFile, decode_known_count, decode_land_conflicts, known_count_key,
    land_conflicts_key,
};
use urd_engine::{
    Conflict, ConflictKind, Engine, Error, KnownLimits, LandMergedFile, LandRefusal, LandRequest,
    Landed, MAX_REFUSED_FILES, NoSyntax, RefName, RefRules, Refusal, RepoApi, WorkspaceName,
};
use urd_env::Env;
use urd_meta::{MemMeta, MetaBackend};
use urd_store::{MemObjects, ObjectBackend};
use urd_text::Step;
use urd_types::id::{ChangesetId, ContentId};
use urd_types::tree::Entry;

/// When the lands of these tests happen.
const LAND_MILLIS: i64 = EPOCH_MILLIS + 86_400_000;

/// The file both sides change.
const FILE: &str = "f";

fn name(text: &str) -> RefName {
    RefName::new(text).unwrap()
}

fn ws(text: &str) -> WorkspaceName {
    WorkspaceName::new(text).unwrap()
}

/// The file the tests merge: twelve lines, `fifth` the fifth and `last` the last, so that
/// three lines that do not change stand on each side of the fifth.
fn lines(fifth: &str, last: &str) -> Vec<u8> {
    format!("a\nb\nc\nd\n{fifth}\nf\ng\nh\ni\nj\nk\n{last}\n").into_bytes()
}

/// The file as the root holds it.
fn base() -> Vec<u8> {
    lines("e", "l")
}

/// The file once the ref changed its fifth line.
fn on_the_ref() -> Vec<u8> {
    lines("e on the ref", "l")
}

/// The file once a stack changed its fifth line.
fn in_the_stack() -> Vec<u8> {
    lines("e in the stack", "l")
}

/// A repository whose refs start at a root of [`FILE`], `g` and other files, its engine
/// merging the files a stack and a ref both changed, without the syntax-tree step.
struct World<E, O, M> {
    engine: Engine<E, O, M>,
    objects: O,
    meta: M,
    root: ChangesetId,
}

type MemWorld = World<Clock, MemObjects, MemMeta>;

impl MemWorld {
    /// In memory, with the refs `refs`.
    async fn new(refs: &[&str]) -> Self {
        Self::with(refs, &[], MemMeta::new(), |engine| engine).await
    }
}

impl<M: MetaBackend + Clone> World<Clock, MemObjects, M> {
    /// In memory over `meta`, with the refs `refs` and the root's files `more` beside the
    /// others, the engine as `made` makes it.
    async fn with(
        refs: &[&str],
        more: &[(&str, Vec<u8>)],
        meta: M,
        made: impl FnOnce(Engine<Clock, MemObjects, M>) -> Engine<Clock, MemObjects, M>,
    ) -> Self {
        let (clock, objects) = (Clock::new(), MemObjects::new());
        let (engine, _) = Engine::init(clock.clone(), objects.clone(), meta.clone())
            .await
            .unwrap();
        let world = World::made(made(engine), objects, meta, refs, more).await;
        clock.set(LAND_MILLIS);
        world
    }
}

impl<E: Env, O: ObjectBackend + Clone, M: MetaBackend + Clone> World<E, O, M> {
    /// Over `engine`, whose repository has no history yet: the root made, and the refs
    /// `refs` at it.
    async fn made(
        engine: Engine<E, O, M>,
        objects: O,
        meta: M,
        refs: &[&str],
        more: &[(&str, Vec<u8>)],
    ) -> Self {
        let engine = engine.with_merger(Arc::new(NoSyntax));
        let mut files = vec![(FILE, base()), ("g", b"g\n".to_vec())];
        files.extend(more.iter().cloned());
        engine
            .put_contents(files.iter().map(|(_, bytes)| bytes.clone()).collect())
            .await
            .unwrap();
        let root = changeset(
            &[],
            changes(files.iter().map(|(at, bytes)| (*at, write(bytes)))),
            EPOCH_MILLIS,
        );
        let (bytes, root) = encoded(&root);
        let default = WorkspaceName::default_workspace();
        let version = engine.workspace(&default).await.unwrap().unwrap().version;
        engine
            .create_changesets(&default, vec![bytes], version)
            .await
            .unwrap();
        for at in refs {
            engine
                .make_ref(&name(at), root, RefRules::default())
                .await
                .unwrap();
        }
        Self {
            engine,
            objects,
            meta,
            root,
        }
    }

    /// A changeset on `parent` writing `files` at `millis`, their contents put: its bytes.
    async fn commit(
        &self,
        parent: ChangesetId,
        files: &[(&str, Vec<u8>)],
        millis: i64,
    ) -> (Vec<u8>, ChangesetId) {
        self.engine
            .put_contents(files.iter().map(|(_, bytes)| bytes.clone()).collect())
            .await
            .unwrap();
        let mut made = changeset(
            &[parent],
            changes(files.iter().map(|(at, bytes)| (*at, write(bytes)))),
            millis,
        );
        made.message = format!("work at {millis}");
        encoded(&made)
    }

    /// Makes the workspace `workspace` at the root, with a changeset writing `files`: its
    /// version.
    async fn stack(&self, workspace: &str, files: &[(&str, Vec<u8>)], millis: i64) -> u64 {
        let info = self
            .engine
            .make_workspace(&ws(workspace), Some(self.root), None)
            .await
            .unwrap();
        let (bytes, _) = self.commit(self.root, files, millis).await;
        self.engine
            .create_changesets(&ws(workspace), vec![bytes], info.version)
            .await
            .unwrap()
            .version
    }

    /// Adds to the workspace `workspace` a changeset on its head writing `files`: its
    /// version.
    async fn extend(&self, workspace: &str, files: &[(&str, Vec<u8>)], millis: i64) -> u64 {
        let now = self
            .engine
            .workspace(&ws(workspace))
            .await
            .unwrap()
            .unwrap();
        let (bytes, _) = self.commit(now.head.unwrap(), files, millis).await;
        self.engine
            .create_changesets(&ws(workspace), vec![bytes], now.version)
            .await
            .unwrap()
            .version
    }

    /// Moves the workspace `workspace` to a changeset on the head of `onto` writing
    /// `files`, as a sync onto the ref and a settling leave it: its version.
    async fn settle(
        &self,
        workspace: &str,
        onto: &str,
        files: &[(&str, Vec<u8>)],
        millis: i64,
    ) -> u64 {
        let head = self
            .engine
            .reference(&name(onto))
            .await
            .unwrap()
            .unwrap()
            .head;
        let version = self
            .engine
            .workspace(&ws(workspace))
            .await
            .unwrap()
            .unwrap()
            .version;
        let (bytes, _) = self.commit(head, files, millis).await;
        self.engine
            .create_changesets(&ws(workspace), vec![bytes], version)
            .await
            .unwrap()
            .version
    }

    /// Moves `onto` by a changeset writing `files`, made elsewhere.
    async fn advance(&self, onto: &str, files: &[(&str, Vec<u8>)], millis: i64) -> ChangesetId {
        let now = self.engine.reference(&name(onto)).await.unwrap().unwrap();
        let (bytes, id) = self.commit(now.head, files, millis).await;
        self.engine.put_changesets(vec![bytes]).await.unwrap();
        self.engine
            .move_ref(&name(onto), id, now.version)
            .await
            .unwrap();
        id
    }

    async fn land(&self, workspace: &str, version: u64, onto: &str) -> Result<Landed, Error> {
        self.engine
            .land(LandRequest {
                workspace: ws(workspace),
                expected: version,
                onto: name(onto),
                squash: false,
                message: None,
                agent: None,
            })
            .await
    }

    /// The bytes of the file at `at` in the tree of `id`.
    async fn file(&self, id: ChangesetId, at: &str) -> Vec<u8> {
        let Some(Entry::File { content, .. }) = self.engine.entry(id, &path(at)).await.unwrap()
        else {
            panic!("no file at {at}");
        };
        self.engine.read_content(content).await.unwrap().unwrap()
    }

    /// The files whose conflicts are kept for the workspace `workspace`, oldest first.
    async fn records(&self, workspace: &str) -> Vec<RefusedFile> {
        let key = land_conflicts_key(&ws(workspace));
        match self.meta.get(&key).await.unwrap().value {
            None => Vec::new(),
            Some(entry) => decode_land_conflicts(&key, &entry.value).unwrap(),
        }
    }

    /// The paths of [`records`](Self::records), with their refs.
    async fn recorded(&self, workspace: &str) -> Vec<(String, String)> {
        self.records(workspace)
            .await
            .into_iter()
            .map(|file| (file.path.to_string(), file.onto.to_string()))
            .collect()
    }

    /// How many resolutions `onto` keeps.
    async fn known(&self, onto: &str) -> u64 {
        let key = known_count_key(&name(onto));
        match self.meta.get(&key).await.unwrap().value {
            None => 0,
            Some(entry) => decode_known_count(&key, &entry.value).unwrap().count,
        }
    }

    /// The ref's change of the fifth line of [`FILE`] onto `onto`, the land of `workspace`
    /// (a stack made at the root writing [`in_the_stack`]) refused for it, then the
    /// workspace synced onto `onto` with the file as `settled`, and landed: the land.
    async fn refused_then_settled(
        &self,
        workspace: &str,
        version: u64,
        onto: &str,
        settled: Vec<u8>,
    ) -> Landed {
        let refused = same(conflicts(self.land(workspace, version, onto).await));
        assert_eq!(refused, [conflict(FILE)]);
        let version = self.settle(workspace, onto, &[(FILE, settled)], 300).await;
        let landed = self.land(workspace, version, onto).await.unwrap();
        assert!(landed.merged.is_empty(), "{landed:?}");
        landed
    }
}

/// The refusal of a land, which must be one of a land.
fn land_refusal(result: Result<Landed, Error>) -> LandRefusal {
    match refusal(result) {
        Refusal::Land(why) => common::without_context(*why),
        other => panic!("not a refusal of a land: {other:?}"),
    }
}

/// The conflicts of a refused land.
fn conflicts(result: Result<Landed, Error>) -> Vec<Conflict> {
    match land_refusal(result) {
        LandRefusal::Conflicts(conflicts) => conflicts,
        other => panic!("not conflicts: {other:?}"),
    }
}

/// The conflict the merge leaves in the file at `at`, after every step a server takes.
fn conflict(at: &str) -> Conflict {
    Conflict {
        path: path(at),
        kind: ConflictKind::BothChanged,
        landed: conflict_landed(),
        tried: vec![Step::Realign, Step::Known],
        context: None,
    }
}

/// The changesets a conflict names: left out of the comparisons ([`same`]).
fn conflict_landed() -> Vec<ChangesetId> {
    Vec::new()
}

/// The conflicts, without the changesets each names.
fn same(conflicts: Vec<Conflict>) -> Vec<Conflict> {
    conflicts
        .into_iter()
        .map(|conflict| Conflict {
            landed: conflict_landed(),
            ..conflict
        })
        .collect()
}

fn merged(at: &str, step: Option<Step>) -> LandMergedFile {
    LandMergedFile {
        path: path(at),
        step,
    }
}

/// The last entry of the log of `onto`, which must be a land.
async fn last_land<O: ObjectBackend, M: MetaBackend>(
    objects: &O,
    meta: &M,
    onto: &str,
) -> urd_engine::state::RefLand {
    let state = check_rules(objects, meta).await.unwrap();
    let (_, last) = state.ref_logs[onto].last().unwrap();
    let RefLogEntry::Land(land) = last else {
        panic!("not a land: {last:?}");
    };
    land.clone()
}

#[test]
fn a_conflict_settled_and_landed_once_is_settled_by_step_five_for_another_workspace() {
    run(async {
        let world = MemWorld::new(&["main"]).await;
        let a = world.stack("a", &[(FILE, in_the_stack())], 10).await;
        let b = world
            .stack(
                "b",
                &[(FILE, in_the_stack()), ("g", b"g of b\n".to_vec())],
                11,
            )
            .await;
        world.advance("main", &[(FILE, on_the_ref())], 20).await;

        // Refused: the conflict is remembered for the workspace, with the ref.
        let refused = same(conflicts(world.land("a", a, "main").await));
        assert_eq!(refused, [conflict(FILE)]);
        let records = world.records("a").await;
        assert_eq!(
            world.recorded("a").await,
            [(FILE.to_owned(), "main".to_owned())]
        );
        assert_eq!(records[0].base, Some(ContentId::of(&base())));
        assert_eq!(records[0].ours, ContentId::of(&in_the_stack()));
        assert_eq!(records[0].theirs, ContentId::of(&on_the_ref()));

        // Synced, settled (the ref's line kept, the last line changed), landed: the
        // records go with the land, and the server learns after it answered.
        let settled = lines("e on the ref", "l of a");
        let version = world
            .settle("a", "main", &[(FILE, settled.clone())], 30)
            .await;
        world.land("a", version, "main").await.unwrap();
        assert_eq!(world.recorded("a").await, []);
        assert_eq!(
            world.known("main").await,
            0,
            "learned before the land was answered"
        );
        let learnt = world.engine.learn().await.unwrap();
        assert_eq!((learnt.lands, learnt.kept, learnt.left), (1, 1, 0));
        assert_eq!(world.known("main").await, 1);

        // The second workspace meets the same conflict: settled as it was.
        let landed = world.land("b", b, "main").await.unwrap();
        assert_eq!(landed.merged, [merged(FILE, Some(Step::Known))]);
        let tip = landed.tip().unwrap();
        assert_eq!(world.file(tip, FILE).await, settled);
        assert_eq!(world.file(tip, "g").await, b"g of b\n");
        let land = last_land(&world.objects, &world.meta, "main").await;
        assert_eq!(land.lands[0].merged, landed.merged);
    });
}

#[test]
fn a_resolution_learned_lands_the_lines_that_took_the_conflicts_place() {
    run(async {
        let world = MemWorld::new(&["main"]).await;
        let a = world.stack("a", &[(FILE, in_the_stack())], 10).await;
        let b = world.stack("b", &[(FILE, in_the_stack())], 11).await;
        world.advance("main", &[(FILE, on_the_ref())], 20).await;
        let settled = lines("e in the stack, and on the ref", "l");
        world
            .refused_then_settled("a", a, "main", settled.clone())
            .await;
        assert_eq!(world.engine.learn().await.unwrap().kept, 1);
        // The ref goes back to its own line, as a revert of the land would leave it: the
        // second workspace meets the conflict again.
        world.advance("main", &[(FILE, on_the_ref())], 40).await;
        let landed = world.land("b", b, "main").await.unwrap();
        assert_eq!(landed.merged, [merged(FILE, Some(Step::Known))]);
        assert_eq!(world.file(landed.tip().unwrap(), FILE).await, settled);
    });
}

/// A clash settled two ways by two lands of the ref's history, as the simulation of landing
/// met it: a line bumped on one side, pinned on the other. A land is settled by the last
/// resolution the server learned before it merged, its sides as they come or swapped, even
/// once a land before it taught the clash settled the other way and waits to be learned
/// from; a resolution learned later replaces that one for the lands after, and changes
/// nothing of what landed.
#[test]
fn a_clash_settled_two_ways_settles_each_land_by_the_last_resolution_learned_before_it() {
    run(async {
        let world = MemWorld::new(&["main"]).await;
        let bumped = |last: &str| lines("e bumped", last);
        let pinned = |last: &str| lines("e pinned", last);
        // a and c bump the line from the root, b and d pin it; the ref pins it.
        let a = world.stack("a", &[(FILE, bumped("l"))], 10).await;
        let c = world.stack("c", &[(FILE, bumped("l"))], 11).await;
        let b = world.stack("b", &[(FILE, pinned("l"))], 12).await;
        let d = world
            .stack("d", &[(FILE, pinned("l")), ("g", b"g of d\n".to_vec())], 13)
            .await;
        world.advance("main", &[(FILE, pinned("l"))], 20).await;
        for (workspace, version) in [("a", a), ("c", c)] {
            let refused = same(conflicts(world.land(workspace, version, "main").await));
            assert_eq!(refused, [conflict(FILE)]);
        }
        // a keeps the ref's pin: the server learns it.
        let version = world
            .settle("a", "main", &[(FILE, pinned("l of a"))], 30)
            .await;
        world.land("a", version, "main").await.unwrap();
        assert_eq!(world.engine.learn().await.unwrap().kept, 1);

        // The ref bumps the pinned line; c syncs onto it and keeps the ref's bump. Its land
        // teaches the same clash settled the other way, not learned yet.
        world.advance("main", &[(FILE, bumped("l of a"))], 40).await;
        let version = world
            .settle("c", "main", &[(FILE, bumped("l of c"))], 41)
            .await;
        world.land("c", version, "main").await.unwrap();

        // b pins the line the ref bumped: the clash, its sides swapped, settled by the pin.
        let landed = world.land("b", b, "main").await.unwrap();
        assert_eq!(landed.merged, [merged(FILE, Some(Step::Known))]);
        let pinned_tip = landed.tip().unwrap();
        assert_eq!(world.file(pinned_tip, FILE).await, pinned("l of c"));

        // Learned from c: the bump replaces the pin.
        assert_eq!(world.engine.learn().await.unwrap().kept, 1);
        assert_eq!(world.known("main").await, 1);

        // The ref bumps the line again: d, which pins it, is settled by the bump, and b's
        // land is as it landed.
        world.advance("main", &[(FILE, bumped("l of c"))], 50).await;
        let landed = world.land("d", d, "main").await.unwrap();
        assert_eq!(landed.merged, [merged(FILE, Some(Step::Known))]);
        let tip = landed.tip().unwrap();
        assert_eq!(world.file(tip, FILE).await, bumped("l of c"));
        assert_eq!(world.file(tip, "g").await, b"g of d\n");
        assert_eq!(world.file(pinned_tip, FILE).await, pinned("l of c"));
        check_rules(&world.objects, &world.meta).await.unwrap();
    });
}

impl MemWorld {
    /// Makes the workspace `workspace` at the root: the same world, through an engine that
    /// acts in it, which writes what it puts in its bubble.
    async fn in_workspace(&self, workspace: &str) -> MemWorld {
        let made = self
            .engine
            .make_workspace(&ws(workspace), Some(self.root), None)
            .await
            .unwrap();
        assert!(made.bubble.is_some(), "a workspace made now has a bubble");
        World {
            engine: self.engine.in_workspace(&ws(workspace)),
            objects: self.objects.clone(),
            meta: self.meta.clone(),
            root: self.root,
        }
    }
}

#[test]
fn a_resolution_is_learned_from_the_bubble_of_the_workspace_that_landed() {
    run(async {
        let world = MemWorld::new(&["main"]).await;
        let (a_in, b_in) = (world.in_workspace("a").await, world.in_workspace("b").await);
        let a = a_in.extend("a", &[(FILE, in_the_stack())], 10).await;
        let b = b_in.extend("b", &[(FILE, in_the_stack())], 11).await;
        world.advance("main", &[(FILE, on_the_ref())], 20).await;
        let settled = lines("e in the stack, and on the ref", "l");
        a_in.refused_then_settled("a", a, "main", settled.clone())
            .await;
        // The stack's file as it was refused never landed: only the bubbles hold it.
        let refused = ContentId::of(&in_the_stack());
        assert!(!world.objects.has(refused.hash()).await.unwrap());
        // The server learns from it all the same, as the workspace's.
        assert_eq!(world.engine.learn().await.unwrap().kept, 1);
        world.advance("main", &[(FILE, on_the_ref())], 40).await;
        let landed = b_in.land("b", b, "main").await.unwrap();
        assert_eq!(landed.merged, [merged(FILE, Some(Step::Known))]);
        assert_eq!(world.file(landed.tip().unwrap(), FILE).await, settled);
    });
}

#[test]
fn a_workspace_that_never_lands_teaches_nothing_and_its_records_go_with_it() {
    run(async {
        let world = MemWorld::new(&["main"]).await;
        let a = world.stack("a", &[(FILE, in_the_stack())], 10).await;
        let b = world.stack("b", &[(FILE, in_the_stack())], 11).await;
        world.advance("main", &[(FILE, on_the_ref())], 20).await;
        conflicts(world.land("a", a, "main").await);
        assert_eq!(world.recorded("a").await.len(), 1);
        let learnt = world.engine.learn().await.unwrap();
        assert_eq!((learnt.lands, learnt.kept), (0, 0));
        assert_eq!(
            same(conflicts(world.land("b", b, "main").await)),
            [conflict(FILE)]
        );
        // Deleted, the workspace takes its records.
        let version = world
            .engine
            .workspace(&ws("a"))
            .await
            .unwrap()
            .unwrap()
            .version;
        world
            .engine
            .delete_workspace(&ws("a"), version)
            .await
            .unwrap();
        assert_eq!(world.recorded("a").await, []);
        check_rules(&world.objects, &world.meta).await.unwrap();
    });
}

#[test]
fn a_land_onto_another_ref_teaches_nothing() {
    run(async {
        let world = MemWorld::new(&["main", "other"]).await;
        let a = world.stack("a", &[(FILE, in_the_stack())], 10).await;
        let b = world.stack("b", &[(FILE, in_the_stack())], 11).await;
        let c = world.stack("c", &[(FILE, in_the_stack())], 12).await;
        world.advance("main", &[(FILE, on_the_ref())], 20).await;
        world.advance("other", &[(FILE, on_the_ref())], 21).await;
        conflicts(world.land("a", a, "main").await);
        // Settled onto the other ref, and landed there.
        let settled = lines("e on the ref", "l of a");
        let version = world.settle("a", "other", &[(FILE, settled)], 30).await;
        world.land("a", version, "other").await.unwrap();
        assert_eq!(world.recorded("a").await, [], "a land takes every record");
        let learnt = world.engine.learn().await.unwrap();
        assert_eq!(learnt.kept, 0);
        assert_eq!(
            (world.known("main").await, world.known("other").await),
            (0, 0)
        );
        assert_eq!(
            same(conflicts(world.land("b", b, "main").await)),
            [conflict(FILE)]
        );
        assert_eq!(
            same(conflicts(world.land("c", c, "other").await)),
            [conflict(FILE)]
        );
    });
}

#[test]
fn a_place_the_landed_file_does_not_show_for_certain_teaches_nothing() {
    run(async {
        let world = MemWorld::new(&["main"]).await;
        let a = world.stack("a", &[(FILE, in_the_stack())], 10).await;
        let b = world.stack("b", &[(FILE, in_the_stack())], 11).await;
        world.advance("main", &[(FILE, on_the_ref())], 20).await;
        // The line just before the conflict changed too: where it stood is not certain.
        let settled = b"a\nb\nc\nd of a\ne on the ref\nf\ng\nh\ni\nj\nk\nl\n".to_vec();
        world.refused_then_settled("a", a, "main", settled).await;
        let learnt = world.engine.learn().await.unwrap();
        assert_eq!((learnt.lands, learnt.kept), (1, 0));
        assert_eq!(world.known("main").await, 0);
        conflicts(world.land("b", b, "main").await);
    });
}

#[test]
fn a_file_the_settled_land_did_not_change_teaches_nothing() {
    run(async {
        let world = MemWorld::new(&["main"]).await;
        let a = world.stack("a", &[(FILE, in_the_stack())], 10).await;
        let b = world.stack("b", &[(FILE, in_the_stack())], 11).await;
        world.advance("main", &[(FILE, on_the_ref())], 20).await;
        conflicts(world.land("a", a, "main").await);
        // Synced, the workspace drops its change of the file and lands another.
        let version = world
            .settle("a", "main", &[("g", b"g of a\n".to_vec())], 30)
            .await;
        world.land("a", version, "main").await.unwrap();
        assert_eq!(world.recorded("a").await, []);
        let learnt = world.engine.learn().await.unwrap();
        assert_eq!((learnt.lands, learnt.kept), (0, 0));
        conflicts(world.land("b", b, "main").await);
    });
}

#[test]
fn a_resolution_serves_neither_another_ref_nor_another_repository() {
    run(async {
        let world = MemWorld::new(&["main", "release"]).await;
        let elsewhere = MemWorld::new(&["main"]).await;
        for world in [&world, &elsewhere] {
            world.advance("main", &[(FILE, on_the_ref())], 20).await;
        }
        world.advance("release", &[(FILE, on_the_ref())], 21).await;
        let a = world.stack("a", &[(FILE, in_the_stack())], 10).await;
        let b = world.stack("b", &[(FILE, in_the_stack())], 11).await;
        let c = world.stack("c", &[(FILE, in_the_stack())], 12).await;
        let d = elsewhere.stack("d", &[(FILE, in_the_stack())], 13).await;
        world
            .refused_then_settled("a", a, "main", lines("e on the ref", "l of a"))
            .await;
        assert_eq!(world.engine.learn().await.unwrap().kept, 1);
        assert_eq!(elsewhere.engine.learn().await.unwrap().kept, 0);
        // The same conflict, on the other ref of the repository: refused.
        assert_eq!(
            same(conflicts(world.land("b", b, "release").await)),
            [conflict(FILE)]
        );
        // In another repository: refused.
        assert_eq!(
            same(conflicts(elsewhere.land("d", d, "main").await)),
            [conflict(FILE)]
        );
        // On the ref that learned it: settled.
        let landed = world.land("c", c, "main").await.unwrap();
        assert_eq!(landed.merged, [merged(FILE, Some(Step::Known))]);
    });
}

#[test]
fn a_newer_refusal_replaces_a_files_record_and_the_one_past_the_bound_evicts_the_oldest() {
    run(async {
        let many: Vec<String> = (0..MAX_REFUSED_FILES)
            .map(|n| format!("many/{n:03}"))
            .collect();
        let files = |side: &str| -> Vec<(&str, Vec<u8>)> {
            many.iter()
                .map(|at| (at.as_str(), format!("{side} {at}\n").into_bytes()))
                .collect()
        };
        let mut roots = files("base");
        roots.push(("z", b"z\n".to_vec()));
        let world = World::with(&["main"], &roots, MemMeta::new(), |engine| engine).await;

        // Refused for the file alone, twice, the ref moving between: one record, the
        // newer.
        let a = world.stack("a", &[(FILE, in_the_stack())], 10).await;
        world.advance("main", &[(FILE, on_the_ref())], 20).await;
        conflicts(world.land("a", a, "main").await);
        let again = lines("e on the ref again", "l");
        world.advance("main", &[(FILE, again.clone())], 21).await;
        conflicts(world.land("a", a, "main").await);
        let records = world.records("a").await;
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].theirs, ContentId::of(&again));

        // Synced and settled, then refused for every file of `many`: as many records as
        // the bound, the newest refusal's, the file's, oldest, gone.
        world
            .settle(
                "a",
                "main",
                &[(FILE, lines("e on the ref again", "l of a"))],
                30,
            )
            .await;
        let version = world.extend("a", &files("stack"), 31).await;
        world.advance("main", &files("ref"), 40).await;
        let refused = conflicts(world.land("a", version, "main").await);
        assert_eq!(refused.len(), MAX_REFUSED_FILES);
        let recorded = world.recorded("a").await;
        assert_eq!(recorded.len(), MAX_REFUSED_FILES);
        assert_eq!(recorded[0].0, "many/000");

        // Settled, then refused for one more file: the oldest record goes.
        world.settle("a", "main", &files("settled"), 50).await;
        let version = world
            .extend("a", &[("z", b"z in the stack\n".to_vec())], 51)
            .await;
        world
            .advance("main", &[("z", b"z on the ref\n".to_vec())], 60)
            .await;
        let refused = same(conflicts(world.land("a", version, "main").await));
        assert_eq!(refused, [conflict("z")]);
        let recorded: Vec<String> = world
            .recorded("a")
            .await
            .into_iter()
            .map(|(at, _)| at)
            .collect();
        let mut expected: Vec<String> = many.iter().skip(1).cloned().collect();
        expected.push("z".to_owned());
        assert_eq!(recorded, expected);
        check_rules(&world.objects, &world.meta).await.unwrap();
    });
}

#[test]
fn past_the_bound_of_a_ref_its_oldest_resolution_goes() {
    run(async {
        let three = ["f1", "f2", "f3"];
        let roots: Vec<(&str, Vec<u8>)> = three.iter().map(|at| (*at, base())).collect();
        let world = World::with(&["main"], &roots, MemMeta::new(), |engine| {
            engine.with_known_limits(KnownLimits {
                resolutions: 2,
                ..KnownLimits::default()
            })
        })
        .await;
        let mut teachers = Vec::new();
        for (n, at) in three.iter().enumerate() {
            let millis = 10 + i64::try_from(n).unwrap();
            let teacher = format!("a{n}");
            teachers.push((
                teacher.clone(),
                world
                    .stack(&teacher, &[(*at, in_the_stack())], millis)
                    .await,
            ));
        }
        let first = world.stack("b1", &[("f1", in_the_stack())], 20).await;
        let last = world.stack("b3", &[("f3", in_the_stack())], 21).await;
        world
            .advance("main", &three.map(|at| (at, on_the_ref())), 30)
            .await;
        // Each file taught in its turn, the first first.
        for (n, ((teacher, version), at)) in teachers.into_iter().zip(three).enumerate() {
            conflicts(world.land(&teacher, version, "main").await);
            let settled = lines("e on the ref", &format!("l of {teacher}"));
            let version = world.settle(&teacher, "main", &[(at, settled)], 40).await;
            world.land(&teacher, version, "main").await.unwrap();
            assert_eq!(world.engine.learn().await.unwrap().kept, 1);
            assert_eq!(
                world.known("main").await,
                u64::try_from(n.min(1) + 1).unwrap()
            );
        }
        check_rules(&world.objects, &world.meta).await.unwrap();
        assert_eq!(
            same(conflicts(world.land("b1", first, "main").await)),
            [conflict("f1")]
        );
        let landed = world.land("b3", last, "main").await.unwrap();
        assert_eq!(landed.merged, [merged("f3", Some(Step::Known))]);
    });
}

#[test]
fn learning_waits_for_its_task_and_holds_no_land_back() {
    run(async {
        let wakes = Arc::new(AtomicUsize::new(0));
        let woken = wakes.clone();
        let world = World::with(&["main"], &[], MemMeta::new(), move |engine| {
            engine.on_learn(move || {
                woken.fetch_add(1, Ordering::SeqCst);
            })
        })
        .await;
        let a = world.stack("a", &[(FILE, in_the_stack())], 10).await;
        let b = world.stack("b", &[(FILE, in_the_stack())], 11).await;
        world.advance("main", &[(FILE, on_the_ref())], 20).await;
        world
            .refused_then_settled("a", a, "main", lines("e on the ref", "l of a"))
            .await;
        // The land was answered, and the task that learns told: nothing learned yet, and
        // a land meanwhile is answered as before.
        assert_eq!(wakes.load(Ordering::SeqCst), 1);
        assert_eq!(world.known("main").await, 0);
        let version = world.stack("c", &[("g", b"g of c\n".to_vec())], 12).await;
        world.land("c", version, "main").await.unwrap();
        assert_eq!(
            wakes.load(Ordering::SeqCst),
            1,
            "a land without records tells nothing"
        );
        conflicts(world.land("b", b, "main").await);
        // Once it runs, the next land meets the resolution.
        assert_eq!(world.engine.learn().await.unwrap().kept, 1);
        let d = world.stack("d", &[(FILE, in_the_stack())], 13).await;
        let landed = world.land("d", d, "main").await.unwrap();
        assert_eq!(landed.merged, [merged(FILE, Some(Step::Known))]);
    });
}

#[test]
fn a_store_that_fails_while_the_server_learns_fails_no_land_and_leaves_no_resolution_half_written()
{
    run(async {
        let mut failed = 0;
        for fault in [MetaFault::Before, MetaFault::After] {
            for n in 0.. {
                let meta = FaultyMeta::new(MemMeta::new());
                let world = World::with(&["main"], &[], meta.clone(), |engine| engine).await;
                let a = world.stack("a", &[(FILE, in_the_stack())], 10).await;
                let b = world.stack("b", &[(FILE, in_the_stack())], 11).await;
                world.advance("main", &[(FILE, on_the_ref())], 20).await;
                world
                    .refused_then_settled("a", a, "main", lines("e on the ref", "l of a"))
                    .await;
                let before = meta.calls();
                meta.fail_nth(n, fault);
                let learnt = world.engine.learn().await;
                let calls = meta.calls() - before;
                meta.heal();
                // The rules of the state hold: no resolution without its place in the
                // order, nor a count that does not match.
                check_rules(&world.objects, &meta.inner).await.unwrap();
                let known = world.known("main").await;
                assert!(known <= 1, "{known} resolutions");
                match learnt {
                    Ok(learnt) => assert_eq!(learnt.kept, 1),
                    Err(Error::Failed(_)) => failed += 1,
                    Err(other) => panic!("failed with {other:?}"),
                }
                // Lands go on, settled by the resolution if it was kept whole.
                let landed = world.land("b", b, "main").await;
                if known == 1 {
                    assert_eq!(landed.unwrap().merged, [merged(FILE, Some(Step::Known))]);
                } else {
                    conflicts(landed);
                }
                if n >= calls {
                    break;
                }
            }
        }
        assert!(failed > 0, "no call of the learning failed");
    });
}
