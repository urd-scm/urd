//! The client: a repository across a network, which is a [`RepoApi`] as an engine in the
//! caller's process is.
//!
//! Each call is one unary call of the service, over one HTTP/2 connection that the client
//! opens through the environment's network when it first needs it, and opens again after
//! it breaks. A call answers what the repository answered, or the error it gave, as itself;
//! or [`Error::Transport`] when the network failed on the way, when no answer came within
//! the client's timeout, or when the answer does not read.
//!
//! The client trusts the server no more than the server trusts it: every value of an
//! answer is read as the interface's types read it, a changeset must have the id it is
//! given with, and an answer of the wrong shape is a [`TransportKind::Malformed`] failure.
//!
//! A call too large to send is refused before it leaves, with the refusal a repository
//! gives it: these checks are a repository's first, so the answer is the same as if it had
//! been sent.
//!
//! A server answers a call that gave an old name of a renamed repository, from a caller who
//! may read it, with the header [`MOVED_TO`], the name it has now: the client keeps the
//! last one it read
//! ([`RemoteClient::moved_to`]), for its user to learn where the repository moved.

use std::fmt;
use std::future::Future;
use std::io;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use connectrpc::client::{
    CallOptions, ClientConfig, Http2Connection, SharedHttp2Connection, UnaryResponse,
};
use connectrpc::{ConnectError, Protocol as ConnectProtocol};
use futures_util::FutureExt as _;
use http::header::AUTHORIZATION;
use http::{HeaderMap, HeaderValue, Uri};
use hyper_util::rt::TokioIo;
use rustls::pki_types::ServerName;
use tokio_rustls::TlsConnector;
use urd_derive::{ContentInfo, NoGitTree};
use urd_engine::{Applied, CommitFiles, Contents, Edit, Graft, MAX_INLINE_BYTES, Revert};
use urd_engine::{
    ChangesPage, Created, Error, FilesPage, Found, FoundMapped, HistoryPage, Listing, LogPage,
    MAX_BATCH, MAX_CALL_BYTES, MAX_ENTRIES, MAX_ITEMS, MAX_RANGE, Oid, Ref, RefName, RefRules,
    RefsPage, Refusal, Region, RegionLogPage, RegionMap, RepoApi, SourceId, SourceIdPrefix,
    SourceName, Tag, TagChangesetsPage, TagsPage, TransportKind, Workspace, WorkspaceInfo,
    WorkspaceName, WorkspacesPage,
};
use urd_engine::{LandRequest, Landed};
use urd_env::{Env, Net};
use urd_proto::v1 as pb;
use urd_store::{Namespace, RegionId};
use urd_types::Hash;
use urd_types::changeset::Changeset;
use urd_types::id::{ChangesetId, ContentId, FileChangeListId, IdPrefix, TreeId};
use urd_types::path::{Name, RepoPath};
use urd_types::tree::Entry;

use crate::MAX_MESSAGE_BYTES;
use crate::errors::{from_connect, malformed, transport};
use crate::wire::{self, Read, count, id, id_bytes, ids, ids_bytes};

/// How long a call waits for its answer, unless told otherwise.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);

/// The header of an answer to a call that gave an old name of its repository: the name it
/// has now.
pub const MOVED_TO: &str = "urd-moved-to";

/// The most calls that may wait at once for the connection to be ready.
const QUEUE: usize = 1024;

/// What a client adds to the headers of each call: credentials, for one.
pub type HeaderHook = dyn Fn(&mut HeaderMap) + Send + Sync;

/// The protocol a client speaks to its server. A server speaks all of them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Protocol {
    /// Connect: plain HTTP for unary calls.
    #[default]
    Connect,
    /// gRPC.
    Grpc,
    /// gRPC-Web, as browsers speak it.
    GrpcWeb,
}

/// How the messages of a call are encoded.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Encoding {
    /// The binary encoding of protobuf: the smallest and the fastest.
    #[default]
    Binary,
    /// JSON, which people and browsers read.
    Json,
}

/// A URL that can't name a repository on a server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidUrl {
    /// The URL.
    pub url: String,
    /// What is wrong with it.
    pub why: &'static str,
}

impl fmt::Display for InvalidUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?} can't name a repository: {}", self.url, self.why)
    }
}

impl std::error::Error for InvalidUrl {}

/// A stream a connection runs over: plain, or inside TLS.
trait Io: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin {}

impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin> Io for T {}

/// The roots of trust a client checks a server's certificate against.
enum Roots {
    /// The system's, read at the first connection.
    System,
    /// These alone.
    Given(rustls::RootCertStore),
}

/// TLS for the connections of a client of an `https` URL: the server's name, and the
/// connector, made at the first connection from the roots.
struct Tls {
    name: ServerName<'static>,
    /// The roots, until the connector is made of them.
    roots: std::sync::Mutex<Option<Roots>>,
    connector: OnceLock<Result<TlsConnector, String>>,
}

impl Tls {
    /// `stream`, inside TLS to the server, its certificate checked.
    async fn connect<S>(&self, stream: S) -> io::Result<tokio_rustls::client::TlsStream<S>>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        let connector = self
            .connector
            .get_or_init(|| {
                let roots = self
                    .roots
                    .lock()
                    .ok()
                    .and_then(|mut roots| roots.take())
                    .unwrap_or(Roots::System);
                tls_connector(roots)
            })
            .clone()
            .map_err(io::Error::other)?;
        connector.connect(self.name.clone(), stream).await
    }
}

/// A connector of TLS that checks certificates against `roots` and offers HTTP/2 alone, as
/// the client speaks it; or why there is none.
fn tls_connector(roots: Roots) -> Result<TlsConnector, String> {
    let roots = match roots {
        Roots::Given(roots) => roots,
        Roots::System => {
            let found = rustls_native_certs::load_native_certs();
            let mut roots = rustls::RootCertStore::empty();
            let (_, ignored) = roots.add_parsable_certificates(found.certs);
            if roots.is_empty() {
                let why = found
                    .errors
                    .first()
                    .map_or_else(|| "none found".to_owned(), ToString::to_string);
                return Err(format!(
                    "no roots of trust to check the server's certificate against: {why} \
                     ({ignored} could not be read)"
                ));
            }
            roots
        }
    };
    #[allow(deprecated, reason = "the provider the workspace builds rustls with")]
    let provider = rustls::crypto::ring::default_provider();
    let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .map_err(|error| error.to_string())?
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"h2".to_vec()];
    Ok(TlsConnector::from(Arc::new(config)))
}

/// A repository on a server, reached through the network of an environment.
#[derive(Clone)]
pub struct RemoteClient {
    /// The connection every call goes over.
    connection: SharedHttp2Connection,
    /// The URL of the repository, which every call's path starts with.
    base: Uri,
    /// The generated client, built from the two above and the protocol and encoding.
    client: pb::RepoClient<SharedHttp2Connection>,
    protocol: Protocol,
    encoding: Encoding,
    timeout: Duration,
    headers: Option<Arc<HeaderHook>>,
    /// The value of the header `Authorization` of each call.
    token: Option<HeaderValue>,
    /// The workspace each call is made in, as its header says
    /// ([`WORKSPACE_HEADER`](crate::WORKSPACE_HEADER)).
    workspace: Option<HeaderValue>,
    /// The name the repository moved to, as the last answer that said it did: shared by
    /// the clones of the client.
    moved: Arc<std::sync::Mutex<Option<String>>>,
}

impl fmt::Debug for RemoteClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteClient")
            .field("base", &self.base)
            .field("protocol", &self.protocol)
            .field("encoding", &self.encoding)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

