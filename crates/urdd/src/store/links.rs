//! The transport of the store's calls over the cluster's links: each request of
//! [`urd_replica::message`] is a call of `urd.store.v1.Store`, on the one connection of
//! HTTP/2 this node keeps to each store node, over TLS both ways with the nodes'
//! certificates, at the address the directory gives for the node.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use connectrpc::ConnectError;
use connectrpc::client::{CallOptions, SharedHttp2Connection};
use urd_env::Env;
use urd_replica::message::{Request, Response, Set};
use urd_replica::{NodeId, Transport, Unreachable};

use super::convert;
use super::map::DirectoryMap;
use super::pb;
use crate::cluster::Node;

/// How long a call may take at most: the callers bound their calls with shorter times of
/// their own.
const CALL_TIME: Duration = Duration::from_mins(5);

type Client = pb::StoreClient<SharedHttp2Connection>;

/// The store's calls over the links of a node: each request of [`urd_replica::message`] a
/// call of `urd.store.v1.Store`, on one connection of HTTP/2 to each store node, over TLS
/// both ways with the nodes' certificates, at the address the directory gives. Cheap to
/// clone.
pub struct LinkTransport<E: Env> {
    inner: Arc<Inner<E>>,
}

struct Inner<E: Env> {
    node: Arc<Node<E>>,
    map: DirectoryMap,
    /// The client of each store node, at the address it was opened for.
    clients: Mutex<BTreeMap<NodeId, (String, Client)>>,
}

impl<E: Env> Clone for LinkTransport<E> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<E: Env> std::fmt::Debug for LinkTransport<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinkTransport")
            .field("node", &self.inner.node.id())
            .finish_non_exhaustive()
    }
}

impl<E: Env> LinkTransport<E> {
    /// The calls of `node`, to the store nodes at the addresses `map` gives.
    pub fn new(node: Arc<Node<E>>, map: DirectoryMap) -> Self {
        Self {
            inner: Arc::new(Inner {
                node,
                map,
                clients: Mutex::new(BTreeMap::new()),
            }),
        }
    }

    /// The client of the store node `to`: the one open, unless the directory now gives it
    /// another address.
    fn client(&self, to: NodeId) -> Result<Client, Unreachable> {
        let unreachable = |why: String| Unreachable { node: to, why };
        let address = self
            .inner
            .map
            .address(to)
            .ok_or_else(|| unreachable("the directory gives no address for it".to_owned()))?;
        let mut clients = self
            .inner
            .clients
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some((at, client)) = clients.get(&to)
            && *at == address
        {
            return Ok(client.clone());
        }
        let expect = urd_ca::NodeId::new(to.get())
            .ok_or_else(|| unreachable("node 0 is no node".to_owned()))?;
        let (connection, config) = self
            .inner
            .node
            .connection(&address, Some(expect))
            .map_err(|error| unreachable(error.to_string()))?;
        let client = pb::StoreClient::new(connection, config);
        clients.insert(to, (address, client.clone()));
        Ok(client)
    }
}

impl<E: Env> Transport for LinkTransport<E> {
    async fn call(&self, node: NodeId, request: Request) -> Result<Response, Unreachable> {
        let client = self.client(node)?;
        call(&client, request).await.map_err(|error| Unreachable {
            node,
            why: error
                .message
                .clone()
                .unwrap_or_else(|| error.code.as_str().to_owned()),
        })
    }
}

/// Options of every call: see [`CALL_TIME`].
fn options() -> CallOptions {
    CallOptions::default().with_timeout(CALL_TIME)
}

