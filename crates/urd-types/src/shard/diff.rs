//! Comparing two stored maps: what differs between their entries, reading only the nodes of
//! each layout that the other does not hold (see "Comparing" in the
//! [module documentation](super)).
//!
//! Each side is walked as a reader walks a map, with a stack of the nodes on the path from its
//! root. What comes next on a side is its **head**: an entry, or a pointer to a node not read
//! yet, which stands for the entries below it, all at or after its key. The two heads are
//! merged by key, as two sorted lists of entries are:
//!
//! - an entry whose key comes before the other head's is on its side only;
//! - two entries at one key are compared;
//! - a pointer whose key is not after the other head's is read and gone down into, since what
//!   is below it may come first; of two pointers at one key, the one to the higher node is
//!   read first, which brings both sides down to one level;
//! - two pointers at one key to the same node, of the same level, are passed over on both
//!   sides, unread.
//!
//! A comparison may start in the middle ([`Start`]): each side then moves each node it reads
//! to the place, as a walk that starts there does, until it is there. What comes next on
//! each side is then what that side holds at or after the start, and the heads are merged by
//! the same rules: two pointers to the same node over the place are passed over too, since
//! the same entries, from the place on, come next on both sides.

use std::cmp::Ordering;

use super::read::{Frame, Place, Start, View, descend, load_root, seek, upper_key};
use super::{Change, DiffError, EntryOf, Fetch, FetchError, Map, Params, ReadError, Side};
use crate::Hash;

/// What comes next on one side: an item of a node on the path, by the depth of the node in
/// the stack and the item's place in it.
#[derive(Clone, Copy)]
enum Head {
    /// An entry.
    Entry { depth: usize, index: usize },
    /// A pointer to a node not read yet.
    Pointer(Unread),
}

/// A pointer to a node not read yet, and the place of that node: what reading it takes.
#[derive(Clone, Copy)]
struct Unread {
    /// The depth in the stack of the node that holds the pointer.
    depth: usize,
    /// The place of the pointer in that node.
    index: usize,
    /// The node it names.
    id: Hash,
    /// The level of the node that holds the pointer.
    parent_level: u8,
    /// Whether the node it names is the last of its level.
    last: bool,
    /// The first key of the next node of that level, if any: see [`Frame::upper`].
    upper: Option<(usize, usize)>,
}

/// One side of a comparison: a walk over one map, which can pass over a node unread.
///
/// A head names an item of a node on the stack, and a frame names the first key of the node
/// after its own by an item of a node below it on the stack: neither is popped while they
/// are there, since a node is popped only once its items are all taken and the nodes read
/// through it are popped.
struct Walk<M: Map> {
    side: Side,
    /// The root, until it is read.
    root: Option<Hash>,
    /// Where the walk starts, until it is there.
    start: Option<Start<M::Key>>,
    /// The nodes read on the path to the head, from the root.
    stack: Vec<Frame<M>>,
    head: Option<Head>,
}

impl<M: Map> Walk<M> {
    fn new(side: Side, root: Option<Hash>, start: Option<Start<M::Key>>) -> Self {
        Self {
            side,
            root,
            start,
            stack: Vec::new(),
            head: None,
        }
    }

    /// The error of this side.
    fn wrong<E>(&self, error: impl Into<FetchError<E>>) -> DiffError<E> {
        DiffError::of(self.side, error.into())
    }

    /// Takes the frame of a node just read: moved to the place of the start, until the walk
    /// is there.
    fn push(&mut self, mut frame: Frame<M>) {
        seek(&mut self.start, &mut frame);
        self.stack.push(frame);
    }

    /// Reads the root, if it is not read yet.
    async fn start<F: Fetch>(
        &mut self,
        params: Params,
        fetch: &mut F,
    ) -> Result<(), DiffError<F::Error>> {
        if let Some(root) = self.root.take() {
            let node = load_root::<M, F>(params, root, fetch, false)
                .await
                .map_err(|error| self.wrong(error))?;
            self.push(Frame::new(node, true, None));
        }
        Ok(())
    }

    /// The node at `depth` on the stack.
    fn node(&self, depth: usize) -> &View<M> {
        &self.stack[depth].node
    }

    /// The key of the item `index` of the node at `depth`, as bytes.
    fn key(&self, depth: usize, index: usize) -> &[u8] {
        self.node(depth).key(index)
    }

