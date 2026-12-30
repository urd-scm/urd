//! `urd attest` and `urd attestations`: what people and machines vouch for, about a
//! changeset's change or its tree.
//!
//! An attestation says that its author vouches for something of a kind (`approval`,
//! `ci/linux`, `security-review`). It is about a changeset's change, named by its patch id,
//! which a clean rebase keeps, so that an approval holds after one and breaks with any
//! change to the files; or, with `--tree`, about the changeset's tree, its exact files, as
//! CI says of what it built. Its author is the user the repository knows the caller as:
//! the user of the token on a server, the configured name (`user.name`) in a local
//! repository. Each says whether its author wrote the repository when they made it: on a
//! server, whether their token wrote it; in a local repository, always. Whether an
//! attestation counts is for the rules of a ref to say: only a writer's approval counts.
//!
//! - `urd attest REVISION [--kind KIND] [--tree] [--note TEXT] [--expires WHEN]` attests
//!   the change of `REVISION`, or its tree, as `KIND` (`approval` if absent). The same
//!   author attesting the same kind of the same subject again replaces the attestation.
//!   `WHEN` is a span from now (`30m`, `12h`, `7d`, `2w`) or a time (`2027-01-31`, the
//!   start of that day in UTC, or `2027-01-31T12:00:00+01:00`).
//! - `urd attest --tree-id TREE [--kind KIND] [--note TEXT] [--expires WHEN]` attests the
//!   tree of that id, which no changeset need have: the tree a land refused onto a ref
//!   that needs a tested tree names, which CI fetches, builds and attests.
//! - `urd attest --revoke REVISION [--kind KIND] [--tree] [--by USER]` revokes the
//!   attestation of that kind by `USER` (the caller if absent): it stays, with who revoked
//!   it and when. On a server, an attestation is revoked by its author or with a token that
//!   administers the repository.
//! - `urd attestations [REVISION]` lists the attestations of the change of `REVISION` (`@`
//!   if absent) and of its tree, revoked and expired ones included, each list by kind then
//!   by author, an author who did not write the repository marked `(reader)`. `urd show`
//!   lists them too.
//!
//! The answers are the documents `urd.attest.v1` (an attestation made or revoked) and
//! `urd.attestations.v1`. Times are milliseconds since the Unix epoch.

use std::fmt::Write as _;
use std::io;
use std::time::UNIX_EPOCH;

use serde::Serialize;
use urd_engine::{
    About, Attestation, AttestationRefusal, Attestations, Error, Refusal, RepoApi, Subject,
    TransportKind,
};
use urd_env::Env;
use urd_types::agent::Agent;
use urd_types::changeset::Timestamp;
use urd_types::id::{ChangesetId, TreeId};

use crate::changeset::time_text;
use crate::cli::{AttestArgs, AttestationsArgs};
use crate::commands::commit::{SHORT_ID_DIGITS, short};
use crate::context::Context;
use crate::failure::{Details, Failure};
use crate::output::{Answer, Document};
use crate::repo::{self, Access, FAULT_HINT, engine_failure};
use crate::repository::Location;
use crate::resolve::Resolver;

/// When an attestation stops holding, as `--expires` gives it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Expiry {
    /// This many milliseconds after the command runs.
    In(i64),
    /// At this time, in milliseconds since the Unix epoch.
    At(i64),
}

impl Expiry {
    /// The expiry `text` names: a span from now, a whole number then `m` (minutes), `h`
    /// (hours), `d` (days of 24 hours) or `w` (weeks); or a time, a date (the start of that
    /// day in UTC) or a date and a time with an offset, as RFC 3339 writes them.
    ///
    /// # Errors
    ///
    /// For a person, why `text` is neither.
    pub fn parse(text: &str) -> Result<Self, String> {
        let text = text.trim();
        if let Some(span) = span_millis(text) {
            return span.map(Self::In);
        }
        if let Ok(at) = text.parse::<jiff::Timestamp>() {
            return Ok(Self::At(at.as_millisecond()));
        }
        if let Ok(date) = text.parse::<jiff::civil::Date>() {
            let start = date
                .to_zoned_datetime(jiff::tz::TimeZone::UTC)
                .map_err(|error| format!("not a time: {error}"))?;
            return Ok(Self::At(start.timestamp().as_millisecond()));
        }
        Err(format!(
            "not a span or a time: {text:?}; give a span from now, as 7d, 12h or 30m, or a time, \
             as 2027-01-31 or 2027-01-31T12:00:00Z"
        ))
    }

