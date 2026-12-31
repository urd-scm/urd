//! Landing a stack that changed a file the ref changed too: merged on the server, by the
//! steps of the ladder that run no command, with the rules of the ref's attributes file;
//! the answer and the ref's log name each file merged and the step that settled it; what
//! does not settle is refused, with the steps tried; a land whose files the ref changes
//! again while it merges merges again, at most three times. The merge on the server gives
//! what a working copy's merge gives, on the corpus of the syntax-tree merge and on cases
//! made at random.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::expect_used,
    reason = "tests, which panic on a failure"
)]
#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "a test reads the corpus of the syntax-tree merge from the disk"
)]

use crate::common;

use std::fmt::Write as _;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use common::rules::check_rules;
use common::{
    Clock, EPOCH_MILLIS, MemEngine, Repo, changes, changeset, encoded, path, refusal, run,
};
use proptest::prelude::*;
use urd_engine::state::{LandEntry, RefLand, RefLogEntry, StateProblem};
use urd_engine::{
    Conflict, ConflictKind, Error, LandLimits, LandMergedFile, LandMerger, LandRefusal,
    LandRequest, Landed, MERGE_ATTEMPTS, RefName, RefRules, Refusal, RepoApi, SyntaxFuture,
    WorkspaceName,
};
use urd_env::Env;
use urd_text::{Ladder, Step, SyntaxMerge};
use urd_types::changeset::{Changeset, FileChange, FileKind};
use urd_types::id::{ChangeId, ChangesetId, ContentId};
use urd_types::tree::Entry;

fn main_ref() -> RefName {
    RefName::new("main").unwrap()
}

fn ws(name: &str) -> WorkspaceName {
    WorkspaceName::new(name).unwrap()
}

/// When the lands of these tests happen.
const LAND_MILLIS: i64 = EPOCH_MILLIS + 86_400_000;

/// The change that writes `bytes` as a file of `kind`.
fn file(bytes: &[u8], kind: FileKind) -> FileChange {
    FileChange::Change {
        content: ContentId::of(bytes),
        size: bytes.len() as u64,
        kind,
        copy_from: None,
    }
}

/// The change that writes `bytes` as a regular file.
fn text(bytes: &[u8]) -> FileChange {
    file(bytes, FileKind::Regular)
}

/// Puts `contents` in the repository of `engine`.
async fn put(engine: &MemEngine, contents: &[&[u8]]) {
    engine
        .put_contents(contents.iter().map(|bytes| bytes.to_vec()).collect())
        .await
        .unwrap();
}

/// A repository whose `main` is at a first changeset of `files`, regular files.
async fn repository(files: &[(&str, &[u8])]) -> (Repo, ChangesetId) {
    let repo = Repo::new().await;
    put(
        &repo.engine,
        &files.iter().map(|(_, bytes)| *bytes).collect::<Vec<_>>(),
    )
    .await;
    let root = changeset(
        &[],
        changes(files.iter().map(|(name, bytes)| (*name, text(bytes)))),
        EPOCH_MILLIS,
    );
    let (bytes, root_id) = encoded(&root);
    let default = WorkspaceName::default_workspace();
    let version = repo
        .engine
        .workspace(&default)
        .await
        .unwrap()
        .unwrap()
        .version;
    repo.engine
        .create_changesets(&default, vec![bytes], version)
        .await
        .unwrap();
    repo.engine
        .make_ref(&main_ref(), root_id, RefRules::default())
        .await
        .unwrap();
    repo.clock.set(LAND_MILLIS);
    (repo, root_id)
}

/// A changeset on `parent` of `files`, at `millis`, with a change id of its own.
fn work(parent: ChangesetId, files: Vec<(&str, FileChange)>, millis: i64) -> Changeset {
    let mut made = changeset(&[parent], changes(files), millis);
    made.message = format!("work at {millis}");
    let mut id = [0; 16];
    id[..8].copy_from_slice(&millis.to_be_bytes());
    made.change_id = Some(ChangeId::from_bytes(id));
    made
}

/// Makes the workspace `name` at `base`, with a stack of one changeset for each of
/// `stack`: the workspace's version.
async fn stack(
    engine: &MemEngine,
    name: &str,
    base: ChangesetId,
    stack: Vec<Vec<(&str, FileChange)>>,
    millis: i64,
) -> u64 {
    let info = engine
        .make_workspace(&ws(name), Some(base), None)
        .await
        .unwrap();
    let mut parent = base;
    let mut batch = Vec::new();
    for (n, files) in stack.into_iter().enumerate() {
        let (bytes, id) = encoded(&work(parent, files, millis + i64::try_from(n).unwrap()));
        batch.push(bytes);
        parent = id;
    }
    engine
        .create_changesets(&ws(name), batch, info.version)
        .await
        .unwrap()
        .version
}

/// Moves `main` forward by a changeset of `files` made elsewhere: what landed meanwhile.
async fn advance(engine: &MemEngine, files: Vec<(&str, FileChange)>, millis: i64) -> ChangesetId {
    let now = engine.reference(&main_ref()).await.unwrap().unwrap();
    let (bytes, id) = encoded(&work(now.head, files, millis));
    engine.put_changesets(vec![bytes]).await.unwrap();
    engine.move_ref(&main_ref(), id, now.version).await.unwrap();
    id
}

