//! Updating a stored map: the layout a fresh build of the new entries would make, reading
//! and making only the nodes near the edits (see "Updating" in the
//! [module documentation](super)).
//!
//! The update walks the old layout from its root, in order, as a reader does, and feeds a
//! [`Builder`] what a fresh build of the new entries would see. For each node it meets:
//!
//! - if no edit falls in the node's range of keys, it offers the node whole to the builder,
//!   which keeps it, unread, when it is at the start of a node on every level up to the
//!   node's own: the fresh build would make that very node there;
//! - otherwise, or if the builder refuses it, it reads the node, checked as a reader checks
//!   it, and goes down into it: the entries of a node of level 0, with the edits that fall
//!   among them, go to the builder one at a time.
//!
//! What the builder makes is held until the end. Only then is it known whether the new map
//! is flat, and an edit that removes a key the map does not have fails the whole update; so
//! nothing reaches the sink of a failed update.
//!
//! **What is not done again.** Of the items of the nodes it reads, the update reuses what is
//! known of them:
//!
//! - a flat map that stays flat is not built again: its object is the old one's bytes with
//!   the edits applied, each run of old entries between two edits copied as it is, so no old
//!   entry is written or measured again;
//! - otherwise the entries of the nodes read go to the builder as they were decoded, owned:
//!   none is copied, and their names or paths, checked when they were read, are not checked
//!   again. The edits go to it by reference;
//! - what the hash test of the cut rule said of each item of a node read, where decoding ran
//!   it, goes with the item to the builder, which does not run it again: the test depends on
//!   the key, its level and the constants alone, the same in the old layout and the new;
//! - the size of each entry an edit replaces, removes or puts is computed from its parts,
//!   never measured by encoding it.

use std::collections::BTreeSet;
use std::ops::Range;

use super::read::{AsyncWalk, Place, descend_decoded, load_root_decoded};
use super::{
    BuildError, Builder, Built, Decoded, EntryOf, Fetch, Kept, Map, NewObject, Node, Params,
    ReadError, Top, UpdateError, entries_node, entries_size, pointers_node, write_node,
};
use crate::Hash;
use crate::shard::LayoutError;

/// An edit: the entry to put at a key, or `None` to remove the key.
pub(crate) type Edit<M> = (<M as Map>::Key, Option<<M as Map>::Value>);

/// What an update gives: the id of the new root, and the objects to store, the root last.
pub(crate) struct Updated {
    /// The hash of the new root.
    pub(crate) root: Hash,
    /// The objects of the new layout that the update made and that the old layout does not
    /// hold, in the order a build gives them: the root last, if it is new.
    pub(crate) objects: Vec<NewObject>,
}

/// Applies `edits`, sorted by key, each key once, to the map whose root is `root`, read from
/// `fetch`. For maps whose root may be flat: trees.
pub(crate) async fn update<M: Map, F: Fetch>(
    params: Params,
    root: Hash,
    edits: Vec<Edit<M>>,
    fetch: &mut F,
) -> Result<Updated, UpdateError<F::Error>> {
    check_edits::<M, F::Error>(params, &edits)?;
    let (bytes, decoded) = load_root_decoded::<M, F>(params, root, fetch).await?;
    if edits.is_empty() {
        return Ok(Updated {
            root,
            objects: Vec::new(),
        });
    }
    let mut update = Update::<M, F> {
        params,
        fetch,
        read: BTreeSet::from([root]),
        edits,
        next: 0,
        removed: 0,
        added: 0,
    };
    let Decoded {
        node,
        sizes,
        items,
        tested,
        ..
    } = decoded;
    match node {
        // A flat map is one object, read already: the new one is made from its bytes.
        Node::Entries(entries) => update.splice(entries, &bytes, &sizes, items),
        Node::Pointers(level, pointers) => {
            update.sharded(root, level.get(), pointers, tested).await
        }
    }
}

/// Checks that the edits come in order, each key once, and that the rule bounds every entry
/// they put: before reading anything.
fn check_edits<M: Map, E>(params: Params, edits: &[Edit<M>]) -> Result<(), UpdateError<E>> {
    let mut previous: Option<&M::Key> = None;
    for (key, value) in edits {
        if let Some(previous) = previous
            && previous >= key
        {
            return Err(UpdateError::OutOfOrder {
                previous: previous.to_string(),
                key: key.to_string(),
            });
        }
        previous = Some(key);
        if let Some(value) = value {
            params
                .check_item(M::key_bytes(key), M::entry_size(key, value))
                .map_err(|error| UpdateError::Item {
                    key: key.to_string(),
                    error,
                })?;
        }
    }
    Ok(())
}

/// The size of an entry, as the totals of a pointer count it.
fn entry_size<M: Map>(key: &M::Key, value: &M::Value) -> u64 {
    M::entry_size(key, value) as u64
}

