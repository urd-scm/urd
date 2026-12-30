//! What a status costs once the cache knows the working copy level with the base, in the
//! simulation, from the trace and from the directories of the base it lists: one listing of
//! each directory with the metadata of its entries, no other metadata of a file, no file
//! read but the ignore files, nothing of the base listed, nothing written. And where the
//! working copy or the base changed, the base listed there only, with the answer of a status
//! with no cache.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use crate::support;

use std::convert::Infallible;
use std::sync::Mutex;
use std::time::Duration;

use urd_env::sim::SimBuilder;
use urd_types::changeset::FileKind;
use urd_types::path::{Name, RepoPath};
use urd_wc::ignore::Patterns;
use urd_wc::{
    BaseEntry, BaseTree, Change, ExcludeNothing, FileState, GitRules, MemBase, ProblemKind,
    StatCache, Status, Token,
};

use support::{Machine, Wc, added, file, modified, p, removed, sim_wc};

/// A base that says which of its directories a status listed, and gives tokens or not.
struct Counted {
    base: MemBase,
    tokens: bool,
    listed: Mutex<Vec<String>>,
}

impl Counted {
    fn new(base: MemBase) -> Self {
        Self {
            base,
            tokens: true,
            listed: Mutex::default(),
        }
    }

    /// The directories listed since the last call, in the order of paths: `""` for the root.
    fn listed(&self) -> Vec<String> {
        let mut listed = std::mem::take(&mut *self.listed.lock().unwrap());
        listed.sort();
        listed
    }
}

impl BaseTree for Counted {
    type Error = Infallible;

    async fn list(
        &self,
        dir: Option<&RepoPath>,
        token: Option<&Token>,
    ) -> Result<Vec<(Name, BaseEntry)>, Infallible> {
        let name = dir.map_or_else(String::new, |dir| dir.as_str().to_owned());
        self.listed.lock().unwrap().push(name);
        let entries = self.base.list(dir, token).await?;
        Ok(entries
            .into_iter()
            .map(|(name, entry)| match entry {
                BaseEntry::Dir(_) if !self.tokens => (name, BaseEntry::Dir(None)),
                entry => (name, entry),
            })
            .collect())
    }

    async fn root_token(&self) -> Result<Option<Token>, Infallible> {
        if self.tokens {
            self.base.root_token().await
        } else {
            Ok(None)
        }
    }
}

/// The files of the working copy here: `DIRS` directories of four files, two files at the
/// root, and an ignore file at the root that leaves out `*.log`.
const DIRS: usize = 8;

fn names() -> Vec<String> {
    let mut names: Vec<String> = (0..DIRS)
        .flat_map(|d| (0..4).map(move |f| format!("d{d}/f{f}")))
        .collect();
    names.extend(["top".to_owned(), "zz".to_owned(), ".urdignore".to_owned()]);
    names
}

/// What the file `name` holds at first.
fn content(name: &str) -> Vec<u8> {
    if name == ".urdignore" {
        b"*.log\n".to_vec()
    } else {
        name.as_bytes().to_vec()
    }
}

/// The base of the working copy as it was written.
fn first_base() -> MemBase {
    support::base(
        &names()
            .iter()
            .map(|name| (name.as_str(), file(&content(name))))
            .collect::<Vec<_>>(),
    )
}

/// A working copy of [`names`], written long ago, with a file the ignore file leaves out.
async fn written(wc: &Wc<urd_env::sim::SimEnv>) {
    for name in names() {
        wc.write(&name, &content(&name));
    }
    wc.write("d0/left.log", b"left out");
    wc.settle().await;
}

/// A status of `wc` against `base`, recording it as the head if `head`.
async fn status(
    wc: &Wc<urd_env::sim::SimEnv>,
    base: &Counted,
    cache: &mut StatCache,
    head: bool,
) -> Status {
    let options = if head {
        wc.options.clone().against_head()
    } else {
        wc.options.clone()
    };
    urd_wc::status(&wc.env, &wc.root, base, &ExcludeNothing, cache, &options)
        .await
        .unwrap()
}

