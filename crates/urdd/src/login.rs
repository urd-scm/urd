//! Signing in with an SSH key: the service `urd.auth.v1.Auth`, on the address of the
//! repositories.
//!
//! A client asks a challenge for a user and the public key it signs with; it signs the
//! bytes of [`message`] with the key, as `ssh-keygen -Y sign -n urd-login` signs a file;
//! the server checks the signature and gives a token of the user and the key, signed by the
//! folder's key, for `login.ttl` (8 hours by default). The token holds no right: at each
//! call, it allows what the user may do then within the key's scope and under its cap, and
//! nothing once the user no longer holds the key ([`crate::roster`]).
//!
//! A challenge is 32 random bytes, kept in memory only, for one use and 60 seconds, for the
//! user, the key and the address the client called the server by: at most
//! [`PER_USER`] open for a user and [`OPEN`] in all, the oldest dropped first. The server
//! gives one for any user and any key of a type it accepts, whether the user exists and
//! holds the key or not.
//!
//! A sign-in checks, in this order, that the challenge is open, which uses it up whatever
//! follows, and that it is for this user and this address, and unexpired; that the
//! signature reads, is in the namespace `urd-login`, by the challenge's key, and signs the
//! bytes of the challenge; and only then that the user exists and holds the key, so that
//! the time of a refusal does not tell which. A refusal says why when the why depends on the request
//! alone; otherwise, "the signature does not sign in", after [`FAILURE_WAIT`], and the log
//! says why.
//!
//! The address is the authority of the call, as its client sent it: what its URL names,
//! the host and the port. A client signs only the address it called, so a signature for one
//! server signs in to no other that knows its address as its own; and a server gives no
//! challenge for an address not its own, so that no server in the middle passes its own
//! address for this one's: a server a user signs in to, asked a challenge of this one in
//! its own name, would get one the user signs, and sign in as the user with it.
//!
//! **A server takes sign-ins only at the addresses it knows as its own** ([`addresses`]):
//! those of `login.addresses`; or else each DNS name of its certificate of TLS, alone and
//! with the port it listens on. One that knows none, plain HTTP with no `login.addresses`,
//! answers every call of this service, and every proof of the service of users, with
//! `failed_precondition` ([`OFF`]), and its log says so at its start.
//!
//! The calls of this service need no token. They are bounded by `login.per_second` a
//! second, in all, as many at once after a quiet second, as well as by the limits of every
//! call.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, UNIX_EPOCH};

use connectrpc::{ConnectError, RequestContext, Response, ServiceRequest, ServiceResult};
use tokio::time::Instant;
use urd_auth::ssh::{Key, KeyLine, Signature, SshError};
use urd_auth::{Person, RootKey, Via};
use urd_env::Env;
use urd_proto::auth::v1 as pb;

use crate::config::Login as LoginConfig;
use crate::copies::Copies;
use crate::users::{self, User, UserName};

/// The namespace of the signatures of sign-ins.
pub const NAMESPACE: &str = "urd-login";

/// The first line of the bytes a sign-in signs: the format and its version.
pub const MAGIC: &str = "urd-login v1";

/// The bytes of a challenge.
pub const CHALLENGE_BYTES: usize = 32;

/// How long a challenge is good for.
pub const CHALLENGE_LIFE: Duration = Duration::from_secs(60);

/// The most challenges open for one user: a new one drops its oldest.
pub const PER_USER: usize = 8;

/// The most challenges open in all: a new one drops the oldest.
pub const OPEN: usize = 4096;

/// How long a refused sign-in waits before its answer.
pub const FAILURE_WAIT: Duration = Duration::from_millis(250);

/// The longest address of a server a challenge names.
const MAX_ADDRESS: usize = 255;

/// Why a server that knows no address of its own takes no sign-in.
pub const OFF: &str = "signing in with an SSH key is off on this server: it knows no address \
                       of its own, and would sign a user in from any server in the middle; \
                       its admin sets `[login] addresses` in urdd.toml, or serves TLS with a \
                       certificate that names the server";

/// The addresses a server takes sign-ins at: those of the configuration, `configured`, if
/// it names any; or else each of `names`, the DNS names of its certificate, alone, as the
/// URL of the port of HTTPS names it, and with `port`, the port it listens on. Empty if
/// neither gives one: then it takes none.
pub fn addresses(configured: &[String], names: &[String], port: Option<u16>) -> Vec<String> {
    if !configured.is_empty() {
        return configured.to_vec();
    }
    let mut addresses = Vec::new();
    for name in names {
        addresses.push(name.clone());
        if let Some(port) = port {
            addresses.push(format!("{name}:{port}"));
        }
    }
    addresses
}

