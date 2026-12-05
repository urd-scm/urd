//! Reading a sharded map back from its root, checking on the way what one object can't show
//! (see the [module documentation](super)).
//!
//! A reader walks down from the root. For each node it reads, it knows what the pointer to it
//! says, whether the node is the last of its level (it was reached through last pointers
//! only), and the first key of the next node, if any: everything needed to check that the
//! node has its place in the layout.

use std::borrow::Borrow;
use std::vec;

use super::{EntryOf, LayoutError, Map, Node, Params, ReadError, encoded_len, first_cut};
use crate::Hash;
use crate::object::ObjectType;

/// The bytes of the object `hash`, checked against it.
pub(crate) fn fetch<R: FnMut(Hash) -> Option<Vec<u8>>>(
    read: &mut R,
    hash: Hash,
    ty: ObjectType,
) -> Result<Vec<u8>, ReadError> {
    let bytes = read(hash).ok_or(ReadError::Missing(hash))?;
    if ty.hash(&bytes) == hash {
        Ok(bytes)
    } else {
        Err(ReadError::WrongHash(hash))
    }
}

/// Reads and decodes the object a root id names. If the map is never flat, checks that the
/// root has a level and two pointers: a node of the same type may have neither.
fn load_root<M: Map, R: FnMut(Hash) -> Option<Vec<u8>>>(
    params: Params,
    root: Hash,
    read: &mut R,
) -> Result<Node<M>, ReadError> {
    let bytes = fetch(read, root, M::ROOT_TYPE)?;
    let node =
        M::decode_root(&bytes, params).map_err(|error| ReadError::Object { hash: root, error })?;
    let wrong = |error| Err(ReadError::Layout { hash: root, error });
    match &node {
        Node::Entries(_) if !M::FLAT_ROOT => wrong(LayoutError::Flat),
        Node::Pointers(_, pointers) if !M::FLAT_ROOT && pointers.len() < 2 => {
            wrong(LayoutError::TooFewPointers)
        }
        Node::Entries(_) | Node::Pointers(..) => Ok(node),
    }
}

/// Where a node sits, as the walk from the root knows it.
struct Place<'a, K> {
    /// The level of the node holding the pointer.
    parent_level: u8,
    /// Whether the node is the last of its level.
    last: bool,
    /// The first key of the next node of the level, if any.
    upper: Option<&'a K>,
}

/// Reads the node a pointer names, and checks it against the pointer and its place.
fn descend<M: Map, R: FnMut(Hash) -> Option<Vec<u8>>>(
    params: Params,
    read: &mut R,
    pointer: &M::Pointer,
    place: &Place<'_, M::Key>,
) -> Result<Node<M>, ReadError> {
    let hash = M::id(pointer);
    let bytes = fetch(read, hash, M::SHARD_TYPE)?;
    let node =
        M::decode_shard(&bytes, params).map_err(|error| ReadError::Object { hash, error })?;
    let wrong = |error| Err(ReadError::Layout { hash, error });

    // A node with pointers has a level of at least 1.
    let expected = place.parent_level.saturating_sub(1);
    if node.level() != expected {
        return wrong(LayoutError::Level {
            expected,
            found: node.level(),
        });
    }
    if node.first_key() != Some(M::first(pointer)) {
        return wrong(LayoutError::FirstKey);
    }
    if node.totals() != M::totals(pointer) || node.entries_size() != M::entries_size(pointer) {
        return wrong(LayoutError::Totals);
    }
    if !place.last {
        let items = node.items();
        let cut = first_cut(params, expected, &items).map_err(|error| ReadError::Object {
            hash,
            error: error.into(),
        })?;
        if cut != items.len().checked_sub(1) {
            return wrong(LayoutError::NotClosed);
        }
    }
    if let Some(upper) = place.upper
        && node.last_key().is_some_and(|last| last >= upper)
    {
        return wrong(LayoutError::OutOfOrder);
    }
    Ok(node)
}

/// Finds the entry `key` of the map whose root is `root`, reading one node per level and
/// checking each against the pointer to it.
pub(crate) fn lookup<M, Q, R>(
    params: Params,
    root: Hash,
    key: &Q,
    mut read: R,
) -> Result<Option<M::Value>, ReadError>
where
    M: Map,
    M::Key: Borrow<Q>,
    Q: Ord + ?Sized,
    R: FnMut(Hash) -> Option<Vec<u8>>,
{
    let mut node = load_root::<M, R>(params, root, &mut read)?;
    let mut last = true;
    let mut upper: Option<M::Key> = None;
    loop {
        let (level, pointers) = match node {
            Node::Entries(mut entries) => {
                let found = entries.binary_search_by(|(k, _)| k.borrow().cmp(key));
                return Ok(found.ok().map(|i| entries.swap_remove(i).1));
            }
            Node::Pointers(level, pointers) => (level.get(), pointers),
        };
        // The last pointer whose first key is at most `key`.
        let next = pointers.partition_point(|pointer| M::first(pointer).borrow() <= key);
        let Some(pointer) = next.checked_sub(1).and_then(|i| pointers.get(i)) else {
            return Ok(None);
        };
        last = last && next == pointers.len();
        upper = pointers
            .get(next)
            .map(|pointer| M::first(pointer).clone())
            .or(upper);
        let place = Place {
            parent_level: level,
            last,
            upper: upper.as_ref(),
        };
        node = descend::<M, R>(params, &mut read, pointer, &place)?;
    }
}

