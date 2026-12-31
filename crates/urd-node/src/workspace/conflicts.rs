//! The conflicts the head of a virtual working copy holds, as a materialized working copy
//! keeps them ([`urd_wc::conflict`]): what its record keeps of each, how its status lists
//! them, the refusal of a commit that touches them, and what a resolution takes and writes.
//!
//! The record of a working copy names each conflicted path its mount shows: its conflict,
//! its kind, the files shown (one file of markers, or the sides beside the path), and why
//! the other side changed the path, as the sync that held it answered. A move names in its
//! record, before it starts, the conflicts of where it goes, as the server says, with why;
//! once moved, the record keeps those, each as the mount shows it, in the same write that
//! names the new head. A commit holds the conflicts of its parent, as it may touch none.
//! Each line also says whether its why is all the server keeps ([`ConflictLine`]): where
//! it is empty, a status need not ask the server for one.
//!
//! The daemon reads the record's conflicts once, when the working copy mounts or the
//! daemon starts, and again only when it writes them, after the write ([`Known`]): a
//! status answers from memory, without reading or parsing the record, and reads a file of
//! the working copy only where the rule of [`urd_wc::conflict::stands`] asks, each content
//! once. What a status says of each conflict is encoded once too, as unresolved and as
//! resolved: an answer is the encoding of the rest followed by that of each conflict as it
//! stands, as protobuf reads the encodings of a message one after the other as one message
//! whose repeated fields hold the entries of each.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, PoisonError};

use buffa::Message as _;
use serde::{Deserialize, Serialize};
use urd_engine::{Contents, Edit, Error, RepoApi as _};
use urd_env::{Env, FileOf};
use urd_proto::node::v1 as pn;
use urd_rpc::RemoteClient;
use urd_types::Hash;
use urd_types::changeset::FileKind;
use urd_types::id::{ChangesetId, ConflictId, ContentId};
use urd_types::path::RepoPath;
use urd_types::tree::File;
use urd_vfs::{Errno, Kind, OpenFlags, Overlay, ROOT, RequestFs as _, SetAttr, Source, Vfs};
use urd_wc::FileState;
use urd_wc::conflict::{
    Form, Held, Record, Shown, State, Why, file_kind_named, file_kind_word, kind_named,
};

use super::commit::{read_file, wc_change};

/// A conflict the head of a working copy holds, as its record keeps it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ConflictLine {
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
    why: Vec<WhyLine>,
    /// Whether `why` is all the server keeps for the conflict at the head: where it is
    /// empty, the server knows none. A line the server's answer gave says so; one of an
    /// older daemon's, or written by hand, does not, and a status asks the server for its
    /// why.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    why_complete: bool,
}

/// A file shown for a conflict, as the record keeps it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct FileLine {
    content: String,
    size: u64,
    kind: String,
}

/// A changeset of the other side that touched the path of a conflict, as the record keeps
/// it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct WhyLine {
    changeset: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    change: Option<String>,
    message: String,
    author: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    plans: Vec<String>,
}

/// A conflict the changeset a move goes to holds, as the server said, with why the other
/// side changed its path: what a move under way names of where it goes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct HeldLine {
    path: String,
    conflict: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    why: Vec<WhyLine>,
    /// Whether `why` is all the server keeps, as for a [`ConflictLine`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    why_complete: bool,
}

impl WhyLine {
    fn why(&self) -> Why {
        Why {
            changeset: self.changeset.clone(),
            change: self.change.clone(),
            message: self.message.clone(),
            author: self.author.clone(),
            plans: self.plans.clone(),
        }
    }

    fn of(why: &Why) -> Self {
        Self {
            changeset: why.changeset.clone(),
            change: why.change.clone(),
            message: why.message.clone(),
            author: why.author.clone(),
            plans: why.plans.clone(),
        }
    }

    /// The line of `other`, as a sync answers it.
    fn of_other(other: &urd_engine::OtherChange) -> Self {
        Self {
            changeset: other.id.to_string(),
            change: other.change.map(|change| change.to_string()),
            message: other.message.clone(),
            author: format!("{} <{}>", other.author.name, other.author.email),
            plans: other.plans.iter().map(ToString::to_string).collect(),
        }
    }

    fn of_message(why: &pn::Why) -> Self {
        Self {
            changeset: why.changeset.clone(),
            change: why.change.clone(),
            message: why.message.clone(),
            author: why.author.clone(),
            plans: why.plans.clone(),
        }
    }

