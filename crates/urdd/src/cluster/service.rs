//! The cluster's service, as a node serves it: `Join` on a join connection to the
//! authority's node; `Renew`, `Hello`, `Message` and `Admit` on a link.
//!
//! A join is checked as [the module](super#a-join-on-the-authoritys-node) says; a renewal
//! gives the node of the link's certificate a new certificate of the same node and roles,
//! for a new key; a greeting says which node answers and which calls.

use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use connectrpc::server::PeerAddr;
use connectrpc::{ConnectError, RequestContext, Response, ServiceRequest, ServiceResult};
use tokio::time::Instant;
use urd_ca::store::TokenError;
use urd_ca::{Authority, JoinToken, NodeId, Peer, PublicKey, Role, Roles, Validity};
use urd_env::Env;
use zeroize::Zeroize as _;

use super::Node;
use super::pb;

/// The joins a node answers a second, at most, and at once.
pub const JOINS_PER_SECOND: u32 = 10;

/// The mark of a join connection, in its extensions: the calls on it are joins.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Joining;

/// The bucket of joins: [`JOINS_PER_SECOND`] of them, refilled as time goes.
#[derive(Debug)]
pub(crate) struct Bucket {
    /// The joins it lets through now.
    left: f64,
    /// When it was last filled.
    at: Instant,
}

impl Bucket {
    /// A full bucket.
    pub(crate) fn new() -> Self {
        Self {
            left: f64::from(JOINS_PER_SECOND),
            at: Instant::now(),
        }
    }

    /// Whether a join goes through now; if so, it is counted.
    fn take(&mut self) -> bool {
        let now = Instant::now();
        let per_second = f64::from(JOINS_PER_SECOND);
        let refill = now.duration_since(self.at).as_secs_f64() * per_second;
        self.left = (self.left + refill).min(per_second);
        self.at = now;
        if self.left >= 1.0 {
            self.left -= 1.0;
            true
        } else {
            false
        }
    }
}

/// What a node keeps to answer joins: its bucket, and the lock that takes them one at a
/// time.
#[derive(Debug)]
pub(crate) struct Joins {
    bucket: Mutex<Bucket>,
    /// Taken by each join, each renewal and each removal, one at a time.
    pub(super) one: tokio::sync::Mutex<()>,
}

impl Joins {
    pub(crate) fn new() -> Self {
        Self {
            bucket: Mutex::new(Bucket::new()),
            one: tokio::sync::Mutex::new(()),
        }
    }

    /// Whether a join or a renewal goes through the bucket now.
    fn take(&self) -> bool {
        self.bucket
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }
}

/// The service of the node `node`.
pub(crate) struct Service<E: Env> {
    pub(crate) node: Arc<Node<E>>,
}

#[allow(
    refining_impl_trait,
    reason = "each answer is of the call's own message"
)]
impl<E: Env> pb::Cluster for Service<E> {
    fn join(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, pb::JoinRequest>,
    ) -> impl Future<Output = ServiceResult<pb::JoinResponse>> + Send {
        let joining = ctx.extensions().get::<Joining>().is_some();
        let from = ctx.extensions().get::<PeerAddr>().map(|peer| peer.0);
        let request = request.to_owned_message();
        async move {
            if !joining {
                return Err(ConnectError::permission_denied(
                    "a join comes on a join connection, to the node of the authority",
                ));
            }
            let answer = join(&self.node, request).await;
            if let Err(error) = &answer {
                tracing::info!(
                    target: "urdd::cluster",
                    from = ?from,
                    "a join refused: {}",
                    error.message.as_deref().unwrap_or_default()
                );
            }
            Response::ok(answer?)
        }
    }

    fn renew(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, pb::RenewRequest>,
    ) -> impl Future<Output = ServiceResult<pb::RenewResponse>> + Send {
        let peer = ctx.extensions().get::<Peer>().cloned();
        let request = request.to_owned_message();
        async move {
            let peer =
                peer.ok_or_else(|| ConnectError::unauthenticated("a renewal comes on a link"))?;
            Response::ok(renew(&self.node, &peer, &request).await?)
        }
    }