/// `request`, sent through `client`, and its answer.
async fn call(client: &Client, request: Request) -> Result<Response, ConnectError> {
    match request {
        Request::Put {
            repo,
            ns,
            frames,
            hint,
        } => {
            let request = pb::PutRequest {
                repo: repo.as_bytes().to_vec(),
                namespace: buffa::MessageField::some(convert::namespace(&ns)),
                frames: frames.iter().map(|f| f.to_vec()).collect(),
                hint: hint.map(convert::node),
                ..Default::default()
            };
            let answer = client
                .put_with_options(request, options())
                .await?
                .into_owned();
            Ok(match convert::failed_of(&answer.failed) {
                Some(error) => Response::Failed(error),
                None => Response::Put(answer.answers.iter().map(convert::put_of).collect()),
            })
        }
        Request::SetRecords {
            repo,
            records,
            provisional,
        } => set_records(client, repo, records, provisional).await,
        request @ (Request::Get { .. }
        | Request::Has { .. }
        | Request::GetRecords { .. }
        | Request::Hints) => reads(client, request).await,
        request @ (Request::Sets { .. }
        | Request::Digest { .. }
        | Request::Ids { .. }
        | Request::Pull { .. }
        | Request::Entropy
        | Request::Audit) => entropy(client, request).await,
        request => spaces(client, request).await,
    }
}

/// A read of objects, records or hints, sent through `client`, and its answer.
async fn reads(client: &Client, request: Request) -> Result<Response, ConnectError> {
    match request {
        Request::Get { repo, ns, ids } => {
            let request = pb::GetRequest {
                repo: repo.as_bytes().to_vec(),
                namespace: buffa::MessageField::some(convert::namespace(&ns)),
                ids: convert::hashes(&ids),
                ..Default::default()
            };
            let answer = client
                .get_with_options(request, options())
                .await?
                .into_owned();
            Ok(match convert::failed_of(&answer.failed) {
                Some(error) => Response::Failed(error),
                None => {
                    Response::Frames(answer.frames.into_iter().map(convert::frame_of).collect())
                }
            })
        }
        Request::Has { repo, ns, ids } => {
            let request = pb::HasRequest {
                repo: repo.as_bytes().to_vec(),
                namespace: buffa::MessageField::some(convert::namespace(&ns)),
                ids: convert::hashes(&ids),
                ..Default::default()
            };
            let answer = client
                .has_with_options(request, options())
                .await?
                .into_owned();
            Ok(match convert::failed_of(&answer.failed) {
                Some(error) => Response::Failed(error),
                None => Response::Held(answer.held),
            })
        }
        Request::GetRecords { repo, keys } => {
            let request = pb::GetRecordsRequest {
                repo: repo.as_bytes().to_vec(),
                keys,
                ..Default::default()
            };
            let answer = client
                .get_records_with_options(request, options())
                .await?
                .into_owned();
            Ok(match convert::failed_of(&answer.failed) {
                Some(error) => Response::Failed(error),
                None => {
                    Response::Records(answer.records.into_iter().map(convert::held_of).collect())
                }
            })
        }
        _ => {
            let answer = client
                .hints_with_options(pb::HintsRequest::default(), options())
                .await?
                .into_owned();
            if let Some(error) = convert::failed_of(&answer.failed) {
                return Ok(Response::Failed(error));
            }
            let hints = answer
                .hints
                .iter()
                .map(|hinted| Ok((convert::node_of(&hinted.owner)?, hinted.count)))
                .collect::<Result<_, ConnectError>>()?;
            Ok(Response::Hints(hints))
        }
    }
}

/// A request of records to set, sent through `client`, and its answer.
async fn set_records(
    client: &Client,
    repo: urd_replica::RepoKey,
    records: Vec<(Vec<u8>, Vec<u8>)>,
    provisional: bool,
) -> Result<Response, ConnectError> {
    let request = pb::SetRecordsRequest {
        repo: repo.as_bytes().to_vec(),
        records: records
            .into_iter()
            .map(|(key, value)| pb::Record {
                key,
                value,
                ..Default::default()
            })
            .collect(),
        provisional,
        ..Default::default()
    };
    let answer = client
        .set_records_with_options(request, options())
        .await?
        .into_owned();
    if let Some(error) = convert::failed_of(&answer.failed) {
        return Ok(Response::Failed(error));
    }
    if let Some(error) = answer.error.as_option() {
        return Ok(Response::Set(Err(convert::store_error(error))));
    }
    let done = answer
        .answers
        .iter()
        .copied()
        .map(convert::set_once_of)
        .collect();
    Ok(Response::Set(done))
}