impl RemoteClient {
    /// The repository at `url`, such as `https://host/mono` or `http://127.0.0.1:7700/mono`:
    /// the server's address, then the repository's name, which may hold slashes. Nothing is
    /// sent until the first call.
    ///
    /// An `https` URL is reached over TLS, offering HTTP/2, and the server's certificate is
    /// checked against the system's roots of trust, read at the first connection: that read
    /// is the one this client makes outside its environment. An `http` URL is reached as it
    /// is, in plain text: which hosts a caller lets it reach so is the caller's choice.
    ///
    /// # Errors
    ///
    /// [`InvalidUrl`] if `url` is not an `http` or `https` URL with a host and a
    /// repository's name.
    pub fn new<E: Env>(env: &E, url: &str) -> Result<Self, InvalidUrl> {
        Self::build(env, url, Roots::System, None)
    }

    /// The repository at `url`, as [`new`](Self::new) gives it, whose connection is kept
    /// checked while a call is under way: a ping every `every`, and the connection closed if
    /// the server does not answer one within `every` again, so that the next call opens
    /// another. For a client that lives long, and holds calls open, such as a watch of refs:
    /// a connection the network dropped in silence is found out, where a call would
    /// otherwise wait on it until its time limit.
    ///
    /// # Errors
    ///
    /// As [`new`](Self::new).
    pub fn kept_alive<E: Env>(env: &E, url: &str, every: Duration) -> Result<Self, InvalidUrl> {
        Self::build(env, url, Roots::System, Some(every))
    }

    /// The repository at `url`, as [`new`](Self::new) gives it, whose server's certificate
    /// is checked against `roots` alone, in place of the system's: an authority of one's
    /// own, or of a test.
    ///
    /// # Errors
    ///
    /// As [`new`](Self::new).
    pub fn with_roots<E: Env>(
        env: &E,
        url: &str,
        roots: rustls::RootCertStore,
    ) -> Result<Self, InvalidUrl> {
        Self::build(env, url, Roots::Given(roots), None)
    }

    /// The client of the repository at `url`, its certificates checked against `roots`, its
    /// connection checked every `keep_alive` if given.
    fn build<E: Env>(
        env: &E,
        url: &str,
        roots: Roots,
        keep_alive: Option<Duration>,
    ) -> Result<Self, InvalidUrl> {
        let invalid = |why| InvalidUrl {
            url: url.to_owned(),
            why,
        };
        let uri: Uri = url
            .trim_end_matches('/')
            .parse()
            .map_err(|_| invalid("not a URL"))?;
        let tls = match uri.scheme_str() {
            Some("http") => false,
            Some("https") => true,
            _ => return Err(invalid("only http and https URLs are served")),
        };
        let host = uri.host().ok_or_else(|| invalid("no host"))?;
        let port = uri.port_u16().unwrap_or(if tls { 443 } else { 80 });
        if uri.path().trim_matches('/').is_empty() {
            return Err(invalid("no repository's name"));
        }
        if uri.query().is_some() {
            return Err(invalid("a query"));
        }
        let scheme = if tls { "https" } else { "http" };
        let authority: Uri = format!(
            "{scheme}://{}",
            uri.authority().map_or(host, |a| a.as_str())
        )
        .parse()
        .map_err(|_| invalid("not a URL"))?;
        let net = env.net().clone();
        let dial = host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_owned();
        let tls = if tls {
            let name = ServerName::try_from(dial.clone()).map_err(|_| invalid("not a host"))?;
            Some(Arc::new(Tls {
                name,
                roots: std::sync::Mutex::new(Some(roots)),
                connector: OnceLock::new(),
            }))
        } else {
            None
        };
        let connector = tower::service_fn(move |_: Uri| {
            let net = net.clone();
            let dial = dial.clone();
            let tls = tls.clone();
            async move {
                let stream = net.connect(&dial, port).await?;
                let stream: Box<dyn Io> = match tls {
                    None => Box::new(stream),
                    Some(tls) => Box::new(tls.connect(stream).await?),
                };
                Ok::<_, io::Error>(TokioIo::new(stream))
            }
        });
        let mut builder = Http2Connection::builder().establishment_timeout(DEFAULT_TIMEOUT);
        if let Some(every) = keep_alive {
            builder = builder.keep_alive_interval(every).keep_alive_timeout(every);
        }
        let connection = builder
            .lazy_with_connector(connector, authority)
            .shared(QUEUE);
        let mut client = Self {
            client: pb::RepoClient::new(connection.clone(), ClientConfig::new(uri.clone())),
            connection,
            base: uri,
            protocol: Protocol::default(),
            encoding: Encoding::default(),
            timeout: DEFAULT_TIMEOUT,
            headers: None,
            token: None,
            workspace: None,
            moved: Arc::default(),
        };
        client.rebuild();
        Ok(client)
    }

    /// The same client, speaking `protocol`.
    #[must_use]
    pub fn with_protocol(mut self, protocol: Protocol) -> Self {
        self.protocol = protocol;
        self.rebuild();
        self
    }

    /// The same client, encoding its messages as `encoding` says.
    #[must_use]
    pub fn with_encoding(mut self, encoding: Encoding) -> Self {
        self.encoding = encoding;
        self.rebuild();
        self
    }

    /// The same client, waiting at most `timeout` for each answer, after which the call
    /// fails with [`TransportKind::TimedOut`].
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// The same client, which calls `hook` before each call to add its headers.
    #[must_use]
    pub fn with_headers(mut self, hook: impl Fn(&mut HeaderMap) + Send + Sync + 'static) -> Self {
        self.headers = Some(Arc::new(hook));
        self
    }

    /// The same client, which sends `token` with each call, in its header
    /// `Authorization: Bearer`. A call the server refuses for its token fails with
    /// [`TransportKind::Unauthenticated`] or [`TransportKind::Denied`].
    #[must_use]
    pub fn with_token(mut self, token: &urd_auth::Token) -> Self {
        // A token is all URL-safe base64, which a header carries as it is. Marked sensitive,
        // HTTP/2 never keeps it in the table of headers its connection shares.
        self.token = HeaderValue::try_from(format!("Bearer {}", token.as_str()))
            .ok()
            .map(|mut value| {
                value.set_sensitive(true);
                value
            });
        self
    }

    /// The same client, making each call in the workspace `name`: the server writes what
    /// the calls write in the workspace's bubble, and reads there first (see
    /// [`InWorkspace`](crate::InWorkspace)). A workspace's name is always a header's value.
    #[must_use]
    pub fn in_workspace(mut self, name: &WorkspaceName) -> Self {
        self.workspace = HeaderValue::from_str(name.as_str()).ok();
        self
    }

    /// The client of the repository `name` of the same server: the same connection,
    /// protocol, encoding, timeout, headers and token, the calls' paths starting with
    /// `name` in place of this client's repository.
    ///
    /// # Errors
    ///
    /// [`InvalidUrl`] if `name` is empty, or makes no URL's path.
    pub fn at(&self, name: &str) -> Result<Self, InvalidUrl> {
        let invalid = |why| InvalidUrl {
            url: name.to_owned(),
            why,
        };
        let name = name.trim_matches('/');
        if name.is_empty() {
            return Err(invalid("no repository's name"));
        }
        if name.contains(['?', '#']) {
            return Err(invalid("not a repository's name"));
        }
        let scheme = self.base.scheme_str().unwrap_or("http");
        let authority = self
            .base
            .authority()
            .map_or("", http::uri::Authority::as_str);
        let base: Uri = format!("{scheme}://{authority}/{name}")
            .parse()
            .map_err(|_| invalid("not a repository's name"))?;
        let mut client = self.clone();
        client.base = base;
        client.moved = Arc::default();
        client.rebuild();
        Ok(client)
    }