/// The disk events of the trace of `machine` from `from` on, their paths with `/`, but the
/// making of the working copy's root, which each script of the machine does first.
fn events(machine: &Machine, from: usize) -> Vec<String> {
    machine.sim.trace().events()[from..]
        .iter()
        .map(|event| event.detail.replace('\\', "/"))
        .filter(|event| !event.starts_with("create_dir_all /wc "))
        .collect()
}

fn count(events: &[String], start: &str) -> usize {
    events
        .iter()
        .filter(|event| event.starts_with(start))
        .count()
}

#[test]
fn a_status_of_settled_files_with_a_warm_cache_lists_nothing_of_the_base_and_writes_nothing() {
    let mut machine = Machine::new(SimBuilder::new(1));
    let mut cache = machine.run(|env| async move {
        let wc = sim_wc(env);
        written(&wc).await;
        let base = Counted::new(first_base());
        let mut cache = StatCache::new();
        let first = status(&wc, &base, &mut cache, true).await;
        assert_eq!(first.changes, []);
        assert_eq!(base.listed().len(), DIRS + 1);
        assert!(cache.worth_saving());
        cache
    });
    for round in 0..2 {
        let start = machine.sim.trace().events().len();
        let warm = cache;
        let (found, listed, after) = machine.run(move |env| async move {
            let wc = sim_wc(env);
            let base = Counted::new(first_base());
            let mut cache = warm;
            let found = status(&wc, &base, &mut cache, true).await;
            (found, base.listed(), cache)
        });
        cache = after;
        assert_eq!(found.changes, [], "{round}");
        assert_eq!(
            listed,
            Vec::<String>::new(),
            "{round}: no listing of the base"
        );
        assert!(!cache.worth_saving(), "{round}");
        let stats = found.stats;
        assert_eq!(stats.level, DIRS as u64 + 1, "{round}: {stats:?}");
        assert_eq!(stats.base_dirs, 0, "{stats:?}");
        assert_eq!(stats.trusted, names().len() as u64 - 1, "{stats:?}");
        assert_eq!((stats.read, stats.ignore_files), (1, 1), "{stats:?}");
        assert_eq!(stats.excluded, 1, "{stats:?}");
        let events = events(&machine, start);
        // One listing per directory, with the metadata of its entries.
        assert_eq!(
            count(&events, "read_dir_with_metadata "),
            DIRS + 1,
            "{events:#?}"
        );
        assert_eq!(count(&events, "read_dir "), 0, "{events:#?}");
        // No metadata of a file outside a listing: only of the directories themselves, and
        // of the ignore file as it is read.
        let metadata: Vec<&String> = events
            .iter()
            .filter(|event| event.starts_with("metadata "))
            .filter(|event| !event.starts_with("metadata /wc/.urdignore "))
            .collect();
        assert_eq!(metadata.len(), DIRS + 1, "{metadata:#?}");
        assert!(
            metadata
                .iter()
                .all(|event| event.starts_with("metadata /wc ")
                    || event.starts_with("metadata /wc/d")),
            "{metadata:#?}"
        );
        // No file read but the ignore file.
        let opened: Vec<&String> = events.iter().filter(|e| e.starts_with("open ")).collect();
        assert_eq!(opened.len(), 1, "{opened:#?}");
        assert!(opened[0].starts_with("open /wc/.urdignore "), "{opened:#?}");
        // Nothing written.
        for word in [
            "write ",
            "set_len ",
            "sync",
            "rename ",
            "remove_",
            "create_dir",
        ] {
            assert_eq!(count(&events, word), 0, "{word}: {events:#?}");
        }
    }
}

/// The working copy of [`names`] with two files of each of `d1` to `d5` edited, settled.
async fn edited(wc: &Wc<urd_env::sim::SimEnv>) {
    for d in 1..=5 {
        for f in 0..2 {
            wc.write(&format!("d{d}/f{f}"), format!("edited {d} {f}").as_bytes());
        }
    }
    wc.settle().await;
}

/// The base of [`names`] with the ten files of [`edited`] committed.
fn committed() -> MemBase {
    let mut base = first_base();
    for d in 1..=5 {
        for f in 0..2 {
            let name = format!("d{d}/f{f}");
            base.insert(p(&name), file(format!("edited {d} {f}").as_bytes()))
                .unwrap();
        }
    }
    base
}