    fn message(&self) -> pn::Why {
        pn::Why {
            changeset: self.changeset.clone(),
            change: self.change.clone(),
            message: self.message.clone(),
            author: self.author.clone(),
            plans: self.plans.clone(),
            ..Default::default()
        }
    }
}

/// The record of the conflicts `lines` keep. A line that does not read is left out, and
/// said in the log.
pub(super) fn record_of(lines: &[ConflictLine]) -> Record {
    Record {
        held: read_lines(lines)
            .into_iter()
            .map(|(path, (shown, _))| (path, shown))
            .collect(),
    }
}

/// What `lines` keep, by path, each with whether its why is complete. A line that does not
/// read is left out, and said in the log; of two at one path, the last is kept.
fn read_lines(lines: &[ConflictLine]) -> BTreeMap<RepoPath, (Shown, bool)> {
    let mut read = BTreeMap::new();
    for line in lines {
        match shown_of(line) {
            Ok((path, shown)) => {
                read.insert(path, (shown, line.why_complete));
            }
            Err(error) => {
                tracing::warn!(path = %line.path, %error, "a conflict of a record does not read");
            }
        }
    }
    read
}

/// The most contents [`Known`] remembers whether they hold markers: it forgets them all
/// once it holds as many, and reads again.
const MARKED_MOST: usize = 4096;

/// The conflicts the head of a working copy holds, as its record keeps them, read once: what
/// the daemon holds of them in memory, made when the working copy is mounted or the daemon
/// starts, and made again each time the daemon writes them in the record, once written. A
/// status answers from it alone.
#[derive(Debug, Default)]
pub(super) struct Known {
    /// The record they make.
    record: Record,
    /// What a status says of each, in the order of `record`: encoded as the answer of a
    /// status that lists it alone, as unresolved and as resolved ([`slot`]).
    encoded: Vec<[Vec<u8>; 2]>,
    /// Whether a content of a file of the working copy holds markers, by its id, as the rule
    /// read it: a status reads a file between markers that changed only when its content is
    /// new to it.
    marked: Mutex<BTreeMap<ContentId, bool>>,
}

impl Known {
    /// What the record's lines `lines` say. A line that does not read is left out, and said
    /// in the log.
    pub(super) fn of(lines: &[ConflictLine]) -> Self {
        let read = read_lines(lines);
        let encoded = read
            .iter()
            .map(|(path, (shown, why_complete))| {
                let mut held = message_of(path, shown, *why_complete);
                [State::Unresolved, State::Resolved].map(|state| {
                    state.word().clone_into(&mut held.state);
                    pn::StatusResponse {
                        conflicts: vec![held.clone()],
                        ..Default::default()
                    }
                    .encode_to_vec()
                })
            })
            .collect();
        Self {
            record: Record {
                held: read
                    .into_iter()
                    .map(|(path, (shown, _))| (path, shown))
                    .collect(),
            },
            encoded,
            marked: Mutex::new(BTreeMap::new()),
        }
    }

    /// Whether the head holds no conflict.
    pub(super) fn is_empty(&self) -> bool {
        self.encoded.is_empty()
    }

    /// Appends to `answer`, the encoding of a status answer of `vfs` that lists no conflict,
    /// what it says of each conflict, in the order of paths, by how it stands: the status
    /// found `changes` against the head, sorted by path as it gives them.
    ///
    /// # Errors
    ///
    /// A file of the working copy that does not read.
    pub(super) async fn said<E: Env, S: Source, O: Overlay<File = FileOf<E>>>(
        &self,
        vfs: &Vfs<E, S, O>,
        changes: &[urd_vfs::Change],
        answer: &mut Vec<u8>,
    ) -> Result<(), String> {
        if self.is_empty() {
            return Ok(());
        }
        let now_at = |path: &RepoPath| {
            let at = changes
                .binary_search_by(|change| change.path.cmp(path))
                .ok()?;
            let change = changes.get(at)?;
            // A change that is none, as a materialized working copy's status gives none.
            (change.before.is_some() || change.after.is_some()).then(|| {
                change.after.as_ref().map(|after| FileState {
                    content: after.content,
                    size: after.size,
                    kind: after.kind,
                })
            })
        };
        let marked = |path: &RepoPath, now: FileState| {
            let (known, path) = (self.marked_of(now.content), path.clone());
            async move {
                match known {
                    Some(marked) => Ok(marked),
                    None => self.read_marked(vfs, &path).await,
                }
            }
        };
        let stands = urd_wc::conflict::stands(&self.record, now_at, marked).await?;
        self.append(&stands, answer);
        Ok(())
    }

