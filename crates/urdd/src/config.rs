//! The configuration of a data folder: `urdd.toml`, at its top.
//!
//! | Key | Type | Default | What |
//! |---|---|---|---|
//! | `listen` | string | `127.0.0.1:7700` | the address the repositories are served on |
//! | `admin` | string | `127.0.0.1:7701` | the address of the admin service: a loopback address |
//! | `tls.cert` | string | none | the certificate chain, in PEM, from the data folder if relative |
//! | `tls.key` | string | none | its private key, in PEM, from the data folder if relative |
//! | `limits.calls` | integer | 1,024 | calls in flight, in all |
//! | `limits.calls_per_connection` | integer | 128 | calls in flight on one connection |
//! | `limits.request_bytes` | integer | 512 MiB | bytes of requests being read, in all |
//! | `limits.call_ms` | integer | 60,000 | the longest a call may take, its request read included |
//! | `limits.stop_ms` | integer | 10,000 | at a stop, how long calls in flight may take to finish |
//!
//! `tls` gives both keys or neither. Without it the server speaks plain HTTP, which it does
//! only on a loopback address unless told otherwise at its start (see
//! [`Server::open`](crate::Server::open)).
//!
//! A key this version does not know is an error, not a warning: a mistyped limit must not
//! leave a server running without it.

use std::fmt::{self, Write as _};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::time::Duration;

use toml::de::{DeTable, DeValue};

/// The name of the configuration, at the top of a data folder.
pub const FILE_NAME: &str = "urdd.toml";

/// The largest configuration read: 64 KiB.
pub const MAX_FILE_LEN: u64 = 64 << 10;

/// The default address of the repositories: the loopback, port 7700.
pub const DEFAULT_LISTEN: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 7700);

/// The default address of the admin service: the loopback, port 7701.
pub const DEFAULT_ADMIN: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 7701);

/// The configuration of a data folder: see the [module documentation](self).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    /// The address the repositories are served on.
    pub listen: SocketAddr,
    /// The address of the admin service: always a loopback address.
    pub admin: SocketAddr,
    /// The certificate and key of TLS, if the server speaks it.
    pub tls: Option<Tls>,
    /// The limits of calls.
    pub limits: Limits,
}

/// Where the certificate chain and the private key of TLS are, in PEM. A relative path is
/// from the top of the data folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tls {
    /// The certificate chain: the server's certificate first.
    pub cert: PathBuf,
    /// The private key of the server's certificate.
    pub key: PathBuf,
}

/// The limits of calls. Past a limit of calls or of bytes, a call is refused at once with
/// `resource_exhausted`; past its time, it is cut with `deadline_exceeded`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Calls in flight, in all.
    pub calls: u32,
    /// Calls in flight on one connection.
    pub calls_per_connection: u32,
    /// Bytes of requests being read, in all: a request counts for the length it declares,
    /// or for the most a request may be when it declares none, from its start to the end
    /// of its call.
    pub request_bytes: u64,
    /// The longest a call may take, from its start, its request read included.
    pub call_time: Duration,
    /// At a stop, how long the calls in flight may take to finish before they are cut.
    pub stop_time: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            calls: 1024,
            calls_per_connection: 128,
            request_bytes: 512 << 20,
            call_time: Duration::from_secs(60),
            stop_time: Duration::from_secs(10),
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            listen: DEFAULT_LISTEN,
            admin: DEFAULT_ADMIN,
            tls: None,
            limits: Limits::default(),
        }
    }
}

/// Why a configuration is not valid.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigError {
    /// The key at fault, if one is.
    pub key: Option<String>,
    /// What is wrong.
    pub why: String,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.key {
            Some(key) => write!(f, "`{key}`: {}", self.why),
            None => f.write_str(&self.why),
        }
    }
}

impl std::error::Error for ConfigError {}

/// The error of `key`.
fn bad(key: &str, why: impl Into<String>) -> ConfigError {
    ConfigError {
        key: Some(key.to_owned()),
        why: why.into(),
    }
}