#[test]
fn ten_files_edited_in_five_directories_list_those_five_and_after_their_commit_the_root_too() {
    let mut machine = Machine::new(SimBuilder::new(2));
    let found = machine.run(|env| async move {
        let wc = sim_wc(env);
        written(&wc).await;
        let (before, after) = (Counted::new(first_base()), Counted::new(committed()));
        let mut cache = StatCache::new();
        status(&wc, &before, &mut cache, true).await;
        assert_eq!(before.listed().len(), DIRS + 1);
        status(&wc, &before, &mut cache, true).await;
        assert_eq!(before.listed(), Vec::<String>::new());
        edited(&wc).await;
        let mut found = Vec::new();
        for base in [&before, &before, &after, &after] {
            let status = status(&wc, base, &mut cache, true).await;
            let fresh = status_without_cache(&wc, &base.base).await;
            assert_eq!(status.changes, fresh.changes);
            found.push((status.changes.len(), base.listed()));
        }
        found
    });
    let five: Vec<String> = (1..=5).map(|d| format!("d{d}")).collect();
    let mut six = vec![String::new()];
    six.extend(five.iter().cloned());
    assert_eq!(
        found,
        [
            // The root is level: only the five directories edited are listed, each time.
            (10, five.clone()),
            (10, five),
            // After their commit, the root and the five, whose tokens changed; then nothing.
            (0, six),
            (0, Vec::new()),
        ]
    );
}

/// A status of `wc` against `base` with no cache.
async fn status_without_cache(wc: &Wc<urd_env::sim::SimEnv>, base: &MemBase) -> Status {
    wc.status(base, &ExcludeNothing, &mut StatCache::new())
        .await
}

/// The base of [`names`] where `d3/f0` holds other bytes, and `d6/new/x` is a new file.
fn another() -> MemBase {
    let mut base = first_base();
    base.insert(p("d3/f0"), file(b"other")).unwrap();
    base.insert(p("d6/new/x"), file(b"x")).unwrap();
    base
}

#[test]
fn a_status_against_another_base_lists_it_only_where_tokens_differ_and_records_nothing() {
    let mut machine = Machine::new(SimBuilder::new(3));
    let found = machine.run(|env| async move {
        let wc = sim_wc(env);
        written(&wc).await;
        let (head, other) = (Counted::new(first_base()), Counted::new(another()));
        let mut cache = StatCache::new();
        status(&wc, &head, &mut cache, true).await;
        assert_eq!(head.listed().len(), DIRS + 1);
        status(&wc, &head, &mut cache, true).await;
        assert_eq!(head.listed(), Vec::<String>::new());
        let against = status(&wc, &other, &mut cache, false).await;
        let fresh = status_without_cache(&wc, &another()).await;
        assert_eq!(against.changes, fresh.changes);
        let listed_other = other.listed();
        // Against the head again: nothing more listed than before.
        let again = status(&wc, &head, &mut cache, true).await;
        (against.changes, listed_other, again.changes, head.listed())
    });
    let (against, listed_other, again, listed_head) = found;
    assert_eq!(
        against,
        [
            modified("d3/f0", file(b"other"), file(b"d3/f0")),
            Change::Removed {
                path: p("d6/new/x"),
                was: file(b"x"),
            },
        ]
    );
    // Its root, and the two directories whose tokens differ, and the one only it has.
    assert_eq!(listed_other, ["", "d3", "d6", "d6/new"]);
    assert_eq!(again, []);
    assert_eq!(listed_head, Vec::<String>::new());
}

#[test]
fn a_base_that_gives_no_tokens_is_listed_whole_and_answers_the_same() {
    let mut machine = Machine::new(SimBuilder::new(4));
    machine.run(|env| async move {
        let wc = sim_wc(env);
        written(&wc).await;
        let mut base = Counted::new(first_base());
        base.tokens = false;
        let mut cache = StatCache::new();
        for _ in 0..2 {
            let found = status(&wc, &base, &mut cache, true).await;
            assert_eq!(found.changes, []);
            assert_eq!(base.listed().len(), DIRS + 1);
            assert_eq!(found.stats.level, 0);
        }
    });
}

