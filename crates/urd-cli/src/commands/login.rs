//! `urd login` and `urd logout`: the token a user keeps for a server (see
//! [`tokens`]).
//!
//! `urd login REMOTE|URL --user NAME` signs in with an SSH key: it asks the server for a
//! challenge, signs it with `ssh-keygen -Y sign -n urd-login`, and keeps the token the
//! server gives for the server's origin in the user's file of tokens, which only its owner
//! can read, and the sign-in beside it (see [`logins`]). The key is `--key FILE`, a private
//! key or a public key whose private half the agent holds; or else the first that signs in
//! of the key of the last sign-in, the keys of the agent (`ssh-add -L`), and the keys of
//! `~/.ssh` (`id_ed25519`, `id_ecdsa`, and their hardware kinds). Only Ed25519 and ECDSA
//! P-256 keys sign in: the others are passed over, with a warning. The user is `--user`, or
//! the one of the last sign-in at the server: never guessed.
//!
//! A command whose token expires within a minute signs in again by itself, with the key of
//! the last sign-in, when that asks nothing of anyone: a key the agent holds, or a key file
//! with no passphrase; otherwise the server refuses the expired token, and the hint says to
//! run `urd login` again.
//!
//! `urd login REMOTE|URL --token` reads a token on standard input instead, never on the
//! command line, and forgets the last sign-in, so that nothing replaces that token.
//! `urd logout REMOTE|URL` forgets the token and the last sign-in. A remote's name is looked
//! up in the repository's configuration; anything with `://` in it is a URL.
//!
//! The answers are the documents `urd.login.v1` and `urd.logout.v1`: the server's origin,
//! the file, for a sign-in the user, the key's fingerprint and when the token expires, and
//! for a logout whether a token was there to forget. Neither holds the token.

use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use serde::Serialize;
use urd_auth::Token;
use urd_auth::ssh::KeyLine;
use urd_env::{Env, File as _, Fs, OpenOptions};
use urd_proto::auth::v1 as pa;
use urd_rpc::RemoteClient;

use crate::commands::remote::{remotes_of, unknown_remote};
use crate::context::{Context, Vars};
use crate::failure::{Details, Failure};
use crate::logins::{self, Login as Record};
use crate::output::{Answer, Document};
use crate::ssh;
use crate::tokens;
use crate::url::RepoUrl;

/// The namespace of the signatures of sign-ins.
const NAMESPACE: &str = "urd-login";

/// How long before its token expires a command signs in again.
const RENEW_BEFORE: Duration = Duration::from_secs(60);

/// The keys of `~/.ssh` a sign-in tries, in this order, when it is given none.
const DEFAULT_KEYS: &[&str] = &["id_ed25519", "id_ecdsa", "id_ed25519_sk", "id_ecdsa_sk"];

/// The largest file of a public key read.
const MAX_PUBLIC_KEY: u64 = 16 << 10;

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
    /// Who signed in, for a sign-in with an SSH key.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// The fingerprint of the key that signed, as `ssh-keygen -l` prints it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// When the token expires, in seconds since 1970.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires: Option<u64>,
}

impl Document for Login {
    const SCHEMA: &'static str = "urd.login.v1";
}

