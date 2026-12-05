//! Values derived from changesets, computed once and stored.
//!
//! A changeset stores what changed, not what the repository looks like after it. What
//! everything else needs, such as the directory tree of a changeset, is **derived**:
//! computed from the changeset and from the values of its parents, stored, and never
//! computed again.
//!
//! This crate will hold the machinery all derived values share, and the first of them, the
//! tree of a changeset. It reads and writes only through a store
//! ([`urd_store::ObjectBackend`]); when to derive, and for which changesets, is left to its
//! callers.
