//! The names an import gives git's references.
//!
//! Git names a branch `refs/heads/NAME` and a tag `refs/tags/NAME`, with almost any bytes in
//! `NAME`. Urd's refs and tags have names of their own rule ([`RefName`]): lowercase ASCII
//! letters, digits, `.`, `_` and `-`, in components separated by `/`. [`propose`] gives, from
//! a repository's references and its `HEAD`, the refs and the tags an import makes, each
//! with its name, and lists what it can't name, with why. The import takes the final list
//! from its caller, who may give names to some of those it could not name.
//!
//! # The rules
//!
//! - A branch `refs/heads/NAME` becomes the ref `NAME`, a tag `refs/tags/NAME` the tag
//!   `NAME`, when `NAME` is a name of Urd's ([`Unnamed::NotUtf8`],
//!   [`Unnamed::Invalid`] otherwise). Upper case is not folded: `Feature` and `feature` are
//!   two names in git, and one would lose the other.
//! - The branch `HEAD` names becomes [`MAIN`], whatever its own name. A branch named `main`
//!   besides it is not named ([`Unnamed::Taken`]). A `HEAD` that is detached, or that names
//!   a branch that does not exist or is no branch, renames nothing.
//! - Other references (`refs/remotes/`, `refs/notes/`, `refs/stash`, …) are not imported
//!   ([`Unnamed::NotBranchOrTag`]), nor is a symbolic branch or tag ([`Unnamed::Symbolic`]):
//!   a ref of Urd names a changeset, never another ref.
//! - Refs and tags are two sets of names, and within each no name may be a directory of
//!   another (`a` and `a/b`): git holds no such pair, but the branch renamed `main` may meet
//!   a branch `main/x`. The names are given out `main` first, then in the order of git's
//!   names, and a name that would be a directory of one given already, or below it, is not
//!   given ([`Unnamed::Clash`]).
//!
//! What a reference holds (a commit, a tag, a tree, a blob) is not looked at here: the
//! import finds what each comes to, and reports a tag of a tree or of a blob, which a tag
//! of Urd can't name.

use std::collections::BTreeSet;
use std::fmt;

use urd_engine::{InvalidRefName, RefName};

use crate::changes::Shown;
use crate::source::{Head, Reference};

/// The name of the ref the branch `HEAD` names becomes.
pub const MAIN: &str = "main";

/// Where git keeps branches.
const BRANCHES: &[u8] = b"refs/heads/";

/// Where git keeps tags.
const TAGS: &[u8] = b"refs/tags/";

/// What [`propose`] gives: the refs and the tags to make, and what it could not name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Proposal {
    /// The branches to make refs of, in the order of the refs' names.
    pub refs: Vec<Named>,
    /// The tags to make, in the order of their names.
    pub tags: Vec<Named>,
    /// The references not named, in the order of git's names, each with why.
    pub skipped: Vec<Skipped>,
}

/// A reference of git, and the name of Urd it is given.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Named {
    /// The name of the ref or the tag.
    pub name: RefName,
    /// The reference, as the repository listed it.
    pub reference: Reference,
}

/// A reference of git that is not named, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skipped {
    /// The reference, as the repository listed it.
    pub reference: Reference,
    /// Why it is not named.
    pub why: Unnamed,
}

/// Why a reference of git is not named.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Unnamed {
    /// It is neither a branch nor a tag: a remote's branch, notes, a stash, or any other.
    NotBranchOrTag,
    /// It is a symbolic branch or tag: Urd's refs and tags name changesets only.
    Symbolic,
    /// Its name is not UTF-8.
    NotUtf8,
    /// Its name breaks the rule of Urd's names.
    Invalid(InvalidRefName),
    /// Its name is given to another reference: the branch `HEAD` names, which becomes
    /// [`MAIN`].
    Taken {
        /// The whole name of the reference that has it.
        by: Vec<u8>,
    },
    /// Its name would be a directory of a name given already, or below it.
    Clash {
        /// The name given already.
        with: RefName,
    },
}

