//! The state of a workspace in memory: its inodes, the blocks of their numbers, the trees
//! read, the handles, the journal; and the changes to it, which become groups of the
//! overlay's [`StateOp`]s.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::SystemTime;

use urd_types::changeset::FileKind;
use urd_types::id::{ContentId, TreeId};
use urd_types::path::{Name, RepoPath};
use urd_types::shard::Change;
use urd_types::tree::Entry as BaseEntry;

use crate::error::Errno;
use crate::journal::{Journal, JournalKind};
use crate::overlay::{NodeRecord, NodeWhat, Overlay, PinRecord, StateOp};
use crate::request::{Attr, Kind, ROOT};
use crate::vfs::Invalidation;

/// The entries of a tree, sorted by name: the entry at index `k` of a directory whose block
/// starts at `first` is the inode `first + k`.
pub(crate) type Listing = [(Name, BaseEntry)];

/// What differs between two trees, by name, sorted by name.
pub(crate) type Changes = Vec<(Name, Change<BaseEntry>)>;

/// The listing `listing` changed by `changes`, sorted by name as both are.
pub(crate) fn patched(listing: &Listing, changes: &Changes) -> Arc<Listing> {
    let after = |change: &Change<BaseEntry>| match *change {
        Change::Added(after) | Change::Changed { after, .. } => Some(after),
        Change::Removed(_) => None,
    };
    let mut out = Vec::with_capacity(listing.len() + changes.len());
    let mut changes = changes.iter().peekable();
    for (name, entry) in listing {
        while let Some((upcoming, change)) = changes.peek() {
            if upcoming >= name {
                break;
            }
            if let Some(entry) = after(change) {
                out.push((upcoming.clone(), entry));
            }
            changes.next();
        }
        match changes.peek() {
            Some((upcoming, change)) if upcoming == name => {
                if let Some(entry) = after(change) {
                    out.push((name.clone(), entry));
                }
                changes.next();
            }
            _ => out.push((name.clone(), *entry)),
        }
    }
    for (name, change) in changes {
        if let Some(entry) = after(change) {
            out.push((name.clone(), entry));
        }
    }
    out.into()
}

/// Why a step stopped: it failed, or it needs something fetched first, and then runs again.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Stop {
    Fail(Errno),
    Tree(TreeId),
    Content(ContentId),
}

impl From<Errno> for Stop {
    fn from(errno: Errno) -> Self {
        Self::Fail(errno)
    }
}

/// An inode in memory.
pub(crate) struct Node<F> {
    /// Its directory; 0 once it was removed from the tree (a handle may still hold it).
    pub(crate) parent: u64,
    /// Its name there.
    pub(crate) name: Name,
    /// The lookups given and not forgotten.
    pub(crate) lookups: u64,
    /// The handles open on it.
    pub(crate) opens: u32,
    /// The inodes in memory whose directory it is.
    pub(crate) children: u32,
    /// Whether the overlay holds a record of it: it changed, and is never dropped.
    pub(crate) changed: bool,
    pub(crate) perm: u16,
    pub(crate) mtime: SystemTime,
    pub(crate) ctime: SystemTime,
    pub(crate) body: Body<F>,
}

pub(crate) enum Body<F> {
    File(FileBody<F>),
    Link(LinkBody),
    Dir(DirBody),
}

pub(crate) struct FileBody<F> {
    pub(crate) content: Content<F>,
    /// The id of the content, once known: the base's, or the hash of the overlay's file,
    /// until the next write.
    pub(crate) hash: Option<ContentId>,
    /// One more at each change of the content, so that a hash taken outside the lock is kept
    /// only if nothing wrote meanwhile.
    pub(crate) generation: u64,
    /// The times changed since the record was written.
    pub(crate) dirty: bool,
    /// A handle was given the file of the content cache to pass reads through.
    pub(crate) backed: bool,
    /// The overlay's file is a copy of this content of the base, not yet synced: until it
    /// is, the record names the base's content, which a crash can't take.
    pub(crate) copied: Option<(ContentId, u64)>,
}

pub(crate) enum Content<F> {
    /// The base's content, and the file of the cache while a handle is open.
    Base {
        id: ContentId,
        size: u64,
        file: Option<Arc<F>>,
    },
    /// A file of the overlay, numbered `key`: the inode's own number, or one given to the
    /// file of a merge.
    Overlay { file: Arc<F>, size: u64, key: u64 },
}

impl<F> Content<F> {
    pub(crate) fn size(&self) -> u64 {
        match self {
            Self::Base { size, .. } | Self::Overlay { size, .. } => *size,
        }
    }
}

pub(crate) struct LinkBody {
    /// The base's target, as a content, and its length.
    pub(crate) base: Option<(ContentId, u64)>,
    /// The target, once read, or as made.
    pub(crate) target: Option<Arc<[u8]>>,
}

