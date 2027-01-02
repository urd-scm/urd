//! The stores of objects of the bubbles of a repository, and their trash.
//!
//! Each namespace of a bubble is a [`SegStore`] of its own, in the bubble's folder
//! `bubbles/<id>/`: its public part in `objects/`, the namespace of a region in it in
//! `regions/<region>/`. Each store is made by the first put in it, or when its workspace is
//! made ([`urd_store::ObjectBackend::make_bubble`]), opened at the first call that needs
//! it, or ahead with others ([`urd_store::ObjectBackend::open_bubbles`]), and closed with
//! the rest. Their indexes live in the metadata store under the same names:
//! `bubbles/<id>/objects/` and `bubbles/<id>/regions/<region>/`.
//!
//! At most [`Options::open_bubbles`] stores stay open: past that, opening one closes those
//! no call took for the longest time, each synced first, as a drop closes a bubble's. A
//! store a call holds is never closed under it: a call takes a store as a share of it
//! ([`Arc`]), and only a store nobody shares is closed. So a server with thousands of
//! workspaces keeps open the files of those in use, not of all.
//!
//! Stores open side by side: an opening takes the right to open shared, and the guard of
//! its own store alone, so that a call that opens one store waits for none other, only for
//! another opening of the same store, which it then finds open. A store closed to stay
//! within the bound holds its guard until it is closed, so none opens it again meanwhile.
//! A drop, a restore, a removal and the close take the right alone ([`Moving`]): no store
//! opens while a bubble moves.
//!
//! A bubble dropped goes to the trash whole: its folder is renamed `trash/<id>/`, and the
//! key `bubbletrash/<id>` of the metadata store says it is there. The key is the truth. It
//! is written, and made durable, before the folder moves, and taken away only once the
//! folder is back or removed; while it is there, no store of the bubble opens, so no call
//! reads the bubble or puts in it, and no put makes a new folder for it beside the one in
//! the trash. Its value says how far the bubble went: [`DROPPED`], or [`REMOVING`] once a
//! removal began.
//!
//! A restore renames the folder back, then takes the key away; it refuses a bubble being
//! removed, part of which may be gone. A removal sets the key to [`REMOVING`], durably, then
//! removes the folder, wherever a crash left it, then the keys of its indexes, its records,
//! and the key last. Each step can be done again after a crash, and finishes.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::io;
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, PoisonError, RwLock};

use tokio::sync::{Mutex, OwnedMutexGuard, OwnedRwLockReadGuard, RwLockWriteGuard};
use urd_env::{EntryKind, Env, Fs};
use urd_meta::{KeyRange, MetaBackend, Txn, Write};
use urd_segstore::SegStore;
use urd_store::{BubbleId, Namespace, RegionId, StoreError, bubble_records_prefix};

use crate::meta::Meta;
use crate::regions::{is_dir, remove_tree};
use crate::{
    BUBBLE_INDEX_PREFIX, BUBBLE_TRASH_PREFIX, BUBBLES_DIR, CallError, DELETES, Options,
    RECORD_PREFIX, TRASH_DIR, meta_failed,
};

/// A namespace of a bubble: the bubble, and the region of a region's namespace in it.
pub(crate) type Space = (BubbleId, Option<RegionId>);

/// The stores of objects of the bubbles of a repository, opened as calls come, and the
/// trash.
pub(crate) struct Bubbles<E: Env> {
    env: E,
    /// The directory of the repository.
    dir: PathBuf,
    options: Options,
    /// The metadata store, which holds the index of each store, and the keys of the trash.
    meta: Meta<E>,
    /// Whether the repository was opened for writing: a store of a bubble is opened for
    /// writing then, for reading only else.
    writing: bool,
    /// The stores opened, by namespace.
    open: RwLock<BTreeMap<Space, Open<E>>>,
    /// The clock of the uses of the stores open: a tick each time a call takes one.
    uses: AtomicU64,
    /// The namespaces put in since the last sync: the next syncs their stores alone, as a
    /// repository may hold thousands of bubbles, each written now and then.
    written: std::sync::Mutex<BTreeSet<Space>>,
    /// Held shared while stores open ([`Opening`]), and alone while bubbles go to the
    /// trash, come back or are removed ([`Moving`]), and by the close. It holds whether the
    /// repository is closed.
    moving: Arc<tokio::sync::RwLock<bool>>,
    /// The guard of each store that opens or closes now, held alone meanwhile: two calls
    /// that open one store open it once.
    guards: std::sync::Mutex<BTreeMap<Space, Arc<Mutex<()>>>>,
}

/// A store of a bubble open: shared with the calls that took it, and when one last did.
struct Open<E: Env> {
    store: Arc<SegStore<E>>,
    /// The tick of [`Bubbles::uses`] when a call last took it.
    used: AtomicU64,
}

/// The right to move bubbles: no store of a bubble opens while it is held, and no other
/// bubble moves.
pub(crate) struct Moving<'a>(
    #[expect(dead_code, reason = "held for its lock")] RwLockWriteGuard<'a, bool>,
);

