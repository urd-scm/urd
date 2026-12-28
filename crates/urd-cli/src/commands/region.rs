//! `urd region`: the regions of a repository on a server, set, listed, shown and removed,
//! and their log read.
//!
//! A region is a folder whose files only its readers read and only its writers write; a
//! writer is a reader too, and a region inside another is read and written by the people
//! of both. The server checks them against the user its token names, whatever else the
//! token allows: a token that administers the repository has no access to a region its user
//! is not in. Only such a token sets or removes a region; any token that reads the
//! repository lists, shows and logs them. A local repository has none: whoever has its
//! files reads them.
//!
//! - `urd region set ID --folder PATH [--read USERS] [--write USERS] [--wait]` makes the
//!   region `ID` over `PATH`, or sets the people of the one there: its readers and writers
//!   become those given, each list with commas between or its flag repeated. A region
//!   keeps its folder, and a folder has one region. A region made over a folder with files
//!   in the history is `copying`: the server copies the contents of every past version of
//!   them into the region, then withdraws the public copies that no file outside a region
//!   holds, and the region is `active`. `--wait` waits for that, showing how far it is on a
//!   terminal. What a client or another server fetched before stays with them.
//! - `urd region list` lists the regions in the order of their ids, each with its folder,
//!   its people and its state.
//! - `urd region show ID` shows a region.
//! - `urd region log [ID]` lists the changes of the regions, or of one, oldest first: who
//!   made each, when, and the region before and after. For a program, a page of at most
//!   `--limit` (100 if absent), after the change `--after`, and `more`.
//! - `urd region remove ID` removes a region: the files of its folder become public, their
//!   past versions included, also while it is copying.
//!
//! A working copy that sets or removes a region follows the regions at once, as a sync
//! does: the files of a folder the user reads now, or no longer, are written or removed. A
//! change in the way stops nothing: the working copy follows them at the next sync.
//!
//! The answers are the documents `urd.region-set.v1`, `urd.region-list.v1`,
//! `urd.region-show.v1`, `urd.region-log.v1` and `urd.region-remove.v1`. Times are
//! milliseconds since the Unix epoch.

use std::fmt::Write as _;
use std::io;
use std::time::Duration;

use serde::Serialize;
use urd_engine::{
    CopyProgress, Error, Refusal, Region, RegionChange, RegionRefusal, RegionState, RepoApi,
};
use urd_env::Env;
use urd_store::RegionId;
use urd_types::changeset::Timestamp;
use urd_types::path::RepoPath;

use crate::changeset::time_text;
use crate::commands::{document_limit, person_page};
use crate::context::Context;
use crate::failure::{Details, Failure};
use crate::follow;
use crate::output::{Answer, Document, Parts, Stop};
use crate::progress::Line;
use crate::repo::{self, Access, FAULT_HINT, engine_failure};
use crate::repository::Location;

/// A region, as a document writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RegionEntry {
    /// Its id.
    pub id: String,
    /// The folder it keeps, a path from the top.
    pub folder: String,
    /// Who reads its files, in order.
    pub readers: Vec<String>,
    /// Who writes them, in order.
    pub writers: Vec<String>,
    /// Where it is in its life: `active`, or `copying` the history of its folder.
    pub state: &'static str,
    /// How far the copy is, while it is copying.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<ProgressEntry>,
}

/// How far the copy of the history of a region's folder is, as a document writes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct ProgressEntry {
    /// The changesets whose trees the copy read.
    pub changesets: u64,
    /// About how many it reads: the changesets the repository knew when it started, 0
    /// until counted.
    pub known: u64,
    /// The contents copied into the region.
    pub copied: u64,
    /// Whether every content is copied, and the public copies are being withdrawn.
    pub withdrawing: bool,
}

impl ProgressEntry {
    /// The entry of `progress`.
    fn of(progress: &CopyProgress) -> Self {
        Self {
            changesets: progress.changesets,
            known: progress.known,
            copied: progress.copied,
            withdrawing: progress.withdrawing,
        }
    }

