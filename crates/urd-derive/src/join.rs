//! Futures run at the same time, in one task.
//!
//! The same code as the join of `urd-engine`, with the same tests: a helper of each crate,
//! part of neither's interface. A change to one is a change to both.

use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Wake, Waker};

/// Runs `futures` at the same time, in the task that awaits this, and gives their outputs
/// in their order once all have ended.
///
/// Each future is polled as soon as this is, in order: a store that starts its work when
/// polled has every call in hand before any ends, and can serve them side by side. No task
/// is spawned. Each future has a waker of its own, and on each wake only the futures woken
/// since are polled again, in the order they were woken: futures that end one at a time
/// cost a poll each, not a poll of every one still pending.
pub(crate) async fn join_all<F: Future>(futures: impl IntoIterator<Item = F>) -> Vec<F::Output> {
    let mut running: Vec<Option<Pin<Box<F>>>> =
        futures.into_iter().map(|f| Some(Box::pin(f))).collect();
    let count = running.len();
    let mut outputs: Vec<Option<F::Output>> = running.iter().map(|_| None).collect();
    let woken = Arc::new(Woken(Mutex::new(Pending {
        ready: (0..count).collect(),
        marked: vec![true; count],
        task: None,
    })));
    let wakers: Vec<Waker> = (0..count)
        .map(|index| {
            Waker::from(Arc::new(One {
                index,
                woken: woken.clone(),
            }))
        })
        .collect();
    let mut left = count;
    poll_fn(|cx| {
        let ready = woken.take(cx.waker());
        for index in ready {
            let (Some(slot), Some(output), Some(waker)) = (
                running.get_mut(index),
                outputs.get_mut(index),
                wakers.get(index),
            ) else {
                continue;
            };
            let Some(future) = slot else { continue };
            if let Poll::Ready(value) = future.as_mut().poll(&mut Context::from_waker(waker)) {
                *output = Some(value);
                *slot = None;
                left -= 1;
            }
        }
        if left == 0 {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
    .await;
    // Every slot ended with an output.
    outputs.into_iter().flatten().collect()
}

/// The futures woken since they were last polled, shared with their wakers.
struct Woken(Mutex<Pending>);

struct Pending {
    /// The futures woken, in the order of their wakes, each once.
    ready: Vec<usize>,
    /// Whether each future is in `ready`.
    marked: Vec<bool>,
    /// The waker of the task that runs them.
    task: Option<Waker>,
}

impl Woken {
    fn lock(&self) -> MutexGuard<'_, Pending> {
        // Each change is whole before the lock is let go.
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The futures to poll now, as the task whose waker is `task` polls them.
    fn take(&self, task: &Waker) -> Vec<usize> {
        let mut pending = self.lock();
        if !pending
            .task
            .as_ref()
            .is_some_and(|known| known.will_wake(task))
        {
            pending.task = Some(task.clone());
        }
        let ready = std::mem::take(&mut pending.ready);
        for &index in &ready {
            if let Some(marked) = pending.marked.get_mut(index) {
                *marked = false;
            }
        }
        ready
    }
}

/// The waker of one future: marks it woken, then wakes the task.
struct One {
    index: usize,
    woken: Arc<Woken>,
}

impl Wake for One {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        let task = {
            let mut pending = self.woken.lock();
            if let Some(marked) = pending.marked.get_mut(self.index)
                && !*marked
            {
                *marked = true;
                pending.ready.push(self.index);
            }
            pending.task.clone()
        };
        if let Some(task) = task {
            task.wake();
        }
    }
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

    #[test]
    fn every_wake_from_another_thread_reaches_the_task_that_runs_the_join() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let (senders, receivers): (Vec<_>, Vec<_>) = (0..64_u32)
                .map(|_| tokio::sync::oneshot::channel::<u32>())
                .unzip();
            let (started, polled) = tokio::sync::oneshot::channel::<()>();
            let joined = tokio::spawn(async move {
                let _ = started.send(());
                join_all(
                    receivers
                        .into_iter()
                        .map(|receiver| async move { receiver.await.unwrap_or(u32::MAX) }),
                )
                .await
            });
            polled.await.unwrap();
            // Each answer comes from a task of its own, after some turns of the scheduler,
            // on whichever thread runs it.
            for (n, sender) in (0..).zip(senders) {
                tokio::spawn(async move {
                    for _ in 0..n % 4 {
                        tokio::task::yield_now().await;
                    }
                    let _ = sender.send(n);
                });
            }
            let outputs = tokio::time::timeout(std::time::Duration::from_secs(10), joined)
                .await
                .expect("a wake was lost: the join never ended")
                .unwrap();
            assert_eq!(outputs, (0..64).collect::<Vec<_>>());
        });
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
