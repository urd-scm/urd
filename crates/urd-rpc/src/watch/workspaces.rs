//! The watch of workspaces, `urd.watch.v1.Watch/WatchWorkspaces`: the server's side
//! ([`WorkspaceFeed`], and the stream of each watch), and the client's
//! ([`RemoteClient::watch_workspaces`]).
//!
//! A watch names 1 to [`MAX_WATCHED`] workspaces, each with the version the watcher holds it
//! at, if it holds one. It takes the feed's moves of those names **before** it reads
//! anything; then gives, for each, the moves of its log after that version, or the
//! workspace as it is; then each move the feed is told of.
//!
//! Every move of a workspace is in its log, under its version, and the log is read by
//! version ([`RepoApi::workspace_moves`]): so a move that does not follow the last one given
//! of its workspace has those between read from the log and given first, and a move given
//! already, or older than one given, is left out. The feed may tell two moves of one
//! workspace in the wrong order, and a move made between the taking of the feed and the
//! reading is in both: each version is given once, in order, none left out, through a
//! deletion and a making again, which are moves of the log as any other.
//!
//! A version of the log that a watcher names is where its moves start; one the log does
//! not hold gives the workspace as it is, marked `reset`. A workspace that is not there is
//! given as none, at the version of the move that deleted the last one of its name (0 if
//! none ever was): from there, a later watch misses nothing either.
//!
//! The limits are those of the watch of refs: a watcher that falls more than
//! [`MOVES_BEHIND`] moves behind is ended with `resource_exhausted`, and the next watch, from
//! the last version it holds of each workspace, gets what it missed from the log; an empty
//! part every [`WATCH_BEAT`] while nothing moves, which a watcher waits [`WATCH_SILENCE`]
//! for.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use connectrpc::client::ServerStream;
use connectrpc::{
    ConnectError, RequestContext, Response, ServiceRequest, ServiceResult, ServiceStream,
};
use futures_util::stream::{self, Stream};
use tokio::sync::mpsc;
use urd_engine::state::{Cause, Move};
use urd_engine::{Error, LogEntry, MAX_PAGE, MovesPage, RepoApi, TransportKind, WorkspaceName};
use urd_proto::watch::v1 as pw;
use urd_types::id::ChangesetId;

use super::{Body, MOVES_BEHIND, WATCH_BEAT, WATCH_SILENCE};
use crate::RemoteClient;
use crate::errors::{from_connect, malformed, to_connect, transport};
use crate::server::{Handlers, Resolve};
use crate::wire::{self, Bad, Read};

/// The most workspaces a watch names.
pub const MAX_WATCHED: usize = 64;

/// How many events a part holds, about: a part of the start, or of moves that came
/// together, ends once it holds this many; the moves read from the log to fill a gap all go
/// in the part of the move that showed it.
const PART_EVENTS: usize = MAX_PAGE;

/// A move told to the feed: the workspace's name and the entry of its log.
type Told = Arc<(WorkspaceName, LogEntry)>;

/// The moves of the workspaces of one repository, told by the repository as it makes them,
/// for the watches of its workspaces. Clones share the watchers.
///
/// A server that serves watches of workspaces gives one per repository through
/// [`Resolve::workspace_feed`](crate::Resolve::workspace_feed); the repository tells it of
/// each move with [`moved`](Self::moved), as an engine does from
/// [`on_workspace_move`](urd_engine::Engine::on_workspace_move), and
/// [`close`](Self::close) ends every watch, as at a stop. A move is sent only to the watches
/// of its workspace.
#[derive(Clone, Default)]
pub struct WorkspaceFeed(Arc<Mutex<Feed>>);

impl fmt::Debug for WorkspaceFeed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let feed = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        f.debug_struct("WorkspaceFeed")
            .field("names", &feed.names.len())
            .field("closed", &feed.closed)
            .finish()
    }
}

