//! The service `urd.store.v1.Store`, as a store node serves it on the cluster's links: see
//! the [module](super).

use std::future::Future;
use std::sync::{Arc, PoisonError, RwLock};

use connectrpc::{ConnectError, RequestContext, Response as Answer, ServiceRequest, ServiceResult};
use urd_ca::{Peer, Role};
use urd_env::Env;
use urd_replica::message::Set;
use urd_replica::{Request, Response, StoreService};

use super::convert::{self, failed};
use super::pb;

/// Where a node's store service is, once its store node is open: empty on a node without
/// the role `store`, and until its store node opens.
pub struct Slot<E: Env> {
    service: RwLock<Option<StoreService<E>>>,
}

impl<E: Env> Default for Slot<E> {
    fn default() -> Self {
        Self {
            service: RwLock::new(None),
        }
    }
}

impl<E: Env> std::fmt::Debug for Slot<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Slot")
            .field("open", &self.get().is_some())
            .finish()
    }
}

impl<E: Env> Slot<E> {
    /// Serves `service` from now on.
    pub fn open(&self, service: StoreService<E>) {
        *self.service.write().unwrap_or_else(PoisonError::into_inner) = Some(service);
    }

    /// Serves nothing from now on: the store node closes.
    pub fn close(&self) {
        *self.service.write().unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// The service, if the store node is open.
    pub fn get(&self) -> Option<StoreService<E>> {
        self.service
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// The store service of a node, over its [`Slot`].
pub struct Service<E: Env> {
    slot: Arc<Slot<E>>,
}

impl<E: Env> Service<E> {
    /// The service of the store node `slot` holds once open.
    pub fn new(slot: Arc<Slot<E>>) -> Self {
        Self { slot }
    }

    /// Answers `request` for the caller `peer`: a node of the cluster with the role `api`,
    /// `derive` or `store`, to a node whose store node is open.
    async fn handle(
        &self,
        peer: Option<&Peer>,
        request: Request,
    ) -> Result<Response, ConnectError> {
        let peer =
            peer.ok_or_else(|| ConnectError::unauthenticated("the store is served on links"))?;
        if ![Role::Api, Role::Derive, Role::Store]
            .iter()
            .any(|&role| peer.roles.contains(role))
        {
            return Err(ConnectError::permission_denied(
                "the store is served to the nodes with the role api, derive or store",
            ));
        }
        let service = self
            .slot
            .get()
            .ok_or_else(|| ConnectError::unavailable("this node runs no store node"))?;
        Ok(service.handle(request).await)
    }
}

/// The caller of `ctx`, as its certificate names it.
fn peer(ctx: &RequestContext) -> Option<Peer> {
    ctx.extensions().get::<Peer>().cloned()
}

/// `internal`, for an answer of the node that does not fit the call.
fn out_of_turn(response: &Response) -> ConnectError {
    ConnectError::internal(format!("the store node answered out of turn: {response:?}"))
}

#[allow(
    refining_impl_trait,
    reason = "each answer is of the call's own message"
)]
impl<E: Env> pb::Store for Service<E> {
    fn put(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, pb::PutRequest>,
    ) -> impl Future<Output = ServiceResult<pb::PutResponse>> + Send {
        let (peer, request) = (peer(&ctx), request.to_owned_message());
        async move {
            let hint = match &request.hint {
                Some(hint) => Some(convert::node_of(hint)?),
                None => None,
            };
            let asked = Request::Put {
                repo: convert::repo_of(&request.repo)?,
                ns: convert::namespace_of(request.namespace.as_option())?,
                frames: request.frames.into_iter().map(Into::into).collect(),
                hint,
            };
            Answer::ok(match self.handle(peer.as_ref(), asked).await? {
                Response::Put(answers) => pb::PutResponse {
                    answers: answers.iter().map(convert::put_answer).collect(),
                    ..Default::default()
                },
                Response::Failed(error) => pb::PutResponse {
                    failed: failed(&error),
                    ..Default::default()
                },
                other => return Err(out_of_turn(&other)),
            })
        }
    }

