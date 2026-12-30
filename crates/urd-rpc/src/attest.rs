//! The service of the attestations, `urd.attest.v1.Attestations`: the attestation calls of a
//! repository's interface ([`RepoApi::attest`] and the rest), served beside its service, by
//! the same router and handlers, and asked by [`RemoteClient`](crate::RemoteClient).
//!
//! Every call reads, as [`CLASSES`](crate::CLASSES) says: whoever reads a repository may say
//! what they think of its changes. The author of an attestation is the user the repository
//! acts for, which a server whose repository acts for the caller
//! ([`Resolve::resolve_for`](crate::Resolve::resolve_for)) sets from the token: no request
//! names it. A revocation names the author of the attestation it revokes; a caller whose
//! token names another user, and does not administer the repository, is refused it here,
//! before the repository is asked, as a workspace is refused to one who does not own it.

use std::future::Future;

use connectrpc::{ConnectError, RequestContext, Response, ServiceRequest, ServiceResult};
use urd_engine::{
    About, Attestation, AttestationKind, AttestationLogEntry, AttestationLogPage,
    AttestationRefusal, Attestations, Error, Refusal, RepoApi, Revoked, Subject,
};
use urd_proto::attest::v1 as pa;
use urd_types::agent::Agent;
use urd_types::id::{ChangesetId, PatchId, TreeId};

use crate::auth::Administers;
use crate::client::RemoteClient;
use crate::errors::{malformed, to_connect};
use crate::server::{Handlers, Resolve};
use crate::wire::{self, Bad, Read, size};

/// The trait of the service, one method per call, each handed to the function of the same
/// name in [`calls`] with who the caller is.
macro_rules! handlers {
    ($($method:ident: $request:ident => $response:ident,)*) => {
        #[allow(refining_impl_trait, reason = "each answer is of the call's own message")]
        impl<R: Resolve> pa::Attestations for Handlers<R> {
            $(
                fn $method(
                    &self,
                    ctx: RequestContext,
                    request: ServiceRequest<'_, pa::$request>,
                ) -> impl Future<Output = ServiceResult<pa::$response>> + Send {
                    let request = request.to_owned_message();
                    async move {
                        let repo = self.repo(&ctx)?;
                        let who = Who::of(&ctx);
                        Response::ok(calls::$method(&*repo, &who, request).await?)
                    }
                }
            )*
        }
    };
}

handlers! {
    attest: AttestRequest => AttestResponse,
    list: ListRequest => ListResponse,
    revoke: RevokeRequest => RevokeResponse,
    log: LogRequest => LogResponse,
}

/// Who a call is from, as the guard left it.
struct Who {
    /// The user its token names; `None` on a server that checks no token, where the
    /// repository itself says who it acts for.
    user: Option<String>,
    /// Whether its token administers the repository: the guard says so for a revocation.
    admin: bool,
}

impl Who {
    /// The caller of the call of `ctx`.
    fn of(ctx: &RequestContext) -> Self {
        let user = ctx
            .extensions()
            .get::<urd_auth::Caller>()
            .map(|caller| caller.user.clone());
        let admin = ctx
            .extensions()
            .get::<Administers>()
            .is_some_and(|administers| administers.0);
        Self { user, admin }
    }

    /// Whether this caller may revoke an attestation by `by`: its author, an admin, or any
    /// caller of a server that checks no token.
    fn revokes(&self, by: &str) -> bool {
        self.admin || self.user.as_deref().is_none_or(|user| user == by)
    }
}

/// Each call: its request read, the repository asked, its answer written.
mod calls {
    use super::{
        Bad, ConnectError, Error, RepoApi, Who, about, agent, attestation_message, entry_message,
        kind, refusal, size, to_connect, wire,
    };
    use urd_engine::AttestationRefusal;
    use urd_proto::attest::v1 as pa;

    /// What a call gives.
    type Answer<T> = Result<T, ConnectError>;

    /// What a failure of the repository answers.
    fn failed(error: &Error) -> ConnectError {
        to_connect(error)
    }

    pub(super) async fn attest<A: RepoApi>(
        repo: &A,
        _: &Who,
        request: pa::AttestRequest,
    ) -> Answer<pa::AttestResponse> {
        let kind = kind(&request.kind)?;
        let agent = agent(request.agent.as_option(), "agent")?;
        let agent = agent.as_ref();
        let made = match request.tree.as_deref() {
            Some(tree) => {
                repo.attest_tree(
                    wire::id(tree, "tree")?,
                    &kind,
                    request.note.as_deref(),
                    request.expires,
                    agent,
                )
                .await
            }
            None => {
                repo.attest(
                    wire::id(&request.changeset, "changeset")?,
                    about(request.about),
                    &kind,
                    request.note.as_deref(),
                    request.expires,
                    agent,
                )
                .await
            }
        }
        .map_err(|error| failed(&error))?;
        Ok(pa::AttestResponse {
            attestation: buffa::MessageField::some(attestation_message(&made)),
            ..Default::default()
        })
    }

