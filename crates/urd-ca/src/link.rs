//! Links: connections of mutual TLS between two nodes of a cluster, each side checked by
//! the other (see [`crate::verify`]), and what each learns of the other.
//!
//! **Opening a link** ([`Links::connect`]): a connection through the environment's network,
//! then TLS 1.3, offering `h2` by ALPN, the node's certificate presented, the other's
//! checked; then the node waits for one byte, [`READY`], which the node that accepted
//! writes once it checked the certificate of the one that opened: in TLS 1.3 a client
//! learns that its certificate was refused only at its next read, so the link is given only
//! once both sides took it, and a refusal is an error of the opening, not of a later call.
//! A caller that expects a node names it, and a link to another is refused.
//!
//! **Accepting one** ([`Links::accept`], or [`Links::accept_started`] after a look at the
//! greeting): TLS 1.3, a certificate required of the node that opened, checked; then the
//! byte [`READY`].
//!
//! **A new certificate** ([`Links::renew`]) serves every handshake from then on: the links
//! open keep theirs.

use std::fmt;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, PoisonError, RwLock};
use std::task::{Context, Poll};
use std::time::Duration;

use rustls::client::{ResolvesClientCert, Resumption};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::server::{ClientHello, NoServerSessionStorage, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use rustls::{ClientConfig, ServerConfig, SignatureScheme};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, ReadBuf};
use tokio_rustls::server::StartHandshake;
use tokio_rustls::{TlsAcceptor, TlsConnector, TlsStream};
use urd_env::{Env, Net as _, StreamOf};

use crate::authority::Validity;
use crate::key::SecretKey;
use crate::node::{NodeId, Roles};
use crate::peer::{NotANode, Peer};
use crate::revoked::Revocations;
use crate::verify::{ClientCheck, Clock, ServerCheck, Trust};

/// The protocol a link offers by ALPN: HTTP/2, which the calls between nodes go over.
pub const LINK_ALPN: &[u8] = b"h2";

/// The byte the node that accepted a link writes once it took the other's certificate,
/// before anything else.
pub const READY: u8 = 1;

/// How long the handshake of a link may take, the byte [`READY`] included.
pub const HANDSHAKE: Duration = Duration::from_secs(10);

/// The name a link is opened to when its host is neither a DNS name nor an address: it
/// plays no part in the checks.
const NO_NAME: &str = "node.urd.invalid";

/// Why a link could not be opened or accepted.
#[derive(Debug)]
#[non_exhaustive]
pub enum LinkError {
    /// The connection failed, or TLS refused it: this side refused the other's
    /// certificate, or the other refused this side's.
    Io(io::Error),
    /// The handshake took longer than [`HANDSHAKE`].
    TimedOut,
    /// The node at the other end is not the one expected.
    OtherNode {
        /// The node expected.
        expected: NodeId,
        /// The node its certificate names.
        found: NodeId,
    },
    /// A certificate or a key can't be used.
    Identity(String),
}

impl fmt::Display for LinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "{error}"),
            Self::TimedOut => write!(
                f,
                "the handshake took more than {} seconds",
                HANDSHAKE.as_secs()
            ),
            Self::OtherNode { expected, found } => {
                write!(f, "the node there is {found}, not {expected}")
            }
            Self::Identity(why) => write!(f, "{why}"),
        }
    }
}

impl std::error::Error for LinkError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<NotANode> for LinkError {
    fn from(error: NotANode) -> Self {
        Self::Identity(error.to_string())
    }
}

/// A node's certificate and its private key, and what the certificate says.
pub struct Identity {
    peer: Peer,
    validity: Validity,
    cert: CertificateDer<'static>,
    key: SecretKey,
}

impl fmt::Debug for Identity {
    /// What the certificate says: never the key.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Identity")
            .field("peer", &self.peer)
            .field("validity", &self.validity)
            .finish_non_exhaustive()
    }
}