/// What a feed holds.
#[derive(Default)]
struct Feed {
    /// The watches of each name watched.
    names: BTreeMap<WorkspaceName, Vec<Watcher>>,
    /// The number of the next watch.
    next: u64,
    closed: bool,
}

impl Feed {
    /// Drops the watch `id` from the names `names`.
    fn forget<'a>(&mut self, id: u64, names: impl Iterator<Item = &'a WorkspaceName>) {
        for name in names {
            if let Some(watchers) = self.names.get_mut(name) {
                watchers.retain(|watcher| watcher.id != id);
                if watchers.is_empty() {
                    self.names.remove(name);
                }
            }
        }
    }
}

/// A watch the feed sends the moves of a name to.
struct Watcher {
    /// The number of the watch: the same under each name it watches.
    id: u64,
    moves: mpsc::Sender<Told>,
    /// Set when the watch fell behind, and was dropped from the feed.
    behind: Arc<AtomicBool>,
}

/// The moves a watch takes from its feed: dropped, it leaves the feed.
struct Taken {
    feed: WorkspaceFeed,
    id: u64,
    names: Vec<WorkspaceName>,
    moves: mpsc::Receiver<Told>,
    behind: Arc<AtomicBool>,
}

impl Drop for Taken {
    fn drop(&mut self) {
        let mut feed = self.feed.0.lock().unwrap_or_else(PoisonError::into_inner);
        feed.forget(self.id, self.names.iter());
    }
}

impl WorkspaceFeed {
    /// A feed with no watcher.
    pub fn new() -> Self {
        Self::default()
    }

    /// Tells the watches of the workspace `name` of its move `entry`. A watch too far
    /// behind to take it is ended. It does not wait: a repository calls it as it moves the
    /// workspace.
    pub fn moved(&self, name: &WorkspaceName, entry: &LogEntry) {
        let mut feed = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(watchers) = feed.names.get_mut(name) else {
            return;
        };
        let told: Told = Arc::new((name.clone(), entry.clone()));
        let mut behind = Vec::new();
        watchers.retain(|watcher| match watcher.moves.try_send(Arc::clone(&told)) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(_)) => {
                watcher.behind.store(true, Ordering::SeqCst);
                behind.push(watcher.id);
                false
            }
            Err(mpsc::error::TrySendError::Closed(_)) => false,
        });
        if watchers.is_empty() {
            feed.names.remove(name);
        }
        // A watch behind leaves the feed under every name: its stream ends.
        if !behind.is_empty() {
            let names: Vec<WorkspaceName> = feed.names.keys().cloned().collect();
            for id in behind {
                feed.forget(id, names.iter());
            }
        }
    }

    /// Ends every watch; a watch that starts after is refused with `unavailable`.
    pub fn close(&self) {
        let mut feed = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        feed.closed = true;
        feed.names.clear();
    }

    /// How many watches it sends moves to now.
    pub fn watchers(&self) -> usize {
        let feed = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        feed.names
            .values()
            .flatten()
            .filter(|watcher| !watcher.moves.is_closed())
            .map(|watcher| watcher.id)
            .collect::<BTreeSet<u64>>()
            .len()
    }

    /// The moves of the workspaces `names` for a new watch, from now on; `None` once the
    /// feed is closed.
    fn take(&self, names: Vec<WorkspaceName>) -> Option<Taken> {
        let mut feed = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if feed.closed {
            return None;
        }
        let id = feed.next;
        feed.next += 1;
        let (moves, taken) = mpsc::channel(MOVES_BEHIND);
        let behind = Arc::new(AtomicBool::new(false));
        for name in &names {
            feed.names.entry(name.clone()).or_default().push(Watcher {
                id,
                moves: moves.clone(),
                behind: Arc::clone(&behind),
            });
        }
        drop(feed);
        Some(Taken {
            feed: self.clone(),
            id,
            names,
            moves: taken,
            behind,
        })
    }
}

