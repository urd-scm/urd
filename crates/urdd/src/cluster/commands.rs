//! The commands of the cluster on a data folder: made the authority's node, tokens minted,
//! joined, a node removed, a node greeted.

use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use connectrpc::client::{ClientConfig, Http2Connection, SharedHttp2Connection};
use http::Uri;
use hyper_util::rt::TokioIo;
use urd_ca::{
    Authority, Files, Fingerprint, Identity, JoinToken, NodeFile, NodeId, Roles, SecretKey, Serial,
    Validity, join,
};
use urd_env::Env;

use super::node::validity_of;
use super::{ClusterError, Node, pb, split_address};
use crate::admin::{self, Done};
use crate::folder;
use crate::meta::Directory;

/// How long a join may take, its handshake included.
const JOIN_TIME: Duration = Duration::from_secs(30);

/// What a node of the cluster is, as its folder holds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Member {
    /// Its number.
    pub node: NodeId,
    /// Its roles.
    pub roles: Roles,
    /// The serial of its certificate.
    pub serial: Serial,
    /// When its certificate holds.
    pub validity: Validity,
    /// The fingerprint of the cluster's authority.
    pub fingerprint: Fingerprint,
    /// Whether it holds the authority.
    pub authority: bool,
    /// Where the authority's node is, as the node joined it: empty on that node.
    pub address: String,
}

/// Makes the data folder `dir` the first node of a new cluster, with `roles`, and the
/// holder of its authority: a new authority, and a certificate of the node lasting as the
/// configuration says (`cluster.cert_ttl`).
///
/// # Errors
///
/// [`ClusterError::Folder`] if `dir` is no data folder; [`ClusterError::InCluster`] if it is
/// in a cluster already; [`ClusterError::Invalid`] if `roles` is empty;
/// [`ClusterError::Store`] if the disk fails.
pub async fn init<E: Env>(env: &E, dir: &Path, roles: Roles) -> Result<Member, ClusterError> {
    let config = folder::read_config(env, dir).await?;
    if roles.is_empty() {
        return Err(ClusterError::Invalid(
            "a node has a role at least".to_owned(),
        ));
    }
    let files = Files::new(env.clone(), dir);
    if files.node().await?.is_some() {
        return Err(ClusterError::InCluster {
            dir: dir.to_path_buf(),
        });
    }
    let node = node_of(env, dir).await?;
    let authority = Authority::generate(env).map_err(ClusterError::Authority)?;
    let key = made_key(env)?;
    let validity = Validity::from_now(env.now(), config.cluster.cert_ttl);
    let issued = authority
        .issue(env, node, roles, &key.public(), validity)
        .map_err(ClusterError::Authority)?;
    files.make_authority(&authority).await?;
    files.record_issued(&issued, node, roles, "init").await?;
    let file = NodeFile {
        identity: Identity::new(issued.cert, key, issued.validity).map_err(ClusterError::Link)?,
        authority: String::new(),
        authority_node: None,
    };
    files.write_node(&file).await?;
    tracing::info!(target: "urdd::cluster", node = %node, %roles, fingerprint = %authority.fingerprint(), "made a cluster");
    Ok(member(&file, authority.fingerprint(), true))
}

/// Mints a join token of the authority the data folder `dir` holds: it joins one node,
/// with some or all of `roles`, within `ttl`, at most 7 days.
///
/// # Errors
///
/// [`ClusterError::NotAuthority`] if the folder holds no authority;
/// [`ClusterError::Store`] if `roles` is empty, `ttl` is out of range, or the disk fails.
pub async fn join_token<E: Env>(
    env: &E,
    dir: &Path,
    roles: Roles,
    ttl: Duration,
) -> Result<JoinToken, ClusterError> {
    let files = Files::new(env.clone(), dir);
    let authority = files
        .authority()
        .await?
        .ok_or_else(|| ClusterError::NotAuthority {
            dir: dir.to_path_buf(),
        })?;
    let token = files
        .tokens(authority.fingerprint())
        .mint(roles, ttl)
        .await?;
    Ok(token)
}

