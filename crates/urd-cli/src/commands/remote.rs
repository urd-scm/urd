//! `urd remote add|remove|set-url|list`: the remotes of a repository, the repositories on
//! servers it names, each by a name of its own, in its own configuration
//! (`remote.<name>.url`).
//!
//! A remote is only a name until `urd publish` sends the repository to it, or `urd clone`
//! makes a working copy of it: then it is the repository's server (`server.remote`), which
//! every command works through, and it can't be removed. Its URL may change: a server that
//! renamed a repository answers it by the name it had, and says where it moved, until
//! another repository takes that name; `urd remote set-url` follows it.
//!
//! The answers are the documents `urd.remote.v1` (`add`, `remove` and `set-url`: the
//! remote's name and URL) and `urd.remotes.v1` (`list`: each remote, in the order of names,
//! with whether it is the server).

use std::io;

use serde::Serialize;
use urd_env::Env;

use crate::config::{self, Remotes};
use crate::context::Context;
use crate::failure::{Details, Failure};
use crate::output::{Answer, Document};
use crate::repository::Location;
use crate::url::RepoUrl;

/// The answer of `urd remote add`, `urd remote remove` and `urd remote set-url`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RemoteChanged {
    /// What was done: `added`, `removed` or `changed`.
    pub action: &'static str,
    /// The remote's name.
    pub name: String,
    /// Its URL.
    pub url: String,
}

impl Document for RemoteChanged {
    const SCHEMA: &'static str = "urd.remote.v1";
}

impl Answer for RemoteChanged {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        writeln!(out, "{} {} {}", self.action, self.name, self.url)
    }
}

/// A remote in the answer of `urd remote list`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RemoteEntry {
    /// Its name.
    pub name: String,
    /// Its URL.
    pub url: String,
    /// Whether it is the repository's server.
    pub server: bool,
}

/// The answer of `urd remote list`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RemoteList {
    /// The remotes, in the order of names.
    pub remotes: Vec<RemoteEntry>,
}

impl Document for RemoteList {
    const SCHEMA: &'static str = "urd.remotes.v1";
}

impl Answer for RemoteList {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        for remote in &self.remotes {
            if remote.server {
                writeln!(out, "{} {} (server)", remote.name, remote.url)?;
            } else {
                writeln!(out, "{} {}", remote.name, remote.url)?;
            }
        }
        Ok(())
    }
}

/// The remotes of the repository at `location`.
///
/// # Errors
///
/// `invalid-config` if its configuration is not valid; `io` if it can't be read.
pub async fn remotes_of<E: Env>(env: &E, location: &Location) -> Result<Remotes, Failure> {
    config::remotes(env, &location.dir.join(config::FILE_NAME)).await
}

/// Writes `remotes` as the remotes of the repository at `location`.
///
/// # Errors
///
/// `invalid-config` if its configuration can't be rewritten; `io` if the disk fails.
pub async fn write_remotes<E: Env>(
    env: &E,
    location: &Location,
    remotes: Remotes,
) -> Result<(), Failure> {
    let (fs, dir) = (env.fs().clone(), location.dir.clone());
    let file = dir.join(config::FILE_NAME);
    env.blocking(move || config::write_remotes(&fs, &dir, &file, &remotes))
        .await
}

/// Runs `urd remote add`: names the repository at `url` `name`.
///
/// # Errors
///
/// `invalid-url` if `url` can't name a repository, or `name` a remote; `remote-exists` if
/// a remote has that name; the failures of reading and writing the configuration.
pub async fn add<E: Env>(
    name: &str,
    url: &str,
    context: &mut Context<E>,
) -> Result<RemoteChanged, Failure> {
    check_name(name)?;
    let url = RepoUrl::parse(url)?;
    let location = context.repository().await?;
    let env = context.env().clone();
    let mut remotes = remotes_of(&env, &location).await?;
    if let Some(url) = remotes.remotes.get(name) {
        return Err(Failure::new(
            format!("the repository has a remote named {name} already: {url}"),
            Some(format!(
                "`urd remote remove {name}` forgets it, or give the new one another name"
            )),
            Details::RemoteExists {
                name: name.to_owned(),
                url: url.clone(),
            },
        ));
    }
    remotes.remotes.insert(name.to_owned(), url.to_string());
    write_remotes(&env, &location, remotes).await?;
    Ok(RemoteChanged {
        action: "added",
        name: name.to_owned(),
        url: url.to_string(),
    })
}

