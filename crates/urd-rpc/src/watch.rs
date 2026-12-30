//! The watch of refs, `urd.watch.v1.Watch`: the server's side ([`RefFeed`], and the stream
//! of each watch), and the client's ([`RemoteClient::watch_refs`]). The watch of workspaces,
//! in the same service, is [`workspaces`]'s.
//!
//! A watch reads the heads of the refs it names as they are, then gives each move the
//! repository's [`RefFeed`] is told of. It takes the feed's moves **before** it reads the
//! heads, so that no move between the two is lost; a move it then gives that the heads it
//! read hold already, or one older than a move it gave, is left out, so that a watcher sees
//! each ref's versions only go up.
//!
//! A watcher that does not take the moves as fast as they come falls behind by at most
//! [`MOVES_BEHIND`] of them: past that its stream ends with `resource_exhausted`, and it
//! opens another, which reads the heads again. When nothing moves, the stream sends an empty
//! part every [`WATCH_BEAT`], so that a watcher that hears nothing for [`WATCH_SILENCE`]
//! knows that the stream is cut, though no error came.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use connectrpc::client::{ClientTransport, ServerStream, SharedHttp2Connection};
use connectrpc::{
    ConnectError, RequestContext, Response, ServiceRequest, ServiceResult, ServiceStream,
};
use futures_util::stream::{self, Stream};
use tokio::sync::mpsc;
use urd_engine::{
    Approvals, ApproveBy, Approver, AttestationKind, Counting, Error, MAX_ITEMS, MAX_PAGE, Moves,
    Ref, RefName, RefRules, RepoApi, TransportKind,
};
use urd_proto::watch::v1 as pw;
use urd_types::agent::ModelPattern;

use crate::RemoteClient;
use crate::errors::{from_connect, malformed, to_connect, transport};
use crate::server::{Handlers, Resolve};
use crate::wire::{self, Bad, Read};

mod workspaces;

pub use workspaces::{MAX_WATCHED, WorkspaceEvent, WorkspaceFeed, WorkspacePart, WorkspaceWatch};

/// How long a watch's stream stays silent at most: when nothing moves, it sends an empty
/// part this often.
pub const WATCH_BEAT: Duration = Duration::from_secs(15);

/// How long a watcher waits for a part of its stream before it takes the stream as cut:
/// three beats.
pub const WATCH_SILENCE: Duration = Duration::from_secs(45);

/// How many moves a watcher may fall behind the feed before its stream ends.
pub const MOVES_BEHIND: usize = 1024;

/// How many refs a part of the heads holds at most.
const PART_REFS: usize = MAX_PAGE;

/// The moves of the refs of one repository, told by the server as it makes them, for the
/// watches of its refs. Clones share the watchers.
///
/// A server that serves watches gives one per repository through
/// [`Resolve::ref_feed`](crate::Resolve::ref_feed); the server tells it of every ref it
/// makes or moves, and [`close`](Self::close) ends every watch, as at a stop.
#[derive(Clone, Default)]
pub struct RefFeed(Arc<Mutex<Feed>>);

impl fmt::Debug for RefFeed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let feed = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        f.debug_struct("RefFeed")
            .field("watchers", &feed.watchers.len())
            .field("closed", &feed.closed)
            .finish()
    }
}

/// What a feed holds.
#[derive(Default)]
struct Feed {
    watchers: Vec<Watcher>,
    closed: bool,
}

/// A watch the feed sends its moves to.
struct Watcher {
    moves: mpsc::Sender<(RefName, Ref)>,
    /// Set when the watch fell behind, and was dropped from the feed.
    behind: Arc<AtomicBool>,
}

/// The moves a watch takes from its feed.
struct Taken {
    moves: mpsc::Receiver<(RefName, Ref)>,
    behind: Arc<AtomicBool>,
}

impl RefFeed {
    /// A feed with no watcher.
    pub fn new() -> Self {
        Self::default()
    }

