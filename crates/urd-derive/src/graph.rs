//! The graph record of a changeset as a derived value, and a store as a source of records.
//!
//! The record of a changeset is computed from its parents' records, which the framework
//! gives, and from a few records of its ancestors further down, which
//! [`new_record`] reads from the store. Both come from the mappings of `graph`: the
//! framework writes the mapping of a changeset only after those of its ancestors (rule 1 of
//! the [crate documentation](crate)), so the records a derivation reads are there.

use std::future::Future;

use urd_graph::stored::{NewRecordError, QueryError, Record, Records, new_record};
use urd_store::ObjectBackend;
use urd_types::changeset::Changeset;
use urd_types::id::ChangesetId;

use crate::{DeriveError, Derived, What, derived};

/// The graph record of a changeset: [`urd_graph::stored::Record`], as a derived value. See
/// the [crate documentation](crate#the-graph-record-of-a-changeset) for what it is.
///
/// Its mapping is named `graph`, version 1, and its value is the bytes of the record,
/// [`Record::encode`], with nothing around them.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct GraphRecord(pub Record);

impl Derived for GraphRecord {
    const NAME: &'static str = "graph";
    const VERSION: u32 = 1;

    /// [`new_record`] over the changeset's parents, in their order, with their records,
    /// reading the rest from the store through [`StoredRecords`].
    fn derive<B: ObjectBackend>(
        store: &B,
        id: ChangesetId,
        changeset: &Changeset,
        parents: &[Self],
    ) -> impl Future<Output = Result<Self, DeriveError>> + Send {
        let parents: Vec<(ChangesetId, Record)> = changeset
            .parents
            .iter()
            .zip(parents)
            .map(|(&parent, Self(record))| (parent, record.clone()))
            .collect();
        async move {
            new_record(StoredRecords::new(store), &parents)
                .await
                .map(Self)
                .map_err(|error| new_record_error(id, error))
        }
    }

    fn to_bytes(&self) -> Vec<u8> {
        self.0.encode()
    }

    fn from_bytes(bytes: &[u8]) -> Option<Self> {
        Record::decode(bytes).ok().map(Self)
    }
}

/// The error of deriving the record of `changeset`, from the error of [`new_record`]. Each
/// keeps its kind: the store's failure and a damaged mapping as the source gave them, a
/// record missing with the changeset whose record names it, and records that contradict
/// each other as damage at the changeset whose record the walk found wrong.
fn new_record_error(changeset: ChangesetId, error: NewRecordError<DeriveError>) -> DeriveError {
    match error {
        NewRecordError::Query(QueryError::Source(error)) => error,
        NewRecordError::Query(QueryError::Missing { id, needed_by }) => {
            DeriveError::MissingNamed { id, needed_by }
        }
        NewRecordError::Query(error @ QueryError::Inconsistent { id }) => {
            DeriveError::damaged(What::Mapping, id.hash(), error)
        }
        // `new_record` takes the parents' records as given, and reads no other argument.
        NewRecordError::Query(QueryError::Unknown(id)) => DeriveError::Missing {
            what: What::Mapping,
            id: id.hash(),
        },
        // A decoded changeset has distinct parents: this is not reached.
        error @ NewRecordError::DuplicateParent(_) => {
            DeriveError::damaged(What::Changeset, changeset.hash(), error)
        }
    }
}

/// The graph records of a store's changesets: each read is one mapping.
///
/// A source of records for the queries of [`urd_graph::stored`]: [`is_ancestor`],
/// [`first_parent_ancestor`], [`merge_bases`] and [`range`] run on a store with it, as they
/// are. [`Records::record`] reads the mapping of `graph` for a changeset, as [`derived`]
/// does, and derives nothing: a query over changesets whose records are not derived fails
/// with its own error, [`QueryError::Unknown`] for a changeset it was given and
/// [`QueryError::Missing`] for one a record names, and the caller derives first. It keeps
/// nothing: a query reads each record at most once already, and a cache across queries is
/// the caller's.
///
/// It is a reference to the store, and copies freely: a step of a
/// [`Range`](urd_graph::stored::Range) takes one.
///
/// # Errors
///
/// A query over it fails with [`QueryError::Source`] holding [`DeriveError::Store`] if the
/// store fails, and [`DeriveError::Damaged`] for a mapping whose bytes are not a record.
///
/// [`is_ancestor`]: urd_graph::stored::is_ancestor
/// [`first_parent_ancestor`]: urd_graph::stored::first_parent_ancestor
/// [`merge_bases`]: urd_graph::stored::merge_bases
/// [`range`]: urd_graph::stored::range
pub struct StoredRecords<'a, B> {
    store: &'a B,
}

impl<'a, B> StoredRecords<'a, B> {
    /// The records of the changesets of `store`.
    pub const fn new(store: &'a B) -> Self {
        Self { store }
    }
}

impl<B> Clone for StoredRecords<'_, B> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<B> Copy for StoredRecords<'_, B> {}

impl<B: ObjectBackend> Records for StoredRecords<'_, B> {
    type Error = DeriveError;

    fn record(
        &mut self,
        id: ChangesetId,
    ) -> impl Future<Output = Result<Option<Record>, DeriveError>> + Send {
        let store = self.store;
        async move {
            let record = derived::<GraphRecord, B>(store, id).await?;
            Ok(record.map(|GraphRecord(record)| record))
        }
    }
}
