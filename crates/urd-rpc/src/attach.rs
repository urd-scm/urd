//! The service of the attachments, `urd.attach.v1.Attachments`: the attachment calls of a
//! repository's interface ([`RepoApi::set_attachment`] and the rest), served beside its
//! service, by the same router and handlers, and asked by
//! [`RemoteClient`](crate::RemoteClient).
//!
//! Reading needs to read the repository, as [`CLASSES`](crate::CLASSES) says. A set or a
//! removal needs to write it, and then to write its subject: the guard checks the token for
//! administration too, and the handler refuses here, before the repository is asked, an
//! attachment of the repository to a caller who does not administer it
//! ([`AttachmentRefusal::NotAdmin`]), and one of a workspace to a caller who neither owns it
//! nor administers the repository ([`Refusal::NotOwner`]), as a workspace is refused to one
//! who does not own it. An attachment of a change needs no more than the write. A redaction
//! needs to administer the repository. The author of a write is the user the repository
//! acts for, which a server whose repository acts for the caller
//! ([`Resolve::resolve_for`](crate::Resolve::resolve_for)) sets from the token: no request
//! names it.
//!
//! The history of an attachment and its old versions came after the rest. A client asks
//! them of a server of an earlier version, which does not know them, and reads its answer
//! as [`AttachmentRefusal::NotKept`]: the history with a method that server answers
//! `unimplemented`, or refuses as one it has no class for; an old version with a field it
//! does not read, and answers with the attachment as it is now, if it is there, which is
//! the version asked for or not.

use std::future::Future;

