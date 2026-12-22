//! The interface of a repository over the network: its protobuf definitions, in `proto/`,
//! and the Rust generated from them.
//!
//! The definitions are the contract, shared with clients in other languages: one service,
//! `urd.repo.v1.Repo`, with one unary method for each call of a repository, and the
//! messages of its errors, which a failed call carries as the detail of its Connect error.
//! They say what goes over the wire and nothing of how a repository answers: the crate that
//! serves a repository converts between these messages and the repository's own values,
//! and checks every value it is given.
//!
//! # Generated code
//!
//! The Rust in `src/generated` is generated from the definitions and kept in the source
//! tree, so that a build needs no protobuf compiler. A test generates it again, with a
//! compiler written in Rust, and fails if it differs: after a change to a definition, run
//! `URD_PROTO_WRITE=1 cargo test -p urd-proto --test generated` and read the difference.
//!
//! - `repo.rs`: the service (the trait a server implements, and the client behind the
//!   feature `client`) and its messages, with their borrowed views, which the service
//!   decodes requests into, and their JSON encoding, which Connect's JSON protocol needs.
//! - `error.rs`: the messages of the errors, without views or JSON: a Connect error carries
//!   its detail as protobuf bytes, whatever the encoding of the call.
//!
//! Both are of the package `urd.repo.v1`: the first is [`v1`], the second [`v1::error`].

/// The package `urd.repo.v1`: the service and its messages.
#[allow(
    missing_docs,
    unreachable_pub,
    unused_qualifications,
    non_camel_case_types,
    clippy::all,
    clippy::pedantic,
    reason = "generated code"
)]
pub mod v1 {
    include!("generated/repo.rs");

    /// The messages of the errors of the package `urd.repo.v1`, which a failed call
    /// carries as the detail of its Connect error.
    pub mod error {
        include!("generated/error.rs");
    }
}

/// The name of the service, as it appears in the path of a call.
pub const SERVICE: &str = "urd.repo.v1.Repo";

/// The full name of the message every failed call carries as the detail of its error.
pub const ERROR_DETAIL: &str = "urd.repo.v1.RepoError";
