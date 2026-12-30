//! The real implementation: the operating system, through `std`, tokio and `getrandom`.
//!
//! This is the only code of the workspace allowed to make the calls that `clippy.toml`
//! forbids everywhere else. Each place does so with a narrow `#[allow]`.
//!
//! # Differences between systems
//!
//! - **Positional I/O** uses `pread`/`pwrite` on Unix, and `ReadFile`/`WriteFile` at an
//!   offset on Windows, which also moves the handle's cursor: harmless, as nothing here uses
//!   the cursor.
//! - **Syncing**: `sync_data` is `fdatasync` on Linux, and `F_FULLFSYNC` on macOS (which,
//!   unlike its `fsync`, flushes the drive's cache). Both come from `std`.
//! - **Directories** are synced by opening them and syncing the handle on Unix. Windows has
//!   no such call, and its file system journals directory changes itself, so there
//!   [`Fs::sync_dir`] only checks that the directory exists.
//! - **A copy** of a file shares its blocks with `FICLONE` on Linux, through the `rustix`
//!   crate, where the file system can, and is a copy elsewhere (see [`Fs::copy_file`]).
//! - **A whole file system** is synced with `syncfs` on Linux, through the `rustix` crate,
//!   as `std` has no such call and the workspace allows no unsafe code to make it. Other
//!   systems have none that any program may make: [`Fs::sync_fs`] is unsupported there.
//! - **Open files**: `std` opens files on Windows with every sharing mode, so a file that is
//!   open can still be removed or replaced, as on Unix.
//! - **The executable bit** is the owner's execute permission on Unix. Windows has none:
//!   [`Fs::set_executable`] only checks that the path is a file there.
//! - **Symbolic links**: Windows makes a link either to a file or to a directory, so
//!   [`Fs::symlink`] looks at the target to pick. It removes a link to a directory as a
//!   directory, so [`Fs::remove_file`] does that for it, and [`Fs::remove_dir`] refuses
//!   such a link, as Unix does.
//! - **File locks** are `flock` on Unix and `LockFileEx` on Windows, both from `std`, each
//!   on a file opened for that lock alone. Dropping a lock unlocks the file before closing
//!   it, as Windows may release the lock of a closed file late.
//! - **The boot** is the text of `/proc/sys/kernel/random/boot_id` on Linux, and the sysctl
//!   `kern.bootsessionuuid` on macOS, through the `sysctl` crate, as `std` reads no sysctl.
//!   Windows has none, so random bytes stand for it, kept under a volatile key of the current
//!   user's registry through the `winreg` crate, as `std` reaches no registry. It is read
//!   once per process, or again after a reading that failed.
//! - **File ids** are the device and the inode number on Unix, from `std`. On Windows, the
//!   serial number of the volume and the index of the file, from `GetFileInformationByHandle`
//!   through the `winapi-util` crate, as `std` keeps them unstable: [`Fs::metadata`] opens
//!   the entry itself to read them, as `std` does to read the rest. **File systems** come
//!   from the same places: the device on Unix, the volume's serial number on Windows.
//! - **A directory with the metadata of its entries** is listed by `std`, and each entry
//!   told by `std::fs::DirEntry::metadata` on Unix, which asks relative to the open
//!   directory; on Windows, which tells no id in a listing, each entry is opened as
//!   [`Fs::metadata`] opens it.
//! - **Errors** are the system's own, except where the systems disagree on an error that
//!   the contract names: [`Fs::read_link`] and [`Fs::set_executable`] look at what is at
//!   the path first, so that they fail the same way everywhere.

use std::ffi::OsString;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::SystemTime;

use crate::{
    Boot, DirEntry, EntryKind, Env, FileId, FileSystemId, Fs, Listener, LockKind, Metadata, Net,
    OpenOptions,
};

/// The real world.
///
/// Its listeners listen on the loopback address, `127.0.0.1`, unless told otherwise with
/// [`RealEnv::with_listen_ip`]: a server that forgets to choose stays out of reach of other
/// machines, rather than open to every network the machine is on.
#[derive(Clone, Debug)]
pub struct RealEnv {
    fs: RealFs,
    net: RealNet,
}

impl RealEnv {
    /// The real world; listeners listen on the loopback address only.
    pub fn new() -> Self {
        Self {
            fs: RealFs,
            net: RealNet {
                listen_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            },
        }
    }

    /// The same, with listeners on `ip`: for a server that other machines must reach, the
    /// address of the network to serve, or `0.0.0.0` for every IPv4 address of the machine.
    #[must_use]
    pub fn with_listen_ip(mut self, ip: IpAddr) -> Self {
        self.net.listen_ip = ip;
        self
    }
}

impl Default for RealEnv {
    fn default() -> Self {
        Self::new()
    }
}

impl Env for RealEnv {
    type Fs = RealFs;
    type Net = RealNet;

