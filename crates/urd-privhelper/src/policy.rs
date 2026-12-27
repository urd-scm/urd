//! The checks: what the helper does for whom, against a [`System`] that makes the calls.
//!
//! [`Helper`] holds what the helper remembers: the mounts it made, by user (kept in a state
//! file through [`System::save_state`], so that a restarted helper still knows them), and
//! the mounts reserved by requests under way. A [`Connection`] holds what lasts as long as
//! one client's connection: the FUSE devices it mounted and the backing files it
//! registered, which [`Helper::disconnect`] unregisters.
//!
//! Each verb checks everything before it acts, and refuses with the first check that fails
//! ([`Refusal`]); after a mount, it checks the mount landed where it was asked, and undoes
//! it otherwise. The checks are written against [`System`], so that the tests run each of
//! them against a fake system; [`crate::linux::LinuxSystem`] is the real one.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::{Mutex, MutexGuard, PoisonError};

pub use crate::config::Settings;
use crate::mountinfo::MountEntry;
use crate::protocol::{CheckedPath, Refusal};
use crate::state::{self, Kind, Record};

/// An error number of the system (`errno`).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Errno(pub i32);

impl Errno {
    /// `ENOENT`.
    pub const NOENT: Errno = Errno(2);
    /// `EIO`.
    pub const IO: Errno = Errno(5);
    /// `EBADF`.
    pub const BADF: Errno = Errno(9);
    /// `EACCES`.
    pub const ACCES: Errno = Errno(13);
    /// `EPERM`.
    pub const PERM: Errno = Errno(1);
    /// `ENOTDIR`.
    pub const NOTDIR: Errno = Errno(20);
    /// `EINVAL`.
    pub const INVAL: Errno = Errno(22);
    /// `ENOTTY`: an ioctl the kernel doesn't know.
    pub const NOTTY: Errno = Errno(25);
    /// `ENOSYS`: a system call the kernel doesn't have.
    pub const NOSYS: Errno = Errno(38);
    /// `ELOOP`: a symbolic link where none is followed.
    pub const LOOP: Errno = Errno(40);
    /// `EXDEV`: `openat2` left the tree it was confined to.
    pub const XDEV: Errno = Errno(18);
    /// `EOPNOTSUPP`.
    pub const OPNOTSUPP: Errno = Errno(95);
}

impl fmt::Debug for Errno {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "errno {}", self.0)
    }
}

/// Who calls, from the socket's peer credentials.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Caller {
    /// The user id.
    pub uid: u32,
    /// The group id, which a FUSE mount takes as `group_id`.
    pub gid: u32,
    /// The process id, for the log.
    pub pid: i32,
}

/// Where an object lies: its mount, read without asking the filesystem (no request to a
/// FUSE or NFS server, no permission check of a FUSE mount).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ident {
    /// The mount's id, as `/proc/self/mountinfo` gives it.
    pub mnt_id: u64,
    /// The filesystem's device (major, minor).
    pub dev: (u32, u32),
    /// Whether the object is the root of its mount.
    pub mount_root: bool,
}

/// What an object is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileType {
    /// A folder.
    Dir,
    /// A regular file.
    File,
    /// Anything else (a link, a device, a socket, a pipe).
    Other,
}

/// An object's type, owner and mode, read from its filesystem's cached attributes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stat {
    /// Its type.
    pub kind: FileType,
    /// Its owner.
    pub uid: u32,
    /// Its mode's permission bits, set-id bits included (`0o7777`).
    pub mode: u32,
}

/// A TCP socket that listens on a port, from `/proc/net/tcp` and `/proc/net/tcp6`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Listener {
    /// Whether it takes connections to 127.0.0.1 (it listens on 127.0.0.1, on every
    /// address, or on IPv6's every address or mapped loopback).
    pub loopback: bool,
    /// Its owner.
    pub uid: u32,
}

/// The system calls the checks need. Every call on a descriptor acts on that descriptor:
/// nothing here resolves a path again once it is open.
pub trait System: Send + Sync {
    /// A descriptor: an open file of the helper on the real system.
    type Fd: Send;

    /// Opens `/`, as an `O_PATH` descriptor.
    ///
    /// # Errors
    ///
    /// The system's.
    fn open_root(&self) -> Result<Self::Fd, Errno>;

    /// Opens `name`, one component, in the folder `dir`, as an `O_PATH` descriptor,
    /// without following it if it is a symbolic link (`ELOOP`); `ENOTDIR` if `dir` is not
    /// a folder (and maybe if `name` isn't: the walk checks the last one's type). A mount
    /// on it is crossed: the descriptor is its root. No automount is triggered.
    ///
    /// # Errors
    ///
    /// The system's.
    fn open_child(&self, dir: &Self::Fd, name: &[u8]) -> Result<Self::Fd, Errno>;

