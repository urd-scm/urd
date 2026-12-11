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

use urd_engine::{
    Found, FoundMapped, RefName, RepoApi, SourceId, SourceIdPrefix, SourceName, WorkspaceName,
};
use urd_types::id::{ChangesetId, IdPrefix};

use crate::commands::commit::short;
use crate::failure::{Details, Failure};
use crate::repo::engine_failure;
use crate::repository::Location;
use crate::revision::{Base, MIN_PREFIX_DIGITS, Revision};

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

/// What a name names: the ref's head and the tag's changeset, each if there is one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Named {
    reference: Option<ChangesetId>,
    tag: Option<ChangesetId>,
}

impl Named {
    /// The forms that name each of them alone: `ref#NAME`, `tag#NAME`.
    fn forms(self, name: &RefName) -> Vec<String> {
        let mut forms = Vec::new();
        if self.reference.is_some() {
            forms.push(format!("ref#{name}"));
        }
        if self.tag.is_some() {
            forms.push(format!("tag#{name}"));
        }
        forms
    }

    /// What has the name, for a person: `a ref`, `a tag`, `a ref and a tag`.
    fn what(self) -> &'static str {
        match (self.reference.is_some(), self.tag.is_some()) {
            (true, true) => "a ref and a tag have",
            (true, false) => "a ref has",
            (false, true) => "a tag has",
            (false, false) => "nothing has",
        }
    }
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
        let base = match &revision.base {
            Base::WorkingCopy => self.head().await?.ok_or_else(|| no_history(text))?,
            Base::Prefix {
                prefix,
                also_name: false,
            } => self.find(text, prefix).await?,
            Base::Prefix {
                prefix,
                also_name: true,
            } => self.hex(text, prefix).await?,
            Base::Name(name) => self.name(text, name).await?,
            Base::Ref(name) => self
                .named(name)
                .await?
                .reference
                .ok_or_else(|| no_such(text, "no-ref", "no ref has that name", "`urd refs`"))?,
            Base::Tag(name) => self
                .named(name)
                .await?
                .tag
                .ok_or_else(|| no_such(text, "no-tag", "no tag has that name", "`urd tags`"))?,
            Base::Mapped { source, id } => self.mapped(text, source, id).await?,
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

    /// The known changesets whose ids start with `prefix`.
    async fn found(&self, prefix: &IdPrefix) -> Result<Found, Failure> {
        self.api
            .find_changesets(prefix)
            .await
            .map_err(|error| engine_failure(&error, self.location))
    }

    /// The one known changeset whose id starts with `prefix`.
    async fn find(&self, text: &str, prefix: &IdPrefix) -> Result<ChangesetId, Failure> {
        match self.found(prefix).await? {
            Found::One(id) => Ok(id),
            Found::None => Err(no_match(text, prefix)),
            Found::Several { first, more } => Err(ambiguous(
                text,
                &format!("the ids of several changesets start with {prefix}"),
                &[],
                &Matches::of(prefix, &first, more),
            )),
        }
    }

    /// The ref and the tag named `name`, read at the same time.
    async fn named(&self, name: &RefName) -> Result<Named, Failure> {
        let (reference, tag) = tokio::join!(self.api.reference(name), self.api.tag(name));
        let failed = |error| engine_failure(&error, self.location);
        Ok(Named {
            reference: reference.map_err(failed)?.map(|found| found.head),
            tag: tag.map_err(failed)?.map(|found| found.changeset),
        })
    }

    /// The ref `name`, else the tag `name`.
    async fn name(&self, text: &str, name: &RefName) -> Result<ChangesetId, Failure> {
        let named = self.named(name).await?;
        pick(text, name, named)
    }

    /// The changeset that hex digits in lowercase name: the start of an id, or a name.
    async fn hex(&self, text: &str, prefix: &IdPrefix) -> Result<ChangesetId, Failure> {
        let Ok(name) = RefName::new(prefix.to_string()) else {
            // Hex digits of an id's length are always a name; were they not, they would be
            // an id only.
            return self.find(text, prefix).await;
        };
        let (found, named) = tokio::join!(self.found(prefix), self.named(&name));
        let (found, named) = (found?, named?);
        if named.reference.is_none() && named.tag.is_none() {
            return match found {
                Found::One(id) => Ok(id),
                Found::None => Err(no_match(text, prefix)),
                Found::Several { first, more } => Err(ambiguous(
                    text,
                    &format!("the ids of several changesets start with {prefix}"),
                    &[],
                    &Matches::of(prefix, &first, more),
                )),
            };
        }
        let ids = match found {
            Found::None => return pick(text, &name, named),
            Found::One(id) => Matches::of(prefix, &[id], false),
            Found::Several { first, more } => Matches::of(prefix, &first, more),
        };
        let starts = if ids.ids.len() == 1 {
            "the id of a changeset"
        } else {
            "the ids of several changesets"
        };
        Err(ambiguous(
            text,
            &format!("{} that name, and it starts {starts}", named.what()),
            &named.forms(&name),
            &ids,
        ))
    }

    /// The changeset that the commit of `source` whose id starts with `id` became.
    async fn mapped(
        &self,
        text: &str,
        source: &SourceName,
        id: &SourceIdPrefix,
    ) -> Result<ChangesetId, Failure> {
        let found = self
            .api
            .find_mapped_ids(source, id)
            .await
            .map_err(|error| engine_failure(&error, self.location))?;
        match found {
            FoundMapped::One(_, changeset) => Ok(changeset),
            // A whole id names its commit, though longer ids start with it: it comes first.
            FoundMapped::Several { first, .. }
                if first
                    .first()
                    .is_some_and(|(found, _)| found.as_bytes().len() * 2 == id.digits()) =>
            {
                Ok(first[0].1)
            }
            FoundMapped::Several { first, more } => {
                let ids: Vec<&SourceId> = first.iter().map(|(found, _)| found).collect();
                Err(ambiguous(
                    text,
                    &format!("the ids of several commits of `{source}` start with {id}"),
                    &[],
                    &Matches::of_source(source, id, &ids, more),
                ))
            }
            FoundMapped::None => {
                let declared = self
                    .api
                    .declaration(source)
                    .await
                    .map_err(|error| engine_failure(&error, self.location))?;
                Err(match declared {
                    None => Failure::new(
                        format!(
                            "unknown revision `{text}`: nothing was imported from a source \
                             `{source}`"
                        ),
                        Some(
                            "`urd import git` keeps what it imports under the source `git`, or \
                             the one `--source` names"
                                .to_owned(),
                        ),
                        Details::UnknownRevision {
                            text: text.to_owned(),
                            reason: "unknown-source",
                            from: None,
                        },
                    ),
                    Some(_) => Failure::new(
                        format!(
                            "unknown revision `{text}`: no commit imported from `{source}` has \
                             an id that starts with {id}"
                        ),
                        Some("`urd import git` imports what is new".to_owned()),
                        Details::UnknownRevision {
                            text: text.to_owned(),
                            reason: "not-mapped",
                            from: None,
                        },
                    ),
                })
            }
        }
    }
}

/// What the name `name`, written `text`, names: its ref, else its tag.
fn pick(text: &str, name: &RefName, named: Named) -> Result<ChangesetId, Failure> {
    match (named.reference, named.tag) {
        (Some(_), Some(_)) => Err(ambiguous(
            text,
            &format!("{} that name", named.what()),
            &named.forms(name),
            &Matches::none(),
        )),
        (Some(id), None) | (None, Some(id)) => Ok(id),
        (None, None) => {
            let hint = if name.as_str().len() < MIN_PREFIX_DIGITS
                && name.as_str().bytes().all(|byte| byte.is_ascii_hexdigit())
            {
                "`urd refs` and `urd tags` list them; the start of a changeset's id has at \
                 least 4 digits"
            } else {
                "`urd refs` and `urd tags` list them"
            };
            Err(Failure::new(
                format!("unknown revision `{text}`: no ref or tag has that name"),
                Some(hint.to_owned()),
                Details::UnknownRevision {
                    text: text.to_owned(),
                    reason: "no-name",
                    from: None,
                },
            ))
        }
    }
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