/// The bytes a sign-in signs: [`MAGIC`], the address of the server, the user and the
/// challenge in lowercase hexadecimal, each on its own line, with no newline at the end.
pub fn message(address: &str, user: &str, challenge: &[u8]) -> Vec<u8> {
    let mut text = format!("{MAGIC}\n{address}\n{user}\n");
    for byte in challenge {
        text.push(char::from(b"0123456789abcdef"[usize::from(byte >> 4)]));
        text.push(char::from(b"0123456789abcdef"[usize::from(byte & 0xf)]));
    }
    text.into_bytes()
}

/// The authority of a call, as its client sent it, in lower case: put in the extensions of
/// each request of the service by the router, from the URI or, in HTTP/1.1, from `Host`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Authority(pub(crate) String);

/// The authority of `request`, put in its extensions, if it names one.
pub(crate) fn with_authority<B>(mut request: http::Request<B>) -> http::Request<B> {
    let named = request
        .uri()
        .authority()
        .map(|authority| authority.as_str().to_owned())
        .or_else(|| {
            request
                .headers()
                .get(http::header::HOST)
                .and_then(|host| host.to_str().ok())
                .map(str::to_owned)
        });
    if let Some(named) = named {
        request
            .extensions_mut()
            .insert(Authority(named.to_ascii_lowercase()));
    }
    request
}

/// An open challenge.
struct Open {
    /// Its bytes.
    challenge: [u8; CHALLENGE_BYTES],
    /// The user it is for.
    user: String,
    /// The key that signs it.
    key: Key,
    /// The address of the server it names.
    address: String,
    /// When it expires, by the clock of the runtime.
    expires: Instant,
}

/// The bucket of the calls of the service: `login.per_second` of them, refilled as time
/// goes.
struct Bucket {
    /// The calls it lets through now.
    left: f64,
    /// When it was last filled.
    at: Instant,
}

/// What a challenge proves: that the holder of a key of a user signed it.
#[derive(Clone, Debug)]
pub(crate) struct Proven {
    /// The user, who exists, as the copy of the registry held it when the proof was checked.
    pub(crate) user: User,
    /// The key that signed, which the user holds.
    pub(crate) key: users::UserKey,
}

/// The sign-ins of a server: its challenges, and the key that signs its tokens.
pub(crate) struct Login<E: Env> {
    env: E,
    /// The copies of the users, read at each sign-in, and read again from the directory
    /// before a sign-in is refused for a user or a key they don't hold.
    copies: Arc<Copies>,
    key: Arc<RootKey>,
    config: LoginConfig,
    /// The addresses it takes sign-ins at: none if empty.
    addresses: Vec<String>,
    open: Mutex<VecDeque<Open>>,
    bucket: Mutex<Bucket>,
}

/// A refusal of a sign-in whose why depends on the server's state: the same answer for
/// each, and the log keeps why.
fn not_signed_in() -> ConnectError {
    ConnectError::unauthenticated("the signature does not sign in")
}

/// The refusal of a key or a signature that does not read, with its code first.
fn refused(error: &SshError) -> ConnectError {
    ConnectError::invalid_argument(format!("{}: {error}", error.code()))
}

impl<E: Env> Login<E> {
    /// The sign-ins of the users of `copies`, whose tokens `key` signs, taken at
    /// `addresses` (see [`addresses`]).
    pub(crate) fn new(
        env: E,
        copies: Arc<Copies>,
        key: Arc<RootKey>,
        config: LoginConfig,
        addresses: Vec<String>,
    ) -> Self {
        Self {
            env,
            copies,
            key,
            addresses,
            open: Mutex::new(VecDeque::new()),
            bucket: Mutex::new(Bucket {
                left: f64::from(config.per_second),
                at: Instant::now(),
            }),
            config,
        }
    }

    /// Takes one call from the bucket.
    ///
    /// # Errors
    ///
    /// `resource_exhausted` if it is empty.
    fn admit(&self) -> Result<(), ConnectError> {
        let mut bucket = self.bucket.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        let rate = f64::from(self.config.per_second);
        let filled = now.duration_since(bucket.at).as_secs_f64() * rate;
        bucket.left = (bucket.left + filled).min(rate);
        bucket.at = now;
        if bucket.left < 1.0 {
            return Err(ConnectError::resource_exhausted(
                "the server answers no more sign-ins this second: try again",
            ));
        }
        bucket.left -= 1.0;
        Ok(())
    }