    pub(super) async fn list<A: RepoApi>(
        repo: &A,
        _: &Who,
        request: pa::ListRequest,
    ) -> Answer<pa::ListResponse> {
        let of = wire::id(&request.changeset, "changeset")?;
        let listed = repo
            .attestations(of)
            .await
            .map_err(|error| failed(&error))?;
        Ok(pa::ListResponse {
            patch: wire::id_bytes(listed.patch),
            tree: wire::id_bytes(listed.tree),
            of_change: listed.of_change.iter().map(attestation_message).collect(),
            of_tree: listed.of_tree.iter().map(attestation_message).collect(),
            now: listed.now,
            ..Default::default()
        })
    }

    pub(super) async fn revoke<A: RepoApi>(
        repo: &A,
        who: &Who,
        request: pa::RevokeRequest,
    ) -> Answer<pa::RevokeResponse> {
        let tree = request
            .tree
            .as_deref()
            .map(|tree| wire::id(tree, "tree"))
            .transpose()?;
        let of = match tree {
            Some(_) => None,
            None => Some(wire::id(&request.changeset, "changeset")?),
        };
        let kind = kind(&request.kind)?;
        if request.by.is_empty() {
            return Err(Bad::missing("by").into());
        }
        if !who.revokes(&request.by) {
            return Err(failed(&refusal(AttestationRefusal::NotAuthor {
                by: request.by,
            })));
        }
        let agent = agent(request.agent.as_option(), "agent")?;
        let agent = agent.as_ref();
        let revoked = match (tree, of) {
            (Some(tree), _) => repo.revoke_tree(tree, &kind, &request.by, agent).await,
            (None, Some(of)) => {
                repo.revoke(of, about(request.about), &kind, &request.by, agent)
                    .await
            }
            (None, None) => return Err(Bad::missing("changeset").into()),
        }
        .map_err(|error| failed(&error))?;
        Ok(pa::RevokeResponse {
            attestation: buffa::MessageField::some(attestation_message(&revoked)),
            ..Default::default()
        })
    }

    pub(super) async fn log<A: RepoApi>(
        repo: &A,
        _: &Who,
        request: pa::LogRequest,
    ) -> Answer<pa::LogResponse> {
        let page = repo
            .attestation_log(request.after, size(request.limit))
            .await
            .map_err(|error| failed(&error))?;
        Ok(pa::LogResponse {
            entries: page.entries.iter().map(entry_message).collect(),
            more: page.more,
            ..Default::default()
        })
    }
}

/// The refusal `why`.
fn refusal(why: AttestationRefusal) -> Error {
    Error::Refused(Refusal::Attestation(why))
}

/// A kind, from the wire.
fn kind(text: &str) -> Read<AttestationKind> {
    AttestationKind::new(text).map_err(|error| Bad::new("kind", error.to_string()))
}

/// Which subject a request names, from the wire: a value this version does not know, of a
/// later client, is the change, the default.
fn about(value: buffa::EnumValue<pa::About>) -> About {
    match value {
        buffa::EnumValue::Known(pa::About::ABOUT_TREE) => About::Tree,
        buffa::EnumValue::Known(pa::About::ABOUT_CHANGE) | buffa::EnumValue::Unknown(_) => {
            About::Change
        }
    }
}

/// Which subject a request names, for the wire.
fn about_message(about: About) -> buffa::EnumValue<pa::About> {
    buffa::EnumValue::Known(match about {
        About::Change => pa::About::ABOUT_CHANGE,
        About::Tree => pa::About::ABOUT_TREE,
    })
}

/// An attestation, for the wire.
fn attestation_message(attestation: &Attestation) -> pa::Attestation {
    let (about, hash) = match attestation.subject {
        Subject::Change(patch) => (About::Change, patch.hash()),
        Subject::Tree(tree) => (About::Tree, tree.hash()),
    };
    pa::Attestation {
        about: about_message(about),
        subject: wire::hash_bytes(hash),
        kind: attestation.kind.as_str().to_owned(),
        by: attestation.by.clone(),
        made: attestation.made,
        expires: attestation.expires,
        note: attestation.note.clone(),
        revoked_by: attestation
            .revoked
            .as_ref()
            .map(|revoked| revoked.by.clone()),
        revoked_at: attestation.revoked.as_ref().map(|revoked| revoked.millis),
        writer: attestation.writer,
        agent: attestation
            .agent
            .as_ref()
            .map_or_else(buffa::MessageField::none, |agent| {
                buffa::MessageField::some(agent_message(agent))
            }),
        ..Default::default()
    }
}