    #[allow(
        clippy::disallowed_methods,
        reason = "the real implementation is where the wall clock is read"
    )]
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }

    #[allow(
        clippy::disallowed_methods,
        reason = "the real implementation is where the system's randomness is read"
    )]
    fn fill_random(&self, buf: &mut [u8]) -> io::Result<()> {
        getrandom::fill(buf).map_err(io::Error::from)
    }

    /// Read once per process, as a process never outlives its boot, or again after a reading
    /// that failed.
    fn boot(&self) -> io::Result<Boot> {
        static KNOWN: OnceLock<Result<Boot, String>> = OnceLock::new();
        remembered(&KNOWN, read_boot)
    }

    fn fs(&self) -> &RealFs {
        &self.fs
    }

    fn net(&self) -> &RealNet {
        &self.net
    }

    #[allow(
        clippy::disallowed_methods,
        reason = "the real implementation is where blocking work leaves the async threads"
    )]
    async fn blocking<T, F>(&self, work: F) -> T
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        match tokio::task::spawn_blocking(work).await {
            Ok(value) => value,
            Err(error) => match error.try_into_panic() {
                Ok(payload) => std::panic::resume_unwind(payload),
                // Only cancelled when the runtime shuts down, and then this task is being
                // dropped too: it never resumes.
                Err(_) => std::future::pending().await,
            },
        }
    }
}

/// What `read` says, kept in `known` if it can't change: a boot, or that the system can't
/// tell it ([`io::ErrorKind::Unsupported`], kept with its message). Any other error is
/// returned as it is, and the next call reads again.
fn remembered(
    known: &OnceLock<Result<Boot, String>>,
    read: impl FnOnce() -> io::Result<Boot>,
) -> io::Result<Boot> {
    let kept = match known.get() {
        Some(kept) => kept,
        None => match read() {
            // If another thread kept an answer meanwhile, its answer is the one.
            Ok(boot) => known.get_or_init(|| Ok(boot)),
            Err(err) if err.kind() == io::ErrorKind::Unsupported => {
                known.get_or_init(|| Err(err.to_string()))
            }
            Err(err) => return Err(err),
        },
    };
    kept.clone()
        .map_err(|why| io::Error::new(io::ErrorKind::Unsupported, why))
}

/// The boot of this machine, as its system tells it.
#[cfg(target_os = "linux")]
#[allow(
    clippy::disallowed_methods,
    reason = "the real implementation is where the system's files are read"
)]
fn read_boot() -> io::Result<Boot> {
    // The kernel draws it at random the first time it is read in a boot.
    let text = match std::fs::read_to_string("/proc/sys/kernel/random/boot_id") {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Err(io::Error::new(io::ErrorKind::Unsupported, err));
        }
        read => read?,
    };
    boot_from_uuid(&text)
}

/// The boot of this machine, as its system tells it.
#[cfg(target_os = "macos")]
fn read_boot() -> io::Result<Boot> {
    // The kernel draws it at random when it starts. Read with `sysctlbyname`, as a string.
    let name = "kern.bootsessionuuid";
    let read = <sysctl::Ctl as sysctl::Sysctl>::new_with_type(name, sysctl::CtlType::String, "")
        .and_then(|ctl| sysctl::Sysctl::value_string(&ctl));
    match read {
        Ok(text) => boot_from_uuid(&text),
        Err(sysctl::SysctlError::NotFound(_)) => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "this system has no kern.bootsessionuuid",
        )),
        Err(sysctl::SysctlError::IoError(err)) => Err(err),
        Err(err) => Err(io::Error::other(err)),
    }
}

/// The boot of this machine on Windows, which keeps none that a program can read: 16 random
/// bytes, kept as the name of a key under `Software\urd\boot`, a volatile key of the current
/// user's registry.
///
/// A volatile key lives in memory only, and is gone when its hive is unloaded: for the current
/// user, at logoff and at any stop of the system, clean or not. So every stop gives another
/// boot. A logoff does too, which only costs a caller one more reading of its files. Any
/// failure of the registry (no profile loaded, access denied) is a system that can't tell.
#[cfg(windows)]
#[allow(
    clippy::disallowed_methods,
    reason = "the real implementation is where random bytes are drawn"
)]
fn read_boot() -> io::Result<Boot> {
    use winreg::enums::{HKEY_CURRENT_USER, KEY_CREATE_SUB_KEY, KEY_READ, REG_OPTION_VOLATILE};
    let registry = |err: io::Error| {
        io::Error::new(
            io::ErrorKind::Unsupported,
            format!("the registry of the current user keeps no boot: {err}"),
        )
    };
    // A lasting key, as any program's: a key made under a volatile one must be volatile too.
    let (urd, _) = winreg::RegKey::predef(HKEY_CURRENT_USER)
        .create_subkey_with_flags(r"Software\urd", KEY_READ | KEY_CREATE_SUB_KEY)
        .map_err(registry)?;
    if let Some(boot) = smallest_boot(&urd).map_err(registry)? {
        return Ok(boot);
    }
    // None yet: make one, whole the moment it exists, as its bytes are its name.
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(io::Error::from)?;
    let name = format!(r"boot\{}", uuid_text(bytes));
    urd.create_subkey_with_options_flags(name, REG_OPTION_VOLATILE, KEY_READ)
        .map_err(registry)?;
    // Two processes may each find none and each make one. Every reader takes the smallest
    // present: a process that looked before the other made its boot keeps its own, and every
    // later reader gets the smaller. So the worst is a process whose boot no later process
    // reads: to them its records look like another boot's, which costs one more reading of
    // the files. Two boots never both last, as no boot is made once one exists.
    smallest_boot(&urd)
        .map_err(registry)?
        .ok_or_else(|| registry(io::Error::from(io::ErrorKind::NotFound)))
}

