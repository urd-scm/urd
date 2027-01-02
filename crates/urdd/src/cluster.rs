//! The cluster: nodes that know each other by certificates of the cluster's own authority.
//!
//! **Made** with `urdd cluster init`, on the data folder of the first node: a new
//! authority, an Ed25519 key and a self-signed certificate made with the folder's random
//! source, whose key stays in the folder (`cluster/authority/key.pem`, private); and the
//! node's own certificate, signed by it. That node holds the authority.
//!
//! **Joined** with a join token: `urdd cluster join-token --roles ROLES` on the
//! authority's node mints one, which joins one node, with some or all of its roles, within
//! its time, one hour by default and at most 7 days. `urdd cluster join ADDRESS
//! --token-file FILE` on the new node, or `urdd serve --join ADDRESS --token-file FILE`,
//! on a data folder with no repository, draws the node a new number, makes its key where
//! it runs, and sends the token and the public key to the authority's node, only once that
//! node proved it holds the authority the token names; it gets a certificate back, which
//! it checks in full. A server with repositories is the first node of its own cluster, and
//! never joins another; and a node that left a cluster never joins again under its number. See [`urd_ca::join`] for the
//! connection, and [below](#a-join-on-the-authoritys-node) for the checks of the
//! authority's node.
//!
//! **Served** on `cluster.listen` by `urdd serve`, whose address is the node's in the
//! cluster's directory: links between nodes, TLS 1.3 both ways,
//! each side presenting its node's certificate and checking the other's against the
//! authority at every handshake, revoked serials included; and, on the authority's node,
//! joins. A service on a link learns who calls, its node and its roles, from the
//! connection's extensions ([`urd_ca::Peer`]); a node opens a link with
//! [`Node::client`], or [`urd_ca::Links::connect`] for a stream of its own.
//!
//! **Renewed** at two thirds of a certificate's life, 7 days by default
//! (`cluster.cert_ttl`): the node makes a new key and asks the authority's node for a
//! certificate over a link its current certificate opens; the authority's node renews its
//! own itself. Past its end, a certificate opens no link and renews nothing: the node
//! joins again, with a new token.
//!
//! **Removed** with `urdd cluster remove-node NODE` on the authority's node: the node is
//! added to `cluster/revoked`, refused whatever certificate it shows, with every
//! certificate its authority made for it, and written in the cluster's directory, whose
//! every replica then refuses it, whatever list its own folder holds. A server that holds the folder takes the
//! removal through its admin listener, at once: its handshakes refuse the node, its links
//! with the node are closed, and no call on a link is served to it. Without a server, the
//! command writes the list on the folder, which a server reads again every few seconds,
//! closing the links of the certificates refused since. In either case a renewal is
//! checked against the list as it is on disk at the call, so a node removed renews nothing,
//! whatever link it still holds. The node is removed for ever: its folder joins again
//! only emptied, as a new node, with a new token.
//!
//! A server reads its node at its start: after `urdd cluster init` or `urdd cluster join`
//! on a folder a server holds, the server is started again to serve the cluster.
//!
//! The files are those of [`urd_ca::store`], under the data folder's `cluster/`.
//!
//! # A join, on the authority's node
//!
//! In this order, each step refusing before the next:
//!
//! 1. the connection is a join's: its greeting offered the protocol of joins by ALPN, and
//!    this node holds the authority, whose own certificate and key answered it. A join on
//!    a link is refused, and so is a renewal or a greeting on a join's connection;
//! 2. the joins and renewals answered a second are bounded by a token bucket of our own
//!    ([`JOINS_PER_SECOND`]), so that no one tries tokens at speed;
//! 3. the token, the node's number, its public key and the roles asked read; the text of
//!    the token is wiped from the request once read;
//! 4. one join, renewal or removal at a time from here: the token is checked
//!    ([`urd_ca::tokens::TokenStore::check`]: its secret in constant time, its expiry, its
//!    roles); then the node must hold no certificate that is still valid and not revoked;
//!    then it must never have left the cluster: neither removed, in the list of revoked
//!    certificates, nor forgotten by the directory; then the token is used ([`urd_ca::tokens::TokenStore::consume`]), durably; only then is the
//!    certificate made, recorded, and given, with the number of the authority's node, which
//!    the node's renewals must reach. A refused join leaves the token unused. A crash after
//!    the use and before the answer loses the token: a new one is minted, and the node
//!    joins again.
//!
//! No refusal says more than why: never the token, and the same words for a token never
//! made as for one whose secret is wrong. The log says who joined, with which roles and
//! which certificate, and the id of the token, which is not secret.
//!
//! # A renewal, on the authority's node
//!
//! On a link only, whose certificate names the node; through the same bucket; then, one at
//! a time with the joins and the removals, the list of revoked certificates is read from
//! the disk, not from the copy the node reads every few seconds, and a certificate
//! revoked, or any of a node removed, is refused. Only then is a certificate made for the
//! new key, of the same node and roles. The node that renews opens its link to the
//! authority's node alone: another node at that address is refused at the handshake.