/// An agent, for the wire of attestations.
fn agent_message(agent: &Agent) -> pa::Agent {
    pa::Agent {
        model: agent.model.as_str().to_owned(),
        id: agent.id.as_ref().map(|id| id.as_str().to_owned()),
        program: agent
            .program
            .as_ref()
            .map(|program| program.as_str().to_owned()),
        ..Default::default()
    }
}

/// The agent of the field `what`, from the wire of attestations: none if absent.
fn agent(message: Option<&pa::Agent>, what: &'static str) -> Read<Option<Agent>> {
    message
        .map(|agent| {
            wire::agent_of(
                &agent.model,
                agent.id.as_deref(),
                agent.program.as_deref(),
                what,
            )
        })
        .transpose()
}

/// The field of an agent of a request, if there is one.
fn agent_field<P>(agent: Option<&Agent>) -> buffa::MessageField<pa::Agent, P>
where
    P: Default + buffa::ProtoBox<pa::Agent>,
{
    agent.map_or_else(buffa::MessageField::none, |agent| {
        buffa::MessageField::some(agent_message(agent))
    })
}

/// An attestation, from the wire: of a subject this version knows, by a user, revoked by one
/// at a time or not at all, with a note that is not empty.
fn attestation(message: &pa::Attestation) -> Read<Attestation> {
    let hash = wire::hash(&message.subject, "subject")?;
    let subject = match message.about {
        buffa::EnumValue::Known(pa::About::ABOUT_CHANGE) => {
            Subject::Change(PatchId::from_hash(hash))
        }
        buffa::EnumValue::Known(pa::About::ABOUT_TREE) => Subject::Tree(TreeId::from_hash(hash)),
        buffa::EnumValue::Unknown(_) => {
            return Err(Bad::new("about", "a subject this version does not know"));
        }
    };
    if !urd_engine::is_user_name(&message.by) {
        return Err(Bad::new("by", "a user's name"));
    }
    if message.note.as_deref() == Some("") {
        return Err(Bad::new("note", "a note is absent or not empty"));
    }
    let revoked = match (&message.revoked_by, message.revoked_at) {
        (None, None) => None,
        (Some(by), Some(millis)) if urd_engine::is_user_name(by) => Some(Revoked {
            by: by.clone(),
            millis,
        }),
        _ => {
            return Err(Bad::new(
                "revoked_by",
                "a revocation names a user and a time, both or neither",
            ));
        }
    };
    Ok(Attestation {
        subject,
        kind: kind(&message.kind)?,
        by: message.by.clone(),
        made: message.made,
        expires: message.expires,
        note: message.note.clone(),
        revoked,
        writer: message.writer,
        agent: agent(message.agent.as_option(), "agent")?,
    })
}

/// The attestation of an answer, which must hold one.
fn held<P: buffa::ProtoBox<pa::Attestation>>(
    field: &buffa::MessageField<pa::Attestation, P>,
) -> Read<Attestation> {
    attestation(
        field
            .as_option()
            .ok_or_else(|| Bad::missing("attestation"))?,
    )
}

/// An entry of the log, for the wire.
fn entry_message(entry: &AttestationLogEntry) -> pa::LogEntry {
    pa::LogEntry {
        sequence: entry.sequence,
        attestation: buffa::MessageField::some(attestation_message(&entry.attestation)),
        ..Default::default()
    }
}

/// The attestations of a changeset, from the wire: each of the subject the answer names.
fn attestations(message: &pa::ListResponse) -> Read<Attestations> {
    let patch = wire::id(&message.patch, "patch")?;
    let tree = wire::id(&message.tree, "tree")?;
    let of = |messages: &[pa::Attestation], subject: Subject, field| {
        messages
            .iter()
            .map(|message| {
                let read = attestation(message)?;
                if read.subject == subject {
                    Ok(read)
                } else {
                    Err(Bad::new(field, "an attestation of another subject"))
                }
            })
            .collect::<Read<Vec<_>>>()
    };
    Ok(Attestations {
        patch,
        tree,
        of_change: of(&message.of_change, Subject::Change(patch), "of_change")?,
        of_tree: of(&message.of_tree, Subject::Tree(tree), "of_tree")?,
        now: message.now,
    })
}

/// What reading an answer gives: an answer that does not read is a failure of transport.
fn answer<T>(read: Read<T>) -> Result<T, Error> {
    read.map_err(|bad| malformed(&bad))
}