    /// The time it names, in milliseconds since the Unix epoch, for a command that runs at
    /// `now`.
    fn at(self, now: i64) -> i64 {
        match self {
            Self::In(span) => now.saturating_add(span),
            Self::At(at) => at,
        }
    }
}

/// The milliseconds of the span `text`, if it is written as one (digits, then a unit); an
/// error if its number is too large.
fn span_millis(text: &str) -> Option<Result<i64, String>> {
    let unit = text.chars().last()?;
    let digits = text.get(..text.len() - unit.len_utf8())?;
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let per: i64 = match unit {
        'm' => 60_000,
        'h' => 3_600_000,
        'd' => 86_400_000,
        'w' => 7 * 86_400_000,
        _ => return None,
    };
    Some(
        digits
            .parse::<i64>()
            .ok()
            .and_then(|count| count.checked_mul(per))
            .ok_or_else(|| format!("a span too long: {text}")),
    )
}

/// An attestation, as a document writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AttestationEntry {
    /// What it is about: `change` or `tree`.
    pub about: &'static str,
    /// The id of what it is about, in hexadecimal: the patch id of a change, the id of a
    /// tree.
    pub subject: String,
    /// Its kind.
    pub kind: String,
    /// Its author.
    pub by: String,
    /// When it was made, or last made again.
    pub made: i64,
    /// When it stops holding, if it does.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires: Option<i64>,
    /// What its author says of it, if anything.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Who revoked it and when, if it is revoked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revoked: Option<RevokedEntry>,
    /// Where it stands at the time of the answer: `holds`, `expired` or `revoked`.
    pub state: &'static str,
    /// Whether its author wrote the repository when they made it: only a writer's approval
    /// counts toward a ref's rule of approvals.
    pub writer: bool,
    /// The agent that made it for its author, as it named itself; absent for the author's
    /// own.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentEntry>,
}

/// An agent, as a document writes it: its model, its id and its program, each of the last
/// two absent if it gave none.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AgentEntry {
    /// Its model, `provider,family,version`.
    pub model: String,
    /// Its id.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Its program and its version.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub program: Option<String>,
}

impl AgentEntry {
    /// The entry of `agent`.
    pub fn of(agent: &Agent) -> Self {
        Self {
            model: agent.model.to_string(),
            id: agent.id.as_ref().map(ToString::to_string),
            program: agent.program.as_ref().map(ToString::to_string),
        }
    }
}

/// Who revoked an attestation and when, as a document writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RevokedEntry {
    /// Who.
    pub by: String,
    /// When.
    pub millis: i64,
}

impl AttestationEntry {
    /// The entry of `attestation`, as it stands at `now`.
    pub fn of(attestation: &Attestation, now: i64) -> Self {
        let (about, subject) = match attestation.subject {
            Subject::Change(patch) => ("change", patch.to_string()),
            Subject::Tree(tree) => ("tree", tree.to_string()),
        };
        let state = if attestation.revoked.is_some() {
            "revoked"
        } else if attestation.is_expired_at(now) {
            "expired"
        } else {
            "holds"
        };
        Self {
            about,
            subject,
            kind: attestation.kind.to_string(),
            by: attestation.by.clone(),
            made: attestation.made,
            expires: attestation.expires,
            note: attestation.note.clone(),
            revoked: attestation.revoked.as_ref().map(|revoked| RevokedEntry {
                by: revoked.by.clone(),
                millis: revoked.millis,
            }),
            state,
            writer: attestation.writer,
            agent: attestation.agent.as_ref().map(AgentEntry::of),
        }
    }

