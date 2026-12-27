//! The real system: the calls of [`System`] made with `rustix` on Linux 5.8 or later (the
//! new mount API, `openat2`, the mount id and mount-root attribute of `statx`).
//!
//! Every call that names an object takes the descriptor the checks looked at: a folder is
//! opened one component at a time beneath the one before it, a mount is made on the
//! descriptor of its folder (`MOVE_MOUNT_T_EMPTY_PATH`) and undone through the descriptor of
//! its root. The only paths resolved again are the helper's own, under `/proc/self` and
//! `/dev`, which no user can change.

#![allow(
    unsafe_code,
    reason = "the two ioctls of /dev/fuse that register and unregister a backing file, each \
              with the argument the kernel's header gives it"
)]

use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use rustix::fs::{
    AtFlags, CWD, FileType as RawType, Mode, OFlags, ResolveFlags, StatxFlags, fstat, fstatfs,
    fstatvfs, openat, openat2, renameat, statx,
};
use rustix::io::Errno as Raw;
use rustix::ioctl::{Ioctl, IoctlOutput, Opcode, Setter, ioctl, opcode};
use rustix::mount::{
    FsMountFlags, FsOpenFlags, MountAttrFlags, MountFlags, MoveMountFlags, OpenTreeFlags,
    UnmountFlags, fsconfig_create, fsconfig_set_flag, fsconfig_set_string, fsmount, fsopen,
    mount_remount, move_mount, open_tree, unmount,
};

use crate::mountinfo::{self, MountEntry};
use crate::netstat;
use crate::policy::{
    Errno, FileType, Filesystem, Ident, LOCAL_FILESYSTEMS, Listener, Stat, System,
};

/// `PROC_SUPER_MAGIC`: the kernel's tables are read only from procfs.
const PROC_SUPER_MAGIC: u64 = 0x9fa0;
/// `/dev/fuse`'s device number: `10:229`.
const FUSE_DEVICE: (u32, u32) = (10, 229);
/// The most bytes read from a table of the kernel or from the state file.
const MAX_TABLE: usize = 64 << 20;
/// The state file, in the state folder.
const STATE_FILE: &str = "mounts";
/// The state file being written, renamed over [`STATE_FILE`] once whole.
const STATE_NEW: &str = "mounts.new";
/// `ST_NOSYMFOLLOW` of `statfs`'s flags (Linux 5.10), which `rustix` doesn't name.
const ST_NOSYMFOLLOW: u64 = 0x2000;

/// The ioctls' group (`FUSE_DEV_IOC_MAGIC`).
const MAGIC: u8 = 229;
/// `struct fuse_backing_map`'s size: `int32_t fd; uint32_t flags; uint64_t padding`.
const BACKING_MAP_SIZE: usize = 16;
/// `FUSE_DEV_IOC_BACKING_OPEN`: `_IOW(229, 1, struct fuse_backing_map)`.
const IOC_BACKING_OPEN: Opcode = opcode::write::<[u8; BACKING_MAP_SIZE]>(MAGIC, 1);
/// `FUSE_DEV_IOC_BACKING_CLOSE`: `_IOW(229, 2, uint32_t)`.
const IOC_BACKING_CLOSE: Opcode = opcode::write::<u32>(MAGIC, 2);

/// `openat2`'s resolution for every path the helper opens: no link of any kind, nothing
/// outside the folder it starts from.
fn strict() -> ResolveFlags {
    ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS | ResolveFlags::BENEATH
}

fn errno(e: Raw) -> Errno {
    Errno(e.raw_os_error())
}

/// Retries a call the kernel interrupted.
fn retry<T>(mut call: impl FnMut() -> rustix::io::Result<T>) -> Result<T, Errno> {
    loop {
        match call() {
            Err(Raw::INTR) => {}
            other => return other.map_err(errno),
        }
    }
}

/// The path of the helper's own descriptor `fd` under `/proc/self/fd`, which the calls of
/// the old mount API take: resolving it lands on the descriptor's object itself.
fn proc_fd(fd: BorrowedFd<'_>) -> String {
    format!("/proc/self/fd/{}", fd.as_raw_fd())
}

/// Reads all of `fd`, at most [`MAX_TABLE`] bytes (`EIO` beyond).
fn read_all(fd: &OwnedFd) -> Result<Vec<u8>, Errno> {
    let mut out = Vec::new();
    let mut buf = vec![0u8; 64 << 10];
    loop {
        let n = retry(|| rustix::io::read(fd, &mut buf))?;
        if n == 0 {
            return Ok(out);
        }
        if out.len() + n > MAX_TABLE {
            return Err(Errno::IO);
        }
        out.extend_from_slice(buf.get(..n).unwrap_or_default());
    }
}

