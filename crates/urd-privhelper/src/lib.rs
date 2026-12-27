//! The privileged helper: a small root service that makes, for the user who asks, the few
//! mounts Urd's daemon can't make itself, and registers backing files for FUSE passthrough;
//! and the client that asks it.
//!
//! The helper (`urd-privhelper`, Linux) runs as root, started by systemd on the first
//! connection to its socket (`/run/urd-privhelper.sock`, owned by root, group `urd`, mode
//! 0660: the members of `urd` may ask). Urd works without it: [`client::Client::connect`]
//! gives `None` when the socket isn't there, and the daemon goes on without passthrough,
//! binds or NFS mounts.
//!
//! # Verbs
//!
//! Fixed verbs, no shell, no options from the caller ([`protocol::Request`]):
//!
//! - `mount-fuse <mount point> <allow-root>`: opens `/dev/fuse` and mounts it on a folder
//!   the caller owns, with `user_id` and `group_id` the caller's, `rootmode=40000`,
//!   `default_permissions`, `nosuid` and `nodev`, and `allow_other` only for the flag
//!   `allow-root`, which the administrator must allow ([`config`]); hands the device's
//!   descriptor over and keeps a copy for the connection's life, named by a handle.
//! - `backing-open <handle> <file>`: `FUSE_DEV_IOC_BACKING_OPEN`, on the helper's copy of the
//!   device of a mount that connection made, for a regular file the caller owns; gives the
//!   backing id. `backing-close <handle> <id>` undoes it. "Unsupported" on a kernel
//!   without passthrough.
//! - `bind <source> <target>`: a folder the caller owns, bound onto a folder inside a mount
//!   the helper made for the caller, `nosuid` and `nodev`.
//! - `mount-nfs <port> <mount point>`: the NFS server the caller runs on an unprivileged
//!   port of 127.0.0.1, with fixed options, on a folder as for `mount-fuse`. Every socket
//!   that listens on the port must be the caller's, before the mount and again after it.
//!   The kernel connects from a reserved port (below 1024), so that the caller's server can
//!   refuse any other user's process, which can't bind one.
//! - `unmount <mount root>`: a lazy unmount of a mount the helper made for the caller.
//!
//! Paths the helper walks (mount points, bind sources) are given as paths; places inside
//! the caller's mounts (bind targets, mount roots to unmount) and files are given as
//! descriptors the caller opened, because root can't enter a FUSE mount made without
//! `allow_other`, and because the caller's own rights then decide what it can name.
//!
//! # Threat model
//!
//! **What is protected:** root's privileges; other users' files, mounts and processes;
//! the system's own trees (`/etc`, `/usr`, `/boot`, ...); the helper's service to other
//! users.
//!
//! **What is trusted:** the kernel, root, the administrator who installs the units, chooses
//! the members of `urd` and writes the settings (`/etc/urd/privhelper.toml`, which must be
//! root's alone to write), systemd, and the kernel's tables the helper reads
//! (`/proc/self/mountinfo`, `/proc/net/tcp` and `tcp6`, under a `/proc` that must be
//! procfs).
//!
//! **What is not:** every caller, members of `urd` included: the bytes of its requests, the
//! descriptors it passes, the paths it names, the objects it owns (which it can rename,
//! replace by links or change while the helper looks at them), the FUSE and NFS servers it
//! runs, and its timing.
//!
//! **What the helper grants** the user `U` of a connection (the peer's uid when it
//! connected): nothing `U` couldn't do but for the privilege of mounting and of
//! registering backing files, and only on objects `U` owns, outside the system's trees, on
//! local filesystems. Root callers are refused: they need nothing from it.
//!
//! **Attacks, and what stops them:**
//!
//! - *Links and dots in paths.* A path is absolute, with no empty, `.` or `..` component
//!   ([`protocol::CheckedPath`]). It is walked from a descriptor of `/`, one component at a
//!   time, each opened beneath the one before with `openat2`, `O_PATH` (without
//!   `O_DIRECTORY`, which would trigger an automount, nor `O_NOFOLLOW`),
//!   `RESOLVE_NO_SYMLINKS | RESOLVE_NO_MAGICLINKS | RESOLVE_BENEATH`: a link anywhere on
//!   the way, the last component included, is refused. Every check is then made on the
//!   last descriptor (owner and type with `statx`, filesystem from its mount, emptiness by
//!   listing it) and the mount is made on it (`move_mount` with
//!   `MOVE_MOUNT_T_EMPTY_PATH`): no path is resolved twice.
//! - *A folder renamed between the checks and the mount.* `U` can move its folder only to
//!   places `U` can write. After the mount, the kernel's table must show it at exactly the
//!   path asked, or it is detached and refused ([`protocol::Refusal::Moved`]); a folder
//!   with a mount on it can't be renamed any more.
//! - *A folder `U` owns in a system tree.* Refused by place ([`policy::FORBIDDEN`]), before
//!   anything is opened.
//! - *Mounting on a filesystem with special meaning* (`/proc`, `/sys`, a FUSE or NFS mount
//!   whose server `U` runs). Mount points, bind sources and backing files must lie on
//!   local filesystems ([`policy::LOCAL_FILESYSTEMS`]), by the type the kernel's table
//!   gives their mount; and a mount point must not have a mount on it already.
//! - *A helper made to wait on a server `U` runs.* The helper asks no FUSE or NFS server
//!   anything to check: a walk never looks a name up in a folder that is not on a local
//!   filesystem, an object is identified by `statx` with no attribute asked and
//!   `AT_STATX_DONT_SYNC` (its mount id, device, whether it is a mount root), its
//!   filesystem by the kernel's table, and its attributes are read only on local
//!   filesystems. A backing file on a block device's filesystem (its device has a major
//!   number) is known by its superblock's magic instead (`fstatfs`), as reading the whole
//!   table at each registration costs more than the rest of it: no server `U` runs stands
//!   behind such a filesystem, as only root mounts FUSE on a block device, and FUSE's and
//!   NFS's own magics are not local ones. The one exception is the NFS mount itself, during which the kernel talks
//!   to the server (a hard mount): a server that stalls holds that connection's thread,
//!   which the connection limits bound.
//! - *Passthrough's credentials.* For each open passed through, the kernel opens the
//!   backing file again with the credentials of whoever registered it: root. So only
//!   regular files `U` owns are registered (root opening them grants nothing `U` couldn't
//!   grant itself with `chmod`), not set-user-id or set-group-id ones (a write with
//!   `CAP_FSETID` keeps those bits), on local filesystems (not `/proc`, whose files `U` may
//!   own, nor FUSE or NFS). Registration goes only to a FUSE connection the helper mounted
//!   for `U` on the same connection to the helper, through the helper's own copy of its
//!   device: no device the caller passes is trusted.
//! - *Another user's mounts.* The helper remembers each mount it makes with its user, its
//!   mount id, device, type and mount point ([`state::Record`]), in memory and in
//!   `/run/urd-privhelper/mounts`. A mount to unmount, or a bind target's mount, is named
//!   by a descriptor, identified by mount id and device, and must match a live record of
//!   the caller. A record whose mount is gone is forgotten, so that a mount id the kernel
//!   gives again doesn't name a mount the helper didn't make.
//! - *Root in a user's FUSE mount* (`allow-root`, for a rootful container runtime). Off
//!   unless the administrator's settings turn it on, as `user_allow_other` in
//!   `/etc/fuse.conf` is for `fusermount3`. With it, the kernel lets every process into the
//!   mount, and the caller's daemon must refuse every request whose user is neither the
//!   caller nor root (Urd's daemon answers them `EACCES`). The mount stays `nosuid` and
//!   `nodev`, with `default_permissions`, so a file it shows grants nothing a file of the
//!   caller's on disk wouldn't; what root reads there is what the caller serves.
//! - *Exhaustion.* Limits per user (mounts, binds), per connection (FUSE handles, backing
//!   files), on connections per user and in all, on a request's size, and on the time to
//!   send a request once begun and to take a response.
//! - *Malformed requests.* The parser ([`protocol::Request::decode`]) never panics, takes
//!   exactly one message per frame, and is fuzzed; a request with other descriptors than
//!   its verb takes is refused, and the descriptors closed.
//! - *Other mount namespaces.* The helper acts in its own mount namespace, which must be
//!   the system's (the units set no option that makes it a namespace of its own: a mount
//!   made there would be seen by no one). A caller in another namespace can't make it act
//!   there: paths are walked from the helper's own `/`, a descriptor's mount must be one
//!   the helper's table holds, and the kernel refuses to mount on or unmount through a
//!   descriptor of another namespace.
//!
//! **What remains:** writes through a passed-through file run with root's credentials, so
//! the blocks a filesystem reserves for root don't hold for them, nor disk quotas if the
//! helper keeps `CAP_SYS_RESOURCE` (the units drop it), and mandatory access control sees
//! the helper's label. An NFS mount is seen by every user, with the owners
//! and modes its server (run by `U`) claims, inside a folder of `U` (`nosuid` and `nodev`
//! keep any privilege out of it). A FUSE mount without `allow_other` hides `U`'s folder
//! from root and other users, as any FUSE mount of `U`'s does. The listeners on an NFS
//! port are checked before the mount and after it, not during it: if `U`'s server stops,
//! another user's takes the port and leaves it again, and `U`'s comes back, all while the
//! kernel mounts, the other user's server is mounted in `U`'s folder unseen (`nosuid`,
//! `nodev`). After the mount, the kernel's client connects again to whatever listens on
//! the port whenever its connection drops: while `U`'s server is stopped, another user's
//! may take the port and answer for `U`'s mount, so `U`'s daemon keeps its port while the
//! mount lives. With `allow-root`, a daemon that doesn't narrow its mount to its user and
//! root shows its user's files to every user, as `fusermount3 -o allow_other` would: the
//! administrator who allows it trusts the members of `urd` to run Urd's daemon, which does.
//! A record is live only while the kernel's table holds a
//! mount with its id, device, type and mount point, so a mount whose folder `U` renames
//! is forgotten, and only root can unmount it then (or `U`, with `fusermount3 -u`, for a
//! FUSE mount). A mount point may hold files, as with `fusermount3`: `U`'s own, which the
//! mount hides from `U` (and, for an NFS mount or one root may enter, from everyone), as
//! `U` could hide them by moving them.
//!
//! # Layout
//!
//! - [`protocol`]: the messages and their framing (every system).
//! - [`client`]: the client (Unix); [`fake`], a helper that answers as a test says.
//! - [`config`]: the administrator's settings (every system).
//! - [`policy`], [`server`], [`linux`]: the checks, the service, the system calls (Linux).
//! - [`mountinfo`], [`netstat`], [`state`]: the kernel's tables and the state file, read
//!   strictly (Linux).

pub mod config;
pub mod protocol;

#[cfg(unix)]
pub mod client;
#[cfg(unix)]
pub mod fake;

#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "linux")]
pub mod mountinfo;
#[cfg(target_os = "linux")]
pub mod netstat;
#[cfg(target_os = "linux")]
pub mod policy;
#[cfg(target_os = "linux")]
pub mod server;
#[cfg(target_os = "linux")]
pub mod state;
