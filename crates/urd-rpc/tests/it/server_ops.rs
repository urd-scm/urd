//! The changesets a repository makes itself, in both modes: `CommitFiles`, `Revert` and
//! `Graft` on an engine in the test's process, then through a client on a server of a
//! second engine, from the same start and at the same times. Each scenario checks what it
//! is given in each mode, and both modes must give the same answers, naming the same
//! changesets, paths and rules.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]
#![allow(
    clippy::too_many_lines,
    reason = "a scenario is one story, told in order"
)]

use crate::common;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use common::{Frozen, MemEngine, Repo, Server, Stores, path, run};
use urd_derive::Refusal as TreeRefusal;
use urd_engine::{
    Applied, Base, ChangesetRefusal, CommitFiles, Contents, Edit, Error, GRAFT_FROM, Graft,
    MAX_CONFLICTS, MAX_INLINE_BYTES, MAX_ITEMS, MergeConflict, MergeConflictKind, MergedFile,
    Moves, RefName, RefRules, Refusal, Region, RepoApi, Revert, Settled, Step, Workspace,
    WorkspaceName,
};
use urd_env::{Boot, Env, RealEnv};
use urd_store::{MemObjects, RegionId};
use urd_types::changeset::{Changeset, FileChange, FileChanges, FileKind, Person, Timestamp};
use urd_types::id::{ChangesetId, ContentId};
use urd_types::object::{Object, ObjectError};
use urd_types::tree::Entry;

/// 2026-01-01 00:00:00 UTC, in milliseconds since the Unix epoch.
const EPOCH_MILLIS: i64 = 1_767_225_600_000;

/// An environment whose clock says what the test sets, and the real one for the rest.
#[derive(Clone)]
struct Clock {
    real: RealEnv,
    now: Arc<Mutex<SystemTime>>,
}

impl Clock {
    fn new() -> Self {
        Self {
            real: RealEnv::new(),
            now: Arc::new(Mutex::new(
                UNIX_EPOCH + Duration::from_millis(EPOCH_MILLIS.unsigned_abs()),
            )),
        }
    }

    /// Sets the clock to `millis` after [`EPOCH_MILLIS`].
    fn set(&self, millis: i64) {
        *self.now.lock().unwrap() =
            UNIX_EPOCH + Duration::from_millis((EPOCH_MILLIS + millis).unsigned_abs());
    }
}

impl Env for Clock {
    type Fs = <RealEnv as Env>::Fs;
    type Net = <RealEnv as Env>::Net;

    fn now(&self) -> SystemTime {
        *self.now.lock().unwrap()
    }

    fn fill_random(&self, buf: &mut [u8]) -> io::Result<()> {
        self.real.fill_random(buf)
    }

    fn fs(&self) -> &Self::Fs {
        self.real.fs()
    }

    fn net(&self) -> &Self::Net {
        self.real.net()
    }

    fn boot(&self) -> io::Result<Boot> {
        self.real.boot()
    }

    fn blocking<T, F>(&self, work: F) -> impl Future<Output = T> + Send
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        self.real.blocking(work)
    }
}

/// One mode of a scenario: the repository the calls go to, the engine behind it, for what
/// the scenario sets up, and its clock.
struct Side<A> {
    repo: A,
    engine: Arc<MemEngine<Clock>>,
    clock: Clock,
}

/// The engine of a new repository, with its clock.
async fn engine() -> (Arc<MemEngine<Clock>>, Clock) {
    let clock = Clock::new();
    let repo = Repo::new(clock.clone()).await;
    (repo.engine, clock)
}

/// The engine `engine` as it serves `user`: checked for them if there is one.
fn serving(engine: &MemEngine<Clock>, user: Option<&str>) -> MemEngine<Clock> {
    match user {
        Some(user) => engine.clone().checked_for(user),
        None => engine.clone(),
    }
}

/// Runs `$scenario` on an engine in process, then through a client on a server, each
/// serving `$user` if one is given, and checks that both gave the same transcript.
macro_rules! in_both_modes {
    ($scenario:ident) => {
        in_both_modes!($scenario, None)
    };
    ($scenario:ident, $user:expr) => {
        run(async {
            let user: Option<&str> = $user;
            let (local, clock) = engine().await;
            let side = Side {
                repo: serving(&local, user),
                engine: Arc::clone(&local),
                clock,
            };
            let in_process = $scenario(&side).await;
            let (remote, clock) = engine().await;
            let env = RealEnv::new();
            let server =
                Server::start(&env, vec![("repo", Arc::new(serving(&remote, user)))]).await;
            let side = Side {
                repo: server.client(&env, "repo"),
                engine: Arc::clone(&remote),
                clock,
            };
            let through = $scenario(&side).await;
            server.stop().await;
            assert_eq!(in_process, through, "the two modes answered differently");
        })
    };
}

/// Checks that `list` is empty, showing what it holds if not.
#[track_caller]
fn none<T: std::fmt::Debug>(list: &[T]) {
    assert_eq!(list.len(), 0, "{list:?}");
}

/// Checks that `got` is `wanted`, as their debug forms say: errors hold no equality.
#[track_caller]
fn is(got: &Error, wanted: &Error) {
    assert_eq!(format!("{got:?}"), format!("{wanted:?}"));
}

fn ws(name: &str) -> WorkspaceName {
    WorkspaceName::new(name).unwrap()
}

fn default() -> WorkspaceName {
    WorkspaceName::default_workspace()
}

fn person(name: &str) -> Person {
    Person {
        name: name.to_owned(),
        email: format!("{}@example.com", name.to_lowercase()),
    }
}

/// The version of `workspace`, 0 if there is none.
async fn version<A: RepoApi>(repo: &A, workspace: &WorkspaceName) -> u64 {
    repo.workspace(workspace)
        .await
        .unwrap()
        .map_or(0, |now| now.version)
}

/// The workspace `workspace` as it is.
async fn now<A: RepoApi>(repo: &A, workspace: &WorkspaceName) -> Option<Workspace> {
    repo.workspace(workspace).await.unwrap()
}

/// Makes a changeset by hand on `workspace`, by `author` at `millis` after the epoch, with
/// `parents` and the files `files` (bytes to write, or none to delete), and moves the
/// workspace to it: its id.
async fn make<A: RepoApi>(
    repo: &A,
    workspace: &WorkspaceName,
    parents: &[ChangesetId],
    files: &[(&str, Option<&[u8]>)],
    message: &str,
    millis: i64,
) -> ChangesetId {
    let mut changes = BTreeMap::new();
    for (file, bytes) in files {
        let change = match bytes {
            Some(bytes) => {
                repo.put_contents(vec![bytes.to_vec()]).await.unwrap();
                FileChange::Change {
                    content: ContentId::of(bytes),
                    size: bytes.len() as u64,
                    kind: FileKind::Regular,
                    copy_from: None,
                }
            }
            None => FileChange::Delete,
        };
        changes.insert(path(file), change);
    }
    let mut changeset = Changeset::new(
        person("Ada"),
        Timestamp {
            millis: EPOCH_MILLIS + millis,
            offset_minutes: 60,
        },
    );
    changeset.parents = parents.to_vec();
    message.clone_into(&mut changeset.message);
    changeset.file_changes = FileChanges::Inline(changes);
    let expected = version(repo, workspace).await;
    repo.create_changesets(workspace, vec![changeset.to_bytes()], expected)
        .await
        .unwrap()
        .head
}