pub(crate) struct DirBody {
    /// The tree it came from.
    pub(crate) original: Option<TreeId>,
    /// That tree's entries, once read.
    pub(crate) listing: Option<Arc<Listing>>,
    /// For a directory the overlay owns: what changed among the entries.
    pub(crate) deltas: Option<BTreeMap<Name, Option<u64>>>,
    /// For a lookup that ignores case: the names by their folded form, made when needed.
    pub(crate) fold: Option<BTreeMap<String, Name>>,
    /// The time a move of the base changed what is below it without going down into it:
    /// the entries of its tree show that time at least.
    pub(crate) stamp: Option<SystemTime>,
    /// The entries of the tree its block numbers, once read, where a move of the base made
    /// it another than `original`.
    pub(crate) numbered: Option<Arc<Listing>>,
    /// Where `listing` is not made yet after a move of the base: the old tree's entries and
    /// what differs in the new one, which make it when it is needed.
    pub(crate) pending: Option<Pending>,
}

/// The listing still to make of a directory after a move of the base: the old tree's
/// entries, and what differs in the new one.
pub(crate) type Pending = (Arc<Listing>, Arc<Changes>);

/// A tree's entries are not in memory.
pub(crate) struct Unread;

/// The entry `name` of a tree whose entries are `listing`, or are to be made from
/// `pending`.
pub(crate) fn listed_in(
    listing: Option<&Listing>,
    pending: Option<&Pending>,
    name: &str,
) -> Result<Option<BaseEntry>, Unread> {
    if let Some(listing) = listing {
        return Ok(find_entry(listing, name));
    }
    let (old, changes) = pending.ok_or(Unread)?;
    match changes.binary_search_by(|(entry, _)| entry.as_str().cmp(name)) {
        Ok(index) => Ok(match changes[index].1 {
            Change::Added(after) | Change::Changed { after, .. } => Some(after),
            Change::Removed(_) => None,
        }),
        Err(_) => Ok(find_entry(old, name)),
    }
}

impl DirBody {
    /// The entry `name` of its tree.
    pub(crate) fn listed(&self, name: &str) -> Result<Option<BaseEntry>, Unread> {
        listed_in(self.listing.as_deref(), self.pending.as_ref(), name)
    }
}

/// An open handle.
pub(crate) struct Handle {
    pub(crate) ino: u64,
    pub(crate) read: bool,
    pub(crate) write: bool,
    pub(crate) append: bool,
    /// The listing of an open directory, taken at opening and again at offset 0.
    pub(crate) listing: Option<Arc<[(Name, u64, Kind)]>>,
}

/// The state of a workspace.
pub(crate) struct State<F> {
    pub(crate) nodes: BTreeMap<u64, Node<F>>,
    /// The first number of each directory's block.
    pub(crate) dir_first: BTreeMap<u64, u64>,
    /// The directory of each block, by its first number.
    pub(crate) blocks: BTreeMap<u64, u64>,
    /// The tree each block numbers, where a move of the base made it another than its
    /// directory's.
    pub(crate) numbering: BTreeMap<u64, TreeId>,
    /// The pins of the directories whose tree a move of the base changed.
    pub(crate) pins: BTreeMap<u64, BTreeMap<Name, PinRecord>>,
    /// The directory and name of each number a pin gives.
    pub(crate) pinned: BTreeMap<u64, (u64, Name)>,
    /// The inode numbers whose files of the overlay a move of the base let go: their
    /// removal may wait for a sync, so a copy of the file of such an inode takes another
    /// number.
    pub(crate) retired: BTreeSet<u64>,
    /// The trees read, by id.
    pub(crate) trees: BTreeMap<TreeId, Arc<Listing>>,
    pub(crate) next_ino: u64,
    pub(crate) high_water: u64,
    pub(crate) handles: BTreeMap<u64, Handle>,
    pub(crate) next_fh: u64,
    pub(crate) journal: Journal,
    pub(crate) invalidations: Vec<Invalidation>,
    /// The files whose record lags behind them, as far as they know: a copy of a file of the
    /// base not yet synced, times that writes changed. A sync of the state settles them.
    pub(crate) lagging: BTreeSet<u64>,
    /// The base.
    pub(crate) base: TreeId,
    /// The time shown for the base's entries.
    pub(crate) created: SystemTime,
    /// The number of unchanged inodes in memory.
    pub(crate) clean: usize,
    /// The group of changes for the overlay, being made.
    pub(crate) ops: Vec<StateOp>,
    /// The overlay refused a group: nothing changes any more.
    pub(crate) broken: bool,
    /// Lookups are not counted: an inode out of the tree answers `ESTALE`
    /// ([`Lookups::Uncounted`](crate::Lookups::Uncounted)).
    pub(crate) uncounted: bool,
    /// The entries of directories in the order of their cookies, for listings by cookie:
    /// each while its directory's tree is the same, and no group changed its entries.
    pub(crate) cookies: BTreeMap<u64, CookieOrder>,
}

/// The most directories whose entries in the order of their cookies are kept.
pub(crate) const MAX_COOKIE_ORDERS: usize = 16;

/// The entries of a directory in the order of their cookies, and the entries of the tree
/// they were made with.
pub(crate) struct CookieOrder {
    pub(crate) listing: Option<Arc<Listing>>,
    pub(crate) entries: Arc<[Cookied]>,
}

/// An entry of a directory, with its cookie.
pub(crate) struct Cookied {
    pub(crate) cookie: u64,
    pub(crate) name: Name,
    pub(crate) ino: u64,
    pub(crate) kind: Kind,
}