#[test]
fn a_status_that_gains_only_tokens_is_worth_one_save_and_the_next_none() {
    let mut machine = Machine::new(SimBuilder::new(5));
    machine.run(|env| async move {
        let wc = sim_wc(env);
        written(&wc).await;
        let base = Counted::new(first_base());
        let mut cache = StatCache::new();
        // Not against the head: entries, no token.
        status(&wc, &base, &mut cache, false).await;
        assert!(cache.worth_saving(), "settled entries");
        status(&wc, &base, &mut cache, false).await;
        assert!(!cache.worth_saving(), "nothing new");
        // Against the head: the same entries, and the tokens.
        let found = status(&wc, &base, &mut cache, true).await;
        assert_eq!(found.stats.level, 0);
        assert!(cache.worth_saving(), "tokens gained");
        let found = status(&wc, &base, &mut cache, true).await;
        assert_eq!(found.stats.level, DIRS as u64 + 1);
        assert!(!cache.worth_saving(), "nothing new");
    });
}

/// After a status that found the working copy level with the base, and recorded it, `edit`
/// changes it: what the next status says, against what a status with no cache says.
fn after_level<F>(builder: SimBuilder, edit: F) -> [Status; 3]
where
    F: FnOnce(&Wc<urd_env::sim::SimEnv>) + 'static,
{
    let mut machine = Machine::new(builder);
    machine.run(move |env| async move {
        let wc = sim_wc(env);
        written(&wc).await;
        let base = Counted::new(first_base());
        let mut cache = StatCache::new();
        status(&wc, &base, &mut cache, true).await;
        let level = status(&wc, &base, &mut cache, true).await;
        assert_eq!(level.stats.level, DIRS as u64 + 1);
        edit(&wc);
        // The next status, and the one after it, which takes what the next recorded.
        let found = status(&wc, &base, &mut cache, true).await;
        let again = status(&wc, &base, &mut cache, true).await;
        let fresh = status_without_cache(&wc, &first_base()).await;
        [found, again, fresh]
    })
}

/// An edit of the working copy.
type Edit = Box<dyn FnOnce(&Wc<urd_env::sim::SimEnv>)>;

#[test]
fn a_directory_level_before_is_judged_again_after_any_change_of_its_own() {
    let exe = FileState::of(b"d2/f1", FileKind::Executable);
    let cases: Vec<(&str, Edit, Vec<Change>)> = vec![
        (
            "the executable bit alone",
            Box::new(|wc| wc.set_executable("d2/f1", true)),
            vec![modified("d2/f1", file(b"d2/f1"), exe)],
        ),
        (
            "a new name",
            Box::new(|wc| wc.write("d2/new", b"new")),
            vec![added("d2/new", file(b"new"))],
        ),
        (
            "a new name in a new directory",
            Box::new(|wc| wc.write("d2/sub/new", b"new")),
            vec![added("d2/sub/new", file(b"new"))],
        ),
        (
            "a file of the base gone",
            Box::new(|wc| wc.remove("d2/f1")),
            vec![removed("d2/f1", file(b"d2/f1"))],
        ),
        (
            "a file that became a directory",
            Box::new(|wc| {
                wc.remove("d2/f1");
                wc.write("d2/f1/inside", b"inside");
            }),
            vec![
                removed("d2/f1", file(b"d2/f1")),
                added("d2/f1/inside", file(b"inside")),
            ],
        ),
        (
            "a directory that became a file",
            Box::new(|wc| {
                wc.remove_tree("d2");
                wc.write("d2", b"d2");
            }),
            (0..4)
                .map(|f| removed(&format!("d2/f{f}"), file(format!("d2/f{f}").as_bytes())))
                .chain([added("d2", file(b"d2"))])
                .collect(),
        ),
        (
            "the ignore file rewritten",
            Box::new(|wc| wc.write(".urdignore", b"*.txt\n")),
            vec![
                modified(".urdignore", file(b"*.log\n"), file(b"*.txt\n")),
                added("d0/left.log", file(b"left out")),
            ],
        ),
        (
            "a file written again, as it was",
            Box::new(|wc| wc.write("d2/f1", b"d2/f1")),
            vec![],
        ),
    ];
    for (what, edit, expected) in cases {
        let builder = SimBuilder::new(6).mtime_granularity(Duration::from_secs(1));
        let [found, again, fresh] = after_level(builder, edit);
        let mut expected = expected;
        expected.sort_by(|a, b| a.path().cmp(b.path()));
        assert_eq!(found.changes, expected, "{what}");
        assert_eq!(again.changes, expected, "{what}: the status after");
        assert_eq!(fresh.changes, expected, "{what}: with no cache");
    }
}

