//! Revisions on the command line: the grammar is [`urd_view::revision`]'s, shared with the
//! server, and re-exported here; this module adds what the command line says of it, the
//! topic of `urd help revisions` and the failure of a text that is not a revision.
//!
//! ```text
//! revision  =  base { "~" [ count ] }
//! base      =  "@"                          ; the changeset of the working copy
//!           |  hex                          ; 4 to 64 hex digits: the start of a changeset's id
//!           |  name                         ; a ref, else a tag
//!           |  "ref#" name  |  "tag#" name  ; a ref only, a tag only
//!           |  source "#" id                ; a commit of an imported source, by its id there
//! at-path   =  revision ":" [ path ]        ; names separated by "/", from the top
//! ```
//!
//! Finding the changeset that a revision names is the repository's work (see
//! [`resolve`](crate::resolve)).

pub use urd_view::revision::{AtPath, Base, Expected, MIN_PREFIX_DIGITS, Revision, RevisionError};

use crate::failure::{Details, Failure};

/// What `urd help revisions` says: the grammar, with an example of each form.
pub const TOPIC: &str = "\
A revision names a changeset. Commands that take one (log, show, diff, cat, ls, export
--has) read it this way:

  @               the changeset the working copy is at: the head of the workspace
  1a2b3c4d        the changeset whose id starts with these 4 to 64 hex digits
  1A2B3C4D        the same, in upper case: an id only, never a name
  main            the ref main, or if there is no such ref, the tag main
  ref#main        the ref main only
  tag#v2.40.0     the tag v2.40.0 only
  git#1a2b3c4     the changeset the commit of the source git whose id there starts with
                  these 4 to 128 hex digits became, or whose whole id they are
  main~2          two first parents back from the ref main; after any revision
  @~2~1           three back: counts add up; `~` alone is `~1`

A path in a changeset follows a revision after `:`, from the top of the working copy:
`main:src/lib.rs`, `@:` for the top itself.

A name is the name of a ref or a tag: parts separated by `/`, each of lowercase letters,
digits, `.`, `_` and `-`, starting with a letter or a digit. Hex digits written in lowercase
may be a name too (`2024`, `cafe`): if they name a ref or a tag and start the id of a
changeset, the revision is refused as ambiguous, with each form that names one alone. A
source is the name an import keeps what it imported under: `git` unless `--source` named
another. `ref` and `tag` never name a source.

`urd refs` and `urd tags` list the names; `urd log` and `urd show` give the names of each
changeset, and `urd show` the commit an imported one came from, as `git#` and its id.
";

/// What every refusal of a revision hints at: the forms, with an example of each.
pub const FORMS_HINT: &str = "a revision is `@`, the changeset of the working copy; the start \
     of a changeset's id, of 4 to 64 hex digits (`1a2b3c4d`); a ref, or else a tag (`main`); \
     `ref#main` or `tag#v1.0`, a ref or a tag only; or `git#1a2b3c4`, a commit imported from \
     the source `git` by the start of its id there. `~N` after it goes N first parents back \
     (`@~2`), and `REVISION:PATH` names a path in it. `urd help revisions` tells more";

/// The failure `invalid-revision` of `text`, which `error` is about.
pub fn failure(error: RevisionError, text: &str) -> Failure {
    Failure::new(
        format!("invalid revision `{text}`: {error}"),
        Some(FORMS_HINT.to_owned()),
        Details::InvalidRevision {
            text: text.to_owned(),
            position: error.position,
            expected: error.expected.to_string(),
        },
    )
}

/// Parses a revision for a command.
///
/// # Errors
///
/// `invalid-revision` if `text` is not one.
pub fn revision(text: &str) -> Result<Revision, Failure> {
    text.parse()
        .map_err(|error: RevisionError| failure(error, text))
}

/// Parses `revision:path` for a command.
///
/// # Errors
///
/// `invalid-revision` if `text` is not one.
pub fn at_path(text: &str) -> Result<AtPath, Failure> {
    text.parse()
        .map_err(|error: RevisionError| failure(error, text))
}