/// The changeset `id`.
async fn changeset<A: RepoApi>(repo: &A, id: ChangesetId) -> Changeset {
    repo.changesets(&[id]).await.unwrap()[0].clone().unwrap()
}

/// The text of the file `file` at `at`, if it has one there.
async fn file<A: RepoApi>(repo: &A, at: ChangesetId, file: &str) -> Option<String> {
    match repo.entry(at, &path(file)).await.unwrap() {
        Some(Entry::File { content, .. }) => {
            let bytes = repo.read_content(content).await.unwrap().unwrap();
            Some(String::from_utf8(bytes).unwrap())
        }
        _ => None,
    }
}

/// The paths of the files that differ between `from` and `to`.
async fn differing<A: RepoApi>(repo: &A, from: ChangesetId, to: ChangesetId) -> Vec<String> {
    repo.changed_files(Some(from), Some(to), None, 1000)
        .await
        .unwrap()
        .files
        .into_iter()
        .map(|(path, _)| path.as_str().to_owned())
        .collect()
}

fn put(bytes: &str) -> Edit {
    Edit::Put {
        contents: Contents::Bytes(bytes.as_bytes().to_vec()),
        kind: FileKind::Regular,
    }
}

fn edits(list: Vec<(&str, Edit)>) -> BTreeMap<urd_types::path::RepoPath, Edit> {
    list.into_iter()
        .map(|(file, edit)| (path(file), edit))
        .collect()
}

fn commit(
    workspace: &WorkspaceName,
    expected: u64,
    edits: BTreeMap<urd_types::path::RepoPath, Edit>,
) -> CommitFiles {
    CommitFiles {
        workspace: workspace.clone(),
        expected,
        base: None,
        edits,
        message: "edit files\n\nby a bot".to_owned(),
        author: None,
        land: None,
        agent: None,
    }
}

/// Lines `1` to `9`, each a line of the file, with line `n` replaced by `with` for each
/// pair of `changed`.
fn numbered(changed: &[(usize, &str)]) -> String {
    (1..=9)
        .map(|n| {
            changed
                .iter()
                .find(|(at, _)| *at == n)
                .map_or_else(|| format!("{n}\n"), |(_, with)| format!("{with}\n"))
        })
        .collect()
}

// ---------------------------------------------------------------------------------------
// CommitFiles.

/// A workspace made from a base changeset, then a ref, and added to: puts, a copy, a
/// delete, contents given by id; the changes recorded as given, the author the caller, the
/// change id new, the time the repository's.
async fn commit_makes_and_adds<A: RepoApi>(side: &Side<A>) -> Vec<String> {
    let repo = &side.repo;
    let mut said = Vec::new();
    let base = make(
        repo,
        &default(),
        &[],
        &[("a", Some(b"a\n")), ("d/b", Some(b"b\n"))],
        "base",
        0,
    )
    .await;

    side.clock.set(1000);
    let mut call = commit(
        &ws("w"),
        0,
        edits(vec![("c", put("c\n")), ("a", Edit::Delete)]),
    );
    call.base = Some(Base::Changeset(base));
    let made = repo.commit_files(call).await.unwrap();
    said.push(format!("{made:?}"));
    assert_eq!(
        now(repo, &ws("w")).await,
        Some(Workspace {
            head: Some(made.head),
            version: made.version
        })
    );
    let one = changeset(repo, made.head).await;
    assert_eq!(one.parents, vec![base]);
    assert_eq!(
        one.author,
        Person {
            name: String::new(),
            email: String::new()
        }
    );
    assert_eq!(
        one.author_time,
        Timestamp {
            millis: EPOCH_MILLIS + 1000,
            offset_minutes: 0
        }
    );
    assert_eq!(one.committer, None);
    assert_eq!(one.message, "edit files\n\nby a bot");
    assert!(one.change_id.is_some());
    assert_eq!(one.extra, BTreeMap::new());
    let FileChanges::Inline(changes) = &one.file_changes else {
        panic!("a few changes are inline");
    };
    assert_eq!(changes.len(), 2);
    assert_eq!(changes[&path("a")], FileChange::Delete);
    assert_eq!(file(repo, made.head, "c").await.as_deref(), Some("c\n"));
    assert_eq!(file(repo, made.head, "a").await, None);
    assert_eq!(file(repo, made.head, "d/b").await.as_deref(), Some("b\n"));

    // Contents put first and named; a copy of a file of the head; the author given.
    side.clock.set(2000);
    let named = repo.put_contents(vec![b"named\n".to_vec()]).await.unwrap()[0];
    let mut call = commit(
        &ws("w"),
        made.version,
        edits(vec![
            (
                "d/named",
                Edit::Put {
                    contents: Contents::Id(named),
                    kind: FileKind::Executable,
                },
            ),
            ("e", Edit::Copy { from: path("c") }),
        ]),
    );
    call.author = Some(person("Grace"));
    let two = repo.commit_files(call).await.unwrap();
    said.push(format!("{two:?}"));
    let second = changeset(repo, two.head).await;
    assert_eq!(second.parents, vec![made.head]);
    assert_eq!(second.author, person("Grace"));
    assert_ne!(second.change_id, one.change_id);
    let FileChanges::Inline(changes) = &second.file_changes else {
        panic!("a few changes are inline");
    };
    assert_eq!(
        changes[&path("e")],
        FileChange::Change {
            content: ContentId::of(b"c\n"),
            size: 2,
            kind: FileKind::Regular,
            copy_from: Some((path("c"), made.head)),
        }
    );
    assert_eq!(
        changes[&path("d/named")],
        FileChange::Change {
            content: named,
            size: 6,
            kind: FileKind::Executable,
            copy_from: None,
        }
    );
    assert_eq!(file(repo, two.head, "e").await.as_deref(), Some("c\n"));

    // A workspace made from the head of a ref.
    repo.make_ref(
        &RefName::new("main").unwrap(),
        base,
        RefRules {
            moves: Moves::Forward,
            ..RefRules::default()
        },
    )
    .await
    .unwrap();
    let mut call = commit(&ws("from-ref"), 0, edits(vec![("f", put("f\n"))]));
    call.base = Some(Base::Ref(RefName::new("main").unwrap()));
    let three = repo.commit_files(call).await.unwrap();
    said.push(format!("{three:?}"));
    assert_eq!(changeset(repo, three.head).await.parents, vec![base]);

    // A workspace made from nothing.
    let four = repo
        .commit_files(commit(&ws("empty"), 0, edits(vec![("g", put("g\n"))])))
        .await
        .unwrap();
    said.push(format!("{four:?}"));
    none(&changeset(repo, four.head).await.parents);
    said
}

#[test]
fn commit_files_makes_a_workspace_and_adds_to_one() {
    in_both_modes!(commit_makes_and_adds);
}

