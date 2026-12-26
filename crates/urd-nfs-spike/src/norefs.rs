//! NFS holds no references: a client keeps file handles as long as it likes, and never says
//! it forgot one. The core counts a lookup for each entry it gives by name, as FUSE's FORGET
//! gives them back; a lookup never given back keeps an inode in memory for good, and keeps an
//! inode a move of the base removed answering under its old number. So both layers serve the
//! core through [`NoRefs`], which gives each lookup back as soon as it is counted: an inode
//! is then held only by an open handle, and one the tree no longer holds is stale.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use urd_vfs::{
    Attr, DirEntry, Entry, Errno, OpenFlags, Opened, RenameFlags, RequestFs, SetAttr, StatFs,
};

static STOPPING: AtomicBool = AtomicBool::new(false);

/// Stops answering, for good, in this process: every call that comes after waits forever,
/// so that a client sends it again to the next server rather than getting the answer of a
/// server whose overlay is closing. The server's own stop calls the core directly.
pub fn stop() {
    STOPPING.store(true, Ordering::SeqCst);
}

async fn stopped() {
    if STOPPING.load(Ordering::SeqCst) {
        std::future::pending::<()>().await;
    }
}

/// The core, its lookups given back at once.
pub struct NoRefs<F>(pub Arc<F>);

impl<F: RequestFs> RequestFs for NoRefs<F> {
    async fn lookup(&self, parent: u64, name: &[u8]) -> Result<Entry, Errno> {
        stopped().await;
        let entry = self.0.lookup(parent, name).await?;
        self.0.forget(entry.attr.ino, 1);
        Ok(entry)
    }

    fn forget(&self, _ino: u64, _count: u64) {}

    async fn getattr(&self, ino: u64) -> Result<Attr, Errno> {
        stopped().await;
        self.0.getattr(ino).await
    }

    async fn setattr(&self, ino: u64, fh: Option<u64>, set: SetAttr) -> Result<Attr, Errno> {
        stopped().await;
        self.0.setattr(ino, fh, set).await
    }

    async fn readlink(&self, ino: u64) -> Result<Vec<u8>, Errno> {
        stopped().await;
        self.0.readlink(ino).await
    }

    async fn symlink(&self, parent: u64, name: &[u8], target: &[u8]) -> Result<Entry, Errno> {
        stopped().await;
        let entry = self.0.symlink(parent, name, target).await?;
        self.0.forget(entry.attr.ino, 1);
        Ok(entry)
    }

    async fn mkdir(&self, parent: u64, name: &[u8], mode: u32) -> Result<Entry, Errno> {
        stopped().await;
        let entry = self.0.mkdir(parent, name, mode).await?;
        self.0.forget(entry.attr.ino, 1);
        Ok(entry)
    }

    async fn unlink(&self, parent: u64, name: &[u8]) -> Result<(), Errno> {
        stopped().await;
        self.0.unlink(parent, name).await
    }

    async fn rmdir(&self, parent: u64, name: &[u8]) -> Result<(), Errno> {
        stopped().await;
        self.0.rmdir(parent, name).await
    }

    async fn rename(
        &self,
        parent: u64,
        name: &[u8],
        new_parent: u64,
        new_name: &[u8],
        flags: RenameFlags,
    ) -> Result<(), Errno> {
        stopped().await;
        self.0
            .rename(parent, name, new_parent, new_name, flags)
            .await
    }

    async fn open(&self, ino: u64, flags: OpenFlags) -> Result<Opened, Errno> {
        stopped().await;
        self.0.open(ino, flags).await
    }

    async fn read(&self, ino: u64, fh: u64, offset: u64, size: u32) -> Result<Vec<u8>, Errno> {
        stopped().await;
        self.0.read(ino, fh, offset, size).await
    }

    async fn write(&self, ino: u64, fh: u64, offset: u64, data: &[u8]) -> Result<u32, Errno> {
        stopped().await;
        self.0.write(ino, fh, offset, data).await
    }

    async fn flush(&self, ino: u64, fh: u64) -> Result<(), Errno> {
        stopped().await;
        self.0.flush(ino, fh).await
    }

    async fn release(&self, ino: u64, fh: u64) -> Result<(), Errno> {
        stopped().await;
        self.0.release(ino, fh).await
    }

    async fn fsync(&self, ino: u64, fh: u64, datasync: bool) -> Result<(), Errno> {
        stopped().await;
        self.0.fsync(ino, fh, datasync).await
    }

    async fn opendir(&self, ino: u64) -> Result<u64, Errno> {
        stopped().await;
        self.0.opendir(ino).await
    }

    async fn readdir(
        &self,
        ino: u64,
        fh: u64,
        offset: u64,
        plus: bool,
        add: &mut (dyn FnMut(DirEntry<'_>) -> bool + Send),
    ) -> Result<(), Errno> {
        stopped().await;
        let mut taken = Vec::new();
        let mut counting = |entry: DirEntry<'_>| {
            let number = entry.ino;
            let took = add(entry);
            if took && plus {
                taken.push(number);
            }
            took
        };
        let listed = self.0.readdir(ino, fh, offset, plus, &mut counting).await;
        for number in taken {
            self.0.forget(number, 1);
        }
        listed
    }

    async fn releasedir(&self, ino: u64, fh: u64) -> Result<(), Errno> {
        stopped().await;
        self.0.releasedir(ino, fh).await
    }

    async fn fsyncdir(&self, ino: u64, fh: u64, datasync: bool) -> Result<(), Errno> {
        stopped().await;
        self.0.fsyncdir(ino, fh, datasync).await
    }

    async fn create(
        &self,
        parent: u64,
        name: &[u8],
        mode: u32,
        flags: OpenFlags,
    ) -> Result<(Entry, Opened), Errno> {
        stopped().await;
        let made = self.0.create(parent, name, mode, flags).await?;
        self.0.forget(made.0.attr.ino, 1);
        Ok(made)
    }

    async fn statfs(&self, ino: u64) -> Result<StatFs, Errno> {
        stopped().await;
        self.0.statfs(ino).await
    }
}
