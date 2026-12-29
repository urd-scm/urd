//! `urd attach` and `urd attachments`: files kept beside the history, outside every tree,
//! such as the plan of a piece of work, notes, or the context of a session.
//!
//! An attachment is of a subject: the workspace the working copy follows, unless
//! `--workspace` names another; the change of a changeset `--change` names, by its change
//! id, which amends and rebases keep, so that the plan of a change follows it; or, with
//! `--repo`, the repository. It has a kind (`plan`, `notes`, `context`) and a name, a path
//! such as `plans/next.md`; its author is the user the repository knows the caller as: the
//! user of the token on a server, the configured name (`user.name`) in a local repository.
//!
//! - `urd attach FILE [--kind KIND] [--name NAME] [SUBJECT]` attaches the bytes of `FILE`,
//!   at most 4 MiB, as `KIND` (`plan` if absent) under `NAME` (the file's name if absent).
//!   Attaching the same kind and name again replaces it, at the version read.
//! - `urd attach --show NAME [--kind KIND] [SUBJECT]` writes its bytes back: for a person
//!   the bytes alone, for a program the document `urd.attachment.v1`, with the bytes as
//!   `urd cat` writes a file's.
//! - `urd attach --remove NAME [--kind KIND] [SUBJECT]` removes it.
//! - `urd attach --redact NAME --reason TEXT [--kind KIND] [SUBJECT]` redacts it: it is
//!   removed, the entries of the log keep who did what but no longer name its contents, and
//!   its contents are deleted unless another attachment or a file of a changeset holds
//!   them, which the answer says.
//! - `urd attach --history NAME [--kind KIND] [SUBJECT]` lists its versions, newest first:
//!   each set, removal and redaction, with who made it, when, and the contents set or
//!   removed, until a redaction, which keeps who redacted them, when and why instead. A
//!   removed attachment keeps its history; a deleted workspace takes the history of its
//!   attachments with it.
//! - `urd attach --show NAME --at VERSION [--kind KIND] [SUBJECT]` writes back the bytes
//!   the set of that version made.
//! - `urd attachments [SUBJECT] [--kind KIND]` lists the attachments of the subject, by
//!   kind then by name. `urd show` lists those of its change.
//! - `urd attachments --log [SUBJECT] [--kind KIND] [--after SEQ] [--limit N]` lists the
//!   log of attachments, oldest first: of every subject, unless one is named. For a
//!   program, a page of at most `--limit` entries (100 if absent, 1,000 at most), after
//!   `--after` if given; `more` says whether the log holds more, and the next page is asked
//!   with the last entry's `sequence` as `--after`. For a person, every entry, or `--limit`
//!   when given, with a warning that says how to go on.
//!
//! With `--show`, `--remove` and `--redact`, `--kind` may be left out when one kind alone
//! holds the name among the subject's; with `--history` and `--at` too, and it is
//! `plan` when no attachment of the subject holds the name now.
//!
//! The answers are the documents `urd.attach.v1` (an attachment set, removed or redacted),
//! `urd.attachment.v1`, `urd.attachment-history.v1`, `urd.attachments.v1` and
//! `urd.attachment-log.v1`. Times are milliseconds since the Unix epoch.

use std::fmt::Write as _;
use std::io;
use std::path::Path;

use serde::Serialize;
use urd_engine::{
    AttachSubject, Attachment, AttachmentAction, AttachmentKind, AttachmentLogEntry,
    AttachmentName, AttachmentRefusal, AttachmentVersion, Error, KeepAttachments, KeptBy,
    MAX_ATTACHMENT_BYTES, Redacted, Redaction, Refusal, RepoApi, TransportKind, WorkspaceName,
};
use urd_env::{Env, File as _, Fs as _, OpenOptions};
use urd_types::changeset::Timestamp;
use urd_types::id::{ChangeId, ChangesetId};

use crate::changeset::time_text;
use crate::checkout::Follows;
use crate::cli::{AttachArgs, AttachmentsArgs, SubjectArgs};
use crate::commands::commit::short;
use crate::commands::ws::not_a_workspace;
use crate::commands::{PERSON_PAGE, document_limit};
use crate::context::Context;
use crate::failure::{Details, Failure};
use crate::output::{Answer, Document};
use crate::repo::{self, Access, FAULT_HINT, engine_failure, store_dir};
use crate::repository::Location;
use crate::resolve::Resolver;

/// What an attachment is of, as a document writes it: one of its fields.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct SubjectEntry {
    /// `true` for the repository.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub repo: bool,
    /// The name of a workspace.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// The change id of a change, in its letters.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change: Option<String>,
    /// The changeset named for the change, if one was.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changeset: Option<String>,
}

impl SubjectEntry {
    /// The entry of `subject`.
    fn of(subject: &AttachSubject) -> Self {
        match subject {
            AttachSubject::Repo => Self {
                repo: true,
                ..Self::default()
            },
            AttachSubject::Workspace(name) => Self {
                workspace: Some(name.to_string()),
                ..Self::default()
            },
            AttachSubject::Change(change) => Self {
                change: Some(change.to_string()),
                ..Self::default()
            },
        }
    }
}

/// An attachment, as a document writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AttachmentEntry {
    /// What it is of.
    pub subject: SubjectEntry,
    /// Its kind.
    pub kind: String,
    /// Its name.
    pub name: String,
    /// The id of its contents.
    pub content: String,
    /// Their length, in bytes.
    pub size: u64,
    /// Its version: each set gives a greater one.
    pub version: u64,
    /// Who set it last.
    pub by: String,
    /// When.
    pub millis: i64,
}

