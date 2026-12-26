//! The single door between Urd and the outside world.
//!
//! Urd stores its own data and runs its own consensus, so the bugs it fears most are the ones
//! that lose data after a crash, a torn write or a network split. Those bugs are found by
//! **deterministic simulation**: a whole cluster runs in one thread of one test, on a fake
//! network, fake disks and a fake clock, and one seed decides every delay, every fault and
//! every random number. A failure then replays exactly from its seed.
//!
//! That only works if no code reaches the outside world on its own. One stray read of the
//! real clock, and two runs of the same seed differ. So every crate gets the outside world
//! from an [`Env`]:
//!
//! | Need | Where it comes from |
//! |---|---|
//! | monotonic time, timers | `tokio::time`, directly: the simulation pauses and drives it |
//! | tasks | `tokio::spawn`, directly |
//! | wall-clock time | [`Env::now`] |
//! | the boot of the machine | [`Env::boot`] |
//! | randomness | [`Env::fill_random`] |
//! | network | [`Env::net`] |
//! | files and directories | [`Env::fs`] |
//! | blocking work, threads | [`Env::blocking`] |
//!
//! The workspace's `clippy.toml` forbids the direct calls (the real clock, `std::fs`,
//! `std::net`, threads, the operating system's random source, ...). Only the real
//! implementation in this crate may make them.
//!
//! Two implementations exist: [`RealEnv`], for production, and, behind the cargo feature
//! `sim`, the simulated one in `sim`, built on the `turmoil` crate and a simulated disk.
//!
//! # Why files are synchronous
//!
//! [`File`] reads and writes synchronously, at explicit offsets. Async code calls it inside
//! [`Env::blocking`], which the real implementation runs on tokio's blocking threads and the
//! simulation runs inline, in its single thread, charging simulated time for it. A
//! synchronous interface can sit under storage libraries that are synchronous themselves; an
//! async one could not, inside a single-threaded simulation.
//!
//! Every error is a [`std::io::Error`], so a fault the simulation injects looks exactly like
//! a real one to the caller.
//!
//! # What a working copy needs
//!
//! Besides reading and writing, [`Fs`] tells what an entry is without reading it
//! ([`Fs::metadata`]: its kind, length, modification time, executable bit, the id that
//! tells it from every other file, and the file system it is on), and so for every entry
//! of a directory in one call ([`Fs::read_dir_with_metadata`]), makes and
//! reads symbolic links, and sets the executable bit. The three systems differ there, and
//! each operation says how: Windows keeps no executable bit, and may refuse to make links;
//! times are as coarse as the file system keeps them. After a crash, metadata promises
//! little: see [`Metadata::modified`] and [`Fs::set_executable`]. [`Env::boot`] tells
//! whether such a crash may have happened since an earlier reading, and [`Fs::sync_fs`],
//! where the system has it, makes every change to a file system so far durable at once.
//!
//! # One holder at a time
//!
//! A store on disk must have one process writing to it, and a working copy one command
//! changing it. [`Fs::try_lock`] takes the lock of a file, shared or exclusive, which the
//! system releases when its holder drops it or ends, however it ends: there is never a stale
//! lock to remove by hand. It never waits, so that a caller that waits does it with
//! `tokio::time`, which the simulation drives. The simulation keeps locks in the memory of
//! a host, so that a crash or a restart releases them too.

use std::ffi::OsString;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use tokio::io::{AsyncRead, AsyncWrite};

pub mod real;
#[cfg(feature = "sim")]
pub mod sim;

pub use real::RealEnv;