    /// How far it is, for a person.
    fn text(&self) -> String {
        if self.withdrawing {
            return format!(
                "{} contents copied; withdrawing their public copies",
                self.copied
            );
        }
        let read = if self.known == 0 {
            format!("{} changesets read", self.changesets)
        } else {
            format!("{} of {} changesets read", self.changesets, self.known)
        };
        format!("{read}, {} contents copied", self.copied)
    }
}

impl RegionEntry {
    /// The entry of `region`.
    pub fn of(region: &Region) -> Self {
        let (state, progress) = match &region.state {
            RegionState::Active => ("active", None),
            RegionState::Copying(progress) => ("copying", Some(ProgressEntry::of(progress))),
        };
        Self {
            id: region.id.to_string(),
            folder: region.folder.as_str().to_owned(),
            readers: region.readers.iter().cloned().collect(),
            writers: region.writers.iter().cloned().collect(),
            state,
            progress,
        }
    }

    /// The entry of `region` as a change of the log has it: its state, not how far a copy
    /// was.
    fn logged(region: &Region) -> Self {
        Self {
            progress: None,
            ..Self::of(region)
        }
    }

    /// Its state, for a person: how far its copy is while it is copying.
    fn state_text(&self) -> String {
        match &self.progress {
            Some(progress) => format!("copying the history of its folder: {}", progress.text()),
            None => self.state.to_owned(),
        }
    }

    /// Who reads it and who writes it, for a person.
    fn people(&self) -> String {
        format!(
            "read by {}; written by {}",
            people(&self.readers, "no one"),
            people(&self.writers, "no one")
        )
    }
}

/// The users `users` for a person, with commas between: `none` if there are none.
fn people(users: &[String], none: &str) -> String {
    if users.is_empty() {
        none.to_owned()
    } else {
        users.join(", ")
    }
}

/// The failure of a region command in a repository without a server: `not-remote`.
fn not_remote() -> Failure {
    Failure::new(
        "the repository is local: regions are kept by a server, from the people who read \
         through it",
        Some(
            "`urd publish` sends the repository to a server, which it then works through"
                .to_owned(),
        ),
        Details::NotRemote {},
    )
}

/// The failure of `urd region show` or `urd region remove` of a region that is not there:
/// `no-such-region`.
fn no_such_region(region: &RegionId) -> Failure {
    Failure::new(
        format!("the repository has no region {region}"),
        Some("`urd region list` lists its regions".to_owned()),
        Details::NoSuchRegion {
            region: region.to_string(),
        },
    )
}

/// What a failure of a call on the region `id` is: `no-such-region`, `rejected` for a
/// change that breaks a rule of regions (`folder` the one asked for, if any), or the
/// failures of [`engine_failure`].
fn region_failure(
    error: &Error,
    id: &RegionId,
    folder: Option<&RepoPath>,
    location: &Location,
) -> Failure {
    let Error::Refused(refusal) = error else {
        return engine_failure(error, location);
    };
    let (reason, hint, changeset, path) = match refusal {
        Refusal::UnknownRegion { region } => return no_such_region(region),
        Refusal::Region { why, .. } => match why {
            RegionRefusal::FolderTaken { other } => (
                "folder-taken",
                format!("a folder has one region: `urd region set {other}` sets its people"),
                None,
                folder.cloned(),
            ),
            // Only a server of an earlier version refuses it.
            RegionRefusal::FolderInHistory { changeset } => (
                "folder-in-history",
                "the server copies no history into a region: make the region over a folder \
                 no changeset has a file in, or update the server"
                    .to_owned(),
                Some(changeset.to_string()),
                folder.cloned(),
            ),
            RegionRefusal::FolderFixed { folder } => (
                "folder-fixed",
                format!("give `--folder {folder}`, or remove the region and make another"),
                None,
                Some(folder.clone()),
            ),
            RegionRefusal::BadUser { .. } => (
                "bad-user",
                "name the users as the server's tokens do, with commas between".to_owned(),
                None,
                None,
            ),
            RegionRefusal::TooLarge { .. } => (
                "too-large",
                "remove the regions, or the users, that are no longer needed".to_owned(),
                None,
                None,
            ),
            // A rule of a later server.
            _ => ("other", FAULT_HINT.to_owned(), None, None),
        },
        _ => return engine_failure(error, location),
    };
    let what = match refusal {
        Refusal::Region { why, .. } => why.to_string(),
        _ => refusal.to_string(),
    };
    Failure::new(
        format!("the repository refused the region {id}: {what}"),
        Some(hint),
        Details::Rejected {
            reason,
            changeset,
            path: path.map(|path| path.as_str().to_owned()),
        },
    )
}

