//! Revisions resolved to changesets: what a revision names in a repository.
//!
//! The grammar is [`revision`](crate::revision)'s, and what a revision names is asked of the
//! engine by [`urd_view::resolve`], shared with the server; this module says each failure as
//! the command line does:
//!
//! - `@` is the head of the workspace `default`. In a repository without history it names
//!   nothing: `unknown-revision`, reason `no-history`. A command whose revision has a
//!   default (`urd log`, `urd diff`) asks [`Resolver::head`] instead, and answers with
//!   nothing.
//! - Hex digits are the start of an id: the engine gives the known changesets whose ids
//!   start with them. None is `unknown-revision`, reason `no-match`; several is
//!   `ambiguous-revision`, with the first ten ids and whether there are more. A revision
//!   never names the first of several: what it named would change as the repository grows.
//! - A name is a ref, else a tag: neither is `unknown-revision`, reason `no-name`; both is
//!   `ambiguous-revision`, whose `forms` are `ref#NAME` and `tag#NAME`. `ref#NAME` names a
//!   ref only (reason `no-ref` if there is none), `tag#NAME` a tag only (reason `no-tag`).
//! - Hex digits in lowercase may be a name too (`2024`): they are looked up as both, and if
//!   they name a ref or a tag and start the id of a changeset, they are `ambiguous-revision`
//!   with every form: `ref#NAME`, `tag#NAME`, and the ids. Written in upper case, they are
//!   an id only.
//! - `source#id` is looked up in the map of the source: the changeset the commit whose id
//!   starts with `id` became. A whole id names its commit, even when longer ids of the
//!   source start with it. None is `unknown-revision`, reason `unknown-source` when nothing
//!   was imported from the source, `not-mapped` otherwise; several is `ambiguous-revision`,
//!   with the ids of the source's commits.
//! - `~N` goes `N` first parents back from what the base names; past the first changeset of
//!   the line, `unknown-revision`, reason `past-root`.
//!
//! Each failure carries the text of the revision as it was written. Each lookup is one read
//! or one scan of the metadata store: a ref, a tag, the ids a prefix starts, or the entries
//! of a map; the ref and the tag of a name are read at the same time.

use urd_engine::{RefName, RepoApi, SourceId, SourceIdPrefix, SourceName};
use urd_types::id::{ChangesetId, IdPrefix};
use urd_view::resolve::{self as shared, Ambiguity, Unresolved};

use crate::commands::commit::short;
use crate::failure::{Details, Failure};
use crate::repo::engine_failure;
use crate::repository::Location;
use crate::revision::{MIN_PREFIX_DIGITS, Revision};

/// Resolves the revisions of one command against a repository, through `api`. The head of
/// the workspace `default` is read once, when a revision first needs it.
#[derive(Debug)]
pub struct Resolver<'a, A> {
    inner: shared::Resolver<'a, A>,
    location: &'a Location,
}

impl<'a, A: RepoApi> Resolver<'a, A> {
    /// A resolver of the revisions of the repository at `location`, through `api`.
    pub fn new(api: &'a A, location: &'a Location) -> Self {
        Self {
            inner: shared::Resolver::new(api),
            location,
        }
    }

    /// A resolver of the revisions of the repository at `location`, through `api`, whose
    /// `@` is `head`: of a virtual working copy, whose head its daemon keeps.
    pub fn with_head(api: &'a A, location: &'a Location, head: Option<ChangesetId>) -> Self {
        Self {
            inner: shared::Resolver::with_head(api, head),
            location,
        }
    }