impl RemoteClient {
    /// The client of the service of attestations, over this client's connection.
    fn attest_client(&self) -> pa::AttestationsClient<connectrpc::client::SharedHttp2Connection> {
        pa::AttestationsClient::new(self.connection(), self.config())
    }

    /// [`RepoApi::attest`], asked of the server.
    pub(crate) async fn attest_remotely(
        &self,
        of: ChangesetId,
        about: About,
        kind: &AttestationKind,
        (note, expires): (Option<&str>, Option<i64>),
        agent: Option<&Agent>,
    ) -> Result<Attestation, Error> {
        let request = pa::AttestRequest {
            changeset: wire::id_bytes(of),
            about: about_message(about),
            kind: kind.as_str().to_owned(),
            note: note.map(str::to_owned),
            expires,
            agent: agent_field(agent),
            ..Default::default()
        };
        let client = self.attest_client();
        let answer = self
            .call(client.attest_with_options(request, self.options()))
            .await?
            .into_owned();
        self::answer(held(&answer.attestation))
    }

    /// [`RepoApi::attest_tree`], asked of the server.
    pub(crate) async fn attest_tree_remotely(
        &self,
        tree: TreeId,
        kind: &AttestationKind,
        (note, expires): (Option<&str>, Option<i64>),
        agent: Option<&Agent>,
    ) -> Result<Attestation, Error> {
        let request = pa::AttestRequest {
            tree: Some(wire::id_bytes(tree)),
            about: about_message(About::Tree),
            kind: kind.as_str().to_owned(),
            note: note.map(str::to_owned),
            expires,
            agent: agent_field(agent),
            ..Default::default()
        };
        let client = self.attest_client();
        let answer = self
            .call(client.attest_with_options(request, self.options()))
            .await?
            .into_owned();
        self::answer(held(&answer.attestation))
    }

    /// [`RepoApi::revoke_tree`], asked of the server.
    pub(crate) async fn revoke_tree_remotely(
        &self,
        tree: TreeId,
        kind: &AttestationKind,
        by: &str,
        agent: Option<&Agent>,
    ) -> Result<Attestation, Error> {
        let request = pa::RevokeRequest {
            tree: Some(wire::id_bytes(tree)),
            about: about_message(About::Tree),
            kind: kind.as_str().to_owned(),
            by: by.to_owned(),
            agent: agent_field(agent),
            ..Default::default()
        };
        let client = self.attest_client();
        let answer = self
            .call(client.revoke_with_options(request, self.options()))
            .await?
            .into_owned();
        self::answer(held(&answer.attestation))
    }

    /// [`RepoApi::attestations`], asked of the server.
    pub(crate) async fn attestations_remotely(
        &self,
        of: ChangesetId,
    ) -> Result<Attestations, Error> {
        let request = pa::ListRequest {
            changeset: wire::id_bytes(of),
            ..Default::default()
        };
        let client = self.attest_client();
        let answer = self
            .call(client.list_with_options(request, self.options()))
            .await?
            .into_owned();
        self::answer(attestations(&answer))
    }

    /// [`RepoApi::revoke`], asked of the server.
    pub(crate) async fn revoke_remotely(
        &self,
        of: ChangesetId,
        about: About,
        kind: &AttestationKind,
        by: &str,
        agent: Option<&Agent>,
    ) -> Result<Attestation, Error> {
        let request = pa::RevokeRequest {
            changeset: wire::id_bytes(of),
            about: about_message(about),
            kind: kind.as_str().to_owned(),
            by: by.to_owned(),
            agent: agent_field(agent),
            ..Default::default()
        };
        let client = self.attest_client();
        let answer = self
            .call(client.revoke_with_options(request, self.options()))
            .await?
            .into_owned();
        self::answer(held(&answer.attestation))
    }

    /// [`RepoApi::attestation_log`], asked of the server.
    pub(crate) async fn attestation_log_remotely(
        &self,
        after: Option<u64>,
        limit: usize,
    ) -> Result<AttestationLogPage, Error> {
        let request = pa::LogRequest {
            after,
            limit: wire::count(limit),
            ..Default::default()
        };
        let client = self.attest_client();
        let answer = self
            .call(client.log_with_options(request, self.options()))
            .await?
            .into_owned();
        let entries = answer
            .entries
            .iter()
            .map(|entry| {
                Ok(AttestationLogEntry {
                    sequence: entry.sequence,
                    attestation: held(&entry.attestation)?,
                })
            })
            .collect::<Read<Vec<_>>>();
        Ok(AttestationLogPage {
            entries: self::answer(entries)?,
            more: answer.more,
        })
    }
}
