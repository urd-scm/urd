//! Readers of sharded maps that take a store that may wait ([`Fetch`]): they give what the
//! readers that take a function give, pass the errors of the store through untouched, and
//! wait as long as the store makes them.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use std::collections::BTreeMap;
use std::fmt::Debug;
use std::future::Future;
use std::pin::{Pin, pin};
use std::task::{Context, Poll, Waker};

use urd_types::Hash;
use urd_types::changeset::{self, FileChange, FileChanges, FileKind};
use urd_types::id::{ContentId, FileChangeListId, TreeId};
use urd_types::path::{Name, RepoPath};
use urd_types::shard::{Fetch, FetchError, NewObject, ReadError};
use urd_types::tree::{self, Entry, Tree};

// A store that may wait, and may fail.

/// Why the store failed: at which fetch, counted from 0.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Failed(usize);

impl std::fmt::Display for Failed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the store failed at fetch {}", self.0)
    }
}

impl std::error::Error for Failed {}

/// Objects in memory, given through [`Fetch`]. Each fetch may wait once before it is ready,
/// and one of them may fail.
#[derive(Clone, Default)]
struct Store {
    objects: BTreeMap<Hash, Vec<u8>>,
    /// The number of fetches so far.
    fetches: usize,
    /// The fetch that fails, counted from 0.
    fail_at: Option<usize>,
    /// Whether each fetch waits once.
    wait: bool,
}

impl Store {
    fn of(objects: &[NewObject]) -> Self {
        Self {
            objects: objects
                .iter()
                .map(|object| (object.hash, object.bytes.clone()))
                .collect(),
            ..Self::default()
        }
    }

    fn failing_at(&self, n: usize) -> Self {
        Self {
            objects: self.objects.clone(),
            fail_at: Some(n),
            ..Self::default()
        }
    }

    fn waiting(&self) -> Self {
        Self {
            objects: self.objects.clone(),
            wait: true,
            ..Self::default()
        }
    }

    /// The function the readers of today take.
    fn reader(&self) -> impl FnMut(Hash) -> Option<Vec<u8>> + '_ {
        |hash| self.objects.get(&hash).cloned()
    }
}

impl Fetch for Store {
    type Error = Failed;

    fn fetch(
        &mut self,
        hash: Hash,
    ) -> impl Future<Output = Result<Option<Vec<u8>>, Failed>> + Send {
        let n = self.fetches;
        self.fetches += 1;
        let result = if self.fail_at == Some(n) {
            Err(Failed(n))
        } else {
            Ok(self.objects.get(&hash).cloned())
        };
        Later {
            value: Some(result),
            wait: self.wait,
        }
    }
}

/// A future written by hand: if `wait`, it is not ready at its first poll, and is at the
/// next.
struct Later<T> {
    value: Option<T>,
    wait: bool,
}