    /// Where `fd` lies, without asking its filesystem anything.
    ///
    /// # Errors
    ///
    /// The system's; `ENOSYS` on a kernel that can't tell (before Linux 5.8).
    fn identify(&self, fd: &Self::Fd) -> Result<Ident, Errno>;

    /// What `fd` is, from the cached attributes of its filesystem.
    ///
    /// # Errors
    ///
    /// The system's.
    fn stat(&self, fd: &Self::Fd) -> Result<Stat, Errno>;

    /// The mounts of the helper's mount namespace.
    ///
    /// # Errors
    ///
    /// The system's, or `EIO` if the table can't be read.
    fn mounts(&self) -> Result<Vec<MountEntry>, Errno>;

    /// The filesystem `fd` lies on, as its superblock says (`fstatfs`): one syscall, where
    /// the mount table is read whole. Asked only of files on a block device's filesystem,
    /// which no user's server answers for.
    ///
    /// # Errors
    ///
    /// The system's.
    fn filesystem(&self, fd: &Self::Fd) -> Result<Filesystem, Errno>;

    /// The TCP sockets that listen on `port`.
    ///
    /// # Errors
    ///
    /// The system's, or `EIO` if the tables can't be read.
    fn listeners(&self, port: u16) -> Result<Vec<Listener>, Errno>;

    /// Opens the FUSE device and mounts it on the folder `at`, for `uid` and `gid`, with
    /// the fixed options, and `allow_other` if asked; gives the device and the root of the
    /// new mount.
    ///
    /// # Errors
    ///
    /// The system's.
    fn mount_fuse(
        &self,
        at: &Self::Fd,
        uid: u32,
        gid: u32,
        allow_other: bool,
    ) -> Result<(Self::Fd, Self::Fd), Errno>;

    /// Mounts the NFS server on `port` of 127.0.0.1 on the folder `at`, with the fixed
    /// options; gives the root of the new mount.
    ///
    /// # Errors
    ///
    /// The system's.
    fn mount_nfs(&self, at: &Self::Fd, port: u16) -> Result<Self::Fd, Errno>;

    /// Binds the folder `source` onto the folder `target`, `nosuid` and `nodev`; gives the
    /// root of the new mount.
    ///
    /// # Errors
    ///
    /// The system's.
    fn bind(&self, source: &Self::Fd, target: &Self::Fd) -> Result<Self::Fd, Errno>;

    /// Detaches the mount whose root `root` is (a lazy unmount).
    ///
    /// # Errors
    ///
    /// The system's.
    fn detach(&self, root: &Self::Fd) -> Result<(), Errno>;

    /// Registers the open file `file` as a backing file of the FUSE connection of
    /// `device`; gives its id.
    ///
    /// # Errors
    ///
    /// The system's: `ENOTTY` or `EOPNOTSUPP` on a kernel without passthrough, `EPERM` if
    /// the connection didn't agree on it.
    fn backing_open(&self, device: &Self::Fd, file: &Self::Fd) -> Result<u32, Errno>;

    /// Unregisters the backing file `id` of the FUSE connection of `device`.
    ///
    /// # Errors
    ///
    /// The system's.
    fn backing_close(&self, device: &Self::Fd, id: u32) -> Result<(), Errno>;

    /// The state file's bytes, if there is one.
    ///
    /// # Errors
    ///
    /// The system's.
    fn load_state(&self) -> Result<Option<Vec<u8>>, Errno>;

    /// Replaces the state file with `bytes`, whole or not at all. Without a state folder,
    /// does nothing.
    ///
    /// # Errors
    ///
    /// The system's.
    fn save_state(&self, bytes: &[u8]) -> Result<(), Errno>;
}

/// The places the helper never mounts on nor binds from, by path: the system's trees.
/// Mount points and sources must be owned by the caller already; this keeps a folder a
/// user happens to own there out as well.
pub const FORBIDDEN: &[&str] = &[
    "/bin",
    "/boot",
    "/dev",
    "/efi",
    "/etc",
    "/lib",
    "/lib32",
    "/lib64",
    "/libx32",
    "/nix",
    "/proc",
    "/root",
    "/run",
    "/sbin",
    "/snap",
    "/sys",
    "/usr",
    "/var/cache",
    "/var/db",
    "/var/empty",
    "/var/lib",
    "/var/lock",
    "/var/log",
    "/var/mail",
    "/var/run",
    "/var/spool",
];

