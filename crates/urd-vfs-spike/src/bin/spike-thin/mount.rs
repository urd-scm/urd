//! Mounting without privileges: `fusermount3` opens `/dev/fuse`, mounts it, and hands the
//! descriptor back over a socket; it unmounts the same way.

use std::io;
use std::mem::size_of_val;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// A mount, unmounted when dropped.
pub struct Mount {
    path: PathBuf,
    mounted: bool,
}

/// Mounts the device at `path` with the mount options `options`, and returns the guard and
/// the session's descriptor.
///
/// # Errors
///
/// If `fusermount3` can't run or refuses, with what it printed.
pub fn mount(path: &Path, options: &str) -> io::Result<(Mount, OwnedFd)> {
    let (ours, theirs) = UnixStream::pair()?;
    let child_fd = theirs.as_raw_fd();
    let mut command = Command::new("fusermount3");
    command
        .arg("-o")
        .arg(options)
        .arg("--")
        .arg(path)
        .env("_FUSE_COMMFD", child_fd.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    // SAFETY: between fork and exec the closure only calls fcntl, which is async-signal-safe;
    // it lets fusermount3 inherit its end of the socket (std opens both close-on-exec).
    unsafe {
        command.pre_exec(move || match libc::fcntl(child_fd, libc::F_SETFD, 0) {
            -1 => Err(io::Error::last_os_error()),
            _ => Ok(()),
        });
    }
    let child = command.spawn()?;
    drop(theirs);
    let received = receive_fd(&ours);
    drop(ours);
    let output = child.wait_with_output()?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    match received {
        Ok(fd) if output.status.success() => Ok((
            Mount {
                path: path.to_path_buf(),
                mounted: true,
            },
            fd,
        )),
        Ok(_) => Err(io::Error::other(format!(
            "fusermount3 sent a descriptor but failed: {}",
            stderr.trim()
        ))),
        Err(e) => Err(io::Error::other(format!("fusermount3: {e}: {}", stderr.trim()))),
    }
}

/// Receives the one descriptor `fusermount3` sends with `SCM_RIGHTS`.
fn receive_fd(socket: &UnixStream) -> io::Result<OwnedFd> {
    let mut byte = [0u8; 1];
    let mut iov = libc::iovec {
        iov_base: byte.as_mut_ptr().cast(),
        iov_len: byte.len(),
    };
    // Room for one control message with one descriptor (CMSG_SPACE(4) is 24 on Linux),
    // aligned as a cmsghdr.
    let mut control = [0u64; 4];
    // SAFETY: msghdr is plain data, and all zeros is its empty value.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &raw mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr().cast();
    msg.msg_controllen = size_of_val(&control) as _;
    let n = loop {
        // SAFETY: msg points at `iov`, `byte` and `control`, which outlive the call.
        let n = unsafe { libc::recvmsg(socket.as_raw_fd(), &raw mut msg, libc::MSG_CMSG_CLOEXEC) };
        if n >= 0 {
            break n;
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    };
    if n == 0 {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "no descriptor"));
    }
    // SAFETY: recvmsg filled `control` and set msg_controllen; CMSG_FIRSTHDR checks that a
    // header fits, and an SCM_RIGHTS message from SOL_SOCKET carries descriptors as ints.
    unsafe {
        let cmsg = libc::CMSG_FIRSTHDR(&raw const msg);
        if cmsg.is_null()
            || (*cmsg).cmsg_level != libc::SOL_SOCKET
            || (*cmsg).cmsg_type != libc::SCM_RIGHTS
        {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "no SCM_RIGHTS message"));
        }
        let fd = libc::CMSG_DATA(cmsg).cast::<libc::c_int>().read_unaligned();
        Ok(OwnedFd::from_raw_fd(fd))
    }
}

impl Mount {
    /// Unmounts, once: `true` if the mount is gone, `false` if it was busy and has only been
    /// detached (a lazy unmount), in which case the connection lasts until its last user
    /// leaves or this process's descriptors close.
    pub fn unmount(&mut self) -> bool {
        if !self.mounted {
            return true;
        }
        self.mounted = false;
        if fusermount(&["-u", "--"], &self.path) {
            return true;
        }
        eprintln!("spike-thin: {} is busy: detaching it", self.path.display());
        fusermount(&["-u", "-z", "--"], &self.path);
        false
    }
}

impl Drop for Mount {
    fn drop(&mut self) {
        self.unmount();
    }
}

fn fusermount(args: &[&str], path: &Path) -> bool {
    Command::new("fusermount3")
        .args(args)
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}
