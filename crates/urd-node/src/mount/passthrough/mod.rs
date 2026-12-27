//! Passthrough: the opens of large files whose reads the kernel serves itself from the
//! file that holds their content, with no request to the daemon.
//!
//! The core answers an open to read with the file that holds the content (`Opened`'s
//! `backing`): the file of the content cache for a file unchanged, the overlay's for one
//! changed. On a mount the privileged helper made, the adapter registers that file as a
//! backing file of the mount through the helper, and answers the open with its id: the
//! kernel then reads it directly, at the disk's speed. A file the kernel can't pass
//! through, a small one, or one opened to write is served by the daemon as before.
//!
//! # What the kernel asks of the daemon
//!
//! The kernel ties the backing file to the inode while an open of it is passed through,
//! and refuses (with `EIO`, to the program) any open of that inode that is not passed
//! through to that same backing file, and any passed-through open while an open of the
//! inode is served by the daemon. So the table here keeps, for each inode, its opens served
//! by the daemon and its backing file with its opens, and decides each open by them:
//!
//! - An open to read of an inode no open of which the daemon serves, of a file at least
//!   [`PASSTHROUGH_MIN`] long (as the mount sets), is passed through: to the inode's
//!   backing file if it has one for that file, else to the file just registered. One
//!   registration per inode, not per open: the id is kept while the inode has opens passed
//!   through, and for a while after (the [`IDLE`] most recently let go are kept), and
//!   given back at the last of them, or when the kernel forgets the inode.
//! - An open to read of an inode the daemon serves an open of (or is about to: a write
//!   under way) is served by the daemon.
//! - Writes are never passed through: they keep going through the daemon, which copies the
//!   file up, journals and keeps its attributes. An open to write (or to truncate), or a
//!   truncation of the inode, while an open of it is passed through, is refused with
//!   `ETXTBSY`, as a running program's file is, after waiting a little ([`WAIT`]) for the
//!   kernel's releases, which come after the closes they follow. So the bytes a reader
//!   passed through reads never change under it: no reader is left reading an old copy
//!   after a write elsewhere, which overlayfs allows.
//! - An open to read of an inode whose content moved to another file while opens of it are
//!   passed through (a move of the base changed it) is refused with `ETXTBSY` too, after
//!   the same wait: the old readers keep reading what they opened, and a new one is not
//!   handed it.
//!
//! A registration the helper refuses (a file of another filesystem, a limit reached) leaves
//! that open to the daemon; a kernel without passthrough, or a connection to the helper
//! that ended, turns passthrough off for the mount.

use std::collections::{BTreeMap, VecDeque};
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use rustix::fs::{Mode, OFlags};
use urd_privhelper::client::Error;

use crate::helper::HelperLink;

/// The size from which a file's opens to read are passed through, unless the mount says
/// otherwise: below it, the daemon's answers cost less than a registration with the helper.
pub const PASSTHROUGH_MIN: u64 = 64 << 10;

/// How many backing files whose last open passed through was released are kept registered,
/// for the next open of their inode.
pub const IDLE: usize = 256;

/// How long an open to write waits for the releases of the opens passed through of its
/// inode before it is refused.
pub const WAIT: Duration = Duration::from_millis(100);

/// How an open is answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    /// Served by the daemon.
    Plain,
    /// Passed through to the backing file of this id.
    Through(u32),
    /// Refused with `ETXTBSY`: opens of the inode are passed through to another file.
    Busy,
}

/// What passthrough counted, for a check or a diagnosis.
#[derive(Debug, Default)]
pub struct PassthroughStats {
    /// The opens passed through.
    pub opens: AtomicU64,
    /// The backing files registered with the helper.
    pub registered: AtomicU64,
    /// The backing files given back.
    pub closed: AtomicU64,
    /// The opens and truncations refused with `ETXTBSY`.
    pub busy: AtomicU64,
    /// The registrations that failed, whose opens the daemon served.
    pub failed: AtomicU64,
    /// The time the registrations took, in nanoseconds: the file opened, and the helper's
    /// round trip. What the first open of an inode passed through costs more.
    pub register_nanos: AtomicU64,
}