/// The filesystems the helper mounts on, binds from and takes backing files from, by the
/// type `/proc/self/mountinfo` gives: local disks and memory. Not FUSE or NFS (whose
/// servers a user may run, and whose calls may never return), not the kernel's own
/// (`proc`, `sysfs`, ...).
pub const LOCAL_FILESYSTEMS: &[&str] = &[
    "bcachefs", "btrfs", "ext2", "ext3", "ext4", "f2fs", "tmpfs", "xfs", "zfs",
];

/// The filesystem a file lies on, as [`System::filesystem`] tells it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Filesystem {
    /// One of [`LOCAL_FILESYSTEMS`].
    Local(&'static str),
    /// Another, named for a person.
    Other(String),
}

/// The type a FUSE mount of the helper shows.
pub const FUSE_TYPE: &str = "fuse.urd";

/// The type an NFS mount of the helper shows.
pub const NFS_TYPE: &str = "nfs";

/// Whether `path` lies under a [`FORBIDDEN`] place.
pub fn is_forbidden(path: &CheckedPath) -> bool {
    FORBIDDEN
        .iter()
        .any(|place| path.is_under(place.as_bytes()))
}

/// The limits of the helper.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// FUSE and NFS mounts per user.
    pub mounts_per_user: usize,
    /// Binds per user.
    pub binds_per_user: usize,
    /// FUSE mounts held (as handles) per connection.
    pub handles_per_connection: usize,
    /// Backing files registered per connection.
    pub backing_per_connection: usize,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits {
            mounts_per_user: 64,
            binds_per_user: 256,
            handles_per_connection: 64,
            backing_per_connection: 4096,
        }
    }
}

/// How a verb ended, when not done.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    /// A check failed; nothing was done (or what was done was undone).
    Refused(Refusal, String),
    /// The system can't.
    Unsupported(String),
    /// The checks passed and a system call failed.
    Failed(Errno, String),
}

impl Answer {
    /// The refusal, if it is one.
    pub fn refusal(&self) -> Option<Refusal> {
        match self {
            Answer::Refused(r, _) => Some(*r),
            _ => None,
        }
    }
}

/// A FUSE mount a connection made: the helper's copy of its device, and the backing files
/// registered through it.
struct Handle<Fd> {
    device: Fd,
    ids: BTreeSet<u32>,
}

/// What one client's connection holds.
pub struct Connection<Fd> {
    caller: Caller,
    handles: BTreeMap<u32, Handle<Fd>>,
    next_handle: u32,
    backing: usize,
}

impl<Fd> fmt::Debug for Connection<Fd> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Connection")
            .field("caller", &self.caller)
            .field("handles", &self.handles.keys().collect::<Vec<_>>())
            .field("backing", &self.backing)
            .finish_non_exhaustive()
    }
}

impl<Fd> Connection<Fd> {
    /// Who the connection is for.
    pub fn caller(&self) -> Caller {
        self.caller
    }

    /// How many backing files it has registered and not unregistered.
    pub fn backing(&self) -> usize {
        self.backing
    }
}

/// The mounts the helper made, and the FUSE and NFS mounts under way.
#[derive(Default)]
struct Table {
    records: Vec<Record>,
    /// FUSE and NFS mounts being made, by user, counted against the limit: their mount
    /// call runs without the table's lock (an NFS mount waits on its server).
    pending: BTreeMap<u32, usize>,
}

/// Where a new mount must have landed.
#[derive(Clone, Copy)]
enum Landing<'a> {
    /// At this mount point.
    At(&'a CheckedPath),
    /// Directly inside the mount with this id.
    In(u64),
}

/// The helper: the checks, over a system.
pub struct Helper<S: System> {
    sys: S,
    limits: Limits,
    settings: Settings,
    table: Mutex<Table>,
    /// What the log should say that no request's answer does (a state file ignored or not
    /// saved, a mount that couldn't be undone).
    notes: Mutex<Vec<String>>,
}

fn refuse(reason: Refusal, detail: impl Into<String>) -> Answer {
    Answer::Refused(reason, detail.into())
}

/// The answer to a system call that failed while doing `what`.
fn failed(e: Errno, what: &str) -> Answer {
    if e == Errno::NOSYS {
        Answer::Unsupported(format!(
            "{what}: the kernel lacks a call the helper needs (it needs Linux 5.8 or later)"
        ))
    } else {
        Answer::Failed(e, what.to_owned())
    }
}