    fn get(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, pb::GetRequest>,
    ) -> impl Future<Output = ServiceResult<pb::GetResponse>> + Send {
        let (peer, request) = (peer(&ctx), request.to_owned_message());
        async move {
            let asked = Request::Get {
                repo: convert::repo_of(&request.repo)?,
                ns: convert::namespace_of(request.namespace.as_option())?,
                ids: convert::hashes_of(&request.ids)?,
            };
            Answer::ok(match self.handle(peer.as_ref(), asked).await? {
                Response::Frames(frames) => pb::GetResponse {
                    frames: frames.iter().map(convert::frame).collect(),
                    ..Default::default()
                },
                Response::Failed(error) => pb::GetResponse {
                    failed: failed(&error),
                    ..Default::default()
                },
                other => return Err(out_of_turn(&other)),
            })
        }
    }

    fn has(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, pb::HasRequest>,
    ) -> impl Future<Output = ServiceResult<pb::HasResponse>> + Send {
        let (peer, request) = (peer(&ctx), request.to_owned_message());
        async move {
            let asked = Request::Has {
                repo: convert::repo_of(&request.repo)?,
                ns: convert::namespace_of(request.namespace.as_option())?,
                ids: convert::hashes_of(&request.ids)?,
            };
            Answer::ok(match self.handle(peer.as_ref(), asked).await? {
                Response::Held(held) => pb::HasResponse {
                    held,
                    ..Default::default()
                },
                Response::Failed(error) => pb::HasResponse {
                    failed: failed(&error),
                    ..Default::default()
                },
                other => return Err(out_of_turn(&other)),
            })
        }
    }

    fn set_records(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, pb::SetRecordsRequest>,
    ) -> impl Future<Output = ServiceResult<pb::SetRecordsResponse>> + Send {
        let (peer, request) = (peer(&ctx), request.to_owned_message());
        async move {
            let asked = Request::SetRecords {
                repo: convert::repo_of(&request.repo)?,
                records: request
                    .records
                    .into_iter()
                    .map(|record| (record.key, record.value))
                    .collect(),
                provisional: request.provisional,
            };
            Answer::ok(match self.handle(peer.as_ref(), asked).await? {
                Response::Set(Ok(done)) => pb::SetRecordsResponse {
                    answers: done
                        .into_iter()
                        .map(|d| convert::set_once(d).into())
                        .collect(),
                    ..Default::default()
                },
                Response::Set(Err(error)) => pb::SetRecordsResponse {
                    error: buffa::MessageField::some(convert::error(&error)),
                    ..Default::default()
                },
                Response::Failed(error) => pb::SetRecordsResponse {
                    failed: failed(&error),
                    ..Default::default()
                },
                other => return Err(out_of_turn(&other)),
            })
        }
    }

    fn get_records(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, pb::GetRecordsRequest>,
    ) -> impl Future<Output = ServiceResult<pb::GetRecordsResponse>> + Send {
        let (peer, request) = (peer(&ctx), request.to_owned_message());
        async move {
            let asked = Request::GetRecords {
                repo: convert::repo_of(&request.repo)?,
                keys: request.keys,
            };
            Answer::ok(match self.handle(peer.as_ref(), asked).await? {
                Response::Records(records) => pb::GetRecordsResponse {
                    records: records.iter().map(|r| convert::held(r.as_ref())).collect(),
                    ..Default::default()
                },
                Response::Failed(error) => pb::GetRecordsResponse {
                    failed: failed(&error),
                    ..Default::default()
                },
                other => return Err(out_of_turn(&other)),
            })
        }
    }

    fn spaces(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, pb::SpacesRequest>,
    ) -> impl Future<Output = ServiceResult<pb::SpacesResponse>> + Send {
        let (peer, request) = (peer(&ctx), request.to_owned_message());
        async move {
            let asked = space_request(&request)?;
            let mut answer = pb::SpacesResponse::default();
            match self.handle(peer.as_ref(), asked).await? {
                Response::Done => {}
                Response::Regions(regions) => {
                    answer.regions = regions.iter().map(|r| r.as_str().to_owned()).collect();
                }
                Response::Bubbles(bubbles) => answer.bubbles = convert::bubbles(&bubbles),
                Response::Restored(restored) => answer.restored = restored,
                Response::Bytes(bytes) => answer.bytes = bytes,
                Response::Failed(error) => answer.failed = failed(&error),
                other => return Err(out_of_turn(&other)),
            }
            Answer::ok(answer)
        }
    }