impl AttachmentEntry {
    /// The entry of `attachment`.
    pub fn of(attachment: &Attachment) -> Self {
        Self {
            subject: SubjectEntry::of(&attachment.subject),
            kind: attachment.kind.to_string(),
            name: attachment.name.to_string(),
            content: attachment.content.to_string(),
            size: attachment.size,
            version: attachment.version,
            by: attachment.by.clone(),
            millis: attachment.millis,
        }
    }
}

/// The lines for a person of `entries`, under `title`: kind, name, size, author and time,
/// in columns, the times at `offset` minutes from UTC.
pub fn lines(title: &str, entries: &[AttachmentEntry], offset: i16) -> String {
    let width = |column: fn(&AttachmentEntry) -> &str| {
        entries
            .iter()
            .map(|entry| column(entry).chars().count())
            .max()
            .unwrap_or(0)
    };
    let (kinds, names) = (width(|entry| &entry.kind), width(|entry| &entry.name));
    let sizes = entries
        .iter()
        .map(|entry| size_text(entry.size).len())
        .max()
        .unwrap_or(0);
    let users = width(|entry| &entry.by);
    let mut text = format!("{title}:\n");
    for entry in entries {
        let when = time_text(Timestamp {
            millis: entry.millis,
            offset_minutes: offset,
        });
        let _ = writeln!(
            text,
            "  {:<kinds$}  {:<names$}  {:>sizes$}  {:<users$}  {when}",
            entry.kind,
            entry.name,
            size_text(entry.size),
            entry.by,
        );
    }
    text
}

/// A size for a person.
fn size_text(size: u64) -> String {
    if size == 1 {
        "1 byte".to_owned()
    } else {
        format!("{size} bytes")
    }
}

// ---------------------------------------------------------------------------------------
// The subject.

/// A subject named on the command line, and the changeset named for a change.
struct Named {
    /// The subject.
    subject: AttachSubject,
    /// The changeset `--change` named, for a change.
    changeset: Option<ChangesetId>,
}

impl Named {
    /// Its entry, the changeset named included.
    fn entry(&self) -> SubjectEntry {
        SubjectEntry {
            changeset: self.changeset.map(|id| id.to_string()),
            ..SubjectEntry::of(&self.subject)
        }
    }
}

/// The subject `args` names, through `api`: the change of a changeset, a workspace, the
/// repository, or the workspace the working copy follows, as `follows` says.
async fn subject<A: RepoApi>(
    api: &A,
    location: &Location,
    args: &SubjectArgs,
    follows: Follows,
) -> Result<Named, Failure> {
    if args.repo {
        return Ok(Named {
            subject: AttachSubject::Repo,
            changeset: None,
        });
    }
    if let Some(name) = &args.workspace {
        return Ok(Named {
            subject: AttachSubject::Workspace(name.clone()),
            changeset: None,
        });
    }
    let Some(revision) = &args.change else {
        return match follows {
            Follows::Workspace(name) => Ok(Named {
                subject: AttachSubject::Workspace(name),
                changeset: None,
            }),
            Follows::Ref(reference) => Err(not_a_workspace(&reference)),
        };
    };
    let id = Resolver::new(api, location).parse(revision).await?;
    let found = api
        .changesets(&[id])
        .await
        .map_err(|error| engine_failure(&error, location))?;
    // It was found known: its object must be there.
    let changeset = found.into_iter().next().flatten().ok_or_else(|| {
        Failure::new(
            format!(
                "the repository is damaged: the changeset {} is known, but can't be read",
                short(&id)
            ),
            None,
            Details::DamagedRepository {
                path: store_dir(location),
            },
        )
    })?;
    match changeset.change_id {
        Some(change) => Ok(Named {
            subject: AttachSubject::Change(change),
            changeset: Some(id),
        }),
        None => Err(Failure::new(
            format!("the changeset {} has no change id", short(&id)),
            Some(
                "a changeset imported from another system has none: attach to a workspace \
                 or to the repository"
                    .to_owned(),
            ),
            Details::Rejected {
                reason: "no-change-id",
                changeset: Some(id.to_string()),
                path: None,
            },
        )),
    }
}

// ---------------------------------------------------------------------------------------
// `urd attach`.

/// What a redaction did to contents, as a document writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RedactedContentEntry {
    /// Their id.
    pub content: String,
    /// `deleted`; `kept-by-attachments` when other attachments hold them; `kept-by-files`
    /// when a file of a changeset does.
    pub fate: &'static str,
    /// With `kept-by-attachments`, how many.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attachments: Option<u64>,
}

/// What a redaction did, as a document writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RedactionEntry {
    /// How many entries of the log no longer name its contents.
    pub entries: usize,
    /// Each of the contents it and its entries named.
    pub contents: Vec<RedactedContentEntry>,
}

impl RedactionEntry {
    /// The entry of `redacted`.
    fn of(redacted: &Redacted) -> Self {
        Self {
            entries: redacted.entries,
            contents: redacted
                .contents
                .iter()
                .map(|content| {
                    let (fate, attachments) = match content.kept {
                        None => ("deleted", None),
                        Some(KeptBy::Attachments(count)) => ("kept-by-attachments", Some(count)),
                        Some(KeptBy::Files) => ("kept-by-files", None),
                    };
                    RedactedContentEntry {
                        content: content.content.to_string(),
                        fate,
                        attachments,
                    }
                })
                .collect(),
        }
    }
}