/// The smallest of the boots under `urd\boot`, if there is one.
#[cfg(windows)]
fn smallest_boot(urd: &winreg::RegKey) -> io::Result<Option<Boot>> {
    let boots = match urd.open_subkey_with_flags("boot", winreg::enums::KEY_READ) {
        Ok(boots) => boots,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    smallest_named(boots.enum_keys_os_string())
}

/// The smallest of the boots that `names` name. A name that is not a boot's is not this
/// program's: it is left out.
#[cfg(any(windows, test))]
fn smallest_named(
    names: impl IntoIterator<Item = io::Result<OsString>>,
) -> io::Result<Option<Boot>> {
    let mut smallest: Option<[u8; 16]> = None;
    for name in names {
        let bytes = name?.to_str().and_then(parse_uuid);
        if let Some(bytes) = bytes.filter(|bytes| *bytes != [0; 16]) {
            smallest = Some(smallest.map_or(bytes, |kept| kept.min(bytes)));
        }
    }
    Ok(smallest.map(Boot::from_bytes))
}

/// `bytes` written as a UUID, in lowercase, as [`parse_uuid`] reads it back.
#[cfg(any(windows, test))]
fn uuid_text(bytes: [u8; 16]) -> String {
    use std::fmt::Write as _;
    let mut text = String::with_capacity(36);
    for (at, byte) in bytes.iter().enumerate() {
        if matches!(at, 4 | 6 | 8 | 10) {
            text.push('-');
        }
        // Writing to a `String` never fails.
        let _ = write!(text, "{byte:02x}");
    }
    text
}

/// No boot elsewhere.
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn read_boot() -> io::Result<Boot> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "this system keeps no identity of its boot that can be read",
    ))
}

/// The boot named by `text`, a UUID such as `6fd5a44b-35f4-4ad4-a9b9-6b9be13e1fe9`.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn boot_from_uuid(text: &str) -> io::Result<Boot> {
    if text.trim().is_empty() {
        // As macOS says before its kernel has drawn one: a later reading may give it, so
        // this is not a system that can't tell, which a process would keep for its life.
        return Err(io::Error::other("the system gives no boot yet"));
    }
    match parse_uuid(text) {
        Some(bytes) if bytes != [0; 16] => Ok(Boot::from_bytes(bytes)),
        // A constant, which a boot must never be.
        Some(_) => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the system gives the nil UUID for its boot",
        )),
        None => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("the system's boot is not a UUID: {text:?}"),
        )),
    }
}

/// The 16 bytes of the UUID written in `text`, in either case, with white space around it
/// such as the newline that ends a line.
#[cfg(any(target_os = "linux", target_os = "macos", windows, test))]
fn parse_uuid(text: &str) -> Option<[u8; 16]> {
    let text = text.trim().as_bytes();
    if text.len() != 36 {
        return None;
    }
    let mut digits = Vec::with_capacity(32);
    for (at, &c) in text.iter().enumerate() {
        if matches!(at, 8 | 13 | 18 | 23) {
            if c != b'-' {
                return None;
            }
        } else {
            digits.push(char::from(c).to_digit(16)?);
        }
    }
    let mut bytes = [0; 16];
    let (pairs, _) = digits.as_chunks::<2>();
    for (byte, [high, low]) in bytes.iter_mut().zip(pairs) {
        *byte = u8::try_from(high * 16 + low).ok()?;
    }
    Some(bytes)
}

/// The real file system.
#[derive(Clone, Copy, Debug, Default)]
pub struct RealFs;

/// A real open file.
#[derive(Debug)]
pub struct RealFile {
    #[allow(
        clippy::disallowed_types,
        reason = "the real implementation wraps std's file"
    )]
    file: std::fs::File,
}

#[allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "the real file system is where std::fs is called"
)]
impl Fs for RealFs {
    type File = RealFile;
    type Lock = RealLock;

