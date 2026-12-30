//! A changeset as the reading commands show it: the shape of its object in a document, which
//! `urd log` and `urd show` share, and its text for a person.
//!
//! The document holds every field of the changeset but its file changes, in the order the
//! object declares them; an optional field is `null` when absent. Ids are whole, in
//! lowercase hex; a change id is written in its own letters, from `z` to `k`; bytes that are
//! not text (the values of `extra`, a signature) are lowercase hex. Times are the
//! milliseconds since the Unix epoch, with the offset the changeset recorded. After them, its
//! names (see [`names`]): the refs and the tags at it, in the order of names,
//! and the id in git of the commit it was imported from, `null` if it was not.
//!
//! For a person: the short id, then the refs and tags at it in parentheses (`(main, tag:
//! v1.0)`); the parents' short ids when there are several or none; when asked, the commit it
//! was imported from as a revision names it (`git#` and its first 12 digits); the changeset
//! it was grafted from, if it was (its short id); the author; the
//! time of the author, in the offset it was recorded in, never the reader's; a blank line;
//! the message, each line indented by four spaces; a blank line.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io;

use serde::Serialize;
use urd_types::agent::Agent;
use urd_types::changeset::{Changeset, Person, Provenance, Signature, SignatureScheme, Timestamp};
use urd_types::hash::Hash;
use urd_types::id::ChangesetId;

use crate::commands::commit::{SHORT_ID_DIGITS, short};
use crate::names::{self, GIT_SOURCE, Names};

/// A changeset, as a document writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ChangesetEntry {
    /// Its id.
    pub id: String,
    /// The ids of its parents, the first parent first.
    pub parents: Vec<String>,
    /// Who wrote the change.
    pub author: PersonEntry,
    /// When it was written.
    pub author_time: TimeEntry,
    /// Who made the changeset, if not the author.
    pub committer: Option<PersonEntry>,
    /// When the changeset was made, if not at the author's time.
    pub commit_time: Option<TimeEntry>,
    /// The logical change it is a version of, in letters from `z` to `k`.
    pub change_id: Option<String>,
    /// The message.
    pub message: String,
    /// Which agent made the change, if one did.
    pub provenance: Option<ProvenanceEntry>,
    /// Whether it is an automatic snapshot of a working copy.
    pub snapshot: bool,
    /// Namespaced extra data: each value in lowercase hex.
    pub extra: BTreeMap<String, String>,
    /// Its signature, if it has one.
    pub signature: Option<SignatureEntry>,
    /// The refs at it, in the order of names.
    pub refs: Vec<String>,
    /// The tags at it, in the order of names.
    pub tags: Vec<String>,
    /// The id in git of the commit it was imported from, if it was.
    pub git_commit: Option<String>,
}

/// A person, as a document writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PersonEntry {
    /// The name.
    pub name: String,
    /// The email address.
    pub email: String,
}

/// A time, as a document writes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct TimeEntry {
    /// Milliseconds since the Unix epoch, in UTC.
    pub millis: i64,
    /// The offset from UTC of the time zone it was recorded in, in minutes, east positive.
    pub offset_minutes: i16,
}

/// The provenance of a change, as a document writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ProvenanceEntry {
    /// The agent and its version.
    pub agent: String,
    /// The model, if known.
    pub model: Option<String>,
    /// The session, if known.
    pub session: Option<String>,
    /// The person the agent worked for, if any.
    pub on_behalf_of: Option<PersonEntry>,
    /// The id of the content that holds a transcript of the session, if one is stored.
    pub transcript: Option<String>,
    /// Namespaced extra data: each value in lowercase hex.
    pub extra: BTreeMap<String, String>,
}

/// A signature, as a document writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SignatureEntry {
    /// How it was made: `ssh-sig`.
    pub scheme: &'static str,
    /// The signature, in lowercase hex.
    pub bytes: String,
}