    /// The address `context` names, if the server takes sign-ins at it.
    ///
    /// # Errors
    ///
    /// `failed_precondition` if the server knows no address of its own ([`OFF`]);
    /// `invalid_argument` if the call names none, or one too long; `permission_denied` if
    /// it is none of the server's.
    pub(crate) fn address(&self, context: &RequestContext) -> Result<String, ConnectError> {
        if self.addresses.is_empty() {
            return Err(ConnectError::failed_precondition(OFF));
        }
        let Some(Authority(address)) = context.extensions().get::<Authority>() else {
            return Err(ConnectError::invalid_argument(
                "the call names no address of the server: no authority, no Host",
            ));
        };
        if address.is_empty() || address.len() > MAX_ADDRESS {
            return Err(ConnectError::invalid_argument(
                "the call's address of the server is empty, or longer than 255 bytes",
            ));
        }
        if !self.addresses.contains(address) {
            return Err(ConnectError::permission_denied(format!(
                "this server is not known as {address:?}: sign in at one of its addresses, {}",
                self.addresses.join(", ")
            )));
        }
        Ok(address.clone())
    }

    /// A new challenge, for `user` and `key`, at `address`: its bytes.
    fn challenge(
        &self,
        user: &UserName,
        key: Key,
        address: String,
    ) -> Result<[u8; CHALLENGE_BYTES], ConnectError> {
        let mut challenge = [0; CHALLENGE_BYTES];
        self.env
            .fill_random(&mut challenge)
            .map_err(|error| ConnectError::unavailable(format!("no randomness: {error}")))?;
        let now = Instant::now();
        let mut all = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        all.retain(|open| open.expires > now);
        let theirs = all.iter().filter(|open| open.user == user.as_str()).count();
        if theirs >= PER_USER
            && let Some(oldest) = all.iter().position(|open| open.user == user.as_str())
        {
            all.remove(oldest);
        }
        if all.len() >= OPEN {
            all.pop_front();
        }
        all.push_back(Open {
            challenge,
            user: user.as_str().to_owned(),
            key,
            address,
            expires: now + CHALLENGE_LIFE,
        });
        Ok(challenge)
    }

