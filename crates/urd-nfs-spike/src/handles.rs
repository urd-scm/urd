//! NFS has no open or close: each READ or WRITE names a file by its handle only. The core
//! opens files (to fetch a content, to copy a file into the overlay), so the layers keep
//! handles of the core open, per inode, the most recently used first, and close those past a
//! bound.

use std::collections::BTreeMap;
use std::sync::Mutex;

use urd_vfs::{Errno, OpenFlags, RequestFs};

/// The handles kept open by default.
pub const CAP: usize = 4096;

#[derive(Debug, Default)]
struct Inner {
    /// By inode: the handle, whether it is open to write, and its last use.
    by_ino: BTreeMap<u64, (u64, bool, u64)>,
    /// By last use: the inode.
    by_use: BTreeMap<u64, u64>,
    tick: u64,
}

/// Handles of the core kept open, at most `cap`.
#[derive(Debug)]
pub struct Handles {
    inner: Mutex<Inner>,
    cap: usize,
}

impl Default for Handles {
    fn default() -> Self {
        Self::new(CAP)
    }
}

impl Handles {
    pub fn new(cap: usize) -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
            cap,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The handle kept for `ino`, if it allows `write`.
    pub fn get(&self, ino: u64, write: bool) -> Option<u64> {
        let mut inner = self.lock();
        inner.tick += 1;
        let tick = inner.tick;
        let (fh, open_write, used) = inner.by_ino.get_mut(&ino)?;
        if write && !*open_write {
            return None;
        }
        let (fh, old) = (*fh, *used);
        *used = tick;
        inner.by_use.remove(&old);
        inner.by_use.insert(tick, ino);
        Some(fh)
    }

    /// Keeps `fh`, just opened on `ino`: gives the handle to use, and those to close (one kept
    /// before that allows less, or `fh` itself if one already allows as much, and the least
    /// recently used past the bound).
    pub fn put(&self, ino: u64, fh: u64, write: bool) -> (u64, Vec<(u64, u64)>) {
        let mut inner = self.lock();
        inner.tick += 1;
        let tick = inner.tick;
        let mut close = Vec::new();
        if let Some((kept, kept_write, used)) = inner.by_ino.get(&ino).copied() {
            if kept_write || !write {
                close.push((ino, fh));
                inner.by_use.remove(&used);
                inner.by_use.insert(tick, ino);
                inner.by_ino.insert(ino, (kept, kept_write, tick));
                return (kept, close);
            }
            close.push((ino, kept));
            inner.by_use.remove(&used);
        }
        inner.by_ino.insert(ino, (fh, write, tick));
        inner.by_use.insert(tick, ino);
        while inner.by_ino.len() > self.cap {
            let Some((_, oldest)) = inner.by_use.pop_first() else {
                break;
            };
            if let Some((old, _, _)) = inner.by_ino.remove(&oldest) {
                close.push((oldest, old));
            }
        }
        (fh, close)
    }

    /// Forgets the handle kept for `ino`, and gives it to close.
    pub fn take(&self, ino: u64) -> Option<u64> {
        let mut inner = self.lock();
        let (fh, _, used) = inner.by_ino.remove(&ino)?;
        inner.by_use.remove(&used);
        Some(fh)
    }

    /// Forgets `fh` if it is the one kept for `ino` (it failed).
    pub fn drop_failed(&self, ino: u64, fh: u64) {
        let mut inner = self.lock();
        if let Some((kept, _, used)) = inner.by_ino.get(&ino).copied()
            && kept == fh
        {
            inner.by_ino.remove(&ino);
            inner.by_use.remove(&used);
        }
    }

    /// Every handle kept, forgotten: to close them all.
    pub fn drain(&self) -> Vec<(u64, u64)> {
        let mut inner = self.lock();
        inner.by_use.clear();
        std::mem::take(&mut inner.by_ino)
            .into_iter()
            .map(|(ino, (fh, _, _))| (ino, fh))
            .collect()
    }

    pub fn len(&self) -> usize {
        self.lock().by_ino.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// A handle of `ino` that allows `write`: kept, or opened and kept.
pub async fn handle<F: RequestFs>(
    fs: &F,
    handles: &Handles,
    ino: u64,
    write: bool,
) -> Result<u64, Errno> {
    if let Some(fh) = handles.get(ino, write) {
        return Ok(fh);
    }
    let flags = if write {
        OpenFlags::read_write()
    } else {
        OpenFlags::read_only()
    };
    let opened = fs.open(ino, flags).await?;
    let (fh, close) = handles.put(ino, opened.fh, write);
    for (ino, fh) in close {
        let _ = fs.release(ino, fh).await;
    }
    Ok(fh)
}

/// Reads through a kept handle, opening one again if the one kept was closed meanwhile.
pub async fn read<F: RequestFs>(
    fs: &F,
    handles: &Handles,
    ino: u64,
    offset: u64,
    count: u32,
) -> Result<Vec<u8>, Errno> {
    let fh = handle(fs, handles, ino, false).await?;
    match fs.read(ino, fh, offset, count).await {
        Err(Errno::BadF) => {
            handles.drop_failed(ino, fh);
            let fh = handle(fs, handles, ino, false).await?;
            fs.read(ino, fh, offset, count).await
        }
        other => other,
    }
}

/// Writes through a kept handle, as [`read`] reads.
pub async fn write<F: RequestFs>(
    fs: &F,
    handles: &Handles,
    ino: u64,
    offset: u64,
    data: &[u8],
) -> Result<(u64, u32), Errno> {
    let fh = handle(fs, handles, ino, true).await?;
    match fs.write(ino, fh, offset, data).await {
        Err(Errno::BadF) => {
            handles.drop_failed(ino, fh);
            let fh = handle(fs, handles, ino, true).await?;
            fs.write(ino, fh, offset, data).await.map(|n| (fh, n))
        }
        other => other.map(|n| (fh, n)),
    }
}

/// Closes every handle kept.
pub async fn close_all<F: RequestFs>(fs: &F, handles: &Handles) {
    for (ino, fh) in handles.drain() {
        let _ = fs.release(ino, fh).await;
    }
}

/// Makes every change the core recorded so far durable: an `fsyncdir` of the top, which
/// syncs the whole overlay.
pub async fn stable<F: RequestFs>(fs: &F) -> Result<(), Errno> {
    let fh = fs.opendir(1).await?;
    let synced = fs.fsyncdir(1, fh, false).await;
    let _ = fs.releasedir(1, fh).await;
    synced
}