/// A node of the old layout that the update keeps whole, and where it sits: what reading it
/// takes, if it turns out to be the new root.
struct Whole<M: Map> {
    pointer: M::Pointer,
    /// The level of the node that holds the pointer.
    parent_level: u8,
    /// Whether the node is the last of its level in the old layout.
    last: bool,
    /// The first key of the next node of its level in the old layout, if any.
    upper: Option<M::Key>,
    /// What the hash test of the cut rule said of the pointer's key, at the level of the node
    /// that holds it, if decoding that node ran it.
    tested: Option<bool>,
}

impl<M: Map> Kept<M> for Whole<M> {
    fn pointer(&self) -> &M::Pointer {
        &self.pointer
    }

    fn tested(&self) -> Option<bool> {
        self.tested
    }
}

/// A node of pointers of the old layout that the update went down into.
struct Frame<M: Map> {
    level: u8,
    pointers: Vec<M::Pointer>,
    /// What the hash test said of each pointer, where decoding the node ran it.
    tested: Vec<Option<bool>>,
    /// The next pointer to follow.
    next: usize,
    /// Whether the node is the last of its level.
    last: bool,
    /// The first key of the next node of its level, if any.
    upper: Option<M::Key>,
}

/// The state of an update.
struct Update<'a, M: Map, F> {
    params: Params,
    fetch: &'a mut F,
    /// The hashes of the old objects read. A node made again with the same bytes is not given
    /// again: the store has it.
    read: BTreeSet<Hash>,
    edits: Vec<Edit<M>>,
    /// The first edit not applied yet.
    next: usize,
    /// The sum of the sizes of the old entries that the edits applied so far replace or
    /// remove, saturating.
    removed: u64,
    /// The sum of the sizes of the entries they put, saturating.
    added: u64,
}