fn request(name: &str, expected: u64) -> LandRequest {
    LandRequest {
        workspace: ws(name),
        expected,
        onto: main_ref(),
        squash: false,
        message: None,
        agent: None,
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

/// The file at `name` in the tree of `at`: its bytes and kind.
async fn read(engine: &MemEngine, at: ChangesetId, name: &str) -> (Vec<u8>, FileKind) {
    let Some(Entry::File { content, kind, .. }) = engine.entry(at, &path(name)).await.unwrap()
    else {
        panic!("no file at {name}");
    };
    (engine.read_content(content).await.unwrap().unwrap(), kind)
}

/// The bytes of the file at `name` in the tree of `at`.
async fn bytes(engine: &MemEngine, at: ChangesetId, name: &str) -> Vec<u8> {
    read(engine, at, name).await.0
}

fn merged(name: &str, step: Option<Step>) -> LandMergedFile {
    LandMergedFile {
        path: path(name),
        step,
    }
}

fn conflict(name: &str, kind: ConflictKind, landed: Vec<ChangesetId>, tried: &[Step]) -> Conflict {
    Conflict {
        path: path(name),
        kind,
        landed,
        tried: tried.to_vec(),
        context: None,
    }
}

/// The syntax-tree merge of `urd-syntax`, in this process.
struct InProcess;

impl SyntaxMerge for InProcess {
    fn merge(&self, path: &str, base: &[u8], ours: &[u8], theirs: &[u8]) -> Option<Vec<u8>> {
        match urd_syntax::merge_path(path, base, ours, theirs) {
            urd_syntax::Merged::Clean(merged) => Some(merged),
            _ => None,
        }
    }
}

/// What runs before a merger gives the syntax-tree merge of a land: given how many lands
/// it has served, this one counted.
type Before = Box<dyn Fn(usize) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

/// A merger whose syntax-tree merge is `syntax`, which counts the lands it serves and runs
/// `before` for each.
struct Merger {
    served: Arc<AtomicUsize>,
    syntax: Arc<dyn SyntaxMerge>,
    before: Before,
}

impl Merger {
    /// The merger of the syntax-tree merge in this process, and its count.
    fn plain() -> (Arc<Self>, Arc<AtomicUsize>) {
        Self::with(Arc::new(InProcess), Box::new(|_| Box::pin(async {})))
    }

    fn with(syntax: Arc<dyn SyntaxMerge>, before: Before) -> (Arc<Self>, Arc<AtomicUsize>) {
        let served = Arc::new(AtomicUsize::new(0));
        let merger = Arc::new(Self {
            served: served.clone(),
            syntax,
            before,
        });
        (merger, served)
    }
}

impl LandMerger for Merger {
    fn syntax(&self) -> SyntaxFuture {
        let served = self.served.fetch_add(1, Ordering::SeqCst) + 1;
        let before = (self.before)(served);
        let syntax = self.syntax.clone();
        Box::pin(async move {
            before.await;
            Some(syntax)
        })
    }
}

/// The engine of `repo`, merging with the syntax-tree merge in this process, and the count
/// of the lands its merger served.
fn merging(repo: &Repo) -> (MemEngine, Arc<AtomicUsize>) {
    let (merger, served) = Merger::plain();
    (repo.engine.clone().with_merger(merger), served)
}

const RUST_BASE: &str = "fn one() -> u32 {\n    1\n}\n";
const RUST_OURS: &str = "fn one() -> u32 {\n    1\n}\n\nfn two() -> u32 {\n    2\n}\n";
const RUST_THEIRS: &str = "fn one() -> u32 {\n    1\n}\n\nfn three() -> u32 {\n    3\n}\n";

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "each step of the ladder, one after the other, in one repository"
)]
fn each_step_of_the_ladder_settles_a_file_and_the_land_and_its_log_say_which() {
    run(async {
        let (repo, root) = repository(&[
            (
                ".urdattributes",
                b"CHANGES union\n*.gen ours\n*.theirs theirs\n",
            ),
            ("notes.txt", b"a\nb\nc\nd\ne\n"),
            ("uses.txt", b"use a;\nfn main() {}\n"),
            ("CHANGES", b"a\nc\n"),
            ("x.gen", b"a\nb\nc\nd\ne\n"),
            ("y.theirs", b"a\nb\nc\nd\ne\n"),
            ("src/lib.rs", RUST_BASE.as_bytes()),
            ("same.txt", b"same\n"),
            ("mine.txt", b"mine\n"),
            ("landed.txt", b"landed\n"),
        ])
        .await;
        let (engine, served) = merging(&repo);
        let ours: [(&str, &[u8]); 8] = [
            ("notes.txt", b"A\nb\nc\nd\ne\n"),
            ("uses.txt", b"use a;\nuse b;\nfn main() {}\n"),
            ("CHANGES", b"a\nb1\nc\n"),
            ("x.gen", b"A\nb\nc\nd\nE1\n"),
            ("y.theirs", b"A\nb\nc\nd\nE1\n"),
            ("src/lib.rs", RUST_OURS.as_bytes()),
            ("same.txt", b"both\n"),
            ("mine.txt", b"mine 2\n"),
        ];
        let theirs: [(&str, &[u8]); 8] = [
            ("notes.txt", b"a\nb\nc\nd\nE\n"),
            ("uses.txt", b"use a;\nuse b;\nuse c;\nfn main() {}\n"),
            ("CHANGES", b"a\nb2\nc\n"),
            ("x.gen", b"a\nb\nC\nd\nE2\n"),
            ("y.theirs", b"a\nb\nC\nd\nE2\n"),
            ("src/lib.rs", RUST_THEIRS.as_bytes()),
            ("same.txt", b"both\n"),
            ("landed.txt", b"landed 2\n"),
        ];
        for (_, bytes) in ours.iter().chain(&theirs) {
            put(&engine, &[bytes]).await;
        }
        let version = stack(
            &engine,
            "w",
            root,
            vec![
                ours.iter()
                    .map(|(name, bytes)| (*name, text(bytes)))
                    .collect(),
            ],
            30,
        )
        .await;
        advance(
            &engine,
            theirs
                .iter()
                .map(|(name, bytes)| (*name, text(bytes)))
                .collect(),
            40,
        )
        .await;
        let landed = engine.land(request("w", version)).await.unwrap();
        assert_eq!(
            landed.merged,
            vec![
                merged("CHANGES", Some(Step::Union)),
                merged("notes.txt", None),
                merged("src/lib.rs", Some(Step::Syntax)),
                merged("uses.txt", Some(Step::Realign)),
                merged("x.gen", Some(Step::Ours)),
                merged("y.theirs", Some(Step::Theirs)),
            ]
        );
        assert_eq!(served.load(Ordering::SeqCst), 1, "one land, one merge");
        let tip = landed.tip().unwrap();
        let syntax = InProcess
            .merge(
                "src/lib.rs",
                RUST_BASE.as_bytes(),
                RUST_OURS.as_bytes(),
                RUST_THEIRS.as_bytes(),
            )
            .unwrap();
        for (name, expected) in [
            ("notes.txt", &b"A\nb\nc\nd\nE\n"[..]),
            ("uses.txt", b"use a;\nuse b;\nuse c;\nfn main() {}\n"),
            ("CHANGES", b"a\nb1\nb2\nc\n"),
            ("x.gen", b"A\nb\nc\nd\nE1\n"),
            ("y.theirs", b"a\nb\nC\nd\nE2\n"),
            ("src/lib.rs", &syntax),
            ("same.txt", b"both\n"),
            ("mine.txt", b"mine 2\n"),
            ("landed.txt", b"landed 2\n"),
        ] {
            assert_eq!(bytes(&engine, tip, name).await, expected, "{name}");
        }
        // The ref's log keeps what was merged.
        let state = check_rules(&repo.objects, &repo.meta).await.unwrap();
        let (_, last) = state.ref_logs["main"].last().unwrap();
        let RefLogEntry::Land(land) = last else {
            panic!("not a land: {last:?}");
        };
        assert_eq!(land.lands[0].merged, landed.merged);
        // Sent again, the land is answered as it was, with what it merged.
        let again = engine.land(request("w", version)).await.unwrap();
        assert_eq!(again, landed);
        assert_eq!(served.load(Ordering::SeqCst), 1);
    });
}