    /// Tells every watch that the ref `name` is now `now`. A watch too far behind to take
    /// it is ended.
    pub fn moved(&self, name: &RefName, now: &Ref) {
        let mut feed = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        feed.watchers.retain(
            |watcher| match watcher.moves.try_send((name.clone(), now.clone())) {
                Ok(()) => true,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    watcher.behind.store(true, Ordering::SeqCst);
                    false
                }
                Err(mpsc::error::TrySendError::Closed(_)) => false,
            },
        );
    }

    /// Ends every watch, once it gave the moves it was told; a watch that starts after is
    /// refused with `unavailable`.
    pub fn close(&self) {
        let mut feed = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        feed.closed = true;
        feed.watchers.clear();
    }

    /// How many watches it sends moves to now.
    pub fn watchers(&self) -> usize {
        let mut feed = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        feed.watchers.retain(|watcher| !watcher.moves.is_closed());
        feed.watchers.len()
    }

    /// The moves of a new watch, from now on; `None` once the feed is closed.
    fn take(&self) -> Option<Taken> {
        let mut feed = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if feed.closed {
            return None;
        }
        let (moves, taken) = mpsc::channel(MOVES_BEHIND);
        let behind = Arc::new(AtomicBool::new(false));
        feed.watchers.push(Watcher {
            moves,
            behind: Arc::clone(&behind),
        });
        Some(Taken {
            moves: taken,
            behind,
        })
    }
}

#[allow(
    refining_impl_trait,
    reason = "each answer is of the call's own message"
)]
impl<R: Resolve> pw::Watch for Handlers<R> {
    fn watch_refs(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, pw::WatchRefsRequest>,
    ) -> impl Future<Output = ServiceResult<ServiceStream<pw::RefEvents>>> + Send {
        let answer = (|| {
            let repo = self.repo(&ctx)?;
            let feed = self.ref_feed(&ctx)?;
            let names = watched(request.names.iter().copied())?;
            let taken = feed
                .take()
                .ok_or_else(|| ConnectError::unavailable("the server is stopping"))?;
            let watch = Watch {
                repo,
                names,
                heads: Heads::Start,
                taken,
                given: BTreeMap::new(),
            };
            Response::ok(Box::pin(watch.parts()) as ServiceStream<pw::RefEvents>)
        })();
        std::future::ready(answer)
    }

    fn watch_workspaces(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, pw::WatchWorkspacesRequest>,
    ) -> impl Future<Output = ServiceResult<ServiceStream<pw::WorkspaceEvents>>> + Send {
        std::future::ready(workspaces::start(self, &ctx, &request))
    }
}

/// The names a watch asks for, each once, in the order of their first mention: at most
/// [`MAX_ITEMS`] of them.
fn watched<'a>(
    names: impl ExactSizeIterator<Item = &'a str>,
) -> Result<Vec<RefName>, ConnectError> {
    if names.len() > MAX_ITEMS {
        return Err(to_connect(&Error::Refused(
            urd_engine::Refusal::TooManyItems {
                count: names.len(),
                max: MAX_ITEMS,
            },
        )));
    }
    let mut seen = BTreeSet::new();
    let mut all = Vec::new();
    for name in names {
        let name = wire::ref_name(name, "names")?;
        if seen.insert(name.clone()) {
            all.push(name);
        }
    }
    Ok(all)
}

/// A watch under way: the heads it reads, then the moves it takes.
struct Watch<A> {
    repo: Arc<A>,
    /// The refs watched: none for every ref.
    names: Vec<RefName>,
    heads: Heads,
    taken: Taken,
    /// The version of each ref it gave last.
    given: BTreeMap<RefName, u64>,
}

/// How far a watch read the heads.
enum Heads {
    /// Not yet.
    Start,
    /// The refs after this one, by name, for a watch of every ref; or the names past this
    /// many, for a watch of some.
    After(Option<RefName>, usize),
    /// Every head.
    Done,
}

