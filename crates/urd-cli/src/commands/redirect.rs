//! `urd redirect add PATH`, `urd redirect remove PATH [--discard]` and `urd redirect list`:
//! the paths of a virtual working copy (see [`mounted`]) that its mount serves from folders
//! of its daemon's on the local disk.
//!
//! A redirected path is a symbolic link, in the mount, to a folder of the daemon's, so that
//! what a program writes under it, as the output of a build, never goes through the mount:
//! it is on the local disk, at its speed. Nothing under it is part of the working copy:
//! never in `urd status` or `urd diff`, never committed. The daemon keeps the paths with the
//! working copy, and makes their folders again when it mounts it; `urd node status` counts
//! what they take, apart from its caches, and `urd unmount` removes them.
//!
//! Each path is given from the working directory. One outside the working copy, and its
//! top, are `usage`. A path the working copy holds anything at, tracked or not, is refused
//! (`redirect-refused`, with the reason `tracked` or `untracked`), as are `.urd` and the
//! paths in it (`reserved`), and a path inside or above a redirected one (`overlaps`, with
//! the other). A path redirected already is kept as it is (the action `kept`). `remove` of a
//! path that is not redirected is refused (`not-redirected`); it keeps the folder, with what
//! it holds, unless `--discard` says to remove it.
//!
//! In a virtual working copy that its daemon keeps and could not mount, each works too, on
//! the daemon's record alone: a path added shows as its link, and its folder is made, when
//! the working copy mounts. What it holds can't be looked at meanwhile, so a path is refused
//! only as `.urd` or for an overlap: the link shows whatever it holds there. Where its daemon
//! does not run, each is `not-mounted`.
//!
//! The answers are the documents `urd.redirect.v1`, of `add` and `remove`, and
//! `urd.redirections.v1`, of `list`. In a materialized working copy, which is on the local
//! disk already, each is `not-a-repository`.

use std::io;
use std::path::{Path, PathBuf};

use serde::Serialize;
use urd_env::Env;
use urd_proto::node::v1 as pn;
use urd_types::path::RepoPath;

use crate::commands::commit::named_paths;
use crate::commands::status::{bad_answer, system_path};
use crate::context::Context;
use crate::failure::{Code, Details, Failure};
use crate::mounted::{self, Mounted};
use crate::output::{Answer, Document};
use crate::repo::{engine_failure, for_person};
use crate::repository::Location;

/// The name of `.urd`, the mount's own folder, at the top of a virtual working copy.
const URD_DIR: &str = ".urd";

/// The answer of `urd redirect add` and `urd redirect remove`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Redirected {
    /// What was done: `added`, `kept` (the path was redirected already) or `removed`.
    pub action: &'static str,
    /// The path, from the top of the working copy.
    pub path: String,
    /// Its folder, on the local disk: an absolute path.
    #[serde(serialize_with = "crate::failure::path_text")]
    pub folder: PathBuf,
    /// Whether the folder was removed, with what it held.
    pub discarded: bool,
    /// How the mount shows it: `bind` for an ordinary folder on which Urd's privileged
    /// helper binds the folder; left out for a link.
    #[serde(skip_serializing_if = "is_link")]
    pub kind: String,
    /// What the daemon did otherwise than asked: a bind made a link.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    /// The path, for a person in the working directory.
    #[serde(skip)]
    pub shown: PathBuf,
    /// Whether the working copy is mounted: else the link shows once it is.
    #[serde(skip)]
    pub mounted: bool,
}

impl Document for Redirected {
    const SCHEMA: &'static str = "urd.redirect.v1";
}

impl Answer for Redirected {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        let (shown, folder) = (self.shown.display(), self.folder.display());
        if let Some(warning) = &self.warning {
            writeln!(out, "warning: {warning}")?;
        }
        let what = if self.kind == "bind" {
            "a bind of"
        } else {
            "a link to"
        };
        match self.action {
            "added" if !self.mounted => writeln!(
                out,
                "redirected {shown}: {what} {folder}, once the working copy is mounted"
            ),
            "added" => writeln!(out, "redirected {shown}: {what} {folder}"),
            "kept" => writeln!(out, "{shown} is redirected already: {what} {folder}"),
            _ => {
                let fate = if self.discarded { "removed" } else { "kept" };
                writeln!(
                    out,
                    "{shown} is no longer redirected; its folder {folder} is {fate}"
                )
            }
        }
    }
}

/// The answer of `urd redirect list`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Redirections {
    /// The top of the working copy: an absolute path.
    #[serde(serialize_with = "crate::failure::path_text")]
    pub top: PathBuf,
    /// Its redirected paths, in their order.
    pub redirections: Vec<RedirectionEntry>,
    /// The working directory, from which a person reads the paths.
    #[serde(skip)]
    pub cwd: PathBuf,
}