#[test]
fn a_file_merged_lands_in_the_last_changeset_of_the_stack_that_changes_it() {
    run(async {
        let (repo, root) = repository(&[("f", b"1\n2\n3\n4\n5\n"), ("g", b"g\n")]).await;
        let (engine, _) = merging(&repo);
        put(
            &engine,
            &[b"one\n2\n3\n4\n5\n", b"g2\n", b"1\n2\n3\n4\nfive\n"],
        )
        .await;
        let version = stack(
            &engine,
            "w",
            root,
            vec![
                vec![("f", text(b"one\n2\n3\n4\n5\n"))],
                vec![("g", text(b"g2\n"))],
            ],
            30,
        )
        .await;
        advance(&engine, vec![("f", text(b"1\n2\n3\n4\nfive\n"))], 40).await;
        let landed = engine.land(request("w", version)).await.unwrap();
        assert_eq!(landed.merged, vec![merged("f", None)]);
        let [(_, first), (_, second)] = <[_; 2]>::try_from(landed.landed.clone()).unwrap();
        for at in [first, second] {
            assert_eq!(bytes(&engine, at, "f").await, b"one\n2\n3\n4\nfive\n");
        }
        assert_eq!(bytes(&engine, second, "g").await, b"g2\n");
    });
}

#[test]
fn a_stack_that_changes_a_file_back_lands_with_the_file_the_ref_has() {
    run(async {
        let (repo, root) = repository(&[("f", b"a\n")]).await;
        let (engine, _) = merging(&repo);
        put(&engine, &[b"b\n", b"c\n"]).await;
        let version = stack(
            &engine,
            "w",
            root,
            vec![vec![("f", text(b"b\n"))], vec![("f", text(b"a\n"))]],
            30,
        )
        .await;
        advance(&engine, vec![("f", text(b"c\n"))], 40).await;
        let landed = engine.land(request("w", version)).await.unwrap();
        // The stack leaves the file as it found it: the ref's file is taken whole, into the
        // last changeset of the stack that changes it.
        assert_eq!(landed.merged, vec![merged("f", None)]);
        let [(_, first), (_, last)] = <[_; 2]>::try_from(landed.landed.clone()).unwrap();
        assert_eq!(bytes(&engine, first, "f").await, b"b\n");
        assert_eq!(bytes(&engine, last, "f").await, b"c\n");
        let main = engine.reference(&main_ref()).await.unwrap().unwrap();
        assert_eq!(main.head, last);
        check_rules(&repo.objects, &repo.meta).await.unwrap();
    });
}