    /// Appends to `answer`, the encoding of a status answer, what it says of each conflict,
    /// which stands as `stands` says, in their order.
    fn append(&self, stands: &[(State, Option<FileState>)], answer: &mut Vec<u8>) {
        let entries = || {
            self.encoded
                .iter()
                .zip(stands)
                .map(|(encoded, (state, _))| &encoded[slot(*state)])
        };
        answer.reserve(entries().map(Vec::len).sum());
        for entry in entries() {
            answer.extend_from_slice(entry);
        }
    }

    /// Whether the content `content` holds markers, if it was read.
    fn marked_of(&self, content: ContentId) -> Option<bool> {
        self.marked
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&content)
            .copied()
    }

    /// Whether the file at `path` in `vfs` holds markers, read now, and remembered by the id
    /// of the content read.
    async fn read_marked<E: Env, S: Source, O: Overlay<File = FileOf<E>>>(
        &self,
        vfs: &Vfs<E, S, O>,
        path: &RepoPath,
    ) -> Result<bool, String> {
        let bytes = read_file(vfs, path)
            .await
            .map_err(|errno| format!("reading {path}: {errno}"))?;
        let marked = urd_text::has_markers(&bytes);
        let mut memory = self.marked.lock().unwrap_or_else(PoisonError::into_inner);
        if memory.len() >= MARKED_MOST {
            memory.clear();
        }
        memory.insert(ContentId::of(&bytes), marked);
        Ok(marked)
    }
}

/// Where [`Known`] keeps what a status says of a conflict that stands as `state`.
fn slot(state: State) -> usize {
    match state {
        State::Unresolved => 0,
        State::Resolved => 1,
    }
}

/// What `line` keeps; or what is wrong with it.
fn shown_of(line: &ConflictLine) -> Result<(RepoPath, Shown), String> {
    let path = RepoPath::new(&line.path).map_err(|error| format!("a path: {error}"))?;
    let conflict = ConflictId::from_hash(hash(&line.conflict)?);
    let kind = kind_named(&line.kind)
        .ok_or_else(|| format!("an unknown kind of conflict: {:?}", line.kind))?;
    let file = |file: &Option<FileLine>| file.as_ref().map(file_of).transpose();
    let form = match line.form.as_str() {
        "markers" => Form::Markers(file(&line.file)?.ok_or("markers without a file")?),
        "sides" => Form::Sides {
            ours: file(&line.ours)?,
            theirs: file(&line.theirs)?,
        },
        other => return Err(format!("an unknown form: {other:?}")),
    };
    let why = line.why.iter().map(WhyLine::why).collect();
    Ok((
        path,
        Shown {
            conflict,
            kind,
            form,
            why,
        },
    ))
}

