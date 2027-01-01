//! What a node's certificate names: the node, its roles, and the certificate's serial.

use std::fmt;
use std::str::FromStr;

use crate::node::{NodeId, Role, Roles};

/// The scheme and authority of every name a node's certificate holds.
const SCHEME: &str = "urd://";

/// The URI that names the node, up to its number.
const NODE_PREFIX: &str = "urd://node/";

/// The URI that names a role, up to its name.
const ROLE_PREFIX: &str = "urd://role/";

/// The most bytes of a serial: RFC 5280 allows 20.
const MAX_SERIAL: usize = 20;

/// The serial of a certificate: its bytes as DER writes its number, big-endian, in two's
/// complement, with no byte to spare.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Serial(Box<[u8]>);

impl Serial {
    /// The serial whose bytes are `bytes`.
    pub fn new(bytes: &[u8]) -> Self {
        Self(bytes.into())
    }

    /// Its bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Display for Serial {
    /// Its bytes in hexadecimal, in lower case.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&crate::hex(&self.0))
    }
}

impl fmt::Debug for Serial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Serial({self})")
    }
}

/// A text that is no serial.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidSerial;

impl fmt::Display for InvalidSerial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "not a serial: 1 to {MAX_SERIAL} bytes, as an even number of hexadecimal digits"
        )
    }
}

impl std::error::Error for InvalidSerial {}

impl FromStr for Serial {
    type Err = InvalidSerial;

    /// An even number of hexadecimal digits, of 1 to 20 bytes.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if text.is_empty() || text.len() % 2 != 0 || text.len() > 2 * MAX_SERIAL {
            return Err(InvalidSerial);
        }
        let digit = |b: u8| char::from(b).to_digit(16).ok_or(InvalidSerial);
        let bytes = text
            .as_bytes()
            .chunks(2)
            .map(|pair| Ok(u8::try_from(digit(pair[0])? * 16 + digit(pair[1])?).unwrap_or(0)))
            .collect::<Result<Vec<_>, InvalidSerial>>()?;
        Ok(Self::new(&bytes))
    }
}

/// The node at the other end of a link, as its certificate names it, once the certificate
/// checked: signed by the cluster's authority, holding at the time, not revoked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Peer {
    /// The node.
    pub node: NodeId,
    /// The roles its certificate gives it.
    pub roles: Roles,
    /// The serial of its certificate, which revokes it.
    pub serial: Serial,
}

/// Why a certificate names no node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotANode(pub &'static str);

impl fmt::Display for NotANode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the certificate names no node of the cluster: {}",
            self.0
        )
    }
}

impl std::error::Error for NotANode {}

/// The names a certificate of the node `node`, of the roles `roles`, holds: see the
/// [crate's documentation](crate).
pub(crate) fn names(node: NodeId, roles: Roles) -> Vec<String> {
    std::iter::once(format!("{NODE_PREFIX}{node}"))
        .chain(roles.iter().map(|role| format!("{ROLE_PREFIX}{role}")))
        .collect()
}

impl Peer {
    /// The node the certificate `cert` names, read strictly: exactly one name of a node,
    /// one name or more of roles, each known and named once, and no other name, neither a
    /// URI nor a DNS name. It checks nothing else: not the signature, not the time, not
    /// the revocation, which [`crate::verify`] does first.
    ///
    /// # Errors
    ///
    /// [`NotANode`] if the certificate names no node so.
    pub fn from_cert(cert: &webpki::EndEntityCert<'_>) -> Result<Self, NotANode> {
        if cert.valid_dns_names().next().is_some() {
            return Err(NotANode("it holds a DNS name"));
        }
        let mut node = None;
        let mut roles = Roles::NONE;
        for uri in cert.valid_uri_names() {
            if let Some(number) = uri.strip_prefix(NODE_PREFIX) {
                let number = NodeId::from_canonical(number)
                    .ok_or(NotANode("a node's number not of 16 digits"))?;
                if node.replace(number).is_some() {
                    return Err(NotANode("it names two nodes"));
                }
            } else if let Some(name) = uri.strip_prefix(ROLE_PREFIX) {
                let role = Role::from_str(name).map_err(|_| NotANode("a role it does not know"))?;
                if roles.contains(role) {
                    return Err(NotANode("it names a role twice"));
                }
                roles = roles.with(role);
            } else if uri.starts_with(SCHEME) {
                return Err(NotANode("a name of the cluster it does not know"));
            } else {
                return Err(NotANode("a name outside the cluster"));
            }
        }
        let node = node.ok_or(NotANode("it names no node"))?;
        if roles.is_empty() {
            return Err(NotANode("it gives no role"));
        }
        Ok(Self {
            node,
            roles,
            serial: Serial::new(cert.serial()),
        })
    }
}