#[test]
fn a_file_whose_rule_is_regenerate_is_a_conflict_that_needs_a_command() {
    run(async {
        let rules: &[u8] = b"Cargo.lock regenerate cargo generate-lockfile\n";
        let (repo, root) =
            repository(&[(".urdattributes", rules), ("Cargo.lock", b"a\nb\nc\n")]).await;
        let (engine, _) = merging(&repo);
        put(&engine, &[b"a\nb1\nc\n", b"a\nb2\nc\n"]).await;
        let version = stack(
            &engine,
            "w",
            root,
            vec![vec![("Cargo.lock", text(b"a\nb1\nc\n"))]],
            30,
        )
        .await;
        let landed = advance(&engine, vec![("Cargo.lock", text(b"a\nb2\nc\n"))], 40).await;
        assert_eq!(
            conflicts(engine.land(request("w", version)).await),
            vec![conflict(
                "Cargo.lock",
                ConflictKind::NeedsCommand,
                vec![landed],
                &[Step::Realign, Step::Syntax]
            )]
        );
        // Where the lines merge alone, the file lands merged: its command is not needed.
        let (repo, root) =
            repository(&[(".urdattributes", rules), ("Cargo.lock", b"a\nb\nc\n")]).await;
        let (engine, _) = merging(&repo);
        put(&engine, &[b"a1\nb\nc\n", b"a\nb\nc2\n"]).await;
        let version = stack(
            &engine,
            "w",
            root,
            vec![vec![("Cargo.lock", text(b"a1\nb\nc\n"))]],
            30,
        )
        .await;
        advance(&engine, vec![("Cargo.lock", text(b"a\nb\nc2\n"))], 40).await;
        let landed = engine.land(request("w", version)).await.unwrap();
        assert_eq!(landed.merged, vec![merged("Cargo.lock", None)]);
        assert_eq!(
            bytes(&engine, landed.tip().unwrap(), "Cargo.lock").await,
            b"a1\nb\nc2\n"
        );
    });
}

#[test]
fn a_binary_file_both_sides_changed_is_a_conflict_unless_a_rule_takes_a_side() {
    run(async {
        let files: [(&str, &[u8]); 3] = [
            (".urdattributes", b"*.dat ours\n"),
            ("b.bin", b"base\0"),
            ("c.dat", b"base\0"),
        ];
        let (repo, root) = repository(&files).await;
        let (engine, _) = merging(&repo);
        put(&engine, &[b"ours\0", b"theirs\0"]).await;
        let version = stack(
            &engine,
            "w",
            root,
            vec![vec![("b.bin", text(b"ours\0"))]],
            30,
        )
        .await;
        let landed = advance(&engine, vec![("b.bin", text(b"theirs\0"))], 40).await;
        assert_eq!(
            conflicts(engine.land(request("w", version)).await),
            vec![conflict("b.bin", ConflictKind::Binary, vec![landed], &[])]
        );
        let (repo, root) = repository(&files).await;
        let (engine, _) = merging(&repo);
        put(&engine, &[b"ours\0", b"theirs\0"]).await;
        let version = stack(
            &engine,
            "w",
            root,
            vec![vec![("c.dat", text(b"ours\0"))]],
            30,
        )
        .await;
        advance(&engine, vec![("c.dat", text(b"theirs\0"))], 40).await;
        let landed = engine.land(request("w", version)).await.unwrap();
        assert_eq!(landed.merged, vec![merged("c.dat", Some(Step::Ours))]);
        assert_eq!(
            bytes(&engine, landed.tip().unwrap(), "c.dat").await,
            b"ours\0"
        );
    });
}

#[test]
fn a_kind_one_side_changed_is_taken_and_kinds_both_changed_conflict() {
    run(async {
        let files: [(&str, &[u8]); 3] = [
            ("run.sh", b"a\nb\nc\nd\ne\n"),
            ("tool", b"x\n"),
            ("link", b"a"),
        ];
        // The stack changes the lines of a script the ref made executable.
        let (repo, root) = repository(&files).await;
        let (engine, _) = merging(&repo);
        put(&engine, &[b"A\nb\nc\nd\ne\n", b"a\nb\nc\nd\nE\n"]).await;
        let version = stack(
            &engine,
            "w",
            root,
            vec![vec![("run.sh", text(b"A\nb\nc\nd\ne\n"))]],
            30,
        )
        .await;
        advance(
            &engine,
            vec![("run.sh", file(b"a\nb\nc\nd\nE\n", FileKind::Executable))],
            40,
        )
        .await;
        let landed = engine.land(request("w", version)).await.unwrap();
        assert_eq!(landed.merged, vec![merged("run.sh", None)]);
        assert_eq!(
            read(&engine, landed.tip().unwrap(), "run.sh").await,
            (b"A\nb\nc\nd\nE\n".to_vec(), FileKind::Executable)
        );
        // Both change the kind of a file, differently; both change a link.
        let (repo, root) = repository(&files).await;
        let (engine, _) = merging(&repo);
        put(&engine, &[b"y\n", b"b", b"c"]).await;
        let version = stack(
            &engine,
            "w",
            root,
            vec![vec![
                ("tool", file(b"x\n", FileKind::Executable)),
                ("link", file(b"b", FileKind::Symlink)),
            ]],
            30,
        )
        .await;
        let landed = advance(
            &engine,
            vec![
                ("tool", file(b"y\n", FileKind::Symlink)),
                ("link", file(b"c", FileKind::Symlink)),
            ],
            40,
        )
        .await;
        assert_eq!(
            conflicts(engine.land(request("w", version)).await),
            vec![
                conflict("link", ConflictKind::BothChanged, vec![landed], &[]),
                conflict("tool", ConflictKind::Kind, vec![landed], &[]),
            ]
        );
    });
}

