//! `urd clone [--materialized] URL [DIR]`: a working copy of a repository on a server, in a
//! workspace of the user's own made at the head of `main`, its work going onto `main` (see
//! [`ws`](crate::commands::ws)): a virtual one that the machine's daemon mounts, or with
//! `--materialized`, one with its files.
//!
//! The workspace is named `<user>-<folder>`, the user the server takes the token for, the
//! folder the last name of the working copy's top; numbered (`-2`, `-3`, …) if a workspace
//! has the name. `--workspace NAME` follows a workspace that is there instead, and
//! `--ref NAME` follows a ref, whose commits move it forward on the server. With no token
//! for the server, as for a public repository that anyone reads, it follows `main`: a
//! workspace is a write, which a call with no token never makes. It reads as any clone,
//! and `urd sync` brings what lands; a commit asks for a token.
//!
//! It makes the directory, which must be missing or empty (`not-empty` otherwise), then
//! `.urd` in it: the store, as the cache of what is read from the server; the
//! configuration, which names the URL as the remote `origin` and makes it the repository's
//! server; and the checkout, which follows the workspace or the ref. Then it does what
//! `urd sync` does: the tree of the head fetched into the cache, every file written. Every
//! command in the working copy then works through the server.
//!
//! A clone that stopped once `.urd` was made is finished by `urd sync` in the working copy.
//! A clone of a repository with no such ref is a working copy with no file, at no
//! changeset; its first commit makes the ref.
//!
//! **Virtual**: without `--materialized`, on Linux, the daemon of the machine (`urd node`)
//! mounts the working copy at the directory, at the head of what it follows (see
//! [`mounted`]): it fetches nothing but the top of the head's tree, the rest
//! as it is read, into its one cache; the folders of the regions the user doesn't read are
//! left out. It fetches with its user's own token for the server, as `urd login` keeps it
//! (or the `URD_TOKEN` it was started with), keeps the changes in its folder, and mounts
//! the working copy again when it starts. Without a daemon it is `no-daemon`; elsewhere than
//! Linux, a clone without `--materialized` is refused. A repository with no changeset yet
//! is refused too (`virtual-working-copy`): nothing would be in it, and a commit can't be
//! made in one yet. `--backend nfs` has the daemon serve it over NFS version 3 on the
//! loopback rather than FUSE, which mounting takes root for.
//!
//! The answer is the document `urd.clone.v1`: the URL, the top of the working copy, the
//! ref or the workspace it follows, the changeset it is at, the files written, and
//! `mounted`, true for a virtual working copy, which writes none.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use serde::Serialize;
use urd_engine::{Engine, RefName, RepoApi};
use urd_env::{Env, Fs};
use urd_local::Local;
use urd_proto::node::v1 as pn;

use crate::checkout::{self, Checkout, Follows};
use crate::cli::CloneArgs;
use crate::commands::init::make_dirs;
use crate::commands::remote::write_remotes;
use crate::commands::sync::{self, no_such_workspace};
use crate::commands::ws::personal;
use crate::config::Remotes;
use crate::context::Context;
use crate::failure::{Details, Failure};
use crate::mounted;
use crate::output::{Answer, Document};
use crate::progress::Line;
use crate::remote::Remote;
use crate::repo::{self, engine_open_failure, open_failure, store_dir, store_options};
use crate::repository::Location;
use crate::url::RepoUrl;

/// The name of the remote a clone makes its server.
pub const ORIGIN: &str = "origin";

/// The answer of `urd clone`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Cloned {
    /// The repository's URL.
    pub url: String,
    /// The top of the working copy: an absolute path.
    #[serde(serialize_with = "crate::failure::path_text")]
    pub top: PathBuf,
    /// The ref it follows, if it follows one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    /// The workspace it follows, if it follows one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// The changeset it is at, if any.
    pub at: Option<String>,
    /// The files written.
    pub written: u64,
    /// Whether the working copy is virtual: the machine's daemon mounts it.
    pub mounted: bool,
}

impl Document for Cloned {
    const SCHEMA: &'static str = "urd.clone.v1";
}

