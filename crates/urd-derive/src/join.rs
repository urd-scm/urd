//! Futures run at the same time, in one task.

use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::task::Poll;

/// Runs `futures` at the same time, in the task that awaits this, and gives their outputs
/// in their order once all have ended.
///
/// Each future is polled as soon as this is: a store that starts its work when polled has
/// every call in hand before any ends, and can serve them side by side. No task is spawned.
/// On each wake, the futures not yet ended are polled again, in order: a caller gives a few
/// hundred at most, so that costs little next to the work they do.
pub(crate) async fn join_all<F: Future>(futures: impl IntoIterator<Item = F>) -> Vec<F::Output> {
    let mut running: Vec<Option<Pin<Box<F>>>> =
        futures.into_iter().map(|f| Some(Box::pin(f))).collect();
    let mut outputs: Vec<Option<F::Output>> = running.iter().map(|_| None).collect();
    poll_fn(|cx| {
        let mut pending = false;
        for (slot, output) in running.iter_mut().zip(outputs.iter_mut()) {
            let Some(future) = slot else { continue };
            match future.as_mut().poll(cx) {
                Poll::Ready(value) => {
                    *output = Some(value);
                    *slot = None;
                }
                Poll::Pending => pending = true,
            }
        }
        if pending {
            Poll::Pending
        } else {
            Poll::Ready(())
        }
    })
    .await;
    // Every slot ended with an output.
    outputs.into_iter().flatten().collect()
}
