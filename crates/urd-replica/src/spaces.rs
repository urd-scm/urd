//! Whole namespaces through [`ReplicatedObjects`]: regions and bubbles live on every store
//! node, so their drops, removals and trash go to every node.
//!
//! On a cluster, each change of a namespace is first recorded where every store node reads
//! it ([`SpaceLog`], the cluster's directory), then sent to every node: a node that missed
//! the call, being down, applies the change from the record when it comes back, and a
//! bubble made while it was away is made there too, for the rounds to fill.
//!
//! # Why a crash at any point is safe
//!
//! A change is recorded before any node applies it, and applying one twice changes
//! nothing: a writer that crashes after the record leaves it to the nodes, which apply it
//! from the record; one that crashes before leaves the namespace as it was everywhere. A
//! bubble is removed only once it is in the trash on every node, so a removal stopped part
//! way is finished by the next, or by the nodes from the record.

use std::collections::BTreeSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use urd_store::{BubbleId, RegionId, StoreError};

use crate::RepoKey;

use crate::map::{ClusterMap, NodeId};
use crate::message::{Request, Response};
use crate::replicated::ReplicatedObjects;
use crate::transport::Transport;

/// A namespace of a repository, as a [`SpaceLog`] records it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Space {
    /// A bubble: its public part and its regions.
    Bubble(BubbleId),
    /// A region, in the public namespace and in every bubble.
    Region(RegionId),
}

/// The state a [`SpaceLog`] records of a namespace.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SpaceState {
    /// Made: it takes objects.
    Live,
    /// In the trash: it may come back.
    Trashed,
    /// Removed, for good.
    Removed,
}

/// Where the changes of namespaces are recorded before they are sent to the store nodes:
/// each call records that `Space` of the repository is now in that state, durably, or
/// fails.
pub type SpaceLog = Arc<
    dyn Fn(
            RepoKey,
            Space,
            SpaceState,
        ) -> Pin<Box<dyn Future<Output = Result<(), StoreError>> + Send>>
        + Send
        + Sync,
>;

impl<T: Transport, M: ClusterMap> ReplicatedObjects<T, M> {
    /// Records that `space` is now `state`, if the store records changes of namespaces.
    async fn record(&self, space: Space, state: SpaceState) -> Result<(), StoreError> {
        match &self.inner.log {
            Some(log) => log(self.inner.repo, space, state).await,
            None => Ok(()),
        }
    }

    /// Sends the request `request` makes to every store node at once: each node with its
    /// answer, or the failure of its call.
    async fn everywhere(
        &self,
        request: impl Fn() -> Request,
    ) -> Vec<(NodeId, Result<Response, StoreError>)> {
        let placement = self.placement();
        let timeout = self.inner.config.timeout;
        let calls = placement.nodes().map(|node| {
            let call = self.inner.transport.call(node, request());
            async move {
                let answer = match tokio::time::timeout(timeout, call).await {
                    Ok(Ok(Response::Failed(error))) => Err(error),
                    Ok(Ok(response)) => Ok(response),
                    Ok(Err(unreachable)) => Err(StoreError::failed(unreachable)),
                    Err(_) => Err(StoreError::failed(format!(
                        "store node {node} did not answer in time"
                    ))),
                };
                (node, answer)
            }
        });
        futures_util::future::join_all(calls).await
    }

    /// Sends the request `request` makes to every store node, and fails unless each
    /// answered [`Response::Done`]: with the first refusal if one refused, else the first
    /// failure.
    async fn done_everywhere(&self, request: impl Fn() -> Request) -> Result<(), StoreError> {
        let answers = self.everywhere(request).await;
        first_error(answers.into_iter().map(|(_, answer)| match answer {
            Ok(Response::Done) => Ok(()),
            Ok(other) => Err(unexpected(&other)),
            Err(error) => Err(error),
        }))
    }

    /// The regions that hold something on any store node, each once, in order.
    pub(crate) async fn all_regions(&self) -> Result<Vec<RegionId>, StoreError> {
        let repo = self.inner.repo;
        let answers = self.everywhere(|| Request::RegionsHeld { repo }).await;
        let mut held = BTreeSet::new();
        for (_, answer) in answers {
            match answer? {
                Response::Regions(regions) => held.extend(regions),
                other => return Err(unexpected(&other)),
            }
        }
        Ok(held.into_iter().collect())
    }

    /// Drops the namespace of `region` on every store node.
    pub(crate) async fn drop_region_everywhere(&self, region: &RegionId) -> Result<(), StoreError> {
        self.record(Space::Region(region.clone()), SpaceState::Removed)
            .await?;
        let repo = self.inner.repo;
        self.done_everywhere(|| Request::DropRegion {
            repo,
            region: region.clone(),
        })
        .await
    }