    /// The head of the workspace `default`: `None` in a repository without history.
    ///
    /// # Errors
    ///
    /// The failures of the engine.
    pub async fn head(&mut self) -> Result<Option<ChangesetId>, Failure> {
        self.inner
            .head()
            .await
            .map_err(|error| engine_failure(&error, self.location))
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
        self.inner
            .resolve(revision)
            .await
            .map_err(|unresolved| failure(text, unresolved, self.location))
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
}

/// The failure of `text`, which names no changeset or more than one, as `unresolved` says,
/// in the repository at `location`.
fn failure(text: &str, unresolved: Unresolved, location: &Location) -> Failure {
    match unresolved {
        Unresolved::NoHistory => no_history(text),
        Unresolved::NoMatch { prefix } => no_match(text, &prefix),
        Unresolved::NoName { name } => no_name(text, &name),
        Unresolved::NoRef { .. } => no_such(text, "no-ref", "no ref has that name", "`urd refs`"),
        Unresolved::NoTag { .. } => no_such(text, "no-tag", "no tag has that name", "`urd tags`"),
        Unresolved::UnknownSource { source } => Failure::new(
            format!("unknown revision `{text}`: nothing was imported from a source `{source}`"),
            Some(
                "`urd import git` keeps what it imports under the source `git`, or the one \
                 `--source` names"
                    .to_owned(),
            ),
            Details::UnknownRevision {
                text: text.to_owned(),
                reason: "unknown-source",
                from: None,
            },
        ),
        Unresolved::NotMapped { source, id } => Failure::new(
            format!(
                "unknown revision `{text}`: no commit imported from `{source}` has an id that \
                 starts with {id}"
            ),
            Some("`urd import git` imports what is new".to_owned()),
            Details::UnknownRevision {
                text: text.to_owned(),
                reason: "not-mapped",
                from: None,
            },
        ),
        Unresolved::PastRoot { from, back } => past_root(text, from, back),
        Unresolved::Ambiguous(ambiguity) => ambiguous_failure(text, &ambiguity),
        Unresolved::Failed(error) => engine_failure(&error, location),
    }
}

/// The failure of `text`, which names more than one thing, as `ambiguity` says.
fn ambiguous_failure(text: &str, ambiguity: &Ambiguity) -> Failure {
    let forms = ambiguity.forms();
    match ambiguity {
        Ambiguity::Ids {
            prefix,
            first,
            more,
        } => ambiguous(
            text,
            &format!("the ids of several changesets start with {prefix}"),
            &forms,
            &Matches::of(prefix, first, *more),
        ),
        Ambiguity::RefAndTag { .. } => ambiguous(
            text,
            "a ref and a tag have that name",
            &forms,
            &Matches::none(),
        ),
        Ambiguity::NameAndIds {
            reference,
            tag,
            prefix,
            first,
            more,
            ..
        } => {
            let what = match (reference, tag) {
                (true, true) => "a ref and a tag have",
                (true, false) => "a ref has",
                (false, true) => "a tag has",
                (false, false) => "nothing has",
            };
            let ids = Matches::of(prefix, first, *more);
            let starts = if ids.ids.len() == 1 {
                "the id of a changeset"
            } else {
                "the ids of several changesets"
            };
            ambiguous(
                text,
                &format!("{what} that name, and it starts {starts}"),
                &forms,
                &ids,
            )
        }
        Ambiguity::Mapped {
            source,
            prefix,
            first,
            more,
        } => {
            let ids: Vec<&SourceId> = first.iter().map(|(found, _)| found).collect();
            ambiguous(
                text,
                &format!("the ids of several commits of `{source}` start with {prefix}"),
                &forms,
                &Matches::of_source(source, prefix, &ids, *more),
            )
        }
    }
}

/// The failure of the name `name`, written `text`, which no ref or tag has.
fn no_name(text: &str, name: &RefName) -> Failure {
    let hint = if name.as_str().len() < MIN_PREFIX_DIGITS
        && name.as_str().bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        "`urd refs` and `urd tags` list them; the start of a changeset's id has at least 4 \
         digits"
    } else {
        "`urd refs` and `urd tags` list them"
    };
    Failure::new(
        format!("unknown revision `{text}`: no ref or tag has that name"),
        Some(hint.to_owned()),
        Details::UnknownRevision {
            text: text.to_owned(),
            reason: "no-name",
            from: None,
        },
    )
}

/// The ids that the digits of an ambiguous revision start: whole for a program, as a person
/// gives them.
struct Matches {
    /// The whole ids, in the order of ids.
    ids: Vec<String>,
    /// What a person gives to name each: the first digits.
    shown: Vec<String>,
    /// Whether more follow them.
    more: bool,
    /// The digits they start with, for a person.
    prefix: String,
}

impl Matches {
    fn none() -> Self {
        Self {
            ids: Vec::new(),
            shown: Vec::new(),
            more: false,
            prefix: String::new(),
        }
    }

    fn of(prefix: &IdPrefix, ids: &[ChangesetId], more: bool) -> Self {
        Self {
            ids: ids.iter().map(ToString::to_string).collect(),
            shown: ids.iter().map(short).collect(),
            more,
            prefix: prefix.to_string(),
        }
    }

    fn of_source(
        source: &SourceName,
        prefix: &SourceIdPrefix,
        ids: &[&SourceId],
        more: bool,
    ) -> Self {
        Self {
            ids: ids.iter().map(ToString::to_string).collect(),
            shown: ids
                .iter()
                .map(|id| {
                    let mut text = id.to_string();
                    text.truncate(crate::commands::commit::SHORT_ID_DIGITS);
                    format!("{source}#{text}")
                })
                .collect(),
            more,
            prefix: prefix.to_string(),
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

/// The failure of `text`, a ref or a tag only that is not there: `reason`, said `why`; the
/// command `lists` lists what is there.
fn no_such(text: &str, reason: &'static str, why: &str, lists: &str) -> Failure {
    Failure::new(
        format!("unknown revision `{text}`: {why}"),
        Some(format!("{lists} lists them")),
        Details::UnknownRevision {
            text: text.to_owned(),
            reason,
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

/// The failure of `text`, which names several things, as `why` says: those `forms` name
/// alone, and the ids its digits start, `ids`.
fn ambiguous(text: &str, why: &str, forms: &[String], ids: &Matches) -> Failure {
    let mut ways: Vec<String> = forms.iter().map(|form| format!("`{form}`")).collect();
    if !ids.ids.is_empty() {
        let mut shown = ids.shown.clone();
        if ids.more {
            shown.push("and more".to_owned());
        }
        let digits = if forms.is_empty() {
            "give more digits of the id"
        } else {
            "more digits of an id"
        };
        ways.push(format!(
            "{digits}: {} starts {}",
            ids.prefix,
            shown.join(", ")
        ));
    }
    let hint = if forms.is_empty() {
        ways.join("")
    } else {
        format!("name one of them: {}", ways.join(", or "))
    };
    Failure::new(
        format!("ambiguous revision `{text}`: {why}"),
        Some(hint),
        Details::AmbiguousRevision {
            text: text.to_owned(),
            matches: ids.ids.clone(),
            more: ids.more,
            forms: forms.to_vec(),
        },
    )
}