/// A level directory whose ignore file is written again as it was is judged again, as for
/// any other file of it: the ignore file holds what was recorded, but no longer looks as it
/// did. The status after takes what it recorded.
#[test]
fn a_level_directory_whose_ignore_file_is_written_again_as_it_was_is_judged_again() {
    let builder = SimBuilder::new(6).mtime_granularity(Duration::from_secs(1));
    let [found, again, fresh] = after_level(builder, |wc| wc.write(".urdignore", b"*.log\n"));
    for status in [&found, &again, &fresh] {
        assert!(status.changes.is_empty(), "{:?}", status.changes);
    }
    // Every directory but the root, which holds the ignore file.
    assert_eq!(found.stats.level, DIRS as u64, "{:?}", found.stats);
    assert_eq!(again.stats.level, DIRS as u64 + 1, "{:?}", again.stats);
}

/// A directory of the base that the ignore files leave out leaves out every name below it
/// that the base lacks, when its parent is level again as when its parent is judged.
#[test]
fn below_a_level_directory_a_directory_of_the_base_left_out_keeps_new_names_out() {
    let mut machine = Machine::new(SimBuilder::new(9));
    let (found, fresh, level) = machine.run(|env| async move {
        let wc = sim_wc(env);
        let files: [(&str, &[u8]); 3] = [
            (".urdignore", b"logs/\n"),
            ("logs/kept", b"kept"),
            ("src/a", b"a"),
        ];
        for (path, bytes) in files {
            wc.write(path, bytes);
        }
        wc.settle().await;
        let base = Counted::new(support::base(
            &files.map(|(path, bytes)| (path, file(bytes))),
        ));
        let mut cache = StatCache::new();
        status(&wc, &base, &mut cache, true).await;
        let level = status(&wc, &base, &mut cache, true).await.stats.level;
        wc.write("logs/new", b"new");
        wc.write("src/new", b"new");
        let found = status(&wc, &base, &mut cache, true).await;
        let fresh = status_without_cache(&wc, &base.base).await;
        (found, fresh, level)
    });
    // The root, `logs` and `src`, all level.
    assert_eq!(level, 3);
    let expected = [added("src/new", file(b"new"))];
    assert_eq!(fresh.changes, expected, "with no cache");
    assert_eq!(found.changes, expected);
    assert_eq!(found.stats.excluded, 1, "{:?}", found.stats);
}

#[test]
fn a_directory_whose_base_changed_below_is_judged_with_the_base_s_tokens() {
    // The head moves to a base where `d4/deep/x` differs, the disk staying as it was: the
    // root and `d4` are judged against the new base, and `d4/deep` too, with the token its
    // parent's listing gives, not the one the cache recorded.
    let mut machine = Machine::new(SimBuilder::new(7));
    let (found, listed) = machine.run(|env| async move {
        let wc = sim_wc(env);
        written(&wc).await;
        wc.write("d4/deep/x", b"x");
        wc.settle().await;
        let mut first = first_base();
        first.insert(p("d4/deep/x"), file(b"x")).unwrap();
        let mut moved = first.clone();
        moved.insert(p("d4/deep/x"), file(b"y")).unwrap();
        let (first, moved) = (Counted::new(first), Counted::new(moved));
        let mut cache = StatCache::new();
        status(&wc, &first, &mut cache, true).await;
        assert_eq!(first.listed().len(), DIRS + 2);
        status(&wc, &first, &mut cache, true).await;
        assert_eq!(first.listed(), Vec::<String>::new());
        let found = status(&wc, &moved, &mut cache, true).await;
        (found.changes, moved.listed())
    });
    assert_eq!(found, [modified("d4/deep/x", file(b"y"), file(b"x"))]);
    assert_eq!(listed, ["", "d4", "d4/deep"]);
}

