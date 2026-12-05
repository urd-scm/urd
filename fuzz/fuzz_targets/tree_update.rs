//! Updates of stored trees, against a build of the new entries from scratch.
//!
//! The input describes a directory, then rounds of edits applied one after the other, each to
//! the tree the round before gave. Each update must give the id that a build of the new
//! entries gives; give the sink only objects of that build, each once, none of the old
//! layout, the root last, and every object of that build the old layout lacks; read the root
//! alone when there is no edit, each object at most once when the result is sharded, and a
//! node the new layout keeps whole only if an edit falls in its range. An update that removes
//! a name the tree does not have fails with that name, the first in order, and gives nothing.
//!
//! The input: two bytes for the number of entries (modulo 2,049), one for the length of a
//! prefix of their names (modulo 201: long names make deep trees from few entries), then
//! edits of four bytes `[op, a, b, c]`. `op` from `0xf0` starts a new round, up to four;
//! below, `op % 5` is a removal, a put just after a name, a change of an entry's size, a put
//! of a name made of `a`, `b` and `c`, or a change to a directory; `a` and `b` choose a name
//! of the directory as first built.

#![no_main]

use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::future::{self, Future};
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use libfuzzer_sys::fuzz_target;
use urd_types::Hash;
use urd_types::changeset::FileKind;
use urd_types::id::{ContentId, TreeId};
use urd_types::object::Object;
use urd_types::path::Name;
use urd_types::shard::{Fetch, NewObject, UpdateError};
use urd_types::tree::{self, Entry, Rollup, Tree, TreeRoot, TreeShard};

type Objects = BTreeMap<Hash, Vec<u8>>;
type Edits = BTreeMap<Name, Option<Entry>>;

/// A store that is always ready, and keeps the hashes it was asked for.
struct Store<'a> {
    objects: &'a Objects,
    asked: Vec<Hash>,
}

impl Fetch for Store<'_> {
    type Error = Infallible;

    fn fetch(
        &mut self,
        hash: Hash,
    ) -> impl Future<Output = Result<Option<Vec<u8>>, Infallible>> + Send {
        self.asked.push(hash);
        future::ready(Ok(self.objects.get(&hash).cloned()))
    }
}

/// Runs a future that never waits.
fn now<T>(future: impl Future<Output = T>) -> T {
    match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("an update waited on a store that is always ready"),
    }
}

fn file(k: u64) -> Entry {
    Entry::File {
        content: ContentId::of(&k.to_le_bytes()),
        size: k,
        kind: FileKind::Regular,
    }
}

/// The range of a node: from its first name (none for the first node of its level, and the
/// root) to the first name of the next node of its level (none for the last).
type Range = (Option<Name>, Option<Name>);

/// The nodes of a stored tree, its root included, each with its range.
fn layout(id: TreeId, objects: &Objects) -> BTreeMap<Hash, Range> {
    let mut nodes = BTreeMap::from([(id.hash(), (None, None))]);
    let mut level = match TreeRoot::from_bytes(&objects[&id.hash()]).unwrap() {
        TreeRoot::Flat(_) => return nodes,
        TreeRoot::Sharded { pointers, .. } => pointers,
    };
    while !level.is_empty() {
        let mut below = Vec::new();
        for (i, pointer) in level.iter().enumerate() {
            let lower = (i > 0).then(|| pointer.first.clone());
            let upper = level.get(i + 1).map(|next| next.first.clone());
            nodes.insert(pointer.shard.hash(), (lower, upper));
            if let TreeShard::Pointers { pointers, .. } =
                TreeShard::from_bytes(&objects[&pointer.shard.hash()]).unwrap()
            {
                below.extend(pointers);
            }
        }
        level = below;
    }
    nodes
}

fn in_range(name: &Name, (lower, upper): &Range) -> bool {
    lower.as_ref().is_none_or(|lower| name >= lower)
        && upper.as_ref().is_none_or(|upper| name < upper)
}