impl Answer for Cloned {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        let (url, top) = (&self.url, self.top.display());
        if self.mounted {
            let follows = match (&self.reference, &self.workspace) {
                (Some(reference), _) => reference.clone(),
                (None, workspace) => {
                    format!("workspace {}", workspace.as_deref().unwrap_or_default())
                }
            };
            return writeln!(
                out,
                "cloned {url} into {top}: {follows} at {}, mounted by the daemon",
                self.at.as_deref().unwrap_or_default()
            );
        }
        match (&self.reference, &self.workspace, &self.at) {
            (Some(reference), _, Some(at)) => writeln!(
                out,
                "cloned {url} into {top}: {reference} at {at}, {} files",
                self.written
            ),
            (Some(reference), _, None) => {
                writeln!(out, "cloned {url} into {top}: it has no {reference} yet")
            }
            (None, workspace, Some(at)) => writeln!(
                out,
                "cloned {url} into {top}: workspace {} at {at}, {} files",
                workspace.as_deref().unwrap_or_default(),
                self.written
            ),
            (None, workspace, None) => writeln!(
                out,
                "cloned {url} into {top}: workspace {}, with no changeset yet",
                workspace.as_deref().unwrap_or_default()
            ),
        }
    }
}

/// The ref whose head a workspace of the user's own starts at.
const MAIN: &str = "main";

/// Runs `urd clone`, a line of progress on `err` at a terminal.
///
/// # Errors
///
/// `usage` with a ref's name that is not one, or without `--materialized` elsewhere than
/// Linux; `invalid-url`; `not-empty` if the directory holds anything; `no-daemon` for a
/// virtual working copy without a daemon; the failures of the server, of the daemon and of
/// the disk.
pub async fn run<E: Env>(
    args: &CloneArgs,
    context: &mut Context<E>,
    err: &mut dyn io::Write,
) -> Result<Cloned, Failure> {
    if !args.materialized {
        return Box::pin(mount(args, context)).await;
    }
    let url = RepoUrl::parse(&args.url)?;
    let reference = reference_of(args)?;
    let top = top_of(args, &url, context.cwd());
    let location = Location::of_top(top.clone());
    let (client, token) = repo::with_token(context, &url).await?;
    let route = crate::node::route(context, &url, token.as_ref()).await;
    let clients = (client, route);
    let env = context.env().clone();
    check_empty(&env, &top).await?;
    let fallback = context.identity().await.ok().map(|person| person.name);
    let signed = token.is_some();
    let follows = follows(&clients.0, &location, args, (reference, signed), fallback).await?;
    let clients = repo::in_followed(clients, &follows);
    let (fs, made) = (env.fs().clone(), location.clone());
    env.blocking(move || make_dirs(&fs, &made)).await?;
    let local = make_store(&env, &location).await?;
    let made = prepare(&env, &location, &url, &follows).await;
    if let Err(failure) = made {
        repo::close_local(&local, &location, context).await;
        return Err(failure);
    }
    let remote = Remote::new(
        env.clone(),
        location.clone(),
        (ORIGIN, url.to_string()),
        clients,
        local.clone(),
        Checkout::new(follows.clone()),
    );
    let mut warnings = Vec::new();
    let terminal = context.stderr_is_terminal();
    let mut line = Line::new(err, terminal);
    let at = (&location, None);
    let synced = sync::sync(&env, &remote, at, None, &mut line, &mut warnings).await;
    line.end();
    if let Err(error) = remote.take_fetched().write(&local).await {
        warnings.push(format!(
            "can't keep what was fetched in the cache {}: {error}",
            store_dir(&location).display()
        ));
    }
    warnings.extend(remote.take_notes());
    repo::close_local(&local, &location, context).await;
    for warning in warnings {
        context.warn(warning);
    }
    let synced = synced.map_err(|mut failure| {
        failure.hint = Some(
            format!(
                "{}; the working copy is made: `urd sync` in {} finishes the clone",
                failure.hint.take().unwrap_or_default(),
                top.display()
            )
            .trim_start_matches("; ")
            .to_owned(),
        );
        failure
    })?;
    Ok(Cloned {
        url: url.to_string(),
        top,
        reference: follows.reference().map(ToString::to_string),
        workspace: follows.workspace().map(ToString::to_string),
        at: synced.to,
        written: synced.written,
        mounted: false,
    })
}

/// The top of the working copy `args` names, from `cwd`: its directory, else the last name
/// of `url`.
fn top_of(args: &CloneArgs, url: &RepoUrl, cwd: &Path) -> PathBuf {
    let dir = args
        .dir
        .clone()
        .unwrap_or_else(|| PathBuf::from(url.name().rsplit('/').next().unwrap_or(url.name())));
    cwd.join(dir).components().collect()
}