/// How many numbers past the ones given the high mark is raised at a time.
const RESERVE: u64 = 4096;

/// The perms of the base's entries.
pub(crate) const FILE_PERM: u16 = 0o644;
pub(crate) const EXEC_PERM: u16 = 0o755;
pub(crate) const DIR_PERM: u16 = 0o755;
pub(crate) const LINK_PERM: u16 = 0o777;

/// The entry `name` of `listing`.
pub(crate) fn find_entry(listing: &Listing, name: &str) -> Option<BaseEntry> {
    listing
        .binary_search_by(|(entry, _)| entry.as_str().cmp(name))
        .ok()
        .map(|index| listing[index].1)
}

/// The name `name` folded, for a lookup that ignores case.
pub(crate) fn fold(name: &str) -> String {
    name.to_lowercase()
}

/// What an entry of a tree is.
pub(crate) fn base_kind(entry: &BaseEntry) -> Kind {
    match entry {
        BaseEntry::File {
            kind: FileKind::Symlink,
            ..
        } => Kind::Symlink,
        // A listing leaves conflicts out (`tree_listing`): never met.
        BaseEntry::File { .. } | BaseEntry::Conflict { .. } => Kind::File,
        BaseEntry::Dir { .. } => Kind::Dir,
    }
}

impl<F: urd_env::File> Node<F> {
    /// An inode of the base's entry `entry`, named `name` in `parent`, showing the time
    /// `time`; a directory's entries show `stamp` at least.
    pub(crate) fn of_base(
        parent: u64,
        name: Name,
        entry: &BaseEntry,
        time: SystemTime,
        stamp: Option<SystemTime>,
    ) -> Self {
        let (perm, body) = match *entry {
            // A listing leaves conflicts out (`tree_listing`): never met, and an empty file if
            // it were.
            BaseEntry::Conflict { .. } => {
                let empty = BaseEntry::File {
                    content: ContentId::of(&[]),
                    size: 0,
                    kind: FileKind::Regular,
                };
                return Self::of_base(parent, name, &empty, time, stamp);
            }
            BaseEntry::File {
                content,
                size,
                kind: FileKind::Symlink,
            } => (
                LINK_PERM,
                Body::Link(LinkBody {
                    base: Some((content, size)),
                    target: None,
                }),
            ),
            BaseEntry::File {
                content,
                size,
                kind,
            } => (
                if kind == FileKind::Executable {
                    EXEC_PERM
                } else {
                    FILE_PERM
                },
                Body::File(FileBody {
                    content: Content::Base {
                        id: content,
                        size,
                        file: None,
                    },
                    hash: Some(content),
                    generation: 0,
                    dirty: false,
                    backed: false,
                    copied: None,
                }),
            ),
            BaseEntry::Dir { tree, .. } => (
                DIR_PERM,
                Body::Dir(DirBody {
                    original: Some(tree),
                    listing: None,
                    deltas: None,
                    fold: None,
                    stamp,
                    numbered: None,
                    pending: None,
                }),
            ),
        };
        Self {
            parent,
            name,
            lookups: 0,
            opens: 0,
            children: 0,
            changed: false,
            perm,
            mtime: time,
            ctime: time,
            body,
        }
    }

    pub(crate) fn kind(&self) -> Kind {
        match self.body {
            Body::File(_) => Kind::File,
            Body::Link(_) => Kind::Symlink,
            Body::Dir(_) => Kind::Dir,
        }
    }

    /// The record the overlay keeps of it, the inode `ino`.
    pub(crate) fn record(&self, ino: u64) -> NodeRecord {
        let what = match &self.body {
            Body::File(file) => match &file.content {
                Content::Base { id, size, .. } => NodeWhat::BaseFile {
                    content: *id,
                    size: *size,
                },
                Content::Overlay { key, .. } => match file.copied {
                    Some((content, size)) => NodeWhat::BaseFile { content, size },
                    None => NodeWhat::File {
                        file: (*key != ino).then_some(*key),
                    },
                },
            },
            Body::Link(link) => match (&link.base, &link.target) {
                (Some((content, size)), _) => NodeWhat::BaseSymlink {
                    content: *content,
                    size: *size,
                },
                (None, target) => NodeWhat::Symlink {
                    target: target.as_deref().unwrap_or_default().to_vec(),
                },
            },
            Body::Dir(dir) => NodeWhat::Dir {
                original: dir.original,
                stamp: dir.stamp,
            },
        };
        NodeRecord {
            what,
            perm: self.perm,
            mtime: self.mtime,
            ctime: self.ctime,
        }
    }
}

impl<F: urd_env::File> State<F> {
    /// The inode `ino`, which must be in memory.
    pub(crate) fn node(&self, ino: u64) -> Result<&Node<F>, Stop> {
        self.nodes.get(&ino).ok_or(Stop::Fail(Errno::Stale))
    }

    /// The inode `ino`, which must be in memory.
    pub(crate) fn node_mut(&mut self, ino: u64) -> Result<&mut Node<F>, Stop> {
        self.nodes.get_mut(&ino).ok_or(Stop::Fail(Errno::Stale))
    }