/// Everything a component may use of the outside world.
///
/// Components are generic over `E: Env` and hold a clone of it. A clone is cheap and shares
/// the same world.
pub trait Env: Clone + Send + Sync + 'static {
    /// The file system.
    type Fs: Fs;
    /// The network.
    type Net: Net;

    /// The wall-clock time.
    ///
    /// It may jump in either direction, so never measure durations or set timeouts with it:
    /// use `tokio::time` for those.
    fn now(&self) -> SystemTime;

    /// Fills `buf` with random bytes, suitable for keys and identifiers.
    ///
    /// # Errors
    ///
    /// If the operating system can't provide randomness. The simulation never fails.
    fn fill_random(&self, buf: &mut [u8]) -> io::Result<()>;

    /// A random `u64`, from [`Env::fill_random`].
    ///
    /// # Errors
    ///
    /// As [`Env::fill_random`].
    fn random_u64(&self) -> io::Result<u64> {
        let mut bytes = [0; 8];
        self.fill_random(&mut bytes)?;
        Ok(u64::from_le_bytes(bytes))
    }

    /// The file system.
    fn fs(&self) -> &Self::Fs;

    /// The network.
    fn net(&self) -> &Self::Net;

    /// The run of the machine's system that this process runs in: its boot.
    ///
    /// It tells whether writes that were not synced may have been lost since an earlier
    /// reading. A cache of what files hold, for one, records it with its entries: a file whose
    /// length and time still match an entry may yet have lost content in a crash since (see
    /// [`Metadata::modified`]), and only a boot that changed says that such a crash may have
    /// happened. Then no entry can be trusted.
    ///
    /// # Promises
    ///
    /// - Two readings are equal if the machine's system ran without a stop between them. A
    ///   process that ends and starts again reads the same boot; so does one on a machine that
    ///   sleeps and wakes. On Windows, a logoff gives another boot too (see below): that costs
    ///   a caller one more reading of its files, and is never wrong.
    /// - After anything that can lose writes that were not synced (a power cut, a crash of the
    ///   system, a restart of the machine), a reading differs from every reading made before.
    /// - Readings on two machines differ.
    /// - It is not a secret, and not random enough to be one.
    /// - It is cheap after the first call: a process never outlives its boot, so it reads it
    ///   once.
    ///
    /// It is the boot of this machine, and of nothing else. A disk that loses its power on its
    /// own, as a removable drive pulled out, or a file server that crashes, can lose writes
    /// that were not synced while this machine runs on, and the boot stays the same: a cache
    /// of files on such a disk may then trust a length and a time whose content was lost,
    /// unless it synced each file before recording it.
    ///
    /// # On each system
    ///
    /// - **Linux**: the text of `/proc/sys/kernel/random/boot_id`, which the kernel draws at
    ///   random once per boot.
    /// - **macOS**: the sysctl `kern.bootsessionuuid`, which the kernel draws at random when
    ///   it starts. Apple does not document it.
    /// - **Windows** keeps no identity of its boot that a program can read safely, so this one
    ///   makes one: 16 random bytes kept under a volatile key of the current user's registry,
    ///   which lives in memory only and is gone at logoff and at any stop of the system. Two
    ///   processes that make it at the same time may each give their own once; after that,
    ///   every process reads the same.
    /// - Every other system: none.
    ///
    /// # Errors
    ///
    /// [`io::ErrorKind::Unsupported`] when the system can't tell: never a constant, never a
    /// guess. Another error if reading it failed, and the next call may succeed. A caller
    /// treats any error as another boot: nothing it recorded may be trusted then.
    fn boot(&self) -> io::Result<Boot>;

    /// Runs `work`, which may block, without blocking the async tasks around it.
    ///
    /// All file operations go through here. The real implementation runs `work` on tokio's
    /// blocking threads, and must be awaited inside a tokio runtime. The simulation runs it
    /// inline, then sleeps, in simulated time, for as long as its disk operations took.
    ///
    /// In the simulation, `work` is one indivisible step for other tasks: two pieces of
    /// blocking work never interleave, so races between them are not explored there. Only a
    /// crash sees a work under way, and cuts it where its disk time had got to.
    ///
    /// A sync inside `work` holds once it has returned, even if `work` never does: a crash
    /// after it, before `work` ends, keeps what it covered, as on a real system.
    ///
    /// `work` runs when the future is first polled. If `work` panics, the panic resumes in
    /// the caller.
    fn blocking<T, F>(&self, work: F) -> impl Future<Output = T> + Send
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static;
}

/// One run of a machine's system, from its start to its stop: see [`Env::boot`].
///
/// Its 16 bytes may be stored, next to what must not be trusted across a crash.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Boot([u8; 16]);

impl Boot {
    /// The boot whose bytes are `bytes`, as [`Boot::to_bytes`] gave them.
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    /// Its bytes, to store.
    pub const fn to_bytes(self) -> [u8; 16] {
        self.0
    }
}

/// What tells a file from every other on its machine, while it exists: see
/// [`Metadata::id`].
///
/// Its 16 bytes may be stored, with what else was recorded of the file. It is ordered only so
/// that it can be the key of a `BTreeMap`: the order means nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FileId([u8; 16]);

impl FileId {
    /// The id whose bytes are `bytes`, as [`FileId::to_bytes`] gave them.
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    /// Its bytes, to store.
    pub const fn to_bytes(self) -> [u8; 16] {
        self.0
    }

    /// The id of the file numbered `file` on the device, or the volume, numbered `device`.
    #[cfg_attr(
        not(any(unix, windows, feature = "sim")),
        expect(dead_code, reason = "no other system gives ids")
    )]
    pub(crate) const fn new(device: u64, file: u64) -> Self {
        let (device, file) = (device.to_le_bytes(), file.to_le_bytes());
        let mut bytes = [0; 16];
        let mut at = 0;
        while at < 8 {
            bytes[at] = device[at];
            bytes[8 + at] = file[at];
            at += 1;
        }
        Self(bytes)
    }
}

/// Which file system an entry is on: see [`Metadata::file_system`].
///
/// It is ordered only so that it can be the key of a `BTreeMap`: the order means nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FileSystemId(u64);

impl FileSystemId {
    /// The file system numbered `number` on its machine: the device on Unix, the serial
    /// number of the volume on Windows.
    #[cfg_attr(
        not(any(unix, windows, feature = "sim")),
        expect(dead_code, reason = "no other system tells it")
    )]
    pub(crate) const fn new(number: u64) -> Self {
        Self(number)
    }
}

