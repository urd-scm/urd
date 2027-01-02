//! The configuration of a data folder: `urdd.toml`, at its top.
//!
//! | Key | Type | Default | What |
//! |---|---|---|---|
//! | `listen` | string | `127.0.0.1:7700` | the address the repositories are served on |
//! | `admin` | string | `127.0.0.1:7701` | the address of the admin service: a loopback address |
//! | `tls.cert` | string | none | the certificate chain, in PEM, from the data folder if relative |
//! | `tls.key` | string | none | its private key, in PEM, from the data folder if relative |
//! | `limits.connections` | integer | 4,096 | connections served at once: past it, a new one waits to be accepted |
//! | `limits.calls` | integer | 1,024 | calls in flight, in all |
//! | `limits.calls_per_connection` | integer | 128 | calls in flight on one connection |
//! | `limits.calls_without_token_per_address` | integer | 32 | calls with no token in flight from one address, as reads of public repositories |
//! | `limits.request_bytes` | integer | 512 MiB | bytes of requests being read, in all |
//! | `limits.call_ms` | integer | 60,000 | the longest a call may take, its request read included |
//! | `limits.stop_ms` | integer | 10,000 | at a stop, how long calls in flight may take to finish |
//! | `server.committer` | string | `urd <urd@localhost>` | who commits the changesets a land makes, and a graft, as `Name <email>` |
//! | `land.max_file_bytes` | integer | 2 GiB | the largest file a land takes |
//! | `land.max_files` | integer | 1,000,000 | the most files the stack of a land changes |
//! | `land.batch` | integer | 64 | the most lands onto one ref in one transaction |
//! | `land.merge_ms` | integer | 10,000 | the longest a land may take to merge the files its stack and the ref both changed |
//! | `land.spares` | integer | 2 | the workers of the syntax-tree merge started ahead, each for one land, from 0 to 16 |
//! | `login.ttl` | string | `8h` | how long the token of a sign-in with an SSH key lasts, such as `30m` or `12h`: at most 24 hours |
//! | `login.addresses` | array of strings | none | the addresses a client names the server by, as `host` or `host:port`: a sign-in at another is refused. None: the DNS names of the certificate of TLS, alone and with the port served on; with no certificate either, signing in with an SSH key is off |
//! | `login.per_second` | integer | 256 | the calls of signing in answered a second, in all |
//! | `bubbles.trash_days` | integer | 7 | how many days a workspace deleted, or past the expiry someone set, keeps its objects in the trash, where an undeletion brings it back, before the server removes them; from 1 to 3,650 |
//! | `bubbles.open_stores` | integer | 256 | the most stores of workspaces' bubbles a repository keeps open, each with its files: past it, the least used are closed, once durable, and opened again when needed; from 1 to 1,048,576 |
//! | `repos.trash_days` | integer | 30 | how many days a deleted repository stays in the trash, restorable, before the server purges it, at most 3,650 (see [`crate::lifecycle`]) |
//! | `cluster.listen` | string | none | the address the node serves its cluster on: links with the other nodes, and joins on the node of the authority (see [`crate::cluster`]). None: no cluster served |
//! | `cluster.cert_ttl` | string | `7d` | how long the certificates of nodes that this node's authority makes last, from `1h` to `30d`: each node renews its own at two thirds of its life |
//!
//! `tls` gives both keys or neither. Without it the server speaks plain HTTP, which it does
//! only on a loopback address unless told otherwise at its start (see
//! [`Server::open`](crate::Server::open)).
//!
//! A server takes sign-ins with an SSH key only at addresses it knows as its own, so that
//! no server in the middle relays a user's signature for this one in its own name:
//! `login.addresses`, or else the DNS names of its certificate. A server of plain HTTP
//! with no `login.addresses` takes none, and says so in its log at its start (see
//! [`crate::login`]).
//!
//! The tokens a server mints for its users at the call of a service acting for them, such
//! as a forge, take no key here: `login.ttl` is not theirs, and they last 15 minutes at
//! most, a bound of the program. The service's token of the mint right is made on the
//! folder, with `urdd token mint --op mint` (see [`crate::minting`]).
//!
//! A key this version does not know is an error, not a warning: a mistyped limit must not
//! leave a server running without it.

use std::fmt::{self, Write as _};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::time::Duration;

