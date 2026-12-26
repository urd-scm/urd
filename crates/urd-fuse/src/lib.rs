//! The FUSE protocol, spoken over `/dev/fuse` on Linux.
//!
//! A filesystem implements [`Filesystem`], whose methods take node ids (`ino`) and an owned
//! reply; [`mount()`] mounts it at a folder without privileges, through `fusermount3`, and
//! starts the workers that serve it. On other systems the crate is empty.
//!
//! # Layers
//!
//! - [`abi`]: the kernel's structures to protocol 7.46, laid out as in its header (sizes
//!   checked at compile time, layouts against the header's bytes in the tests), encoded and
//!   decoded field by field.
//! - [`init`]: what INIT agrees, with a kernel from 7.31 on: the reply sized for the
//!   kernel's minor version, flags it didn't offer left out, and the agreement kept in a
//!   [`Negotiated`](init::Negotiated) that serialises.
//! - [`request`]: requests parsed from the bytes the kernel wrote, every length checked
//!   against the header; a malformed request is an error, never a panic, and is answered
//!   `EINVAL`.
//! - [`reply`]: one owned reply per request ([`Send`] and `'static`): it can be answered
//!   at once by the handler, or later, from any thread or task. It is answered once (its
//!   methods take it by value), and one dropped unanswered answers `EIO`.
//! - [`Connection`]: notifications ([`notify`]) and backing files for passthrough
//!   ([`passthrough`]), from anywhere, at any time.
//! - [`Session`]: answers INIT, then starts worker threads, each reading its own clone of
//!   the device.
//! - [`mount`](mod@mount): mounting and unmounting through `fusermount3`.
//!
//! # Taking a mount over
//!
//! A new process can take over the connection of a mount, kept open by a helper or handed
//! over a socket, without the kernel noticing: it goes on with [`Session::resume`], with the
//! descriptor and the bytes of the old process's
//! [`Negotiated::to_bytes`](init::Negotiated::to_bytes), and answers no second INIT.
//! Requests the old process read and didn't answer are lost: the kernel can resend them if
//! it offered `HAS_RESEND` ([`Connection::resend`]). The kernel keeps the node ids it
//! learned: the new process must know them again.
//!
//! # Safety
//!
//! The crate's `unsafe` is limited to three ioctls of the device (cloning it, and opening
//! and closing backing files) and to one `fcntl` between fork and exec, when `fusermount3`
//! starts; each says why it is sound.

#[cfg(target_os = "linux")]
pub mod abi;
#[cfg(target_os = "linux")]
mod connection;
#[cfg(target_os = "linux")]
mod device;
#[cfg(target_os = "linux")]
mod errno;
#[cfg(target_os = "linux")]
mod handler;
#[cfg(target_os = "linux")]
pub mod init;
#[cfg(target_os = "linux")]
pub mod mount;
#[cfg(target_os = "linux")]
pub mod notify;
#[cfg(target_os = "linux")]
pub mod passthrough;
#[cfg(target_os = "linux")]
pub mod reply;
#[cfg(target_os = "linux")]
pub mod request;
#[cfg(target_os = "linux")]
mod session;

#[cfg(target_os = "linux")]
pub use connection::Connection;
#[cfg(target_os = "linux")]
pub use errno::Errno;
#[cfg(target_os = "linux")]
pub use handler::{Context, Filesystem};
#[cfg(target_os = "linux")]
pub use mount::{Mount, MountOptions, Mounted, mount};
#[cfg(target_os = "linux")]
pub use passthrough::BackingId;
#[cfg(target_os = "linux")]
pub use session::{Running, Session};
