//! A node of the cluster, as a server runs it: its links, its listener, its renewals, and
//! its list of revoked certificates read again.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use connectrpc::client::{ClientConfig, Http2Connection, SharedHttp2Connection};
use connectrpc::server::{ConnectionConfig, ConnectionInfo, serve_connection};
use http::Uri;
use hyper_util::rt::TokioIo;
use rustls::ServerConfig;
use rustls::pki_types::CertificateDer;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio_rustls::{LazyConfigAcceptor, TlsStream};
use urd_ca::{
    Authority, Files, Identity, LinkError, Links, NodeFile, NodeId, Revocations, SecretKey,
    Validity, join,
};
use urd_env::{Env, Listener};

use super::service::{Joining, Joins, Service, time_of};
use super::{ClusterError, pb, split_address};
use crate::folder;

/// How long a node may take to finish the handshake of a connection to its cluster
/// listener, a join's included.
const HANDSHAKE: Duration = urd_ca::link::HANDSHAKE;

/// The connections a node's cluster listener serves at once: past it, a new one waits to
/// be accepted.
const MAX_CONNECTIONS: usize = 1024;

/// How long a node waits after a failure to accept a connection.
const ACCEPT_PAUSE: Duration = Duration::from_millis(50);

/// How long a node waits before it tries a renewal that failed again.
pub const RENEW_RETRY: Duration = Duration::from_mins(1);

/// The longest a node sleeps before it looks at its clock again to renew: so that a
/// machine that slept, whose timers stood still, renews in time.
const RENEW_LOOK: Duration = Duration::from_mins(10);

/// How often a node reads its list of revoked certificates again.
pub const LOOK_EVERY: Duration = Duration::from_secs(5);

/// How long a call of the cluster may take.
const CALL_TIME: Duration = Duration::from_secs(30);

/// A node of the cluster: the identity a data folder holds, and what it serves.
pub struct Node<E: Env> {
    pub(super) env: E,
    dir: PathBuf,
    pub(super) files: Files<E>,
    links: Links<E>,
    authority_cert: CertificateDer<'static>,
    revocations: Revocations,
    /// The authority, on its node.
    pub(super) authority: Option<Arc<Authority>>,
    /// Where the authority's node is, to renew: empty on that node.
    address: String,
    /// The authority's node, which the link of a renewal must reach: none on that node.
    renews_with: Option<NodeId>,
    /// How long the certificates this node's authority makes last.
    pub(super) cert_ttl: Duration,
    pub(super) joins: Joins,
    /// Taken by a renewal, so that two never cross.
    renewing: tokio::sync::Mutex<()>,
}

impl<E: Env> std::fmt::Debug for Node<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Node")
            .field("dir", &self.dir)
            .field("node", &self.links.node())
            .field("roles", &self.links.roles())
            .field("authority", &self.authority.is_some())
            .field("address", &self.address)
            .finish_non_exhaustive()
    }
}

impl<E: Env> Node<E> {
    /// The node of the data folder `dir`: its certificate and key, its authority's
    /// certificate, its list of revoked certificates, and the authority if it holds it;
    /// the certificates its authority makes lasting `cert_ttl`.
    ///
    /// # Errors
    ///
    /// [`ClusterError::NoCluster`] if the folder is in no cluster; [`ClusterError::Store`]
    /// if a file of the cluster does not read; [`ClusterError::Invalid`] if the node of its
    /// certificate is not the folder's.
    pub async fn open(env: E, dir: &Path, cert_ttl: Duration) -> Result<Self, ClusterError> {
        let files = Files::new(env.clone(), dir);
        let NodeFile {
            identity,
            authority,
            authority_node,
        } = files.node().await?.ok_or_else(|| ClusterError::NoCluster {
            dir: dir.to_path_buf(),
        })?;
        let authority_cert =
            files
                .authority_cert()
                .await?
                .ok_or_else(|| ClusterError::NoCluster {
                    dir: dir.to_path_buf(),
                })?;
        let node = folder::node(&env, dir).await?;
        if identity.peer().node.get() != node {
            return Err(ClusterError::Invalid(format!(
                "the certificate of the cluster names the node {}, and the folder is the node \
                 {node:x}",
                identity.peer().node
            )));
        }
        let revocations = Revocations::new(files.revoked().await?);
        let held = files.authority().await?.map(Arc::new);
        let links = Links::new(env.clone(), &authority_cert, identity, revocations.clone())
            .map_err(ClusterError::Link)?;
        Ok(Self {
            env,
            dir: dir.to_path_buf(),
            files,
            links,
            authority_cert,
            revocations,
            authority: held,
            address: authority,
            renews_with: authority_node,
            cert_ttl,
            joins: Joins::new(),
            renewing: tokio::sync::Mutex::new(()),
        })
    }

