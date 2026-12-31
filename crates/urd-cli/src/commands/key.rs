//! `urd key add`, `urd key list` and `urd key remove`: the SSH keys a user signs in with
//! (see [`login`]), on the server of a remote or of a URL.
//!
//! `urd key add REMOTE|URL FILE` adds the public key of `FILE`, a `.pub` or a private key
//! with its `.pub` beside it, to the user of the last sign-in at the server, with the proof
//! that the user holds one of its keys already: a challenge of the server signed by the key
//! of `--key`, or else by the key of the last sign-in. The new key reaches what the key of
//! the proof reaches, with its cap. With `--user NAME`, it adds the key to that user, for a
//! token with the right to manage the user, with no proof. Only Ed25519 and ECDSA P-256 keys
//! are added, and another type is refused before any call.
//!
//! `urd key list REMOTE|URL` lists the keys of the user of the token, or of `--user NAME`
//! for a token with the right to see them.
//!
//! `urd key remove REMOTE|URL FINGERPRINT` removes a key of the user of the last sign-in,
//! a lost one say, with the proof of another of its keys: that of `--key`, or else the key
//! of the last sign-in, never the key removed, and one that reaches at least as far. With
//! `--user NAME`, it removes the key of that user, for a token with the right to manage the
//! user, with no proof.
//!
//! The answers are the documents `urd.key-add.v1`, the key as the server keeps it;
//! `urd.key-list.v1`, the user and its keys: for each, its line of `authorized_keys`, its
//! fingerprint, the repositories a sign-in with it reaches (`*` for every one), the most
//! such a sign-in does (`null` if nothing caps it), who added it and when, in seconds since
//! 1970; and `urd.key-remove.v1`, the user and the fingerprint of the key removed.

use std::io;
use std::path::Path;

use serde::Serialize;
use urd_auth::ssh::KeyLine;
use urd_engine::{Transport, TransportKind};
use urd_env::Env;
use urd_proto::users::v1 as pu;
use urd_rpc::RemoteClient;

use crate::commands::login::{self, Candidate};
use crate::context::Context;
use crate::failure::{Details, Failure};
use crate::logins;
use crate::output::{Answer, Document};
use crate::repo;
use crate::ssh;
use crate::url::RepoUrl;

/// A key of a user, as the server keeps it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct KeyEntry {
    /// Its line of `authorized_keys`: its type, its base64 and its comment.
    pub public_key: String,
    /// Its fingerprint, as `ssh-keygen -l` prints it.
    pub fingerprint: String,
    /// The repositories a sign-in with it reaches, `*` for every one.
    pub scope: Vec<String>,
    /// The most a sign-in with it does, `read`, `write` or `admin`; none if nothing caps
    /// it.
    pub max_op: Option<String>,
    /// Who added it: a user, or `urdd` for the commands of the server's program.
    pub added_by: String,
    /// When, in seconds since 1970, by the server's clock.
    pub added: u64,
}

impl KeyEntry {
    /// The entry of the key `key` of an answer of the server.
    fn of(key: &pu::Key) -> Self {
        Self {
            public_key: key.public_key.clone(),
            fingerprint: key.fingerprint.clone(),
            scope: key.scope.clone(),
            max_op: (!key.max_op.is_empty()).then(|| key.max_op.clone()),
            added_by: key.added_by.clone(),
            added: u64::try_from(key.added / 1000).unwrap_or(0),
        }
    }

    /// Writes it on one line: its fingerprint, its type and its comment, then its scope, its
    /// cap and who added it.
    fn write_line(&self, out: &mut dyn io::Write) -> io::Result<()> {
        let (kind, comment) = match self.public_key.parse::<KeyLine>() {
            Ok(line) => (line.key.key_type().name().to_owned(), line.comment),
            Err(_) => (String::from("?"), String::new()),
        };
        write!(out, "{} {kind}", self.fingerprint)?;
        if !comment.is_empty() {
            write!(out, " {comment}")?;
        }
        let cap = self
            .max_op
            .as_ref()
            .map_or_else(String::new, |cap| format!(", at most {cap}"));
        writeln!(
            out,
            " (reaches {}{cap}, added by {})",
            self.scope.join(", "),
            self.added_by
        )
    }
}

/// The answer of `urd key add`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Added {
    /// The server's origin.
    pub origin: String,
    /// The user the key was added to; empty for the user of the token.
    pub user: String,
    /// The key.
    pub key: KeyEntry,
}

impl Document for Added {
    const SCHEMA: &'static str = "urd.key-add.v1";
}

impl Answer for Added {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        write!(out, "added to {}: ", self.origin)?;
        self.key.write_line(out)
    }
}

