//! The check of a token on every call: an interceptor, [`Guard`], that a server puts among
//! the interceptors of its service.
//!
//! A call carries its token in its header `Authorization: Bearer <token>`. The guard reads
//! it from the head of the call, before a byte of its body is read, so a call without a good
//! token costs the server the check alone, whatever body it says is coming. It checks the
//! token against the call's repository and what the call needs, at the time of the
//! environment, with a [`Verifier`]:
//!
//! - no token, or one that is not good, is refused with Connect's `unauthenticated`, but
//!   for a read of a public repository (see below);
//! - a good token that does not allow the call, with `permission_denied` if it reads the
//!   repository, and otherwise with `not_found`, in the words of a repository that is not
//!   there (`no repository named "<name>"`): a caller learns nothing of a repository it may
//!   not read, not even that it is there. A call with no token is refused alike whether its
//!   repository is private or not there.
//!
//! **A read of a public repository** ([`Guard::with_public`]) is answered to any caller.
//! One whose token does not read the repository, or that has none, reads it as no one: its
//! [`Caller`](urd_auth::Caller) names the user `""`, which no region names, so that it
//! never reads a region's folders; and it makes no attestation and revokes none
//! ([`SIGNED`]), which record who calls. It never writes. The services of the server itself
//! have no public calls.
//!
//! What each method needs is one table, [`CLASSES`], which a test holds to the definitions
//! of the services: every method has a class there. A method the table does not class is
//! refused to every token.
//!
//! The caller a token names goes into the extensions of the call, as a
//! [`Caller`](urd_auth::Caller), for the handlers and the logs.
//!
//! **A repository the server found** for the call's name ([`Found`]) is checked by that
//! name and by its id ([`Target::Known`]): a token that names it by id reaches it by any of
//! its names, and a token that names a repository by its name reaches the one the call
//! finds by that name. Without it, the call is checked by its name alone.
//!
//! **A call let through** is marked so, if its server left a [`Passed`] in its extensions:
//! its token reads the repository, or it is a read of a public repository by anyone. What
//! only a caller who may read the repository may learn from an answer, such as the name it
//! moved to, the server adds once the mark is set; to every other caller the repository
//! answers as one that is not there, headers and all.
//!
//! A workspace is written by its owner, or with a token that administers the repository;
//! a workspace with no owner, as the one a repository starts with, by any token that
//! writes. For the methods that write a workspace, [`OWNED`], the guard checks the token for
//! administration too, and says what it found in the extensions of the call; the handler
//! reads the workspace's owner and refuses the others. Other calls pay no second check.
//!
//! An attestation is revoked by its author, or with a token that administers the
//! repository: the guard checks a revocation's token for administration in the same way,
//! and its handler refuses a caller who is neither.
//!
//! An attachment is set or removed by a token that writes the repository; one of the
//! repository with a token that administers it, and one of a workspace with a token that
//! writes that workspace, as above. The guard checks the token of a set or a removal for
//! administration in the same way, and its handler refuses the others. A redaction needs a
//! token that administers the repository.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use connectrpc::{ConnectError, Interceptor, RequestHead};
use http::header::AUTHORIZATION;
use urd_auth::{Call, Op, Refusal, Target, Verifier};
use urd_env::Env;

use crate::server::{Found, RepoName};

/// The service of a repository's interface.
const REPO: &str = urd_proto::SERVICE;

/// The service of a repository's readable views, which reads alone.
const VIEW: &str = urd_proto::VIEW_SERVICE;

/// The service of objects, by their ids.
const OBJECTS: &str = urd_proto::OBJECTS_SERVICE;

/// The watch of refs and of workspaces, which reads alone: any reader reads every
/// workspace.
const WATCH: &str = urd_proto::WATCH_SERVICE;

/// The service of regions: their map is read by any reader, and changed and logged by an
/// admin.
const REGIONS: &str = urd_proto::REGIONS_SERVICE;

