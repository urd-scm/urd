//! How a caller reaches store nodes: the [`Transport`] trait, and the [`Switchboard`], which
//! carries calls in one process, for the tests and the simulation.
//!
//! The real transport, over the cluster's links of mutual TLS, implements the same trait.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};
use urd_env::Env;
use urd_types::frame::{self, Codec, Frame};

use crate::map::NodeId;
use crate::message::{Request, Response};
use crate::service::StoreService;

/// How a caller reaches the store nodes.
///
/// A call either gives the node's answer, or fails as unreachable: the node may or may not
/// have done what was asked, as with any call over a network, and every request may be sent
/// again (writes are idempotent). A call may also never end, as over a network split: the
/// caller bounds it with a time limit of its own.
pub trait Transport: Clone + Send + Sync + 'static {
    /// Sends `request` to the node `node`, and gives its answer.
    fn call(
        &self,
        node: NodeId,
        request: Request,
    ) -> impl Future<Output = Result<Response, Unreachable>> + Send;
}

/// A call that got no answer: the node is down, refused the call, hung up, or did not
/// answer in time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unreachable {
    /// The node.
    pub node: NodeId,
    /// Why, for the eyes of people.
    pub why: String,
}

impl fmt::Display for Unreachable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "store node {} did not answer: {}", self.node, self.why)
    }
}

impl std::error::Error for Unreachable {}

/// A call on its way to a node of a [`Switchboard`], with where its answer goes.
pub struct Call {
    request: Request,
    answer: oneshot::Sender<Response>,
}

/// The end of a node's line on a [`Switchboard`]: the calls made to it, which
/// [`serve`] answers.
pub struct Line {
    node: NodeId,
    calls: mpsc::UnboundedReceiver<Call>,
    board: Switchboard,
}

/// How a line between a caller and a node is cut.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cut {
    /// Calls fail at once, as to a machine that refuses them.
    Refused,
    /// Calls get no answer, ever, as across a network split: the caller's time limit ends
    /// them.
    Silent,
}

/// Carries calls to store nodes in one process: each node attaches its line, and callers
/// call through [`Switchboard::transport`]. Calls and answers go over channels, so a node may
/// run on another runtime, as the hosts of a simulation do; when a node's line is dropped, by
/// a crash of its host, calls to it fail, and those under way get no answer.
///
/// For the tests, it cuts lines between a caller and a node, slows a node's answers, and
/// damages the frames a node sends. Cheap to clone: clones share the board.
#[derive(Clone, Default)]
pub struct Switchboard {
    board: Arc<Mutex<Board>>,
}

#[derive(Default)]
struct Board {
    lines: BTreeMap<NodeId, mpsc::UnboundedSender<Call>>,
    cuts: BTreeMap<(NodeId, NodeId), Cut>,
    delays: BTreeMap<NodeId, Duration>,
    /// For each node, how many of its next answers with frames carry damaged ones.
    damage: BTreeMap<NodeId, u64>,
    /// The nodes whose answers carry frames of a tag no type has: as a node of a newer
    /// version would send objects of a type this one does not know.
    newer: BTreeSet<NodeId>,
}

impl Switchboard {
    /// An empty board.
    pub fn new() -> Self {
        Self::default()
    }

    fn board(&self) -> MutexGuard<'_, Board> {
        self.board.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Attaches the line of `node`, in place of any it had: the calls to it from now on.
    pub fn attach(&self, node: NodeId) -> Line {
        let (sender, calls) = mpsc::unbounded_channel();
        self.board().lines.insert(node, sender);
        Line {
            node,
            calls,
            board: self.clone(),
        }
    }

    /// Takes the line of `node` away: calls to it fail at once.
    pub fn detach(&self, node: NodeId) {
        self.board().lines.remove(&node);
    }

    /// The transport of the caller `from`: a node, or a caller that holds a number of its
    /// own, whose lines the board cuts.
    pub fn transport(&self, from: NodeId) -> BoardTransport {
        BoardTransport {
            board: self.clone(),
            from,
        }
    }

    /// Cuts the line from `from` to `to`, as `how` says.
    pub fn cut(&self, from: NodeId, to: NodeId, how: Cut) {
        self.board().cuts.insert((from, to), how);
    }

    /// Mends the line from `from` to `to`.
    pub fn mend(&self, from: NodeId, to: NodeId) {
        self.board().cuts.remove(&(from, to));
    }

    /// Mends every line.
    pub fn mend_all(&self) {
        self.board().cuts.clear();
    }

    /// Makes `node` answer each call `delay` after it came; zero for at once.
    pub fn slow(&self, node: NodeId, delay: Duration) {
        let mut board = self.board();
        if delay.is_zero() {
            board.delays.remove(&node);
        } else {
            board.delays.insert(node, delay);
        }
    }