/// The right to open stores of bubbles, shared with other openings: no bubble moves while
/// it is held. Owned, so that a task of its own may hold it.
struct Opens(#[expect(dead_code, reason = "held for its lock")] OwnedRwLockReadGuard<bool>);

/// A store of a bubble taken out of those open, to be closed with its guard held.
type Closing<E> = (BubbleId, Arc<SegStore<E>>, Guard);

/// The guard of the store of a namespace, held alone.
pub(crate) struct Guard {
    space: Space,
    held: OwnedMutexGuard<()>,
}

impl<E: Env> Bubbles<E> {
    /// None opened yet, for the repository in `dir`, whose metadata store is `meta`.
    pub(crate) fn new(env: E, dir: &Path, options: &Options, meta: Meta<E>, writing: bool) -> Self {
        Self {
            env,
            dir: dir.to_path_buf(),
            options: options.clone(),
            meta,
            writing,
            open: RwLock::default(),
            uses: AtomicU64::new(0),
            written: std::sync::Mutex::default(),
            moving: Arc::default(),
            guards: std::sync::Mutex::default(),
        }
    }

    /// The right to move bubbles, once the stores of bubbles opening have opened.
    ///
    /// # Errors
    ///
    /// A failure if the repository is closed.
    pub(crate) async fn moving(&self) -> Result<Moving<'_>, StoreError> {
        let closed = self.moving.write().await;
        if *closed {
            return Err(StoreError::failed(CallError::Closed));
        }
        Ok(Moving(closed))
    }

    /// The right to open stores, shared, once no bubble moves.
    ///
    /// # Errors
    ///
    /// A failure if the repository is closed.
    async fn opens(&self) -> Result<Opens, StoreError> {
        let closed = Arc::clone(&self.moving).read_owned().await;
        if *closed {
            return Err(StoreError::failed(CallError::Closed));
        }
        Ok(Opens(closed))
    }

    /// The guard of the store of `space`, once no other call holds it.
    async fn guard(&self, space: &Space) -> Guard {
        let shared = self.shared_guard(space);
        let held = shared.lock_owned().await;
        Guard {
            space: space.clone(),
            held,
        }
    }

    /// The guard of the store of `space` if no other call holds it.
    fn try_guard(&self, space: &Space) -> Option<Guard> {
        let held = self.shared_guard(space).try_lock_owned().ok()?;
        Some(Guard {
            space: space.clone(),
            held,
        })
    }

    /// The lock of the guard of `space`, made if none is.
    fn shared_guard(&self, space: &Space) -> Arc<Mutex<()>> {
        let mut guards = self.guards.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(guards.entry(space.clone()).or_default())
    }

    /// Lets `guard` go, and forgets its lock if no other call waits for it.
    fn release(&self, guard: Guard) {
        let Guard { space, held } = guard;
        let lock = Arc::clone(OwnedMutexGuard::mutex(&held));
        drop(held);
        let mut guards = self.guards.lock().unwrap_or_else(PoisonError::into_inner);
        // The map's share, and this one: nobody else waits.
        if Arc::strong_count(&lock) == 2 {
            guards.remove(&space);
        }
    }

    /// The folder of `bubble`, out of the trash.
    fn folder(&self, bubble: &BubbleId) -> PathBuf {
        self.dir.join(BUBBLES_DIR).join(bubble.to_string())
    }

    /// The folder of `bubble` in the trash.
    fn trashed(&self, bubble: &BubbleId) -> PathBuf {
        self.dir.join(TRASH_DIR).join(bubble.to_string())
    }

    /// The directory of the store of `space`.
    fn dir_of(&self, (bubble, region): &Space) -> PathBuf {
        let folder = self.folder(bubble);
        match region {
            None => folder.join(OBJECTS_IN_BUBBLE),
            Some(region) => folder.join(REGIONS_IN_BUBBLE).join(region.as_str()),
        }
    }

    /// The store of `space`, opened if it was not. `None` if it was never made, unless
    /// `make` asks to make it: a store of a bubble is made by its first put, never by a
    /// read.
    ///
    /// # Errors
    ///
    /// [`StoreError::InTrash`] if the bubble is in the trash; a failure if the disk or the
    /// metadata store fails, or the repository is closed.
    pub(crate) async fn store(
        &self,
        space: &Space,
        make: bool,
    ) -> Result<Option<Arc<SegStore<E>>>, StoreError> {
        if let Some(store) = self.opened(space) {
            return Ok(Some(store));
        }
        let opens = self.opens().await?;
        let guard = self.guard(space).await;
        // Boxed: an opening is rare, and its future large, held by every call's.
        let found = Box::pin(self.open_guarded(space, make, |_| async { Ok(()) })).await;
        self.release(guard);
        drop(opens);
        found
    }

    /// [`Bubbles::store`], for a caller that holds the right to open and the guard of
    /// `space`: `ready` runs on a store just opened before any other call takes it.
    async fn open_guarded<F, Fut>(
        &self,
        space: &Space,
        make: bool,
        ready: F,
    ) -> Result<Option<Arc<SegStore<E>>>, StoreError>
    where
        F: FnOnce(Arc<SegStore<E>>) -> Fut,
        Fut: Future<Output = Result<(), StoreError>>,
    {
        // Another call may have opened it meanwhile.
        if let Some(store) = self.opened(space) {
            return Ok(Some(store));
        }
        let bubble = space.0;
        if self.marked(&[bubble]).await?.contains_key(&bubble) {
            return Err(StoreError::InTrash { bubble });
        }
        let Some(store) = self.opening(space, make).open().await? else {
            return Ok(None);
        };
        let store = Arc::new(store);
        let readied = ready(Arc::clone(&store)).await;
        let unused = self.keep_open(vec![(space.clone(), Arc::clone(&store))]);
        // Each closed with its guard held: no call opens it again meanwhile.
        self.close_synced(unused).await?;
        readied?;
        Ok(Some(store))
    }

    /// Makes the store of `space`, in a task of its own, and `ready` it before any other
    /// call takes it: the right to open and the guard are taken before this returns, so a
    /// call that needs the store after waits for it, and finds it open. `false` if the
    /// store is open already, or another call opens it now.
    ///
    /// # Errors
    ///
    /// A failure if the repository is closed.
    pub(crate) async fn make_aside<F, Fut>(
        self: &Arc<Self>,
        space: Space,
        ready: F,
    ) -> Result<bool, StoreError>
    where
        F: FnOnce(Arc<SegStore<E>>) -> Fut + Send + 'static,
        Fut: Future<Output = Result<(), StoreError>> + Send,
    {
        if self.opened(&space).is_some() {
            return Ok(false);
        }
        let opens = self.opens().await?;
        let Some(guard) = self.try_guard(&space) else {
            return Ok(false);
        };
        let bubbles = Arc::clone(self);
        tokio::spawn(async move {
            // A failure leaves the making to the first call that needs the store.
            let _ = bubbles.open_guarded(&space, true, ready).await;
            bubbles.release(guard);
            drop(opens);
        });
        Ok(true)
    }

    /// Opens the stores of those of `spaces` that are not open, out of the trash, and were
    /// made, [`AT_ONCE`] at a time, at most [`Options::open_bubbles`] of them: the reads of
    /// a round of lands in the bubbles of its members would open them one after the other.
    /// The first failure, once each was tried; a store that did not open is opened by the
    /// call that needs it, which fails if it fails again.
    ///
    /// # Errors
    ///
    /// A failure if the disk or the metadata store fails, or the repository is closed.
    pub(crate) async fn open_all(&self, spaces: BTreeSet<Space>) -> Result<(), StoreError> {
        let closed = |spaces: BTreeSet<Space>| -> BTreeSet<Space> {
            let open = self.open.read().unwrap_or_else(PoisonError::into_inner);
            spaces
                .into_iter()
                .filter(|space| !open.contains_key(space))
                .collect()
        };
        if closed(spaces.clone()).is_empty() {
            return Ok(());
        }
        let right = self.opens().await?;
        // Those another call opens now, it opens: each guard is held until it is done.
        let guards: Vec<Guard> = spaces
            .iter()
            .filter_map(|space| self.try_guard(space))
            .collect();
        // Others may have opened some meanwhile.
        let spaces = closed(guards.iter().map(|guard| guard.space.clone()).collect());
        let bubbles: Vec<BubbleId> = spaces.iter().map(|(bubble, _)| *bubble).collect();
        let marked = self.marked(&bubbles).await;
        let marked = match marked {
            Ok(marked) => marked,
            Err(error) => {
                for guard in guards {
                    self.release(guard);
                }
                return Err(error);
            }
        };
        let opened = Arc::new(std::sync::Mutex::new(Vec::with_capacity(spaces.len())));
        let opens = spaces
            .into_iter()
            .filter(|(bubble, _)| !marked.contains_key(bubble))
            .take(self.options.open_bubbles())
            .map(|space| {
                let (open, opened) = (self.opening(&space, false), Arc::clone(&opened));
                async move {
                    if let Some(store) = open.open().await? {
                        let mut opened = opened.lock().unwrap_or_else(PoisonError::into_inner);
                        opened.push((space, Arc::new(store)));
                    }
                    Ok(())
                }
            })
            .collect();
        let first = at_once(opens).await;
        let opened = std::mem::take(&mut *opened.lock().unwrap_or_else(PoisonError::into_inner));
        let unused = self.keep_open(opened);
        for guard in guards {
            self.release(guard);
        }
        let closed = self.close_synced(unused).await;
        drop(right);
        first.and(closed)
    }

    /// How to open the store of `space`, made if `make` asks.
    fn opening(&self, space: &Space, make: bool) -> Opening<E> {
        Opening {
            env: self.env.clone(),
            top: self.dir.clone(),
            dir: self.dir_of(space),
            bubble: space.0,
            options: self.options.objects_of(&self.meta, &index_prefix(space)),
            writing: self.writing,
            defers: self.options.defers(),
            make,
        }
    }

    /// Notes `opened`, stores just opened, among those open; takes out, past
    /// [`Options::open_bubbles`], those no call took for the longest time, each with its
    /// guard, for the caller to close ([`Bubbles::close_synced`]), never one of `opened`.
    fn keep_open(&self, opened: Vec<(Space, Arc<SegStore<E>>)>) -> Vec<Closing<E>> {
        let mut open = self.open.write().unwrap_or_else(PoisonError::into_inner);
        let kept: BTreeSet<Space> = opened.iter().map(|(space, _)| space.clone()).collect();
        for (space, store) in opened {
            let used = AtomicU64::new(self.uses.fetch_add(1, Ordering::Relaxed));
            open.insert(space, Open { store, used });
        }
        self.unused_beyond(&mut open, &kept)
    }

    /// How many stores are open.
    pub(crate) fn open_count(&self) -> usize {
        self.open
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    /// The store of `space`, if it is open, taken by a call: its use is noted.
    fn opened(&self, space: &Space) -> Option<Arc<SegStore<E>>> {
        let open = self.open.read().unwrap_or_else(PoisonError::into_inner);
        let entry = open.get(space)?;
        entry
            .used
            .store(self.uses.fetch_add(1, Ordering::Relaxed), Ordering::Relaxed);
        Some(Arc::clone(&entry.store))
    }

    /// Takes out of `open`, past [`Options::open_bubbles`] stores, those no call shares,
    /// those taken longest ago first, never the stores of `kept`, just opened, nor one whose
    /// guard another call holds: each with its guard.
    fn unused_beyond(
        &self,
        open: &mut BTreeMap<Space, Open<E>>,
        kept: &BTreeSet<Space>,
    ) -> Vec<Closing<E>> {
        let past = open.len().saturating_sub(self.options.open_bubbles());
        if past == 0 {
            return Vec::new();
        }
        // Nobody else holds a share: `open` is held alone, so nobody takes one meanwhile.
        let mut unused: Vec<(u64, Space)> = open
            .iter()
            .filter(|(space, entry)| !kept.contains(*space) && Arc::strong_count(&entry.store) == 1)
            .map(|(space, entry)| (entry.used.load(Ordering::Relaxed), space.clone()))
            .collect();
        unused.sort_unstable();
        unused
            .into_iter()
            .filter_map(|(_, space)| {
                let guard = self.try_guard(&space)?;
                Some((space.0, open.remove(&space)?.store, guard))
            })
            .take(past)
            .collect()
    }

    /// Those of `bubbles` the metadata store says are in the trash, in the order of their
    /// ids, each with the value of its key ([`DROPPED`] or [`REMOVING`]): one read for all.
    pub(crate) async fn marked(
        &self,
        bubbles: &[BubbleId],
    ) -> Result<BTreeMap<BubbleId, Vec<u8>>, StoreError> {
        let keys = bubbles.iter().map(trash_key).collect();
        let found = self.meta.get_many(keys).await.map_err(meta_failed)?.value;
        Ok(bubbles
            .iter()
            .zip(found)
            .filter_map(|(bubble, entry)| Some((*bubble, entry?.value)))
            .collect())
    }

    /// Notes a put in `ns`, once made and before it is answered, if `ns` is a bubble's:
    /// the next sync syncs its store.
    pub(crate) fn put_in(&self, ns: &Namespace) {
        let space = match ns {
            Namespace::Bubble(bubble) => (*bubble, None),
            Namespace::BubbleRegion(bubble, region) => (*bubble, Some(region.clone())),
            Namespace::Public | Namespace::Region(_) => return,
        };
        self.written
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(space);
    }

    /// Syncs what each store put in since the last sync wrote, and has its index take their
    /// entries, [`AT_ONCE`] stores at a time: the first failure, once each was asked. A put
    /// answered before the sync began was noted before its answer ([`Bubbles::put_in`]), so
    /// its store is synced; one noted after was answered after, and waits for the next. A
    /// store closed since synced as it closed. After a failure, the stores are noted again,
    /// for the next sync to try.
    pub(crate) async fn sync(&self) -> Result<(), StoreError> {
        self.sync_written(false).await
    }

    /// As [`Bubbles::sync`], without waiting for the indexes to take the entries
    /// ([`SegStore::sync_segments`]): what a group's log runs before each durable write of
    /// its entries, whose indexes' transactions go through that very log, and what a
    /// barrier over a group syncs. A store closed meanwhile, by the repository's close, has
    /// nothing more to sync: its close synced what it wrote.
    pub(crate) async fn sync_segments(&self) -> Result<(), StoreError> {
        self.sync_written(true).await
    }

    /// Syncs the stores put in since the last sync, their segments alone if `segments`:
    /// see [`Bubbles::sync`].
    async fn sync_written(&self, segments: bool) -> Result<(), StoreError> {
        let written =
            std::mem::take(&mut *self.written.lock().unwrap_or_else(PoisonError::into_inner));
        let syncs = written
            .iter()
            .filter_map(|space| {
                let (bubble, store) = (space.0, self.opened(space)?);
                Some(async move {
                    let synced = if segments {
                        match store.sync_segments().await {
                            Err(urd_segstore::StoreError::Closed) => Ok(()),
                            synced => synced,
                        }
                    } else {
                        store.sync().await
                    };
                    synced.map_err(|error| bubble_failed(&bubble, error))
                })
            })
            .collect();
        let first = at_once(syncs).await;
        if first.is_err() {
            self.written
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .extend(written);
        }
        first
    }

    /// The first step of a drop: writes the key of the trash of each of `bubbles` that is
    /// not in the trash yet, as [`DROPPED`], in transactions of at most [`WRITES_AT_ONCE`]
    /// keys.
    /// From then on, none of their stores opens. The caller makes the keys durable before
    /// the second step, [`move_to_trash`](Self::move_to_trash).
    pub(crate) async fn mark(
        &self,
        _: &Moving<'_>,
        bubbles: &[BubbleId],
    ) -> Result<(), StoreError> {
        let marked = self.marked(bubbles).await?;
        let puts: Vec<Write> = bubbles
            .iter()
            .filter(|bubble| !marked.contains_key(bubble))
            .map(|bubble| Write::Put(trash_key(bubble), DROPPED.to_vec()))
            .collect();
        self.commit(puts).await
    }

    /// The first step of a removal: sets the key of the trash of each of `bubbles`, which
    /// the caller found in the trash, to [`REMOVING`]. From then on, none of them is
    /// restored. The caller makes the keys durable before
    /// [`remove`](Self::remove) removes anything.
    pub(crate) async fn mark_removing(
        &self,
        _: &Moving<'_>,
        bubbles: &[BubbleId],
    ) -> Result<(), StoreError> {
        let puts = bubbles
            .iter()
            .map(|bubble| Write::Put(trash_key(bubble), REMOVING.to_vec()));
        self.commit(puts.collect()).await
    }

    /// The second step of a drop: closes the stores open of each of `bubbles` that the
    /// metadata store says is in the trash, each synced first, and moves its folder to
    /// `trash/`, durably. A bubble restored since the first step stays where it is.
    ///
    /// # Errors
    ///
    /// A failure if a store or the disk fails, or if a bubble has a folder in the trash
    /// already beside its own, which it never overwrites.
    pub(crate) async fn move_to_trash(
        &self,
        _: &Moving<'_>,
        bubbles: &[BubbleId],
    ) -> Result<(), StoreError> {
        let marked: Vec<BubbleId> = self.marked(bubbles).await?.into_keys().collect();
        self.close_stores_of(&marked).await?;
        let renames: Vec<(BubbleId, PathBuf, PathBuf)> = marked
            .iter()
            .map(|bubble| (*bubble, self.folder(bubble), self.trashed(bubble)))
            .collect();
        let Some(&(first, _, _)) = renames.first() else {
            return Ok(());
        };
        let (fs, top) = (self.env.fs().clone(), self.dir.clone());
        let done = self
            .env
            .blocking(move || -> Result<(), (BubbleId, io::Error)> {
                make_dir(&fs, &top, TRASH_DIR).map_err(|error| (first, error))?;
                let mut any = false;
                for (bubble, from, to) in &renames {
                    any |= rename_whole(&fs, from, to).map_err(|error| (*bubble, error))?;
                }
                if any {
                    for parent in [BUBBLES_DIR, TRASH_DIR] {
                        fs.sync_dir(&top.join(parent))
                            .map_err(|error| (first, error))?;
                    }
                }
                Ok(())
            });
        done.await
            .map_err(|(bubble, error)| bubble_io_failed(&bubble, error))
    }

    /// Takes the stores open of `bubbles` out of those open, and closes each, synced first
    /// ([`Bubbles::close_synced`]).
    async fn close_stores_of(&self, bubbles: &[BubbleId]) -> Result<(), StoreError> {
        let closing: Vec<Closing<E>> = {
            let mut open = self.open.write().unwrap_or_else(PoisonError::into_inner);
            let spaces: Vec<Space> = open
                .keys()
                .filter(|(bubble, _)| bubbles.contains(bubble))
                .cloned()
                .collect();
            // No store opens while bubbles move: every guard is free.
            spaces
                .into_iter()
                .filter_map(|space| {
                    let guard = self.try_guard(&space)?;
                    Some((space.0, open.remove(&space)?.store, guard))
                })
                .collect()
        };
        self.close_synced(closing).await
    }

    /// Closes each of `closing`, stores taken out of those open, synced first: what a put
    /// answered before is durable then, as a barrier would have made it. They close
    /// [`AT_ONCE`] at a time. The first failure, once each was closed: the metadata store is
    /// abandoned then, as after a failed barrier, since the entries a store wrote to its
    /// index as it closed may name what is not durable.
    async fn close_synced(&self, closing: Vec<Closing<E>>) -> Result<(), StoreError> {
        let mut guards = Vec::with_capacity(closing.len());
        let closes = closing
            .into_iter()
            .map(|(bubble, store, guard)| {
                guards.push(guard);
                async move {
                    let synced = store.sync().await;
                    store.close().await;
                    synced.map_err(|error| bubble_failed(&bubble, error))
                }
            })
            .collect();
        let first = at_once(closes).await;
        for guard in guards {
            self.release(guard);
        }
        if first.is_err() {
            self.meta.abandon();
        }
        first
    }

    /// Brings `bubble` back from the trash: renames its folder back, durably, then takes
    /// the key of the trash away. `false` if the key says it is not in the trash.
    ///
    /// # Errors
    ///
    /// [`StoreError::BeingRemoved`] if its removal began: part of it may be gone.
    pub(crate) async fn restore(
        &self,
        _: &Moving<'_>,
        bubble: &BubbleId,
    ) -> Result<bool, StoreError> {
        match self.marked(&[*bubble]).await?.get(bubble) {
            None => return Ok(false),
            Some(value) if value == REMOVING => {
                return Err(StoreError::BeingRemoved { bubble: *bubble });
            }
            Some(_) => {}
        }
        let (fs, top) = (self.env.fs().clone(), self.dir.clone());
        let (from, to) = (self.trashed(bubble), self.folder(bubble));
        let moved = self.env.blocking(move || -> io::Result<()> {
            make_dir(&fs, &top, BUBBLES_DIR)?;
            if rename_whole(&fs, &from, &to)? {
                fs.sync_dir(&top.join(TRASH_DIR))?;
                fs.sync_dir(&top.join(BUBBLES_DIR))?;
            }
            Ok(())
        });
        moved
            .await
            .map_err(|error| bubble_io_failed(bubble, error))?;
        self.commit(vec![Write::Delete(trash_key(bubble))]).await?;
        Ok(true)
    }

    /// Removes each of `bubbles`, whose key the caller set to [`REMOVING`] and made durable:
    /// its folder, in the trash, or still out of it if a crash stopped its drop; then the
    /// keys of its indexes, its records, and last the key of the trash.
    pub(crate) async fn remove(
        &self,
        _: &Moving<'_>,
        bubbles: &[BubbleId],
    ) -> Result<(), StoreError> {
        let folders: Vec<(BubbleId, PathBuf, PathBuf)> = bubbles
            .iter()
            .map(|bubble| (*bubble, self.trashed(bubble), self.folder(bubble)))
            .collect();
        let Some(&(first, _, _)) = folders.first() else {
            return Ok(());
        };
        let (fs, top) = (self.env.fs().clone(), self.dir.clone());
        let removed = self
            .env
            .blocking(move || -> Result<(), (BubbleId, io::Error)> {
                for (bubble, trashed, folder) in &folders {
                    remove_tree(&fs, trashed).map_err(|error| (*bubble, error))?;
                    remove_tree(&fs, folder).map_err(|error| (*bubble, error))?;
                }
                for parent in [TRASH_DIR, BUBBLES_DIR] {
                    match fs.sync_dir(&top.join(parent)) {
                        Err(error) if error.kind() != io::ErrorKind::NotFound => {
                            return Err((first, error));
                        }
                        _ => {}
                    }
                }
                Ok(())
            });
        removed
            .await
            .map_err(|(bubble, error)| bubble_io_failed(&bubble, error))?;
        // The keys of every bubble's indexes and records, deleted together, before any key
        // of the trash: a crash in between leaves each key there, and the removal again
        // finds what is left.
        let mut deletes = Vec::new();
        for bubble in bubbles {
            deletes.extend(self.keys_under(&bubble_prefix(bubble)).await?);
            let records = [RECORD_PREFIX, &bubble_records_prefix(bubble)].concat();
            deletes.extend(self.keys_under(&records).await?);
        }
        self.commit(deletes.into_iter().map(Write::Delete).collect())
            .await?;
        let keys = bubbles
            .iter()
            .map(|bubble| Write::Delete(trash_key(bubble)));
        self.commit(keys.collect()).await
    }

    /// Every key of the metadata store that starts with `prefix`, read [`DELETES`] at a
    /// time.
    async fn keys_under(&self, prefix: &[u8]) -> Result<Vec<Vec<u8>>, StoreError> {
        let mut keys: Vec<Vec<u8>> = Vec::new();
        let range = KeyRange::prefix(prefix);
        loop {
            let from = match keys.last() {
                Some(last) => range.after(last),
                None => range.clone(),
            };
            let found = self.meta.scan(from, DELETES).await;
            let found = found.map_err(meta_failed)?.value;
            let full = found.len() == DELETES;
            keys.extend(found.into_iter().map(|(key, _)| key));
            if !full {
                return Ok(keys);
            }
        }
    }

    /// Commits `writes`, in transactions of at most [`WRITES_AT_ONCE`] of them, the task
    /// yielding between two: a read waits behind no long commit of a drop or a removal of
    /// thousands of keys.
    async fn commit(&self, writes: Vec<Write>) -> Result<(), StoreError> {
        for part in writes.chunks(WRITES_AT_ONCE) {
            let txn = Txn::new(Vec::new(), part.to_vec());
            self.meta.txn(txn).await.map_err(meta_failed)?;
            tokio::task::yield_now().await;
        }
        Ok(())
    }

    /// The namespaces of bubbles whose stores are on the disk, out of the trash: for each
    /// folder of `bubbles/` named by a bubble's id, that the metadata store does not say is
    /// in the trash, its public part if its store is there, and each region's namespace in
    /// it. In their order.
    pub(crate) async fn live(&self) -> Result<Vec<Namespace>, StoreError> {
        let (fs, top) = (self.env.fs().clone(), self.dir.join(BUBBLES_DIR));
        let found = self
            .env
            .blocking(move || live_folders(&fs, &top))
            .await
            .map_err(|error| {
                let why = format!("the folder of the bubbles could not be read: {error}");
                StoreError::failed(io::Error::new(error.kind(), why))
            })?;
        let bubbles: Vec<BubbleId> = found.keys().copied().collect();
        let trash = self.marked(&bubbles).await?;
        let mut live = Vec::new();
        for (bubble, (public, regions)) in found {
            if trash.contains_key(&bubble) {
                continue;
            }
            if public {
                live.push(Namespace::Bubble(bubble));
            }
            live.extend(
                regions
                    .into_iter()
                    .map(|region| Namespace::BubbleRegion(bubble, region)),
            );
        }
        live.sort();
        Ok(live)
    }

    /// The bubbles the metadata store says are in the trash, in the order of their ids.
    pub(crate) async fn trash(&self) -> Result<Vec<BubbleId>, StoreError> {
        let mut found = Vec::new();
        let mut range = KeyRange::prefix(BUBBLE_TRASH_PREFIX);
        loop {
            let page = self.meta.scan(range.clone(), DELETES).await;
            let page = page.map_err(meta_failed)?.value;
            found.extend(page.iter().filter_map(|(key, _)| {
                let id = key.strip_prefix(BUBBLE_TRASH_PREFIX)?;
                std::str::from_utf8(id).ok()?.parse::<BubbleId>().ok()
            }));
            match page.last() {
                Some((last, _)) if page.len() == DELETES => {
                    let next = [last.as_slice(), &[0]].concat();
                    range = KeyRange::new(Bound::Included(next), range.end);
                }
                _ => return Ok(found),
            }
        }
    }

    /// The bytes of the files of the folder of `bubble`, in the trash or not.
    pub(crate) async fn bytes(&self, bubble: &BubbleId) -> Result<u64, StoreError> {
        let fs = self.env.fs().clone();
        let (folder, trashed) = (self.folder(bubble), self.trashed(bubble));
        let walked = self.env.blocking(move || -> io::Result<u64> {
            Ok(size_of(&fs, &folder)?.saturating_add(size_of(&fs, &trashed)?))
        });
        walked
            .await
            .map_err(|error| bubble_io_failed(bubble, error))
    }

    /// Closes every store open, and opens none after: each writes the entries of its index
    /// as it closes, so they close before the metadata store.
    pub(crate) async fn close(&self) {
        let mut closed = self.moving.write().await;
        *closed = true;
        let all = std::mem::take(&mut *self.open.write().unwrap_or_else(PoisonError::into_inner));
        drop(closed);
        for open in all.into_values() {
            open.store.close().await;
        }
    }
}

/// The value of the key of the trash of a bubble dropped.
pub(crate) const DROPPED: &[u8] = b"dropped";

/// The value of the key of the trash of a bubble whose removal began: it is never restored.
pub(crate) const REMOVING: &[u8] = b"removing";

/// The most keys a transaction of a drop or a removal of bubbles writes: small enough that
/// a read that comes meanwhile waits for a short commit alone.
const WRITES_AT_ONCE: usize = 100;

/// How many stores of bubbles open, sync or close at once, each on a task of its own: enough
/// for the metadata store to take the entries of their indexes in few commits, and for the
/// disk to sync several files at once, few enough for other calls to get the disk.
const AT_ONCE: usize = 16;

/// Runs each of `work` on a task of its own, [`AT_ONCE`] at a time: the first failure, once
/// each was done. A task that panicked is a failure.
async fn at_once<F>(work: Vec<F>) -> Result<(), StoreError>
where
    F: Future<Output = Result<(), StoreError>> + Send + 'static,
{
    let mut first = Ok(());
    let mut note = |joined: Result<Result<(), StoreError>, tokio::task::JoinError>| {
        let done = joined.unwrap_or_else(|panic| Err(StoreError::failed(panic)));
        if done.is_err() && first.is_ok() {
            first = done;
        }
    };
    let mut tasks = tokio::task::JoinSet::new();
    for one in work {
        if tasks.len() == AT_ONCE
            && let Some(joined) = tasks.join_next().await
        {
            note(joined);
        }
        tasks.spawn(one);
    }
    while let Some(joined) = tasks.join_next().await {
        note(joined);
    }
    first
}

/// How the store of a namespace of a bubble opens: all it needs, owned, so that several
/// open at once, each on a task of its own.
struct Opening<E: Env> {
    env: E,
    /// The directory of the repository.
    top: PathBuf,
    /// The directory of the store.
    dir: PathBuf,
    bubble: BubbleId,
    options: urd_segstore::Options,
    /// Whether the store opens for writing, and defers then.
    writing: bool,
    defers: bool,
    /// Whether to make the store if it was never made.
    make: bool,
}

impl<E: Env> Opening<E> {
    /// Opens the store: `None` if it was never made, unless `make` asks to make it. Each
    /// folder above the store's is made durable in its parent before the store makes its
    /// own in it. The caller holds the right to open and the store's guard, and found the
    /// bubble out of the trash.
    async fn open(self) -> Result<Option<SegStore<E>>, StoreError> {
        let Self {
            env,
            top,
            dir,
            bubble,
            options,
            writing,
            defers,
            make,
        } = self;
        let failed = |error| bubble_io_failed(&bubble, error);
        let (fs, at) = (env.fs().clone(), dir.clone());
        let there = env.blocking(move || is_dir(&fs, &at)).await;
        if !there.map_err(failed)? && !make {
            return Ok(None);
        }
        let opened = if writing {
            let (fs, at) = (env.fs().clone(), dir.clone());
            let parents = env.blocking(move || make_parents(&fs, &top, &at));
            parents.await.map_err(failed)?;
            SegStore::open(env, &dir, options.with_defer(defers)).await
        } else {
            SegStore::open_reading(env, &dir, options).await
        };
        let (store, _recovery) = opened.map_err(|error| bubble_failed(&bubble, error))?;
        Ok(Some(store))
    }
}

/// The name of the folder, in a bubble's, of the store of its public part.
const OBJECTS_IN_BUBBLE: &str = "objects";

/// The name of the folder, in a bubble's, of the stores of the namespaces of regions in it.
const REGIONS_IN_BUBBLE: &str = "regions";

/// The key of the metadata store that says `bubble` is in the trash:
/// [`BUBBLE_TRASH_PREFIX`] and its id.
fn trash_key(bubble: &BubbleId) -> Vec<u8> {
    [BUBBLE_TRASH_PREFIX, bubble.to_string().as_bytes()].concat()
}

/// What every key of the indexes of the stores of `bubble` starts with:
/// [`BUBBLE_INDEX_PREFIX`], its id and `/`.
fn bubble_prefix(bubble: &BubbleId) -> Vec<u8> {
    [BUBBLE_INDEX_PREFIX, bubble.to_string().as_bytes(), b"/"].concat()
}

/// The prefix of the keys of the index of the store of `space` in the metadata store: that
/// of the bubble, then `objects/` for its public part, or `regions/`, the region's id and
/// `/` for a region's namespace in it, as the folders are named.
fn index_prefix((bubble, region): &Space) -> Vec<u8> {
    let start = bubble_prefix(bubble);
    match region {
        None => [&start[..], OBJECTS_IN_BUBBLE.as_bytes(), b"/"].concat(),
        Some(region) => [
            &start[..],
            REGIONS_IN_BUBBLE.as_bytes(),
            b"/",
            region.as_str().as_bytes(),
            b"/",
        ]
        .concat(),
    }
}

/// Makes the folder `name` in `top`, the repository's, unless it is there, and makes its
/// entry durable there, whoever made it.
fn make_dir<F: Fs>(fs: &F, top: &Path, name: &str) -> io::Result<()> {
    fs.create_dir_all(&top.join(name))?;
    fs.sync_dir(top)
}

/// Makes every folder between `top`, the repository's, and `dir`, a store's, unless it is
/// there, each made durable in its parent: not `dir` itself, which the store makes.
fn make_parents<F: Fs>(fs: &F, top: &Path, dir: &Path) -> io::Result<()> {
    let Ok(below) = dir.strip_prefix(top) else {
        return Ok(());
    };
    let mut components: Vec<_> = below.components().collect();
    components.pop();
    let mut parent = top.to_path_buf();
    for component in components {
        let child = parent.join(component);
        if !is_dir(fs, &child)? {
            fs.create_dir_all(&child)?;
            fs.sync_dir(&parent)?;
        }
        parent = child;
    }
    Ok(())
}

/// Renames the folder `from` to `to`, if `from` is there: `true` if it moved.
///
/// # Errors
///
/// An error if both are there: a folder is never put in the place of another, which may
/// hold objects too.
fn rename_whole<F: Fs>(fs: &F, from: &Path, to: &Path) -> io::Result<bool> {
    if !is_dir(fs, from)? {
        return Ok(false);
    }
    if is_dir(fs, to)? {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "{} is there, and {} can't take its place",
                to.display(),
                from.display()
            ),
        ));
    }
    fs.rename(from, to)?;
    Ok(true)
}