impl<A: RepoApi + 'static> Watch<A> {
    /// The parts of the watch: the heads, then the moves; ends when the feed closes, or
    /// with `resource_exhausted` once the watch fell behind.
    fn parts(self) -> impl Stream<Item = Result<pw::RefEvents, ConnectError>> + Send {
        stream::unfold(Some(self), |state| async move {
            let mut watch = state?;
            match watch.next_part().await {
                Ok(Some(part)) => Some((Ok(part), Some(watch))),
                Ok(None) => None,
                Err(error) => Some((Err(error), None)),
            }
        })
    }

    /// The next part; `None` at the end.
    async fn next_part(&mut self) -> Result<Option<pw::RefEvents>, ConnectError> {
        match std::mem::replace(&mut self.heads, Heads::Done) {
            Heads::Start => self.heads_part(None, 0).await.map(Some),
            Heads::After(after, at) => self.heads_part(after, at).await.map(Some),
            Heads::Done => self.moves_part().await,
        }
    }

    /// The part of the heads after `after`, or past the `at` first names.
    async fn heads_part(
        &mut self,
        after: Option<RefName>,
        at: usize,
    ) -> Result<pw::RefEvents, ConnectError> {
        let mut part = pw::RefEvents::default();
        let more = if self.names.is_empty() {
            let page = self
                .repo
                .refs(after.as_ref(), PART_REFS)
                .await
                .map_err(|error| to_connect(&error))?;
            let last = page.refs.last().map(|(name, _)| name.clone());
            for (name, now) in page.refs {
                part.refs.push(self.give(&name, Some(&now)));
            }
            match last {
                Some(last) if page.more => Some(Heads::After(Some(last), 0)),
                _ => None,
            }
        } else {
            let end = (at + PART_REFS).min(self.names.len());
            for index in at..end {
                let name = self.names[index].clone();
                let now = self
                    .repo
                    .reference(&name)
                    .await
                    .map_err(|error| to_connect(&error))?;
                part.refs.push(self.give(&name, now.as_ref()));
            }
            (end < self.names.len()).then_some(Heads::After(None, end))
        };
        if let Some(heads) = more {
            self.heads = heads;
        } else {
            self.heads = Heads::Done;
            part.current = true;
        }
        Ok(part)
    }

    /// The next part of moves: those that came, or none after a beat; `None` once the feed
    /// closed.
    async fn moves_part(&mut self) -> Result<Option<pw::RefEvents>, ConnectError> {
        let mut part = pw::RefEvents::default();
        let first = match tokio::time::timeout(WATCH_BEAT, self.taken.moves.recv()).await {
            Err(_) => return Ok(Some(part)),
            Ok(Some(first)) => first,
            Ok(None) if self.taken.behind.load(Ordering::SeqCst) => {
                return Err(ConnectError::resource_exhausted(format!(
                    "the watch fell more than {MOVES_BEHIND} moves behind: watch again"
                )));
            }
            Ok(None) => return Ok(None),
        };
        // What came with it, the last of each ref: at most what a watch may fall behind, so
        // that a ref moving without a pause still gives parts.
        let mut came = BTreeMap::new();
        let mut next = Some(first);
        let mut taken = 0;
        while let Some((name, now)) = next {
            taken += 1;
            let newer = came
                .get(&name)
                .is_none_or(|kept: &Ref| kept.version < now.version);
            if newer {
                came.insert(name, now);
            }
            next = (came.len() < PART_REFS && taken < MOVES_BEHIND)
                .then(|| self.taken.moves.try_recv().ok())
                .flatten();
        }
        for (name, now) in came {
            let wanted = self.names.is_empty() || self.names.contains(&name);
            let newer = self
                .given
                .get(&name)
                .is_none_or(|given| *given < now.version);
            if wanted && newer {
                part.refs.push(self.give(&name, Some(&now)));
            }
        }
        Ok(Some(part))
    }

    /// The ref `name` as `now` says, noted as given.
    fn give(&mut self, name: &RefName, now: Option<&Ref>) -> pw::RefState {
        if let Some(now) = now {
            self.given.insert(name.clone(), now.version);
        }
        state_message(name, now)
    }
}

/// An entry of a rule of who approves, for the wire of the watch.
fn approve_by_message(entry: &ApproveBy) -> pw::ApproveBy {
    pw::ApproveBy {
        user: entry.user.clone(),
        approver: buffa::EnumValue::Known(match entry.approver {
            Approver::Either => pw::Approver::APPROVER_EITHER,
            Approver::Person => pw::Approver::APPROVER_PERSON,
            Approver::Agent => pw::Approver::APPROVER_AGENT,
        }),
        models: entry.models.iter().map(ToString::to_string).collect(),
        ..Default::default()
    }
}