impl Identity {
    /// The identity of the certificate `cert`, which holds within `validity`, and its key
    /// `key`.
    ///
    /// # Errors
    ///
    /// [`LinkError::Identity`] if the certificate names no node, or `key` is not its key.
    pub fn new(
        cert: CertificateDer<'static>,
        key: SecretKey,
        validity: Validity,
    ) -> Result<Self, LinkError> {
        let parsed = webpki::EndEntityCert::try_from(&cert)
            .map_err(|error| LinkError::Identity(format!("the certificate: {error:?}")))?;
        let peer = Peer::from_cert(&parsed)?;
        if parsed.subject_public_key_info().as_ref() != key.public().subject_public_key_info() {
            return Err(LinkError::Identity(
                "the key is not that of the certificate".to_owned(),
            ));
        }
        Ok(Self {
            peer,
            validity,
            cert,
            key,
        })
    }

    /// The node the certificate names, its roles and its serial.
    pub fn peer(&self) -> &Peer {
        &self.peer
    }

    /// When the certificate holds.
    pub fn validity(&self) -> Validity {
        self.validity
    }

    /// The certificate, in DER.
    pub fn cert(&self) -> &CertificateDer<'static> {
        &self.cert
    }

    /// The private key.
    pub fn key(&self) -> &SecretKey {
        &self.key
    }
}

/// The provider of TLS every link is made with: `ring`'s.
pub(crate) fn provider() -> Arc<CryptoProvider> {
    #[allow(
        deprecated,
        reason = "ring offers no post-quantum key exchange; the provider that does, aws-lc-rs, \
                  carries a licence outside those this project takes"
    )]
    let provider = rustls::crypto::ring::default_provider();
    Arc::new(provider)
}

/// The certificate and key TLS presents for `cert` and `key`.
pub(crate) fn certified(
    provider: &CryptoProvider,
    cert: &CertificateDer<'static>,
    key: &SecretKey,
) -> Result<Arc<CertifiedKey>, LinkError> {
    let signing = provider
        .key_provider
        .load_private_key(key.private_key_der())
        .map_err(|error| LinkError::Identity(format!("the key: {error}")))?;
    Ok(Arc::new(CertifiedKey::new(vec![cert.clone()], signing)))
}

/// The certificate a node presents now, which a renewal replaces.
struct Current {
    certified: RwLock<(Arc<CertifiedKey>, Arc<Identity>)>,
}

impl fmt::Debug for Current {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Current")
    }
}

impl Current {
    fn key(&self) -> Arc<CertifiedKey> {
        Arc::clone(
            &self
                .certified
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .0,
        )
    }

    fn identity(&self) -> Arc<Identity> {
        Arc::clone(
            &self
                .certified
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .1,
        )
    }
}

impl ResolvesServerCert for Current {
    fn resolve(&self, _: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(self.key())
    }
}

impl ResolvesClientCert for Current {
    fn resolve(&self, _: &[&[u8]], _: &[SignatureScheme]) -> Option<Arc<CertifiedKey>> {
        Some(self.key())
    }

    fn has_certs(&self) -> bool {
        true
    }
}

/// A node's side of the links of its cluster: its certificate, the authority it trusts,
/// the serials it refuses, and the configurations of TLS made of them. A clone shares all
/// of it.
pub struct Links<E: Env> {
    env: E,
    provider: Arc<CryptoProvider>,
    current: Arc<Current>,
    client: Arc<ClientConfig>,
    server: Arc<ServerConfig>,
}

impl<E: Env> Clone for Links<E> {
    fn clone(&self) -> Self {
        Self {
            env: self.env.clone(),
            provider: Arc::clone(&self.provider),
            current: Arc::clone(&self.current),
            client: Arc::clone(&self.client),
            server: Arc::clone(&self.server),
        }
    }
}

impl<E: Env> fmt::Debug for Links<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Links")
            .field("identity", &self.current.identity())
            .finish_non_exhaustive()
    }
}

