//! Revisions resolved to changesets: what a revision names in a repository.
//!
//! The grammar is [`revision`](crate::revision)'s; this module asks the repository what a
//! revision names, through its interface ([`RepoApi`]), so that the command line and a
//! server answer the same:
//!
//! - `@` is the head of the workspace `default`. In a repository without history it names
//!   nothing: [`Unresolved::NoHistory`]. A caller whose revision has a default (the command
//!   line's `urd log`, `urd diff`) asks [`Resolver::head`] instead, and answers with
//!   nothing.
//! - Hex digits are the start of an id: the repository gives the known changesets whose ids
//!   start with them. None is [`Unresolved::NoMatch`]; several is ambiguous
//!   ([`Ambiguity::Ids`]), with the first ten ids and whether there are more. A revision
//!   never names the first of several: what it named would change as the repository grows.
//! - A name is a ref, else a tag: neither is [`Unresolved::NoName`]; both is ambiguous
//!   ([`Ambiguity::RefAndTag`]), whose forms are `ref#NAME` and `tag#NAME`. `ref#NAME`
//!   names a ref only ([`Unresolved::NoRef`] if there is none), `tag#NAME` a tag only
//!   ([`Unresolved::NoTag`]).
//! - Hex digits in lowercase may be a name too (`2024`): they are looked up as both, and if
//!   they name a ref or a tag and start the id of a changeset, they are ambiguous with every
//!   form ([`Ambiguity::NameAndIds`]): `ref#NAME`, `tag#NAME`, and the ids. Written in
//!   upper case, they are an id only.
//! - `source#id` is looked up in the map of the source: the changeset the commit whose id
//!   starts with `id` became. A whole id names its commit, even when longer ids of the
//!   source start with it. None is [`Unresolved::UnknownSource`] when nothing was imported
//!   from the source, [`Unresolved::NotMapped`] otherwise; several is ambiguous
//!   ([`Ambiguity::Mapped`]), with the ids of the source's commits.
//! - `~N` goes `N` first parents back from what the base names; past the first changeset of
//!   the line, [`Unresolved::PastRoot`].
//!
//! Each lookup is one read or one scan of the metadata store: a ref, a tag, the ids a prefix
//! starts, or the entries of a map; the ref and the tag of a name are read at the same time.
//! What a failure says to a person, and with what hint, is the caller's: the values here
//! are what a program acts on.

use std::fmt;

use urd_engine::{
    Error, Found, FoundMapped, RefName, RepoApi, SourceId, SourceIdPrefix, SourceName,
    WorkspaceName,
};
use urd_types::id::{ChangesetId, IdPrefix};

use crate::revision::{Base, Revision};

/// Why a revision names no changeset, or more than one; or the repository failed to say.
#[derive(Clone, Debug)]
pub enum Unresolved {
    /// `@`, in a repository without history.
    NoHistory,
    /// No known changeset's id starts with the digits.
    NoMatch {
        /// The digits.
        prefix: IdPrefix,
    },
    /// No ref and no tag has the name.
    NoName {
        /// The name.
        name: RefName,
    },
    /// `ref#NAME`, and no ref has the name.
    NoRef {
        /// The name.
        name: RefName,
    },
    /// `tag#NAME`, and no tag has the name.
    NoTag {
        /// The name.
        name: RefName,
    },
    /// `source#id`, and nothing was imported from the source.
    UnknownSource {
        /// The source.
        source: SourceName,
    },
    /// `source#id`, and no commit imported from the source has an id that starts with the
    /// digits.
    NotMapped {
        /// The source.
        source: SourceName,
        /// The digits.
        id: SourceIdPrefix,
    },
    /// `~N` goes past the first changeset of the line of first parents.
    PastRoot {
        /// The changeset the steps back start from.
        from: ChangesetId,
        /// How many steps back.
        back: u64,
    },
    /// The revision names more than one thing.
    Ambiguous(Ambiguity),
    /// The repository failed.
    Failed(Error),
}

/// What an ambiguous revision names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ambiguity {
    /// The ids of several changesets start with the digits.
    Ids {
        /// The digits.
        prefix: IdPrefix,
        /// The first of the changesets, in the order of ids.
        first: Vec<ChangesetId>,
        /// Whether more follow them.
        more: bool,
    },
    /// A ref and a tag have the name.
    RefAndTag {
        /// The name.
        name: RefName,
    },
    /// The digits name a ref or a tag, or both, and start the id of one or more
    /// changesets.
    NameAndIds {
        /// The digits, as a name.
        name: RefName,
        /// Whether a ref has the name.
        reference: bool,
        /// Whether a tag has the name.
        tag: bool,
        /// The digits, as the start of an id.
        prefix: IdPrefix,
        /// The first of the changesets whose ids start with them, in the order of ids.
        first: Vec<ChangesetId>,
        /// Whether more follow them.
        more: bool,
    },
    /// The ids of several commits of a source start with the digits.
    Mapped {
        /// The source.
        source: SourceName,
        /// The digits.
        prefix: SourceIdPrefix,
        /// The first of the commits, in the order of their ids, each with the changeset it
        /// became.
        first: Vec<(SourceId, ChangesetId)>,
        /// Whether more follow them.
        more: bool,
    },
}