impl ChangesetEntry {
    /// The entry of the changeset `id`, which is `changeset`, with the refs and tags of
    /// `names` at it.
    pub fn of(id: ChangesetId, changeset: &Changeset, names: &Names) -> Self {
        Self {
            id: id.to_string(),
            parents: changeset.parents.iter().map(ToString::to_string).collect(),
            author: person(&changeset.author),
            author_time: time(changeset.author_time),
            committer: changeset.committer.as_ref().map(person),
            commit_time: changeset.commit_time.map(time),
            change_id: changeset.change_id.map(|id| id.to_string()),
            message: changeset.message.clone(),
            provenance: changeset.provenance.as_ref().map(provenance),
            snapshot: changeset.snapshot,
            extra: hex_map(&changeset.extra),
            signature: changeset.signature.as_ref().map(signature),
            refs: names.refs_at(id).iter().map(ToString::to_string).collect(),
            tags: names.tags_at(id).iter().map(ToString::to_string).collect(),
            git_commit: names::git_commit(changeset),
        }
    }
}

fn person(person: &Person) -> PersonEntry {
    PersonEntry {
        name: person.name.clone(),
        email: person.email.clone(),
    }
}

fn time(time: Timestamp) -> TimeEntry {
    TimeEntry {
        millis: time.millis,
        offset_minutes: time.offset_minutes,
    }
}

fn provenance(provenance: &Provenance) -> ProvenanceEntry {
    ProvenanceEntry {
        agent: provenance.agent.clone(),
        model: provenance.model.clone(),
        session: provenance.session.clone(),
        on_behalf_of: provenance.on_behalf_of.as_ref().map(person),
        transcript: provenance.transcript.map(|id| id.to_string()),
        extra: hex_map(&provenance.extra),
    }
}

fn signature(signature: &Signature) -> SignatureEntry {
    SignatureEntry {
        scheme: match signature.scheme {
            SignatureScheme::SshSig => "ssh-sig",
            // A scheme of a later version: its name comes with it.
            _ => "other",
        },
        bytes: hex(&signature.bytes),
    }
}

fn hex_map(map: &BTreeMap<String, Vec<u8>>) -> BTreeMap<String, String> {
    map.iter()
        .map(|(key, value)| (key.clone(), hex(value)))
        .collect()
}

/// `bytes` in lowercase hex.
pub(crate) fn hex(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(2 * bytes.len());
    for byte in bytes {
        let _ = write!(text, "{byte:02x}");
    }
    text
}

/// What a person is shown of a changeset besides its own fields.
#[derive(Clone, Copy, Debug)]
pub struct Shown<'a> {
    /// The refs and tags of the repository.
    pub names: &'a Names,
    /// Whether to show the commit it was imported from.
    pub imported: bool,
}

/// Writes the changeset `id`, which is `changeset`, for a person, with what `shown` says:
/// see the [module documentation](self).
///
/// # Errors
///
/// If writing to `out` fails.
pub fn write_text(
    id: ChangesetId,
    changeset: &Changeset,
    shown: Shown<'_>,
    out: &mut dyn io::Write,
) -> io::Result<()> {
    let mut text = format!("changeset {}", short(&id));
    let names: Vec<String> = shown
        .names
        .refs_at(id)
        .iter()
        .map(ToString::to_string)
        .chain(
            shown
                .names
                .tags_at(id)
                .iter()
                .map(|tag| format!("tag: {tag}")),
        )
        .collect();
    if !names.is_empty() {
        let _ = write!(text, " ({})", names.join(", "));
    }
    text.push('\n');
    if changeset.parents.len() != 1 {
        let parents: Vec<String> = changeset.parents.iter().map(short).collect();
        let parents = if parents.is_empty() {
            "none".to_owned()
        } else {
            parents.join(" ")
        };
        let _ = writeln!(text, "parents   {parents}");
    }
    if shown.imported
        && let Some(mut commit) = names::git_commit(changeset)
    {
        commit.truncate(SHORT_ID_DIGITS);
        let _ = writeln!(text, "imported  {GIT_SOURCE}#{commit}");
    }
    if let Some(from) = grafted_from(changeset) {
        let _ = writeln!(text, "grafted   {}", short(&from));
    }
    let author = &changeset.author;
    let _ = write!(text, "author    {} <{}>", author.name, author.email);
    if let Some(agent) = agent_text(changeset) {
        let _ = write!(text, ", with {agent}");
    }
    text.push('\n');
    let _ = writeln!(text, "date      {}", time_text(changeset.author_time));
    text.push('\n');
    for line in changeset.message.lines() {
        if !line.is_empty() {
            text.push_str("    ");
            text.push_str(line);
        }
        text.push('\n');
    }
    text.push('\n');
    out.write_all(text.as_bytes())
}