/// Edits refused: the bounds, a copy of nothing, a deletion of nothing, contents not there,
/// a path inside a file changed, a base not known, a race lost.
async fn commit_refusals<A: RepoApi>(side: &Side<A>) -> Vec<String> {
    let repo = &side.repo;
    let mut said = Vec::new();
    let base = make(repo, &default(), &[], &[("a", Some(b"a\n"))], "base", 0).await;
    let at = version(repo, &default()).await;

    let many = (0..=MAX_ITEMS)
        .map(|n| (path(&format!("many/{n:05}")), put("x")))
        .collect();
    let refused = repo
        .commit_files(commit(&default(), at, many))
        .await
        .unwrap_err();
    assert!(
        matches!(refused, Error::Refused(Refusal::TooManyItems { count, max }) if count == MAX_ITEMS + 1 && max == MAX_ITEMS),
        "{refused:?}"
    );
    said.push(format!("{refused:?}"));

    let half = usize::try_from(MAX_INLINE_BYTES / 2).unwrap();
    let large = edits(vec![
        (
            "one",
            Edit::Put {
                contents: Contents::Bytes(vec![b'1'; half]),
                kind: FileKind::Regular,
            },
        ),
        (
            "two",
            Edit::Put {
                contents: Contents::Bytes(vec![b'2'; half + 1]),
                kind: FileKind::Regular,
            },
        ),
    ]);
    let refused = repo
        .commit_files(commit(&default(), at, large))
        .await
        .unwrap_err();
    assert!(
        matches!(refused, Error::Refused(Refusal::TooManyBytes { bytes, max }) if bytes == MAX_INLINE_BYTES + 1 && max == MAX_INLINE_BYTES),
        "{refused:?}"
    );
    said.push(format!("{refused:?}"));

    let refused = repo
        .commit_files(commit(
            &default(),
            at,
            edits(vec![(
                "b",
                Edit::Copy {
                    from: path("nothing"),
                },
            )]),
        ))
        .await
        .unwrap_err();
    is(
        &refused,
        &Error::Refused(Refusal::CopyFromMissing {
            path: path("b"),
            from: path("nothing"),
        }),
    );
    said.push(format!("{refused:?}"));

    let refused = repo
        .commit_files(commit(
            &default(),
            at,
            edits(vec![("nothing", Edit::Delete)]),
        ))
        .await
        .unwrap_err();
    assert!(
        matches!(&refused, Error::Refused(Refusal::Changeset { index: 0, why, .. })
            if **why == ChangesetRefusal::Tree(TreeRefusal::DeleteMissing { path: path("nothing") })),
        "{refused:?}"
    );
    said.push(format!("{refused:?}"));

    let missing = ContentId::of(b"never put");
    let refused = repo
        .commit_files(commit(
            &default(),
            at,
            edits(vec![(
                "m",
                Edit::Put {
                    contents: Contents::Id(missing),
                    kind: FileKind::Regular,
                },
            )]),
        ))
        .await
        .unwrap_err();
    assert!(
        matches!(&refused, Error::Refused(Refusal::Changeset { index: 0, why, .. })
            if **why == ChangesetRefusal::MissingContent { path: path("m"), content: missing }),
        "{refused:?}"
    );
    said.push(format!("{refused:?}"));

    let refused = repo
        .commit_files(commit(
            &default(),
            at,
            edits(vec![("x", put("x")), ("x/y", put("y"))]),
        ))
        .await
        .unwrap_err();
    assert!(
        matches!(&refused, Error::Refused(Refusal::Changeset { index: 0, why, .. })
            if matches!(**why, ChangesetRefusal::Undecodable(ObjectError::Changeset(_)))),
        "{refused:?}"
    );
    said.push(format!("{refused:?}"));

    let stranger = ChangesetId::from_hash(urd_types::Hash::of(
        urd_types::hash::Domain::Changeset,
        b"no one",
    ));
    let mut call = commit(&ws("new"), 0, edits(vec![("b", put("b"))]));
    call.base = Some(Base::Changeset(stranger));
    let refused = repo.commit_files(call).await.unwrap_err();
    is(
        &refused,
        &Error::Refused(Refusal::UnknownChangeset(stranger)),
    );
    said.push(format!("{refused:?}"));

    let mut call = commit(&ws("new"), 0, edits(vec![("b", put("b"))]));
    call.base = Some(Base::Ref(RefName::new("none").unwrap()));
    let refused = repo.commit_files(call).await.unwrap_err();
    is(&refused, &Error::RefMoved { now: None });
    said.push(format!("{refused:?}"));

    let refused = repo
        .commit_files(commit(&default(), at + 100, edits(vec![("b", put("b"))])))
        .await
        .unwrap_err();
    is(
        &refused,
        &Error::Moved {
            now: Some(Workspace {
                head: Some(base),
                version: at,
            }),
        },
    );
    said.push(format!("{refused:?}"));

    // Nothing moved.
    assert_eq!(
        now(repo, &default()).await,
        Some(Workspace {
            head: Some(base),
            version: at
        })
    );
    assert_eq!(now(repo, &ws("new")).await, None);
    said
}

#[test]
fn commit_files_refuses_what_a_creation_refuses_and_its_bounds() {
    in_both_modes!(commit_refusals);
}

/// A call sent again, after it was done, answers as it did, even at another time; another
/// call with the same version expected is a lost race.
async fn commit_twice<A: RepoApi>(side: &Side<A>) -> Vec<String> {
    let repo = &side.repo;
    let mut said = Vec::new();
    let base = make(repo, &default(), &[], &[("a", Some(b"a\n"))], "base", 0).await;
    let at = version(repo, &default()).await;

    side.clock.set(5000);
    let call = commit(&default(), at, edits(vec![("b", put("b\n"))]));
    let first = repo.commit_files(call.clone()).await.unwrap();
    side.clock.set(9000);
    let again = repo.commit_files(call.clone()).await.unwrap();
    assert_eq!(again, first);
    said.push(format!("{first:?}"));

    let other = commit(&default(), at, edits(vec![("b", put("other\n"))]));
    let lost = repo.commit_files(other).await.unwrap_err();
    is(
        &lost,
        &Error::Moved {
            now: Some(Workspace {
                head: Some(first.head),
                version: first.version,
            }),
        },
    );
    said.push(format!("{lost:?}"));

    // A creation of a workspace, sent twice.
    let mut make_it = commit(&ws("made"), 0, edits(vec![("c", put("c\n"))]));
    make_it.base = Some(Base::Changeset(base));
    let made = repo.commit_files(make_it.clone()).await.unwrap();
    side.clock.set(12_000);
    assert_eq!(repo.commit_files(make_it.clone()).await.unwrap(), made);
    said.push(format!("{made:?}"));

    // Once the workspace moved on, the first call is a lost race.
    let next = repo
        .commit_files(commit(
            &default(),
            first.version,
            edits(vec![("d", put("d\n"))]),
        ))
        .await
        .unwrap();
    let lost = repo.commit_files(call).await.unwrap_err();
    is(
        &lost,
        &Error::Moved {
            now: Some(Workspace {
                head: Some(next.head),
                version: next.version,
            }),
        },
    );
    said.push(format!("{lost:?}"));
    said
}

#[test]
fn commit_files_sent_twice_gives_the_same_answer() {
    in_both_modes!(commit_twice);
}

/// The region `hr` over `people`, written by grace alone.
fn hr() -> Region {
    Region::new(RegionId::new("hr").unwrap(), path("people")).writing(["grace"])
}

