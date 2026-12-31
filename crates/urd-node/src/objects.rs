//! The service of objects of the daemon: what its cache holds, served from there; what it
//! lacks, fetched from the server with the caller's token, checked, kept, and served.
//!
//! - **`Get`**: each id the cache lacks joins the flight it is in, or a new flight of the
//!   call's own ([`crate::flight`]); the answer gives every id in the order asked.
//! - **`Expand`**: an expansion the cache holds whole — one it relayed before, to its end,
//!   with nothing named missing and every frame kept — is read from the cache. Any other is
//!   relayed from the server, its frames kept as they pass, and marked whole at its end if
//!   it was whole: one the server named parts of missing is relayed again the next time, as
//!   the server may have gained them since. Calls of the same expansion meanwhile wait for
//!   its end, then read it from the cache.
//! - **`Has`** and **`Put`** go to the server.
//!
//! Each repository has a cache of its own ([`crate::origin`]), which keeps objects in the
//! namespace a call names, as the server does. An expansion that lists regions is relayed
//! from the server each time, its objects kept as they pass: the daemon does not know which
//! paths are in which region, and so can't answer it from its cache.
//!
//! Before a call reads anything the daemon holds, its token must be trusted for the
//! namespace of the repository ([`crate::trust`]): if it is not, the daemon asks the server
//! which of the objects it holds there, with that token, and the server's refusal is the
//! call's. What the server says it lacks is named missing, whatever the cache holds.

use std::sync::Arc;

use connectrpc::{
    ConnectError, RequestContext, Response, ServiceRequest, ServiceResult, ServiceStream,
};
use futures_util::stream::{self, Stream, StreamExt};
use tokio::sync::{mpsc, oneshot};
use urd_auth::Token;
use urd_engine::{Error, Refusal, Transport, TransportKind, WorkspaceName};
use urd_env::Env;
use urd_proto::objects::v1 as po;
use urd_rpc::{MAX_OBJECT_IDS, ObjectStore, ObjectsError, PART_BYTES};
use urd_store::{Namespace, ObjectBackend, RegionId};
use urd_types::Hash;
use urd_types::id::TreeId;