impl<E: Env> Links<E> {
    /// The links of the node of `identity`, in a cluster whose authority's certificate is
    /// `authority`, refusing the serials of `revoked`, at the times of the clock of `env`.
    ///
    /// # Errors
    ///
    /// [`LinkError::Identity`] if the authority's certificate or the node's key can't be
    /// used.
    pub fn new(
        env: E,
        authority: &CertificateDer<'_>,
        identity: Identity,
        revoked: Revocations,
    ) -> Result<Self, LinkError> {
        let provider = provider();
        let trust = Arc::new(
            Trust::new(env.clone(), authority, revoked).map_err(|error| {
                LinkError::Identity(format!("the authority's certificate: {error}"))
            })?,
        );
        let key = certified(&provider, identity.cert(), identity.key())?;
        let current = Arc::new(Current {
            certified: RwLock::new((key, Arc::new(identity))),
        });
        let clock = Arc::new(Clock(env.clone()));
        let versions = &[&rustls::version::TLS13];
        let mut client = ClientConfig::builder_with_details(Arc::clone(&provider), clock.clone())
            .with_protocol_versions(versions)
            .map_err(|error| LinkError::Identity(error.to_string()))?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(ServerCheck(Arc::clone(&trust))))
            .with_client_cert_resolver(Arc::clone(&current) as Arc<dyn ResolvesClientCert>);
        client.alpn_protocols = vec![LINK_ALPN.to_vec()];
        client.resumption = Resumption::disabled();
        let mut server = ServerConfig::builder_with_details(Arc::clone(&provider), clock)
            .with_protocol_versions(versions)
            .map_err(|error| LinkError::Identity(error.to_string()))?
            .with_client_cert_verifier(Arc::new(ClientCheck(trust)))
            .with_cert_resolver(Arc::clone(&current) as Arc<dyn ResolvesServerCert>);
        server.alpn_protocols = vec![LINK_ALPN.to_vec()];
        server.session_storage = Arc::new(NoServerSessionStorage {});
        server.send_tls13_tickets = 0;
        Ok(Self {
            env,
            provider,
            current,
            client: Arc::new(client),
            server: Arc::new(server),
        })
    }

    /// The node's identity now: the certificate its handshakes present.
    pub fn identity(&self) -> Arc<Identity> {
        self.current.identity()
    }

    /// Presents `identity` at every handshake from now on.
    ///
    /// # Errors
    ///
    /// [`LinkError::Identity`] if its key can't be used, or it is of another node: then
    /// nothing changes.
    pub fn renew(&self, identity: Identity) -> Result<(), LinkError> {
        let now = self.identity();
        if identity.peer().node != now.peer().node {
            return Err(LinkError::Identity(format!(
                "the certificate is of the node {}, not {}",
                identity.peer().node,
                now.peer().node
            )));
        }
        let key = certified(&self.provider, identity.cert(), identity.key())?;
        *self
            .current
            .certified
            .write()
            .unwrap_or_else(PoisonError::into_inner) = (key, Arc::new(identity));
        Ok(())
    }

    /// The node's number.
    pub fn node(&self) -> NodeId {
        self.identity().peer().node
    }

    /// The node's roles.
    pub fn roles(&self) -> Roles {
        self.identity().peer().roles
    }

    /// The configuration of TLS of the links this node opens.
    pub fn client_config(&self) -> Arc<ClientConfig> {
        Arc::clone(&self.client)
    }

    /// The configuration of TLS of the links this node accepts.
    pub fn server_config(&self) -> Arc<ServerConfig> {
        Arc::clone(&self.server)
    }

    /// Opens a link to the node at `host` and `port`, as the [module](self) says; if
    /// `expect` is given, the node there must be it.
    ///
    /// # Errors
    ///
    /// [`LinkError`] if the connection fails, either side refuses the other's certificate,
    /// the node there is not the one expected, or the handshake takes too long.
    pub async fn connect(
        &self,
        host: &str,
        port: u16,
        expect: Option<NodeId>,
    ) -> Result<Link<StreamOf<E>>, LinkError> {
        let opening = async {
            let stream = self
                .env
                .net()
                .connect(host, port)
                .await
                .map_err(LinkError::Io)?;
            let name = ServerName::try_from(host.to_owned())
                .or_else(|_| ServerName::try_from(NO_NAME))
                .map_err(|error| LinkError::Identity(error.to_string()))?;
            let mut tls = TlsConnector::from(Arc::clone(&self.client))
                .connect(name, stream)
                .await
                .map_err(LinkError::Io)?;
            let peer = peer_of(tls.get_ref().1.peer_certificates())?;
            if let Some(expected) = expect
                && peer.node != expected
            {
                return Err(LinkError::OtherNode {
                    expected,
                    found: peer.node,
                });
            }
            let ready = tls.read_u8().await.map_err(LinkError::Io)?;
            if ready != READY {
                return Err(LinkError::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "the node there did not say the link is ready",
                )));
            }
            Ok(Link {
                stream: TlsStream::Client(tls),
                peer,
            })
        };
        tokio::time::timeout(HANDSHAKE, opening)
            .await
            .map_err(|_| LinkError::TimedOut)?
    }

    /// Accepts a link on `stream`, as the [module](self) says.
    ///
    /// # Errors
    ///
    /// [`LinkError`] if the handshake fails, the other's certificate is refused, or the
    /// handshake takes too long.
    pub async fn accept<S>(&self, stream: S) -> Result<Link<S>, LinkError>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let accepting = async {
            let tls = TlsAcceptor::from(Arc::clone(&self.server))
                .accept(stream)
                .await
                .map_err(LinkError::Io)?;
            ready(tls).await
        };
        tokio::time::timeout(HANDSHAKE, accepting)
            .await
            .map_err(|_| LinkError::TimedOut)?
    }

    /// Accepts a link whose greeting `start` was read already, as [`Links::accept`] does.
    ///
    /// # Errors
    ///
    /// As [`Links::accept`].
    pub async fn accept_started<S>(&self, start: StartHandshake<S>) -> Result<Link<S>, LinkError>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let accepting = async {
            let tls = start
                .into_stream(Arc::clone(&self.server))
                .await
                .map_err(LinkError::Io)?;
            ready(tls).await
        };
        tokio::time::timeout(HANDSHAKE, accepting)
            .await
            .map_err(|_| LinkError::TimedOut)?
    }
}