/// The type of the filesystem `ident` lies on, by the table `mounts`; refuses one that is
/// not local, or a mount the table doesn't show.
fn check_local(
    mounts: &[MountEntry],
    ident: &Ident,
    what: &dyn fmt::Display,
) -> Result<(), Answer> {
    match mounts.iter().find(|m| m.mnt_id == ident.mnt_id) {
        Some(m) if LOCAL_FILESYSTEMS.contains(&m.fstype.as_str()) => Ok(()),
        Some(m) => Err(refuse(
            Refusal::FileSystem,
            format!("{what} is on {}, not on a local filesystem", m.fstype),
        )),
        None => Err(refuse(
            Refusal::FileSystem,
            format!("{what} is on a mount the kernel's table doesn't show"),
        )),
    }
}

impl<S: System> Helper<S> {
    /// A helper over `sys` with `limits`, which knows again the mounts of the state file
    /// (an unreadable or malformed one is ignored: the helper then refuses to unmount what
    /// it made before, rather than guess).
    pub fn new(sys: S, limits: Limits) -> Helper<S> {
        let mut notes = Vec::new();
        let records = match sys.load_state() {
            Ok(Some(bytes)) => state::decode(&bytes).unwrap_or_else(|e| {
                notes.push(format!("the state file is ignored: {e}"));
                Vec::new()
            }),
            Ok(None) => Vec::new(),
            Err(e) => {
                notes.push(format!(
                    "the state file is ignored: it can't be read ({e:?})"
                ));
                Vec::new()
            }
        };
        Helper {
            sys,
            limits,
            settings: Settings::default(),
            table: Mutex::new(Table {
                records,
                pending: BTreeMap::new(),
            }),
            notes: Mutex::new(notes),
        }
    }

    /// The helper, with what the administrator allows past the fixed options.
    #[must_use]
    pub fn with_settings(mut self, settings: Settings) -> Helper<S> {
        self.settings = settings;
        self
    }

    /// What the administrator allows.
    pub fn settings(&self) -> Settings {
        self.settings
    }

    /// The system.
    pub fn system(&self) -> &S {
        &self.sys
    }

    /// The mounts the helper knows, for the tests and the log.
    pub fn records(&self) -> Vec<Record> {
        self.table().records.clone()
    }

