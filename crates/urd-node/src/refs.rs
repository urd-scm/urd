//! The refs of the repositories the daemon serves, kept as the server pushes them: one watch
//! of refs open upstream for each repository, started by the first ref read the server
//! answers, with the token of the latest.
//!
//! A watch is current once the server gave every head: from then until it is cut, the refs
//! it keeps answer the ref reads of the repository. Cut — the stream broken, silent past
//! [`WATCH_SILENCE`](urd_rpc::WATCH_SILENCE), or ended by the server — it is current no
//! more, and is opened again after a pause that grows from [`FIRST_PAUSE`] to
//! [`LAST_PAUSE`]: the heads it gets then replace what was kept, so nothing a cut missed
//! stays. A watch the server refuses — the token refused, the repository gone, no watch
//! served there — stops, until a ref read the server answers starts it again.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use urd_auth::Token;
use urd_engine::{Error, Ref, RefName, RefsPage, Transport, TransportKind};
use urd_env::Env;

use crate::origin::Origin;

/// The pause before a cut watch is opened again, at first.
pub(crate) const FIRST_PAUSE: Duration = Duration::from_millis(50);

/// The longest pause before a cut watch is opened again.
pub(crate) const LAST_PAUSE: Duration = Duration::from_secs(2);

/// What the refs of a repository say when its watch is not current: nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NotCurrent;

/// The refs of the repositories of a server, as their watches keep them.
#[derive(Debug, Default)]
pub(crate) struct Refs {
    repos: Mutex<BTreeMap<String, Watched>>,
}

/// The watch of the refs of one repository.
#[derive(Debug, Default)]
struct Watched {
    /// Whether a task watches.
    running: bool,
    /// Whether the watch is current: the refs are as the server has them.
    current: bool,
    /// The refs, by name.
    refs: BTreeMap<RefName, Ref>,
    /// The token the watch is opened with: that of the latest ref read the server answered.
    token: Option<Token>,
}

impl Refs {
    /// The refs of `repo`, if its watch is current.
    pub(crate) fn current(&self, repo: &str) -> Option<Vec<(RefName, Ref)>> {
        let repos = self.repos.lock().unwrap_or_else(PoisonError::into_inner);
        let watched = repos.get(repo).filter(|watched| watched.current)?;
        Some(
            watched
                .refs
                .iter()
                .map(|(name, now)| (name.clone(), now.clone()))
                .collect(),
        )
    }

    /// The ref `name` of `repo`, or `None` if it has none, if its watch is current.
    pub(crate) fn reference(&self, repo: &str, name: &RefName) -> Result<Option<Ref>, NotCurrent> {
        let repos = self.repos.lock().unwrap_or_else(PoisonError::into_inner);
        let watched = repos
            .get(repo)
            .filter(|watched| watched.current)
            .ok_or(NotCurrent)?;
        Ok(watched.refs.get(name).cloned())
    }

    /// The page of at most `limit` refs of `repo` after `after`, if its watch is current.
    pub(crate) fn page(
        &self,
        repo: &str,
        after: Option<&RefName>,
        limit: usize,
    ) -> Option<RefsPage> {
        let repos = self.repos.lock().unwrap_or_else(PoisonError::into_inner);
        let watched = repos.get(repo).filter(|watched| watched.current)?;
        let start = match after {
            None => std::ops::Bound::Unbounded,
            Some(after) => std::ops::Bound::Excluded(after),
        };
        let mut refs: Vec<(RefName, Ref)> = watched
            .refs
            .range::<RefName, _>((start, std::ops::Bound::Unbounded))
            .take(limit.saturating_add(1))
            .map(|(name, now)| (name.clone(), now.clone()))
            .collect();
        let more = refs.len() > limit;
        refs.truncate(limit);
        Some(RefsPage { refs, more })
    }

