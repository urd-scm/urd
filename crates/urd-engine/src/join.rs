//! Futures run at the same time, in one task.

use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::task::Poll;

/// Runs `futures` at the same time, in the task that awaits this, and gives their outputs
/// in their order once all have ended.
///
/// Each future is polled as soon as this is: a store that starts its work when polled has
/// every call in hand before any ends, and can group them. No task is spawned. On each
/// wake, the futures not yet ended are polled again, in order; a call holds at most a few
/// thousand, so that costs little next to the work they do.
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

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::future::{Future, poll_fn};
    use std::pin::{Pin, pin};
    use std::rc::Rc;
    use std::task::{Context, Poll, Waker};

    use super::join_all;

    /// Where a future keeps the waker of its last poll.
    type Kept = Rc<Cell<Option<Waker>>>;

    /// A future that ends once it is let go, and counts its polls.
    struct Held {
        gone: Rc<Cell<bool>>,
        polls: Rc<Cell<usize>>,
        waker: Kept,
    }

    impl Future for Held {
        type Output = ();

        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
            self.polls.set(self.polls.get() + 1);
            if self.gone.get() {
                return Poll::Ready(());
            }
            self.waker.set(Some(cx.waker().clone()));
            Poll::Pending
        }
    }

    #[test]
    fn futures_that_end_one_at_a_time_cost_a_poll_each() {
        let count = 200;
        let polls = Rc::new(Cell::new(0));
        let held: Vec<(Rc<Cell<bool>>, Kept)> = (0..count)
            .map(|_| (Rc::new(Cell::new(false)), Rc::new(Cell::new(None))))
            .collect();
        let futures = held.iter().map(|(gone, waker)| Held {
            gone: gone.clone(),
            polls: polls.clone(),
            waker: waker.clone(),
        });
        let mut joined = pin!(join_all(futures));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(joined.as_mut().poll(&mut cx).is_pending());
        assert_eq!(polls.get(), count, "each polled once at first");
        // Let go one at a time, the last first, each followed by a poll of the join.
        for (gone, waker) in held.iter().rev() {
            gone.set(true);
            waker.take().unwrap().wake();
            let _ = joined.as_mut().poll(&mut cx);
        }
        assert_eq!(polls.get(), 2 * count, "one poll more each, when woken");
    }

    #[test]
    fn outputs_come_in_the_order_of_the_futures_whatever_order_they_end_in() {
        let gates: Vec<Rc<Cell<bool>>> = (0..5).map(|_| Rc::new(Cell::new(false))).collect();
        let wakers: Vec<Kept> = (0..5).map(|_| Rc::new(Cell::new(None))).collect();
        let futures = gates
            .iter()
            .zip(&wakers)
            .enumerate()
            .map(|(n, (gone, waker))| {
                let held = Held {
                    gone: gone.clone(),
                    polls: Rc::new(Cell::new(0)),
                    waker: waker.clone(),
                };
                async move {
                    held.await;
                    n * 10
                }
            });
        let mut joined = pin!(join_all(futures));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(joined.as_mut().poll(&mut cx).is_pending());
        for n in [3, 0, 4, 1] {
            gates[n].set(true);
            wakers[n].take().unwrap().wake();
            assert!(joined.as_mut().poll(&mut cx).is_pending());
        }
        gates[2].set(true);
        wakers[2].take().unwrap().wake();
        match joined.as_mut().poll(&mut cx) {
            Poll::Ready(outputs) => assert_eq!(outputs, [0, 10, 20, 30, 40]),
            Poll::Pending => panic!("every future ended"),
        }
    }

    #[test]
    fn a_future_woken_twice_before_its_poll_is_polled_once_and_ends() {
        let polls = Rc::new(Cell::new(0));
        let held: Vec<(Rc<Cell<bool>>, Kept)> = (0..2)
            .map(|_| (Rc::new(Cell::new(false)), Rc::new(Cell::new(None))))
            .collect();
        let futures = held.iter().map(|(gone, waker)| Held {
            gone: gone.clone(),
            polls: polls.clone(),
            waker: waker.clone(),
        });
        let mut joined = pin!(join_all(futures));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(joined.as_mut().poll(&mut cx).is_pending());
        assert_eq!(polls.get(), 2);
        // The first is let go, and woken twice, by two clones of its waker, before the join
        // is polled again: it is polled once, and ends.
        let (gone, waker) = &held[0];
        gone.set(true);
        let waker = waker.take().unwrap();
        waker.wake_by_ref();
        waker.wake();
        assert!(joined.as_mut().poll(&mut cx).is_pending());
        assert_eq!(polls.get(), 3, "the future woken, polled once");
        // The second is let go and woken: the join ends.
        let (gone, waker) = &held[1];
        gone.set(true);
        waker.take().unwrap().wake();
        assert!(joined.as_mut().poll(&mut cx).is_ready());
        assert_eq!(polls.get(), 4);
    }

    #[test]
    fn a_future_that_wakes_itself_is_polled_again_and_nothing_is_lost() {
        // Each yields three times, waking itself each time, as a store that waits does.
        let futures = (0..50_u32).map(|n| async move {
            for _ in 0..3 {
                let mut first = true;
                poll_fn(|cx| {
                    if std::mem::take(&mut first) {
                        cx.waker().wake_by_ref();
                        Poll::Pending
                    } else {
                        Poll::Ready(())
                    }
                })
                .await;
            }
            n
        });
        let outputs = futures_now(join_all(futures));
        assert_eq!(outputs, (0..50).collect::<Vec<_>>());
    }

    /// Polls `future` until it ends, with a waker that does nothing.
    fn futures_now<T>(future: impl Future<Output = T>) -> T {
        let mut future = pin!(future);
        let mut cx = Context::from_waker(Waker::noop());
        for _ in 0..1_000 {
            if let Poll::Ready(value) = future.as_mut().poll(&mut cx) {
                return value;
            }
        }
        panic!("the future never ended");
    }
}