/// The open file of the environment `E`: short for `<E::Fs as Fs>::File`.
///
/// ```
/// use std::io;
/// use urd_env::{Env, File, FileOf};
///
/// /// The first byte of `file`, in blocking work.
/// fn first_byte<E: Env>(file: &FileOf<E>) -> io::Result<u8> {
///     let mut byte = [0];
///     file.read_exact_at(&mut byte, 0)?;
///     Ok(byte[0])
/// }
/// ```
pub type FileOf<E> = <<E as Env>::Fs as Fs>::File;

/// The file lock of the environment `E`: short for `<E::Fs as Fs>::Lock`.
///
/// A caller that wants to wait for a lock tries again after a sleep of `tokio::time`, so
/// that the simulation decides how long it waits:
///
/// ```
/// use std::io;
/// use std::path::PathBuf;
/// use std::time::Duration;
/// use urd_env::{Env, Fs, LockKind, LockOf};
///
/// /// Waits until this holder alone has the lock at `path`.
/// async fn lock_alone<E: Env>(env: &E, path: PathBuf) -> io::Result<LockOf<E>> {
///     loop {
///         let (fs, at) = (env.fs().clone(), path.clone());
///         let taken = env.blocking(move || fs.try_lock(&at, LockKind::Exclusive));
///         if let Some(lock) = taken.await? {
///             return Ok(lock);
///         }
///         tokio::time::sleep(Duration::from_millis(50)).await;
///     }
/// }
/// ```
pub type LockOf<E> = <<E as Env>::Fs as Fs>::Lock;

/// The stream of the environment `E`: short for `<E::Net as Net>::Stream`.
///
/// ```
/// use std::io;
/// use tokio::io::AsyncWriteExt;
/// use urd_env::{Env, StreamOf};
///
/// async fn greet<E: Env>(stream: &mut StreamOf<E>) -> io::Result<()> {
///     stream.write_all(b"hello").await
/// }
/// ```
pub type StreamOf<E> = <<E as Env>::Net as Net>::Stream;