/// Runs `urd remote remove`: forgets the remote `name`.
///
/// # Errors
///
/// `unknown-remote` if there is none of that name; `already-remote` if it is the
/// repository's server; the failures of reading and writing the configuration.
pub async fn remove<E: Env>(
    name: &str,
    context: &mut Context<E>,
) -> Result<RemoteChanged, Failure> {
    let location = context.repository().await?;
    let env = context.env().clone();
    let mut remotes = remotes_of(&env, &location).await?;
    let Some(url) = remotes.remotes.get(name).cloned() else {
        return Err(unknown_remote(Some(name), &remotes));
    };
    if remotes.server.as_deref() == Some(name) {
        return Err(Failure::new(
            format!("{name} is the repository's server: every command works through it"),
            Some("a remote that is the server stays".to_owned()),
            Details::AlreadyRemote {
                remote: name.to_owned(),
                url,
            },
        ));
    }
    remotes.remotes.remove(name);
    write_remotes(&env, &location, remotes).await?;
    Ok(RemoteChanged {
        action: "removed",
        name: name.to_owned(),
        url,
    })
}

/// Runs `urd remote set-url`: gives the remote `name` the URL `url`.
///
/// # Errors
///
/// `invalid-url` if `url` can't name a repository; `unknown-remote` if there is no remote
/// of that name; the failures of reading and writing the configuration.
pub async fn set_url<E: Env>(
    name: &str,
    url: &str,
    context: &mut Context<E>,
) -> Result<RemoteChanged, Failure> {
    let url = RepoUrl::parse(url)?;
    let location = context.repository().await?;
    let env = context.env().clone();
    let mut remotes = remotes_of(&env, &location).await?;
    if !remotes.remotes.contains_key(name) {
        return Err(unknown_remote(Some(name), &remotes));
    }
    remotes.remotes.insert(name.to_owned(), url.to_string());
    write_remotes(&env, &location, remotes).await?;
    Ok(RemoteChanged {
        action: "changed",
        name: name.to_owned(),
        url: url.to_string(),
    })
}

/// Runs `urd remote list`.
///
/// # Errors
///
/// The failures of reading the configuration.
pub async fn list<E: Env>(context: &mut Context<E>) -> Result<RemoteList, Failure> {
    let location = context.repository().await?;
    let remotes = remotes_of(context.env(), &location).await?;
    Ok(RemoteList {
        remotes: remotes
            .remotes
            .iter()
            .map(|(name, url)| RemoteEntry {
                name: name.clone(),
                url: url.clone(),
                server: remotes.server.as_deref() == Some(name),
            })
            .collect(),
    })
}

/// Checks that `name` can be a remote's.
///
/// # Errors
///
/// `invalid-url` if it can't.
fn check_name(name: &str) -> Result<(), Failure> {
    if config::is_remote_name(name) {
        return Ok(());
    }
    Err(Failure::new(
        format!("{name:?} can't name a remote"),
        Some(format!(
            "a remote's name is 1 to {} letters, digits, `-` and `_`",
            config::MAX_REMOTE_NAME
        )),
        Details::InvalidUrl {
            url: name.to_owned(),
            why: "not a remote's name".to_owned(),
        },
    ))
}

/// The failure of a remote, `name` (or none named), that the configuration, which gives
/// `remotes`, does not give.
pub fn unknown_remote(name: Option<&str>, remotes: &Remotes) -> Failure {
    let known: Vec<String> = remotes.remotes.keys().cloned().collect();
    let message = match name {
        Some(name) => format!("the repository has no remote named {name}"),
        None if known.is_empty() => "the repository has no remote".to_owned(),
        None => format!(
            "the repository has {} remotes: name the one to use",
            known.len()
        ),
    };
    let hint = if known.is_empty() {
        "`urd remote add NAME URL` names one".to_owned()
    } else {
        format!("its remotes: {}", known.join(", "))
    };
    Failure::new(
        message,
        Some(hint),
        Details::UnknownRemote {
            name: name.map(str::to_owned),
            known,
        },
    )
}