    /// The directory part of the inode `ino`.
    pub(crate) fn dir(&self, ino: u64) -> Result<&DirBody, Stop> {
        match &self.node(ino)?.body {
            Body::Dir(dir) => Ok(dir),
            _ => Err(Errno::NotDir.into()),
        }
    }

    pub(crate) fn dir_mut(&mut self, ino: u64) -> Result<&mut DirBody, Stop> {
        match &mut self.node_mut(ino)?.body {
            Body::Dir(dir) => Ok(dir),
            _ => Err(Errno::NotDir.into()),
        }
    }

    /// Gives `count` new numbers, in a row, and raises the high mark past them.
    pub(crate) fn alloc(&mut self, count: u64) -> u64 {
        let first = self.next_ino;
        self.next_ino += count;
        if self.next_ino > self.high_water {
            self.high_water = self.next_ino + RESERVE;
            self.ops.push(StateOp::HighWater(self.high_water));
        }
        first
    }

    /// The time the base's entry `name` of `dir` shows, and, for a directory, the time the
    /// entries below it show at least: those a move of the base set, or the time of the
    /// workspace.
    pub(crate) fn base_times(&self, dir: u64, name: &str) -> (SystemTime, Option<SystemTime>) {
        let stamp = match self.nodes.get(&dir).map(|node| &node.body) {
            Some(Body::Dir(body)) => body.stamp,
            _ => None,
        };
        let pin = self.pins.get(&dir).and_then(|pins| pins.get(name));
        let time = [stamp, pin.map(|pin| pin.time)]
            .into_iter()
            .flatten()
            .fold(self.created, SystemTime::max);
        let below = [stamp, pin.and_then(|pin| pin.below)]
            .into_iter()
            .flatten()
            .max();
        (time, below)
    }

    /// Puts in memory the inode `ino` of the base's entry `entry` of `dir`.
    fn insert_base(&mut self, ino: u64, dir: u64, name: Name, entry: &BaseEntry) {
        let (time, stamp) = self.base_times(dir, name.as_str());
        let node = Node::of_base(dir, name, entry, time, stamp);
        self.nodes.insert(ino, node);
        self.clean += 1;
        if let Some(parent) = self.nodes.get_mut(&dir) {
            parent.children += 1;
        }
    }

    /// The entries of the tree the block of the loaded directory `dir` numbers.
    pub(crate) fn numbered(&self, dir: u64) -> Option<&Arc<Listing>> {
        let body = self.dir(dir).ok()?;
        if self.numbering.contains_key(&dir) {
            body.numbered.as_ref()
        } else {
            body.listing.as_ref()
        }
    }

    /// The number of the entry `name` of the tree of the loaded directory `dir`, which no
    /// delta hides: its pin's, or the one its place in the block's tree gives.
    pub(crate) fn listed_number(&self, dir: u64, name: &str) -> Result<u64, Stop> {
        if let Some(pin) = self.pins.get(&dir).and_then(|pins| pins.get(name)) {
            return pin.ino.ok_or(Stop::Fail(Errno::Stale));
        }
        let numbered = self.numbered(dir).ok_or(Errno::Stale)?;
        let index = numbered
            .binary_search_by(|(entry, _)| entry.as_str().cmp(name))
            .map_err(|_| Errno::Stale)?;
        Ok(self.dir_first.get(&dir).ok_or(Errno::Stale)? + index as u64)
    }

    /// Makes sure the inode `ino` is in memory: an unchanged inode dropped is made again
    /// from its number, through its pin or the block of its directory.
    pub(crate) fn ensure(&mut self, ino: u64) -> Result<(), Stop> {
        if self.nodes.contains_key(&ino) {
            return Ok(());
        }
        let (dir, name) = if let Some((dir, name)) = self.pinned.get(&ino).cloned() {
            self.ensure(dir)?;
            self.load_dir(dir)?;
            (dir, name)
        } else {
            let Some((&first, &dir)) = self.blocks.range(..=ino).next_back() else {
                return Err(Errno::Stale.into());
            };
            if dir == ino {
                return Err(Errno::Stale.into());
            }
            self.ensure(dir)?;
            self.load_dir(dir)?;
            let numbered = self.numbered(dir).ok_or(Errno::Stale)?;
            let index = usize::try_from(ino - first).map_err(|_| Errno::Stale)?;
            let (name, _) = numbered.get(index).ok_or(Errno::Stale)?;
            if self
                .pins
                .get(&dir)
                .is_some_and(|pins| pins.contains_key(name))
            {
                // A move gave the name another number, or took it.
                return Err(Errno::Stale.into());
            }
            (dir, name.clone())
        };
        let body = self.dir(dir)?;
        if body
            .deltas
            .as_ref()
            .is_some_and(|deltas| deltas.contains_key(&name))
        {
            return Err(Errno::Stale.into());
        }
        let listing = body.listing.clone().ok_or(Errno::Stale)?;
        let entry = find_entry(&listing, name.as_str()).ok_or(Errno::Stale)?;
        self.insert_base(ino, dir, name, &entry);
        Ok(())
    }