/// Joins the data folder `dir` to the cluster whose authority's node is at `address`, as
/// `host:port`, with `token`: asking `asked`, or the token's roles if empty. The node's key
/// is made here, and never leaves it; the token is sent only to the holder of the authority
/// whose fingerprint it carries. The certificate given is checked in full, then written
/// with the key and the authority's certificate.
///
/// The folder must hold no repository: a server with repositories is the first node of its
/// own cluster, and never joins another. It joins under a new node, drawn here: a node that
/// left a cluster never joins again under its number (see [`folder::ready_to_join`]). No
/// server may hold the folder meanwhile.
///
/// # Errors
///
/// [`ClusterError::Folder`] if `dir` is no data folder, or a server holds it;
/// [`ClusterError::InCluster`] if it is in one already; [`ClusterError::Invalid`] if it
/// holds a repository; [`ClusterError::Link`] if the authority's node can't be reached, is
/// not the token's, or gives a certificate that is refused; [`ClusterError::Refused`] if it
/// refuses the join; [`ClusterError::Store`] if the disk fails.
pub async fn join<E: Env>(
    env: &E,
    dir: &Path,
    address: &str,
    token: &JoinToken,
    asked: Roles,
) -> Result<Member, ClusterError> {
    folder::read_config(env, dir).await?;
    let files = Files::new(env.clone(), dir);
    if files.node().await?.is_some() {
        return Err(ClusterError::InCluster {
            dir: dir.to_path_buf(),
        });
    }
    let _lock = folder::try_lock(env, dir)
        .await?
        .ok_or_else(|| folder::FolderError::Busy {
            lock: dir.join(folder::LOCK_FILE),
        })?;
    let node = folder::ready_to_join(env, dir)
        .await?
        .and_then(NodeId::new)
        .ok_or_else(|| {
            ClusterError::Invalid(format!(
                "{} holds repositories: a server with repositories is the first node of its own \
                 cluster (`urdd cluster init`), and joins no other; join with an empty data \
                 folder",
                dir.display()
            ))
        })?;
    let (host, port) = split_address(address)?;
    let key = made_key(env)?;
    let (tls, authority_cert) = join::connect(env, &host, port, token.fingerprint())
        .await
        .map_err(ClusterError::Link)?;
    let client = over_join(tls)?;
    let request = pb::JoinRequest {
        token: token.expose().to_string(),
        node: node.to_string(),
        public_key: key.public().to_bytes().to_vec(),
        roles: if asked.is_empty() {
            String::new()
        } else {
            asked.to_string()
        },
        ..Default::default()
    };
    let answer = client
        .join(request)
        .await
        .map_err(ClusterError::from)?
        .into_owned();
    let validity = validity_of(answer.not_before, answer.not_after)?;
    let authority_node: NodeId = answer.authority_node.parse().map_err(|_| {
        ClusterError::Invalid("the authority's node did not say which node it is".to_owned())
    })?;
    let cert = rustls::pki_types::CertificateDer::from(answer.cert);
    let peer = join::check_issued(env, &authority_cert, &cert, (node, &key.public()), validity)
        .map_err(ClusterError::Link)?;
    if !asked.is_empty() && peer.roles != asked {
        return Err(ClusterError::Invalid(format!(
            "the authority gave the roles {}, not {asked}",
            peer.roles
        )));
    }
    files.write_authority_cert(&authority_cert).await?;
    let file = NodeFile {
        identity: Identity::new(cert, key, validity).map_err(ClusterError::Link)?,
        authority: address.to_owned(),
        authority_node: Some(authority_node),
    };
    files.write_node(&file).await?;
    Ok(member(&file, token.fingerprint(), false))
}

