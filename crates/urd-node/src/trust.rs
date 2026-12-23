//! The tokens the server accepted lately, by repository: what the daemon holds is served to
//! them without asking the server.
//!
//! A token is trusted for a repository for a while ([`NodeOptions::with_trust`]) after the
//! server last accepted it for that repository: after any call the daemon made upstream with
//! it that succeeded. Once the while has passed, the daemon asks the server again before it
//! serves anything, and a refusal there is the caller's answer. A token the server refuses
//! is forgotten at once. So a token revoked on the server is refused by the daemon at most
//! that while later, and a token of another repository never gets what the daemon holds.
//!
//! The tokens are kept by a hash of their text, never as they are.
//!
//! [`NodeOptions::with_trust`]: crate::NodeOptions::with_trust

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use tokio::time::Instant;
use urd_auth::Token;

/// The most pairs of a repository and a token kept: past it, the oldest go first.
const MAX_TRUSTED: usize = 4096;

/// Which token, by the hash of its text; none for a call without one.
pub(crate) type TokenKey = Option<[u8; 32]>;

/// The key of `token`.
pub(crate) fn key(token: Option<&Token>) -> TokenKey {
    token.map(|token| *blake3::hash(token.as_str().as_bytes()).as_bytes())
}

/// The tokens the server accepted lately, by repository.
#[derive(Debug)]
pub(crate) struct Trust {
    window: Duration,
    accepted: Mutex<BTreeMap<(String, TokenKey), Instant>>,
}

impl Trust {
    /// Trust that lasts `window` after each acceptance.
    pub(crate) fn new(window: Duration) -> Self {
        Self {
            window,
            accepted: Mutex::default(),
        }
    }

    /// Whether the server accepted `token` for `repo` within the window.
    pub(crate) fn trusted(&self, repo: &str, token: TokenKey) -> bool {
        let accepted = self.accepted.lock().unwrap_or_else(PoisonError::into_inner);
        accepted
            .get(&(repo.to_owned(), token))
            .is_some_and(|at| at.elapsed() < self.window)
    }

    /// Notes that the server accepted `token` for `repo` now.
    pub(crate) fn accept(&self, repo: &str, token: TokenKey) {
        let mut accepted = self.accepted.lock().unwrap_or_else(PoisonError::into_inner);
        if accepted.len() >= MAX_TRUSTED {
            let window = self.window;
            accepted.retain(|_, at| at.elapsed() < window);
            while accepted.len() >= MAX_TRUSTED {
                let oldest = accepted
                    .iter()
                    .min_by_key(|(_, at)| **at)
                    .map(|(key, _)| key.clone());
                match oldest {
                    Some(oldest) => accepted.remove(&oldest),
                    None => break,
                };
            }
        }
        accepted.insert((repo.to_owned(), token), Instant::now());
    }

    /// Forgets `token` for `repo`: the server refused it.
    pub(crate) fn refuse(&self, repo: &str, token: TokenKey) {
        let mut accepted = self.accepted.lock().unwrap_or_else(PoisonError::into_inner);
        accepted.remove(&(repo.to_owned(), token));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_token_is_trusted_for_its_repository_for_the_window_alone() {
        let window = Duration::from_millis(200);
        let trust = Trust::new(window);
        let token: Token = "Ei8KBGFkYQ".parse().unwrap_or_else(|_| unreachable());
        let (one, other) = (key(Some(&token)), key(None));
        assert_ne!(one, other);
        assert!(!trust.trusted("mono", one));
        trust.accept("mono", one);
        assert!(trust.trusted("mono", one));
        assert!(!trust.trusted("web", one));
        assert!(!trust.trusted("mono", other));
        tokio::time::sleep(window + Duration::from_millis(50)).await;
        assert!(!trust.trusted("mono", one));
        trust.accept("mono", one);
        assert!(trust.trusted("mono", one));
        trust.refuse("mono", one);
        assert!(!trust.trusted("mono", one));
    }

    #[tokio::test]
    async fn the_oldest_go_first_past_the_bound() {
        let trust = Trust::new(Duration::from_secs(300));
        trust.accept("first", None);
        tokio::time::sleep(Duration::from_millis(2)).await;
        for n in 0..MAX_TRUSTED {
            trust.accept(&format!("r{n}"), None);
        }
        assert!(!trust.trusted("first", None));
        assert!(trust.trusted("r0", None));
        assert!(trust.trusted(&format!("r{}", MAX_TRUSTED - 1), None));
    }

    /// A token that does not parse in a test of keys: none of them do anything with it.
    fn unreachable() -> Token {
        panic!("the text of the token does not parse")
    }
}