#[test]
fn files_that_settle_are_written_anew_and_trusted_after() {
    // Read before they settle, then once more once they have: the second reading's entries
    // are the ones kept, and the next status reads nothing.
    let mut machine = Machine::new(SimBuilder::new(8).mtime_granularity(Duration::from_secs(1)));
    let reads = machine.run(|env| async move {
        let wc = sim_wc(env);
        for name in names() {
            wc.write(&name, &content(&name));
        }
        let base = Counted::new(first_base());
        let mut cache = StatCache::new();
        let mut reads = Vec::new();
        for wait in [
            Duration::ZERO,
            Duration::from_secs(1),
            Duration::from_secs(130),
            Duration::ZERO,
        ] {
            tokio::time::sleep(wait).await;
            let found = status(&wc, &base, &mut cache, true).await;
            reads.push(found.stats.read);
        }
        reads
    });
    let all = names().len() as u64;
    assert_eq!(reads, [all, all, all, 1]);
}

/// A directory whose own ignore file is a problem is never recorded level, even when the
/// ignore files above leave that file out and nothing else in it changed: the status after
/// still reads the file, and still reports the problem, as a status with no cache does.
#[test]
fn a_directory_whose_ignore_file_is_a_problem_is_judged_at_every_status() {
    let mut machine = Machine::new(SimBuilder::new(11));
    let (statuses, fresh) = machine.run(|env| async move {
        let wc = sim_wc(env);
        let files: [(&str, &[u8]); 2] = [(".urdignore", b"sub/.urdignore\n"), ("sub/a", b"a")];
        for (path, bytes) in files {
            wc.write(path, bytes);
        }
        // Left out by the root's ignore file, and applying nothing, as it is not UTF-8.
        wc.write("sub/.urdignore", b"\xff\xfe\n");
        wc.settle().await;
        let base = Counted::new(support::base(
            &files.map(|(path, bytes)| (path, file(bytes))),
        ));
        let mut cache = StatCache::new();
        let mut statuses = Vec::new();
        for _ in 0..3 {
            statuses.push(status(&wc, &base, &mut cache, true).await);
        }
        let fresh = status_without_cache(&wc, &base.base).await;
        (statuses, fresh)
    });
    let problem = |status: &Status| -> Vec<(Option<RepoPath>, ProblemKind)> {
        status
            .problems
            .iter()
            .map(|problem| (problem.path(), problem.kind))
            .collect()
    };
    let expected = vec![(Some(p("sub/.urdignore")), ProblemKind::IgnoreNotUtf8)];
    assert_eq!(problem(&fresh), expected, "with no cache");
    for (n, status) in statuses.iter().enumerate() {
        assert_eq!(problem(status), expected, "status {n}");
        assert!(
            status.changes.is_empty(),
            "status {n}: {:?}",
            status.changes
        );
    }
    // The root is level once recorded; `sub` never is.
    assert_eq!(statuses[2].stats.level, 1, "{:?}", statuses[2].stats);
}