use toml::de::{DeTable, DeValue};
use urd_types::changeset::Person;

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
    /// Who commits the changesets a land makes, and those a graft makes: the server's
    /// identity.
    pub committer: Person,
    /// The bounds of lands.
    pub land: Land,
    /// The bounds of sign-ins.
    pub login: Login,
    /// The trash of workspaces' bubbles.
    pub bubbles: Bubbles,
    /// How long a deleted repository stays in the trash.
    pub trash: Trash,
    /// The cluster this node serves.
    pub cluster: Cluster,
    /// Where the objects of repositories are kept, on a node of a cluster.
    pub objects: Objects,
}

/// Where the objects of repositories are kept, on a node of a cluster (see
/// [`crate::store`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Objects {
    /// Whether a node with the role `api` keeps the objects and records of its repositories
    /// on the cluster's store nodes, not in each repository's folder. No by default.
    pub replicated: bool,
    /// How much a store node holds, in any unit the same for every node: placement gives it
    /// a share of the keys in proportion. 1 by default.
    pub capacity: u64,
    /// The node's failure domain: the nodes that may fail together, as the machines of a
    /// rack. Copies of an object go to distinct ones while there are enough. None by
    /// default: a domain of its own.
    pub domain: String,
    /// How often a store node runs a round of anti-entropy with each peer. Ten minutes by
    /// default.
    pub rounds_every: Duration,
}

impl Default for Objects {
    fn default() -> Self {
        Self {
            replicated: false,
            capacity: 1,
            domain: String::new(),
            rounds_every: Duration::from_mins(10),
        }
    }
}

impl Objects {
    /// The table `objects` as TOML, with a comment for each key: see [`Config::to_toml`].
    fn to_toml(&self) -> String {
        format!(
            "[objects]\n\
             # On a node of a cluster with the role api: whether the objects and records of\n\
             # repositories are kept on the cluster's store nodes, not in each repository's\n\
             # folder.\n\
             replicated = {replicated}\n\
             # On a store node: how much it holds, in any unit the same for every node.\n\
             capacity = {capacity}\n\
             # The node's failure domain, as a rack: copies go to distinct ones. None: its own.\n\
             domain = {domain}\n\
             # On a store node: how often, in seconds, it compares what it holds with each peer.\n\
             rounds_secs = {rounds}\n",
            replicated = self.replicated,
            capacity = self.capacity,
            domain = quoted(&self.domain),
            rounds = self.rounds_every.as_secs(),
        )
    }
}

/// The section `[objects]`, `table`.
fn objects(table: &DeTable<'_>) -> Result<Objects, ConfigError> {
    let mut objects = Objects::default();
    for (name, value) in table {
        let full = format!("objects.{}", name.get_ref());
        match name.get_ref().as_ref() {
            "replicated" => match value.get_ref() {
                DeValue::Boolean(yes) => objects.replicated = *yes,
                _ => return Err(bad(&full, "must be true or false")),
            },
            "capacity" => objects.capacity = positive(&full, value.get_ref())?,
            "domain" => string(&full, value.get_ref())?.clone_into(&mut objects.domain),
            "rounds_secs" => {
                objects.rounds_every = Duration::from_secs(positive(&full, value.get_ref())?);
            }
            _ => return Err(bad(&full, "unknown key")),
        }
    }
    Ok(objects)
}

/// The cluster: where this node serves it, and how long the certificates of its authority
/// last (see [`crate::cluster`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cluster {
    /// The address of the cluster's listener: links, in TLS both ways with the
    /// certificates of the cluster, and joins on the node of the authority. None: the
    /// server serves no cluster.
    pub listen: Option<SocketAddr>,
    /// How long the certificates of nodes that this node's authority makes last: from
    /// [`MIN_CERT_TTL`] to [`MAX_CERT_TTL`].
    pub cert_ttl: Duration,
}

/// The shortest life of a node's certificate: an hour.
pub const MIN_CERT_TTL: Duration = Duration::from_hours(1);

/// The longest life of a node's certificate: 30 days.
pub const MAX_CERT_TTL: Duration = Duration::from_hours(24 * 30);

impl Default for Cluster {
    fn default() -> Self {
        Self {
            listen: None,
            cert_ttl: urd_ca::NODE_LIFETIME,
        }
    }
}

