//! The daemon of the machine, `urd node`, as a command finds it: the reads and the fetches
//! of a repository on a server go through it when it runs, and straight to the server when
//! it does not.
//!
//! A command looks for the daemon in its folder: the one `URD_NODE_DIR` names, else
//! `urd/node` in the user's folder of caches (`$XDG_CACHE_HOME`, else `$HOME/.cache`, on
//! Linux; `$HOME/Library/Caches` on macOS; `%LOCALAPPDATA%` on Windows). With
//! `URD_NODE=off`, it looks for none.
//!
//! Through the daemon go the reads a daemon may answer from what it holds, and the fetches
//! of trees; writes go to the server, always. A call the daemon fails for its own sake — it
//! stopped, it broke off, it gave a wrong answer — is made again straight to the server, and
//! the command leaves the daemon alone from then on: the server is the judge of every
//! answer, and a daemon can only make a command faster, never make it fail. A refusal of
//! the server, which the daemon passes on, is the command's answer.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use urd_auth::Token;
use urd_engine::{Error, Transport, TransportKind};
use urd_env::Env;
use urd_node::Place;
use urd_rpc::{ObjectsClient, ObjectsError, RemoteClient};

use crate::context::{Context, System, Vars};
use crate::url::RepoUrl;

/// The variable that turns the daemon off: `URD_NODE=off`.
pub const NODE_VAR: &str = "URD_NODE";

/// The variable that names the daemon's folder.
pub const NODE_DIR_VAR: &str = "URD_NODE_DIR";

/// The variable that bounds the daemon's caches on the disk, as [`parse_size`] reads it:
/// over the configuration's `node.cache-limit`.
pub const CACHE_LIMIT_VAR: &str = "URD_NODE_CACHE_LIMIT";

/// The variable that names the size from which the daemon passes reads of a file through
/// to the file of its cache, on the mounts Urd's privileged helper made: `off` for none
/// (64 KiB by default).
pub const PASSTHROUGH_MIN_VAR: &str = "URD_NODE_PASSTHROUGH_MIN";

/// The variable that, `off`, keeps the daemon from mounting through Urd's privileged helper.
pub const HELPER_VAR: &str = "URD_NODE_HELPER";

/// The bytes `text` says: a number of bytes, or a number then a unit, `B`, `KiB`, `MiB`,
/// `GiB` or `TiB` in any case, a space between or not; `None` if it says none, or more than
/// fits in 64 bits.
pub fn parse_size(text: &str) -> Option<u64> {
    let text = text.trim();
    let digits = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(digits);
    let number: u64 = number.parse().ok()?;
    let unit = unit.trim_start();
    let shift = if unit.is_empty() {
        0
    } else {
        10 * ["b", "kib", "mib", "gib", "tib"]
            .iter()
            .position(|known| unit.eq_ignore_ascii_case(known))?
    };
    number.checked_mul(1 << shift)
}

/// The way to a repository through the daemon of the machine.
#[derive(Debug)]
pub struct Route {
    /// The repository, through the daemon, with the user's token.
    pub client: RemoteClient,
    /// Its objects, through the daemon.
    pub objects: ObjectsClient,
    /// Whether the daemon failed a call of this command: then the rest go to the server.
    down: AtomicBool,
}

impl Route {
    /// The way through `client`, a client of the daemon.
    pub fn new(client: RemoteClient) -> Self {
        Self {
            objects: client.objects(),
            client,
            down: AtomicBool::new(false),
        }
    }

    /// Whether the daemon is still to be asked.
    pub fn up(&self) -> bool {
        !self.down.load(Ordering::Relaxed)
    }

    /// Whether `error`, from a call through the daemon, is the daemon's own failure, to make
    /// the call again straight to the server; the daemon is left alone from then on if so.
    pub fn failed(&self, error: &Error) -> bool {
        let own = own_failure(error);
        if own {
            self.down.store(true, Ordering::Relaxed);
        }
        own
    }

    /// As [`failed`](Self::failed), for a call of objects.
    pub fn failed_objects(&self, error: &ObjectsError) -> bool {
        let own = match error {
            ObjectsError::Remote(error) => own_failure(error),
            ObjectsError::BadAnswer(_) => true,
            _ => false,
        };
        if own {
            self.down.store(true, Ordering::Relaxed);
        }
        own
    }
}

/// Whether `error`, from a call through the daemon, may be the daemon's failure rather than
/// the server's answer: any failure on the way, but a refused token or a missing repository,
/// which the daemon passes on from the server.
fn own_failure(error: &Error) -> bool {
    match error {
        Error::Transport(Transport { kind, .. }) => !matches!(
            kind,
            TransportKind::Unauthenticated | TransportKind::Denied | TransportKind::NoRepository
        ),
        _ => false,
    }
}