/// The service of attestations: any reader attests, lists, revokes its own and reads the
/// log; a token that administers the repository revokes any.
const ATTEST: &str = urd_proto::ATTEST_SERVICE;

/// The methods of the service of attestations whose handler needs to know whether the token
/// administers the repository: a revocation of another user's attestation is an admin's.
const ATTEST_ADMINISTERED: &[&str] = &["Revoke"];

/// The service of attachments: any reader reads them, their history and their log, a
/// writer sets and removes those of a change (and of a workspace it writes), a token that
/// administers the repository those of the repository, and redacts any.
const ATTACH: &str = urd_proto::ATTACH_SERVICE;

/// The methods that read alone, as [`CLASSES`] classes them, yet record who calls: a caller
/// that reads a public repository as no one calls none of them.
pub const SIGNED: &[(&str, &str)] = &[(ATTEST, "Attest"), (ATTEST, "Revoke")];

/// The methods of the service of attachments whose handler needs to know whether the token
/// administers the repository: a write of an attachment of the repository is an admin's,
/// and of a workspace its owner's or an admin's.
const ATTACH_ADMINISTERED: &[&str] = &["Set", "Remove"];

/// Every method of every service of a repository, with what it needs: `(service, method,
/// operation)`. A read gives what the repository holds; a write adds to it or moves what
/// names it (a workspace, a ref, a tag, the map of an import).
pub const CLASSES: &[(&str, &str, Op)] = &[
    (REPO, "HasContents", Op::Read),
    (REPO, "PutContents", Op::Write),
    (REPO, "PutChangeLists", Op::Write),
    (REPO, "ReadContent", Op::Read),
    (REPO, "ContentInfos", Op::Read),
    (REPO, "ContentsOfGitBlobs", Op::Read),
    (REPO, "Workspace", Op::Read),
    (REPO, "CreateChangesets", Op::Write),
    (REPO, "PutChangesets", Op::Write),
    (REPO, "Caller", Op::Read),
    (REPO, "MakeWorkspace", Op::Write),
    (REPO, "WorkspaceInfo", Op::Read),
    (REPO, "Workspaces", Op::Read),
    (REPO, "WorkspaceLog", Op::Read),
    (REPO, "RestoreWorkspace", Op::Write),
    (REPO, "DeleteWorkspace", Op::Write),
    (REPO, "SetWorkspaceOnto", Op::Write),
    (REPO, "UndeleteWorkspace", Op::Write),
    (REPO, "SetWorkspaceExpiry", Op::Write),
    (REPO, "Reference", Op::Read),
    (REPO, "Refs", Op::Read),
    (REPO, "MakeRef", Op::Write),
    (REPO, "MoveRef", Op::Write),
    (REPO, "SetRefRules", Op::Admin),
    (REPO, "Tag", Op::Read),
    (REPO, "Tags", Op::Read),
    (REPO, "TagChangesets", Op::Read),
    (REPO, "MakeTag", Op::Write),
    (REPO, "DeclareSource", Op::Write),
    (REPO, "Declaration", Op::Read),
    (REPO, "MapIds", Op::Write),
    (REPO, "MappedIds", Op::Read),
    (REPO, "FindMappedIds", Op::Read),
    (REPO, "Changesets", Op::Read),
    (REPO, "Entry", Op::Read),
    (REPO, "ListDir", Op::Read),
    (REPO, "RootTree", Op::Read),
    (REPO, "GitTree", Op::Read),
    (REPO, "ListTree", Op::Read),
    (REPO, "FindChangesets", Op::Read),
    (REPO, "History", Op::Read),
    (REPO, "IsAncestor", Op::Read),
    (REPO, "MergeBases", Op::Read),
    (REPO, "FirstParentAncestor", Op::Read),
    (REPO, "FileChanges", Op::Read),
    (REPO, "ChangedFiles", Op::Read),
    (REPO, "Land", Op::Write),
    (REPO, "CommitFiles", Op::Write),
    (REPO, "Revert", Op::Write),
    (REPO, "Graft", Op::Write),
    (REPO, "Amend", Op::Write),
    (REPO, "ChangeVersions", Op::Read),
    (REPO, "Sync", Op::Write),
    (REPO, "ReadConflict", Op::Read),
    (REPO, "Conflicts", Op::Read),
    (VIEW, "Changesets", Op::Read),
    (VIEW, "History", Op::Read),
    (VIEW, "Diff", Op::Read),
    (VIEW, "Resolve", Op::Read),
    (OBJECTS, "Get", Op::Read),
    (OBJECTS, "Expand", Op::Read),
    (OBJECTS, "Has", Op::Read),
    (OBJECTS, "Put", Op::Write),
    (WATCH, "WatchRefs", Op::Read),
    (WATCH, "WatchWorkspaces", Op::Read),
    (REGIONS, "List", Op::Read),
    (REGIONS, "Show", Op::Read),
    (REGIONS, "Set", Op::Admin),
    (REGIONS, "Remove", Op::Admin),
    (REGIONS, "Log", Op::Admin),
    (ATTEST, "Attest", Op::Read),
    (ATTEST, "List", Op::Read),
    (ATTEST, "Revoke", Op::Read),
    (ATTEST, "Log", Op::Read),
    (ATTACH, "Set", Op::Write),
    (ATTACH, "Get", Op::Read),
    (ATTACH, "List", Op::Read),
    (ATTACH, "Remove", Op::Write),
    (ATTACH, "Redact", Op::Admin),
    (ATTACH, "Log", Op::Read),
    (ATTACH, "History", Op::Read),
];