#[test]
fn a_file_of_more_than_100000_lines_or_4_mib_is_too_large_to_merge() {
    run(async {
        let lines = |count: usize, first: &str, last: &str| {
            let mut text = String::new();
            for n in 0..count {
                let line = if n == 0 {
                    first
                } else if n + 1 == count {
                    last
                } else {
                    "l"
                };
                text.push_str(line);
                text.push('\n');
            }
            text.into_bytes()
        };
        let long = |first: &str, last: &str| {
            let wide = "w".repeat(1 << 20);
            format!("{first}\n{wide}\n{wide}\n{wide}\n{wide}\n{last}\n").into_bytes()
        };
        let (base_big, ours_big, theirs_big) = (
            lines(100_001, "a", "z"),
            lines(100_001, "A", "z"),
            lines(100_001, "a", "Z"),
        );
        let (base_huge, ours_huge, theirs_huge) = (long("a", "z"), long("A", "z"), long("a", "Z"));
        let (repo, root) = repository(&[("big.txt", &base_big), ("huge.txt", &base_huge)]).await;
        let (engine, _) = merging(&repo);
        put(&engine, &[&ours_big, &theirs_big, &ours_huge, &theirs_huge]).await;
        let version = stack(
            &engine,
            "w",
            root,
            vec![vec![
                ("big.txt", text(&ours_big)),
                ("huge.txt", text(&ours_huge)),
            ]],
            30,
        )
        .await;
        let landed = advance(
            &engine,
            vec![
                ("big.txt", text(&theirs_big)),
                ("huge.txt", text(&theirs_huge)),
            ],
            40,
        )
        .await;
        assert_eq!(
            conflicts(engine.land(request("w", version)).await),
            vec![
                conflict("big.txt", ConflictKind::TooLarge, vec![landed], &[]),
                conflict("huge.txt", ConflictKind::TooLarge, vec![landed], &[]),
            ]
        );
    });
}

/// A syntax-tree merge that takes `millis` on the clock of the tests for each file.
struct Slow {
    clock: Clock,
    millis: i64,
}

impl SyntaxMerge for Slow {
    fn merge(&self, path: &str, base: &[u8], ours: &[u8], theirs: &[u8]) -> Option<Vec<u8>> {
        let now = self
            .clock
            .now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis();
        self.clock.set(i64::try_from(now).unwrap() + self.millis);
        InProcess.merge(path, base, ours, theirs)
    }
}

#[test]
fn the_files_left_when_the_time_to_merge_runs_out_are_conflicts() {
    for (limit, refused) in [(None, true), (Some(Duration::from_secs(60)), false)] {
        run(async {
            let files: [(&str, &[u8]); 2] = [
                ("a.rs", RUST_BASE.as_bytes()),
                ("b.rs", RUST_BASE.as_bytes()),
            ];
            let (repo, root) = repository(&files).await;
            let (merger, _) = Merger::with(
                Arc::new(Slow {
                    clock: repo.clock.clone(),
                    millis: 11_000,
                }),
                Box::new(|_| Box::pin(async {})),
            );
            let mut engine = repo.engine.clone().with_merger(merger);
            if let Some(limit) = limit {
                engine = engine.with_land_limits(LandLimits {
                    merge_time: limit,
                    ..LandLimits::default()
                });
            }
            put(&engine, &[RUST_OURS.as_bytes(), RUST_THEIRS.as_bytes()]).await;
            let version = stack(
                &engine,
                "w",
                root,
                vec![vec![
                    ("a.rs", text(RUST_OURS.as_bytes())),
                    ("b.rs", text(RUST_OURS.as_bytes())),
                ]],
                30,
            )
            .await;
            let landed = advance(
                &engine,
                vec![
                    ("a.rs", text(RUST_THEIRS.as_bytes())),
                    ("b.rs", text(RUST_THEIRS.as_bytes())),
                ],
                40,
            )
            .await;
            let answer = engine.land(request("w", version)).await;
            if refused {
                // Ten seconds by default: the first file takes eleven.
                assert_eq!(
                    conflicts(answer),
                    vec![conflict("b.rs", ConflictKind::TimeLimit, vec![landed], &[])]
                );
            } else {
                assert_eq!(
                    answer.unwrap().merged,
                    vec![
                        merged("a.rs", Some(Step::Syntax)),
                        merged("b.rs", Some(Step::Syntax))
                    ]
                );
            }
        });
    }
}