    /// Makes sure the inode `ino` is in memory, as [`ensure`](Self::ensure), and, when
    /// lookups are not counted, that it is in the tree: `ESTALE` if it, or a directory above
    /// it, was taken out.
    pub(crate) fn ensure_live(&mut self, ino: u64) -> Result<(), Stop> {
        self.ensure(ino)?;
        self.live(ino)
    }

    /// When lookups are not counted, `ESTALE` if the inode `ino`, in memory, or a directory
    /// above it, was taken out of the tree.
    pub(crate) fn live(&self, ino: u64) -> Result<(), Stop> {
        if !self.uncounted {
            return Ok(());
        }
        let mut at = ino;
        while at != ROOT {
            match self.nodes.get(&at) {
                Some(node) if node.parent != 0 => at = node.parent,
                _ => return Err(Errno::Stale.into()),
            }
        }
        Ok(())
    }

    /// Reads the tree of the directory `ino` if it isn't yet, and the tree its block
    /// numbers, and numbers its entries if they aren't yet.
    pub(crate) fn load_dir(&mut self, ino: u64) -> Result<(), Stop> {
        let body = self.dir(ino)?;
        let listing = match (&body.listing, &body.pending, body.original) {
            (Some(listing), _, _) => Arc::clone(listing),
            (None, Some((old, changes)), _) => patched(old, changes),
            (None, None, None) => Arc::from(Vec::new()),
            (None, None, Some(tree)) => self.trees.get(&tree).cloned().ok_or(Stop::Tree(tree))?,
        };
        let numbered = match self.numbering.get(&ino) {
            Some(tree) if body.numbered.is_none() => {
                Some(self.trees.get(tree).cloned().ok_or(Stop::Tree(*tree))?)
            }
            _ => None,
        };
        let len = listing.len() as u64;
        let body = self.dir_mut(ino)?;
        body.listing = Some(listing);
        body.pending = None;
        if numbered.is_some() {
            body.numbered = numbered;
        }
        if len > 0 && !self.dir_first.contains_key(&ino) {
            let first = self.alloc(len);
            self.dir_first.insert(ino, first);
            self.blocks.insert(first, ino);
            self.ops.push(StateOp::Block {
                dir: ino,
                first,
                tree: None,
            });
        }
        Ok(())
    }

    /// The number of the entry `name` of the loaded directory `dir`, without putting it in
    /// memory.
    pub(crate) fn peek(&self, dir: u64, name: &str) -> Option<u64> {
        let body = self.dir(dir).ok()?;
        if let Some(slot) = body.deltas.as_ref().and_then(|deltas| deltas.get(name)) {
            return *slot;
        }
        body.listed(name).ok()??;
        self.listed_number(dir, name).ok()
    }

    /// The inode of the entry `name` of `dir`, by its exact name, put in memory.
    pub(crate) fn child(&mut self, dir: u64, name: &str) -> Result<Option<u64>, Stop> {
        self.load_dir(dir)?;
        let body = self.dir(dir)?;
        if let Some(slot) = body.deltas.as_ref().and_then(|deltas| deltas.get(name)) {
            return Ok(*slot);
        }
        let listing = body.listing.clone().ok_or(Errno::Stale)?;
        let Ok(index) = listing.binary_search_by(|(entry, _)| entry.as_str().cmp(name)) else {
            return Ok(None);
        };
        let ino = self.listed_number(dir, name)?;
        if !self.nodes.contains_key(&ino) {
            let (name, entry) = &listing[index];
            self.insert_base(ino, dir, name.clone(), entry);
        }
        Ok(Some(ino))
    }

    /// The inode of the entry `name` of `dir` and its name there: by its exact name, or, if
    /// `ci`, by its name folded.
    pub(crate) fn find(
        &mut self,
        dir: u64,
        name: &str,
        ci: bool,
    ) -> Result<Option<(u64, Name)>, Stop> {
        if let Some(ino) = self.child(dir, name)? {
            return Ok(Some((ino, self.node(ino)?.name.clone())));
        }
        if !ci {
            return Ok(None);
        }
        if self.dir(dir)?.fold.is_none() {
            let mut index = BTreeMap::new();
            for (entry, _, _) in self.entries(dir)? {
                index.entry(fold(entry.as_str())).or_insert(entry);
            }
            self.dir_mut(dir)?.fold = Some(index);
        }
        let real = self
            .dir(dir)?
            .fold
            .as_ref()
            .and_then(|index| index.get(&fold(name)))
            .cloned();
        match real {
            Some(real) => {
                let ino = self.child(dir, real.as_str())?.ok_or(Errno::Stale)?;
                Ok(Some((ino, real)))
            }
            None => Ok(None),
        }
    }