/// Starts the watch of the workspaces `request` names, for the handler of the call.
pub(super) fn start<R: Resolve>(
    handlers: &Handlers<R>,
    ctx: &RequestContext,
    request: &ServiceRequest<'_, pw::WatchWorkspacesRequest>,
) -> ServiceResult<ServiceStream<pw::WorkspaceEvents>> {
    let repo = handlers.repo(ctx)?;
    let feed = handlers.workspace_feed(ctx)?;
    let asked = asked(request.workspaces.iter())?;
    let taken = feed
        .take(asked.iter().map(|(name, _)| name.clone()).collect())
        .ok_or_else(|| ConnectError::unavailable("the server is stopping"))?;
    let places = asked
        .iter()
        .enumerate()
        .map(|(place, (name, _))| (name.clone(), place))
        .collect();
    let watch = Watch {
        repo,
        watched: asked
            .into_iter()
            .map(|(name, since)| Watched {
                name,
                since,
                held: 0,
                reading: None,
            })
            .collect(),
        places,
        starting: Some(0),
        taken,
    };
    Response::ok(Box::pin(watch.parts()) as ServiceStream<pw::WorkspaceEvents>)
}

/// The workspaces a watch asks for, each with where it starts: 1 to [`MAX_WATCHED`], each
/// named once.
fn asked<'a: 'b, 'b>(
    asked: impl ExactSizeIterator<Item = &'b pw::__buffa::view::WatchedWorkspaceView<'a>>,
) -> Result<Vec<(WorkspaceName, Option<u64>)>, ConnectError> {
    if asked.len() > MAX_WATCHED {
        return Err(to_connect(&Error::Refused(
            urd_engine::Refusal::TooManyItems {
                count: asked.len(),
                max: MAX_WATCHED,
            },
        )));
    }
    if asked.len() == 0 {
        return Err(Bad::new(
            "workspaces",
            format!("none: a watch names 1 to {MAX_WATCHED}"),
        )
        .into());
    }
    let mut seen = BTreeSet::new();
    let mut all = Vec::with_capacity(asked.len());
    for workspace in asked {
        let name = wire::workspace_name(workspace.name)?;
        if !seen.insert(name.clone()) {
            return Err(Bad::new("workspaces", format!("{name} named twice")).into());
        }
        all.push((name, workspace.since));
    }
    Ok(all)
}

/// A watch under way: the start of each workspace, then the moves it takes.
struct Watch<A> {
    repo: Arc<A>,
    /// The workspaces watched, in the order of the request.
    watched: Vec<Watched>,
    /// The place of each in `watched`, by name.
    places: BTreeMap<WorkspaceName, usize>,
    /// The place of the next workspace whose start is to give: none once every start is
    /// given, and the watch is current.
    starting: Option<usize>,
    taken: Taken,
}

/// A workspace watched.
struct Watched {
    name: WorkspaceName,
    /// The version the watcher holds it at, as it asked: none for the workspace as it is.
    since: Option<u64>,
    /// The version the watcher holds it at now: the last given.
    held: u64,
    /// While the moves after `since` are given in pages: the version the next page reads
    /// after.
    reading: Option<u64>,
}

/// A workspace as it is: whether there is one, its version, its head.
struct Now {
    exists: bool,
    version: u64,
    head: Option<ChangesetId>,
}