/// A caller who does not write a region is refused its paths, and nothing is put there.
async fn commit_in_region<A: RepoApi>(side: &Side<A>) -> Vec<String> {
    let repo = &side.repo;
    let mut said = Vec::new();
    side.engine.set_region(&hr()).await.unwrap();
    let at = version(repo, &default()).await;
    let refused = repo
        .commit_files(commit(
            &default(),
            at,
            edits(vec![
                ("people/ada.txt", put("secret\n")),
                ("readme", put("hi\n")),
            ]),
        ))
        .await
        .unwrap_err();
    assert!(
        matches!(&refused, Error::Refused(Refusal::Changeset { index: 0, why, .. })
        if **why == ChangesetRefusal::NotWriter {
            path: path("people/ada.txt"),
            region: RegionId::new("hr").unwrap(),
        }),
        "{refused:?}"
    );
    said.push(format!("{refused:?}"));
    let ns = urd_store::Namespace::Region(RegionId::new("hr").unwrap());
    let held = side
        .engine
        .has_contents_in(&ns, &[ContentId::of(b"secret\n")])
        .await
        .unwrap();
    assert_eq!(held, vec![false]);

    // The paths outside are the caller's.
    let made = repo
        .commit_files(commit(&default(), at, edits(vec![("readme", put("hi\n"))])))
        .await
        .unwrap();
    assert_eq!(changeset(repo, made.head).await.author.name, "bob");
    said.push(format!("{made:?}"));
    said
}

#[test]
fn commit_files_refuses_a_path_of_a_region_the_caller_does_not_write() {
    in_both_modes!(commit_in_region, Some("bob"));
}

// ---------------------------------------------------------------------------------------
// Revert.

fn revert(workspace: &WorkspaceName, expected: u64, changeset: ChangesetId) -> Revert {
    Revert {
        workspace: workspace.clone(),
        expected,
        changeset,
        parent: None,
        author: None,
        land: None,
    }
}

/// The revert of the head: the tree of its parent again, with the message that says so.
async fn revert_at_head<A: RepoApi>(side: &Side<A>) -> Vec<String> {
    let repo = &side.repo;
    let mut said = Vec::new();
    let base = make(
        repo,
        &default(),
        &[],
        &[("a", Some(b"a\n")), ("b", Some(b"b\n"))],
        "base",
        0,
    )
    .await;
    let change = make(
        repo,
        &default(),
        &[base],
        &[("a", Some(b"a2\n")), ("b", None), ("c", Some(b"c\n"))],
        "change a, b and c\n\nwith a body",
        1,
    )
    .await;
    side.clock.set(3000);
    let mut call = revert(&default(), version(repo, &default()).await, change);
    call.author = Some(person("Grace"));
    let applied = repo.revert(call).await.unwrap();
    said.push(format!("{applied:?}"));
    none(&applied.merged);
    assert_eq!(
        now(repo, &default()).await.unwrap().head,
        Some(applied.head)
    );
    let made = changeset(repo, applied.head).await;
    assert_eq!(made.parents, vec![change]);
    assert_eq!(
        made.message,
        format!("Revert \"change a, b and c\"\n\nThis reverts changeset {change}.")
    );
    assert_eq!(made.author, person("Grace"));
    assert_eq!(
        made.author_time,
        Timestamp {
            millis: EPOCH_MILLIS + 3000,
            offset_minutes: 0
        }
    );
    assert_eq!(made.committer, None);
    assert!(made.change_id.is_some());
    none(&differing(repo, base, applied.head).await);

    // The author is the caller unless the call names one.
    let applied = repo
        .revert(revert(&default(), applied.version, applied.head))
        .await
        .unwrap();
    assert_eq!(
        changeset(repo, applied.head).await.author,
        Person {
            name: String::new(),
            email: String::new()
        }
    );
    none(&differing(repo, change, applied.head).await);
    said.push(format!("{applied:?}"));
    said
}

#[test]
fn revert_of_the_head_gives_the_tree_of_its_parent() {
    in_both_modes!(revert_at_head);
}

/// The revert of a changeset under later changes: of other files, taken whole; of the same
/// file elsewhere, merged; of the same lines, refused with the conflicts, having made
/// nothing.
async fn revert_under_later<A: RepoApi>(side: &Side<A>) -> Vec<String> {
    let repo = &side.repo;
    let mut said = Vec::new();
    let base = make(
        repo,
        &default(),
        &[],
        &[
            ("a", Some(numbered(&[]).as_bytes())),
            ("b", Some(b"b\n")),
            ("gone", Some(b"gone\n")),
        ],
        "base",
        0,
    )
    .await;
    let change = make(
        repo,
        &default(),
        &[base],
        &[
            ("a", Some(numbered(&[(2, "two")]).as_bytes())),
            ("gone", Some(b"changed\n")),
        ],
        "change a",
        1,
    )
    .await;
    // Later, disjoint: another file.
    let disjoint = make(
        repo,
        &default(),
        &[change],
        &[("b", Some(b"b2\n"))],
        "change b",
        2,
    )
    .await;
    let at = version(repo, &default()).await;
    let applied = repo.revert(revert(&default(), at, change)).await.unwrap();
    said.push(format!("{applied:?}"));
    none(&applied.merged);
    assert_eq!(file(repo, applied.head, "a").await, Some(numbered(&[])));
    assert_eq!(file(repo, applied.head, "b").await.as_deref(), Some("b2\n"));
    assert_eq!(
        file(repo, applied.head, "gone").await.as_deref(),
        Some("gone\n")
    );
    assert_eq!(
        differing(repo, disjoint, applied.head).await,
        vec!["a", "gone"]
    );

    // Later, the same file, other lines: merged.
    let later = make(
        repo,
        &ws("overlap"),
        &[change],
        &[("a", Some(numbered(&[(2, "two"), (8, "eight")]).as_bytes()))],
        "change a again",
        3,
    )
    .await;
    let at = version(repo, &ws("overlap")).await;
    let applied = repo
        .revert(revert(&ws("overlap"), at, change))
        .await
        .unwrap();
    said.push(format!("{applied:?}"));
    assert_eq!(
        applied.merged,
        vec![MergedFile {
            path: path("a"),
            settled: Vec::new()
        }]
    );
    assert_eq!(
        file(repo, applied.head, "a").await,
        Some(numbered(&[(8, "eight")]))
    );
    assert_eq!(changeset(repo, applied.head).await.parents, vec![later]);

    // Later, the same lines, and a file removed that the changeset changed: refused.
    let clash = make(
        repo,
        &ws("clash"),
        &[change],
        &[
            ("a", Some(numbered(&[(2, "deux")]).as_bytes())),
            ("gone", None),
        ],
        "clash",
        4,
    )
    .await;
    let at = version(repo, &ws("clash")).await;
    let refused = repo
        .revert(revert(&ws("clash"), at, change))
        .await
        .unwrap_err();
    is(
        &refused,
        &Error::Refused(Refusal::Conflicts {
            conflicts: vec![
                MergeConflict {
                    path: path("a"),
                    kind: MergeConflictKind::Content,
                },
                MergeConflict {
                    path: path("gone"),
                    kind: MergeConflictKind::Removed,
                },
            ],
            more: false,
        }),
    );
    said.push(format!("{refused:?}"));
    assert_eq!(
        now(repo, &ws("clash")).await,
        Some(Workspace {
            head: Some(clash),
            version: at
        })
    );
    said
}

#[test]
fn revert_under_later_changes_merges_disjoint_and_overlapping_files_and_refuses_conflicts() {
    in_both_modes!(revert_under_later);
}

