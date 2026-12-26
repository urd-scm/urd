//! The tokens the server accepted lately, by repository and namespace: what the daemon
//! holds is served to them without asking the server.
//!
//! A token is trusted for a namespace of a repository (the public one, or a region's) for a
//! while ([`NodeOptions::with_trust`]) after the server last accepted it there: after any
//! read the daemon made upstream with it, in that namespace, that succeeded. A write the
//! server took trusts it for nothing: that the server took what a token put says nothing of
//! what it may read. A call outside the service of objects and the calls on contents is in
//! the public namespace. Once the while has passed, the daemon asks the server again before
//! it serves anything, and a refusal there is the caller's answer. A token the server
//! refuses, or whose user it says reads no longer a region, is forgotten at once, in every
//! namespace of the repository. So a token revoked on the server is refused by the
//! daemon at most that while later, and a token of another repository, or one accepted in
//! the public namespace alone, never gets what the daemon holds of a region.
//!
//! The tokens are kept by a hash of their text, never as they are.
//!
//! [`NodeOptions::with_trust`]: crate::NodeOptions::with_trust

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use tokio::time::Instant;
use urd_auth::Token;
use urd_store::Namespace;

/// The most tokens kept with the namespace of a repository: past it, the oldest go first.
const MAX_TRUSTED: usize = 4096;

/// Which token, by the hash of its text; none for a call without one.
pub(crate) type TokenKey = Option<[u8; 32]>;

/// The key of `token`.
pub(crate) fn key(token: Option<&Token>) -> TokenKey {
    token.map(|token| *blake3::hash(token.as_str().as_bytes()).as_bytes())
}

/// The tokens the server accepted lately, by repository and namespace.
#[derive(Debug)]
pub(crate) struct Trust {
    window: Duration,
    accepted: Mutex<BTreeMap<(String, Namespace, TokenKey), Instant>>,
}

impl Trust {
    /// Trust that lasts `window` after each acceptance.
    pub(crate) fn new(window: Duration) -> Self {
        Self {
            window,
            accepted: Mutex::default(),
        }
    }

    /// Whether the server accepted `token` in the namespace `ns` of `repo` within the
    /// window.
    pub(crate) fn trusted(&self, repo: &str, ns: &Namespace, token: TokenKey) -> bool {
        let accepted = self.accepted.lock().unwrap_or_else(PoisonError::into_inner);
        accepted
            .get(&(repo.to_owned(), ns.clone(), token))
            .is_some_and(|at| at.elapsed() < self.window)
    }

    /// Notes that the server accepted `token` in the namespace `ns` of `repo` now.
    pub(crate) fn accept(&self, repo: &str, ns: &Namespace, token: TokenKey) {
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
        accepted.insert((repo.to_owned(), ns.clone(), token), Instant::now());
    }

    /// Forgets `token` for `repo`, in every namespace: the server refused it.
    pub(crate) fn refuse(&self, repo: &str, token: TokenKey) {
        let mut accepted = self.accepted.lock().unwrap_or_else(PoisonError::into_inner);
        accepted.retain(|(known, _, held), _| known != repo || *held != token);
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
        let public = Namespace::PUBLIC;
        assert_ne!(one, other);
        assert!(!trust.trusted("mono", public, one));
        trust.accept("mono", public, one);
        assert!(trust.trusted("mono", public, one));
        assert!(!trust.trusted("web", public, one));
        assert!(!trust.trusted("mono", public, other));
        tokio::time::sleep(window + Duration::from_millis(50)).await;
        assert!(!trust.trusted("mono", public, one));
        trust.accept("mono", public, one);
        assert!(trust.trusted("mono", public, one));
        trust.refuse("mono", one);
        assert!(!trust.trusted("mono", public, one));
    }

    #[test]
    fn a_token_is_trusted_in_a_region_only_once_accepted_there() {
        let trust = Trust::new(Duration::from_secs(300));
        let hr = Namespace::Region(urd_store::RegionId::new("hr").unwrap_or_else(|_| {
            panic!("a region's id");
        }));
        trust.accept("mono", Namespace::PUBLIC, None);
        assert!(!trust.trusted("mono", &hr, None));
        trust.accept("mono", &hr, None);
        assert!(trust.trusted("mono", &hr, None));
        assert!(!trust.trusted("web", &hr, None));
        // A refusal forgets the token in every namespace.
        trust.refuse("mono", None);
        assert!(!trust.trusted("mono", &hr, None));
        assert!(!trust.trusted("mono", Namespace::PUBLIC, None));
    }

    #[test]
    fn a_refusal_forgets_the_token_for_its_repository_alone() {
        let trust = Trust::new(Duration::from_secs(300));
        let token: Token = "Ei8KBGFkYQ".parse().unwrap_or_else(|_| unreachable());
        let (one, other) = (key(Some(&token)), key(None));
        let public = Namespace::PUBLIC;
        for (repo, token) in [("mono", one), ("mono", other), ("web", one), ("web", other)] {
            trust.accept(repo, public, token);
        }
        trust.refuse("mono", one);
        assert!(!trust.trusted("mono", public, one));
        // The same token for another repository, and another token for the same one, stay.
        assert!(trust.trusted("web", public, one));
        assert!(trust.trusted("mono", public, other));
        assert!(trust.trusted("web", public, other));
    }

    #[tokio::test]
    async fn the_oldest_go_first_past_the_bound() {
        let trust = Trust::new(Duration::from_secs(300));
        let public = Namespace::PUBLIC;
        trust.accept("first", public, None);
        tokio::time::sleep(Duration::from_millis(2)).await;
        for n in 0..MAX_TRUSTED {
            trust.accept(&format!("r{n}"), public, None);
        }
        assert!(!trust.trusted("first", public, None));
        assert!(trust.trusted("r0", public, None));
        assert!(trust.trusted(&format!("r{}", MAX_TRUSTED - 1), public, None));
    }

    /// A token that does not parse in a test of keys: none of them do anything with it.
    fn unreachable() -> Token {
        panic!("the text of the token does not parse")
    }
}
