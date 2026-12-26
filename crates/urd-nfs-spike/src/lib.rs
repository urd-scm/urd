//! An exploratory comparison, not for shipping: the core of a workspace ([`urd_vfs::Vfs`],
//! through [`urd_vfs::RequestFs`]) served over NFSv3 on loopback by two layers, measured
//! side by side.
//!
//! - [`ours`]: a thin layer of our own: ONC RPC over TCP with record marking, XDR, MOUNT v3
//!   and the NFS v3 procedures, over tokio. Each call is polled once where it was read and
//!   answered inline if it completed, as the FUSE adapter does.
//! - [`theirs`]: the `nfsserve` crate, its `NFSFileSystem` trait implemented over the same
//!   core.
//!
//! What both share: the bases served ([`base`]), the workspace ([`workspace`]), the open
//! handles that a stateless protocol needs from a core that opens files ([`handles`]), and a
//! small NFSv3 client ([`client`]) for checks at the protocol level, where no mount can be
//! made.

#![allow(
    clippy::pedantic,
    clippy::style,
    clippy::complexity,
    clippy::panic,
    missing_docs,
    unreachable_pub,
    clippy::disallowed_methods,
    clippy::disallowed_types,
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
    clippy::cast_possible_truncation,
    clippy::too_many_lines,
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a throwaway comparison: it runs outside the simulation, as a tool"
)]

pub mod base;
pub mod client;
pub mod handles;
pub mod norefs;
pub mod ours;
pub mod run;
pub mod theirs;
pub mod workspace;
pub mod xdr;
