//! The store service, `urd.store.v1.Store`: a store node's answers to the requests of
//! [`crate::message`].
//!
//! The service answers each request from the node's engine ([`StoreNode`]), once what it
//! writes is durable there. Who may call it is the listener's business: on a cluster, the
//! callers whose certificate holds the role `api`, `derive` or `store`, behind the check that
//! their certificate is not revoked.

use urd_env::Env;
use urd_store::StoreError;

use crate::message::{Request, Response};
use crate::node::StoreNode;

/// The store service of a node: see the [module documentation](self). Cheap to clone.
pub struct StoreService<E: Env> {
    node: StoreNode<E>,
}

impl<E: Env> Clone for StoreService<E> {
    fn clone(&self) -> Self {
        Self {
            node: self.node.clone(),
        }
    }
}

impl<E: Env> StoreService<E> {
    /// The service of `node`.
    pub fn new(node: StoreNode<E>) -> Self {
        Self { node }
    }

    /// The node it serves.
    pub fn node(&self) -> &StoreNode<E> {
        &self.node
    }

    /// Answers `request`: once durable, if it writes.
    pub async fn handle(&self, request: Request) -> Response {
        let node = &self.node;
        let answer = match request {
            Request::Put {
                repo,
                ns,
                frames,
                hint,
            } => node.put(&repo, &ns, &frames, hint).await.map(Response::Put),
            Request::Get { repo, ns, ids } => {
                node.get(&repo, &ns, &ids).await.map(Response::Frames)
            }
            Request::Has { repo, ns, ids } => node.has(&repo, &ns, &ids).await.map(Response::Held),
            Request::SetRecords {
                repo,
                records,
                provisional,
            } => Ok(Response::Set(
                node.set_records(&repo, records, provisional).await,
            )),
            Request::GetRecords { repo, keys } => {
                node.records(&repo, &keys).await.map(Response::Records)
            }
            Request::Hints => node
                .hints()
                .await
                .map(|counts| Response::Hints(counts.into_iter().collect())),
            request @ (Request::Sets { .. }
            | Request::Digest { .. }
            | Request::Ids { .. }
            | Request::Pull { .. }
            | Request::Entropy
            | Request::Audit) => self.entropy(request).await,
            other => self.namespaces(other).await,
        };
        answer.unwrap_or_else(Response::Failed)
    }

    /// Answers the requests about whole namespaces: regions and bubbles.
    async fn namespaces(&self, request: Request) -> Result<Response, StoreError> {
        let node = &self.node;
        let done = |()| Response::Done;
        match request {
            Request::DropRegion { repo, region } => {
                node.drop_region(&repo, &region).await.map(done)
            }
            Request::RegionsHeld { repo } => node.regions_held(&repo).await.map(Response::Regions),
            Request::MakeBubble { repo, bubble } => {
                node.make_bubble(&repo, &bubble).await.map(done)
            }
            Request::OpenBubbles { repo, bubbles } => {
                node.open_bubbles(&repo, &bubbles).await.map(done)
            }
            Request::DropBubbles { repo, bubbles } => {
                node.drop_bubbles(&repo, &bubbles).await.map(done)
            }
            Request::RestoreBubble { repo, bubble } => node
                .restore_bubble(&repo, &bubble)
                .await
                .map(Response::Restored),
            Request::RemoveBubbles { repo, bubbles } => {
                node.remove_bubbles(&repo, &bubbles).await.map(done)
            }
            Request::BubblesInTrash { repo } => {
                node.bubbles_in_trash(&repo).await.map(Response::Bubbles)
            }
            Request::BubbleBytes { repo, bubble } => {
                node.bubble_bytes(&repo, &bubble).await.map(Response::Bytes)
            }
            _ => Err(StoreError::failed("not a request of namespaces")),
        }
    }

    /// Answers the requests of anti-entropy (see [`crate::entropy`]): refused by a node
    /// that runs none.
    async fn entropy(&self, request: Request) -> Result<Response, StoreError> {
        let node = &self.node;
        let keeper = node
            .keeper()
            .cloned()
            .ok_or_else(|| StoreError::failed("the node runs no anti-entropy"))?;
        match request {
            Request::Sets { peer, epoch } => {
                if epoch != keeper.map().epoch {
                    return Err(StoreError::failed(format!(
                        "a round in the map of epoch {epoch}, and the node's is {}",
                        keeper.map().epoch
                    )));
                }
                node.set_roots(&keeper, peer).await.map(Response::Sets)
            }
            Request::Digest {
                repo,
                set,
                peer,
                nodes,
            } => node
                .digests(&keeper, &repo, &set, peer, &nodes)
                .await
                .map(Response::Digests),
            Request::Ids {
                repo,
                set,
                peer,
                leaves,
            } => node
                .listing(&keeper, &repo, &set, peer, &leaves)
                .await
                .map(Response::Ids),
            Request::Pull {
                repo,
                set,
                from,
                wanted,
            } => node
                .pull(&keeper, from, &repo, &set, wanted)
                .await
                .map(Response::Pulled),
            Request::Entropy => Ok(Response::Entropy(Box::new(keeper.metrics()))),
            Request::Audit => node.audit(&keeper).await.map(Response::Audit),
            _ => Err(StoreError::failed("not a request of anti-entropy")),
        }
    }
}
