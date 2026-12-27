//! The core: [`Vfs`], a workspace over a base, an overlay and a content cache.

mod access;
mod listing;
mod load;
mod moves;
mod ops;
mod state;
mod walk;

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use urd_env::{Env, FileOf};
use urd_types::id::TreeId;
use urd_types::path::{Name, RepoPath};
use urd_types::shard::CheckedNodes;
use urd_types::tree::Tree;

use crate::cache::FileCache;
use crate::error::{Errno, VfsError};
use crate::journal::{JournalKind, JournalToken, Since};
use crate::merging::Records;
use crate::overlay::{Durability, Overlay};
use crate::source::{CHECKED_NODES, Nodes, Source};
use crate::status::{Status, StatusSince};

pub use access::{Access, Caller, Owner, access};
pub use listing::{COOKIE_DOT, COOKIE_DOTDOT, cookie_of};
use state::{Body, Content, Listing, State, Stop};

/// The options of a workspace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Options {
    /// Whether lookup ignores case, as the file systems of macOS and Windows do by default:
    /// a name finds the entry whose name folds to the same lowercase, if none has it
    /// exactly, and a name made where such an entry is finds that entry. Off by default.
    pub case_insensitive: bool,
    /// The most unchanged inodes kept in memory: past it, those that no handle holds are
    /// dropped, looked up or not. 1,048,576 by default.
    pub max_clean_nodes: usize,
    /// The most entries the journal keeps. 65,536 by default.
    pub journal_limit: usize,
    /// The most trees kept in memory that no directory in memory holds. 4,096 by default.
    pub max_trees: usize,
    /// The largest file, in bytes, that a move of the base merges line by line: a file
    /// changed on both sides with a side larger than this is a conflict, and the workspace
    /// keeps its own. The line diff costs about `n × √n` on a file built against it. 8 MiB
    /// by default.
    pub max_merge_bytes: u64,
    /// Whether the backend's kernel counts its lookups and says when it forgets them, as
    /// FUSE does. [`Lookups::Counted`] by default.
    pub lookups: Lookups,
}

/// How a workspace keeps the inodes the kernel was told of.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Lookups {
    /// The kernel counts the lookups of each inode, and says when it forgets them, as FUSE
    /// does: an inode taken out of the tree answers its last attributes until forgotten.
    #[default]
    Counted,
    /// The kernel never says it forgot an inode, as an NFS client: lookups are not counted,
    /// an inode stays in memory while it is in the tree or open, and one taken out of the
    /// tree (removed, or by a move of the base) answers `ESTALE`, as does one below it; but
    /// to the calls that end a handle.
    Uncounted,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            case_insensitive: false,
            max_clean_nodes: 1 << 20,
            journal_limit: 1 << 16,
            max_trees: 4096,
            max_merge_bytes: 8 << 20,
            lookups: Lookups::Counted,
        }
    }
}

/// What the kernel may hold that a change the kernel didn't make itself has made stale: a
/// backend sends the notification of its protocol for each.
///
/// A change made through [`RequestFs`](crate::RequestFs) gives none: the kernel made it, and
/// knows; but for the copy into the overlay of a file a handle was given the content cache's
/// file of, to pass reads through, which names its inode. A change it didn't make does (word that a path changed behind the core, and later
/// a move of the base): an entry for each name that appeared, went or now names another
/// inode, and an inode for each inode in memory whose attributes or content changed. An
/// increment of the kernel's epoch alone is not enough: it leaves the pages of an inode
/// still referenced.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Invalidation {
    /// The entry `name` of the directory `parent`.
    Entry {
        /// The directory.
        parent: u64,
        /// The name.
        name: Name,
    },
    /// The attributes and the cached content of `ino`.
    Inode {
        /// The inode.
        ino: u64,
    },
}