/// The methods of the service of a repository that write a workspace, which only its owner
/// or a token that administers the repository may call on it, if it has an owner. An
/// undeletion is not one: the workspace it brings back keeps its owner, who alone writes it
/// then, so any writer of the repository may bring it back.
pub const OWNED: &[&str] = &[
    "CreateChangesets",
    "RestoreWorkspace",
    "DeleteWorkspace",
    "SetWorkspaceOnto",
    "SetWorkspaceExpiry",
    "Land",
    "CommitFiles",
    "Revert",
    "Graft",
    "Amend",
    "Sync",
];

/// Whether the token of a call administers the repository it names: what a guard leaves in
/// the extensions of a call of a method of [`OWNED`], of a revocation of an attestation,
/// and of a set or a removal of an attachment.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Administers(pub(crate) bool);

/// Whether the token of a call writes the repository it names: what a guard leaves in the
/// extensions of a call that makes an attestation (`Attest` of the service of
/// attestations), whose attestation records it
/// ([`Attestation::writer`](urd_engine::Attestation::writer)): only a writer's approval
/// counts toward a ref's rule of approvals. A resolver hands it to the repository it gives
/// the call ([`Resolve::resolve_for`](crate::Resolve::resolve_for)), as an engine's
/// [`writing`](urd_engine::Engine::writing).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Writes(pub bool);

/// What the method `method` of the service `service` needs, as [`CLASSES`] says; `None`
/// for a method it does not class.
pub fn class(service: &str, method: &str) -> Option<Op> {
    CLASSES
        .iter()
        .find(|(s, m, _)| *s == service && *m == method)
        .map(|(_, _, op)| *op)
}

/// What a guard checks each call against.
#[derive(Clone, Copy, Debug)]
enum Scope {
    /// The repository the call names, and what its method needs as [`CLASSES`] says.
    Repositories,
    /// The server itself, and this operation, for every method.
    Server(Op),
}

/// Whether a repository is public: read by any caller, with a token or not. It is given
/// the repository's name, or `id:` and its id for a repository the server found
/// ([`Found`]).
pub type Public = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// A mark a server leaves in the extensions of a call before its interceptors, which the
/// [`Guard`] sets as it lets the call through: its token reads the repository (each
/// operation allows reading), or it is a read of a public repository by anyone. A call the
/// guard refuses leaves it unset.
#[derive(Clone, Debug, Default)]
pub struct Passed(Arc<AtomicBool>);

