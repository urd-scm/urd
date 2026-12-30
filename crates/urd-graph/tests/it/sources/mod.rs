//! Sources of records for the tests, and a way to run the queries over them.
//!
//! Every source here answers at once, so the future of a query over one is ready at its
//! first poll: [`now`] polls it once, and needs no executor.

#![allow(
    dead_code,
    reason = "each test file uses its own part of the shared helpers"
)]
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers may panic on bad fixtures"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::future::{self, Future};
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use urd_graph::Graph;
use urd_graph::stored::{Record, Records};
use urd_types::id::ChangesetId;

/// The output of `future`, which must be ready at its first poll.
pub(crate) fn now<T>(future: impl Future<Output = T>) -> T {
    match pin!(future)
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
    {
        Poll::Ready(output) => output,
        Poll::Pending => panic!("a query waited on a source that is always ready"),
    }
}

/// The record of `id` in `graph`, from the graph as a source.
pub(crate) fn stored(graph: &Graph, id: ChangesetId) -> Record {
    let mut source = graph;
    let Ok(record) = now(Records::record(&mut source, id));
    record.unwrap()
}

/// Records in memory.
#[derive(Clone, Debug, Default)]
pub(crate) struct Map(pub(crate) BTreeMap<ChangesetId, Record>);

impl Records for Map {
    type Error = Infallible;

    fn record(
        &mut self,
        id: ChangesetId,
    ) -> impl Future<Output = Result<Option<Record>, Infallible>> + Send {
        future::ready(Ok(self.0.get(&id).cloned()))
    }
}

impl Records for &Map {
    type Error = Infallible;

    fn record(
        &mut self,
        id: ChangesetId,
    ) -> impl Future<Output = Result<Option<Record>, Infallible>> + Send {
        future::ready(Ok(self.0.get(&id).cloned()))
    }
}

/// A source that passes reads to another, and fails the test past `cap` reads: a query
/// over it must end before.
#[derive(Debug)]
pub(crate) struct Capped<S> {
    inner: S,
    reads: usize,
    cap: usize,
}

impl<S> Capped<S> {
    pub(crate) fn new(inner: S, cap: usize) -> Self {
        Self {
            inner,
            reads: 0,
            cap,
        }
    }
}

impl<S: Records> Records for Capped<S> {
    type Error = S::Error;

    fn record(
        &mut self,
        id: ChangesetId,
    ) -> impl Future<Output = Result<Option<Record>, S::Error>> + Send {
        self.reads += 1;
        assert!(
            self.reads <= self.cap,
            "a query read more than {} records",
            self.cap
        );
        self.inner.record(id)
    }
}

/// A source that passes reads to another, keeps the ids it was asked for in order, and
/// fails the test on a second read of one id: a query reads a record at most once.
#[derive(Debug)]
pub(crate) struct Strict<S> {
    pub(crate) inner: S,
    pub(crate) read: Vec<ChangesetId>,
    seen: BTreeSet<ChangesetId>,
}

impl<S> Strict<S> {
    pub(crate) fn new(inner: S) -> Self {
        Self {
            inner,
            read: Vec::new(),
            seen: BTreeSet::new(),
        }
    }

    /// The number of records read so far.
    pub(crate) fn count(&self) -> u64 {
        self.read.len() as u64
    }
}

impl<S: Records> Records for Strict<S> {
    type Error = S::Error;

    fn record(
        &mut self,
        id: ChangesetId,
    ) -> impl Future<Output = Result<Option<Record>, S::Error>> + Send {
        assert!(self.seen.insert(id), "the record of {id} was read twice");
        self.read.push(id);
        self.inner.record(id)
    }
}

/// Why a [`FailAt`] source failed: at its `n`th read, counted from 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Failed(pub(crate) usize);

/// A source that fails at its `n`th read, counted from 1, and passes the others to
/// `inner`.
#[derive(Debug)]
pub(crate) struct FailAt<S> {
    pub(crate) inner: S,
    pub(crate) n: usize,
    pub(crate) reads: usize,
}

impl<S> FailAt<S> {
    pub(crate) fn new(inner: S, n: usize) -> Self {
        Self { inner, n, reads: 0 }
    }
}

impl<S: Records<Error = Infallible>> Records for FailAt<S> {
    type Error = Failed;

    fn record(
        &mut self,
        id: ChangesetId,
    ) -> impl Future<Output = Result<Option<Record>, Failed>> + Send {
        self.reads += 1;
        let n = self.reads;
        let fail = n == self.n;
        let read = self.inner.record(id);
        async move {
            if fail {
                return Err(Failed(n));
            }
            let Ok(record) = read.await;
            Ok(record)
        }
    }
}

/// A source that has no record for `missing`, and passes the other reads to `inner`.
#[derive(Debug)]
pub(crate) struct Without<S> {
    pub(crate) inner: S,
    pub(crate) missing: ChangesetId,
}

impl<S: Records> Records for Without<S> {
    type Error = S::Error;

    fn record(
        &mut self,
        id: ChangesetId,
    ) -> impl Future<Output = Result<Option<Record>, S::Error>> + Send {
        let missing = id == self.missing;
        let read = self.inner.record(id);
        async move {
            let record = read.await?;
            Ok(if missing { None } else { record })
        }
    }
}
