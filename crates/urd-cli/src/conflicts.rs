//! The conflicts of a working copy: what a head that holds conflicts puts in its files, and
//! what the working copy records of them.
//!
//! **What is written** is what [`urd_wc::conflict`] says a working copy shows, the same in
//! a virtual working copy: one file at the path, both sides between markers, where the
//! sides are text; nothing at the path where they are not, each side beside it, whole, as
//! `PATH.~ours` and `PATH.~theirs`.
//!
//! **What is recorded.** The working copy keeps, in `.urd/wc/conflicts`, each conflicted
//! path it wrote: its conflict, its kind, and the file written (or the side files). A
//! status takes them for the head's files, so that a conflict left as written is no change,
//! and lists the conflicted paths apart: `unresolved` while the file holds markers (or a
//! side file is there), `resolved` once the markers are gone (or the side files removed),
//! by the rule of [`urd_wc::conflict::states`].
//! `urd commit` refuses a change at a conflicted path; `urd resolve` takes the files into
//! the changeset that holds the conflict, and the path leaves the record. The file goes
//! when the last conflict does.
//!
//! **Why.** A sync that held a conflict says why the other side changed its path: the
//! changesets of the other side that touched it. The record keeps what the sync of this
//! working copy answered; the repository keeps it too, with the changeset that holds the
//! conflict, so that another working copy of the workspace, or one whose record has none,
//! asks it there ([`ask_why`]).
//!
//! The record is JSON, written whole, as a new file renamed over the old one.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use urd_engine::{Error, OtherChange, RegionAccess, RepoApi, SyncConflict};
use urd_env::{Env, Fs};
use urd_types::Hash;
use urd_types::changeset::FileKind;
use urd_types::conflict::Conflict;
use urd_types::id::{ChangesetId, ConflictId, ContentId};
use urd_types::path::RepoPath;
use urd_types::tree::File;
use urd_wc::conflict::{Why, file_kind_named, file_kind_word, kind_named};
use urd_wc::{Change, read_verified};

pub use urd_wc::conflict::{Form, Held, Record, Shown, State, side_path};

use crate::commands::commit::read_failure;
use crate::config::{self, Read};
use crate::failure::{Details, Failure};
use crate::materialize::content;
use crate::repo::{engine_failure, wc_dir};
use crate::repository::Location;

/// The file of the record, in `.urd/wc`.
pub const RECORD_FILE: &str = "conflicts";

/// A changeset of the other side that touched a conflict's path.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WhyEntry {
    /// The changeset.
    pub changeset: String,
    /// Its change id, if it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change: Option<String>,
    /// Its message, cut at 4 KiB.
    pub message: String,
    /// Its author, `Name <email>`.
    pub author: String,
    /// The names of its change's attachments of the kind `plan`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plans: Vec<String>,
}

impl WhyEntry {
    /// The entry of `other`.
    pub fn of(other: &OtherChange) -> Self {
        Self {
            changeset: other.id.to_string(),
            change: other.change.map(|change| change.to_string()),
            message: other.message.clone(),
            author: format!("{} <{}>", other.author.name, other.author.email),
            plans: other.plans.iter().map(ToString::to_string).collect(),
        }
    }

    /// The entry of `why`, as a record keeps it.
    pub fn from_why(why: &Why) -> Self {
        Self {
            changeset: why.changeset.clone(),
            change: why.change.clone(),
            message: why.message.clone(),
            author: why.author.clone(),
            plans: why.plans.clone(),
        }
    }

    /// What a record keeps of it.
    pub fn why(&self) -> Why {
        Why {
            changeset: self.changeset.clone(),
            change: self.change.clone(),
            message: self.message.clone(),
            author: self.author.clone(),
            plans: self.plans.clone(),
        }
    }
}

/// A conflict a sync on the server held in a changeset of the workspace.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct HeldEntry {
    /// Its path.
    pub path: String,
    /// The changeset that holds it.
    pub changeset: String,
    /// The conflict object.
    pub conflict: String,
    /// How its sides clash, as a land's refusal names it: `both-changed`,
    /// `delete-change`, `binary`, `kind`, `too-large`, `time-limit` or `needs-command`.
    pub kind: &'static str,
    /// Why the other side changed it.
    pub why: Vec<WhyEntry>,
}

