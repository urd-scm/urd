//! The simulated file system of one host: the handles that code holds, over the host's
//! [`Disk`](super::disk::Disk).

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::disk::Cost;
use super::{HostHandle, locks};
use crate::{DirEntry, File, Fs, LockKind, Metadata, OpenOptions};

/// A host's simulated file system.
#[derive(Clone, Debug)]
pub struct SimFs {
    pub(crate) host: HostHandle,
}

/// An open file of a simulated file system.
///
/// It stops working when its host crashes or restarts, as the process that held it is gone.
#[derive(Debug)]
pub struct SimFile {
    host: HostHandle,
    node: u64,
    path: Arc<Path>,
    read: bool,
    write: bool,
}

fn describe(options: OpenOptions) -> String {
    let mut mode = String::new();
    for (set, letter) in [
        (options.read, 'r'),
        (options.write, 'w'),
        (options.create, 'c'),
        (options.create_new, 'n'),
        (options.truncate, 't'),
    ] {
        if set {
            mode.push(letter);
        }
    }
    mode
}

impl Fs for SimFs {
    type File = SimFile;
    type Lock = SimLock;

    fn open(&self, path: &Path, options: &OpenOptions) -> io::Result<SimFile> {
        options.check()?;
        let node = self.host.disk(
            Cost::Plain,
            || format!("open {} {}", path.display(), describe(*options)),
            |ctx| {
                let creates = (options.create || options.create_new) && ctx.disk.would_create(path);
                if creates || options.truncate {
                    ctx.inject_write()?;
                }
                ctx.disk
                    .open(path, options.create, options.create_new, options.truncate)
            },
        )?;
        Ok(SimFile {
            host: self.host.clone(),
            node,
            path: Arc::from(path),
            read: options.read,
            write: options.write,
        })
    }

    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.host.disk(
            Cost::Plain,
            || format!("create_dir_all {}", path.display()),
            |ctx| {
                if ctx.disk.would_create_dirs(path) {
                    ctx.inject_write()?;
                }
                ctx.disk.create_dir_all(path)
            },
        )
    }

    fn read_dir(&self, path: &Path) -> io::Result<Vec<DirEntry>> {
        self.host.disk(
            Cost::Plain,
            || format!("read_dir {}", path.display()),
            |ctx| {
                ctx.inject_read()?;
                ctx.disk.read_dir(path)
            },
        )
    }

    fn read_dir_with_metadata(&self, path: &Path) -> io::Result<Vec<(OsString, Metadata)>> {
        self.host.disk_told(
            Cost::Plain,
            || format!("read_dir_with_metadata {}", path.display()),
            |ctx| {
                ctx.inject_read()?;
                ctx.disk.read_dir_with_metadata(path)
            },
            |listed| format!("{} entries", listed.len()),
        )
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.host.disk(
            Cost::Plain,
            || format!("rename {} {}", from.display(), to.display()),
            |ctx| {
                ctx.inject_write()?;
                ctx.disk.rename(from, to)
            },
        )
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.host.disk(
            Cost::Plain,
            || format!("remove_file {}", path.display()),
            |ctx| {
                ctx.inject_write()?;
                ctx.disk.remove(path, false)
            },
        )
    }

    fn remove_dir(&self, path: &Path) -> io::Result<()> {
        self.host.disk(
            Cost::Plain,
            || format!("remove_dir {}", path.display()),
            |ctx| {
                ctx.inject_write()?;
                ctx.disk.remove(path, true)
            },
        )
    }

    fn sync_dir(&self, path: &Path) -> io::Result<()> {
        self.host.disk(
            Cost::Sync,
            || format!("sync_dir {}", path.display()),
            |ctx| {
                ctx.disk.check_dir(path)?;
                ctx.inject_sync()?;
                let point = ctx.disk.sync_dir(path)?;
                ctx.sync(point);
                Ok(())
            },
        )
    }

    fn sync_fs(&self, path: &Path) -> io::Result<()> {
        self.host.disk(
            Cost::Sync,
            || format!("sync_fs {}", path.display()),
            |ctx| {
                if !ctx.disk.syncs_file_systems() {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "this simulated system has no call that syncs a whole file system",
                    ));
                }
                let point = ctx.disk.sync_fs(path)?;
                ctx.inject_sync()?;
                ctx.sync(point);
                Ok(())
            },
        )
    }

    fn metadata(&self, path: &Path) -> io::Result<Metadata> {
        self.host.disk(
            Cost::Plain,
            || format!("metadata {}", path.display()),
            |ctx| {
                ctx.inject_read()?;
                ctx.disk.metadata(path)
            },
        )
    }

    fn read_link(&self, path: &Path) -> io::Result<PathBuf> {
        self.host.disk(
            Cost::Plain,
            || format!("read_link {}", path.display()),
            |ctx| {
                ctx.inject_read()?;
                ctx.disk.read_link(path)
            },
        )
    }

    fn symlink(&self, target: &Path, link: &Path) -> io::Result<()> {
        self.host.disk(
            Cost::Plain,
            || format!("symlink {} {}", target.display(), link.display()),
            |ctx| {
                if ctx.disk.refuses_links() {
                    return Err(io::Error::from_raw_os_error(ERROR_PRIVILEGE_NOT_HELD));
                }
                ctx.inject_write()?;
                ctx.disk.symlink(target, link)
            },
        )
    }

    fn set_executable(&self, path: &Path, executable: bool) -> io::Result<()> {
        self.host.disk(
            Cost::Plain,
            || format!("set_executable {} {executable}", path.display()),
            |ctx| {
                // Without the bit, as on Windows, it only reads what is at the path.
                if ctx.disk.has_executable_bit() {
                    ctx.inject_write()?;
                } else {
                    ctx.inject_read()?;
                }
                ctx.disk.set_executable(path, executable)
            },
        )
    }

    fn make_dir_private(&self, path: &Path) -> io::Result<()> {
        self.host.disk(
            Cost::Plain,
            || format!("make_dir_private {}", path.display()),
            |ctx| {
                // Without modes, as on Windows, it only reads what is at the path.
                if ctx.disk.has_executable_bit() {
                    ctx.inject_write()?;
                } else {
                    ctx.inject_read()?;
                }
                ctx.disk.make_dir_private(path)
            },
        )
    }

    fn try_lock(&self, path: &Path, kind: LockKind) -> io::Result<Option<SimLock>> {
        let path: Arc<Path> = Arc::from(path);
        let taken = self.host.disk_told(
            Cost::Plain,
            || format!("lock {} {}", path.display(), locks::word(kind)),
            |ctx| {
                // Opened as `open` with `create` does, and failing as it does.
                if ctx.disk.would_create(&path) {
                    ctx.inject_write()?;
                }
                let node = ctx.disk.open(&path, true, false, false)?;
                let number = ctx.locks.try_take(node, kind, &path);
                if number.is_none() {
                    ctx.disk.close(node);
                }
                Ok(number.map(|number| (node, number)))
            },
            |taken| match taken {
                Some((_, number)) => format!("taken #{number}"),
                None => "refused".to_owned(),
            },
        )?;
        Ok(taken.map(|(node, number)| SimLock {
            host: self.host.clone(),
            node,
            number,
        }))
    }
}