    /// The node's links: what opens one to another node, and learns who it is.
    pub fn links(&self) -> &Links<E> {
        &self.links
    }

    /// The node's list of revoked certificates, as its handshakes and calls read it now.
    pub fn revocations(&self) -> &Revocations {
        &self.revocations
    }

    /// Whether this node holds the cluster's authority.
    pub fn holds_authority(&self) -> bool {
        self.authority.is_some()
    }

    /// A client of the cluster's service at `address`, as `host:port`, over links this node
    /// opens: the first call opens one, which every call after it shares, and a new one is
    /// opened if it breaks. If `expect` is given, the node there must be it.
    ///
    /// # Errors
    ///
    /// [`ClusterError::Invalid`] if `address` is not a host and a port.
    pub fn client(
        &self,
        address: &str,
        expect: Option<NodeId>,
    ) -> Result<pb::ClusterClient<SharedHttp2Connection>, ClusterError> {
        let (host, port) = split_address(address)?;
        let uri: Uri = format!("http://{}", super::LINK_AUTHORITY)
            .parse()
            .map_err(|_| ClusterError::Invalid("the authority of a link".to_owned()))?;
        let links = self.links.clone();
        let connector = tower::service_fn(move |_: Uri| {
            let (links, host) = (links.clone(), host.clone());
            async move {
                let link = links
                    .connect(&host, port, expect)
                    .await
                    .map_err(super::io_error)?;
                Ok::<_, std::io::Error>(TokioIo::new(link))
            }
        });
        let connection = Http2Connection::builder()
            .establishment_timeout(HANDSHAKE)
            .lazy_with_connector(connector, uri.clone())
            .shared(64);
        let config = ClientConfig::new(uri).with_default_timeout(CALL_TIME);
        Ok(pb::ClusterClient::new(connection, config))
    }

    /// Serves the cluster on `listener`, until the task that runs it is dropped, which
    /// drops every connection: links from the nodes of the cluster, each checked both
    /// ways, and, on the node of the authority, joins.
    pub async fn serve<L: Listener>(self: Arc<Self>, listener: L) {
        let router = super::router(
            Service {
                node: Arc::clone(&self),
            },
            self.revocations.clone(),
        );
        let joining = match &self.authority {
            Some(authority) => match join::server_config(self.env.clone(), authority) {
                Ok(config) => Some(config),
                Err(error) => {
                    tracing::warn!(target: "urdd::cluster", "joins are off: {error}");
                    None
                }
            },
            None => None,
        };
        let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
        let mut connections = JoinSet::new();
        loop {
            // The semaphore is never closed.
            let Ok(slot) = Arc::clone(&slots).acquire_owned().await else {
                return;
            };
            tokio::select! {
                Some(_) = connections.join_next(), if !connections.is_empty() => {}
                accepted = listener.accept() => match accepted {
                    Ok((stream, peer)) => {
                        let (node, router, joining) =
                            (Arc::clone(&self), router.clone(), joining.clone());
                        connections.spawn(async move {
                            connection(&node, (stream, peer), router, joining).await;
                            drop(slot);
                        });
                    }
                    Err(error) => {
                        tracing::warn!(target: "urdd::cluster", %error, "a connection of the cluster could not be accepted");
                        tokio::time::sleep(ACCEPT_PAUSE).await;
                    }
                },
            }
        }
    }

    /// Renews this node's certificate if two thirds of its life are over, as [`Node::renew`]
    /// does; gives the new certificate's validity if it did.
    ///
    /// # Errors
    ///
    /// As [`Node::renew`].
    pub async fn renew_if_due(&self) -> Result<Option<Validity>, ClusterError> {
        if self.env.now() < self.links.identity().validity().renewal() {
            return Ok(None);
        }
        self.renew().await.map(Some)
    }