impl<A: RepoApi + 'static> Watch<A> {
    /// The parts of the watch: the starts, then the moves; ends when the feed closes, or
    /// with `resource_exhausted` once the watch fell behind.
    fn parts(self) -> impl Stream<Item = Result<pw::WorkspaceEvents, ConnectError>> + Send {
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
    async fn next_part(&mut self) -> Result<Option<pw::WorkspaceEvents>, ConnectError> {
        match self.starting {
            Some(place) => self.start_part(place).await.map(Some),
            None => self.moves_part().await,
        }
    }

    /// The next part of the starts, from the workspace at `place`.
    async fn start_part(&mut self, mut place: usize) -> Result<pw::WorkspaceEvents, ConnectError> {
        let mut part = pw::WorkspaceEvents::default();
        while place < self.watched.len() && part.events.len() < PART_EVENTS {
            let room = PART_EVENTS - part.events.len();
            let name = self.watched[place].name.clone();
            if let Some(after) = self.watched[place].reading {
                let page = self.moves(&name, after, room).await?;
                let mut held = after;
                for entry in &page.entries {
                    part.events.push(move_event(&name, entry));
                    held = entry.version;
                }
                self.watched[place].held = held;
                if page.more {
                    self.watched[place].reading = Some(held);
                } else {
                    self.watched[place].reading = None;
                    place += 1;
                }
                continue;
            }
            match self.watched[place].since {
                Some(0) => self.watched[place].reading = Some(0),
                Some(since) => {
                    // The version named must be one of the log: the first entry from it.
                    let first = self.moves(&name, since - 1, 1).await?;
                    if first.entries.first().map(|entry| entry.version) == Some(since) {
                        self.watched[place].reading = Some(since);
                    } else {
                        let now = self.now(&name).await?;
                        part.events.push(now_event(&name, &now, true));
                        self.watched[place].held = now.version;
                        place += 1;
                    }
                }
                None => {
                    let now = self.now(&name).await?;
                    part.events.push(now_event(&name, &now, false));
                    self.watched[place].held = now.version;
                    place += 1;
                }
            }
        }
        if place < self.watched.len() {
            self.starting = Some(place);
        } else {
            self.starting = None;
            part.current = true;
        }
        Ok(part)
    }

    /// The next part of moves: those that came, with what the log holds between the last
    /// given and each, or none after a beat; `None` once the feed closed.
    async fn moves_part(&mut self) -> Result<Option<pw::WorkspaceEvents>, ConnectError> {
        if self.taken.behind.load(Ordering::SeqCst) {
            return Err(behind());
        }
        // A move given already, told again or late, gives nothing: the part waits for
        // another, up to the beat.
        let beat = tokio::time::Instant::now() + WATCH_BEAT;
        let mut part = pw::WorkspaceEvents::default();
        while part.events.is_empty() {
            let first = match tokio::time::timeout_at(beat, self.taken.moves.recv()).await {
                Err(_) => break,
                Ok(Some(first)) => first,
                Ok(None) if self.taken.behind.load(Ordering::SeqCst) => return Err(behind()),
                Ok(None) => return Ok(None),
            };
            let mut next = Some(first);
            let mut taken = 0;
            while let Some(told) = next {
                taken += 1;
                let (name, entry) = &*told;
                self.give(name, entry, &mut part).await?;
                next = (part.events.len() < PART_EVENTS && taken < MOVES_BEHIND)
                    .then(|| self.taken.moves.try_recv().ok())
                    .flatten();
            }
        }
        Ok(Some(part))
    }

    /// Gives the move `entry` of the workspace `name` in `part`, after those of its log
    /// between it and the last given; nothing if it was given.
    async fn give(
        &mut self,
        name: &WorkspaceName,
        entry: &LogEntry,
        part: &mut pw::WorkspaceEvents,
    ) -> Result<(), ConnectError> {
        // The feed sends a watch only the moves of the names it watches.
        let Some(&place) = self.places.get(name) else {
            return Ok(());
        };
        let held = self.watched[place].held;
        if entry.version <= held {
            return Ok(());
        }
        if entry.moved.previous == Some(held) {
            part.events.push(move_event(name, entry));
            self.watched[place].held = entry.version;
            return Ok(());
        }
        // A gap: what lies between, from the log, which holds this move too; up to it, as
        // a later move comes on its own. One too wide for a part ends the watch as behind:
        // the next reads the log a page at a time.
        let mut after = held;
        let mut filled = 0;
        'gap: while after < entry.version {
            let page = self.moves(name, after, PART_EVENTS).await?;
            for logged in &page.entries {
                if logged.version > entry.version {
                    break 'gap;
                }
                filled += 1;
                if filled > MOVES_BEHIND {
                    return Err(behind());
                }
                part.events.push(move_event(name, logged));
                after = logged.version;
            }
            if !page.more {
                break;
            }
        }
        self.watched[place].held = after;
        Ok(())
    }

    /// A page of the moves of `name` after `after`.
    async fn moves(
        &self,
        name: &WorkspaceName,
        after: u64,
        limit: usize,
    ) -> Result<MovesPage, ConnectError> {
        self.repo
            .workspace_moves(name, after, limit)
            .await
            .map_err(|error| to_connect(&error))?
            .ok_or_else(|| {
                ConnectError::unimplemented(
                    "the repository reads no log of its workspaces by version: it serves no \
                     watch of them",
                )
            })
    }

    /// The workspace `name` as it is: as reading it gives it, or for none, from the newest
    /// move of its log.
    async fn now(&self, name: &WorkspaceName) -> Result<Now, ConnectError> {
        let info = self
            .repo
            .workspace_info(name)
            .await
            .map_err(|error| to_connect(&error))?;
        if let Some(info) = info {
            return Ok(Now {
                exists: true,
                version: info.version,
                head: info.head,
            });
        }
        let mut newest: Option<LogEntry> = None;
        let mut after = 0;
        loop {
            let page = self.moves(name, after, MAX_PAGE).await?;
            let more = page.more;
            if let Some(last) = page.entries.into_iter().last() {
                after = last.version;
                newest = Some(last);
            }
            if !more {
                break;
            }
        }
        // Made again since the read: as its newest move left it.
        Ok(match newest {
            None => Now {
                exists: false,
                version: 0,
                head: None,
            },
            Some(entry) if entry.moved.cause == Cause::Deleted => Now {
                exists: false,
                version: entry.version,
                head: None,
            },
            Some(entry) => Now {
                exists: true,
                version: entry.version,
                head: entry.moved.after,
            },
        })
    }
}

