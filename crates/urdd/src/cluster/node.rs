//! A node of the cluster, as a server runs it: its links, its listener, its renewals, and
//! its list of revoked certificates read again.

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};
use std::time::{Duration, SystemTime};

use connectrpc::client::{ClientConfig, Http2Connection, SharedHttp2Connection};
use connectrpc::server::{ConnectionConfig, ConnectionInfo, serve_connection};
use connectrpc::{ConnectError, ErrorCode};
use http::Uri;
use hyper_util::rt::TokioIo;
use rustls::ServerConfig;
use rustls::pki_types::CertificateDer;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio_rustls::{LazyConfigAcceptor, TlsStream};
use urd_ca::{
    Authority, Files, Identity, LinkError, Links, NodeFile, NodeId, Revocations, Revoked,
    SecretKey, Serial, Validity, join,
};
use urd_env::{Env, Listener};
use urd_raft::{ClusterMap, Inbound};

use super::service::{Joining, Joins, Service, time_of};
use super::{ClusterError, pb, split_address};
use crate::folder;
use crate::meta::Directory;
use crate::store::{self, DirectoryMap};

/// A change of the store a node records in the cluster's directory: see [`Node::record`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Record {
    /// This store node moved what it holds to the placement of this epoch.
    Moved(u64),
    /// A namespace of a repository (the repository, then the namespace) is in this state.
    Space(Vec<u8>, urd_raft::SpaceState),
}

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

/// How long a removal waits for the node's directory to open.
const DIRECTORY_WAIT: Duration = Duration::from_secs(10);

/// How long a link may take to open, its handshake included, before a call that needs it
/// fails as never sent.
const LINK_TIME: Duration = urd_ca::link::HANDSHAKE;

/// How often a connection over a link that carries no call is checked alive, and how long
/// its answer may take: a node gone without a word is found within twice this.
const KEEP_ALIVE: Duration = Duration::from_secs(5);

/// The start of the message of a call that failed because no link could be opened.
const NOT_SENT: &str = "no link to the node: ";

/// The failure of a call for which no link could be opened, for `error`: see
/// [`never_sent`].
pub(super) fn not_sent(error: &LinkError) -> ConnectError {
    ConnectError::unavailable(format!("{NOT_SENT}{error}"))
}