impl Cluster {
    /// The table `cluster` as TOML, with a comment for each key: see [`Config::to_toml`].
    fn to_toml(self) -> String {
        let listen = match self.listen {
            Some(listen) => format!("listen = \"{listen}\"\n"),
            None => "# listen = \"0.0.0.0:7702\"\n".to_owned(),
        };
        format!(
            "[cluster]\n\
             # The address this node serves its cluster on: links with the other nodes, in TLS\n\
             # both ways with the certificates of the cluster, and the joins of new nodes on\n\
             # the node of the authority. None: no cluster served.\n\
             {listen}\
             # How long the certificates of nodes that this node's authority makes last, from\n\
             # 1h to 30d: each node renews its own at two thirds of its life.\n\
             cert_ttl = \"{ttl}s\"\n",
            ttl = self.cert_ttl.as_secs(),
        )
    }
}

/// The section `[cluster]`, `table`.
fn cluster(table: &DeTable<'_>) -> Result<Cluster, ConfigError> {
    let mut cluster = Cluster::default();
    for (name, value) in table {
        let full = format!("cluster.{}", name.get_ref());
        match name.get_ref().as_ref() {
            "listen" => cluster.listen = Some(address(&full, value.get_ref())?),
            "cert_ttl" => {
                let text = string(&full, value.get_ref())?;
                let ttl = crate::tokens::parse_ttl(text)
                    .map_err(|error| bad(&full, error.to_string()))?;
                if !(MIN_CERT_TTL..=MAX_CERT_TTL).contains(&ttl) {
                    return Err(bad(&full, "must be from 1h to 30d"));
                }
                cluster.cert_ttl = ttl;
            }
            _ => return Err(bad(&full, "unknown key")),
        }
    }
    Ok(cluster)
}

/// The bubbles of workspaces: how many stores of them a repository keeps open, what a
/// workspace dropped keeps, and how long (see [`urd_engine::Engine::sweep_trash`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bubbles {
    /// How many days a workspace dropped keeps its objects in the trash, where an
    /// undeletion brings it back: from 1 to [`MAX_TRASH_DAYS`].
    pub trash_days: u32,
    /// The most stores of bubbles a repository keeps open, each with its files (see
    /// [`urd_local::Options::with_open_bubbles`]): from 1 to [`MAX_OPEN_STORES`].
    pub open_stores: usize,
}

/// The most days a trash keeps a bubble, or a repository: ten years.
pub const MAX_TRASH_DAYS: u32 = 3650;

/// The most stores of bubbles a repository may keep open.
pub const MAX_OPEN_STORES: usize = 1 << 20;

impl Default for Bubbles {
    fn default() -> Self {
        Self {
            trash_days: urd_engine::TRASH_DAYS,
            open_stores: urd_local::OPEN_BUBBLES,
        }
    }
}

/// How long a deleted repository stays in the trash (see [`crate::lifecycle`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Trash {
    /// The days it stays, restorable, before the server purges it: from 1 to
    /// [`MAX_TRASH_DAYS`].
    pub days: u32,
}

impl Default for Trash {
    fn default() -> Self {
        Self { days: 30 }
    }
}

/// The bounds of sign-ins with an SSH key (see [`crate::login`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Login {
    /// How long the token of a sign-in lasts: at most [`MAX_LOGIN_TTL`].
    pub ttl: Duration,
    /// The addresses a client names the server by, in lower case, as the host of a URL and
    /// its port if the URL names one: a challenge for another is refused. Empty: the DNS
    /// names of the certificate of TLS; with none, no sign-in (see [`crate::login`]).
    pub addresses: Vec<String>,
    /// The calls of the service of signing in answered a second, in all.
    pub per_second: u32,
}

/// The longest a token of a sign-in lasts: a day.
pub const MAX_LOGIN_TTL: Duration = Duration::from_hours(24);

impl Default for Login {
    fn default() -> Self {
        Self {
            ttl: Duration::from_hours(8),
            addresses: Vec::new(),
            per_second: 256,
        }
    }
}

/// The bounds of lands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Land {
    /// The largest file a land takes, in bytes.
    pub max_file_bytes: u64,
    /// The most files the stack of a land changes.
    pub max_files: u64,
    /// The most lands onto one ref that one transaction takes.
    pub batch: u32,
    /// The longest a land may take to merge the files its stack and the ref both changed,
    /// its attempts together: past it, the files left are conflicts.
    pub merge_time: Duration,
    /// How many workers of the syntax-tree merge the server keeps started ahead, each to
    /// serve one land and then be retired: so that a land does not wait for one to start.
    pub spares: u32,
}