    /// The entries of the directory `dir`, by name: name, number, kind.
    pub(crate) fn entries(&mut self, dir: u64) -> Result<Vec<(Name, u64, Kind)>, Stop> {
        self.load_dir(dir)?;
        let body = self.dir(dir)?;
        let listing = body.listing.clone().ok_or(Errno::Stale)?;
        let mut entries: Vec<(Name, u64, Kind)> = Vec::with_capacity(listing.len());
        let empty = BTreeMap::new();
        let deltas = body.deltas.as_ref().unwrap_or(&empty);
        for (name, entry) in listing.iter() {
            if !deltas.contains_key(name) {
                let number = self.listed_number(dir, name.as_str())?;
                entries.push((name.clone(), number, base_kind(entry)));
            }
        }
        for (name, slot) in deltas {
            if let Some(ino) = slot {
                entries.push((name.clone(), *ino, self.node(*ino)?.kind()));
            }
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(entries)
    }

    /// The inodes in memory whose parent is the directory `dir`, through its entries in
    /// memory: none if it holds none.
    pub(crate) fn loaded_children(&self, dir: u64) -> Vec<u64> {
        let Some(node) = self.nodes.get(&dir) else {
            return Vec::new();
        };
        let Body::Dir(body) = &node.body else {
            return Vec::new();
        };
        if node.children == 0 {
            return Vec::new();
        }
        let mut children = Vec::new();
        let mut keep = |ino: u64| {
            if self
                .nodes
                .get(&ino)
                .is_some_and(|child| child.parent == dir)
            {
                children.push(ino);
            }
        };
        if let Some(deltas) = &body.deltas {
            for ino in deltas.values().flatten() {
                keep(*ino);
            }
        }
        if let Some(listing) = &body.listing {
            for (name, _) in listing.iter() {
                let hidden = body
                    .deltas
                    .as_ref()
                    .is_some_and(|deltas| deltas.contains_key(name));
                if !hidden && let Ok(ino) = self.listed_number(dir, name.as_str()) {
                    keep(ino);
                }
            }
        }
        children
    }

    /// The entries of the directory `dir` in the order of their cookies, given by `cookie`,
    /// and of their names where their cookies are the same: kept while its tree is the same
    /// and no group changes its entries (see [`forget_cookies`](Self::forget_cookies)).
    pub(crate) fn cookie_order(
        &mut self,
        dir: u64,
        cookie: impl Fn(&str) -> u64,
    ) -> Result<Arc<[Cookied]>, Stop> {
        self.load_dir(dir)?;
        let listing = self.dir(dir)?.listing.clone();
        if let Some(kept) = self.cookies.get(&dir) {
            let same = match (&kept.listing, &listing) {
                (Some(kept), Some(now)) => Arc::ptr_eq(kept, now),
                (None, None) => true,
                _ => false,
            };
            if same {
                return Ok(Arc::clone(&kept.entries));
            }
        }
        let mut entries: Vec<Cookied> = self
            .entries(dir)?
            .into_iter()
            .map(|(name, ino, kind)| Cookied {
                cookie: cookie(name.as_str()),
                name,
                ino,
                kind,
            })
            .collect();
        // Sorted by name already: a stable sort keeps names in order within a cookie.
        entries.sort_by_key(|entry| entry.cookie);
        let entries: Arc<[Cookied]> = entries.into();
        if self.cookies.len() >= MAX_COOKIE_ORDERS && !self.cookies.contains_key(&dir) {
            self.cookies.pop_first();
        }
        self.cookies.insert(
            dir,
            CookieOrder {
                listing,
                entries: Arc::clone(&entries),
            },
        );
        Ok(entries)
    }

    /// Forgets the entries in the order of their cookies of each directory whose entries
    /// the group `ops` changes.
    pub(crate) fn forget_cookies(&mut self, ops: &[StateOp]) {
        if self.cookies.is_empty() {
            return;
        }
        for op in ops {
            match op {
                StateOp::Delta { dir, .. }
                | StateOp::RemoveDelta { dir, .. }
                | StateOp::Pin { dir, .. }
                | StateOp::RemovePin { dir, .. }
                | StateOp::Block { dir, .. }
                | StateOp::RemoveBlock(dir)
                | StateOp::RemoveNode(dir) => {
                    self.cookies.remove(dir);
                }
                _ => {}
            }
        }
    }

    /// Whether the directory `dir` has no entry.
    pub(crate) fn is_empty(&mut self, dir: u64) -> Result<bool, Stop> {
        self.load_dir(dir)?;
        let body = self.dir(dir)?;
        let empty = BTreeMap::new();
        let deltas = body.deltas.as_ref().unwrap_or(&empty);
        let listed = body
            .listing
            .as_ref()
            .is_some_and(|listing| listing.iter().any(|(name, _)| !deltas.contains_key(name)));
        Ok(!listed && deltas.values().all(Option::is_none))
    }

    /// The path of the inode `ino`; `None` for the root and for an inode removed.
    pub(crate) fn path(&self, ino: u64) -> Option<RepoPath> {
        let mut names = Vec::new();
        let mut at = ino;
        while at != ROOT {
            let node = self.nodes.get(&at)?;
            if node.parent == 0 {
                return None;
            }
            names.push(node.name.as_str());
            at = node.parent;
        }
        if names.is_empty() {
            return None;
        }
        names.reverse();
        RepoPath::new(names.join("/")).ok()
    }

    /// Whether `ino` is `ancestor` or inside it.
    pub(crate) fn is_under(&self, ino: u64, ancestor: u64) -> bool {
        let mut at = ino;
        loop {
            if at == ancestor {
                return true;
            }
            if at == ROOT {
                return false;
            }
            match self.nodes.get(&at) {
                Some(node) if node.parent != 0 => at = node.parent,
                _ => return false,
            }
        }
    }

    /// The attributes of the inode `ino`, in memory.
    pub(crate) fn attr(&self, ino: u64) -> Result<Attr, Stop> {
        let node = self.node(ino)?;
        let size = match &node.body {
            Body::File(file) => file.content.size(),
            Body::Link(link) => match (&link.target, link.base) {
                (Some(target), _) => target.len() as u64,
                (None, Some((_, size))) => size,
                (None, None) => 0,
            },
            Body::Dir(_) => 0,
        };
        Ok(Attr {
            ino,
            kind: node.kind(),
            size,
            perm: node.perm,
            nlink: 1,
            mtime: node.mtime,
            ctime: node.ctime,
            atime: node.mtime,
        })
    }

    /// Adds the record of `ino` to the group.
    pub(crate) fn record(&mut self, ino: u64) -> Result<(), Stop> {
        let node = self.node_mut(ino)?;
        if let Body::File(file) = &mut node.body {
            file.dirty = false;
        }
        let record = node.record(ino);
        self.ops.push(StateOp::Node(ino, record));
        Ok(())
    }

    /// Makes the inode `ino` changed, with every directory above it owned by the overlay and
    /// holding it in its deltas. Records each inode that becomes changed; an inode removed
    /// from the tree changes nothing of the overlay.
    pub(crate) fn own(&mut self, ino: u64) -> Result<(), Stop> {
        let mut chain = Vec::new();
        let mut at = ino;
        loop {
            chain.push(at);
            if at == ROOT {
                break;
            }
            let node = self.node(at)?;
            if node.parent == 0 {
                // Removed from the tree: nothing of it is in the overlay.
                return Ok(());
            }
            let parent = self.node(node.parent)?;
            let linked = parent.changed
                && matches!(&parent.body, Body::Dir(DirBody { deltas: Some(deltas), .. })
                    if deltas.get(&node.name) == Some(&Some(at)));
            if linked {
                break;
            }
            at = node.parent;
        }
        for &at in chain.iter().rev() {
            let node = self.node_mut(at)?;
            if !node.changed {
                node.changed = true;
                if let Body::Dir(dir) = &mut node.body
                    && dir.deltas.is_none()
                {
                    dir.deltas = Some(BTreeMap::new());
                }
                self.clean -= 1;
                self.record(at)?;
            }
            if at != ROOT {
                let node = self.node(at)?;
                let (parent, name) = (node.parent, node.name.clone());
                let deltas = self.dir_mut(parent)?.deltas.get_or_insert_default();
                if deltas.get(&name) != Some(&Some(at)) {
                    deltas.insert(name.clone(), Some(at));
                    self.ops.push(StateOp::Delta {
                        dir: parent,
                        name,
                        ino: Some(at),
                    });
                }
            }
        }
        Ok(())
    }

    /// Sets the times of the directory `dir`, owned, to `now`, after a change of its entries.
    pub(crate) fn touch(&mut self, dir: u64, now: SystemTime) -> Result<(), Stop> {
        let node = self.node_mut(dir)?;
        node.mtime = now;
        node.ctime = now;
        self.record(dir)
    }

    /// Takes the entry `name` of the owned directory `dir`, the inode `ino`, out of it.
    pub(crate) fn detach(&mut self, dir: u64, name: &Name, ino: u64) -> Result<(), Stop> {
        let body = self.dir_mut(dir)?;
        let listed = matches!(body.listed(name.as_str()), Ok(Some(_)));
        body.fold = None;
        let deltas = body.deltas.get_or_insert_default();
        if listed {
            deltas.insert(name.clone(), None);
            self.ops.push(StateOp::Delta {
                dir,
                name: name.clone(),
                ino: None,
            });
        } else {
            deltas.remove(name);
            self.ops.push(StateOp::RemoveDelta {
                dir,
                name: name.clone(),
            });
        }
        if let Some(parent) = self.nodes.get_mut(&dir) {
            parent.children = parent.children.saturating_sub(1);
        }
        self.node_mut(ino)?.parent = 0;
        Ok(())
    }

    /// Puts the inode `ino`, changed and out of the tree, in the owned directory `dir` as
    /// `name`.
    pub(crate) fn attach(&mut self, dir: u64, name: Name, ino: u64) -> Result<(), Stop> {
        let body = self.dir_mut(dir)?;
        body.fold = None;
        body.deltas
            .get_or_insert_default()
            .insert(name.clone(), Some(ino));
        self.ops.push(StateOp::Delta {
            dir,
            name: name.clone(),
            ino: Some(ino),
        });
        let node = self.node_mut(ino)?;
        node.parent = dir;
        node.name = name;
        self.node_mut(dir)?.children += 1;
        Ok(())
    }

    /// Takes the entry `name` of `dir`, the inode `ino`, out of the tree, as a removal:
    /// nothing of it is left in the overlay, and its memory goes once nothing holds it.
    pub(crate) fn remove<O: Overlay<File = F>>(
        &mut self,
        dir: u64,
        name: &Name,
        ino: u64,
        now: SystemTime,
        overlay: &O,
    ) -> Result<(), Stop> {
        let path = self.path(ino);
        self.own(dir)?;
        self.touch(dir, now)?;
        self.detach(dir, name, ino)?;
        let node = self.node_mut(ino)?;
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
            self.clean += 1;
            ops.push(StateOp::RemoveNode(ino));
        }
        self.forget_block(ino, &mut ops);
        self.ops.extend(ops);
        self.log(JournalKind::Removed, path);
        self.maybe_drop(ino, overlay);
        Ok(())
    }