/// The answer of `urd key list`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Listed {
    /// The server's origin.
    pub origin: String,
    /// The user.
    pub user: String,
    /// Its keys, in the order they were added: those the token may see.
    pub keys: Vec<KeyEntry>,
}

impl Document for Listed {
    const SCHEMA: &'static str = "urd.key-list.v1";
}

impl Answer for Listed {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        if self.keys.is_empty() {
            return writeln!(out, "{} has no key on {}", self.user, self.origin);
        }
        for key in &self.keys {
            key.write_line(out)?;
        }
        Ok(())
    }
}

/// The answer of `urd key remove`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Removed {
    /// The server's origin.
    pub origin: String,
    /// The user the key was removed from.
    pub user: String,
    /// The fingerprint of the key removed.
    pub fingerprint: String,
}

impl Document for Removed {
    const SCHEMA: &'static str = "urd.key-remove.v1";
}

impl Answer for Removed {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        writeln!(out, "removed {} from {}", self.fingerprint, self.origin)
    }
}

/// The failure of a call of the service of users.
fn call_failure(error: &urd_engine::Error) -> Failure {
    if let urd_engine::Error::Transport(Transport {
        kind: TransportKind::NoRepository,
        detail,
    }) = error
    {
        return Failure::new(
            format!("the server has no such user, or no such key of it: {detail}"),
            Some("list the keys with `urd key list REMOTE`".to_owned()),
            Details::ServerFailed {
                kind: "rejected",
                detail: detail.clone(),
            },
        );
    }
    login::call_failure(error)
}

/// The user of the last sign-in at `url`, `last`, if the key commands work on that user's
/// own keys, with a proof: when no user is named, or the user named is that one. `None`
/// when another user is named, for a token that manages it.
///
/// # Errors
///
/// `usage` if no user signed in at the server and none is named.
fn own_user(
    server: &str,
    url: &RepoUrl,
    user: Option<&str>,
    last: Option<&logins::Login>,
) -> Result<Option<String>, Failure> {
    match (user, last) {
        (None, Some(last)) => Ok(Some(last.user.clone())),
        (Some(user), Some(last)) if last.user == user => Ok(Some(last.user.clone())),
        (Some(_), _) => Ok(None),
        (None, None) => Err(Failure::new(
            format!("no user signed in to {}", url.origin()),
            Some(format!(
                "sign in first with `urd login {server} --user NAME`, or name the user with \
                 --user"
            )),
            Details::Usage {
                problem: "missing-argument",
                argument: Some("--user".to_owned()),
                value: None,
                suggestions: Vec::new(),
            },
        )),
    }
}

/// The key that proves: that of the file `proving`, or else the key of the last sign-in
/// `last`.
///
/// # Errors
///
/// `cannot-sign` if neither is there, or the file holds no key that signs in.
async fn proving_key<E: Env>(
    context: &Context<E>,
    proving: Option<&Path>,
    last: Option<&logins::Login>,
) -> Result<Candidate, Failure> {
    if let Some(file) = proving {
        return login::given_key(context.env(), &context.cwd().join(file)).await;
    }
    let last =
        last.ok_or_else(|| ssh::cannot_sign("no key to prove with".to_owned(), None, "no-key"))?;
    Ok(Candidate {
        line: last.key.clone(),
        private: last.file.clone(),
    })
}

/// Runs `urd key add`.
///
/// # Errors
///
/// The errors of [`login::url_of`]; `cannot-sign` if the file holds no key that signs in,
/// or the proof can't be signed; `usage` if no user signed in at the server and none is
/// named; the failures of the calls.
pub async fn add<E: Env>(
    server: &str,
    file: &Path,
    user: Option<&str>,
    proving: Option<&Path>,
    context: &mut Context<E>,
) -> Result<Added, Failure> {
    let url = login::url_of(server, context).await?;
    let env = context.env().clone();
    let new = login::given_key(&env, &context.cwd().join(file)).await?;
    let (client, _) = repo::with_token(context, &url).await?;
    let tokens = login::tokens_file(context)?;
    let last = logins::read(&env, &logins::file_beside(&tokens))
        .await?
        .remove(&url.origin());
    let own = own_user(server, &url, user, last.as_ref())?;
    let proof = match &own {
        Some(own) => {
            let key = proving_key(context, proving, last.as_ref()).await?;
            Some(prove(context, &client, &url, own, &key, &tokens).await?)
        }
        None => None,
    };
    let request = pu::AddKeyRequest {
        name: if own.is_some() {
            String::new()
        } else {
            user.unwrap_or_default().to_owned()
        },
        public_key: new.line.to_string(),
        proof: proof.into(),
        ..Default::default()
    };
    let answer = client
        .call_server_with(|connection, config, options| async move {
            pu::UsersClient::new(connection, config)
                .add_key_with_options(request, options)
                .await
                .map(connectrpc::client::UnaryResponse::into_owned)
        })
        .await
        .map_err(|error| call_failure(&error))?;
    let key = answer.key.as_option().map(KeyEntry::of).ok_or_else(|| {
        Failure::new(
            "the server's answer holds no key".to_owned(),
            None,
            Details::ServerFailed {
                kind: "rejected",
                detail: "no key".to_owned(),
            },
        )
    })?;
    Ok(Added {
        origin: url.origin(),
        user: own
            .or_else(|| user.map(ToOwned::to_owned))
            .unwrap_or_default(),
        key,
    })
}

