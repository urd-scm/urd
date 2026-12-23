//! The URL of a repository on a server: `https://host[:port]/name`, the repository's name
//! after the server's address, slashes allowed in it. Plain `http` is for a server on the
//! loopback, where nothing crosses a network: to any other host only with the variable
//! [`INSECURE_PLAIN_VAR`] set, for tests and private networks.

use std::fmt;

use crate::context::Vars;
use crate::failure::{Details, Failure};

/// The variable that lets plain `http` reach a host other than the loopback, when set to
/// anything but the empty string.
pub const INSECURE_PLAIN_VAR: &str = "URD_INSECURE_PLAIN";

/// The URL of a repository on a server, checked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoUrl {
    /// `https` or `http`.
    scheme: &'static str,
    /// The host, in lowercase; an address of IPv6 in brackets.
    host: String,
    /// The port, if the URL names one other than the scheme's own.
    port: Option<u16>,
    /// The repository's name, without the slashes around it.
    name: String,
}

impl RepoUrl {
    /// The URL that `text` writes.
    ///
    /// # Errors
    ///
    /// `invalid-url` if it is not an `http` or `https` URL with a host and a repository's
    /// name, or if it holds a user, a query or a fragment.
    pub fn parse(text: &str) -> Result<Self, Failure> {
        let shown = shown(text);
        let invalid = |why: &str| invalid_url(&shown, why);
        let (scheme, rest) = text
            .split_once("://")
            .ok_or_else(|| invalid("not a URL: it has no scheme, as in https://host/name"))?;
        let scheme = match scheme.to_ascii_lowercase().as_str() {
            "https" => "https",
            "http" => "http",
            _ => return Err(invalid("only https and http are served")),
        };
        let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
        if authority.contains('@') {
            return Err(invalid(
                "a user in the URL: a token goes through `urd login`, never in a URL",
            ));
        }
        if rest.contains(['?', '#']) {
            return Err(invalid("a query or a fragment"));
        }
        let (host, port) =
            split_port(authority).ok_or_else(|| invalid("a port that is not a number"))?;
        let host = host.to_ascii_lowercase();
        let bracketed = host.starts_with('[') && host.ends_with(']');
        if host.is_empty()
            || (!bracketed
                && !host
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_')))
        {
            return Err(invalid("no host, or a host that is not one"));
        }
        let name = path.trim_matches('/');
        if name.is_empty() {
            return Err(invalid("no repository's name after the host"));
        }
        if name
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
            || name
                .chars()
                .any(|c| c.is_control() || c == ' ' || c == '\\')
        {
            return Err(invalid("a repository's name that is not one"));
        }
        let default = if scheme == "https" { 443 } else { 80 };
        Ok(Self {
            scheme,
            host,
            port: port.filter(|&port| port != default),
            name: name.to_owned(),
        })
    }

    /// The origin of the server: scheme, host and port, as a token is kept under it.
    pub fn origin(&self) -> String {
        match self.port {
            Some(port) => format!("{}://{}:{port}", self.scheme, self.host),
            None => format!("{}://{}", self.scheme, self.host),
        }
    }

    /// The repository's name on the server.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Whether it is reached in plain text.
    pub fn is_plain(&self) -> bool {
        self.scheme == "http"
    }

    /// Whether its host is the loopback: `localhost`, an address of `127.0.0.0/8`, or
    /// `[::1]`.
    pub fn is_loopback(&self) -> bool {
        let host = self.host.as_str();
        host == "localhost"
            || host == "[::1]"
            || host.strip_prefix("127.").is_some_and(|rest| {
                rest.split('.').count() == 3
                    && rest.split('.').all(|part| part.parse::<u8>().is_ok())
            })
    }

    /// Checks that the URL may be reached as the variables `vars` allow: plain `http` only
    /// to the loopback, unless [`INSECURE_PLAIN_VAR`] is set.
    ///
    /// # Errors
    ///
    /// `invalid-url` for plain `http` to another host without the variable.
    pub fn check_reachable(&self, vars: &Vars) -> Result<(), Failure> {
        let allowed = vars
            .get(INSECURE_PLAIN_VAR)
            .is_some_and(|value| !value.is_empty());
        if self.is_plain() && !self.is_loopback() && !allowed {
            return Err(Failure::new(
                format!(
                    "{self} is plain http to a host off the loopback: a token would cross the \
                     network in the clear"
                ),
                Some(format!(
                    "use https; or, on a network of your own, set {INSECURE_PLAIN_VAR}=1"
                )),
                Details::InvalidUrl {
                    url: self.to_string(),
                    why: "plain http off the loopback".to_owned(),
                },
            ));
        }
        Ok(())
    }
}

/// Writes the URL whole, as the client takes it.
impl fmt::Display for RepoUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.origin(), self.name)
    }
}

/// The host and the port of `authority`; `None` if the port is not a number.
fn split_port(authority: &str) -> Option<(&str, Option<u16>)> {
    // The colons of an address of IPv6 are inside its brackets.
    let after = authority.rfind(']').map_or(0, |end| end + 1);
    match authority[after..].rfind(':') {
        Some(colon) => {
            let colon = after + colon;
            let port = authority[colon + 1..].parse::<u16>().ok()?;
            Some((&authority[..colon], Some(port)))
        }
        None => Some((authority, None)),
    }
}

/// `text` as a failure may show it: without what comes before a host's `@`, nor a query or
/// a fragment, which may hold secrets.
fn shown(text: &str) -> String {
    let text = text.split(['?', '#']).next().unwrap_or_default();
    let Some((scheme, rest)) = text.split_once("://") else {
        return text.to_owned();
    };
    let (authority, path) = rest
        .split_once('/')
        .map_or((rest, None), |(a, p)| (a, Some(p)));
    let authority = match authority.rsplit_once('@') {
        Some((_, host)) => format!("…@{host}"),
        None => authority.to_owned(),
    };
    match path {
        Some(path) => format!("{scheme}://{authority}/{path}"),
        None => format!("{scheme}://{authority}"),
    }
}

/// The failure of a URL, `text`, that can't name a repository, as `why` says.
pub fn invalid_url(text: &str, why: &str) -> Failure {
    Failure::new(
        format!("{text:?} can't name a repository on a server: {why}"),
        Some("a remote's URL is the server's address, then the repository's name, as in https://host/name".to_owned()),
        Details::InvalidUrl {
            url: text.to_owned(),
            why: why.to_owned(),
        },
    )
}