    /// Takes what the log should say that no answer does.
    pub fn take_notes(&self) -> Vec<String> {
        std::mem::take(&mut *self.notes.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn note(&self, note: String) {
        self.notes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(note);
    }

    fn table(&self) -> MutexGuard<'_, Table> {
        self.table.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The table, locked, with the records whose mount is gone forgotten; and the kernel's
    /// table of mounts, read under the lock (so that no mount recorded meanwhile is
    /// missing from it).
    fn pruned(&self) -> Result<(MutexGuard<'_, Table>, Vec<MountEntry>), Answer> {
        let mut table = self.table();
        let mounts = self
            .sys
            .mounts()
            .map_err(|e| failed(e, "reading the mount table"))?;
        let before = table.records.len();
        table.records.retain(|r| r.is_live(&mounts));
        if table.records.len() != before {
            self.save(&table);
        }
        Ok((table, mounts))
    }

    /// Writes the records to the state file.
    fn save(&self, table: &Table) {
        if let Err(e) = self.sys.save_state(&state::encode(&table.records)) {
            self.note(format!("the state file can't be written ({e:?}): a restarted helper won't know the mounts made since"));
        }
    }

    /// Starts a connection for `caller`.
    ///
    /// # Errors
    ///
    /// [`Refusal::RootCaller`] for root.
    pub fn connect(&self, caller: Caller) -> Result<Connection<S::Fd>, Answer> {
        if caller.uid == 0 {
            return Err(refuse(
                Refusal::RootCaller,
                "the caller is root, for whom the helper does nothing",
            ));
        }
        Ok(Connection {
            caller,
            handles: BTreeMap::new(),
            next_handle: 1,
            backing: 0,
        })
    }

    /// Walks `path` from `/`, one component at a time, never following a link, and never
    /// looking a name up in a folder that is not on a local filesystem (so that no FUSE or
    /// NFS server is ever asked anything); gives the last folder and where it lies. The
    /// last folder's own filesystem is left to the caller to check.
    fn walk(&self, path: &CheckedPath) -> Result<(S::Fd, Ident, Vec<MountEntry>), Answer> {
        if is_forbidden(path) {
            return Err(refuse(
                Refusal::Forbidden,
                format!("{path} lies under a place of the system's"),
            ));
        }
        let mounts = self
            .sys
            .mounts()
            .map_err(|e| failed(e, "reading the mount table"))?;
        let mut dir = self.sys.open_root().map_err(|e| failed(e, "opening /"))?;
        let mut ident = self
            .sys
            .identify(&dir)
            .map_err(|e| failed(e, "identifying /"))?;
        let mut walked = Vec::new();
        for name in path.components() {
            check_local(&mounts, &ident, &Shown(&walked, "/"))?;
            walked.push(b'/');
            walked.extend_from_slice(name);
            dir = self.sys.open_child(&dir, name).map_err(|e| match e {
                Errno::LOOP | Errno::XDEV => refuse(
                    Refusal::Link,
                    format!("{} is a symbolic link", Shown(&walked, "")),
                ),
                Errno::NOTDIR => refuse(
                    Refusal::NotDirectory,
                    format!("{} is not a folder", Shown(&walked, "")),
                ),
                e => failed(e, &format!("opening {}", Shown(&walked, ""))),
            })?;
            ident = self
                .sys
                .identify(&dir)
                .map_err(|e| failed(e, &format!("identifying {}", Shown(&walked, ""))))?;
        }
        Ok((dir, ident, mounts))
    }

    /// Opens the folder `path` and checks the caller owns it, on a local filesystem; for a
    /// mount point, also that nothing is mounted on it. A mount point may hold files, as
    /// with `fusermount3`: the caller's own, which it hides from itself (a daemon keeps a
    /// marker there, under its mount).
    fn open_owned_folder(
        &self,
        caller: Caller,
        path: &CheckedPath,
        mount_point: bool,
    ) -> Result<S::Fd, Answer> {
        let (fd, ident, mounts) = self.walk(path)?;
        if mount_point && ident.mount_root {
            return Err(refuse(
                Refusal::MountRoot,
                format!("something is mounted on {path} already"),
            ));
        }
        check_local(&mounts, &ident, path)?;
        let stat = self
            .sys
            .stat(&fd)
            .map_err(|e| failed(e, &format!("reading what {path} is")))?;
        if stat.kind != FileType::Dir {
            return Err(refuse(
                Refusal::NotDirectory,
                format!("{path} is not a folder"),
            ));
        }
        if stat.uid != caller.uid {
            return Err(refuse(
                Refusal::NotOwner,
                format!(
                    "{path} belongs to uid {}, not to uid {}",
                    stat.uid, caller.uid
                ),
            ));
        }
        Ok(fd)
    }

    /// Counts a FUSE or NFS mount of `uid` as under way, if the user's limit allows.
    fn reserve(&self, uid: u32) -> Result<(), Answer> {
        let (mut table, _) = self.pruned()?;
        let made = table
            .records
            .iter()
            .filter(|r| r.uid == uid && r.kind != Kind::Bind)
            .count();
        let pending = table.pending.get(&uid).copied().unwrap_or(0);
        if made + pending >= self.limits.mounts_per_user {
            return Err(refuse(
                Refusal::Limit,
                format!(
                    "uid {uid} has {} mounts of the helper's, the most it may",
                    made + pending
                ),
            ));
        }
        *table.pending.entry(uid).or_default() += 1;
        Ok(())
    }

    /// Ends a mount under way of `uid`, recording it if it was made.
    fn settle(&self, uid: u32, record: Option<Record>) {
        let mut table = self.table();
        if let Some(n) = table.pending.get_mut(&uid) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                table.pending.remove(&uid);
            }
        }
        if let Some(record) = record {
            table.records.push(record);
            self.save(&table);
        }
    }

    /// Checks the new mount whose root is `root` landed as `landing` says, and gives its
    /// record; detaches it and refuses otherwise.
    fn landed(
        &self,
        root: &S::Fd,
        uid: u32,
        kind: Kind,
        landing: Landing<'_>,
    ) -> Result<Record, Answer> {
        let entry = self.sys.identify(root).ok().and_then(|ident| {
            let mounts = self.sys.mounts().ok()?;
            mounts
                .into_iter()
                .find(|m| m.mnt_id == ident.mnt_id && m.dev == ident.dev)
        });
        let entry = match (entry, landing) {
            (Some(e), Landing::At(path)) if e.mount_point == path.as_bytes() => e,
            (Some(e), Landing::In(parent)) if e.parent == parent => e,
            (entry, _) => {
                let place = entry.map_or_else(
                    || "nowhere the kernel's table shows".to_owned(),
                    |e| format!("at {}", Shown(&e.mount_point, "")),
                );
                if let Err(e) = self.sys.detach(root) {
                    self.note(format!(
                        "a {} mount of uid {uid} landed {place} and couldn't be undone ({e:?})",
                        kind.name()
                    ));
                }
                return Err(refuse(
                    Refusal::Moved,
                    format!("the mount landed {place}, not where it was asked: it was undone"),
                ));
            }
        };
        Ok(Record {
            uid,
            kind,
            mnt_id: entry.mnt_id,
            parent: entry.parent,
            dev: entry.dev,
            fstype: entry.fstype,
            mount_point: entry.mount_point,
        })
    }