/// The answer of `urd attach`: an attachment set, removed or redacted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Attached {
    /// `set`, `removed` or `redacted`.
    pub action: &'static str,
    /// What the attachment was of.
    pub subject: SubjectEntry,
    /// Its kind.
    pub kind: String,
    /// Its name.
    pub name: String,
    /// The attachment: as set, or as it was; none for a redaction of one removed before.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attachment: Option<AttachmentEntry>,
    /// What a redaction did.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub redaction: Option<RedactionEntry>,
    /// What the subject is, for a person.
    #[serde(skip)]
    pub said: String,
}

impl Document for Attached {
    const SCHEMA: &'static str = "urd.attach.v1";
}

impl Answer for Attached {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        let (kind, name, of) = (&self.kind, &self.name, &self.said);
        match (self.action, &self.attachment, &self.redaction) {
            ("set", Some(attachment), _) => writeln!(
                out,
                "attached {kind} {name} to {of} (version {}, {})",
                attachment.version,
                size_text(attachment.size)
            ),
            ("removed", _, _) => writeln!(out, "removed {kind} {name} from {of}"),
            (_, _, Some(redaction)) => {
                writeln!(
                    out,
                    "redacted {kind} {name} of {of}: {} of the log no longer {} its contents",
                    match redaction.entries {
                        1 => "1 entry".to_owned(),
                        n => format!("{n} entries"),
                    },
                    if redaction.entries == 1 {
                        "names"
                    } else {
                        "name"
                    }
                )?;
                for content in &redaction.contents {
                    let id = content.content.get(..12).unwrap_or(&content.content);
                    match (content.fate, content.attachments) {
                        ("kept-by-attachments", Some(count)) => writeln!(
                            out,
                            "  {id}: kept, as {count} other attachment{} hold{} it",
                            if count == 1 { "" } else { "s" },
                            if count == 1 { "s" } else { "" }
                        )?,
                        ("kept-by-files", _) => {
                            writeln!(out, "  {id}: kept, as a file of a changeset holds it")?;
                        }
                        _ => writeln!(out, "  {id}: deleted")?,
                    }
                }
                Ok(())
            }
            _ => writeln!(out, "{} {kind} {name} of {of}", self.action),
        }
    }
}

/// The answer of `urd attach --show`: an attachment, and its bytes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Shown {
    /// The attachment.
    pub attachment: AttachmentEntry,
    /// The bytes, when they are valid UTF-8.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// The bytes in base64, when they are not valid UTF-8.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base64: Option<String>,
    /// The bytes, for a person.
    #[serde(skip)]
    pub bytes: Vec<u8>,
}

impl Document for Shown {
    const SCHEMA: &'static str = "urd.attachment.v1";
}

impl Answer for Shown {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        out.write_all(&self.bytes)
    }
}

/// A redaction, as a document writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RedactedBy {
    /// Who redacted it.
    pub by: String,
    /// When.
    pub millis: i64,
    /// Why.
    pub reason: String,
}

impl RedactedBy {
    /// The entry of `redaction`.
    fn of(redaction: &Redaction) -> Self {
        Self {
            by: redaction.by.clone(),
            millis: redaction.millis,
            reason: redaction.reason.clone(),
        }
    }

    /// For a person.
    fn text(&self) -> String {
        format!("redacted by {}: {}", self.by, self.reason)
    }
}

/// The word of an action on attachments, in a document.
fn action_word(action: AttachmentAction) -> &'static str {
    match action {
        AttachmentAction::Set => "set",
        AttachmentAction::Removed => "removed",
        AttachmentAction::WentWithWorkspace => "went-with-workspace",
        AttachmentAction::Redacted => "redacted",
    }
}

/// The first digits of a content's id, for a person.
fn short_content(content: &str) -> &str {
    content.get(..12).unwrap_or(content)
}

/// A version of an attachment, as a document writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct VersionEntry {
    /// Its number: the attachment's version a set made.
    pub version: u64,
    /// `set`, `removed` or `redacted`.
    pub action: &'static str,
    /// Who made it.
    pub by: String,
    /// When.
    pub millis: i64,
    /// The id of the contents set or removed, until a redaction.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    /// Their length, in bytes, until a redaction.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    /// Who redacted the contents, when and why: in place of them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub redaction: Option<RedactedBy>,
}

impl VersionEntry {
    /// The entry of `version`.
    fn of(version: &AttachmentVersion) -> Self {
        Self {
            version: version.version,
            action: action_word(version.action),
            by: version.by.clone(),
            millis: version.millis,
            content: version.content.map(|content| content.to_string()),
            size: version.size,
            redaction: version.redaction.as_ref().map(RedactedBy::of),
        }
    }
}

/// The answer of `urd attach --history`: the versions of an attachment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct History {
    /// What the attachment is of.
    pub subject: SubjectEntry,
    /// Its kind.
    pub kind: String,
    /// Its name.
    pub name: String,
    /// Its versions, newest first.
    pub versions: Vec<VersionEntry>,
    /// What the subject is, for a person.
    #[serde(skip)]
    pub said: String,
    /// The offset from UTC of the times for a person, in minutes.
    #[serde(skip)]
    pub offset: i16,
}

impl Document for History {
    const SCHEMA: &'static str = "urd.attachment-history.v1";
}