impl Ambiguity {
    /// The forms that name each ref or tag alone: `ref#NAME`, `tag#NAME`. None for digits
    /// that are an id only.
    pub fn forms(&self) -> Vec<String> {
        match self {
            Self::Ids { .. } | Self::Mapped { .. } => Vec::new(),
            Self::RefAndTag { name } => vec![format!("ref#{name}"), format!("tag#{name}")],
            Self::NameAndIds {
                name,
                reference,
                tag,
                ..
            } => {
                let mut forms = Vec::new();
                if *reference {
                    forms.push(format!("ref#{name}"));
                }
                if *tag {
                    forms.push(format!("tag#{name}"));
                }
                forms
            }
        }
    }
}

impl fmt::Display for Unresolved {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoHistory => f.write_str("the repository has no history yet"),
            Self::NoMatch { prefix } => write!(f, "no changeset's id starts with {prefix}"),
            Self::NoName { .. } => f.write_str("no ref or tag has that name"),
            Self::NoRef { .. } => f.write_str("no ref has that name"),
            Self::NoTag { .. } => f.write_str("no tag has that name"),
            Self::UnknownSource { source } => {
                write!(f, "nothing was imported from a source `{source}`")
            }
            Self::NotMapped { source, id } => write!(
                f,
                "no commit imported from `{source}` has an id that starts with {id}"
            ),
            Self::PastRoot { from, back } => write!(
                f,
                "the line of first parents of {from} ends before {back} steps back"
            ),
            Self::Ambiguous(Ambiguity::Ids { prefix, .. }) => {
                write!(f, "the ids of several changesets start with {prefix}")
            }
            Self::Ambiguous(Ambiguity::RefAndTag { .. }) => {
                f.write_str("a ref and a tag have that name")
            }
            Self::Ambiguous(Ambiguity::NameAndIds { .. }) => {
                f.write_str("it names a ref or a tag, and starts the id of a changeset")
            }
            Self::Ambiguous(Ambiguity::Mapped { source, prefix, .. }) => write!(
                f,
                "the ids of several commits of `{source}` start with {prefix}"
            ),
            Self::Failed(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for Unresolved {}

impl From<Error> for Unresolved {
    fn from(error: Error) -> Self {
        Self::Failed(error)
    }
}

/// Resolves revisions against a repository, through `api`. The head of the workspace
/// `default` is read once, when a revision first needs it.
#[derive(Debug)]
pub struct Resolver<'a, A> {
    api: &'a A,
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

impl<'a, A: RepoApi> Resolver<'a, A> {
    /// A resolver of the revisions of the repository behind `api`.
    pub fn new(api: &'a A) -> Self {
        Self {
            api,
            head: Head::Unread,
        }
    }

    /// A resolver of the revisions of the repository behind `api`, whose head is `head`
    /// rather than what `api` says of the workspace `default`: for a working copy whose
    /// head another keeps, as the daemon keeps that of a virtual working copy.
    pub fn with_head(api: &'a A, head: Option<ChangesetId>) -> Self {
        Self {
            api,
            head: Head::Read(head),
        }
    }

    /// The head of the workspace `default`: `None` in a repository without history.
    ///
    /// # Errors
    ///
    /// The failures of the repository.
    pub async fn head(&mut self) -> Result<Option<ChangesetId>, Error> {
        if let Head::Read(head) = self.head {
            return Ok(head);
        }
        let workspace = self
            .api
            .workspace(&WorkspaceName::default_workspace())
            .await?;
        let head = workspace.and_then(|workspace| workspace.head);
        self.head = Head::Read(head);
        Ok(head)
    }

    /// The changeset that `revision` names.
    ///
    /// # Errors
    ///
    /// Why it names none, or more than one, as the [module documentation](self) says; the
    /// failures of the repository.
    pub async fn resolve(&mut self, revision: &Revision) -> Result<ChangesetId, Unresolved> {
        let base = match &revision.base {
            Base::WorkingCopy => self.head().await?.ok_or(Unresolved::NoHistory)?,
            Base::Prefix {
                prefix,
                also_name: false,
            } => self.find(prefix).await?,
            Base::Prefix {
                prefix,
                also_name: true,
            } => self.hex(prefix).await?,
            Base::Name(name) => self.name(name).await?,
            Base::Ref(name) => self
                .named(name)
                .await?
                .reference
                .ok_or_else(|| Unresolved::NoRef { name: name.clone() })?,
            Base::Tag(name) => self
                .named(name)
                .await?
                .tag
                .ok_or_else(|| Unresolved::NoTag { name: name.clone() })?,
            Base::Mapped { source, id } => self.mapped(source, id).await?,
        };
        if revision.back == 0 {
            return Ok(base);
        }
        self.api
            .first_parent_ancestor(base, revision.back)
            .await?
            .ok_or(Unresolved::PastRoot {
                from: base,
                back: revision.back,
            })
    }

    /// The one known changeset whose id starts with `prefix`.
    async fn find(&self, prefix: &IdPrefix) -> Result<ChangesetId, Unresolved> {
        match self.api.find_changesets(prefix).await? {
            Found::One(id) => Ok(id),
            Found::None => Err(Unresolved::NoMatch { prefix: *prefix }),
            Found::Several { first, more } => Err(Unresolved::Ambiguous(Ambiguity::Ids {
                prefix: *prefix,
                first,
                more,
            })),
        }
    }

    /// The ref and the tag named `name`, read at the same time.
    async fn named(&self, name: &RefName) -> Result<Named, Error> {
        let (reference, tag) = tokio::join!(self.api.reference(name), self.api.tag(name));
        Ok(Named {
            reference: reference?.map(|found| found.head),
            tag: tag?.map(|found| found.changeset),
        })
    }

    /// The ref `name`, else the tag `name`.
    async fn name(&self, name: &RefName) -> Result<ChangesetId, Unresolved> {
        let named = self.named(name).await?;
        pick(name, named)
    }

    /// The changeset that hex digits in lowercase name: the start of an id, or a name.
    async fn hex(&self, prefix: &IdPrefix) -> Result<ChangesetId, Unresolved> {
        let Ok(name) = RefName::new(prefix.to_string()) else {
            // Hex digits of an id's length are always a name; were they not, they would be
            // an id only.
            return self.find(prefix).await;
        };
        let (found, named) = tokio::join!(self.api.find_changesets(prefix), self.named(&name));
        let (found, named) = (found?, named?);
        if named.reference.is_none() && named.tag.is_none() {
            return match found {
                Found::One(id) => Ok(id),
                Found::None => Err(Unresolved::NoMatch { prefix: *prefix }),
                Found::Several { first, more } => Err(Unresolved::Ambiguous(Ambiguity::Ids {
                    prefix: *prefix,
                    first,
                    more,
                })),
            };
        }
        let (first, more) = match found {
            Found::None => return pick(&name, named),
            Found::One(id) => (vec![id], false),
            Found::Several { first, more } => (first, more),
        };
        Err(Unresolved::Ambiguous(Ambiguity::NameAndIds {
            name,
            reference: named.reference.is_some(),
            tag: named.tag.is_some(),
            prefix: *prefix,
            first,
            more,
        }))
    }

    /// The changeset that the commit of `source` whose id starts with `id` became.
    async fn mapped(
        &self,
        source: &SourceName,
        id: &SourceIdPrefix,
    ) -> Result<ChangesetId, Unresolved> {
        match self.api.find_mapped_ids(source, id).await? {
            FoundMapped::One(_, changeset) => Ok(changeset),
            // A whole id names its commit, though longer ids start with it: it comes first.
            FoundMapped::Several { first, .. }
                if first
                    .first()
                    .is_some_and(|(found, _)| found.as_bytes().len() * 2 == id.digits()) =>
            {
                Ok(first[0].1)
            }
            FoundMapped::Several { first, more } => Err(Unresolved::Ambiguous(Ambiguity::Mapped {
                source: source.clone(),
                prefix: id.clone(),
                first,
                more,
            })),
            FoundMapped::None => Err(match self.api.declaration(source).await? {
                None => Unresolved::UnknownSource {
                    source: source.clone(),
                },
                Some(_) => Unresolved::NotMapped {
                    source: source.clone(),
                    id: id.clone(),
                },
            }),
        }
    }
}

/// What the name `name` names: its ref, else its tag.
fn pick(name: &RefName, named: Named) -> Result<ChangesetId, Unresolved> {
    match (named.reference, named.tag) {
        (Some(_), Some(_)) => Err(Unresolved::Ambiguous(Ambiguity::RefAndTag {
            name: name.clone(),
        })),
        (Some(id), None) | (None, Some(id)) => Ok(id),
        (None, None) => Err(Unresolved::NoName { name: name.clone() }),
    }
}