/// The line of the conflict `shown` at `path`.
fn line_of(path: &RepoPath, shown: &Shown, why_complete: bool) -> ConflictLine {
    let line = |file: Option<File>| {
        file.map(|file| FileLine {
            content: file.content.to_string(),
            size: file.size,
            kind: file_kind_word(file.kind).to_owned(),
        })
    };
    let (file, ours, theirs) = match shown.form {
        Form::Markers(file) => (Some(file), None, None),
        Form::Sides { ours, theirs } => (None, ours, theirs),
    };
    ConflictLine {
        path: path.as_str().to_owned(),
        conflict: shown.conflict.to_string(),
        kind: shown.kind.word().to_owned(),
        form: shown.form.word().to_owned(),
        file: line(file),
        ours: line(ours),
        theirs: line(theirs),
        why: shown.why.iter().map(WhyLine::of).collect(),
        why_complete,
    }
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

/// The hash `text` writes.
fn hash(text: &str) -> Result<Hash, String> {
    text.parse::<Hash>()
        .map_err(|_| format!("not an id: {text:?}"))
}

/// The conflicts the changeset `at` holds, as the server of `client` says, each with why
/// the other side changed its path, as it keeps it.
///
/// # Errors
///
/// The failures of the server.
pub(super) async fn held_at(
    client: &RemoteClient,
    at: ChangesetId,
) -> Result<Vec<HeldLine>, Error> {
    let held = client.conflicts(at).await?;
    Ok(held
        .into_iter()
        .map(|kept| HeldLine {
            path: kept.path.as_str().to_owned(),
            conflict: kept.conflict.to_string(),
            why: kept.why.iter().map(WhyLine::of_other).collect(),
            why_complete: true,
        })
        .collect())
}

/// The conflicts `held` that a move request says its changeset holds, each with why: as the
/// server says, each why all it keeps.
///
/// # Errors
///
/// A path that is none, or a conflict that is no id.
pub(super) fn held_of(held: &[pn::HeldWhy]) -> Result<Vec<HeldLine>, String> {
    held.iter()
        .map(|entry| {
            let path = RepoPath::new(&entry.path)
                .map_err(|error| format!("held: {:?}: {error}", entry.path))?;
            let conflict = <[u8; Hash::LEN]>::try_from(entry.conflict.as_slice())
                .map(Hash::from_bytes)
                .map_err(|_| format!("held: {path}: the conflict is no id"))?;
            Ok(HeldLine {
                path: path.as_str().to_owned(),
                conflict: conflict.to_string(),
                why: entry.why.iter().map(WhyLine::of_message).collect(),
                why_complete: true,
            })
        })
        .collect()
}

/// What the record of a working copy keeps of the conflicts `held` of its new head: each as
/// `vfs` shows it, the line of `before` kept where it named the same conflict at the same
/// path, with why from `held` where it says, and whether why is complete as `held` says. A
/// conflict the source can't give is left out, and said in the log.
pub(super) async fn moved<E: Env, S: Source, O: Overlay<File = FileOf<E>>>(
    vfs: &Vfs<E, S, O>,
    before: &[ConflictLine],
    held: &[HeldLine],
) -> Vec<ConflictLine> {
    let mut lines = Vec::with_capacity(held.len());
    for entry in held {
        let kept = before
            .iter()
            .find(|line| line.path == entry.path && line.conflict == entry.conflict);
        if let Some(kept) = kept {
            let mut line = kept.clone();
            if !entry.why.is_empty() {
                line.why.clone_from(&entry.why);
            }
            line.why_complete = entry.why_complete;
            lines.push(line);
            continue;
        }
        match shown_at(vfs, entry).await {
            Ok(line) => lines.push(line),
            Err(error) => {
                tracing::warn!(path = %entry.path, %error, "a conflict of the head is not shown");
            }
        }
    }
    lines
}

/// The line of the conflict `entry`, as `vfs` shows it.
async fn shown_at<E: Env, S: Source, O: Overlay<File = FileOf<E>>>(
    vfs: &Vfs<E, S, O>,
    entry: &HeldLine,
) -> Result<ConflictLine, String> {
    let path = RepoPath::new(&entry.path).map_err(|error| format!("a path: {error}"))?;
    let id = ConflictId::from_hash(hash(&entry.conflict)?);
    let (conflict, rendered) = vfs
        .render_conflict(id)
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("the source lacks the conflict {id}"))?;
    let shown = Shown {
        conflict: id,
        kind: conflict.kind,
        form: rendered.form,
        why: entry.why.iter().map(WhyLine::why).collect(),
    };
    Ok(line_of(&path, &shown, entry.why_complete))
}

/// How each conflict of `record` stands in `vfs`, whose status found `changes`.
///
/// # Errors
///
/// A file of the working copy that does not read.
pub(super) async fn states<E: Env, S: Source, O: Overlay<File = FileOf<E>>>(
    vfs: &Vfs<E, S, O>,
    record: &Record,
    changes: &[urd_vfs::Change],
) -> Result<Vec<Held>, String> {
    if record.held.is_empty() {
        return Ok(Vec::new());
    }
    let changes: Vec<urd_wc::Change> = changes.iter().filter_map(wc_change).collect();
    urd_wc::conflict::states(record, &changes, |path: &RepoPath, _| {
        let path = path.clone();
        async move {
            read_file(vfs, &path)
                .await
                .map_err(|errno| format!("reading {path}: {errno}"))
        }
    })
    .await
}

