//! `urd login` and `urd logout`: the token a user keeps for a server (see
//! [`tokens`]).
//!
//! `urd login REMOTE|URL` reads the token on standard input, never on the command line, and
//! keeps it for the server's origin in the user's file of tokens, which only its owner can
//! read. `urd logout REMOTE|URL` forgets it. A remote's name is looked up in the
//! repository's configuration; anything with `://` in it is a URL.
//!
//! The answers are the documents `urd.login.v1` and `urd.logout.v1`: the server's origin,
//! the file, and for a logout whether a token was there to forget. Neither holds the token.

use std::io::{self, Read as _};
use std::path::PathBuf;

use serde::Serialize;
use urd_auth::Token;
use urd_env::Env;

use crate::commands::remote::{remotes_of, unknown_remote};
use crate::context::Context;
use crate::failure::{Details, Failure};
use crate::output::{Answer, Document};
use crate::tokens;
use crate::url::RepoUrl;

/// The most bytes of standard input a login reads.
const MAX_INPUT: u64 = 64 << 10;

/// The answer of `urd login`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Login {
    /// The server's origin.
    pub origin: String,
    /// The file the token is kept in.
    #[serde(serialize_with = "crate::failure::path_text")]
    pub file: PathBuf,
}

impl Document for Login {
    const SCHEMA: &'static str = "urd.login.v1";
}

impl Answer for Login {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        writeln!(
            out,
            "kept the token of {} in {}",
            self.origin,
            self.file.display()
        )
    }
}

/// The answer of `urd logout`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Logout {
    /// The server's origin.
    pub origin: String,
    /// The file of tokens.
    #[serde(serialize_with = "crate::failure::path_text")]
    pub file: PathBuf,
    /// Whether a token was kept for it.
    pub forgotten: bool,
}

impl Document for Logout {
    const SCHEMA: &'static str = "urd.logout.v1";
}

impl Answer for Logout {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        if self.forgotten {
            writeln!(out, "forgot the token of {}", self.origin)
        } else {
            writeln!(out, "no token was kept for {}", self.origin)
        }
    }
}

/// The URL `server` names: a URL, or the URL of a remote of the repository of the call.
///
/// # Errors
///
/// `invalid-url` if it is not a URL of a repository; `unknown-remote` if it names no
/// remote; `not-a-repository` for a remote's name outside a repository.
pub async fn url_of<E: Env>(server: &str, context: &mut Context<E>) -> Result<RepoUrl, Failure> {
    if server.contains("://") {
        return RepoUrl::parse(server);
    }
    let location = context.repository().await?;
    let remotes = remotes_of(context.env(), &location).await?;
    match remotes.remotes.get(server) {
        Some(url) => RepoUrl::parse(url),
        None => Err(unknown_remote(Some(server), &remotes)),
    }
}

/// The file of tokens of the call.
///
/// # Errors
///
/// `io` if the variables name no user's directory.
fn tokens_file<E: Env>(context: &Context<E>) -> Result<PathBuf, Failure> {
    tokens::file(context.vars(), context.cwd()).ok_or_else(|| {
        Failure::new(
            "there is no user's directory to keep a token in: no HOME, nor URD_CONFIG",
            Some(format!(
                "set URD_CONFIG to a file of configuration, or give the token in {}",
                tokens::TOKEN_VAR
            )),
            Details::Io {
                path: None,
                kind: "not-found".to_owned(),
            },
        )
    })
}

/// Runs `urd login`.
///
/// # Errors
///
/// The errors of [`url_of`]; `invalid-token` if standard input holds no token; the errors
/// of reading and writing the file of tokens.
pub async fn login<E: Env>(server: &str, context: &mut Context<E>) -> Result<Login, Failure> {
    let url = url_of(server, context).await?;
    let file = tokens_file(context)?;
    let input = context.input();
    let env = context.env().clone();
    let read = env
        .blocking(move || {
            let mut text = String::new();
            input
                .take(MAX_INPUT)
                .read_to_string(&mut text)
                .map(|_| text)
        })
        .await
        .map_err(|error| Failure::io("can't read the token on standard input", None, &error))?;
    let text = read.trim();
    if text.is_empty() {
        return Err(Failure::new(
            "standard input holds no token",
            Some(format!(
                "give it on standard input, as in `urd login {server} < file`"
            )),
            Details::InvalidToken { problem: "empty" },
        ));
    }
    // The token itself is never shown, nor what is wrong with it.
    let token: Token = text.parse().map_err(|_| {
        Failure::new(
            "standard input does not hold a token",
            Some(
                "a token is one line of URL-safe base64, as the server's admin minted it"
                    .to_owned(),
            ),
            Details::InvalidToken {
                problem: "not-a-token",
            },
        )
    })?;
    let mut kept = tokens::read(&env, &file).await?;
    kept.insert(url.origin(), token.as_str().to_owned());
    tokens::write(&env, &file, &kept).await?;
    Ok(Login {
        origin: url.origin(),
        file,
    })
}

/// Runs `urd logout`.
///
/// # Errors
///
/// The errors of [`url_of`]; the errors of reading and writing the file of tokens.
pub async fn logout<E: Env>(server: &str, context: &mut Context<E>) -> Result<Logout, Failure> {
    let url = url_of(server, context).await?;
    let file = tokens_file(context)?;
    let env = context.env().clone();
    let mut kept = tokens::read(&env, &file).await?;
    let forgotten = kept.remove(&url.origin()).is_some();
    if forgotten {
        tokens::write(&env, &file, &kept).await?;
    }
    Ok(Logout {
        origin: url.origin(),
        file,
        forgotten,
    })
}