/// The daemon's folder for the variables `vars`, unless they turn the daemon off.
pub fn folder(vars: &Vars) -> Option<PathBuf> {
    if vars
        .get(NODE_VAR)
        .is_some_and(|value| value.eq_ignore_ascii_case("off"))
    {
        return None;
    }
    folder_of(vars)
}

/// The daemon's folder for the variables `vars`: the one `URD_NODE_DIR` names, else
/// `urd/node` in the user's folder of caches; `None` if the variables name neither.
pub fn folder_of(vars: &Vars) -> Option<PathBuf> {
    if let Some(dir) = vars.get(NODE_DIR_VAR) {
        return Some(PathBuf::from(dir));
    }
    let place = match vars.system() {
        System::Windows => Place::Windows,
        System::Unix if cfg!(target_os = "macos") => Place::Mac,
        System::Unix => Place::Unix,
    };
    urd_node::default_folder(place, |name| vars.get(name).map(ToOwned::to_owned))
}

/// The way to the repository at `url` through the daemon of the machine, with `token`, if
/// one runs and the variables of `context` don't turn it off.
pub async fn route<E: Env>(
    context: &Context<E>,
    url: &RepoUrl,
    token: Option<&Token>,
) -> Option<Route> {
    let dir = folder(context.vars())?;
    // A daemon that can't be looked for is no daemon: the command goes to the server.
    let found = urd_node::find(context.env(), &dir).await.ok()??;
    let client = urd_node::client(context.env(), &found, &url.to_string()).ok()?;
    Some(Route::new(match token {
        Some(token) => client.with_token(token),
        None => client,
    }))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::ffi::OsString;
    use std::path::Path;

    use super::*;

    fn vars(pairs: &[(&str, &str)], system: System) -> Vars {
        let map: BTreeMap<String, OsString> = pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), OsString::from(value)))
            .collect();
        Vars::new(map, system)
    }

    #[test]
    fn a_size_is_bytes_or_a_number_and_a_binary_unit() {
        for (text, bytes) in [
            ("0", Some(0)),
            ("1234", Some(1234)),
            ("12 B", Some(12)),
            ("3KiB", Some(3 << 10)),
            ("10 GiB", Some(10 << 30)),
            (" 7 mib ", Some(7 << 20)),
            ("2 TiB", Some(2 << 40)),
            ("16777216 TiB", None),
            ("18446744073709551615", Some(u64::MAX)),
            ("18446744073709551616", None),
            ("", None),
            ("GiB", None),
            ("10 GB", None),
            ("10 G", None),
            ("1.5 GiB", None),
            ("-1", None),
            ("10 GiB more", None),
        ] {
            assert_eq!(parse_size(text), bytes, "{text:?}");
        }
    }

    #[test]
    fn the_folder_is_the_one_named_else_the_system_s_unless_turned_off() {
        let named = vars(
            &[("URD_NODE_DIR", "/n"), ("HOME", "/home/ada")],
            System::Unix,
        );
        assert_eq!(folder(&named), Some(PathBuf::from("/n")));
        let home = vars(&[("HOME", "/home/ada")], System::Unix);
        let expected = if cfg!(target_os = "macos") {
            Path::new("/home/ada/Library/Caches")
                .join("urd")
                .join("node")
        } else {
            Path::new("/home/ada/.cache").join("urd").join("node")
        };
        assert_eq!(folder(&home), Some(expected));
        let windows = vars(
            &[("LOCALAPPDATA", r"C:\Users\ada\AppData\Local")],
            System::Windows,
        );
        assert_eq!(
            folder(&windows),
            Some(
                Path::new(r"C:\Users\ada\AppData\Local")
                    .join("urd")
                    .join("node")
            )
        );
        for off in ["off", "OFF"] {
            let turned = vars(&[("URD_NODE", off), ("URD_NODE_DIR", "/n")], System::Unix);
            assert_eq!(folder(&turned), None);
        }
        assert_eq!(folder(&vars(&[], System::Unix)), None);
    }

    #[test]
    fn a_failure_on_the_way_is_the_daemon_s_a_refusal_is_the_server_s() {
        let route = |error: Error| {
            let client = RemoteClient::new(&urd_env::RealEnv::new(), "http://h/m");
            let route = Route::new(client.unwrap_or_else(|_| unreachable!("a URL")));
            (route.failed(&error), route.up())
        };
        let on_the_way = |kind| {
            Error::Transport(Transport {
                kind,
                detail: String::new(),
            })
        };
        for kind in [
            TransportKind::Unreachable,
            TransportKind::Broken,
            TransportKind::TimedOut,
            TransportKind::Rejected,
            TransportKind::Malformed,
        ] {
            assert_eq!(route(on_the_way(kind)), (true, false), "{kind:?}");
        }
        for kind in [
            TransportKind::Unauthenticated,
            TransportKind::Denied,
            TransportKind::NoRepository,
        ] {
            assert_eq!(route(on_the_way(kind)), (false, true), "{kind:?}");
        }
    }
}
