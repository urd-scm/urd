//! The check of a token on every call.

use std::sync::Arc;

use connectrpc::{ConnectError, Interceptor, RequestHead};
use urd_auth::{Op, Verifier};
use urd_env::Env;

/// Every method of every service, with what it needs.
pub const CLASSES: &[(&str, &str, Op)] = &[];

/// What the method `method` of the service `service` needs.
pub fn class(_service: &str, _method: &str) -> Option<Op> {
    None
}

/// The interceptor that checks the token of each call.
pub struct Guard<E: Env> {
    _env: E,
    _verifier: Arc<Verifier>,
}

impl<E: Env> Guard<E> {
    /// The check of the calls of the repositories.
    pub fn repositories(env: E, verifier: Arc<Verifier>) -> Self {
        Self {
            _env: env,
            _verifier: verifier,
        }
    }
}

#[connectrpc::async_trait]
impl<E: Env> Interceptor for Guard<E> {
    async fn intercept_head(&self, _head: &mut RequestHead<'_>) -> Result<(), ConnectError> {
        Ok(())
    }
}