    /// Uses up the challenge `challenge`, whatever follows: the open challenge, if it is for
    /// `user` and the address `address`, and unexpired.
    fn take(&self, user: &str, challenge: &[u8], address: &str) -> Result<Open, &'static str> {
        let mut all = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        let at = all
            .iter()
            .position(|open| open.challenge[..] == *challenge)
            .ok_or("no such challenge open: never given, used, or dropped")?;
        let open = all.remove(at).ok_or("no such challenge open")?;
        drop(all);
        if open.user != user {
            return Err("the challenge was given for another user");
        }
        if open.expires <= Instant::now() {
            return Err("the challenge has expired");
        }
        if open.address != address {
            return Err("the challenge was given for another address of the server");
        }
        Ok(open)
    }

    /// What the armored signature `signature` of the challenge `challenge` of `user`,
    /// sent at `address`, proves: the user and its key that signed.
    ///
    /// # Errors
    ///
    /// `invalid_argument` for a signature that does not read, or is not in the namespace of
    /// sign-ins; `unauthenticated` for anything else, after [`FAILURE_WAIT`].
    pub(crate) async fn prove(
        &self,
        user: &str,
        challenge: &[u8],
        signature: &str,
        address: &str,
    ) -> Result<Proven, ConnectError> {
        let proven = self.check(user, challenge, signature, address).await;
        if let Err((answer, why)) = &proven {
            tracing::warn!(target: "urdd::login", user, address, why = %why, "refused a sign-in");
            if answer.code == connectrpc::ErrorCode::Unauthenticated {
                tokio::time::sleep(FAILURE_WAIT).await;
            }
        }
        proven.map_err(|(answer, _)| answer)
    }

    /// As [`Login::prove`], without the wait, and with why it refuses.
    async fn check(
        &self,
        user: &str,
        challenge: &[u8],
        signature: &str,
        address: &str,
    ) -> Result<Proven, (ConnectError, String)> {
        let unauthenticated = |why: &str| (not_signed_in(), why.to_owned());
        let open = self
            .take(user, challenge, address)
            .map_err(|why| (ConnectError::unauthenticated(why), why.to_owned()))?;
        let signature = Signature::from_armored(signature)
            .map_err(|error| (refused(&error), error.to_string()))?;
        if *signature.key() != open.key {
            return Err((
                ConnectError::unauthenticated("the signature is not by the key of the challenge"),
                "the signature is not by the key of the challenge".to_owned(),
            ));
        }
        let signed = message(&open.address, &open.user, &open.challenge);
        match signature.verify(NAMESPACE, &signed) {
            Ok(()) => {}
            Err(error @ SshError::WrongNamespace { .. }) => {
                return Err((refused(&error), error.to_string()));
            }
            Err(error) => return Err(unauthenticated(&error.to_string())),
        }
        let name = UserName::new(user).map_err(|_| unauthenticated("not a user's name"))?;
        let held = self
            .copies
            .user_if(&name, |user| user.key(&open.key).is_some())
            .await
            .map_err(|error| {
                tracing::error!(target: "urdd::login", user, %error, "can't read the user");
                (
                    ConnectError::unavailable("the server can't read its users"),
                    error.to_string(),
                )
            })?
            .ok_or_else(|| unauthenticated("no such user"))?;
        let key = held
            .key(&open.key)
            .cloned()
            .ok_or_else(|| unauthenticated("the user does not hold the key"))?;
        Ok(Proven { user: held, key })
    }

    /// The token of a sign-in of `proven`, for the configured time, and when it expires: a
    /// token of the user and its key, which allows at each call the user's rights within the
    /// key's scope and under its cap, as they are then ([`crate::roster`]).
    fn mint(
        &self,
        proven: &Proven,
    ) -> Result<(urd_auth::Token, std::time::SystemTime), ConnectError> {
        // To the second, as the token holds it.
        let now = self.env.now();
        let seconds = now
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_secs());
        let expires = UNIX_EPOCH + Duration::from_secs(seconds) + self.config.ttl;
        let person = Person {
            user: proven.user.name.as_str().to_owned(),
            via: Via::Key(proven.key.line.key.fingerprint()),
            by: None,
            expires,
        };
        let token = self.key.mint_person(&self.env, &person).map_err(|error| {
            tracing::error!(target: "urdd::login", %error, "can't mint a token");
            ConnectError::unavailable(format!("can't mint a token: {error}"))
        })?;
        Ok((token, expires))
    }
}

/// Milliseconds since 1970 of `time`.
pub(crate) fn millis(time: std::time::SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH).map_or(0, |since| {
        i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
    })
}

/// The service, over the sign-ins of a server.
pub(crate) struct Service<E: Env>(pub(crate) Arc<Login<E>>);

#[allow(
    refining_impl_trait,
    reason = "each answer is of the call's own message"
)]
impl<E: Env> pb::Auth for Service<E> {
    fn challenge(
        &self,
        context: RequestContext,
        request: ServiceRequest<'_, pb::ChallengeRequest>,
    ) -> impl Future<Output = ServiceResult<pb::ChallengeResponse>> + Send {
        let request = request.to_owned_message();
        async move {
            let login = &self.0;
            login.admit()?;
            let address = login.address(&context)?;
            let user = UserName::new(&request.user)
                .map_err(|error| ConnectError::invalid_argument(error.to_string()))?;
            let line: KeyLine = request
                .public_key
                .parse()
                .map_err(|error| refused(&error))?;
            let challenge = login.challenge(&user, line.key, address.clone())?;
            let expires = login.env.now() + CHALLENGE_LIFE;
            Response::ok(pb::ChallengeResponse {
                challenge: challenge.to_vec(),
                address,
                expires: millis(expires),
                ..Default::default()
            })
        }
    }

    fn sign_in(
        &self,
        context: RequestContext,
        request: ServiceRequest<'_, pb::SignInRequest>,
    ) -> impl Future<Output = ServiceResult<pb::SignInResponse>> + Send {
        let request = request.to_owned_message();
        async move {
            let login = &self.0;
            login.admit()?;
            let address = login.address(&context)?;
            let proven = login
                .prove(
                    &request.user,
                    &request.challenge,
                    &request.signature,
                    &address,
                )
                .await?;
            let (token, expires) = login.mint(&proven)?;
            let fingerprint = proven.key.line.key.fingerprint();
            tracing::info!(
                target: "urdd::login",
                user = %proven.user.name,
                key = %fingerprint,
                address,
                "signed in"
            );
            Response::ok(pb::SignInResponse {
                token: token.as_str().to_owned(),
                expires: millis(expires),
                fingerprint,
                ..Default::default()
            })
        }
    }
}