    fn message(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, pb::MessageRequest>,
    ) -> impl Future<Output = ServiceResult<pb::MessageResponse>> + Send {
        let peer = ctx.extensions().get::<Peer>().cloned();
        let (group, message) = (request.group, request.message.to_vec());
        let inbound = self.node.inbound();
        async move {
            let peer =
                peer.ok_or_else(|| ConnectError::unauthenticated("a message comes on a link"))?;
            if !peer.roles.contains(Role::Meta) {
                return Err(ConnectError::permission_denied(
                    "the messages of the groups come from the nodes with the role meta",
                ));
            }
            let inbound = inbound
                .ok_or_else(|| ConnectError::failed_precondition("this node runs no groups yet"))?;
            let from = urd_raft::Peer {
                id: peer.node.get(),
                roles: super::raft_roles(peer.roles),
            };
            // A refusal says that the message never reached its group, as the caller's
            // links read it back; anything else may have.
            let reply =
                inbound
                    .handle(from, group, message)
                    .await
                    .map_err(|error| match error {
                        urd_raft::LinkError::Refused(why)
                        | urd_raft::LinkError::Unreachable(why) => {
                            ConnectError::failed_precondition(why)
                        }
                        urd_raft::LinkError::Timeout => {
                            ConnectError::deadline_exceeded("no reply from the group in time")
                        }
                        urd_raft::LinkError::BadReply(why) => ConnectError::internal(why),
                    })?;
            Response::ok(pb::MessageResponse {
                reply,
                ..Default::default()
            })
        }
    }

    fn admit(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, pb::AdmitRequest>,
    ) -> impl Future<Output = ServiceResult<pb::AdmitResponse>> + Send {
        let peer = ctx.extensions().get::<Peer>().cloned();
        let request = request.to_owned_message();
        async move {
            let peer =
                peer.ok_or_else(|| ConnectError::unauthenticated("an entry comes on a link"))?;
            admit(&self.node, &peer, &request).await?;
            Response::ok(pb::AdmitResponse::default())
        }
    }

    fn record(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, pb::RecordRequest>,
    ) -> impl Future<Output = ServiceResult<pb::RecordResponse>> + Send {
        let peer = ctx.extensions().get::<Peer>().cloned();
        let request = request.to_owned_message();
        async move {
            let peer =
                peer.ok_or_else(|| ConnectError::unauthenticated("a record comes on a link"))?;
            record(&self.node, &peer, request).await?;
            Response::ok(pb::RecordResponse::default())
        }
    }

    fn hello(
        &self,
        ctx: RequestContext,
        _: ServiceRequest<'_, pb::HelloRequest>,
    ) -> impl Future<Output = ServiceResult<pb::HelloResponse>> + Send {
        let peer = ctx.extensions().get::<Peer>().cloned();
        async move {
            let peer =
                peer.ok_or_else(|| ConnectError::unauthenticated("a greeting comes on a link"))?;
            let links = self.node.links();
            Response::ok(pb::HelloResponse {
                node: links.node().to_string(),
                roles: links.roles().to_string(),
                caller: peer.node.to_string(),
                caller_roles: peer.roles.to_string(),
                caller_serial: peer.serial.to_string(),
                ..Default::default()
            })
        }
    }
}

/// How long an entry into the directory waits for it to open.
const ADMIT_WAIT: Duration = Duration::from_secs(30);

/// Adds the node `peer`, which called on a link, to the directory of `node`, at the
/// address `request` gives, with the roles of its certificate: unless it left the cluster
/// once.
async fn admit<E: Env>(
    node: &Node<E>,
    peer: &Peer,
    request: &pb::AdmitRequest,
) -> Result<(), ConnectError> {
    super::split_address(&request.address)
        .map_err(|error| ConnectError::invalid_argument(error.to_string()))?;
    let directory = node.directory().wait(ADMIT_WAIT).await?;
    let id = peer.node.get();
    let map = directory
        .fresh_map()
        .await
        .map_err(|error| ConnectError::unavailable(error.to_string()))?;
    if map.left(id) {
        return Err(ConnectError::failed_precondition(left(peer.node)));
    }
    let info = urd_raft::NodeInfo::new(request.address.clone(), super::raft_roles(peer.roles));
    let member =
        urd_raft::Member::new(info, request.domain.clone()).with_capacity(request.capacity.max(1));
    directory
        .join(id, member)
        .await
        .map_err(|error| ConnectError::unavailable(error.to_string()))?;
    tracing::info!(
        target: "urdd::cluster",
        node = %peer.node,
        roles = %peer.roles,
        address = %request.address,
        "a node entered the directory of the cluster"
    );
    Ok(())
}