    /// Makes the next `answers` answers of `node` that carry frames carry them damaged: one
    /// byte of each object changed, in a frame that is whole and whose checksum holds, so that
    /// only hashing the object tells.
    pub fn damage(&self, node: NodeId, answers: u64) {
        self.board().damage.insert(node, answers);
    }

    /// Makes the answers of `node` that carry frames carry them with a tag no type has,
    /// whole and named by their ids, as a node of a newer version sends objects of a type
    /// this one does not know; or no longer, if `newer` is false.
    pub fn newer(&self, node: NodeId, newer: bool) {
        let mut board = self.board();
        if newer {
            board.newer.insert(node);
        } else {
            board.newer.remove(&node);
        }
    }

    /// The delay of `node`'s answers.
    fn delay(&self, node: NodeId) -> Duration {
        self.board().delays.get(&node).copied().unwrap_or_default()
    }

    /// Whether the next answer of `node` with frames is to be damaged, counted.
    fn damages(&self, node: NodeId) -> bool {
        let mut board = self.board();
        match board.damage.get_mut(&node) {
            Some(left) if *left > 0 => {
                *left -= 1;
                true
            }
            _ => false,
        }
    }
}

/// A caller's side of a [`Switchboard`].
#[derive(Clone)]
pub struct BoardTransport {
    board: Switchboard,
    from: NodeId,
}

impl Transport for BoardTransport {
    async fn call(&self, node: NodeId, request: Request) -> Result<Response, Unreachable> {
        let unreachable = |why: &str| Unreachable {
            node,
            why: why.to_owned(),
        };
        let (line, cut) = {
            let board = self.board.board();
            let line = board.lines.get(&node).cloned();
            (line, board.cuts.get(&(self.from, node)).copied())
        };
        match cut {
            Some(Cut::Refused) => return Err(unreachable("the line is cut")),
            Some(Cut::Silent) => std::future::pending::<()>().await,
            None => {}
        }
        let line = line.ok_or_else(|| unreachable("the node is down"))?;
        let (answer, answered) = oneshot::channel();
        line.send(Call { request, answer })
            .map_err(|_| unreachable("the node is down"))?;
        let response = answered
            .await
            .map_err(|_| unreachable("the node hung up"))?;
        if self.board.damages(node) {
            return Ok(damaged(response));
        }
        if self.board.board().newer.contains(&node) {
            return Ok(newer(response));
        }
        Ok(response)
    }
}

/// `response`, each frame it carries with one byte of its object changed, in a frame whose
/// checksum holds.
fn damaged(response: Response) -> Response {
    let Response::Frames(frames) = response else {
        return response;
    };
    let frames = frames
        .into_iter()
        .map(|read| read.map(|frame| frame.map(|bytes| damage_frame(&bytes))))
        .collect();
    Response::Frames(frames)
}

/// The tag [`Switchboard::newer`] gives frames: no type's.
pub const NEWER_TAG: u8 = 0xEE;

/// `response`, each frame it carries with the tag [`NEWER_TAG`], whole.
fn newer(response: Response) -> Response {
    let Response::Frames(frames) = response else {
        return response;
    };
    let retag = |bytes: Vec<u8>| {
        let Ok((frame, _)) = frame::decode(&bytes) else {
            return bytes;
        };
        let mut out = Vec::new();
        let frame = Frame {
            tag: NEWER_TAG,
            ..frame
        };
        match frame::encode(&frame, &mut out) {
            Ok(()) => out,
            Err(_) => bytes,
        }
    };
    let frames = frames
        .into_iter()
        .map(|read| read.map(|frame| frame.map(retag)))
        .collect();
    Response::Frames(frames)
}

/// `bytes`, a frame, with the first byte of its object changed and its checksum made again;
/// as it was if it does not decode, or holds no byte.
fn damage_frame(bytes: &[u8]) -> Vec<u8> {
    let Ok((frame, _)) = frame::decode(bytes) else {
        return bytes.to_vec();
    };
    let Ok(object) = frame.unpack() else {
        return bytes.to_vec();
    };
    let mut object = object.into_owned();
    let Some(first) = object.first_mut() else {
        return bytes.to_vec();
    };
    *first ^= 0x5a;
    let changed = Frame {
        codec: Codec::None,
        payload: &object,
        ..frame
    };
    let mut out = Vec::new();
    match frame::encode(&changed, &mut out) {
        Ok(()) => out,
        Err(_) => bytes.to_vec(),
    }
}

/// Answers the calls of `line` with `service`, each on a task of its own, after the delay
/// the board sets for the node; until the board drops the line, or the runtime ends.
pub async fn serve<E: Env>(mut line: Line, service: StoreService<E>) {
    while let Some(call) = line.calls.recv().await {
        let (service, board, node) = (service.clone(), line.board.clone(), line.node);
        tokio::spawn(async move {
            let delay = board.delay(node);
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            let response = service.handle(call.request).await;
            // The caller may have given up.
            let _ = call.answer.send(response);
        });
    }
}