/// A workspace: the base tree `base`, read through `source`, changed by `overlay`, with the
/// contents of unchanged files in `cache`. See the [crate documentation](crate).
///
/// It is `Send + Sync`: a backend calls it from as many threads as it serves requests on.
/// Every call takes one lock for the time it changes or reads the state in memory, never
/// while it waits for a fetch or a sync.
pub struct Vfs<E: Env, S, O> {
    env: E,
    source: S,
    overlay: O,
    cache: FileCache<E>,
    options: Options,
    state: Mutex<State<FileOf<E>>>,
    /// The last status, by the journal number it saw; held while one is made, so that
    /// another waits for it.
    status: tokio::sync::Mutex<Option<(u64, Arc<Status>)>>,
    /// The nodes of trees read from `source` and checked in full, at most
    /// [`CHECKED_NODES`]: read again, they are checked against their ids and their places,
    /// not alone again. Held only to look one up or note one, never while a fetch waits.
    checked: Mutex<CheckedNodes>,
    /// The conflicts the moves left in files, to learn from once committed; kept only for
    /// a move given known resolutions.
    records: Mutex<Records>,
}

impl<E: Env, S: Source, O: Overlay<File = FileOf<E>>> Vfs<E, S, O> {
    /// Opens the workspace whose changes `overlay` holds: a new one over `base` if it holds
    /// none. The first number of the new run of the journal is durable when it returns.
    ///
    /// # Errors
    ///
    /// [`VfsError::OtherBase`] if the overlay holds a workspace over another base; an error
    /// of the overlay, or [`VfsError::Corrupt`] if what it holds can't be read.
    pub async fn open(
        env: E,
        source: S,
        overlay: O,
        cache: FileCache<E>,
        base: TreeId,
        options: Options,
    ) -> Result<Self, VfsError> {
        let snapshot = overlay.load().await?;
        let (state, ops) = load::build(&env, &overlay, snapshot, base, &options)?;
        overlay.apply(ops)?;
        overlay.sync().await?;
        Ok(Self {
            env,
            source,
            overlay,
            cache,
            options,
            state: Mutex::new(state),
            status: tokio::sync::Mutex::new(None),
            checked: Mutex::new(CheckedNodes::new(CHECKED_NODES)),
            records: Mutex::new(Records::default()),
        })
    }

    /// The base the workspace shows, changed by its overlay.
    pub fn base(&self) -> TreeId {
        self.lock().base
    }

    /// The overlay.
    pub fn overlay(&self) -> &O {
        &self.overlay
    }

    /// The content cache.
    pub fn cache(&self) -> &FileCache<E> {
        &self.cache
    }

