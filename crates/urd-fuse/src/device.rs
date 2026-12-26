//! The device: reading one request, writing one message, and the ioctls of `/dev/fuse`.
//!
//! The ioctls are the only system calls of the crate that `rustix` can't make safe: each
//! is an `unsafe` block that names the argument the kernel reads.

#![allow(
    unsafe_code,
    reason = "the ioctls of /dev/fuse, each with the argument the kernel's header gives it"
)]

use std::io::{self, IoSlice};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use rustix::fs::{Mode, OFlags};
use rustix::io::Errno as Raw;
use rustix::ioctl::{Ioctl, IoctlOutput, Opcode, Setter, ioctl, opcode};

use crate::abi::{self, OutHeader, Wire};

/// The ioctls' group (`FUSE_DEV_IOC_MAGIC`).
const MAGIC: u8 = 229;
/// `FUSE_DEV_IOC_CLONE`: `_IOR(229, 0, uint32_t)`.
const IOC_CLONE: Opcode = opcode::read::<u32>(MAGIC, 0);
/// `FUSE_DEV_IOC_BACKING_OPEN`: `_IOW(229, 1, struct fuse_backing_map)`.
const IOC_BACKING_OPEN: Opcode = opcode::write::<[u8; abi::BackingMap::SIZE]>(MAGIC, 1);
/// `FUSE_DEV_IOC_BACKING_CLOSE`: `_IOW(229, 2, uint32_t)`.
const IOC_BACKING_CLOSE: Opcode = opcode::write::<u32>(MAGIC, 2);

/// Writes one message, a reply or (with `unique` 0) a notification, in one `writev`: the
/// device takes a message only whole.
pub(crate) fn write_message(
    fd: BorrowedFd<'_>,
    unique: u64,
    error: i32,
    parts: &[&[u8]],
) -> io::Result<()> {
    let len = OutHeader::SIZE + parts.iter().map(|p| p.len()).sum::<usize>();
    let header = OutHeader {
        len: u32::try_from(len).map_err(|_| io::Error::from(Raw::TOOBIG))?,
        error,
        unique,
    }
    .to_bytes();
    let mut slices = [IoSlice::new(&[]); 5];
    if parts.len() >= slices.len() {
        return Err(io::Error::from(Raw::TOOBIG));
    }
    slices[0] = IoSlice::new(&header);
    for (slot, part) in slices[1..].iter_mut().zip(parts) {
        *slot = IoSlice::new(part);
    }
    let written = loop {
        match rustix::io::writev(fd, &slices[..=parts.len()]) {
            Ok(n) => break n,
            Err(Raw::INTR) => {}
            Err(e) => return Err(e.into()),
        }
    };
    if written != len {
        return Err(io::Error::new(
            io::ErrorKind::WriteZero,
            format!("the device took {written} bytes of a message of {len}"),
        ));
    }
    Ok(())
}

/// Reads one request into `buf`: its length, or 0 if the other end is gone (which the
/// kernel never does: it fails with `ENODEV`). A read a signal cuts, or the kernel withdraws
/// as its caller gives up, is read again.
pub(crate) fn read_request(fd: BorrowedFd<'_>, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        match rustix::io::read(fd, &mut *buf) {
            Ok(n) => return Ok(n),
            Err(Raw::INTR | Raw::AGAIN | Raw::NOENT) => {}
            Err(e) => return Err(e.into()),
        }
    }
}

/// Opens `/dev/fuse` again and attaches it to the connection of `session`, so that a worker
/// reads requests on a descriptor of its own: the kernel wakes one reader per request, and
/// takes each reply on the descriptor its request was read from.
pub(crate) fn clone_device(session: BorrowedFd<'_>) -> io::Result<OwnedFd> {
    let fd = rustix::fs::open("/dev/fuse", OFlags::RDWR | OFlags::CLOEXEC, Mode::empty())?;
    let session = u32::try_from(rustix::fd::AsRawFd::as_raw_fd(&session))
        .map_err(|_| io::Error::from(Raw::BADF))?;
    // SAFETY: FUSE_DEV_IOC_CLONE reads one uint32_t, the descriptor of the connection to
    // attach to, from the pointer the setter passes; it writes nothing back.
    unsafe { ioctl(fd.as_fd(), Setter::<IOC_CLONE, u32>::new(session)) }?;
    Ok(fd)
}

/// `FUSE_DEV_IOC_BACKING_OPEN`, whose result is the backing id.
struct BackingOpen {
    map: [u8; abi::BackingMap::SIZE],
}

// SAFETY: the opcode is FUSE_DEV_IOC_BACKING_OPEN, whose argument is one struct
// fuse_backing_map, which `map` holds laid out as the header's; the kernel only reads it
// (not mutating), and the backing id is the call's return value.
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

/// Registers `file` with the connection of `fd` as a backing file, and gives its id.
/// Needs `CAP_SYS_ADMIN` in the initial user namespace: without it, `EPERM`.
pub(crate) fn backing_open(fd: BorrowedFd<'_>, file: BorrowedFd<'_>) -> io::Result<u32> {
    let map = abi::BackingMap {
        fd: rustix::fd::AsRawFd::as_raw_fd(&file),
        flags: 0,
        padding: 0,
    };
    // SAFETY: see the `Ioctl` implementation; `file` is open for the length of the call.
    let id = unsafe {
        ioctl(
            fd,
            BackingOpen {
                map: map.to_bytes(),
            },
        )
    }?;
    Ok(id)
}

/// Unregisters the backing file `id` from the connection of `fd`.
pub(crate) fn backing_close(fd: BorrowedFd<'_>, id: u32) -> io::Result<()> {
    // SAFETY: FUSE_DEV_IOC_BACKING_CLOSE reads one uint32_t, the backing id, from the
    // pointer the setter passes; it writes nothing back.
    unsafe { ioctl(fd, Setter::<IOC_BACKING_CLOSE, u32>::new(id)) }?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The numbers the C header gives on x86_64 and aarch64, which share `_IOC`'s layout.
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    #[test]
    fn the_ioctl_numbers_are_the_header_s() {
        assert_eq!(u64::from(IOC_CLONE), 0x8004_e500);
        assert_eq!(u64::from(IOC_BACKING_OPEN), 0x4010_e501);
        assert_eq!(u64::from(IOC_BACKING_CLOSE), 0x4004_e502);
    }
}