    fn open(&self, path: &Path, options: &OpenOptions) -> io::Result<RealFile> {
        options.check()?;
        let mut builder = std::fs::OpenOptions::new();
        builder
            .read(options.read)
            .write(options.write)
            .create(options.create)
            .create_new(options.create_new)
            .truncate(options.truncate);
        #[cfg(unix)]
        if options.private {
            use std::os::unix::fs::OpenOptionsExt as _;
            builder.mode(0o600);
        }
        let file = builder.open(path)?;
        // Some systems open a directory for reading; refuse it everywhere.
        if file.metadata()?.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::IsADirectory,
                "a directory is not a file",
            ));
        }
        Ok(RealFile { file })
    }

    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        std::fs::create_dir_all(path)
    }

    fn read_dir(&self, path: &Path) -> io::Result<Vec<DirEntry>> {
        let mut entries = Vec::new();
        for entry in std::fs::read_dir(path)? {
            let entry = entry?;
            entries.push(DirEntry {
                name: entry.file_name(),
                kind: entry_kind(entry.file_type()?),
            });
        }
        entries.sort_unstable();
        Ok(entries)
    }

    fn read_dir_with_metadata(&self, path: &Path) -> io::Result<Vec<(OsString, Metadata)>> {
        let listed = std::fs::read_dir(path)?;
        #[cfg(windows)]
        {
            // The listing tells no id: each entry is opened, as `metadata` does.
            with_metadata(listed, std::fs::DirEntry::file_name, |entry| {
                windows_metadata(&entry.path())
            })
        }
        #[cfg(not(windows))]
        {
            // `fstatat` on the open directory, links not followed.
            with_metadata(listed, std::fs::DirEntry::file_name, |entry| {
                let found = entry.metadata()?;
                describe(&found, id_of(&found), file_system_of(&found))
            })
        }
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        std::fs::rename(from, to)
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        let removed = std::fs::remove_file(path);
        // Windows removes a link to a directory as a directory.
        #[cfg(windows)]
        if removed.is_err()
            && std::fs::symlink_metadata(path).is_ok_and(|found| {
                std::os::windows::fs::FileTypeExt::is_symlink_dir(&found.file_type())
            })
        {
            return std::fs::remove_dir(path);
        }
        removed
    }

    fn remove_dir(&self, path: &Path) -> io::Result<()> {
        // Windows would remove a link to a directory; Unix refuses it, as a link is not a
        // directory.
        #[cfg(windows)]
        if std::fs::symlink_metadata(path)?.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                "a symbolic link is not a directory",
            ));
        }
        std::fs::remove_dir(path)
    }

    fn sync_dir(&self, path: &Path) -> io::Result<()> {
        if !std::fs::metadata(path)?.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                "only a directory can be synced as one",
            ));
        }
        #[cfg(unix)]
        std::fs::File::open(path)?.sync_all()?;
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn copy_file(&self, from: &Path, to: &Path) -> io::Result<u64> {
        let source = self.open(from, &OpenOptions::read_only())?;
        let target = self.open(
            to,
            &OpenOptions {
                truncate: true,
                ..OpenOptions::create()
            },
        )?;
        // A file system that shares no blocks, or two file systems, refuse the clone, and
        // leave `to` as it was, empty: then a copy, which reports the errors that count.
        if rustix::fs::ioctl_ficlone(&target.file, &source.file).is_ok() {
            return target.file.metadata().map(|metadata| metadata.len());
        }
        io::copy(&mut &source.file, &mut &target.file)
    }

    fn sync_fs(&self, path: &Path) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        {
            // A directory opens for reading too.
            let opened = std::fs::File::open(path)?;
            rustix::fs::syncfs(&opened)?;
            Ok(())
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = path;
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "this system has no call that syncs a whole file system",
            ))
        }
    }

    fn metadata(&self, path: &Path) -> io::Result<Metadata> {
        #[cfg(windows)]
        {
            windows_metadata(path)
        }
        #[cfg(not(windows))]
        {
            let found = std::fs::symlink_metadata(path)?;
            describe(&found, id_of(&found), file_system_of(&found))
        }
    }

    fn read_link(&self, path: &Path) -> io::Result<PathBuf> {
        // Unix says `InvalidInput` for anything but a link, and Windows something else.
        if !std::fs::symlink_metadata(path)?.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a symbolic link",
            ));
        }
        std::fs::read_link(path)
    }

    fn symlink(&self, target: &Path, link: &Path) -> io::Result<()> {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link)
        }
        #[cfg(windows)]
        {
            // A link to a directory or to a file: decide by the target as it is now, seen
            // from the link's directory. A missing target gives a link to a file.
            let seen = match link.parent() {
                Some(dir) => dir.join(target),
                None => target.to_path_buf(),
            };
            let made = if std::fs::metadata(&seen).is_ok_and(|found| found.is_dir()) {
                std::os::windows::fs::symlink_dir(target, link)
            } else {
                std::os::windows::fs::symlink_file(target, link)
            };
            // Where a directory has the name, Windows says that access is denied.
            match made {
                Err(denied)
                    if denied.kind() == io::ErrorKind::PermissionDenied
                        && std::fs::symlink_metadata(link).is_ok() =>
                {
                    Err(io::Error::new(io::ErrorKind::AlreadyExists, denied))
                }
                made => made,
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (target, link);
            Err(io::ErrorKind::Unsupported.into())
        }
    }

    fn set_executable(&self, path: &Path, executable: bool) -> io::Result<()> {
        // Not followed: a link has no bit of its own here.
        let found = std::fs::symlink_metadata(path)?;
        if !found.file_type().is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "only a file has an executable bit",
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = found.permissions().mode() & 0o7777;
            let changed = with_execute(mode, executable);
            if changed != mode {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(changed))?;
            }
        }
        #[cfg(not(unix))]
        let _ = executable;
        Ok(())
    }

    fn make_dir_private(&self, path: &Path) -> io::Result<()> {
        // Not followed: a link is refused, whatever it leads to.
        let found = std::fs::symlink_metadata(path)?;
        if !found.file_type().is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "only a directory is made private",
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            if found.permissions().mode() & 0o7777 != 0o700 {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
            }
        }
        Ok(())
    }

    fn try_lock(&self, path: &Path, kind: LockKind) -> io::Result<Option<RealLock>> {
        // A file of its own for each lock: two locks on one open file would not exclude
        // each other.
        let RealFile { file } = self.open(path, &OpenOptions::create())?;
        let taken = match kind {
            LockKind::Shared => file.try_lock_shared(),
            LockKind::Exclusive => file.try_lock(),
        };
        match taken {
            Ok(()) => Ok(Some(RealLock { file })),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(error)) => Err(error),
        }
    }
}

/// A lock on a real file: the file stays open while the lock is held.
#[derive(Debug)]
pub struct RealLock {
    #[allow(
        clippy::disallowed_types,
        reason = "the real implementation wraps std's file"
    )]
    file: std::fs::File,
}

impl Drop for RealLock {
    #[allow(
        clippy::disallowed_methods,
        reason = "the real implementation is where files are unlocked"
    )]
    fn drop(&mut self) {
        // Closing the file releases the lock too, but Windows may take its time for that:
        // unlocking is at once. An error leaves the closing to release it.
        let _ = self.file.unlock();
    }
}