mod commands;
mod links;
mod node;
mod service;
mod status;

use std::fmt;
use std::path::PathBuf;
use std::time::SystemTime;

use connectrpc::{ConnectError, ErrorCode};
use urd_ca::{AuthorityError, LinkError, Revocations, StoreError};

use crate::folder::FolderError;

pub(crate) use commands::ClusterAdmin;
pub use commands::{
    Greeting, Member, drain_node, hello, init, join, join_token, read_token_file, remove_node,
    show, status,
};
pub use links::{RaftLinks, raft_roles};
pub use node::{LOOK_EVERY, Node, RENEW_RETRY, Record, never_sent};
pub use service::JOINS_PER_SECOND;

/// The package `urd.cluster.v1`: the cluster's service and its messages, generated from
/// `proto/urd/cluster/v1/cluster.proto`. A test generates it again, and fails if it
/// differs: after a change to the definition, run `URD_PROTO_WRITE=1 cargo test -p urdd
/// --test it generated`.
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
    include!("generated/cluster.rs");
}

/// The name of the service, in the paths of its calls.
pub const SERVICE: &str = "urd.cluster.v1.Cluster";

/// The authority a client names in the calls of a link or a join: no name of the network,
/// as the certificates name nodes, not hosts.
const LINK_AUTHORITY: &str = "node.urd.invalid";

/// Why a command of the cluster, or the cluster side of a server, failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum ClusterError {
    /// The data folder could not be used.
    Folder(FolderError),
    /// A file of the cluster could not be read or written, or a value was out of range.
    Store(StoreError),
    /// The folder is in no cluster.
    NoCluster {
        /// The folder.
        dir: PathBuf,
    },
    /// The folder is in a cluster already.
    InCluster {
        /// The folder.
        dir: PathBuf,
    },
    /// The folder does not hold the cluster's authority.
    NotAuthority {
        /// The folder.
        dir: PathBuf,
    },
    /// The authority could not make a certificate.
    Authority(AuthorityError),
    /// A link or a join's connection failed, or a certificate was refused.
    Link(LinkError),
    /// The server that holds the data folder could not be reached.
    Command(crate::admin::CommandError),
    /// The node at the other end refused the call, or the call failed on its way.
    Refused {
        /// Its code, as Connect names it.
        code: ErrorCode,
        /// What the node or the network said.
        message: String,
    },
    /// A value does not read, or does not fit.
    Invalid(String),
    /// This node's certificate has expired.
    Expired {
        /// Its last second.
        not_after: SystemTime,
    },
    /// This node left the cluster once: it joins again only under a new number, with an
    /// empty data folder.
    Left {
        /// The node.
        node: urd_ca::NodeId,
    },
    /// The cluster's directory could not be read or changed.
    Directory(String),
}

impl fmt::Display for ClusterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Folder(error) => write!(f, "{error}"),
            Self::Store(error) => write!(f, "{error}"),
            Self::NoCluster { dir } => write!(
                f,
                "{} is in no cluster: `urdd cluster init` makes one, `urdd cluster join` joins one",
                dir.display()
            ),
            Self::InCluster { dir } => write!(f, "{} is in a cluster already", dir.display()),
            Self::NotAuthority { dir } => write!(
                f,
                "{} does not hold the cluster's authority: run this on the node that made the \
                 cluster",
                dir.display()
            ),
            Self::Authority(error) => write!(f, "{error}"),
            Self::Link(error) => write!(f, "{error}"),
            Self::Command(error) => write!(f, "{error}"),
            Self::Refused { code, message } => write!(f, "{message} ({})", code.as_str()),
            Self::Invalid(why) => f.write_str(why),
            Self::Expired { not_after } => write!(
                f,
                "this node's certificate of the cluster expired at {}: join the cluster again, \
                 with a new token",
                shown(*not_after)
            ),
            Self::Left { node } => f.write_str(&service::left(*node)),
            Self::Directory(why) => write!(f, "the directory of the cluster: {why}"),
        }
    }
}