impl Passed {
    /// Whether the guard let the call through.
    #[must_use]
    pub fn is_set(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }

    /// Marks the call of `head` as let through, if its server left a mark to set.
    fn set_in(head: &RequestHead<'_>) {
        if let Some(passed) = head.extensions().get::<Self>() {
            passed.0.store(true, Ordering::Release);
        }
    }
}

/// The interceptor that checks the token of each call, before its body is read.
pub struct Guard<E: Env> {
    env: E,
    verifier: Arc<Verifier>,
    scope: Scope,
    /// Which repositories are public; none if absent.
    public: Option<Public>,
}

impl<E: Env> std::fmt::Debug for Guard<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Guard")
            .field("verifier", &self.verifier)
            .field("scope", &self.scope)
            .finish_non_exhaustive()
    }
}

impl<E: Env> Guard<E> {
    /// The guard of the service of repositories: each call is checked against the
    /// repository its URL names, and what its method needs as [`CLASSES`] says. The time
    /// comes from `env`.
    pub fn repositories(env: E, verifier: Arc<Verifier>) -> Self {
        Self {
            env,
            verifier,
            scope: Scope::Repositories,
            public: None,
        }
    }

    /// The same guard, which lets any caller read the repositories `public` says are
    /// public, with a token or without one, as no one.
    #[must_use]
    pub fn with_public(mut self, public: Public) -> Self {
        self.public = Some(public);
        self
    }

    /// The guard of a service of the server itself, such as one that makes repositories:
    /// each of its calls needs `op` of every repository.
    pub fn server(env: E, verifier: Arc<Verifier>, op: Op) -> Self {
        Self {
            env,
            verifier,
            scope: Scope::Server(op),
            public: None,
        }
    }
}

/// What a call is checked for: its call, and what of it the handler needs to know.
struct Asked<'a> {
    call: Call<'a>,
    /// Whether the handler needs to know if the token administers the repository.
    owned: bool,
    /// Whether the handler needs to know if the token writes the repository.
    attests: bool,
    /// Whether it records who calls ([`SIGNED`]).
    signed: bool,
}

/// The refusal of a call with no token.
const NO_TOKEN: &str =
    "the call carries no token: send one in a header `Authorization: Bearer <token>`";

/// The answer to a call on the repository `repo` that the caller may not read: that of a
/// repository that is not there, as a server answers it.
fn not_found(repo: &str) -> ConnectError {
    ConnectError::not_found(format!("no repository named {repo:?}"))
}

/// The caller of a read of a public repository by no one: a token that does not read it,
/// or none.
fn no_one() -> urd_auth::Caller {
    urd_auth::Caller {
        user: String::new(),
        token: String::new(),
        by: None,
    }
}

impl<E: Env> Guard<E> {
    /// What the call of `head` needs.
    fn asked<'a>(&self, head: &'a RequestHead<'_>) -> Result<Asked<'a>, ConnectError> {
        if let Scope::Server(op) = self.scope {
            let call = Call {
                target: Target::Server,
                op,
            };
            return Ok(Asked {
                call,
                owned: false,
                attests: false,
                signed: false,
            });
        }
        let (service, method) = head
            .path()
            .trim_start_matches('/')
            .split_once('/')
            .unwrap_or_default();
        let op = class(service, method).ok_or_else(|| {
            ConnectError::permission_denied(format!(
                "no token allows {service}/{method}, which has no class"
            ))
        })?;
        let repo = head
            .extensions()
            .get::<RepoName>()
            .map_or("", |name| name.0.as_str());
        let target = match head.extensions().get::<Found>() {
            Some(found) => Target::Known {
                name: repo,
                id: &found.id,
            },
            None => Target::Repo(repo),
        };
        Ok(Asked {
            call: Call { target, op },
            owned: (service == REPO && OWNED.contains(&method))
                || (service == ATTEST && ATTEST_ADMINISTERED.contains(&method))
                || (service == ATTACH && ATTACH_ADMINISTERED.contains(&method)),
            attests: service == ATTEST && method == "Attest",
            signed: SIGNED.contains(&(service, method)),
        })
    }