/// One node on the path from the root to the entries being read.
enum Frame<M: Map> {
    /// The entries of a node of level 0, still to give.
    Entries(vec::IntoIter<(M::Key, M::Value)>),
    /// The pointers of a node above, and the next one to follow.
    Pointers {
        level: u8,
        pointers: Vec<M::Pointer>,
        next: usize,
        last: bool,
        upper: Option<M::Key>,
    },
}

impl<M: Map> Frame<M> {
    fn new(node: Node<M>, last: bool, upper: Option<M::Key>) -> Self {
        match node {
            Node::Entries(entries) => Self::Entries(entries.into_iter()),
            Node::Pointers(level, pointers) => Self::Pointers {
                level: level.get(),
                pointers,
                next: 0,
                last,
                upper,
            },
        }
    }
}

/// What to do next in a walk.
enum Step<M: Map> {
    Give(M::Key, M::Value),
    Pop,
    Descend(M::Pointer, u8, bool, Option<M::Key>),
}

/// The entries of a map in order, read from its root. It holds one node per level.
pub(crate) struct Walk<M: Map, R> {
    params: Params,
    read: R,
    root: Hash,
    /// `None` until the root is read.
    stack: Option<Vec<Frame<M>>>,
    /// Whether the root has pointers.
    sharded: bool,
    /// The sum of the sizes of the entries given so far, counted until it passes the limit.
    seen: usize,
    /// Set after the last entry or the first error.
    done: bool,
}

impl<M: Map, R: FnMut(Hash) -> Option<Vec<u8>>> Walk<M, R> {
    /// A walk over the map whose root is `root`.
    pub(crate) fn new(params: Params, root: Hash, read: R) -> Self {
        Self {
            params,
            read,
            root,
            stack: None,
            sharded: false,
            seen: 0,
            done: false,
        }
    }

    /// The next entry, or `None` at the end.
    fn step(&mut self) -> Result<Option<EntryOf<M>>, ReadError> {
        let stack = if let Some(stack) = &mut self.stack {
            stack
        } else {
            let root = load_root::<M, R>(self.params, self.root, &mut self.read)?;
            self.sharded = matches!(root, Node::Pointers(..));
            self.stack.insert(vec![Frame::new(root, true, None)])
        };
        loop {
            let step: Step<M> = match stack.last_mut() {
                None => {
                    if self.sharded && self.seen <= self.params.limit {
                        return Err(ReadError::Layout {
                            hash: self.root,
                            error: LayoutError::Flat,
                        });
                    }
                    return Ok(None);
                }
                Some(Frame::Entries(entries)) => match entries.next() {
                    Some((key, value)) => Step::Give(key, value),
                    None => Step::Pop,
                },
                Some(Frame::Pointers {
                    level,
                    pointers,
                    next,
                    last,
                    upper,
                }) => match pointers.get(*next) {
                    None => Step::Pop,
                    Some(pointer) => {
                        let pointer = pointer.clone();
                        *next += 1;
                        let child_upper = pointers
                            .get(*next)
                            .map(|pointer| M::first(pointer).clone())
                            .or_else(|| upper.clone());
                        Step::Descend(
                            pointer,
                            *level,
                            *last && *next == pointers.len(),
                            child_upper,
                        )
                    }
                },
            };
            match step {
                Step::Give(key, value) => {
                    if self.sharded && self.seen <= self.params.limit {
                        self.seen += encoded_len(&M::entry_value(&key, &value));
                    }
                    return Ok(Some((key, value)));
                }
                Step::Pop => {
                    stack.pop();
                }
                Step::Descend(pointer, level, last, upper) => {
                    let place = Place {
                        parent_level: level,
                        last,
                        upper: upper.as_ref(),
                    };
                    let node = descend::<M, R>(self.params, &mut self.read, &pointer, &place)?;
                    stack.push(Frame::new(node, last, upper));
                }
            }
        }
    }
}

impl<M: Map, R: FnMut(Hash) -> Option<Vec<u8>>> Iterator for Walk<M, R> {
    type Item = Result<EntryOf<M>, ReadError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let step = self.step();
        if !matches!(step, Ok(Some(_))) {
            self.done = true;
        }
        step.transpose()
    }
}