impl HeldEntry {
    /// The entry of `held`.
    pub fn of(held: &SyncConflict) -> Self {
        let why = held
            .about
            .context
            .as_ref()
            .map_or_else(Vec::new, |context| {
                context.why.iter().map(WhyEntry::of).collect()
            });
        Self {
            path: held.about.path.as_str().to_owned(),
            changeset: held.changeset.to_string(),
            conflict: held.conflict.to_string(),
            kind: crate::commands::land::conflict_entries(std::slice::from_ref(&held.about))
                .first()
                .map_or("other", |entry| entry.kind),
            why,
        }
    }

    /// Its line for a person.
    pub fn text(&self) -> String {
        let short = self.changeset.get(..12).unwrap_or(&self.changeset);
        format!("conflict at {} ({}), held by {short}", self.path, self.kind)
    }
}

/// Gives each conflict of `record` that has no why the one the repository keeps with
/// `head`, whose tree holds the conflicts: what the sync that held it answered, in
/// whichever working copy it ran. Nothing is asked if each has one, or none is held. The
/// record on disk is left as it is.
///
/// # Errors
///
/// The failure of the call of `api`.
pub async fn ask_why<A: RepoApi>(
    record: &mut Record,
    api: &A,
    head: Option<ChangesetId>,
) -> Result<(), Error> {
    let Some(head) = head.filter(|_| record.held.values().any(|shown| shown.why.is_empty())) else {
        return Ok(());
    };
    for kept in api.conflicts(head).await? {
        match record.held.get_mut(&kept.path) {
            Some(shown) if shown.why.is_empty() && shown.conflict == kept.conflict => {
                shown.why = kept.why.iter().map(|why| WhyEntry::of(why).why()).collect();
            }
            _ => {}
        }
    }
    Ok(())
}

/// How each conflict of `record` stands in the working copy at `location`, whose status
/// found `changes` against the head, the files written for the conflicts taken for the
/// head's: in the order of paths. A file at a conflicted path that changed is read again
/// for its markers, as a link where the system makes none if `links` says so.
///
/// # Errors
///
/// `changed-during-read` if a file is no longer what the status said; `io` if it can't be
/// read.
pub async fn states<E: Env>(
    env: &E,
    location: &Location,
    record: &Record,
    changes: &[Change],
    links: bool,
) -> Result<Vec<Held>, Failure> {
    urd_wc::conflict::states(record, changes, |path: &RepoPath, now| {
        let path = path.clone();
        async move {
            read_verified(env, &location.top, &path, &now, links)
                .await
                .map_err(|error| read_failure(error, &path, location, &location.top, "status"))
        }
    })
    .await
}

/// The refusal of a commit, or an amend, of `changes` where a change is at a path of
/// `record`, or at one of the side files written for it: `conflicted`, naming the paths, the
/// first ten; `None` if none is.
pub fn refusal(record: &Record, changes: &[Change], what: &str) -> Option<Failure> {
    conflicted(&record.touched(changes), what)
}

/// The refusal of a commit, or an amend, of changes that touch the conflicted paths
/// `paths`, in the order of paths: `conflicted`, naming them, the first ten; `None` if
/// there are none.
pub fn conflicted(paths: &[RepoPath], what: &str) -> Option<Failure> {
    let first = paths.first()?;
    let named: Vec<String> = paths
        .iter()
        .take(crate::commands::sync::SHOWN_PATHS)
        .map(|path| path.as_str().to_owned())
        .collect();
    let message = match paths.len() {
        1 => format!("`{first}` holds a conflict of the head: {what} can't take it"),
        n => {
            format!("{n} paths hold conflicts of the head, `{first}` first: {what} can't take them")
        }
    };
    Some(Failure::new(
        message,
        Some(format!(
            "`urd resolve {first}` puts what it holds into the changeset that holds the \
             conflict; or leave the path out by naming the others"
        )),
        Details::Conflicted { paths: named },
    ))
}

/// What the working copy writes for `conflict`, at `path`: the form, and each file to write
/// with its path, kind and bytes. The contents are read through `api` in the namespace
/// `regions` gives the path.
///
/// # Errors
///
/// The failures of the calls of `api`; a repository that lacks a content is a failure of
/// the server, as for any file.
pub(crate) async fn render<A: RepoApi>(
    api: &A,
    regions: &RegionAccess,
    location: &Location,
    path: &RepoPath,
    conflict: &Conflict,
) -> Result<(Form, Vec<(RepoPath, FileKind, Vec<u8>)>), Failure> {
    let read = |file: File| async move { content(api, regions, &file, path, location).await };
    let rendered = urd_wc::conflict::render(conflict, read).await?;
    if let (Form::Markers(file), Some(bytes)) = (rendered.form, rendered.bytes) {
        return Ok((rendered.form, vec![(path.clone(), file.kind, bytes)]));
    }
    let mut writes = Vec::new();
    for (at, file) in rendered.form.files(path) {
        writes.push((at, file.kind, read(file).await?));
    }
    Ok((rendered.form, writes))
}