    /// The record of the helper's mount `ident` lies in (its root, or a folder inside it),
    /// which must be the caller's and of one of `kinds`.
    fn caller_s_mount<'t>(
        table: &'t Table,
        caller: Caller,
        ident: &Ident,
        kinds: &[Kind],
    ) -> Result<&'t Record, Answer> {
        let record = table
            .records
            .iter()
            .find(|r| r.mnt_id == ident.mnt_id && r.dev == ident.dev && kinds.contains(&r.kind));
        match record {
            Some(r) if r.uid == caller.uid => Ok(r),
            Some(r) => Err(refuse(
                Refusal::NotYourMount,
                format!(
                    "the mount at {} is one the helper made for uid {}",
                    Shown(&r.mount_point, ""),
                    r.uid
                ),
            )),
            None => Err(refuse(
                Refusal::NotHelperMount,
                "the mount is not one the helper made (or it is gone)",
            )),
        }
    }

    /// `mount-fuse`: mounts FUSE at `mountpoint` for the caller, which root may enter too
    /// if `allow_root` (and the administrator allows it); gives the handle and the device,
    /// which the response hands over (the helper keeps its own copy until the connection
    /// ends).
    ///
    /// # Errors
    ///
    /// A refusal, or the system's error.
    pub fn mount_fuse<'c>(
        &self,
        conn: &'c mut Connection<S::Fd>,
        mountpoint: &CheckedPath,
        allow_root: bool,
    ) -> Result<(u32, &'c S::Fd), Answer> {
        let caller = conn.caller;
        if allow_root && !self.settings.allow_root {
            return Err(refuse(
                Refusal::AllowRoot,
                format!(
                    "a mount root may enter is asked, and the administrator doesn't allow them \
                     (allow_root in {})",
                    crate::config::PATH
                ),
            ));
        }
        let at = self.open_owned_folder(caller, mountpoint, true)?;
        if conn.handles.len() >= self.limits.handles_per_connection {
            return Err(refuse(
                Refusal::Limit,
                format!(
                    "this connection holds {} FUSE mounts, the most it may",
                    conn.handles.len()
                ),
            ));
        }
        let handle = conn.next_handle;
        let next = handle.checked_add(1).ok_or_else(|| {
            refuse(
                Refusal::Limit,
                "this connection has made all the mounts it may",
            )
        })?;
        self.reserve(caller.uid)?;
        let (device, root) = match self.sys.mount_fuse(&at, caller.uid, caller.gid, allow_root) {
            Ok(made) => made,
            Err(e) => {
                self.settle(caller.uid, None);
                return Err(failed(e, "mounting FUSE"));
            }
        };
        let record = self.landed(&root, caller.uid, Kind::Fuse, Landing::At(mountpoint));
        self.settle(caller.uid, record.as_ref().ok().cloned());
        record?;
        conn.next_handle = next;
        let held = conn.handles.entry(handle).or_insert(Handle {
            device,
            ids: BTreeSet::new(),
        });
        Ok((handle, &held.device))
    }

    /// `backing-open`: registers `file` as a backing file of the mount `handle`.
    ///
    /// # Errors
    ///
    /// A refusal, [`Answer::Unsupported`] on a kernel without passthrough, or the system's
    /// error.
    pub fn backing_open(
        &self,
        conn: &mut Connection<S::Fd>,
        handle: u32,
        file: &S::Fd,
    ) -> Result<u32, Answer> {
        let caller = conn.caller;
        if !conn.handles.contains_key(&handle) {
            return Err(unknown_handle(handle));
        }
        if conn.backing >= self.limits.backing_per_connection {
            return Err(refuse(
                Refusal::Limit,
                format!(
                    "this connection holds {} backing files, the most it may",
                    conn.backing
                ),
            ));
        }
        let ident = self
            .sys
            .identify(file)
            .map_err(|e| failed(e, "identifying the file"))?;
        if ident.dev.0 == 0 {
            // An anonymous device: tmpfs or btrfs, or a FUSE or NFS mount a user's server
            // may stand behind, which is never asked anything: the kernel's table says.
            let mounts = self
                .sys
                .mounts()
                .map_err(|e| failed(e, "reading the mount table"))?;
            check_local(&mounts, &ident, &"the file")?;
        } else {
            // A filesystem on a block device, whose superblock no user's server answers for
            // (only root mounts FUSE on a block device): one statfs, at each first open of a
            // file the daemon passes through, where the table would be read whole.
            match self
                .sys
                .filesystem(file)
                .map_err(|e| failed(e, "reading the file's filesystem"))?
            {
                Filesystem::Local(_) => {}
                Filesystem::Other(name) => {
                    return Err(refuse(
                        Refusal::FileSystem,
                        format!("the file is on {name}, not on a local filesystem"),
                    ));
                }
            }
        }
        let stat = self
            .sys
            .stat(file)
            .map_err(|e| failed(e, "reading what the file is"))?;
        if stat.kind != FileType::File {
            return Err(refuse(
                Refusal::NotRegularFile,
                "the descriptor doesn't hold a regular file",
            ));
        }
        if stat.uid != caller.uid {
            return Err(refuse(
                Refusal::NotOwner,
                format!(
                    "the file belongs to uid {}, not to uid {}",
                    stat.uid, caller.uid
                ),
            ));
        }
        if stat.mode & 0o6000 != 0 {
            return Err(refuse(
                Refusal::SetId,
                format!(
                    "the file is set-user-id or set-group-id (mode {:o})",
                    stat.mode
                ),
            ));
        }
        let Some(held) = conn.handles.get_mut(&handle) else {
            return Err(unknown_handle(handle));
        };
        let id = self
            .sys
            .backing_open(&held.device, file)
            .map_err(|e| match e {
                Errno::NOTTY | Errno::OPNOTSUPP | Errno::NOSYS => {
                    Answer::Unsupported("this kernel has no FUSE passthrough".to_owned())
                }
                e => failed(e, "registering the backing file"),
            })?;
        if held.ids.insert(id) {
            conn.backing += 1;
        }
        Ok(id)
    }

    /// `backing-close`: unregisters the backing file `id` of the mount `handle`.
    ///
    /// # Errors
    ///
    /// A refusal, or the system's error.
    pub fn backing_close(
        &self,
        conn: &mut Connection<S::Fd>,
        handle: u32,
        id: u32,
    ) -> Result<(), Answer> {
        let Some(held) = conn.handles.get_mut(&handle) else {
            return Err(unknown_handle(handle));
        };
        if !held.ids.contains(&id) {
            return Err(refuse(
                Refusal::UnknownBacking,
                format!(
                    "no backing file {id} was registered on this connection for mount {handle}"
                ),
            ));
        }
        let closed = self.sys.backing_close(&held.device, id);
        if matches!(closed, Ok(()) | Err(Errno::NOENT)) {
            held.ids.remove(&id);
            conn.backing = conn.backing.saturating_sub(1);
        }
        closed.map_err(|e| failed(e, "unregistering the backing file"))
    }

    /// `bind`: binds `source` onto `target`, inside a mount the helper made for the caller.
    ///
    /// # Errors
    ///
    /// A refusal, or the system's error.
    pub fn bind(
        &self,
        conn: &Connection<S::Fd>,
        source: &CheckedPath,
        target: &S::Fd,
    ) -> Result<(), Answer> {
        let caller = conn.caller;
        let src = self.open_owned_folder(caller, source, false)?;
        let tident = self
            .sys
            .identify(target)
            .map_err(|e| failed(e, "identifying the target"))?;
        if tident.mount_root {
            return Err(refuse(
                Refusal::MountRoot,
                "the target is the root of a mount",
            ));
        }
        // The bind is made under the table's lock, so that the mount it goes in can't be
        // unmounted and its id given to another meanwhile.
        let (mut table, _) = self.pruned()?;
        let parent =
            Self::caller_s_mount(&table, caller, &tident, &[Kind::Fuse, Kind::Nfs])?.mnt_id;
        let binds = table
            .records
            .iter()
            .filter(|r| r.uid == caller.uid && r.kind == Kind::Bind)
            .count();
        if binds >= self.limits.binds_per_user {
            return Err(refuse(
                Refusal::Limit,
                format!(
                    "uid {} has {binds} binds of the helper's, the most it may",
                    caller.uid
                ),
            ));
        }
        let root = self
            .sys
            .bind(&src, target)
            .map_err(|e| failed(e, "binding"))?;
        let record = self.landed(&root, caller.uid, Kind::Bind, Landing::In(parent))?;
        table.records.push(record);
        self.save(&table);
        Ok(())
    }

    /// `mount-nfs`: mounts the caller's NFS server on `port` of 127.0.0.1 at `mountpoint`.
    ///
    /// # Errors
    ///
    /// A refusal, or the system's error.
    pub fn mount_nfs(
        &self,
        conn: &Connection<S::Fd>,
        port: u16,
        mountpoint: &CheckedPath,
    ) -> Result<(), Answer> {
        let caller = conn.caller;
        if is_forbidden(mountpoint) {
            return Err(refuse(
                Refusal::Forbidden,
                format!("{mountpoint} lies under a place of the system's"),
            ));
        }
        if port < 1024 {
            return Err(refuse(
                Refusal::Port,
                format!("port {port} is privileged: a user's server listens on 1024 or above"),
            ));
        }
        self.port_is_caller_s(caller, port)?;
        let at = self.open_owned_folder(caller, mountpoint, true)?;
        self.reserve(caller.uid)?;
        let root = match self.sys.mount_nfs(&at, port) {
            Ok(root) => root,
            Err(e) => {
                self.settle(caller.uid, None);
                return Err(failed(e, "mounting NFS"));
            }
        };
        let record = self
            .landed(&root, caller.uid, Kind::Nfs, Landing::At(mountpoint))
            .and_then(|record| {
                // The port may have changed hands while the kernel mounted: the caller's
                // server stopped, another user's took the port, and the kernel mounted that
                // one. Then the mount is undone.
                match self.port_is_caller_s(caller, port) {
                    Ok(()) => Ok(record),
                    Err(answer) => {
                        if let Err(e) = self.sys.detach(&root) {
                            self.note(format!(
                                "an nfs mount of uid {} at {mountpoint} whose port changed \
                                 hands couldn't be undone ({e:?})",
                                caller.uid
                            ));
                        }
                        Err(match answer {
                            Answer::Refused(reason, detail) => Answer::Refused(
                                reason,
                                format!("{detail} since the mount began: it was undone"),
                            ),
                            other => other,
                        })
                    }
                }
            });
        self.settle(caller.uid, record.as_ref().ok().cloned());
        record.map(|_| ())
    }

    /// Checks every socket that listens on `port` is the caller's, and one of them takes
    /// connections to 127.0.0.1.
    fn port_is_caller_s(&self, caller: Caller, port: u16) -> Result<(), Answer> {
        let listeners = self
            .sys
            .listeners(port)
            .map_err(|e| failed(e, "reading the tables of sockets"))?;
        if let Some(other) = listeners.iter().find(|l| l.uid != caller.uid) {
            return Err(refuse(
                Refusal::PortOwner,
                format!("a socket of uid {} listens on port {port}", other.uid),
            ));
        }
        if !listeners.iter().any(|l| l.loopback) {
            return Err(refuse(
                Refusal::Port,
                format!(
                    "nothing of uid {} listens on port {port} of 127.0.0.1",
                    caller.uid
                ),
            ));
        }
        Ok(())
    }

    /// `unmount`: detaches the mount whose root `root` is, which the helper made for the
    /// caller (and forgets the binds inside it, which go with it).
    ///
    /// # Errors
    ///
    /// A refusal, or the system's error.
    pub fn unmount(&self, conn: &Connection<S::Fd>, root: &S::Fd) -> Result<(), Answer> {
        let caller = conn.caller;
        let ident = self
            .sys
            .identify(root)
            .map_err(|e| failed(e, "identifying the mount"))?;
        if !ident.mount_root {
            return Err(refuse(
                Refusal::NotMountRoot,
                "the descriptor doesn't name the root of a mount",
            ));
        }
        let (mut table, _) = self.pruned()?;
        let mnt_id =
            Self::caller_s_mount(&table, caller, &ident, &[Kind::Fuse, Kind::Nfs, Kind::Bind])?
                .mnt_id;
        self.sys.detach(root).map_err(|e| failed(e, "unmounting"))?;
        table
            .records
            .retain(|r| r.mnt_id != mnt_id && r.parent != mnt_id);
        self.save(&table);
        Ok(())
    }

    /// Ends a connection: unregisters the backing files it registered, and lets go of its
    /// devices (the mounts stay, until unmounted).
    pub fn disconnect(&self, conn: Connection<S::Fd>) {
        for (_, held) in conn.handles {
            for id in held.ids {
                // A connection already gone has dropped its backing files itself.
                let _ = self.sys.backing_close(&held.device, id);
            }
        }
    }
}

fn unknown_handle(handle: u32) -> Answer {
    refuse(
        Refusal::UnknownHandle,
        format!("no FUSE mount {handle} was made on this connection"),
    )
}

/// A path's bytes, shown as text (or `empty` for none).
struct Shown<'a>(&'a [u8], &'static str);

impl fmt::Display for Shown<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.is_empty() {
            write!(f, "{:?}", self.1)
        } else {
            write!(f, "{:?}", String::from_utf8_lossy(self.0))
        }
    }
}

#[cfg(test)]
mod tests;