impl Answer for History {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        let (kind, name, of) = (&self.kind, &self.name, &self.said);
        if self.versions.is_empty() {
            return writeln!(out, "no history of {kind} {name} of {of}");
        }
        let numbers: Vec<String> = self
            .versions
            .iter()
            .map(|v| format!("version {}", v.version))
            .collect();
        let width = |column: &dyn Fn(&VersionEntry) -> usize| {
            self.versions.iter().map(column).max().unwrap_or(0)
        };
        let numbers_w = numbers.iter().map(String::len).max().unwrap_or(0);
        let actions = width(&|v| v.action.len());
        let users = width(&|v| v.by.chars().count());
        let sizes = width(&|v| v.size.map_or(0, |size| size_text(size).len()));
        let mut text = format!("history of {kind} {name} of {of}:\n");
        for (version, number) in self.versions.iter().zip(&numbers) {
            let when = time_text(Timestamp {
                millis: version.millis,
                offset_minutes: self.offset,
            });
            let what = match (&version.redaction, version.size, &version.content) {
                (Some(redaction), _, _) => redaction.text(),
                (None, Some(size), Some(content)) => {
                    format!("{:>sizes$}  {}", size_text(size), short_content(content))
                }
                _ => String::new(),
            };
            let line = format!(
                "  {number:<numbers_w$}  {:<actions$}  {:<users$}  {when}  {what}",
                version.action, version.by,
            );
            let _ = writeln!(text, "{}", line.trim_end());
        }
        out.write_all(text.as_bytes())
    }
}

/// What `urd attach` answers: an attachment set, removed or redacted, one written back, or
/// its history.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AttachAnswer {
    /// Set, removed or redacted.
    Attached(Box<Attached>),
    /// Written back.
    Shown(Box<Shown>),
    /// Its history.
    History(Box<History>),
}

/// Runs `urd attach`: attaches a file, or writes back, removes or redacts an attachment, or
/// lists its history.
///
/// # Errors
///
/// `io` if the file can't be read; `no-identity` in a local repository without a
/// configured name, for a write; the failures of the revision of `--change`;
/// `not-a-workspace` without a subject in a working copy that follows a ref;
/// `no-such-workspace` for a workspace that is not there; `rejected` for a file of more
/// than 4 MiB (`too-large`), a subject that holds as many as it may (`too-many`), a name no
/// attachment has (`no-such-attachment`) or several kinds hold without `--kind`
/// (`ambiguous-attachment`), a changeset without a change id (`no-change-id`), a version
/// no set of the attachment made (`no-such-version`) or one redacted (`redacted`), a
/// history asked of a server of an earlier version (`not-kept`); `denied` for a write the
/// token does not allow; the failures of the repository and of the server.
pub async fn run<E: Env>(
    args: &AttachArgs,
    context: &mut Context<E>,
) -> Result<AttachAnswer, Failure> {
    let location = context.repository().await?;
    let offset = context.utc_offset().unwrap_or(0);
    let bytes = match &args.file {
        Some(file) => Some(read(context.env(), &context.cwd().join(file), file).await?),
        None => None,
    };
    let access = if args.show.is_some() || args.history.is_some() {
        Access::Reading
    } else {
        Access::Writing
    };
    let opened = repo::open_api(context, &location, access).await?;
    let local = opened.remote().is_none();
    let follows = opened.follows();
    let done = async {
        let named = subject(&opened.engine, &location, &args.subject, follows).await?;
        let api = &opened.engine;
        if let Some(bytes) = bytes {
            let file = args.file.as_deref().unwrap_or(Path::new(""));
            let name = match &args.name {
                Some(name) => name.clone(),
                None => file_name(file)?,
            };
            let kind = args.kind.clone().unwrap_or_else(AttachmentKind::plan);
            return set(api, &named, &kind, &name, bytes, &location)
                .await
                .map(|attached| AttachAnswer::Attached(Box::new(attached)));
        }
        if let Some(name) = &args.history {
            let kind = kind_of(api, &named, args.kind.as_ref(), name, &location).await?;
            return history(api, &named, &kind, name, offset, &location)
                .await
                .map(|history| AttachAnswer::History(Box::new(history)));
        }
        if let Some(name) = &args.show {
            let found = match args.at {
                Some(version) => {
                    let kind = kind_of(api, &named, args.kind.as_ref(), name, &location).await?;
                    api.attachment_version(&named.subject, &kind, name, version)
                        .await
                        .map_err(|error| history_failure(&error, &location))?
                }
                None => found(api, &named, args.kind.as_ref(), name, &location).await?,
            };
            return show(api, &found, &location)
                .await
                .map(|shown| AttachAnswer::Shown(Box::new(shown)));
        }
        if let Some(name) = &args.remove {
            let found = found(api, &named, args.kind.as_ref(), name, &location).await?;
            let removed = api
                .remove_attachment(&named.subject, &found.kind, &found.name, None)
                .await
                .map_err(|error| attach_failure(&error, &location))?;
            let answer = attached("removed", &named, Some(&removed));
            return Ok(AttachAnswer::Attached(Box::new(answer)));
        }
        // The line holds a file, `--show`, `--history`, `--remove` or `--redact`.
        let Some(name) = &args.redact else {
            return Err(Failure::new(
                "attach what? give a file, --show, --history, --remove or --redact",
                None,
                Details::Usage {
                    problem: "missing-argument",
                    argument: Some("FILE".to_owned()),
                    value: None,
                    suggestions: Vec::new(),
                },
            ));
        };
        let kind = match &args.kind {
            Some(kind) => kind.clone(),
            None => found(api, &named, None, name, &location).await?.kind,
        };
        let reason = args.reason.as_deref().unwrap_or_default();
        let redacted = api
            .redact_attachment(&named.subject, &kind, name, reason)
            .await
            .map_err(|error| attach_failure(&error, &location))?;
        let mut answer = attached("redacted", &named, redacted.attachment.as_ref());
        answer.kind = kind.to_string();
        answer.name = name.to_string();
        answer.redaction = Some(RedactionEntry::of(&redacted));
        Ok(AttachAnswer::Attached(Box::new(answer)))
    }
    .await;
    opened.close(context).await;
    match done {
        Ok(done) => Ok(done),
        // No one to name as the author: in a local repository, a name to configure.
        Err(failure) if local && is_no_user(&failure) => {
            Err(context.identity().await.err().unwrap_or(failure))
        }
        Err(failure) => Err(failure),
    }
}