/// A client of the cluster's service over the join connection `tls`, for one join.
fn over_join<S>(tls: S) -> Result<pb::ClusterClient<SharedHttp2Connection>, ClusterError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin + 'static,
{
    let uri: Uri = format!("http://{}", super::LINK_AUTHORITY)
        .parse()
        .map_err(|_| ClusterError::Invalid("the authority of a join".to_owned()))?;
    let once = Arc::new(Mutex::new(Some(tls)));
    let connector = tower::service_fn(move |_: Uri| {
        let taken = once.lock().unwrap_or_else(PoisonError::into_inner).take();
        async move {
            taken.map(TokioIo::new).ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::NotConnected,
                    "the join connection is closed",
                )
            })
        }
    });
    let connection = Http2Connection::builder()
        .establishment_timeout(JOIN_TIME)
        .lazy_with_connector(connector, uri.clone())
        .shared(1);
    let config = ClientConfig::new(uri).with_default_timeout(JOIN_TIME);
    Ok(pb::ClusterClient::new(connection, config))
}

/// Removes the node `node` from the cluster whose authority the data folder `dir` holds:
/// through the server that holds the folder, which takes the removal at once
/// ([`Node::remove`]), or on the folder if none does: the node is added to the list of
/// revoked certificates, refused whatever certificate it shows, with every certificate
/// its authority made for it, and a server reads the list again within seconds. Gives how
/// many certificates it revoked, and who did. The node can join again, with a new token.
///
/// # Errors
///
/// [`ClusterError::Command`] if the server can't be reached; [`ClusterError::Refused`] if
/// it refuses; on the folder, [`ClusterError::NotAuthority`] if it holds no authority,
/// [`ClusterError::Invalid`] if `node` is this node, or the authority made it no
/// certificate, and [`ClusterError::Store`] if the disk fails.
pub async fn remove_node<E: Env>(
    env: &E,
    dir: &Path,
    node: NodeId,
) -> Result<(usize, Done), ClusterError> {
    match admin::server_or_lock(env, dir)
        .await
        .map_err(ClusterError::Command)?
    {
        Ok(client) => {
            let revoked =
                client
                    .remove_node(node)
                    .await
                    .map_err(|error| ClusterError::Refused {
                        code: error.code,
                        message: error.message,
                    })?;
            Ok((revoked, Done::ByServer))
        }
        Err(lock) => {
            let removed = remove_on_folder(env, dir, node).await;
            drop(lock);
            Ok((removed?, Done::OnFolder))
        }
    }
}

/// Drains the store node `node` through the server that holds the data folder `dir`: gives
/// the epoch of the placement it drains to.
///
/// # Errors
///
/// [`ClusterError::Command`] if no server holds the folder; [`ClusterError::Refused`] if
/// the server refuses, as when it runs no replica of the directory.
pub async fn drain_node<E: Env>(env: &E, dir: &Path, node: NodeId) -> Result<u64, ClusterError> {
    match admin::server_or_lock(env, dir)
        .await
        .map_err(ClusterError::Command)?
    {
        Ok(client) => client
            .drain_node(node)
            .await
            .map_err(|error| ClusterError::Refused {
                code: error.code,
                message: error.message,
            }),
        Err(lock) => {
            drop(lock);
            Err(ClusterError::Invalid(format!(
                "no server holds {}: a node is drained through the server, once it serves",
                dir.display()
            )))
        }
    }
}

/// The cluster of the server that holds the data folder `dir`, as it shows it: its
/// members, and each group's leader, voters, learners and lags.
///
/// # Errors
///
/// [`ClusterError::Command`] if no server holds the folder; [`ClusterError::Refused`] if
/// the server can't tell, as before its directory is open.
pub async fn status<E: Env>(
    env: &E,
    dir: &Path,
) -> Result<crate::pb::ClusterStatusResponse, ClusterError> {
    match admin::server_or_lock(env, dir)
        .await
        .map_err(ClusterError::Command)?
    {
        Ok(client) => client
            .cluster_status()
            .await
            .map_err(|error| ClusterError::Refused {
                code: error.code,
                message: error.message,
            }),
        Err(lock) => {
            drop(lock);
            Err(ClusterError::Invalid(format!(
                "no server holds {}: the cluster is shown by the server, once it serves",
                dir.display()
            )))
        }
    }
}