/// The entries that `listed` gives, each named by `name_of` and with what `describe` says
/// of it, sorted by name. An entry that `describe` finds gone was removed since it was
/// listed, and is left out; any other failure fails the whole.
fn with_metadata<T>(
    listed: impl IntoIterator<Item = io::Result<T>>,
    name_of: impl Fn(&T) -> OsString,
    describe: impl Fn(&T) -> io::Result<Metadata>,
) -> io::Result<Vec<(OsString, Metadata)>> {
    let mut entries = Vec::new();
    for entry in listed {
        let entry = entry?;
        match describe(&entry) {
            Ok(found) => entries.push((name_of(&entry), found)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    entries.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
    Ok(entries)
}

/// The permission bits `mode` with execute permission for everyone who may read
/// (`executable`), or for no one; the other bits as they were.
#[cfg(unix)]
fn with_execute(mode: u32, executable: bool) -> u32 {
    if executable {
        // Each read bit (0o444) moves two places down to the execute bit of its class.
        mode | ((mode & 0o444) >> 2)
    } else {
        mode & !0o111
    }
}

/// What `std` found, as a [`Metadata`], with the id `id`, on the file system `file_system`.
fn describe(
    found: &std::fs::Metadata,
    id: Option<FileId>,
    file_system: Option<FileSystemId>,
) -> io::Result<Metadata> {
    let kind = entry_kind(found.file_type());
    Ok(Metadata {
        kind,
        len: found.len(),
        modified: found.modified()?,
        executable: executable(found, kind),
        private: private(found, kind),
        id,
        file_system,
    })
}

/// The id of what `std` found, on Unix: its device and its inode.
#[cfg(unix)]
#[expect(
    clippy::unnecessary_wraps,
    reason = "the same as on the systems that give none"
)]
fn id_of(found: &std::fs::Metadata) -> Option<FileId> {
    use std::os::unix::fs::MetadataExt as _;
    Some(FileId::new(found.dev(), found.ino()))
}

/// The file system of what `std` found, on Unix: its device.
#[cfg(unix)]
#[expect(
    clippy::unnecessary_wraps,
    reason = "the same as on the systems that tell none"
)]
fn file_system_of(found: &std::fs::Metadata) -> Option<FileSystemId> {
    use std::os::unix::fs::MetadataExt as _;
    Some(FileSystemId::new(found.dev()))
}

/// None on systems that are neither Unix nor Windows.
#[cfg(not(any(unix, windows)))]
fn id_of(_found: &std::fs::Metadata) -> Option<FileId> {
    None
}

/// None on systems that are neither Unix nor Windows.
#[cfg(not(any(unix, windows)))]
fn file_system_of(_found: &std::fs::Metadata) -> Option<FileSystemId> {
    None
}

/// What is at `path` on Windows, its last name not followed, with its id.
///
/// `std` reads the rest of it the same way: it opens the entry itself, a link included,
/// without the right to read or write it. A file open without sharing, as the paging file,
/// or one that refuses even this, is read from its directory instead, which tells no id.
#[cfg(windows)]
#[allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "the real file system is where std::fs is called"
)]
fn windows_metadata(path: &Path) -> io::Result<Metadata> {
    use std::os::windows::fs::OpenOptionsExt as _;
    // FILE_FLAG_BACKUP_SEMANTICS, to open a directory, and FILE_FLAG_OPEN_REPARSE_POINT, to
    // open a link rather than its target.
    const FLAGS: u32 = 0x0200_0000 | 0x0020_0000;
    let opened = std::fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(FLAGS)
        .open(path);
    match opened {
        Ok(file) => {
            let (id, file_system) = windows_id(&file)?;
            describe(&file.metadata()?, id, file_system)
        }
        // ERROR_ACCESS_DENIED and ERROR_SHARING_VIOLATION.
        Err(err) if matches!(err.raw_os_error(), Some(5 | 32)) => {
            describe(&std::fs::symlink_metadata(path)?, None, None)
        }
        Err(err) => Err(err),
    }
}

/// The id of the open `file` on Windows, the serial number of its volume and its index, and
/// its file system, the volume.
#[cfg(windows)]
#[allow(
    clippy::disallowed_types,
    reason = "the real file system is where std::fs is called"
)]
fn windows_id(file: &std::fs::File) -> io::Result<(Option<FileId>, Option<FileSystemId>)> {
    let found = winapi_util::file::information(file)?;
    let volume = found.volume_serial_number();
    let id = match found.file_index() {
        // No index; or, from ReFS, one that does not fit in 64 bits.
        0 | u64::MAX => None,
        index => Some(FileId::new(volume, index)),
    };
    Ok((id, Some(FileSystemId::new(volume))))
}

fn entry_kind(kind: std::fs::FileType) -> EntryKind {
    if kind.is_file() {
        EntryKind::File
    } else if kind.is_dir() {
        EntryKind::Dir
    } else if kind.is_symlink() {
        EntryKind::Symlink
    } else {
        EntryKind::Other
    }
}

/// Whether the owner may execute a file, on Unix.
#[cfg(unix)]
fn executable(found: &std::fs::Metadata, kind: EntryKind) -> Option<bool> {
    use std::os::unix::fs::PermissionsExt as _;
    (kind == EntryKind::File).then(|| found.permissions().mode() & 0o100 != 0)
}