#[test]
fn the_rules_come_from_the_ref_and_never_from_the_stack() {
    run(async {
        // The stack changes the rule of the file it merges: the ref's rule holds.
        let (repo, root) =
            repository(&[(".urdattributes", b"f.txt union\n"), ("f.txt", b"a\nc\n")]).await;
        let (engine, _) = merging(&repo);
        put(&engine, &[b"f.txt ours\n", b"a\nb1\nc\n", b"a\nb2\nc\n"]).await;
        let version = stack(
            &engine,
            "w",
            root,
            vec![vec![
                (".urdattributes", text(b"f.txt ours\n")),
                ("f.txt", text(b"a\nb1\nc\n")),
            ]],
            30,
        )
        .await;
        advance(&engine, vec![("f.txt", text(b"a\nb2\nc\n"))], 40).await;
        let landed = engine.land(request("w", version)).await.unwrap();
        assert_eq!(landed.merged, vec![merged("f.txt", Some(Step::Union))]);
        let tip = landed.tip().unwrap();
        assert_eq!(bytes(&engine, tip, "f.txt").await, b"a\nb1\nb2\nc\n");
        assert_eq!(bytes(&engine, tip, ".urdattributes").await, b"f.txt ours\n");
        // A rule only the stack holds settles nothing.
        let (repo, root) = repository(&[("g.txt", b"a\nc\n")]).await;
        let (engine, _) = merging(&repo);
        put(&engine, &[b"g.txt ours\n", b"a\nb1\nc\n", b"a\nb2\nc\n"]).await;
        let version = stack(
            &engine,
            "w",
            root,
            vec![vec![
                (".urdattributes", text(b"g.txt ours\n")),
                ("g.txt", text(b"a\nb1\nc\n")),
            ]],
            30,
        )
        .await;
        let landed = advance(&engine, vec![("g.txt", text(b"a\nb2\nc\n"))], 40).await;
        assert_eq!(
            conflicts(engine.land(request("w", version)).await),
            vec![conflict(
                "g.txt",
                ConflictKind::BothChanged,
                vec![landed],
                &[Step::Realign, Step::Syntax, Step::Known]
            )]
        );
        // A rule the ref gained since the stack's base holds.
        let (repo, root) = repository(&[("h.txt", b"a\nc\n")]).await;
        let (engine, _) = merging(&repo);
        put(&engine, &[b"h.txt theirs\n", b"a\nb1\nc\n", b"a\nb2\nc\n"]).await;
        let version = stack(
            &engine,
            "w",
            root,
            vec![vec![("h.txt", text(b"a\nb1\nc\n"))]],
            30,
        )
        .await;
        advance(
            &engine,
            vec![
                (".urdattributes", text(b"h.txt theirs\n")),
                ("h.txt", text(b"a\nb2\nc\n")),
            ],
            40,
        )
        .await;
        let landed = engine.land(request("w", version)).await.unwrap();
        assert_eq!(landed.merged, vec![merged("h.txt", Some(Step::Theirs))]);
        assert_eq!(
            bytes(&engine, landed.tip().unwrap(), "h.txt").await,
            b"a\nb2\nc\n"
        );
    });
}

#[test]
fn a_conflict_no_merge_settles_refuses_the_land_before_any_merge() {
    run(async {
        let (repo, root) = repository(&[("b", b"b\n"), ("f", b"1\n2\n3\n")]).await;
        let (engine, served) = merging(&repo);
        put(&engine, &[b"b2\n", b"one\n2\n3\n", b"1\n2\nthree\n"]).await;
        let version = stack(
            &engine,
            "w",
            root,
            vec![vec![("b", text(b"b2\n")), ("f", text(b"one\n2\n3\n"))]],
            30,
        )
        .await;
        let landed = advance(
            &engine,
            vec![("b", FileChange::Delete), ("f", text(b"1\n2\nthree\n"))],
            40,
        )
        .await;
        assert_eq!(
            conflicts(engine.land(request("w", version)).await),
            vec![conflict("b", ConflictKind::DeleteChange, vec![landed], &[])]
        );
        assert_eq!(served.load(Ordering::SeqCst), 0);
    });
}

/// The version of `f` in the tests of merging again: ten lines, the last one `last`.
fn ten(first: &str, last: &str) -> Vec<u8> {
    let mut text = format!("{first}\n");
    for n in 2..10 {
        writeln!(text, "{n}").unwrap();
    }
    writeln!(text, "{last}").unwrap();
    text.into_bytes()
}

/// What runs before each merge of [`land_while_the_ref_moves`]: given the engine and how
/// many lands the merger served, a future that may move the ref.
type Moves = fn(MemEngine, usize) -> Pin<Box<dyn Future<Output = ()> + Send>>;

