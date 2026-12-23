//! The service of objects of the daemon: what its cache holds, served from there; what it
//! lacks, fetched from the server with the caller's token, checked, kept, and served.
//!
//! - **`Get`**: each id the cache lacks joins the flight it is in, or a new flight of the
//!   call's own ([`crate::flight`]); the answer gives every id in the order asked.
//! - **`Expand`**: an expansion the cache holds whole — one it relayed before, to its end —
//!   is read from the cache. Any other is relayed from the server, its frames kept as they
//!   pass, and marked whole at its end; calls of the same expansion meanwhile wait for its
//!   end, then read it from the cache.
//! - **`Has`** and **`Put`** go to the server.
//!
//! Before a call reads anything the daemon holds, its token must be trusted for the
//! repository ([`crate::trust`]): if it is not, the daemon asks the server which of the
//! objects it holds, with that token, and the server's refusal is the call's. What the
//! server says it lacks is named missing, whatever the cache holds.

use std::sync::Arc;

use connectrpc::{
    ConnectError, RequestContext, Response, ServiceRequest, ServiceResult, ServiceStream,
};
use futures_util::stream::{self, Stream, StreamExt};
use tokio::sync::{mpsc, oneshot};
use urd_auth::Token;
use urd_engine::{Error, Transport, TransportKind};
use urd_env::Env;
use urd_proto::objects::v1 as po;
use urd_rpc::{MAX_OBJECT_IDS, ObjectStore, ObjectsError, PART_BYTES};
use urd_store::ObjectBackend;
use urd_types::Hash;
use urd_types::id::TreeId;

use crate::Shared;
use crate::flight::{ExpandKey, Failed, Failure, Landed};
use crate::gate::Caller;
use crate::origin::Origin;
use crate::trust;

/// How many objects the cache reads at once for an answer.
const READS: usize = 16;

/// The prefix of the records that mark an expansion the cache holds whole.
const EXPANDED_RECORD: &[u8] = b"urd-node/expanded/";

/// The service of objects of the daemon.
pub(crate) struct NodeObjects<E: Env> {
    pub(crate) shared: Arc<Shared<E>>,
}

#[allow(
    refining_impl_trait,
    reason = "each answer is of the call's own message"
)]
impl<E: Env> po::Objects for NodeObjects<E> {
    async fn get(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, po::GetRequest>,
    ) -> ServiceResult<ServiceStream<po::Frames>> {
        let caller = Caller::<E>::of(&ctx)?;
        let repo = repo_of(&ctx)?;
        let ids = asked(request.ids.iter().copied(), true)?;
        let held = authorize(&self.shared, &caller, &repo, &ids).await?;
        let origin = Arc::clone(&caller.origin);
        // What the cache holds, and what it lacks; of what the server lacks, nothing.
        let cached: Vec<bool> = stream::iter(ids.iter().copied())
            .map(|id| {
                let cache = origin.cache.clone();
                async move { cache.has(id).await.unwrap_or(false) }
            })
            .buffered(READS)
            .collect()
            .await;
        let mut coming = Vec::with_capacity(ids.len());
        let mut lacking = Vec::new();
        for (index, (id, cached)) in ids.iter().zip(cached).enumerate() {
            if held.as_ref().is_some_and(|held| !held[index]) {
                coming.push((*id, Coming::Missing));
            } else if cached {
                coming.push((*id, Coming::Cached));
            } else {
                coming.push((*id, Coming::Lacking));
                lacking.push(*id);
            }
        }
        let joined = origin.flights.join(&lacking);
        if let Some((number, flown)) = joined.flight {
            tokio::spawn(fly(
                Arc::clone(&self.shared),
                Arc::clone(&origin),
                repo,
                caller.token.clone(),
                number,
                flown,
            ));
        }
        let mut waits = joined.waits.into_iter();
        let coming: Vec<(Hash, Coming)> = coming
            .into_iter()
            .map(|(id, coming)| match coming {
                Coming::Lacking => {
                    // Each id lacking was joined, in order.
                    let wait = waits.next().map(|(_, wait)| wait);
                    (id, wait.map_or(Coming::Missing, Coming::Waiting))
                }
                other => (id, other),
            })
            .collect();
        let reads = stream::iter(coming)
            .map(move |(id, coming)| {
                let cache = origin.cache.clone();
                async move { (id, coming.read(id, &cache).await) }
            })
            .buffered(READS)
            .map(|(id, read)| read.map(|frame| (id, frame)));
        Response::ok(Box::pin(parts(Box::pin(reads))) as ServiceStream<po::Frames>)
    }

