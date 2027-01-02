//! The scrubber: each node re-reads every object it holds, slowly, whole, and checks its
//! frame and its hash; a copy that fails is marked damaged (see [`crate::entropy`]), so
//! that the node stops serving it and a round pulls a good copy.
//!
//! It walks the repositories, their live namespaces and the ids of each in order, from
//! where it stopped, at the pace of its token bucket, and starts over after a rest once it
//! went through all. It writes nothing but the marks of damaged copies, each durable before
//! the copy leaves the digests: a crash at any point leaves at worst a damaged copy not yet
//! marked, which the next pass finds again. Where it stopped is kept in memory: after a
//! crash it starts from the beginning.

use std::ops::Bound;
use std::sync::PoisonError;
use std::time::Duration;

use urd_env::Env;
use urd_store::{Namespace, ObjectBackend, StoreError};
use urd_types::Hash;

use crate::RepoKey;
use crate::entropy::Keeper;
use crate::node::StoreNode;

/// Where the scrubber goes on: after `after` in `ns` of `repo`, or at its first id; past
/// its last if `finished`.
#[derive(Clone, Debug)]
pub(crate) struct Cursor {
    repo: RepoKey,
    ns: Namespace,
    after: Option<Hash>,
    finished: bool,
}

/// What a call of the scrubber did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Scrubbed {
    /// The objects it read.
    pub read: u64,
    /// The damaged copies it found.
    pub damaged: u64,
    /// Whether it went through the last object: the next call starts over.
    pub pass_ended: bool,
}

/// The most objects the scrubber reads in one call of [`StoreNode::scrub_forever`]'s loop.
const SCRUB_STEP: usize = 256;

impl<E: Env> StoreNode<E> {
    /// Reads up to `most` objects, from where the scrubber stopped, each whole and checked,
    /// at the pace of its bucket, and marks each damaged copy it finds.
    ///
    /// # Errors
    ///
    /// [`StoreError::Failed`] if the node runs no anti-entropy, or a store fails.
    pub async fn scrub(&self, most: usize) -> Result<Scrubbed, StoreError> {
        let keeper = self
            .keeper()
            .cloned()
            .ok_or_else(|| StoreError::failed("the node runs no anti-entropy"))?;
        let mut done = Scrubbed::default();
        let mut cursor = keeper
            .scrub_at
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        while done.read < most as u64 {
            let Some(at) = self.next_place(cursor.take()).await? else {
                done.pass_ended = true;
                keeper.count(|m| m.scrub_passes += 1);
                break;
            };
            cursor = self.scrub_at(&keeper, at, most, &mut done).await?;
        }
        *keeper
            .scrub_at
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = cursor;
        Ok(done)
    }

    /// Where the scrubber reads next from `cursor`: the same namespace, if it is still
    /// live, else the next live namespace, of the same repository or the next; `None` once
    /// past the last. A cursor of `None` starts at the first.
    async fn next_place(&self, cursor: Option<Cursor>) -> Result<Option<Cursor>, StoreError> {
        let repos = self.repositories().await?;
        for repo in repos {
            if cursor.as_ref().is_some_and(|c| repo < c.repo) {
                continue;
            }
            let Some(local) = self.repository(&repo, false).await? else {
                continue;
            };
            for ns in local.namespaces().await? {
                match &cursor {
                    Some(c) if c.repo == repo && ns == c.ns && !c.finished => {
                        return Ok(Some(c.clone()));
                    }
                    Some(c) if c.repo == repo && ns <= c.ns => {}
                    _ => {
                        return Ok(Some(Cursor {
                            repo,
                            ns,
                            after: None,
                            finished: false,
                        }));
                    }
                }
            }
        }
        Ok(None)
    }

    /// Reads, from `at`, up to what is left of `most`: where to go on, past the last id of
    /// the namespace if it read through it.
    async fn scrub_at(
        &self,
        keeper: &Keeper,
        at: Cursor,
        most: usize,
        done: &mut Scrubbed,
    ) -> Result<Option<Cursor>, StoreError> {
        let Some(local) = self.repository(&at.repo, false).await? else {
            return Ok(Some(Cursor {
                finished: true,
                ..at
            }));
        };
        self.load_damaged(keeper, &at.repo, &local).await?;
        let left = most.saturating_sub(usize::try_from(done.read).unwrap_or(usize::MAX));
        let start = at.after.map_or(Bound::Unbounded, Bound::Excluded);
        let listed = local
            .ids_in(&at.ns, start, Bound::Unbounded, left.max(1))
            .await?;
        let mut after = at.after;
        for id in &listed.ids {
            after = Some(*id);
            if keeper.sets.is_damaged(&at.repo, &at.ns, *id) == Some(true) {
                continue;
            }
            keeper.scrubs.take(1, 0).await;
            done.read += 1;
            keeper.count(|m| m.objects_scrubbed += 1);
            match local.get_in(&at.ns, *id).await {
                Ok(Some(stored)) => keeper.scrubs.spend(stored.bytes.len() as u64),
                Ok(None) => {}
                Err(error) if urd_local::is_damage(&error) => {
                    done.damaged += 1;
                    if planted!(self.bug(), ScrubKeepsDamaged) {
                        keeper.count(|m| m.damaged_found += 1);
                        continue;
                    }
                    self.mark_damaged(keeper, &at.repo, &local, &at.ns, *id)
                        .await?;
                }
                Err(error) => return Err(error),
            }
        }
        Ok(Some(Cursor {
            after,
            finished: listed.next.is_none(),
            ..at
        }))
    }

    /// Runs the scrubber until the future is dropped, resting between passes.
    pub(crate) async fn scrub_forever(&self, keeper: &Keeper) {
        if !keeper.config.scrub {
            return;
        }
        loop {
            match self.scrub(SCRUB_STEP).await {
                Ok(done) if done.pass_ended => tokio::time::sleep(keeper.config.scrub_rest).await,
                Ok(_) => {}
                Err(_) => tokio::time::sleep(Duration::from_secs(1)).await,
            }
        }
    }
}
