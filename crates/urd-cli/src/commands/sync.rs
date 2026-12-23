//! `urd sync`: the working copy of a remote repository moved to the newest head of the ref
//! it follows on the server.
//!
//! 1. A sync that stopped on the way, with the checkout naming its target, finishes first.
//! 2. Otherwise the working copy must hold no change: a status against the base first, and
//!    `uncommitted-changes` if it finds any, to commit before.
//! 3. The ref is read on the server. At the base: nothing to do. Ahead of the base: the
//!    tree of its head is fetched into the cache, the checkout names it as its target, the
//!    files that differ are written or removed (see [`materialize`](crate::materialize)),
//!    then the checkout moves to it. Behind the base, as after a commit whose ref could not
//!    be moved: the ref is moved forward to the base. Missing: it is made at the base.
//!    Anywhere else: `diverged`, and nothing changes.
//!
//! The answer is the document `urd.sync.v1`: the ref, the changesets the working copy was
//! and is at, what was done (`up-to-date`, `forward`, `ahead` or `made`), and the files
//! written and removed.

use std::io;

use serde::Serialize;
use urd_engine::{Error, Moves, RefRules, RepoApi};
use urd_env::Env;
use urd_rpc::{FetchProgress, Trees};
use urd_types::id::ChangesetId;

use crate::checkout::Checkout;
use crate::context::Context;
use crate::failure::{Details, Failure};
use crate::git::IgnoreRules;
use crate::materialize::{Moved, materialize};
use crate::output::{Answer, Document};
use crate::progress::{self, Line};
use crate::remote::{Remote, objects_failure};
use crate::repo::{self, Access, engine_failure};
use crate::repository::Location;

/// The answer of `urd sync`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Sync {
    /// The ref the working copy follows.
    pub reference: String,
    /// The changeset it was at, if any.
    pub from: Option<String>,
    /// The changeset it is at, if any.
    pub to: Option<String>,
    /// What was done: `up-to-date`, `forward` (the files moved to the ref's head), `ahead`
    /// (the ref moved forward to the working copy's changeset) or `made` (the ref made
    /// there).
    pub action: &'static str,
    /// The files written.
    pub written: u64,
    /// The files removed.
    pub removed: u64,
}

impl Document for Sync {
    const SCHEMA: &'static str = "urd.sync.v1";
}

impl Answer for Sync {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        let at = self.to.as_deref().unwrap_or("no changeset");
        match self.action {
            "forward" => writeln!(
                out,
                "{}: moved to {at}: {} files written, {} removed",
                self.reference, self.written, self.removed
            ),
            "ahead" => writeln!(
                out,
                "{}: moved forward on the server to {at}",
                self.reference
            ),
            "made" => writeln!(out, "{}: made on the server at {at}", self.reference),
            _ => writeln!(out, "{}: up to date at {at}", self.reference),
        }
    }
}

/// Runs `urd sync`, a line of progress on `err` at a terminal.
///
/// # Errors
///
/// `not-remote` in a local repository; `uncommitted-changes` if the working copy holds
/// changes; `diverged` if it and the ref went separate ways; the failures of the server
/// and of the disk.
pub async fn run<E: Env>(
    context: &mut Context<E>,
    err: &mut dyn io::Write,
) -> Result<Sync, Failure> {
    let location = context.repository().await?;
    let rules = context.ignore_rules().await?;
    let env = context.env().clone();
    let terminal = context.stderr_is_terminal();
    let opened = repo::open_api(context, &location, Access::Writing).await?;
    let mut warnings = Vec::new();
    let mut line = Line::new(err, terminal);
    let synced = match opened.remote() {
        None => Err(Failure::new(
            "the repository is local: there is no server to sync with",
            Some("`urd publish` sends it to a server, which it then works through".to_owned()),
            Details::NotRemote {},
        )),
        Some(remote) => {
            sync(
                &env,
                remote,
                &location,
                Some(&rules),
                &mut line,
                &mut warnings,
            )
            .await
        }
    };
    line.end();
    opened.close(context).await;
    for warning in warnings {
        context.warn(warning);
    }
    synced
}