/// The error that ends a watch behind.
fn behind() -> ConnectError {
    ConnectError::resource_exhausted(format!(
        "the watch fell more than {MOVES_BEHIND} moves behind: watch again from the last \
         version given"
    ))
}

/// The workspace `name` as `now` says, for the wire.
fn now_event(name: &WorkspaceName, now: &Now, reset: bool) -> pw::WorkspaceEvent {
    pw::WorkspaceEvent {
        name: name.as_str().to_owned(),
        event: pw::WorkspaceNow {
            exists: now.exists,
            version: now.version,
            head: now.head.map(wire::id_bytes),
            reset,
            ..Default::default()
        }
        .into(),
        ..Default::default()
    }
}

/// The move `entry` of the workspace `name`, for the wire.
fn move_event(name: &WorkspaceName, entry: &LogEntry) -> pw::WorkspaceEvent {
    let moved = &entry.moved;
    let (cause, restored) = match moved.cause {
        Cause::Made => (pw::Cause::CAUSE_MADE, None),
        Cause::Created => (pw::Cause::CAUSE_CREATED, None),
        Cause::Restored { version } => (pw::Cause::CAUSE_RESTORED, Some(version)),
        Cause::Deleted => (pw::Cause::CAUSE_DELETED, None),
        Cause::Landed => (pw::Cause::CAUSE_LANDED, None),
        Cause::Amended => (pw::Cause::CAUSE_AMENDED, None),
        Cause::Undone { version } => (pw::Cause::CAUSE_UNDONE, Some(version)),
        Cause::Synced => (pw::Cause::CAUSE_SYNCED, None),
        Cause::Retargeted => (pw::Cause::CAUSE_RETARGETED, None),
    };
    pw::WorkspaceEvent {
        name: name.as_str().to_owned(),
        event: pw::WorkspaceMove {
            version: entry.version,
            before: moved.before.map(wire::id_bytes),
            after: moved.after.map(wire::id_bytes),
            millis: moved.millis,
            cause: buffa::EnumValue::Known(cause),
            by: moved.by.clone(),
            previous: moved.previous,
            restored,
            ..Default::default()
        }
        .into(),
        ..Default::default()
    }
}

