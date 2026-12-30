//! How the approvals of a changeset count toward a ref's rule of approvals ([`Approvals`]):
//! which of its attestations count, which do not and why, and how many those that count
//! make.
//!
//! An attestation counts if it holds at the time of the land, its author wrote the
//! repository when they made it, the rule names its author among its approvers if it names
//! some, it is not by one of the changeset's own people if the rule refuses them, and the
//! rule's entry for its author takes it: a person's, an agent's or either, and an agent's of
//! one of its models if it names some. Those that count count once each
//! ([`Counting::PerIdentity`]: each is of another identity, since a user keeps one
//! attestation per agent's model and id, and one as a person), or once per user
//! ([`Counting::PerPerson`]).

use std::collections::BTreeSet;
use std::fmt;

use urd_types::agent::Agent;

use crate::{Approvals, Approver, Attestation, Counting};

/// The most approvals that did not count which a refusal names for one changeset: the first
/// ones, by user, then by agent.
pub const MAX_UNCOUNTED: usize = 16;

/// An approval of a changeset that was given and did not count, and why.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Uncounted {
    /// Its author.
    pub by: String,
    /// The agent that made it for its author, if one did.
    pub agent: Option<Agent>,
    /// Why it did not count.
    pub why: NotCounted,
}

/// Why an approval did not count.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NotCounted {
    /// It was revoked.
    Revoked,
    /// It expired.
    Expired,
    /// Its author did not write the repository when they made it.
    NotWriter,
    /// The rule names approvers, and not its author.
    NotApprover,
    /// It is by one of the changeset's own people (its author, the owner of the workspace,
    /// who lands it), or their agent, and the rule refuses them.
    Own,
    /// It is the person's, and the rule takes an agent's alone for them.
    PersonRefused,
    /// It is an agent's, and the rule takes the person's alone for its author.
    AgentRefused,
    /// It is an agent's of a model the rule does not take.
    ModelRefused,
    /// The rule counts once per person, and its author counted already.
    SamePerson,
}

impl fmt::Display for NotCounted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Revoked => "revoked",
            Self::Expired => "expired",
            Self::NotWriter => "not a writer's",
            Self::NotApprover => "not by an approver the rule names",
            Self::Own => "by the changeset's own people, whom the rule refuses",
            Self::PersonRefused => "the person's, and the rule takes an agent's",
            Self::AgentRefused => "an agent's, and the rule takes the person's",
            Self::ModelRefused => "of a model the rule does not take",
            Self::SamePerson => "the person counted already",
        })
    }
}

impl fmt::Display for Uncounted {
    /// `bob: expired`, or `bob, with acme,large,2.1 (id 7f3a): an agent's, and the rule
    /// takes the person's`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.by)?;
        if let Some(agent) = &self.agent {
            write!(f, ", with {}", agent.model)?;
            if let Some(id) = &agent.id {
                write!(f, " (id {id})")?;
            }
        }
        write!(f, ": {}", self.why)
    }
}

/// How many of `found`, the attestations of a changeset's change of the kind `rule` names,
/// in the order of their keys, count toward `rule` at `now`, `own` saying whether a user is
/// one of the changeset's own people; and the first [`MAX_UNCOUNTED`] of those that do not,
/// with why.
pub(crate) fn count(
    rule: &Approvals,
    found: &[Attestation],
    now: i64,
    own: impl Fn(&str) -> bool,
) -> (u32, Vec<Uncounted>) {
    let mut people = BTreeSet::new();
    let mut counted = 0_u32;
    let mut uncounted = Vec::new();
    for attestation in found {
        let why = why_not(rule, attestation, now, &own).or_else(|| {
            let again = !people.insert(attestation.by.as_str());
            (rule.counting == Counting::PerPerson && again).then_some(NotCounted::SamePerson)
        });
        match why {
            None => counted = counted.saturating_add(1),
            Some(why) if uncounted.len() < MAX_UNCOUNTED => uncounted.push(Uncounted {
                by: attestation.by.clone(),
                agent: attestation.agent.clone(),
                why,
            }),
            Some(_) => {}
        }
    }
    (counted, uncounted)
}

/// Why `attestation` does not count toward `rule` at `now`, if it does not.
fn why_not(
    rule: &Approvals,
    attestation: &Attestation,
    now: i64,
    own: impl Fn(&str) -> bool,
) -> Option<NotCounted> {
    let by = attestation.by.as_str();
    if attestation.revoked.is_some() {
        return Some(NotCounted::Revoked);
    }
    if attestation.is_expired_at(now) {
        return Some(NotCounted::Expired);
    }
    if !attestation.writer {
        return Some(NotCounted::NotWriter);
    }
    if !named(&rule.approvers, by) {
        return Some(NotCounted::NotApprover);
    }
    if rule.refuse_self && own(by) {
        return Some(NotCounted::Own);
    }
    let (approver, models) = rule.approver_for(by);
    match (&attestation.agent, approver) {
        (None, Approver::Agent) => Some(NotCounted::PersonRefused),
        (Some(_), Approver::Person) => Some(NotCounted::AgentRefused),
        (Some(agent), _)
            if !models.is_empty() && !models.iter().any(|model| model.matches(&agent.model)) =>
        {
            Some(NotCounted::ModelRefused)
        }
        _ => None,
    }
}

/// Whether `user` is among `users`, a rule's list of users in their order: any user, if it
/// names none.
pub(crate) fn named(users: &[String], user: &str) -> bool {
    users.is_empty()
        || users
            .binary_search_by(|named| named.as_str().cmp(user))
            .is_ok()
}