    /// Takes `token` for the watch of `repo`: whether a task is to be started for it.
    fn take(&self, repo: &str, token: Option<&Token>) -> bool {
        let mut repos = self.repos.lock().unwrap_or_else(PoisonError::into_inner);
        let watched = repos.entry(repo.to_owned()).or_default();
        watched.token = token.cloned();
        let start = !watched.running;
        watched.running = true;
        start
    }

    /// The token to open the watch of `repo` with.
    fn token(&self, repo: &str) -> Option<Token> {
        let repos = self.repos.lock().unwrap_or_else(PoisonError::into_inner);
        repos.get(repo).and_then(|watched| watched.token.clone())
    }

    /// The watch of `repo` got every head: `heads` are its refs now.
    fn heads(&self, repo: &str, heads: BTreeMap<RefName, Ref>) {
        let mut repos = self.repos.lock().unwrap_or_else(PoisonError::into_inner);
        let watched = repos.entry(repo.to_owned()).or_default();
        watched.refs = heads;
        watched.current = true;
    }

    /// The watch of `repo` gave `moves`: each ref is now as it says, unless it holds a
    /// later version already.
    fn moved(&self, repo: &str, moves: Vec<(RefName, Option<Ref>)>) {
        let mut repos = self.repos.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(watched) = repos.get_mut(repo) else {
            return;
        };
        for (name, now) in moves {
            match now {
                Some(now) => {
                    let later = watched
                        .refs
                        .get(&name)
                        .is_some_and(|held| held.version >= now.version);
                    if !later {
                        watched.refs.insert(name, now);
                    }
                }
                None => {
                    watched.refs.remove(&name);
                }
            }
        }
    }

    /// The watch of `repo` was cut: it is current no more.
    fn cut(&self, repo: &str) {
        let mut repos = self.repos.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(watched) = repos.get_mut(repo) {
            watched.current = false;
        }
    }

    /// The watch of `repo` stopped: its task ends, and what it kept is forgotten.
    fn stopped(&self, repo: &str) {
        let mut repos = self.repos.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(watched) = repos.get_mut(repo) {
            watched.current = false;
            watched.running = false;
            watched.refs.clear();
        }
    }

    /// Whether the watch of `repo` is current.
    fn is_current(&self, repo: &str) -> bool {
        let repos = self.repos.lock().unwrap_or_else(PoisonError::into_inner);
        repos.get(repo).is_some_and(|watched| watched.current)
    }
}

/// Watches the refs of `repo` of the server of `origin` with `token`, if no task does yet;
/// takes `token` for the next opening otherwise.
pub(crate) fn watch<E: Env>(origin: &Arc<Origin<E>>, repo: &str, token: Option<&Token>) {
    if origin.stopping.is_closed() {
        return;
    }
    if origin.refs.take(repo, token) {
        tokio::spawn(watching(Arc::clone(origin), repo.to_owned()));
    }
}

/// Whether `error` is the server's refusal of a watch, which opening it again would not
/// change: of the token, of the repository, or of the watch itself.
fn refused(error: &Error) -> bool {
    matches!(
        error,
        Error::Transport(Transport {
            kind: TransportKind::Unauthenticated
                | TransportKind::Denied
                | TransportKind::NoRepository
                | TransportKind::Rejected,
            ..
        })
    )
}