/// Files both sides changed that a line merge can't merge: binary, of different kinds, of
/// too many lines; a directory where a file was.
async fn revert_hard_conflicts<A: RepoApi>(side: &Side<A>) -> Vec<String> {
    let repo = &side.repo;
    let mut said = Vec::new();
    let long: String = (0..100_001).fold(String::new(), |mut long, n| {
        writeln!(long, "{n}").unwrap();
        long
    });
    let longer = format!("first\n{}", &long[2..]);
    let longest = format!("{}last\n", &long[..long.len() - 7]);
    let base = make(
        repo,
        &default(),
        &[],
        &[
            ("bin", Some(b"\0one")),
            ("dir", Some(b"file\n")),
            ("long", Some(long.as_bytes())),
        ],
        "base",
        0,
    )
    .await;
    let change = make(
        repo,
        &default(),
        &[base],
        &[
            ("bin", Some(b"\0two")),
            ("dir", Some(b"file 2\n")),
            ("long", Some(longer.as_bytes())),
        ],
        "change",
        1,
    )
    .await;
    make(
        repo,
        &default(),
        &[change],
        &[
            ("bin", Some(b"\0three")),
            ("dir", None),
            ("dir/inside", Some(b"inside\n")),
            ("long", Some(longest.as_bytes())),
        ],
        "later",
        2,
    )
    .await;
    let at = version(repo, &default()).await;
    let refused = repo
        .revert(revert(&default(), at, change))
        .await
        .unwrap_err();
    is(
        &refused,
        &Error::Refused(Refusal::Conflicts {
            conflicts: vec![
                MergeConflict {
                    path: path("bin"),
                    kind: MergeConflictKind::Binary,
                },
                MergeConflict {
                    path: path("dir"),
                    kind: MergeConflictKind::Directory,
                },
                MergeConflict {
                    path: path("long"),
                    kind: MergeConflictKind::TooLarge,
                },
            ],
            more: false,
        }),
    );
    said.push(format!("{refused:?}"));
    said
}

#[test]
fn revert_refuses_binary_files_directories_and_files_too_long_to_merge() {
    in_both_modes!(revert_hard_conflicts);
}

/// The rules of the head's attributes file settle what the line merge leaves.
async fn revert_with_rules<A: RepoApi>(side: &Side<A>) -> Vec<String> {
    let repo = &side.repo;
    let mut said = Vec::new();
    let base = make(
        repo,
        &default(),
        &[],
        &[
            ("log.txt", Some(b"a\nB\n")),
            (".urdattributes", Some(b"*.txt union\n")),
        ],
        "base",
        0,
    )
    .await;
    let change = make(
        repo,
        &default(),
        &[base],
        &[("log.txt", Some(b"a\nb\n"))],
        "b",
        1,
    )
    .await;
    make(
        repo,
        &default(),
        &[change],
        &[("log.txt", Some(b"a\nb2\n"))],
        "b2",
        2,
    )
    .await;
    let at = version(repo, &default()).await;
    let applied = repo.revert(revert(&default(), at, change)).await.unwrap();
    said.push(format!("{applied:?}"));
    assert_eq!(
        applied.merged,
        vec![MergedFile {
            path: path("log.txt"),
            settled: vec![Settled {
                step: Step::Union,
                hunks: 1
            }],
        }]
    );
    assert_eq!(
        file(repo, applied.head, "log.txt").await.as_deref(),
        Some("a\nB\nb2\n")
    );

    // Without the rule, the same lines are a conflict.
    let plain = make(
        repo,
        &ws("plain"),
        &[change],
        &[(".urdattributes", None), ("log.txt", Some(b"a\nb2\n"))],
        "b2",
        3,
    )
    .await;
    let at = version(repo, &ws("plain")).await;
    let refused = repo
        .revert(revert(&ws("plain"), at, change))
        .await
        .unwrap_err();
    is(
        &refused,
        &Error::Refused(Refusal::Conflicts {
            conflicts: vec![MergeConflict {
                path: path("log.txt"),
                kind: MergeConflictKind::Content,
            }],
            more: false,
        }),
    );
    assert_eq!(now(repo, &ws("plain")).await.unwrap().head, Some(plain));
    said.push(format!("{refused:?}"));
    said
}

#[test]
fn revert_merges_by_the_rules_of_the_attributes_file_of_the_head() {
    in_both_modes!(revert_with_rules);
}

/// A merge reverted against its first parent, then its second; a parent it does not have.
async fn revert_merge<A: RepoApi>(side: &Side<A>) -> Vec<String> {
    let repo = &side.repo;
    let mut said = Vec::new();
    let base = make(
        repo,
        &default(),
        &[],
        &[("a", Some(b"a0\n")), ("b", Some(b"b0\n"))],
        "base",
        0,
    )
    .await;
    let left = make(
        repo,
        &ws("left"),
        &[base],
        &[("a", Some(b"a1\n"))],
        "left",
        1,
    )
    .await;
    let right = make(
        repo,
        &ws("right"),
        &[base],
        &[("b", Some(b"b1\n"))],
        "right",
        2,
    )
    .await;
    let merge = make(
        repo,
        &ws("left"),
        &[left, right],
        &[("b", Some(b"b1\n"))],
        "merge",
        3,
    )
    .await;

    let at = version(repo, &ws("left")).await;
    let against_first = repo.revert(revert(&ws("left"), at, merge)).await.unwrap();
    said.push(format!("{against_first:?}"));
    assert_eq!(
        file(repo, against_first.head, "a").await.as_deref(),
        Some("a1\n")
    );
    assert_eq!(
        file(repo, against_first.head, "b").await.as_deref(),
        Some("b0\n")
    );

    // Against the second parent, the merge brought `a`: undone, on the first revert.
    let mut second = revert(&ws("left"), against_first.version, merge);
    second.parent = Some(2);
    let against_second = repo.revert(second).await.unwrap();
    said.push(format!("{against_second:?}"));
    assert_eq!(
        file(repo, against_second.head, "a").await.as_deref(),
        Some("a0\n")
    );
    assert_eq!(
        file(repo, against_second.head, "b").await.as_deref(),
        Some("b0\n")
    );

    for parent in [0, 3] {
        let mut call = revert(&ws("left"), against_second.version, merge);
        call.parent = Some(parent);
        let refused = repo.revert(call).await.unwrap_err();
        is(
            &refused,
            &Error::Refused(Refusal::NoSuchParent {
                changeset: merge,
                parent,
                parents: 2,
            }),
        );
        said.push(format!("{refused:?}"));
    }

    let stranger = ChangesetId::from_hash(urd_types::Hash::of(
        urd_types::hash::Domain::Changeset,
        b"no one",
    ));
    let unknown = repo
        .revert(revert(&ws("left"), against_second.version, stranger))
        .await
        .unwrap_err();
    is(&unknown, &Error::Unknown(stranger));
    said.push(format!("{unknown:?}"));
    said
}

#[test]
fn revert_of_a_merge_against_its_first_and_second_parent() {
    in_both_modes!(revert_merge);
}

// ---------------------------------------------------------------------------------------
// Graft.

fn graft(workspace: &WorkspaceName, expected: u64, changeset: ChangesetId) -> Graft {
    Graft {
        workspace: workspace.clone(),
        expected,
        changeset,
        parent: None,
        land: None,
    }
}

