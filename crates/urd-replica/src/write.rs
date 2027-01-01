//! Writes of objects through [`ReplicatedObjects`]: see [Writing an
//! object](crate::replicated#writing-an-object).

use std::sync::Arc;

use tokio::time::Instant;
use urd_store::{Namespace, Put, StoreError};
use urd_types::Hash;
use urd_types::frame::{self, Codec, Frame};
use urd_types::object::ObjectType;

use crate::map::{ClusterMap, NodeId};
use crate::message::{Request, Response};
use crate::node::unframe;
use crate::place::Key;
use crate::quorum::{Quorum, Verdict};
use crate::replicated::{ReplicatedObjects, Written};
use crate::transport::Transport;

/// How a write to several nodes ended, once it could answer.
pub(crate) enum Ended {
    /// `W` copies are durable, and the first owner answered, or the grace passed.
    Durable,
    /// A node refused the write: the first refusal.
    Refused(StoreError),
    /// No call is under way and fewer than `W` copies were made.
    Short,
}

impl<T: Transport, M: ClusterMap> ReplicatedObjects<T, M> {
    /// Writes the object `bytes` of type `ty`, named `id`, in `ns`, given in `frame` if it
    /// came in one; answers once `W` copies are durable, with the copies made by then. The
    /// calls still under way go on, on a task of their own.
    ///
    /// # Errors
    ///
    /// The refusals of [`urd_store::ObjectBackend::put_in`], and that of a node;
    /// [`StoreError::Failed`] if fewer than `W` copies were made.
    pub async fn write(
        &self,
        ns: &Namespace,
        ty: ObjectType,
        id: Hash,
        bytes: Vec<u8>,
        frame: Option<Vec<u8>>,
    ) -> Result<Written, StoreError> {
        urd_store::check_object(ty, id, &bytes)?;
        urd_store::check_namespace(ns, ty, id)?;
        let placement = self.placement();
        Self::check_nodes(&placement)?;
        let (_, writes) = self.quorum(&placement);
        let placed = self.placed(&placement, Key::Object(id));
        let frame: Arc<[u8]> = frame_for(ty, id, &bytes, frame)?.into();
        let (repo, ns) = (self.inner.repo, ns.clone());
        let request = Arc::new(move |hint| Request::Put {
            repo,
            ns: ns.clone(),
            frames: vec![frame.clone()],
            hint,
        });
        let config = &self.inner.config;
        let mut quorum = Quorum::new(
            self.inner.transport.clone(),
            config.timeout,
            request,
            judge_put,
            placed.fallbacks.clone(),
        );
        if planted!(self.inner.bug, PutAnswersEarly) {
            return self.answer_early(quorum, &placed.owners).await;
        }
        for &owner in &placed.owners {
            quorum.send(owner, None);
        }
        let needed = if planted!(self.inner.bug, AckAtOne) {
            1
        } else {
            writes
        };
        let ended = gather(&mut quorum, needed, Some(placed.owners[0]), config.grace).await;
        let answer = match ended {
            Ended::Durable => Ok(Written {
                put: quorum
                    .first_copy(&placed.owners)
                    .map_or(Put::Stored, |copy| copy.answer),
                copies: quorum.copies.iter().map(|c| (c.holder, c.hinted)).collect(),
            }),
            Ended::Refused(error) => Err(error),
            Ended::Short => Err(short(&quorum, writes)),
        };
        quorum.finish_aside();
        answer
    }
}

impl<T: Transport, M: ClusterMap> ReplicatedObjects<T, M> {
    /// The deliberate bug [`Bug::PutAnswersEarly`](crate::Bug::PutAnswersEarly): sends the
    /// write to the first of `owners` alone, answers once it is durable there, and sends it
    /// to the others only later, as to slow owners.
    async fn answer_early(
        &self,
        mut quorum: Quorum<T, Put>,
        owners: &[NodeId],
    ) -> Result<Written, StoreError> {
        quorum.send(owners[0], None);
        let ended = gather(&mut quorum, 1, Some(owners[0]), self.inner.config.grace).await;
        let answer = match ended {
            Ended::Durable => Ok(Written {
                put: quorum.copies[0].answer,
                copies: quorum.copies.iter().map(|c| (c.holder, c.hinted)).collect(),
            }),
            Ended::Refused(error) => Err(error),
            Ended::Short => Err(short(&quorum, 1)),
        };
        let later = owners[1..].to_vec();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            for owner in later {
                quorum.send(owner, None);
            }
            while quorum.next().await.is_some() {}
        });
        answer
    }
}