/// How an open handle is served.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Served {
    Plain,
    Through,
}

/// The backing file of an inode.
#[derive(Debug)]
struct Backed {
    id: u32,
    path: PathBuf,
    /// Its opens passed through.
    opens: usize,
}

/// What an inode has open.
#[derive(Debug, Default)]
struct Io {
    /// Its opens served by the daemon.
    plain: usize,
    /// Writes about to open it, or truncations under way.
    writing: usize,
    backed: Option<Backed>,
    /// A registration under way, which the other opens of the inode wait for.
    registering: bool,
}

impl Io {
    fn passed_through(&self) -> bool {
        self.backed.as_ref().is_some_and(|backed| backed.opens > 0)
    }

    fn is_idle(&self) -> bool {
        self.plain == 0 && self.writing == 0 && !self.registering && self.backed.is_none()
    }
}

#[derive(Debug, Default)]
struct Table {
    inodes: BTreeMap<u64, Io>,
    handles: BTreeMap<u64, (u64, Served)>,
    /// The inodes whose backing file is registered and has no open, the oldest first.
    idle: VecDeque<u64>,
}

impl Table {
    /// Takes `ino` out of the idle ones.
    fn busy_again(&mut self, ino: u64) {
        self.idle.retain(|other| *other != ino);
    }

    /// Forgets `ino` if it holds nothing.
    fn tidy(&mut self, ino: u64) {
        if self.inodes.get(&ino).is_some_and(Io::is_idle) {
            self.inodes.remove(&ino);
        }
    }
}

/// The opens of a mount the helper made, passed through where the kernel can.
pub struct Passthrough {
    link: Arc<HelperLink>,
    /// The mount's handle, on the link.
    handle: u32,
    min: u64,
    idle: usize,
    wait: Duration,
    on: AtomicBool,
    table: Mutex<Table>,
    changed: Condvar,
    stats: PassthroughStats,
}

impl std::fmt::Debug for Passthrough {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Passthrough")
            .field("handle", &self.handle)
            .field("min", &self.min)
            .field("on", &self.is_on())
            .finish_non_exhaustive()
    }
}

impl Passthrough {
    /// Passthrough for the mount `handle` of `link`, of the files at least `min` long.
    pub fn new(link: Arc<HelperLink>, handle: u32, min: u64) -> Self {
        Self {
            link,
            handle,
            min,
            idle: IDLE,
            wait: WAIT,
            on: AtomicBool::new(true),
            table: Mutex::default(),
            changed: Condvar::new(),
            stats: PassthroughStats::default(),
        }
    }

    /// The same, keeping at most `idle` backing files without opens registered.
    #[must_use]
    pub fn with_idle(mut self, idle: usize) -> Self {
        self.idle = idle;
        self
    }

    /// The same, an open to write waiting `wait` for the releases of the opens passed
    /// through of its inode.
    #[must_use]
    pub fn with_wait(mut self, wait: Duration) -> Self {
        self.wait = wait;
        self
    }

    /// Whether opens are passed through still: not once the kernel said it can't, or the
    /// connection to the helper ended.
    pub fn is_on(&self) -> bool {
        self.on.load(Ordering::Relaxed)
    }

    /// What it counted.
    pub fn stats(&self) -> &PassthroughStats {
        &self.stats
    }

