//! Readers over a store that remembers the nodes checked ([`Fetch::checked`]): a node read
//! again is checked against its id and its place, not alone again, and a reader gives exactly
//! what it gives over a store that remembers nothing, at the first read and at every later
//! one, on layouts right or wrong. And [`CheckedNodes`], the bounded memory.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::fmt::Debug;
use std::future::{self, Future};

use proptest::prelude::*;

use super::{EntryOf, Map, Store, Subject, Watch, file_changes, now, tree_entries};
use crate::Hash;
use crate::changeset::FileChangeMap;
use crate::changeset::FileKind;
use crate::id::{ContentId, TreeId, TreeShardId};
use crate::object::{Object, ObjectError, ObjectType};
use crate::path::Name;
use crate::shard::{
    AsyncWalk, BOUNDARY_HASHES, Checked, CheckedNodes, Fetch, FetchError, LayoutError, ReadError,
    ShardError, lookup_async,
};
use crate::tree::{self, Entry, Tree, TreeMap, TreePointer, TreeRoot, TreeShard};

/// A store in memory that always answers at once, and remembers the nodes checked in a
/// [`CheckedNodes`].
struct Remembering {
    objects: Store,
    memory: CheckedNodes,
}

impl Remembering {
    fn new(objects: Store, capacity: usize) -> Self {
        Self {
            objects,
            memory: CheckedNodes::new(capacity),
        }
    }
}

impl Fetch for Remembering {
    type Error = Infallible;

    fn fetch(
        &mut self,
        hash: Hash,
    ) -> impl Future<Output = Result<Option<Vec<u8>>, Infallible>> + Send {
        future::ready(Ok(self.objects.get(&hash).cloned()))
    }

    fn checked(&mut self, hash: Hash) -> Option<Checked> {
        self.memory.get(hash)
    }

    fn note_checked(&mut self, hash: Hash, checked: Checked) {
        self.memory.insert(hash, checked);
    }
}

/// A store in memory that always answers at once, and remembers nothing: the readers as
/// they were.
struct Forgetting<'a>(&'a Store);

impl Fetch for Forgetting<'_> {
    type Error = Infallible;

    fn fetch(
        &mut self,
        hash: Hash,
    ) -> impl Future<Output = Result<Option<Vec<u8>>, Infallible>> + Send {
        future::ready(Ok(self.0.get(&hash).cloned()))
    }
}

/// The boundary hashes this thread has computed so far.
fn boundary_hashes() -> u64 {
    BOUNDARY_HASHES.with(std::cell::Cell::get)
}

/// What reading a map whose root is `root` gives: its entries in order, up to the error
/// the walk stops at if any; and what a lookup of each of `keys` gives.
struct Reading<M: Map> {
    entries: Vec<Result<EntryOf<M>, FetchError<Infallible>>>,
    found: Vec<Result<Option<M::Value>, FetchError<Infallible>>>,
}

fn read_map<M: Subject, F: Fetch<Error = Infallible>>(
    root: Hash,
    keys: &[M::Key],
    fetch: &mut F,
) -> Reading<M> {
    let mut walk = AsyncWalk::<M, _>::new(M::PARAMS, root, &mut *fetch);
    let mut entries = Vec::new();
    while let Some(entry) = now(walk.next()) {
        entries.push(entry);
    }
    let found = keys
        .iter()
        .map(|key| {
            now(lookup_async::<M, _>(
                M::PARAMS,
                root,
                M::key_bytes(key),
                &mut *fetch,
            ))
        })
        .collect();
    Reading { entries, found }
}

/// Checks that two readings are the same.
fn same_reading<M: Map>(a: &Reading<M>, b: &Reading<M>, what: &str)
where
    M::Key: Debug + PartialEq,
    M::Value: Debug + PartialEq,
{
    assert_eq!(a.entries, b.entries, "{what}: the entries");
    assert_eq!(a.found, b.found, "{what}: the lookups");
}