/// The message of the conflict `shown` at `path`, as a status lists it, but how it stands;
/// with whether its why is complete.
fn message_of(path: &RepoPath, shown: &Shown, why_complete: bool) -> pn::HeldConflict {
    pn::HeldConflict {
        path: path.as_str().to_owned(),
        conflict: shown.conflict.hash().as_bytes().to_vec(),
        kind: shown.kind.word().to_owned(),
        form: shown.form.word().to_owned(),
        why: shown
            .why
            .iter()
            .map(|why| WhyLine::of(why).message())
            .collect(),
        why_complete,
        ..Default::default()
    }
}

/// The refusal of a commit, or an amend as `amend` says, of changes that touch the
/// conflicted paths `paths`, in the order of paths: `None` if there are none.
pub(super) fn conflicted(paths: &[RepoPath], amend: bool) -> Option<pn::Refused> {
    let first = paths.first()?;
    let what = if amend { "an amend" } else { "a commit" };
    let named: Vec<String> = paths.iter().map(|path| path.as_str().to_owned()).collect();
    Some(pn::Refused {
        refusal: pn::Refusal::REFUSAL_CONFLICTED.into(),
        message: format!("{first} holds a conflict: {what} can't take a change there"),
        path: first.as_str().to_owned(),
        paths: named,
        ..Default::default()
    })
}

/// The conflicted paths of `record` that `only` names, each a path of one or a side file
/// shown for one: every one if `only` is empty.
///
/// # Errors
///
/// The first path named that is neither.
pub(super) fn wanted<'a>(
    record: &Record,
    only: &'a [RepoPath],
) -> Result<BTreeSet<RepoPath>, &'a RepoPath> {
    if only.is_empty() {
        return Ok(record.held.keys().cloned().collect());
    }
    only.iter()
        .map(|path| record.holds(path).cloned().ok_or(path))
        .collect()
}

/// What a conflicted path takes, in a resolution.
pub(super) struct Taken {
    /// The path.
    pub(super) path: RepoPath,
    /// The conflict it holds.
    pub(super) conflict: ConflictId,
    /// What it takes: `file`, `none`, `ours`, `theirs` or `base`.
    pub(super) what: &'static str,
    /// The edit of its holder.
    pub(super) edit: Edit,
    /// The working copy's file, whose contents are sent.
    pub(super) send: Option<urd_wc::Change>,
    /// What to write at the path before the move onto the new head.
    write: Write,
    /// The side files shown for it, to remove.
    sides: Vec<RepoPath>,
}

/// What a resolution writes at a path before the move onto the new head.
enum Write {
    /// Nothing: the working copy's file is taken.
    Nothing,
    /// A side's file, of its kind and bytes.
    File(FileKind, Vec<u8>),
    /// No file: the side taken has none.
    Remove,
}

/// What the conflict `entry` takes, `side` if given (`ours`, `theirs` or `base`), else the
/// working copy's file, as a materialized working copy's resolution takes it: `None` if
/// it is left, its file still holding markers or a side file still there, unless `force`.
///
/// # Errors
///
/// A conflict or a content the source can't give.
pub(super) async fn take<E: Env, S: Source, O: Overlay<File = FileOf<E>>>(
    vfs: &Vfs<E, S, O>,
    entry: &Held,
    side: Option<&str>,
    force: bool,
) -> Result<Option<Taken>, String> {
    let sides = match entry.shown.form {
        Form::Sides { .. } => entry
            .shown
            .form
            .files(&entry.path)
            .into_iter()
            .map(|(side, _)| side)
            .collect(),
        Form::Markers(_) => Vec::new(),
    };
    let mut taken = Taken {
        path: entry.path.clone(),
        conflict: entry.shown.conflict,
        what: "none",
        edit: Edit::Delete,
        send: None,
        write: Write::Nothing,
        sides,
    };
    if let Some(side) = side {
        let id = entry.shown.conflict;
        let (conflict, _) = vfs
            .render_conflict(id)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("the source lacks the conflict {id}"))?;
        let (what, file) = match side {
            "ours" => ("ours", conflict.ours()),
            "theirs" => ("theirs", conflict.theirs()),
            _ => ("base", conflict.base),
        };
        taken.what = what;
        taken.write = match file {
            Some(file) => {
                let bytes = vfs
                    .base_content(file.content)
                    .await
                    .map_err(|error| error.to_string())?;
                taken.edit = Edit::Put {
                    contents: Contents::Id(file.content),
                    kind: file.kind,
                };
                Write::File(file.kind, bytes)
            }
            None => Write::Remove,
        };
        return Ok(Some(taken));
    }
    if entry.state == State::Unresolved && !force {
        return Ok(None);
    }
    if let Some(now) = entry.now {
        taken.what = "file";
        taken.edit = Edit::Put {
            contents: Contents::Id(now.content),
            kind: now.kind,
        };
        taken.send = Some(urd_wc::Change::Added {
            path: entry.path.clone(),
            now,
        });
    }
    Ok(Some(taken))
}

