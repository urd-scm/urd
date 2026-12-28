//! `urd unmount [DIR] [--discard]`: ends a virtual working copy (see
//! [`mounted`]): its daemon unmounts it, and forgets it with what it kept of
//! it. The folder is left empty: the marker under the mount goes with it.
//!
//! The working copy is the one at `DIR`, else the one the working directory is in. Its
//! daemon is the one its `.urd/mount` names, or the marker under the mount of one that is
//! not mounted; a mount whose daemon died can't be read, and then the daemon is the
//! machine's, which finds the working copy by its folder.
//!
//! A working copy that holds changes is not unmounted, as they would be lost
//! (`uncommitted-changes`, with their first paths), unless `--discard` says to lose them. One
//! that its daemon could not mount is not either (`not-mounted`), as its changes can't be
//! read, unless `--discard` says to lose them. A marker that names a working copy its daemon
//! keeps no more, as when the daemon's folder was emptied, is removed. A folder that a
//! program still uses is unmounted lazily: it is gone once the last one lets go of it. The
//! answer is the document `urd.unmount.v1`.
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
use crate::mounted::{self, Why};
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
    /// The files whose changes were discarded: none counted of one that was not mounted,
    /// whose changes can't be read.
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
/// runs to unmount it; `uncommitted-changes` if it holds changes, and `not-mounted` if its
/// daemon could not mount it, without `--discard`; the daemon's failures.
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
        match context.mounted().await {
            Ok(Some(mounted)) => (mounted.top.clone(), Some(mounted)),
            Ok(None) => {
                let location = context.repository().await?;
                return Err(not_mounted(location.top));
            }
            Err(failure) => match &*failure.details {
                // Not mounted: the marker under the mount names it.
                Details::NotMounted { top, .. } => (top.clone(), None),
                _ => return Err(failure),
            },
        }
    };
    let location = Location::of_top(top.clone());
    let marker = match &mounted {
        Some(_) => None,
        // A dead mount can't be read either.
        None => mounted::marker(&env, &location).await.ok().flatten(),
    };
    let node = match (&mounted, &marker) {
        (Some(mounted), _) => mounted.node.clone(),
        (None, Some(marker)) => marker.node.clone(),
        (None, None) => crate::node::folder(context.vars())
            .ok_or_else(|| mounted::no_daemon(None, "`urd unmount`"))?,
    };
    let control = mounted::control(&env, &node).await?;
    let failed = |error: &urd_engine::Error| repo::engine_failure(error, &location);
    // Whether the daemon serves it, else why not.
    let (workspace, served) = if let Some(mounted) = &mounted {
        (mounted.workspace.clone(), Ok(()))
    } else {
        let listed = control.list().await.map_err(|e| failed(&e))?;
        let found = listed
            .into_iter()
            .find(|workspace| Path::new(&workspace.top) == top);
        match (found, marker) {
            (Some(found), _) if found.mounted => (found.id, Ok(())),
            (Some(found), _) => (found.id, Err(found.error)),
            // Of a working copy its daemon keeps no more, the marker goes, and leaves the
            // folder empty.
            (None, Some(marker)) => {
                mounted::unmark(&env, &top).await?;
                return Ok(Unmounted {
                    top,
                    workspace: marker.workspace,
                    lazily: false,
                    discarded: 0,
                });
            }
            (None, None) => return Err(not_mounted(top)),
        }
    };
    let changes = match served {
        Ok(()) => {
            control
                .status(&workspace, None)
                .await
                .map_err(|e| failed(&e))?
                .changes
        }
        Err(_) if args.discard => Vec::new(),
        Err(error) => return Err(unreadable(&top, &node, error)),
    };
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

/// The failure of an unmount of the working copy `top`, of the daemon whose folder is `node`,
/// which could not mount it, as `error` says: its changes can't be read.
fn unreadable(top: &Path, node: &Path, error: String) -> Failure {
    let mut failure = mounted::not_mounted(top, node, Why::Failed(error));
    let said = match &*failure.details {
        Details::NotMounted {
            error: Some(error), ..
        } => error.clone(),
        _ => String::new(),
    };
    failure.message = format!(
        "{} is not mounted, as its daemon could not mount it: {said}; its changes can't be \
         read, and an unmount would lose them",
        top.display()
    );
    failure.hint = Some(
        "lose them with `urd unmount --discard`, or wait for its daemon to mount it again, \
         as `urd node status` says it tries"
            .to_owned(),
    );
    failure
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

#[cfg(test)]
mod tests {
    use super::*;

    fn text(lazily: bool, discarded: u64) -> String {
        let answer = Unmounted {
            top: PathBuf::from("/wc"),
            workspace: "w1".to_owned(),
            lazily,
            discarded,
        };
        let mut out = Vec::new();
        answer.write_text(&mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn an_unmount_says_what_it_discarded_and_whether_it_waits_for_programs() {
        assert_eq!(text(false, 0), "unmounted /wc\n");
        assert_eq!(
            text(false, 1),
            "unmounted /wc, its change to 1 file discarded\n"
        );
        assert_eq!(
            text(true, 3),
            "unmounted /wc, its changes to 3 files discarded: gone once the programs that use \
             it let go\n"
        );
    }

    #[test]
    fn an_unmount_refused_says_why() {
        let failure = unreadable(Path::new("/wc"), Path::new("/node"), "no fuse".to_owned());
        assert!(
            failure.message.starts_with(
                "/wc is not mounted, as its daemon could not mount it: no fuse; its changes"
            ),
            "{}",
            failure.message
        );
        let change = |n: usize| pn::Change {
            path: format!("f{n:02}"),
            ..Default::default()
        };
        let changes: Vec<pn::Change> = (0..=SHOWN_PATHS).map(change).collect();
        let all = refused(&changes[..SHOWN_PATHS]);
        assert!(
            all.message
                .ends_with("lose: f00, f01, f02, f03, f04, f05, f06, f07, f08, f09")
        );
        let more = refused(&changes);
        assert!(
            more.message
                .ends_with("lose: f00, f01, f02, f03, f04, f05, f06, f07, f08, f09, …")
        );
    }
}