/// Syncs the working copy at `location` with `remote`, as the [module documentation](self)
/// says; with no status first if `rules` is `None`, for a working copy that a clone just
/// made.
///
/// # Errors
///
/// As [`run`].
pub async fn sync<E: Env>(
    env: &E,
    remote: &Remote<E>,
    location: &Location,
    rules: Option<&IgnoreRules>,
    line: &mut Line<'_>,
    warnings: &mut Vec<String>,
) -> Result<Sync, Failure> {
    let mut checkout = remote.checkout();
    let from = checkout.base;
    let mut moved = Moved::default();
    if let Some(target) = checkout.target {
        moved = move_to(env, remote, location, &mut checkout, target, line).await?;
    } else if let Some(rules) = rules {
        let scanned = repo::scan(env, remote, location, rules, warnings).await?;
        let changes = scanned.status.changes.len() as u64;
        if changes > 0 {
            return Err(Failure::new(
                format!("the working copy holds {changes} changes, which a sync would overwrite"),
                Some("commit them first, with `urd commit`".to_owned()),
                Details::UncommittedChanges { changes },
            ));
        }
    }
    let failed = |error: &Error| engine_failure(error, location);
    let name = checkout.reference.clone();
    let head = remote.reference(&name).await.map_err(|e| failed(&e))?;
    let action = match (head, checkout.base) {
        (None, None) => "up-to-date",
        (None, Some(base)) => {
            let rules = RefRules {
                moves: Moves::Forward,
            };
            remote
                .make_ref(&name, base, rules)
                .await
                .map_err(|e| failed(&e))?;
            "made"
        }
        (Some(now), base) if Some(now.head) == base => {
            if moved == Moved::default() {
                "up-to-date"
            } else {
                "forward"
            }
        }
        (Some(now), base) => {
            let forward = match base {
                None => true,
                Some(base) => remote
                    .is_ancestor(base, now.head)
                    .await
                    .map_err(|e| failed(&e))?,
            };
            if forward {
                let more = move_to(env, remote, location, &mut checkout, now.head, line).await?;
                moved.written += more.written;
                moved.removed += more.removed;
                "forward"
            } else if let Some(base) = base
                && remote
                    .is_ancestor(now.head, base)
                    .await
                    .map_err(|e| failed(&e))?
            {
                remote
                    .move_ref(&name, base, now.version)
                    .await
                    .map_err(|e| failed(&e))?;
                "ahead"
            } else {
                return Err(diverged(&checkout, now.head));
            }
        }
    };
    let id = |id: Option<ChangesetId>| id.map(|id| id.to_string());
    Ok(Sync {
        reference: name.to_string(),
        from: id(from),
        to: id(checkout.base),
        action,
        written: moved.written,
        removed: moved.removed,
    })
}

/// Moves the working copy at `location` to `target`: its tree fetched into the cache, the
/// checkout naming it as its target, the files moved, then the checkout at it.
///
/// # Errors
///
/// The failures of the server and of the disk.
pub async fn move_to<E: Env>(
    env: &E,
    remote: &Remote<E>,
    location: &Location,
    checkout: &mut Checkout,
    target: ChangesetId,
    line: &mut Line<'_>,
) -> Result<Moved, Failure> {
    let failed = |error: Error| engine_failure(&error, location);
    let root = remote.root_tree(target).await.map_err(failed)?;
    let progress = FetchProgress::default();
    let fetch = remote
        .objects()
        .fetch_with_progress(root, remote.cache(), Trees::Auto, &progress);
    let describe = || {
        format!(
            "fetched {} objects, {}",
            progress.objects(),
            progress::size(progress.bytes())
        )
    };
    let fetched = line.during(fetch, describe).await;
    line.end();
    fetched.map_err(|error| failed(objects_failure(error)))?;
    let before = match checkout.base {
        Some(base) => Some(remote.root_tree(base).await.map_err(failed)?),
        None => None,
    };
    checkout.target = Some(target);
    remote.set_checkout(checkout.clone()).await?;
    let moved = materialize(env, remote, location, before, Some(root)).await?;
    checkout.base = Some(target);
    checkout.target = None;
    checkout.version += 1;
    remote.set_checkout(checkout.clone()).await?;
    Ok(moved)
}

/// The failure of a working copy at `checkout` whose ref went elsewhere, to `head`.
fn diverged(checkout: &Checkout, head: ChangesetId) -> Failure {
    let base = checkout.base.map(|base| base.to_string());
    Failure::new(
        format!(
            "the working copy and `{}` went separate ways: the ref is at {head} on the server, \
             and the working copy at {}",
            checkout.reference,
            base.as_deref().unwrap_or("no changeset")
        ),
        Some("neither is ahead of the other: nothing was changed".to_owned()),
        Details::Diverged {
            reference: checkout.reference.to_string(),
            base,
            head: head.to_string(),
        },
    )
}