/// Writes all of `bytes` to `fd`.
fn write_all(fd: &OwnedFd, mut bytes: &[u8]) -> Result<(), Errno> {
    while !bytes.is_empty() {
        let n = retry(|| rustix::io::write(fd, bytes))?;
        if n == 0 {
            return Err(Errno::IO);
        }
        bytes = bytes.get(n..).unwrap_or_default();
    }
    Ok(())
}

/// The system the helper runs on.
pub struct LinuxSystem {
    root: OwnedFd,
    state_dir: Option<OwnedFd>,
}

impl LinuxSystem {
    /// The system, keeping the state file in `state_dir` if given: a folder owned by this
    /// process's user, which no one else may write, reached without links.
    ///
    /// # Errors
    ///
    /// If `/` can't be opened, or `state_dir` is not such a folder.
    pub fn new(state_dir: Option<&Path>) -> io::Result<LinuxSystem> {
        let root = openat(
            CWD,
            "/",
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        let state_dir = match state_dir {
            None => None,
            Some(path) => Some(open_state_dir(&root, path)?),
        };
        Ok(LinuxSystem { root, state_dir })
    }

    /// Opens `rel`, beneath `/`, for reading: one of the kernel's tables under `/proc`,
    /// which must be procfs. `Ok(None)` if it doesn't exist.
    fn read_proc(&self, rel: &str) -> Result<Option<Vec<u8>>, Errno> {
        // `/proc/self` and `/proc/net` are links that procfs keeps: followed, but checked
        // to lead to procfs.
        let fd = match retry(|| {
            openat(
                &self.root,
                rel,
                OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
                Mode::empty(),
            )
        }) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => return Ok(None),
            Err(e) => return Err(e),
        };
        let fs = fstatfs(&fd).map_err(errno)?;
        // `f_type`'s width and sign differ between architectures.
        if i128::from(fs.f_type) != i128::from(PROC_SUPER_MAGIC) {
            return Err(Errno::IO);
        }
        read_all(&fd).map(Some)
    }

    fn state_dir(&self) -> Option<&OwnedFd> {
        self.state_dir.as_ref()
    }
}

/// Opens the state folder `path` and checks it is the helper's alone.
fn open_state_dir(root: &OwnedFd, path: &Path) -> io::Result<OwnedFd> {
    let bytes = path.as_os_str().as_bytes();
    let Some(rel) = bytes.strip_prefix(b"/") else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the state folder must be an absolute path",
        ));
    };
    let fd = if rel.is_empty() {
        rustix::io::fcntl_dupfd_cloexec(root, 0)?
    } else {
        openat2(
            root,
            rel,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
            strict(),
        )?
    };
    let st = fstat(&fd)?;
    let euid = rustix::process::geteuid().as_raw();
    if RawType::from_raw_mode(st.st_mode) != RawType::Directory
        || st.st_uid != euid
        || st.st_mode & 0o022 != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "the state folder {} must be a folder of uid {euid} that no one else may write",
                path.display()
            ),
        ));
    }
    Ok(fd)
}

impl System for LinuxSystem {
    type Fd = OwnedFd;

    fn open_root(&self) -> Result<OwnedFd, Errno> {
        rustix::io::fcntl_dupfd_cloexec(&self.root, 0).map_err(errno)
    }

    fn open_child(&self, dir: &OwnedFd, name: &[u8]) -> Result<OwnedFd, Errno> {
        if name.is_empty() || name == b"." || name == b".." || name.contains(&b'/') {
            return Err(Errno::INVAL);
        }
        // Without `O_NOFOLLOW`, `RESOLVE_NO_SYMLINKS` refuses a link as the last component
        // too (`ELOOP`), rather than open the link itself. Without `O_DIRECTORY`, an
        // automount point is not triggered (a mount the system would make on demand, maybe
        // from a server that doesn't answer): it is opened as it is, on its autofs mount,
        // which the walk then refuses. A component that is not a folder is opened too: the
        // next component's lookup (`ENOTDIR`) or the last one's type tells.
        retry(|| {
            openat2(
                dir,
                name,
                OFlags::PATH | OFlags::CLOEXEC,
                Mode::empty(),
                strict(),
            )
        })
    }

