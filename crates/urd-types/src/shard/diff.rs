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

use super::read::{Frame, Place, Start, descend, load_root, seek};
use super::{Change, DiffError, Fetch, Map, Params, Side};
use crate::Hash;

/// What comes next on one side.
enum Head<M: Map> {
    /// An entry.
    Entry(M::Key, M::Value),
    /// A pointer to a node not read yet.
    Pointer(Unread<M>),
}

/// A pointer to a node not read yet, and the place of that node: what reading it takes.
struct Unread<M: Map> {
    pointer: M::Pointer,
    /// The level of the node that holds the pointer.
    parent_level: u8,
    /// Whether the node it names is the last of its level.
    last: bool,
    /// The first key of the next node of that level, if any.
    upper: Option<M::Key>,
}

/// One side of a comparison: a walk over one map, which can pass over a node unread.
struct Walk<M: Map> {
    side: Side,
    /// The root, until it is read.
    root: Option<Hash>,
    /// Where the walk starts, until it is there.
    start: Option<Start<M::Key>>,
    /// The nodes read on the path to the head, from the root.
    stack: Vec<Frame<M>>,
    head: Option<Head<M>>,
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
            let side = self.side;
            let node = load_root::<M, F>(params, root, fetch)
                .await
                .map_err(|error| DiffError::of(side, error))?;
            self.push(Frame::new(node, true, None));
        }
        Ok(())
    }

    /// Makes what comes next the head, if there is no head: the next entry of the node of
    /// level 0 being read, or else the next pointer of the lowest node with one left. No
    /// head after that is the end of the map.
    fn fill(&mut self) {
        if self.head.is_some() {
            return;
        }
        while let Some(frame) = self.stack.last_mut() {
            match frame {
                Frame::Entries(entries) => {
                    if let Some((key, value)) = entries.next() {
                        self.head = Some(Head::Entry(key, value));
                        return;
                    }
                }
                Frame::Pointers {
                    level,
                    pointers,
                    next,
                    last,
                    upper,
                } => {
                    if let Some(pointer) = pointers.get(*next) {
                        let pointer = pointer.clone();
                        *next += 1;
                        let child_upper = pointers
                            .get(*next)
                            .map(|pointer| M::first(pointer).clone())
                            .or_else(|| upper.clone());
                        self.head = Some(Head::Pointer(Unread {
                            pointer,
                            parent_level: *level,
                            last: *last && *next == pointers.len(),
                            upper: child_upper,
                        }));
                        return;
                    }
                }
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
        pointer: Unread<M>,
    ) -> Result<(), DiffError<F::Error>> {
        let place = Place {
            parent_level: pointer.parent_level,
            last: pointer.last,
            upper: pointer.upper.as_ref(),
        };
        let side = self.side;
        let node = descend::<M, F>(params, fetch, &pointer.pointer, &place)
            .await
            .map_err(|error| DiffError::of(side, error))?;
        self.push(Frame::new(node, pointer.last, pointer.upper));
        Ok(())
    }
}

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
    /// `None` is the map with no entry.
    pub(crate) fn new(params: Params, before: Option<Hash>, after: Option<Hash>) -> Self {
        Self::starting(params, before, after, None)
    }

    /// A comparison of the two maps that gives what differs at or after `start`, or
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
            self.before.fill();
            self.after.fill();
            // Both heads are taken; what is not used goes back.
            match (self.before.head.take(), self.after.head.take()) {
                (None, None) => return Ok(None),
                (Some(Head::Entry(key, value)), None) => {
                    return Ok(Some((key, Change::Removed(value))));
                }
                (None, Some(Head::Entry(key, value))) => {
                    return Ok(Some((key, Change::Added(value))));
                }
                (Some(Head::Pointer(pointer)), None) => {
                    self.before.descend(params, fetch, pointer).await?;
                }
                (None, Some(Head::Pointer(pointer))) => {
                    self.after.descend(params, fetch, pointer).await?;
                }
                (Some(Head::Entry(key, before)), Some(Head::Entry(other, after))) => {
                    match key.cmp(&other) {
                        Ordering::Less => {
                            self.after.head = Some(Head::Entry(other, after));
                            return Ok(Some((key, Change::Removed(before))));
                        }
                        Ordering::Greater => {
                            self.before.head = Some(Head::Entry(key, before));
                            return Ok(Some((other, Change::Added(after))));
                        }
                        Ordering::Equal => {
                            if before != after {
                                return Ok(Some((key, Change::Changed { before, after })));
                            }
                        }
                    }
                }
                (Some(Head::Entry(key, value)), Some(Head::Pointer(pointer))) => {
                    if key < *M::first(&pointer.pointer) {
                        self.after.head = Some(Head::Pointer(pointer));
                        return Ok(Some((key, Change::Removed(value))));
                    }
                    self.before.head = Some(Head::Entry(key, value));
                    self.after.descend(params, fetch, pointer).await?;
                }
                (Some(Head::Pointer(pointer)), Some(Head::Entry(key, value))) => {
                    if key < *M::first(&pointer.pointer) {
                        self.before.head = Some(Head::Pointer(pointer));
                        return Ok(Some((key, Change::Added(value))));
                    }
                    self.after.head = Some(Head::Entry(key, value));
                    self.before.descend(params, fetch, pointer).await?;
                }
                (Some(Head::Pointer(before)), Some(Head::Pointer(after))) => {
                    // By key, then the higher node first.
                    let order = M::first(&before.pointer)
                        .cmp(M::first(&after.pointer))
                        .then(after.parent_level.cmp(&before.parent_level));
                    match order {
                        // The same node at the same place on both sides: passed over.
                        Ordering::Equal if M::id(&before.pointer) == M::id(&after.pointer) => {}
                        Ordering::Less | Ordering::Equal => {
                            self.after.head = Some(Head::Pointer(after));
                            self.before.descend(params, fetch, before).await?;
                        }
                        Ordering::Greater => {
                            self.before.head = Some(Head::Pointer(before));
                            self.after.descend(params, fetch, after).await?;
                        }
                    }
                }
            }
        }
    }
}