/// Sets the attachment of `kind` and `name` of `named` to `bytes`, at the version read.
async fn set<A: RepoApi>(
    api: &A,
    named: &Named,
    kind: &AttachmentKind,
    name: &AttachmentName,
    bytes: Vec<u8>,
    location: &Location,
) -> Result<Attached, Failure> {
    let failure = |error: Error| attach_failure(&error, location);
    let (put, current) = tokio::join!(
        api.put_contents(vec![bytes]),
        api.attachment(&named.subject, kind, name)
    );
    let content = put.map_err(failure)?.into_iter().next().ok_or_else(|| {
        Failure::new(
            "the repository kept no contents",
            None,
            Details::Rejected {
                reason: "other",
                changeset: None,
                path: None,
            },
        )
    })?;
    let expected = current.map_err(failure)?.map(|current| current.version);
    let set = api
        .set_attachment(&named.subject, kind, name, content, expected)
        .await
        .map_err(failure)?;
    Ok(attached("set", named, Some(&set)))
}

/// The answer of an action on an attachment of `named`.
fn attached(action: &'static str, named: &Named, attachment: Option<&Attachment>) -> Attached {
    Attached {
        action,
        subject: named.entry(),
        kind: attachment.map_or_else(String::new, |a| a.kind.to_string()),
        name: attachment.map_or_else(String::new, |a| a.name.to_string()),
        attachment: attachment.map(AttachmentEntry::of),
        redaction: None,
        said: named.subject.to_string(),
    }
}

/// The attachment `name` of `named`, of `kind`, or of the one kind that holds the name.
async fn found<A: RepoApi>(
    api: &A,
    named: &Named,
    kind: Option<&AttachmentKind>,
    name: &AttachmentName,
    location: &Location,
) -> Result<Attachment, Failure> {
    let listed = api
        .attachments(&named.subject, kind)
        .await
        .map_err(|error| attach_failure(&error, location))?;
    let mut holding: Vec<Attachment> = listed.into_iter().filter(|a| a.name == *name).collect();
    match holding.len() {
        1 => Ok(holding.remove(0)),
        0 => Err(Failure::new(
            format!("no attachment {name} of {}", named.subject),
            Some(lists(named)),
            Details::Rejected {
                reason: "no-such-attachment",
                changeset: named.changeset.map(|id| id.to_string()),
                path: None,
            },
        )),
        _ => Err(ambiguous(named, name, &holding)),
    }
}

/// The kind of the attachment `name` of `named` whose history is read: `kind` if given,
/// else that of the one attachment of the subject that holds the name now, else `plan`, as
/// no attachment of the subject holds the name now, and a removed one is found by its kind.
async fn kind_of<A: RepoApi>(
    api: &A,
    named: &Named,
    kind: Option<&AttachmentKind>,
    name: &AttachmentName,
    location: &Location,
) -> Result<AttachmentKind, Failure> {
    if let Some(kind) = kind {
        return Ok(kind.clone());
    }
    let listed = api
        .attachments(&named.subject, None)
        .await
        .map_err(|error| attach_failure(&error, location))?;
    let mut holding: Vec<Attachment> = listed.into_iter().filter(|a| a.name == *name).collect();
    match holding.len() {
        0 => Ok(AttachmentKind::plan()),
        1 => Ok(holding.remove(0).kind),
        _ => Err(ambiguous(named, name, &holding)),
    }
}

/// The failure of a name `holding`, several attachments of `named` of different kinds,
/// hold, without `--kind`.
fn ambiguous(named: &Named, name: &AttachmentName, holding: &[Attachment]) -> Failure {
    let kinds: Vec<String> = holding.iter().map(|a| a.kind.to_string()).collect();
    Failure::new(
        format!(
            "several kinds of attachment of {} are named {name}: {}",
            named.subject,
            kinds.join(", ")
        ),
        Some("give the one with --kind".to_owned()),
        Details::Rejected {
            reason: "ambiguous-attachment",
            changeset: named.changeset.map(|id| id.to_string()),
            path: None,
        },
    )
}

/// The history of the attachment `kind` `name` of `named`, every version, newest first.
async fn history<A: RepoApi>(
    api: &A,
    named: &Named,
    kind: &AttachmentKind,
    name: &AttachmentName,
    offset: i16,
    location: &Location,
) -> Result<History, Failure> {
    let mut versions = Vec::new();
    let mut before = None;
    loop {
        let page = api
            .attachment_history(&named.subject, kind, name, before, PERSON_PAGE)
            .await
            .map_err(|error| history_failure(&error, location))?;
        versions.extend(page.versions.iter().map(VersionEntry::of));
        match page.versions.last() {
            Some(last) if page.more => before = Some(last.version),
            _ => break,
        }
    }
    Ok(History {
        subject: named.entry(),
        kind: kind.to_string(),
        name: name.to_string(),
        versions,
        said: named.subject.to_string(),
        offset,
    })
}

/// The command that lists the attachments of `named`.
fn lists(named: &Named) -> String {
    let flag = match (&named.subject, named.changeset) {
        (AttachSubject::Repo, _) => " --repo".to_owned(),
        (AttachSubject::Workspace(name), _) => format!(" --workspace {name}"),
        (AttachSubject::Change(_), Some(id)) => format!(" --change {}", short(&id)),
        (AttachSubject::Change(_), None) => String::new(),
    };
    format!("`urd attachments{flag}` lists them")
}