/// Brings the files of `vfs` to what the new head holds at the paths of `taken`, before the
/// move onto it, as a materialized working copy writes them: each side taken written at its
/// path, or the file there removed where the side has none; the side files removed. Each
/// path changed is told to the core as changed behind the kernel's back, for the kernel to
/// drop what it holds of it; the paths changed.
///
/// # Errors
///
/// A write the core refuses.
pub(super) async fn write_taken<E: Env, S: Source, O: Overlay<File = FileOf<E>>>(
    vfs: &Vfs<E, S, O>,
    taken: &[Taken],
) -> Result<Vec<RepoPath>, String> {
    let mut changed = Vec::new();
    for chosen in taken {
        let path = &chosen.path;
        let failed = |errno: Errno| format!("writing {path}: {errno}");
        match &chosen.write {
            Write::File(kind, bytes) => {
                write_at(vfs, path, *kind, bytes).await.map_err(failed)?;
                changed.push(path.clone());
            }
            Write::Remove => {
                if remove_at(vfs, path).await.map_err(failed)? {
                    changed.push(path.clone());
                }
            }
            Write::Nothing => {}
        }
        for side in &chosen.sides {
            let failed = |errno: Errno| format!("removing {side}: {errno}");
            if remove_at(vfs, side).await.map_err(failed)? {
                changed.push(side.clone());
            }
        }
    }
    for path in &changed {
        vfs.notify_changed(path)
            .await
            .map_err(|error| format!("{path}: {error}"))?;
    }
    Ok(changed)
}

/// The directory above `path` in `vfs`, made where missing, and the inodes looked up on the
/// way, to give back.
async fn parent_of<E: Env, S: Source, O: Overlay<File = FileOf<E>>>(
    vfs: &Vfs<E, S, O>,
    path: &RepoPath,
    make: bool,
    looked: &mut Vec<u64>,
) -> Result<u64, Errno> {
    let mut ino = ROOT;
    let names: Vec<&str> = path.components().collect();
    for name in names.iter().take(names.len().saturating_sub(1)) {
        let entry = match vfs.lookup(ino, name.as_bytes()).await {
            Err(Errno::NoEnt) if make => vfs.mkdir(ino, name.as_bytes(), 0o755).await?,
            found => found?,
        };
        ino = entry.attr.ino;
        looked.push(ino);
    }
    Ok(ino)
}

/// Writes `bytes` at `path` in `vfs`, a file of `kind` (a link's target for a link),
/// replacing what is there.
async fn write_at<E: Env, S: Source, O: Overlay<File = FileOf<E>>>(
    vfs: &Vfs<E, S, O>,
    path: &RepoPath,
    kind: FileKind,
    bytes: &[u8],
) -> Result<(), Errno> {
    let mut looked = Vec::new();
    let written = write_looked(vfs, path, kind, bytes, &mut looked).await;
    for ino in looked {
        vfs.forget(ino, 1);
    }
    written
}

