//! The interface of a repository over the network: its protobuf definitions, in `proto/`,
//! and the Rust generated from them.
//!
//! The definitions are the contract, shared with clients in other languages:
//!
//! - `urd.repo.v1.Repo`, with one unary method for each call of a repository, and the
//!   messages of its errors, which a failed call carries as the detail of its Connect
//!   error. Objects travel as their canonical encodings, which each side decodes and checks.
//! - `urd.view.v1.View`, read only, for tools that don't read those encodings (a forge in
//!   another language): changesets and history decoded, diffs of files with their hunks,
//!   revisions resolved. Its messages are plain: strings, numbers, ids as bytes with their
//!   hex digits beside them.
//! - `urd.objects.v1.Objects`, the objects themselves by their ids, as the frames a
//!   repository stores them in: fetched one list of ids at a time, or every node of the
//!   trees under a root in one call, looked for, and stored. A client never says what it
//!   holds, so every answer depends on the request alone.
//! - `urd.watch.v1.Watch`, the refs and the workspaces of a repository as they move: their
//!   heads as they are, then each move, pushed by the server as it makes it, so that a
//!   reader that keeps refs (the daemon of a machine) never asks for them again; and for a
//!   workspace, from its log, every move after a version the watcher held it at.
//! - `urd.regions.v1.Regions`, the regions of a repository: the folders whose files'
//!   contents only their readers read, listed by any reader, changed by an admin, with the
//!   log of every change.
//! - `urd.node.v1.Workspaces`, the virtual working copies of a machine's daemon: mounted,
//!   unmounted, listed, and the status of each, asked of the daemon by its own user.
//! - `urd.attest.v1.Attestations`, the attestations of a repository: statements of a user
//!   about the change of a changeset, by its patch id, or about its tree, made, listed and
//!   revoked, with the log of every one.
//! - `urd.attach.v1.Attachments`, the attachments of a repository: named contents tied to
//!   the repository, a workspace or a change by its change id, set, read, listed, removed
//!   and redacted, with the log of every one.
//! - `urd.auth.v1.Auth`, signing in to a server with an SSH key: a challenge, signed with
//!   the key as `ssh-keygen -Y sign` signs, for a token of the user and the key, which
//!   allows at each call what the user may do then.
//! - `urd.auth.v1.Tokens`, tokens a server mints for a user at the call of a service that
//!   acts for people, such as a forge, which holds the mint right of some repositories: the
//!   user's own grants there at each call, reading or writing, for 15 minutes at most.
//! - `urd.users.v1.Users`, the users of a server: their SSH keys and what each may do on
//!   each repository, shown and changed by an admin, by a holder of the users right of some
//!   repositories, or by a user for its own keys.
//! - `urd.repos.v1.Repos`, the repositories of a server: made with their first grants in
//!   one step, by an admin or a holder of the create right, such as a forge; listed as the
//!   caller reads them; and set public, read by calls with no token, or private.
//!
//! They say what goes over the wire and nothing of how a repository answers: the crate that
//! serves a repository converts between these messages and the repository's own values,
//! and checks every value it is given.
//!
//! `buf.yaml` and `buf.gen.yaml`, beside `proto/`, let a client in TypeScript generate its
//! code from a commit of this repository with `buf generate`: that code is not kept here.
//!
//! # Generated code
//!
//! The Rust in `src/generated` is generated from the definitions and kept in the source
//! tree, so that a build needs no protobuf compiler. A test generates it again, with a
//! compiler written in Rust, and fails if it differs: after a change to a definition, run
//! `URD_PROTO_WRITE=1 cargo test -p urd-proto --test it generated` and read the difference.
//!
//! - `repo.rs`: the service (the trait a server implements, and the client behind the
//!   feature `client`) and its messages, with their borrowed views, which the service
//!   decodes requests into, and their JSON encoding, which Connect's JSON protocol needs.
//! - `error.rs`: the messages of the errors, without views or JSON: a Connect error carries
//!   its detail as protobuf bytes, whatever the encoding of the call.
//!
//! - `view.rs`: the service of the views and its messages, in the package `urd.view.v1`.
//! - `objects.rs`: the service of objects and its messages, in the package
//!   `urd.objects.v1`.
//! - `watch.rs`: the watch of refs and of workspaces and its messages, in the package
//!   `urd.watch.v1`.
//! - `regions.rs`: the service of regions and its messages, in the package
//!   `urd.regions.v1`.
//! - `node.rs`: the service of a daemon's virtual working copies and its messages, in the
//!   package `urd.node.v1`.
//! - `attest.rs`: the service of attestations and its messages, in the package
//!   `urd.attest.v1`.
//! - `attach.rs`: the service of attachments and its messages, in the package
//!   `urd.attach.v1`.
//! - `auth.rs`: the services of signing in and of minted tokens, and their messages, in the
//!   package `urd.auth.v1`.
//! - `users.rs`: the service of users and its messages, in the package `urd.users.v1`.
//! - `repos.rs`: the service of repositories and its messages, in the package
//!   `urd.repos.v1`.
//!
//! The first two are of the package `urd.repo.v1`: the first is [`v1`], the second
//! [`v1::error`]. The third is [`view::v1`], the fourth [`objects::v1`], the fifth
//! [`watch::v1`], the sixth [`regions::v1`], the seventh [`node::v1`], the eighth
//! [`attest::v1`], the ninth [`attach::v1`], the tenth [`auth::v1`], the eleventh
//! [`users::v1`], the twelfth [`repos::v1`].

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