    /// Its author, as a line for a person names them: with the agent that made it for
    /// them, and marked if they did not write the repository.
    fn author(&self) -> String {
        let mut author = self.named();
        if !self.writer {
            author.push_str(" (reader)");
        }
        author
    }

    /// Its author, with the agent that made it for them, if one did: `bob, with MODEL
    /// (PROGRAM, id ID)`.
    fn named(&self) -> String {
        let mut author = self.by.clone();
        if let Some(agent) = &self.agent {
            let _ = write!(author, ", with {}", agent.model);
            let more: Vec<String> = agent
                .program
                .iter()
                .cloned()
                .chain(agent.id.iter().map(|id| format!("id {id}")))
                .collect();
            if !more.is_empty() {
                let _ = write!(author, " ({})", more.join(", "));
            }
        }
        author
    }

    /// The entry as a line for a person, its columns `width` wide: kind, author, time, then
    /// what else is known.
    fn line(&self, widths: (usize, usize), offset: i16) -> String {
        let when = |millis| {
            time_text(Timestamp {
                millis,
                offset_minutes: offset,
            })
        };
        let mut line = format!(
            "  {:<kinds$}  {:<users$}  {}",
            self.kind,
            self.author(),
            when(self.made),
            kinds = widths.0,
            users = widths.1
        );
        if let Some(revoked) = &self.revoked {
            let _ = write!(line, "  revoked by {} {}", revoked.by, when(revoked.millis));
        } else if let Some(expires) = self.expires {
            let word = if self.state == "expired" {
                "expired"
            } else {
                "expires"
            };
            let _ = write!(line, "  {word} {}", when(expires));
        }
        if let Some(note) = &self.note {
            let first = note.lines().next().unwrap_or_default();
            let _ = write!(line, "  {first}");
        }
        line
    }
}

/// The width of the kinds and of the authors of `entries`, for their columns.
fn widths(entries: &[&AttestationEntry]) -> (usize, usize) {
    let width = |column: fn(&AttestationEntry) -> String| {
        entries
            .iter()
            .map(|entry| column(entry).chars().count())
            .max()
            .unwrap_or(0)
    };
    (
        width(|entry| entry.kind.clone()),
        width(AttestationEntry::author),
    )
}

// ---------------------------------------------------------------------------------------
// `urd attest`.

/// The answer of `urd attest`: an attestation as the repository keeps it, made or revoked.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Attested {
    /// The changeset named; none for a tree named by its id (`--tree-id`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changeset: Option<String>,
    /// The attestation.
    pub attestation: AttestationEntry,
    /// The offset from UTC of the times for a person, in minutes.
    #[serde(skip)]
    pub offset: i16,
}

impl Document for Attested {
    const SCHEMA: &'static str = "urd.attest.v1";
}

impl Answer for Attested {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        let attestation = &self.attestation;
        let subject = attestation
            .subject
            .get(..SHORT_ID_DIGITS)
            .unwrap_or(&attestation.subject);
        let what = match &self.changeset {
            Some(changeset) => format!(
                "{} by {} of the {} of {} ({} {subject})",
                attestation.kind,
                attestation.named(),
                attestation.about,
                changeset.get(..SHORT_ID_DIGITS).unwrap_or(changeset),
                if attestation.about == "change" {
                    "patch"
                } else {
                    "tree"
                }
            ),
            None => format!(
                "{} by {} of the tree {}",
                attestation.kind,
                attestation.named(),
                attestation.subject
            ),
        };
        let when = |millis| {
            time_text(Timestamp {
                millis,
                offset_minutes: self.offset,
            })
        };
        match (&attestation.revoked, attestation.expires) {
            (Some(revoked), _) => writeln!(
                out,
                "revoked {what}, by {} {}",
                revoked.by,
                when(revoked.millis)
            ),
            (None, Some(expires)) if attestation.state == "expired" => {
                writeln!(out, "attested {what}, expired {}", when(expires))
            }
            (None, Some(expires)) => writeln!(out, "attested {what}, until {}", when(expires)),
            (None, None) => writeln!(out, "attested {what}"),
        }
    }
}