/// Records the change of `request` in the directory of `node`, for the caller `peer`: a
/// store node's move, or the state of a namespace from a node that serves repositories.
async fn record<E: Env>(
    node: &Node<E>,
    peer: &Peer,
    request: pb::RecordRequest,
) -> Result<(), ConnectError> {
    use pb::__buffa::oneof::record_request::Change;
    let Some(directory) = node.directory().get() else {
        return Err(ConnectError::failed_precondition(
            "this node runs no replica of the directory",
        ));
    };
    let unavailable = |error: urd_meta::MetaError| ConnectError::unavailable(error.to_string());
    match request.change {
        Some(Change::Moved(epoch)) => {
            if !peer.roles.contains(Role::Store) {
                return Err(ConnectError::permission_denied(
                    "a move is recorded by a store node",
                ));
            }
            directory
                .moved(peer.node.get(), epoch)
                .await
                .map_err(unavailable)
        }
        Some(Change::Space(space)) => {
            if !peer.roles.contains(Role::Api) {
                return Err(ConnectError::permission_denied(
                    "a namespace is recorded by a node that serves repositories",
                ));
            }
            let state = match space.state.as_known() {
                Some(pb::SpaceState::SPACE_STATE_LIVE) => urd_raft::SpaceState::Live,
                Some(pb::SpaceState::SPACE_STATE_TRASHED) => urd_raft::SpaceState::Trashed,
                Some(pb::SpaceState::SPACE_STATE_REMOVED) => urd_raft::SpaceState::Removed,
                None => {
                    return Err(ConnectError::invalid_argument(
                        "a state this version does not know",
                    ));
                }
            };
            directory
                .space(&space.space, state)
                .await
                .map_err(unavailable)
        }
        None => Err(ConnectError::invalid_argument("a record of nothing")),
    }
}

/// Why the node `node`, which left the cluster once, is refused.
pub(crate) fn left(node: NodeId) -> String {
    format!(
        "the node {node} left the cluster: it joins again only under a new number, with an \
         empty data folder"
    )
}

/// Joins the node `request` names to the cluster of `node`, as the [module](self) says.
async fn join<E: Env>(
    node: &Node<E>,
    mut request: pb::JoinRequest,
) -> Result<pb::JoinResponse, ConnectError> {
    let authority = held(node)?;
    if !node.joins.take() {
        return Err(ConnectError::resource_exhausted(
            "too many joins at once: try again in a second",
        ));
    }
    let token = JoinToken::parse(&request.token);
    // Its text is not kept past its reading: the token holds its secret, wiped once dropped.
    request.token.zeroize();
    let token =
        token.map_err(|_| ConnectError::invalid_argument("the token is not a join token"))?;
    let joiner: NodeId = request
        .node
        .parse()
        .map_err(|_| ConnectError::invalid_argument("the node is not the number of a node"))?;
    let key = PublicKey::from_bytes(&request.public_key)
        .map_err(|error| ConnectError::invalid_argument(format!("the public key: {error}")))?;
    let asked: Roles = if request.roles.is_empty() {
        Roles::NONE
    } else {
        request
            .roles
            .parse()
            .map_err(|error| ConnectError::invalid_argument(format!("the roles: {error}")))?
    };
    let _one = node.joins.one.lock().await;
    let tokens = node.files.tokens(authority.fingerprint());
    let granted = tokens.check(&token, asked).await.map_err(token_refused)?;
    let now = node.env.now();
    if node.files.node_held(joiner, now).await.map_err(internal)? {
        return Err(ConnectError::already_exists(format!(
            "the node {joiner} holds a certificate of the cluster already: remove it from the \
             cluster first, on the node of the authority"
        )));
    }
    refuse_left(node, joiner).await?;
    let roles = tokens.consume(granted).await.map_err(token_refused)?;
    let issued = authority
        .issue(
            &node.env,
            joiner,
            roles,
            &key,
            Validity::from_now(now, node.cert_ttl),
        )
        .map_err(internal)?;
    node.files
        .record_issued(&issued, joiner, roles, "join")
        .await
        .map_err(internal)?;
    tracing::info!(
        target: "urdd::cluster",
        node = %joiner,
        %roles,
        serial = %issued.serial,
        token = %token.id(),
        "a node joined the cluster"
    );
    Ok(pb::JoinResponse {
        cert: issued.cert.to_vec(),
        not_before: unix(issued.validity.not_before),
        not_after: unix(issued.validity.not_after),
        authority_node: node.links().node().to_string(),
        ..Default::default()
    })
}