    fn identify(&self, fd: &OwnedFd) -> Result<Ident, Errno> {
        // No attribute asked and no sync: the filesystem isn't asked anything (a FUSE mount
        // of another user answers this much even to root).
        let st = retry(|| {
            statx(
                fd,
                "",
                AtFlags::EMPTY_PATH | AtFlags::STATX_DONT_SYNC,
                StatxFlags::empty(),
            )
        })?;
        if st.stx_mask & StatxFlags::MNT_ID.bits() == 0
            || !st
                .stx_attributes_mask
                .contains(rustix::fs::StatxAttributes::MOUNT_ROOT)
        {
            // Before Linux 5.8.
            return Err(Errno::NOSYS);
        }
        Ok(Ident {
            mnt_id: st.stx_mnt_id,
            dev: (st.stx_dev_major, st.stx_dev_minor),
            mount_root: st
                .stx_attributes
                .contains(rustix::fs::StatxAttributes::MOUNT_ROOT),
        })
    }

    fn stat(&self, fd: &OwnedFd) -> Result<Stat, Errno> {
        let want = StatxFlags::TYPE | StatxFlags::MODE | StatxFlags::UID;
        let st = retry(|| statx(fd, "", AtFlags::EMPTY_PATH | AtFlags::STATX_DONT_SYNC, want))?;
        if st.stx_mask & want.bits() != want.bits() {
            return Err(Errno::IO);
        }
        let mode = u32::from(st.stx_mode);
        let kind = match RawType::from_raw_mode(mode) {
            RawType::Directory => FileType::Dir,
            RawType::RegularFile => FileType::File,
            _ => FileType::Other,
        };
        Ok(Stat {
            kind,
            uid: st.stx_uid,
            mode: mode & 0o7777,
        })
    }

    fn mounts(&self) -> Result<Vec<MountEntry>, Errno> {
        let text = self.read_proc("proc/self/mountinfo")?.ok_or(Errno::IO)?;
        mountinfo::parse(&text).map_err(|_| Errno::IO)
    }