impl<M: Map, F: Fetch> Update<'_, M, F> {
    /// Whether an edit not applied yet comes before `upper`: whether one falls in the range
    /// of the node `upper` ends, since the edits before that node's first key were applied.
    fn edit_before(&self, upper: Option<&M::Key>) -> bool {
        self.edits
            .get(self.next)
            .is_some_and(|(key, _)| upper.is_none_or(|upper| key < upper))
    }

    /// Gives `builder` the entries of an old node of level 0, with the edits that come
    /// before `upper` applied, in order. `tested` says what the hash test said of each old
    /// entry, where decoding its node ran it.
    fn merge<S: FnMut(NewObject), K: Kept<M>>(
        &mut self,
        entries: Vec<EntryOf<M>>,
        tested: &[Option<bool>],
        upper: Option<&M::Key>,
        builder: &mut Builder<M, S, K>,
    ) -> Result<(), UpdateError<F::Error>> {
        let Self {
            edits,
            next,
            removed,
            added,
            ..
        } = self;
        let mut old = entries
            .into_iter()
            .enumerate()
            .map(|(i, entry)| (entry, tested.get(i).copied().flatten()))
            .peekable();
        loop {
            let edit = edits
                .get(*next)
                .filter(|(key, _)| upper.is_none_or(|upper| key < upper));
            // An old entry before the next edit goes as it is.
            if let Some(((key, value), test)) =
                old.next_if(|((old_key, _), _)| edit.is_none_or(|(key, _)| old_key < key))
            {
                builder.push_tested(key, value, test).map_err(rebuild)?;
                continue;
            }
            let Some((key, value)) = edit else {
                return Ok(());
            };
            *next += 1;
            if let Some(((old_key, old_value), _)) = old.next_if(|((old_key, _), _)| old_key == key)
            {
                *removed = removed.saturating_add(entry_size::<M>(&old_key, &old_value));
            } else if value.is_none() {
                return Err(UpdateError::Absent {
                    key: key.to_string(),
                });
            }
            if let Some(value) = value {
                *added = added.saturating_add(entry_size::<M>(key, value));
                builder.push_ref(key, value).map_err(rebuild)?;
            }
        }
    }

    /// Updates a flat map, read whole: `entries`, read from the object `bytes`, where they
    /// are written one after the other in `items`, each of the size `sizes` gives.
    ///
    /// If the new map fits in the flat limit too, its object is the old one with the edits
    /// applied: each run of old entries between two edits is copied as its bytes are, and
    /// only the entries the edits put are written. Whether it fits, the sizes of the old
    /// entries and of the edits tell. Else it is built from all its entries, and may still
    /// be flat, as one node of the rule.
    fn splice(
        &mut self,
        entries: Vec<EntryOf<M>>,
        bytes: &[u8],
        sizes: &[usize],
        items: Range<usize>,
    ) -> Result<Updated, UpdateError<F::Error>> {
        // Where each edit falls: the old entry it replaces or removes, or before which it
        // puts one. The edits come in order, so each search starts where the last ended.
        let mut places = Vec::with_capacity(self.edits.len());
        let (mut size, mut count) = (items.len(), entries.len());
        let mut at = 0;
        for (key, value) in &self.edits {
            at += entries[at..].partition_point(|(old, _)| old < key);
            let replaces = entries.get(at).is_some_and(|(old, _)| old == key);
            if replaces {
                size = size.saturating_sub(sizes.get(at).copied().unwrap_or(0));
                count -= 1;
            } else if value.is_none() {
                return Err(UpdateError::Absent {
                    key: key.to_string(),
                });
            }
            if let Some(value) = value {
                size = size.saturating_add(M::entry_size(key, value));
                count += 1;
            }
            places.push((at, replaces));
        }
        if size > self.params.flat {
            return self.build(entries);
        }
        // The runs of old entries kept between the edits, as their bytes are.
        let mut runs = Vec::with_capacity(places.len() + 1);
        let (mut from, mut start) = (0, items.start);
        for &(at, replaces) in &places {
            let end = start + sizes.get(from..at).map_or(0, |run| run.iter().sum());
            runs.push(bytes.get(start..end).ok_or_else(|| self.lost())?);
            (from, start) = if replaces {
                (at + 1, end + sizes.get(at).copied().unwrap_or(0))
            } else {
                (at, end)
            };
        }
        runs.push(bytes.get(start..items.end).ok_or_else(|| self.lost())?);
        let root = write_node(M::ROOT_TYPE, 0, count, size, |out| {
            let mut runs = runs.iter();
            for (key, value) in &self.edits {
                if let Some(run) = runs.next() {
                    out.extend_from_slice(run);
                }
                if let Some(value) = value {
                    M::write_entry(out, key, value);
                }
            }
            for run in runs {
                out.extend_from_slice(run);
            }
        });
        Ok(self.updated(Vec::new(), root))
    }

    /// The error of a flat map whose sizes, as decoding measured them, are not where its
    /// entries are: decoding can't give one.
    fn lost(&self) -> UpdateError<F::Error> {
        let root = self
            .read
            .first()
            .copied()
            .unwrap_or(Hash::from_bytes([0; 32]));
        UpdateError::Read(ReadError::Layout {
            hash: root,
            error: LayoutError::Totals,
        })
    }

    /// Builds the new map from scratch, from all the old entries: for a map small enough to
    /// read whole.
    fn build(&mut self, entries: Vec<EntryOf<M>>) -> Result<Updated, UpdateError<F::Error>> {
        self.next = 0;
        let mut made = Vec::new();
        let mut builder = Builder::<M, _>::new(self.params, |object| made.push(object));
        self.merge(entries, &[], None, &mut builder)?;
        let (built, _) = builder.finish().map_err(rebuild)?;
        let root = match built {
            Built::Flat { entries, bytes } => {
                write_node(M::ROOT_TYPE, 0, entries.len(), bytes.len(), |out| {
                    out.extend_from_slice(&bytes);
                })
            }
            Built::Sharded(root) => root,
        };
        Ok(self.updated(made, root))
    }

    /// Updates a sharded map whose root, of level `level`, holds `pointers`, of which
    /// `tested` says what the hash test said where decoding the root ran it.
    async fn sharded(
        &mut self,
        root: Hash,
        level: u8,
        pointers: Vec<M::Pointer>,
        tested: Vec<Option<bool>>,
    ) -> Result<Updated, UpdateError<F::Error>> {
        let old_size = entries_size::<M>(&pointers);
        let mut made = Vec::new();
        let mut builder =
            Builder::<M, _, Whole<M>>::sharded(self.params, |object| made.push(object));
        let mut stack = vec![Frame::<M> {
            level,
            pointers,
            tested,
            next: 0,
            last: true,
            upper: None,
        }];
        while let Some(frame) = stack.last_mut() {
            let Some(pointer) = frame.pointers.get(frame.next).cloned() else {
                stack.pop();
                continue;
            };
            let tested = frame.tested.get(frame.next).copied().flatten();
            frame.next += 1;
            let parent_level = frame.level;
            let last = frame.last && frame.next == frame.pointers.len();
            let upper = frame
                .pointers
                .get(frame.next)
                .map(|pointer| M::first(pointer).clone())
                .or_else(|| frame.upper.clone());
            let level = usize::from(parent_level.saturating_sub(1));
            let whole = Whole {
                pointer,
                parent_level,
                last,
                upper,
                tested,
            };
            // A node no edit falls in, offered whole; read if refused.
            let whole = if self.edit_before(whole.upper.as_ref()) {
                whole
            } else {
                match builder.push_node(level, whole, !last).map_err(rebuild)? {
                    None => continue,
                    Some(refused) => refused,
                }
            };
            let place = Place {
                parent_level,
                last,
                upper: whole.upper.as_ref().map(M::key_bytes),
            };
            let Decoded { node, tested, .. } =
                descend_decoded::<M, F>(self.params, self.fetch, &whole.pointer, &place).await?;
            self.read.insert(M::id(&whole.pointer));
            match node {
                Node::Entries(entries) => {
                    self.merge(entries, &tested, whole.upper.as_ref(), &mut builder)?;
                }
                Node::Pointers(level, pointers) => stack.push(Frame {
                    level: level.get(),
                    pointers,
                    tested,
                    next: 0,
                    last,
                    upper: whole.upper,
                }),
            }
        }

        // Every edit fell in the range of a node read: the last node of each level reaches
        // past every key. So the size of the new entries is known, and decides.
        let new_size = old_size
            .saturating_sub(self.removed)
            .saturating_add(self.added);
        if new_size <= self.params.flat as u64 {
            drop(builder);
            return self.flat(root).await;
        }
        let (top, _) = builder.finish_top().map_err(rebuild)?;
        let root_bytes = match top {
            Some(Top::Made(bytes)) => bytes,
            Some(Top::Kept(whole)) => self.kept_root(whole, new_size).await?,
            // Entries that fill more than one object, and no node: the sizes the old root
            // carries are not the ones below it.
            None => {
                return Err(ReadError::Layout {
                    hash: root,
                    error: LayoutError::Totals,
                }
                .into());
            }
        };
        Ok(self.updated(made, root_bytes))
    }

    /// The new map fits in the flat limit: reads the whole old one, which is small too, and
    /// builds it again.
    async fn flat(&mut self, root: Hash) -> Result<Updated, UpdateError<F::Error>> {
        let mut walk = AsyncWalk::<M, &mut F>::new(self.params, root, &mut *self.fetch);
        let mut entries = Vec::new();
        while let Some(entry) = walk.next().await {
            entries.push(entry?);
        }
        self.build(entries)
    }

    /// The root, when it is a node of the old layout kept whole: it alone is on its level.
    /// Reads it, and gives its bytes as a root. A node of one pointer is not a root: the
    /// root is then the first node below it with more. If that is a node of level 0, the map
    /// is one node of the rule, so flat: the root is that node's entries as a flat map. They
    /// are the new map's, `new_size` bytes of them.
    async fn kept_root(
        &mut self,
        whole: Whole<M>,
        new_size: u64,
    ) -> Result<Vec<u8>, UpdateError<F::Error>> {
        let Whole {
            mut pointer,
            mut parent_level,
            last,
            upper,
            ..
        } = whole;
        loop {
            let place = Place {
                parent_level,
                last,
                upper: upper.as_ref().map(M::key_bytes),
            };
            let decoded =
                descend_decoded::<M, F>(self.params, self.fetch, &pointer, &place).await?;
            let hash = M::id(&pointer);
            self.read.insert(hash);
            match decoded.node {
                Node::Pointers(level, pointers) => match <[_; 1]>::try_from(pointers) {
                    Ok([only]) => {
                        pointer = only;
                        parent_level = level.get();
                    }
                    Err(pointers) => {
                        return Ok(pointers_node::<M>(M::ROOT_TYPE, level.get(), &pointers));
                    }
                },
                // One node of entries, of the size the old layout's pointers carry once
                // edited, is a flat map; of another size, they lie.
                Node::Entries(entries) if M::FLAT_ROOT && decoded.entries_size == new_size => {
                    return Ok(entries_node::<M>(
                        M::ROOT_TYPE,
                        entries.iter().map(|(key, value)| (key, value)),
                    ));
                }
                Node::Entries(_) => {
                    return Err(ReadError::Layout {
                        hash,
                        error: LayoutError::Totals,
                    }
                    .into());
                }
            }
        }
    }

    /// The result: the objects made and the root, less the ones the old layout holds.
    fn updated(&self, made: Vec<NewObject>, root: Vec<u8>) -> Updated {
        let hash = M::ROOT_TYPE.hash(&root);
        let mut objects: Vec<NewObject> = made
            .into_iter()
            .filter(|object| !self.read.contains(&object.hash))
            .collect();
        if !self.read.contains(&hash) {
            objects.push(NewObject {
                ty: M::ROOT_TYPE,
                hash,
                bytes: root,
            });
        }
        Updated {
            root: hash,
            objects,
        }
    }
}

/// A builder fails only for a map past 255 levels, which only a forged old layout can claim.
fn rebuild<E>(error: BuildError) -> UpdateError<E> {
    UpdateError::Read(ReadError::Rebuild(error))
}