/// A changeset grafted on another line: its changes, merged where the head changed the
/// file elsewhere; its author, time, message kept; the repository its committer; a new
/// change id; its origin in `extra`.
async fn graft_clean_and_merged<A: RepoApi>(side: &Side<A>) -> Vec<String> {
    let repo = &side.repo;
    let mut said = Vec::new();
    let base = make(
        repo,
        &default(),
        &[],
        &[("a", Some(numbered(&[]).as_bytes())), ("b", Some(b"b\n"))],
        "base",
        0,
    )
    .await;
    let mut fix = Changeset::new(
        person("Grace"),
        Timestamp {
            millis: EPOCH_MILLIS + 77,
            offset_minutes: -300,
        },
    );
    fix.parents = vec![base];
    "fix line 2\n\nas asked".clone_into(&mut fix.message);
    fix.change_id = Some(urd_types::id::ChangeId::from_bytes([7; 16]));
    let fixed = numbered(&[(2, "two")]);
    repo.put_contents(vec![fixed.as_bytes().to_vec()])
        .await
        .unwrap();
    fix.file_changes = FileChanges::Inline(BTreeMap::from([(
        path("a"),
        FileChange::Change {
            content: ContentId::of(fixed.as_bytes()),
            size: fixed.len() as u64,
            kind: FileKind::Regular,
            copy_from: None,
        },
    )]));
    let fix_id = repo
        .create_changesets(&ws("feature"), vec![fix.to_bytes()], 0)
        .await
        .unwrap()
        .head;
    let later = make(
        repo,
        &default(),
        &[base],
        &[
            ("a", Some(numbered(&[(8, "eight")]).as_bytes())),
            ("b", Some(b"b2\n")),
        ],
        "later",
        1,
    )
    .await;

    side.clock.set(4000);
    let at = version(repo, &default()).await;
    let applied = repo.graft(graft(&default(), at, fix_id)).await.unwrap();
    said.push(format!("{applied:?}"));
    assert_eq!(
        applied.merged,
        vec![MergedFile {
            path: path("a"),
            settled: Vec::new()
        }]
    );
    let made = changeset(repo, applied.head).await;
    assert_eq!(made.parents, vec![later]);
    assert_eq!(made.author, person("Grace"));
    assert_eq!(made.author_time, fix.author_time);
    assert_eq!(made.message, fix.message);
    assert_eq!(made.committer, Some(urd_engine::land::default_committer()));
    assert_eq!(
        made.commit_time,
        Some(Timestamp {
            millis: EPOCH_MILLIS + 4000,
            offset_minutes: 0
        })
    );
    assert!(made.change_id.is_some());
    assert_ne!(made.change_id, fix.change_id);
    assert_eq!(
        made.extra,
        BTreeMap::from([(GRAFT_FROM.to_owned(), fix_id.hash().as_bytes().to_vec())])
    );
    assert_eq!(
        file(repo, applied.head, "a").await,
        Some(numbered(&[(2, "two"), (8, "eight")]))
    );
    assert_eq!(file(repo, applied.head, "b").await.as_deref(), Some("b2\n"));

    // Grafted where nothing changed since its parent: taken whole.
    let at = repo
        .make_workspace(&ws("clean"), Some(base), None)
        .await
        .unwrap()
        .version;
    let clean = repo.graft(graft(&ws("clean"), at, fix_id)).await.unwrap();
    said.push(format!("{clean:?}"));
    none(&clean.merged);
    assert_eq!(changeset(repo, clean.head).await.parents, vec![base]);
    assert_eq!(file(repo, clean.head, "a").await, Some(fixed.clone()));
    assert_eq!(file(repo, clean.head, "b").await.as_deref(), Some("b\n"));

    // Grafted on no history, the file it changes is not there.
    let refused = repo.graft(graft(&ws("bare"), 0, fix_id)).await.unwrap_err();
    is(
        &refused,
        &Error::Refused(Refusal::Conflicts {
            conflicts: vec![MergeConflict {
                path: path("a"),
                kind: MergeConflictKind::Removed,
            }],
            more: false,
        }),
    );
    said.push(format!("{refused:?}"));
    said
}

#[test]
fn graft_applies_a_changeset_keeps_its_author_and_message_and_records_its_origin() {
    in_both_modes!(graft_clean_and_merged);
}

/// A graft whose lines clash with the head's, refused; a merge, refused unless the call
/// names its parent; a graft sent twice.
async fn graft_refusals<A: RepoApi>(side: &Side<A>) -> Vec<String> {
    let repo = &side.repo;
    let mut said = Vec::new();
    let base = make(
        repo,
        &default(),
        &[],
        &[("a", Some(numbered(&[]).as_bytes()))],
        "base",
        0,
    )
    .await;
    let fix = make(
        repo,
        &ws("feature"),
        &[base],
        &[("a", Some(numbered(&[(2, "two")]).as_bytes()))],
        "fix",
        1,
    )
    .await;
    let other = make(
        repo,
        &ws("other"),
        &[base],
        &[("b", Some(b"b\n"))],
        "other",
        2,
    )
    .await;
    let clash = make(
        repo,
        &default(),
        &[base],
        &[("a", Some(numbered(&[(2, "deux")]).as_bytes()))],
        "clash",
        3,
    )
    .await;
    let at = version(repo, &default()).await;
    let refused = repo.graft(graft(&default(), at, fix)).await.unwrap_err();
    is(
        &refused,
        &Error::Refused(Refusal::Conflicts {
            conflicts: vec![MergeConflict {
                path: path("a"),
                kind: MergeConflictKind::Content,
            }],
            more: false,
        }),
    );
    said.push(format!("{refused:?}"));
    assert_eq!(now(repo, &default()).await.unwrap().head, Some(clash));

    let merge = make(
        repo,
        &ws("feature"),
        &[fix, other],
        &[("b", Some(b"b\n"))],
        "merge",
        4,
    )
    .await;
    let at = version(repo, &ws("target")).await;
    let refused = repo
        .graft(graft(&ws("target"), at, merge))
        .await
        .unwrap_err();
    is(
        &refused,
        &Error::Refused(Refusal::MergeNeedsParent {
            changeset: merge,
            parents: 2,
        }),
    );
    said.push(format!("{refused:?}"));

    // Against its first parent, a merge brings the second's changes.
    let mut call = graft(&ws("target"), at, merge);
    call.parent = Some(1);
    side.clock.set(6000);
    let applied = repo.graft(call.clone()).await.unwrap();
    said.push(format!("{applied:?}"));
    assert_eq!(file(repo, applied.head, "b").await.as_deref(), Some("b\n"));
    assert_eq!(file(repo, applied.head, "a").await, None);

    // Sent twice, at another time.
    side.clock.set(7000);
    assert_eq!(repo.graft(call).await.unwrap(), applied);
    let mut beyond = graft(&ws("target"), applied.version, merge);
    beyond.parent = Some(3);
    let refused = repo.graft(beyond).await.unwrap_err();
    is(
        &refused,
        &Error::Refused(Refusal::NoSuchParent {
            changeset: merge,
            parent: 3,
            parents: 2,
        }),
    );
    said.push(format!("{refused:?}"));
    said
}

#[test]
fn graft_refuses_conflicts_and_a_merge_without_its_parent_and_answers_twice_the_same() {
    in_both_modes!(graft_refusals);
}