/// The bytes of `found`, written back.
async fn show<A: RepoApi>(
    api: &A,
    found: &Attachment,
    location: &Location,
) -> Result<Shown, Failure> {
    let bytes = api
        .read_content(found.content)
        .await
        .map_err(|error| attach_failure(&error, location))?
        .ok_or_else(|| {
            Failure::new(
                format!(
                    "the contents of the attachment {} of {} are gone",
                    found.name, found.subject
                ),
                Some("they were redacted: the attachment is too, if read again".to_owned()),
                Details::Rejected {
                    reason: "no-such-attachment",
                    changeset: None,
                    path: None,
                },
            )
        })?;
    let (text, base64) = match std::str::from_utf8(&bytes) {
        Ok(text) => (Some(text.to_owned()), None),
        Err(_) => (None, Some(crate::commands::cat::base64(&bytes))),
    };
    Ok(Shown {
        attachment: AttachmentEntry::of(found),
        text,
        base64,
        bytes,
    })
}

/// The bytes of the file at `path`, given as `given`: at most an attachment's.
async fn read<E: Env>(env: &E, path: &Path, given: &Path) -> Result<Vec<u8>, Failure> {
    let (fs, at) = (env.fs().clone(), path.to_path_buf());
    let read = env
        .blocking(move || -> io::Result<Result<Vec<u8>, u64>> {
            let file = fs.open(&at, &OpenOptions::read_only())?;
            let len = file.len()?;
            if len > MAX_ATTACHMENT_BYTES {
                return Ok(Err(len));
            }
            let mut bytes = vec![0; usize::try_from(len).map_err(io::Error::other)?];
            file.read_exact_at(&mut bytes, 0)?;
            Ok(Ok(bytes))
        })
        .await
        .map_err(|error| Failure::io("can't read the file", Some(given), &error))?;
    read.map_err(|len| {
        Failure::new(
            format!(
                "{} holds {len} bytes, more than an attachment may: {MAX_ATTACHMENT_BYTES}",
                given.display()
            ),
            Some("attach a file of at most 4 MiB".to_owned()),
            Details::Rejected {
                reason: "too-large",
                changeset: None,
                path: None,
            },
        )
    })
}

/// The name of an attachment of the file `file`: its name.
fn file_name(file: &Path) -> Result<AttachmentName, Failure> {
    let text = file.file_name().and_then(|name| name.to_str());
    text.and_then(|text| AttachmentName::new(text).ok())
        .ok_or_else(|| {
            Failure::new(
                format!("{} makes no name of an attachment", file.display()),
                Some("give one with --name".to_owned()),
                Details::Rejected {
                    reason: "invalid-name",
                    changeset: None,
                    path: None,
                },
            )
        })
}

/// Whether `failure` is that of a call with no one to name as its author.
fn is_no_user(failure: &Failure) -> bool {
    matches!(
        failure.details.as_ref(),
        Details::Rejected {
            reason: "no-user",
            ..
        }
    )
}

/// What a failure of a call on an attachment is: `rejected` for a rule of attachments,
/// `no-such-workspace`, `denied` for a write of the repository's without a token that
/// administers it, or the failures of [`engine_failure`].
fn attach_failure(error: &Error, location: &Location) -> Failure {
    let Error::Refused(Refusal::Attachment(why)) = error else {
        return engine_failure(error, location);
    };
    let (reason, hint) = match why {
        AttachmentRefusal::NotAdmin => {
            return Failure::new(
                error.to_string(),
                Some(
                    "an attachment of the repository is written, and any is redacted, with a \
                     token that administers the repository"
                        .to_owned(),
                ),
                Details::Denied {
                    detail: "not an admin of the repository".to_owned(),
                },
            );
        }
        AttachmentRefusal::NoWorkspace { name } => {
            return Failure::new(
                format!("no workspace {name}"),
                Some("`urd ws list` lists the workspaces".to_owned()),
                Details::NoSuchWorkspace {
                    workspace: name.to_string(),
                },
            );
        }
        AttachmentRefusal::NotKept => (
            "not-kept",
            "the server is of an earlier version, which keeps no attachments".to_owned(),
        ),
        AttachmentRefusal::NoUser => (
            "no-user",
            "the repository knows no user to name as the author: on a server, log in with a \
             token"
                .to_owned(),
        ),
        AttachmentRefusal::BadUser { .. } => (
            "bad-user",
            "the user's name breaks the rules of a user: no comma, no control character".to_owned(),
        ),
        AttachmentRefusal::MissingContent { .. } => (
            "missing-content",
            "the repository lost the contents, or they were redacted meanwhile: run the \
             command again"
                .to_owned(),
        ),
        AttachmentRefusal::TooLarge { .. } => {
            ("too-large", "attach a file of at most 4 MiB".to_owned())
        }
        AttachmentRefusal::TooMany { max } => (
            "too-many",
            format!("a subject holds at most {max} attachments: remove one first"),
        ),
        AttachmentRefusal::Missing { .. } => (
            "no-such-attachment",
            "`urd attachments` lists the attachments".to_owned(),
        ),
        AttachmentRefusal::Conflict { .. } => (
            "conflict",
            "another command set or removed it meanwhile: run the command again".to_owned(),
        ),
        AttachmentRefusal::NoReason => (
            "no-reason",
            "say why with --reason: the log keeps it".to_owned(),
        ),
        AttachmentRefusal::ReasonTooLong { max, .. } => (
            "reason-too-long",
            format!("give a reason of at most {max} bytes"),
        ),
        AttachmentRefusal::NoSuchVersion { .. } => (
            "no-such-version",
            "`urd attach --history NAME` lists its versions: a set makes one with contents"
                .to_owned(),
        ),
        AttachmentRefusal::Redacted(_) => (
            "redacted",
            "its contents are deleted: the history keeps who redacted them, when and why"
                .to_owned(),
        ),
        // A rule of a later server.
        _ => ("other", FAULT_HINT.to_owned()),
    };
    Failure::new(
        format!("the repository refused: {error}"),
        Some(hint),
        Details::Rejected {
            reason,
            changeset: None,
            path: None,
        },
    )
}