    async fn expand(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, po::ExpandRequest>,
    ) -> ServiceResult<ServiceStream<po::Frames>> {
        let caller = Caller::<E>::of(&ctx)?;
        let repo = repo_of(&ctx)?;
        let root = hash(request.root, "root")?;
        let key: ExpandKey = (root, request.depth, request.contents_up_to);
        let held = authorize(&self.shared, &caller, &repo, &[root]).await?;
        if held.is_some_and(|held| !held[0]) {
            let part = po::Frames {
                missing: vec![root.as_bytes().to_vec()],
                ..Default::default()
            };
            return Response::ok(Box::pin(stream::iter([Ok(part)])) as ServiceStream<po::Frames>);
        }
        let origin = Arc::clone(&caller.origin);
        if whole(&origin, key).await {
            return urd_rpc::expanded(ObjectStore::new(origin.cache.clone()), root, key.1, key.2)
                .await;
        }
        if let Some(wait) = origin.expansions.join(key) {
            return match wait.await {
                Ok(Ok(())) => {
                    urd_rpc::expanded(ObjectStore::new(origin.cache.clone()), root, key.1, key.2)
                        .await
                }
                Ok(Err(failure)) => Err(failed(&failure)),
                Err(_) => Err(ConnectError::unavailable("the expansion upstream stopped")),
            };
        }
        // This call flies the expansion: unless one just ended, whole.
        if whole(&origin, key).await {
            origin.expansions.end(key, &Ok(()));
            return urd_rpc::expanded(ObjectStore::new(origin.cache.clone()), root, key.1, key.2)
                .await;
        }
        let (sender, receiver) = mpsc::channel(2);
        tokio::spawn(relay(
            Arc::clone(&self.shared),
            origin,
            repo,
            caller.token.clone(),
            key,
            sender,
        ));
        let relayed = stream::unfold(Some(receiver), |state| async move {
            let mut receiver = state?;
            let part: Result<po::Frames, ConnectError> = receiver.recv().await?;
            let failed = part.is_err();
            Some((part, (!failed).then_some(receiver)))
        });
        Response::ok(Box::pin(relayed) as ServiceStream<po::Frames>)
    }

    async fn has(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, po::HasRequest>,
    ) -> ServiceResult<po::HasResponse> {
        let caller = Caller::<E>::of(&ctx)?;
        let repo = repo_of(&ctx)?;
        let ids = asked(request.ids.iter().copied(), false)?;
        let client = caller.origin.client(&repo, caller.token.as_ref())?;
        let found = client.objects().has(&ids).await;
        let found = noted(&self.shared, &repo, &caller, found).map_err(|error| relayed(&error))?;
        let mut held = vec![0_u8; ids.len().div_ceil(8)];
        for (index, found) in found.into_iter().enumerate() {
            if found {
                held[index / 8] |= 1 << (index % 8);
            }
        }
        Response::ok(po::HasResponse {
            held,
            ..Default::default()
        })
    }

    async fn put(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, po::PutRequest>,
    ) -> ServiceResult<po::PutResponse> {
        let caller = Caller::<E>::of(&ctx)?;
        let repo = repo_of(&ctx)?;
        let frames: Vec<Vec<u8>> = request.frames.iter().map(|frame| frame.to_vec()).collect();
        let client = caller.origin.client(&repo, caller.token.as_ref())?;
        let put = client.objects().put(frames).await;
        noted(&self.shared, &repo, &caller, put).map_err(|error| relayed(&error))?;
        Response::ok(po::PutResponse::default())
    }
}

/// What an id of a call of `Get` will be.
enum Coming {
    /// Named missing: the server lacks it.
    Missing,
    /// Read from the cache.
    Cached,
    /// Not in the cache: to be joined to a flight.
    Lacking,
    /// Landed by a flight.
    Waiting(oneshot::Receiver<Landed>),
}