/// Runs `urd attest`: makes or revokes an attestation.
///
/// # Errors
///
/// The failures of the revision; `no-identity` in a local repository without a configured
/// name; `rejected` for a note too long (`note-too-long`) or a revocation of an attestation
/// that is not there (`no-such-attestation`); `denied` for a revocation of another's
/// attestation without a token that administers the repository; the failures of the
/// repository and of the server.
pub async fn run<E: Env>(args: &AttestArgs, context: &mut Context<E>) -> Result<Attested, Failure> {
    let agent = crate::agent::agent(&args.provenance, context.vars())?;
    let agent = agent.as_ref();
    let location = context.repository().await?;
    let offset = context.utc_offset().unwrap_or(0);
    let now = millis_now(context.env());
    let opened = repo::open_api(context, &location, Access::Writing).await?;
    let local = opened.remote().is_none();
    let done = async {
        let id = match (&args.revision, args.tree_id) {
            (_, Some(tree)) => {
                return tree_attestation(&opened.engine, args, (tree, agent), now)
                    .await
                    .map(|kept| (None, kept))
                    .map_err(|error| tree_failure(&error, tree, &location));
            }
            (Some(revision), None) => {
                Resolver::new(&opened.engine, &location)
                    .parse(revision)
                    .await?
            }
            (None, None) => return Err(no_subject()),
        };
        let about = if args.tree {
            About::Tree
        } else {
            About::Change
        };
        let kept = if args.revoke {
            let by = match &args.by {
                Some(by) => Some(by.clone()),
                None => opened
                    .engine
                    .caller()
                    .await
                    .map_err(|error| engine_failure(&error, &location))?,
            };
            match by {
                Some(by) => {
                    opened
                        .engine
                        .revoke(id, about, &args.kind, &by, agent)
                        .await
                }
                None => Err(Error::Refused(Refusal::Attestation(
                    AttestationRefusal::NoUser,
                ))),
            }
        } else {
            let expires = args.expires.map(|expiry| expiry.at(now));
            opened
                .engine
                .attest(id, about, &args.kind, args.note.as_deref(), expires, agent)
                .await
        };
        kept.map(|kept| (Some(id), kept))
            .map_err(|error| attest_failure(&error, id, &location))
    }
    .await;
    opened.close(context).await;
    let (id, kept) = match done {
        Ok(done) => done,
        // No one to name as the author: in a local repository, a name to configure.
        Err(failure) if local && is_no_user(&failure) => {
            return Err(context.identity().await.err().unwrap_or(failure));
        }
        Err(failure) => return Err(failure),
    };
    let at = kept
        .revoked
        .as_ref()
        .map_or(kept.made, |revoked| revoked.millis);
    Ok(Attested {
        changeset: id.map(|id| id.to_string()),
        attestation: AttestationEntry::of(&kept, at),
        offset,
    })
}

/// Makes or revokes, as `args` say, the attestation of the tree `tree`, named by its id,
/// through `api`, for a command that runs at `now`.
async fn tree_attestation<A: RepoApi>(
    api: &A,
    args: &AttestArgs,
    (tree, agent): (TreeId, Option<&Agent>),
    now: i64,
) -> Result<Attestation, Error> {
    if !args.revoke {
        let expires = args.expires.map(|expiry| expiry.at(now));
        return api
            .attest_tree(tree, &args.kind, args.note.as_deref(), expires, agent)
            .await;
    }
    let by = match &args.by {
        Some(by) => Some(by.clone()),
        None => api.caller().await?,
    };
    match by {
        Some(by) => api.revoke_tree(tree, &args.kind, &by, agent).await,
        None => Err(Error::Refused(Refusal::Attestation(
            AttestationRefusal::NoUser,
        ))),
    }
}

