//! A group's metadata as a node of the cluster reads and writes it, through the meta nodes
//! that run the group: a [`MetaBackend`] over `urd.meta.v1.Meta`.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use connectrpc::client::{CallOptions, SharedHttp2Connection};
use connectrpc::{ConnectError, ErrorCode};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
use urd_ca::NodeId;
use urd_env::Env;
use urd_meta::{Entry, Key, KeyRange, MetaBackend, MetaError, Outcome, Read, Txn};

use super::{convert, pb};
use crate::cluster::{Node, never_sent};

/// How long a call of the client may take, its tries again included.
const CALL_TIME: Duration = Duration::from_secs(10);

/// How long one try of a call may take.
const TRY_TIME: Duration = Duration::from_secs(5);

/// How long the client waits before it tries again, after a try that no node took.
const PAUSE: Duration = Duration::from_millis(20);

/// The metadata of one group, through the meta nodes that run it. Cheap to clone: clones
/// share one client, and its order of transactions.
///
/// # Where each call goes
///
/// - A **transaction** goes to the group's leader, as the client last heard of it, which
///   every answer names; a node that does not lead forwards it once. One that no leader
///   took is sent again, at the leader a node then names, or at the next replica, until
///   the client's time runs out; one whose answer was lost is never sent again: its outcome
///   is unknown, and the client says so. The transactions of a client are sent one after
///   the other, in the order of the calls, as a store applies those of one caller.
/// - A **read of keys** is linearizable, at the leader under its lease.
/// - A **scan** is a stale read, spread over the replicas in turn, at the revision the
///   client last saw at least: of the transactions it applied, and of the reads it made,
///   and of the directory when it was made. So a client sees its own writes, and never goes
///   back, whatever replica answers.
///
/// A read that fails is asked again of the next replica, until the client's time runs out:
/// a read changes nothing.
pub struct RemoteMeta<E: Env> {
    inner: Arc<Inner<E>>,
}

impl<E: Env> Clone for RemoteMeta<E> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<E: Env> std::fmt::Debug for RemoteMeta<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteMeta")
            .field("group", &self.inner.shared.group)
            .finish_non_exhaustive()
    }
}

struct Inner<E: Env> {
    shared: Arc<Shared<E>>,
    /// The transactions, in the order of the calls, to the task that sends them.
    queue: mpsc::UnboundedSender<(Txn, oneshot::Sender<Result<Outcome, MetaError>>)>,
}

/// What the client and the task that sends its transactions share.
struct Shared<E: Env> {
    node: Arc<Node<E>>,
    group: u64,
    /// The nodes the client learned the group from first, asked again when none of the
    /// replicas it knows answers.
    seeds: Vec<String>,
    /// The replicas of the group, by node, at their cluster address, and its leader.
    view: Mutex<View>,
    /// The client of each address.
    clients: Mutex<BTreeMap<String, pb::MetaClient<SharedHttp2Connection>>>,
    /// The revision the client saw last, the least its reads may see.
    floor: AtomicU64,
    /// The replica the next stale read goes to, in turn.
    turn: AtomicUsize,
}

/// The nodes of the group the client knows of.
#[derive(Clone, Debug, Default)]
struct View {
    replicas: BTreeMap<u64, String>,
    leader: Option<u64>,
}

impl<E: Env> RemoteMeta<E> {
    /// The client of the group `group`, over the links of `node`, which learns the group's
    /// replicas from the first node of `seeds`, cluster addresses of meta nodes, that runs
    /// it; it sees every transaction answered before it was made.
    ///
    /// Spawns a task with `tokio::spawn`, which ends once every clone is dropped.
    ///
    /// # Errors
    ///
    /// If no node of `seeds` runs the group, or it has no leader to read from in time.
    pub async fn connect(
        node: Arc<Node<E>>,
        seeds: &[String],
        group: u64,
    ) -> Result<Self, MetaError> {
        let shared = Arc::new(Shared {
            node,
            group,
            seeds: seeds.to_vec(),
            view: Mutex::new(View::default()),
            clients: Mutex::new(BTreeMap::new()),
            floor: AtomicU64::new(0),
            turn: AtomicUsize::new(0),
        });
        // A group just made opens on its nodes within a pass of their directory.
        let deadline = Instant::now() + TRY_TIME;
        while let Err(error) = shared.learn(seeds).await {
            if Instant::now() + PAUSE >= deadline {
                return Err(error);
            }
            tokio::time::sleep(PAUSE).await;
        }
        // What the group holds now: the least every read of this client sees.
        let now = shared.get(Vec::new()).await?;
        shared.saw(now.revision);
        let (queue, mut submitted) =
            mpsc::unbounded_channel::<(Txn, oneshot::Sender<Result<Outcome, MetaError>>)>();
        let sending = Arc::clone(&shared);
        tokio::spawn(async move {
            while let Some((txn, answer)) = submitted.recv().await {
                let _ = answer.send(sending.write(txn).await);
            }
        });
        Ok(Self {
            inner: Arc::new(Inner { shared, queue }),
        })
    }

