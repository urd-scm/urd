//! NFS has no open and no close: each READ, WRITE or COMMIT names a file by its handle
//! alone. The core opens files (to fetch a content into the cache, to copy a file into the
//! overlay before its first write), so the server keeps handles of the core open, one per
//! inode, the most recently used first, and closes those past a bound, and the one of a file
//! once a REMOVE or a RENAME took its name away.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use urd_vfs::{Errno, OpenFlags, RequestFs};

/// The handles kept open by default.
pub const DEFAULT_KEPT: usize = 4096;

/// A handle kept: its number, whether it is open to write, and its last use.
#[derive(Clone, Copy, Debug)]
struct Kept {
    fh: u64,
    write: bool,
    used: u64,
}

#[derive(Debug, Default)]
struct Inner {
    by_ino: BTreeMap<u64, Kept>,
    /// The inodes by the last use of their handle.
    by_use: BTreeMap<u64, u64>,
    tick: u64,
}

impl Inner {
    fn touch(&mut self, ino: u64) {
        self.tick += 1;
        let tick = self.tick;
        if let Some(kept) = self.by_ino.get_mut(&ino) {
            let old = std::mem::replace(&mut kept.used, tick);
            self.by_use.remove(&old);
            self.by_use.insert(tick, ino);
        }
    }

    fn remove(&mut self, ino: u64) -> Option<Kept> {
        let kept = self.by_ino.remove(&ino)?;
        self.by_use.remove(&kept.used);
        Some(kept)
    }
}

/// Handles of the core kept open, at most a bound.
#[derive(Debug)]
pub struct Handles {
    inner: Mutex<Inner>,
    bound: usize,
}

impl Handles {
    /// None kept yet; at most `bound` (one at least).
    pub fn new(bound: usize) -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
            bound: bound.max(1),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The handle kept for `ino`, if it may `write`.
    fn get(&self, ino: u64, write: bool) -> Option<u64> {
        let mut inner = self.lock();
        let kept = *inner.by_ino.get(&ino)?;
        if write && !kept.write {
            return None;
        }
        inner.touch(ino);
        Some(kept.fh)
    }

    /// Keeps `fh`, just opened on `ino`, to `write` or not: gives the handle to use, and
    /// those to close (`fh` itself if one kept already may as much, the one kept before if
    /// it may less, and the least recently used past the bound).
    pub fn put(&self, ino: u64, fh: u64, write: bool) -> (u64, Vec<(u64, u64)>) {
        let mut inner = self.lock();
        let mut close = Vec::new();
        if let Some(kept) = inner.by_ino.get(&ino).copied() {
            if kept.write || !write {
                inner.touch(ino);
                close.push((ino, fh));
                return (kept.fh, close);
            }
            inner.remove(ino);
            close.push((ino, kept.fh));
        }
        inner.tick += 1;
        let used = inner.tick;
        inner.by_ino.insert(ino, Kept { fh, write, used });
        inner.by_use.insert(used, ino);
        while inner.by_ino.len() > self.bound {
            let Some((_, oldest)) = inner.by_use.pop_first() else {
                break;
            };
            if let Some(kept) = inner.by_ino.remove(&oldest) {
                close.push((oldest, kept.fh));
            }
        }
        (fh, close)
    }

    /// Forgets the handle kept for `ino`, and gives it to close.
    pub fn take(&self, ino: u64) -> Option<u64> {
        self.lock().remove(ino).map(|kept| kept.fh)
    }

    /// Forgets `fh` if it is the one kept for `ino`: it failed.
    fn drop_failed(&self, ino: u64, fh: u64) {
        let mut inner = self.lock();
        if inner.by_ino.get(&ino).is_some_and(|kept| kept.fh == fh) {
            inner.remove(ino);
        }
    }

    /// Every handle kept, forgotten, to close.
    pub fn drain(&self) -> Vec<(u64, u64)> {
        let mut inner = self.lock();
        inner.by_use.clear();
        std::mem::take(&mut inner.by_ino)
            .into_iter()
            .map(|(ino, kept)| (ino, kept.fh))
            .collect()
    }