// ---------------------------------------------------------------------------------------
// `urd region set`.

/// What `urd region set` asks for.
#[derive(Clone, Debug)]
pub struct SetArgs {
    /// The region.
    pub id: RegionId,
    /// Its folder.
    pub folder: RepoPath,
    /// Who reads it.
    pub readers: Vec<String>,
    /// Who writes it.
    pub writers: Vec<String>,
    /// Whether to wait until it is active.
    pub wait: bool,
}

/// The answer of `urd region set`: the region as the repository keeps it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Set {
    /// The region.
    #[serde(flatten)]
    pub region: RegionEntry,
}

impl Document for Set {
    const SCHEMA: &'static str = "urd.region-set.v1";
}

impl Answer for Set {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        let region = &self.region;
        writeln!(
            out,
            "set region {} over {}: {}",
            region.id,
            region.folder,
            region.people()
        )?;
        if region.progress.is_some() {
            writeln!(
                out,
                "the server copies the history of {} into it in the background: \
                 `urd region show {}` shows how far it is",
                region.folder, region.id
            )?;
        }
        Ok(())
    }
}

/// How long `urd region set --wait` waits between two looks at the region.
const WAIT_EVERY: Duration = Duration::from_secs(1);

/// Runs `urd region set`, showing on `err` how far the copy is while it waits.
///
/// # Errors
///
/// `not-remote` in a local repository; `denied` without a token that administers the
/// repository; `rejected` for a region that breaks a rule of regions; `no-such-region` if
/// the region is removed while it waits; the failures of the server.
pub async fn set<E: Env>(
    args: &SetArgs,
    context: &mut Context<E>,
    err: &mut dyn io::Write,
) -> Result<Set, Failure> {
    let location = context.repository().await?;
    let terminal = context.stderr_is_terminal();
    let rules = context.ignore_rules().await?;
    let env = context.env().clone();
    let opened = repo::open_api(context, &location, Access::Writing).await?;
    let mut warnings = Vec::new();
    let set = async {
        let Some(remote) = opened.remote() else {
            return Err(not_remote());
        };
        let region = Region::new(args.id.clone(), args.folder.clone())
            .reading(args.readers.iter().cloned())
            .writing(args.writers.iter().cloned());
        let mut kept = opened
            .engine
            .set_region(&region)
            .await
            .map_err(|error| region_failure(&error, &args.id, Some(&args.folder), &location))?;
        if args.wait {
            let mut line = Line::new(err, terminal);
            while let RegionState::Copying(progress) = kept.state {
                line.show(&format!(
                    "region {}: {}",
                    args.id,
                    ProgressEntry::of(&progress).text()
                ));
                tokio::time::sleep(WAIT_EVERY).await;
                kept = opened
                    .engine
                    .region(&args.id)
                    .await
                    .map_err(|error| region_failure(&error, &args.id, None, &location))?
                    .ok_or_else(|| no_such_region(&args.id))?;
            }
            line.end();
        }
        Box::pin(follow::after_change(
            &env,
            remote,
            &location,
            &rules,
            &mut warnings,
        ))
        .await;
        Ok(Set {
            region: RegionEntry::of(&kept),
        })
    }
    .await;
    opened.close(context).await;
    for warning in warnings {
        context.warn(warning);
    }
    set
}

// ---------------------------------------------------------------------------------------
// `urd region list`.

/// The answer of `urd region list`: every region.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Listed {
    /// The regions, in the order of their ids.
    pub regions: Vec<RegionEntry>,
}

impl Document for Listed {
    const SCHEMA: &'static str = "urd.region-list.v1";
}