impl Answer for Login {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        if let (Some(user), Some(key)) = (&self.user, &self.key) {
            writeln!(out, "signed in to {} as {user} with {key}", self.origin)?;
        }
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
pub(crate) fn tokens_file<E: Env>(context: &Context<E>) -> Result<PathBuf, Failure> {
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

/// How `urd login` signs in.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LoginArgs {
    /// The user, if given.
    pub user: Option<String>,
    /// The key, if given: a private key, or a public key the agent holds.
    pub key: Option<PathBuf>,
    /// Whether to read a token on standard input instead.
    pub token: bool,
}

/// Runs `urd login`.
///
/// # Errors
///
/// The errors of [`url_of`]; `usage` if no user is given nor known; `cannot-sign` if no key
/// signs; `unauthenticated` if the server takes none of the keys; the failures of the
/// calls; `invalid-token` for a token on standard input that is none; the errors of reading
/// and writing the files of tokens and of sign-ins.
pub async fn login<E: Env>(
    server: &str,
    args: &LoginArgs,
    context: &mut Context<E>,
) -> Result<Login, Failure> {
    let url = url_of(server, context).await?;
    let file = tokens_file(context)?;
    if args.token {
        return keep_token(server, &url, file, context).await;
    }
    url.check_reachable(context.vars())?;
    let env = context.env().clone();
    let records_file = logins::file_beside(&file);
    let mut records = logins::read(&env, &records_file).await?;
    let origin = url.origin();
    let last = records.get(&origin).cloned();
    let user = match (&args.user, &last) {
        (Some(user), _) => user.clone(),
        (None, Some(last)) => last.user.clone(),
        (None, None) => {
            return Err(Failure::new(
                format!("no user to sign in to {origin} as"),
                Some(format!(
                    "give the name the server's admin made for you: `urd login {server} --user \
                     NAME`"
                )),
                Details::Usage {
                    problem: "missing-argument",
                    argument: Some("--user".to_owned()),
                    value: None,
                    suggestions: Vec::new(),
                },
            ));
        }
    };
    let last = last.filter(|last| last.user == user);
    let (keys, warnings) = candidates(context, args.key.as_deref(), last.as_ref()).await?;
    for warning in warnings {
        context.warn(warning);
    }
    let signed = sign_in(context, &url, &user, &keys, &file, ssh::ASKING_LIMIT).await?;
    let fingerprint = signed.record.key.key.fingerprint();
    let expires = signed.record.expires;
    keep(&env, &file, &origin, &signed.token).await?;
    records.insert(origin.clone(), signed.record);
    logins::write(&env, &records_file, &records).await?;
    Ok(Login {
        origin,
        file,
        user: Some(user),
        key: Some(fingerprint),
        expires: Some(expires),
    })
}

/// Keeps `token` for `origin` in the file of tokens `file`.
async fn keep<E: Env>(env: &E, file: &Path, origin: &str, token: &Token) -> Result<(), Failure> {
    let mut kept = tokens::read(env, file).await?;
    kept.insert(origin.to_owned(), token.as_str().to_owned());
    tokens::write(env, file, &kept).await
}

/// A key a sign-in may sign with.
#[derive(Clone, Debug)]
pub(crate) struct Candidate {
    /// The key.
    pub(crate) line: KeyLine,
    /// The private key file that signs, if one does; `None` for a key of the agent.
    pub(crate) private: Option<PathBuf>,
}

/// The keys a sign-in tries, in order, each once: `key` if given, else the key of `last`,
/// those of the agent and those of `~/.ssh`; and the warnings for the keys passed over.
///
/// # Errors
///
/// `cannot-sign` if `key` is no key that signs in, or if there is none to try.
async fn candidates<E: Env>(
    context: &Context<E>,
    key: Option<&Path>,
    last: Option<&Record>,
) -> Result<(Vec<Candidate>, Vec<String>), Failure> {
    let vars = context.vars().clone();
    let env = context.env().clone();
    if let Some(key) = key {
        let key = context.cwd().join(key);
        return Ok((vec![given_key(&env, &key).await?], Vec::new()));
    }
    let (agent, others) = env
        .blocking({
            let (fs, vars) = (env.fs().clone(), vars.clone());
            move || ssh::agent_keys(&fs, &vars)
        })
        .await;
    let mut warnings = Vec::new();
    if !others.is_empty() {
        warnings.push(format!(
            "the agent's keys of the types {} do not sign in: only Ed25519 and ECDSA P-256 keys do",
            others.join(", ")
        ));
    }
    let mut keys: Vec<Candidate> = Vec::new();
    if let Some(last) = last {
        if agent.iter().any(|held| held.key == last.key.key) {
            keys.push(Candidate {
                line: last.key.clone(),
                private: None,
            });
        } else if let Some(file) = &last.file {
            keys.push(Candidate {
                line: last.key.clone(),
                private: Some(file.clone()),
            });
        }
    }
    keys.extend(agent.into_iter().map(|line| Candidate {
        line,
        private: None,
    }));
    if let Some(home) = vars.get("HOME").or_else(|| vars.get("USERPROFILE")) {
        let dir = PathBuf::from(home).join(".ssh");
        for name in DEFAULT_KEYS {
            let private = dir.join(name);
            if let Ok(candidate) = given_key(&env, &private).await {
                keys.push(candidate);
            }
        }
        let rsa = dir.join("id_rsa.pub");
        if env.fs().metadata(&rsa).is_ok() {
            warnings.push(format!(
                "{} is an RSA key, which does not sign in: only Ed25519 and ECDSA P-256 keys do",
                rsa.display()
            ));
        }
    }
    let mut seen = Vec::new();
    keys.retain(|candidate| {
        let blob = candidate.line.key.blob().to_vec();
        let new = !seen.contains(&blob);
        seen.push(blob);
        new
    });
    if keys.is_empty() {
        return Err(ssh::cannot_sign(
            "no SSH key to sign in with: none in the agent, none in ~/.ssh".to_owned(),
            Some(
                "make one with `ssh-keygen -t ed25519`, have the server's admin add its .pub, \
                 and give it with --key"
                    .to_owned(),
            ),
            "no-key",
        ));
    }
    Ok((keys, warnings))
}

/// The key of the file `key`: a private key with its public key beside it, as
/// `<key>.pub`; or a public key, `<name>.pub`, signed with by the private key beside it if
/// there is one, else by the agent.
///
/// # Errors
///
/// `cannot-sign` if there is no public key, or it is no key that signs in.
pub(crate) async fn given_key<E: Env>(env: &E, key: &Path) -> Result<Candidate, Failure> {
    let (public, private) =
        if let Some(stem) = key.to_str().and_then(|text| text.strip_suffix(".pub")) {
            let private = PathBuf::from(stem);
            let held = env.fs().metadata(&private).is_ok();
            (key.to_path_buf(), held.then_some(private))
        } else {
            let mut public = key.as_os_str().to_owned();
            public.push(".pub");
            (PathBuf::from(public), Some(key.to_path_buf()))
        };
    let text = read_small(env, &public).await.map_err(|_| {
        ssh::cannot_sign(
            format!("there is no public key {}", public.display()),
            Some(
                "give a key that ssh-keygen made: its private key, with its .pub beside it"
                    .to_owned(),
            ),
            "no-public-key",
        )
    })?;
    let line: KeyLine =
        text.trim_end_matches(['\n', '\r'])
            .parse()
            .map_err(|error: urd_auth::ssh::SshError| {
                ssh::cannot_sign(
                    format!("{} does not sign in: {error}", public.display()),
                    None,
                    "unsupported-key",
                )
            })?;
    Ok(Candidate { line, private })
}

/// The text of the small file `path`.
async fn read_small<E: Env>(env: &E, path: &Path) -> io::Result<String> {
    let (fs, at) = (env.fs().clone(), path.to_path_buf());
    env.blocking(move || {
        let bytes = tokens::read_bounded(&fs, &at, MAX_PUBLIC_KEY)?
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        String::from_utf8(bytes).map_err(|_| io::Error::from(io::ErrorKind::InvalidData))
    })
    .await
}

/// What a sign-in gives: the token, and the record of the sign-in.
struct Signed {
    token: Token,
    record: Record,
}

/// Signs in to the server of `url` as `user`, with the first of `keys` it takes, each
/// signature given `limit`; the files of the signature made beside the file of tokens
/// `file`, and removed.
///
/// # Errors
///
/// `unauthenticated` if the server takes none of the keys; `cannot-sign` if the last key
/// tried can't sign; the failures of the calls.
async fn sign_in<E: Env>(
    context: &Context<E>,
    url: &RepoUrl,
    user: &str,
    keys: &[Candidate],
    file: &Path,
    limit: Duration,
) -> Result<Signed, Failure> {
    let env = context.env().clone();
    let client = RemoteClient::new(&env, &url.to_string())
        .map_err(|error| crate::url::invalid_url(&url.to_string(), &error.to_string()))?;
    let work = scratch(&env, file).await?;
    let mut last = None;
    for key in keys {
        let tried = Box::pin(attempt(context, &client, url, user, key, &work, limit)).await;
        match tried {
            Ok(signed) => {
                remove_scratch(&env, &work).await;
                return Ok(signed);
            }
            Err(failure)
                if matches!(
                    *failure.details,
                    Details::Unauthenticated { .. } | Details::CannotSign { .. }
                ) =>
            {
                last = Some(failure);
            }
            Err(failure) => {
                remove_scratch(&env, &work).await;
                return Err(failure);
            }
        }
    }
    remove_scratch(&env, &work).await;
    let failure = last.unwrap_or_else(|| {
        ssh::cannot_sign("no SSH key to sign in with".to_owned(), None, "no-key")
    });
    Err(match *failure.details {
        Details::Unauthenticated { detail } => Failure::new(
            format!(
                "{} signs {user} in with none of the keys tried: {detail}",
                url.origin()
            ),
            Some(format!(
                "check the user's name; the server's admin adds a key with `urdd user key add \
                 {user} FILE.pub`"
            )),
            Details::Unauthenticated { detail },
        ),
        _ => failure,
    })
}

/// A private directory for the files of a signature, beside the file of tokens `file`.
pub(crate) async fn scratch<E: Env>(env: &E, file: &Path) -> Result<PathBuf, Failure> {
    let dir = file.parent().unwrap_or(Path::new(".")).to_path_buf();
    let name = format!(
        ".login-{:016x}",
        env.random_u64()
            .map_err(|error| Failure::io("can't draw a random name", None, &error))?
    );
    let work = dir.join(name);
    let (fs, at) = (env.fs().clone(), work.clone());
    env.blocking(move || {
        fs.create_dir_all(&at)?;
        fs.make_dir_private(&at)
    })
    .await
    .map_err(|error| Failure::io("can't make", Some(&work), &error))?;
    Ok(work)
}

/// Removes the directory `work` of [`scratch`], as far as it can.
pub(crate) async fn remove_scratch<E: Env>(env: &E, work: &Path) {
    let (fs, at) = (env.fs().clone(), work.to_path_buf());
    env.blocking(move || {
        for name in ["message", "message.sig", "key.pub"] {
            let _ = fs.remove_file(&at.join(name));
        }
        let _ = fs.remove_dir(&at);
    })
    .await;
}

/// One try of a sign-in with `key`.
async fn attempt<E: Env>(
    context: &Context<E>,
    client: &RemoteClient,
    url: &RepoUrl,
    user: &str,
    key: &Candidate,
    work: &Path,
    limit: Duration,
) -> Result<Signed, Failure> {
    let (challenge, signature) =
        sign_challenge(context, client, url, user, key, work, limit).await?;
    let signed = call_sign_in(client, user, &challenge, &signature).await?;
    let token: Token = signed.token.parse().map_err(|_| {
        Failure::new(
            "the server's answer holds no token".to_owned(),
            None,
            Details::ServerFailed {
                kind: "rejected",
                detail: "not a token".to_owned(),
            },
        )
    })?;
    let expires = u64::try_from(signed.expires / 1000).unwrap_or(0);
    Ok(Signed {
        token,
        record: Record {
            user: user.to_owned(),
            key: key.line.clone(),
            file: key.private.clone(),
            expires,
        },
    })
}

/// A challenge of the server of `client` for `user` and `key`, which must name the address
/// of `url`, and its armored signature by `key`: the files of the signature made in the
/// private directory `work`, the signature given `limit`.
///
/// # Errors
///
/// `unauthenticated` if the challenge names another address; `cannot-sign` if the key
/// can't sign; the failures of the call.
pub(crate) async fn sign_challenge<E: Env>(
    context: &Context<E>,
    client: &RemoteClient,
    url: &RepoUrl,
    user: &str,
    key: &Candidate,
    work: &Path,
    limit: Duration,
) -> Result<(Vec<u8>, String), Failure> {
    let env = context.env().clone();
    let given = call_challenge(client, user, &key.line).await?;
    let origin = url.origin().to_ascii_lowercase();
    let address = origin
        .split_once("://")
        .map_or(String::new(), |(_, rest)| rest.to_owned());
    if given.address != address {
        return Err(Failure::new(
            format!(
                "the server signs in at {:?}, not at {address:?}, the address it was called at",
                given.address
            ),
            Some("call the server at the address it knows itself by".to_owned()),
            Details::Unauthenticated {
                detail: "the challenge names another address".to_owned(),
            },
        ));
    }
    let message = challenge_message(&address, user, &given.challenge);
    let message_file = work.join("message");
    write_file(&env, &message_file, &message).await?;
    let signer = if let Some(private) = &key.private {
        private.clone()
    } else {
        let public = work.join("key.pub");
        write_file(&env, &public, format!("{}\n", key.line).as_bytes()).await?;
        public
    };
    let (fs, vars) = (env.fs().clone(), context.vars().clone());
    let signature = env
        .blocking(move || ssh::sign(&fs, &vars, &signer, NAMESPACE, &message_file, limit))
        .await?;
    Ok((given.challenge, signature))
}

/// The bytes a sign-in signs: the format, the address of the server, the user and the
/// challenge in lowercase hexadecimal, a line each, with no newline at the end.
pub fn challenge_message(address: &str, user: &str, challenge: &[u8]) -> Vec<u8> {
    let mut text = format!("urd-login v1\n{address}\n{user}\n");
    for byte in challenge {
        text.push(char::from(b"0123456789abcdef"[usize::from(byte >> 4)]));
        text.push(char::from(b"0123456789abcdef"[usize::from(byte & 0xf)]));
    }
    text.into_bytes()
}

/// Writes `bytes` as the new file `path`, readable by its owner alone.
async fn write_file<E: Env>(env: &E, path: &Path, bytes: &[u8]) -> Result<(), Failure> {
    let (fs, at, bytes) = (env.fs().clone(), path.to_path_buf(), bytes.to_vec());
    env.blocking(move || {
        let options = OpenOptions {
            private: true,
            truncate: true,
            ..OpenOptions::create()
        };
        let file = fs.open(&at, &options)?;
        file.write_all_at(&bytes, 0)
    })
    .await
    .map_err(|error| Failure::io("can't write", Some(path), &error))
}

/// The failure of a call of signing in.
pub(crate) fn call_failure(error: &urd_engine::Error) -> Failure {
    match error {
        urd_engine::Error::Transport(transport) => crate::repo::transport_failure(transport),
        other => Failure::new(
            format!("the server failed the sign-in: {other}"),
            None,
            Details::ServerFailed {
                kind: "rejected",
                detail: other.to_string(),
            },
        ),
    }
}

/// `Auth/Challenge` of the server of `client`, for `user` and `key`.
async fn call_challenge(
    client: &RemoteClient,
    user: &str,
    key: &KeyLine,
) -> Result<pa::ChallengeResponse, Failure> {
    let request = pa::ChallengeRequest {
        user: user.to_owned(),
        public_key: key.to_string(),
        ..Default::default()
    };
    client
        .call_server_with(|connection, config, options| async move {
            pa::AuthClient::new(connection, config)
                .challenge_with_options(request, options)
                .await
                .map(connectrpc::client::UnaryResponse::into_owned)
        })
        .await
        .map_err(|error| call_failure(&error))
}

/// `Auth/SignIn` of the server of `client`.
async fn call_sign_in(
    client: &RemoteClient,
    user: &str,
    challenge: &[u8],
    signature: &str,
) -> Result<pa::SignInResponse, Failure> {
    let request = pa::SignInRequest {
        user: user.to_owned(),
        challenge: challenge.to_vec(),
        signature: signature.to_owned(),
        ..Default::default()
    };
    client
        .call_server_with(|connection, config, options| async move {
            pa::AuthClient::new(connection, config)
                .sign_in_with_options(request, options)
                .await
                .map(connectrpc::client::UnaryResponse::into_owned)
        })
        .await
        .map_err(|error| call_failure(&error))
}

/// The token of a new sign-in to the server of `url`, if the last one's token expires within
/// [`RENEW_BEFORE`] and the key it signed with signs again asking nothing of anyone: a key
/// the agent holds, or a key file with no passphrase, never a hardware key. Kept in the
/// file of tokens `file`, and the sign-in beside it. `None` if there is nothing to renew,
/// or the renewal fails: the token kept stays.
pub(crate) async fn renew<E: Env>(
    context: &Context<E>,
    url: &RepoUrl,
    file: &Path,
) -> Option<Token> {
    let env = context.env().clone();
    let records_file = logins::file_beside(file);
    let mut records = logins::read(&env, &records_file).await.ok()?;
    let origin = url.origin();
    let last = records.get(&origin)?.clone();
    let now = env.now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    if last.expires > now.saturating_add(RENEW_BEFORE.as_secs())
        || last.key.key.key_type().is_hardware()
    {
        return None;
    }
    let key = env
        .blocking({
            let (fs, vars, last) = (env.fs().clone(), context.vars().clone(), last.clone());
            move || quiet_signer(&fs, &vars, &last)
        })
        .await?;
    let signed = sign_in(context, url, &last.user, &[key], file, ssh::QUIET_LIMIT)
        .await
        .ok()?;
    keep(&env, file, &origin, &signed.token).await.ok()?;
    let token = signed.token.clone();
    records.insert(origin, signed.record);
    logins::write(&env, &records_file, &records).await.ok()?;
    Some(token)
}

/// How the key of `last` signs with no question: through the agent if it holds it, or with
/// its key file if that opens with no passphrase.
fn quiet_signer<F: Fs>(fs: &F, vars: &Vars, last: &Record) -> Option<Candidate> {
    let (agent, _) = ssh::agent_keys(fs, vars);
    if agent.iter().any(|held| held.key == last.key.key) {
        return Some(Candidate {
            line: last.key.clone(),
            private: None,
        });
    }
    let file = last.file.as_ref()?;
    ssh::opens_alone(fs, vars, file).then(|| Candidate {
        line: last.key.clone(),
        private: Some(file.clone()),
    })
}

/// Runs `urd login --token`: keeps the token on standard input for the server of `url`.
///
/// # Errors
///
/// `invalid-token` if standard input holds no token; the errors of reading and writing the
/// file of tokens.
async fn keep_token<E: Env>(
    server: &str,
    url: &RepoUrl,
    file: PathBuf,
    context: &mut Context<E>,
) -> Result<Login, Failure> {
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
                "give it on standard input, as in `urd login {server} --token < file`"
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
    // A token given by hand is never replaced by a sign-in.
    forget_sign_in(&env, &file, &url.origin()).await?;
    Ok(Login {
        origin: url.origin(),
        file,
        user: None,
        key: None,
        expires: None,
    })
}

/// Forgets the sign-in at `origin` kept beside the file of tokens `file`, if there is one,
/// so that nothing signs in again by itself.
async fn forget_sign_in<E: Env>(env: &E, file: &Path, origin: &str) -> Result<(), Failure> {
    let records_file = logins::file_beside(file);
    let mut records = logins::read(env, &records_file).await?;
    if records.remove(origin).is_some() {
        logins::write(env, &records_file, &records).await?;
    }
    Ok(())
}

/// Runs `urd logout`.
///
/// # Errors
///
/// The errors of [`url_of`]; the errors of reading and writing the files of tokens and of
/// sign-ins.
pub async fn logout<E: Env>(server: &str, context: &mut Context<E>) -> Result<Logout, Failure> {
    let url = url_of(server, context).await?;
    let file = tokens_file(context)?;
    let env = context.env().clone();
    let mut kept = tokens::read(&env, &file).await?;
    let forgotten = kept.remove(&url.origin()).is_some();
    if forgotten {
        tokens::write(&env, &file, &kept).await?;
    }
    forget_sign_in(&env, &file, &url.origin()).await?;
    Ok(Logout {
        origin: url.origin(),
        file,
        forgotten,
    })
}