    fn hints(
        &self,
        ctx: RequestContext,
        _: ServiceRequest<'_, pb::HintsRequest>,
    ) -> impl Future<Output = ServiceResult<pb::HintsResponse>> + Send {
        let peer = peer(&ctx);
        async move {
            Answer::ok(match self.handle(peer.as_ref(), Request::Hints).await? {
                Response::Hints(hints) => pb::HintsResponse {
                    hints: hints
                        .into_iter()
                        .map(|(named, count)| pb::Hinted {
                            owner: convert::node(named),
                            count,
                            ..Default::default()
                        })
                        .collect(),
                    ..Default::default()
                },
                Response::Failed(error) => pb::HintsResponse {
                    failed: failed(&error),
                    ..Default::default()
                },
                other => return Err(out_of_turn(&other)),
            })
        }
    }

    fn sets(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, pb::SetsRequest>,
    ) -> impl Future<Output = ServiceResult<pb::SetsResponse>> + Send {
        let (peer, request) = (peer(&ctx), request.to_owned_message());
        async move {
            let asked = Request::Sets {
                peer: convert::node_of(&request.peer)?,
                epoch: request.epoch,
            };
            Answer::ok(match self.handle(peer.as_ref(), asked).await? {
                Response::Sets(sets) => pb::SetsResponse {
                    sets: sets.iter().map(convert::set_root).collect(),
                    ..Default::default()
                },
                Response::Failed(error) => pb::SetsResponse {
                    failed: failed(&error),
                    ..Default::default()
                },
                other => return Err(out_of_turn(&other)),
            })
        }
    }

    fn digest(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, pb::DigestRequest>,
    ) -> impl Future<Output = ServiceResult<pb::DigestResponse>> + Send {
        let (peer, request) = (peer(&ctx), request.to_owned_message());
        async move {
            let asked = Request::Digest {
                repo: convert::repo_of(&request.repo)?,
                set: convert::set_of(request.set.as_option())?,
                peer: convert::node_of(&request.peer)?,
                nodes: request
                    .nodes
                    .iter()
                    .map(convert::tree_node_of)
                    .collect::<Result<_, _>>()?,
            };
            Answer::ok(match self.handle(peer.as_ref(), asked).await? {
                Response::Digests(digests) => pb::DigestResponse {
                    digests: digests.iter().map(|d| d.to_vec()).collect(),
                    ..Default::default()
                },
                Response::Failed(error) => pb::DigestResponse {
                    failed: failed(&error),
                    ..Default::default()
                },
                other => return Err(out_of_turn(&other)),
            })
        }
    }

    fn ids(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, pb::IdsRequest>,
    ) -> impl Future<Output = ServiceResult<pb::IdsResponse>> + Send {
        let (peer, request) = (peer(&ctx), request.to_owned_message());
        async move {
            let leaves = request
                .leaves
                .iter()
                .map(|&leaf| u16::try_from(leaf))
                .collect::<Result<_, _>>()
                .map_err(|_| ConnectError::invalid_argument("a leaf out of range"))?;
            let asked = Request::Ids {
                repo: convert::repo_of(&request.repo)?,
                set: convert::set_of(request.set.as_option())?,
                peer: convert::node_of(&request.peer)?,
                leaves,
            };
            Answer::ok(match self.handle(peer.as_ref(), asked).await? {
                Response::Ids(listing) => pb::IdsResponse {
                    leaves: convert::leaves(&listing),
                    ..Default::default()
                },
                Response::Failed(error) => pb::IdsResponse {
                    failed: failed(&error),
                    ..Default::default()
                },
                other => return Err(out_of_turn(&other)),
            })
        }
    }