    /// Renews this node's certificate, for a new key made here: by the authority itself on
    /// its node, or else over a link to the authority's node, which the certificate held
    /// now opens. The new certificate is checked in full, written, and presented from the
    /// next handshake on; the links open stay as they are.
    ///
    /// # Errors
    ///
    /// [`ClusterError::Expired`] if the certificate has expired: the node joins again;
    /// [`ClusterError::Link`] if the link fails, or the certificate given is refused;
    /// [`ClusterError::Refused`] if the authority's node refuses; [`ClusterError::Store`]
    /// if the node's file can't be written.
    pub async fn renew(&self) -> Result<Validity, ClusterError> {
        let _one = self.renewing.lock().await;
        let identity = self.links.identity();
        let (node, roles) = (identity.peer().node, identity.peer().roles);
        let key = SecretKey::generate(&self.env)
            .map_err(|error| ClusterError::Invalid(format!("can't make a key: {error}")))?;
        let now = self.env.now();
        let (cert, validity) = if let Some(authority) = &self.authority {
            let validity = Validity::from_now(now, self.cert_ttl);
            let issued = authority
                .issue(&self.env, node, roles, &key.public(), validity)
                .map_err(ClusterError::Authority)?;
            self.files
                .record_issued(&issued, node, roles, "renew")
                .await?;
            (issued.cert, issued.validity)
        } else {
            if now > identity.validity().not_after {
                return Err(ClusterError::Expired {
                    not_after: identity.validity().not_after,
                });
            }
            self.renewed_by_authority(&key).await?
        };
        let peer = join::check_issued(
            &self.env,
            &self.authority_cert,
            &cert,
            (node, &key.public()),
            validity,
        )
        .map_err(ClusterError::Link)?;
        if peer.roles != roles {
            return Err(ClusterError::Invalid(format!(
                "the renewed certificate gives the roles {}, not {roles}",
                peer.roles
            )));
        }
        let file = NodeFile {
            identity: Identity::new(cert, key, validity).map_err(ClusterError::Link)?,
            authority: self.address.clone(),
            authority_node: self.renews_with,
        };
        self.files.write_node(&file).await?;
        self.links
            .renew(file.identity)
            .map_err(ClusterError::Link)?;
        Ok(validity)
    }

    /// A certificate for `key`, and its validity, from the authority's node, over a link.
    async fn renewed_by_authority(
        &self,
        key: &SecretKey,
    ) -> Result<(CertificateDer<'static>, Validity), ClusterError> {
        // Pinned: the link must reach the authority's node, whoever else serves there.
        let client = self.client(&self.address, self.renews_with)?;
        let answer = client
            .renew(pb::RenewRequest {
                public_key: key.public().to_bytes().to_vec(),
                ..Default::default()
            })
            .await
            .map_err(ClusterError::from)?
            .into_owned();
        let validity = validity_of(answer.not_before, answer.not_after)?;
        Ok((CertificateDer::from(answer.cert), validity))
    }

    /// Keeps this node's certificate renewed: at two thirds of its life, then again every
    /// [`RENEW_RETRY`] while a renewal fails, until the task that runs it is dropped. Past
    /// the certificate's end, the node can't renew: the log says to join again.
    pub async fn keep_renewed(self: Arc<Self>) {
        loop {
            let renewal = self.links.identity().validity().renewal();
            let wait = renewal
                .duration_since(self.env.now())
                .unwrap_or(Duration::ZERO);
            if !wait.is_zero() {
                tokio::time::sleep(wait.min(RENEW_LOOK)).await;
                continue;
            }
            match self.renew_if_due().await {
                Ok(Some(validity)) => tracing::info!(
                    target: "urdd::cluster",
                    until = %super::shown(validity.not_after),
                    serial = %self.links.identity().peer().serial,
                    "renewed this node's certificate of the cluster"
                ),
                Ok(None) => {}
                Err(error @ ClusterError::Expired { .. }) => {
                    // Said again now and then: only a new join mends it.
                    tracing::error!(target: "urdd::cluster", "{error}");
                    tokio::time::sleep(RENEW_LOOK).await;
                }
                Err(error) => {
                    tracing::warn!(
                        target: "urdd::cluster",
                        "can't renew this node's certificate of the cluster, tried again in {} s: {error}",
                        RENEW_RETRY.as_secs()
                    );
                    tokio::time::sleep(RENEW_RETRY).await;
                }
            }
        }
    }

    /// Reads the list of revoked certificates again: refused from the next handshake on,
    /// and at the next call of a link open; the links whose certificate it refuses now are
    /// closed. Gives how many serials it holds.
    ///
    /// # Errors
    ///
    /// [`ClusterError::Store`] if the list does not read: the list before stays.
    pub async fn look_at_revoked(&self) -> Result<usize, ClusterError> {
        let revoked = self.files.revoked().await?;
        let len = revoked.len();
        if revoked != self.revocations.get() {
            tracing::info!(
                target: "urdd::cluster",
                revoked = len,
                removed = revoked.nodes().count(),
                "read the revoked certificates of the cluster again"
            );
            self.revocations.replace(revoked);
        }
        Ok(len)
    }

