//! The system's side: mounting a served workspace with the kernel's NFS client, finding a
//! mount a daemon that died left, and touching paths through a mount.
//!
//! Mounting NFS takes root, on Linux as on macOS. Until a privileged helper does it,
//! [`mount`] runs the system's `mount` directly as root, and through `sudo -n` otherwise,
//! which never asks for a password: without a `sudo` that needs none, it fails at once.
//!
//! The mount is hard: while the server is away, as when its daemon restarts, the client
//! waits for it rather than failing calls, and sends again every call it was not answered;
//! the server on the same port takes them as its own, with the same file handles.
//!
//! # After a change the client didn't make
//!
//! NFS can't tell a client what it holds is stale: it keeps attributes and names for up to
//! a minute. A daemon that changes a workspace behind its mount (a move of the base) opens
//! and closes each path the change touched, and each folder above it, through the mount
//! ([`touch`]): an open makes the client ask the server for the attributes again, as it
//! does at every open, and a folder whose time changed loses the names the client kept.

use std::collections::BTreeSet;
use std::io;
use std::path::Path;
use std::process::{Command, Output};

use rustix::fs::{Mode, OFlags};
use urd_env::{File as _, Fs, OpenOptions};
use urd_types::path::RepoPath;

/// The options of a mount of a server on `port` of the loopback, on this system.
pub fn options(port: u16) -> String {
    if cfg!(target_os = "macos") {
        format!(
            "vers=3,tcp,port={port},mountport={port},nolocks,locallocks,hard,\
             rsize=1048576,wsize=1048576"
        )
    } else {
        format!(
            "vers=3,proto=tcp,port={port},mountport={port},mountproto=tcp,mountvers=3,\
             nolock,hard,rsize=1048576,wsize=1048576"
        )
    }
}

/// The source a mount names: the top of the server on the loopback.
pub const SOURCE: &str = "127.0.0.1:/";

/// Runs `program` with `args` as root: directly if this process is root, else through
/// `sudo -n`.
fn as_root(program: &str, args: &[&std::ffi::OsStr]) -> io::Result<Output> {
    #[allow(
        clippy::disallowed_methods,
        reason = "mounting is the system's: another process, outside any simulation"
    )]
    let mut command = if rustix::process::geteuid().is_root() {
        Command::new(program)
    } else {
        let mut sudo = Command::new("sudo");
        sudo.args(["-n", "--", program]);
        sudo
    };
    command.args(args).output()
}

/// The error of `what`, which ended with `output`.
fn failed(what: &str, output: &Output) -> io::Error {
    let said = String::from_utf8_lossy(&output.stderr);
    let said = said.trim();
    let kind = if said.contains("busy") {
        io::ErrorKind::ResourceBusy
    } else if said.contains("password") {
        io::ErrorKind::PermissionDenied
    } else {
        io::ErrorKind::Other
    };
    io::Error::new(kind, format!("{what}: {}: {said}", output.status))
}

/// Mounts the server on `port` of the loopback at the folder `top`.
///
/// # Errors
///
/// `PermissionDenied` if this process is not root and `sudo` asks for a password; the
/// failure of `mount` otherwise.
pub fn mount(top: &Path, port: u16) -> io::Result<()> {
    let options = options(port);
    let output = as_root(
        "mount",
        &[
            "-t".as_ref(),
            "nfs".as_ref(),
            "-o".as_ref(),
            options.as_ref(),
            SOURCE.as_ref(),
            top.as_os_str(),
        ],
    )?;
    if output.status.success() {
        Ok(())
    } else {
        Err(failed(&format!("mounting {}", top.display()), &output))
    }
}

/// Unmounts the folder `top`; `lazily`, it leaves the tree of folders at once, and the
/// client lets go of the server once the last process using it does.
///
/// # Errors
///
/// `ResourceBusy` if a process uses the mount and not `lazily`; the failure of `umount`.
pub fn unmount(top: &Path, lazily: bool) -> io::Result<()> {
    let flag = if !lazily {
        None
    } else if cfg!(target_os = "macos") {
        Some("-f")
    } else {
        Some("-l")
    };
    let mut args: Vec<&std::ffi::OsStr> = flag.iter().map(AsRef::as_ref).collect();
    args.push(top.as_os_str());
    let output = as_root("umount", &args)?;
    if output.status.success() {
        Ok(())
    } else {
        Err(failed(&format!("unmounting {}", top.display()), &output))
    }
}

/// Whether the kernel's NFS client still holds a connection to the server on `port` of
/// 127.0.0.1, as `/proc/fs/nfsfs/servers` lists it: as it does while a mount of it stands,
/// detached or not. `None` if the list can't be read.
pub fn client_of(port: u16) -> Option<bool> {
    #[allow(
        clippy::disallowed_methods,
        reason = "a file of the kernel's, read once, outside any simulation"
    )]
    let list = std::fs::read_to_string("/proc/fs/nfsfs/servers").ok()?;
    Some(client_in(&list, port))
}

/// Whether the list of `/proc/fs/nfsfs/servers` `list` holds the server on `port` of
/// 127.0.0.1.
pub fn client_in(list: &str, port: u16) -> bool {
    list.lines().skip(1).any(|line| {
        let mut fields = line.split_whitespace().skip(1);
        fields.next() == Some("7f000001")
            && fields
                .next()
                .and_then(|hex| u16::from_str_radix(hex, 16).ok())
                == Some(port)
    })
}