/// The conflict object `id`, of the conflict at `path`, read through `api` in the namespace
/// `regions` gives the path.
///
/// # Errors
///
/// The failures of the call; a repository that lacks it is a failure of the server.
pub(crate) async fn object<A: RepoApi>(
    api: &A,
    regions: &RegionAccess,
    location: &Location,
    path: &RepoPath,
    id: ConflictId,
) -> Result<Conflict, Failure> {
    match api.read_conflict_in(&regions.namespace_of(path), id).await {
        Ok(Some(conflict)) => Ok(conflict),
        Ok(None) => Err(engine_failure(
            &Error::Transport(urd_engine::Transport {
                kind: urd_engine::TransportKind::Malformed,
                detail: format!("the server lacks the conflict of {path}, {id}"),
            }),
            location,
        )),
        Err(error) => Err(engine_failure(&error, location)),
    }
}

/// The file of the record of the working copy at `location`.
pub fn file(location: &Location) -> PathBuf {
    wc_dir(location).join(RECORD_FILE)
}

/// The record of the working copy at `location`: empty if it has none.
///
/// # Errors
///
/// `damaged-repository` if the file does not read as a record; `io` if it can't be read.
pub async fn read<E: Env>(env: &E, location: &Location) -> Result<Record, Failure> {
    let path = file(location);
    let (fs, at) = (env.fs().clone(), path.clone());
    let read = env
        .blocking(move || config::read_capped(&fs, &at))
        .await
        .map_err(|error| Failure::io("can't read", Some(&path), &error))?;
    let bytes = match read {
        Read::Missing => return Ok(Record::default()),
        Read::Bytes(bytes) => bytes,
        Read::TooLarge => return Err(damaged(&path, "it is too large")),
    };
    let lines: RecordLines =
        serde_json::from_slice(&bytes).map_err(|error| damaged(&path, &error.to_string()))?;
    lines.record().map_err(|why| damaged(&path, &why))
}