use crate::Shared;
use crate::flight::{ExpandKey, Failed, Failure, Landed};
use crate::gate::Caller;
use crate::origin::{Origin, RepoCache};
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
        let ns = namespace(request.region)?;
        let ids = asked(request.ids.iter().copied(), true)?;
        let held = authorize(&self.shared, &caller, &repo, &ns, &ids).await?;
        let cache = caller.origin.cache(&repo).await?;
        // What the cache holds, and what it lacks, all asked at once; of what the server
        // lacks, nothing.
        let cached = holding(&cache, &ns, &ids).await;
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
        let joined = cache.flights.join(&ns, &lacking);
        if let Some((number, flown)) = joined.flight {
            tokio::spawn(fly(
                Arc::clone(&self.shared),
                Arc::clone(&caller.origin),
                Arc::clone(&cache),
                (repo, ns.clone()),
                (caller.token.clone(), caller.workspace.clone()),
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
        let region = region_of(&ns);
        let reads = stream::iter(coming)
            .map(move |(id, coming)| {
                let (store, ns) = (cache.cache.clone(), ns.clone());
                async move { (id, coming.read(&ns, id, &store).await) }
            })
            .buffered(READS)
            .map(|(id, read)| read.map(|frame| (id, frame)));
        Response::ok(Box::pin(parts(Box::pin(reads), region)) as ServiceStream<po::Frames>)
    }

    async fn expand(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, po::ExpandRequest>,
    ) -> ServiceResult<ServiceStream<po::Frames>> {
        let caller = Caller::<E>::of(&ctx)?;
        let repo = repo_of(&ctx)?;
        let root = hash(request.root, "root")?;
        let mut regions = request
            .regions
            .iter()
            .map(|region| region_id(region))
            .collect::<Result<Vec<_>, _>>()?;
        regions.sort();
        regions.dedup();
        let key: ExpandKey = (root, request.depth, request.contents_up_to, regions);
        let held = authorize(&self.shared, &caller, &repo, Namespace::PUBLIC, &[root]).await?;
        if held.is_some_and(|held| !held[0]) {
            let part = po::Frames {
                missing: vec![root.as_bytes().to_vec()],
                ..Default::default()
            };
            return Response::ok(Box::pin(stream::iter([Ok(part)])) as ServiceStream<po::Frames>);
        }
        let cache = caller.origin.cache(&repo).await?;
        let (sender, receiver) = mpsc::channel(2);
        if !key.3.is_empty() {
            // Relayed, as only the server knows the regions of the paths: the server's
            // answer, or its refusal, is the caller's.
            tokio::spawn(relay(
                Arc::clone(&self.shared),
                Arc::clone(&caller.origin),
                cache,
                repo,
                (caller.token.clone(), caller.workspace.clone()),
                key,
                sender,
            ));
            return Response::ok(Box::pin(received(receiver)) as ServiceStream<po::Frames>);
        }
        // The answer holds the cache until it is read to its end, or dropped.
        let from_cache = || async {
            let answer =
                urd_rpc::expanded(ObjectStore::new(cache.cache.clone()), root, key.1, key.2).await;
            let held = Arc::clone(&cache);
            answer.map(|answer| {
                answer.map_body(|body| {
                    Box::pin(body.inspect(move |_| {
                        let _ = &held;
                    })) as ServiceStream<po::Frames>
                })
            })
        };
        if whole(&cache, &key).await {
            return from_cache().await;
        }
        if let Some(wait) = cache.expansions.join(&key) {
            return match wait.await {
                Ok(Ok(())) => from_cache().await,
                Ok(Err(failure)) => Err(failed(&failure)),
                Err(_) => Err(ConnectError::unavailable("the expansion upstream stopped")),
            };
        }
        // This call flies the expansion: unless one just ended, whole.
        if whole(&cache, &key).await {
            cache.expansions.end(&key, &Ok(()));
            return from_cache().await;
        }
        tokio::spawn(relay(
            Arc::clone(&self.shared),
            Arc::clone(&caller.origin),
            Arc::clone(&cache),
            repo,
            (caller.token.clone(), caller.workspace.clone()),
            key,
            sender,
        ));
        Response::ok(Box::pin(received(receiver)) as ServiceStream<po::Frames>)
    }

    async fn has(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, po::HasRequest>,
    ) -> ServiceResult<po::HasResponse> {
        let caller = Caller::<E>::of(&ctx)?;
        let repo = repo_of(&ctx)?;
        let ns = namespace(request.region)?;
        let ids = asked(request.ids.iter().copied(), false)?;
        let client = caller.client(&repo)?;
        let found = client.objects().has_in(&ns, &ids).await;
        let found =
            noted(&self.shared, &repo, &ns, &caller, found).map_err(|error| relayed(&error))?;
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
        let ns = namespace(request.region)?;
        let frames: Vec<Vec<u8>> = request.frames.iter().map(|frame| frame.to_vec()).collect();
        let client = caller.client(&repo)?;
        let put = client.objects().put_in(&ns, frames).await;
        // A put the server took trusts the token for nothing: only its refusal is noted.
        if let Err(error) = &put {
            note(&self.shared, &repo, &ns, caller.key(), Some(error));
        }
        put.map_err(|error| relayed(&error))?;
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
    /// The frame of `id`, in the namespace `ns`, or `None` if the server lacks it there.
    async fn read<B: ObjectBackend>(
        self,
        ns: &Namespace,
        id: Hash,
        cache: &B,
    ) -> Result<Option<Vec<u8>>, ConnectError> {
        match self {
            Self::Missing | Self::Lacking => Ok(None),
            Self::Cached => cache.frame_in(ns, id).await.map_err(|error| {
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

/// The namespace a call names with `region`: the public one for `None`.
fn namespace(region: Option<&str>) -> Result<Namespace, ConnectError> {
    region.map(region_id).transpose().map(Namespace::of)
}

/// The id of the region a call names.
fn region_id(region: &str) -> Result<RegionId, ConnectError> {
    RegionId::new(region)
        .map_err(|why| ConnectError::invalid_argument(format!("region {region:?}: {why}")))
}

/// What a part of an answer in the namespace `ns` says of it.
fn region_of(ns: &Namespace) -> Option<String> {
    ns.region().map(|region| region.as_str().to_owned())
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

/// Whether the caller's token may be served what the daemon holds in the namespace `ns` of
/// `repo`: `None` if it is trusted there; else which of `ids` the server holds there, as it
/// answered the token.
///
/// # Errors
///
/// The server's refusal of the token, or of the call, or the failure of the call.
async fn authorize<E: Env>(
    shared: &Shared<E>,
    caller: &Caller<E>,
    repo: &str,
    ns: &Namespace,
    ids: &[Hash],
) -> Result<Option<Vec<bool>>, ConnectError> {
    let upstream = (caller.token.as_ref(), caller.workspace.as_ref());
    authorize_token(shared, &caller.origin, upstream, repo, ns, ids).await
}

/// [`authorize`], for `token` and the server of `origin`: for a call of the daemon's own,
/// as a mount's fetch.
pub(crate) async fn authorize_token<E: Env>(
    shared: &Shared<E>,
    origin: &Origin<E>,
    (token, workspace): (Option<&Token>, Option<&WorkspaceName>),
    repo: &str,
    ns: &Namespace,
    ids: &[Hash],
) -> Result<Option<Vec<bool>>, ConnectError> {
    let key = trust::key(token);
    if shared.trust.trusted(repo, ns, key) {
        return Ok(None);
    }
    let client = origin.client_in(repo, token, workspace)?;
    let held = client.objects().has_in(ns, ids).await;
    note(shared, repo, ns, key, held.as_ref().err());
    held.map(Some).map_err(|error| relayed(&error))
}

/// `result`, the answer of the server to a call with the caller's token in the namespace
/// `ns`, noted in the daemon's trust: an answer is the server's acceptance of the token
/// there, a refusal of the token forgets it.
fn noted<E: Env, T>(
    shared: &Shared<E>,
    repo: &str,
    ns: &Namespace,
    caller: &Caller<E>,
    result: Result<T, ObjectsError>,
) -> Result<T, ObjectsError> {
    note(shared, repo, ns, caller.key(), result.as_ref().err());
    result
}

/// Notes in the trust of the daemon the answer of the server to a call with the token
/// `key`, in the namespace `ns`: `failure` if it failed.
fn note<E: Env>(
    shared: &Shared<E>,
    repo: &str,
    ns: &Namespace,
    key: trust::TokenKey,
    failure: Option<&ObjectsError>,
) {
    match failure {
        None => shared.trust.accept(repo, ns, key),
        Some(ObjectsError::Remote(error)) if refusal(error) => shared.trust.refuse(repo, key),
        Some(_) => {}
    }
}

/// Whether `error` is the server's refusal of a token, for its repository, or of its user,
/// for a region it no longer reads. A token that does not read the repository is answered
/// as for a repository that is not there, so that answer is a refusal too.
pub(crate) fn refusal(error: &Error) -> bool {
    matches!(
        error,
        Error::Transport(Transport {
            kind: TransportKind::Unauthenticated
                | TransportKind::Denied
                | TransportKind::NoRepository,
            ..
        }) | Error::Refused(Refusal::NotReader { .. })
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

/// Whether the cache holds each of `ids` in the namespace `ns`, asked at once: a failure
/// to read the cache holds nothing.
async fn holding<E: Env>(cache: &RepoCache<E>, ns: &Namespace, ids: &[Hash]) -> Vec<bool> {
    match cache.cache.has_many_in(ns, ids).await {
        Ok(held) if held.len() == ids.len() => held,
        _ => vec![false; ids.len()],
    }
}

/// A failure of a flight upstream.
fn failure(error: ObjectsError, exhausted: bool) -> Failure {
    Arc::new(Failed { error, exhausted })
}

/// Flies the flight `number` of `ids`, in the namespace `ns` of the repository `repo` of the
/// server of `origin`, whose cache is `cache`, with `token`: gets them upstream, keeps each
/// in the cache, then lands it.
pub(crate) async fn fly<E: Env>(
    shared: Arc<Shared<E>>,
    origin: Arc<Origin<E>>,
    cache: Arc<RepoCache<E>>,
    (repo, ns): (String, Namespace),
    (token, workspace): (Option<Token>, Option<WorkspaceName>),
    number: u64,
    ids: Vec<Hash>,
) {
    let flights = &cache.flights;
    // What a flight that ended since put in the cache is not asked again.
    let held = holding(&cache, &ns, &ids).await;
    let mut asked = Vec::with_capacity(ids.len());
    for (id, held) in ids.into_iter().zip(held) {
        let frame = if held {
            cache.cache.frame_in(&ns, id).await
        } else {
            Ok(None)
        };
        match frame {
            Ok(Some(frame)) => flights.land(number, &ns, id, &Ok(Some(Arc::new(frame)))),
            _ => asked.push(id),
        }
    }
    if asked.is_empty() {
        return;
    }
    let key = trust::key(token.as_ref());
    let client = match origin.client_in(&repo, token.as_ref(), workspace.as_ref()) {
        Ok(client) => client.objects(),
        Err(error) => {
            let error = Error::Transport(Transport {
                kind: TransportKind::Rejected,
                detail: error.to_string(),
            });
            flights.end(
                number,
                &ns,
                &asked,
                &failure(ObjectsError::Remote(error), false),
            );
            return;
        }
    };
    let mut answer = match client.get_in(&ns, &asked).await {
        Ok(answer) => {
            note(&shared, &repo, &ns, key, None);
            answer
        }
        Err(error) => {
            note(&shared, &repo, &ns, key, Some(&error));
            flights.end(number, &ns, &asked, &failure(error, false));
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
                futures_util::future::join_all(part.objects.into_iter().map(|object| {
                    cache.keep(&ns, object.ty, object.id, object.bytes, object.frame)
                }))
                .await;
                for (id, frame) in landed {
                    flights.land(number, &ns, id, &Ok(Some(Arc::new(frame))));
                }
                for id in part.missing {
                    flights.land(number, &ns, id, &Ok(None));
                }
            }
            Ok(None) => break,
            Err(error) => {
                tracing::warn!(origin = %origin.name, %repo, %error, "a fetch upstream failed");
                flights.end(number, &ns, &asked, &failure(error, false));
                return;
            }
        }
    }
    // The answer gave each id, or named it missing: nothing is left, but nothing waits
    // forever either.
    let left = failure(ObjectsError::Missing(asked.clone()), false);
    flights.end(number, &ns, &asked, &left);
}

/// The key of the record that marks the expansion `key` whole in the cache: of the public
/// namespace alone, as one that lists regions is never answered from the cache.
fn expanded_key((root, depth, up_to): (Hash, Option<u32>, Option<u64>)) -> Vec<u8> {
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
/// under its root, if it asks for no contents. Never one that lists regions.
async fn whole<E: Env>(cache: &RepoCache<E>, key: &ExpandKey) -> bool {
    let (root, depth, up_to, regions) = key;
    if !regions.is_empty() {
        return false;
    }
    let mut keys = vec![expanded_key((*root, *depth, *up_to))];
    if depth.is_some() && up_to.is_none() {
        keys.push(expanded_key((*root, None, None)));
    }
    for key in keys {
        if matches!(cache.cache.record(&key).await, Ok(Some(_))) {
            return true;
        }
    }
    false
}

/// The parts `receiver` gets, until the first failure.
fn received(
    receiver: mpsc::Receiver<Result<po::Frames, ConnectError>>,
) -> impl Stream<Item = Result<po::Frames, ConnectError>> + Send {
    stream::unfold(Some(receiver), |state| async move {
        let mut receiver = state?;
        let part: Result<po::Frames, ConnectError> = receiver.recv().await?;
        let failed = part.is_err();
        Some((part, (!failed).then_some(receiver)))
    })
}

/// Relays the expansion `key` of the repository `repo` of the server of `origin`, whose
/// cache is `cache`, with `token`, to `sender` as it comes, keeping each object; marks it
/// whole at its end if it was ([`relayed_expansion`]), and ends it for the calls that
/// waited.
async fn relay<E: Env>(
    shared: Arc<Shared<E>>,
    origin: Arc<Origin<E>>,
    cache: Arc<RepoCache<E>>,
    repo: String,
    (token, workspace): (Option<Token>, Option<WorkspaceName>),
    key: ExpandKey,
    sender: mpsc::Sender<Result<po::Frames, ConnectError>>,
) {
    let expanded = relayed_expansion(
        &shared,
        (&origin, &cache),
        &repo,
        (token.as_ref(), workspace.as_ref()),
        &key,
        &sender,
    )
    .await;
    if let Err(failure) = &expanded {
        // The caller is told, if it still listens.
        let _ = sender.send(Err(failed(failure))).await;
    }
    // One that lists regions is never joined.
    if key.3.is_empty() {
        cache.expansions.end(&key, &expanded);
    }
}

/// The relay of [`relay`], to its end. It is marked whole in the cache only if it lists no
/// regions, the server named nothing missing, and the cache kept every object: only then
/// does the cache answer it as the server did. Else the next call relays it again.
async fn relayed_expansion<E: Env>(
    shared: &Shared<E>,
    (origin, cache): (&Origin<E>, &RepoCache<E>),
    repo: &str,
    (token, workspace): (Option<&Token>, Option<&WorkspaceName>),
    key: &ExpandKey,
    sender: &mpsc::Sender<Result<po::Frames, ConnectError>>,
) -> Result<(), Failure> {
    let (root, depth, up_to, regions) = key;
    let (root, depth, up_to) = (*root, *depth, *up_to);
    let tokens = trust::key(token);
    let client = origin
        .client_in(repo, token, workspace)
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
    let namespaces: Vec<Namespace> = std::iter::once(Namespace::Public)
        .chain(regions.iter().cloned().map(Namespace::Region))
        .collect();
    let mut answer = match client
        .expand_in(TreeId::from_hash(root), depth, up_to, regions)
        .await
    {
        Ok(answer) => answer,
        Err(error) => {
            note(shared, repo, Namespace::PUBLIC, tokens, Some(&error));
            return Err(failure(error, false));
        }
    };
    let mut accepted = false;
    let mut listening = true;
    let mut kept_whole = true;
    loop {
        let part = match answer.next().await {
            Ok(Some(part)) => part,
            Ok(None) => break,
            Err(error) => {
                if !accepted {
                    note(shared, repo, Namespace::PUBLIC, tokens, Some(&error));
                }
                let exhausted = answer.exhausted();
                if !exhausted {
                    tracing::warn!(origin = %origin.name, %repo, %error, "an expansion upstream failed");
                }
                return Err(failure(error, exhausted));
            }
        };
        // An answer that starts is the server's acceptance of the token in every
        // namespace the call named.
        if !accepted {
            accepted = true;
            for ns in &namespaces {
                note(shared, repo, ns, tokens, None);
            }
        }
        kept_whole &= part.missing.is_empty();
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
            region: region_of(&part.namespace),
            ..Default::default()
        };
        let ns = part.namespace;
        let keep = futures_util::future::join_all(
            part.objects
                .into_iter()
                .map(|object| cache.keep(&ns, object.ty, object.id, object.bytes, object.frame)),
        );
        let send = async {
            if listening && sender.send(Ok(message)).await.is_err() {
                // The caller went away: the expansion goes on for the cache, and for the
                // calls that wait for it.
                listening = false;
            }
        };
        let (kept, ()) = futures_util::future::join(keep, send).await;
        kept_whole &= kept.into_iter().all(|kept| kept);
    }
    if !accepted {
        for ns in &namespaces {
            note(shared, repo, ns, tokens, None);
        }
    }
    if !regions.is_empty() || !kept_whole {
        return Ok(());
    }
    let marked = cache
        .cache
        .set_record(expanded_key((root, depth, up_to)), vec![1])
        .await;
    cache.wrote();
    if let Err(error) = marked {
        tracing::warn!(origin = %origin.name, %repo, %error, "the cache did not mark an expansion");
    }
    Ok(())
}

/// The frames of `reads`, in parts of about [`PART_BYTES`], with the ids the server lacks;
/// the first failure ends the answer. Each part names `region`, that of the namespace the
/// frames were read from.
fn parts<S>(
    reads: S,
    region: Option<String>,
) -> impl Stream<Item = Result<po::Frames, ConnectError>> + Send
where
    S: Stream<Item = Result<(Hash, Option<Vec<u8>>), ConnectError>> + Send + Unpin,
{
    stream::unfold(Some(reads), move |state| {
        let region = region.clone();
        async move {
            let mut reads = state?;
            let mut part = po::Frames {
                region,
                ..Default::default()
            };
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
        }
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use urd_env::{Listener as _, Net as _, RealEnv};
    use urd_types::frame::{self, Codec, Frame};
    use urd_types::object::ObjectType;

    use super::*;
    use crate::origin::Origins;
    use crate::place::Secret;
    use crate::trust::Trust;

    #[test]
    fn a_repository_not_there_for_the_token_is_a_refusal_of_it() {
        let refused = |kind| {
            refusal(&Error::Transport(Transport {
                kind,
                detail: String::new(),
            }))
        };
        // The server answers a token that does not read the repository as for one that is
        // not there: the daemon trusts it no longer.
        assert!(refused(TransportKind::NoRepository));
        assert!(refused(TransportKind::Denied));
        assert!(refused(TransportKind::Unauthenticated));
        assert!(!refused(TransportKind::Unreachable));
        assert!(!refused(TransportKind::Rejected));
    }

    /// The frame of the contents `bytes`, not compressed.
    fn framed(bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        frame::encode(
            &Frame {
                id: ObjectType::Content.hash(bytes),
                tag: ObjectType::Content.tag(),
                codec: Codec::None,
                raw_len: u32::try_from(bytes.len()).unwrap(),
                payload: bytes,
            },
            &mut out,
        )
        .unwrap();
        out
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_flight_lands_from_the_cache_what_a_flight_that_ended_since_kept_there() {
        let env = RealEnv::new();
        let name = format!("urd-node-fly-{:016x}", env.random_u64().unwrap());
        let dir = std::env::temp_dir().join(name);
        // A server that is not there: a flight that asks it anything fails.
        let port = env.net().bind(0).await.unwrap().local_port().unwrap();
        let shared = Arc::new(Shared {
            env: env.clone(),
            secret: Secret::generate(&env).unwrap(),
            trust: Trust::new(Duration::from_secs(300)),
            origins: Origins::new(env.clone(), &dir, u64::MAX),
        });
        let origin = shared
            .origins
            .open(&format!("http://127.0.0.1:{port}"))
            .await
            .unwrap();
        let cache = origin.cache("mono").await.unwrap();
        // The call found the cache without the content; another flight kept it there since,
        // and ended; the call's flight starts.
        let bytes = b"kept since".to_vec();
        let id = ObjectType::Content.hash(&bytes);
        let joined = cache.flights.join(Namespace::PUBLIC, &[id]);
        cache
            .keep(
                Namespace::PUBLIC,
                ObjectType::Content,
                id,
                bytes.clone(),
                framed(&bytes),
            )
            .await;
        let (number, flown) = joined.flight.unwrap();
        fly(
            Arc::clone(&shared),
            Arc::clone(&origin),
            Arc::clone(&cache),
            ("mono".to_owned(), Namespace::Public),
            (None, None),
            number,
            flown,
        )
        .await;
        let (_, wait) = joined.waits.into_iter().next().unwrap();
        // A flight that never lands fails here, at once.
        let landed = tokio::time::timeout(Duration::from_secs(10), wait)
            .await
            .expect("the flight lands")
            .unwrap()
            .unwrap()
            .unwrap();
        let (frame, _) = frame::decode(&landed).unwrap();
        assert_eq!(frame.unpack().unwrap().as_ref(), bytes.as_slice());
        drop(cache);
        shared.origins.stop_watches();
        shared.origins.close().await.unwrap();
        crate::place::remove_tree(env.fs(), &dir).unwrap();
    }
}