/// A redirected path, as `urd redirect list` writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RedirectionEntry {
    /// The path, from the top of the working copy.
    pub path: String,
    /// Its folder, on the local disk: an absolute path.
    #[serde(serialize_with = "crate::failure::path_text")]
    pub folder: PathBuf,
    /// `bind` for a folder Urd's privileged helper binds; left out for a link.
    #[serde(skip_serializing_if = "is_link")]
    pub kind: String,
    /// Whether the working copy holds files at the path, which the redirection hides.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub shadows: bool,
}

impl Document for Redirections {
    const SCHEMA: &'static str = "urd.redirections.v1";
}

impl Answer for Redirections {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        if self.redirections.is_empty() {
            return writeln!(out, "no redirections");
        }
        for entry in &self.redirections {
            let shown = match RepoPath::new(entry.path.as_str()) {
                Ok(path) => for_person(&self.cwd, &system_path(&self.top, &path)),
                Err(_) => PathBuf::from(&entry.path),
            };
            let bound = if entry.kind == "bind" { " (bound)" } else { "" };
            writeln!(
                out,
                "{} -> {}{bound}",
                shown.display(),
                entry.folder.display()
            )?;
            if entry.shadows {
                writeln!(
                    out,
                    "  the working copy holds files there, hidden while it is redirected"
                )?;
            }
        }
        Ok(())
    }
}

/// Runs `urd redirect add`.
///
/// # Errors
///
/// `not-a-repository` in a materialized working copy; `not-mounted` in a virtual one whose
/// daemon does not run; `usage` for a path outside the working copy, or its top;
/// `redirect-refused` for a path that may not be redirected; `no-daemon` if no daemon runs;
/// the daemon's failures.
pub async fn add<E: Env>(
    path: &Path,
    kind: Option<&str>,
    context: &mut Context<E>,
) -> Result<Redirected, Failure> {
    let mounted = virtual_one(context).await?;
    let location = Location::of_top(mounted.top.clone());
    let named = named(&location, context.cwd(), path)?;
    let shown = for_person(context.cwd(), &system_path(&location.top, &named));
    if named.components().next() == Some(URD_DIR) {
        return Err(refused(
            &named,
            &shown,
            "reserved",
            None,
            format!(
                "{} is the mount's own: it may not be redirected",
                shown.display()
            ),
        ));
    }
    let control = mounted::control(context.env(), &mounted.node).await?;
    let request = pn::RedirectRequest {
        workspace: mounted.workspace.clone(),
        path: named.as_str().to_owned(),
        kind: kind.unwrap_or_default().to_owned(),
        ..Default::default()
    };
    let answer = control
        .redirect(request)
        .await
        .map_err(|error| engine_failure(&error, &location))?;
    if let Some(refusal) = answer.refused.as_option() {
        return Err(refusal_failure(
            refusal,
            &named,
            &shown,
            &location,
            context.cwd(),
        ));
    }
    let redirection = answer
        .redirection
        .as_option()
        .ok_or_else(|| bad_answer(&location, &"a redirection without its folder"))?;
    Ok(Redirected {
        action: if answer.kept { "kept" } else { "added" },
        path: named.as_str().to_owned(),
        folder: PathBuf::from(&redirection.folder),
        discarded: false,
        kind: kind_of(&redirection.kind),
        warning: (!answer.warning.is_empty()).then(|| answer.warning.clone()),
        shown,
        mounted: answer
            .workspace
            .as_option()
            .is_none_or(|workspace| workspace.mounted),
    })
}

/// Runs `urd redirect remove`.
///
/// # Errors
///
/// `not-a-repository` in a materialized working copy; `not-mounted` in a virtual one whose
/// daemon does not run; `usage` for a path outside the working copy, or its top;
/// `redirect-refused` for a path that is not redirected; `no-daemon` if no daemon runs; the
/// daemon's failures.
pub async fn remove<E: Env>(
    path: &Path,
    discard: bool,
    context: &mut Context<E>,
) -> Result<Redirected, Failure> {
    let mounted = virtual_one(context).await?;
    let location = Location::of_top(mounted.top.clone());
    let named = named(&location, context.cwd(), path)?;
    let shown = for_person(context.cwd(), &system_path(&location.top, &named));
    let control = mounted::control(context.env(), &mounted.node).await?;
    let request = pn::UnredirectRequest {
        workspace: mounted.workspace.clone(),
        path: named.as_str().to_owned(),
        discard,
        ..Default::default()
    };
    let answer = control
        .unredirect(request)
        .await
        .map_err(|error| engine_failure(&error, &location))?;
    if let Some(refusal) = answer.refused.as_option() {
        return Err(refusal_failure(
            refusal,
            &named,
            &shown,
            &location,
            context.cwd(),
        ));
    }
    let redirection = answer
        .redirection
        .as_option()
        .ok_or_else(|| bad_answer(&location, &"a redirection without its folder"))?;
    Ok(Redirected {
        action: "removed",
        path: named.as_str().to_owned(),
        folder: PathBuf::from(&redirection.folder),
        discarded: answer.discarded,
        kind: kind_of(&redirection.kind),
        warning: None,
        shown,
        mounted: answer
            .workspace
            .as_option()
            .is_none_or(|workspace| workspace.mounted),
    })
}