/// An event of a watch of workspaces, from the wire.
fn event(message: &pw::__buffa::view::WorkspaceEventView<'_>) -> Read<WorkspaceEvent> {
    let name = wire::workspace_name(message.name)?;
    match &message.event {
        None => Err(Bad::missing("event")),
        Some(pw::workspace_event::EventView::Now(now)) => {
            if !now.exists && now.head.is_some() {
                return Err(Bad::new("head", "given for no workspace"));
            }
            Ok(WorkspaceEvent::Now {
                name,
                version: now.version,
                head: wire::maybe_id(now.head, "head")?,
                exists: now.exists,
                reset: now.reset,
            })
        }
        Some(pw::workspace_event::EventView::Moved(moved)) => Ok(WorkspaceEvent::Moved {
            name,
            entry: move_entry(moved)?,
        }),
    }
}

/// A move of a workspace, from the wire.
fn move_entry(message: &pw::__buffa::view::WorkspaceMoveView<'_>) -> Read<LogEntry> {
    let cause = match (message.cause, message.restored) {
        (buffa::EnumValue::Known(pw::Cause::CAUSE_MADE), None) => Cause::Made,
        (buffa::EnumValue::Known(pw::Cause::CAUSE_CREATED), None) => Cause::Created,
        (buffa::EnumValue::Known(pw::Cause::CAUSE_RESTORED), Some(version)) => {
            Cause::Restored { version }
        }
        (buffa::EnumValue::Known(pw::Cause::CAUSE_DELETED), None) => Cause::Deleted,
        (buffa::EnumValue::Known(pw::Cause::CAUSE_LANDED), None) => Cause::Landed,
        (buffa::EnumValue::Known(pw::Cause::CAUSE_AMENDED), None) => Cause::Amended,
        (buffa::EnumValue::Known(pw::Cause::CAUSE_SYNCED), None) => Cause::Synced,
        (buffa::EnumValue::Known(pw::Cause::CAUSE_RETARGETED), None) => Cause::Retargeted,
        (buffa::EnumValue::Known(pw::Cause::CAUSE_UNDONE), Some(version)) => {
            Cause::Undone { version }
        }
        (buffa::EnumValue::Known(pw::Cause::CAUSE_UNSPECIFIED), _) => {
            return Err(Bad::missing("cause"));
        }
        (buffa::EnumValue::Unknown(value), _) => {
            return Err(Bad::new("cause", format!("unknown value {value}")));
        }
        (buffa::EnumValue::Known(_), _) => {
            return Err(Bad::new(
                "restored",
                "given with a cause other than a restore or an undo, or missing",
            ));
        }
    };
    if message.version == 0 {
        return Err(Bad::new("version", "0, which no move makes"));
    }
    Ok(LogEntry {
        version: message.version,
        moved: Move {
            before: wire::maybe_id(message.before, "before")?,
            after: wire::maybe_id(message.after, "after")?,
            millis: message.millis,
            cause,
            by: message.by.map(str::to_owned),
            previous: message.previous,
        },
    })
}