/// The port of the server the NFS mount at `top` names, if an NFS mount of the loopback is
/// there: read from the system's table of mounts, never through the mount, which may wait
/// for a server that is gone. Linux's table only: elsewhere, none is found.
///
/// # Errors
///
/// If the table can't be read.
pub fn mounted_port<F: Fs>(fs: &F, top: &Path) -> io::Result<Option<u16>> {
    if !cfg!(target_os = "linux") {
        return Ok(None);
    }
    let table = Path::new("/proc/self/mountinfo");
    let file = fs.open(table, &OpenOptions::read_only())?;
    // The table's length is 0 to `stat`: read until the end.
    let mut text = Vec::new();
    let mut chunk = vec![0; 64 << 10];
    loop {
        let read = file.read_at(&mut chunk, text.len() as u64)?;
        if read == 0 {
            break;
        }
        text.extend_from_slice(&chunk[..read]);
    }
    Ok(port_in(&String::from_utf8_lossy(&text), top))
}

/// The port of the NFS mount of the loopback at `top` in `table`, the text of
/// `/proc/self/mountinfo`: the last mounted there.
pub fn port_in(table: &str, top: &Path) -> Option<u16> {
    let top = top.to_str()?;
    let mut found = None;
    for line in table.lines() {
        let Some((before, after)) = line.split_once(" - ") else {
            continue;
        };
        if before.split(' ').nth(4).map(unescape).as_deref() != Some(top) {
            continue;
        }
        let mut fields = after.split(' ');
        let (Some(kind), Some(source), Some(options)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if !kind.starts_with("nfs") || !source.starts_with("127.0.0.1:") {
            found = None;
            continue;
        }
        found = options
            .split(',')
            .find_map(|option| option.strip_prefix("port="))
            .and_then(|port| port.parse().ok());
    }
    found
}

/// A path of the table of mounts, its spaces, tabs, newlines and backslashes written back.
fn unescape(field: &str) -> String {
    let mut out = String::with_capacity(field.len());
    let mut rest = field;
    while let Some(at) = rest.find('\\') {
        out.push_str(&rest[..at]);
        let code = rest.get(at + 1..at + 4);
        if let Some(byte) = code.and_then(|code| u8::from_str_radix(code, 8).ok()) {
            out.push(char::from(byte));
            rest = &rest[at + 4..];
        } else {
            out.push('\\');
            rest = &rest[at + 1..];
        }
    }
    out.push_str(rest);
    out
}

/// Opens and closes each of `paths`, and each folder above it, through the mount at `top`,
/// from the top down and links not followed: the client asks the server again for what it
/// kept of each, a folder before what is in it, so that a folder whose entries changed
/// drops the names it kept. Gives how many were opened, or tried.
pub fn touch(top: &Path, paths: &[RepoPath]) -> usize {
    let mut all: BTreeSet<&str> = BTreeSet::new();
    for path in paths {
        let mut at = path.as_str();
        while all.insert(at) {
            match at.rsplit_once('/') {
                Some((up, _)) => at = up,
                None => break,
            }
        }
    }
    open_close(top);
    // A folder's path sorts before the paths in it.
    for path in &all {
        open_close(&top.join(path));
    }
    all.len() + 1
}

/// Opens `path` to read and closes it, without following a link, waiting on nothing, and
/// taking no terminal: what fails is no matter.
fn open_close(path: &Path) {
    let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::NOCTTY;
    drop(rustix::fs::open(
        path,
        flags | OFlags::CLOEXEC,
        Mode::empty(),
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_port_of_an_nfs_mount_of_the_loopback_is_read_from_the_table() {
        let table = "\
36 25 0:32 / /home/me/wc rw,relatime shared:1 - nfs 127.0.0.1:/ rw,vers=3,rsize=1048576,port=20490,timeo=600,mountport=20490,addr=127.0.0.1
37 25 0:33 / /home/me/my\\040wc rw - nfs 127.0.0.1:/ rw,vers=3,port=1234,mountport=1234
38 25 0:34 / /home/me/other rw - nfs 10.0.0.1:/ rw,vers=3,port=2049
39 25 0:35 / /home/me/fuse rw - fuse.urd urd rw,user_id=1000
";
        assert_eq!(port_in(table, Path::new("/home/me/wc")), Some(20490));
        assert_eq!(port_in(table, Path::new("/home/me/my wc")), Some(1234));
        assert_eq!(port_in(table, Path::new("/home/me/other")), None);
        assert_eq!(port_in(table, Path::new("/home/me/fuse")), None);
        assert_eq!(port_in(table, Path::new("/home/me")), None);
    }

    #[test]
    fn a_client_of_a_server_of_the_loopback_is_read_from_the_kernel_s_list() {
        let list = "\
NV SERVER   PORT USE HOSTNAME
v3 7f000001 5012   1 127.0.0.1
v3 0a000001 0801   2 10.0.0.1
";
        assert!(client_in(list, 0x5012));
        assert!(!client_in(list, 0x0801), "another machine's");
        assert!(!client_in(list, 2049));
        assert!(!client_in("NV SERVER   PORT USE HOSTNAME\n", 0x5012));
    }

    #[test]
    fn a_touch_opens_each_folder_above_a_path_once() {
        let paths: Vec<RepoPath> = ["a/b/c", "a/b/d", "e"]
            .into_iter()
            .map(|path| RepoPath::new(path).unwrap())
            .collect();
        // The top, then a, a/b, a/b/c, a/b/d and e: none of them is there, which is no matter.
        assert_eq!(touch(Path::new("/nonexistent-urd-top"), &paths), 6);
    }

    #[test]
    fn the_options_name_the_port_for_both_protocols() {
        let options = options(4711);
        assert!(options.contains("port=4711"), "{options}");
        assert!(options.contains("mountport=4711"), "{options}");
        assert!(options.contains("hard"), "{options}");
    }
}
