//! NFS version 3 on the loopback: a workspace's core ([`urd_vfs::Vfs`]) served to the
//! system's NFS client, for a virtual working copy where the kernel has no FUSE (macOS),
//! and as a fallback on Linux.
//!
//! A [`Server`] answers the calls of one workspace; [`Server::serve`] listens on a port of
//! the loopback. The system mounts it (see [`mount`](mod@mount), on Linux and macOS), and
//! its client keeps file handles for as long as it likes: the core must count no lookups
//! ([`Lookups::Uncounted`](urd_vfs::Lookups::Uncounted)), and keep its inode numbers across
//! a crash (a logged overlay, [`StoreOverlay::logged`](urd_vfs::StoreOverlay::logged)), so
//! that a handle names the same file after the daemon restarts.
//!
//! # Layers
//!
//! - [`xdr`]: the encoding of every message, read without trusting a length.
//! - [`rpc`]: ONC RPC version 2 over TCP: records, the header of a call and its
//!   credentials, the headers of replies.
//! - [`request`]: calls parsed from a record, the arguments of every procedure of NFS and
//!   MOUNT version 3 checked; never a panic, whatever the bytes.
//! - [`Server`]: who may call, and the procedures answered by the core, each polled once
//!   where it was read and answered inline if it needs no fetch.
//!
//! # What outlives a crash
//!
//! A WRITE is answered "unstable", with a verifier new at each start of the server, and a
//! COMMIT makes the file and every change before it durable on the disk: a client keeps
//! what it wrote until a COMMIT with the same verifier says it is durable, and sends it
//! again to the next server. A change of names or attributes is answered once it outlives a
//! crash of the daemon ([`Durability::Process`](urd_vfs::Durability::Process)). What the
//! client was told is done is never lost to a crash of the daemon; a power cut takes what
//! no COMMIT made durable, as it takes what a program didn't `fsync` on any disk.
//!
//! # What the mount shows
//!
//! As a FUSE mount of the daemon: `.urd/mount` at the top if asked, and the folders of the
//! regions the user doesn't read left out ([`Options`]).

pub mod handles;
#[cfg(unix)]
pub mod mount;
mod nfs;
pub mod proto;
pub mod request;
pub mod rpc;
mod server;
mod shown;
pub mod xdr;

pub use server::{Options, Server, Serving, Stats};
pub use shown::{Hidden, URD_DIR_INO, URD_DIR_NAME, URD_FILE_INO, URD_FILE_NAME};