    fn filesystem(&self, fd: &OwnedFd) -> Result<Filesystem, Errno> {
        let st = retry(|| fstatfs(fd))?;
        #[allow(
            clippy::cast_sign_loss,
            clippy::cast_possible_truncation,
            reason = "f_type is a 32-bit magic number, whatever the width of its field"
        )]
        let magic = st.f_type as u32;
        Ok(match local_by_magic(magic) {
            Some(name) => Filesystem::Local(name),
            None => Filesystem::Other(format!("a filesystem of magic {magic:#x}")),
        })
    }

    fn listeners(&self, port: u16) -> Result<Vec<Listener>, Errno> {
        let mut sockets = Vec::new();
        for (table, v6) in [("proc/net/tcp", false), ("proc/net/tcp6", true)] {
            // A kernel without IPv6 has no `tcp6`.
            if let Some(text) = self.read_proc(table)? {
                sockets.extend(netstat::parse(&text, v6).map_err(|_| Errno::IO)?);
            }
        }
        Ok(netstat::listeners(&sockets, port))
    }

    fn mount_fuse(
        &self,
        at: &OwnedFd,
        uid: u32,
        gid: u32,
        allow_other: bool,
    ) -> Result<(OwnedFd, OwnedFd), Errno> {
        let device = retry(|| {
            openat2(
                &self.root,
                "dev/fuse",
                OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOCTTY,
                Mode::empty(),
                strict(),
            )
        })?;
        let st = fstat(&device).map_err(errno)?;
        if RawType::from_raw_mode(st.st_mode) != RawType::CharacterDevice
            || (rustix::fs::major(st.st_rdev), rustix::fs::minor(st.st_rdev)) != FUSE_DEVICE
        {
            return Err(Errno(19)); // ENODEV
        }
        let fs = fsopen("fuse", FsOpenFlags::FSOPEN_CLOEXEC).map_err(errno)?;
        let fd = device.as_raw_fd().to_string();
        let (uid, gid) = (uid.to_string(), gid.to_string());
        for (key, value) in [
            ("source", "urd"),
            ("subtype", "urd"),
            ("fd", fd.as_str()),
            ("rootmode", "40000"),
            ("user_id", uid.as_str()),
            ("group_id", gid.as_str()),
        ] {
            fsconfig_set_string(&fs, key, value).map_err(errno)?;
        }
        fsconfig_set_flag(&fs, "default_permissions").map_err(errno)?;
        if allow_other {
            fsconfig_set_flag(&fs, "allow_other").map_err(errno)?;
        }
        fsconfig_create(&fs).map_err(errno)?;
        let root = attach(&fs, at)?;
        Ok((device, root))
    }

    fn mount_nfs(&self, at: &OwnedFd, port: u16) -> Result<OwnedFd, Errno> {
        let fs = fsopen("nfs", FsOpenFlags::FSOPEN_CLOEXEC).map_err(errno)?;
        let port = port.to_string();
        for (key, value) in [
            ("source", "127.0.0.1:/"),
            ("addr", "127.0.0.1"),
            ("mountaddr", "127.0.0.1"),
            ("vers", "3"),
            ("proto", "tcp"),
            ("port", port.as_str()),
            ("mountvers", "3"),
            ("mountproto", "tcp"),
            ("mountport", port.as_str()),
            ("rsize", "1048576"),
            ("wsize", "1048576"),
            ("sec", "sys"),
        ] {
            fsconfig_set_string(&fs, key, value).map_err(errno)?;
        }
        // Not `noresvport`: the kernel connects from a reserved port (below 1024, which only
        // root binds), so that the user's server can refuse every connection that isn't the
        // kernel's or root's, as Urd's does.
        for flag in ["hard", "nolock", "nosharecache"] {
            fsconfig_set_flag(&fs, flag).map_err(errno)?;
        }
        // The kernel asks the server for its root here.
        retry(|| fsconfig_create(&fs))?;
        attach(&fs, at)
    }

    fn bind(&self, source: &OwnedFd, target: &OwnedFd) -> Result<OwnedFd, Errno> {
        // A copy of the source's mount at the source folder, without the mounts under it.
        let tree = open_tree(
            source,
            "",
            OpenTreeFlags::OPEN_TREE_CLONE
                | OpenTreeFlags::OPEN_TREE_CLOEXEC
                | OpenTreeFlags::AT_EMPTY_PATH,
        )
        .map_err(errno)?;
        let kept = fstatvfs(&tree).map_err(errno)?.f_flag;
        move_mount(
            &tree,
            "",
            target,
            "",
            MoveMountFlags::MOVE_MOUNT_F_EMPTY_PATH | MoveMountFlags::MOVE_MOUNT_T_EMPTY_PATH,
        )
        .map_err(errno)?;
        // `nosuid` and `nodev`, keeping what the source's mount had (read-only, no exec, no
        // links; the access times stay as they are when none is given).
        let mut flags = MountFlags::BIND | MountFlags::NOSUID | MountFlags::NODEV;
        if kept.contains(rustix::fs::StatVfsMountFlags::RDONLY) {
            flags |= MountFlags::RDONLY;
        }
        if kept.contains(rustix::fs::StatVfsMountFlags::NOEXEC) {
            flags |= MountFlags::NOEXEC;
        }
        if kept.bits() & ST_NOSYMFOLLOW != 0 {
            flags |= MountFlags::NOSYMFOLLOW;
        }
        if let Err(e) = mount_remount(proc_fd(tree.as_fd()).as_str(), flags, "") {
            let _ = self.detach(&tree);
            return Err(errno(e));
        }
        Ok(tree)
    }

    fn detach(&self, root: &OwnedFd) -> Result<(), Errno> {
        retry(|| unmount(proc_fd(root.as_fd()).as_str(), UnmountFlags::DETACH))
    }

    fn backing_open(&self, device: &OwnedFd, file: &OwnedFd) -> Result<u32, Errno> {
        let mut map = [0u8; BACKING_MAP_SIZE];
        map[..4].copy_from_slice(&file.as_raw_fd().to_ne_bytes());
        // SAFETY: see the `Ioctl` implementation; `file` is open for the length of the
        // call, and the kernel takes its own reference to it.
        unsafe { ioctl(device, BackingOpen { map }) }.map_err(errno)
    }

    fn backing_close(&self, device: &OwnedFd, id: u32) -> Result<(), Errno> {
        // SAFETY: FUSE_DEV_IOC_BACKING_CLOSE reads one uint32_t, the backing id, from the
        // pointer the setter passes; it writes nothing back.
        unsafe { ioctl(device, Setter::<IOC_BACKING_CLOSE, u32>::new(id)) }.map_err(errno)
    }

    fn load_state(&self) -> Result<Option<Vec<u8>>, Errno> {
        let Some(dir) = self.state_dir() else {
            return Ok(None);
        };
        let fd = match retry(|| {
            openat2(
                dir,
                STATE_FILE,
                OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
                Mode::empty(),
                strict(),
            )
        }) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => return Ok(None),
            Err(e) => return Err(e),
        };
        read_all(&fd).map(Some)
    }

    fn save_state(&self, bytes: &[u8]) -> Result<(), Errno> {
        let Some(dir) = self.state_dir() else {
            return Ok(());
        };
        let fd = retry(|| {
            openat2(
                dir,
                STATE_NEW,
                OFlags::WRONLY
                    | OFlags::CREATE
                    | OFlags::TRUNC
                    | OFlags::CLOEXEC
                    | OFlags::NOFOLLOW,
                Mode::from_raw_mode(0o600),
                strict(),
            )
        })?;
        write_all(&fd, bytes)?;
        drop(fd);
        renameat(dir, STATE_NEW, dir, STATE_FILE).map_err(errno)
    }
}