    /// Builds the generated client from the connection, the URL, the protocol and the
    /// encoding.
    fn rebuild(&mut self) {
        self.client = pb::RepoClient::new(self.connection.clone(), self.config());
    }

    /// The connection every call goes over.
    pub(crate) fn connection(&self) -> SharedHttp2Connection {
        self.connection.clone()
    }

    /// How long a call waits for its answer.
    pub(crate) fn timeout(&self) -> Duration {
        self.timeout
    }

    /// The configuration of the generated clients: the URL, the protocol and the encoding.
    pub(crate) fn config(&self) -> ClientConfig {
        self.config_at(self.base.clone())
    }

    /// As [`RemoteClient::config`], at the URL `base`.
    fn config_at(&self, base: Uri) -> ClientConfig {
        let config = ClientConfig::new(base)
            .with_protocol(match self.protocol {
                Protocol::Connect => ConnectProtocol::Connect,
                Protocol::Grpc => ConnectProtocol::Grpc,
                Protocol::GrpcWeb => ConnectProtocol::GrpcWeb,
            })
            .with_default_max_message_size(MAX_MESSAGE_BYTES);
        match self.encoding {
            Encoding::Binary => config.proto(),
            Encoding::Json => config.json(),
        }
    }

    /// The options of each call: its headers, and its token.
    pub(crate) fn options(&self) -> CallOptions {
        let options = CallOptions::default().with_max_message_size(MAX_MESSAGE_BYTES);
        if self.headers.is_none() && self.token.is_none() && self.workspace.is_none() {
            return options;
        }
        let mut headers = HeaderMap::new();
        if let Some(hook) = &self.headers {
            hook(&mut headers);
        }
        if let Some(token) = &self.token {
            headers.insert(AUTHORIZATION, token.clone());
        }
        if let Some(workspace) = &self.workspace {
            headers.insert(crate::WORKSPACE_HEADER, workspace.clone());
        }
        options.with_headers(
            headers
                .iter()
                .map(|(name, value)| (name.clone(), value.clone())),
        )
    }

    /// The name the server said the repository moved to, in the last answer of this client
    /// or a clone of it to a call that gave an old name of the repository; `None` if no
    /// answer said so.
    pub fn moved_to(&self) -> Option<String> {
        self.moved
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The answer of the unary call `send`, within the client's timeout, the name it says
    /// the repository moved to kept ([`RemoteClient::moved_to`]). A combinator rather than
    /// a function of its own that awaits: the future of every call holds the call's once.
    pub(crate) fn unary<'a, M: 'a>(
        &'a self,
        send: impl Future<Output = Result<UnaryResponse<M>, ConnectError>> + 'a,
    ) -> impl Future<Output = Result<UnaryResponse<M>, Error>> + 'a {
        self.call(send).map(|answer| {
            if let Ok(answer) = &answer {
                self.note_moved(answer.headers());
            }
            answer
        })
    }

    /// Keeps the name the answer of headers `headers` says the repository moved to, if it
    /// says one.
    fn note_moved(&self, headers: &HeaderMap) {
        if let Some(moved) = headers.get(MOVED_TO).and_then(|value| value.to_str().ok()) {
            *self
                .moved
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(moved.to_owned());
        }
    }

    /// The answer of the call `send`, within the client's timeout.
    pub(crate) async fn call<T>(
        &self,
        send: impl Future<Output = Result<T, ConnectError>>,
    ) -> Result<T, Error> {
        match tokio::time::timeout(self.timeout, send).await {
            Ok(Ok(answer)) => Ok(answer),
            Ok(Err(error)) => Err(from_connect(&error)),
            Err(_) => Err(transport(
                TransportKind::TimedOut,
                format!("no answer within {:?}", self.timeout),
            )),
        }
    }

    /// The answer of a call of a service this crate doesn't serve, such as a daemon's own:
    /// `call` is given the client's connection, the configuration of a generated client at
    /// its URL, and the options of each call (its headers, its token), and its answer is
    /// waited for within the client's timeout; a failure reads as any call's.
    ///
    /// # Errors
    ///
    /// The failure of the call, as the [`Error`] it carries.
    pub async fn call_with<T, F>(
        &self,
        call: impl FnOnce(SharedHttp2Connection, ClientConfig, CallOptions) -> F,
    ) -> Result<T, Error>
    where
        F: Future<Output = Result<T, ConnectError>>,
    {
        self.call(call(self.connection(), self.config(), self.options()))
            .await
    }

    /// As [`RemoteClient::call_with`], for a service of the server itself rather than of
    /// the repository, such as signing in: the configuration `call` is given is at the
    /// server's origin, the URL's scheme and authority alone.
    ///
    /// # Errors
    ///
    /// The failure of the call, as the [`Error`] it carries.
    pub async fn call_server_with<T, F>(
        &self,
        call: impl FnOnce(SharedHttp2Connection, ClientConfig, CallOptions) -> F,
    ) -> Result<T, Error>
    where
        F: Future<Output = Result<T, ConnectError>>,
    {
        let scheme = self.base.scheme_str().unwrap_or("http");
        let authority = self
            .base
            .authority()
            .map_or("", http::uri::Authority::as_str);
        // The base's scheme and authority were a URI's: together they make one.
        let origin = format!("{scheme}://{authority}")
            .parse::<Uri>()
            .unwrap_or_else(|_| self.base.clone());
        let config = self.config_at(origin);
        self.call(call(self.connection(), config, self.options()))
            .await
    }

    /// The most bytes of items a call carries, in this client's encoding: twice what a
    /// repository takes in one call in binary, so that every call it takes, and every one
    /// it refuses for its size, gets there; what JSON's base64 leaves of that in JSON.
    fn carried(&self) -> u64 {
        match self.encoding {
            Encoding::Binary => 2 * MAX_CALL_BYTES,
            Encoding::Json => MAX_CALL_BYTES,
        }
    }
}

/// The conflict object `id` from the bytes of an answer: they decode, and are that object's.
fn conflict_of(bytes: &[u8], id: urd_types::id::ConflictId) -> Read<urd_types::conflict::Conflict> {
    use urd_types::object::Object as _;
    let conflict = urd_types::conflict::Conflict::from_bytes(bytes)
        .map_err(|error| wire::Bad::new("conflict", error))?;
    if conflict.id() == id {
        Ok(conflict)
    } else {
        Err(wire::Bad::new("conflict", "the bytes of another object"))
    }
}

/// What reading an answer gives: an answer that does not read is a failure of transport.
fn answer<T>(read: Read<T>) -> Result<T, Error> {
    read.map_err(|bad| malformed(&bad))
}

/// The refusal of a list of `n` items past `max`.
fn too_many(n: usize, max: usize) -> Error {
    Error::Refused(Refusal::TooManyItems { count: n, max })
}

/// A repository's first check of a call of `items`: as many items as it takes, of as many
/// bytes.
fn check_call(items: &[Vec<u8>]) -> Result<(), Error> {
    if items.len() > MAX_ITEMS {
        return Err(too_many(items.len(), MAX_ITEMS));
    }
    let bytes = total(items);
    if bytes > MAX_CALL_BYTES {
        return Err(Error::Refused(Refusal::TooManyBytes {
            bytes,
            max: MAX_CALL_BYTES,
        }));
    }
    Ok(())
}

/// The bytes of all of `items`.
fn total(items: &[Vec<u8>]) -> u64 {
    items
        .iter()
        .fold(0_u64, |total, item| total.saturating_add(count(item.len())))
}

