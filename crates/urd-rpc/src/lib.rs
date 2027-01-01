//! A repository over the network: a server that offers any repository's interface, and a
//! client that is one.
//!
//! The interface of a repository, [`RepoApi`](urd_engine::RepoApi), is the same whether the
//! repository is an engine in the caller's process or one on a server: [`RemoteClient`]
//! implements it, call for call, with the same answers, the same errors and the same bounds.
//! No caller can tell the two apart, but by the time a call takes, and by
//! [`Error::Transport`](urd_engine::Error::Transport), which says that the network failed
//! on the way.
//!
//! # On the wire
//!
//! The service is `urd.repo.v1.Repo` of `urd-proto`: one unary method per call of the
//! interface. A server speaks Connect, with binary or JSON messages, gRPC and gRPC-Web, on
//! HTTP/1.1 and HTTP/2 without TLS. The repository is named by the path of the URL:
//! `POST /mono/urd.repo.v1.Repo/HasContents` calls `has_contents` on the repository `mono`.
//!
//! Ids travel as their bytes, and objects (changesets, the nodes of file-change lists,
//! tags) as their canonical encodings, which each side decodes and checks: neither trusts
//! the other.
//!
//! A failed call carries the repository's error as the detail of its Connect error, with a
//! Connect code for its class; the client gives back the error itself. An answer the client
//! can't read, or whose code does not go with its error, is a failure of the network.
//!
//! # Readable views
//!
//! Beside it, the same server offers `urd.view.v1.View`, read only, at the same paths
//! (`/mono/urd.view.v1.View/Diff`): changesets and history decoded, diffs of files with
//! their hunks, revisions resolved, in plain messages, for tools that don't read Urd's
//! encodings (a forge in another language). What it answers is computed by `urd-view`, as
//! the command line computes it.
//!
//! # Objects
//!
//! For the repositories whose store of objects its [`Resolve`] gives
//! ([`Resolve::objects`]), the server offers `urd.objects.v1.Objects` too, at the same paths
//! (`/mono/urd.objects.v1.Objects/Get`): objects by their ids, sent as the frames their store
//! holds them in; every node of a tree in one call; and objects stored, checked first. A
//! client reaches it with [`RemoteClient::objects`], and fetches a tree and its contents into
//! a store with [`ObjectsClient::fetch`]. Each side checks every frame the other sends.
//!
//! # Refs as they move
//!
//! For the repositories whose feed of refs its [`Resolve`] gives ([`Resolve::ref_feed`]),
//! the server offers `urd.watch.v1.Watch` too (`/mono/urd.watch.v1.Watch/WatchRefs`): the
//! heads of refs as they are, then each move, as the server makes it. The server tells the
//! feed of every ref it makes or moves before it answers the call that did, so a watcher,
//! such as the daemon of a machine that keeps refs for its commands
//! ([`RemoteClient::watch_refs`]), hears of a move about when the mover does.
//!
//! # Workspaces as they move
//!
//! For the repositories whose feed of workspaces its [`Resolve`] gives
//! ([`Resolve::workspace_feed`]), the watch serves workspaces too
//! (`/mono/urd.watch.v1.Watch/WatchWorkspaces`): for each workspace named, the moves of its
//! log after the version the watcher holds it at, or the workspace as it is, then each move.
//! The repository tells the feed of each move once it committed, and the log gives what a
//! watcher would miss, so a watcher ([`RemoteClient::watch_workspaces`]) sees every version
//! of each workspace, in order and once, across a cut stream and a watch opened again.
//!
//! # Attestations
//!
//! The same server offers `urd.attest.v1.Attestations` too
//! (`/mono/urd.attest.v1.Attestations/List`): statements of a user about the change of a
//! changeset, by its patch id, or about its tree, made, listed, revoked and logged. The
//! author of each is the user the repository acts for, from the caller's token; a caller
//! revokes its own, and a token that administers the repository any.
//!
//! # Attachments
//!
//! And `urd.attach.v1.Attachments` (`/mono/urd.attach.v1.Attachments/List`): named contents
//! tied to the repository, to a workspace or to a change by its change id, set, read,
//! listed, removed, redacted and logged, each version of each kept in its history and read
//! back. Any reader reads them; a writer writes those of a change, and of a workspace it
//! writes; a token that administers the repository writes those of the repository and
//! redacts any.
//!
//! # Connections
//!
//! Both sides reach the network through the environment ([`urd_env::Env::net`]): a server
//! serves a listener of the environment ([`serve`]), and a client opens its connection
//! with the environment's network. So the same code runs over the real network and in the
//! simulation.
//!
//! A client of an `https` URL speaks TLS over that connection, and checks the server's
//! certificate against the system's roots of trust, or against roots it is given
//! ([`RemoteClient::with_roots`]); a client of an `http` URL speaks plain text, which a
//! caller keeps for servers on the loopback.
//!
//! # Tokens
//!
//! A server that takes calls from others checks a token on every call, before its body is
//! read: a [`Guard`] among the interceptors of [`router_with`], with what each method needs
//! from one table, [`CLASSES`]. A client sends its token with [`RemoteClient::with_token`].
//! A call refused for its token fails with
//! [`TransportKind::Unauthenticated`](urd_engine::TransportKind::Unauthenticated) when it
//! has no good token, [`TransportKind::Denied`](urd_engine::TransportKind::Denied) when its
//! token reads the repository and does not allow the call, and
//! [`TransportKind::NoRepository`](urd_engine::TransportKind::NoRepository) when it does
//! not read it, as for a repository that is not there. A server may let anyone read its
//! public repositories, with no token ([`Guard::with_public`]). The tokens themselves are
//! `urd-auth`'s.
//!
//! # The workspace of a call
//!
//! A client made for one workspace ([`RemoteClient::in_workspace`]) names it in the header
//! [`WORKSPACE_HEADER`] of every call: the server finds it among the extensions of the call
//! ([`InWorkspace`]), and acts in that workspace, its objects in the workspace's bubble (see
//! `urd_engine`'s bubbles). A call with no such header acts in none, as before bubbles; a
//! header whose value is no workspace's name is ignored.
//!
//! There are no retries here: a server adds its own layers to the [`router`], and a client
//! adds its headers with [`RemoteClient::with_headers`].