/// Makes the mount of the filesystem context `fs` (`nosuid`, `nodev`) and attaches it on
/// the folder `at`; gives its root.
fn attach(fs: &OwnedFd, at: &OwnedFd) -> Result<OwnedFd, Errno> {
    let mnt = fsmount(
        fs,
        FsMountFlags::FSMOUNT_CLOEXEC,
        MountAttrFlags::MOUNT_ATTR_NOSUID | MountAttrFlags::MOUNT_ATTR_NODEV,
    )
    .map_err(errno)?;
    move_mount(
        &mnt,
        "",
        at,
        "",
        MoveMountFlags::MOVE_MOUNT_F_EMPTY_PATH | MoveMountFlags::MOVE_MOUNT_T_EMPTY_PATH,
    )
    .map_err(errno)?;
    Ok(mnt)
}

/// `FUSE_DEV_IOC_BACKING_OPEN`'s argument.
struct BackingOpen {
    map: [u8; BACKING_MAP_SIZE],
}

// SAFETY: the opcode is FUSE_DEV_IOC_BACKING_OPEN, whose argument is one struct
// fuse_backing_map, which `map` holds laid out as the header's (the descriptor in the first
// four bytes, in the machine's order; flags and padding zero); the kernel only reads it (not
// mutating), and the backing id is the call's return value.
unsafe impl Ioctl for BackingOpen {
    type Output = u32;

    const IS_MUTATING: bool = false;

    fn opcode(&self) -> Opcode {
        IOC_BACKING_OPEN
    }

    fn as_ptr(&mut self) -> *mut std::ffi::c_void {
        self.map.as_mut_ptr().cast()
    }

    unsafe fn output_from_ptr(
        out: IoctlOutput,
        _: *mut std::ffi::c_void,
    ) -> rustix::io::Result<u32> {
        u32::try_from(out).map_err(|_| Raw::INVAL)
    }
}

/// The name, among [`LOCAL_FILESYSTEMS`], of the filesystem of the magic number `magic`
/// (`statfs`'s `f_type`): ext2, ext3 and ext4 share theirs, and are named `ext4`.
pub fn local_by_magic(magic: u32) -> Option<&'static str> {
    let name = match magic {
        0xEF53 => "ext4",
        0x9123_683E => "btrfs",
        0x5846_5342 => "xfs",
        0x0102_1994 => "tmpfs",
        0xF2F5_2010 => "f2fs",
        0x2FC1_2FC1 => "zfs",
        0xCA45_1A4E => "bcachefs",
        _ => return None,
    };
    LOCAL_FILESYSTEMS
        .iter()
        .copied()
        .find(|local| *local == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_filesystems_are_known_by_their_magic() {
        assert_eq!(local_by_magic(0xEF53), Some("ext4"));
        assert_eq!(local_by_magic(0x9123_683E), Some("btrfs"));
        assert_eq!(local_by_magic(0x5846_5342), Some("xfs"));
        assert_eq!(local_by_magic(0x0102_1994), Some("tmpfs"));
        assert_eq!(local_by_magic(0xF2F5_2010), Some("f2fs"));
        assert_eq!(local_by_magic(0x2FC1_2FC1), Some("zfs"));
        assert_eq!(local_by_magic(0xCA45_1A4E), Some("bcachefs"));
        assert_eq!(local_by_magic(0x6573_5546), None, "fuse");
        assert_eq!(local_by_magic(0x6969), None, "nfs");
        assert_eq!(local_by_magic(0x794C_7630), None, "overlayfs");
        for magic in [0xEF53, 0x9123_683E, 0x5846_5342, 0x0102_1994] {
            assert!(LOCAL_FILESYSTEMS.contains(&local_by_magic(magic).unwrap()));
        }
    }
}