    fn lock(&self) -> MutexGuard<'_, State<FileOf<E>>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The reader of the base's trees, which remembers the nodes it checked.
    fn nodes(&self) -> Nodes<'_, S> {
        Nodes::new(&self.source, &self.checked)
    }

    /// Runs `step` on the state until it ends: whenever it stops for a tree or a content,
    /// fetches it, then runs it again. A step stops only before it changes anything.
    async fn run<T>(
        &self,
        mut step: impl FnMut(&mut State<FileOf<E>>) -> Result<T, Stop> + Send,
    ) -> Result<T, Errno> {
        loop {
            let wanted = {
                let mut state = self.lock();
                let result = step(&mut state);
                self.finish(&mut state)?;
                match result {
                    Ok(value) => return Ok(value),
                    Err(Stop::Fail(errno)) => return Err(errno),
                    Err(wanted) => wanted,
                }
            };
            self.fetch(wanted).await?;
        }
    }

    /// Hands the group of changes to the overlay, and drops inodes past the bound.
    fn finish(&self, state: &mut State<FileOf<E>>) -> Result<(), Errno> {
        state.sweep(self.options.max_clean_nodes);
        if state.ops.is_empty() {
            return Ok(());
        }
        let ops = std::mem::take(&mut state.ops);
        state.forget_cookies(&ops);
        if state.broken {
            return Err(Errno::Io);
        }
        if self.overlay.apply(ops).is_err() {
            state.broken = true;
            return Err(Errno::Io);
        }
        Ok(())
    }

    /// Fetches what `stop` asks for: a tree into memory, a content into the cache.
    async fn fetch(&self, stop: Stop) -> Result<(), Errno> {
        match stop {
            Stop::Fail(errno) => Err(errno),
            Stop::Tree(id) => self.tree_listing(id).await.map(|_| ()),
            Stop::Content(id) => {
                let bytes = self
                    .source
                    .content(id)
                    .await
                    .map_err(|_| Errno::Io)?
                    .ok_or(Errno::Io)?;
                self.cache
                    .put(id, bytes)
                    .await
                    .map_err(|error| Errno::of_io(&error))
            }
        }
    }

    /// The entries of the tree `id`: from memory, or fetched and kept.
    async fn tree_listing(&self, id: TreeId) -> Result<Arc<Listing>, Errno> {
        if let Some(listing) = self.lock().trees.get(&id) {
            return Ok(Arc::clone(listing));
        }
        let tree = Tree::read_async(id, self.nodes())
            .await
            .map_err(|_| Errno::Io)?;
        let listing: Arc<Listing> = tree.entries.into_iter().collect::<Vec<_>>().into();
        let mut state = self.lock();
        if state.trees.len() >= self.options.max_trees {
            state
                .trees
                .retain(|_, listing| Arc::strong_count(listing) > 1);
        }
        state.trees.insert(id, Arc::clone(&listing));
        Ok(listing)
    }

    /// Makes every change recorded so far durable: the times that writes changed, then the
    /// overlay's state.
    ///
    /// A daemon calls it now and then, and before it stops: a change is durable only after
    /// a sync, an `fsync`, or a [`persist`](Self::persist).
    ///
    /// # Errors
    ///
    /// If the overlay fails.
    pub async fn sync(&self) -> Result<(), VfsError> {
        self.settle_lagging().await?;
        self.overlay.sync().await?;
        Ok(())
    }

    /// Makes every change recorded so far durable to `level`: the records that lag behind
    /// their files (the copies of files of the base, synced first at either level, so that
    /// a record never names a copy a power cut may take; the times that writes changed),
    /// then the overlay's state, through its log if it keeps one, where a
    /// [`sync`](Self::sync) makes the whole store durable. For the replies of a mount that
    /// must outlive the daemon, and a program's sync.
    ///
    /// # Errors
    ///
    /// If the disk or the overlay fails.
    pub async fn persist(&self, level: Durability) -> Result<(), VfsError> {
        self.settle_lagging().await?;
        self.overlay.persist(level).await?;
        Ok(())
    }

    /// Hands the overlay the records of the files that lag behind them: syncs the copies of
    /// files of the base first, whose records may name them once their bytes are durable.
    async fn settle_lagging(&self) -> Result<(), VfsError> {
        let (lagging, copies) = {
            let mut state = self.lock();
            let lagging = std::mem::take(&mut state.lagging);
            let copies: Vec<(u64, Arc<FileOf<E>>)> = lagging
                .iter()
                .filter_map(|ino| match &state.nodes.get(ino)?.body {
                    Body::File(file) if file.copied.is_some() => match &file.content {
                        Content::Overlay { file, .. } => Some((*ino, Arc::clone(file))),
                        Content::Base { .. } => None,
                    },
                    _ => None,
                })
                .collect();
            (lagging, copies)
        };
        if !copies.is_empty() {
            let files: Vec<Arc<FileOf<E>>> =
                copies.iter().map(|(_, file)| Arc::clone(file)).collect();
            let synced = self
                .env
                .blocking(move || {
                    files
                        .iter()
                        .try_for_each(|file| urd_env::File::sync_data(file.as_ref()))
                })
                .await;
            if let Err(error) = synced {
                self.lock().lagging.extend(lagging);
                return Err(error.into());
            }
        }
        let mut state = self.lock();
        for (ino, file) in &copies {
            state.settle_copy(*ino, file);
        }
        for ino in lagging {
            let dirty = state.nodes.get(&ino).is_some_and(|node| {
                node.changed && matches!(&node.body, Body::File(file) if file.dirty)
            });
            if dirty {
                let _ = state.record(ino);
            }
        }
        self.finish(&mut state).map_err(|errno| {
            VfsError::Io(std::io::Error::other(format!(
                "the overlay failed: {errno}"
            )))
        })
    }

    /// The token of now: what [`since`](Self::since) takes to give the changes after it.
    pub fn token(&self) -> JournalToken {
        self.lock().journal.token()
    }

    /// The entries of the journal after `token`.
    pub fn since(&self, token: JournalToken) -> Since {
        self.lock().journal.since(token)
    }

    /// The files that differ from the base. A status is kept until the journal moves:
    /// asked again with nothing changed, it is answered at once; asked while one is made,
    /// it waits for that one.
    ///
    /// # Errors
    ///
    /// If the source fails to give a tree, or the overlay to give a file.
    pub async fn status(&self) -> Result<Arc<Status>, VfsError> {
        let mut cached = self.status.lock().await;
        let last = self.lock().journal.last();
        if let Some((seq, status)) = cached.as_ref()
            && *seq == last
        {
            return Ok(Arc::clone(status));
        }
        let status = Arc::new(self.compute_status().await?);
        *cached = Some((status.token.seq, Arc::clone(&status)));
        Ok(status)
    }

    /// The changes of the files the journal names after `token`, and of the files below
    /// them; the whole status if the journal can't tell what changed since.
    ///
    /// # Errors
    ///
    /// As [`status`](Self::status).
    pub async fn status_since(&self, token: JournalToken) -> Result<StatusSince, VfsError> {
        let status = self.status().await?;
        let since = self.since(token);
        let changes = if since.complete {
            // What the status saw: the entries after it are for the next call.
            let touched: Vec<&RepoPath> = since
                .entries
                .iter()
                .filter(|entry| entry.seq <= status.token.seq)
                .flat_map(crate::journal::JournalEntry::paths)
                .collect();
            status
                .changes
                .iter()
                .filter(|change| {
                    touched
                        .iter()
                        .any(|path| **path == change.path || path.is_ancestor_of(&change.path))
                })
                .cloned()
                .collect()
        } else {
            status.changes.clone()
        };
        Ok(StatusSince {
            changes,
            complete: since.complete,
            token: status.token,
        })
    }

    /// Takes word that the file or directory at `path` may have changed without the core
    /// seeing it: as a backend that let the kernel write a changed file directly must give.
    /// The journal records it, a status looks at the file again, and the kernel's entry and
    /// inode are named to invalidate.
    ///
    /// # Errors
    ///
    /// If the source fails to give a tree on the way, or the overlay fails.
    pub async fn notify_changed(&self, path: &RepoPath) -> Result<(), VfsError> {
        let ci = self.options.case_insensitive;
        let now = self.env.now();
        self.run(|state| {
            let mut dir = crate::request::ROOT;
            let names: Vec<&str> = path.components().collect();
            let mut found = Some(dir);
            for (depth, name) in names.iter().enumerate() {
                match state.find(dir, name, ci) {
                    Ok(Some((ino, _))) => {
                        if depth + 1 < names.len() {
                            dir = ino;
                        }
                        found = Some(ino);
                    }
                    Ok(None) | Err(Stop::Fail(_)) => {
                        found = None;
                        break;
                    }
                    Err(stop) => return Err(stop),
                }
            }
            if let Ok(name) = Name::new(path.name()) {
                state
                    .invalidations
                    .push(Invalidation::Entry { parent: dir, name });
            }
            if let Some(ino) = found {
                state.invalidations.push(Invalidation::Inode { ino });
                let node = state.node_mut(ino)?;
                if let Body::File(file) = &mut node.body {
                    if let Content::Overlay {
                        file: handle, size, ..
                    } = &mut file.content
                    {
                        *size = urd_env::File::len(handle.as_ref())
                            .map_err(|error| Errno::of_io(&error))?;
                    }
                    file.hash = match &file.content {
                        Content::Base { id, .. } => Some(*id),
                        Content::Overlay { .. } => None,
                    };
                    file.generation += 1;
                    file.dirty = true;
                    node.mtime = now;
                    node.ctime = now;
                    state.lagging.insert(ino);
                }
            }
            state.log(JournalKind::Notified, Some(path.clone()));
            Ok(())
        })
        .await
        .map_err(|errno| VfsError::Io(std::io::Error::other(errno.to_string())))
    }

    /// Takes what the kernel may hold that changes made stale since the last call.
    pub fn take_invalidations(&self) -> Vec<Invalidation> {
        std::mem::take(&mut self.lock().invalidations)
    }

    /// Whether the inode `ino` changed: the overlay holds a record of it (a file copied
    /// or moved, an entry made, a directory above a change), as it holds one of the top
    /// directory from the start. An inode the core doesn't hold in memory holds no change.
    /// For a backend that lets the kernel keep the base's entries longer than the changed
    /// ones.
    pub fn is_changed(&self, ino: u64) -> bool {
        self.lock().nodes.get(&ino).is_some_and(|node| node.changed)
    }

    /// The number of inodes in memory.
    pub fn loaded_inodes(&self) -> usize {
        self.lock().nodes.len()
    }
}
