//! The store nodes of a cluster, as a server runs them: the service `urd.store.v1.Store` on
//! the cluster's links, the transport the callers reach it by, the cluster map the
//! directory gives, and what a store node does in the background.
//!
//! - **A node with the role `store`** keeps the objects and records of repositories in
//!   `store/` under its data folder ([`urd_replica::StoreNode`]), and serves them on its
//!   cluster address to the nodes whose certificate holds the role `api`, `derive` or
//!   `store`, behind the check that the caller's certificate is not revoked
//!   ([`crate::cluster::NotRevoked`]). It hands its hints back to their owners, runs rounds
//!   of anti-entropy with the other store nodes and scrubs its copies, once the directory
//!   gives the cluster's secret; it moves what it holds to its new owners when the
//!   placement changes, and applies the state of namespaces the directory records.
//! - **A node with the role `api` and `[objects] replicated = true`** keeps the objects and
//!   records of its repositories on the store nodes ([`urd_replica::ReplicatedObjects`]),
//!   and their metadata where a server keeps it.
//! - **A server alone** is unchanged: all roles, its objects in each repository's folder.
//!
//! The map comes from the cluster's directory ([`DirectoryMap`]): the store nodes of its
//! placement, their capacities and failure domains, and the placements before it whose
//! objects are still moving, which readers ask too.
//!
//! # Why a crash at any point is safe
//!
//! A store node answers a write once it is durable on its disk ([`urd_replica::node`]); the
//! background tasks only ever copy what is durable somewhere to where it is missing, and
//! record a move done in the directory only once every copy it made is durable on its new
//! owners: a crash in the middle leaves the move to be made again at the next start, as
//! copies are idempotent. A change of a namespace is in the directory before any store
//! node applies it, and each store node applies the directory's state again at each start
//! and at each change, so a change stopped part way is finished by the nodes.

mod convert;
mod links;
mod map;
mod run;
mod service;

pub use links::LinkTransport;
pub use map::DirectoryMap;
pub(crate) use run::{StoreRun, objects_on};
pub use run::{follow, objects_of, space_key};

/// The objects of a repository on the store nodes of its cluster.
pub type Replicated<E> = urd_replica::ReplicatedObjects<LinkTransport<E>, DirectoryMap>;

/// The objects of each repository on the store nodes of the cluster, by the repository's
/// id.
pub type ObjectsOn<E> = std::sync::Arc<dyn Fn([u8; 16]) -> Replicated<E> + Send + Sync>;
pub use service::{Service, Slot};

/// The package `urd.store.v1`: the store service and its messages, generated from
/// `proto/urd/store/v1/store.proto`. A test generates it again, and fails if it differs:
/// after a change to the definition, run `URD_PROTO_WRITE=1 cargo test -p urdd --test it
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
    include!("generated/store.rs");
}

/// The name of the service, in the paths of its calls.
pub const SERVICE: &str = "urd.store.v1.Store";