/// Never known elsewhere: Windows keeps no such bit.
#[cfg(not(unix))]
fn executable(_found: &std::fs::Metadata, _kind: EntryKind) -> Option<bool> {
    None
}

/// Whether a directory is private, on Unix: its mode gives nothing to its group and to the
/// others.
#[cfg(unix)]
#[allow(
    clippy::verbose_bit_mask,
    reason = "the bits of the group and of the others, as a mode is written"
)]
fn private(found: &std::fs::Metadata, kind: EntryKind) -> Option<bool> {
    use std::os::unix::fs::PermissionsExt as _;
    (kind == EntryKind::Dir).then(|| found.permissions().mode() & 0o077 == 0)
}

/// Never known elsewhere: Windows keeps no such mode.
#[cfg(not(unix))]
fn private(_found: &std::fs::Metadata, _kind: EntryKind) -> Option<bool> {
    None
}

impl crate::File for RealFile {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        #[cfg(unix)]
        {
            std::os::unix::fs::FileExt::read_at(&self.file, buf, offset)
        }
        #[cfg(windows)]
        {
            std::os::windows::fs::FileExt::seek_read(&self.file, buf, offset)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (buf, offset);
            Err(io::ErrorKind::Unsupported.into())
        }
    }

    fn write_all_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        #[cfg(unix)]
        {
            std::os::unix::fs::FileExt::write_all_at(&self.file, buf, offset)
        }
        #[cfg(windows)]
        {
            let (mut buf, mut offset) = (buf, offset);
            while !buf.is_empty() {
                match std::os::windows::fs::FileExt::seek_write(&self.file, buf, offset) {
                    Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                    Ok(n) => {
                        buf = &buf[n..];
                        offset += n as u64;
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => return Err(e),
                }
            }
            Ok(())
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (buf, offset);
            Err(io::ErrorKind::Unsupported.into())
        }
    }

    fn len(&self) -> io::Result<u64> {
        Ok(self.file.metadata()?.len())
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        self.file.set_len(len)
    }

    fn sync_data(&self) -> io::Result<()> {
        self.file.sync_data()
    }

    fn metadata(&self) -> io::Result<Metadata> {
        let found = self.file.metadata()?;
        #[cfg(windows)]
        let (id, file_system) = windows_id(&self.file)?;
        #[cfg(not(windows))]
        let (id, file_system) = (id_of(&found), file_system_of(&found));
        describe(&found, id, file_system)
    }
}

/// The connections a listening socket of [`RealNet`] holds before they are accepted, as the
/// system allows (on Linux, at most `net.core.somaxconn`, 4,096 by default). Many clients
/// connecting at once wait there for the server to take them in. Past it, Linux drops the
/// handshakes it cannot queue, and answers some connections the client had already taken
/// as made with a reset: with the 128 that the standard library and tokio give, a thousand
/// clients connecting at once see some of their first calls cut.
const LISTEN_BACKLOG: u32 = 4096;

/// A socket listening on `address`, with a queue of [`LISTEN_BACKLOG`].
#[allow(
    clippy::disallowed_types,
    reason = "the real network is where tokio's TCP is called"
)]
fn listen(address: SocketAddr) -> io::Result<RealListener> {
    let socket = match address {
        SocketAddr::V4(_) => tokio::net::TcpSocket::new_v4()?,
        SocketAddr::V6(_) => tokio::net::TcpSocket::new_v6()?,
    };
    // As tokio binds: a port a server just left is bound again at once, but not on Windows,
    // where that would let another program take over a port in use.
    #[cfg(not(windows))]
    socket.set_reuseaddr(true)?;
    socket.bind(address)?;
    let inner = socket.listen(LISTEN_BACKLOG)?;
    Ok(RealListener { inner })
}

/// The real network: tokio's TCP.
#[derive(Clone, Debug)]
pub struct RealNet {
    listen_ip: IpAddr,
}

/// A real listening socket.
#[derive(Debug)]
pub struct RealListener {
    #[allow(
        clippy::disallowed_types,
        reason = "the real implementation wraps tokio's TCP"
    )]
    inner: tokio::net::TcpListener,
}

impl RealListener {
    /// The address and port it listens on.
    ///
    /// # Errors
    ///
    /// If the system fails.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }
}

#[allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "the real network is where tokio's TCP is called"
)]
impl Net for RealNet {
    type Listener = RealListener;
    type Stream = tokio::net::TcpStream;

    fn bind(&self, port: u16) -> impl Future<Output = io::Result<RealListener>> + Send {
        // A bind does not wait.
        std::future::ready(listen(SocketAddr::new(self.listen_ip, port)))
    }

    async fn connect(&self, host: &str, port: u16) -> io::Result<tokio::net::TcpStream> {
        let stream = tokio::net::TcpStream::connect((host, port)).await?;
        // Messages are small requests and answers: send them at once.
        stream.set_nodelay(true)?;
        Ok(stream)
    }
}

#[allow(
    clippy::disallowed_types,
    reason = "the real network is where tokio's TCP is called"
)]
impl Listener for RealListener {
    type Stream = tokio::net::TcpStream;

    async fn accept(&self) -> io::Result<(tokio::net::TcpStream, SocketAddr)> {
        let (stream, peer) = self.inner.accept().await?;
        stream.set_nodelay(true)?;
        Ok((stream, peer))
    }