impl Answer for Listed {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        let width = |column: fn(&RegionEntry) -> &str| {
            self.regions
                .iter()
                .map(|region| column(region).chars().count())
                .max()
                .unwrap_or(0)
        };
        let (ids, folders) = (width(|region| &region.id), width(|region| &region.folder));
        let mut text = String::new();
        for region in &self.regions {
            let _ = write!(
                text,
                "{:<ids$}  {:<folders$}  read: {}  write: {}",
                region.id,
                region.folder,
                people(&region.readers, "-"),
                people(&region.writers, "-")
            );
            let _ = match &region.progress {
                Some(progress) => writeln!(text, "  copying: {}", progress.text()),
                None => writeln!(text),
            };
        }
        out.write_all(text.as_bytes())
    }
}

/// Runs `urd region list`.
///
/// # Errors
///
/// `not-remote` in a local repository; the failures of the server.
pub async fn list<E: Env>(context: &mut Context<E>) -> Result<Listed, Failure> {
    let location = context.repository().await?;
    let opened = repo::open_api(context, &location, Access::Reading).await?;
    let listed = async {
        if opened.remote().is_none() {
            return Err(not_remote());
        }
        let regions = opened
            .engine
            .regions()
            .await
            .map_err(|error| engine_failure(&error, &location))?;
        Ok(Listed {
            regions: regions.regions().into_iter().map(RegionEntry::of).collect(),
        })
    }
    .await;
    opened.close(context).await;
    listed
}

// ---------------------------------------------------------------------------------------
// `urd region show`.

/// The answer of `urd region show`: a region.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Shown {
    /// The region.
    #[serde(flatten)]
    pub region: RegionEntry,
}

impl Document for Shown {
    const SCHEMA: &'static str = "urd.region-show.v1";
}

impl Answer for Shown {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        let region = &self.region;
        let mut text = String::new();
        let _ = writeln!(text, "region   {}", region.id);
        let _ = writeln!(text, "folder   {}", region.folder);
        let _ = writeln!(text, "readers  {}", people(&region.readers, "-"));
        let _ = writeln!(text, "writers  {}", people(&region.writers, "-"));
        let _ = writeln!(text, "state    {}", region.state_text());
        out.write_all(text.as_bytes())
    }
}

/// Runs `urd region show`.
///
/// # Errors
///
/// `not-remote` in a local repository; `no-such-region`; the failures of the server.
pub async fn show<E: Env>(id: &RegionId, context: &mut Context<E>) -> Result<Shown, Failure> {
    let location = context.repository().await?;
    let opened = repo::open_api(context, &location, Access::Reading).await?;
    let shown = async {
        if opened.remote().is_none() {
            return Err(not_remote());
        }
        let region = opened
            .engine
            .region(id)
            .await
            .map_err(|error| region_failure(&error, id, None, &location))?
            .ok_or_else(|| no_such_region(id))?;
        Ok(Shown {
            region: RegionEntry::of(&region),
        })
    }
    .await;
    opened.close(context).await;
    shown
}

// ---------------------------------------------------------------------------------------
// `urd region log`.

/// A change of the regions, as a document writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ChangeEntry {
    /// Its place in the log: later changes have larger ones.
    pub sequence: u64,
    /// When it was made, in milliseconds since the Unix epoch.
    pub millis: i64,
    /// Who made it, if that is known.
    pub by: Option<String>,
    /// The region changed.
    pub id: String,
    /// The region before: `None` when the change made it.
    pub before: Option<RegionEntry>,
    /// The region after: `None` when the change removed it.
    pub after: Option<RegionEntry>,
}

impl ChangeEntry {
    /// The entry of `change`.
    pub fn of(change: &RegionChange) -> Self {
        Self {
            sequence: change.sequence,
            millis: change.millis,
            by: change.by.clone(),
            id: change.region.to_string(),
            before: change.before.as_ref().map(RegionEntry::logged),
            after: change.after.as_ref().map(RegionEntry::logged),
        }
    }

    /// What it did, for a person.
    fn what(&self) -> String {
        match (&self.before, &self.after) {
            (None, Some(after)) => {
                format!("made {} over {}: {}", self.id, after.folder, after.people())
            }
            (Some(before), Some(after)) if before.state != after.state => {
                format!("{} is {}", self.id, after.state)
            }
            (Some(_), Some(after)) => format!("changed {}: {}", self.id, after.people()),
            (_, None) => format!("removed {}", self.id),
        }
    }
}