/// Lands a stack that changes the first line of `f` onto a ref that changed its last, with
/// a merger that runs `moves` (given the engine and how many lands it served) before each
/// merge, and rounds that merge nothing again: the answer, and how many merges there were.
async fn land_while_the_ref_moves(moves: Moves) -> (Result<Landed, Error>, usize, MemEngine) {
    let (repo, root) = repository(&[("f", &ten("1", "10")), ("other", b"o\n")]).await;
    let mut contents = vec![ten("one", "10"), ten("1", "ten-0"), b"o2\n".to_vec()];
    contents.extend((1..=4).map(|n| ten("1", &format!("ten-{n}"))));
    put(
        &repo.engine,
        &contents.iter().map(Vec::as_slice).collect::<Vec<_>>(),
    )
    .await;
    let moving = repo.engine.clone();
    let (merger, served) = Merger::with(
        Arc::new(InProcess),
        Box::new(move |served| moves(moving.clone(), served)),
    );
    // A file the ref changed while it merged goes back to merge outside, every time.
    let engine = repo
        .engine
        .clone()
        .with_merger(merger)
        .with_land_limits(LandLimits {
            round_merge: Duration::ZERO,
            ..LandLimits::default()
        });
    let version = stack(
        &engine,
        "w",
        root,
        vec![vec![("f", text(&ten("one", "10")))]],
        30,
    )
    .await;
    advance(&engine, vec![("f", text(&ten("1", "ten-0")))], 40).await;
    let answer = engine.land(request("w", version)).await;
    (answer, served.load(Ordering::SeqCst), engine)
}

#[test]
fn a_land_merges_again_when_the_ref_changes_a_file_it_merged_and_is_busy_after_three() {
    run(async {
        // The ref changes the file once while it merges: merged again, it lands.
        let (answer, served, engine) = land_while_the_ref_moves(|engine, served| {
            Box::pin(async move {
                if served == 1 {
                    advance(&engine, vec![("f", text(&ten("1", "ten-1")))], 50).await;
                }
            })
        })
        .await;
        let landed = answer.unwrap();
        assert_eq!(served, 2);
        assert_eq!(landed.merged, vec![merged("f", None)]);
        assert_eq!(
            bytes(&engine, landed.tip().unwrap(), "f").await,
            ten("one", "ten-1")
        );
        // The ref changes it each time: refused as busy, after three merges.
        let (answer, served, _) = land_while_the_ref_moves(|engine, served| {
            Box::pin(async move {
                let millis = 50 + i64::try_from(served).unwrap();
                advance(
                    &engine,
                    vec![("f", text(&ten("1", &format!("ten-{served}"))))],
                    millis,
                )
                .await;
            })
        })
        .await;
        assert_eq!(land_refusal(answer), LandRefusal::Busy);
        assert_eq!(served, MERGE_ATTEMPTS);
        // What lands meanwhile on other files needs no new merge.
        let (answer, served, engine) = land_while_the_ref_moves(|engine, served| {
            Box::pin(async move {
                if served == 1 {
                    advance(&engine, vec![("other", text(b"o2\n"))], 50).await;
                }
            })
        })
        .await;
        let landed = answer.unwrap();
        assert_eq!(served, 1);
        let tip = landed.tip().unwrap();
        assert_eq!(bytes(&engine, tip, "f").await, ten("one", "ten-0"));
        assert_eq!(bytes(&engine, tip, "other").await, b"o2\n");
    });
}

#[test]
fn the_files_a_land_merged_are_kept_in_its_entry_and_decode_only_as_written() {
    let id = |n: u8| ChangesetId::from_hash(urd_types::Hash::from_bytes([n; 32]));
    let land = RefLand {
        before: id(1),
        after: id(3),
        millis: 5,
        previous: 7,
        lands: vec![LandEntry {
            by: None,
            workspace: ws("w"),
            version: 6,
            pairs: vec![(id(2), id(3))],
            squashed: false,
            merged: vec![merged("a", Some(Step::Syntax)), merged("b", None)],
            agent: None,
        }],
    };
    let bytes = land.encode();
    let mut tail = vec![0x05, 0x82, 0xa2, 0x00, 0x61, b'a', 0x01, 0x66];
    tail.extend(b"syntax");
    tail.extend([0xa1, 0x00, 0x61, b'b']);
    assert!(bytes.ends_with(&tail), "{bytes:x?}");
    assert_eq!(
        RefLogEntry::decode(b"k", &bytes),
        Ok(RefLogEntry::Land(land.clone()))
    );
    // An entry that merged nothing is written as before.
    let mut none = land.clone();
    none.lands[0].merged.clear();
    assert_eq!(none.encode().len(), bytes.len() - tail.len());
    // An empty list is never written; a step is one of the ladder's words.
    let problem = |bytes: &[u8]| {
        RefLogEntry::decode(b"k", bytes)
            .map(drop)
            .unwrap_err()
            .problem
    };
    let empty = [&bytes[..=bytes.len() - tail.len()], &[0x80]].concat();
    assert_eq!(problem(&empty), StateProblem::NotCanonical);
    let mut unknown = bytes.clone();
    let word = bytes.len() - 10;
    unknown[word..word + 6].copy_from_slice(b"nosuch");
    assert!(matches!(problem(&unknown), StateProblem::Malformed(_)));
}

/// A case of the merge: its three sides.
struct Case {
    name: String,
    file: String,
    base: Vec<u8>,
    ours: Vec<u8>,
    theirs: Vec<u8>,
}