impl Config {
    /// The configuration that the TOML `text` gives: each key absent takes its default.
    ///
    /// # Errors
    ///
    /// [`ConfigError`] if the text is not TOML, a key is unknown or has a value of the
    /// wrong type or out of range, `tls` lacks one of its keys, or `admin` is not a
    /// loopback address.
    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        let table = DeTable::parse(text).map_err(|error| ConfigError {
            key: None,
            why: error.message().to_owned(),
        })?;
        let mut config = Self::default();
        let (mut cert, mut key) = (None, None);
        for (name, value) in table.get_ref() {
            let name: &str = name.get_ref();
            match name {
                "listen" => config.listen = address(name, value.get_ref())?,
                "admin" => config.admin = address(name, value.get_ref())?,
                "tls" => {
                    for (name, value) in table_of(name, value.get_ref())? {
                        let full = format!("tls.{}", name.get_ref());
                        let path = Some(PathBuf::from(string(&full, value.get_ref())?));
                        match name.get_ref().as_ref() {
                            "cert" => cert = path,
                            "key" => key = path,
                            _ => return Err(bad(&full, "unknown key")),
                        }
                    }
                }
                "limits" => {
                    for (name, value) in table_of(name, value.get_ref())? {
                        let full = format!("limits.{}", name.get_ref());
                        let n = positive(&full, value.get_ref())?;
                        let limits = &mut config.limits;
                        match name.get_ref().as_ref() {
                            "calls" => limits.calls = small(&full, n)?,
                            "calls_per_connection" => {
                                limits.calls_per_connection = small(&full, n)?;
                            }
                            "request_bytes" => limits.request_bytes = n,
                            "call_ms" => limits.call_time = Duration::from_millis(n),
                            "stop_ms" => limits.stop_time = Duration::from_millis(n),
                            _ => return Err(bad(&full, "unknown key")),
                        }
                    }
                }
                _ => return Err(bad(name, "unknown key")),
            }
        }
        config.tls = match (cert, key) {
            (Some(cert), Some(key)) => Some(Tls { cert, key }),
            (None, None) => None,
            (Some(_), None) => return Err(bad("tls.key", "missing: `tls.cert` needs it")),
            (None, Some(_)) => return Err(bad("tls.cert", "missing: `tls.key` needs it")),
        };
        if !config.admin.ip().is_loopback() {
            return Err(bad(
                "admin",
                "must be a loopback address: the admin service answers its own machine alone",
            ));
        }
        Ok(config)
    }

    /// The configuration as TOML, with a comment for each key, as `urdd init` writes it.
    pub fn to_toml(&self) -> String {
        let limits = &self.limits;
        let tls = match &self.tls {
            Some(tls) => format!(
                "[tls]\ncert = {}\nkey = {}\n",
                quoted(&tls.cert.to_string_lossy()),
                quoted(&tls.key.to_string_lossy())
            ),
            None => "# [tls]\n# cert = \"cert.pem\"\n# key = \"key.pem\"\n".to_owned(),
        };
        format!(
            "# The configuration of a data folder of urdd.\n\
             \n\
             # The address the repositories are served on. Without `tls`, a loopback address\n\
             # only, unless `urdd serve` is given --insecure-plain.\n\
             listen = \"{listen}\"\n\
             \n\
             # The address of the admin service, which makes and lists repositories: a\n\
             # loopback address.\n\
             admin = \"{admin}\"\n\
             \n\
             # TLS: the certificate chain and its private key, in PEM, from this folder if\n\
             # relative.\n\
             {tls}\
             \n\
             [limits]\n\
             # Calls in flight, in all and on one connection: past them, a call is refused.\n\
             calls = {calls}\n\
             calls_per_connection = {per_connection}\n\
             # Bytes of requests being read at once, in all.\n\
             request_bytes = {bytes}\n\
             # The longest a call may take, its request read included, in milliseconds.\n\
             call_ms = {call}\n\
             # At a stop, how long calls in flight may take to finish, in milliseconds.\n\
             stop_ms = {stop}\n",
            listen = self.listen,
            admin = self.admin,
            calls = limits.calls,
            per_connection = limits.calls_per_connection,
            bytes = limits.request_bytes,
            call = limits.call_time.as_millis(),
            stop = limits.stop_time.as_millis(),
        )
    }
}

/// `text` as a TOML basic string.
fn quoted(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            // Writing to a string never fails.
            c if c.is_control() => drop(write!(out, "\\u{:04X}", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The table `value` of `key`.
fn table_of<'a, 'i>(key: &str, value: &'a DeValue<'i>) -> Result<&'a DeTable<'i>, ConfigError> {
    match value {
        DeValue::Table(table) => Ok(table),
        _ => Err(bad(key, "must be a table")),
    }
}

/// The string `value` of `key`.
fn string<'a>(key: &str, value: &'a DeValue<'_>) -> Result<&'a str, ConfigError> {
    match value {
        DeValue::String(string) => Ok(string.as_ref()),
        _ => Err(bad(key, "must be a string")),
    }
}

/// The address `value` of `key`: an IP address and a port.
fn address(key: &str, value: &DeValue<'_>) -> Result<SocketAddr, ConfigError> {
    string(key, value)?.parse().map_err(|_| {
        bad(
            key,
            "must be an IP address and a port, such as \"127.0.0.1:7700\" or \"[::1]:7700\"",
        )
    })
}

/// The integer `value` of `key`, at least 1.
fn positive(key: &str, value: &DeValue<'_>) -> Result<u64, ConfigError> {
    let DeValue::Integer(integer) = value else {
        return Err(bad(key, "must be an integer"));
    };
    match u64::from_str_radix(integer.as_str(), integer.radix()) {
        Ok(0) | Err(_) => Err(bad(key, "must be an integer from 1")),
        Ok(n) => Ok(n),
    }
}

/// `n`, the value of `key`, as a count of calls.
fn small(key: &str, n: u64) -> Result<u32, ConfigError> {
    // A semaphore holds fewer permits than `u32::MAX`; a million calls in flight is far
    // past what one server answers.
    const MAX: u64 = 1 << 20;
    if n > MAX {
        return Err(bad(key, format!("must be at most {MAX}")));
    }
    u32::try_from(n).map_err(|_| bad(key, format!("must be at most {MAX}")))
}