/// Reads the map whose root is `root` over `store` with a store that remembers, twice, then
/// over `changed` with what it remembered: each reading must be what a store that remembers
/// nothing reads.
fn check_remembering<M: Subject>(root: Hash, keys: &[M::Key], store: &Store, changed: &Store)
where
    M::Key: Debug + PartialEq,
    M::Value: Debug + PartialEq,
{
    let plain = read_map::<M, _>(root, keys, &mut Forgetting(store));
    let mut remembering = Remembering::new(store.clone(), 64);
    let first = read_map::<M, _>(root, keys, &mut remembering);
    same_reading(&first, &plain, "the first reading");
    let again = read_map::<M, _>(root, keys, &mut remembering);
    same_reading(&again, &plain, "a second reading");
    let plain = read_map::<M, _>(root, keys, &mut Forgetting(changed));
    remembering.objects = changed.clone();
    let after = read_map::<M, _>(root, keys, &mut remembering);
    same_reading(&after, &plain, "a reading after the store changed");
}

/// `store`, with the object at `pick` changed by `flip` at the byte at `at`, under the same
/// id.
fn changed_store(
    store: &Store,
    pick: prop::sample::Index,
    at: prop::sample::Index,
    flip: u8,
) -> Store {
    let mut changed = store.clone();
    if !store.is_empty() {
        let bytes = changed.values_mut().nth(pick.index(store.len())).unwrap();
        let at = at.index(bytes.len());
        bytes[at] ^= flip;
    }
    changed
}

/// Every seventh key, the first and the last.
fn some_keys<K: Clone>(entries: &[(K, impl Sized)]) -> Vec<K> {
    let mut keys: Vec<K> = entries
        .iter()
        .step_by(7)
        .map(|(key, _)| key.clone())
        .collect();
    keys.extend(entries.last().map(|(key, _)| key.clone()));
    keys
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    fn a_tree_reads_the_same_over_a_store_that_remembers(
        entries in tree_entries(300),
        pick in any::<prop::sample::Index>(),
        at in any::<prop::sample::Index>(),
        flip in 1..=255u8,
    ) {
        let built = TreeMap::build(&entries);
        let root = built.root.unwrap();
        let store = super::store_of(&built.objects);
        let keys = some_keys(&entries);
        // A node changed under its id: its bytes no longer hash to it.
        check_remembering::<TreeMap>(root, &keys, &store, &changed_store(&store, pick, at, flip));
        // The root changed under a fresh id, read from that id: bytes never checked.
        let mut fresh = store.clone();
        let mut bytes = store[&root].clone();
        let at = at.index(bytes.len());
        bytes[at] ^= flip;
        let id = ObjectType::Tree.hash(&bytes);
        fresh.insert(id, bytes);
        check_remembering::<TreeMap>(id, &keys, &fresh, &fresh);
    }

    #[test]
    fn a_list_of_changes_reads_the_same_over_a_store_that_remembers(
        changes in file_changes(300),
        pick in any::<prop::sample::Index>(),
        at in any::<prop::sample::Index>(),
        flip in 1..=255u8,
    ) {
        let built = FileChangeMap::build(&changes);
        if let Some(root) = built.root {
            let store = super::store_of(&built.objects);
            let keys = some_keys(&changes);
            check_remembering::<FileChangeMap>(
                root,
                &keys,
                &store,
                &changed_store(&store, pick, at, flip),
            );
        }
    }
}

// With the real constants.

/// The name of file `i` of a directory.
fn file_name(i: usize) -> Name {
    Name::new(format!("file{i:04}")).unwrap()
}

/// File `i`, in its version `version`.
fn file(i: usize, version: u64) -> Entry {
    let n = u64::try_from(i).unwrap();
    Entry::File {
        content: ContentId::of(&[n.to_le_bytes(), version.to_le_bytes()].concat()),
        size: 30 + n % 7,
        kind: FileKind::Regular,
    }
}