/// The bytes of the files under `path`: 0 if it is missing.
fn size_of<F: Fs>(fs: &F, path: &Path) -> io::Result<u64> {
    let entries = match fs.read_dir(path) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    let mut bytes = 0u64;
    for entry in entries {
        let inner = path.join(&entry.name);
        let size = match entry.kind {
            EntryKind::Dir => size_of(fs, &inner)?,
            EntryKind::File => fs.metadata(&inner)?.len,
            EntryKind::Symlink | EntryKind::Other => 0,
        };
        bytes = bytes.saturating_add(size);
    }
    Ok(bytes)
}

/// The public part and the regions of each bubble whose folder is in `top`, the folder of
/// the bubbles, as their stores' folders are there: an empty map if `top` is missing.
fn live_folders<F: Fs>(
    fs: &F,
    top: &Path,
) -> io::Result<BTreeMap<BubbleId, (bool, Vec<RegionId>)>> {
    let entries = match fs.read_dir(top) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(error),
    };
    let mut found = BTreeMap::new();
    for entry in entries {
        let bubble = entry
            .name
            .to_str()
            .and_then(|name| name.parse::<BubbleId>().ok());
        let (Some(bubble), EntryKind::Dir) = (bubble, entry.kind) else {
            continue;
        };
        let folder = top.join(&entry.name);
        let public = is_dir(fs, &folder.join(OBJECTS_IN_BUBBLE))?;
        let regions = match fs.read_dir(&folder.join(REGIONS_IN_BUBBLE)) {
            Ok(regions) => regions
                .into_iter()
                .filter(|entry| matches!(entry.kind, EntryKind::Dir))
                .filter_map(|entry| RegionId::new(entry.name.to_str()?).ok())
                .collect(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error),
        };
        found.insert(bubble, (public, regions));
    }
    Ok(found)
}

/// The failure of a store of `bubble`.
pub(crate) fn bubble_failed(bubble: &BubbleId, error: urd_segstore::StoreError) -> StoreError {
    StoreError::failed(CallError::Bubble {
        bubble: *bubble,
        error,
    })
}

/// A failure of the disk under the folder of `bubble`.
fn bubble_io_failed(bubble: &BubbleId, error: io::Error) -> StoreError {
    bubble_failed(bubble, urd_segstore::StoreError::Io(Arc::new(error)))
}