/// A request of anti-entropy, sent through `client`, and its answer.
async fn entropy(client: &Client, request: Request) -> Result<Response, ConnectError> {
    let failed = |failed| convert::failed_of(failed).map(Response::Failed);
    match request {
        Request::Sets { peer, epoch } => {
            let request = pb::SetsRequest {
                peer: convert::node(peer),
                epoch,
                ..Default::default()
            };
            let answer = client
                .sets_with_options(request, options())
                .await?
                .into_owned();
            if let Some(failed) = failed(&answer.failed) {
                return Ok(failed);
            }
            let sets = answer
                .sets
                .iter()
                .map(convert::set_root_of)
                .collect::<Result<_, _>>()?;
            Ok(Response::Sets(sets))
        }
        request @ (Request::Digest { .. } | Request::Ids { .. }) => trees(client, request).await,
        Request::Pull {
            repo,
            set,
            from,
            wanted,
        } => pull(client, repo, &set, from, wanted).await,
        Request::Entropy => {
            let answer = client
                .entropy_with_options(pb::EntropyRequest::default(), options())
                .await?
                .into_owned();
            if let Some(failed) = failed(&answer.failed) {
                return Ok(failed);
            }
            let metrics = answer
                .metrics
                .as_option()
                .map(convert::metrics_of)
                .transpose()?;
            Ok(Response::Entropy(Box::new(metrics.unwrap_or_default())))
        }
        _ => {
            let answer = client
                .audit_with_options(pb::AuditRequest::default(), options())
                .await?
                .into_owned();
            Ok(failed(&answer.failed).unwrap_or(Response::Audit(answer.differ)))
        }
    }
}

/// A request of the nodes or leaves of a tree, sent through `client`, and its answer.
async fn trees(client: &Client, request: Request) -> Result<Response, ConnectError> {
    let failed = |failed| convert::failed_of(failed).map(Response::Failed);
    match request {
        Request::Digest {
            repo,
            set,
            peer,
            nodes,
        } => {
            let request = pb::DigestRequest {
                repo: repo.as_bytes().to_vec(),
                set: buffa::MessageField::some(convert::set(&set)),
                peer: convert::node(peer),
                nodes: nodes.into_iter().map(convert::tree_node).collect(),
                ..Default::default()
            };
            let answer = client
                .digest_with_options(request, options())
                .await?
                .into_owned();
            if let Some(failed) = failed(&answer.failed) {
                return Ok(failed);
            }
            let digests = answer
                .digests
                .iter()
                .map(|d| convert::short_of(d))
                .collect::<Result<_, _>>()?;
            Ok(Response::Digests(digests))
        }
        Request::Ids {
            repo,
            set,
            peer,
            leaves,
        } => {
            let request = pb::IdsRequest {
                repo: repo.as_bytes().to_vec(),
                set: buffa::MessageField::some(convert::set(&set)),
                peer: convert::node(peer),
                leaves: leaves.into_iter().map(u32::from).collect(),
                ..Default::default()
            };
            let answer = client
                .ids_with_options(request, options())
                .await?
                .into_owned();
            if let Some(failed) = failed(&answer.failed) {
                return Ok(failed);
            }
            Ok(Response::Ids(convert::listing_of(&set, &answer.leaves)?))
        }
        _ => Err(ConnectError::internal("not a request of a tree")),
    }
}