    fn local_port(&self) -> io::Result<u16> {
        Ok(self.inner.local_addr()?.port())
    }
}

#[cfg(test)]
mod boot_tests {
    use super::*;

    fn boot(byte: u8) -> Boot {
        Boot::from_bytes([byte; 16])
    }

    #[test]
    fn a_boot_is_kept_and_a_failed_reading_is_not() {
        let known = OnceLock::new();
        let failed = remembered(&known, || Err(io::Error::other("cut short")));
        assert_eq!(failed.unwrap_err().kind(), io::ErrorKind::Other);
        assert_eq!(
            remembered(&known, || Ok(boot(1))).unwrap(),
            boot(1),
            "read again"
        );
        let kept = remembered(&known, || Err(io::Error::other("never read")));
        assert_eq!(kept.unwrap(), boot(1), "kept");
        assert_eq!(remembered(&known, || Ok(boot(2))).unwrap(), boot(1), "kept");
    }

    #[test]
    fn the_name_of_a_boot_reads_back_as_its_bytes() {
        for bytes in [[0x6f; 16], [0; 16], [0xff; 16], *b"0123456789abcdef"] {
            let name = uuid_text(bytes);
            assert_eq!(name.len(), 36, "{name}");
            assert_eq!(parse_uuid(&name), Some(bytes), "{name}");
        }
        assert_eq!(
            uuid_text(*b"0123456789abcdef"),
            "30313233-3435-3637-3839-616263646566"
        );
    }

    #[test]
    fn every_reader_takes_the_smallest_boot_and_nothing_else() {
        use std::ffi::OsString;
        let names = |names: &[&str]| -> Vec<io::Result<OsString>> {
            names.iter().map(|name| Ok(OsString::from(name))).collect()
        };
        let (small, large) = (uuid_text([0x11; 16]), uuid_text([0x22; 16]));
        let found = smallest_named(names(&[
            &large,
            "not a boot",
            &small.to_uppercase(),
            "00000000-0000-0000-0000-000000000000",
        ]));
        assert_eq!(found.unwrap(), Some(boot(0x11)));
        assert_eq!(smallest_named(names(&["not a boot"])).unwrap(), None);
        assert_eq!(smallest_named(names(&[])).unwrap(), None);
        let failed = smallest_named([Ok(OsString::from(&small)), Err(io::Error::other("cut"))]);
        assert_eq!(failed.unwrap_err().kind(), io::ErrorKind::Other);
    }

    #[test]
    fn a_system_that_cannot_tell_is_kept_with_its_reason() {
        let known = OnceLock::new();
        let unsupported = || Err(io::Error::new(io::ErrorKind::Unsupported, "no boot here"));
        let first = remembered(&known, unsupported).unwrap_err();
        let kept = remembered(&known, || Ok(boot(1))).unwrap_err();
        for err in [first, kept] {
            assert_eq!(err.kind(), io::ErrorKind::Unsupported);
            assert_eq!(err.to_string(), "no boot here");
        }
    }
}

#[cfg(test)]
mod listing_tests {
    use std::time::UNIX_EPOCH;

    use super::*;

    fn file(len: u64) -> Metadata {
        Metadata {
            kind: EntryKind::File,
            len,
            modified: UNIX_EPOCH,
            executable: None,
            private: None,
            id: None,
            file_system: None,
        }
    }

    /// The names of `listed`, each described as a file of its length, but those that
    /// `gone` names, removed meanwhile, and `broken`, which the system fails to tell.
    fn listing(
        listed: &[&str],
        gone: &[&str],
        broken: &[&str],
    ) -> io::Result<Vec<(OsString, Metadata)>> {
        let entries = listed.iter().map(|name| Ok(OsString::from(name)));
        with_metadata(entries, OsString::clone, |name| {
            let text = name.to_str().unwrap_or_default();
            if gone.contains(&text) {
                Err(io::Error::from(io::ErrorKind::NotFound))
            } else if broken.contains(&text) {
                Err(io::Error::from(io::ErrorKind::PermissionDenied))
            } else {
                Ok(file(text.len() as u64))
            }
        })
    }

    #[test]
    fn entries_are_sorted_and_those_gone_since_the_listing_left_out() {
        let found = listing(&["ccc", "a", "bb"], &[], &[]).unwrap();
        let expected =
            [("a", 1), ("bb", 2), ("ccc", 3)].map(|(name, len)| (OsString::from(name), file(len)));
        assert_eq!(found, expected);
        let found = listing(&["ccc", "a", "bb"], &["bb"], &[]).unwrap();
        assert_eq!(found, [expected[0].clone(), expected[2].clone()]);
        assert_eq!(listing(&["a"], &["a"], &[]).unwrap(), []);
    }