impl Default for Land {
    fn default() -> Self {
        let limits = urd_engine::LandLimits::default();
        Self {
            max_file_bytes: limits.max_file_bytes,
            max_files: limits.max_files,
            batch: 64,
            merge_time: limits.merge_time,
            spares: 2,
        }
    }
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
    /// Connections to the repositories served at once: past it, a new connection waits in
    /// the listening socket's queue until one ends, rather than being taken in and failing
    /// for want of a file. The program raises its limit of open files for them at its start,
    /// and warns when the system's limit leaves too few (see [`open_files`](crate::open_files)).
    pub connections: u32,
    /// Calls in flight, in all.
    pub calls: u32,
    /// Calls in flight on one connection.
    pub calls_per_connection: u32,
    /// Calls with no token in flight from one address, as reads of public repositories
    /// and sign-ins are: past it, another is refused.
    pub calls_without_token_per_address: u32,
    /// Bytes of requests being read, in all: a request counts for the length it declares,
    /// or for the bytes of it read so far when it declares none, until the end of its call.
    pub request_bytes: u64,
    /// The longest a call may take, from its start, its request read included.
    pub call_time: Duration,
    /// At a stop, how long the calls in flight may take to finish before they are cut.
    pub stop_time: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            connections: 4096,
            calls: 1024,
            calls_per_connection: 128,
            calls_without_token_per_address: 32,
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
            committer: urd_engine::land::default_committer(),
            land: Land::default(),
            login: Login::default(),
            bubbles: Bubbles::default(),
            trash: Trash::default(),
            cluster: Cluster::default(),
            objects: Objects::default(),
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
    /// wrong type or out of range, `tls` lacks one of its keys, `admin` is not a loopback
    /// address, or `server.committer` is not of the form `Name <email>`.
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
                            "connections" => limits.connections = small(&full, n)?,
                            "calls" => limits.calls = small(&full, n)?,
                            "calls_per_connection" => {
                                limits.calls_per_connection = small(&full, n)?;
                            }
                            "calls_without_token_per_address" => {
                                limits.calls_without_token_per_address = small(&full, n)?;
                            }
                            "request_bytes" => limits.request_bytes = n,
                            "call_ms" => limits.call_time = Duration::from_millis(n),
                            "stop_ms" => limits.stop_time = Duration::from_millis(n),
                            _ => return Err(bad(&full, "unknown key")),
                        }
                    }
                }
                "server" => {
                    for (name, value) in table_of(name, value.get_ref())? {
                        let full = format!("server.{}", name.get_ref());
                        match name.get_ref().as_ref() {
                            "committer" => {
                                config.committer = person(&full, string(&full, value.get_ref())?)?;
                            }
                            _ => return Err(bad(&full, "unknown key")),
                        }
                    }
                }
                "land" => {
                    for (name, value) in table_of(name, value.get_ref())? {
                        let full = format!("land.{}", name.get_ref());
                        let land = &mut config.land;
                        if name.get_ref() == "spares" {
                            land.spares = spares(&full, value.get_ref())?;
                            continue;
                        }
                        let n = positive(&full, value.get_ref())?;
                        match name.get_ref().as_ref() {
                            "max_file_bytes" => land.max_file_bytes = n,
                            "max_files" => land.max_files = n,
                            "batch" => land.batch = batch(&full, n)?,
                            "merge_ms" => land.merge_time = Duration::from_millis(n),
                            _ => return Err(bad(&full, "unknown key")),
                        }
                    }
                }
                "login" => config.login = login(table_of(name, value.get_ref())?)?,
                "bubbles" => config.bubbles = bubbles(table_of(name, value.get_ref())?)?,
                "repos" => config.trash = trash(table_of(name, value.get_ref())?)?,
                "cluster" => config.cluster = cluster(table_of(name, value.get_ref())?)?,
                "objects" => config.objects = objects(table_of(name, value.get_ref())?)?,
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
             # Connections served at once: past it, a new one waits to be accepted.\n\
             connections = {connections}\n\
             # Calls in flight, in all and on one connection: past them, a call is refused.\n\
             calls = {calls}\n\
             calls_per_connection = {per_connection}\n\
             # Calls with no token in flight from one address, as reads of public\n\
             # repositories.\n\
             calls_without_token_per_address = {without_token}\n\
             # Bytes of requests being read at once, in all.\n\
             request_bytes = {bytes}\n\
             # The longest a call may take, its request read included, in milliseconds.\n\
             call_ms = {call}\n\
             # At a stop, how long calls in flight may take to finish, in milliseconds.\n\
             stop_ms = {stop}\n\
             \n\
             [server]\n\
             # Who commits the changesets a land makes, as `Name <email>`.\n\
             committer = {committer}\n\
             \n\
             [land]\n\
             # The largest file a land takes, in bytes, and the most files its stack changes.\n\
             max_file_bytes = {max_file_bytes}\n\
             max_files = {max_files}\n\
             # The most lands onto one ref that one transaction takes.\n\
             batch = {batch}\n\
             # The longest a land may take to merge the files its stack and the ref both\n\
             # changed, in milliseconds: past it, the files left are conflicts.\n\
             merge_ms = {merge_ms}\n\
             # The workers of the syntax-tree merge started ahead, each for one land.\n\
             spares = {spares}\n\
             \n\
             [login]\n\
             # How long the token of a sign-in with an SSH key lasts: at most 24h.\n\
             ttl = \"{ttl}s\"\n\
             # The addresses clients name this server by, as `host` or `host:port`, the port if\n\
             # their URLs name it: a sign-in at another is refused. Empty: the DNS names of\n\
             # the certificate of TLS, alone and with the port served on; with no certificate\n\
             # either, signing in with an SSH key is off.\n\
             addresses = [{addresses}]\n\
             # The calls of signing in answered a second, in all.\n\
             per_second = {per_second}\n\
             \n\
             {bubbles}\
             \n\
             {trash}\
             \n\
             {cluster}\
             \n\
             {objects}",
            listen = self.listen,
            admin = self.admin,
            connections = limits.connections,
            calls = limits.calls,
            per_connection = limits.calls_per_connection,
            without_token = limits.calls_without_token_per_address,
            bytes = limits.request_bytes,
            call = limits.call_time.as_millis(),
            stop = limits.stop_time.as_millis(),
            committer = quoted(&format!(
                "{} <{}>",
                self.committer.name, self.committer.email
            )),
            max_file_bytes = self.land.max_file_bytes,
            max_files = self.land.max_files,
            batch = self.land.batch,
            merge_ms = self.land.merge_time.as_millis(),
            spares = self.land.spares,
            ttl = self.login.ttl.as_secs(),
            addresses = quoted_list(&self.login.addresses),
            per_second = self.login.per_second,
            bubbles = self.bubbles.to_toml(),
            trash = self.trash.to_toml(),
            cluster = self.cluster.to_toml(),
            objects = self.objects.to_toml(),
        )
    }
}

