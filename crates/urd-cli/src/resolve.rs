//! Revisions resolved to changesets: what a revision names in a repository.
//!
//! The grammar is [`revision`](crate::revision)'s; this module asks the engine what a
//! revision names:
//!
//! - `@` is the head of the workspace `default`. In a repository without history it names
//!   nothing: `unknown-revision`, reason `no-history`. A command whose revision has a
//!   default (`urd log`, `urd diff`) asks [`Resolver::head`] instead, and answers with
//!   nothing.
//! - Hex digits are the start of an id: the engine gives the known changesets whose ids
//!   start with them. None is `unknown-revision`, reason `no-match`; several is
//!   `ambiguous-revision`, with the first ten ids and whether there are more. A revision
//!   never names the first of several: what it named would change as the repository grows.
//! - `~N` goes `N` first parents back; past the first changeset of the line,
//!   `unknown-revision`, reason `past-root`.
//!
//! Each failure carries the text of the revision as it was written.

use urd_engine::{Found, RepoApi, WorkspaceName};
use urd_types::id::{ChangesetId, IdPrefix};

use crate::commands::commit::short;
use crate::failure::{Details, Failure};
use crate::repo::engine_failure;
use crate::repository::Location;
use crate::revision::{Base, Revision};

/// Resolves the revisions of one command against a repository, through `api`. The head of
/// the workspace `default` is read once, when a revision first needs it.
#[derive(Debug)]
pub struct Resolver<'a, A> {
    api: &'a A,
    location: &'a Location,
    /// The head, once read.
    head: Head,
}

/// The head of the workspace `default`, as far as a resolver knows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Head {
    /// Not read yet.
    Unread,
    /// Read: `None` in a repository without history.
    Read(Option<ChangesetId>),
}

impl<'a, A: RepoApi> Resolver<'a, A> {
    /// A resolver of the revisions of the repository at `location`, through `api`.
    pub fn new(api: &'a A, location: &'a Location) -> Self {
        Self {
            api,
            location,
            head: Head::Unread,
        }
    }

    /// The head of the workspace `default`: `None` in a repository without history.
    ///
    /// # Errors
    ///
    /// The failures of the engine.
    pub async fn head(&mut self) -> Result<Option<ChangesetId>, Failure> {
        if let Head::Read(head) = self.head {
            return Ok(head);
        }
        let workspace = self
            .api
            .workspace(&WorkspaceName::default_workspace())
            .await
            .map_err(|error| engine_failure(&error, self.location))?;
        let head = workspace.and_then(|workspace| workspace.head);
        self.head = Head::Read(head);
        Ok(head)
    }

    /// The changeset that `revision`, written `text`, names.
    ///
    /// # Errors
    ///
    /// `unknown-revision` and `ambiguous-revision`, as the [module documentation](self)
    /// says; the failures of the engine.
    pub async fn resolve(
        &mut self,
        text: &str,
        revision: &Revision,
    ) -> Result<ChangesetId, Failure> {
        let base = match revision.base {
            Base::WorkingCopy => self.head().await?.ok_or_else(|| no_history(text))?,
            Base::Prefix(prefix) => self.find(text, &prefix).await?,
        };
        if revision.back == 0 {
            return Ok(base);
        }
        self.api
            .first_parent_ancestor(base, revision.back)
            .await
            .map_err(|error| engine_failure(&error, self.location))?
            .ok_or_else(|| past_root(text, base, revision.back))
    }

    /// Parses `text` as a revision and resolves it.
    ///
    /// # Errors
    ///
    /// `invalid-revision` if it is not one; the failures of [`resolve`](Self::resolve).
    pub async fn parse(&mut self, text: &str) -> Result<ChangesetId, Failure> {
        let revision = crate::revision::revision(text)?;
        self.resolve(text, &revision).await
    }

    /// The one known changeset whose id starts with `prefix`.
    async fn find(&self, text: &str, prefix: &IdPrefix) -> Result<ChangesetId, Failure> {
        match self
            .api
            .find_changesets(prefix)
            .await
            .map_err(|error| engine_failure(&error, self.location))?
        {
            Found::One(id) => Ok(id),
            Found::None => Err(no_match(text, prefix)),
            Found::Several { first, more } => Err(ambiguous(text, prefix, &first, more)),
        }
    }
}

/// The hint of a revision that names nothing.
const LOG_HINT: &str = "`urd log` shows the history";

/// The failure of `@`, written `text`, in a repository without history.
fn no_history(text: &str) -> Failure {
    Failure::new(
        format!("unknown revision `{text}`: the repository has no history yet"),
        Some("`urd commit` makes the first changeset".to_owned()),
        Details::UnknownRevision {
            text: text.to_owned(),
            reason: "no-history",
            from: None,
        },
    )
}

/// The failure of `text`, whose digits `prefix` start no known changeset's id.
fn no_match(text: &str, prefix: &IdPrefix) -> Failure {
    Failure::new(
        format!("unknown revision `{text}`: no changeset's id starts with {prefix}"),
        Some(LOG_HINT.to_owned()),
        Details::UnknownRevision {
            text: text.to_owned(),
            reason: "no-match",
            from: None,
        },
    )
}

/// The failure of `text`, which goes `back` first parents back from `from`, past the first
/// changeset of its line.
fn past_root(text: &str, from: ChangesetId, back: u64) -> Failure {
    Failure::new(
        format!(
            "unknown revision `{text}`: the line of first parents of {} ends before {back} \
             steps back",
            short(&from)
        ),
        Some(LOG_HINT.to_owned()),
        Details::UnknownRevision {
            text: text.to_owned(),
            reason: "past-root",
            from: Some(from.to_string()),
        },
    )
}

/// The failure of `text`, whose digits `prefix` start the ids of several changesets: the
/// first of them, `first`, and more if `more`.
fn ambiguous(text: &str, prefix: &IdPrefix, first: &[ChangesetId], more: bool) -> Failure {
    let mut shown: Vec<String> = first.iter().map(short).collect();
    if more {
        shown.push("and more".to_owned());
    }
    Failure::new(
        format!("ambiguous revision `{text}`: the ids of several changesets start with {prefix}"),
        Some(format!(
            "give more digits of the id: {prefix} starts {}",
            shown.join(", ")
        )),
        Details::AmbiguousRevision {
            text: text.to_owned(),
            matches: first.iter().map(ToString::to_string).collect(),
            more,
        },
    )
}