    #[test]
    fn any_other_failure_fails_the_whole_listing() {
        let error = listing(&["a", "bb", "ccc"], &["a"], &["ccc"]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        let entries = [Ok(OsString::from("a")), Err(io::Error::other("cut"))];
        let error = with_metadata(entries, OsString::clone, |_| Ok(file(0))).unwrap_err();
        assert_eq!(error.to_string(), "cut");
    }
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    /// The permission bits of the file at `path`, which [`Metadata`] doesn't show.
    #[allow(
        clippy::disallowed_methods,
        reason = "the test reads the permission bits that Env doesn't show"
    )]
    fn mode(path: &Path) -> u32 {
        std::fs::symlink_metadata(path)
            .unwrap()
            .permissions()
            .mode()
            & 0o7777
    }

    #[allow(
        clippy::disallowed_methods,
        reason = "the test sets the permission bits that Env doesn't set"
    )]
    fn set_mode(path: &Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn a_boot_is_read_from_a_uuid_and_nothing_else() {
        let bytes = [
            0x6f, 0xd5, 0xa4, 0x4b, 0x35, 0xf4, 0x4a, 0xd4, 0xa9, 0xb9, 0x6b, 0x9b, 0xe1, 0x3e,
            0x1f, 0xe9,
        ];
        for text in [
            "6fd5a44b-35f4-4ad4-a9b9-6b9be13e1fe9",
            "6fd5a44b-35f4-4ad4-a9b9-6b9be13e1fe9\n",
            " 6FD5A44B-35F4-4AD4-A9B9-6B9BE13E1FE9 ",
        ] {
            assert_eq!(parse_uuid(text), Some(bytes), "{text:?}");
            assert_eq!(boot_from_uuid(text).unwrap().to_bytes(), bytes);
        }
        for text in [
            "6fd5a44b35f44ad4a9b96b9be13e1fe9",
            "6fd5a44b-35f4-4ad4-a9b9-6b9be13e1fe",
            "6fd5a44b-35f4-4ad4-a9b9-6b9be13e1fe99",
            "6fd5a44b-35f4-4ad4-a9b9-6b9be13e1fg9",
            "6fd5a44b-35f44-ad4-a9b9-6b9be13e1fe9",
            "6fd5a44b-35f4-4ad4-a9b9+6b9be13e1fe9",
            "6fd5a44b-35f4-4ad4-a9b9-6b9be13e1f\u{e9}",
        ] {
            assert_eq!(parse_uuid(text), None, "{text:?}");
            let err = boot_from_uuid(text).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{text:?}");
        }
        // A constant: the system can't tell.
        let err = boot_from_uuid("00000000-0000-0000-0000-000000000000").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
        // Nothing yet: a later reading may give it, so this is not a system that can't tell,
        // and it is not kept as one.
        for text in ["", "\n"] {
            let err = boot_from_uuid(text).unwrap_err();
            assert_ne!(err.kind(), io::ErrorKind::Unsupported, "{text:?}");
            let known = OnceLock::new();
            remembered(&known, || boot_from_uuid(text)).unwrap_err();
            let later = Boot::from_bytes(bytes);
            assert_eq!(remembered(&known, || Ok(later)).unwrap(), later, "{text:?}");
        }
    }

    #[test]
    fn set_executable_changes_the_execute_bits_and_nothing_else() {
        let env = RealEnv::new();
        let fs = env.fs();
        let name = format!("urd-env-modes-{:016x}", env.random_u64().unwrap());
        let dir = std::env::temp_dir().join(name);
        fs.create_dir_all(&dir).unwrap();
        let path = dir.join("file");
        drop(fs.open(&path, &OpenOptions::create_new()).unwrap());

        // The mode before, with the bit set, and with it cleared.
        for (before, with, without) in [
            (0o644, 0o755, 0o644),
            (0o640, 0o750, 0o640),
            (0o604, 0o705, 0o604),
            (0o664, 0o775, 0o664),
            (0o600, 0o700, 0o600),
            (0o200, 0o200, 0o200),
            (0o711, 0o711, 0o600),
            (0o4755, 0o4755, 0o4644),
        ] {
            set_mode(&path, before);
            fs.set_executable(&path, true).unwrap();
            assert_eq!(mode(&path), with, "{before:o}, set");
            set_mode(&path, before);
            fs.set_executable(&path, false).unwrap();
            assert_eq!(mode(&path), without, "{before:o}, cleared");
        }

        // The owner's bit alone says whether the file is executable.
        for (mode, executable) in [(0o654, false), (0o744, true), (0o611, false)] {
            set_mode(&path, mode);
            let found = fs.metadata(&path).unwrap().executable;
            assert_eq!(found, Some(executable), "{mode:o}");
        }

        fs.remove_file(&path).unwrap();
        fs.remove_dir(&dir).unwrap();
    }

    #[test]
    fn a_directory_made_private_has_mode_0700_whatever_it_had() {
        let env = RealEnv::new();
        let fs = env.fs();
        let name = format!("urd-env-private-{:016x}", env.random_u64().unwrap());
        let dir = std::env::temp_dir().join(name);
        let inner = dir.join("inner");
        fs.create_dir_all(&inner).unwrap();

        for before in [0o755, 0o750, 0o711, 0o777, 0o2775, 0o1777, 0o700, 0o500] {
            set_mode(&inner, before);
            fs.make_dir_private(&inner).unwrap();
            assert_eq!(mode(&inner), 0o700, "{before:o}");
            assert_eq!(
                fs.metadata(&inner).unwrap().private,
                Some(true),
                "{before:o}"
            );
        }
        // Private is nothing for the group and the others, whatever the owner may do.
        for (mode, private) in [
            (0o755, false),
            (0o700, true),
            (0o710, false),
            (0o701, false),
            (0o500, true),
        ] {
            set_mode(&inner, mode);
            assert_eq!(
                fs.metadata(&inner).unwrap().private,
                Some(private),
                "{mode:o}"
            );
        }
        set_mode(&inner, 0o755);
        fs.remove_dir(&inner).unwrap();
        fs.remove_dir(&dir).unwrap();
    }
}