/// Counts the answers of `quorum` until it can answer: `needed` durable copies and an
/// answer from `first` if given (or `grace` passed since the copies were enough), a
/// refusal, or no call left.
pub(crate) async fn gather<T: Transport, A: Send + 'static>(
    quorum: &mut Quorum<T, A>,
    needed: usize,
    first: Option<NodeId>,
    grace: std::time::Duration,
) -> Ended {
    let mut deadline: Option<Instant> = None;
    loop {
        if let Some((_, refused)) = quorum.refusals.first() {
            return Ended::Refused(refused.clone());
        }
        let enough = quorum.copies.len() >= needed;
        if enough && first.is_none_or(|first| quorum.answered(first)) {
            return Ended::Durable;
        }
        if !quorum.busy() {
            return if enough { Ended::Durable } else { Ended::Short };
        }
        if enough && deadline.is_none() {
            deadline = Some(Instant::now() + grace);
        }
        match deadline {
            Some(deadline) => {
                tokio::select! {
                    biased;
                    _ = quorum.next() => {}
                    () = tokio::time::sleep_until(deadline) => return Ended::Durable,
                }
            }
            None => {
                quorum.next().await;
            }
        }
    }
}

/// The failure of a write that made fewer than `writes` copies.
pub(crate) fn short<T: Transport, A: Send + 'static>(
    quorum: &Quorum<T, A>,
    writes: usize,
) -> StoreError {
    let failures: Vec<String> = quorum
        .failures
        .iter()
        .map(|(node, why)| format!("{node}: {why}"))
        .collect();
    StoreError::failed(format!(
        "{} durable copies of the {writes} needed ({})",
        quorum.copies.len(),
        failures.join("; ")
    ))
}

/// What a node's answer to a put of one object says.
fn judge_put(response: Response) -> Verdict<Put> {
    match response {
        Response::Put(answers) if answers.len() == 1 => match answers.into_iter().next() {
            Some(Ok(put)) => Verdict::Durable(put),
            Some(Err(error)) => judge_error(error),
            None => Verdict::Failed("no answer".to_owned()),
        },
        Response::Failed(error) => judge_error(error),
        other => Verdict::Failed(format!("an answer out of turn: {other:?}")),
    }
}

/// A node's error: a refusal, which every node would give, or a failure of that node.
pub(crate) fn judge_error<A>(error: StoreError) -> Verdict<A> {
    if error.is_refusal() {
        Verdict::Refused(error)
    } else {
        Verdict::Failed(error.to_string())
    }
}

/// The frame to send for the object `bytes` of type `ty`, named `id`: `frame` if it is one
/// whole frame of it, else a frame of it, whole.
fn frame_for(
    ty: ObjectType,
    id: Hash,
    bytes: &[u8],
    frame: Option<Vec<u8>>,
) -> Result<Vec<u8>, StoreError> {
    if let Some(frame) = frame
        && let Ok((found_ty, found_id, object)) = unframe(&frame)
        && (found_ty, found_id) == (ty, id)
        && object == bytes
    {
        return Ok(frame);
    }
    whole_frame(ty, id, bytes)
}

/// A frame of the object `bytes` of type `ty`, named `id`, whole.
pub(crate) fn whole_frame(ty: ObjectType, id: Hash, bytes: &[u8]) -> Result<Vec<u8>, StoreError> {
    let too_long = || StoreError::ObjectTooLong {
        ty,
        id,
        len: bytes.len(),
    };
    let raw_len = u32::try_from(bytes.len()).map_err(|_| too_long())?;
    let mut out = Vec::with_capacity(bytes.len() + frame::HEADER_LEN + frame::TRAILER_LEN);
    let whole = Frame {
        id,
        tag: ty.tag(),
        codec: Codec::None,
        raw_len,
        payload: bytes,
    };
    frame::encode(&whole, &mut out).map_err(|_| too_long())?;
    Ok(out)
}