/// A pull of `wanted` of `set` from `from`, sent through `client`, and its answer.
async fn pull(
    client: &Client,
    repo: urd_replica::RepoKey,
    set: &Set,
    from: NodeId,
    wanted: urd_replica::message::Wanted,
) -> Result<Response, ConnectError> {
    let (ids, records) = match &wanted {
        urd_replica::message::Wanted::Objects(ids) => (convert::hashes(ids), Vec::new()),
        urd_replica::message::Wanted::Records(records) => (Vec::new(), convert::listed(records)),
    };
    let request = pb::PullRequest {
        repo: repo.as_bytes().to_vec(),
        set: buffa::MessageField::some(convert::set(set)),
        from: convert::node(from),
        ids,
        records,
        ..Default::default()
    };
    let answer = client
        .pull_with_options(request, options())
        .await?
        .into_owned();
    if let Some(error) = convert::failed_of(&answer.failed) {
        return Ok(Response::Failed(error));
    }
    let pulled = answer
        .pulled
        .as_option()
        .map_or_else(Default::default, convert::pulled_of);
    Ok(Response::Pulled(pulled))
}

/// A request about whole namespaces, sent through `client`, and its answer.
async fn spaces(client: &Client, request: Request) -> Result<Response, ConnectError> {
    let (repo, space, region, bubbles) = match &request {
        Request::DropRegion { repo, region } => (
            repo,
            pb::Space::SPACE_DROP_REGION,
            region.as_str().to_owned(),
            Vec::new(),
        ),
        Request::RegionsHeld { repo } => (
            repo,
            pb::Space::SPACE_REGIONS_HELD,
            String::new(),
            Vec::new(),
        ),
        Request::MakeBubble { repo, bubble } => (
            repo,
            pb::Space::SPACE_MAKE_BUBBLE,
            String::new(),
            vec![*bubble],
        ),
        Request::OpenBubbles { repo, bubbles } => (
            repo,
            pb::Space::SPACE_OPEN_BUBBLES,
            String::new(),
            bubbles.clone(),
        ),
        Request::DropBubbles { repo, bubbles } => (
            repo,
            pb::Space::SPACE_DROP_BUBBLES,
            String::new(),
            bubbles.clone(),
        ),
        Request::RestoreBubble { repo, bubble } => (
            repo,
            pb::Space::SPACE_RESTORE_BUBBLE,
            String::new(),
            vec![*bubble],
        ),
        Request::RemoveBubbles { repo, bubbles } => (
            repo,
            pb::Space::SPACE_REMOVE_BUBBLES,
            String::new(),
            bubbles.clone(),
        ),
        Request::BubblesInTrash { repo } => (
            repo,
            pb::Space::SPACE_BUBBLES_IN_TRASH,
            String::new(),
            Vec::new(),
        ),
        Request::BubbleBytes { repo, bubble } => (
            repo,
            pb::Space::SPACE_BUBBLE_BYTES,
            String::new(),
            vec![*bubble],
        ),
        other => {
            return Err(ConnectError::internal(format!(
                "a request the store service does not carry: {other:?}"
            )));
        }
    };
    let asked = pb::SpacesRequest {
        repo: repo.as_bytes().to_vec(),
        space: space.into(),
        region,
        bubbles: convert::bubbles(&bubbles),
        ..Default::default()
    };
    let answer = client
        .spaces_with_options(asked, options())
        .await?
        .into_owned();
    if let Some(error) = convert::failed_of(&answer.failed) {
        return Ok(Response::Failed(error));
    }
    Ok(match space {
        pb::Space::SPACE_REGIONS_HELD => Response::Regions(
            answer
                .regions
                .iter()
                .map(|r| convert::region_of(r))
                .collect::<Result<_, _>>()?,
        ),
        pb::Space::SPACE_RESTORE_BUBBLE => Response::Restored(answer.restored),
        pb::Space::SPACE_BUBBLES_IN_TRASH => {
            Response::Bubbles(convert::bubbles_of(&answer.bubbles)?)
        }
        pb::Space::SPACE_BUBBLE_BYTES => Response::Bytes(answer.bytes),
        _ => Response::Done,
    })
}