/// An entry of a rule of who approves, from the wire of the watch.
fn approve_by(message: &pw::__buffa::view::ApproveByView<'_>) -> Read<ApproveBy> {
    let approver = match message.approver {
        buffa::EnumValue::Known(pw::Approver::APPROVER_EITHER) => Approver::Either,
        buffa::EnumValue::Known(pw::Approver::APPROVER_PERSON) => Approver::Person,
        buffa::EnumValue::Known(pw::Approver::APPROVER_AGENT) => Approver::Agent,
        buffa::EnumValue::Unknown(value) => {
            return Err(Bad::new(
                "approvals.by.approver",
                format!("unknown value {value}"),
            ));
        }
    };
    Ok(ApproveBy {
        user: message.user.map(str::to_owned),
        approver,
        models: message
            .models
            .iter()
            .map(|text| {
                ModelPattern::new(text).map_err(|error| Bad::new("approvals.by.models", error))
            })
            .collect::<Read<_>>()?,
    })
}

/// The ref `name`, as `now` says, for the wire.
fn state_message(name: &RefName, now: Option<&Ref>) -> pw::RefState {
    let rules = now.map(|now| &now.rules);
    let approvals = rules
        .and_then(|rules| rules.approvals.as_ref())
        .map(|approvals| pw::ApprovalRule {
            count: approvals.count,
            kind: approvals.kind.as_str().to_owned(),
            paths: approvals
                .paths
                .iter()
                .map(|path| path.as_str().to_owned())
                .collect(),
            approvers: approvals.approvers.clone(),
            refuse_self: approvals.refuse_self,
            by: approvals.by.iter().map(approve_by_message).collect(),
            counting: buffa::EnumValue::Known(match approvals.counting {
                Counting::PerIdentity => pw::Counting::COUNTING_PER_IDENTITY,
                Counting::PerPerson => pw::Counting::COUNTING_PER_PERSON,
            }),
            ..Default::default()
        });
    let tested = rules.and_then(|rules| rules.tested.as_ref());
    pw::RefState {
        name: name.as_str().to_owned(),
        head: now.map(|now| wire::id_bytes(now.head)),
        moves: buffa::EnumValue::Known(match rules.map(|rules| rules.moves) {
            Some(Moves::Anywhere) => pw::Moves::MOVES_ANYWHERE,
            Some(Moves::Forward) | None => pw::Moves::MOVES_FORWARD,
        }),
        version: now.map_or(0, |now| now.version),
        tested: tested.map(|tested| tested.kind.as_str().to_owned()),
        approvals: approvals.map_or_else(buffa::MessageField::none, buffa::MessageField::some),
        strict: rules.is_some_and(|rules| rules.strict),
        squash: rules.is_some_and(|rules| rules.squash),
        tested_by: tested.map_or_else(Vec::new, |tested| tested.by.clone()),
        ..Default::default()
    }
}

/// A ref, or the absence of one, from the wire.
fn state(message: &pw::__buffa::view::RefStateView<'_>) -> Read<(RefName, Option<Ref>)> {
    let name = wire::ref_name(message.name, "name")?;
    let Some(head) = message.head else {
        return Ok((name, None));
    };
    let moves = match message.moves {
        buffa::EnumValue::Known(pw::Moves::MOVES_FORWARD) => Moves::Forward,
        buffa::EnumValue::Known(pw::Moves::MOVES_ANYWHERE) => Moves::Anywhere,
        buffa::EnumValue::Unknown(value) => {
            return Err(Bad::new("moves", format!("unknown value {value}")));
        }
    };
    if message.version == 0 {
        return Err(Bad::new("version", "0, which no ref has"));
    }
    let kind = |text: &str, what| {
        AttestationKind::new(text).map_err(|error| Bad::new(what, error.to_string()))
    };
    let approvals = match message.approvals.as_option() {
        None => None,
        Some(approvals) => Some(Box::new(Approvals {
            count: approvals.count,
            kind: kind(approvals.kind, "approvals.kind")?,
            paths: approvals
                .paths
                .iter()
                .map(|text| wire::path(text, "approvals.paths"))
                .collect::<Read<_>>()?,
            approvers: approvals
                .approvers
                .iter()
                .map(|user| (*user).to_owned())
                .collect(),
            refuse_self: approvals.refuse_self,
            by: approvals.by.iter().map(approve_by).collect::<Read<_>>()?,
            counting: match approvals.counting {
                buffa::EnumValue::Known(pw::Counting::COUNTING_PER_IDENTITY) => {
                    Counting::PerIdentity
                }
                buffa::EnumValue::Known(pw::Counting::COUNTING_PER_PERSON) => Counting::PerPerson,
                buffa::EnumValue::Unknown(value) => {
                    return Err(Bad::new(
                        "approvals.counting",
                        format!("unknown value {value}"),
                    ));
                }
            },
        })),
    };
    let now = Ref {
        head: wire::id(head, "head")?,
        rules: RefRules {
            moves,
            tested: wire::tested_rule(message.tested, &message.tested_by)?,
            approvals,
            strict: message.strict,
            squash: message.squash,
        },
        version: message.version,
    };
    Ok((name, Some(now)))
}