/// The cases of the corpus of the syntax-tree merge, each at a path of its language.
fn corpus() -> Vec<Case> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../urd-syntax/tests/corpus");
    let mut cases = Vec::new();
    let mut languages: Vec<PathBuf> = std::fs::read_dir(&root)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    languages.sort();
    for dir in languages {
        let name = dir.file_name().unwrap().to_str().unwrap().to_owned();
        let language = urd_syntax::Language::from_name(&name).unwrap();
        // Objective-C and MATLAB share `.m`, which names both.
        let file = match (language.extensions().first(), language.file_names().first()) {
            (Some(extension), _) => format!("case.{extension}"),
            (None, Some(name)) => (*name).to_owned(),
            (None, None) => "case.m".to_owned(),
        };
        let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        files.sort();
        for case in files {
            let text = std::fs::read(&case).unwrap();
            let mut sections: Vec<(String, Vec<u8>)> = Vec::new();
            for line in text.split_inclusive(|&byte| byte == b'\n') {
                if let Some(header) = line.strip_prefix(b"@@@") {
                    let header = String::from_utf8(header.to_vec()).unwrap();
                    sections.push((header.trim().to_owned(), Vec::new()));
                } else if let Some((_, body)) = sections.last_mut() {
                    body.extend_from_slice(line);
                }
            }
            let take = |name: &str| {
                sections
                    .iter()
                    .find(|(header, _)| header == name)
                    .map(|(_, body)| body.clone())
                    .unwrap()
            };
            cases.push(Case {
                name: format!("{name}/{}", case.file_name().unwrap().to_str().unwrap()),
                file: file.clone(),
                base: take("base"),
                ours: take("ours"),
                theirs: take("theirs"),
            });
        }
    }
    cases
}

/// Lands `case`, the stack making its file ours onto a ref that made it theirs, and
/// checks that the land gives what the ladder of a working copy gives, with the same
/// syntax-tree merge and no rule: the same file, or a conflict.
async fn lands_as_a_working_copy_merges(case: &Case) {
    let Case {
        name,
        file,
        base,
        ours,
        theirs,
    } = case;
    let expected = Ladder {
        attributes: None,
        commands: None,
        syntax: Some(&InProcess),
        known: None,
    }
    .resolve(file, base, ours, theirs)
    .ok()
    .and_then(|resolution| resolution.content());
    let (repo, root) = repository(&[(file, base)]).await;
    let (engine, _) = merging(&repo);
    put(&engine, &[ours, theirs]).await;
    let version = stack(&engine, "w", root, vec![vec![(file, text(ours))]], 30).await;
    advance(&engine, vec![(file, text(theirs))], 40).await;
    let answer = engine.land(request("w", version)).await;
    if let Some(expected) = expected {
        let landed = answer.unwrap_or_else(|why| panic!("{name}: refused: {why:?}"));
        assert_eq!(
            bytes(&engine, landed.tip().unwrap(), file).await,
            expected,
            "{name}"
        );
    } else {
        let refused = conflicts(answer);
        assert_eq!(refused.len(), 1, "{name}");
        assert_eq!(refused[0].path, path(file), "{name}");
    }
}

#[test]
fn a_land_merges_the_corpus_as_a_working_copy_does() {
    let cases = corpus();
    assert!(cases.len() > 300, "{} cases", cases.len());
    run(async {
        for case in &cases {
            if case.ours == case.base || case.theirs == case.base {
                continue;
            }
            lands_as_a_working_copy_merges(case).await;
        }
    });
}

/// The text of the functions `items`, each a name and a value, in Rust.
fn functions(items: &[(u8, u8)]) -> Vec<u8> {
    let mut text = String::new();
    for (name, value) in items {
        write!(text, "fn f{name}() -> u32 {{\n    {value}\n}}\n\n").unwrap();
    }
    text.into_bytes()
}

/// `items` changed by `edits`: each removes, changes or adds a function at a place.
fn edited(items: &[(u8, u8)], edits: &[(u8, prop::sample::Index, u8, u8)]) -> Vec<(u8, u8)> {
    let mut items = items.to_vec();
    for (op, at, name, value) in edits {
        let index = at.index(items.len() + 1);
        match op {
            0 if index < items.len() => {
                items.remove(index);
            }
            1 if index < items.len() => items[index].1 = *value,
            _ => items.insert(index, (*name, *value)),
        }
    }
    items
}

fn edits() -> impl Strategy<Value = Vec<(u8, prop::sample::Index, u8, u8)>> {
    prop::collection::vec((0u8..3, any::<prop::sample::Index>(), 0u8..8, 0u8..4), 1..4)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(300))]

    #[test]
    fn a_land_merges_cases_made_at_random_as_a_working_copy_does(
        base in prop::collection::vec((0u8..8, 0u8..4), 1..6),
        ours in edits(),
        theirs in edits(),
        rust in any::<bool>(),
    ) {
        let case = Case {
            name: "random".to_owned(),
            file: if rust { "gen.rs" } else { "gen.txt" }.to_owned(),
            base: functions(&base),
            ours: functions(&edited(&base, &ours)),
            theirs: functions(&edited(&base, &theirs)),
        };
        prop_assume!(case.ours != case.base && case.theirs != case.base);
        run(lands_as_a_working_copy_merges(&case));
    }
}