    /// The entry `index` of the node at `depth`, built.
    fn entry(&self, depth: usize, index: usize) -> Result<EntryOf<M>, ReadError> {
        self.node(depth).entry(index)
    }

    /// Makes what comes next the head, if there is no head: the next entry of the node of
    /// level 0 being read, or else the next pointer of the lowest node with one left. No
    /// head after that is the end of the map.
    fn fill(&mut self) -> Result<(), ReadError> {
        if self.head.is_some() {
            return Ok(());
        }
        loop {
            let depth = self.stack.len().wrapping_sub(1);
            let Some(frame) = self.stack.last_mut() else {
                return Ok(());
            };
            let index = frame.next;
            if index < frame.node.len() {
                frame.next += 1;
                let frame = &self.stack[depth];
                let head = if frame.node.level() == 0 {
                    Head::Entry { depth, index }
                } else {
                    let (last, upper) = frame.below(depth, index);
                    Head::Pointer(Unread {
                        depth,
                        index,
                        id: frame.node.pointer(index)?.id,
                        parent_level: frame.node.level(),
                        last,
                        upper,
                    })
                };
                self.head = Some(head);
                return Ok(());
            }
            self.stack.pop();
        }
    }

    /// Reads the node `pointer` names, checks it as a reader checks it, and goes down into
    /// it: its first item comes next.
    async fn descend<F: Fetch>(
        &mut self,
        params: Params,
        fetch: &mut F,
        pointer: Unread,
    ) -> Result<(), DiffError<F::Error>> {
        let place = Place {
            parent_level: pointer.parent_level,
            last: pointer.last,
            upper: upper_key(&self.stack, pointer.upper),
        };
        let pointing = self
            .node(pointer.depth)
            .pointer(pointer.index)
            .map_err(|error| self.wrong(error))?;
        let node = descend::<M, F>(params, fetch, &pointing, &place, false)
            .await
            .map_err(|error| self.wrong(error))?;
        self.push(Frame::new(node, pointer.last, pointer.upper));
        Ok(())
    }
}

/// A key whose entry differs, and what each side holds there.
type Differs<M> = (<M as Map>::Key, Change<<M as Map>::Value>);

/// A comparison of two maps, which reads from a store it is given at each step: a comparison
/// of whole trees runs one per directory on its path, all from one store.
pub(crate) struct Compare<M: Map> {
    params: Params,
    before: Walk<M>,
    after: Walk<M>,
    /// Set after the last item or the first error.
    done: bool,
}