/// Applies `edits` to the tree `id` of `objects`, whose entries are `tree`, checks the law,
/// and returns the new tree, with its new objects added to `objects`.
fn update(tree: &Tree, id: TreeId, objects: &mut Objects, edits: &Edits) -> (Tree, TreeId) {
    let mut store = Store {
        objects,
        asked: Vec::new(),
    };
    let mut given: Vec<NewObject> = Vec::new();
    let result = now(tree::update(
        id,
        edits.iter().map(|(name, entry)| (name.clone(), *entry)),
        &mut store,
        |object| given.push(object),
    ));
    let read = store.asked;

    // A removal of a name the tree does not have fails the whole update.
    let absent = edits
        .iter()
        .find(|(name, entry)| entry.is_none() && !tree.entries.contains_key(*name));
    if let Some((name, _)) = absent {
        assert_eq!(
            result,
            Err(UpdateError::Absent {
                key: name.to_string()
            })
        );
        assert!(given.is_empty(), "a failed update gave objects");
        return (tree.clone(), id);
    }
    let new_id = result.unwrap();

    let mut new = tree.clone();
    for (name, entry) in edits {
        match entry {
            Some(entry) => new.entries.insert(name.clone(), *entry),
            None => new.entries.remove(name),
        };
    }
    let mut fresh = Objects::new();
    let fresh_id = new.build(|object| {
        fresh.insert(object.hash, object.bytes);
    });
    assert_eq!(new_id, fresh_id, "another id than a fresh build's");

    let old = layout(id, objects);
    let mut seen = BTreeSet::new();
    for object in &given {
        assert_eq!(
            fresh.get(&object.hash),
            Some(&object.bytes),
            "an object not built"
        );
        assert!(!old.contains_key(&object.hash), "an old object given again");
        assert!(seen.insert(object.hash), "an object given twice");
    }
    if !old.contains_key(&new_id.hash()) {
        assert_eq!(given.last().map(|object| object.hash), Some(new_id.hash()));
    }
    for hash in fresh.keys() {
        assert!(
            old.contains_key(hash) || seen.contains(hash),
            "an object not given"
        );
    }

    for hash in &read {
        assert!(old.contains_key(hash), "an object read off the old layout");
    }
    if edits.is_empty() {
        assert_eq!(read, [id.hash()]);
    }
    let flat = matches!(
        TreeRoot::from_bytes(&fresh[&new_id.hash()]),
        Ok(TreeRoot::Flat(_))
    );
    if !flat {
        let distinct: BTreeSet<&Hash> = read.iter().collect();
        assert_eq!(distinct.len(), read.len(), "an object read twice");
        for hash in &read {
            if *hash != id.hash() && fresh.contains_key(hash) {
                assert!(
                    edits.keys().any(|name| in_range(name, &old[hash])),
                    "a node kept whole was read, though no edit falls in it"
                );
            }
        }
    }

    objects.extend(given.into_iter().map(|object| (object.hash, object.bytes)));
    (new, new_id)
}

fuzz_target!(|bytes: &[u8]| {
    let [n0, n1, pad, rest @ ..] = bytes else {
        return;
    };
    let n = usize::from(u16::from_le_bytes([*n0, *n1])) % 2_049;
    let prefix = "x".repeat(usize::from(*pad) % 201);
    let names: Vec<Name> = (0..n)
        .map(|i| Name::new(format!("{prefix}{i}")).unwrap())
        .collect();
    let mut tree = Tree {
        entries: names
            .iter()
            .zip(0u64..)
            .map(|(name, i)| (name.clone(), file(i)))
            .collect(),
    };
    let mut objects = Objects::new();
    let mut id = tree.build(|object| {
        objects.insert(object.hash, object.bytes);
    });

    let mut rounds = vec![Edits::new()];
    for record in rest.chunks_exact(4) {
        let &[op, a, b, c] = record else {
            continue;
        };
        if op >= 0xf0 {
            if rounds.len() < 4 {
                rounds.push(Edits::new());
            }
            continue;
        }
        let Some(edits) = rounds.last_mut() else {
            continue;
        };
        let at = (usize::from(a) << 8 | usize::from(b)) % n.max(1);
        let Some(base) = names.get(at) else {
            // An empty directory: only puts of new names.
            let name = Name::new(format!("{prefix}{a}.{b}.{c}")).unwrap();
            edits.insert(name, Some(file(u64::from(c))));
            continue;
        };
        let (name, entry) = match op % 5 {
            0 => (base.clone(), None),
            1 => (
                Name::new(format!("{base}!{c}")).unwrap(),
                Some(file(u64::from(c))),
            ),
            2 => (
                base.clone(),
                Some(file(u64::from(c) << (8 * (u32::from(op / 5) % 8)))),
            ),
            3 => (
                Name::new(format!("{prefix}{a}.{b}.{c}")).unwrap(),
                Some(file(u64::from(op))),
            ),
            _ => (
                base.clone(),
                Some(Entry::Dir {
                    tree: TreeId::of(record),
                    rollup: Rollup {
                        files: u64::from(a) << 40,
                        dirs: u64::from(b),
                        bytes: u64::from(c) << 56,
                    },
                }),
            ),
        };
        edits.insert(name, entry);
    }
    for edits in &rounds {
        (tree, id) = update(&tree, id, &mut objects, edits);
    }
});