impl fmt::Display for Unnamed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotBranchOrTag => f.write_str("it is neither a branch nor a tag"),
            Self::Symbolic => f.write_str("it is symbolic: Urd's refs name changesets only"),
            Self::NotUtf8 => f.write_str("its name is not UTF-8"),
            Self::Invalid(error) => write!(f, "{error}"),
            Self::Taken { by } => write!(
                f,
                "its name is given to {}, which `HEAD` names",
                Shown(by)
            ),
            Self::Clash { with } => write!(
                f,
                "its name would be a directory of the name {with}, or below it"
            ),
        }
    }
}

/// Which set of names a reference goes to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Set {
    Refs,
    Tags,
}

/// Proposes the refs and the tags an import of `references` makes, `HEAD` being `head`.
/// See the [module documentation](self).
pub fn propose(references: &[Reference], head: &Head) -> Proposal {
    let mut sorted: Vec<&Reference> = references.iter().collect();
    sorted.sort_by(|a, b| a.name.cmp(&b.name));
    // The branch `HEAD` names, if it is one that is listed and not symbolic.
    let main = match head {
        Head::Symbolic(name) if name.starts_with(BRANCHES) => sorted
            .iter()
            .find(|reference| reference.name == *name && reference.symbolic.is_none())
            .copied(),
        _ => None,
    };
    let mut proposal = Proposal::default();
    // Each candidate with the set it goes to and its name: `main` first, then the order of
    // git's names.
    let mut candidates: Vec<(Set, RefName, &Reference)> = Vec::new();
    if let Some(reference) = main
        && let Ok(name) = RefName::new(MAIN)
    {
        candidates.push((Set::Refs, name, reference));
    }
    for &reference in &sorted {
        if main.is_some_and(|main| std::ptr::eq(main, reference)) {
            continue;
        }
        match candidate(reference) {
            Ok((set, name)) => candidates.push((set, name, reference)),
            Err(why) => proposal.skipped.push(Skipped {
                reference: reference.clone(),
                why,
            }),
        }
    }
    let mut given: [BTreeSet<String>; 2] = [BTreeSet::new(), BTreeSet::new()];
    for (set, name, reference) in candidates {
        let (names, named) = match set {
            Set::Refs => (&mut given[0], &mut proposal.refs),
            Set::Tags => (&mut given[1], &mut proposal.tags),
        };
        let why = if names.contains(name.as_str()) {
            Some(Unnamed::Taken {
                by: named
                    .iter()
                    .find(|named| named.name == name)
                    .map(|named| named.reference.name.clone())
                    .unwrap_or_default(),
            })
        } else {
            clash(names, &name).map(|with| Unnamed::Clash { with })
        };
        match why {
            Some(why) => proposal.skipped.push(Skipped {
                reference: reference.clone(),
                why,
            }),
            None => {
                names.insert(name.as_str().to_owned());
                named.push(Named {
                    name,
                    reference: reference.clone(),
                });
            }
        }
    }
    proposal.refs.sort_by(|a, b| a.name.cmp(&b.name));
    proposal.tags.sort_by(|a, b| a.name.cmp(&b.name));
    proposal
        .skipped
        .sort_by(|a, b| a.reference.name.cmp(&b.reference.name));
    proposal
}

/// The set a reference goes to and the name it is given by its own name, or why it has
/// none.
fn candidate(reference: &Reference) -> Result<(Set, RefName), Unnamed> {
    let (set, rest) = if let Some(rest) = reference.name.strip_prefix(BRANCHES) {
        (Set::Refs, rest)
    } else if let Some(rest) = reference.name.strip_prefix(TAGS) {
        (Set::Tags, rest)
    } else {
        return Err(Unnamed::NotBranchOrTag);
    };
    if reference.symbolic.is_some() {
        return Err(Unnamed::Symbolic);
    }
    let rest = std::str::from_utf8(rest).map_err(|_| Unnamed::NotUtf8)?;
    let name = RefName::new(rest).map_err(Unnamed::Invalid)?;
    Ok((set, name))
}

/// A name of `names` that is a directory of `name`, or below it, if there is one.
fn clash(names: &BTreeSet<String>, name: &RefName) -> Option<RefName> {
    let above = name.dirs().find(|dir| names.contains(*dir));
    let below = || {
        let prefix = format!("{name}/");
        names
            .range(prefix.clone()..)
            .next()
            .map(String::as_str)
            .filter(|other| other.starts_with(&prefix))
    };
    above
        .or_else(below)
        .and_then(|other| RefName::new(other).ok())
}