    /// The handles kept.
    pub fn len(&self) -> usize {
        self.lock().by_ino.len()
    }

    /// Whether none is kept.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// A handle of `ino` that may `write`: kept, or opened and kept.
    ///
    /// # Errors
    ///
    /// The core's, opening it.
    pub async fn handle<F: RequestFs>(&self, fs: &F, ino: u64, write: bool) -> Result<u64, Errno> {
        if let Some(fh) = self.get(ino, write) {
            return Ok(fh);
        }
        let flags = if write {
            OpenFlags::read_write()
        } else {
            OpenFlags::read_only()
        };
        let opened = fs.open(ino, flags).await?;
        let (fh, close) = self.put(ino, opened.fh, write);
        close_all(fs, close).await;
        Ok(fh)
    }

    /// At most `count` bytes of `ino` from `offset`, through a kept handle, opened again if
    /// the one kept went meanwhile.
    ///
    /// # Errors
    ///
    /// The core's.
    pub async fn read<F: RequestFs>(
        &self,
        fs: &F,
        ino: u64,
        offset: u64,
        count: u32,
    ) -> Result<Vec<u8>, Errno> {
        let fh = self.handle(fs, ino, false).await?;
        match fs.read(ino, fh, offset, count).await {
            Err(Errno::BadF) => {
                self.drop_failed(ino, fh);
                let fh = self.handle(fs, ino, false).await?;
                fs.read(ino, fh, offset, count).await
            }
            read => read,
        }
    }

    /// Writes `data` at `offset` of `ino` through a kept handle, as [`read`](Self::read)
    /// reads: the handle, and the bytes written.
    ///
    /// # Errors
    ///
    /// The core's.
    pub async fn write<F: RequestFs>(
        &self,
        fs: &F,
        ino: u64,
        offset: u64,
        data: &[u8],
    ) -> Result<(u64, u32), Errno> {
        let fh = self.handle(fs, ino, true).await?;
        match fs.write(ino, fh, offset, data).await {
            Err(Errno::BadF) => {
                self.drop_failed(ino, fh);
                let fh = self.handle(fs, ino, true).await?;
                fs.write(ino, fh, offset, data).await.map(|n| (fh, n))
            }
            written => written.map(|n| (fh, n)),
        }
    }

    /// Closes the handle kept for `ino`, if any: its name went.
    pub async fn close<F: RequestFs>(&self, fs: &F, ino: u64) {
        if let Some(fh) = self.take(ino) {
            close_all(fs, vec![(ino, fh)]).await;
        }
    }
}

/// Closes each handle of `handles`, by inode: a failure is no matter, the handle is gone.
pub async fn close_all<F: RequestFs>(fs: &F, handles: Vec<(u64, u64)>) {
    for (ino, fh) in handles {
        let _ = fs.release(ino, fh).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_least_recently_used_handle_past_the_bound_is_closed() {
        let handles = Handles::new(2);
        assert_eq!(handles.put(1, 10, false), (10, vec![]));
        assert_eq!(handles.put(2, 20, false), (20, vec![]));
        assert_eq!(handles.get(1, false), Some(10));
        assert_eq!(handles.put(3, 30, false), (30, vec![(2, 20)]));
        assert_eq!(handles.len(), 2);
        assert_eq!(handles.get(2, false), None);
    }

    #[test]
    fn a_handle_that_may_write_replaces_one_that_may_not_and_is_kept_over_one() {
        let handles = Handles::new(8);
        handles.put(1, 10, false);
        assert_eq!(handles.get(1, true), None);
        assert_eq!(handles.put(1, 11, true), (11, vec![(1, 10)]));
        assert_eq!(handles.put(1, 12, false), (11, vec![(1, 12)]));
        assert_eq!(handles.get(1, false), Some(11));
        assert_eq!(handles.take(1), Some(11));
        assert!(handles.is_empty());
        handles.put(2, 20, true);
        handles.drop_failed(2, 21);
        assert_eq!(handles.drain(), vec![(2, 20)]);
    }
}