impl std::error::Error for ClusterError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Folder(error) => Some(error),
            Self::Store(error) => Some(error),
            Self::Link(error) => Some(error),
            Self::Command(error) => Some(error),
            _ => None,
        }
    }
}

impl From<FolderError> for ClusterError {
    fn from(error: FolderError) -> Self {
        Self::Folder(error)
    }
}

impl From<StoreError> for ClusterError {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

impl From<ConnectError> for ClusterError {
    fn from(error: ConnectError) -> Self {
        Self::Refused {
            code: error.code,
            message: error
                .message
                .clone()
                .unwrap_or_else(|| error.code.as_str().to_owned()),
        }
    }
}

/// The host and the port of `address`: `host:port`, or `[v6]:port`.
///
/// # Errors
///
/// [`ClusterError::Invalid`] if it is not one.
pub fn split_address(address: &str) -> Result<(String, u16), ClusterError> {
    let invalid = || {
        ClusterError::Invalid(format!(
            "{address:?} is not a host and a port, such as \"10.0.0.1:7702\" or \"[::1]:7702\""
        ))
    };
    let (host, port) = match address.strip_prefix('[') {
        Some(rest) => rest.split_once("]:").ok_or_else(invalid)?,
        None => address.rsplit_once(':').ok_or_else(invalid)?,
    };
    let port: u16 = port.parse().map_err(|_| invalid())?;
    if host.is_empty() || host.contains(['[', ']', '/', '@']) || port == 0 {
        return Err(invalid());
    }
    Ok((host.to_owned(), port))
}

/// The router of the cluster's service `service`, of the metadata's `meta` and of the
/// store's `store`, all behind the check of [`NotRevoked`].
fn router<E: urd_env::Env>(
    service: service::Service<E>,
    meta: crate::meta::Service<E>,
    store: crate::store::Service<E>,
    revocations: Revocations,
) -> axum::Router {
    let services = connectrpc::Chain(
        connectrpc::Chain(
            pb::ClusterServer::new(service),
            crate::meta::pb::MetaServer::new(meta),
        ),
        crate::store::pb::StoreServer::new(store),
    );
    // A store node's call carries an object whole, up to the largest a repository takes.
    let limits = connectrpc::Limits::default()
        .with_max_message_size(urd_rpc::MAX_MESSAGE_BYTES)
        .with_max_request_body_size(urd_rpc::MAX_MESSAGE_BYTES);
    let service = connectrpc::ConnectRpcService::new(services)
        .with_limits(limits)
        .with_interceptor(NotRevoked::new(revocations));
    axum::Router::new().fallback_service(service)
}

/// The check of every call on a link, before any service: the caller's certificate must
/// not be revoked, nor its node removed, in the list as it is now. A link open before a
/// removal serves nothing after the list changed, even before it is closed. A join's
/// connection, which has no caller, goes through: the service refuses anything but a join
/// on it.
///
/// Every service served on the links of a node goes behind it, with the node's list
/// ([`Node::revocations`]).
#[derive(Debug)]
pub struct NotRevoked(Revocations);

impl NotRevoked {
    /// The check against the list `revocations`.
    pub fn new(revocations: Revocations) -> Self {
        Self(revocations)
    }
}

#[connectrpc::async_trait]
impl connectrpc::Interceptor for NotRevoked {
    async fn intercept_head(
        &self,
        head: &mut connectrpc::RequestHead<'_>,
    ) -> Result<(), ConnectError> {
        match head.extensions().get::<urd_ca::Peer>() {
            Some(peer) if self.0.refuses(peer) => Err(ConnectError::permission_denied(
                "the certificate of this link is revoked, or its node was removed from the cluster",
            )),
            _ => Ok(()),
        }
    }
}

/// `at`, for the log and for people: see [`urd_ca::utc`].
pub fn shown(at: SystemTime) -> String {
    urd_ca::utc(at)
}