/// A directory of 1,000 files, file `changed` in version 1 if any.
fn directory(changed: Option<usize>) -> Tree {
    Tree {
        entries: (0..1_000)
            .map(|i| (file_name(i), file(i, u64::from(changed == Some(i)))))
            .collect(),
    }
}

/// Builds `tree` into `store`: its id.
fn put(store: &mut Store, tree: &Tree) -> TreeId {
    tree.build(|object| {
        store.insert(object.hash, object.bytes);
    })
}

/// The pointers of the root `id`, of a sharded directory of one level of shards.
fn pointers(store: &Store, id: TreeId) -> Vec<TreePointer> {
    match TreeRoot::from_bytes(&store[&id.hash()]).unwrap() {
        TreeRoot::Sharded { level, pointers } if level.get() == 1 => pointers,
        _ => panic!("a directory of 1,000 files is sharded, one level deep"),
    }
}

/// The entries of the shard `pointer` names.
fn shard_entries(store: &Store, pointer: &TreePointer) -> BTreeMap<Name, Entry> {
    match TreeShard::from_bytes(&store[&pointer.shard.hash()]).unwrap() {
        TreeShard::Entries(entries) => entries,
        TreeShard::Pointers { .. } => panic!("a shard of level 0 holds entries"),
    }
}

fn lookup(id: TreeId, name: &Name, fetch: &mut Remembering) -> Option<Entry> {
    now(tree::lookup_async(id, name.as_str(), &mut *fetch)).unwrap()
}

fn read_whole(id: TreeId, fetch: &mut Remembering) -> Tree {
    now(Tree::read_async(id, &mut *fetch)).unwrap()
}

fn compare(before: TreeId, after: TreeId, fetch: &mut Remembering) -> usize {
    let _watch = Watch::new();
    let mut diff = tree::diff_async(Some(before), Some(after), &mut *fetch);
    let mut items = 0;
    while let Some(item) = now(diff.next()) {
        item.unwrap();
        items += 1;
    }
    items
}

#[test]
fn a_node_read_again_runs_no_hash_test_of_the_cut_rule() {
    let mut store = Store::new();
    let id = put(&mut store, &directory(None));
    let other = put(&mut store, &directory(Some(500)));
    let mut fetch = Remembering::new(store, 4_096);
    let name = file_name(123);

    // The first lookup checks the two nodes it reads, the cut rule among the rest.
    let start = boundary_hashes();
    assert_eq!(lookup(id, &name, &mut fetch), Some(file(123, 0)));
    assert!(
        boundary_hashes() > start,
        "the first lookup tests the cut rule"
    );

    // The same path again: the nodes are checked against their ids and their places only.
    let start = boundary_hashes();
    assert_eq!(lookup(id, &name, &mut fetch), Some(file(123, 0)));
    assert_eq!(boundary_hashes(), start, "a second lookup of the same name");
    let start = boundary_hashes();
    assert_eq!(lookup(id, &file_name(124), &mut fetch), Some(file(124, 0)));
    assert_eq!(
        boundary_hashes(),
        start,
        "a lookup of a name in a node read"
    );

    // A whole read, then again.
    let whole = read_whole(id, &mut fetch);
    assert_eq!(whole, directory(None));
    let start = boundary_hashes();
    assert_eq!(read_whole(id, &mut fetch), whole);
    assert_eq!(boundary_hashes(), start, "a second whole read");

    // A comparison, then again: the nodes of the other version are read the first time.
    assert_eq!(compare(id, other, &mut fetch), 1);
    let start = boundary_hashes();
    assert_eq!(compare(id, other, &mut fetch), 1);
    assert_eq!(compare(other, id, &mut fetch), 1);
    assert_eq!(boundary_hashes(), start, "a comparison again, either way");
}