/// The failure of a call on an attestation of the tree `tree`, named by its id: `rejected`
/// for a tree the repository does not hold, else as [`attest_failure`] says.
fn tree_failure(error: &Error, tree: TreeId, location: &Location) -> Failure {
    if let Error::Refused(Refusal::UnknownTree { .. }) = error {
        return Failure::new(
            format!("the repository holds no tree {tree}"),
            Some(
                "a land refused for want of an attestation names the tree it would move the \
                 ref to: give that id"
                    .to_owned(),
            ),
            Details::Rejected {
                reason: "unknown-tree",
                changeset: None,
                path: None,
            },
        );
    }
    // No changeset to name: the failure of the tree's id, without one.
    let mut failure = attest_failure(error, ChangesetId::from_hash(tree.hash()), location);
    if let Details::Rejected { changeset, .. } = &mut *failure.details {
        *changeset = None;
    }
    if matches!(
        error,
        Error::Refused(Refusal::Attestation(AttestationRefusal::Missing { .. }))
    ) {
        failure.hint = Some(
            "`urd attestations REVISION` lists the attestations of a changeset and of its tree"
                .to_owned(),
        );
    }
    failure
}

/// The failure of a line that names neither a changeset nor a tree, which the parser
/// refuses first.
fn no_subject() -> Failure {
    Failure::new(
        "name a changeset, or a tree with --tree-id",
        None,
        Details::Usage {
            problem: "missing-argument",
            argument: Some("REVISION".to_owned()),
            value: None,
            suggestions: Vec::new(),
        },
    )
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

/// The time of the environment, in milliseconds since the Unix epoch.
fn millis_now<E: Env>(env: &E) -> i64 {
    env.now().duration_since(UNIX_EPOCH).map_or(0, |since| {
        i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
    })
}

/// What a failure of a call on an attestation of the changeset `id` is: `rejected` for a
/// rule of attestations, `denied` for a revocation of another's, or the failures of
/// [`engine_failure`].
fn attest_failure(error: &Error, id: ChangesetId, location: &Location) -> Failure {
    let Error::Refused(Refusal::Attestation(why)) = error else {
        return engine_failure(error, location);
    };
    let (reason, hint) = match why {
        AttestationRefusal::NotAuthor { by } => {
            return Failure::new(
                error.to_string(),
                Some(format!(
                    "an attestation is revoked by its author, {by}, or with a token that \
                     administers the repository"
                )),
                Details::Denied {
                    detail: format!("not the author of the attestation, {by}"),
                },
            );
        }
        AttestationRefusal::NotKept => (
            "not-kept",
            "the server is of an earlier version, which keeps no attestations".to_owned(),
        ),
        AttestationRefusal::NoUser => (
            "no-user",
            "the repository knows no user to name as the author: on a server, log in with a \
             token"
                .to_owned(),
        ),
        AttestationRefusal::BadUser { .. } => (
            "bad-user",
            "the user's name breaks the rules of a user: no comma, no control character".to_owned(),
        ),
        AttestationRefusal::NoteTooLong { max, .. } => (
            "note-too-long",
            format!("give a note of at most {max} bytes"),
        ),
        AttestationRefusal::Missing { .. } => (
            "no-such-attestation",
            format!(
                "`urd attestations {}` lists the attestations of the changeset",
                short(&id)
            ),
        ),
        // A rule of a later server.
        _ => ("other", FAULT_HINT.to_owned()),
    };
    Failure::new(
        format!("the repository refused the attestation: {why}"),
        Some(hint),
        Details::Rejected {
            reason,
            changeset: Some(id.to_string()),
            path: None,
        },
    )
}

// ---------------------------------------------------------------------------------------
// `urd attestations`.

/// The attestations of a changeset, as a document writes them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AttestationsEntry {
    /// The patch id of its change, in hexadecimal.
    pub patch: String,
    /// The id of its tree.
    pub tree: String,
    /// The attestations of its change, by kind, then by author.
    pub of_change: Vec<AttestationEntry>,
    /// The attestations of its tree, by kind, then by author.
    pub of_tree: Vec<AttestationEntry>,
    /// When the repository read them: what each `state` is measured at.
    pub now: i64,
}

