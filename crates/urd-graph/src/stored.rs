//! The records of changesets as they are stored, and the queries of the graph over records
//! read one at a time.
//!
//! See the [crate documentation](crate#records-as-bytes) for the bytes of a record.

mod record;

pub use record::{Contradiction, DecodeError, Record};