#[test]
fn a_node_remembered_whose_bytes_change_is_refused() {
    let mut store = Store::new();
    let id = put(&mut store, &directory(None));
    let pointers = pointers(&store, id);
    let mut fetch = Remembering::new(store.clone(), 4_096);
    assert_eq!(read_whole(id, &mut fetch), directory(None));
    let name = shard_entries(&store, &pointers[3])
        .into_keys()
        .next()
        .unwrap();

    // A shard remembered, given the bytes of another shard, which is right, and remembered.
    let shard = pointers[3].shard.hash();
    let other = store[&pointers[4].shard.hash()].clone();
    fetch.objects.insert(shard, other);
    assert_eq!(
        now(tree::lookup_async(id, name.as_str(), &mut fetch)),
        Err(FetchError::Read(ReadError::WrongHash(shard)))
    );
    assert_eq!(
        now(Tree::read_async(id, &mut fetch)),
        Err(FetchError::Read(ReadError::WrongHash(shard)))
    );

    // The root remembered, given its bytes changed by one bit.
    fetch.objects = store.clone();
    let mut bytes = store[&id.hash()].clone();
    *bytes.last_mut().unwrap() ^= 1;
    fetch.objects.insert(id.hash(), bytes);
    assert_eq!(
        now(tree::lookup_async(id, name.as_str(), &mut fetch)),
        Err(FetchError::Read(ReadError::WrongHash(id.hash())))
    );

    // Given the right bytes again, it reads.
    fetch.objects = store;
    assert_eq!(
        lookup(id, &name, &mut fetch),
        directory(None).entries.get(&name).copied()
    );
}

#[test]
fn a_node_never_checked_is_checked_in_full_though_the_memory_is_full() {
    let mut store = Store::new();
    let id = put(&mut store, &directory(None));
    let pointers = pointers(&store, id);
    // A memory of two nodes, full once the directory is read.
    let mut fetch = Remembering::new(store.clone(), 2);
    assert_eq!(read_whole(id, &mut fetch), directory(None));
    assert!(
        fetch.memory.slots.iter().all(Option::is_some),
        "the memory is full"
    );

    // The first entry of a shard moved to the end of the one before: that one goes on past
    // the cut that ended it, under a fresh id.
    let mut first = shard_entries(&store, &pointers[1]);
    let mut second = shard_entries(&store, &pointers[2]);
    let cut = first.len() - 1;
    let (moved, entry) = second.pop_first().unwrap();
    first.insert(moved.clone(), entry);
    let shard = |entries: BTreeMap<Name, Entry>| {
        let bytes = TreeShard::Entries(entries.clone()).to_bytes();
        let hash = ObjectType::TreeShard.hash(&bytes);
        let entries_size = entries
            .iter()
            .map(|(name, entry)| tree::entry_size(name, entry) as u64)
            .sum();
        let tree = Tree { entries };
        let pointer = TreePointer {
            first: tree.entries.keys().next().unwrap().clone(),
            shard: TreeShardId::from_hash(hash),
            rollup: tree.rollup(),
            count: tree.entries.len() as u64,
            entries_size,
        };
        (bytes, pointer)
    };
    let (early_bytes, first_pointer) = shard(first);
    let (second_bytes, second_pointer) = shard(second);
    let early = first_pointer.shard.hash();
    let mut tampered = pointers.clone();
    tampered[1] = first_pointer;
    tampered[2] = second_pointer.clone();
    let root = TreeRoot::Sharded {
        level: std::num::NonZeroU8::new(1).unwrap(),
        pointers: tampered,
    }
    .to_bytes();
    let tampered_id = TreeId::from_hash(ObjectType::Tree.hash(&root));
    fetch.objects.insert(early, early_bytes);
    fetch
        .objects
        .insert(second_pointer.shard.hash(), second_bytes);
    fetch.objects.insert(tampered_id.hash(), root);

    let refused = FetchError::Read(ReadError::Object {
        hash: early,
        error: ObjectError::Shard(ShardError::EarlyCut { index: cut }),
    });
    for _ in 0..2 {
        assert_eq!(
            now(Tree::read_async(tampered_id, &mut fetch)),
            Err(refused.clone())
        );
        assert_eq!(
            now(tree::lookup_async(tampered_id, moved.as_str(), &mut fetch)),
            Err(refused.clone())
        );
    }
    // With room for every node, the same.
    let mut roomy = Remembering::new(fetch.objects.clone(), 4_096);
    assert_eq!(read_whole(id, &mut roomy), directory(None));
    for _ in 0..2 {
        assert_eq!(
            now(Tree::read_async(tampered_id, &mut roomy)),
            Err(refused.clone())
        );
    }
    // A node remembered is still checked against its place: the second shard, right alone
    // and remembered, under a pointer that says other totals.
    let mut lying = pointers.clone();
    lying[2].count += 1;
    let root = TreeRoot::Sharded {
        level: std::num::NonZeroU8::new(1).unwrap(),
        pointers: lying,
    }
    .to_bytes();
    let lying_id = TreeId::from_hash(ObjectType::Tree.hash(&root));
    roomy.objects.insert(lying_id.hash(), root);
    assert_eq!(
        now(Tree::read_async(lying_id, &mut roomy)),
        Err(FetchError::Read(ReadError::Layout {
            hash: pointers[2].shard.hash(),
            error: LayoutError::Totals,
        }))
    );
}

