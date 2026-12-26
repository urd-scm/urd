//! The token a working copy fetches with: its user's own for the server, as the daemon was
//! started with it ([`NodeOptions::with_token`](crate::NodeOptions::with_token)), else as
//! the user's file of tokens keeps it now ([`NodeOptions::with_tokens_file`](
//! crate::NodeOptions::with_tokens_file)), read again [`TOKENS_READ_EVERY`] at most: so a
//! token `urd login` keeps is taken by the fetches that follow, and `urd logout` ends the
//! daemon's access too.
//!
//! A daemon of an older version kept the token of each working copy in its record. That
//! token serves only while the user's give none for its server, and is forgotten once they
//! give one; the record, written again, keeps it no more.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::time::Instant;
use urd_auth::{Token, kept};
use urd_env::Env;

/// How long the daemon keeps what it read of its user's file of tokens, at most.
pub const TOKENS_READ_EVERY: Duration = Duration::from_secs(1);

/// What the daemon read of the file of tokens: the tokens by origin, or why they can't be
/// read.
type Read = Result<Arc<BTreeMap<String, String>>, String>;

/// The tokens of the daemon's user.
pub(crate) struct UserTokens<E: Env> {
    env: E,
    /// The user's file of tokens, if the daemon reads one.
    file: Option<PathBuf>,
    /// The token the daemon was started with, for every server.
    token: Option<Token>,
    /// What it read of the file last, and when.
    read: Mutex<Option<(Instant, Read)>>,
    /// Held by a read of the file: one at a time.
    reading: tokio::sync::Mutex<()>,
}

/// The token to send: the daemon's own, else the user's, else the one an older daemon kept in
/// the working copy's record, `legacy`, which is forgotten once one of the others is given.
fn choose(own: Option<&Token>, kept: Option<Token>, legacy: &Legacy) -> Option<Token> {
    match own.cloned().or(kept) {
        Some(token) => {
            legacy.forget();
            Some(token)
        }
        None => legacy.get(),
    }
}

/// The token an older daemon kept in a working copy's record, until it is forgotten.
#[derive(Debug, Default)]
pub(crate) struct Legacy(Mutex<Option<Token>>);

impl Legacy {
    /// The token `text`, if it reads as one.
    pub(crate) fn new(text: Option<&str>) -> Self {
        Self(Mutex::new(text.and_then(|text| text.parse().ok())))
    }

    fn get(&self) -> Option<Token> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn forget(&self) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).take();
    }
}

impl<E: Env> UserTokens<E> {
    /// The tokens kept in `file`, if given, the daemon started with `token`, if given.
    pub(crate) fn new(env: E, file: Option<PathBuf>, token: Option<Token>) -> Self {
        Self {
            env,
            file,
            token,
            read: Mutex::new(None),
            reading: tokio::sync::Mutex::new(()),
        }
    }

    /// The token to send to the server of `origin`, for a working copy whose record kept
    /// `legacy`: the daemon's own, else the user's for the server, else `legacy`'s, which
    /// is forgotten as soon as one of the others gives one.
    ///
    /// # Errors
    ///
    /// Why the user's file of tokens can't be read, or its token for the server is none.
    pub(crate) async fn token(
        &self,
        origin: &str,
        legacy: &Legacy,
    ) -> Result<Option<Token>, String> {
        let users = if self.token.is_none() {
            let tokens = self.tokens().await?;
            kept::token(&tokens, origin).map_err(|error| self.failed(&error))?
        } else {
            None
        };
        Ok(choose(self.token.as_ref(), users, legacy))
    }

    /// What the user's file keeps, read again if what was read is older than
    /// [`TOKENS_READ_EVERY`].
    async fn tokens(&self) -> Read {
        let Some(file) = &self.file else {
            return Ok(Arc::default());
        };
        if let Some(read) = self.fresh() {
            return read;
        }
        let _reading = self.reading.lock().await;
        // Read meanwhile by the call that held the lock.
        if let Some(read) = self.fresh() {
            return read;
        }
        let (fs, at) = (self.env.fs().clone(), file.clone());
        let read = self
            .env
            .blocking(move || kept::read(&fs, &at))
            .await
            .map(Arc::new)
            .map_err(|error| self.failed(&error));
        if let Err(error) = &read {
            tracing::warn!(%error, "the user's tokens could not be read");
        }
        *self.read.lock().unwrap_or_else(PoisonError::into_inner) =
            Some((Instant::now(), read.clone()));
        read
    }

    /// What was read of the file, if it was read less than [`TOKENS_READ_EVERY`] ago.
    fn fresh(&self) -> Option<Read> {
        let read = self.read.lock().unwrap_or_else(PoisonError::into_inner);
        read.as_ref()
            .filter(|(at, _)| at.elapsed() < TOKENS_READ_EVERY)
            .map(|(_, read)| read.clone())
    }

    /// The failure of the user's file of tokens, for `error`.
    fn failed(&self, error: &kept::KeptError) -> String {
        match &self.file {
            Some(file) => format!("the file of tokens {}: {error}", file.display()),
            None => error.to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token(text: &str) -> Token {
        text.parse().unwrap()
    }

    #[test]
    fn the_daemon_s_own_token_comes_first_then_the_user_s_then_the_record_s() {
        let legacy = Legacy::new(Some("record"));
        assert_eq!(choose(None, None, &legacy), Some(token("record")));
        assert_eq!(choose(None, None, &legacy), Some(token("record")));
        let own = token("own");
        assert_eq!(
            choose(Some(&own), Some(token("user")), &Legacy::new(None)),
            Some(own)
        );
        assert_eq!(choose(None, None, &Legacy::new(None)), None);
    }

    #[test]
    fn the_record_s_token_is_forgotten_once_the_user_s_is_given() {
        let legacy = Legacy::new(Some("record"));
        assert_eq!(
            choose(None, Some(token("user")), &legacy),
            Some(token("user"))
        );
        // The user logged out: the record's token serves no more.
        assert_eq!(choose(None, None, &legacy), None);
        let legacy = Legacy::new(Some("record"));
        let own = token("own");
        assert_eq!(choose(Some(&own), None, &legacy), Some(own));
        assert_eq!(choose(None, None, &legacy), None);
        // A record's token that does not read as one is none.
        assert_eq!(choose(None, None, &Legacy::new(Some("not one"))), None);
    }
}