use connectrpc::{
    ConnectError, ErrorCode, RequestContext, Response, ServiceRequest, ServiceResult,
};
use urd_engine::{
    AttachSubject, Attachment, AttachmentAction, AttachmentHistoryPage, AttachmentKind,
    AttachmentLogEntry, AttachmentLogPage, AttachmentName, AttachmentRefusal, AttachmentVersion,
    Error, KeptBy, LoggedAttachment, Redacted, RedactedContent, Redaction, Refusal, RepoApi,
};
use urd_proto::attach::v1 as pt;
use urd_types::id::{ChangeId, ContentId};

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
        impl<R: Resolve> pt::Attachments for Handlers<R> {
            $(
                fn $method(
                    &self,
                    ctx: RequestContext,
                    request: ServiceRequest<'_, pt::$request>,
                ) -> impl Future<Output = ServiceResult<pt::$response>> + Send {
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
    set: SetRequest => SetResponse,
    get: GetRequest => GetResponse,
    list: ListRequest => ListResponse,
    remove: RemoveRequest => RemoveResponse,
    redact: RedactRequest => RedactResponse,
    log: LogRequest => LogResponse,
    history: HistoryRequest => HistoryResponse,
}

/// Who a call is from, as the guard left it.
struct Who {
    /// The user its token names; `None` on a server that checks no token, where every
    /// caller writes every subject.
    user: Option<String>,
    /// Whether its token administers the repository: the guard says so for a set and a
    /// removal.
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

    /// Refuses a write of the attachments of `subject` by this caller, unless it may write
    /// them: any caller of a server that checks no token, an admin, the owner of a
    /// workspace or any writer of one without an owner, or of one not there (which the
    /// repository refuses itself), any writer of a change.
    async fn writes<A: RepoApi>(&self, repo: &A, subject: &AttachSubject) -> Answer<()> {
        let Some(user) = &self.user else {
            return Ok(());
        };
        if self.admin {
            return Ok(());
        }
        match subject {
            AttachSubject::Change(_) => Ok(()),
            AttachSubject::Repo => Err(to_connect(&refusal(AttachmentRefusal::NotAdmin))),
            AttachSubject::Workspace(name) => {
                let info = repo
                    .workspace_info(name)
                    .await
                    .map_err(|error| to_connect(&error))?;
                match info.and_then(|info| info.owner) {
                    Some(other) if other != *user => {
                        Err(to_connect(&Error::Refused(Refusal::NotOwner {
                            name: name.clone(),
                            owner: Some(other),
                        })))
                    }
                    _ => Ok(()),
                }
            }
        }
    }
}

/// What a call gives.
type Answer<T> = Result<T, ConnectError>;

/// Each call: its request read, the repository asked, its answer written.
mod calls {
    use super::{
        Answer, RepoApi, Who, attachment_message, entry_message, kind, name, redacted_message,
        subject, to_connect, version_message, wire,
    };
    use urd_proto::attach::v1 as pt;

    pub(super) async fn set<A: RepoApi>(
        repo: &A,
        who: &Who,
        request: pt::SetRequest,
    ) -> Answer<pt::SetResponse> {
        let subject = subject(request.subject.as_option())?;
        let kind = kind(&request.kind)?;
        let name = name(&request.name)?;
        let content = wire::id(&request.content, "content")?;
        who.writes(repo, &subject).await?;
        let set = repo
            .set_attachment(&subject, &kind, &name, content, request.expected)
            .await
            .map_err(|error| to_connect(&error))?;
        Ok(pt::SetResponse {
            attachment: buffa::MessageField::some(attachment_message(&set)),
            ..Default::default()
        })
    }

    pub(super) async fn get<A: RepoApi>(
        repo: &A,
        _: &Who,
        request: pt::GetRequest,
    ) -> Answer<pt::GetResponse> {
        let subject = subject(request.subject.as_option())?;
        let kind = kind(&request.kind)?;
        let name = name(&request.name)?;
        let found = match request.version {
            Some(version) => Some(
                repo.attachment_version(&subject, &kind, &name, version)
                    .await
                    .map_err(|error| to_connect(&error))?,
            ),
            None => repo
                .attachment(&subject, &kind, &name)
                .await
                .map_err(|error| to_connect(&error))?,
        };
        Ok(pt::GetResponse {
            attachment: found
                .as_ref()
                .map_or_else(buffa::MessageField::none, |found| {
                    buffa::MessageField::some(attachment_message(found))
                }),
            ..Default::default()
        })
    }

    pub(super) async fn list<A: RepoApi>(
        repo: &A,
        _: &Who,
        request: pt::ListRequest,
    ) -> Answer<pt::ListResponse> {
        let subject = subject(request.subject.as_option())?;
        let kind = request.kind.as_deref().map(kind).transpose()?;
        let listed = repo
            .attachments(&subject, kind.as_ref())
            .await
            .map_err(|error| to_connect(&error))?;
        Ok(pt::ListResponse {
            attachments: listed.iter().map(attachment_message).collect(),
            ..Default::default()
        })
    }

    pub(super) async fn remove<A: RepoApi>(
        repo: &A,
        who: &Who,
        request: pt::RemoveRequest,
    ) -> Answer<pt::RemoveResponse> {
        let subject = subject(request.subject.as_option())?;
        let kind = kind(&request.kind)?;
        let name = name(&request.name)?;
        who.writes(repo, &subject).await?;
        let removed = repo
            .remove_attachment(&subject, &kind, &name, request.expected)
            .await
            .map_err(|error| to_connect(&error))?;
        Ok(pt::RemoveResponse {
            attachment: buffa::MessageField::some(attachment_message(&removed)),
            ..Default::default()
        })
    }

    pub(super) async fn redact<A: RepoApi>(
        repo: &A,
        _: &Who,
        request: pt::RedactRequest,
    ) -> Answer<pt::RedactResponse> {
        let subject = subject(request.subject.as_option())?;
        let kind = kind(&request.kind)?;
        let name = name(&request.name)?;
        let redacted = repo
            .redact_attachment(&subject, &kind, &name, &request.reason)
            .await
            .map_err(|error| to_connect(&error))?;
        Ok(redacted_message(&redacted))
    }

    pub(super) async fn log<A: RepoApi>(
        repo: &A,
        _: &Who,
        request: pt::LogRequest,
    ) -> Answer<pt::LogResponse> {
        let page = repo
            .attachment_log(request.after, wire::size(request.limit))
            .await
            .map_err(|error| to_connect(&error))?;
        Ok(pt::LogResponse {
            entries: page.entries.iter().map(entry_message).collect(),
            more: page.more,
            ..Default::default()
        })
    }

    pub(super) async fn history<A: RepoApi>(
        repo: &A,
        _: &Who,
        request: pt::HistoryRequest,
    ) -> Answer<pt::HistoryResponse> {
        let subject = subject(request.subject.as_option())?;
        let kind = kind(&request.kind)?;
        let name = name(&request.name)?;
        let page = repo
            .attachment_history(
                &subject,
                &kind,
                &name,
                request.before,
                wire::size(request.limit),
            )
            .await
            .map_err(|error| to_connect(&error))?;
        Ok(pt::HistoryResponse {
            versions: page.versions.iter().map(version_message).collect(),
            more: page.more,
            ..Default::default()
        })
    }
}

/// The refusal `why`.
fn refusal(why: AttachmentRefusal) -> Error {
    Error::Refused(Refusal::Attachment(why))
}

/// A kind, from the wire.
fn kind(text: &str) -> Read<AttachmentKind> {
    AttachmentKind::new(text).map_err(|error| Bad::new("kind", error))
}

/// A name, from the wire.
fn name(text: &str) -> Read<AttachmentName> {
    AttachmentName::new(text).map_err(|error| Bad::new("name", error))
}

/// A subject, from the wire: a message must hold one.
fn subject(message: Option<&pt::Subject>) -> Read<AttachSubject> {
    use pt::subject::Subject as S;
    match message.and_then(|message| message.subject.as_ref()) {
        None => Err(Bad::missing("subject")),
        Some(S::Repo(_)) => Ok(AttachSubject::Repo),
        Some(S::Workspace(name)) => wire::workspace_name(name).map(AttachSubject::Workspace),
        Some(S::Change(bytes)) => <[u8; ChangeId::LEN]>::try_from(bytes.as_slice())
            .map(|bytes| AttachSubject::Change(ChangeId::from_bytes(bytes)))
            .map_err(|_| {
                Bad::new(
                    "change",
                    format!(
                        "a change id of {} bytes, not {}",
                        ChangeId::LEN,
                        bytes.len()
                    ),
                )
            }),
    }
}

/// A subject, for the wire.
fn subject_message(subject: &AttachSubject) -> pt::Subject {
    use pt::subject::Subject as S;
    let subject = match subject {
        AttachSubject::Repo => S::Repo(Box::default()),
        AttachSubject::Workspace(name) => S::Workspace(name.as_str().to_owned()),
        AttachSubject::Change(change) => S::Change(change.as_bytes().to_vec()),
    };
    pt::Subject {
        subject: Some(subject),
        ..Default::default()
    }
}

/// An attachment, for the wire.
fn attachment_message(attachment: &Attachment) -> pt::Attachment {
    pt::Attachment {
        subject: buffa::MessageField::some(subject_message(&attachment.subject)),
        kind: attachment.kind.as_str().to_owned(),
        name: attachment.name.as_str().to_owned(),
        content: wire::id_bytes(attachment.content),
        size: attachment.size,
        version: attachment.version,
        by: attachment.by.clone(),
        millis: attachment.millis,
        ..Default::default()
    }
}

/// An attachment, from the wire: by a user, with contents named by their id.
fn attachment(message: &pt::Attachment) -> Read<Attachment> {
    if !urd_engine::is_user_name(&message.by) {
        return Err(Bad::new("by", "a user's name"));
    }
    Ok(Attachment {
        subject: subject(message.subject.as_option())?,
        kind: kind(&message.kind)?,
        name: name(&message.name)?,
        content: wire::id(&message.content, "content")?,
        size: message.size,
        version: message.version,
        by: message.by.clone(),
        millis: message.millis,
    })
}

/// The attachment of an answer, which must hold one.
fn held<P: buffa::ProtoBox<pt::Attachment>>(
    field: &buffa::MessageField<pt::Attachment, P>,
) -> Read<Attachment> {
    attachment(
        field
            .as_option()
            .ok_or_else(|| Bad::missing("attachment"))?,
    )
}

/// An action, for the wire.
fn action_message(action: AttachmentAction) -> buffa::EnumValue<pt::Action> {
    buffa::EnumValue::Known(match action {
        AttachmentAction::Set => pt::Action::ACTION_SET,
        AttachmentAction::Removed => pt::Action::ACTION_REMOVED,
        AttachmentAction::WentWithWorkspace => pt::Action::ACTION_WENT_WITH_WORKSPACE,
        AttachmentAction::Redacted => pt::Action::ACTION_REDACTED,
    })
}

/// An action, from the wire: one this version does not know is refused.
fn action(value: buffa::EnumValue<pt::Action>) -> Read<AttachmentAction> {
    match value {
        buffa::EnumValue::Known(pt::Action::ACTION_SET) => Ok(AttachmentAction::Set),
        buffa::EnumValue::Known(pt::Action::ACTION_REMOVED) => Ok(AttachmentAction::Removed),
        buffa::EnumValue::Known(pt::Action::ACTION_WENT_WITH_WORKSPACE) => {
            Ok(AttachmentAction::WentWithWorkspace)
        }
        buffa::EnumValue::Known(pt::Action::ACTION_REDACTED) => Ok(AttachmentAction::Redacted),
        buffa::EnumValue::Unknown(_) => {
            Err(Bad::new("action", "an action this version does not know"))
        }
    }
}

/// An entry of the log, for the wire.
fn entry_message(entry: &AttachmentLogEntry) -> pt::LogEntry {
    pt::LogEntry {
        sequence: entry.sequence,
        action: action_message(entry.action),
        subject: buffa::MessageField::some(subject_message(&entry.subject)),
        by: entry.by.clone(),
        millis: entry.millis,
        attachments: entry
            .attachments
            .iter()
            .map(|item| pt::LoggedAttachment {
                kind: item.kind.as_str().to_owned(),
                name: item.name.as_str().to_owned(),
                content: item.content.map(wire::id_bytes),
                redaction: redaction_message(item.redaction.as_ref()),
                version: item.version,
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}

/// A redaction, for the wire: absent for none.
fn redaction_message(
    redaction: Option<&Redaction>,
) -> buffa::MessageField<pt::Redaction, buffa::Inline<pt::Redaction>> {
    redaction.map_or_else(buffa::MessageField::none, |redaction| {
        buffa::MessageField::some(pt::Redaction {
            by: redaction.by.clone(),
            millis: redaction.millis,
            reason: redaction.reason.clone(),
            ..Default::default()
        })
    })
}

/// A redaction, from the wire: by a user.
fn redaction(message: &pt::Redaction) -> Read<Redaction> {
    if urd_engine::is_user_name(&message.by) {
        Ok(Redaction {
            by: message.by.clone(),
            millis: message.millis,
            reason: message.reason.clone(),
        })
    } else {
        Err(Bad::new("redaction", "a redaction by a user"))
    }
}

/// An entry of the log, from the wire. The version of each attachment is the entry's
/// sequence; a server of an earlier version leaves it out.
fn entry(message: &pt::LogEntry) -> Read<AttachmentLogEntry> {
    if message
        .by
        .as_deref()
        .is_some_and(|by| !urd_engine::is_user_name(by))
    {
        return Err(Bad::new("by", "a user's name"));
    }
    let attachments = message
        .attachments
        .iter()
        .map(|item| {
            if item.version != 0 && item.version != message.sequence {
                return Err(Bad::new("version", "the sequence of its entry"));
            }
            Ok(LoggedAttachment {
                kind: kind(&item.kind)?,
                name: name(&item.name)?,
                version: message.sequence,
                content: item
                    .content
                    .as_deref()
                    .map(|bytes| wire::id(bytes, "content"))
                    .transpose()?,
                redaction: item.redaction.as_option().map(redaction).transpose()?,
            })
        })
        .collect::<Read<Vec<_>>>()?;
    Ok(AttachmentLogEntry {
        sequence: message.sequence,
        action: action(message.action)?,
        subject: subject(message.subject.as_option())?,
        by: message.by.clone(),
        millis: message.millis,
        attachments,
    })
}

/// A version of an attachment, for the wire.
fn version_message(version: &AttachmentVersion) -> pt::AttachmentVersion {
    pt::AttachmentVersion {
        version: version.version,
        action: action_message(version.action),
        by: version.by.clone(),
        millis: version.millis,
        content: version.content.map(wire::id_bytes),
        size: version.size,
        redaction: redaction_message(version.redaction.as_ref()),
        ..Default::default()
    }
}

/// A version of an attachment, from the wire: by a user, with contents and their size, or
/// a redaction.
fn version(message: &pt::AttachmentVersion) -> Read<AttachmentVersion> {
    if !urd_engine::is_user_name(&message.by) {
        return Err(Bad::new("by", "a user's name"));
    }
    let content = message
        .content
        .as_deref()
        .map(|bytes| wire::id(bytes, "content"))
        .transpose()?;
    let redaction = message.redaction.as_option().map(redaction).transpose()?;
    if content.is_some() != message.size.is_some() || content.is_some() == redaction.is_some() {
        return Err(Bad::new(
            "content",
            "contents with their size and no redaction, or a redaction alone",
        ));
    }
    Ok(AttachmentVersion {
        version: message.version,
        action: action(message.action)?,
        by: message.by.clone(),
        millis: message.millis,
        content,
        size: message.size,
        redaction,
    })
}

/// Whether `error` is what a server of an earlier version answers a call of a method it
/// does not know: `unimplemented`, with no repository's error, from its service; or, from
/// its guard of tokens, `permission_denied` for a method it has no class for.
fn unknown_method(error: &ConnectError) -> bool {
    let detail = error
        .details
        .iter()
        .any(|detail| detail.type_url.rsplit('/').next() == Some(urd_proto::ERROR_DETAIL));
    !detail
        && match error.code {
            ErrorCode::Unimplemented => true,
            ErrorCode::PermissionDenied => error
                .message
                .as_deref()
                .is_some_and(|message| message.ends_with("which has no class")),
            _ => false,
        }
}

/// What a redaction did, for the wire.
fn redacted_message(redacted: &Redacted) -> pt::RedactResponse {
    pt::RedactResponse {
        attachment: redacted
            .attachment
            .as_ref()
            .map_or_else(buffa::MessageField::none, |attachment| {
                buffa::MessageField::some(attachment_message(attachment))
            }),
        entries: wire::count(redacted.entries),
        contents: redacted
            .contents
            .iter()
            .map(|content| {
                let (fate, attachments) = match content.kept {
                    None => (pt::Fate::FATE_DELETED, 0),
                    Some(KeptBy::Attachments(count)) => (pt::Fate::FATE_KEPT_BY_ATTACHMENTS, count),
                    Some(KeptBy::Files) => (pt::Fate::FATE_KEPT_BY_FILES, 0),
                };
                pt::RedactedContent {
                    content: wire::id_bytes(content.content),
                    fate: buffa::EnumValue::Known(fate),
                    attachments,
                    ..Default::default()
                }
            })
            .collect(),
        ..Default::default()
    }
}

/// What a redaction did, from the wire.
fn redacted(message: &pt::RedactResponse) -> Read<Redacted> {
    let contents = message
        .contents
        .iter()
        .map(|content| {
            let kept = match content.fate {
                buffa::EnumValue::Known(pt::Fate::FATE_DELETED) => None,
                buffa::EnumValue::Known(pt::Fate::FATE_KEPT_BY_ATTACHMENTS) => {
                    Some(KeptBy::Attachments(content.attachments))
                }
                buffa::EnumValue::Known(pt::Fate::FATE_KEPT_BY_FILES) => Some(KeptBy::Files),
                buffa::EnumValue::Unknown(_) => {
                    return Err(Bad::new("fate", "a fate this version does not know"));
                }
            };
            Ok(RedactedContent {
                content: wire::id(&content.content, "content")?,
                kept,
            })
        })
        .collect::<Read<Vec<_>>>()?;
    Ok(Redacted {
        attachment: message.attachment.as_option().map(attachment).transpose()?,
        entries: size(message.entries),
        contents,
    })
}

/// What reading an answer gives: an answer that does not read is a failure of transport.
fn answer<T>(read: Read<T>) -> Result<T, Error> {
    read.map_err(|bad| malformed(&bad))
}

impl RemoteClient {
    /// The client of the service of attachments, over this client's connection.
    fn attach_client(&self) -> pt::AttachmentsClient<connectrpc::client::SharedHttp2Connection> {
        pt::AttachmentsClient::new(self.connection(), self.config())
    }

    /// [`RepoApi::set_attachment`], asked of the server.
    pub(crate) async fn set_attachment_remotely(
        &self,
        subject: &AttachSubject,
        kind: &AttachmentKind,
        name: &AttachmentName,
        content: ContentId,
        expected: Option<u64>,
    ) -> Result<Attachment, Error> {
        let request = pt::SetRequest {
            subject: buffa::MessageField::some(subject_message(subject)),
            kind: kind.as_str().to_owned(),
            name: name.as_str().to_owned(),
            content: wire::id_bytes(content),
            expected,
            ..Default::default()
        };
        let client = self.attach_client();
        let answer = self
            .call(client.set_with_options(request, self.options()))
            .await?
            .into_owned();
        self::answer(held(&answer.attachment))
    }

    /// [`RepoApi::attachment`], asked of the server.
    pub(crate) async fn attachment_remotely(
        &self,
        subject: &AttachSubject,
        kind: &AttachmentKind,
        name: &AttachmentName,
    ) -> Result<Option<Attachment>, Error> {
        let request = pt::GetRequest {
            subject: buffa::MessageField::some(subject_message(subject)),
            kind: kind.as_str().to_owned(),
            name: name.as_str().to_owned(),
            ..Default::default()
        };
        let client = self.attach_client();
        let answer = self
            .call(client.get_with_options(request, self.options()))
            .await?
            .into_owned();
        self::answer(answer.attachment.as_option().map(attachment).transpose())
    }

    /// [`RepoApi::attachment_version`], asked of the server. A server of an earlier version
    /// does not read the version asked for, and answers with the attachment as it is now,
    /// if it is there: that version, if it is the one asked for, and else
    /// [`AttachmentRefusal::NotKept`].
    pub(crate) async fn attachment_version_remotely(
        &self,
        subject: &AttachSubject,
        kind: &AttachmentKind,
        name: &AttachmentName,
        version: u64,
    ) -> Result<Attachment, Error> {
        let request = pt::GetRequest {
            subject: buffa::MessageField::some(subject_message(subject)),
            kind: kind.as_str().to_owned(),
            name: name.as_str().to_owned(),
            version: Some(version),
            ..Default::default()
        };
        let client = self.attach_client();
        let answer = self
            .call(client.get_with_options(request, self.options()))
            .await?
            .into_owned();
        let found = self::answer(answer.attachment.as_option().map(attachment).transpose())?;
        match found {
            Some(found)
                if found.version == version
                    && found.subject == *subject
                    && found.kind == *kind
                    && found.name == *name =>
            {
                Ok(found)
            }
            _ => Err(refusal(AttachmentRefusal::NotKept)),
        }
    }

    /// [`RepoApi::attachment_history`], asked of the server. A server of an earlier version
    /// does not know the call: [`AttachmentRefusal::NotKept`].
    pub(crate) async fn attachment_history_remotely(
        &self,
        subject: &AttachSubject,
        kind: &AttachmentKind,
        name: &AttachmentName,
        before: Option<u64>,
        limit: usize,
    ) -> Result<AttachmentHistoryPage, Error> {
        let request = pt::HistoryRequest {
            subject: buffa::MessageField::some(subject_message(subject)),
            kind: kind.as_str().to_owned(),
            name: name.as_str().to_owned(),
            before,
            limit: wire::count(limit),
            ..Default::default()
        };
        let client = self.attach_client();
        let sent = client.history_with_options(request, self.options());
        let answer = self
            .call(async move {
                sent.await.map_err(|error| {
                    if unknown_method(&error) {
                        to_connect(&refusal(AttachmentRefusal::NotKept))
                    } else {
                        error
                    }
                })
            })
            .await?
            .into_owned();
        let versions = answer
            .versions
            .iter()
            .map(version)
            .collect::<Read<Vec<_>>>();
        Ok(AttachmentHistoryPage {
            versions: self::answer(versions)?,
            more: answer.more,
        })
    }

    /// [`RepoApi::attachments`], asked of the server.
    pub(crate) async fn attachments_remotely(
        &self,
        subject: &AttachSubject,
        kind: Option<&AttachmentKind>,
    ) -> Result<Vec<Attachment>, Error> {
        let request = pt::ListRequest {
            subject: buffa::MessageField::some(subject_message(subject)),
            kind: kind.map(|kind| kind.as_str().to_owned()),
            ..Default::default()
        };
        let client = self.attach_client();
        let answer = self
            .call(client.list_with_options(request, self.options()))
            .await?
            .into_owned();
        let listed = answer
            .attachments
            .iter()
            .map(|message| {
                let read = attachment(message)?;
                if read.subject == *subject {
                    Ok(read)
                } else {
                    Err(Bad::new("attachments", "an attachment of another subject"))
                }
            })
            .collect::<Read<Vec<_>>>();
        self::answer(listed)
    }

    /// [`RepoApi::remove_attachment`], asked of the server.
    pub(crate) async fn remove_attachment_remotely(
        &self,
        subject: &AttachSubject,
        kind: &AttachmentKind,
        name: &AttachmentName,
        expected: Option<u64>,
    ) -> Result<Attachment, Error> {
        let request = pt::RemoveRequest {
            subject: buffa::MessageField::some(subject_message(subject)),
            kind: kind.as_str().to_owned(),
            name: name.as_str().to_owned(),
            expected,
            ..Default::default()
        };
        let client = self.attach_client();
        let answer = self
            .call(client.remove_with_options(request, self.options()))
            .await?
            .into_owned();
        self::answer(held(&answer.attachment))
    }

    /// [`RepoApi::redact_attachment`], asked of the server.
    pub(crate) async fn redact_attachment_remotely(
        &self,
        subject: &AttachSubject,
        kind: &AttachmentKind,
        name: &AttachmentName,
        reason: &str,
    ) -> Result<Redacted, Error> {
        let request = pt::RedactRequest {
            subject: buffa::MessageField::some(subject_message(subject)),
            kind: kind.as_str().to_owned(),
            name: name.as_str().to_owned(),
            reason: reason.to_owned(),
            ..Default::default()
        };
        let client = self.attach_client();
        let answer = self
            .call(client.redact_with_options(request, self.options()))
            .await?
            .into_owned();
        self::answer(redacted(&answer))
    }

    /// [`RepoApi::attachment_log`], asked of the server.
    pub(crate) async fn attachment_log_remotely(
        &self,
        after: Option<u64>,
        limit: usize,
    ) -> Result<AttachmentLogPage, Error> {
        let request = pt::LogRequest {
            after,
            limit: wire::count(limit),
            ..Default::default()
        };
        let client = self.attach_client();
        let answer = self
            .call(client.log_with_options(request, self.options()))
            .await?
            .into_owned();
        let entries = answer.entries.iter().map(entry).collect::<Read<Vec<_>>>();
        Ok(AttachmentLogPage {
            entries: self::answer(entries)?,
            more: answer.more,
        })
    }
}
