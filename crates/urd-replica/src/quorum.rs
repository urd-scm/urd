//! The accounting of a write to several nodes: the calls under way, the durable copies made,
//! and where a write an owner could not take goes next.
//!
//! A write starts with one call to each owner. A copy counts once its node answered it
//! durable, and only then: an answer that never came counts nothing, even if the node did
//! the write. When a call fails (the node is out of reach, fails, or does not answer in
//! time), the owner it was for gets a call to the next fallback not tried yet, with a hint
//! naming that owner; if that one fails too, the next, and so on while fallbacks are left.
//! So the copies counted are on distinct nodes: the owners are distinct, the fallbacks are
//! distinct and none is an owner, and each fallback is called at most once. `W` copies
//! counted are `W` nodes that each hold the write durably.
//!
//! A refusal (a bubble in the trash) is not sent elsewhere: every node would refuse it. A
//! write with fewer than `W` copies once no call is under way has failed.

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use urd_store::StoreError;

use crate::map::NodeId;
use crate::message::{Request, Response};
use crate::transport::{Transport, Unreachable};

/// What a node's answer to a write says.
pub(crate) enum Verdict<A> {
    /// The node made the write durable, and answered `A`.
    Durable(A),
    /// The node refused the write: it will refuse it again.
    Refused(StoreError),
    /// The node failed: another may take the write.
    Failed(String),
}

/// A durable copy: the node that holds it, the owner it holds it for if it is not one, and
/// what it answered.
#[derive(Clone, Debug)]
pub(crate) struct Copied<A> {
    pub(crate) holder: NodeId,
    pub(crate) hinted: Option<NodeId>,
    pub(crate) answer: A,
}

/// The end of one call of a write.
struct Attempt {
    target: NodeId,
    /// The owner the target was to hold the write for, if it is not one.
    hinted: Option<NodeId>,
    result: Result<Response, Unreachable>,
}

type Pending = Pin<Box<dyn Future<Output = Attempt> + Send>>;

/// What the next answer of a write was.
pub(crate) enum Event {
    /// A durable copy, the last of [`Quorum::copies`].
    Copy,
    /// A refusal, the last of [`Quorum::refusals`].
    Refused,
    /// A failure, moved on to a fallback if there was one left.
    Failed,
}

/// A write to several nodes at once: its calls, answered in the order they end, and what
/// they made.
///
/// A call to an owner that fails, or is unreachable, or does not answer within the time
/// limit, is sent again to the next fallback not tried yet, with a hint naming the owner; so
/// is a call to a fallback that fails, for the same owner. A refusal is not sent elsewhere:
/// every node would refuse it.
pub(crate) struct Quorum<T: Transport, A> {
    transport: T,
    timeout: Duration,
    request: Arc<dyn Fn(Option<NodeId>) -> Request + Send + Sync>,
    judge: fn(Response) -> Verdict<A>,
    pending: FuturesUnordered<Pending>,
    fallbacks: VecDeque<NodeId>,
    /// The durable copies, in the order they were answered.
    pub(crate) copies: Vec<Copied<A>>,
    /// The refusals, with the node that gave each, in the order they came.
    pub(crate) refusals: Vec<(NodeId, StoreError)>,
    /// The failures, with the node of each, in the order they came.
    pub(crate) failures: Vec<(NodeId, String)>,
}

impl<T: Transport, A: Send + 'static> Quorum<T, A> {
    /// A write of the request `request` makes for a target (given the owner it holds the
    /// write for, if it is not one), whose answers `judge` reads; calls end after `timeout`,
    /// and the write moves on to `fallbacks`, in their order.
    pub(crate) fn new(
        transport: T,
        timeout: Duration,
        request: Arc<dyn Fn(Option<NodeId>) -> Request + Send + Sync>,
        judge: fn(Response) -> Verdict<A>,
        fallbacks: Vec<NodeId>,
    ) -> Self {
        Self {
            transport,
            timeout,
            request,
            judge,
            pending: FuturesUnordered::new(),
            fallbacks: fallbacks.into(),
            copies: Vec::new(),
            refusals: Vec::new(),
            failures: Vec::new(),
        }
    }

    /// Sends the write to `target`, which holds it for `hinted` if it is not an owner.
    pub(crate) fn send(&mut self, target: NodeId, hinted: Option<NodeId>) {
        let transport = self.transport.clone();
        let request = (self.request)(hinted);
        let timeout = self.timeout;
        self.pending.push(Box::pin(async move {
            let result = match tokio::time::timeout(timeout, transport.call(target, request)).await
            {
                Ok(result) => result,
                Err(_) => Err(Unreachable {
                    node: target,
                    why: "no answer in time".to_owned(),
                }),
            };
            Attempt {
                target,
                hinted,
                result,
            }
        }));
    }

    /// Whether calls are under way.
    pub(crate) fn busy(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Waits for the next answer, and counts it: `None` once no call is under way.
    pub(crate) async fn next(&mut self) -> Option<Event> {
        let attempt = self.pending.next().await?;
        let verdict = match attempt.result {
            Ok(response) => (self.judge)(response),
            Err(unreachable) => Verdict::Failed(unreachable.why),
        };
        Some(match verdict {
            Verdict::Durable(answer) => {
                self.copies.push(Copied {
                    holder: attempt.target,
                    hinted: attempt.hinted,
                    answer,
                });
                Event::Copy
            }
            Verdict::Refused(error) => {
                self.refusals.push((attempt.target, error));
                Event::Refused
            }
            Verdict::Failed(why) => {
                self.failures.push((attempt.target, why));
                // The owner whose write failed: the target itself, or the one it held the
                // write for.
                let missed = attempt.hinted.unwrap_or(attempt.target);
                if let Some(next) = self.fallbacks.pop_front() {
                    self.send(next, Some(missed));
                }
                Event::Failed
            }
        })
    }

    /// Lets the calls under way end on a task of their own, with the fallbacks they may
    /// still take: for a write answered before all its copies were made.
    pub(crate) fn finish_aside(mut self)
    where
        T: 'static,
    {
        if !self.busy() {
            return;
        }
        tokio::spawn(async move { while self.next().await.is_some() {} });
    }

    /// The first durable copy held by the first of `owners` that holds one, or else the
    /// first copy made.
    pub(crate) fn first_copy(&self, owners: &[NodeId]) -> Option<&Copied<A>> {
        owners
            .iter()
            .find_map(|owner| {
                self.copies
                    .iter()
                    .find(|copy| copy.holder == *owner && copy.hinted.is_none())
            })
            .or_else(|| self.copies.first())
    }

    /// Whether `node` answered, durably, by a refusal or by a failure.
    pub(crate) fn answered(&self, node: NodeId) -> bool {
        self.copies
            .iter()
            .any(|copy| copy.holder == node && copy.hinted.is_none())
            || self.refusals.iter().any(|(at, _)| *at == node)
            || self.failures.iter().any(|(at, _)| *at == node)
    }
}