impl Bubbles {
    /// The table `bubbles` as TOML, with a comment for each key: see [`Config::to_toml`].
    fn to_toml(self) -> String {
        format!(
            "[bubbles]\n\
             # How many days a workspace deleted, or past the expiry someone set, keeps its\n\
             # objects in the trash, where `urd ws undelete` brings it back.\n\
             trash_days = {trash_days}\n\
             # The most stores of workspaces' bubbles a repository keeps open: past it, the\n\
             # least used are closed, once durable, and opened again when needed.\n\
             open_stores = {open_stores}\n",
            trash_days = self.trash_days,
            open_stores = self.open_stores,
        )
    }
}

/// The bubbles' settings that the table `bubbles` gives.
fn bubbles(table: &DeTable<'_>) -> Result<Bubbles, ConfigError> {
    let mut bubbles = Bubbles::default();
    for (name, value) in table {
        let full = format!("bubbles.{}", name.get_ref());
        let n = positive(&full, value.get_ref())?;
        match name.get_ref().as_ref() {
            "trash_days" => {
                bubbles.trash_days = u32::try_from(n)
                    .ok()
                    .filter(|&days| days <= MAX_TRASH_DAYS)
                    .ok_or_else(|| bad(&full, format!("at most {MAX_TRASH_DAYS} days")))?;
            }
            "open_stores" => {
                bubbles.open_stores = usize::try_from(n)
                    .ok()
                    .filter(|&stores| stores <= MAX_OPEN_STORES)
                    .ok_or_else(|| bad(&full, format!("at most {MAX_OPEN_STORES} stores")))?;
            }
            _ => return Err(bad(&full, "unknown key")),
        }
    }
    Ok(bubbles)
}

impl Trash {
    /// The table `repos` as TOML, with a comment for each key: see [`Config::to_toml`].
    fn to_toml(self) -> String {
        format!(
            "[repos]\n\
             # How many days a deleted repository stays in the trash, restorable, before the\n\
             # server purges it: at most {MAX_TRASH_DAYS}.\n\
             trash_days = {days}\n",
            days = self.days,
        )
    }
}