/// The agent that wrote `changeset` for its author, as its provenance names it: its model,
/// then its program and its id when known; the model as written if it breaks its form (a
/// changeset made before the form was checked); `None` without a model.
fn agent_text(changeset: &Changeset) -> Option<String> {
    let provenance = changeset.provenance.as_ref()?;
    match Agent::from_provenance(provenance) {
        Ok(agent) => agent.map(|agent| agent.to_string()),
        Err(_) => provenance.model.clone(),
    }
}

/// The changeset that `changeset` was grafted from, as its `extra` records it, if it was.
fn grafted_from(changeset: &Changeset) -> Option<ChangesetId> {
    let bytes = changeset.extra.get(urd_engine::GRAFT_FROM)?;
    let bytes = <[u8; Hash::LEN]>::try_from(bytes.as_slice()).ok()?;
    Some(ChangesetId::from_hash(Hash::from_bytes(bytes)))
}

/// The time `time`, for a person: its date and its time of day in the offset it was
/// recorded in, then that offset, as `2026-12-08 14:03:11 +0100`. A time that the calendar
/// can't show (beyond the year 9999, or an offset of more than a day) is shown as its
/// numbers.
pub fn time_text(time: Timestamp) -> String {
    let shown = || -> Option<String> {
        let at = jiff::Timestamp::from_millisecond(time.millis).ok()?;
        let offset = jiff::tz::Offset::from_seconds(i32::from(time.offset_minutes) * 60).ok()?;
        let zoned = at.to_zoned_datetime(jiff::tz::TimeZone::fixed(offset));
        jiff::fmt::strtime::format("%Y-%m-%d %H:%M:%S %z", &zoned).ok()
    };
    shown().unwrap_or_else(|| {
        format!(
            "{} ms after the Unix epoch, offset {} minutes",
            time.millis, time.offset_minutes
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(millis: i64, offset_minutes: i16) -> String {
        time_text(Timestamp {
            millis,
            offset_minutes,
        })
    }

    #[test]
    fn a_time_is_shown_in_the_offset_it_was_recorded_in() {
        // 2026-12-08 13:03:11 UTC.
        let millis = 1_796_734_991_000;
        assert_eq!(at(millis, 0), "2026-12-08 13:03:11 +0000");
        assert_eq!(at(millis, 60), "2026-12-08 14:03:11 +0100");
        assert_eq!(at(millis, -300), "2026-12-08 08:03:11 -0500");
        assert_eq!(at(millis, 330), "2026-12-08 18:33:11 +0530");
        assert_eq!(at(millis + 999, 0), "2026-12-08 13:03:11 +0000");
        assert_eq!(at(-1, 0), "1969-12-31 23:59:59 +0000");
    }

    #[test]
    fn a_time_beyond_the_calendar_is_shown_as_numbers() {
        assert_eq!(
            at(i64::MAX, 0),
            format!("{} ms after the Unix epoch, offset 0 minutes", i64::MAX)
        );
        assert_eq!(
            at(0, 2000),
            "0 ms after the Unix epoch, offset 2000 minutes"
        );
    }

    #[test]
    fn hex_is_lowercase_two_digits_a_byte() {
        assert_eq!(hex(&[]), "");
        assert_eq!(hex(&[0, 0x0f, 0xab, 0xff]), "000fabff");
    }
}