impl Coming {
    /// The frame of `id`, or `None` if the server lacks it.
    async fn read<B: ObjectBackend>(
        self,
        id: Hash,
        cache: &B,
    ) -> Result<Option<Vec<u8>>, ConnectError> {
        match self {
            Self::Missing | Self::Lacking => Ok(None),
            Self::Cached => cache.frame(id).await.map_err(|error| {
                ConnectError::unavailable(format!("the cache failed to read {id}: {error}"))
            }),
            Self::Waiting(wait) => match wait.await {
                Ok(Ok(frame)) => {
                    Ok(frame.map(|frame| Arc::try_unwrap(frame).unwrap_or_else(|f| f.to_vec())))
                }
                Ok(Err(failure)) => Err(failed(&failure)),
                Err(_) => Err(ConnectError::unavailable("the fetch upstream stopped")),
            },
        }
    }
}

/// The name of the repository of the call `ctx`.
fn repo_of(ctx: &RequestContext) -> Result<String, ConnectError> {
    urd_rpc::called_repo(ctx.extensions())
        .map(str::to_owned)
        .ok_or_else(|| ConnectError::not_found("the call names no repository"))
}

/// The id `bytes` gives, as the field `field`.
fn hash(bytes: &[u8], field: &str) -> Result<Hash, ConnectError> {
    <[u8; Hash::LEN]>::try_from(bytes)
        .map(Hash::from_bytes)
        .map_err(|_| {
            ConnectError::invalid_argument(format!(
                "{field}: an id of {} bytes, not {}",
                bytes.len(),
                Hash::LEN
            ))
        })
}

/// The ids of a call, at most [`MAX_OBJECT_IDS`] of them; each once in the order of its
/// first mention if `once`.
fn asked<'a>(
    ids: impl ExactSizeIterator<Item = &'a [u8]>,
    once: bool,
) -> Result<Vec<Hash>, ConnectError> {
    if ids.len() > MAX_OBJECT_IDS {
        return Err(ConnectError::resource_exhausted(format!(
            "{} ids in one call, past the {MAX_OBJECT_IDS} a call names",
            ids.len()
        )));
    }
    let mut all = Vec::with_capacity(ids.len());
    let mut seen = std::collections::BTreeSet::new();
    for id in ids {
        let id = hash(id, "id")?;
        if !once || seen.insert(id) {
            all.push(id);
        }
    }
    Ok(all)
}

/// Whether the caller's token may be served what the daemon holds of `repo`: `None` if it
/// is trusted for it; else which of `ids` the server holds, as it answered the token.
///
/// # Errors
///
/// The server's refusal of the token, or the failure of the call.
async fn authorize<E: Env>(
    shared: &Shared<E>,
    caller: &Caller<E>,
    repo: &str,
    ids: &[Hash],
) -> Result<Option<Vec<bool>>, ConnectError> {
    if shared.trust.trusted(repo, caller.key()) {
        return Ok(None);
    }
    let client = caller.origin.client(repo, caller.token.as_ref())?;
    let held = client.objects().has(ids).await;
    noted(shared, repo, caller, held)
        .map(Some)
        .map_err(|error| relayed(&error))
}

/// `result`, the answer of the server to a call with the caller's token, noted in the
/// daemon's trust: an answer is the server's acceptance of the token for `repo`, a refusal
/// of the token forgets it.
fn noted<E: Env, T>(
    shared: &Shared<E>,
    repo: &str,
    caller: &Caller<E>,
    result: Result<T, ObjectsError>,
) -> Result<T, ObjectsError> {
    note(shared, repo, caller.key(), result.as_ref().err());
    result
}

/// Notes in the trust of the daemon the answer of the server to a call with the token
/// `key`: `failure` if it failed.
fn note<E: Env>(
    shared: &Shared<E>,
    repo: &str,
    key: trust::TokenKey,
    failure: Option<&ObjectsError>,
) {
    match failure {
        None => shared.trust.accept(repo, key),
        Some(ObjectsError::Remote(error)) if refusal(error) => shared.trust.refuse(repo, key),
        Some(_) => {}
    }
}

/// Whether `error` is the server's refusal of a token, for its repository.
pub(crate) fn refusal(error: &Error) -> bool {
    matches!(
        error,
        Error::Transport(Transport {
            kind: TransportKind::Unauthenticated | TransportKind::Denied,
            ..
        })
    )
}