/// The section `[repos]`, `table`: how long the trash keeps a repository.
fn trash(table: &DeTable<'_>) -> Result<Trash, ConfigError> {
    let mut trash = Trash::default();
    for (name, value) in table {
        let full = format!("repos.{}", name.get_ref());
        match name.get_ref().as_ref() {
            "trash_days" => {
                trash.days = u32::try_from(positive(&full, value.get_ref())?)
                    .ok()
                    .filter(|&days| days <= MAX_TRASH_DAYS)
                    .ok_or_else(|| bad(&full, format!("at most {MAX_TRASH_DAYS} days")))?;
            }
            _ => return Err(bad(&full, "unknown key")),
        }
    }
    Ok(trash)
}

/// The bounds of sign-ins of the table `login`.
fn login(table: &DeTable<'_>) -> Result<Login, ConfigError> {
    let mut login = Login::default();
    for (name, value) in table {
        let full = format!("login.{}", name.get_ref());
        match name.get_ref().as_ref() {
            "ttl" => {
                let text = string(&full, value.get_ref())?;
                let ttl = crate::tokens::parse_ttl(text)
                    .map_err(|error| bad(&full, error.to_string()))?;
                if ttl > MAX_LOGIN_TTL {
                    return Err(bad(&full, "must be at most 24h"));
                }
                login.ttl = ttl;
            }
            "addresses" => {
                let DeValue::Array(items) = value.get_ref() else {
                    return Err(bad(&full, "must be an array of strings"));
                };
                for item in &**items {
                    let address = string(&full, item.get_ref())?;
                    let fits = !address.is_empty()
                        && address.len() <= 255
                        && address
                            .bytes()
                            .all(|b| b.is_ascii_graphic() && !b.is_ascii_uppercase())
                        && !address.contains(['/', '@', '?', '#']);
                    if !fits {
                        return Err(bad(
                            &full,
                            format!(
                                "{address:?} is no address of a server: a host in lower case, and its port if a URL names it"
                            ),
                        ));
                    }
                    login.addresses.push(address.to_owned());
                }
            }
            "per_second" => login.per_second = small(&full, positive(&full, value.get_ref())?)?,
            _ => return Err(bad(&full, "unknown key")),
        }
    }
    Ok(login)
}

/// The person `text`, the value of `key`: a name, a space and an email between `<` and
/// `>`, as git writes one. Neither holds `<`, `>` or a line break, which git can't write.
fn person(key: &str, text: &str) -> Result<Person, ConfigError> {
    let wrong = || {
        bad(
            key,
            "must be a name and an email, as \"Name <name@example.com>\"",
        )
    };
    let (name, email) = text
        .strip_suffix('>')
        .and_then(|text| text.split_once(" <"))
        .ok_or_else(wrong)?;
    let name = name.trim();
    let fits = |part: &str| !part.is_empty() && !part.contains(['<', '>', '\n', '\r', '\0']);
    if !fits(name) || !fits(email) {
        return Err(wrong());
    }
    Ok(Person {
        name: name.to_owned(),
        email: email.to_owned(),
    })
}

/// `n`, the value of `key`, as the size of a batch of lands.
fn batch(key: &str, n: u64) -> Result<u32, ConfigError> {
    // A transaction holds 1,024 operations, and each land takes at least five.
    const MAX: u64 = 200;
    if n > MAX {
        return Err(bad(key, format!("must be at most {MAX}")));
    }
    u32::try_from(n).map_err(|_| bad(key, format!("must be at most {MAX}")))
}

/// The number of spares `value`, of `key`: from 0 to 16.
fn spares(key: &str, value: &DeValue<'_>) -> Result<u32, ConfigError> {
    const MAX: u32 = 16;
    let DeValue::Integer(integer) = value else {
        return Err(bad(key, "must be an integer"));
    };
    match u32::from_str_radix(integer.as_str(), integer.radix()) {
        Ok(n) if n <= MAX => Ok(n),
        _ => Err(bad(key, format!("must be an integer from 0 to {MAX}"))),
    }
}

/// `items` as the items of a TOML array of basic strings, separated by commas.
fn quoted_list(items: &[String]) -> String {
    items
        .iter()
        .map(|item| quoted(item))
        .collect::<Vec<_>>()
        .join(", ")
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