/// The document of `urd region log`: a page of the log of the regions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Logged {
    /// The changes, oldest first.
    pub changes: Vec<ChangeEntry>,
    /// Whether later changes follow the last one.
    pub more: bool,
}

impl Document for Logged {
    const SCHEMA: &'static str = "urd.region-log.v1";
}

/// What `urd region log` asks for.
#[derive(Clone, Debug, Default)]
pub struct LogArgs {
    /// The changes of this region only.
    pub id: Option<RegionId>,
    /// After this change only.
    pub after: Option<u64>,
    /// At most this many.
    pub limit: Option<usize>,
}

/// Runs `urd region log` for a program: one page.
///
/// # Errors
///
/// `not-remote` in a local repository; the failures of the server.
pub async fn log_document<E: Env>(
    args: &LogArgs,
    context: &mut Context<E>,
) -> Result<Logged, Failure> {
    let location = context.repository().await?;
    let opened = repo::open_api(context, &location, Access::Reading).await?;
    let logged = async {
        if opened.remote().is_none() {
            return Err(not_remote());
        }
        let page = opened
            .engine
            .region_log(args.id.as_ref(), args.after, document_limit(args.limit))
            .await
            .map_err(|error| engine_failure(&error, &location))?;
        Ok(Logged {
            changes: page.changes.iter().map(ChangeEntry::of).collect(),
            more: page.more,
        })
    }
    .await;
    opened.close(context).await;
    logged
}

/// Runs `urd region log` for a person: its changes, a page at a time, to `parts`.
///
/// # Errors
///
/// The failures of [`log_document`]; the stops of the output.
pub async fn log_text<E: Env>(
    args: &LogArgs,
    context: &mut Context<E>,
    parts: &mut Parts<'_>,
) -> Result<(), Stop> {
    let location = context.repository().await?;
    let offset = context.utc_offset().unwrap_or(0);
    let opened = repo::open_api(context, &location, Access::Reading).await?;
    let mut warnings = Vec::new();
    let written = async {
        if opened.remote().is_none() {
            return Err(Stop::Failed(not_remote()));
        }
        let mut after = args.after;
        let mut left = args.limit;
        loop {
            let page = opened
                .engine
                .region_log(args.id.as_ref(), after, person_page(left))
                .await
                .map_err(|error| engine_failure(&error, &location))?;
            parts.write(|out| {
                let mut text = String::new();
                for change in &page.changes {
                    let entry = ChangeEntry::of(change);
                    let when = time_text(Timestamp {
                        millis: entry.millis,
                        offset_minutes: offset,
                    });
                    let _ = writeln!(
                        text,
                        "{:>8}  {when}  {}  {}",
                        entry.sequence,
                        entry.by.as_deref().unwrap_or("-"),
                        entry.what()
                    );
                }
                out.write_all(text.as_bytes())
            })?;
            left = left.map(|left| left.saturating_sub(page.changes.len()));
            let Some(last) = page.changes.last() else {
                return Ok(());
            };
            if !page.more {
                return Ok(());
            }
            if left == Some(0) {
                warnings.push(format!(
                    "later changes follow: `--after {}` goes on",
                    last.sequence
                ));
                return Ok(());
            }
            after = Some(last.sequence);
        }
    }
    .await;
    opened.close(context).await;
    for warning in warnings {
        context.warn(warning);
    }
    written
}

// ---------------------------------------------------------------------------------------
// `urd region remove`.

/// The answer of `urd region remove`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Removed {
    /// The region removed.
    pub id: String,
}

impl Document for Removed {
    const SCHEMA: &'static str = "urd.region-remove.v1";
}

impl Answer for Removed {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        writeln!(
            out,
            "removed region {}: the files of its folder are public",
            self.id
        )
    }
}