/// A repository's first check of a list of `n` ids.
fn check_ids(n: usize) -> Result<(), Error> {
    if n > MAX_ITEMS {
        return Err(too_many(n, MAX_ITEMS));
    }
    Ok(())
}

/// The ids of a list of answers, each of which must be there, as many as were asked.
fn answered_ids<K: urd_types::id::Kind>(
    list: &[Vec<u8>],
    asked: usize,
) -> Result<Vec<urd_types::id::Id<K>>, Error> {
    let found = answer(ids(list, "ids"))?;
    if found.len() != asked {
        return Err(wrong_count(found.len(), asked));
    }
    Ok(found)
}

/// An answer of `found` items to a call of `asked`.
fn wrong_count(found: usize, asked: usize) -> Error {
    transport(
        TransportKind::Malformed,
        format!("{found} answers to a call of {asked} items"),
    )
}

impl RemoteClient {
    /// A repository's first check of a batch of changesets, then what this client can
    /// carry.
    fn check_batch(&self, changesets: &[Vec<u8>]) -> Result<(), Error> {
        if changesets.is_empty() {
            return Err(Error::Refused(Refusal::EmptyBatch));
        }
        if changesets.len() > MAX_BATCH {
            return Err(too_many(changesets.len(), MAX_BATCH));
        }
        let bytes = total(changesets);
        let max = self.carried();
        if bytes > max {
            return Err(Error::Refused(Refusal::TooManyBytes { bytes, max }));
        }
        Ok(())
    }
}

impl RepoApi for RemoteClient {
    async fn has_contents(&self, ids: &[ContentId]) -> Result<Vec<bool>, Error> {
        self.has_contents_in(Namespace::PUBLIC, ids).await
    }

    async fn has_contents_in(&self, ns: &Namespace, ids: &[ContentId]) -> Result<Vec<bool>, Error> {
        check_ids(ids.len())?;
        let request = pb::HasContentsRequest {
            ids: ids_bytes(ids),
            region: wire::region_of(ns),
            ..Default::default()
        };
        let answer = self
            .unary(
                self.client
                    .has_contents_with_options(request, self.options()),
            )
            .await?
            .into_owned();
        if answer.held.len() != ids.len() {
            return Err(wrong_count(answer.held.len(), ids.len()));
        }
        Ok(answer.held)
    }

    async fn put_contents(&self, contents: Vec<Vec<u8>>) -> Result<Vec<ContentId>, Error> {
        self.put_contents_in(Namespace::PUBLIC, contents).await
    }

    async fn put_contents_in(
        &self,
        ns: &Namespace,
        contents: Vec<Vec<u8>>,
    ) -> Result<Vec<ContentId>, Error> {
        check_call(&contents)?;
        let asked = contents.len();
        let request = pb::PutContentsRequest {
            contents,
            region: wire::region_of(ns),
            ..Default::default()
        };
        let answer = self
            .unary(
                self.client
                    .put_contents_with_options(request, self.options()),
            )
            .await?
            .into_owned();
        answered_ids(&answer.ids, asked)
    }

    async fn put_change_lists(&self, nodes: Vec<Vec<u8>>) -> Result<Vec<FileChangeListId>, Error> {
        check_call(&nodes)?;
        let asked = nodes.len();
        let request = pb::PutChangeListsRequest {
            nodes,
            ..Default::default()
        };
        let answer = self
            .unary(
                self.client
                    .put_change_lists_with_options(request, self.options()),
            )
            .await?
            .into_owned();
        answered_ids(&answer.ids, asked)
    }

    async fn read_content(&self, content: ContentId) -> Result<Option<Vec<u8>>, Error> {
        self.read_content_in(Namespace::PUBLIC, content).await
    }

    async fn read_content_in(
        &self,
        ns: &Namespace,
        content: ContentId,
    ) -> Result<Option<Vec<u8>>, Error> {
        let request = pb::ReadContentRequest {
            id: id_bytes(content),
            region: wire::region_of(ns),
            ..Default::default()
        };
        let answer = self
            .unary(
                self.client
                    .read_content_with_options(request, self.options()),
            )
            .await?
            .into_owned();
        Ok(answer.content)
    }

    async fn content_infos(&self, ids: &[ContentId]) -> Result<Vec<Option<ContentInfo>>, Error> {
        self.content_infos_in(Namespace::PUBLIC, ids).await
    }

    async fn content_infos_in(
        &self,
        ns: &Namespace,
        ids: &[ContentId],
    ) -> Result<Vec<Option<ContentInfo>>, Error> {
        check_ids(ids.len())?;
        let request = pb::ContentInfosRequest {
            ids: ids_bytes(ids),
            region: wire::region_of(ns),
            ..Default::default()
        };
        let answer = self
            .unary(
                self.client
                    .content_infos_with_options(request, self.options()),
            )
            .await?
            .into_owned();
        if answer.infos.len() != ids.len() {
            return Err(wrong_count(answer.infos.len(), ids.len()));
        }
        answer
            .infos
            .iter()
            .map(|info| {
                info.info
                    .as_option()
                    .map(|info| self::answer(wire::content_info(info)))
                    .transpose()
            })
            .collect()
    }

    async fn contents_of_git_blobs(&self, blobs: &[Oid]) -> Result<Vec<Option<ContentId>>, Error> {
        self.contents_of_git_blobs_in(Namespace::PUBLIC, blobs)
            .await
    }

    async fn contents_of_git_blobs_in(
        &self,
        ns: &Namespace,
        blobs: &[Oid],
    ) -> Result<Vec<Option<ContentId>>, Error> {
        check_ids(blobs.len())?;
        let request = pb::ContentsOfGitBlobsRequest {
            blobs: blobs.iter().map(|blob| blob.as_bytes().to_vec()).collect(),
            region: wire::region_of(ns),
            ..Default::default()
        };
        let answer = self
            .unary(
                self.client
                    .contents_of_git_blobs_with_options(request, self.options()),
            )
            .await?
            .into_owned();
        if answer.contents.len() != blobs.len() {
            return Err(wrong_count(answer.contents.len(), blobs.len()));
        }
        answer
            .contents
            .iter()
            .map(|content| self::answer(wire::maybe_id_from(content, "contents")))
            .collect()
    }

    async fn workspace(&self, name: &WorkspaceName) -> Result<Option<Workspace>, Error> {
        let request = pb::WorkspaceRequest {
            name: name.as_str().to_owned(),
            ..Default::default()
        };
        let answer = self
            .unary(self.client.workspace_with_options(request, self.options()))
            .await?
            .into_owned();
        answer
            .workspace
            .as_option()
            .map(|workspace| self::answer(wire::workspace(workspace)))
            .transpose()
    }

    async fn create_changesets(
        &self,
        workspace: &WorkspaceName,
        changesets: Vec<Vec<u8>>,
        expected: u64,
    ) -> Result<Created, Error> {
        self.check_batch(&changesets)?;
        let request = pb::CreateChangesetsRequest {
            workspace: workspace.as_str().to_owned(),
            changesets,
            expected,
            ..Default::default()
        };
        let answer = self
            .unary(
                self.client
                    .create_changesets_with_options(request, self.options()),
            )
            .await?
            .into_owned();
        Ok(Created {
            head: self::answer(id(&answer.head, "head"))?,
            version: answer.version,
        })
    }

    async fn put_changesets(&self, changesets: Vec<Vec<u8>>) -> Result<Vec<ChangesetId>, Error> {
        self.check_batch(&changesets)?;
        let asked = changesets.len();
        let request = pb::PutChangesetsRequest {
            changesets,
            ..Default::default()
        };
        let answer = self
            .unary(
                self.client
                    .put_changesets_with_options(request, self.options()),
            )
            .await?
            .into_owned();
        answered_ids(&answer.ids, asked)
    }