/// A revert sent twice answers as it did, its merged files too.
async fn revert_twice<A: RepoApi>(side: &Side<A>) -> Vec<String> {
    let repo = &side.repo;
    let base = make(
        repo,
        &default(),
        &[],
        &[("a", Some(numbered(&[]).as_bytes()))],
        "base",
        0,
    )
    .await;
    let change = make(
        repo,
        &default(),
        &[base],
        &[("a", Some(numbered(&[(2, "two")]).as_bytes()))],
        "two",
        1,
    )
    .await;
    make(
        repo,
        &default(),
        &[change],
        &[("a", Some(numbered(&[(2, "two"), (8, "eight")]).as_bytes()))],
        "eight",
        2,
    )
    .await;
    let at = version(repo, &default()).await;
    side.clock.set(8000);
    let first = repo.revert(revert(&default(), at, change)).await.unwrap();
    side.clock.set(8500);
    let again: Applied = repo.revert(revert(&default(), at, change)).await.unwrap();
    assert_eq!(again, first);
    assert_eq!(first.merged.len(), 1);
    vec![format!("{first:?}")]
}

#[test]
fn revert_sent_twice_gives_the_same_answer() {
    in_both_modes!(revert_twice);
}

/// More conflicts than a refusal names: the first ones, and that more follow.
async fn many_conflicts<A: RepoApi>(side: &Side<A>) -> Vec<String> {
    let repo = &side.repo;
    let count = MAX_CONFLICTS + 2;
    let names: Vec<String> = (0..count).map(|n| format!("f{n:05}")).collect();
    let changes = |tag: &str| {
        let mut list = BTreeMap::new();
        for name in &names {
            list.insert(path(name), format!("{name} {tag}\n").into_bytes());
        }
        list
    };
    let (base_files, change_files, later_files) =
        (changes("base"), changes("change"), changes("later"));
    let mut heads = Vec::new();
    for files in [&base_files, &change_files, &later_files] {
        side.engine
            .put_contents(files.values().cloned().collect())
            .await
            .unwrap();
        let mut built = Vec::new();
        let mut builder = urd_types::changeset::FileChangesBuilder::new(
            &heads,
            |node: urd_types::shard::NewObject| built.push(node),
        );
        for (file, bytes) in files {
            builder
                .push(
                    file.clone(),
                    FileChange::Change {
                        content: ContentId::of(bytes),
                        size: bytes.len() as u64,
                        kind: FileKind::Regular,
                        copy_from: None,
                    },
                )
                .unwrap();
        }
        let file_changes = builder.finish().unwrap().file_changes;
        if !built.is_empty() {
            side.engine
                .put_change_lists(built.into_iter().map(|node| node.bytes).collect())
                .await
                .unwrap();
        }
        let mut changeset = Changeset::new(
            person("Ada"),
            Timestamp {
                millis: EPOCH_MILLIS,
                offset_minutes: 0,
            },
        );
        changeset.parents = heads.clone();
        changeset.file_changes = file_changes;
        let expected = version(&*side.engine, &default()).await;
        let head = side
            .engine
            .create_changesets(&default(), vec![changeset.to_bytes()], expected)
            .await
            .unwrap()
            .head;
        heads = vec![head];
    }
    let at = version(repo, &default()).await;
    let change = changeset(repo, heads[0]).await.parents[0];
    let refused = repo
        .revert(revert(&default(), at, change))
        .await
        .unwrap_err();
    let Error::Refused(Refusal::Conflicts { conflicts, more }) = &refused else {
        panic!("{refused:?}");
    };
    assert!(more);
    assert_eq!(conflicts.len(), MAX_CONFLICTS);
    assert_eq!(
        conflicts[0],
        MergeConflict {
            path: path("f00000"),
            kind: MergeConflictKind::Content
        }
    );
    vec![format!("{} conflicts, more: {more}", conflicts.len())]
}

#[test]
fn a_refusal_names_the_first_conflicts_and_says_more_follow() {
    in_both_modes!(many_conflicts);
}

// ---------------------------------------------------------------------------------------
// Landing in the same call.

fn main_ref() -> RefName {
    RefName::new("main").unwrap()
}

/// The changeset a call made lands onto the ref the call names, in the same call: as it
/// is onto a ref that did not move, rebased onto one that did, committed then by the
/// repository; the answer holds what landed, and the workspace is where the land left it.
async fn lands_in_the_same_call<A: RepoApi>(side: &Side<A>) -> Vec<String> {
    let repo = &side.repo;
    let mut said = Vec::new();
    let base = make(
        repo,
        &default(),
        &[],
        &[("a", Some(b"a\n")), ("b", Some(b"b\n"))],
        "base",
        0,
    )
    .await;
    repo.make_ref(&main_ref(), base, RefRules::default())
        .await
        .unwrap();

    // A bot's files on a new workspace from main, landed as they are: main moves to them.
    side.clock.set(1000);
    let mut call = commit(&ws("bot"), 0, edits(vec![("c", put("c\n"))]));
    call.base = Some(Base::Ref(main_ref()));
    call.land = Some(main_ref());
    let made = repo.commit_files(call).await.unwrap();
    said.push(format!("{made:?}"));
    let landed = made.landed.clone().expect("the call lands");
    assert_eq!(landed.landed, vec![(made.head, made.head)]);
    assert_eq!(landed.before.head, base);
    assert_eq!(landed.after.head, made.head);
    assert_eq!(
        repo.reference(&main_ref())
            .await
            .unwrap()
            .map(|now| now.head),
        Some(made.head)
    );
    assert_eq!(now(repo, &ws("bot")).await, Some(landed.workspace));
    assert_ne!(landed.workspace.version, made.version);
    // Taken as it is: the changeset made, with no committer.
    assert_eq!(changeset(repo, made.head).await.committer, None);

    // A commit on a workspace still at the base, landed rebased onto main's head: the
    // changeset landed is committed by the repository.
    side.clock.set(2000);
    let info = repo
        .make_workspace(&ws("w"), Some(base), None)
        .await
        .unwrap();
    let mut call = commit(&ws("w"), info.version, edits(vec![("b", put("bee\n"))]));
    call.land = Some(main_ref());
    let edited = repo.commit_files(call).await.unwrap();
    said.push(format!("{edited:?}"));
    let rebased = edited.landed.clone().expect("the call lands");
    assert_eq!(rebased.landed.len(), 1);
    assert_eq!(rebased.landed[0].0, edited.head);
    let tip = rebased.landed[0].1;
    assert_ne!(tip, edited.head);
    assert_eq!(rebased.after.head, tip);
    assert_eq!(rebased.workspace.head, Some(tip));
    let landed_one = changeset(repo, tip).await;
    assert_eq!(landed_one.parents, vec![made.head]);
    assert_eq!(
        landed_one.committer,
        Some(urd_engine::land::default_committer())
    );
    assert_eq!(file(repo, tip, "b").await.as_deref(), Some("bee\n"));
    assert_eq!(file(repo, tip, "c").await.as_deref(), Some("c\n"));

    // A revert of the bot's changeset from its workspace, landed onto main, which moved
    // past it: rebased, main loses the file.
    side.clock.set(3000);
    let bot = version(repo, &ws("bot")).await;
    let mut call = revert(&ws("bot"), bot, made.head);
    call.land = Some(main_ref());
    let reverted = repo.revert(call).await.unwrap();
    said.push(format!("{reverted:?}"));
    let landed = reverted.landed.clone().expect("the call lands");
    let head = landed.after.head;
    assert_eq!(landed.landed[0].0, reverted.head);
    assert_eq!(changeset(repo, head).await.parents, vec![tip]);
    assert_eq!(file(repo, head, "c").await, None);
    assert_eq!(file(repo, head, "b").await.as_deref(), Some("bee\n"));

    // A graft of the edit of `b` onto a new line of its own, from the base, landed onto
    // a ref of its own that is at the base: as it is.
    side.clock.set(4000);
    repo.make_ref(&RefName::new("release").unwrap(), base, RefRules::default())
        .await
        .unwrap();
    let info = repo
        .make_workspace(&ws("hotfix"), Some(base), None)
        .await
        .unwrap();
    let mut call = graft(&ws("hotfix"), info.version, tip);
    call.land = Some(RefName::new("release").unwrap());
    let grafted = repo.graft(call).await.unwrap();
    said.push(format!("{grafted:?}"));
    let landed = grafted.landed.clone().expect("the call lands");
    assert_eq!(landed.landed, vec![(grafted.head, grafted.head)]);
    let one = changeset(repo, grafted.head).await;
    assert_eq!(one.committer, Some(urd_engine::land::default_committer()));
    assert_eq!(
        file(repo, grafted.head, "b").await.as_deref(),
        Some("bee\n")
    );
    said
}