    /// Makes ready the store of `bubble` on every store node: refused if a node has it in
    /// the trash; a node that fails makes it at its first put.
    pub(crate) async fn make_bubble_everywhere(&self, bubble: &BubbleId) -> Result<(), StoreError> {
        self.record(Space::Bubble(*bubble), SpaceState::Live)
            .await?;
        let repo = self.inner.repo;
        let answers = self
            .everywhere(|| Request::MakeBubble {
                repo,
                bubble: *bubble,
            })
            .await;
        for (_, answer) in answers {
            if let Err(refused @ StoreError::InTrash { .. }) = answer {
                return Err(refused);
            }
        }
        Ok(())
    }

    /// Opens ahead the stores of `bubbles` on every store node; a node that fails opens them
    /// when a read needs them.
    pub(crate) async fn open_bubbles_everywhere(&self, bubbles: &[BubbleId]) {
        let repo = self.inner.repo;
        self.everywhere(|| Request::OpenBubbles {
            repo,
            bubbles: bubbles.to_vec(),
        })
        .await;
    }

    /// Puts `bubbles` in the trash on every store node.
    pub(crate) async fn drop_bubbles_everywhere(
        &self,
        bubbles: &[BubbleId],
    ) -> Result<(), StoreError> {
        for bubble in bubbles {
            self.record(Space::Bubble(*bubble), SpaceState::Trashed)
                .await?;
        }
        let repo = self.inner.repo;
        self.done_everywhere(|| Request::DropBubbles {
            repo,
            bubbles: bubbles.to_vec(),
        })
        .await
    }

    /// Brings `bubble` back from the trash on every store node: whether a node had it
    /// there. Refused if a node began to remove it.
    pub(crate) async fn restore_bubble_everywhere(
        &self,
        bubble: &BubbleId,
    ) -> Result<bool, StoreError> {
        self.record(Space::Bubble(*bubble), SpaceState::Live)
            .await?;
        let repo = self.inner.repo;
        let answers = self
            .everywhere(|| Request::RestoreBubble {
                repo,
                bubble: *bubble,
            })
            .await;
        let mut restored = false;
        let answers = answers.into_iter().map(|(_, answer)| match answer {
            Ok(Response::Restored(yes)) => {
                restored |= yes;
                Ok(())
            }
            Ok(other) => Err(unexpected(&other)),
            Err(error) => Err(error),
        });
        first_error(answers)?;
        Ok(restored)
    }

    /// Removes for good those of `bubbles` that are in the trash on any store node: puts each
    /// in the trash on every node first, to finish a drop that stopped part way, then removes
    /// it on every node. A bubble in no node's trash is left whole.
    pub(crate) async fn remove_bubbles_everywhere(
        &self,
        bubbles: &[BubbleId],
    ) -> Result<(), StoreError> {
        let trash: BTreeSet<BubbleId> = self.all_in_trash().await?.into_iter().collect();
        let removed: Vec<BubbleId> = bubbles
            .iter()
            .filter(|bubble| trash.contains(bubble))
            .copied()
            .collect();
        if removed.is_empty() {
            return Ok(());
        }
        self.drop_bubbles_everywhere(&removed).await?;
        for bubble in &removed {
            self.record(Space::Bubble(*bubble), SpaceState::Removed)
                .await?;
        }
        let repo = self.inner.repo;
        self.done_everywhere(|| Request::RemoveBubbles {
            repo,
            bubbles: removed.clone(),
        })
        .await
    }

    /// The bubbles in the trash on any store node, each once, in order.
    pub(crate) async fn all_in_trash(&self) -> Result<Vec<BubbleId>, StoreError> {
        let repo = self.inner.repo;
        let answers = self.everywhere(|| Request::BubblesInTrash { repo }).await;
        let mut trash = BTreeSet::new();
        for (_, answer) in answers {
            match answer? {
                Response::Bubbles(bubbles) => trash.extend(bubbles),
                other => return Err(unexpected(&other)),
            }
        }
        Ok(trash.into_iter().collect())
    }

    /// The bytes the objects of `bubble` take on all store nodes together.
    pub(crate) async fn all_bubble_bytes(&self, bubble: &BubbleId) -> Result<u64, StoreError> {
        let repo = self.inner.repo;
        let answers = self
            .everywhere(|| Request::BubbleBytes {
                repo,
                bubble: *bubble,
            })
            .await;
        let mut bytes = 0u64;
        for (_, answer) in answers {
            match answer? {
                Response::Bytes(on_node) => bytes = bytes.saturating_add(on_node),
                other => return Err(unexpected(&other)),
            }
        }
        Ok(bytes)
    }
}

/// `Ok` if each of `answers` is; else the first refusal, or the first failure if none
/// refused.
fn first_error(answers: impl Iterator<Item = Result<(), StoreError>>) -> Result<(), StoreError> {
    let mut failure = None;
    for answer in answers {
        match answer {
            Ok(()) => {}
            Err(error) if error.is_refusal() => return Err(error),
            Err(error) => {
                failure.get_or_insert(error);
            }
        }
    }
    failure.map_or(Ok(()), Err)
}

/// The failure of a node that answered something else than what was asked.
pub(crate) fn unexpected(response: &Response) -> StoreError {
    StoreError::failed(format!("a store node answered out of turn: {response:?}"))
}