/// Checks that `top` is missing or empty.
///
/// # Errors
///
/// `not-empty` if it holds anything; `io` if it can't be read.
async fn check_empty<E: Env>(env: &E, top: &Path) -> Result<(), Failure> {
    let (fs, at) = (env.fs().clone(), top.to_path_buf());
    let empty = env
        .blocking(move || match fs.read_dir(&at) {
            Ok(entries) => Ok(entries.is_empty()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
            Err(error) => Err(error),
        })
        .await
        .map_err(|error| Failure::io("can't look at", Some(top), &error))?;
    if empty {
        Ok(())
    } else {
        Err(Failure::new(
            format!("{} holds files already", top.display()),
            Some("clone into a directory that is missing or empty".to_owned()),
            Details::NotEmpty {
                dir: top.to_path_buf(),
            },
        ))
    }
}

/// Makes the virtual working copy `args` names: the machine's daemon mounts it.
///
/// # Errors
///
/// `usage` elsewhere than Linux, or with a ref's name that is not one, or a directory whose
/// name is not UTF-8; `invalid-url`; `no-daemon` without a daemon; `not-empty`;
/// `virtual-working-copy` for a repository with no changeset yet; the failures of the server
/// and of the daemon.
async fn mount<E: Env>(args: &CloneArgs, context: &mut Context<E>) -> Result<Cloned, Failure> {
    if !cfg!(target_os = "linux") {
        return Err(usage(
            "a virtual working copy needs Linux, where the daemon mounts it: here a clone \
             writes its files, with --materialized",
            "missing-argument",
            "--materialized",
            None,
        ));
    }
    let url = RepoUrl::parse(&args.url)?;
    let reference = reference_of(args)?;
    let top = top_of(args, &url, context.cwd());
    let Some(top_text) = top.to_str().map(ToOwned::to_owned) else {
        return Err(usage(
            "the folder of a virtual working copy has a name of UTF-8",
            "invalid-value",
            "DIR",
            Some(top.to_string_lossy().into_owned()),
        ));
    };
    let location = Location::of_top(top.clone());
    let env = context.env().clone();
    let node = crate::node::folder(context.vars())
        .ok_or_else(|| mounted::no_daemon(None, "a virtual working copy"))?;
    let control = mounted::control(&env, &node).await?;
    check_empty(&env, &top).await?;
    let (client, token) = repo::with_token(context, &url).await?;
    let fallback = context.identity().await.ok().map(|person| person.name);
    let signed = token.is_some();
    let follows = follows(&client, &location, args, (reference, signed), fallback).await?;
    let (client, _) = repo::in_followed((client, None), &follows);
    let failed = |error: &urd_engine::Error| repo::engine_failure(error, &location);
    // A ref's version counts the moves of the working copy, from none.
    let (head, version) = match &follows {
        Follows::Ref(name) => (
            client
                .reference(name)
                .await
                .map_err(|e| failed(&e))?
                .map(|found| found.head),
            0,
        ),
        Follows::Workspace(name) => {
            let now = client
                .workspace(name)
                .await
                .map_err(|e| failed(&e))?
                .ok_or_else(|| no_such_workspace(name))?;
            (now.head, now.version)
        }
    };
    let Some(head) = head else {
        return Err(Failure::new(
            format!(
                "{url} has no changeset on {follows} yet: a virtual working copy of it would \
                 hold nothing, and can't be committed in yet"
            ),
            Some("clone it with --materialized".to_owned()),
            Details::VirtualWorkingCopy { top },
        ));
    };
    let root = client.root_tree(head).await.map_err(|e| failed(&e))?;
    let access = client.region_access().await.map_err(|e| failed(&e))?;
    // No token: the daemon fetches with its user's own.
    let request = pn::MountRequest {
        url: url.to_string(),
        top: top_text,
        changeset: head.hash().as_bytes().to_vec(),
        root_tree: root.hash().as_bytes().to_vec(),
        follows: follows.to_string(),
        hidden: access
            .hidden()
            .iter()
            .map(|region| region.folder.as_str().to_owned())
            .collect(),
        regions: access.reads.iter().map(ToString::to_string).collect(),
        version,
        backend: args.backend.clone().unwrap_or_default(),
        allow_root: args.allow_root,
        ..Default::default()
    };
    control.mount(request).await.map_err(|e| failed(&e))?;
    Ok(Cloned {
        url: url.to_string(),
        top,
        reference: follows.reference().map(ToString::to_string),
        workspace: follows.workspace().map(ToString::to_string),
        at: Some(head.to_string()),
        written: 0,
        mounted: true,
    })
}

/// The ref `--ref` names, if it names one.
///
/// # Errors
///
/// `usage` for a name that is not a ref's.
fn reference_of(args: &CloneArgs) -> Result<Option<RefName>, Failure> {
    let Some(text) = args.reference.as_deref() else {
        return Ok(None);
    };
    RefName::new(text).map(Some).map_err(|error| {
        usage(
            &format!("{text:?} is not a ref's name: {error}"),
            "invalid-value",
            "--ref",
            Some(text.to_owned()),
        )
    })
}

/// What the working copy at `location`, cloned as `args` says through `client`, follows:
/// the ref `reference` if given; the workspace `--workspace` names, which must be there;
/// `main` with no token (`signed` false), since a workspace is a write; else a workspace
/// of the user's own made at the head of `main`, its work going onto `main` (which a
/// repository with no history has not yet), the user the server takes the token for, or
/// `fallback`.
///
/// # Errors
///
/// `no-such-workspace`; the failures of the server.
async fn follows(
    client: &urd_rpc::RemoteClient,
    location: &Location,
    args: &CloneArgs,
    (reference, signed): (Option<RefName>, bool),
    fallback: Option<String>,
) -> Result<Follows, Failure> {
    let failed = |error: &urd_engine::Error| repo::engine_failure(error, location);
    if let Some(reference) = reference {
        return Ok(Follows::Ref(reference));
    }
    if let Some(name) = &args.workspace {
        client
            .workspace(name)
            .await
            .map_err(|e| failed(&e))?
            .ok_or_else(|| no_such_workspace(name))?;
        return Ok(Follows::Workspace(name.clone()));
    }
    let main = RefName::new(MAIN).ok();
    if !signed && let Some(main) = main {
        // Read first, so that a repository that is not public is refused before anything
        // is made.
        client.reference(&main).await.map_err(|e| failed(&e))?;
        return Ok(Follows::Ref(main));
    }
    let base = match &main {
        Some(main) => client
            .reference(main)
            .await
            .map_err(|e| failed(&e))?
            .map(|found| found.head),
        None => None,
    };
    let (name, _) = personal(client, location, fallback, (base, main.as_ref()), false).await?;
    Ok(Follows::Workspace(name))
}

/// Makes the store of the working copy at `location`, with the engine's state in it, so
/// that the directory is a repository for every command.
async fn make_store<E: Env>(env: &E, location: &Location) -> Result<Local<E>, Failure> {
    let store = store_dir(location);
    let local = match Local::init(env.clone(), &store, store_options()).await {
        Ok(local) => local,
        Err(error) => return Err(open_failure(env, &error, location).await),
    };
    let meta = local.meta().clone();
    if let Err(error) = Engine::init(env.clone(), local.clone(), meta).await {
        let _ = local.close().await;
        return Err(engine_open_failure(&error, location));
    }
    Ok(local)
}

/// Writes the configuration of the working copy at `location`, whose server is `url`, and
/// its checkout, which follows `follows`.
async fn prepare<E: Env>(
    env: &E,
    location: &Location,
    url: &RepoUrl,
    follows: &Follows,
) -> Result<(), Failure> {
    checkout::write(env, location, &Checkout::new(follows.clone())).await?;
    let remotes = Remotes {
        remotes: BTreeMap::from([(ORIGIN.to_owned(), url.to_string())]),
        server: Some(ORIGIN.to_owned()),
    };
    write_remotes(env, location, remotes).await
}

/// A failure of the command line: `problem` with `argument`, said by `message`.
fn usage(message: &str, problem: &'static str, argument: &str, value: Option<String>) -> Failure {
    Failure::new(
        message,
        Some("`urd help clone` tells what it accepts".to_owned()),
        Details::Usage {
            problem,
            argument: Some(argument.to_owned()),
            value,
            suggestions: Vec::new(),
        },
    )
}