    /// Whether the repository `target` is public, and its name; `None` for the server.
    fn public<'a>(&self, target: Target<'a>) -> Option<(bool, &'a str)> {
        let (repo, key) = match target {
            Target::Repo(repo) => (repo, repo.to_owned()),
            Target::Known { name, id } => (name, format!("{}{id}", urd_auth::ID_PREFIX)),
            Target::Server => return None,
        };
        let public = self.public.as_ref().is_some_and(|public| public(&key));
        Some((public, repo))
    }

    /// Whether the call `asked` is answered to anyone: it reads a public repository, and
    /// records nothing of who calls.
    fn public_read(&self, asked: &Asked<'_>) -> bool {
        asked.call.op == Op::Read
            && !asked.signed
            && self
                .public(asked.call.target)
                .is_some_and(|(public, _)| public)
    }

    /// The refusal of `call`, which the good token `token` does not allow for `why`:
    /// `permission_denied` if the token reads the repository, or it is public; otherwise
    /// the `not_found` of a repository that is not there.
    fn refusal(&self, token: &str, call: &Call<'_>, why: String) -> ConnectError {
        let Some((public, repo)) = self.public(call.target) else {
            return ConnectError::permission_denied(why);
        };
        let read = Call {
            op: Op::Read,
            ..*call
        };
        if public || self.verifier.check(token, &read, self.env.now()).is_ok() {
            ConnectError::permission_denied(why)
        } else {
            not_found(repo)
        }
    }
}

#[connectrpc::async_trait]
impl<E: Env> Interceptor for Guard<E> {
    async fn intercept_head(&self, head: &mut RequestHead<'_>) -> Result<(), ConnectError> {
        let token = bearer(head);
        let asked = self.asked(head)?;
        let (call, owned, attests) = (asked.call, asked.owned, asked.attests);
        let now = self.env.now();
        let (token, caller) =
            match token.map(|token| (token, self.verifier.check(token, &call, now))) {
                Some((token, Ok(caller))) => (token, caller),
                Some((_, Err(Refusal::Unauthenticated(why)))) => {
                    return Err(ConnectError::unauthenticated(why));
                }
                // As no one: a read, of a method that needs to know nothing more.
                _ if self.public_read(&asked) => {
                    head.extensions_mut().insert(no_one());
                    Passed::set_in(head);
                    return Ok(());
                }
                Some((token, Err(Refusal::Denied(why)))) => {
                    return Err(self.refusal(token, &call, why));
                }
                None => return Err(ConnectError::unauthenticated(NO_TOKEN)),
            };
        // What the token allows beyond the call.
        let allows = |op| {
            self.verifier
                .check(token, &Call { op, ..call }, now)
                .is_ok()
        };
        let writes = attests.then(|| Writes(allows(Op::Write)));
        let administers = owned.then(|| Administers(allows(Op::Admin)));
        if let Some(writes) = writes {
            head.extensions_mut().insert(writes);
        }
        if let Some(administers) = administers {
            head.extensions_mut().insert(administers);
        }
        head.extensions_mut().insert(caller);
        Passed::set_in(head);
        Ok(())
    }
}

/// The token of the header `Authorization: Bearer <token>` of `head`, if it has one.
fn bearer<'a>(head: &RequestHead<'a>) -> Option<&'a str> {
    let value = head.header(AUTHORIZATION)?.to_str().ok()?.trim();
    let (scheme, token) = value.split_once(' ')?;
    let token = token.trim();
    (scheme.eq_ignore_ascii_case("bearer") && !token.is_empty()).then_some(token)
}