// The memory.

/// The hash numbered `i`.
fn hash_of(i: u32) -> Hash {
    Hash::of(crate::Domain::Content, &i.to_le_bytes())
}

#[test]
fn a_memory_gives_back_what_was_noted_of_the_nodes_it_holds_and_nothing_else() {
    let closed = Checked { closed: true };
    let open = Checked { closed: false };
    let mut memory = CheckedNodes::new(1_024);
    for i in 0..100 {
        memory.insert(hash_of(i), if i % 2 == 0 { closed } else { open });
    }
    let held: Vec<u32> = (0..100)
        .filter(|&i| memory.get(hash_of(i)).is_some())
        .collect();
    assert!(held.len() > 80, "{} of 100 held in 1,024 slots", held.len());
    for i in held {
        assert_eq!(
            memory.get(hash_of(i)),
            Some(if i % 2 == 0 { closed } else { open })
        );
    }
    // Ids never noted, in a memory of one slot, full.
    let mut memory = CheckedNodes::new(1);
    memory.insert(hash_of(0), closed);
    assert_eq!(memory.get(hash_of(0)), Some(closed));
    for i in 1..1_000 {
        assert_eq!(memory.get(hash_of(i)), None);
    }
    // Noted again, a node's facts are the last noted.
    memory.insert(hash_of(0), open);
    assert_eq!(memory.get(hash_of(0)), Some(open));
}

#[test]
fn a_memory_holds_at_most_its_capacity_and_always_the_last_node_noted() {
    for (asked, capacity) in [(0, 1), (1, 1), (3, 4), (4_096, 4_096), (4_097, 8_192)] {
        assert_eq!(
            CheckedNodes::new(asked).capacity(),
            capacity,
            "{asked} asked"
        );
    }
    let mut memory = CheckedNodes::new(64);
    for i in 0..10_000 {
        memory.insert(hash_of(i), Checked { closed: false });
        assert!(
            memory.get(hash_of(i)).is_some(),
            "the last node noted is held"
        );
    }
    let held = (0..10_000)
        .filter(|&i| memory.get(hash_of(i)).is_some())
        .count();
    assert!(held <= 64, "{held} held in 64 slots");
    assert!(held > 32, "{held} held in 64 slots, after 10,000 noted");
}

#[test]
fn a_slot_of_the_memory_takes_33_bytes() {
    assert_eq!(size_of::<Option<(Hash, Checked)>>(), 33);
    assert_eq!(
        size_of_val(&*CheckedNodes::new(16_384).slots),
        33 * 16_384,
        "528 KiB for 16,384 nodes"
    );
}