mod amending;
mod attach;
mod attest;
mod auth;
mod client;
mod errors;
mod landing;
mod objects;
mod regions;
mod server;
mod syncing;
mod view;
mod watch;
mod wire;

pub use auth::{CLASSES, Guard, OWNED, Passed, Public, SIGNED, Writes, class};
pub use client::{
    DEFAULT_TIMEOUT, Encoding, HeaderHook, InvalidUrl, MOVED_TO, Protocol, RemoteClient,
};
pub use errors::{RemoteCause, connect_error};
pub use objects::{
    Answer, BadAnswer, FetchProgress, Fetched, MAX_EXPANDED, MAX_OBJECT_IDS, Object, ObjectStore,
    ObjectsClient, ObjectsError, PART_BYTES, Part, Trees, Wrong, expanded, expanded_in,
};
pub use server::{
    Found, InWorkspace, Resolve, ServiceOptions, WORKSPACE_HEADER, called_repo, router,
    router_with, router_with_objects, serve,
};
pub use view::DEFAULT_PAGE;
pub use watch::{
    MAX_WATCHED, MOVES_BEHIND, RefFeed, RefPart, RefWatch, WATCH_BEAT, WATCH_SILENCE,
    WorkspaceEvent, WorkspaceFeed, WorkspacePart, WorkspaceWatch,
};

/// The most bytes a server reads of a request, and a client of an answer: twice the most
/// bytes of a call of a repository ([`MAX_CALL_BYTES`](urd_engine::MAX_CALL_BYTES)), and
/// room for the framing.
///
/// A call at a repository's bound, encoded as JSON (whose base64 makes bytes a third
/// larger), still gets there; so does one past the bound, which the repository then refuses
/// as it refuses it in the caller's process.
pub const MAX_MESSAGE_BYTES: usize = 2 * MAX_CALL_BYTES_USIZE + (1 << 20);

/// [`urd_engine::MAX_CALL_BYTES`], as a `usize`: 64 MiB fits in the `usize` of every
/// platform Urd runs on.
#[allow(
    clippy::cast_possible_truncation,
    reason = "64 MiB fits in the usize of every platform Urd runs on"
)]
const MAX_CALL_BYTES_USIZE: usize = urd_engine::MAX_CALL_BYTES as usize;