/// A file system: a tree of directories, files and symbolic links.
///
/// # Durability
///
/// A change is only sure to survive a crash once it is synced: a file's content and length
/// by [`File::sync_data`], and a directory's entries (files and links created, renamed or
/// removed in it) by [`Fs::sync_dir`]. A new file needs both: the data, and the entry in its
/// directory. Where the system can, [`Fs::sync_fs`] does all of it at once for a whole file
/// system. A sync holds as soon as it has returned, even inside [`Env::blocking`] work that
/// a crash stops before it ends. Metadata promises less: see [`Metadata::modified`] and
/// [`Fs::set_executable`].
///
/// # Symbolic links
///
/// Every operation follows the links in the middle of a path, as the system does. The
/// last component is followed by [`Fs::open`], [`Fs::read_dir`],
/// [`Fs::read_dir_with_metadata`], [`Fs::create_dir_all`] and [`Fs::sync_dir`]; it is not by [`Fs::metadata`], [`Fs::read_link`], [`Fs::symlink`],
/// [`Fs::rename`] and [`Fs::remove_file`], which act on the link itself, nor by
/// [`Fs::remove_dir`], [`Fs::set_executable`] and [`Fs::make_dir_private`], which refuse a
/// link.
pub trait Fs: Clone + Send + Sync + 'static {
    /// An open file.
    type File: File;
    /// A file lock, held until it is dropped: see [`Fs::try_lock`].
    type Lock: Send + Sync + 'static;

    /// Opens the file at `path`, following a symbolic link there. With
    /// [`OpenOptions::create_new`] it follows none: the name itself must be free, so a link
    /// there, even one to nothing, is in the way, and nothing is made through it.
    ///
    /// # Errors
    ///
    /// The usual ones of the system, among them [`io::ErrorKind::NotFound`],
    /// [`io::ErrorKind::AlreadyExists`] (with [`OpenOptions::create_new`]) and
    /// [`io::ErrorKind::InvalidInput`] for options that make no sense (see
    /// [`OpenOptions`]). Opening a directory fails.
    fn open(&self, path: &Path, options: &OpenOptions) -> io::Result<Self::File>;

    /// Creates the directory at `path` and any missing parent. A directory that already
    /// exists is fine.
    ///
    /// # Errors
    ///
    /// If a component of `path` is a file, or the system fails.
    fn create_dir_all(&self, path: &Path) -> io::Result<()>;

    /// The entries of the directory at `path`, **sorted by name**, so that the order is the
    /// same on every system and in every run. A symbolic link is listed as
    /// [`EntryKind::Symlink`], whatever it points at.
    ///
    /// # Errors
    ///
    /// If `path` is not a directory, or the system fails.
    fn read_dir(&self, path: &Path) -> io::Result<Vec<DirEntry>>;

    /// The entries of the directory at `path`, sorted by name as [`Fs::read_dir`] sorts
    /// them, each with what [`Fs::metadata`] says of it: a symbolic link is described
    /// itself, whatever it points at. One call for a directory, where a caller would
    /// otherwise list it and then ask for each entry by its path.
    ///
    /// An entry removed between the listing and the reading of its metadata is left out, as
    /// if it had been removed before.
    ///
    /// # On each system
    ///
    /// - **Linux** and **macOS**: the metadata of each entry is asked relative to the open
    ///   directory (`fstatat`, as `std::fs::DirEntry::metadata` does), never by a path that
    ///   the system resolves from its start again.
    /// - **Windows**: each entry is opened by its path to read its id, as [`Fs::metadata`]
    ///   does: the listing alone tells no id.
    ///
    /// # Errors
    ///
    /// If `path` is not a directory, or the system fails, while listing it or reading the
    /// metadata of an entry still there.
    fn read_dir_with_metadata(&self, path: &Path) -> io::Result<Vec<(OsString, Metadata)>>;

    /// Renames the file `from` to `to`, replacing `to` if it is a file. The replacement is
    /// atomic: at no point is `to` missing. A symbolic link at `from` is moved itself, not
    /// its target.
    ///
    /// The new name is durable after [`Fs::sync_dir`] on the directories of both names.
    ///
    /// # Errors
    ///
    /// If `from` is missing, `to` is a directory, or the system fails.
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;

    /// Makes `to` a file with the content of `from`, replacing a file there, and returns its
    /// length. Where the file system can, the two share their blocks until either is
    /// written (a clone, or reflink), which takes neither time nor room; elsewhere the bytes
    /// are copied. Either way the copy is a file of its own: writing one leaves the other as
    /// it was.
    ///
    /// The copy is durable as a file written is: its content after [`File::sync_data`] on
    /// it, its name after [`Fs::sync_dir`]. A file made has the permissions that
    /// [`Fs::open`] gives a new file; a file replaced keeps its own.
    ///
    /// # On each system
    ///
    /// - **Linux**: `FICLONE` on the two files, through the `rustix` crate, as `std` has no
    ///   such call (Btrfs and XFS share blocks, among others); where the file system can't,
    ///   a copy, which `std` makes with `copy_file_range`.
    /// - **macOS, Windows**, the simulation and every other system: a copy, a piece at a
    ///   time, through [`Fs::open`] and the positional calls of [`File`].
    ///
    /// # Errors
    ///
    /// [`io::ErrorKind::NotFound`] if nothing is at `from`, and then nothing is made at
    /// `to`; an error if `from` is a directory, the directory of `to` is missing, or the
    /// system fails, maybe once `to` was made or cut.
    fn copy_file(&self, from: &Path, to: &Path) -> io::Result<u64> {
        let source = self.open(from, &OpenOptions::read_only())?;
        let target = self.open(
            to,
            &OpenOptions {
                truncate: true,
                ..OpenOptions::create()
            },
        )?;
        let len = source.len()?;
        let mut buf = vec![0; usize::try_from(len.clamp(1, 1 << 20)).unwrap_or(1 << 20)];
        let mut offset = 0;
        loop {
            let read = match source.read_at(&mut buf, offset) {
                Ok(0) => return Ok(offset),
                Ok(read) => read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            };
            target.write_all_at(&buf[..read], offset)?;
            offset += read as u64;
        }
    }

    /// Removes the file at `path`. A handle that is already open keeps working. A symbolic
    /// link at `path` is removed itself, not its target, also a link to a directory.
    ///
    /// # Errors
    ///
    /// If `path` is missing or is a directory, or the system fails.
    fn remove_file(&self, path: &Path) -> io::Result<()>;

    /// Removes the empty directory at `path`.
    ///
    /// # Errors
    ///
    /// If `path` is missing, is not a directory (a symbolic link to one is not one) or is
    /// not empty, or the system fails.
    fn remove_dir(&self, path: &Path) -> io::Result<()>;

    /// Makes the entries of the directory at `path` durable: the files and directories
    /// created, renamed or removed in it.
    ///
    /// # Errors
    ///
    /// If `path` is not a directory, or the system fails.
    fn sync_dir(&self, path: &Path) -> io::Result<()>;

    /// Makes durable every change made before it to the file system that holds `path` (see
    /// [`Metadata::file_system`]), and only to that one: the content and length of its
    /// files, and the entries of its directories, as [`File::sync_data`] and
    /// [`Fs::sync_dir`] would for each of them. `path` may name a file or a directory; a
    /// symbolic link there is followed.
    ///
    /// One call costs what the system has to write back, whoever changed it: little when
    /// little is waiting, more after a large write anywhere on that file system.
    ///
    /// Like every sync, it holds once it has returned, even inside [`Env::blocking`] work
    /// that a crash stops before it ends; until then, a crash promises nothing of it. After
    /// an error, assume nothing about what is durable.
    ///
    /// # On each system
    ///
    /// - **Linux**: `syncfs(2)` on `path` opened for reading. Since Linux 5.8 it reports the
    ///   errors of writing back.
    /// - **macOS, Windows** and every other system: [`io::ErrorKind::Unsupported`], whatever
    ///   `path` names. None has a call that syncs one whole file system and that any
    ///   program may make: macOS syncs a file at a time (`F_FULLFSYNC`), and Windows flushes
    ///   a volume only for a program with rights to the volume itself.
    ///
    /// # Errors
    ///
    /// [`io::ErrorKind::Unsupported`] where the system can't; otherwise
    /// [`io::ErrorKind::NotFound`] if nothing is at `path`, or an error if the system fails.
    fn sync_fs(&self, path: &Path) -> io::Result<()>;

    /// What is at `path`: its kind, length, modification time, executable bit and id (see
    /// [`Metadata`]).
    ///
    /// It never follows a symbolic link at the end of `path`: for a link, it describes the
    /// link itself. Links earlier in `path` are followed.
    ///
    /// # Errors
    ///
    /// [`io::ErrorKind::NotFound`] if nothing is at `path`; an error if a component of
    /// `path` is not a directory, or the system fails.
    fn metadata(&self, path: &Path) -> io::Result<Metadata>;

    /// The target of the symbolic link at `path`, exactly as [`Fs::symlink`] stored it:
    /// relative or not, existing or not.
    ///
    /// # Errors
    ///
    /// [`io::ErrorKind::NotFound`] if nothing is at `path`, [`io::ErrorKind::InvalidInput`]
    /// if it is not a symbolic link, or the system fails.
    fn read_link(&self, path: &Path) -> io::Result<PathBuf>;

    /// Creates a symbolic link at `link`, whose content is `target`, exactly as given. It
    /// may be relative, to the directory of `link`, and need not exist.
    ///
    /// Like a new file's name, the link is durable once the directory of `link` is synced
    /// with [`Fs::sync_dir`]; before, a crash may lose it, but never leaves half of it.
    ///
    /// On Windows, a link is either to a file or to a directory. This picks by what
    /// `target` is now, seen from the directory of `link`: a link to a directory if it is
    /// one (or a link to one); otherwise, and when it is missing, a link to a file. A link
    /// whose target later becomes the other kind doesn't work there.
    ///
    /// Windows also refuses links to accounts without the privilege to make them, which
    /// most have unless the developer mode is on. The system's error is returned as it is:
    /// `ERROR_PRIVILEGE_NOT_HELD`, whose [`io::Error::raw_os_error`] is `Some(1314)`, and
    /// whose kind is none that `std` names (it shows as "uncategorized"). Nothing is created
    /// then, so a caller may fall back to writing something else at `link`.
    ///
    /// # Errors
    ///
    /// [`io::ErrorKind::AlreadyExists`] if something is at `link`, the privilege error on
    /// Windows, or the system fails.
    fn symlink(&self, target: &Path, link: &Path) -> io::Result<()>;

    /// Lets the file at `path` be executed, or not.
    ///
    /// On Unix, `true` gives execute permission to everyone who may read the file (its
    /// owner, its group, the others), and `false` takes it from all of them; no other
    /// permission bit changes. On Windows, which keeps no such bit, it only checks that
    /// `path` is a file: [`Metadata::executable`] is always `None` there, and a caller keeps
    /// the bit in its own state.
    ///
    /// Nothing here makes the bit durable for sure. After a crash it may have any value it
    /// had since the file was made. Most file systems keep a change once their journal
    /// reaches the disk, which a later [`Fs::sync_dir`] of the file's directory often
    /// brings about, but none promises it: a caller that needs the bit after a crash looks
    /// at it again.
    ///
    /// # Errors
    ///
    /// [`io::ErrorKind::NotFound`] if nothing is at `path`; [`io::ErrorKind::InvalidInput`]
    /// for a directory, a symbolic link (which is not followed) or anything else that is not
    /// a file; or the system fails.
    fn set_executable(&self, path: &Path, executable: bool) -> io::Result<()>;

    /// Makes the directory at `path` private: readable, writable and searchable by its owner
    /// alone, whatever it allowed before, so that no other user of the machine lists it or
    /// reaches anything inside it. A symbolic link at `path` is not followed.
    ///
    /// On Unix, its mode becomes `0700`, and [`Metadata::private`] says `Some(true)`. On
    /// Windows, which keeps no such mode, it only checks that `path` is a directory: there a
    /// new directory takes the access rules of its parent, and the folders that are a user's
    /// own (the profile, its local application data) are closed to the other users already,
    /// so a directory made in one of them is private from the start.
    ///
    /// As with [`Fs::set_executable`], nothing here makes the change durable for sure: after
    /// a crash the directory may have the mode it had before. A caller that needs it private
    /// makes it so again when it starts.
    ///
    /// The default refuses with [`io::ErrorKind::Unsupported`]: the real and the simulated
    /// systems override it, and a wrapper of one passes it on.
    ///
    /// # Errors
    ///
    /// [`io::ErrorKind::NotFound`] if nothing is at `path`; [`io::ErrorKind::InvalidInput`]
    /// for a file, a symbolic link or anything else that is not a directory; or the system
    /// fails.
    fn make_dir_private(&self, path: &Path) -> io::Result<()> {
        let _ = path;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "this file system makes no directory private",
        ))
    }

    /// The lock of the file at `path`, held as `kind`; `None` if someone holds it in a way
    /// that excludes `kind`.
    ///
    /// It never waits: it answers at once. A caller that wants to wait tries again after a
    /// sleep of `tokio::time` (see [`LockOf`]), so that the simulation decides the time it
    /// waits.
    ///
    /// An [`LockKind::Exclusive`] lock excludes every other; a [`LockKind::Shared`] one
    /// excludes only an exclusive one. There is no upgrade or downgrade: drop the lock and
    /// take it again. Two holders in one process exclude each other exactly as two
    /// processes do, as each lock opens the file on its own.
    ///
    /// The lock is held until its value is dropped, or until its process ends, however it
    /// ends: a return, a panic, a kill, a power cut. So a lock never outlives its holder, and
    /// there is never a stale lock to clean up by hand. A process that the holder starts
    /// doesn't inherit it.
    ///
    /// The file at `path` is created if it is missing, and a symbolic link there is followed,
    /// as [`Fs::open`] does with [`OpenOptions::create`]. Its content is never read or
    /// written: keep it empty. Like the rest of `Fs`, it is called inside [`Env::blocking`].
    ///
    /// # What is not promised
    ///
    /// - The lock is **advisory**: it binds only those who take it. Anyone may still open the
    ///   file, or remove it.
    /// - The lock is on the file, not on its name. **Never remove or rename a lock file**:
    ///   a new file at the name would have locks of its own, and nothing is promised then.
    /// - **Network file systems**: a lock there may hold only on one machine, or fail.
    ///
    /// # On each system
    ///
    /// - **Linux** and **macOS**: `flock`, on the file opened for the lock. The system
    ///   releases it when the file is closed, by a drop or at the end of the process. The
    ///   file is opened close-on-exec, so a program that the holder runs doesn't inherit it.
    /// - **Windows**: `LockFileEx` on every byte of the file, through a handle that no child
    ///   process inherits. Dropping the lock unlocks it at once. When a process ends without
    ///   dropping it, the system releases it as its resources allow, says its documentation,
    ///   so a lock may stay refused for a moment after its holder was killed: a caller that
    ///   waits sees it come free. These locks also forbid others to read the locked bytes
    ///   (or, if shared, to write them): one more reason never to put content in a lock
    ///   file.
    ///
    /// # Errors
    ///
    /// As [`Fs::open`] with [`OpenOptions::create`]: among them
    /// [`io::ErrorKind::NotFound`] if a directory on the way is missing, and an error if
    /// `path` is a directory. Being refused is not an error: it is `Ok(None)`.
    fn try_lock(&self, path: &Path, kind: LockKind) -> io::Result<Option<Self::Lock>>;
}