/// The link of the accepted stream `tls`, once it said so to the other node.
async fn ready<S>(mut tls: tokio_rustls::server::TlsStream<S>) -> Result<Link<S>, LinkError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let peer = peer_of(tls.get_ref().1.peer_certificates())?;
    tls.write_all(&[READY]).await.map_err(LinkError::Io)?;
    tls.flush().await.map_err(LinkError::Io)?;
    Ok(Link {
        stream: TlsStream::Server(tls),
        peer,
    })
}

/// The node the certificates `certs` of a handshake name: the first, which the handshake
/// checked.
fn peer_of(certs: Option<&[CertificateDer<'_>]>) -> Result<Peer, LinkError> {
    let cert = certs
        .and_then(<[_]>::first)
        .ok_or_else(|| LinkError::Identity("the other node presented no certificate".to_owned()))?;
    let cert = webpki::EndEntityCert::try_from(cert)
        .map_err(|error| LinkError::Identity(format!("the certificate: {error:?}")))?;
    Ok(Peer::from_cert(&cert)?)
}

/// A link: a stream of TLS to another node, and who that node is.
pub struct Link<S> {
    stream: TlsStream<S>,
    peer: Peer,
}

impl<S> fmt::Debug for Link<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Link")
            .field("peer", &self.peer)
            .finish_non_exhaustive()
    }
}

impl<S> Link<S> {
    /// The node at the other end.
    pub fn peer(&self) -> &Peer {
        &self.peer
    }

    /// Its stream and the node at the other end.
    pub fn into_parts(self) -> (TlsStream<S>, Peer) {
        (self.stream, self.peer)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for Link<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for Link<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }
}
