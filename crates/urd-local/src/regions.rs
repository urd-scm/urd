//! The stores of objects of the regions of a repository: one [`SegStore`] per region, in
//! `regions/<id>/`, opened at the first call that needs it, closed with the rest.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError, RwLock};

use urd_env::{EntryKind, Env, Fs};
use urd_meta::LocalMeta;
use urd_segstore::SegStore;
use urd_store::{RegionId, StoreError};

use crate::{CallError, Options, REGION_INDEX_PREFIX, REGIONS_DIR};

/// The stores of objects of the regions of a repository, opened as calls come.
pub(crate) struct Regions<E: Env> {
    env: E,
    /// The directory of the repository.
    dir: PathBuf,
    options: Options,
    /// The metadata store, which holds the index of each.
    meta: LocalMeta<E>,
    /// Whether the repository was opened for writing: a store of a region is opened for
    /// writing then, for reading only else.
    writing: bool,
    /// The stores opened, by region.
    open: RwLock<BTreeMap<RegionId, SegStore<E>>>,
    /// Held while a store opens, and by the close: whether the repository is closed.
    opening: tokio::sync::Mutex<bool>,
}

impl<E: Env> Regions<E> {
    /// None opened yet, for the repository in `dir`, whose metadata store is `meta`.
    pub(crate) fn new(
        env: E,
        dir: &Path,
        options: &Options,
        meta: LocalMeta<E>,
        writing: bool,
    ) -> Self {
        Self {
            env,
            dir: dir.to_path_buf(),
            options: options.clone(),
            meta,
            writing,
            open: RwLock::default(),
            opening: tokio::sync::Mutex::new(false),
        }
    }

    /// The directory of the store of `region`.
    fn dir_of(&self, region: &RegionId) -> PathBuf {
        self.dir.join(REGIONS_DIR).join(region.as_str())
    }

    /// The store of `region`, opened if it was not. `None` if it was never made, unless
    /// `make` asks to make it: a store of a region is made by its first put, never by a
    /// read.
    pub(crate) async fn store(
        &self,
        region: &RegionId,
        make: bool,
    ) -> Result<Option<SegStore<E>>, StoreError> {
        if let Some(store) = self.opened(region) {
            return Ok(Some(store));
        }
        let closed = self.opening.lock().await;
        if *closed {
            return Err(StoreError::failed(CallError::Closed));
        }
        // Another call may have opened it meanwhile.
        if let Some(store) = self.opened(region) {
            return Ok(Some(store));
        }
        let dir = self.dir_of(region);
        let failed = |error| region_failed(region, error);
        let (fs, at) = (self.env.fs().clone(), dir.clone());
        let there = self
            .env
            .blocking(move || is_dir(&fs, &at))
            .await
            .map_err(|error| failed(urd_segstore::StoreError::Io(Arc::new(error))))?;
        if !there && !make {
            return Ok(None);
        }
        let options = self.options.objects_of(&self.meta, &index_prefix(region));
        let opened = if self.writing {
            if !there {
                // The folder of the regions, made durable in the repository's, before the
                // store makes its own in it.
                let (fs, at) = (self.env.fs().clone(), self.dir.clone());
                self.env
                    .blocking(move || make_regions_dir(&fs, &at))
                    .await
                    .map_err(|error| failed(urd_segstore::StoreError::Io(Arc::new(error))))?;
            }
            let options = options.with_defer(self.options.defers());
            SegStore::open(self.env.clone(), &dir, options).await
        } else {
            SegStore::open_reading(self.env.clone(), &dir, options).await
        };
        let (store, _recovery) = opened.map_err(failed)?;
        self.open
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(region.clone(), store.clone());
        drop(closed);
        Ok(Some(store))
    }

    /// The store of `region`, if it is open.
    fn opened(&self, region: &RegionId) -> Option<SegStore<E>> {
        self.open
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(region)
            .cloned()
    }

    /// Every store open, with its region.
    fn all(&self) -> Vec<(RegionId, SegStore<E>)> {
        self.open
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|(region, store)| (region.clone(), store.clone()))
            .collect()
    }

    /// Syncs what each store open wrote, and has its index take their entries: the first
    /// failure, once each was asked.
    pub(crate) async fn sync(&self) -> Result<(), StoreError> {
        let mut first = Ok(());
        for (region, store) in self.all() {
            if let Err(error) = store.sync().await
                && first.is_ok()
            {
                first = Err(region_failed(&region, error));
            }
        }
        first
    }

    /// Closes every store open, and opens none after: each writes the entries of its index
    /// as it closes, so they close before the metadata store.
    pub(crate) async fn close(&self) {
        let mut closed = self.opening.lock().await;
        *closed = true;
        let all = std::mem::take(&mut *self.open.write().unwrap_or_else(PoisonError::into_inner));
        drop(closed);
        for store in all.into_values() {
            store.close().await;
        }
    }
}

/// The prefix of the keys of the index of the store of `region` in the metadata store:
/// [`REGION_INDEX_PREFIX`], the region's id, then `/`.
pub(crate) fn index_prefix(region: &RegionId) -> Vec<u8> {
    [REGION_INDEX_PREFIX, region.as_str().as_bytes(), b"/"].concat()
}

/// Makes the folder of the regions in the repository's folder `dir`, unless it is there,
/// and makes its entry durable there, whoever made it.
fn make_regions_dir<F: Fs>(fs: &F, dir: &Path) -> io::Result<()> {
    fs.create_dir_all(&dir.join(REGIONS_DIR))?;
    fs.sync_dir(dir)
}

/// Whether `path` is a directory, or a link to one: `false` if it is missing.
fn is_dir<F: Fs>(fs: &F, path: &Path) -> io::Result<bool> {
    match fs.metadata(path) {
        Ok(found) => Ok(matches!(found.kind, EntryKind::Dir | EntryKind::Symlink)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// The failure of the store of `region`.
pub(crate) fn region_failed(region: &RegionId, error: urd_segstore::StoreError) -> StoreError {
    StoreError::failed(CallError::Region {
        region: region.clone(),
        error,
    })
}