/// How a file lock is held: see [`Fs::try_lock`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LockKind {
    /// With any number of other shared holders, and no exclusive one: for those who only
    /// read.
    Shared,
    /// Alone.
    Exclusive,
}

/// An open file, read and written at explicit offsets.
///
/// There is no cursor, so one handle can serve several readers at once.
pub trait File: Send + Sync + 'static {
    /// Reads from `offset` into `buf`, and returns how many bytes were read. Fewer than
    /// `buf.len()` only at the end of the file; `0` at or past it.
    ///
    /// # Errors
    ///
    /// If the file wasn't opened for reading, or the system fails.
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize>;

    /// Reads exactly `buf.len()` bytes from `offset`.
    ///
    /// # Errors
    ///
    /// [`io::ErrorKind::UnexpectedEof`] if the file ends first, or an error of
    /// [`File::read_at`].
    fn read_exact_at(&self, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
        while !buf.is_empty() {
            match self.read_at(buf, offset) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "the file ends before the bytes asked for",
                    ));
                }
                Ok(n) => {
                    buf = &mut buf[n..];
                    offset += n as u64;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Writes all of `buf` at `offset`. Writing past the end extends the file, with zeros
    /// in any gap.
    ///
    /// # Errors
    ///
    /// If the file wasn't opened for writing, the disk is full, or the system fails. Part
    /// of `buf` may have been written.
    fn write_all_at(&self, buf: &[u8], offset: u64) -> io::Result<()>;

    /// The length of the file, in bytes.
    ///
    /// # Errors
    ///
    /// If the system fails.
    fn len(&self) -> io::Result<u64>;

    /// Whether the file is empty.
    ///
    /// # Errors
    ///
    /// As [`File::len`].
    fn is_empty(&self) -> io::Result<bool> {
        Ok(self.len()? == 0)
    }

    /// Truncates or extends the file to `len` bytes, with zeros in any new part.
    ///
    /// # Errors
    ///
    /// If the file wasn't opened for writing, the disk is full, or the system fails.
    fn set_len(&self, len: u64) -> io::Result<()>;

    /// Makes the file's content and length durable.
    ///
    /// It holds once it has returned, even if the [`Env::blocking`] work it is in never
    /// does. Until then, a crash may keep any part of what it covers, or none.
    ///
    /// After an error, assume nothing about what is durable: the safe reaction is to stop
    /// and recover from what the disk holds.
    ///
    /// # Errors
    ///
    /// If the system fails.
    fn sync_data(&self) -> io::Result<()>;

    /// What the open file is, as [`Fs::metadata`] says it: of the file this handle is open
    /// on, even after its name was removed or given to another file. A reader uses it to
    /// check that what it read is what it measured.
    ///
    /// # Errors
    ///
    /// If the system fails.
    fn metadata(&self) -> io::Result<Metadata>;
}