async fn write_looked<E: Env, S: Source, O: Overlay<File = FileOf<E>>>(
    vfs: &Vfs<E, S, O>,
    path: &RepoPath,
    kind: FileKind,
    bytes: &[u8],
    looked: &mut Vec<u64>,
) -> Result<(), Errno> {
    let parent = parent_of(vfs, path, true, looked).await?;
    let name = path.name().as_bytes();
    let there = match vfs.lookup(parent, name).await {
        Ok(entry) => {
            looked.push(entry.attr.ino);
            Some(entry.attr)
        }
        Err(Errno::NoEnt) => None,
        Err(errno) => return Err(errno),
    };
    let perm: u16 = if kind == FileKind::Executable {
        0o755
    } else {
        0o644
    };
    let reuse = there.filter(|attr| attr.kind == Kind::File && kind != FileKind::Symlink);
    if there.is_some() && reuse.is_none() {
        vfs.unlink(parent, name).await?;
    }
    if kind == FileKind::Symlink {
        let entry = vfs.symlink(parent, name, bytes).await?;
        looked.push(entry.attr.ino);
        return Ok(());
    }
    let flags = OpenFlags {
        truncate: true,
        ..OpenFlags::read_write()
    };
    let (ino, fh) = if let Some(attr) = reuse {
        (attr.ino, vfs.open(attr.ino, flags).await?.fh)
    } else {
        let (entry, opened) = vfs.create(parent, name, u32::from(perm), flags).await?;
        looked.push(entry.attr.ino);
        (entry.attr.ino, opened.fh)
    };
    let mut written = Ok(());
    let mut offset = 0;
    for piece in bytes.chunks(1 << 20) {
        if let Err(errno) = vfs.write(ino, fh, offset, piece).await {
            written = Err(errno);
            break;
        }
        offset += piece.len() as u64;
    }
    let set = SetAttr {
        perm: Some(perm),
        ..SetAttr::default()
    };
    let set = vfs.setattr(ino, Some(fh), set).await.map(|_| ());
    let released = vfs.release(ino, fh).await;
    written.and(set).and(released)
}

