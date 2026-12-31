//! Moving the base of a workspace: [`Vfs::move_base`].
//!
//! The move compares the two trees, going down only where they differ, and there only into
//! the directories whose entries the core numbered or the overlay changed: below any other,
//! the workspace shows the new tree as it is, and nothing was ever given of it. A directory
//! whose tree is the old base's at its path is *level*: its entries not changed by deltas
//! take the new tree's at once, through its tree; elsewhere (a directory made or moved in
//! the workspace) each one the trees change takes the new tree's through a delta. A name
//! the workspace changed is merged (see the [crate documentation](crate#moving-the-base)).
//!
//! A directory it goes into keeps its old tree's entries and what differs in the new one:
//! its new listing is made from them when something needs it, so that a move costs what
//! differs, not the size of the directories loaded.
//!
//! It runs in rounds. A round walks the trees under the lock without changing anything but
//! what memory holds, and notes what it lacks: comparisons of two trees, listings, contents,
//! and line merges, whose sides it reads then, to be merged by the ladder and written to
//! files of their own outside the lock, side by side. Each pair of trees is compared once, reading each of their nodes once; the rounds
//! after it take the comparison as made. Once a round lacks nothing, a second walk in the
//! same hold of the lock makes the changes, as one group for the overlay, which a sync makes
//! durable before the move returns.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::Arc;
use std::time::SystemTime;

use futures_util::future::{join_all, join5};
use urd_env::{Env, File as _, FileOf};
use urd_text::{ATTRIBUTES_FILE, Attributes, Command, Resolution, Settled};
use urd_types::changeset::FileKind;
use urd_types::id::{ContentId, TreeId};
use urd_types::path::{Name, RepoPath};
use urd_types::shard::Change;
use urd_types::tree::{self, Entry as BaseEntry};

use crate::cache::FileCache;
use crate::conflict::{
    Conflict, ConflictKind, MoveLabels, MoveReport, Refused, Regenerate, Resolved,
};
use crate::error::{Errno, VfsError};
use crate::journal::JournalKind;
use crate::merging::{MAX_ATTRIBUTES_BYTES, Merged, Merging, Records, Resolver};
use crate::overlay::{Overlay, PinRecord, StateOp, WorkspaceRecord};
use crate::request::ROOT;
use crate::source::Source;
use crate::status::FileInfo;
use crate::vfs::state::{
    Body, Changes, Content, EXEC_PERM, FILE_PERM, Listing, Node, State, Stop, base_kind,
    find_entry, patched,
};
use crate::vfs::walk::hash_file;
use crate::vfs::{Invalidation, Vfs};

/// A file of one side at a name: a file or a link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Side {
    kind: FileKind,
    content: ContentId,
    size: u64,
}

impl Side {
    fn of(entry: Option<BaseEntry>) -> Option<Self> {
        match entry? {
            BaseEntry::File {
                content,
                size,
                kind,
            } => Some(Self {
                kind,
                content,
                size,
            }),
            BaseEntry::Dir { .. } | BaseEntry::Conflict { .. } => None,
        }
    }

    fn info(self) -> FileInfo {
        FileInfo {
            kind: self.kind,
            content: self.content,
            size: self.size,
        }
    }

    fn is_link(self) -> bool {
        self.kind == FileKind::Symlink
    }
}

/// The tree of `entry`, if it is a directory.
fn tree_of(entry: Option<BaseEntry>) -> Option<TreeId> {
    match entry? {
        BaseEntry::Dir { tree, .. } => Some(tree),
        BaseEntry::File { .. } | BaseEntry::Conflict { .. } => None,
    }
}

/// Whether `entry` is a directory with nothing in it.
fn is_empty_dir(entry: Option<BaseEntry>) -> bool {
    matches!(entry, Some(BaseEntry::Dir { rollup, .. }) if rollup.files == 0 && rollup.dirs == 0)
}

/// Whether `change` names a conflict on either side.
fn holds_conflict(change: &Change<BaseEntry>) -> bool {
    let (before, after) = sides(change);
    [before, after]
        .iter()
        .any(|entry| matches!(entry, Some(BaseEntry::Conflict { .. })))
}

/// What differs between the listings `before` and `after`, both sorted by name: the changes
/// that make one the other.
fn listing_changes(before: &Listing, after: &Listing) -> Changes {
    let mut changes = Vec::new();
    let (mut old, mut new) = (before.iter().peekable(), after.iter().peekable());
    loop {
        let change = match (old.peek(), new.peek()) {
            (None, None) => return changes,
            (Some((name, entry)), None) => {
                old.next();
                (name.clone(), Change::Removed(*entry))
            }
            (None, Some((name, entry))) => {
                new.next();
                (name.clone(), Change::Added(*entry))
            }
            (Some((a, before)), Some((b, after))) => match a.cmp(b) {
                std::cmp::Ordering::Less => {
                    old.next();
                    (a.clone(), Change::Removed(*before))
                }
                std::cmp::Ordering::Greater => {
                    new.next();
                    (b.clone(), Change::Added(*after))
                }
                std::cmp::Ordering::Equal => {
                    let (name, before, after) = (a.clone(), *before, *after);
                    old.next();
                    new.next();
                    if before == after {
                        continue;
                    }
                    (name, Change::Changed { before, after })
                }
            },
        };
        changes.push(change);
    }
}

/// What each tree holds at a name that differs.
fn sides(change: &Change<BaseEntry>) -> (Option<BaseEntry>, Option<BaseEntry>) {
    match *change {
        Change::Added(after) => (None, Some(after)),
        Change::Removed(before) => (Some(before), None),
        Change::Changed { before, after } => (Some(before), Some(after)),
    }
}

/// The path of `name` in the directory at `path` (`None` for the root).
fn join(path: Option<&RepoPath>, name: &Name) -> Result<RepoPath, Stop> {
    match path {
        None => RepoPath::new(name.as_str()),
        Some(path) => path.join(name),
    }
    .map_err(|_| Stop::Fail(Errno::NameTooLong))
}

/// What differs between two trees, to any depth: their files.
type FileChanges = Vec<(RepoPath, Change<tree::File>)>;

/// The comparisons of trees a move made, kept from one round to the next.
#[derive(Default)]
struct Compared {
    /// By name, for each pair of trees.
    names: BTreeMap<(Option<TreeId>, Option<TreeId>), Arc<Changes>>,
    /// By file, for each pair of trees.
    files: BTreeMap<(TreeId, TreeId), Arc<FileChanges>>,
}

/// The file the workspace has at a name, and where its bytes are.
type FileAt<F> = (Side, Bytes<F>);

/// What the workspace has at a name: its file, its directory, and the number the name shows.
type WorkspaceAt<F> = (Option<FileAt<F>>, Option<u64>, Option<u64>);

/// What the workspace holds at a name of a directory.
#[derive(Clone, Copy)]
enum Local {
    None,
    /// An entry of the directory's tree, which no delta changes.
    Listed(BaseEntry),
    /// A changed inode.
    Node(u64),
}

/// Where the bytes of the workspace's file are.
#[derive(Clone)]
enum Bytes<F> {
    Overlay(Arc<F>),
    Base(ContentId),
}

/// The content a merge gives a file.
#[derive(Clone)]
enum Taken {
    Local,
    Other,
    Merged(MergeKey),
}

/// What a merge gives the file part of a name.
enum Out {
    /// What the workspace has: a file or none.
    Local,
    /// No file.
    Absent,
    /// A file of this kind and content.
    New { kind: FileKind, content: Taken },
}

/// What a name holds after the move.
#[derive(Clone, Copy)]
enum After {
    /// What it held.
    Same,
    /// Nothing.
    Gone,
    /// The changed inode `ino`.
    Node(u64),
    /// The entry of the directory's new tree.
    Plain,
}

/// The inputs of a line merge: the path of the file, and the contents of the three sides.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct MergeKey {
    path: RepoPath,
    base: Option<ContentId>,
    local: ContentId,
    other: ContentId,
}

