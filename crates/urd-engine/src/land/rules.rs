//! The rules of lands of a ref ([`RefRules`](crate::RefRules)), checked inside the round
//! that moves it, against the rules read with its head: the ref moves on the condition of
//! the version read, so a change of the rules meanwhile sends the land to the next round,
//! which reads them again. `strict`, and the rule that refuses a merge inside a file to a
//! ref that needs approvals, are the checks' ([`merge_allowed`](super::merge_allowed)).
//!
//! What they read: nothing for a squash required; for approvals, one scan of the
//! attestations of each changeset of the stack that needs them, all at once; for `tested`,
//! one scan of those of the tree the ref would move to.

use std::collections::BTreeSet;

use urd_env::Env;
use urd_meta::MetaBackend;
use urd_store::ObjectBackend;
use urd_types::changeset::{FileChanges, Person};
use urd_types::id::{ChangesetId, PatchId};
use urd_types::shard::FetchError;

use super::{Context, LandRefusal, Nodes, Stacked, Unapproved};
use crate::attest::of_kind;
use crate::join::join_all;
use crate::{Attestation, Damage, Error, Subject};

/// The refusal of a land that is not squashed onto a ref whose lands are.
pub(super) fn squash_required<E, O, M>(context: &Context<'_, E, O, M>) -> Option<LandRefusal> {
    (context.head.rules.squash && !context.member.request.squash)
        .then_some(LandRefusal::SquashRequired)
}

/// The refusal of a stack, landing from a workspace of `owner`, whose changesets lack the
/// approvals the ref's rules ask for: each changeset that changes a path the rule covers
/// needs that many attestations of its kind of its patch id, holding at the time of the
/// land, by users who wrote the repository when they made them, among the rule's approvers
/// if it names some, other than its author (named as its author, the owner, the user who
/// lands it). With a squash, each changeset of the stack still needs its own.
pub(super) async fn approvals<E: Env, O: ObjectBackend, M: MetaBackend>(
    context: &Context<'_, E, O, M>,
    nodes: &mut Nodes<'_, O>,
    stack: &[Stacked],
    owner: Option<&str>,
) -> Result<Option<LandRefusal>, Error> {
    let Some(rule) = &context.head.rules.approvals else {
        return Ok(None);
    };
    let needing: Vec<&Stacked> = stack
        .iter()
        .filter(|stacked| stacked.changes.keys().any(|path| rule.covers(path)))
        .collect();
    if needing.is_empty() {
        return Ok(None);
    }
    let mut patches = Vec::with_capacity(needing.len());
    for stacked in &needing {
        patches.push(patch_of(nodes, &stacked.changeset).await?);
    }
    let engine = context.engine;
    let subjects: Vec<Subject> = patches
        .iter()
        .map(|patch| Subject::Change(*patch))
        .collect();
    let read = join_all(
        subjects
            .iter()
            .map(|subject| of_kind(engine, subject, &rule.kind)),
    )
    .await;
    let lander = context.member.engine.actor();
    let mut changesets = Vec::new();
    for ((stacked, patch), found) in needing.iter().zip(&patches).zip(read) {
        let found = found?;
        let users: BTreeSet<&str> = found
            .iter()
            .filter(|attestation| attestation.holds_at(context.millis) && attestation.writer)
            .filter(|attestation| named(&rule.approvers, &attestation.by))
            .filter(|attestation| !authored(attestation, &stacked.changeset.author, owner, lander))
            .map(|attestation| attestation.by.as_str())
            .collect();
        let approvals = u32::try_from(users.len()).unwrap_or(u32::MAX);
        if approvals < rule.count {
            changesets.push(Unapproved {
                id: stacked.id,
                patch: *patch,
                approvals,
                needed: rule.count,
            });
        }
    }
    Ok((!changesets.is_empty()).then(|| LandRefusal::Unapproved {
        kind: rule.kind.clone(),
        changesets,
    }))
}

/// Whether `user` is among `users`, a rule's list of users in their order: any user, if it
/// names none.
fn named(users: &[String], user: &str) -> bool {
    users.is_empty()
        || users
            .binary_search_by(|named| named.as_str().cmp(user))
            .is_ok()
}

/// Whether `attestation` is by the author of a changeset written by `author`, landing from
/// a workspace of `owner`, landed by `lander`: then it does not count.
fn authored(
    attestation: &Attestation,
    author: &Person,
    owner: Option<&str>,
    lander: Option<&str>,
) -> bool {
    let by = attestation.by.as_str();
    by == author.name || by == author.email || owner == Some(by) || lander == Some(by)
}

/// The patch id of `changeset`, a changeset of a stack: its list of changes read through
/// `nodes` if it is sharded.
async fn patch_of<O: ObjectBackend>(
    nodes: &mut Nodes<'_, O>,
    changeset: &urd_types::changeset::Changeset,
) -> Result<PatchId, Error> {
    changeset
        .patch_id_async(&mut *nodes)
        .await
        .map_err(|error| match (error, &changeset.file_changes) {
            (FetchError::Fetch(error), _) => Error::objects(error),
            (FetchError::Read(error), FileChanges::Sharded(top)) => {
                Error::damaged(Damage::ChangeList { top: *top, error })
            }
            // An inline list reads no node.
            (FetchError::Read(error), FileChanges::Inline(_)) => Error::damaged(Damage::Objects(
                urd_store::StoreError::failed(error.to_string()),
            )),
        })
}

/// The refusal of a land whose last changeset, `tip`, has a tree that no attestation of the
/// kind the ref's rules ask for, by one of the users they name, holds of at the time of the
/// land.
pub(super) async fn tested<E: Env, O: ObjectBackend, M: MetaBackend>(
    context: &Context<'_, E, O, M>,
    tip: ChangesetId,
) -> Result<Option<LandRefusal>, Error> {
    let Some(rule) = &context.head.rules.tested else {
        return Ok(None);
    };
    let kind = &rule.kind;
    let engine = context.engine;
    let tree = engine.tree_of(tip).await?;
    let found = of_kind(engine, &Subject::Tree(tree), kind).await?;
    if found.iter().any(|attestation| {
        attestation.holds_at(context.millis)
            && rule
                .by
                .binary_search_by(|user| user.as_str().cmp(&attestation.by))
                .is_ok()
    }) {
        return Ok(None);
    }
    Ok(Some(LandRefusal::Untested {
        tree,
        kind: kind.clone(),
    }))
}