impl<T: Unpin> Future for Later<T> {
    type Output = T;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<T> {
        if self.wait {
            self.wait = false;
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        Poll::Ready(self.value.take().unwrap())
    }
}

/// Runs a future to its end, polling it again each time it waits, and returns its output and
/// the number of times it waited.
fn run<T>(future: impl Future<Output = T>) -> (T, usize) {
    let mut future = pin!(future);
    let mut cx = Context::from_waker(Waker::noop());
    for waits in 0..1_000_000 {
        if let Poll::Ready(value) = future.as_mut().poll(&mut cx) {
            return (value, waits);
        }
    }
    panic!("the future never ended");
}

fn block_on<T>(future: impl Future<Output = T>) -> T {
    run(future).0
}

/// What a reader that takes a function gives, as a reader that takes a fetch gives it.
fn fetched<T>(result: Result<T, ReadError>) -> Result<T, FetchError<Failed>> {
    result.map_err(FetchError::Read)
}

// Stored trees and lists, as in the specifications of each.

fn name(s: &str) -> Name {
    Name::new(s).unwrap()
}

fn nth_entry(i: u32) -> Entry {
    Entry::File {
        content: ContentId::of(&i.to_le_bytes()),
        size: u64::from(i),
        kind: FileKind::Regular,
    }
}

/// A directory of `n` files named from a counter: `f0`, `f1`, ...
fn generated_tree(n: u32) -> Tree {
    Tree {
        entries: (0..n)
            .map(|i| (name(&format!("f{i}")), nth_entry(i)))
            .collect(),
    }
}

/// A stored tree: its id and its store.
fn stored_tree(tree: &Tree) -> (TreeId, Store) {
    let mut objects = Vec::new();
    let id = tree.build(|object| objects.push(object));
    (id, Store::of(&objects))
}

fn path(s: &str) -> RepoPath {
    RepoPath::new(s).unwrap()
}

type Changes = BTreeMap<RepoPath, FileChange>;

/// A list of `n` changes made from a counter: files `d<i / 100>/f<i>`.
fn generated_changes(n: u32) -> Changes {
    (0..n)
        .map(|i| {
            let change = FileChange::Change {
                content: ContentId::of(&i.to_le_bytes()),
                size: u64::from(i),
                kind: FileKind::Regular,
                copy_from: None,
            };
            (path(&format!("d{:02}/f{i:04}", i / 100)), change)
        })
        .collect()
}

/// Stored file changes: what the changeset holds, and the store.
fn stored_changes(changes: &Changes) -> (FileChanges, Store) {
    let mut objects = Vec::new();
    let built = FileChanges::build(&[], changes, |object| objects.push(object)).unwrap();
    (built.file_changes, Store::of(&objects))
}

fn top(file_changes: &FileChanges) -> FileChangeListId {
    match file_changes {
        FileChanges::Sharded(top) => *top,
        FileChanges::Inline(_) => panic!("expected a sharded list"),
    }
}

/// Stores in which something is wrong: the root, or another object if there is one, missing
/// or damaged.
fn broken(store: &Store, root: Hash) -> Vec<Store> {
    let mut stores = Vec::new();
    let other = store.objects.keys().find(|&&hash| hash != root).copied();
    for hash in [root].into_iter().chain(other) {
        let mut missing = store.clone();
        missing.objects.remove(&hash);
        stores.push(missing);
        let mut damaged = store.clone();
        if let Some(last) = damaged.objects.get_mut(&hash).unwrap().last_mut() {
            *last ^= 1;
        }
        stores.push(damaged);
    }
    stores
}

// Each reader, both ways.

/// Every entry a walk gives, and the error it ends with, if any.
fn walk_tree(
    id: TreeId,
    fetch: impl Fetch<Error = Failed>,
) -> (Vec<(Name, Entry)>, Option<FetchError<Failed>>) {
    let mut walk = tree::entries_async(id, fetch);
    let mut entries = Vec::new();
    loop {
        match block_on(walk.next()) {
            Some(Ok(entry)) => entries.push(entry),
            Some(Err(error)) => {
                // After an error, a walk gives nothing more.
                assert!(block_on(walk.next()).is_none());
                return (entries, Some(error));
            }
            None => return (entries, None),
        }
    }
}

/// The same as [`walk_tree`], with the iterator that takes a function.
fn iterate_tree(id: TreeId, store: &Store) -> (Vec<(Name, Entry)>, Option<FetchError<Failed>>) {
    let mut entries = Vec::new();
    for entry in tree::entries(id, store.reader()) {
        match entry {
            Ok(entry) => entries.push(entry),
            Err(error) => return (entries, Some(FetchError::Read(error))),
        }
    }
    (entries, None)
}

/// Checks that each reader of trees gives the same answers both ways, on `store`.
fn check_tree_readers(id: TreeId, tree: &Tree, store: &Store) {
    let mut fetch = store.clone();
    assert_eq!(
        block_on(Tree::read_async(id, &mut fetch)),
        fetched(Tree::read(id, store.reader()))
    );
    assert_eq!(walk_tree(id, &mut fetch), iterate_tree(id, store));
    assert_eq!(
        block_on(tree::check_layout_async(id, &mut fetch)),
        fetched(tree::check_layout(id, store.reader()))
    );
    let names = tree
        .entries
        .keys()
        .step_by(397)
        .map(|name| name.as_str().to_owned())
        .chain(["", "a", "f", "f2500x", "zzz"].map(str::to_owned));
    for name in names {
        assert_eq!(
            block_on(tree::lookup_async(id, &name, &mut fetch)),
            fetched(tree::lookup(id, &name, store.reader())),
            "{name:?}"
        );
    }
}

#[test]
fn the_readers_of_trees_give_what_their_function_forms_give() {
    // Flat, two levels, three levels.
    for n in [0, 100, 5_000, 20_000] {
        let tree = generated_tree(n);
        let (id, store) = stored_tree(&tree);
        assert_eq!(
            block_on(Tree::read_async(id, store.clone())),
            Ok(tree.clone())
        );
        check_tree_readers(id, &tree, &store);
        if n <= 5_000 {
            for broken in broken(&store, id.hash()) {
                check_tree_readers(id, &tree, &broken);
            }
        }
    }
    // A tree that is not there.
    let store = Store::default();
    let id = TreeId::of(b"nothing");
    assert_eq!(
        block_on(Tree::read_async(id, store.clone())),
        Err(FetchError::Read(ReadError::Missing(id.hash())))
    );
    check_tree_readers(id, &Tree::default(), &store);
}

/// Every change a walk gives, and the error it ends with, if any.
fn walk_changes(
    top: FileChangeListId,
    fetch: impl Fetch<Error = Failed>,
) -> (Vec<(RepoPath, FileChange)>, Option<FetchError<Failed>>) {
    let mut walk = changeset::file_changes_async(top, fetch);
    let mut changes = Vec::new();
    loop {
        match block_on(walk.next()) {
            Some(Ok(change)) => changes.push(change),
            Some(Err(error)) => {
                assert!(block_on(walk.next()).is_none());
                return (changes, Some(error));
            }
            None => return (changes, None),
        }
    }
}

fn iterate_changes(
    top: FileChangeListId,
    store: &Store,
) -> (Vec<(RepoPath, FileChange)>, Option<FetchError<Failed>>) {
    let mut changes = Vec::new();
    for change in changeset::file_changes(top, store.reader()) {
        match change {
            Ok(change) => changes.push(change),
            Err(error) => return (changes, Some(FetchError::Read(error))),
        }
    }
    (changes, None)
}

fn check_change_readers(file_changes: &FileChanges, changes: &Changes, store: &Store) {
    let mut fetch = store.clone();
    assert_eq!(
        block_on(file_changes.read_async(&mut fetch)),
        fetched(file_changes.read(store.reader()))
    );
    let FileChanges::Sharded(top) = *file_changes else {
        return;
    };
    assert_eq!(walk_changes(top, &mut fetch), iterate_changes(top, store));
    assert_eq!(
        block_on(changeset::check_file_changes_async(&[], top, &mut fetch)),
        fetched(changeset::check_file_changes(&[], top, store.reader()))
    );
    let paths = changes
        .keys()
        .step_by(397)
        .cloned()
        .chain(["a", "d00", "d00/f", "d49/f5000", "z"].map(path));
    for path in paths {
        assert_eq!(
            block_on(changeset::lookup_file_change_async(top, &path, &mut fetch)),
            fetched(changeset::lookup_file_change(top, &path, store.reader())),
            "{path}"
        );
    }
}

#[test]
fn the_readers_of_file_changes_give_what_their_function_forms_give() {
    for n in [0, 100, 5_000, 20_000] {
        let changes = generated_changes(n);
        let (file_changes, store) = stored_changes(&changes);
        assert_eq!(
            block_on(file_changes.read_async(store.clone())),
            Ok(changes.clone())
        );
        check_change_readers(&file_changes, &changes, &store);
        if let FileChanges::Sharded(top) = file_changes
            && n <= 5_000
        {
            for broken in broken(&store, top.hash()) {
                check_change_readers(&file_changes, &changes, &broken);
            }
        }
    }
}

// Errors of the store.

/// Runs `read` with a store that fails at its first fetch, then at its second, and so on,
/// and checks that each time it gives that error and no other, until it makes too few
/// fetches to meet the failing one and succeeds. Returns the number of fetches of that run.
fn fails_at_each_fetch<T: Debug>(
    store: &Store,
    read: impl Fn(Store) -> Result<T, FetchError<Failed>>,
) -> usize {
    let mut n = 0;
    loop {
        match read(store.failing_at(n)) {
            Err(FetchError::Fetch(failed)) => assert_eq!(failed, Failed(n)),
            other => {
                assert!(other.is_ok(), "{other:?}");
                return n;
            }
        }
        n += 1;
    }
}

/// The number of objects a reader that takes a function reads.
fn reads<T>(
    store: &Store,
    read: impl FnOnce(&mut dyn FnMut(Hash) -> Option<Vec<u8>>) -> T,
) -> usize {
    let mut reads = 0;
    read(&mut |hash| {
        reads += 1;
        store.objects.get(&hash).cloned()
    });
    reads
}

#[test]
fn a_store_that_fails_at_any_fetch_gives_its_error_and_no_other() {
    // Two levels for the whole reads, which run once per object; three for the lookups.
    let tree = generated_tree(5_000);
    let (id, store) = stored_tree(&tree);
    let objects = store.objects.len();
    // A whole read fetches every object once.
    assert_eq!(
        fails_at_each_fetch(&store, |store| block_on(Tree::read_async(id, store))),
        objects
    );
    assert_eq!(
        fails_at_each_fetch(&store, |store| block_on(tree::check_layout_async(
            id, store
        ))),
        objects
    );
    // A walk gives the entries before the error, then the error, then nothing.
    let all = walk_tree(id, store.clone()).0;
    for n in 0..objects {
        let (entries, error) = walk_tree(id, store.failing_at(n));
        assert_eq!(error, Some(FetchError::Fetch(Failed(n))));
        assert_eq!(entries[..], all[..entries.len()]);
    }
    // A lookup fetches one node per level.
    let (id, store) = stored_tree(&generated_tree(20_000));
    let levels = reads(&store, |read| tree::lookup(id, "f12345", read));
    assert_eq!(levels, 3);
    assert_eq!(
        fails_at_each_fetch(&store, |store| block_on(tree::lookup_async(
            id, "f12345", store
        ))),
        levels
    );

    let changes = generated_changes(5_000);
    let (file_changes, store) = stored_changes(&changes);
    let top = top(&file_changes);
    let objects = store.objects.len();
    assert_eq!(
        fails_at_each_fetch(&store, |store| block_on(file_changes.read_async(store))),
        objects
    );
    assert_eq!(
        fails_at_each_fetch(&store, |store| {
            block_on(changeset::check_file_changes_async(&[], top, store))
        }),
        objects
    );
    let all = walk_changes(top, store.clone()).0;
    for n in 0..objects {
        let (changes, error) = walk_changes(top, store.failing_at(n));
        assert_eq!(error, Some(FetchError::Fetch(Failed(n))));
        assert_eq!(changes[..], all[..changes.len()]);
    }
    let (file_changes, store) = stored_changes(&generated_changes(100_000));
    let top = self::top(&file_changes);
    let at = path("d420/f42042");
    let levels = reads(&store, |read| changeset::lookup_file_change(top, &at, read));
    assert_eq!(levels, 3);
    assert_eq!(
        fails_at_each_fetch(&store, |store| {
            block_on(changeset::lookup_file_change_async(top, &at, store))
        }),
        levels
    );
}

// A store that makes each fetch wait.

#[test]
fn a_store_that_waits_gives_the_same_answers() {
    let tree = generated_tree(5_000);
    let (id, store) = stored_tree(&tree);
    let (read, waits) = run(Tree::read_async(id, store.waiting()));
    assert_eq!(read, Ok(tree.clone()));
    assert_eq!(waits, store.objects.len(), "each fetch waited once");
    let (checked, waits) = run(tree::check_layout_async(id, store.waiting()));
    assert_eq!(checked, Ok(()));
    assert_eq!(waits, store.objects.len());
    check_tree_readers(id, &tree, &store.waiting());
    let (id, store) = stored_tree(&generated_tree(20_000));
    let (found, waits) = run(tree::lookup_async(id, "f12345", store.waiting()));
    assert_eq!(found, Ok(Some(nth_entry(12_345))));
    assert_eq!(waits, 3);

    let changes = generated_changes(5_000);
    let (file_changes, store) = stored_changes(&changes);
    let (read, waits) = run(file_changes.read_async(store.waiting()));
    assert_eq!(read, Ok(changes.clone()));
    assert_eq!(waits, store.objects.len());
    check_change_readers(&file_changes, &changes, &store.waiting());
}

// What callers need of the futures and the errors.

fn is_send<T: Send>(_: &T) {}

#[test]
fn the_futures_of_the_readers_are_send_when_the_store_is() {
    let tree = generated_tree(100);
    let (id, store) = stored_tree(&tree);
    is_send(&Tree::read_async(id, store.clone()));
    is_send(&tree::lookup_async(id, "f1", store.clone()));
    is_send(&tree::check_layout_async(id, store.clone()));
    let mut walk = tree::entries_async(id, store.clone());
    is_send(&walk.next());
    let (file_changes, store) = stored_changes(&generated_changes(5_000));
    let top = top(&file_changes);
    is_send(&file_changes.read_async(store.clone()));
    is_send(&changeset::lookup_file_change_async(
        top,
        &path("d00/f0000"),
        store.clone(),
    ));
    is_send(&changeset::check_file_changes_async(
        &[],
        top,
        store.clone(),
    ));
    let mut walk = changeset::file_changes_async(top, store.clone());
    is_send(&walk.next());
}

#[test]
fn a_reader_takes_a_store_by_reference_too() {
    let tree = generated_tree(5_000);
    let (id, mut store) = stored_tree(&tree);
    assert_eq!(block_on(Tree::read_async(id, &mut store)), Ok(tree));
    assert_eq!(store.fetches, store.objects.len());
}

#[test]
fn the_errors_of_a_reader_say_where_they_come_from() {
    use std::error::Error;

    let failed: FetchError<Failed> = FetchError::Fetch(Failed(3));
    assert_eq!(
        failed.to_string(),
        "fetching an object: the store failed at fetch 3"
    );
    assert_eq!(
        failed.source().unwrap().to_string(),
        "the store failed at fetch 3"
    );
    let hash = Hash::from_bytes([7; 32]);
    let wrong: FetchError<Failed> = FetchError::Read(ReadError::Missing(hash));
    assert_eq!(wrong.to_string(), ReadError::Missing(hash).to_string());
    assert_eq!(FetchError::from(ReadError::Missing(hash)), wrong);
}