/// What a line merge gave.
pub(crate) enum Outcome<F> {
    /// Bytes, in the synced file of the overlay numbered `key`: the merge, or, if not clean,
    /// the merge with conflict markers, or the other side's file for a command to make
    /// again.
    File {
        key: u64,
        file: Arc<F>,
        size: u64,
        id: ContentId,
        clean: bool,
        /// What each step of the ladder settled.
        settled: Vec<Settled>,
        /// The command that makes the file again.
        regenerate: Option<Command>,
        /// The commands the ladder did not run, as the caller's commands do not allow them.
        refused: Vec<Command>,
        /// The conflicts left, to learn from once committed.
        record: Option<Arc<Resolution>>,
    },
    /// A side is not text; with the command of the rule `regenerate` that would have
    /// settled it, had the caller's commands allowed it.
    Binary(Option<Command>),
    /// A side has too many lines.
    TooLarge,
}

/// The three sides of a line merge, read under the lock, to be merged and written outside
/// it, to the file of the overlay numbered `key`.
struct Made {
    key: u64,
    base: Vec<u8>,
    local: Vec<u8>,
    other: Vec<u8>,
}

/// What a round of the move lacks.
#[derive(Default)]
struct Wants {
    names: BTreeSet<(Option<TreeId>, Option<TreeId>)>,
    files: BTreeSet<(TreeId, TreeId)>,
    trees: BTreeSet<TreeId>,
    contents: BTreeSet<ContentId>,
    merges: Vec<(MergeKey, Made)>,
}

impl Wants {
    fn is_empty(&self) -> bool {
        self.names.is_empty()
            && self.files.is_empty()
            && self.trees.is_empty()
            && self.contents.is_empty()
            && self.merges.is_empty()
    }
}

/// What a move is given, and what its rounds keep from one to the next.
struct Moving<'a, E: Env> {
    to: TreeId,
    labels: &'a MoveLabels,
    merging: &'a Merging,
    /// The files whose conflicts an earlier move left, to learn from.
    recorded: &'a BTreeSet<RepoPath>,
    /// What the merges use, made at the first round that merges.
    resolver: Option<Arc<Resolver>>,
    /// The merges written, to be let go if the move doesn't take them.
    outcomes: BTreeMap<MergeKey, Outcome<FileOf<E>>>,
}

/// What the rounds of a move did.
struct Moved {
    report: MoveReport,
    /// The files of the overlay the move let go.
    retired: Vec<u64>,
    /// The merges taken.
    used: BTreeSet<MergeKey>,
    /// The conflicts each merged file holds, none if clean.
    records: Vec<(RepoPath, Option<Arc<Resolution>>)>,
    /// The files to learn from, and their bytes.
    learn: Vec<(RepoPath, Vec<u8>)>,
}

/// A walk of the two trees: looking for what it lacks, or making the changes.
struct Walk<'a, E: Env, O> {
    state: &'a mut State<FileOf<E>>,
    cache: &'a FileCache<E>,
    overlay: &'a O,
    compared: &'a Compared,
    outcomes: &'a BTreeMap<MergeKey, Outcome<FileOf<E>>>,
    /// The files whose conflicts an earlier move left, to learn from.
    recorded: &'a BTreeSet<RepoPath>,
    max_merge: u64,
    now: SystemTime,
    /// Whether the walk makes the changes; otherwise it only notes what it lacks, and
    /// changes nothing but what memory holds.
    apply: bool,
    wants: Wants,
    merged: Vec<RepoPath>,
    conflicts: Vec<Conflict>,
    notified: Vec<RepoPath>,
    /// The files of the overlay the move let go.
    retired: Vec<u64>,
    /// The merges the move took.
    used: BTreeSet<MergeKey>,
    /// The files the ladder settled conflicts of.
    resolved: Vec<Resolved>,
    /// The files to make again by a command.
    regenerate: Vec<Regenerate>,
    /// The commands the merges did not run, as the caller's commands do not allow them.
    refused: Vec<Refused>,
    /// The conflicts each merged file holds, to learn from once committed: none if clean.
    records: Vec<(RepoPath, Option<Arc<Resolution>>)>,
    /// The files whose conflicts an earlier move left, now the same in the workspace and
    /// in the tree moved to: their bytes, to learn from.
    learn: Vec<(RepoPath, Vec<u8>)>,
}