/// The body of a watch's stream.
type Body = <SharedHttp2Connection as ClientTransport>::ResponseBody;

/// A part of a watch, read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RefPart {
    /// Refs as they are now: `None` for a ref named that there is none of.
    pub refs: Vec<(RefName, Option<Ref>)>,
    /// Whether this is the last part of the heads as they were when the watch started:
    /// every part after it is of moves.
    pub current: bool,
}

/// A watch of refs, read part by part with [`next`](Self::next).
pub struct RefWatch {
    stream: ServerStream<Body, pw::__buffa::view::RefEventsView<'static>>,
    silence: Duration,
    ended: bool,
}

impl fmt::Debug for RefWatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RefWatch")
            .field("ended", &self.ended)
            .finish_non_exhaustive()
    }
}

impl RemoteClient {
    /// A watch of the refs `names` of the repository, or of every ref of it for none: first
    /// their heads as they are, then each move.
    ///
    /// # Errors
    ///
    /// The call's, if it fails before the watch starts: as for any call of the repository,
    /// [`TransportKind::Rejected`] from a server that serves no watch of refs.
    pub async fn watch_refs(&self, names: &[RefName]) -> Result<RefWatch, Error> {
        let client = pw::WatchClient::new(self.connection(), self.config());
        let request = pw::WatchRefsRequest {
            names: names.iter().map(|name| name.as_str().to_owned()).collect(),
            ..Default::default()
        };
        let stream = self
            .call(client.watch_refs_with_options(request, self.options()))
            .await?;
        Ok(RefWatch {
            stream,
            silence: WATCH_SILENCE,
            ended: false,
        })
    }
}

impl RefWatch {
    /// The same watch, which takes the stream as cut after `silence` without a part, in
    /// place of [`WATCH_SILENCE`].
    #[must_use]
    pub fn with_silence(mut self, silence: Duration) -> Self {
        self.silence = silence;
        self
    }

    /// The next part of the watch; `None` once the server ended it, as at its stop. An empty
    /// part is the server's beat: nothing moved.
    ///
    /// # Errors
    ///
    /// [`TransportKind::TimedOut`] after the silence with no part; the call's error if the
    /// stream breaks or the server ends it with one; [`TransportKind::Malformed`] for a part
    /// that does not read. After an error the watch is over: the next call gives `None`.
    pub async fn next(&mut self) -> Result<Option<RefPart>, Error> {
        if self.ended {
            return Ok(None);
        }
        let next = self.read().await;
        if !matches!(next, Ok(Some(_))) {
            self.ended = true;
        }
        next
    }

    async fn read(&mut self) -> Result<Option<RefPart>, Error> {
        let message = match tokio::time::timeout(self.silence, self.stream.message()).await {
            Err(_) => {
                return Err(transport(
                    TransportKind::TimedOut,
                    format!("no part of the watch within {:?}", self.silence),
                ));
            }
            Ok(Err(error)) => return Err(from_connect(&error)),
            Ok(Ok(None)) => return Ok(None),
            Ok(Ok(Some(message))) => message,
        };
        let refs = message
            .refs()
            .iter()
            .map(state)
            .collect::<Read<Vec<_>>>()
            .map_err(|bad| malformed(&bad))?;
        Ok(Some(RefPart {
            refs,
            current: message.current(),
        }))
    }
}