    fn table(&self) -> MutexGuard<'_, Table> {
        self.table.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits, at most [`WAIT`], until no open of `ino` is passed through to a file other
    /// than `path` (to any file, for `None`), and no registration is under way: the table,
    /// and whether it came to that.
    fn wait_for<'t>(
        &self,
        table: MutexGuard<'t, Table>,
        ino: u64,
        path: Option<&Path>,
    ) -> (MutexGuard<'t, Table>, bool) {
        let blocked = |table: &mut Table| {
            table.inodes.get(&ino).is_some_and(|io| {
                io.registering
                    || io.backed.as_ref().is_some_and(|backed| {
                        backed.opens > 0 && path.is_none_or(|path| backed.path != path)
                    })
            })
        };
        let (table, waited) = self
            .changed
            .wait_timeout_while(table, self.wait, blocked)
            .unwrap_or_else(PoisonError::into_inner);
        (table, !waited.timed_out())
    }

    /// A write is about to open `ino`, or to truncate it: whether it may. It may not while
    /// opens of the inode are passed through (after waiting a little for their releases):
    /// it is then refused with `ETXTBSY`. If it may, opens to read of the inode are served
    /// by the daemon until [`opened`](Self::opened) or [`write_ended`](Self::write_ended)
    /// says the write is open, or ended.
    pub fn begin_write(&self, ino: u64) -> bool {
        let table = self.table();
        let (mut table, free) = self.wait_for(table, ino, None);
        if !free {
            self.stats.busy.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        let io = table.inodes.entry(ino).or_default();
        io.writing += 1;
        // A backing file without opens: of a content the write moves.
        let unused = io.backed.take();
        table.busy_again(ino);
        drop(table);
        if let Some(backed) = unused {
            self.give_back(backed.id);
        }
        true
    }

    /// The write [`begin_write`](Self::begin_write) let begin on `ino` ended without an
    /// open: a truncation done, or an open that failed.
    pub fn write_ended(&self, ino: u64) {
        let mut table = self.table();
        if let Some(io) = table.inodes.get_mut(&ino) {
            io.writing = io.writing.saturating_sub(1);
        }
        table.tidy(ino);
    }

    /// The core opened `ino` as the handle `fh` (to write if `write`, after
    /// [`begin_write`](Self::begin_write)), its content in the file `backing`, `size`
    /// bytes long: how the open is answered. A [`Decision::Busy`] open is the caller's to
    /// release.
    pub fn opened(
        &self,
        ino: u64,
        fh: u64,
        write: bool,
        backing: Option<&Path>,
        size: Option<u64>,
    ) -> Decision {
        let mut table = self.table();
        if write {
            let io = table.inodes.entry(ino).or_default();
            io.writing = io.writing.saturating_sub(1);
            io.plain += 1;
            table.handles.insert(fh, (ino, Served::Plain));
            return Decision::Plain;
        }
        let eligible = self.is_on() && size.is_some_and(|size| size >= self.min);
        let path = match backing {
            Some(path) if eligible => path,
            _ => return Self::plain(&mut table, ino, fh),
        };
        // A registration under way, or opens passed through to another file: waited for.
        let (mut table, free) = self.wait_for(table, ino, Some(path));
        let io = table.inodes.entry(ino).or_default();
        if io.registering {
            // Still under way after the wait: this open is the daemon's, which the kernel
            // takes if the registration fails, and refuses if it lands.
            self.stats.busy.fetch_add(1, Ordering::Relaxed);
            return Decision::Busy;
        }
        if io.plain > 0 || io.writing > 0 {
            return Self::plain(&mut table, ino, fh);
        }
        if !free {
            self.stats.busy.fetch_add(1, Ordering::Relaxed);
            return Decision::Busy;
        }
        let mut stale = None;
        match &mut io.backed {
            Some(backed) if backed.path == path => {
                backed.opens += 1;
                let id = backed.id;
                table.handles.insert(fh, (ino, Served::Through));
                table.busy_again(ino);
                self.stats.opens.fetch_add(1, Ordering::Relaxed);
                return Decision::Through(id);
            }
            // Of a content it no longer has: given back, and the new one registered.
            Some(_) => stale = io.backed.take(),
            None => {}
        }
        io.registering = true;
        table.busy_again(ino);
        drop(table);
        if let Some(stale) = stale {
            self.give_back(stale.id);
        }
        let registered = self.register(path);
        let mut table = self.table();
        let io = table.inodes.entry(ino).or_default();
        io.registering = false;
        let decision = match registered {
            Some(id) => {
                io.backed = Some(Backed {
                    id,
                    path: path.to_path_buf(),
                    opens: 1,
                });
                table.handles.insert(fh, (ino, Served::Through));
                self.stats.opens.fetch_add(1, Ordering::Relaxed);
                Decision::Through(id)
            }
            None => Self::plain(&mut table, ino, fh),
        };
        drop(table);
        self.changed.notify_all();
        decision
    }

    /// The core created `ino`, opened as `fh`: served by the daemon.
    pub fn created(&self, ino: u64, fh: u64) {
        Self::plain(&mut self.table(), ino, fh);
    }

    fn plain(table: &mut Table, ino: u64, fh: u64) -> Decision {
        table.inodes.entry(ino).or_default().plain += 1;
        table.handles.insert(fh, (ino, Served::Plain));
        Decision::Plain
    }

    /// Registers the file at `path` with the helper: its id, or `None` if the helper
    /// didn't (passthrough is turned off for what says it never will).
    #[allow(
        clippy::disallowed_methods,
        reason = "a measure of the helper's round trip, for a diagnosis: no decision rests on it"
    )]
    fn register(&self, path: &Path) -> Option<u32> {
        let started = std::time::Instant::now();
        let registered = self.register_now(path);
        let took = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        self.stats.register_nanos.fetch_add(took, Ordering::Relaxed);
        registered
    }

    fn register_now(&self, path: &Path) -> Option<u32> {
        let file = match rustix::fs::open(
            path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(file) => file,
            Err(error) => {
                tracing::debug!(path = %path.display(), %error, "a backing file did not open");
                self.stats.failed.fetch_add(1, Ordering::Relaxed);
                return None;
            }
        };
        match self.link.backing_open(self.handle, file.as_fd()) {
            Ok(id) => {
                self.stats.registered.fetch_add(1, Ordering::Relaxed);
                Some(id)
            }
            Err(error) => {
                self.stats.failed.fetch_add(1, Ordering::Relaxed);
                let lasting = matches!(error, Error::Unsupported(_) | Error::Io(_))
                    || (matches!(error, Error::Failed { errno, .. } if errno == rustix::io::Errno::PERM.raw_os_error()));
                if lasting && self.on.swap(false, Ordering::Relaxed) {
                    tracing::warn!(%error, "reads are no longer passed through on this mount");
                } else if !lasting {
                    tracing::debug!(path = %path.display(), %error, "a backing file was not registered");
                }
                None
            }
        }
    }

    /// Gives the backing file `id` back to the helper. A failure is logged.
    fn give_back(&self, id: u32) {
        match self.link.backing_close(self.handle, id) {
            Ok(()) => {
                self.stats.closed.fetch_add(1, Ordering::Relaxed);
            }
            Err(error) => tracing::debug!(id, %error, "a backing file was not given back"),
        }
    }

    /// The handle `fh` is released.
    pub fn released(&self, fh: u64) {
        let mut table = self.table();
        let Some((ino, served)) = table.handles.remove(&fh) else {
            return;
        };
        let mut evicted = None;
        if let Some(io) = table.inodes.get_mut(&ino) {
            match served {
                Served::Plain => io.plain = io.plain.saturating_sub(1),
                Served::Through => {
                    if let Some(backed) = &mut io.backed {
                        backed.opens = backed.opens.saturating_sub(1);
                        if backed.opens == 0 {
                            table.idle.push_back(ino);
                            if table.idle.len() > self.idle {
                                evicted = table.idle.pop_front().and_then(|oldest| {
                                    table.inodes.get_mut(&oldest)?.backed.take()
                                });
                            }
                        }
                    }
                }
            }
        }
        table.tidy(ino);
        drop(table);
        self.changed.notify_all();
        if let Some(backed) = evicted {
            self.give_back(backed.id);
        }
    }

    /// The kernel forgot `ino`: its backing file, which no open uses then, is given back.
    pub fn forgotten(&self, ino: u64) {
        let mut table = self.table();
        let unused = match table.inodes.get_mut(&ino) {
            Some(io) if !io.passed_through() => io.backed.take(),
            _ => None,
        };
        if unused.is_some() {
            table.busy_again(ino);
        }
        table.tidy(ino);
        drop(table);
        if let Some(backed) = unused {
            self.give_back(backed.id);
        }
    }
}

#[cfg(test)]
mod tests;