impl AttestationsEntry {
    /// The entry of `listed`.
    pub fn of(listed: &Attestations) -> Self {
        let entries = |list: &[Attestation]| {
            list.iter()
                .map(|attestation| AttestationEntry::of(attestation, listed.now))
                .collect()
        };
        Self {
            patch: listed.patch.to_string(),
            tree: listed.tree.to_string(),
            of_change: entries(&listed.of_change),
            of_tree: entries(&listed.of_tree),
            now: listed.now,
        }
    }

    /// Whether there are none.
    pub fn is_empty(&self) -> bool {
        self.of_change.is_empty() && self.of_tree.is_empty()
    }

    /// The text for a person: the attestations of the change, then those of the tree, each
    /// under its subject; nothing if there are none.
    pub fn text(&self, offset: i16) -> String {
        let all: Vec<&AttestationEntry> = self.of_change.iter().chain(&self.of_tree).collect();
        let widths = widths(&all);
        let mut text = String::new();
        for (what, id, list) in [
            ("change", &self.patch, &self.of_change),
            ("tree", &self.tree, &self.of_tree),
        ] {
            if list.is_empty() {
                continue;
            }
            let id = id.get(..SHORT_ID_DIGITS).unwrap_or(id);
            let _ = writeln!(text, "attestations of the {what} {id}:");
            for entry in list {
                let _ = writeln!(text, "{}", entry.line(widths, offset));
            }
        }
        text
    }
}

/// The answer of `urd attestations`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Listed {
    /// The changeset named.
    pub changeset: String,
    /// Its attestations.
    #[serde(flatten)]
    pub attestations: AttestationsEntry,
    /// The offset from UTC of the times for a person, in minutes.
    #[serde(skip)]
    pub offset: i16,
}

impl Document for Listed {
    const SCHEMA: &'static str = "urd.attestations.v1";
}

impl Answer for Listed {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        if self.attestations.is_empty() {
            let changeset = self
                .changeset
                .get(..SHORT_ID_DIGITS)
                .unwrap_or(&self.changeset);
            return writeln!(
                out,
                "no attestations of the change or of the tree of {changeset}"
            );
        }
        out.write_all(self.attestations.text(self.offset).as_bytes())
    }
}

/// Runs `urd attestations`.
///
/// # Errors
///
/// The failures of the revision; `rejected` (`not-kept`) on a server of an earlier
/// version; the failures of the repository and of the server.
pub async fn list<E: Env>(
    args: &AttestationsArgs,
    context: &mut Context<E>,
) -> Result<Listed, Failure> {
    let location = context.repository().await?;
    let offset = context.utc_offset().unwrap_or(0);
    let opened = repo::open_api(context, &location, Access::Reading).await?;
    let listed = async {
        let text = args.revision.as_deref().unwrap_or("@");
        let id = Resolver::new(&opened.engine, &location).parse(text).await?;
        let listed = opened
            .engine
            .attestations(id)
            .await
            .map_err(|error| attest_failure(&error, id, &location))?;
        Ok(Listed {
            changeset: id.to_string(),
            attestations: AttestationsEntry::of(&listed),
            offset,
        })
    }
    .await;
    opened.close(context).await;
    listed
}

/// The attestations of the changeset `id` for `urd show`: none from a repository that keeps
/// none, as a server of an earlier version, or a door of a test.
///
/// # Errors
///
/// The other failures of the repository and of the server.
pub(crate) async fn of_changeset<A: RepoApi>(
    api: &A,
    id: ChangesetId,
    location: &Location,
) -> Result<Option<AttestationsEntry>, Failure> {
    match api.attestations(id).await {
        Ok(listed) => Ok(Some(AttestationsEntry::of(&listed))),
        Err(Error::Refused(Refusal::Attestation(AttestationRefusal::NotKept))) => Ok(None),
        // A server of an earlier version, which does not know the service.
        Err(Error::Transport(transport))
            if matches!(
                transport.kind,
                TransportKind::Rejected | TransportKind::NoRepository
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(attest_failure(&error, id, location)),
    }
}
