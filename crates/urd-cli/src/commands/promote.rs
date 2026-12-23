//! `urd promote REF REVISION`: a ref moved forward, to a changeset that descends from its
//! head.
//!
//! The work of a workspace reaches a ref this way, and only this way: a ref never moves
//! back, and never sideways. The ref is read, the changeset checked to descend from its
//! head (`not-forward` otherwise), then the ref moved on the condition that it is where it
//! was read. Where another moved it meanwhile, `ref-moved` names where it is now, and
//! nothing changes: the promotion is not tried again, as the ref may now be past the
//! changeset. A ref at the changeset already is `up-to-date`. On a server, the move needs a
//! token that writes.
//!
//! The answer is the document `urd.promote.v1`: the ref, the changesets it was and is at,
//! and what was done, `moved` or `up-to-date`.

use std::io;

use serde::Serialize;
use urd_engine::{Error, RefName, Refusal, RepoApi};
use urd_env::Env;
use urd_types::id::ChangesetId;

use crate::commands::commit::short;
use crate::commands::switch::no_such_reference;
use crate::context::Context;
use crate::failure::{Details, Failure};
use crate::output::{Answer, Document};
use crate::repo::{self, Access, engine_failure};
use crate::repository::Location;
use crate::resolve::Resolver;

/// The answer of `urd promote`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Promoted {
    /// The ref.
    pub reference: String,
    /// The changeset it was at.
    pub from: String,
    /// The changeset it is at.
    pub to: String,
    /// What was done: `moved` or `up-to-date`.
    pub action: &'static str,
}

impl Document for Promoted {
    const SCHEMA: &'static str = "urd.promote.v1";
}

impl Answer for Promoted {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        let short = |id: &str| -> String {
            id.chars()
                .take(crate::commands::commit::SHORT_ID_DIGITS)
                .collect()
        };
        match self.action {
            "moved" => writeln!(
                out,
                "{}: moved from {} to {}",
                self.reference,
                short(&self.from),
                short(&self.to)
            ),
            _ => writeln!(out, "{}: up to date at {}", self.reference, short(&self.to)),
        }
    }
}

/// Runs `urd promote`.
///
/// # Errors
///
/// `no-such-reference`; the failures of resolving `revision`; `not-forward`; `ref-moved`;
/// `denied` on a server, with a token that does not write; the failures of the repository.
pub async fn run<E: Env>(
    reference: &RefName,
    revision: &str,
    context: &mut Context<E>,
) -> Result<Promoted, Failure> {
    let location = context.repository().await?;
    let opened = repo::open_api(context, &location, Access::Writing).await?;
    let promoted = promote(&opened.engine, &location, reference, revision).await;
    opened.close(context).await;
    promoted
}

/// Moves `reference` forward to `revision`, through `api`.
///
/// # Errors
///
/// As [`run`].
pub async fn promote<A: RepoApi>(
    api: &A,
    location: &Location,
    reference: &RefName,
    revision: &str,
) -> Result<Promoted, Failure> {
    let failed = |error: &Error| engine_failure(error, location);
    let to = Resolver::new(api, location).parse(revision).await?;
    let now = api
        .reference(reference)
        .await
        .map_err(|e| failed(&e))?
        .ok_or_else(|| no_such_reference(reference))?;
    let answer = |action| Promoted {
        reference: reference.to_string(),
        from: now.head.to_string(),
        to: to.to_string(),
        action,
    };
    if now.head == to {
        return Ok(answer("up-to-date"));
    }
    if !api
        .is_ancestor(now.head, to)
        .await
        .map_err(|e| failed(&e))?
    {
        return Err(not_forward(reference, now.head, to));
    }
    match api.move_ref(reference, to, now.version).await {
        Ok(_) => Ok(answer("moved")),
        Err(Error::RefMoved { now }) => Err(ref_moved(reference, now.map(|now| now.head))),
        Err(Error::Refused(Refusal::NotForward { head, .. })) => {
            Err(not_forward(reference, head, to))
        }
        Err(error) => Err(failed(&error)),
    }
}

/// The failure of a promotion of `reference`, at `head`, to `to`, which does not descend
/// from it.
fn not_forward(reference: &RefName, head: ChangesetId, to: ChangesetId) -> Failure {
    Failure::new(
        format!(
            "{} does not descend from {}, where `{reference}` is: a ref only moves forward",
            short(&to),
            short(&head)
        ),
        Some(format!(
            "bring the work onto `{reference}` first: a changeset whose ancestors hold {}",
            short(&head)
        )),
        Details::NotForward {
            reference: reference.to_string(),
            head: head.to_string(),
            to: to.to_string(),
        },
    )
}

/// The failure of a promotion of `reference` that another moved meanwhile, to `now`.
fn ref_moved(reference: &RefName, now: Option<ChangesetId>) -> Failure {
    let at = now.map_or_else(
        || "is gone".to_owned(),
        |now| format!("is at {}", short(&now)),
    );
    Failure::new(
        format!("`{reference}` moved while it was promoted: it {at} now, and stays there"),
        Some(
            "see where it is with `urd refs`, then promote again if it is still behind".to_owned(),
        ),
        Details::RefMoved {
            reference: reference.to_string(),
            head: now.map(|now| now.to_string()),
        },
    )
}