/// Writes `record` as the record of the working copy at `location`, durably; removes the
/// file where the record is empty.
///
/// # Errors
///
/// `io` if the disk fails: then the file is as it was.
pub async fn write<E: Env>(env: &E, location: &Location, record: &Record) -> Result<(), Failure> {
    let (fs, dir, path) = (env.fs().clone(), wc_dir(location), file(location));
    if record.held.is_empty() {
        return env
            .blocking(move || match fs.remove_file(&path) {
                Ok(()) => fs
                    .sync_dir(&dir)
                    .map_err(|error| Failure::io("can't write", Some(&dir), &error)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(Failure::io("can't remove", Some(&path), &error)),
            })
            .await;
    }
    let bytes = serde_json::to_vec_pretty(&RecordLines::of(record)).unwrap_or_default();
    env.blocking(move || config::write_durably(&fs, &dir, &path, &bytes))
        .await
}

/// The failure of a record at `path` that does not read, as `why` says.
fn damaged(path: &std::path::Path, why: &str) -> Failure {
    Failure::new(
        format!(
            "the record of the working copy's conflicts, {}, does not read: {why}",
            path.display()
        ),
        None,
        Details::DamagedRepository {
            path: path.to_path_buf(),
        },
    )
}

/// The record as its file holds it.
#[derive(Debug, Serialize, Deserialize)]
struct RecordLines {
    conflicts: Vec<ShownLine>,
}

/// A conflicted path as the file holds it.
#[derive(Debug, Serialize, Deserialize)]
struct ShownLine {
    path: String,
    conflict: String,
    kind: String,
    form: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    file: Option<FileLine>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ours: Option<FileLine>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    theirs: Option<FileLine>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    why: Vec<WhyEntry>,
}

/// A file as the file of the record holds it.
#[derive(Debug, Serialize, Deserialize)]
struct FileLine {
    content: String,
    size: u64,
    kind: String,
}

impl RecordLines {
    fn of(record: &Record) -> Self {
        let line = |file: Option<File>| {
            file.map(|file| FileLine {
                content: file.content.to_string(),
                size: file.size,
                kind: file_kind_word(file.kind).to_owned(),
            })
        };
        let conflicts = record
            .held
            .iter()
            .map(|(path, shown)| {
                let (file, ours, theirs) = match shown.form {
                    Form::Markers(file) => (Some(file), None, None),
                    Form::Sides { ours, theirs } => (None, ours, theirs),
                };
                ShownLine {
                    path: path.as_str().to_owned(),
                    conflict: shown.conflict.to_string(),
                    kind: shown.kind.word().to_owned(),
                    form: shown.form.word().to_owned(),
                    file: line(file),
                    ours: line(ours),
                    theirs: line(theirs),
                    why: shown.why.iter().map(WhyEntry::from_why).collect(),
                }
            })
            .collect();
        Self { conflicts }
    }

    fn record(self) -> Result<Record, String> {
        let mut record = Record::default();
        for line in self.conflicts {
            let path = RepoPath::new(&line.path).map_err(|error| format!("a path: {error}"))?;
            let conflict = ConflictId::from_hash(hash(&line.conflict)?);
            let kind = kind_named(&line.kind)
                .ok_or_else(|| format!("an unknown kind of conflict: {:?}", line.kind))?;
            let file = |file: Option<FileLine>| file.as_ref().map(file_of).transpose();
            let form = match line.form.as_str() {
                "markers" => Form::Markers(file(line.file)?.ok_or("markers without a file")?),
                "sides" => Form::Sides {
                    ours: file(line.ours)?,
                    theirs: file(line.theirs)?,
                },
                other => return Err(format!("an unknown form: {other:?}")),
            };
            record.held.insert(
                path,
                Shown {
                    conflict,
                    kind,
                    form,
                    why: line.why.iter().map(WhyEntry::why).collect(),
                },
            );
        }
        Ok(record)
    }
}

/// The hash `text` writes.
fn hash(text: &str) -> Result<Hash, String> {
    text.parse::<Hash>()
        .map_err(|_| format!("not an id: {text:?}"))
}

/// The file `line` names.
fn file_of(line: &FileLine) -> Result<File, String> {
    let kind = file_kind_named(&line.kind)
        .ok_or_else(|| format!("an unknown kind of file: {:?}", line.kind))?;
    Ok(File {
        content: ContentId::from_hash(hash(&line.content)?),
        size: line.size,
        kind,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]

    use urd_types::conflict::Kind;

    use super::*;

    fn file(byte: u8, kind: FileKind) -> File {
        File {
            content: ContentId::from_hash(Hash::from_bytes([byte; Hash::LEN])),
            size: u64::from(byte),
            kind,
        }
    }

    #[test]
    fn a_record_reads_back_as_it_was_written_and_names_its_side_files() {
        let conflict = |byte| ConflictId::from_hash(Hash::from_bytes([byte; Hash::LEN]));
        let path = |text| RepoPath::new(text).unwrap();
        let record = Record {
            held: [
                (
                    path("a b/c"),
                    Shown {
                        conflict: conflict(1),
                        kind: Kind::BothChanged,
                        form: Form::Markers(file(2, FileKind::Executable)),
                        why: vec![Why {
                            changeset: "c".repeat(64),
                            change: None,
                            message: "theirs".to_owned(),
                            author: "Ada <ada@example.com>".to_owned(),
                            plans: vec!["p".to_owned()],
                        }],
                    },
                ),
                (
                    path("d"),
                    Shown {
                        conflict: conflict(3),
                        kind: Kind::Binary,
                        form: Form::Sides {
                            ours: Some(file(4, FileKind::Regular)),
                            theirs: None,
                        },
                        why: Vec::new(),
                    },
                ),
            ]
            .into(),
        };
        let bytes = serde_json::to_vec(&RecordLines::of(&record)).unwrap();
        let lines: RecordLines = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(lines.record().unwrap(), record);
        assert_eq!(record.holds(&path("d.~ours")), Some(&path("d")));
        assert_eq!(record.holds(&path("d.~theirs")), Some(&path("d")));
        assert_eq!(record.holds(&path("a b/c")), Some(&path("a b/c")));
        assert_eq!(record.holds(&path("a b/c.~ours")), None);
        assert_eq!(
            record.files().into_keys().collect::<Vec<_>>(),
            [path("a b/c"), path("d.~ours")]
        );
    }
}