    /// The group of the repository `repository`, asked of the first node of `seeds`,
    /// cluster addresses of meta nodes, that answers; made first if `make` and it has none.
    /// `None` if it has none.
    ///
    /// # Errors
    ///
    /// If no node of `seeds` answers, or the group could not be made.
    pub async fn group_of(
        node: &Node<E>,
        seeds: &[String],
        repository: &[u8],
        make: bool,
    ) -> Result<Option<u64>, MetaError> {
        let mut last = None;
        for address in seeds {
            let request = pb::GroupRequest {
                repository: repository.to_vec(),
                make,
                ..Default::default()
            };
            let asked = match node.connection(address, None) {
                Ok((connection, config)) => pb::MetaClient::new(connection, config)
                    .group_with_options(request, CallOptions::default().with_timeout(CALL_TIME))
                    .await
                    .map(|answer| answer.into_owned().group),
                Err(error) => {
                    last = Some(format!("{address}: {error}"));
                    continue;
                }
            };
            match asked {
                Ok(0) => return Ok(None),
                Ok(group) => return Ok(Some(group)),
                Err(error) => last = Some(format!("{address}: {error}")),
            }
        }
        Err(MetaError::Internal(format!(
            "no node told the group of the repository: {}",
            last.unwrap_or_else(|| "no node to ask".to_owned())
        )))
    }

    /// The group.
    pub fn group(&self) -> u64 {
        self.inner.shared.group
    }

    /// The leader of the group the client last heard of.
    pub fn leader(&self) -> Option<u64> {
        self.inner.shared.view().leader
    }
}

