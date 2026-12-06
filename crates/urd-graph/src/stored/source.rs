//! Where the records come from: a source, and why a query over it fails.

use std::convert::Infallible;
use std::fmt;
use std::future;

use urd_types::id::ChangesetId;

use crate::Graph;
use crate::stored::Record;

/// Gives the record of a changeset, one at a time: a store on disk, a store across a
/// network, a map in memory, a [`Graph`].
///
/// A source may have to wait for a disk or a network before it answers, so it answers
/// with a future. The queries ask for one record at a time, never ahead, and at most once
/// per record in one query; they check each record they are given against the records that
/// point to it, so a source may give whatever it holds (see the
/// [crate documentation](crate#queries-over-a-source)).
///
/// ```
/// use std::collections::BTreeMap;
/// use std::convert::Infallible;
/// use std::future::{self, Future};
///
/// use urd_graph::stored::{Record, Records};
/// use urd_types::id::ChangesetId;
///
/// /// Records in memory, by changeset.
/// struct Memory(BTreeMap<ChangesetId, Record>);
///
/// impl Records for Memory {
///     type Error = Infallible;
///
///     fn record(
///         &mut self,
///         id: ChangesetId,
///     ) -> impl Future<Output = Result<Option<Record>, Infallible>> + Send {
///         future::ready(Ok(self.0.get(&id).cloned()))
///     }
/// }
/// ```
pub trait Records {
    /// Why the source failed. Queries pass it through untouched, apart from what they find
    /// wrong with the records themselves ([`QueryError`]).
    type Error;

    /// The record of changeset `id`, or `None` if this changeset has no record.
    fn record(
        &mut self,
        id: ChangesetId,
    ) -> impl Future<Output = Result<Option<Record>, Self::Error>> + Send;
}

impl<R: Records + ?Sized> Records for &mut R {
    type Error = R::Error;

    fn record(
        &mut self,
        id: ChangesetId,
    ) -> impl Future<Output = Result<Option<Record>, Self::Error>> + Send {
        (**self).record(id)
    }
}

/// The dense graph answers from its own records, at once. So one code answers queries
/// over a graph in memory and over records read one at a time.
impl Records for &Graph {
    type Error = Infallible;

    fn record(
        &mut self,
        id: ChangesetId,
    ) -> impl Future<Output = Result<Option<Record>, Infallible>> + Send {
        future::ready(Ok(stored(self, id)))
    }
}

/// The record of changeset `id` in `graph`, with 64-bit counts.
fn stored(graph: &Graph, id: ChangesetId) -> Option<Record> {
    let record = graph.record(id).ok()?;
    let parents = graph.parents(id).ok()?;
    Some(Record {
        parents,
        generation: u64::from(record.generation),
        p1_depth: u64::from(record.p1_depth),
        p1_skew: record.p1_skew,
        skip_parent: record.skip_parent,
        skip_depth: u64::from(record.skip_depth),
        skip_skew: record.skip_skew,
    })
}

/// Why a query over a source of records failed. A caller can tell a failing source from
/// wrong arguments and from wrong records.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueryError<E> {
    /// The source failed, with this error, passed through untouched.
    Source(E),
    /// A changeset given to the query has no record.
    Unknown(ChangesetId),
    /// A record names a changeset that has none.
    Missing {
        /// The changeset without a record.
        id: ChangesetId,
        /// The changeset whose record names it.
        needed_by: ChangesetId,
    },
    /// The record of `id` contradicts itself, or a record it names: a hop from it does
    /// not go down (see the [crate documentation](crate#why-any-source-ends)).
    Inconsistent {
        /// The changeset whose record the query found wrong.
        id: ChangesetId,
    },
}

impl<E: fmt::Display> fmt::Display for QueryError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Source(error) => write!(f, "reading a record: {error}"),
            Self::Unknown(id) => write!(f, "changeset {id} has no record"),
            Self::Missing { id, needed_by } => write!(
                f,
                "changeset {id}, which the record of {needed_by} names, has no record"
            ),
            Self::Inconsistent { id } => write!(
                f,
                "the record of changeset {id} contradicts itself or a record it names"
            ),
        }
    }
}

impl<E: std::error::Error + 'static> std::error::Error for QueryError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Source(error) => Some(error),
            _ => None,
        }
    }
}