/// What a failure of a read of the history of an attachment, or of an old version, is: as
/// [`attach_failure`], but a server of an earlier version keeps no history.
fn history_failure(error: &Error, location: &Location) -> Failure {
    let mut failure = attach_failure(error, location);
    if matches!(
        error,
        Error::Refused(Refusal::Attachment(AttachmentRefusal::NotKept))
    ) {
        failure.hint = Some(
            "the server is of an earlier version, which keeps no history of attachments".to_owned(),
        );
    }
    failure
}

// ---------------------------------------------------------------------------------------
// `urd attachments`.

/// The answer of `urd attachments`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Listed {
    /// What they are of.
    pub subject: SubjectEntry,
    /// The attachments, by kind then by name.
    pub attachments: Vec<AttachmentEntry>,
    /// What the subject is, for a person.
    #[serde(skip)]
    pub said: String,
    /// The offset from UTC of the times for a person, in minutes.
    #[serde(skip)]
    pub offset: i16,
}

impl Document for Listed {
    const SCHEMA: &'static str = "urd.attachments.v1";
}

impl Answer for Listed {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        if self.attachments.is_empty() {
            return writeln!(out, "no attachments of {}", self.said);
        }
        let title = format!("attachments of {}", self.said);
        out.write_all(lines(&title, &self.attachments, self.offset).as_bytes())
    }
}

/// Runs `urd attachments`.
///
/// # Errors
///
/// The failures of the revision of `--change`; `not-a-workspace` without a subject in a
/// working copy that follows a ref; `rejected` (`not-kept`) on a server of an earlier
/// version; the failures of the repository and of the server.
pub async fn list<E: Env>(
    args: &AttachmentsArgs,
    context: &mut Context<E>,
) -> Result<Listed, Failure> {
    let location = context.repository().await?;
    let offset = context.utc_offset().unwrap_or(0);
    let opened = repo::open_api(context, &location, Access::Reading).await?;
    let follows = opened.follows();
    let listed = async {
        let named = subject(&opened.engine, &location, &args.subject, follows).await?;
        let listed = opened
            .engine
            .attachments(&named.subject, args.kind.as_ref())
            .await
            .map_err(|error| attach_failure(&error, &location))?;
        Ok(Listed {
            subject: named.entry(),
            attachments: listed.iter().map(AttachmentEntry::of).collect(),
            said: named.subject.to_string(),
            offset,
        })
    }
    .await;
    opened.close(context).await;
    listed
}

/// An attachment an entry of the log names, as a document writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LoggedEntry {
    /// Its kind.
    pub kind: String,
    /// Its name.
    pub name: String,
    /// The version of it the entry made: the entry's sequence.
    pub version: u64,
    /// The id of the contents set or removed, until a redaction.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    /// Who redacted the contents, when and why: in place of them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub redaction: Option<RedactedBy>,
}

/// An entry of the log of attachments, as a document writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LogEntry {
    /// Its sequence: later entries have greater ones.
    pub sequence: u64,
    /// `set`, `removed`, `went-with-workspace` or `redacted`.
    pub action: &'static str,
    /// What the attachments are of.
    pub subject: SubjectEntry,
    /// Who did it: none for a workspace deleted by no one the repository knows.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
    /// When.
    pub millis: i64,
    /// The attachments it names.
    pub attachments: Vec<LoggedEntry>,
    /// What the subject is, for a person.
    #[serde(skip)]
    pub said: String,
}

impl LogEntry {
    /// The entry of `entry`.
    fn of(entry: &AttachmentLogEntry) -> Self {
        Self {
            sequence: entry.sequence,
            action: action_word(entry.action),
            subject: SubjectEntry::of(&entry.subject),
            by: entry.by.clone(),
            millis: entry.millis,
            attachments: entry
                .attachments
                .iter()
                .map(|item| LoggedEntry {
                    kind: item.kind.to_string(),
                    name: item.name.to_string(),
                    version: item.version,
                    content: item.content.map(|content| content.to_string()),
                    redaction: item.redaction.as_ref().map(RedactedBy::of),
                })
                .collect(),
            said: entry.subject.to_string(),
        }
    }
}

/// The answer of `urd attachments --log`: entries of the log of attachments.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Logged {
    /// The entries, oldest first.
    pub entries: Vec<LogEntry>,
    /// Whether the log may hold more after the last: `--after` its sequence reads on.
    pub more: bool,
    /// The offset from UTC of the times for a person, in minutes.
    #[serde(skip)]
    pub offset: i16,
}

impl Document for Logged {
    const SCHEMA: &'static str = "urd.attachment-log.v1";
}