/// What an entry of the file system is, as far as one can tell without reading it.
///
/// Only the implementations of [`Fs`] and [`File`] make one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct Metadata {
    /// What the entry is. A symbolic link is [`EntryKind::Symlink`]: [`Fs::metadata`] never
    /// follows one.
    pub kind: EntryKind,
    /// The length of a file, in bytes. Unspecified for anything else.
    pub len: u64,
    /// The time of the last change to the content: of a file's bytes or length, of a
    /// directory's entries, of a link's target (its creation).
    ///
    /// It is the file system's own time, at its own resolution, which can be coarse: a
    /// second, or even two, on some file systems. So two changes a moment apart may give
    /// the same time. And it need not agree with [`Env::now`]: it is rounded, and the file
    /// system may even be on another machine. Use it to see that something changed, never
    /// to measure time.
    ///
    /// Writing with [`File::write_all_at`] or [`File::set_len`] moves it forward or leaves
    /// it equal. It goes back only across a crash, or when the system's clock is set back,
    /// as it may be to correct it: the time comes from that clock.
    ///
    /// After a crash, a file whose last changes were not synced may have any time it had
    /// since its last [`File::sync_data`], the latest one included, whatever survived of
    /// those changes: it can have the length and the time that a program saw before the
    /// crash, and other content. So a length and a time recorded before a crash prove
    /// nothing about content that was not synced before they were recorded. To know whether
    /// such a crash may have happened since, record [`Env::boot`] with them, and compare.
    ///
    /// The other way is harmless but real: [`File::sync_data`] makes the content durable,
    /// not always the time, so after a crash a synced file may show an older time.
    pub modified: SystemTime,
    /// Whether the file may be executed, where the system keeps such a bit.
    ///
    /// On Unix, `Some`: whether its owner may execute it. On Windows, `None`, always: the
    /// bit doesn't exist there, and a caller that needs it keeps it in its own state. `None`
    /// for anything but a file. See [`Fs::set_executable`].
    pub executable: Option<bool>,
    /// Whether a directory is private: readable, writable and searchable by its owner alone
    /// (see [`Fs::make_dir_private`]), where the system keeps such modes.
    ///
    /// On Unix, `Some`: whether its mode gives nothing to its group and to the others. On
    /// Windows, `None`, always. `None` for anything but a directory.
    pub private: Option<bool>,
    /// What tells this file from every other on the machine while it exists; `None` where
    /// the system or the file system gives no such thing.
    ///
    /// A length and a time can't tell a file from another of the same length and time
    /// renamed over it; its id does. A cache of what files hold records it with each entry,
    /// to see that the file at a name is no longer the one it read.
    ///
    /// The promises:
    /// - Two entries that exist at the same time have equal ids exactly when they are the
    ///   same file: two names of one file are one file. A symbolic link has its own id, not
    ///   its target's.
    /// - A file keeps its id while it exists: when it is written or cut, renamed within its
    ///   file system, or its executable bit changes, and from one process to the next within
    ///   a boot. [`Fs::metadata`] and [`File::metadata`] give the same id.
    /// - **An id says nothing across time on its own.** Once a file is removed, a later file
    ///   may get its id. So an id that differs from the one recorded shows another file, but
    ///   one that matches is trusted only together with the rest of what was recorded: the
    ///   length, the time, and the boot of the machine ([`Env::boot`]).
    /// - Across boots, nothing is promised: the number of a device may change.
    ///
    /// On Unix, it is the device and the inode number of the entry. On Windows, it is the
    /// serial number of the volume and the index of the file, or `None` where the file
    /// system gives no index, or one too long: `ReFS` gives none to a file whose index needs
    /// more than 64 bits. Other systems give none.
    ///
    /// Some file systems keep these promises less well. FAT and exFAT keep no number for a
    /// file: Windows makes its index from the place of its entry in its directory, and Linux
    /// numbers such files as it reads them from the disk, so a file's id may change while it
    /// exists. An id that changed only costs a reading, as the file looks like another one.
    /// A later file may then take the id that one left behind, which the third promise
    /// already allows.
    pub id: Option<FileId>,
    /// The file system the entry is on; `None` where the system does not tell it.
    ///
    /// Entries that exist at the same time and tell the same one are on one file system:
    /// one clock gives their modification times, and [`Fs::sync_fs`] of any of them syncs
    /// all of them. Entries that tell different ones may still share a file system (two
    /// subvolumes of one btrfs tell two), which only costs a caller a shortcut. Across boots
    /// nothing is promised.
    ///
    /// A symbolic link is on the file system of its directory, whatever it points at. A file
    /// stays on its file system while it exists: a rename can't move it to another.
    ///
    /// On Unix, it is the device of the entry. On Windows, the serial number of its volume,
    /// read with its id, or `None` where the id can't be read (see [`Metadata::id`]). Other
    /// systems tell none.
    pub file_system: Option<FileSystemId>,
}