/// Removes the node `node` from the cluster whose authority the data folder `dir` holds,
/// in its files: the node is added to the list of revoked certificates, refused whatever
/// certificate it shows, with every certificate its authority made for it. A server reads
/// the list again within seconds; one that holds the folder removes a node itself,
/// at once ([`Node::remove`]). Gives how many certificates it revoked.
///
/// # Errors
///
/// [`ClusterError::NotAuthority`] if the folder holds no authority;
/// [`ClusterError::Invalid`] if `node` is this node, or the authority made it no
/// certificate; [`ClusterError::Store`] if the disk fails.
pub(crate) async fn remove_on_folder<E: Env>(
    env: &E,
    dir: &Path,
    node: NodeId,
) -> Result<usize, ClusterError> {
    let files = Files::new(env.clone(), dir);
    if files.authority().await?.is_none() {
        return Err(ClusterError::NotAuthority {
            dir: dir.to_path_buf(),
        });
    }
    if node_of(env, dir).await? == node {
        return Err(ClusterError::Invalid(format!(
            "{node} is this node, which holds the authority"
        )));
    }
    let serials: Vec<_> = files
        .issued()
        .await?
        .into_iter()
        .filter(|record| record.node == node)
        .map(|record| (record.serial, format!("node {node}, removed")))
        .collect();
    if serials.is_empty() {
        return Err(ClusterError::Invalid(format!(
            "the authority made no certificate for the node {node}"
        )));
    }
    let revoked = files.remove_node(node, serials).await?;
    tracing::info!(target: "urdd::cluster", node = %node, revoked, "removed a node from the cluster");
    Ok(revoked)
}

/// What the admin service of a server does with its cluster: removes a node, through its
/// node of the cluster, which takes the removal at once, or on the data folder's files if
/// it serves no cluster; and shows the cluster, from its replica of the directory.
pub(crate) struct ClusterAdmin<E: Env> {
    env: E,
    dir: std::path::PathBuf,
    node: Option<Arc<Node<E>>>,
    directory: Arc<Directory<E>>,
}

impl<E: Env> ClusterAdmin<E> {
    /// The cluster of the server of the data folder `dir`, whose node of the cluster is
    /// `node` if it serves one, and whose replica of the directory is `directory`.
    pub(crate) fn new(
        env: E,
        dir: &Path,
        node: Option<Arc<Node<E>>>,
        directory: Arc<Directory<E>>,
    ) -> Self {
        Self {
            env,
            dir: dir.to_path_buf(),
            node,
            directory,
        }
    }

    /// Removes the node `node`: see [`Node::remove`] and [`remove_on_folder`].
    pub(crate) async fn remove(&self, node: NodeId) -> Result<usize, ClusterError> {
        match &self.node {
            Some(serving) => serving.remove(node).await,
            None => remove_on_folder(&self.env, &self.dir, node).await,
        }
    }

    /// The cluster, as [`super::status`] tells it.
    /// Drains the store node `node`: out of the placement, through the server's replica of
    /// the directory. Gives the epoch of the placement it drains to.
    pub(crate) async fn drain(&self, node: NodeId) -> Result<u64, connectrpc::ConnectError> {
        use connectrpc::ConnectError;
        let meta = self.directory.get().ok_or_else(|| {
            ConnectError::failed_precondition("this server runs no replica of the directory")
        })?;
        let map = meta
            .map()
            .await
            .map_err(|error| ConnectError::unavailable(error.to_string()))?;
        if !map.members.contains_key(&node.get()) {
            return Err(ConnectError::not_found(format!(
                "the node {node} is no member"
            )));
        }
        let map = meta
            .drain(node.get())
            .await
            .map_err(|error| ConnectError::unavailable(error.to_string()))?;
        Ok(map.placements.keys().next_back().copied().unwrap_or(0))
    }

    pub(crate) async fn status(
        &self,
    ) -> Result<crate::pb::ClusterStatusResponse, connectrpc::ConnectError> {
        super::status::status(self.node.as_ref(), &self.directory).await
    }
}

/// What a node answered a greeting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Greeting {
    /// The node that answered, and its roles.
    pub node: String,
    /// Its roles.
    pub roles: String,
    /// This node, as the one that answered read it from its certificate.
    pub caller: String,
    /// This node's roles, as it read them.
    pub caller_roles: String,
    /// The serial of this node's certificate, as it read it.
    pub caller_serial: String,
}