/// Runs `urd redirect list`.
///
/// # Errors
///
/// `not-a-repository` in a materialized working copy; `not-mounted` in a virtual one whose
/// daemon does not run; `no-daemon` if no daemon runs; the daemon's failures.
pub async fn list<E: Env>(context: &mut Context<E>) -> Result<Redirections, Failure> {
    let mounted = virtual_one(context).await?;
    let location = Location::of_top(mounted.top.clone());
    let control = mounted::control(context.env(), &mounted.node).await?;
    let listed = control
        .list()
        .await
        .map_err(|error| engine_failure(&error, &location))?;
    let workspace = listed
        .into_iter()
        .find(|workspace| workspace.id == mounted.workspace)
        .ok_or_else(|| {
            mounted::not_mounted(&mounted.top, &mounted.node, mounted::Why::Forgotten)
        })?;
    Ok(Redirections {
        top: mounted.top,
        redirections: workspace
            .redirections
            .into_iter()
            .map(|redirection| RedirectionEntry {
                kind: kind_of(&redirection.kind),
                shadows: redirection.shadows,
                path: redirection.path,
                folder: PathBuf::from(redirection.folder),
            })
            .collect(),
        cwd: context.cwd().to_path_buf(),
    })
}

/// The virtual working copy the working directory is in: mounted, or one its daemon keeps
/// and could not mount.
///
/// # Errors
///
/// `not-a-repository` in a materialized one, and where there is none; the failures of
/// [`Context::mounted`].
async fn virtual_one<E: Env>(context: &mut Context<E>) -> Result<Mounted, Failure> {
    match context.mounted().await {
        Ok(Some(mounted)) => return Ok(mounted),
        Ok(None) => {}
        Err(failure) if failure.code == Code::NotMounted => {
            let location = context.located().await?;
            return mounted::kept_unmounted(context.env(), &location)
                .await?
                .ok_or(failure);
        }
        Err(failure) => return Err(failure),
    }
    let top = context.repository().await?.top;
    Err(Failure::new(
        format!("{} is no virtual working copy", top.display()),
        Some(
            "`urd redirect` serves a path of a working copy that `urd clone` mounted from a \
             folder on the local disk: a materialized one is on the local disk already"
                .to_owned(),
        ),
        Details::NotARepository {
            start: top,
            from: "redirect",
        },
    ))
}

/// The path of the working copy at `location` that `given`, from `cwd`, names.
///
/// # Errors
///
/// `usage` for a path outside the working copy, or its top.
fn named(location: &Location, cwd: &Path, given: &Path) -> Result<RepoPath, Failure> {
    named_paths(location, cwd, &[given.to_path_buf()])?
        .pop()
        .ok_or_else(|| {
            Failure::new(
                format!(
                    "{} is the top of the working copy, which can't be redirected",
                    given.display()
                ),
                Some("name a folder in the working copy".to_owned()),
                Details::Usage {
                    problem: "invalid-value",
                    argument: Some("PATH".to_owned()),
                    value: Some(given.display().to_string()),
                    suggestions: Vec::new(),
                },
            )
        })
}

/// The failure `redirect-refused` of `path`, shown `shown`, for `reason`.
fn refused(
    path: &RepoPath,
    shown: &Path,
    reason: &'static str,
    other: Option<String>,
    message: String,
) -> Failure {
    let hint = match reason {
        "tracked" => Some(
            "redirect a path the working copy holds nothing at, as the folder of a build's \
             output"
                .to_owned(),
        ),
        "untracked" => Some(format!(
            "move or remove what is at {} first: a redirection would hide it",
            shown.display()
        )),
        "overlaps" => Some(
            "redirect the one path only: what is under a redirected one is on the local disk \
             already"
                .to_owned(),
        ),
        "not-redirected" => Some("`urd redirect list` lists the redirected paths".to_owned()),
        _ => None,
    };
    Failure::new(
        message,
        hint,
        Details::RedirectRefused {
            path: path.as_str().to_owned(),
            reason,
            other,
        },
    )
}