impl<E: Env, O: Overlay<File = FileOf<E>>> Walk<'_, E, O> {
    /// Notes that the walk lacks what `stop` asks for; fails if it makes the changes.
    fn lack(&mut self, stop: Stop) -> Result<(), Stop> {
        match stop {
            Stop::Tree(id) if !self.apply => {
                self.wants.trees.insert(id);
                Ok(())
            }
            Stop::Content(id) if !self.apply => {
                self.wants.contents.insert(id);
                Ok(())
            }
            Stop::Fail(errno) => Err(Stop::Fail(errno)),
            Stop::Tree(_) | Stop::Content(_) => Err(Stop::Fail(Errno::Io)),
        }
    }

    /// What differs between the trees `a` and `b`, by name; `None` if they were not
    /// compared yet, which is noted.
    fn changes(
        &mut self,
        a: Option<TreeId>,
        b: Option<TreeId>,
    ) -> Result<Option<Arc<Changes>>, Stop> {
        match self.compared.names.get(&(a, b)) {
            Some(changes) => Ok(Some(Arc::clone(changes))),
            None if !self.apply => {
                self.wants.names.insert((a, b));
                Ok(None)
            }
            None => Err(Stop::Fail(Errno::Io)),
        }
    }

    /// The bytes of the content `id`; `None` if the cache lacks it, which is noted.
    fn content(&mut self, id: ContentId) -> Result<Option<Vec<u8>>, Stop> {
        if id == ContentId::of(b"") {
            return Ok(Some(Vec::new()));
        }
        match self.cache.open_content(id) {
            Ok(Some(file)) => Ok(Some(State::read_all(&file)?)),
            Ok(None) => {
                self.lack(Stop::Content(id))?;
                Ok(None)
            }
            Err(error) => Err(Stop::Fail(Errno::of_io(&error))),
        }
    }

    fn note(&mut self, path: &RepoPath) {
        if self.apply {
            self.notified.push(path.clone());
        }
    }

    fn entry(&mut self, dir: u64, name: &Name) {
        if self.apply {
            self.state.invalidations.push(Invalidation::Entry {
                parent: dir,
                name: name.clone(),
            });
        }
    }

    fn inode(&mut self, ino: u64) {
        if self.apply {
            self.state.invalidations.push(Invalidation::Inode { ino });
        }
    }

    fn conflict(
        at: &RepoPath,
        kind: ConflictKind,
        base: Option<Side>,
        local: Option<Side>,
        other: Option<Side>,
    ) -> Conflict {
        Conflict {
            path: at.clone(),
            kind,
            base: base.map(Side::info),
            local: local.map(Side::info),
            other: other.map(Side::info),
        }
    }

    /// Moves the whole workspace from `from` to `to`.
    fn run(&mut self, from: TreeId, to: TreeId) -> Result<(), Stop> {
        if self.state.dir(ROOT)?.original != Some(from) {
            return Err(Stop::Fail(Errno::Io));
        }
        self.dir(ROOT, None, Some(from), Some(to))?;
        if self.apply && from != to {
            self.state.base = to;
            let created = self.state.created;
            self.state
                .ops
                .push(StateOp::Workspace(WorkspaceRecord { base: to, created }));
        }
        Ok(())
    }

    /// Moves the directory `dir`, in memory, at `path`, from the tree `a` to the tree `b`.
    /// Gives whether what it shows changed.
    fn dir(
        &mut self,
        dir: u64,
        path: Option<&RepoPath>,
        a: Option<TreeId>,
        b: Option<TreeId>,
    ) -> Result<bool, Stop> {
        if a == b {
            return Ok(false);
        }
        let Some(changes) = self.changes(a, b)? else {
            return Ok(false);
        };
        let level = self.state.dir(dir)?.original == a;
        let numbered = self.state.dir_first.contains_key(&dir);
        // A level directory needs only what its block numbers; another, its entries.
        let needs = !level || (numbered && self.state.numbered(dir).is_none());
        if needs && let Err(stop) = self.state.load_dir(dir) {
            self.lack(stop)?;
            return Ok(false);
        }
        if level && numbered && self.apply && !self.state.numbering.contains_key(&dir) {
            // The block numbers the old tree's entries: it keeps them.
            if let Some(a) = a {
                let body = self.state.dir_mut(dir)?;
                body.numbered = body.listing.clone();
                self.state.numbering.insert(dir, a);
                let first = self.state.dir_first[&dir];
                self.state.ops.push(StateOp::Block {
                    dir,
                    first,
                    tree: Some(a),
                });
            }
        }
        let mut differs = false;
        for (name, change) in changes.iter() {
            let (an, bn) = sides(change);
            let at = join(path, name)?;
            let local = self.local(dir, name, level, an)?;
            let unchanged = match local {
                Local::None => an.is_none(),
                Local::Listed(entry) => Some(entry) == an,
                Local::Node(_) => false,
            };
            differs |= match (unchanged, level) {
                (true, true) => self.take(dir, name, &at, numbered, an, bn)?,
                (true, false) => self.take_into(dir, name, &at, an, bn)?,
                (false, _) => self.merge(dir, name, &at, level, numbered, local, an, bn)?,
            };
        }
        if !self.apply {
            return Ok(differs);
        }
        if level {
            // The new tree's entries: known already, or made when they are needed.
            let known = b.and_then(|b| self.state.trees.get(&b).cloned());
            let body = self.state.dir_mut(dir)?;
            let (listing, pending) = if known.is_some() {
                (known, None)
            } else {
                let old = match (body.listing.take(), body.pending.take()) {
                    (Some(listing), _) => Some(listing),
                    (None, Some((listing, before))) => Some(patched(&listing, &before)),
                    (None, None) => None,
                };
                (None, old.map(|old| (old, Arc::clone(&changes))))
            };
            let now = self.now;
            let body = self.state.dir_mut(dir)?;
            body.original = b;
            body.listing = listing;
            body.pending = pending;
            body.fold = None;
            if differs && !numbered {
                // No entry of it has a number: what it shows shows the time of the move.
                body.stamp = Some(now);
            }
        }
        if differs {
            let node = self.state.node_mut(dir)?;
            node.mtime = self.now;
            node.ctime = self.now;
            self.inode(dir);
        }
        if self.state.node(dir)?.changed && (level || differs) {
            self.state.record(dir)?;
        }
        Ok(differs)
    }

    /// What the workspace holds at `name` of `dir`.
    fn local(
        &self,
        dir: u64,
        name: &Name,
        level: bool,
        an: Option<BaseEntry>,
    ) -> Result<Local, Stop> {
        let body = self.state.dir(dir)?;
        if let Some(slot) = body.deltas.as_ref().and_then(|deltas| deltas.get(name)) {
            return Ok(slot.map_or(Local::None, Local::Node));
        }
        if level {
            return Ok(an.map_or(Local::None, Local::Listed));
        }
        let listing = body.listing.as_ref().ok_or(Stop::Fail(Errno::Stale))?;
        Ok(find_entry(listing, name.as_str()).map_or(Local::None, Local::Listed))
    }

    /// The name `name` of the level directory `dir`, unchanged in the workspace, takes the
    /// new tree's entry `bn`.
    fn take(
        &mut self,
        dir: u64,
        name: &Name,
        at: &RepoPath,
        numbered: bool,
        an: Option<BaseEntry>,
        bn: Option<BaseEntry>,
    ) -> Result<bool, Stop> {
        let old = if numbered && an.is_some() {
            self.state.listed_number(dir, name.as_str()).ok()
        } else {
            None
        };
        let same_kind = matches!((an, bn), (Some(x), Some(y)) if base_kind(&x) == base_kind(&y));
        if !same_kind {
            if !self.apply {
                return Ok(true);
            }
            if let Some(ino) = old.filter(|ino| self.state.nodes.contains_key(ino)) {
                self.kill(ino)?;
            }
            if numbered {
                if bn.is_some() {
                    let fresh = self.state.alloc(1);
                    self.pin(dir, name, Some(fresh), Some(self.now));
                } else {
                    self.hide(dir, name);
                }
            }
            self.entry(dir, name);
            self.note(at);
            return Ok(true);
        }
        let mut descended = false;
        let mut below = None;
        if let (Some(BaseEntry::Dir { tree: ta, .. }), Some(BaseEntry::Dir { tree: tb, .. })) =
            (an, bn)
            && let Some(child) = old
        {
            if self.descends(child, an) {
                if let Err(stop) = self.state.ensure(child) {
                    self.lack(stop)?;
                    return Ok(true);
                }
                self.dir(child, Some(at), Some(ta), Some(tb))?;
                descended = true;
            }
            below = if self.state.dir_first.contains_key(&child) {
                self.state
                    .pins
                    .get(&dir)
                    .and_then(|pins| pins.get(name))
                    .and_then(|pin| pin.below)
            } else {
                Some(self.now)
            };
        }
        if !self.apply {
            return Ok(true);
        }
        if let Some(ino) = old {
            self.pin(dir, name, Some(ino), below);
            if !descended {
                if let Some(entry) = bn {
                    self.swap(ino, entry);
                }
                self.inode(ino);
            }
        }
        if !descended {
            self.note(at);
        }
        Ok(true)
    }

    /// Whether the move goes down into the directory `ino`, of the old tree's entry `an`:
    /// the kernel may hold entries of it.
    fn descends(&self, ino: u64, an: Option<BaseEntry>) -> bool {
        let listed = matches!(
            self.state.nodes.get(&ino).map(|node| &node.body),
            Some(Body::Dir(body)) if body.listing.is_some() || body.pending.is_some()
        );
        listed || self.state.dir_first.contains_key(&ino) || is_empty_dir(an)
    }

    /// Makes the unchanged inode `ino`, if in memory, show the base's entry `entry`, of its
    /// kind.
    fn swap(&mut self, ino: u64, entry: BaseEntry) {
        let now = self.now;
        let Some(node) = self.state.nodes.get_mut(&ino) else {
            return;
        };
        node.mtime = now;
        node.ctime = now;
        match (&mut node.body, entry) {
            (
                Body::File(file),
                BaseEntry::File {
                    content,
                    size,
                    kind,
                },
            ) => {
                file.content = Content::Base {
                    id: content,
                    size,
                    file: None,
                };
                file.hash = Some(content);
                file.generation += 1;
                file.copied = None;
                node.perm = if kind == FileKind::Executable {
                    EXEC_PERM
                } else {
                    FILE_PERM
                };
            }
            (Body::Link(link), BaseEntry::File { content, size, .. }) => {
                link.base = Some((content, size));
                link.target = None;
            }
            (Body::Dir(body), BaseEntry::Dir { tree, .. }) => {
                body.original = Some(tree);
                body.listing = None;
                body.pending = None;
                body.numbered = None;
                body.fold = None;
                body.stamp = Some(now);
            }
            _ => {}
        }
    }

    /// The name `name` of the directory `dir`, which is not level, unchanged in the
    /// workspace, takes the new tree's entry `bn` through a delta.
    fn take_into(
        &mut self,
        dir: u64,
        name: &Name,
        at: &RepoPath,
        an: Option<BaseEntry>,
        bn: Option<BaseEntry>,
    ) -> Result<bool, Stop> {
        let same_kind = matches!((an, bn), (Some(x), Some(y)) if base_kind(&x) == base_kind(&y));
        if same_kind {
            let child = match self.state.child(dir, name.as_str()) {
                Ok(Some(child)) => child,
                Ok(None) => return Err(Stop::Fail(Errno::Stale)),
                Err(stop) => {
                    self.lack(stop)?;
                    return Ok(true);
                }
            };
            if let (Some(BaseEntry::Dir { tree: ta, .. }), Some(BaseEntry::Dir { tree: tb, .. })) =
                (an, bn)
                && self.descends(child, an)
            {
                if self.apply {
                    self.state.own(child)?;
                }
                self.dir(child, Some(at), Some(ta), Some(tb))?;
                return Ok(true);
            }
            if self.apply {
                self.state.own(child)?;
                if let Some(entry) = bn {
                    self.swap(child, entry);
                }
                self.state.record(child)?;
                self.inode(child);
                self.note(at);
            }
            return Ok(true);
        }
        if !self.apply {
            return Ok(true);
        }
        if an.is_some() {
            if let Some(ino) = self
                .state
                .peek(dir, name.as_str())
                .filter(|ino| self.state.nodes.contains_key(ino))
            {
                self.kill(ino)?;
            }
            self.set_slot(dir, name, None, true)?;
        }
        if let Some(entry) = bn {
            self.add_node(dir, name, &entry)?;
        }
        self.entry(dir, name);
        self.note(at);
        Ok(true)
    }

    /// Merges the name `name` of `dir`, which the workspace changed: `local` there, `an`
    /// in the old tree, `bn` in the new.
    #[allow(
        clippy::too_many_arguments,
        reason = "the three sides of a merge, and where"
    )]
    fn merge(
        &mut self,
        dir: u64,
        name: &Name,
        at: &RepoPath,
        level: bool,
        numbered: bool,
        local: Local,
        an: Option<BaseEntry>,
        bn: Option<BaseEntry>,
    ) -> Result<bool, Stop> {
        let (af, ad) = (Side::of(an), tree_of(an));
        let (bf, bd) = (Side::of(bn), tree_of(bn));
        let Some((file, wd, before)) = self.workspace_at(dir, name, local)? else {
            return Ok(false);
        };
        let wf = file.as_ref().map(|(side, _)| *side);
        let bytes = file.map(|(_, bytes)| bytes);
        let (mut out, mut conflict) = self.file_part(at, af, wf, bf, bytes)?;
        let mut dir_kept = false;
        let mut dir_gone = false;
        let mut dir_new = false;
        let mut changed = false;
        if let Some(child) = wd {
            changed |= self.dir(child, Some(at), ad, bd)?;
            if self.apply && ad.is_some() && bd.is_none() && self.state.is_empty(child)? {
                self.kill(child)?;
                dir_gone = true;
                changed = true;
            } else {
                dir_kept = true;
            }
        } else if ad.is_none() && bd.is_some() {
            dir_new = true;
        } else if let (Some(ad), Some(bd)) = (ad, bd) {
            self.removed_locally(at, ad, bd)?;
        }
        if !self.apply {
            return Ok(false);
        }
        // A file where the other side has a directory, or the reverse: the workspace keeps
        // its own.
        let file_there = match out {
            Out::Local => wf.is_some(),
            Out::Absent => false,
            Out::New { .. } => true,
        };
        if file_there && (dir_kept || dir_new) {
            let kind = if wf.is_some() {
                dir_new = false;
                ConflictKind::LocalFileOtherDir
            } else {
                out = Out::Local;
                ConflictKind::LocalDirOtherFile
            };
            conflict = Some(Self::conflict(
                at,
                kind,
                af,
                wf,
                bf.filter(|_| wf.is_none()),
            ));
        }
        self.conflicts.extend(conflict);
        let mut after = if dir_gone { After::Gone } else { After::Same };
        match out {
            Out::Absent if wf.is_some() => {
                if let Some(ino) = before.filter(|ino| self.state.nodes.contains_key(ino)) {
                    self.kill(ino)?;
                }
                after = After::Gone;
                changed = true;
            }
            Out::Local | Out::Absent => {}
            Out::New { kind, content } => {
                let same_body = wf.is_some_and(|w| w.is_link() == (kind == FileKind::Symlink));
                if same_body {
                    let ino = match local {
                        Local::Node(ino) => ino,
                        _ => self
                            .state
                            .child(dir, name.as_str())?
                            .ok_or(Stop::Fail(Errno::Stale))?,
                    };
                    self.update(ino, kind, &content, bf)?;
                    after = After::Node(ino);
                } else {
                    if wf.is_some()
                        && let Some(ino) = before.filter(|ino| self.state.nodes.contains_key(ino))
                    {
                        self.kill(ino)?;
                    }
                    after = self.place(dir, name, level, bn)?;
                }
                changed = true;
            }
        }
        if dir_new {
            after = self.place(dir, name, level, bn)?;
            changed = true;
        }
        let listed = if level {
            bn.is_some()
        } else {
            let listing = self.state.dir(dir)?.listing.clone();
            listing.is_some_and(|listing| find_entry(&listing, name.as_str()).is_some())
        };
        changed |= self.settle(dir, name, level, numbered, listed, before, after)?;
        self.note(at);
        Ok(changed)
    }

    /// What the workspace has at `name` of `dir`, which holds `local` there: its file,
    /// its directory, and the number the name shows; `None` if a tree is lacking, which is
    /// noted.
    fn workspace_at(
        &mut self,
        dir: u64,
        name: &Name,
        local: Local,
    ) -> Result<Option<WorkspaceAt<FileOf<E>>>, Stop> {
        match local {
            Local::None => Ok(Some((None, None, None))),
            Local::Node(ino) => match self.side_of(ino)? {
                Some(file) => Ok(Some((Some(file), None, Some(ino)))),
                None => Ok(Some((None, Some(ino), Some(ino)))),
            },
            Local::Listed(entry) => {
                let number = self.state.peek(dir, name.as_str());
                match entry {
                    BaseEntry::File { content, .. } => {
                        let side = Side::of(Some(entry)).ok_or(Stop::Fail(Errno::Io))?;
                        Ok(Some((Some((side, Bytes::Base(content))), None, number)))
                    }
                    // A listing shows a conflict as files (`tree_listing`): never met.
                    BaseEntry::Conflict { .. } => Ok(Some((None, None, number))),
                    BaseEntry::Dir { .. } => match self.state.child(dir, name.as_str()) {
                        Ok(Some(child)) => Ok(Some((None, Some(child), number))),
                        Ok(None) => Err(Stop::Fail(Errno::Stale)),
                        Err(stop) => {
                            self.lack(stop)?;
                            Ok(None)
                        }
                    },
                }
            }
        }
    }

    /// Puts the new tree's entry `bn` at `name` of `dir`: as listed by the tree of a level
    /// directory, or as a changed inode.
    fn place(
        &mut self,
        dir: u64,
        name: &Name,
        level: bool,
        bn: Option<BaseEntry>,
    ) -> Result<After, Stop> {
        let entry = bn.ok_or(Stop::Fail(Errno::Io))?;
        if level {
            Ok(After::Plain)
        } else {
            Ok(After::Node(self.add_node(dir, name, &entry)?))
        }
    }

    /// Records what `name` of `dir` holds after a merge, `after`, where it showed the
    /// number `before`; `listed` says whether the directory's tree lists the name after the
    /// move. Gives whether the entry changed.
    #[allow(
        clippy::too_many_arguments,
        reason = "the name, and what it was and is"
    )]
    fn settle(
        &mut self,
        dir: u64,
        name: &Name,
        level: bool,
        numbered: bool,
        listed: bool,
        before: Option<u64>,
        after: After,
    ) -> Result<bool, Stop> {
        let changed = match after {
            After::Same => {
                if before.is_none() {
                    // Removed in the workspace, it stays removed.
                    self.set_slot(dir, name, None, listed)?;
                }
                false
            }
            After::Gone => {
                self.set_slot(dir, name, None, listed)?;
                before.is_some()
            }
            After::Node(ino) => {
                self.set_slot(dir, name, Some(ino), listed)?;
                before != Some(ino)
            }
            After::Plain => {
                let body = self.state.dir_mut(dir)?;
                body.fold = None;
                if body
                    .deltas
                    .as_mut()
                    .is_some_and(|deltas| deltas.remove(name).is_some())
                {
                    self.state.ops.push(StateOp::RemoveDelta {
                        dir,
                        name: name.clone(),
                    });
                }
                if numbered {
                    let fresh = self.state.alloc(1);
                    self.pin(dir, name, Some(fresh), Some(self.now));
                }
                true
            }
        };
        if level && numbered && !matches!(after, After::Plain) {
            self.hide(dir, name);
        }
        if changed {
            self.entry(dir, name);
        }
        Ok(changed)
    }

    /// Sets what the directory `dir` holds at `name`: the changed inode `slot`, or nothing
    /// (a delta that removes the entry, where its tree lists the name).
    fn set_slot(
        &mut self,
        dir: u64,
        name: &Name,
        slot: Option<u64>,
        listed: bool,
    ) -> Result<(), Stop> {
        let current = self
            .state
            .dir(dir)?
            .deltas
            .as_ref()
            .and_then(|deltas| deltas.get(name))
            .copied();
        let wanted = match slot {
            Some(ino) => Some(Some(ino)),
            None => listed.then_some(None),
        };
        if current == wanted {
            return Ok(());
        }
        self.state.own(dir)?;
        let body = self.state.dir_mut(dir)?;
        body.fold = None;
        let deltas = body.deltas.get_or_insert_default();
        if let Some(slot) = wanted {
            deltas.insert(name.clone(), slot);
            self.state.ops.push(StateOp::Delta {
                dir,
                name: name.clone(),
                ino: slot,
            });
        } else {
            deltas.remove(name);
            self.state.ops.push(StateOp::RemoveDelta {
                dir,
                name: name.clone(),
            });
        }
        Ok(())
    }

    /// Gives `name` of `dir` the number `ino`, and the time of the move.
    fn pin(&mut self, dir: u64, name: &Name, ino: Option<u64>, below: Option<SystemTime>) {
        let pin = PinRecord {
            ino,
            time: self.now,
            below,
        };
        let old = self
            .state
            .pins
            .entry(dir)
            .or_default()
            .insert(name.clone(), pin);
        if let Some(number) = old.and_then(|old| old.ino) {
            self.state.pinned.remove(&number);
        }
        if let Some(number) = ino {
            self.state.pinned.insert(number, (dir, name.clone()));
        }
        self.state.ops.push(StateOp::Pin {
            dir,
            name: name.clone(),
            pin,
        });
    }

    /// Takes the number of the entry `name` of the tree of `dir`, which no longer shows:
    /// its block's, if it gives one, is no longer valid.
    fn hide(&mut self, dir: u64, name: &Name) {
        let in_block = self
            .state
            .numbered(dir)
            .is_some_and(|listing| find_entry(listing, name.as_str()).is_some());
        let current = self
            .state
            .pins
            .get(&dir)
            .and_then(|pins| pins.get(name))
            .copied();
        if in_block {
            if current.is_none_or(|pin| pin.ino.is_some()) {
                self.pin(dir, name, None, None);
            }
        } else if let Some(pin) = current {
            if let Some(number) = pin.ino {
                self.state.pinned.remove(&number);
            }
            if let Some(pins) = self.state.pins.get_mut(&dir) {
                pins.remove(name);
                if pins.is_empty() {
                    self.state.pins.remove(&dir);
                }
            }
            self.state.ops.push(StateOp::RemovePin {
                dir,
                name: name.clone(),
            });
        }
    }

    /// Takes the inode `ino` out of the tree: its number is given no more, and its memory
    /// goes once nothing holds it.
    fn kill(&mut self, ino: u64) -> Result<(), Stop> {
        if self.state.uncounted {
            // No kernel holds the inodes below it, which nothing else would drop: they go
            // first, but those a handle holds, which answer `ESTALE`.
            for child in self.state.loaded_children(ino) {
                self.kill(child)?;
            }
        }
        let node = self.state.node_mut(ino)?;
        // A directory that showed entries shows none now, to a handle still open on it.
        let had_entries = match &node.body {
            Body::Dir(body) => {
                let hidden = |name: &Name| {
                    body.deltas
                        .as_ref()
                        .is_some_and(|deltas| deltas.contains_key(name))
                };
                body.listing
                    .as_ref()
                    .is_some_and(|listing| listing.iter().any(|(name, _)| !hidden(name)))
                    || body
                        .deltas
                        .as_ref()
                        .is_some_and(|deltas| deltas.values().any(Option::is_some))
            }
            Body::File(_) | Body::Link(_) => false,
        };
        let parent = std::mem::replace(&mut node.parent, 0);
        let was_changed = std::mem::replace(&mut node.changed, false);
        let mut ops = Vec::new();
        if let Body::Dir(body) = &mut node.body {
            for name in body.deltas.take().unwrap_or_default().into_keys() {
                ops.push(StateOp::RemoveDelta { dir: ino, name });
            }
            body.listing = Some(Arc::from(Vec::new()));
            body.original = None;
            body.fold = None;
            body.numbered = None;
            body.pending = None;
        }
        if was_changed {
            self.state.clean += 1;
            ops.push(StateOp::RemoveNode(ino));
        }
        if let Some(parent) = self.state.nodes.get_mut(&parent) {
            parent.children = parent.children.saturating_sub(1);
        }
        self.state.forget_block(ino, &mut ops);
        self.state.ops.extend(ops);
        if had_entries {
            self.inode(ino);
        }
        self.state.maybe_drop(ino, self.overlay);
        Ok(())
    }

    /// Makes a new changed inode of the base's entry `entry` the entry `name` of `dir`.
    fn add_node(&mut self, dir: u64, name: &Name, entry: &BaseEntry) -> Result<u64, Stop> {
        let ino = self.state.alloc(1);
        let mut node = Node::of_base(0, name.clone(), entry, self.now, Some(self.now));
        node.changed = true;
        if let Body::Dir(body) = &mut node.body {
            body.deltas = Some(BTreeMap::new());
        }
        self.state.nodes.insert(ino, node);
        self.state.own(dir)?;
        self.state.record(ino)?;
        self.state.attach(dir, name.clone(), ino)?;
        Ok(ino)
    }

    /// The file the changed inode `ino` is, and where its bytes are; `None` for a
    /// directory. The id of an overlay's file is taken from its bytes if unknown.
    fn side_of(&mut self, ino: u64) -> Result<Option<FileAt<FileOf<E>>>, Stop> {
        let node = self.state.node_mut(ino)?;
        let kind = if node.perm & 0o100 == 0 {
            FileKind::Regular
        } else {
            FileKind::Executable
        };
        match &mut node.body {
            Body::Dir(_) => Ok(None),
            Body::File(file) => {
                let (content, size, bytes) = match &file.content {
                    Content::Base { id, size, .. } => (*id, *size, Bytes::Base(*id)),
                    Content::Overlay {
                        file: handle, size, ..
                    } => {
                        let id = match file.hash {
                            Some(id) => id,
                            None => hash_file(handle.as_ref())?.0,
                        };
                        (id, *size, Bytes::Overlay(Arc::clone(handle)))
                    }
                };
                file.hash = Some(content);
                Ok(Some((
                    Side {
                        kind,
                        content,
                        size,
                    },
                    bytes,
                )))
            }
            Body::Link(link) => {
                let (content, size) = match (&link.target, link.base) {
                    (_, Some((id, size))) => (id, size),
                    (Some(target), None) => (ContentId::of(target), target.len() as u64),
                    (None, None) => (ContentId::of(b""), 0),
                };
                Ok(Some((
                    Side {
                        kind: FileKind::Symlink,
                        content,
                        size,
                    },
                    Bytes::Base(content),
                )))
            }
        }
    }

    /// The merge of the file part of a name: what it gives, and the conflict.
    fn file_part(
        &mut self,
        at: &RepoPath,
        af: Option<Side>,
        wf: Option<Side>,
        bf: Option<Side>,
        bytes: Option<Bytes<FileOf<E>>>,
    ) -> Result<(Out, Option<Conflict>), Stop> {
        if wf == af {
            let out = bf.map_or(Out::Absent, |other| Out::New {
                kind: other.kind,
                content: Taken::Other,
            });
            return Ok((out, None));
        }
        if bf == af || wf == bf {
            if let (Some(local), Some(bytes)) = (wf, bytes)
                && wf == bf
                && self.apply
                && self.recorded.contains(at)
                && local.size <= self.max_merge
            {
                self.read_back(at, bytes);
            }
            return Ok((Out::Local, None));
        }
        let clash = |kind| Some(Self::conflict(at, kind, af, wf, bf));
        let (Some(local), Some(other)) = (wf, bf) else {
            let kind = if wf.is_none() {
                ConflictKind::RemovedLocally
            } else {
                ConflictKind::RemovedInOther
            };
            return Ok((Out::Local, clash(kind)));
        };
        if local.is_link() || other.is_link() || af.is_some_and(Side::is_link) {
            return Ok((Out::Local, clash(ConflictKind::Link)));
        }
        let base_kind = af.map(|side| side.kind);
        let kind = if Some(local.kind) == base_kind {
            other.kind
        } else if Some(other.kind) == base_kind || local.kind == other.kind {
            local.kind
        } else {
            return Ok((Out::Local, clash(ConflictKind::Kind)));
        };
        let base = af.map(|side| side.content);
        let mut conflict = None;
        let content = if Some(local.content) == base {
            Taken::Other
        } else if Some(other.content) == base || local.content == other.content {
            Taken::Local
        } else {
            let sizes = [af.map_or(0, |side| side.size), local.size, other.size];
            if sizes.iter().any(|size| *size > self.max_merge) {
                return Ok((Out::Local, clash(ConflictKind::TooLarge)));
            }
            let key = MergeKey {
                path: at.clone(),
                base,
                local: local.content,
                other: other.content,
            };
            let outcomes = self.outcomes;
            match outcomes.get(&key) {
                Some(Outcome::File {
                    id,
                    clean,
                    regenerate,
                    ..
                }) => {
                    let (id, clean) = (*id, *clean);
                    self.took(at, &key);
                    if clean {
                        self.merged.push(at.clone());
                    } else if regenerate.is_some() {
                        conflict = clash(ConflictKind::Regenerate);
                    } else {
                        conflict = clash(ConflictKind::Markers);
                    }
                    if id == local.content {
                        Taken::Local
                    } else if id == other.content {
                        Taken::Other
                    } else {
                        self.used.insert(key.clone());
                        Taken::Merged(key)
                    }
                }
                Some(Outcome::Binary(refused)) => {
                    self.refuse(at, refused.as_ref());
                    return Ok((Out::Local, clash(ConflictKind::Binary)));
                }
                Some(Outcome::TooLarge) => {
                    return Ok((Out::Local, clash(ConflictKind::TooLarge)));
                }
                None => {
                    let bytes = bytes.ok_or(Stop::Fail(Errno::Io))?;
                    self.make_merge(key, af, bytes, other)?;
                    return Ok((Out::Local, None));
                }
            }
        };
        if kind == local.kind && matches!(content, Taken::Local) {
            return Ok((Out::Local, conflict));
        }
        Ok((Out::New { kind, content }, conflict))
    }

    /// Makes the line merge of `key`, to be written to a file of its own; notes the
    /// contents it lacks.
    fn make_merge(
        &mut self,
        key: MergeKey,
        base: Option<Side>,
        local: Bytes<FileOf<E>>,
        other: Side,
    ) -> Result<(), Stop> {
        if self.apply {
            return Err(Stop::Fail(Errno::Io));
        }
        let base = match base {
            Some(side) => self.content(side.content)?,
            None => Some(Vec::new()),
        };
        let local = match local {
            Bytes::Overlay(file) => Some(State::read_all(file.as_ref())?),
            Bytes::Base(id) => self.content(id)?,
        };
        let other = self.content(other.content)?;
        let (Some(base), Some(local), Some(other)) = (base, local, other) else {
            return Ok(());
        };
        let made = Made {
            key: self.state.alloc(1),
            base,
            local,
            other,
        };
        self.wants.merges.push((key, made));
        Ok(())
    }

    /// Notes, when the walk makes the changes, the command `refused` of the file at `at`,
    /// which the caller's commands do not allow.
    fn refuse(&mut self, at: &RepoPath, refused: Option<&Command>) {
        if self.apply
            && let Some(command) = refused
        {
            self.refused.push(Refused {
                path: at.clone(),
                command: command.clone(),
            });
        }
    }

    /// Notes, when the walk makes the changes, what the ladder did for the merge `key` of
    /// the file at `at`, which the move takes.
    fn took(&mut self, at: &RepoPath, key: &MergeKey) {
        let Some(Outcome::File {
            settled,
            regenerate,
            refused,
            record,
            ..
        }) = self.outcomes.get(key)
        else {
            return;
        };
        if !self.apply {
            return;
        }
        if !settled.is_empty() {
            self.resolved.push(Resolved {
                path: at.clone(),
                settled: settled.clone(),
            });
        }
        if let Some(command) = regenerate {
            self.regenerate.push(Regenerate {
                path: at.clone(),
                command: command.clone(),
            });
        }
        self.refused.extend(refused.iter().map(|command| Refused {
            path: at.clone(),
            command: command.clone(),
        }));
        self.records.push((at.clone(), record.clone()));
    }

    /// Reads back the bytes `bytes` of the file at `at`, whose conflicts an earlier move
    /// left, to learn from once the move is done. A content the cache lacks is let go.
    fn read_back(&mut self, at: &RepoPath, bytes: Bytes<FileOf<E>>) {
        let read = match bytes {
            Bytes::Overlay(file) => State::read_all(file.as_ref()).ok(),
            Bytes::Base(id) => match self.cache.open_content(id) {
                Ok(Some(file)) => State::read_all(&file).ok(),
                Ok(None) | Err(_) => None,
            },
        };
        if let Some(read) = read {
            self.learn.push((at.clone(), read));
        }
    }

    /// Makes the file `ino`, changed, of the kind `kind` with the content `taken`.
    fn update(
        &mut self,
        ino: u64,
        kind: FileKind,
        taken: &Taken,
        other: Option<Side>,
    ) -> Result<(), Stop> {
        self.state.own(ino)?;
        let merged = match taken {
            Taken::Merged(key) => match self.outcomes.get(key) {
                Some(Outcome::File {
                    key,
                    file,
                    size,
                    id,
                    ..
                }) => Some((*key, Arc::clone(file), *size, *id)),
                _ => return Err(Stop::Fail(Errno::Io)),
            },
            Taken::Local | Taken::Other => None,
        };
        let now = self.now;
        let node = self.state.node_mut(ino)?;
        let mut retired = None;
        let content_changed = !matches!(taken, Taken::Local);
        match &mut node.body {
            Body::File(file) => {
                let old = match &file.content {
                    Content::Overlay { key, .. } => Some(*key),
                    Content::Base { .. } => None,
                };
                match (taken, merged) {
                    (Taken::Other, _) => {
                        let other = other.ok_or(Stop::Fail(Errno::Io))?;
                        file.content = Content::Base {
                            id: other.content,
                            size: other.size,
                            file: None,
                        };
                        file.hash = Some(other.content);
                        retired = old;
                    }
                    (Taken::Merged(_), Some((key, handle, size, id))) => {
                        file.content = Content::Overlay {
                            file: handle,
                            size,
                            key,
                        };
                        file.hash = Some(id);
                        retired = old;
                    }
                    _ => {}
                }
                if content_changed {
                    file.generation += 1;
                    file.copied = None;
                    file.dirty = false;
                }
                let exec = node.perm & 0o100 != 0;
                if exec != (kind == FileKind::Executable) {
                    if kind == FileKind::Executable {
                        node.perm |= 0o111;
                    } else {
                        node.perm &= !0o111;
                    }
                }
            }
            Body::Link(link) => {
                if let Taken::Other = taken {
                    let other = other.ok_or(Stop::Fail(Errno::Io))?;
                    link.base = Some((other.content, other.size));
                    link.target = None;
                }
            }
            Body::Dir(_) => return Err(Stop::Fail(Errno::Io)),
        }
        if content_changed {
            node.mtime = now;
        }
        node.ctime = now;
        if let Some(key) = retired {
            self.retired.push(key);
            self.state.retired.insert(key);
        }
        self.state.record(ino)?;
        self.inode(ino);
        Ok(())
    }

    /// The conflicts of a directory the workspace removed and the new tree changed: one for
    /// each file the new tree made or changed in it.
    fn removed_locally(&mut self, at: &RepoPath, ad: TreeId, bd: TreeId) -> Result<(), Stop> {
        let Some(files) = self.compared.files.get(&(ad, bd)).cloned() else {
            if !self.apply {
                self.wants.files.insert((ad, bd));
                return Ok(());
            }
            return Err(Stop::Fail(Errno::Io));
        };
        if !self.apply {
            return Ok(());
        }
        for (path, change) in files.iter().cloned() {
            let (base, other) = match change {
                Change::Added(after) => (None, after),
                Change::Changed { before, after } => (Some(before), after),
                Change::Removed(_) => continue,
            };
            let side = |file: tree::File| Side {
                kind: file.kind,
                content: file.content,
                size: file.size,
            };
            let path = RepoPath::new(format!("{at}/{path}"))
                .map_err(|_| Stop::Fail(Errno::NameTooLong))?;
            self.conflicts.push(Self::conflict(
                &path,
                ConflictKind::RemovedLocally,
                base.map(side),
                None,
                Some(side(other)),
            ));
        }
        Ok(())
    }
}

