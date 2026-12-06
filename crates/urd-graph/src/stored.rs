//! The records of changesets as they are stored, and the graph answered from records read
//! one at a time.
//!
//! A [`Record`] is what is stored for a changeset: its parents and its records, as bytes
//! (see the [crate documentation](crate#records-as-bytes)). A source of records,
//! [`Records`], gives the record of one changeset at a time; [`new_record`] computes the
//! record of a new changeset from its parents' records and what it reads from a source;
//! [`is_ancestor`], [`first_parent_ancestor`], [`merge_bases`] and [`range`] answer the
//! queries of a [`Graph`](crate::Graph) from the records they read (see the
//! [crate documentation](crate#queries-over-a-source)).

mod frontier;
mod new;
mod query;
mod range;
mod read;
mod record;
mod source;

pub use new::{NewRecordError, new_record};
pub use query::{first_parent_ancestor, is_ancestor, merge_bases};
pub use range::{Range, RangeState, range};
pub use record::{Contradiction, DecodeError, Record};
pub use source::{QueryError, Records};
