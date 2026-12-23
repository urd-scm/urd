//! `urd clone --materialized URL [DIR]`: a working copy of a repository on a server, in a
//! workspace of the user's own made at the head of `main`, with its files.
//!
//! The workspace is named `<user>-<folder>`, the user the server takes the token for, the
//! folder the last name of the working copy's top; numbered (`-2`, `-3`, …) if a workspace
//! has the name. `--workspace NAME` follows a workspace that is there instead, and
//! `--ref NAME` follows a ref, whose commits move it forward on the server.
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
//! The answer is the document `urd.clone.v1`: the URL, the top of the working copy, the
//! ref or the workspace it follows, the changeset it is at, and the files written.

use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;

use serde::Serialize;
use urd_engine::{Engine, RefName, RepoApi};
use urd_env::{Env, Fs};
use urd_local::Local;

use crate::checkout::{self, Checkout, Follows};
use crate::cli::CloneArgs;
use crate::commands::init::make_dirs;
use crate::commands::remote::write_remotes;
use crate::commands::sync::{self, no_such_workspace};
use crate::commands::ws::personal;
use crate::config::Remotes;
use crate::context::Context;
use crate::failure::{Details, Failure};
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
}

impl Document for Cloned {
    const SCHEMA: &'static str = "urd.clone.v1";
}

impl Answer for Cloned {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        let (url, top) = (&self.url, self.top.display());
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
/// `usage` without `--materialized`, or with a ref's name that is not one; `invalid-url`;
/// `not-empty` if the directory holds anything; the failures of the server and of the
/// disk.
pub async fn run<E: Env>(
    args: &CloneArgs,
    context: &mut Context<E>,
    err: &mut dyn io::Write,
) -> Result<Cloned, Failure> {
    if !args.materialized {
        return Err(usage(
            "a clone writes the files of its head: say so with --materialized, the only kind \
             of clone there is",
            "missing-argument",
            "--materialized",
            None,
        ));
    }
    let url = RepoUrl::parse(&args.url)?;
    let reference = reference_of(args)?;
    let dir = args
        .dir
        .clone()
        .unwrap_or_else(|| PathBuf::from(url.name().rsplit('/').next().unwrap_or(url.name())));
    let top: PathBuf = context.cwd().join(dir).components().collect();
    let location = Location::of_top(top.clone());
    let clients = repo::clients(context, &url).await?;
    let env = context.env().clone();
    let (fs, at) = (env.fs().clone(), top.clone());
    let empty = env
        .blocking(move || match fs.read_dir(&at) {
            Ok(entries) => Ok(entries.is_empty()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
            Err(error) => Err(error),
        })
        .await
        .map_err(|error| Failure::io("can't look at", Some(&top), &error))?;
    if !empty {
        return Err(Failure::new(
            format!("{} holds files already", top.display()),
            Some("clone into a directory that is missing or empty".to_owned()),
            Details::NotEmpty { dir: top },
        ));
    }
    let fallback = context.identity().await.ok().map(|person| person.name);
    let follows = follows(&clients.0, &location, args, reference, fallback).await?;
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
        url.to_string(),
        clients,
        local.clone(),
        Checkout::new(follows.clone()),
    );
    let mut warnings = Vec::new();
    let terminal = context.stderr_is_terminal();
    let mut line = Line::new(err, terminal);
    let synced = sync::sync(&env, &remote, &location, None, &mut line, &mut warnings).await;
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
/// else a workspace of the user's own made at the head of `main`, the user the server takes
/// the token for, or `fallback`.
///
/// # Errors
///
/// `no-such-workspace`; the failures of the server.
async fn follows(
    client: &urd_rpc::RemoteClient,
    location: &Location,
    args: &CloneArgs,
    reference: Option<RefName>,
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
    let base = match RefName::new(MAIN) {
        Ok(main) => client
            .reference(&main)
            .await
            .map_err(|e| failed(&e))?
            .map(|found| found.head),
        Err(_) => None,
    };
    let (name, _) = personal(client, location, fallback, base, false).await?;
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