/// Refuses the node `joiner` if it left the cluster once: removed, as the list of revoked
/// certificates on the disk says, or forgotten by the directory, if it is open. A node that
/// left never joins again under its number.
async fn refuse_left<E: Env>(node: &Node<E>, joiner: NodeId) -> Result<(), ConnectError> {
    let removed = node
        .files
        .revoked()
        .await
        .map_err(internal)?
        .contains_node(joiner);
    let forgotten = match node.directory().get() {
        Some(directory) => directory
            .map()
            .await
            .is_ok_and(|map| map.left(joiner.get())),
        None => false,
    };
    if removed || forgotten {
        tracing::info!(target: "urdd::cluster", node = %joiner, "a join refused: the node left the cluster once");
        return Err(ConnectError::failed_precondition(left(joiner)));
    }
    Ok(())
}

/// Gives the node `peer`, which called on a link, a new certificate for the key `request`
/// gives, of its node and its roles.
async fn renew<E: Env>(
    node: &Node<E>,
    peer: &Peer,
    request: &pb::RenewRequest,
) -> Result<pb::RenewResponse, ConnectError> {
    let authority = held(node)?;
    if !node.joins.take() {
        return Err(ConnectError::resource_exhausted(
            "too many renewals at once: try again in a second",
        ));
    }
    let key = PublicKey::from_bytes(&request.public_key)
        .map_err(|error| ConnectError::invalid_argument(format!("the public key: {error}")))?;
    let _one = node.joins.one.lock().await;
    // The list as it is on disk now, not the copy read every few seconds: a node removed a
    // moment ago renews nothing, whatever link it still holds, whatever serial it shows.
    let revoked = node.files.revoked().await.map_err(internal)?;
    if revoked.refuses(peer) {
        tracing::info!(
            target: "urdd::cluster",
            node = %peer.node,
            serial = %peer.serial,
            "a renewal refused: the certificate is revoked, or its node removed"
        );
        return Err(ConnectError::permission_denied(
            "the certificate of this link is revoked, or its node was removed from the cluster",
        ));
    }
    let validity = Validity::from_now(node.env.now(), node.cert_ttl);
    let issued = authority
        .issue(&node.env, peer.node, peer.roles, &key, validity)
        .map_err(internal)?;
    node.files
        .record_issued(&issued, peer.node, peer.roles, "renew")
        .await
        .map_err(internal)?;
    tracing::info!(
        target: "urdd::cluster",
        node = %peer.node,
        serial = %issued.serial,
        before = %peer.serial,
        "renewed the certificate of a node"
    );
    Ok(pb::RenewResponse {
        cert: issued.cert.to_vec(),
        not_before: unix(issued.validity.not_before),
        not_after: unix(issued.validity.not_after),
        ..Default::default()
    })
}

/// The authority `node` holds, or the refusal of a call only its node answers.
fn held<E: Env>(node: &Node<E>) -> Result<&Arc<Authority>, ConnectError> {
    node.authority.as_ref().ok_or_else(|| {
        ConnectError::failed_precondition("this node does not hold the cluster's authority")
    })
}

/// The refusal of a token, or the failure to look at it.
fn token_refused(error: TokenError) -> ConnectError {
    match error {
        TokenError::Refused(refusal) => ConnectError::permission_denied(refusal.to_string()),
        error => internal(error),
    }
}

/// The failure of the node itself, logged, and said in its kind alone.
fn internal(error: impl std::fmt::Display) -> ConnectError {
    tracing::warn!(target: "urdd::cluster", "a call of the cluster failed: {error}");
    ConnectError::internal("the node failed: its log says why")
}

/// `at` in seconds since 1970.
pub(crate) fn unix(at: SystemTime) -> i64 {
    at.duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|since| i64::try_from(since.as_secs()).ok())
        .unwrap_or(0)
}

/// The time `seconds` after 1970, if it is one.
pub(crate) fn time_of(seconds: i64) -> Option<SystemTime> {
    let seconds = u64::try_from(seconds).ok()?;
    UNIX_EPOCH.checked_add(Duration::from_secs(seconds))
}