/// Whether the call that failed with `error` never left this node: no link to the node
/// called could be opened for it. The node called saw nothing of it.
pub fn never_sent(error: &ConnectError) -> bool {
    error.code == ErrorCode::Unavailable
        && error
            .message
            .as_deref()
            .is_some_and(|message| message.starts_with(NOT_SENT))
}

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
    /// What serves the messages of the groups that reach this node: its meta node, once
    /// open.
    inbound: RwLock<Option<Arc<dyn Inbound>>>,
    /// This node's replica of the cluster's directory, which the metadata's calls wait for.
    directory: Arc<Directory<E>>,
    /// The list of revoked certificates as the folder held it when last read.
    on_disk: Mutex<Revoked>,
    /// The nodes removed, with the serials of their certificates, as the directory lists
    /// them at this node's replica: refused beside the folder's list.
    from_directory: Mutex<BTreeMap<u64, BTreeSet<Vec<u8>>>>,
    /// The map of the store nodes, as the directory last gave it to this node.
    store_map: DirectoryMap,
    /// This node's store service, once its store node is open.
    store: Arc<store::Slot<E>>,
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
        let on_disk = files.revoked().await?;
        let revocations = Revocations::new(on_disk.clone());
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
            inbound: RwLock::new(None),
            directory: Arc::new(Directory::new()),
            on_disk: Mutex::new(on_disk),
            from_directory: Mutex::new(BTreeMap::new()),
            store_map: DirectoryMap::new(),
            store: Arc::new(store::Slot::default()),
        })
    }

    /// Takes the directory's list of nodes removed, as `map` holds it at this node's
    /// replica: each is refused from the next handshake on, and at the next call of a link
    /// open; the links it holds are closed. Called at each pass of the node's replica of
    /// the directory.
    pub fn follow_directory(&self, map: &ClusterMap) {
        self.store_map.apply(map);
        {
            let mut known = lock(&self.from_directory);
            if *known == map.revoked {
                return;
            }
            known.clone_from(&map.revoked);
        }
        let on_disk = lock(&self.on_disk).clone();
        self.take_revoked(on_disk);
    }

    /// Refuses the certificates of `on_disk`, the folder's list, and of the directory's:
    /// gives how many serials they hold.
    fn take_revoked(&self, on_disk: Revoked) -> usize {
        let mut revoked = on_disk;
        for (&node, serials) in lock(&self.from_directory).iter() {
            if let Some(node) = NodeId::new(node) {
                revoked.insert_node(node);
            }
            for serial in serials {
                revoked.insert(Serial::new(serial));
            }
        }
        let len = revoked.len();
        if revoked != self.revocations.get() {
            tracing::info!(
                target: "urdd::cluster",
                revoked = len,
                removed = revoked.nodes().count(),
                "the revoked certificates of the cluster changed"
            );
            self.revocations.replace(revoked);
        }
        len
    }

    /// The map of the store nodes, as the directory last gave it to this node.
    pub fn store_map(&self) -> &DirectoryMap {
        &self.store_map
    }

    /// Where this node's store service is, once its store node is open.
    pub fn store(&self) -> &Arc<store::Slot<E>> {
        &self.store
    }

    /// Records `change` in the cluster's directory, for this node: through its own replica
    /// of the directory if it runs one, else through the authority's node.
    ///
    /// # Errors
    ///
    /// [`ClusterError::Directory`] if the directory could not be changed, or
    /// [`ClusterError::Refused`] if the authority's node refused it, or could not be
    /// reached.
    pub async fn record(&self, change: Record) -> Result<(), ClusterError> {
        use pb::__buffa::oneof::record_request::Change;
        if let Some(directory) = self.directory.get() {
            let made = match &change {
                Record::Moved(epoch) => directory.moved(self.id().get(), *epoch).await,
                Record::Space(space, state) => directory.space(space, *state).await,
            };
            return made.map_err(|error| ClusterError::Directory(error.to_string()));
        }
        let change = match change {
            Record::Moved(epoch) => Change::Moved(epoch),
            Record::Space(space, state) => pb::Space {
                space,
                state: match state {
                    urd_raft::SpaceState::Live => pb::SpaceState::SPACE_STATE_LIVE,
                    urd_raft::SpaceState::Trashed => pb::SpaceState::SPACE_STATE_TRASHED,
                    urd_raft::SpaceState::Removed => pb::SpaceState::SPACE_STATE_REMOVED,
                }
                .into(),
                ..Default::default()
            }
            .into(),
        };
        let request = pb::RecordRequest {
            change: Some(change),
            ..Default::default()
        };
        let client = self.client(&self.address, self.renews_with)?;
        client.record(request).await?;
        Ok(())
    }

    /// The number of this node.
    pub fn id(&self) -> NodeId {
        self.links.node()
    }

    /// This node's replica of the cluster's directory, as the calls that need it wait for
    /// it.
    pub fn directory(&self) -> &Arc<Directory<E>> {
        &self.directory
    }

    /// Serves the messages of the groups that reach this node with `inbound`, from now on.
    pub fn serve_groups(&self, inbound: Arc<dyn Inbound>) {
        *self.inbound.write().unwrap_or_else(PoisonError::into_inner) = Some(inbound);
    }

    /// What serves the messages of the groups that reach this node, if anything does yet.
    pub(super) fn inbound(&self) -> Option<Arc<dyn Inbound>> {
        self.inbound
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Where the node of the cluster's authority is, to renew and to join the directory:
    /// empty on that node.
    pub fn authority_address(&self) -> &str {
        &self.address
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
        let (connection, config) = self.connection(address, expect)?;
        Ok(pb::ClusterClient::new(connection, config))
    }

    /// A connection of HTTP/2 to the node at `address`, as `host:port`, over links this
    /// node opens, and the configuration of its clients: as [`Node::client`] says, for the
    /// client of any service served on links. A call that fails because no link could be
    /// opened, so that it never left this node, fails so that [`never_sent`] says it.
    ///
    /// # Errors
    ///
    /// [`ClusterError::Invalid`] if `address` is not a host and a port.
    pub fn connection(
        &self,
        address: &str,
        expect: Option<NodeId>,
    ) -> Result<(SharedHttp2Connection, ClientConfig), ClusterError> {
        let (host, port) = split_address(address)?;
        let uri: Uri = format!("http://{}", super::LINK_AUTHORITY)
            .parse()
            .map_err(|_| ClusterError::Invalid("the authority of a link".to_owned()))?;
        let links = self.links.clone();
        let connector = tower::service_fn(move |_: Uri| {
            let (links, host) = (links.clone(), host.clone());
            async move {
                // Within its own time, shorter than the establishment's, so that a link
                // that never opens says it never sent anything.
                let opened = tokio::time::timeout(LINK_TIME, links.connect(&host, port, expect))
                    .await
                    .unwrap_or(Err(LinkError::TimedOut));
                let link = opened.map_err(|error| not_sent(&error))?;
                Ok::<_, ConnectError>(TokioIo::new(link))
            }
        });
        let connection = Http2Connection::builder()
            .establishment_timeout(HANDSHAKE + LINK_TIME)
            .keep_alive_interval(KEEP_ALIVE)
            .keep_alive_timeout(KEEP_ALIVE)
            .keep_alive_while_idle(true)
            .lazy_with_connector(connector, uri.clone())
            .shared(256);
        let config = ClientConfig::new(uri)
            .with_default_timeout(CALL_TIME)
            .with_default_max_message_size(urd_rpc::MAX_MESSAGE_BYTES);
        Ok((connection, config))
    }

    /// Serves the cluster on `listener`, until the task that runs it is dropped, which
    /// drops every connection: links from the nodes of the cluster, each checked both
    /// ways, and, on the node of the authority, joins.
    pub async fn serve<L: Listener>(self: Arc<Self>, listener: L) {
        let router = super::router(
            Service {
                node: Arc::clone(&self),
            },
            crate::meta::Service::new(Arc::clone(&self.directory)),
            store::Service::new(Arc::clone(&self.store)),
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
    /// and at the next call of a link open, with those of the directory; the links whose
    /// certificate it refuses now are closed. Gives how many serials they hold.
    ///
    /// # Errors
    ///
    /// [`ClusterError::Store`] if the list does not read: the list before stays.
    pub async fn look_at_revoked(&self) -> Result<usize, ClusterError> {
        let on_disk = self.files.revoked().await?;
        lock(&self.on_disk).clone_from(&on_disk);
        Ok(self.take_revoked(on_disk))
    }

    /// Removes the node `node` from the cluster, on the authority's node, at once: written
    /// in the list of revoked certificates as [`super::remove_node`] does on a folder that
    /// no server holds, then the list read again, so that the node's handshakes, its calls
    /// on the links it holds, and its renewals are refused from now on, and those links
    /// closed; then written in the directory's list of nodes removed, with the serials of
    /// its certificates, so that every node refuses it as its replica applies the change,
    /// and marked leaving, so that the groups remove it and the directory then forgets it.
    /// No join or renewal is answered meanwhile. Gives how many certificates it revoked.
    ///
    /// A crash between the two lists leaves the node refused here, not yet everywhere: the
    /// removal made again writes the directory's, as writing either list twice changes
    /// nothing.
    ///
    /// # Errors
    ///
    /// [`ClusterError::NotAuthority`] if the folder holds no authority;
    /// [`ClusterError::Invalid`] if `node` is this node, or the authority made it no
    /// certificate; [`ClusterError::Store`] if the disk fails; [`ClusterError::Directory`]
    /// if the directory could not be changed: the removal made again finishes it.
    pub async fn remove(&self, node: NodeId) -> Result<usize, ClusterError> {
        let _one = self.joins.one.lock().await;
        let revoked = super::commands::remove_on_folder(&self.env, &self.dir, node).await?;
        self.look_at_revoked().await?;
        let serials: BTreeSet<Vec<u8>> = self
            .files
            .issued()
            .await?
            .into_iter()
            .filter(|record| record.node == node)
            .map(|record| record.serial.as_bytes().to_vec())
            .collect();
        match self.directory.wait(DIRECTORY_WAIT).await {
            Ok(directory) => directory
                .remove_node(node.get(), serials)
                .await
                .map_err(|error| ClusterError::Directory(error.to_string()))?,
            Err(error) => {
                tracing::warn!(target: "urdd::cluster", node = %node, "the directory was not told of the removal: {}", error.message.as_deref().unwrap_or_default());
            }
        }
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

    /// Writes in the directory of `meta` each node that the folder's list of revoked
    /// certificates removed and the directory does not list as removed: a removal made on
    /// the folder while no server held it, or whose writing in the directory a crash cut
    /// short. On the authority's node, at its start.
    ///
    /// # Errors
    ///
    /// [`ClusterError::Store`] if the folder's files do not read;
    /// [`ClusterError::Directory`] if the directory could not be read or changed.
    pub async fn removals_to_directory(
        &self,
        meta: &urd_raft::MetaNode<E>,
    ) -> Result<(), ClusterError> {
        let revoked = self.files.revoked().await?;
        let map = meta
            .map()
            .await
            .map_err(|error| ClusterError::Directory(error.to_string()))?;
        let missing: Vec<NodeId> = revoked
            .nodes()
            .copied()
            .filter(|node| !map.revoked.contains_key(&node.get()))
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        let issued = self.files.issued().await?;
        for node in missing {
            let serials: BTreeSet<Vec<u8>> = issued
                .iter()
                .filter(|record| record.node == node)
                .map(|record| record.serial.as_bytes().to_vec())
                .collect();
            meta.remove_node(node.get(), serials)
                .await
                .map_err(|error| ClusterError::Directory(error.to_string()))?;
            tracing::info!(target: "urdd::cluster", node = %node, "wrote a removal of the folder in the directory");
        }
        Ok(())
    }

    /// Enters this node in the cluster's directory, at `address`, through the node of the
    /// authority, once: a node in it already is left as it is, or given its new address.
    ///
    /// # Errors
    ///
    /// [`ClusterError::Left`] if this node left the cluster once: the authority's node
    /// refuses its certificate, or the directory remembers it; [`ClusterError::Link`] or
    /// [`ClusterError::Refused`] if the authority's node could not be reached, or did not
    /// answer: try again.
    pub async fn admit(
        &self,
        address: &str,
        domain: &str,
        capacity: u64,
    ) -> Result<(), ClusterError> {
        let (host, port) = split_address(&self.address)?;
        // The authority's node refuses a removed node's certificate at the handshake, which
        // a call's failure would not tell apart from any other.
        match self.links.connect(&host, port, self.renews_with).await {
            Ok(link) => drop(link),
            Err(error) if refused_as_revoked(&error) => {
                return Err(ClusterError::Left { node: self.id() });
            }
            Err(error) => return Err(ClusterError::Link(error)),
        }
        let client = self.client(&self.address, self.renews_with)?;
        let request = pb::AdmitRequest {
            address: address.to_owned(),
            domain: domain.to_owned(),
            capacity,
            ..Default::default()
        };
        match client.admit(request).await {
            Ok(_) => Ok(()),
            Err(error) if error.code == ErrorCode::FailedPrecondition => {
                Err(ClusterError::Left { node: self.id() })
            }
            Err(error) => Err(ClusterError::from(error)),
        }
    }

    /// When this node's certificate ends.
    pub fn not_after(&self) -> SystemTime {
        self.links.identity().validity().not_after
    }
}

/// Whether the node at the other end of a link refused this node's certificate as revoked.
fn refused_as_revoked(error: &LinkError) -> bool {
    let LinkError::Io(error) = error else {
        return false;
    };
    let alert = rustls::Error::AlertReceived(rustls::AlertDescription::CertificateRevoked);
    error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<rustls::Error>())
        .is_some_and(|inner| *inner == alert)
        || error.to_string().contains("CertificateRevoked")
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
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
