//! The FUSE protocol, spoken over `/dev/fuse` on Linux.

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
pub use passthrough::BackingId;
#[cfg(target_os = "linux")]
pub use session::{Running, Session};