/// How to open a file.
///
/// The constructors cover the usual cases; set the fields for the others. As with
/// `std::fs::OpenOptions`, `create`, `create_new` and `truncate` need `write`, and a file
/// opened neither to read nor to write is refused with [`io::ErrorKind::InvalidInput`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "the independent flags of std's own OpenOptions, which readers already know"
)]
pub struct OpenOptions {
    /// Open for reading.
    pub read: bool,
    /// Open for writing.
    pub write: bool,
    /// Create the file if it is missing.
    pub create: bool,
    /// Create the file, and fail if it exists.
    pub create_new: bool,
    /// Truncate the file to length zero.
    pub truncate: bool,
    /// Make the file, if it is made, readable and writable by its owner alone, from its
    /// first byte: mode `0600` on Unix. A file there already keeps its permissions. Windows
    /// has no such mode: a new file takes the permissions of its directory, and this changes
    /// nothing; nor does the simulation, which keeps no permissions of files (only the
    /// executable bit, and whether a directory is private).
    pub private: bool,
}

impl OpenOptions {
    /// Read an existing file.
    pub const fn read_only() -> Self {
        Self {
            read: true,
            write: false,
            create: false,
            create_new: false,
            truncate: false,
            private: false,
        }
    }

    /// Read and write an existing file.
    pub const fn read_write() -> Self {
        Self {
            write: true,
            ..Self::read_only()
        }
    }