/// Greets the node at `address` over a link the node of the data folder `dir` opens: both
/// sides check each other's certificate.
///
/// # Errors
///
/// [`ClusterError::NoCluster`] if the folder is in no cluster; [`ClusterError::Refused`] if
/// the link or the call fails.
pub async fn hello<E: Env>(env: &E, dir: &Path, address: &str) -> Result<Greeting, ClusterError> {
    let config = folder::read_config(env, dir).await?;
    let node = Node::open(env.clone(), dir, config.cluster.cert_ttl).await?;
    let answer = node
        .client(address, None)?
        .hello(pb::HelloRequest::default())
        .await
        .map_err(ClusterError::from)?
        .into_owned();
    Ok(Greeting {
        node: answer.node,
        roles: answer.roles,
        caller: answer.caller,
        caller_roles: answer.caller_roles,
        caller_serial: answer.caller_serial,
    })
}

/// What the data folder `dir` is in its cluster.
///
/// # Errors
///
/// [`ClusterError::NoCluster`] if it is in none; [`ClusterError::Store`] if a file does not
/// read.
pub async fn show<E: Env>(env: &E, dir: &Path) -> Result<Member, ClusterError> {
    let files = Files::new(env.clone(), dir);
    let no_cluster = || ClusterError::NoCluster {
        dir: dir.to_path_buf(),
    };
    let file = files.node().await?.ok_or_else(no_cluster)?;
    let cert = files.authority_cert().await?.ok_or_else(no_cluster)?;
    let holds = files.authority().await?.is_some();
    Ok(member(&file, Fingerprint::of(&cert), holds))
}

/// What `file` says of its node.
fn member(file: &NodeFile, fingerprint: Fingerprint, authority: bool) -> Member {
    let peer = file.identity.peer();
    Member {
        node: peer.node,
        roles: peer.roles,
        serial: peer.serial.clone(),
        validity: file.identity.validity(),
        fingerprint,
        authority,
        address: file.authority.clone(),
    }
}

/// The node of the data folder `dir`, drawn at its first start if it has none yet.
async fn node_of<E: Env>(env: &E, dir: &Path) -> Result<NodeId, ClusterError> {
    let node = folder::node(env, dir).await?;
    NodeId::new(node).ok_or_else(|| ClusterError::Invalid("the node zero".to_owned()))
}

/// A new key of a node.
fn made_key<E: Env>(env: &E) -> Result<SecretKey, ClusterError> {
    SecretKey::generate(env)
        .map_err(|error| ClusterError::Invalid(format!("can't make a key: {error}")))
}

/// The most bytes of a file of a join token read.
const MAX_TOKEN_FILE: usize = 4 << 10;

/// The join token the file `path` holds, alone on its first line.
///
/// # Errors
///
/// [`ClusterError::Invalid`] if the file can't be read or holds no join token: its text is
/// never said.
pub async fn read_token_file<E: Env>(env: &E, path: &Path) -> Result<JoinToken, ClusterError> {
    let (fs, file) = (env.fs().clone(), path.to_path_buf());
    let bytes = env
        .blocking(move || {
            use urd_env::{File as _, Fs as _, OpenOptions};
            let opened = fs.open(&file, &OpenOptions::read_only())?;
            let mut bytes = zeroize::Zeroizing::new(vec![0; MAX_TOKEN_FILE + 1]);
            let mut len = 0;
            while len < bytes.len() {
                let read = opened.read_at(&mut bytes[len..], len as u64)?;
                if read == 0 {
                    break;
                }
                len += read;
            }
            bytes.truncate(len);
            Ok::<_, std::io::Error>(bytes)
        })
        .await
        .map_err(|error| {
            ClusterError::Invalid(format!("can't read {}: {error}", path.display()))
        })?;
    let holds_none = || ClusterError::Invalid(format!("{} holds no join token", path.display()));
    if bytes.len() > MAX_TOKEN_FILE {
        return Err(holds_none());
    }
    let text = std::str::from_utf8(&bytes).map_err(|_| holds_none())?;
    JoinToken::parse(text.lines().next().unwrap_or_default()).map_err(|_| holds_none())
}
