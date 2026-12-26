//! `urd unmount [DIR] [--discard]`: ends a virtual working copy (see
//! [`mounted`](crate::mounted)): its daemon unmounts it, and forgets it with what it kept of
//! it. The folder is left empty.
//!
//! The working copy is the one at `DIR`, else the one the working directory is in. Its
//! daemon is the one its `.urd/mount` names; a mount whose daemon died can't be read, and
//! then the daemon is the machine's, which finds the working copy by its folder.
//!
//! A working copy that holds changes is not unmounted, as they would be lost
//! (`uncommitted-changes`, with their first paths), unless `--discard` says to lose them. A
//! folder that a program still uses is unmounted lazily: it is gone once the last one lets go
//! of it. The answer is the document `urd.unmount.v1`.
//!
//! It is a command of its own, not one of `urd node`'s: a virtual working copy is the user's,
//! made by `urd clone` and found by its folder as a materialized one is; the daemon that
//! serves it is a detail.

use std::io;
use std::path::{Path, PathBuf};

use serde::Serialize;
use urd_env::Env;
use urd_proto::node::v1 as pn;

use crate::cli::UnmountArgs;
use crate::commands::sync::SHOWN_PATHS;
use crate::context::Context;
use crate::failure::{Details, Failure};
use crate::mounted;
use crate::output::{Answer, Document};
use crate::repo;
use crate::repository::Location;

/// The answer of `urd unmount`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Unmounted {
    /// The top of the working copy: an absolute path.
    #[serde(serialize_with = "crate::failure::path_text")]
    pub top: PathBuf,
    /// Its id, at its daemon.
    pub workspace: String,
    /// Whether a program still used the folder: it is unmounted once the last one lets go.
    pub lazily: bool,
    /// The files whose changes were discarded.
    pub discarded: u64,
}

impl Document for Unmounted {
    const SCHEMA: &'static str = "urd.unmount.v1";
}

impl Answer for Unmounted {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        let top = self.top.display();
        let discarded = match self.discarded {
            0 => String::new(),
            1 => ", its change to 1 file discarded".to_owned(),
            n => format!(", its changes to {n} files discarded"),
        };
        if self.lazily {
            writeln!(
                out,
                "unmounted {top}{discarded}: gone once the programs that use it let go"
            )
        } else {
            writeln!(out, "unmounted {top}{discarded}")
        }
    }
}

/// Runs `urd unmount`.
///
/// # Errors
///
/// `not-a-repository` if there is no virtual working copy there; `no-daemon` if no daemon
/// runs to unmount it; `uncommitted-changes` if it holds changes, without `--discard`; the
/// daemon's failures.
pub async fn run<E: Env>(
    args: &UnmountArgs,
    context: &mut Context<E>,
) -> Result<Unmounted, Failure> {
    let env = context.env().clone();
    let (top, mounted) = if let Some(dir) = &args.dir {
        let top: PathBuf = context.cwd().join(dir).components().collect();
        // The mount of a daemon that died can't be read: its folder names it.
        let node = crate::node::folder(context.vars());
        let read = mounted::of(&env, node.as_deref(), &Location::of_top(top.clone())).await;
        (top, read.ok().flatten())
    } else {
        let Some(mounted) = context.mounted().await? else {
            let location = context.repository().await?;
            return Err(not_mounted(location.top));
        };
        (mounted.top.clone(), Some(mounted))
    };
    let location = Location::of_top(top.clone());
    let node = match &mounted {
        Some(mounted) => mounted.node.clone(),
        None => crate::node::folder(context.vars())
            .ok_or_else(|| mounted::no_daemon(None, "`urd unmount`"))?,
    };
    let control = mounted::control(&env, &node).await?;
    let failed = |error: &urd_engine::Error| repo::engine_failure(error, &location);
    let workspace = match &mounted {
        Some(mounted) => mounted.workspace.clone(),
        None => control
            .list()
            .await
            .map_err(|e| failed(&e))?
            .into_iter()
            .find(|workspace| Path::new(&workspace.top) == top)
            .map(|workspace| workspace.id)
            .ok_or_else(|| not_mounted(top.clone()))?,
    };
    let changes = control
        .status(&workspace, None)
        .await
        .map_err(|e| failed(&e))?
        .changes;
    if !changes.is_empty() && !args.discard {
        return Err(refused(&changes));
    }
    let request = pn::UnmountRequest {
        workspace: workspace.clone(),
        discard: args.discard,
        ..Default::default()
    };
    let lazily = control.unmount(request).await.map_err(|e| failed(&e))?;
    Ok(Unmounted {
        top,
        workspace,
        lazily,
        discarded: changes.len() as u64,
    })
}

/// The failure of an unmount of `top`, which is no virtual working copy.
fn not_mounted(top: PathBuf) -> Failure {
    Failure::new(
        format!("{} is no virtual working copy", top.display()),
        Some("`urd unmount` ends a working copy that `urd clone` mounted".to_owned()),
        Details::NotARepository {
            start: top,
            from: "unmount",
        },
    )
}

/// The failure of an unmount of a working copy that holds `changes`.
fn refused(changes: &[pn::Change]) -> Failure {
    let count = changes.len() as u64;
    let paths: Vec<String> = changes
        .iter()
        .take(SHOWN_PATHS)
        .map(|change| change.path.clone())
        .collect();
    let more = if paths.len() < changes.len() {
        ", …"
    } else {
        ""
    };
    Failure::new(
        format!(
            "the working copy holds {count} changes, which an unmount would lose: {}{more}",
            paths.join(", ")
        ),
        Some("keep them elsewhere first, or lose them with `urd unmount --discard`".to_owned()),
        Details::UncommittedChanges {
            changes: count,
            paths,
        },
    )
}
