//! The server: every repository of a data folder, served on one address over Connect, gRPC
//! and gRPC-Web, with limits, a log of calls and a clean stop.
//!
//! `urdd` is a thin program around the server of `urd-rpc`, which turns calls into calls
//! of a repository's interface, and serves each repository's objects by their ids, as its
//! store holds them. What it adds:
//!
//! - **a data folder** ([`folder`]): a configuration ([`config`]), and the repositories,
//!   each laid out as a local repository's stores and opened with `urd-local`, one engine
//!   over one store and one metadata store each, under a permanent id, its name in its
//!   record ([`registry`]);
//! - **repositories opened at their first call** and kept open, their lock held, so that a
//!   local command can't open one meanwhile;
//! - **writes that share their syncs**: each repository holds its writes back for barriers
//!   that make many durable at once, and **no answer shows what is not durable yet**: a
//!   write is answered once it is durable, a read once everything it could have seen is,
//!   but the reads of objects by their ids, which answer at once;
//! - **tokens** ([`tokens`]): a private key made with the data folder signs them, `urdd
//!   token mint` makes them with no server, and the server checks one on every call, before
//!   the call's body is read, refusing a revoked one from its next call once the list is
//!   read again; a repository the caller may not read answers as one that is not there;
//! - **public repositories**, read by anyone, a call with no token included, as no one,
//!   who never writes and reads no region's folders, the calls with no token counted by
//!   address;
//! - **users** ([`users`]), each a file of the folder's `users/` with its SSH keys and
//!   what it may do, which `urdd user` changes with no server and the service of users
//!   changes for a token allowed to; the server holds them in memory ([`roster`]), and a
//!   person's token allows at each call what its user may do then, a change by hand seen
//!   within seconds;
//! - **sign-ins** ([`login`]): a user signs a challenge of the server with one of its SSH
//!   keys, and gets a token of the user and the key;
//! - **tokens minted for a user** ([`minting`]) at the call of a service that acts for
//!   people, such as a forge, which holds the mint right of some repositories: the user's
//!   grants there at each call, reading or writing, for 15 minutes at most, so that what
//!   the service does for a person is stamped and checked as that person;
//! - **the service of repositories** ([`catalog`]): made with their first grants in one
//!   step ([`making`]), by an admin or the holder of the create right, such as a forge;
//!   listed as the caller reads them; set public or private;
//! - **the life of a repository** ([`lifecycle`]), for its admins and the holders of the
//!   manage right: renamed, the name it had still reaching it and the answer saying where
//!   it moved to those who may read it ([`found`]), until another repository takes that
//!   name; deleted to the trash,
//!   where no call reaches it, restored as it was, or purged with its grants, by a call or
//!   once it stayed in the trash the configured days; each change durable before a call
//!   sees it, and whole after a crash;
//! - **an admin service** ([`admin`]) that makes, lists, renames, deletes, restores and
//!   purges repositories, on a loopback address of its own, for admin tokens alone;
//! - **TLS**, or plain HTTP on a loopback address only, unless told otherwise at the start;
//! - **limits**: calls in flight, in all, per connection, and with no token per address,
//!   bytes of requests being read, and the time of a call; past them a call fails at once,
//!   never hangs; and, on Unix, the process's limit of open files raised at the start for
//!   the connections served at once ([`open_files`]);
//! - **a log**: one line per call, through `tracing`; and `GET /healthz`;
//! - **a clean stop**, which lets the calls in flight finish up to a time limit, then
//!   closes every repository ([`Server::run`]);
//! - on Linux, **workers for the merge by syntax trees** (`syntax`): sandboxed processes
//!   of the program itself, so that the C grammars never parse a pushed file in the
//!   server's process.
//!
//! It reaches the disk and the network only through an [`Env`](urd_env::Env), so its tests
//! run the whole server in the simulation, where a stop or a power cut comes in the middle
//! of calls.
//!
//! Left to others: the client's remote commands, and packaging the program for a host.

mod accounts;
pub mod admin;
mod alone;
mod calls;
pub mod catalog;
pub mod cluster;
pub mod config;
mod convert;
mod copies;
mod durable;
pub mod folder;
pub mod found;
mod holding;
mod lander;
pub mod lifecycle;
mod limits;
mod linger;
mod log;
pub mod login;
pub mod making;
pub mod meta;
pub mod minting;
mod names;
#[doc(hidden)]
pub mod older;
pub mod open_files;
pub mod registry;
mod repos;
pub mod roster;
mod server;
#[cfg(target_os = "linux")]
pub mod syntax;
mod tasks;
mod tls;
pub mod tokens;
pub mod users;

pub use admin::{AdminClient, AdminError, CommandError, Done};
pub use config::{Bubbles, Config, ConfigError, Land, Limits, Login, Tls};
pub use folder::{CreateError, FolderError};
pub use names::{InvalidRepoName, RepoName};
pub use server::{Options, ServeError, Server};
pub use tokens::{MintError, Revocations};

/// The package `urd.admin.v1`: the admin service and its messages, generated from
/// `proto/urd/admin/v1/admin.proto`. A test generates it again, and fails if it differs:
/// after a change to the definition, run `URD_PROTO_WRITE=1 cargo test -p urdd --test
/// generated`.
#[allow(
    missing_docs,
    unreachable_pub,
    unused_qualifications,
    non_camel_case_types,
    clippy::all,
    clippy::pedantic,
    reason = "generated code"
)]
pub mod pb {
    include!("generated/admin.rs");
}