/// The package `urd.view.v1`: the readable views of a repository.
pub mod view {
    /// The package `urd.view.v1`: the service of the views and its messages.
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
        include!("generated/view.rs");
    }
}

/// The package `urd.objects.v1`: the objects of a repository, by their ids.
pub mod objects {
    /// The package `urd.objects.v1`: the service of objects and its messages.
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
        include!("generated/objects.rs");
    }
}

/// The package `urd.watch.v1`: the refs and the workspaces of a repository, as they move.
pub mod watch {
    /// The package `urd.watch.v1`: the watch of refs and of workspaces, and its messages.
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
        include!("generated/watch.rs");
    }
}

/// The package `urd.regions.v1`: the regions of a repository.
pub mod regions {
    /// The package `urd.regions.v1`: the service of regions and its messages.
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
        include!("generated/regions.rs");
    }
}

/// The package `urd.node.v1`: the virtual working copies of a machine's daemon.
pub mod node {
    /// The package `urd.node.v1`: the service of the virtual working copies and its
    /// messages.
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
        include!("generated/node.rs");
    }
}

/// The package `urd.attest.v1`: the attestations of a repository.
pub mod attest {
    /// The package `urd.attest.v1`: the service of attestations and its messages.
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
        include!("generated/attest.rs");
    }
}

/// The package `urd.attach.v1`: the attachments of a repository.
pub mod attach {
    /// The package `urd.attach.v1`: the service of attachments and its messages.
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
        include!("generated/attach.rs");
    }
}

/// The package `urd.auth.v1`: signing in with an SSH key, and tokens minted for users.
pub mod auth {
    /// The package `urd.auth.v1`: the services of signing in and of minted tokens, and
    /// their messages.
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
        include!("generated/auth.rs");
    }
}

/// The package `urd.users.v1`: the users of a server.
pub mod users {
    /// The package `urd.users.v1`: the service of users and its messages.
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
        include!("generated/users.rs");
    }
}

/// The package `urd.repos.v1`: the repositories of a server.
pub mod repos {
    /// The package `urd.repos.v1`: the service of repositories and its messages.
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
        include!("generated/repos.rs");
    }
}

/// The name of the service, as it appears in the path of a call.
pub const SERVICE: &str = "urd.repo.v1.Repo";

/// The name of the service of the views, as it appears in the path of a call.
pub const VIEW_SERVICE: &str = "urd.view.v1.View";

/// The name of the service of objects, as it appears in the path of a call.
pub const OBJECTS_SERVICE: &str = "urd.objects.v1.Objects";

/// The name of the watch of refs and of workspaces, as it appears in the path of a call.
pub const WATCH_SERVICE: &str = "urd.watch.v1.Watch";

/// The name of the service of regions, as it appears in the path of a call.
pub const REGIONS_SERVICE: &str = "urd.regions.v1.Regions";

/// The name of the service of a daemon's virtual working copies, as it appears in the path
/// of a call.
pub const WORKSPACES_SERVICE: &str = "urd.node.v1.Workspaces";

/// The name of the service of attestations, as it appears in the path of a call.
pub const ATTEST_SERVICE: &str = "urd.attest.v1.Attestations";

/// The name of the service of attachments, as it appears in the path of a call.
pub const ATTACH_SERVICE: &str = "urd.attach.v1.Attachments";

/// The name of the service of signing in, as it appears in the path of a call.
pub const AUTH_SERVICE: &str = "urd.auth.v1.Auth";

/// The name of the service of the tokens a server mints for its users, at the call of a
/// service that acts for them, as it appears in the path of a call.
pub const TOKENS_SERVICE: &str = "urd.auth.v1.Tokens";

/// The name of the service of users, as it appears in the path of a call.
pub const USERS_SERVICE: &str = "urd.users.v1.Users";

/// The name of the service of repositories, as it appears in the path of a call.
pub const REPOS_SERVICE: &str = "urd.repos.v1.Repos";

/// The full name of the detail of the error `already_exists` of a making of a repository.
pub const TAKEN_DETAIL: &str = "urd.repos.v1.Taken";

/// The full name of the message every failed call carries as the detail of its error.
pub const ERROR_DETAIL: &str = "urd.repo.v1.RepoError";