/// The task that watches the refs of `repo` of the server of `origin`, until the daemon
/// stops or the server refuses it.
async fn watching<E: Env>(origin: Arc<Origin<E>>, repo: String) {
    let mut pause = FIRST_PAUSE;
    loop {
        let token = origin.refs.token(&repo);
        let Ok(client) = origin.client(&repo, token.as_ref()) else {
            origin.refs.stopped(&repo);
            return;
        };
        let opened = tokio::select! {
            biased;
            _ = origin.stopping.acquire() => {
                origin.refs.stopped(&repo);
                return;
            }
            opened = client.watch_refs(&[]) => opened,
        };
        match opened {
            Ok(mut watch) => {
                let mut heads = BTreeMap::new();
                let ended = loop {
                    let next = tokio::select! {
                        biased;
                        _ = origin.stopping.acquire() => {
                            origin.refs.stopped(&repo);
                            return;
                        }
                        next = watch.next() => next,
                    };
                    match next {
                        Ok(Some(part)) if origin.refs.is_current(&repo) => {
                            origin.refs.moved(&repo, part.refs);
                        }
                        Ok(Some(part)) => {
                            heads.extend(
                                part.refs
                                    .into_iter()
                                    .filter_map(|(name, now)| Some((name, now?))),
                            );
                            if part.current {
                                origin.refs.heads(&repo, std::mem::take(&mut heads));
                                pause = FIRST_PAUSE;
                            }
                        }
                        Ok(None) => break None,
                        Err(error) => break Some(error),
                    }
                };
                origin.refs.cut(&repo);
                match ended {
                    Some(error) if refused(&error) => {
                        tracing::debug!(origin = %origin.name, %repo, %error, "a watch was refused");
                        origin.refs.stopped(&repo);
                        return;
                    }
                    Some(error) => {
                        tracing::debug!(origin = %origin.name, %repo, %error, "a watch was cut");
                    }
                    None => tracing::debug!(origin = %origin.name, %repo, "a watch ended"),
                }
            }
            Err(error) if refused(&error) => {
                tracing::debug!(origin = %origin.name, %repo, %error, "a watch was refused");
                origin.refs.stopped(&repo);
                return;
            }
            Err(error) => {
                tracing::debug!(origin = %origin.name, %repo, %error, "a watch did not open");
            }
        }
        tokio::select! {
            biased;
            _ = origin.stopping.acquire() => {
                origin.refs.stopped(&repo);
                return;
            }
            () = tokio::time::sleep(pause) => {}
        }
        pause = (pause * 2).min(LAST_PAUSE);
    }
}

#[cfg(test)]
mod tests {
    use urd_engine::{Moves, RefRules};
    use urd_types::id::ChangesetId;
    use urd_types::object::ObjectType;

    use super::*;

    fn name(text: &str) -> RefName {
        RefName::new(text).unwrap_or_else(|_| panic!("{text} is a name"))
    }

    fn at(n: u8, version: u64) -> Ref {
        Ref {
            head: ChangesetId::from_hash(ObjectType::Changeset.hash(&[n])),
            rules: RefRules {
                moves: Moves::Forward,
                ..RefRules::default()
            },
            version,
        }
    }

    #[test]
    fn refs_answer_only_while_current_and_keep_the_latest_version() {
        let refs = Refs::default();
        assert!(refs.take("mono", None));
        assert!(!refs.take("mono", None), "one task a repository");
        assert_eq!(refs.reference("mono", &name("main")), Err(NotCurrent));
        refs.heads(
            "mono",
            BTreeMap::from([(name("a"), at(1, 5)), (name("main"), at(2, 7))]),
        );
        assert_eq!(refs.reference("mono", &name("main")), Ok(Some(at(2, 7))));
        assert_eq!(refs.reference("mono", &name("none")), Ok(None));
        refs.moved(
            "mono",
            vec![
                (name("main"), Some(at(3, 6))),
                (name("a"), Some(at(4, 9))),
                (name("b"), Some(at(5, 10))),
            ],
        );
        assert_eq!(refs.reference("mono", &name("main")), Ok(Some(at(2, 7))));
        assert_eq!(refs.reference("mono", &name("a")), Ok(Some(at(4, 9))));
        let page = refs.page("mono", None, 2).unwrap_or_default();
        assert_eq!(page.refs, [(name("a"), at(4, 9)), (name("b"), at(5, 10))]);
        assert!(page.more);
        let page = refs.page("mono", Some(&name("b")), 2).unwrap_or_default();
        assert_eq!(page.refs, [(name("main"), at(2, 7))]);
        assert!(!page.more);
        refs.cut("mono");
        assert_eq!(refs.reference("mono", &name("main")), Err(NotCurrent));
        assert_eq!(refs.current("mono"), None);
        refs.stopped("mono");
        assert!(refs.take("mono", None), "stopped, a task starts again");
    }
}