/// What the daemon answers for a call to the server that failed with `error`.
fn relayed(error: &ObjectsError) -> ConnectError {
    match error {
        ObjectsError::Remote(error) => urd_rpc::connect_error(error),
        ObjectsError::BadAnswer(bad) => {
            ConnectError::unavailable(format!("the server behind gave a wrong answer: {bad}"))
        }
        other => ConnectError::unavailable(format!("the server behind failed: {other}")),
    }
}

/// What the daemon answers for a call that waited for a flight that failed.
fn failed(failure: &Failed) -> ConnectError {
    if failure.exhausted {
        return ConnectError::resource_exhausted(failure.error.to_string());
    }
    relayed(&failure.error)
}

/// A failure of a flight upstream.
fn failure(error: ObjectsError, exhausted: bool) -> Failure {
    Arc::new(Failed { error, exhausted })
}

/// Flies the flight `number` of `ids`, for the repository `repo` of the server of `origin`,
/// with `token`: gets them upstream, keeps each in the cache, then lands it.
async fn fly<E: Env>(
    shared: Arc<Shared<E>>,
    origin: Arc<Origin<E>>,
    repo: String,
    token: Option<Token>,
    number: u64,
    ids: Vec<Hash>,
) {
    // What a flight that ended since put in the cache is not asked again.
    let mut asked = Vec::with_capacity(ids.len());
    for id in ids {
        match origin.cache.frame(id).await {
            Ok(Some(frame)) => origin.flights.land(number, id, &Ok(Some(Arc::new(frame)))),
            _ => asked.push(id),
        }
    }
    if asked.is_empty() {
        return;
    }
    let key = trust::key(token.as_ref());
    let client = match origin.client(&repo, token.as_ref()) {
        Ok(client) => client.objects(),
        Err(error) => {
            let error = Error::Transport(Transport {
                kind: TransportKind::Rejected,
                detail: error.to_string(),
            });
            origin
                .flights
                .end(number, &asked, &failure(ObjectsError::Remote(error), false));
            return;
        }
    };
    let mut answer = match client.get(&asked).await {
        Ok(answer) => {
            note(&shared, &repo, key, None);
            answer
        }
        Err(error) => {
            note(&shared, &repo, key, Some(&error));
            origin.flights.end(number, &asked, &failure(error, false));
            return;
        }
    };
    loop {
        match answer.next().await {
            Ok(Some(part)) => {
                let landed: Vec<(Hash, Vec<u8>)> = part
                    .objects
                    .iter()
                    .map(|object| (object.id, object.frame.clone()))
                    .collect();
                futures_util::future::join_all(
                    part.objects.into_iter().map(|object| {
                        origin.keep(object.ty, object.id, object.bytes, object.frame)
                    }),
                )
                .await;
                for (id, frame) in landed {
                    origin.flights.land(number, id, &Ok(Some(Arc::new(frame))));
                }
                for id in part.missing {
                    origin.flights.land(number, id, &Ok(None));
                }
            }
            Ok(None) => break,
            Err(error) => {
                tracing::warn!(origin = %origin.name, %repo, %error, "a fetch upstream failed");
                origin.flights.end(number, &asked, &failure(error, false));
                return;
            }
        }
    }
    // The answer gave each id, or named it missing: nothing is left, but nothing waits
    // forever either.
    let left = failure(ObjectsError::Missing(asked.clone()), false);
    origin.flights.end(number, &asked, &left);
}

/// The key of the record that marks the expansion `key` whole in the cache.
fn expanded_key((root, depth, up_to): ExpandKey) -> Vec<u8> {
    let mut record = EXPANDED_RECORD.to_vec();
    record.extend_from_slice(root.as_bytes());
    match depth {
        None => record.push(0),
        Some(depth) => {
            record.push(1);
            record.extend_from_slice(&depth.to_be_bytes());
        }
    }
    match up_to {
        None => record.push(0),
        Some(up_to) => {
            record.push(1);
            record.extend_from_slice(&up_to.to_be_bytes());
        }
    }
    record
}

/// Whether the cache holds the expansion `key` whole: it, or an expansion of every tree
/// under its root, if it asks for no contents.
async fn whole<E: Env>(origin: &Origin<E>, key: ExpandKey) -> bool {
    let (root, depth, up_to) = key;
    let mut keys = vec![expanded_key(key)];
    if depth.is_some() && up_to.is_none() {
        keys.push(expanded_key((root, None, None)));
    }
    for key in keys {
        if matches!(origin.cache.record(&key).await, Ok(Some(_))) {
            return true;
        }
    }
    false
}

