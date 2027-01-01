//! The integration tests of urd-ca, in one program: each file beside this one is a module
//! of it, declared below. A new test file goes here too, with its `mod` line: one program
//! links in a fraction of the time that one program per file took.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::new_without_default,
    dead_code,
    reason = "tests, and helpers each test file uses a part of"
)]

mod authority;
mod join;
mod links;
mod names;
mod revoked;
mod secrets;
mod store;
mod tokens;

use std::fmt::Write as _;
use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use urd_ca::{Authority, Identity, NodeId, Roles, SecretKey, Validity};
use urd_env::{Boot, Env, Fs as _, RealEnv};

/// Runs `future` to its end on a runtime of its own, with the real network and disk.
pub(crate) fn run<T>(future: impl Future<Output = T>) -> T {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
        .block_on(future)
}

/// A new, empty directory under the system's temporary directory, removed when dropped.
pub(crate) struct Scratch {
    pub(crate) dir: PathBuf,
}

impl Scratch {
    pub(crate) fn new() -> Self {
        let env = RealEnv::new();
        let mut name = String::from("urd-ca-");
        for byte in &env.random_u64().unwrap().to_le_bytes()[..6] {
            write!(name, "{byte:02x}").unwrap();
        }
        let dir = std::env::temp_dir().join(name);
        env.fs().create_dir_all(&dir).unwrap();
        Self { dir }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        #[allow(
            clippy::disallowed_methods,
            reason = "a test's scratch directory, removed whole"
        )]
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The real environment, its clock moved by hand: so that a test sees tokens and
/// certificates expire without waiting.
#[derive(Clone)]
pub(crate) struct Clocked {
    real: RealEnv,
    ahead: Arc<Mutex<Duration>>,
}

impl Clocked {
    pub(crate) fn new() -> Self {
        Self {
            real: RealEnv::new(),
            ahead: Arc::default(),
        }
    }

    /// Moves the clock `by` forward.
    pub(crate) fn advance(&self, by: Duration) {
        *self.ahead.lock().unwrap_or_else(PoisonError::into_inner) += by;
    }
}

impl Env for Clocked {
    type Fs = <RealEnv as Env>::Fs;
    type Net = <RealEnv as Env>::Net;

    fn now(&self) -> SystemTime {
        self.real.now() + *self.ahead.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn fill_random(&self, buf: &mut [u8]) -> io::Result<()> {
        self.real.fill_random(buf)
    }

    fn fs(&self) -> &Self::Fs {
        self.real.fs()
    }

    fn net(&self) -> &Self::Net {
        self.real.net()
    }

    fn boot(&self) -> io::Result<Boot> {
        self.real.boot()
    }

    fn blocking<T, F>(&self, work: F) -> impl Future<Output = T> + Send
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        self.real.blocking(work)
    }
}

/// A node's number.
pub(crate) fn node(n: u64) -> NodeId {
    NodeId::new(n).unwrap()
}

/// The identity of the node `n` of `roles`, made by `authority` with `validity`.
pub(crate) fn identity_with<E: Env>(
    env: &E,
    authority: &Authority,
    n: u64,
    roles: Roles,
    validity: Validity,
) -> Identity {
    let key = SecretKey::generate(env).unwrap();
    let issued = authority
        .issue(env, node(n), roles, &key.public(), validity)
        .unwrap();
    Identity::new(issued.cert, key, issued.validity).unwrap()
}

/// The identity of the node `n` of `roles`, made by `authority` for 7 days from now.
pub(crate) fn identity<E: Env>(env: &E, authority: &Authority, n: u64, roles: Roles) -> Identity {
    let validity = Validity::from_now(env.now(), urd_ca::NODE_LIFETIME);
    identity_with(env, authority, n, roles, validity)
}