/// The failure of a call about `path`, shown `shown`, in the working copy at `location`, that
/// the daemon refused as `refusal`, for a person in `cwd`.
fn refusal_failure(
    refusal: &pn::Refused,
    path: &RepoPath,
    shown: &Path,
    location: &Location,
    cwd: &Path,
) -> Failure {
    let shown_text = shown.display();
    let (reason, message, other) = match refusal.refusal {
        buffa::EnumValue::Known(pn::Refusal::REFUSAL_TRACKED) => (
            "tracked",
            format!("{shown_text} is tracked: what is there would be out of reach"),
            None,
        ),
        buffa::EnumValue::Known(pn::Refusal::REFUSAL_UNTRACKED) => (
            "untracked",
            format!("{shown_text} holds what the working copy made: a redirection would hide it"),
            None,
        ),
        buffa::EnumValue::Known(pn::Refusal::REFUSAL_OVERLAPS) => {
            let other = match RepoPath::new(refusal.path.as_str()) {
                Ok(other) => for_person(cwd, &system_path(&location.top, &other)),
                Err(_) => PathBuf::from(&refusal.path),
            };
            (
                "overlaps",
                format!(
                    "{shown_text} is inside or above {}, which is redirected",
                    other.display()
                ),
                Some(refusal.path.clone()),
            )
        }
        buffa::EnumValue::Known(pn::Refusal::REFUSAL_RESERVED) => (
            "reserved",
            format!("{shown_text} is the mount's own: it may not be redirected"),
            None,
        ),
        buffa::EnumValue::Known(pn::Refusal::REFUSAL_NOT_REDIRECTED) => (
            "not-redirected",
            format!("{shown_text} is not redirected"),
            None,
        ),
        _ => return bad_answer(location, &refusal.message),
    };
    refused(path, shown, reason, other, message)
}

/// The kind of a redirection as the daemon names it: `link` for none (an older daemon's).
fn kind_of(kind: &str) -> String {
    if kind.is_empty() { "link" } else { kind }.to_owned()
}

/// Whether `kind` is a link's, which the answers leave out.
#[allow(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if takes a reference"
)]
fn is_link(kind: &String) -> bool {
    kind == "link"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_redirection_kept_already_says_so() {
        let answer = Redirected {
            action: "kept",
            path: "target".to_owned(),
            folder: PathBuf::from("/cache/target"),
            discarded: false,
            kind: "link".to_owned(),
            warning: None,
            shown: PathBuf::from("target"),
            mounted: true,
        };
        let mut out = Vec::new();
        answer.write_text(&mut out).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "target is redirected already: a link to /cache/target\n"
        );
    }

    #[test]
    fn each_refusal_of_the_daemon_is_a_refusal_with_its_reason_and_hint() {
        let path = RepoPath::new("target").unwrap();
        let location = Location::of_top(PathBuf::from("/wc"));
        let failure = |refusal, other: &str| {
            let refused = pn::Refused {
                refusal: buffa::EnumValue::Known(refusal),
                path: other.to_owned(),
                message: "refused".to_owned(),
                ..Default::default()
            };
            refusal_failure(
                &refused,
                &path,
                Path::new("target"),
                &location,
                Path::new("/wc"),
            )
        };
        let cases = [
            (
                pn::Refusal::REFUSAL_TRACKED,
                "tracked",
                Some("as the folder of a build's output"),
            ),
            (
                pn::Refusal::REFUSAL_UNTRACKED,
                "untracked",
                Some("a redirection would hide it"),
            ),
            (
                pn::Refusal::REFUSAL_OVERLAPS,
                "overlaps",
                Some("redirect the one path only"),
            ),
            (pn::Refusal::REFUSAL_RESERVED, "reserved", None),
            (
                pn::Refusal::REFUSAL_NOT_REDIRECTED,
                "not-redirected",
                Some("lists the redirected"),
            ),
        ];
        for (refusal, reason, hint) in cases {
            let failure = failure(refusal, "target/out");
            let other = (reason == "overlaps").then(|| "target/out".to_owned());
            assert_eq!(
                *failure.details,
                Details::RedirectRefused {
                    path: "target".to_owned(),
                    reason,
                    other,
                },
                "{reason}"
            );
            match hint {
                Some(hint) => assert!(
                    failure
                        .hint
                        .as_deref()
                        .is_some_and(|said| said.contains(hint)),
                    "{reason}: {failure:?}"
                ),
                None => assert_eq!(failure.hint, None, "{reason}"),
            }
        }
    }
}