/// Relays the expansion `key` of the repository `repo` of the server of `origin`, with
/// `token`, to `sender` as it comes, keeping each object; marks it whole at its end, and
/// ends it for the calls that waited.
async fn relay<E: Env>(
    shared: Arc<Shared<E>>,
    origin: Arc<Origin<E>>,
    repo: String,
    token: Option<Token>,
    key: ExpandKey,
    sender: mpsc::Sender<Result<po::Frames, ConnectError>>,
) {
    let expanded = relayed_expansion(&shared, &origin, &repo, token.as_ref(), key, &sender).await;
    if let Err(failure) = &expanded {
        // The caller is told, if it still listens.
        let _ = sender.send(Err(failed(failure))).await;
    }
    origin.expansions.end(key, &expanded);
}

/// The relay of [`relay`], to its end.
async fn relayed_expansion<E: Env>(
    shared: &Shared<E>,
    origin: &Origin<E>,
    repo: &str,
    token: Option<&Token>,
    key: ExpandKey,
    sender: &mpsc::Sender<Result<po::Frames, ConnectError>>,
) -> Result<(), Failure> {
    let (root, depth, up_to) = key;
    let tokens = trust::key(token);
    let client = origin
        .client(repo, token)
        .map_err(|error| {
            failure(
                ObjectsError::Remote(Error::Transport(Transport {
                    kind: TransportKind::Rejected,
                    detail: error.to_string(),
                })),
                false,
            )
        })?
        .objects();
    let mut answer = match client.expand(TreeId::from_hash(root), depth, up_to).await {
        Ok(answer) => {
            note(shared, repo, tokens, None);
            answer
        }
        Err(error) => {
            note(shared, repo, tokens, Some(&error));
            return Err(failure(error, false));
        }
    };
    let mut listening = true;
    loop {
        let part = match answer.next().await {
            Ok(Some(part)) => part,
            Ok(None) => break,
            Err(error) => {
                let exhausted = answer.exhausted();
                if !exhausted {
                    tracing::warn!(origin = %origin.name, %repo, %error, "an expansion upstream failed");
                }
                return Err(failure(error, exhausted));
            }
        };
        let message = po::Frames {
            frames: part
                .objects
                .iter()
                .map(|object| object.frame.clone())
                .collect(),
            missing: part
                .missing
                .iter()
                .map(|id| id.as_bytes().to_vec())
                .collect(),
            ..Default::default()
        };
        let keep = futures_util::future::join_all(
            part.objects
                .into_iter()
                .map(|object| origin.keep(object.ty, object.id, object.bytes, object.frame)),
        );
        let send = async {
            if listening && sender.send(Ok(message)).await.is_err() {
                // The caller went away: the expansion goes on for the cache, and for the
                // calls that wait for it.
                listening = false;
            }
        };
        futures_util::future::join(keep, send).await;
    }
    let marked = origin.cache.set_record(expanded_key(key), vec![1]).await;
    origin.wrote();
    if let Err(error) = marked {
        tracing::warn!(origin = %origin.name, %error, "the cache did not mark an expansion");
    }
    Ok(())
}

/// The frames of `reads`, in parts of about [`PART_BYTES`], with the ids the server lacks;
/// the first failure ends the answer.
fn parts<S>(reads: S) -> impl Stream<Item = Result<po::Frames, ConnectError>> + Send
where
    S: Stream<Item = Result<(Hash, Option<Vec<u8>>), ConnectError>> + Send + Unpin,
{
    stream::unfold(Some(reads), |state| async move {
        let mut reads = state?;
        let mut part = po::Frames::default();
        let mut bytes = 0;
        loop {
            match reads.next().await {
                None if part.frames.is_empty() && part.missing.is_empty() => return None,
                None => return Some((Ok(part), None)),
                Some(Ok((id, None))) => part.missing.push(id.as_bytes().to_vec()),
                Some(Ok((_, Some(frame)))) => {
                    bytes += frame.len();
                    part.frames.push(frame);
                    if bytes >= PART_BYTES {
                        return Some((Ok(part), Some(reads)));
                    }
                }
                Some(Err(error)) => return Some((Err(error), None)),
            }
        }
    })
}