    fn pull(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, pb::PullRequest>,
    ) -> impl Future<Output = ServiceResult<pb::PullResponse>> + Send {
        let (peer, request) = (peer(&ctx), request.to_owned_message());
        async move {
            let set: Set = convert::set_of(request.set.as_option())?;
            let asked = Request::Pull {
                repo: convert::repo_of(&request.repo)?,
                wanted: convert::wanted_of(&set, &request)?,
                set,
                from: convert::node_of(&request.from)?,
            };
            Answer::ok(match self.handle(peer.as_ref(), asked).await? {
                Response::Pulled(pulled) => pb::PullResponse {
                    pulled: buffa::MessageField::some(convert::pulled(&pulled)),
                    ..Default::default()
                },
                Response::Failed(error) => pb::PullResponse {
                    failed: failed(&error),
                    ..Default::default()
                },
                other => return Err(out_of_turn(&other)),
            })
        }
    }

    fn entropy(
        &self,
        ctx: RequestContext,
        _: ServiceRequest<'_, pb::EntropyRequest>,
    ) -> impl Future<Output = ServiceResult<pb::EntropyResponse>> + Send {
        let peer = peer(&ctx);
        async move {
            Answer::ok(match self.handle(peer.as_ref(), Request::Entropy).await? {
                Response::Entropy(metrics) => pb::EntropyResponse {
                    metrics: buffa::MessageField::some(convert::metrics(&metrics)),
                    ..Default::default()
                },
                Response::Failed(error) => pb::EntropyResponse {
                    failed: failed(&error),
                    ..Default::default()
                },
                other => return Err(out_of_turn(&other)),
            })
        }
    }

    fn audit(
        &self,
        ctx: RequestContext,
        _: ServiceRequest<'_, pb::AuditRequest>,
    ) -> impl Future<Output = ServiceResult<pb::AuditResponse>> + Send {
        let peer = peer(&ctx);
        async move {
            Answer::ok(match self.handle(peer.as_ref(), Request::Audit).await? {
                Response::Audit(differ) => pb::AuditResponse {
                    differ,
                    ..Default::default()
                },
                Response::Failed(error) => pb::AuditResponse {
                    failed: failed(&error),
                    ..Default::default()
                },
                other => return Err(out_of_turn(&other)),
            })
        }
    }
}

/// The request of a call about whole namespaces.
fn space_request(request: &pb::SpacesRequest) -> Result<Request, ConnectError> {
    let repo = convert::repo_of(&request.repo)?;
    let bubbles = convert::bubbles_of(&request.bubbles)?;
    let one = || {
        bubbles
            .first()
            .copied()
            .ok_or_else(|| ConnectError::invalid_argument("a call about a bubble names it"))
    };
    Ok(match request.space.as_known() {
        Some(pb::Space::SPACE_DROP_REGION) => Request::DropRegion {
            repo,
            region: convert::region_of(&request.region)?,
        },
        Some(pb::Space::SPACE_REGIONS_HELD) => Request::RegionsHeld { repo },
        Some(pb::Space::SPACE_MAKE_BUBBLE) => Request::MakeBubble {
            repo,
            bubble: one()?,
        },
        Some(pb::Space::SPACE_OPEN_BUBBLES) => Request::OpenBubbles { repo, bubbles },
        Some(pb::Space::SPACE_DROP_BUBBLES) => Request::DropBubbles { repo, bubbles },
        Some(pb::Space::SPACE_RESTORE_BUBBLE) => Request::RestoreBubble {
            repo,
            bubble: one()?,
        },
        Some(pb::Space::SPACE_REMOVE_BUBBLES) => Request::RemoveBubbles { repo, bubbles },
        Some(pb::Space::SPACE_BUBBLES_IN_TRASH) => Request::BubblesInTrash { repo },
        Some(pb::Space::SPACE_BUBBLE_BYTES) => Request::BubbleBytes {
            repo,
            bubble: one()?,
        },
        None => {
            return Err(ConnectError::invalid_argument(
                "a call about namespaces this version does not know",
            ));
        }
    })
}