    /// Forgets the block of the directory `ino`, gone, and its pins.
    pub(crate) fn forget_block(&mut self, ino: u64, ops: &mut Vec<StateOp>) {
        if let Some(first) = self.dir_first.remove(&ino) {
            self.blocks.remove(&first);
            ops.push(StateOp::RemoveBlock(ino));
        }
        self.numbering.remove(&ino);
        for (name, pin) in self.pins.remove(&ino).unwrap_or_default() {
            if let Some(number) = pin.ino {
                self.pinned.remove(&number);
            }
            ops.push(StateOp::RemovePin { dir: ino, name });
        }
    }

    /// Adds a change at `path` to the journal, and to the group.
    pub(crate) fn log(&mut self, kind: JournalKind, path: Option<RepoPath>) {
        let Some(path) = path else { return };
        let (entry, dropped) = self.journal.append(kind, path);
        if let Some(entry) = entry {
            self.ops.push(StateOp::Journal(entry));
        }
        self.ops
            .extend(dropped.into_iter().map(StateOp::RemoveJournal));
    }

    /// Drops the inode `ino` from memory if nothing holds it: no lookup, no handle, no
    /// inode below it, no record (or out of the tree).
    pub(crate) fn maybe_drop<O: Overlay<File = F>>(&mut self, ino: u64, overlay: &O) {
        let Some(node) = self.nodes.get(&ino) else {
            return;
        };
        if ino == ROOT
            || node.lookups > 0
            || node.opens > 0
            || node.children > 0
            || (node.changed && node.parent != 0)
        {
            return;
        }
        self.drop_node(ino, overlay);
    }