#[test]
fn a_changeset_made_lands_in_the_same_call_as_it_is_or_rebased() {
    in_both_modes!(lands_in_the_same_call);
}

/// A land the repository refuses answers with the land's refusal, and the workspace keeps
/// the changeset made; a land onto a ref that is not there is refused before anything is
/// made; a call that landed, sent again, answers as it did; one whose land was refused,
/// sent again, makes nothing new and tries the land again.
async fn land_refused<A: RepoApi>(side: &Side<A>) -> Vec<String> {
    let repo = &side.repo;
    let mut said = Vec::new();
    let base = make(repo, &default(), &[], &[("a", Some(b"a\n"))], "base", 0).await;
    repo.make_ref(&main_ref(), base, RefRules::default())
        .await
        .unwrap();
    side.clock.set(1000);
    let first = repo
        .make_workspace(&ws("one"), Some(base), None)
        .await
        .unwrap();
    let mut call = commit(&ws("one"), first.version, edits(vec![("a", put("one\n"))]));
    call.land = Some(main_ref());
    let landed = repo.commit_files(call.clone()).await.unwrap();
    said.push(format!("{landed:?}"));
    let main_now = landed.landed.clone().expect("the call lands").after;

    // Sent again after its land: the same answer, and nothing moves.
    let again = repo.commit_files(call).await.unwrap();
    assert_eq!(again, landed);
    assert_eq!(
        repo.reference(&main_ref()).await.unwrap(),
        Some(main_now.clone())
    );

    // The same file changed on another workspace from the base: the land is refused as
    // a conflict, and the workspace keeps its new changeset.
    side.clock.set(2000);
    let second = repo
        .make_workspace(&ws("two"), Some(base), None)
        .await
        .unwrap();
    let mut call = commit(&ws("two"), second.version, edits(vec![("a", put("two\n"))]));
    call.land = Some(main_ref());
    let refused = repo.commit_files(call.clone()).await.unwrap_err();
    said.push(format!("{refused:?}"));
    let Error::Refused(Refusal::Land(why)) = &refused else {
        panic!("{refused:?}");
    };
    let urd_engine::LandRefusal::Conflicts(conflicts) = why.as_ref() else {
        panic!("{why:?}");
    };
    assert_eq!(conflicts.len(), 1);
    assert_eq!(conflicts[0].path, path("a"));
    let kept = now(repo, &ws("two")).await.unwrap();
    assert_ne!(kept.version, second.version);
    let made = kept.head.unwrap();
    assert_eq!(changeset(repo, made).await.parents, vec![base]);
    assert_eq!(file(repo, made, "a").await.as_deref(), Some("two\n"));
    assert_eq!(
        repo.reference(&main_ref()).await.unwrap(),
        Some(main_now.clone())
    );
    // Sent again: nothing new is made, and the land is refused again.
    let again = repo.commit_files(call).await.unwrap_err();
    is(&again, &refused);
    assert_eq!(now(repo, &ws("two")).await, Some(kept));

    // A ref that is not there: refused before anything is made.
    let mut call = revert(&ws("two"), kept.version, made);
    call.land = Some(RefName::new("nowhere").unwrap());
    let missing = repo.revert(call).await.unwrap_err();
    said.push(format!("{missing:?}"));
    is(&missing, &Error::RefMoved { now: None });
    assert_eq!(now(repo, &ws("two")).await, Some(kept));
    let mut call = graft(&ws("three"), 0, made);
    call.land = Some(RefName::new("nowhere").unwrap());
    let missing = repo.graft(call).await.unwrap_err();
    is(&missing, &Error::RefMoved { now: None });
    assert_eq!(now(repo, &ws("three")).await, None);
    said
}

#[test]
fn a_refused_land_keeps_the_changeset_made_and_a_missing_ref_makes_nothing() {
    in_both_modes!(land_refused);
}

#[test]
fn a_land_in_the_same_call_is_told_to_the_watch_of_its_ref() {
    run(async {
        let env = RealEnv::new();
        let repo = Repo::new(Frozen(env.clone())).await;
        let stores = Stores::new(vec![("mono", Arc::clone(&repo.engine), MemObjects::new())]);
        let server = Server::with_router(&env, urd_rpc::router(stores)).await;
        let client = server.client(&env, "mono");
        let base = make(&client, &default(), &[], &[("a", Some(b"a\n"))], "base", 0).await;
        client
            .make_ref(&main_ref(), base, RefRules::default())
            .await
            .unwrap();
        // A changeset of another line, to graft.
        client
            .make_workspace(&ws("side"), Some(base), None)
            .await
            .unwrap();
        let other = make(
            &client,
            &ws("side"),
            &[base],
            &[("c", Some(b"c\n"))],
            "c",
            1,
        )
        .await;
        let mut watch = client.watch_refs(&[main_ref()]).await.unwrap();
        while !watch.next().await.unwrap().unwrap().current {}

        let mut call = commit(&ws("bot"), 0, edits(vec![("b", put("b\n"))]));
        call.base = Some(Base::Ref(main_ref()));
        call.land = Some(main_ref());
        let made = client.commit_files(call).await.unwrap();
        let mut call = revert(
            &ws("bot"),
            made.landed.unwrap().workspace.version,
            made.head,
        );
        call.land = Some(main_ref());
        let reverted = client.revert(call).await.unwrap();
        let info = client
            .make_workspace(&ws("pick"), Some(base), None)
            .await
            .unwrap();
        let mut call = graft(&ws("pick"), info.version, other);
        call.land = Some(main_ref());
        let grafted = client.graft(call).await.unwrap();

        let mut seen = Vec::new();
        while seen.len() < 3 {
            let part = watch.next().await.unwrap().unwrap();
            for (moved, now) in part.refs {
                assert_eq!(moved, main_ref());
                seen.push(now.unwrap().head);
            }
        }
        let tips: Vec<ChangesetId> = [&reverted.landed, &grafted.landed]
            .into_iter()
            .map(|landed| landed.as_ref().unwrap().after.head)
            .collect();
        assert_eq!(seen, [made.head, tips[0], tips[1]]);
        drop(watch);
        server.stop().await;
    });
}