    /// Removes the node `node` from the cluster, on the authority's node, at once: written
    /// in the list of revoked certificates as [`super::remove_node`] does on a folder that
    /// no server holds, then the list read again, so that the node's handshakes, its calls on the links it
    /// holds, and its renewals are refused from now on, and those links closed. No join or
    /// renewal is answered meanwhile. Gives how many certificates it revoked.
    ///
    /// # Errors
    ///
    /// [`ClusterError::NotAuthority`] if the folder holds no authority;
    /// [`ClusterError::Invalid`] if `node` is this node, or the authority made it no
    /// certificate; [`ClusterError::Store`] if the disk fails.
    pub async fn remove(&self, node: NodeId) -> Result<usize, ClusterError> {
        let _one = self.joins.one.lock().await;
        let revoked = super::commands::remove_on_folder(&self.env, &self.dir, node).await?;
        self.look_at_revoked().await?;
        Ok(revoked)
    }

    /// Reads the list of revoked certificates again every [`LOOK_EVERY`], until the task
    /// that runs it is dropped.
    pub async fn keep_looking(self: Arc<Self>) {
        loop {
            tokio::time::sleep(LOOK_EVERY).await;
            if let Err(error) = self.look_at_revoked().await {
                tracing::warn!(target: "urdd::cluster", "can't read the revoked certificates again, the list before stays: {error}");
            }
        }
    }

    /// When this node's certificate ends.
    pub fn not_after(&self) -> SystemTime {
        self.links.identity().validity().not_after
    }
}

/// The validity of the seconds `not_before` and `not_after`.
pub(super) fn validity_of(not_before: i64, not_after: i64) -> Result<Validity, ClusterError> {
    match (time_of(not_before), time_of(not_after)) {
        (Some(not_before), Some(not_after)) if not_before < not_after => Ok(Validity {
            not_before,
            not_after,
        }),
        _ => Err(ClusterError::Invalid(
            "the authority gave a certificate with no time to hold".to_owned(),
        )),
    }
}

/// Serves one connection of the cluster listener of `node`: a join if its greeting offers
/// the protocol of joins, on the node of the authority; a link otherwise, refused unless
/// both sides' certificates are taken.
async fn connection<E: Env, S>(
    node: &Node<E>,
    (stream, peer): (S, SocketAddr),
    router: axum::Router,
    joining: Option<Arc<ServerConfig>>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let mut info = ConnectionInfo::new().with_peer_addr(peer);
    let mut caller = None;
    let handshake = async {
        let start = LazyConfigAcceptor::new(rustls::server::Acceptor::default(), stream)
            .await
            .map_err(LinkError::Io)?;
        if join::is_join(&start.client_hello()) {
            let config = joining.ok_or_else(|| {
                LinkError::Identity("a join, and this node holds no authority".to_owned())
            })?;
            let tls = start.into_stream(config).await.map_err(LinkError::Io)?;
            info.extensions_mut().insert(Joining);
            return Ok(TlsStream::Server(tls));
        }
        let (tls, peer) = node.links.accept_started(start).await?.into_parts();
        caller = Some(peer.clone());
        info.extensions_mut().insert(peer);
        Ok::<_, LinkError>(tls)
    };
    let tls = match tokio::time::timeout(HANDSHAKE, handshake).await {
        Ok(Ok(tls)) => tls,
        Ok(Err(error)) => {
            tracing::info!(target: "urdd::cluster", %peer, "a connection of the cluster refused: {error}");
            return;
        }
        Err(_) => {
            tracing::info!(target: "urdd::cluster", %peer, "a connection of the cluster refused: its handshake took too long");
            return;
        }
    };
    let serving = serve_connection(
        tls,
        info,
        router,
        ConnectionConfig::new(),
        std::future::pending(),
    );
    let Some(caller) = caller else {
        serving.await;
        return;
    };
    tokio::select! {
        _ = serving => {}
        () = refused(&node.revocations, &caller) => tracing::info!(
            target: "urdd::cluster",
            %peer,
            node = %caller.node,
            serial = %caller.serial,
            "closed a link of the cluster: its certificate is revoked, or its node removed"
        ),
    }
}

/// Waits until the list `revocations` refuses the certificate `caller` read from: at
/// once if it does already.
async fn refused(revocations: &Revocations, caller: &urd_ca::Peer) {
    loop {
        // Told of every change from here, so that none is missed between the look and the
        // wait.
        let changed = revocations.changed();
        tokio::pin!(changed);
        changed.as_mut().enable();
        if revocations.refuses(caller) {
            return;
        }
        changed.await;
    }
}
