//! The records of changesets as they are stored, and the graph answered from records read
//! one at a time.
//!
//! A [`Record`] is what is stored for a changeset: its parents and its records, as bytes
//! (see the [crate documentation](crate#records-as-bytes)). A source of records,
//! [`Records`], gives the record of one changeset at a time; [`new_record`] computes the
//! record of a new changeset from its parents' records and what it reads from a source.

mod new;
mod read;
mod record;
mod source;

pub use new::{NewRecordError, new_record};
pub use record::{Contradiction, DecodeError, Record};
pub use source::{QueryError, Records};