/// Runs `urd region remove`.
///
/// # Errors
///
/// `not-remote` in a local repository; `no-such-region`; `denied` without a token that
/// administers the repository; the failures of the server.
pub async fn remove<E: Env>(id: &RegionId, context: &mut Context<E>) -> Result<Removed, Failure> {
    let location = context.repository().await?;
    let rules = context.ignore_rules().await?;
    let env = context.env().clone();
    let opened = repo::open_api(context, &location, Access::Writing).await?;
    let mut warnings = Vec::new();
    let removed = async {
        let Some(remote) = opened.remote() else {
            return Err(not_remote());
        };
        opened
            .engine
            .remove_region(id)
            .await
            .map_err(|error| region_failure(&error, id, None, &location))?;
        Box::pin(follow::after_change(
            &env,
            remote,
            &location,
            &rules,
            &mut warnings,
        ))
        .await;
        Ok(Removed { id: id.to_string() })
    }
    .await;
    opened.close(context).await;
    for warning in warnings {
        context.warn(warning);
    }
    removed
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use urd_types::Hash;
    use urd_types::id::ChangesetId;

    use super::*;

    fn region(state: RegionState) -> Region {
        let mut region = Region::new(
            RegionId::new("hr").unwrap(),
            RepoPath::new("people").unwrap(),
        )
        .reading(["ada"])
        .writing(["grace"]);
        region.state = state;
        region
    }

    fn copying(changesets: u64, known: u64, copied: u64, withdrawing: bool) -> RegionState {
        RegionState::Copying(CopyProgress {
            changesets,
            known,
            copied,
            withdrawing,
        })
    }

    #[test]
    fn a_region_copying_says_how_far_its_copy_is_and_its_log_says_only_that_it_copies() {
        let state = |state| RegionEntry::of(&region(state)).state_text();
        assert_eq!(state(RegionState::Active), "active");
        assert_eq!(
            state(copying(3, 0, 2, false)),
            "copying the history of its folder: 3 changesets read, 2 contents copied"
        );
        assert_eq!(
            state(copying(3, 7, 2, false)),
            "copying the history of its folder: 3 of 7 changesets read, 2 contents copied"
        );
        assert_eq!(
            state(copying(7, 7, 5, true)),
            "copying the history of its folder: 5 contents copied; withdrawing their public \
             copies"
        );
        let logged = RegionEntry::logged(&region(copying(3, 7, 2, false)));
        assert_eq!(logged.state, "copying");
        assert_eq!(logged.progress, None);
    }

    #[test]
    fn a_change_of_the_log_says_what_it_did() {
        let change = |before: Option<Region>, after: Option<Region>| {
            ChangeEntry::of(&RegionChange {
                sequence: 1,
                millis: 0,
                by: None,
                region: RegionId::new("hr").unwrap(),
                before,
                after,
            })
            .what()
        };
        let copy = region(copying(0, 0, 0, false));
        let active = region(RegionState::Active);
        assert_eq!(
            change(None, Some(copy.clone())),
            "made hr over people: read by ada; written by grace"
        );
        assert_eq!(change(Some(copy), Some(active.clone())), "hr is active");
        let more = active.clone().reading(["bob"]);
        assert_eq!(
            change(Some(active.clone()), Some(more)),
            "changed hr: read by ada, bob; written by grace"
        );
        assert_eq!(change(Some(active), None), "removed hr");
    }

    #[test]
    fn a_region_over_a_folder_with_history_refused_by_an_earlier_server_says_so() {
        let id = RegionId::new("hr").unwrap();
        let folder = RepoPath::new("people").unwrap();
        let changeset = ChangesetId::from_hash(Hash::from_bytes([7; 32]));
        let error = Error::Refused(Refusal::Region {
            region: id.clone(),
            why: RegionRefusal::FolderInHistory { changeset },
        });
        let failure = region_failure(
            &error,
            &id,
            Some(&folder),
            &Location::of_top(PathBuf::from("/wc")),
        );
        assert_eq!(
            *failure.details,
            Details::Rejected {
                reason: "folder-in-history",
                changeset: Some(changeset.to_string()),
                path: Some("people".to_owned()),
            }
        );
        assert!(
            failure
                .hint
                .as_deref()
                .unwrap()
                .contains("copies no history"),
            "{failure:?}"
        );
    }
}