impl<M: Map> Compare<M>
where
    M::Value: PartialEq,
{
    /// A comparison of the map whose root is `before` with the map whose root is `after`;
    /// `None` is the map with no entry. It gives what differs at or after `start`, or
    /// everywhere.
    pub(crate) fn starting(
        params: Params,
        before: Option<Hash>,
        after: Option<Hash>,
        start: Option<Start<M::Key>>,
    ) -> Self {
        // Equal roots hold the same entries: nothing differs, and nothing is read.
        let (before, after) = if before == after {
            (None, None)
        } else {
            (before, after)
        };
        Self {
            params,
            before: Walk::new(Side::Before, before, start.clone()),
            after: Walk::new(Side::After, after, start),
            done: false,
        }
    }

    /// The next key whose entry differs, and what each side holds there; `None` at the end.
    /// After an error, `None`.
    pub(crate) async fn next<F: Fetch>(
        &mut self,
        fetch: &mut F,
    ) -> Option<Result<(M::Key, Change<M::Value>), DiffError<F::Error>>> {
        if self.done {
            return None;
        }
        let step = self.step(fetch).await;
        if !matches!(step, Ok(Some(_))) {
            self.done = true;
        }
        step.transpose()
    }

    async fn step<F: Fetch>(
        &mut self,
        fetch: &mut F,
    ) -> Result<Option<(M::Key, Change<M::Value>)>, DiffError<F::Error>> {
        let params = self.params;
        self.before.start(params, fetch).await?;
        self.after.start(params, fetch).await?;
        loop {
            self.before
                .fill()
                .map_err(|error| self.before.wrong(error))?;
            self.after.fill().map_err(|error| self.after.wrong(error))?;
            let (before, after) = (&self.before, &self.after);
            // A head is taken when it is used, and left for the next step when it is not.
            match (before.head, after.head) {
                (None, None) => return Ok(None),
                (Some(Head::Entry { depth, index }), None) => {
                    let (key, value) = self.removed(depth, index)?;
                    return Ok(Some((key, Change::Removed(value))));
                }
                (None, Some(Head::Entry { depth, index })) => {
                    let (key, value) = self.added(depth, index)?;
                    return Ok(Some((key, Change::Added(value))));
                }
                (Some(Head::Pointer(pointer)), None) => {
                    self.before.head = None;
                    self.before.descend(params, fetch, pointer).await?;
                }
                (None, Some(Head::Pointer(pointer))) => {
                    self.after.head = None;
                    self.after.descend(params, fetch, pointer).await?;
                }
                (Some(Head::Entry { depth, index }), Some(Head::Entry { depth: d, index: i })) => {
                    if let Some(change) = self.entries((depth, index), (d, i))? {
                        return Ok(Some(change));
                    }
                }
                (Some(Head::Entry { depth, index }), Some(Head::Pointer(pointer))) => {
                    let first = after.key(pointer.depth, pointer.index);
                    if M::compare_key_bytes(before.key(depth, index), first) == Ordering::Less {
                        let (key, value) = self.removed(depth, index)?;
                        return Ok(Some((key, Change::Removed(value))));
                    }
                    self.after.head = None;
                    self.after.descend(params, fetch, pointer).await?;
                }
                (Some(Head::Pointer(pointer)), Some(Head::Entry { depth, index })) => {
                    let first = before.key(pointer.depth, pointer.index);
                    if M::compare_key_bytes(after.key(depth, index), first) == Ordering::Less {
                        let (key, value) = self.added(depth, index)?;
                        return Ok(Some((key, Change::Added(value))));
                    }
                    self.before.head = None;
                    self.before.descend(params, fetch, pointer).await?;
                }
                (Some(Head::Pointer(first)), Some(Head::Pointer(other))) => {
                    // By key, then the higher node first.
                    let order = M::compare_key_bytes(
                        before.key(first.depth, first.index),
                        after.key(other.depth, other.index),
                    )
                    .then(other.parent_level.cmp(&first.parent_level));
                    match order {
                        // The same node at the same place on both sides: passed over.
                        Ordering::Equal if first.id == other.id => {
                            self.before.head = None;
                            self.after.head = None;
                        }
                        Ordering::Less | Ordering::Equal => {
                            self.before.head = None;
                            self.before.descend(params, fetch, first).await?;
                        }
                        Ordering::Greater => {
                            self.after.head = None;
                            self.after.descend(params, fetch, other).await?;
                        }
                    }
                }
            }
        }
    }

    /// Compares the heads of both sides, entries at `before` and `after` (depth and index):
    /// what differs, if anything, taking the heads it uses.
    fn entries<E>(
        &mut self,
        (depth, index): (usize, usize),
        (other_depth, other_index): (usize, usize),
    ) -> Result<Option<Differs<M>>, DiffError<E>> {
        let (before, after) = (&self.before, &self.after);
        let key = before.key(depth, index);
        Ok(
            match M::compare_key_bytes(key, after.key(other_depth, other_index)) {
                Ordering::Less => {
                    let (key, value) = self.removed(depth, index)?;
                    Some((key, Change::Removed(value)))
                }
                Ordering::Greater => {
                    let (key, value) = self.added(other_depth, other_index)?;
                    Some((key, Change::Added(value)))
                }
                // Two entries of one map are equal exactly when their bytes are, their
                // encoding being canonical: those that differ are built, and their values
                // compared all the same.
                Ordering::Equal
                    if before.node(depth).item(index)
                        == after.node(other_depth).item(other_index) =>
                {
                    self.before.head = None;
                    self.after.head = None;
                    None
                }
                Ordering::Equal => {
                    let (key, before) = self.removed(depth, index)?;
                    let (_, after) = self.added(other_depth, other_index)?;
                    (before != after).then_some((key, Change::Changed { before, after }))
                }
            },
        )
    }

    /// Takes the head of the side before, entry `index` of its node at `depth`, built.
    fn removed<E>(&mut self, depth: usize, index: usize) -> Result<EntryOf<M>, DiffError<E>> {
        self.before.head = None;
        let side = &self.before;
        side.entry(depth, index).map_err(|error| side.wrong(error))
    }

    /// Takes the head of the side after, entry `index` of its node at `depth`, built.
    fn added<E>(&mut self, depth: usize, index: usize) -> Result<EntryOf<M>, DiffError<E>> {
        self.after.head = None;
        let side = &self.after;
        side.entry(depth, index).map_err(|error| side.wrong(error))
    }
}