/// A directory recorded level that gains an ignore file that is a problem is judged again,
/// even when the ignore files above leave that file out and nothing else in it changed: the
/// status reports the problem, as a status with no cache does, and so does the one after.
#[test]
fn a_level_directory_that_gains_an_ignore_file_that_is_a_problem_is_judged_again() {
    let mut machine = Machine::new(SimBuilder::new(15));
    let (level, statuses, fresh) = machine.run(|env| async move {
        let wc = sim_wc(env);
        let files: [(&str, &[u8]); 2] = [(".urdignore", b"sub/.urdignore\n"), ("sub/a", b"a")];
        for (path, bytes) in files {
            wc.write(path, bytes);
        }
        wc.settle().await;
        let base = Counted::new(support::base(
            &files.map(|(path, bytes)| (path, file(bytes))),
        ));
        let mut cache = StatCache::new();
        status(&wc, &base, &mut cache, true).await;
        let level = status(&wc, &base, &mut cache, true).await.stats.level;
        // Left out by the root's ignore file, and applying nothing, as it is not UTF-8.
        wc.write("sub/.urdignore", b"\xff\xfe\n");
        wc.settle().await;
        let mut statuses = Vec::new();
        for _ in 0..2 {
            statuses.push(status(&wc, &base, &mut cache, true).await);
        }
        let fresh = status_without_cache(&wc, &base.base).await;
        (level, statuses, fresh)
    });
    // The root and `sub`, both recorded level before the ignore file is written.
    assert_eq!(level, 2);
    let problem = |status: &Status| -> Vec<(Option<RepoPath>, ProblemKind)> {
        status
            .problems
            .iter()
            .map(|problem| (problem.path(), problem.kind))
            .collect()
    };
    let expected = vec![(Some(p("sub/.urdignore")), ProblemKind::IgnoreNotUtf8)];
    assert_eq!(problem(&fresh), expected, "with no cache");
    for (n, status) in statuses.iter().enumerate() {
        assert_eq!(problem(status), expected, "status {n}");
        assert!(
            status.changes.is_empty(),
            "status {n}: {:?}",
            status.changes
        );
        // The root only: `sub` is judged.
        assert_eq!(status.stats.level, 1, "status {n}: {:?}", status.stats);
    }
}

/// The paths of the problems of `status`.
fn problem_paths(status: &Status) -> Vec<String> {
    status
        .problems
        .iter()
        .map(|problem| {
            assert_eq!(problem.kind, ProblemKind::NestedRepository, "{problem:?}");
            problem.path().unwrap().to_string()
        })
        .collect()
}

/// A repository made in a directory recorded level is found at every status after, the
/// directory's parent level or not: where the base holds the directory, and where it does
/// not; one that an ignore line leaves out is nothing, and its directory stays level.
#[test]
fn a_repository_made_in_a_level_directory_is_judged_at_every_status() {
    let mut machine = Machine::new(SimBuilder::new(13));
    let found = machine.run(|env| async move {
        let wc = sim_wc(env);
        written(&wc).await;
        let base = Counted::new(first_base());
        let mut cache = StatCache::new();
        status(&wc, &base, &mut cache, true).await;
        let level = status(&wc, &base, &mut cache, true).await;
        assert_eq!(level.stats.level, DIRS as u64 + 1);
        wc.mkdir("d2/.urd");
        wc.write("d3/n/.urd/x", b"x");
        wc.write("d3/n/a", b"a");
        // Left out by the root's `*.log`.
        wc.write("d4/m.log/.urd/x", b"x");
        wc.settle().await;
        let mut found = Vec::new();
        for _ in 0..3 {
            let status = status(&wc, &base, &mut cache, true).await;
            let fresh = status_without_cache(&wc, &base.base).await;
            assert_eq!(status.changes, fresh.changes);
            assert_eq!(status.problems, fresh.problems);
            found.push((problem_paths(&status), status.changes, status.stats.level));
        }
        found
    });
    for (n, (problems, changes, level)) in found.into_iter().enumerate() {
        assert_eq!(problems, ["d2", "d3/n"], "status {n}");
        assert_eq!(changes, [], "status {n}");
        // The root and every directory but `d2`, a repository now, and `d3`, which holds
        // one: `d4` too, as what it gained is left out.
        assert_eq!(level, DIRS as u64 - 1, "status {n}");
    }
}