impl SimFs {
    /// Makes the empty directory at `dir` the root of a file system of its own, as if one
    /// were mounted there, for a test of code that tells file systems apart: the directory
    /// and everything made below it tell another
    /// [`Metadata::file_system`](crate::Metadata::file_system), and a rename into it or out
    /// of it fails with [`io::ErrorKind::CrossesDevices`]. It shares the disk's clock and
    /// syncs: [`Fs::sync_fs`] of either syncs both. It stays so across crashes, for as long
    /// as the directory exists.
    ///
    /// # Errors
    ///
    /// [`io::ErrorKind::NotFound`] if nothing is at `dir`,
    /// [`io::ErrorKind::NotADirectory`] if it is not a directory, and
    /// [`io::ErrorKind::DirectoryNotEmpty`] if it holds anything.
    pub fn mount(&self, dir: &Path) -> io::Result<()> {
        self.host.disk(
            Cost::Plain,
            || format!("mount {}", dir.display()),
            |ctx| ctx.disk.mount(dir),
        )
    }

    /// From now on, if `refused`, the system refuses to make links, as Windows does for a
    /// user without the privilege to make them (Developer Mode off, not an administrator):
    /// [`Fs::symlink`] fails with the raw OS error 1314, `ERROR_PRIVILEGE_NOT_HELD`, whatever
    /// the system the simulation runs on, and makes nothing. With `false`, links are made
    /// again. Links are made unless a test says otherwise; the links there are stay links.
    /// It stays so across crashes.
    ///
    /// # Errors
    ///
    /// None but the stale handle of a host that crashed since.
    pub fn refuse_links(&self, refused: bool) -> io::Result<()> {
        self.host.disk(
            Cost::Plain,
            || format!("refuse_links {refused}"),
            |ctx| {
                ctx.disk.refuse_links(refused);
                Ok(())
            },
        )
    }
}