    /// Drops the inode `ino` from memory, and the directories above it that nothing holds.
    pub(crate) fn drop_node<O: Overlay<File = F>>(&mut self, ino: u64, overlay: &O) {
        let Some(node) = self.nodes.remove(&ino) else {
            return;
        };
        if !node.changed {
            self.clean = self.clean.saturating_sub(1);
        }
        if node.parent == 0 {
            if let Body::File(FileBody {
                content: Content::Overlay { key, .. },
                ..
            }) = node.body
            {
                // Its record is gone already: the file goes once that is durable.
                let _ = overlay.remove_file(key);
            }
            return;
        }
        if let Some(parent) = self.nodes.get_mut(&node.parent) {
            parent.children = parent.children.saturating_sub(1);
        }
        self.maybe_drop(node.parent, overlay);
    }

    /// Drops unchanged inodes that no handle holds and that have none below them, looked up
    /// or not, until at most nine tenths of `max` are left: each can be made again from its
    /// number.
    pub(crate) fn sweep(&mut self, max: usize) {
        if self.clean <= max {
            return;
        }
        let target = max - max / 10;
        let candidates: Vec<u64> = self
            .nodes
            .iter()
            .filter(|(ino, node)| {
                **ino != ROOT
                    && !node.changed
                    && node.opens == 0
                    && node.children == 0
                    && node.parent != 0
            })
            .map(|(ino, _)| *ino)
            .collect();
        for ino in candidates {
            if self.clean <= target {
                break;
            }
            let Some(node) = self.nodes.get(&ino) else {
                continue;
            };
            if node.children == 0 && node.opens == 0 {
                let parent = node.parent;
                self.nodes.remove(&ino);
                self.clean = self.clean.saturating_sub(1);
                if let Some(parent) = self.nodes.get_mut(&parent) {
                    parent.children = parent.children.saturating_sub(1);
                }
            }
        }
    }

    /// Takes word that the copy `file` of the file `ino` is synced: its record may name it
    /// now, if it is still the inode's file and in the tree.
    pub(crate) fn settle_copy(&mut self, ino: u64, file: &Arc<F>) {
        let Some(node) = self.nodes.get_mut(&ino) else {
            return;
        };
        let Body::File(body) = &mut node.body else {
            return;
        };
        let same =
            matches!(&body.content, Content::Overlay { file: own, .. } if Arc::ptr_eq(own, file));
        if !same || body.copied.take().is_none() || !node.changed || node.parent == 0 {
            return;
        }
        let _ = self.record(ino);
    }

    /// Reads the whole content of `file`, of length `size` at most.
    pub(crate) fn read_all(file: &F) -> Result<Vec<u8>, Stop> {
        let len = file.len().map_err(|error| Errno::of_io(&error))?;
        let mut bytes = vec![0; usize::try_from(len).map_err(|_| Errno::FBig)?];
        file.read_exact_at(&mut bytes, 0)
            .map_err(|error| Errno::of_io(&error))?;
        Ok(bytes)
    }
}