/// With git's rules, the patterns from outside the tree are those given to each status: a
/// directory recorded level while they left a file out is judged again once they don't.
#[test]
fn the_patterns_from_outside_the_tree_are_those_of_each_status() {
    let mut machine = Machine::new(SimBuilder::new(12));
    let found = machine.run(|env| async move {
        let wc = sim_wc(env);
        written(&wc).await;
        wc.write("d1/x.tmp", b"x");
        wc.settle().await;
        let base = Counted::new(first_base());
        let mut cache = StatCache::new();
        let mut found = Vec::new();
        for outside in ["*.tmp\n", "*.tmp\n", "", "*.tmp\n", ""] {
            let rules = GitRules::new().with_patterns(Patterns::parse(outside));
            let options = wc.options.clone().with_git_rules(rules).against_head();
            let status = urd_wc::status(
                &wc.env,
                &wc.root,
                &base,
                &ExcludeNothing,
                &mut cache,
                &options,
            )
            .await
            .unwrap();
            let fresh = urd_wc::status(
                &wc.env,
                &wc.root,
                &base.base,
                &ExcludeNothing,
                &mut StatCache::new(),
                &options,
            )
            .await
            .unwrap();
            assert_eq!(status.changes, fresh.changes, "{outside:?}");
            found.push((status.changes.len(), status.stats.level));
        }
        found
    });
    let level = DIRS as u64 + 1;
    assert_eq!(
        found,
        [
            (0, 0),
            (0, level),
            (1, level - 1),
            (0, level - 1),
            (1, level - 1)
        ]
    );
}

/// The disk events of the trace of `machine` from `from` on that name `dir` or a path below
/// it.
fn events_at(machine: &Machine, from: usize, dir: &str) -> (Vec<String>, Vec<String>) {
    let events = events(machine, from);
    let (at, below) = (format!(" {dir} "), format!(" {dir}/"));
    (
        events
            .iter()
            .filter(|event| event.contains(&at))
            .cloned()
            .collect(),
        events
            .iter()
            .filter(|event| event.contains(&below))
            .cloned()
            .collect(),
    )
}

/// A status beside a repository reads nothing of it, as every operation on the disk shows:
/// nothing at all when an ignore line leaves it out; otherwise its top, listed once to know
/// it is one, and nothing below it. The same for a git checkout with git's rules. (On the
/// real disk, `tests/real.rs` counts the same for a repository of 10,000 files.)
#[test]
fn a_status_beside_a_nested_repository_reads_nothing_of_it() {
    let mut machine = Machine::new(SimBuilder::new(14));
    machine.run(|env| async move {
        let wc = sim_wc(env);
        wc.write("a", b"a");
        for d in 0..10 {
            for f in 0..20 {
                wc.write(&format!("inner/d{d}/f{f}"), b"x");
                wc.write(&format!("clone/d{d}/f{f}"), b"x");
            }
        }
        wc.write("inner/.urd/config.toml", b"");
        wc.write("clone/.git/HEAD", b"ref: refs/heads/main\n");
    });
    for (ignored, git) in [(false, false), (false, true), (true, true)] {
        let start = machine.sim.trace().events().len();
        let found = machine.run(move |env| async move {
            let wc = sim_wc(env);
            if ignored {
                wc.write(".urdignore", b"inner/\nclone/\n");
            }
            let options = if git {
                wc.options.clone().with_git_rules(GitRules::new())
            } else {
                wc.options.clone()
            };
            let status = urd_wc::status(
                &wc.env,
                &wc.root,
                &MemBase::new(),
                &ExcludeNothing,
                &mut StatCache::new(),
                &options,
            )
            .await
            .unwrap();
            if ignored {
                wc.remove(".urdignore");
            }
            status
        });
        let mut nested = vec!["/wc/inner"];
        if git {
            nested.push("/wc/clone");
        }
        for dir in nested {
            let (at, below) = events_at(&machine, start, dir);
            assert_eq!(below, Vec::<String>::new(), "{dir}, ignored: {ignored}");
            if ignored {
                assert_eq!(at, Vec::<String>::new(), "{dir}");
            } else {
                // Its own metadata, and its listing.
                assert_eq!(at.len(), 2, "{dir}: {at:#?}");
                assert!(
                    at[1].starts_with(&format!("read_dir_with_metadata {dir} ")),
                    "{at:#?}"
                );
            }
        }
        let expected: &[&str] = match (ignored, git) {
            (true, _) => &[],
            (false, false) => &["inner"],
            (false, true) => &["clone", "inner"],
        };
        assert_eq!(
            problem_paths(&found),
            expected,
            "ignored: {ignored}, git: {git}"
        );
    }
}