impl Answer for Logged {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        if self.entries.is_empty() {
            return writeln!(out, "no entries in the log of attachments");
        }
        let width = |column: &dyn Fn(&LogEntry) -> usize| {
            self.entries.iter().map(column).max().unwrap_or(0)
        };
        let sequences = width(&|e| e.sequence.to_string().len());
        let users = width(&|e| e.by.as_deref().map_or(1, |by| by.chars().count()));
        let actions = width(&|e| e.action.len());
        let mut text = String::new();
        for entry in &self.entries {
            let when = time_text(Timestamp {
                millis: entry.millis,
                offset_minutes: self.offset,
            });
            for item in &entry.attachments {
                let what = match (&item.redaction, &item.content) {
                    (Some(redaction), _) => redaction.text(),
                    (None, Some(content)) => short_content(content).to_owned(),
                    (None, None) => String::new(),
                };
                let line = format!(
                    "{:>sequences$}  {when}  {:<users$}  {:<actions$}  {} {} of {}  {what}",
                    entry.sequence,
                    entry.by.as_deref().unwrap_or("-"),
                    entry.action,
                    item.kind,
                    item.name,
                    entry.said,
                );
                let _ = writeln!(text, "{}", line.trim_end());
            }
        }
        out.write_all(text.as_bytes())
    }
}

/// Runs `urd attachments --log`: for a program (`for_program`), a page; for a person, every
/// entry, or `--limit`, with a warning when more follow.
///
/// # Errors
///
/// The failures of the revision of `--change`; `rejected` (`not-kept`) on a server of an
/// earlier version; the failures of the repository and of the server.
pub async fn log<E: Env>(
    args: &AttachmentsArgs,
    for_program: bool,
    context: &mut Context<E>,
) -> Result<Logged, Failure> {
    let location = context.repository().await?;
    let offset = context.utc_offset().unwrap_or(0);
    let opened = repo::open_api(context, &location, Access::Reading).await?;
    let follows = opened.follows();
    let named = &args.subject;
    let logged = async {
        // The log is of every subject unless one is named.
        let subject = if named.repo || named.workspace.is_some() || named.change.is_some() {
            Some(
                subject(&opened.engine, &location, named, follows)
                    .await?
                    .subject,
            )
        } else {
            None
        };
        let limit = if for_program {
            Some(document_limit(args.limit))
        } else {
            args.limit
        };
        let wanted = |entry: &AttachmentLogEntry| {
            subject
                .as_ref()
                .is_none_or(|subject| entry.subject == *subject)
                && args
                    .kind
                    .as_ref()
                    .is_none_or(|kind| entry.attachments.iter().any(|item| item.kind == *kind))
        };
        let mut entries = Vec::new();
        let mut after = args.after;
        let more = loop {
            let page = opened
                .engine
                .attachment_log(after, PERSON_PAGE)
                .await
                .map_err(|error| attach_failure(&error, &location))?;
            let mut read = page.entries.iter();
            for entry in read.by_ref() {
                after = Some(entry.sequence);
                if wanted(entry) {
                    entries.push(LogEntry::of(entry));
                    if limit.is_some_and(|limit| entries.len() >= limit) {
                        break;
                    }
                }
            }
            let left = read.next().is_some() || page.more;
            if limit.is_some_and(|limit| entries.len() >= limit) || !left {
                break left;
            }
        };
        Ok((entries, more))
    }
    .await;
    opened.close(context).await;
    let (entries, more) = logged?;
    if more
        && !for_program
        && let Some(last) = entries.last()
    {
        context.warn(format!(
            "more entries may follow: `--after {}` goes on",
            last.sequence
        ));
    }
    Ok(Logged {
        entries,
        more,
        offset,
    })
}

/// Copies the attachments of the workspace `workspace` that `which` names to the change of
/// the changeset `first`, for `urd land`, and gives them as the change holds them: none
/// when the changeset has no change id, and none from a repository that keeps none, as a
/// server of an earlier version.
///
/// # Errors
///
/// The other errors of the repository and of the server.
pub(crate) async fn keep<A: RepoApi>(
    api: &A,
    workspace: &WorkspaceName,
    first: ChangesetId,
    which: KeepAttachments,
) -> Result<Vec<AttachmentEntry>, Error> {
    let found = api.changesets(&[first]).await?;
    let Some(change) = found
        .into_iter()
        .next()
        .flatten()
        .and_then(|changeset| changeset.change_id)
    else {
        return Ok(Vec::new());
    };
    match urd_engine::keep_attachments(api, workspace, change, which).await {
        Ok(kept) => Ok(kept.iter().map(AttachmentEntry::of).collect()),
        Err(error) if kept_none(&error) => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

/// Whether `error` says the repository keeps no attachments: a door of a test, or a server
/// of an earlier version, which does not know the service.
fn kept_none(error: &Error) -> bool {
    match error {
        Error::Refused(Refusal::Attachment(AttachmentRefusal::NotKept)) => true,
        Error::Transport(transport) => matches!(
            transport.kind,
            TransportKind::Rejected | TransportKind::NoRepository
        ),
        _ => false,
    }
}

/// The attachments of the change `change` for `urd show`: none from a repository that keeps
/// none, as a server of an earlier version, or a door of a test.
///
/// # Errors
///
/// The other failures of the repository and of the server.
pub(crate) async fn of_change<A: RepoApi>(
    api: &A,
    change: Option<ChangeId>,
    location: &Location,
) -> Result<Vec<AttachmentEntry>, Failure> {
    let Some(change) = change else {
        return Ok(Vec::new());
    };
    match api.attachments(&AttachSubject::Change(change), None).await {
        Ok(listed) => Ok(listed.iter().map(AttachmentEntry::of).collect()),
        Err(error) if kept_none(&error) => Ok(Vec::new()),
        Err(error) => Err(attach_failure(&error, location)),
    }
}