/// The error of Windows for a call that needs a privilege the user lacks, as making a link
/// without the privilege to: `ERROR_PRIVILEGE_NOT_HELD`.
const ERROR_PRIVILEGE_NOT_HELD: i32 = 1314;

/// A lock on a file of a simulated file system, held until it is dropped.
///
/// The host keeps its locks in memory: a crash, a restart or the end of its software
/// releases them, and the lock of a past life then holds nothing.
#[derive(Debug)]
pub struct SimLock {
    host: HostHandle,
    node: u64,
    number: u64,
}

impl Drop for SimLock {
    fn drop(&mut self) {
        self.host.unlock(self.node, self.number);
    }
}

fn not_open_for(what: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, what)
}

impl File for SimFile {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        let len = buf.len();
        self.host.disk(
            Cost::Plain,
            || format!("read {} @{offset} +{len}", self.path.display()),
            |ctx| {
                if !self.read {
                    return Err(not_open_for("the file is not open for reading"));
                }
                ctx.inject_read()?;
                ctx.disk.read_at(self.node, buf, offset)
            },
        )
    }

    fn write_all_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        self.host.disk(
            Cost::Plain,
            || {
                format!(
                    "write {} @{offset} +{} {}",
                    self.path.display(),
                    buf.len(),
                    super::trace::fingerprint(buf)
                )
            },
            |ctx| {
                if !self.write {
                    return Err(not_open_for("the file is not open for writing"));
                }
                ctx.inject_write()?;
                let capacity = ctx.faults.capacity;
                ctx.disk.write_at(self.node, buf, offset, capacity)
            },
        )
    }

    fn len(&self) -> io::Result<u64> {
        self.host.disk(
            Cost::Plain,
            || format!("len {}", self.path.display()),
            |ctx| ctx.disk.len(self.node),
        )
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        self.host.disk(
            Cost::Plain,
            || format!("set_len {} {len}", self.path.display()),
            |ctx| {
                if !self.write {
                    return Err(not_open_for("the file is not open for writing"));
                }
                ctx.inject_write()?;
                let capacity = ctx.faults.capacity;
                ctx.disk.set_len(self.node, len, capacity)
            },
        )
    }

    fn sync_data(&self) -> io::Result<()> {
        self.host.disk(
            Cost::Sync,
            || format!("sync {}", self.path.display()),
            |ctx| {
                ctx.inject_sync()?;
                let point = ctx.disk.sync_data(self.node)?;
                ctx.sync(point);
                Ok(())
            },
        )
    }

    fn metadata(&self) -> io::Result<Metadata> {
        self.host.disk(
            Cost::Plain,
            || format!("file_metadata {}", self.path.display()),
            |ctx| {
                ctx.inject_read()?;
                ctx.disk.file_metadata(self.node)
            },
        )
    }
}

impl SimFile {
    /// The path the file was opened at.
    pub fn path(&self) -> PathBuf {
        self.path.to_path_buf()
    }
}

impl Drop for SimFile {
    fn drop(&mut self) {
        self.host.close(self.node);
    }
}