    /// Read and write a file, creating it if it is missing.
    pub const fn create() -> Self {
        Self {
            create: true,
            ..Self::read_write()
        }
    }

    /// Read and write a new file, failing if it exists.
    pub const fn create_new() -> Self {
        Self {
            create_new: true,
            ..Self::read_write()
        }
    }

    /// Checks the combination of options, as both implementations must refuse the same ones.
    ///
    /// # Errors
    ///
    /// [`io::ErrorKind::InvalidInput`] if the file would be opened neither to read nor to
    /// write, or if `create`, `create_new` or `truncate` is set without `write`.
    pub fn check(&self) -> io::Result<()> {
        if !self.read && !self.write {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a file must be opened to read, to write or both",
            ));
        }
        if !self.write && (self.create || self.create_new || self.truncate) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "creating or truncating a file needs write access",
            ));
        }
        Ok(())
    }
}

/// An entry of a directory.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DirEntry {
    /// The entry's name in its directory.
    pub name: OsString,
    /// What the entry is.
    pub kind: EntryKind,
}

/// What a directory entry is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EntryKind {
    /// A regular file.
    File,
    /// A directory.
    Dir,
    /// A symbolic link: the link itself, whatever it points at.
    Symlink,
    /// Anything else, such as a named pipe, a socket or a device. The simulation has none.
    Other,
}

/// The network: reliable byte streams between named hosts.
pub trait Net: Clone + Send + Sync + 'static {
    /// A listening socket.
    type Listener: Listener<Stream = Self::Stream>;
    /// A connected stream.
    type Stream: AsyncRead + AsyncWrite + Unpin + Send + 'static;

    /// Listens on `port` of this host. Port `0` picks a free one: see
    /// [`Listener::local_port`].
    ///
    /// The addresses it listens on are the implementation's: [`RealEnv`] listens on the
    /// loopback address unless told otherwise (see [`RealEnv::with_listen_ip`]).
    ///
    /// # Errors
    ///
    /// If the port is taken, or the system fails.
    fn bind(&self, port: u16) -> impl Future<Output = io::Result<Self::Listener>> + Send;

    /// Connects to `port` of the host named `host`.
    ///
    /// # Errors
    ///
    /// If the host is unknown or unreachable, nothing listens on the port, or the system
    /// fails.
    fn connect(
        &self,
        host: &str,
        port: u16,
    ) -> impl Future<Output = io::Result<Self::Stream>> + Send;
}

/// A listening socket.
pub trait Listener: Send + Sync + 'static {
    /// The streams it accepts.
    type Stream: AsyncRead + AsyncWrite + Unpin + Send + 'static;

    /// Waits for the next connection, and returns its stream and the peer's address.
    ///
    /// # Errors
    ///
    /// If the system fails. An error for one connection doesn't close the listener.
    fn accept(&self) -> impl Future<Output = io::Result<(Self::Stream, SocketAddr)>> + Send;

    /// The port it listens on.
    ///
    /// # Errors
    ///
    /// If the system fails.
    fn local_port(&self) -> io::Result<u16>;
}
