//! The references, last: the stream's branches and tags at its end, named as the rules name
//! a repository's references or as the caller names them, then each ref made or moved
//! forward and each tag made, once every commit is durable.

use std::collections::BTreeSet;

use urd_engine::{Moves, RefName, RepoApi, Tag};
use urd_git::oid::Oid;

use super::make::Final;
use super::{Given, Names, StreamError, StreamImport};
use crate::names::{Named, Skipped, propose};
use crate::pipeline::refs::{make_ref, make_tag};
use crate::pipeline::{
    ImportError, RefDone, RefOutcome, RefRefused, TagDone, TagOutcome, TagRefused,
};
use crate::source::{Head, Reference};

/// Where git keeps branches.
const BRANCHES: &[u8] = b"refs/heads/";

/// Where git keeps tags.
const TAGS: &[u8] = b"refs/tags/";

/// Names the stream's references `ends` as `import` says, then makes or moves each ref and
/// makes each tag; gives what became of each, and what was not named.
///
/// # Errors
///
/// [`StreamError::NoSuchReference`], [`StreamError::NoName`] or [`StreamError::SameName`]
/// for a reference given by name that can't be made, before any is made; a failure of the
/// repository.
pub(super) async fn references<A: RepoApi>(
    api: &A,
    import: &StreamImport,
    ends: Vec<(Vec<u8>, Final)>,
) -> Result<(Vec<RefDone>, Vec<TagDone>, Vec<Skipped>), StreamError> {
    // A stream's references as a repository's: a stream says no `HEAD`, and an id of git's
    // is not looked at by the rules.
    let references: Vec<Reference> = ends
        .iter()
        .map(|(name, _)| Reference {
            name: name.clone(),
            target: Oid::from_sha1([0; 20]),
            peeled: None,
            symbolic: None,
        })
        .collect();
    let proposal = propose(&references, &Head::Detached(Oid::from_sha1([0; 20])));
    let refs = chosen(&import.refs, BRANCHES, &references, &proposal.refs)?;
    let tags = chosen(&import.tags, TAGS, &references, &proposal.tags)?;
    let unnamed = proposal
        .skipped
        .into_iter()
        .filter(|skipped| {
            let name = &skipped.reference.name;
            let given = |names: &Names| !matches!(names, Names::Proposed);
            !(name.starts_with(BRANCHES) && given(&import.refs)
                || name.starts_with(TAGS) && given(&import.tags))
        })
        .collect();
    let end_of = |named: &Named| {
        ends.iter()
            .find(|(name, _)| *name == named.reference.name)
            .map(|(_, end)| end.clone())
    };

    let mut refs_done = Vec::with_capacity(refs.len());
    for named in refs {
        let outcome = match end_of(&named) {
            Some(Final::Commit(changeset) | Final::Tag(changeset, _)) => {
                make_ref(api, &named.name, Moves::Forward, changeset)
                    .await
                    .map_err(import_error)?
            }
            Some(Final::Object(kind)) => RefOutcome::Refused(RefRefused::NotACommit { kind }),
            None => continue,
        };
        refs_done.push(RefDone {
            name: named.name,
            git: named.reference.name,
            outcome,
        });
    }
    let mut tags_done = Vec::with_capacity(tags.len());
    for named in tags {
        let outcome = match end_of(&named) {
            Some(Final::Commit(changeset)) => {
                let tag = Tag {
                    changeset,
                    annotation: None,
                };
                make_tag(api, &named.name, tag)
                    .await
                    .map_err(import_error)?
            }
            Some(Final::Tag(changeset, annotation)) => {
                let tag = Tag {
                    changeset,
                    annotation: Some(annotation),
                };
                make_tag(api, &named.name, tag)
                    .await
                    .map_err(import_error)?
            }
            Some(Final::Object(kind)) => TagOutcome::Refused(TagRefused::NotACommit { kind }),
            None => continue,
        };
        tags_done.push(TagDone {
            name: named.name,
            git: named.reference.name,
            outcome,
        });
    }
    Ok((refs_done, tags_done, unnamed))
}

/// The references of `prefix` that `names` chooses among `references`, named by
/// `proposed` where the rules name them.
fn chosen(
    names: &Names,
    prefix: &[u8],
    references: &[Reference],
    proposed: &[Named],
) -> Result<Vec<Named>, StreamError> {
    let kind = if prefix == BRANCHES { "branch" } else { "tag" };
    let given = match names {
        Names::Proposed => return Ok(proposed.to_vec()),
        Names::None => return Ok(Vec::new()),
        Names::Given(given) => given,
    };
    let mut chosen = Vec::with_capacity(given.len());
    let mut taken = BTreeSet::new();
    for Given { short, name } in given {
        let whole: Vec<u8> = [prefix, short].concat();
        let Some(reference) = references.iter().find(|reference| reference.name == whole) else {
            return Err(StreamError::NoSuchReference {
                kind,
                name: short.clone(),
            });
        };
        let name = match name {
            Some(name) => name.clone(),
            None => proposed
                .iter()
                .find(|named| named.reference.name == whole)
                .map(|named| named.name.clone())
                .or_else(|| {
                    std::str::from_utf8(short)
                        .ok()
                        .and_then(|short| RefName::new(short).ok())
                })
                .ok_or_else(|| StreamError::NoName {
                    kind,
                    name: short.clone(),
                })?,
        };
        if !taken.insert(name.as_str().to_owned()) {
            return Err(StreamError::SameName { kind, name });
        }
        chosen.push(Named {
            name,
            reference: reference.clone(),
        });
    }
    chosen.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(chosen)
}

/// A failure of the repository while making a reference.
fn import_error(error: ImportError) -> StreamError {
    match error {
        ImportError::Repository { doing, error } => StreamError::Repository { doing, error },
        other => StreamError::Stopped(other.to_string()),
    }
}