    async fn reference(&self, name: &RefName) -> Result<Option<Ref>, Error> {
        let request = pb::ReferenceRequest {
            name: name.as_str().to_owned(),
            ..Default::default()
        };
        let answer = self
            .unary(self.client.reference_with_options(request, self.options()))
            .await?
            .into_owned();
        self::answer(wire::maybe_reference(answer.r#ref.as_option()))
    }

    async fn caller(&self) -> Result<Option<String>, Error> {
        let answer = self
            .unary(
                self.client
                    .caller_with_options(pb::CallerRequest::default(), self.options()),
            )
            .await?
            .into_owned();
        Ok(answer.user)
    }

    async fn regions(&self) -> Result<RegionMap, Error> {
        self.list_regions().await
    }

    async fn region_access(&self) -> Result<urd_engine::RegionAccess, Error> {
        self.list_access().await
    }

    async fn region(&self, id: &RegionId) -> Result<Option<Region>, Error> {
        self.show_region(id).await
    }

    async fn set_region(&self, region: &Region) -> Result<Region, Error> {
        self.set_region_remotely(region).await
    }

    async fn remove_region(&self, id: &RegionId) -> Result<(), Error> {
        self.remove_region_remotely(id).await
    }

    async fn region_log(
        &self,
        region: Option<&RegionId>,
        after: Option<u64>,
        limit: usize,
    ) -> Result<RegionLogPage, Error> {
        self.region_log_remotely(region, after, limit).await
    }

    async fn make_workspace(
        &self,
        name: &WorkspaceName,
        base: Option<ChangesetId>,
        onto: Option<&RefName>,
    ) -> Result<WorkspaceInfo, Error> {
        let request = pb::MakeWorkspaceRequest {
            name: name.as_str().to_owned(),
            base: base.map(id_bytes),
            onto: onto.map(|onto| onto.as_str().to_owned()),
            ..Default::default()
        };
        let answer = self
            .unary(
                self.client
                    .make_workspace_with_options(request, self.options()),
            )
            .await?
            .into_owned();
        self::answer(required_workspace(&answer.workspace))
    }

    async fn workspace_info(&self, name: &WorkspaceName) -> Result<Option<WorkspaceInfo>, Error> {
        let request = pb::WorkspaceInfoRequest {
            name: name.as_str().to_owned(),
            ..Default::default()
        };
        let answer = self
            .unary(
                self.client
                    .workspace_info_with_options(request, self.options()),
            )
            .await?
            .into_owned();
        answer
            .workspace
            .as_option()
            .map(|info| self::answer(wire::workspace_info(info)))
            .transpose()
    }

    async fn workspaces(
        &self,
        owner: Option<&str>,
        after: Option<&WorkspaceName>,
        limit: usize,
    ) -> Result<WorkspacesPage, Error> {
        let request = pb::WorkspacesRequest {
            owner: owner.map(str::to_owned),
            after: after.map(|name| name.as_str().to_owned()),
            limit: count(limit),
            ..Default::default()
        };
        let answer = self
            .unary(self.client.workspaces_with_options(request, self.options()))
            .await?
            .into_owned();
        self::answer(wire::workspaces(&answer))
    }

    async fn workspace_log(
        &self,
        name: &WorkspaceName,
        before: Option<u64>,
        limit: usize,
    ) -> Result<LogPage, Error> {
        let request = pb::WorkspaceLogRequest {
            name: name.as_str().to_owned(),
            before,
            limit: count(limit),
            ..Default::default()
        };
        let answer = self
            .unary(
                self.client
                    .workspace_log_with_options(request, self.options()),
            )
            .await?
            .into_owned();
        self::answer(wire::log(&answer))
    }

    async fn restore_workspace(
        &self,
        name: &WorkspaceName,
        version: u64,
        expected: u64,
    ) -> Result<WorkspaceInfo, Error> {
        let request = pb::RestoreWorkspaceRequest {
            name: name.as_str().to_owned(),
            version,
            expected,
            ..Default::default()
        };
        let answer = self
            .unary(
                self.client
                    .restore_workspace_with_options(request, self.options()),
            )
            .await?
            .into_owned();
        self::answer(required_workspace(&answer.workspace))
    }

    async fn set_workspace_onto(
        &self,
        name: &WorkspaceName,
        onto: Option<&RefName>,
        expected: u64,
    ) -> Result<WorkspaceInfo, Error> {
        let request = pb::SetWorkspaceOntoRequest {
            name: name.as_str().to_owned(),
            onto: onto.map(|onto| onto.as_str().to_owned()),
            expected,
            ..Default::default()
        };
        let answer = self
            .unary(
                self.client
                    .set_workspace_onto_with_options(request, self.options()),
            )
            .await?
            .into_owned();
        self::answer(required_workspace(&answer.workspace))
    }

    async fn delete_workspace(&self, name: &WorkspaceName, expected: u64) -> Result<(), Error> {
        let request = pb::DeleteWorkspaceRequest {
            name: name.as_str().to_owned(),
            expected,
            ..Default::default()
        };
        self.unary(
            self.client
                .delete_workspace_with_options(request, self.options()),
        )
        .await?;
        Ok(())
    }

    async fn undelete_workspace(&self, name: &WorkspaceName) -> Result<WorkspaceInfo, Error> {
        let request = pb::UndeleteWorkspaceRequest {
            name: name.as_str().to_owned(),
            ..Default::default()
        };
        let answer = self
            .unary(
                self.client
                    .undelete_workspace_with_options(request, self.options()),
            )
            .await?
            .into_owned();
        self::answer(required_workspace(&answer.workspace))
    }

    async fn set_workspace_expiry(
        &self,
        name: &WorkspaceName,
        expires: Option<i64>,
        expected: u64,
    ) -> Result<WorkspaceInfo, Error> {
        let request = pb::SetWorkspaceExpiryRequest {
            name: name.as_str().to_owned(),
            expires,
            expected,
            ..Default::default()
        };
        let answer = self
            .unary(
                self.client
                    .set_workspace_expiry_with_options(request, self.options()),
            )
            .await?
            .into_owned();
        self::answer(required_workspace(&answer.workspace))
    }

    async fn refs(&self, after: Option<&RefName>, limit: usize) -> Result<RefsPage, Error> {
        let request = pb::RefsRequest {
            after: after.map(|name| name.as_str().to_owned()),
            limit: count(limit),
            ..Default::default()
        };
        let answer = self
            .unary(self.client.refs_with_options(request, self.options()))
            .await?
            .into_owned();
        self::answer(wire::refs(&answer))
    }

    async fn make_ref(
        &self,
        name: &RefName,
        head: ChangesetId,
        rules: RefRules,
    ) -> Result<Ref, Error> {
        let request = pb::MakeRefRequest {
            name: name.as_str().to_owned(),
            head: id_bytes(head),
            rules: buffa::MessageField::some(wire::rules_message(&rules)),
            ..Default::default()
        };
        let answer = self
            .unary(self.client.make_ref_with_options(request, self.options()))
            .await?
            .into_owned();
        self::answer(required_ref(&answer.r#ref))
    }

    async fn move_ref(&self, name: &RefName, to: ChangesetId, expected: u64) -> Result<Ref, Error> {
        let request = pb::MoveRefRequest {
            name: name.as_str().to_owned(),
            to: id_bytes(to),
            expected,
            ..Default::default()
        };
        let answer = self
            .unary(self.client.move_ref_with_options(request, self.options()))
            .await?
            .into_owned();
        self::answer(required_ref(&answer.r#ref))
    }

    async fn set_ref_rules(
        &self,
        name: &RefName,
        rules: RefRules,
        expected: u64,
    ) -> Result<Ref, Error> {
        let request = pb::SetRefRulesRequest {
            name: name.as_str().to_owned(),
            rules: buffa::MessageField::some(wire::rules_message(&rules)),
            expected,
            ..Default::default()
        };
        let answer = self
            .unary(
                self.client
                    .set_ref_rules_with_options(request, self.options()),
            )
            .await?
            .into_owned();
        self::answer(required_ref(&answer.r#ref))
    }

    async fn tag(&self, name: &RefName) -> Result<Option<Tag>, Error> {
        let request = pb::TagRequest {
            name: name.as_str().to_owned(),
            ..Default::default()
        };
        let answer = self
            .unary(self.client.tag_with_options(request, self.options()))
            .await?
            .into_owned();
        answer
            .tag
            .as_deref()
            .map(|bytes| self::answer(wire::tag(name.as_str(), bytes)))
            .transpose()
    }

    async fn tags(&self, after: Option<&RefName>, limit: usize) -> Result<TagsPage, Error> {
        let request = pb::TagsRequest {
            after: after.map(|name| name.as_str().to_owned()),
            limit: count(limit),
            ..Default::default()
        };
        let answer = self
            .unary(self.client.tags_with_options(request, self.options()))
            .await?
            .into_owned();
        self::answer(wire::tags(&answer))
    }

    async fn tag_changesets(
        &self,
        after: Option<&RefName>,
        limit: usize,
    ) -> Result<TagChangesetsPage, Error> {
        let request = pb::TagChangesetsRequest {
            after: after.map(|name| name.as_str().to_owned()),
            limit: count(limit),
            ..Default::default()
        };
        let answer = self
            .unary(
                self.client
                    .tag_changesets_with_options(request, self.options()),
            )
            .await?
            .into_owned();
        self::answer(wire::tag_changesets(&answer))
    }

    async fn make_tag(&self, name: &RefName, tag: Tag) -> Result<(), Error> {
        let bytes = wire::tag_bytes(&tag);
        // A repository's first check: a tag must fit in one value of its state.
        let max = urd_meta::Limits::default().max_value_len;
        if bytes.len() > max {
            return Err(Error::Refused(Refusal::TagTooLarge {
                len: bytes.len(),
                max,
            }));
        }
        let request = pb::MakeTagRequest {
            name: name.as_str().to_owned(),
            tag: bytes,
            ..Default::default()
        };
        self.unary(self.client.make_tag_with_options(request, self.options()))
            .await?;
        Ok(())
    }

    async fn declare_source(&self, source: &SourceName, config: Hash) -> Result<(), Error> {
        let request = pb::DeclareSourceRequest {
            source: source.as_str().to_owned(),
            config: wire::hash_bytes(config),
            ..Default::default()
        };
        self.unary(
            self.client
                .declare_source_with_options(request, self.options()),
        )
        .await?;
        Ok(())
    }

    async fn declaration(&self, source: &SourceName) -> Result<Option<Hash>, Error> {
        let request = pb::DeclarationRequest {
            source: source.as_str().to_owned(),
            ..Default::default()
        };
        let answer = self
            .unary(
                self.client
                    .declaration_with_options(request, self.options()),
            )
            .await?
            .into_owned();
        answer
            .config
            .as_deref()
            .map(|config| self::answer(wire::hash(config, "config")))
            .transpose()
    }

    async fn map_ids(
        &self,
        source: &SourceName,
        entries: Vec<(SourceId, ChangesetId)>,
    ) -> Result<(), Error> {
        if entries.len() > MAX_ENTRIES {
            return Err(too_many(entries.len(), MAX_ENTRIES));
        }
        let request = pb::MapIdsRequest {
            source: source.as_str().to_owned(),
            entries: wire::map_entries_message(&entries),
            ..Default::default()
        };
        self.unary(self.client.map_ids_with_options(request, self.options()))
            .await?;
        Ok(())
    }

    async fn mapped_ids(
        &self,
        source: &SourceName,
        ids: &[SourceId],
    ) -> Result<Vec<Option<ChangesetId>>, Error> {
        check_ids(ids.len())?;
        let request = pb::MappedIdsRequest {
            source: source.as_str().to_owned(),
            ids: ids.iter().map(|id| id.as_bytes().to_vec()).collect(),
            ..Default::default()
        };
        let answer = self
            .unary(self.client.mapped_ids_with_options(request, self.options()))
            .await?
            .into_owned();
        if answer.changesets.len() != ids.len() {
            return Err(wrong_count(answer.changesets.len(), ids.len()));
        }
        answer
            .changesets
            .iter()
            .map(|changeset| self::answer(wire::maybe_id_from(changeset, "changesets")))
            .collect()
    }

    async fn find_mapped_ids(
        &self,
        source: &SourceName,
        prefix: &SourceIdPrefix,
    ) -> Result<FoundMapped, Error> {
        let request = pb::FindMappedIdsRequest {
            source: source.as_str().to_owned(),
            prefix: prefix.to_string(),
            ..Default::default()
        };
        let answer = self
            .unary(
                self.client
                    .find_mapped_ids_with_options(request, self.options()),
            )
            .await?
            .into_owned();
        self::answer(wire::found_mapped(&answer))
    }

    async fn changesets(&self, ids: &[ChangesetId]) -> Result<Vec<Option<Changeset>>, Error> {
        check_ids(ids.len())?;
        let request = pb::ChangesetsRequest {
            ids: ids_bytes(ids),
            ..Default::default()
        };
        let answer = self
            .unary(self.client.changesets_with_options(request, self.options()))
            .await?
            .into_owned();
        if answer.changesets.len() != ids.len() {
            return Err(wrong_count(answer.changesets.len(), ids.len()));
        }
        ids.iter()
            .zip(&answer.changesets)
            .map(|(&id, changeset)| {
                changeset
                    .changeset
                    .as_deref()
                    .map(|bytes| self::answer(wire::changeset(bytes, Some(id))))
                    .transpose()
            })
            .collect()
    }

    async fn entry(&self, at: ChangesetId, path: &RepoPath) -> Result<Option<Entry>, Error> {
        let request = pb::EntryRequest {
            at: id_bytes(at),
            path: path.as_str().to_owned(),
            ..Default::default()
        };
        let answer = self
            .unary(self.client.entry_with_options(request, self.options()))
            .await?
            .into_owned();
        answer
            .entry
            .as_option()
            .map(|entry| self::answer(wire::entry(entry, path)))
            .transpose()
    }

    async fn list_dir(
        &self,
        at: ChangesetId,
        dir: Option<&RepoPath>,
        after: Option<&Name>,
        limit: usize,
    ) -> Result<Listing, Error> {
        let request = pb::ListDirRequest {
            at: id_bytes(at),
            dir: dir.map(|dir| dir.as_str().to_owned()),
            after: after.map(|name| name.as_str().to_owned()),
            limit: count(limit),
            ..Default::default()
        };
        let answer = self
            .unary(self.client.list_dir_with_options(request, self.options()))
            .await?;
        self::answer(wire::listing(answer.view().listing.as_option()))
    }

    async fn root_tree(&self, at: ChangesetId) -> Result<TreeId, Error> {
        let request = pb::RootTreeRequest {
            at: id_bytes(at),
            ..Default::default()
        };
        let answer = self
            .unary(self.client.root_tree_with_options(request, self.options()))
            .await?
            .into_owned();
        self::answer(id(&answer.tree, "tree"))
    }

    async fn git_tree(&self, at: ChangesetId) -> Result<Result<Oid, NoGitTree>, Error> {
        use pb::git_tree_response::Tree;
        let request = pb::GitTreeRequest {
            at: id_bytes(at),
            ..Default::default()
        };
        let answer = self
            .unary(self.client.git_tree_with_options(request, self.options()))
            .await?
            .into_owned();
        match answer.tree.as_ref() {
            Some(Tree::Id(oid)) => Ok(Ok(self::answer(wire::oid(oid, "id"))?)),
            Some(Tree::None(why)) => Ok(Err(self::answer(wire::no_git_tree(why))?)),
            None => Err(malformed(&wire::Bad::missing("tree"))),
        }
    }

    async fn list_tree(
        &self,
        tree: TreeId,
        after: Option<&Name>,
        limit: usize,
    ) -> Result<Listing, Error> {
        let request = pb::ListTreeRequest {
            tree: id_bytes(tree),
            after: after.map(|name| name.as_str().to_owned()),
            limit: count(limit),
            ..Default::default()
        };
        let answer = self
            .unary(self.client.list_tree_with_options(request, self.options()))
            .await?;
        self::answer(wire::listing(answer.view().listing.as_option()))
    }

    async fn find_changesets(&self, prefix: &IdPrefix) -> Result<Found, Error> {
        let request = pb::FindChangesetsRequest {
            prefix: prefix.to_string(),
            ..Default::default()
        };
        let answer = self
            .unary(
                self.client
                    .find_changesets_with_options(request, self.options()),
            )
            .await?
            .into_owned();
        self::answer(wire::found(&answer))
    }

    async fn history(
        &self,
        include: &[ChangesetId],
        exclude: &[ChangesetId],
        limit: usize,
    ) -> Result<HistoryPage, Error> {
        // A repository's first checks, in its order.
        if include.len() > MAX_RANGE || exclude.len() > MAX_RANGE {
            if limit == 0 {
                return Err(Error::Refused(Refusal::ZeroLimit));
            }
            let side = if include.len() > MAX_RANGE {
                include.len()
            } else {
                exclude.len()
            };
            return Err(too_many(side, MAX_RANGE));
        }
        let request = pb::HistoryRequest {
            include: ids_bytes(include),
            exclude: ids_bytes(exclude),
            limit: count(limit),
            ..Default::default()
        };
        let answer = self
            .unary(self.client.history_with_options(request, self.options()))
            .await?
            .into_owned();
        self::answer(wire::history(&answer))
    }

    async fn is_ancestor(&self, ancestor: ChangesetId, of: ChangesetId) -> Result<bool, Error> {
        let request = pb::IsAncestorRequest {
            ancestor: id_bytes(ancestor),
            of: id_bytes(of),
            ..Default::default()
        };
        let answer = self
            .unary(
                self.client
                    .is_ancestor_with_options(request, self.options()),
            )
            .await?
            .into_owned();
        Ok(answer.ancestor)
    }

    async fn merge_bases(&self, a: ChangesetId, b: ChangesetId) -> Result<Vec<ChangesetId>, Error> {
        let request = pb::MergeBasesRequest {
            a: id_bytes(a),
            b: id_bytes(b),
            ..Default::default()
        };
        let answer = self
            .unary(
                self.client
                    .merge_bases_with_options(request, self.options()),
            )
            .await?
            .into_owned();
        self::answer(ids(&answer.bases, "bases"))
    }

    async fn first_parent_ancestor(
        &self,
        of: ChangesetId,
        n: u64,
    ) -> Result<Option<ChangesetId>, Error> {
        let request = pb::FirstParentAncestorRequest {
            of: id_bytes(of),
            n,
            ..Default::default()
        };
        let answer = self
            .unary(
                self.client
                    .first_parent_ancestor_with_options(request, self.options()),
            )
            .await?
            .into_owned();
        self::answer(wire::maybe_id(answer.ancestor.as_deref(), "ancestor"))
    }

    async fn file_changes(
        &self,
        of: ChangesetId,
        after: Option<&RepoPath>,
        limit: usize,
    ) -> Result<ChangesPage, Error> {
        let request = pb::FileChangesRequest {
            of: id_bytes(of),
            after: after.map(|path| path.as_str().to_owned()),
            limit: count(limit),
            ..Default::default()
        };
        let answer = self
            .unary(
                self.client
                    .file_changes_with_options(request, self.options()),
            )
            .await?
            .into_owned();
        self::answer(wire::changes(&answer))
    }

    async fn changed_files(
        &self,
        from: Option<ChangesetId>,
        to: Option<ChangesetId>,
        after: Option<&RepoPath>,
        limit: usize,
    ) -> Result<FilesPage, Error> {
        let request = pb::ChangedFilesRequest {
            from: from.map(id_bytes),
            to: to.map(id_bytes),
            after: after.map(|path| path.as_str().to_owned()),
            limit: count(limit),
            ..Default::default()
        };
        let answer = self
            .unary(
                self.client
                    .changed_files_with_options(request, self.options()),
            )
            .await?
            .into_owned();
        self::answer(wire::files(&answer))
    }

    async fn attest(
        &self,
        of: ChangesetId,
        about: urd_engine::About,
        kind: &urd_engine::AttestationKind,
        note: Option<&str>,
        expires: Option<i64>,
        agent: Option<&urd_types::agent::Agent>,
    ) -> Result<urd_engine::Attestation, Error> {
        self.attest_remotely(of, about, kind, (note, expires), agent)
            .await
    }

    async fn attestations(&self, of: ChangesetId) -> Result<urd_engine::Attestations, Error> {
        self.attestations_remotely(of).await
    }

    async fn revoke(
        &self,
        of: ChangesetId,
        about: urd_engine::About,
        kind: &urd_engine::AttestationKind,
        by: &str,
        agent: Option<&urd_types::agent::Agent>,
    ) -> Result<urd_engine::Attestation, Error> {
        self.revoke_remotely(of, about, kind, by, agent).await
    }

    async fn attest_tree(
        &self,
        tree: TreeId,
        kind: &urd_engine::AttestationKind,
        note: Option<&str>,
        expires: Option<i64>,
        agent: Option<&urd_types::agent::Agent>,
    ) -> Result<urd_engine::Attestation, Error> {
        self.attest_tree_remotely(tree, kind, (note, expires), agent)
            .await
    }

    async fn revoke_tree(
        &self,
        tree: TreeId,
        kind: &urd_engine::AttestationKind,
        by: &str,
        agent: Option<&urd_types::agent::Agent>,
    ) -> Result<urd_engine::Attestation, Error> {
        self.revoke_tree_remotely(tree, kind, by, agent).await
    }

    async fn attestation_log(
        &self,
        after: Option<u64>,
        limit: usize,
    ) -> Result<urd_engine::AttestationLogPage, Error> {
        self.attestation_log_remotely(after, limit).await
    }

    async fn land(&self, request: LandRequest) -> Result<Landed, Error> {
        let request = crate::landing::request_message(&request);
        let answer = self
            // On the heap: the call's future holds its request, and the agent in it, several
            // times over, and a caller may wait on many at once.
            .unary(Box::pin(
                self.client.land_with_options(request, self.options()),
            ))
            .await?
            .into_owned();
        self::answer(crate::landing::landed(&answer))
    }

    async fn commit_files(&self, call: CommitFiles) -> Result<urd_engine::Committed, Error> {
        if call.edits.len() > MAX_ITEMS {
            return Err(too_many(call.edits.len(), MAX_ITEMS));
        }
        let inline = call
            .edits
            .values()
            .map(|edit| match edit {
                Edit::Put {
                    contents: Contents::Bytes(bytes),
                    ..
                } => u64::try_from(bytes.len()).unwrap_or(u64::MAX),
                _ => 0,
            })
            .fold(0_u64, u64::saturating_add);
        if inline > MAX_INLINE_BYTES {
            return Err(Error::Refused(Refusal::TooManyBytes {
                bytes: inline,
                max: MAX_INLINE_BYTES,
            }));
        }
        let request = wire::commit_files_message(call);
        let answer = self
            .unary(
                self.client
                    .commit_files_with_options(request, self.options()),
            )
            .await?
            .into_owned();
        Ok(urd_engine::Committed {
            head: self::answer(id(&answer.head, "head"))?,
            version: answer.version,
            landed: self::answer(wire::maybe_landed(&answer.landed))?,
        })
    }

    async fn revert(&self, call: Revert) -> Result<Applied, Error> {
        let request = wire::revert_message(&call);
        let answer = self
            .unary(self.client.revert_with_options(request, self.options()))
            .await?
            .into_owned();
        Ok(Applied {
            head: self::answer(id(&answer.head, "head"))?,
            version: answer.version,
            merged: self::answer(wire::merged(&answer.merged))?,
            landed: self::answer(wire::maybe_landed(&answer.landed))?,
        })
    }

    async fn graft(&self, call: Graft) -> Result<Applied, Error> {
        let request = wire::graft_message(&call);
        let answer = self
            .unary(self.client.graft_with_options(request, self.options()))
            .await?
            .into_owned();
        Ok(Applied {
            head: self::answer(id(&answer.head, "head"))?,
            version: answer.version,
            merged: self::answer(wire::merged(&answer.merged))?,
            landed: self::answer(wire::maybe_landed(&answer.landed))?,
        })
    }

    async fn amend(&self, call: urd_engine::Amend) -> Result<urd_engine::Amended, Error> {
        let request = crate::amending::request_message(call);
        let answer = self
            // On the heap: the call's future holds its request, and the agent in it, several
            // times over, and a caller may wait on many at once.
            .unary(Box::pin(
                self.client.amend_with_options(request, self.options()),
            ))
            .await?
            .into_owned();
        self::answer(crate::amending::amended(&answer))
    }

    async fn sync(&self, call: urd_engine::SyncRequest) -> Result<urd_engine::Synced, Error> {
        let request = crate::syncing::request_message(call);
        let answer = self
            .unary(self.client.sync_with_options(request, self.options()))
            .await?
            .into_owned();
        self::answer(crate::syncing::synced(&answer))
    }

    async fn read_conflict_in(
        &self,
        ns: &Namespace,
        id: urd_types::id::ConflictId,
    ) -> Result<Option<urd_types::conflict::Conflict>, Error> {
        let request = pb::ReadConflictRequest {
            id: id_bytes(id),
            region: wire::region_of(ns),
            ..Default::default()
        };
        let answer = self
            .unary(
                self.client
                    .read_conflict_with_options(request, self.options()),
            )
            .await?
            .into_owned();
        answer
            .conflict
            .map(|bytes| self::answer(conflict_of(&bytes, id)))
            .transpose()
    }

    async fn conflicts(&self, at: ChangesetId) -> Result<Vec<urd_engine::ConflictAt>, Error> {
        let request = pb::ConflictsRequest {
            changeset: id_bytes(at),
            ..Default::default()
        };
        let answer = self
            .unary(self.client.conflicts_with_options(request, self.options()))
            .await?
            .into_owned();
        self::answer(
            answer
                .conflicts
                .iter()
                .map(|at| {
                    Ok(urd_engine::ConflictAt {
                        path: wire::path(&at.path, "path")?,
                        conflict: id(&at.conflict, "conflict")?,
                        why: at
                            .why
                            .iter()
                            .map(crate::landing::other_change)
                            .collect::<Read<_>>()?,
                    })
                })
                .collect(),
        )
    }

    async fn change_versions(
        &self,
        change: urd_types::id::ChangeId,
        after: Option<u64>,
        limit: usize,
    ) -> Result<urd_engine::VersionsPage, Error> {
        let request = pb::ChangeVersionsRequest {
            change: change.as_bytes().to_vec(),
            after,
            limit: count(limit),
            ..Default::default()
        };
        let answer = self
            .unary(
                self.client
                    .change_versions_with_options(request, self.options()),
            )
            .await?
            .into_owned();
        self::answer(crate::amending::versions(&answer))
    }

    async fn set_attachment(
        &self,
        subject: &urd_engine::AttachSubject,
        kind: &urd_engine::AttachmentKind,
        name: &urd_engine::AttachmentName,
        content: ContentId,
        expected: Option<u64>,
    ) -> Result<urd_engine::Attachment, Error> {
        self.set_attachment_remotely(subject, kind, name, content, expected)
            .await
    }

    async fn attachment(
        &self,
        subject: &urd_engine::AttachSubject,
        kind: &urd_engine::AttachmentKind,
        name: &urd_engine::AttachmentName,
    ) -> Result<Option<urd_engine::Attachment>, Error> {
        self.attachment_remotely(subject, kind, name).await
    }

    async fn attachments(
        &self,
        subject: &urd_engine::AttachSubject,
        kind: Option<&urd_engine::AttachmentKind>,
    ) -> Result<Vec<urd_engine::Attachment>, Error> {
        self.attachments_remotely(subject, kind).await
    }

    async fn remove_attachment(
        &self,
        subject: &urd_engine::AttachSubject,
        kind: &urd_engine::AttachmentKind,
        name: &urd_engine::AttachmentName,
        expected: Option<u64>,
    ) -> Result<urd_engine::Attachment, Error> {
        self.remove_attachment_remotely(subject, kind, name, expected)
            .await
    }

    async fn redact_attachment(
        &self,
        subject: &urd_engine::AttachSubject,
        kind: &urd_engine::AttachmentKind,
        name: &urd_engine::AttachmentName,
        reason: &str,
    ) -> Result<urd_engine::Redacted, Error> {
        self.redact_attachment_remotely(subject, kind, name, reason)
            .await
    }

    async fn attachment_log(
        &self,
        after: Option<u64>,
        limit: usize,
    ) -> Result<urd_engine::AttachmentLogPage, Error> {
        self.attachment_log_remotely(after, limit).await
    }

    async fn attachment_history(
        &self,
        subject: &urd_engine::AttachSubject,
        kind: &urd_engine::AttachmentKind,
        name: &urd_engine::AttachmentName,
        before: Option<u64>,
        limit: usize,
    ) -> Result<urd_engine::AttachmentHistoryPage, Error> {
        self.attachment_history_remotely(subject, kind, name, before, limit)
            .await
    }

    async fn attachment_version(
        &self,
        subject: &urd_engine::AttachSubject,
        kind: &urd_engine::AttachmentKind,
        name: &urd_engine::AttachmentName,
        version: u64,
    ) -> Result<urd_engine::Attachment, Error> {
        self.attachment_version_remotely(subject, kind, name, version)
            .await
    }
}

/// The workspace a write of one answers with, which it must hold.
fn required_workspace<P: buffa::ProtoBox<pb::WorkspaceInfo>>(
    field: &buffa::MessageField<pb::WorkspaceInfo, P>,
) -> Read<WorkspaceInfo> {
    wire::workspace_info(
        field
            .as_option()
            .ok_or_else(|| wire::Bad::missing("workspace"))?,
    )
}

/// A ref that an answer must hold.
fn required_ref<P: buffa::ProtoBox<pb::Ref>>(field: &buffa::MessageField<pb::Ref, P>) -> Read<Ref> {
    wire::reference(field.as_option().ok_or_else(|| wire::Bad::missing("ref"))?)
}