/// Removes the file or link at `path` in `vfs`: whether there was one.
async fn remove_at<E: Env, S: Source, O: Overlay<File = FileOf<E>>>(
    vfs: &Vfs<E, S, O>,
    path: &RepoPath,
) -> Result<bool, Errno> {
    let mut looked = Vec::new();
    let removed = match parent_of(vfs, path, false, &mut looked).await {
        Ok(parent) => match vfs.unlink(parent, path.name().as_bytes()).await {
            Ok(()) => Ok(true),
            Err(Errno::NoEnt) => Ok(false),
            Err(errno) => Err(errno),
        },
        Err(Errno::NoEnt | Errno::NotDir) => Ok(false),
        Err(errno) => Err(errno),
    };
    for ino in looked {
        vfs.forget(ino, 1);
    }
    removed
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]

    use urd_types::conflict::Kind as ConflictKind;

    use super::*;

    fn file(byte: u8, kind: FileKind) -> File {
        File {
            content: ContentId::from_hash(Hash::from_bytes([byte; Hash::LEN])),
            size: u64::from(byte),
            kind,
        }
    }

    #[test]
    fn a_line_of_the_record_reads_back_as_it_was_written() {
        let path = RepoPath::new("a b/c").unwrap();
        let shown = Shown {
            conflict: ConflictId::from_hash(Hash::from_bytes([1; Hash::LEN])),
            kind: ConflictKind::Binary,
            form: Form::Sides {
                ours: Some(file(2, FileKind::Executable)),
                theirs: None,
            },
            why: vec![Why {
                changeset: "c".repeat(64),
                change: Some("d".repeat(32)),
                message: "theirs".to_owned(),
                author: "Ada <ada@example.com>".to_owned(),
                plans: vec!["p".to_owned()],
            }],
        };
        let line = line_of(&path, &shown, true);
        let text = serde_json::to_string(&line).unwrap();
        let read: ConflictLine = serde_json::from_str(&text).unwrap();
        assert_eq!(read, line);
        assert_eq!(shown_of(&read).unwrap(), (path, shown));
        let bad = ConflictLine {
            form: "folded".to_owned(),
            ..read
        };
        assert_eq!(record_of(&[bad]), Record::default());

        // A line of an older daemon's says nothing of why being complete: it is not.
        let mut older: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(older["why_complete"], true, "{older}");
        older.as_object_mut().unwrap().remove("why_complete");
        let read: ConflictLine = serde_json::from_value(older).unwrap();
        assert!(!read.why_complete);
        let written = serde_json::to_value(&read).unwrap();
        assert_eq!(written.get("why_complete"), None, "{written}");
    }

    /// A conflict at `path` shown between markers, its file and conflict of `byte`, the other
    /// side's message `why` if given.
    fn markers(path: &str, byte: u8, why: Option<&str>) -> (RepoPath, Shown) {
        let why = why.map(|message| Why {
            changeset: "c".repeat(64),
            change: None,
            message: message.to_owned(),
            author: "Ada <ada@example.com>".to_owned(),
            plans: Vec::new(),
        });
        let shown = Shown {
            conflict: ConflictId::from_hash(Hash::from_bytes([byte; Hash::LEN])),
            kind: ConflictKind::BothChanged,
            form: Form::Markers(file(byte, FileKind::Regular)),
            why: why.into_iter().collect(),
        };
        (RepoPath::new(path).unwrap(), shown)
    }

    #[test]
    fn the_conflicts_read_once_say_what_a_status_says_of_each_and_whether_why_is_complete() {
        let held = [
            (markers("b", 2, Some("theirs")), false),
            (markers("a", 1, None), true),
            (markers("c", 3, None), false),
        ];
        let mut lines: Vec<ConflictLine> = held
            .iter()
            .map(|((path, shown), complete)| line_of(path, shown, *complete))
            .collect();
        lines.push(ConflictLine {
            kind: "folded".to_owned(),
            ..lines[0].clone()
        });
        lines.insert(
            0,
            ConflictLine {
                path: "../d".to_owned(),
                ..lines[0].clone()
            },
        );
        let known = Known::of(&lines);
        // The line at `b` that does not read, after the one that does, is left out.
        lines.pop();
        assert_eq!(known.record, record_of(&lines[1..]));
        assert!(!known.is_empty() && Known::of(&[]).is_empty());
        let stands = [
            (State::Unresolved, None),
            (State::Resolved, None),
            (State::Unresolved, None),
        ];
        let mut answer = pn::StatusResponse {
            token: "7".to_owned(),
            ..Default::default()
        }
        .encode_to_vec();
        known.append(&stands, &mut answer);
        // The rest of the answer, then each conflict: read back as one message.
        let answer = pn::StatusResponse::decode_from_slice(&answer).unwrap();
        assert_eq!(answer.token, "7");
        let said = answer.conflicts;
        let paths: Vec<&str> = said.iter().map(|said| said.path.as_str()).collect();
        assert_eq!(paths, ["a", "b", "c"]);
        let states: Vec<&str> = said.iter().map(|said| said.state.as_str()).collect();
        assert_eq!(states, ["unresolved", "resolved", "unresolved"]);
        let complete: Vec<bool> = said.iter().map(|said| said.why_complete).collect();
        assert_eq!(complete, [true, false, false]);
        let (path, shown) = markers("b", 2, Some("theirs"));
        let held = Held {
            path,
            shown,
            state: State::Resolved,
            now: None,
        };
        assert_eq!(said[1], {
            let mut message = message_of(&held.path, &held.shown, false);
            message.state = "resolved".to_owned();
            message
        });
        assert_eq!(said[1].why[0].message, "theirs");
        assert_eq!(said[1].conflict, [2; Hash::LEN]);
        assert_eq!(
            (said[1].kind.as_str(), said[1].form.as_str()),
            ("both-changed", "markers")
        );
    }

    #[test]
    fn a_commit_that_touches_conflicts_is_refused_naming_them() {
        assert_eq!(conflicted(&[], false), None);
        let paths = [RepoPath::new("a").unwrap(), RepoPath::new("b").unwrap()];
        let refused = conflicted(&paths, true).unwrap();
        assert_eq!(
            refused.refusal,
            buffa::EnumValue::Known(pn::Refusal::REFUSAL_CONFLICTED)
        );
        assert_eq!(refused.paths, ["a", "b"]);
        assert!(refused.message.contains("an amend"), "{}", refused.message);
    }

    #[test]
    fn a_move_request_names_each_conflict_by_path_and_id_with_why_or_is_refused() {
        let why = pn::Why {
            changeset: "c".repeat(64),
            message: "theirs".to_owned(),
            ..Default::default()
        };
        let held = |path: &str, conflict: Vec<u8>| pn::HeldWhy {
            path: path.to_owned(),
            conflict,
            why: vec![why.clone()],
            ..Default::default()
        };
        let lines = held_of(&[held("src/a.txt", vec![3; Hash::LEN])]).unwrap();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].path, "src/a.txt");
        assert!(lines[0].why_complete, "as the server says");
        assert_eq!(
            lines[0].conflict,
            Hash::from_bytes([3; Hash::LEN]).to_string()
        );
        assert_eq!(lines[0].why[0].message(), why);
        assert!(matches!(held_of(&[]).as_deref(), Ok([])));
        let short = held_of(&[held("a", vec![3; 5])]).unwrap_err();
        assert!(short.contains("no id"), "{short}");
        let nowhere = held_of(&[held("../a", vec![3; Hash::LEN])]).unwrap_err();
        assert!(nowhere.contains("../a"), "{nowhere}");
    }
}