/// An event of a watch of workspaces: a workspace as it is, or one move of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkspaceEvent {
    /// The workspace `name` as it is: where the watch starts it, when it named no version
    /// of it, or one its log does not hold (`reset`).
    Now {
        /// Its name.
        name: WorkspaceName,
        /// Its version; for none, that of the move that deleted the last workspace of the
        /// name, or 0 if none ever was: where a later watch starts it.
        version: u64,
        /// Its head, if it has one.
        head: Option<ChangesetId>,
        /// Whether there is a workspace of the name.
        exists: bool,
        /// Whether it came in place of the moves after a version the log does not hold:
        /// what the watcher held of it is to be forgotten.
        reset: bool,
    },
    /// A move of the workspace `name`, as its log keeps it.
    Moved {
        /// Its name.
        name: WorkspaceName,
        /// The move, and the version it made.
        entry: LogEntry,
    },
}

impl WorkspaceEvent {
    /// The name of the workspace.
    pub fn name(&self) -> &WorkspaceName {
        match self {
            Self::Now { name, .. } | Self::Moved { name, .. } => name,
        }
    }

    /// The version the watcher holds the workspace at after it: what a later watch names.
    pub fn version(&self) -> u64 {
        match self {
            Self::Now { version, .. } => *version,
            Self::Moved { entry, .. } => entry.version,
        }
    }
}

/// A part of a watch of workspaces, read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorkspacePart {
    /// The events, each workspace's in the order of its versions.
    pub events: Vec<WorkspaceEvent>,
    /// Whether this is the last part of what came before the watch started: every part
    /// after it is of moves made since.
    pub current: bool,
}

/// A watch of workspaces, read part by part with [`next`](Self::next).
pub struct WorkspaceWatch {
    stream: ServerStream<Body, pw::__buffa::view::WorkspaceEventsView<'static>>,
    silence: Duration,
    ended: bool,
}

impl fmt::Debug for WorkspaceWatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkspaceWatch")
            .field("ended", &self.ended)
            .finish_non_exhaustive()
    }
}

impl RemoteClient {
    /// A watch of the workspaces `workspaces`, each with the version the caller holds it
    /// at, if it holds one: for each, first the moves of its log after that version, or the
    /// workspace as it is; then each move, each workspace's versions in order, each once,
    /// none left out. 0 is the version before any: every move of the log comes first.
    ///
    /// # Errors
    ///
    /// The call's, if it fails before the watch starts: as for any call of the repository,
    /// [`TransportKind::Rejected`] from a server that serves no watch of workspaces, or
    /// that refuses the request (none named, one named twice, more than
    /// [`MAX_WATCHED`]).
    pub async fn watch_workspaces(
        &self,
        workspaces: &[(WorkspaceName, Option<u64>)],
    ) -> Result<WorkspaceWatch, Error> {
        let client = pw::WatchClient::new(self.connection(), self.config());
        let request = pw::WatchWorkspacesRequest {
            workspaces: workspaces
                .iter()
                .map(|(name, since)| pw::WatchedWorkspace {
                    name: name.as_str().to_owned(),
                    since: *since,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        let stream = self
            .call(client.watch_workspaces_with_options(request, self.options()))
            .await?;
        Ok(WorkspaceWatch {
            stream,
            silence: WATCH_SILENCE,
            ended: false,
        })
    }
}

impl WorkspaceWatch {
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
    /// stream breaks or the server ends it with one (`resource_exhausted` for a watcher that
    /// fell behind, which watches again from the last version it holds);
    /// [`TransportKind::Malformed`] for a part that does not read. After an error the watch
    /// is over: the next call gives `None`.
    pub async fn next(&mut self) -> Result<Option<WorkspacePart>, Error> {
        if self.ended {
            return Ok(None);
        }
        let next = self.read().await;
        if !matches!(next, Ok(Some(_))) {
            self.ended = true;
        }
        next
    }

    async fn read(&mut self) -> Result<Option<WorkspacePart>, Error> {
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
        let events = message
            .events()
            .iter()
            .map(event)
            .collect::<Read<Vec<_>>>()
            .map_err(|bad| malformed(&bad))?;
        Ok(Some(WorkspacePart {
            events,
            current: message.current(),
        }))
    }
}