impl<E: Env, S: Source, O: Overlay<File = FileOf<E>>> Vfs<E, S, O> {
    /// Moves the workspace's base to `to`, merging the changes of the workspace into it:
    /// see the [crate documentation](crate#moving-the-base). The move is durable when it
    /// returns.
    ///
    /// # Errors
    ///
    /// If a label holds a line break, or the source fails to give a tree or a content, or
    /// the disk fails before the move is taken: the workspace stays on its base. If the
    /// overlay fails to take the move or to make it durable, the workspace is on one base
    /// or the other when it is opened again.
    pub async fn move_base(&self, to: TreeId, labels: &MoveLabels) -> Result<MoveReport, VfsError> {
        self.move_base_with(to, labels, &Merging::default()).await
    }

    /// [`Vfs::move_base`], its merges settling what conflicts they can by the ladder of
    /// `urd-text`, with what `merging` gives: see the [crate documentation](crate#moving-the-base).
    ///
    /// # Errors
    ///
    /// As [`Vfs::move_base`].
    pub async fn move_base_with(
        &self,
        to: TreeId,
        labels: &MoveLabels,
        merging: &Merging,
    ) -> Result<MoveReport, VfsError> {
        for label in [&labels.local, &labels.base, &labels.other] {
            if label.contains(['\n', '\r']) {
                return Err(VfsError::Io(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "a label of the conflict markers holds a line break",
                )));
            }
        }
        let recorded = match merging.resolutions {
            Some(_) => self.records().paths(),
            None => BTreeSet::new(),
        };
        let mut moving = Moving {
            to,
            labels,
            merging,
            recorded: &recorded,
            resolver: None,
            outcomes: BTreeMap::new(),
        };
        let result = self.move_rounds(&mut moving).await;
        let used = match &result {
            Ok(moved) => moved.used.clone(),
            Err(_) => BTreeSet::new(),
        };
        for (key, outcome) in &moving.outcomes {
            if let Outcome::File { key: number, .. } = outcome
                && !used.contains(key)
            {
                let _ = self.overlay.remove_file(*number);
            }
        }
        let Moved {
            mut report,
            retired,
            records,
            learn,
            ..
        } = result?;
        for key in retired {
            let _ = self.overlay.remove_file(key);
        }
        self.overlay.sync().await?;
        if let Some(resolutions) = &merging.resolutions {
            let mut taken = Vec::new();
            {
                let mut kept = self.records();
                for (path, bytes) in learn {
                    if let Some(record) = kept.take(&path) {
                        taken.push((path, record, bytes));
                    }
                }
                for (path, record) in records {
                    kept.set(path, record);
                }
            }
            for (path, record, bytes) in taken {
                let learned = record.learn(&bytes);
                if !learned.is_empty() {
                    resolutions.keep(path.as_str(), &learned);
                    report.learned += learned.len();
                }
            }
        }
        Ok(report)
    }

    /// The conflicts the moves left in files.
    fn records(&self) -> std::sync::MutexGuard<'_, Records> {
        self.records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The rounds of a move.
    async fn move_rounds(&self, moving: &mut Moving<'_, E>) -> Result<Moved, VfsError> {
        let failed = |errno: Errno| VfsError::Io(io::Error::other(errno.to_string()));
        let to = moving.to;
        let mut compared = Compared::default();
        let now = self.env.now();
        loop {
            let wants = {
                let mut guard = self.lock();
                let state = &mut *guard;
                if state.broken {
                    return Err(failed(Errno::Io));
                }
                let from = state.base;
                let mut walk = Walk {
                    state,
                    cache: &self.cache,
                    overlay: &self.overlay,
                    compared: &compared,
                    outcomes: &moving.outcomes,
                    recorded: moving.recorded,
                    max_merge: self.options.max_merge_bytes,
                    now,
                    apply: false,
                    wants: Wants::default(),
                    merged: Vec::new(),
                    conflicts: Vec::new(),
                    notified: Vec::new(),
                    retired: Vec::new(),
                    used: BTreeSet::new(),
                    resolved: Vec::new(),
                    regenerate: Vec::new(),
                    refused: Vec::new(),
                    records: Vec::new(),
                    learn: Vec::new(),
                };
                let looked = walk.run(from, to);
                let wants = std::mem::take(&mut walk.wants);
                if let Err(stop) = looked {
                    self.finish(state).map_err(failed)?;
                    return Err(failed(match stop {
                        Stop::Fail(errno) => errno,
                        Stop::Tree(_) | Stop::Content(_) => Errno::Io,
                    }));
                }
                if wants.is_empty() {
                    walk.apply = true;
                    walk.merged.clear();
                    walk.conflicts.clear();
                    walk.used.clear();
                    if let Err(stop) = walk.run(from, to) {
                        // Changed in part: none of it reaches the overlay.
                        state.ops.clear();
                        state.broken = true;
                        return Err(failed(match stop {
                            Stop::Fail(errno) => errno,
                            Stop::Tree(_) | Stop::Content(_) => Errno::Io,
                        }));
                    }
                    let moved = Self::moved(walk, from, to);
                    self.finish(state).map_err(failed)?;
                    return Ok(moved);
                }
                self.finish(state).map_err(failed)?;
                wants
            };
            self.gather(wants, &mut compared, moving).await?;
        }
    }

    /// What the walk that made the changes of a move from `from` to `to` did: the
    /// journal notes the paths it changed.
    fn moved(walk: Walk<'_, E, O>, from: TreeId, to: TreeId) -> Moved {
        let Walk {
            state,
            mut merged,
            mut conflicts,
            mut notified,
            retired,
            used,
            mut resolved,
            mut regenerate,
            mut refused,
            records,
            learn,
            ..
        } = walk;
        notified.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        notified.dedup();
        for path in &notified {
            state.log(JournalKind::Notified, Some(path.clone()));
        }
        merged.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        conflicts.sort_by(|a, b| a.path.as_str().cmp(b.path.as_str()));
        resolved.sort_by(|a, b| a.path.as_str().cmp(b.path.as_str()));
        regenerate.sort_by(|a, b| a.path.as_str().cmp(b.path.as_str()));
        refused.sort_by(|a, b| a.path.as_str().cmp(b.path.as_str()));
        refused.dedup();
        let report = MoveReport {
            from,
            to,
            merged,
            conflicts,
            token: state.journal.token(),
            changed: notified,
            resolved,
            regenerate,
            refused,
            learned: 0,
        };
        Moved {
            report,
            retired,
            used,
            records,
            learn,
        }
    }

    /// The rules of the attributes file of the tree `to`, if it holds one that reads.
    async fn attributes(&self, to: TreeId) -> Result<Option<Arc<Attributes>>, VfsError> {
        let failed = |errno: Errno| VfsError::Io(io::Error::other(errno.to_string()));
        let listing = self.tree_listing(to).await.map_err(failed)?;
        let Some(BaseEntry::File {
            content,
            size,
            kind: FileKind::Regular | FileKind::Executable,
        }) = find_entry(&listing, ATTRIBUTES_FILE)
        else {
            return Ok(None);
        };
        if size == 0 || size > MAX_ATTRIBUTES_BYTES {
            return Ok(None);
        }
        let file = if let Some(file) = self.cache.open_content(content)? {
            file
        } else {
            self.fetch(Stop::Content(content)).await.map_err(failed)?;
            self.cache
                .open_content(content)?
                .ok_or_else(|| failed(Errno::Io))?
        };
        let bytes = State::read_all(&file).map_err(|stop| {
            failed(match stop {
                Stop::Fail(errno) => errno,
                Stop::Tree(_) | Stop::Content(_) => Errno::Io,
            })
        })?;
        // A line that does not read is left out: the others still hold.
        let (attributes, _errors) = Attributes::parse(&bytes);
        Ok((!attributes.is_empty()).then(|| Arc::new(attributes)))
    }

    /// What differs between the trees `a` and `b`, by name, as the workspace shows them: a
    /// conflict as its listings show it (`tree_listing`), as files under names of their own,
    /// so that a move onto a conflict shows its files, and a move off it takes them away.
    async fn name_changes(
        &self,
        a: Option<TreeId>,
        b: Option<TreeId>,
    ) -> Result<Changes, VfsError> {
        let mut diff = tree::diff_async(a, b, self.nodes());
        let mut changes = Vec::new();
        let mut held = false;
        while let Some(item) = diff.next().await {
            let (name, change) = item.map_err(|error| VfsError::Source(error.to_string()))?;
            held |= holds_conflict(&change);
            changes.push((name, change));
        }
        if !held {
            return Ok(changes);
        }
        let listing = |tree: Option<TreeId>| async move {
            match tree {
                Some(tree) => self
                    .tree_listing(tree)
                    .await
                    .map(Some)
                    .map_err(|errno| VfsError::Source(format!("the tree {tree}: {errno}"))),
                None => Ok(None),
            }
        };
        let (before, after) = (listing(a).await?, listing(b).await?);
        let empty: Arc<Listing> = Vec::new().into();
        Ok(listing_changes(
            before.as_ref().unwrap_or(&empty),
            after.as_ref().unwrap_or(&empty),
        ))
    }

    /// Fetches what a round of a move lacks, compares the trees it names, and writes the
    /// merges it made.
    async fn gather(
        &self,
        wants: Wants,
        compared: &mut Compared,
        moving: &mut Moving<'_, E>,
    ) -> Result<(), VfsError> {
        let resolver = match &moving.resolver {
            _ if wants.merges.is_empty() => None,
            Some(resolver) => Some(Arc::clone(resolver)),
            None => {
                let attributes = self.attributes(moving.to).await?;
                let resolver = Arc::new(Resolver::new(attributes, moving.merging, moving.labels));
                moving.resolver = Some(Arc::clone(&resolver));
                Some(resolver)
            }
        };
        let outcomes = &mut moving.outcomes;
        let failed = |errno: Errno| VfsError::Io(io::Error::other(errno.to_string()));
        let source = |error: &dyn std::fmt::Display| VfsError::Source(error.to_string());
        let names = join_all(wants.names.into_iter().map(|(a, b)| async move {
            let changes = self.name_changes(a, b).await?;
            Ok::<_, VfsError>(((a, b), Arc::new(changes)))
        }));
        let files = join_all(wants.files.into_iter().map(|(a, b)| async move {
            let mut diff = tree::diff_files_async(Some(a), Some(b), self.nodes());
            let mut files = Vec::new();
            while let Some(item) = diff.next().await {
                files.push(item.map_err(|error| source(&error))?);
            }
            Ok::<_, VfsError>(((a, b), Arc::new(files)))
        }));
        let trees = join_all(wants.trees.into_iter().map(|id| self.tree_listing(id)));
        let contents = join_all(
            wants
                .contents
                .into_iter()
                .map(|id| self.fetch(Stop::Content(id))),
        );
        let resolver = &resolver;
        let merges = join_all(wants.merges.into_iter().map(|(key, made)| async move {
            let staged = match resolver {
                Some(resolver) => self.stage(&key, made, resolver).await,
                None => Err(failed(Errno::Io)),
            };
            (key, staged)
        }));
        let (names, files, trees, contents, merges) =
            join5(names, files, trees, contents, merges).await;
        // The merges written are kept, to be let go if the move doesn't take them.
        let mut first = None;
        for (key, staged) in merges {
            match staged {
                Ok(outcome) => {
                    outcomes.insert(key, outcome);
                }
                Err(error) => {
                    first.get_or_insert(error);
                }
            }
        }
        if let Some(error) = first {
            return Err(error);
        }
        for compared_names in names {
            let (pair, changes) = compared_names?;
            compared.names.insert(pair, changes);
        }
        for compared_files in files {
            let (pair, files) = compared_files?;
            compared.files.insert(pair, files);
        }
        for listing in trees {
            listing.map_err(failed)?;
        }
        for fetched in contents {
            fetched.map_err(failed)?;
        }
        Ok(())
    }

    /// Merges the three sides `made` by the ladder, and writes the merge to a file of the
    /// overlay of its own, synced: a record may name it as soon as the move is in the
    /// overlay.
    async fn stage(
        &self,
        key: &MergeKey,
        made: Made,
        resolver: &Arc<Resolver>,
    ) -> Result<Outcome<FileOf<E>>, VfsError> {
        let Made {
            key: number,
            base,
            local,
            other,
        } = made;
        let merged = if resolver.slow() {
            let resolver = Arc::clone(resolver);
            let path = key.path.clone();
            self.env
                .blocking(move || resolver.merge(path.as_str(), &base, &local, &other))
                .await
        } else {
            resolver.merge(key.path.as_str(), &base, &local, &other)
        };
        let merged =
            merged.map_err(|_| VfsError::Io(io::Error::other(Errno::Inval.to_string())))?;
        match merged {
            Merged::Binary { refused } => Ok(Outcome::Binary(refused)),
            Merged::TooLarge => Ok(Outcome::TooLarge),
            Merged::Bytes {
                bytes,
                clean,
                settled,
                regenerate,
                refused,
                record,
            } => {
                let file = Arc::new(self.overlay.create_file(number)?);
                file.write_all_at(&bytes, 0)?;
                let synced = Arc::clone(&file);
                self.env.blocking(move || synced.sync_data()).await?;
                Ok(Outcome::File {
                    key: number,
                    file,
                    size: bytes.len() as u64,
                    id: ContentId::of(&bytes),
                    clean,
                    settled,
                    regenerate,
                    refused,
                    record,
                })
            }
        }
    }
}