/// The proof that `user` holds `key`: a challenge of the server of `client` signed by it.
async fn prove<E: Env>(
    context: &Context<E>,
    client: &RemoteClient,
    url: &RepoUrl,
    user: &str,
    key: &Candidate,
    tokens: &Path,
) -> Result<pu::Proof, Failure> {
    let env = context.env().clone();
    let work = login::scratch(&env, tokens).await?;
    let signed =
        login::sign_challenge(context, client, url, user, key, &work, ssh::ASKING_LIMIT).await;
    login::remove_scratch(&env, &work).await;
    let (challenge, signature) = signed?;
    Ok(pu::Proof {
        challenge,
        signature,
        ..Default::default()
    })
}

/// Runs `urd key list`.
///
/// # Errors
///
/// The errors of [`login::url_of`]; the failures of the call.
pub async fn list<E: Env>(
    server: &str,
    user: Option<&str>,
    context: &mut Context<E>,
) -> Result<Listed, Failure> {
    let url = login::url_of(server, context).await?;
    let (client, _) = repo::with_token(context, &url).await?;
    let request = pu::ShowRequest {
        name: user.unwrap_or_default().to_owned(),
        ..Default::default()
    };
    let answer = client
        .call_server_with(|connection, config, options| async move {
            pu::UsersClient::new(connection, config)
                .show_with_options(request, options)
                .await
                .map(connectrpc::client::UnaryResponse::into_owned)
        })
        .await
        .map_err(|error| call_failure(&error))?;
    let shown = answer.user.as_option().cloned().unwrap_or_default();
    Ok(Listed {
        origin: url.origin(),
        user: shown.name,
        keys: shown.keys.iter().map(KeyEntry::of).collect(),
    })
}

/// Runs `urd key remove`.
///
/// # Errors
///
/// The errors of [`login::url_of`]; `usage` if no user signed in at the server and none is
/// named, or if the key that would prove is the key removed; `cannot-sign` if the proof
/// can't be signed; the failures of the calls.
pub async fn remove<E: Env>(
    server: &str,
    fingerprint: &str,
    user: Option<&str>,
    proving: Option<&Path>,
    context: &mut Context<E>,
) -> Result<Removed, Failure> {
    let url = login::url_of(server, context).await?;
    let env = context.env().clone();
    let tokens = login::tokens_file(context)?;
    let last = logins::read(&env, &logins::file_beside(&tokens))
        .await?
        .remove(&url.origin());
    let own = own_user(server, &url, user, last.as_ref())?;
    let key = match &own {
        Some(_) => Some(proving_key(context, proving, last.as_ref()).await?),
        None => None,
    };
    if let Some(key) = key
        .as_ref()
        .filter(|key| key.line.key.fingerprint() == fingerprint)
    {
        return Err(Failure::new(
            format!(
                "the key that would prove the removal is the key removed, {}",
                key.line.key.fingerprint()
            ),
            Some("prove with another of your keys: give its file with --key FILE".to_owned()),
            Details::Usage {
                problem: "invalid-value",
                argument: Some("--key".to_owned()),
                value: None,
                suggestions: Vec::new(),
            },
        ));
    }
    let (client, _) = repo::with_token(context, &url).await?;
    let proof = match (&own, &key) {
        (Some(own), Some(key)) => Some(prove(context, &client, &url, own, key, &tokens).await?),
        _ => None,
    };
    let request = pu::RemoveKeyRequest {
        name: if own.is_some() {
            String::new()
        } else {
            user.unwrap_or_default().to_owned()
        },
        fingerprint: fingerprint.to_owned(),
        proof: proof.into(),
        ..Default::default()
    };
    client
        .call_server_with(|connection, config, options| async move {
            pu::UsersClient::new(connection, config)
                .remove_key_with_options(request, options)
                .await
                .map(connectrpc::client::UnaryResponse::into_owned)
        })
        .await
        .map_err(|error| call_failure(&error))?;
    Ok(Removed {
        origin: url.origin(),
        user: own
            .or_else(|| user.map(ToOwned::to_owned))
            .unwrap_or_default(),
        fingerprint: fingerprint.to_owned(),
    })
}