impl<E: Env> Shared<E> {
    fn view(&self) -> View {
        self.view
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Notes that the client saw the revision `revision`.
    fn saw(&self, revision: u64) {
        self.floor.fetch_max(revision, Ordering::SeqCst);
    }

    /// Notes that `leader` leads the group, if an answer named one.
    fn heard(&self, leader: Option<&pb::Leader>) {
        let Some(leader) = leader else {
            return;
        };
        let Some(node) = convert::node_of(&leader.node) else {
            return;
        };
        let mut view = self.view.lock().unwrap_or_else(PoisonError::into_inner);
        view.leader = Some(node);
        if !leader.address.is_empty() {
            view.replicas.insert(node, leader.address.clone());
        }
    }

    /// Learns the group's replicas and leader from the first node of `addresses` that runs
    /// it and knows its members: a replica that joined the group holds no membership until
    /// its leader sends it the log.
    async fn learn(&self, addresses: &[String]) -> Result<(), MetaError> {
        let mut last = None;
        for address in addresses {
            let request = pb::StatusRequest {
                groups: vec![self.group],
                ..Default::default()
            };
            let asked = match self.client(address, None) {
                Ok(client) => client
                    .status_with_options(request, CallOptions::default().with_timeout(TRY_TIME))
                    .await
                    .map(connectrpc::UnaryResponse::into_owned),
                Err(error) => Err(error),
            };
            match asked {
                Ok(answer) => {
                    let Some(status) = answer.groups.into_iter().find(|s| s.group == self.group)
                    else {
                        last = Some(format!(
                            "{address} runs no replica of the group {}",
                            self.group
                        ));
                        continue;
                    };
                    let replicas: BTreeMap<u64, String> = status
                        .nodes
                        .iter()
                        .filter_map(|n| Some((convert::node_of(&n.node)?, n.address.clone())))
                        .filter(|(_, address)| !address.is_empty())
                        .collect();
                    if replicas.is_empty() {
                        last = Some(format!(
                            "{address} knows no member of the group {} yet",
                            self.group
                        ));
                        continue;
                    }
                    let mut view = self.view.lock().unwrap_or_else(PoisonError::into_inner);
                    view.replicas = replicas;
                    view.leader = convert::node_of(&status.leader);
                    return Ok(());
                }
                Err(error) => last = Some(format!("{address}: {error}")),
            }
        }
        Err(MetaError::Internal(format!(
            "no node knows the group {}: {}",
            self.group,
            last.unwrap_or_else(|| "no node to ask".to_owned())
        )))
    }

    /// Learns the group's replicas again, from those the client knows, then from the nodes
    /// it learned them from first.
    async fn relearn(&self) {
        let known: Vec<String> = self.view().replicas.into_values().collect();
        let seeds = self.seeds.iter().filter(|seed| !known.contains(seed));
        let asked: Vec<String> = known.iter().chain(seeds).cloned().collect();
        let _ = self.learn(&asked).await;
    }

    /// The client of the node at `address`; if `expect` is given, the node there must be
    /// it.
    fn client(
        &self,
        address: &str,
        expect: Option<u64>,
    ) -> Result<pb::MetaClient<SharedHttp2Connection>, ConnectError> {
        let mut clients = self.clients.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(client) = clients.get(address) {
            return Ok(client.clone());
        }
        let (connection, config) = self
            .node
            .connection(address, expect.and_then(NodeId::new))
            .map_err(|error| ConnectError::invalid_argument(error.to_string()))?;
        let client = pb::MetaClient::new(connection, config);
        clients.insert(address.to_owned(), client.clone());
        Ok(client)
    }

    /// The node the next try goes to: the leader if `leader` and it is known, else each
    /// replica in turn.
    fn target(&self, leader: bool) -> Option<(u64, String)> {
        let view = self.view();
        if leader
            && let Some(node) = view.leader
            && let Some(address) = view.replicas.get(&node)
        {
            return Some((node, address.clone()));
        }
        if view.replicas.is_empty() {
            return None;
        }
        let turn = self.turn.fetch_add(1, Ordering::Relaxed) % view.replicas.len();
        view.replicas
            .iter()
            .nth(turn)
            .map(|(&node, address)| (node, address.clone()))
    }

    /// Applies `txn` through the group's leader: see [`RemoteMeta`].
    async fn write(&self, txn: Txn) -> Result<Outcome, MetaError> {
        let request = convert::txn_request(self.group, &txn);
        let deadline = Instant::now() + CALL_TIME;
        loop {
            let Some((node, address)) = self.target(true) else {
                self.relearn().await;
                return Err(MetaError::Internal(
                    "no replica of the group is known".to_owned(),
                ));
            };
            let tried = match self.client(&address, Some(node)) {
                Ok(client) => client
                    .txn_with_options(
                        request.clone(),
                        CallOptions::default().with_timeout(TRY_TIME),
                    )
                    .await
                    .map(connectrpc::UnaryResponse::into_owned),
                Err(error) => Err(error),
            };
            let error = match tried {
                Ok(answer) => {
                    self.heard(answer.leader.as_option());
                    return match convert::answer(answer.outcome) {
                        Ok(Ok(outcome)) => {
                            if let Outcome::Committed { revision } = outcome {
                                self.saw(revision);
                            }
                            Ok(outcome)
                        }
                        Ok(Err(why)) => Err(MetaError::Invalid(why)),
                        Err(error) => Err(unknown(&error)),
                    };
                }
                Err(error) => error,
            };
            // Only a try that no node took is made again.
            let untaken = never_sent(&error)
                || matches!(error.code, ErrorCode::Aborted | ErrorCode::NotFound);
            if !untaken {
                return Err(unknown(&error));
            }
            self.view
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .leader = None;
            if Instant::now() + PAUSE >= deadline {
                return Err(MetaError::Internal(format!(
                    "no leader took the transaction in time, nothing is applied: {error}"
                )));
            }
            tokio::time::sleep(PAUSE).await;
            self.relearn().await;
        }
    }

    /// Asks `call` of the leader, or of the replicas in turn if `leader` is false, until
    /// one answers or the client's time runs out.
    async fn read<T, F, Fut>(&self, leader: bool, call: F) -> Result<T, MetaError>
    where
        F: Fn(pb::MetaClient<SharedHttp2Connection>) -> Fut,
        Fut: Future<Output = Result<T, ConnectError>>,
    {
        let deadline = Instant::now() + CALL_TIME;
        loop {
            let error = match self.target(leader) {
                Some((node, address)) => match self.client(&address, Some(node)) {
                    Ok(client) => match call(client).await {
                        Ok(answer) => return Ok(answer),
                        Err(error) => error,
                    },
                    Err(error) => error,
                },
                None => ConnectError::unavailable("no replica of the group is known"),
            };
            if matches!(
                error.code,
                ErrorCode::PermissionDenied
                    | ErrorCode::Unauthenticated
                    | ErrorCode::InvalidArgument
            ) || Instant::now() + PAUSE >= deadline
            {
                return Err(MetaError::Internal(format!(
                    "a read of the group failed: {error}"
                )));
            }
            self.view
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .leader = None;
            tokio::time::sleep(PAUSE).await;
            self.relearn().await;
        }
    }

    /// A linearizable read of `keys`.
    async fn get(&self, keys: Vec<Key>) -> Result<Read<Vec<Option<Entry>>>, MetaError> {
        let request = pb::GetRequest {
            group: self.group,
            keys,
            consistency: pb::Consistency::Linearizable.into(),
            ..Default::default()
        };
        let answer = self
            .read(true, |client| {
                let request = request.clone();
                async move {
                    client
                        .get_with_options(request, CallOptions::default().with_timeout(TRY_TIME))
                        .await
                        .map(connectrpc::UnaryResponse::into_owned)
                }
            })
            .await?;
        self.heard(answer.leader.as_option());
        self.saw(answer.revision);
        let value = answer
            .found
            .iter()
            .map(|found| found.entry.as_option().map(convert::entry_of))
            .collect();
        Ok(Read {
            revision: answer.revision,
            value,
        })
    }

    /// A stale read of the first `limit` keys of `range`, at the revision the client saw
    /// at least, at the next replica in turn.
    async fn scan(
        &self,
        range: &KeyRange,
        limit: usize,
    ) -> Result<Read<Vec<(Key, Entry)>>, MetaError> {
        if limit == 0 {
            // What a store answers: nothing, at its revision.
            let read = self.get(Vec::new()).await?;
            return Ok(Read {
                revision: read.revision,
                value: Vec::new(),
            });
        }
        let request = pb::ScanRequest {
            group: self.group,
            range: Some(convert::range(range)).into(),
            limit: u32::try_from(limit).unwrap_or(0),
            consistency: pb::Consistency::Stale.into(),
            min_revision: self.floor.load(Ordering::SeqCst),
            ..Default::default()
        };
        let answer = self
            .read(false, |client| {
                let request = request.clone();
                async move {
                    client
                        .scan_with_options(request, CallOptions::default().with_timeout(TRY_TIME))
                        .await
                        .map(connectrpc::UnaryResponse::into_owned)
                }
            })
            .await?;
        self.saw(answer.revision);
        let value = answer
            .entries
            .iter()
            .map(|entry| {
                let found = entry.entry.as_option().map_or(
                    Entry {
                        value: Vec::new(),
                        version: 0,
                    },
                    convert::entry_of,
                );
                (entry.key.clone(), found)
            })
            .collect();
        Ok(Read {
            revision: answer.revision,
            value,
        })
    }
}

/// The failure of a transaction whose outcome is unknown: it may be applied, once.
fn unknown(error: &ConnectError) -> MetaError {
    MetaError::Internal(format!(
        "the transaction may be applied, once: {}",
        error.message.as_deref().unwrap_or(error.code.as_str())
    ))
}

impl<E: Env> MetaBackend for RemoteMeta<E> {
    /// Sends `txn` after the transactions of the calls before, once each is answered: see
    /// [`RemoteMeta`].
    fn txn(&self, txn: Txn) -> impl Future<Output = Result<Outcome, MetaError>> + Send {
        let (answer, answered) = oneshot::channel();
        let sent = self.inner.queue.send((txn, answer));
        async move {
            sent.map_err(|_| MetaError::Closed)?;
            answered.await.map_err(|_| MetaError::Closed)?
        }
    }

    /// A linearizable read, at the leader.
    fn get(
        &self,
        key: &[u8],
    ) -> impl Future<Output = Result<Read<Option<Entry>>, MetaError>> + Send {
        let (shared, key) = (Arc::clone(&self.inner.shared), key.to_vec());
        async move {
            let read = shared.get(vec![key]).await?;
            Ok(Read {
                revision: read.revision,
                value: read.value.into_iter().next().flatten(),
            })
        }
    }

    /// A linearizable read of many keys, at the leader, from one revision.
    fn get_many(
        &self,
        keys: Vec<Key>,
    ) -> impl Future<Output = Result<Read<Vec<Option<Entry>>>, MetaError>> + Send {
        let shared = Arc::clone(&self.inner.shared);
        async move { shared.get(keys).await }
    }

    /// A stale read, at the next replica in turn, that sees every write of this client and
    /// never goes back.
    fn scan(
        &self,
        range: KeyRange,
        limit: usize,
    ) -> impl Future<Output = Result<Read<Vec<(Key, Entry)>>, MetaError>> + Send {
        let shared = Arc::clone(&self.inner.shared);
        async move { shared.scan(&range, limit).await }
    }
}
