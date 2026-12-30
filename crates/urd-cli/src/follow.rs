//! A working copy of a repository on a server following the changes of its regions: at
//! each sync and switch, at a clone, and after a command that finds them changed (a region
//! set or removed, a commit refused for them), the regions are asked of the server, with
//! which of them the user reads and writes now; where that differs from what the working
//! copy knew ([`access`]), its files are moved first, at the changeset they are at:
//!
//! - the files of a folder the user reads now, and didn't, are fetched and written;
//! - the files of a folder the user no longer reads are removed, but those the user
//!   changed, which are kept, and said in a warning;
//!
//! then the regions are written as the working copy knows them. A change in a folder the
//! user reads now, and didn't, stops it beforehand where a file of the folder would be
//! written over it, unless it holds what the folder holds there (a move that stopped wrote
//! it); a change in a folder the user no longer reads never does. A move that stopped is
//! made again by the next sync: the files written or removed are found as they should be.

use std::collections::BTreeSet;
use std::io;

use urd_engine::{Error, RegionAccess, RepoApi};
use urd_env::Env;
use urd_rpc::FetchProgress;
use urd_types::id::ChangesetId;
use urd_types::path::RepoPath;
use urd_types::shard::Change as TreeChange;
use urd_types::tree::{self, Entry};
use urd_wc::Change;

use crate::access;
use crate::commands::sync::refuse;
use crate::failure::{Details, Failure};
use crate::git::IgnoreRules;
use crate::materialize::{self, Moved, Step, diff_failure, on_disk};
use crate::progress::{self, Line};
use crate::remote::{Remote, objects_failure};
use crate::repo::{self, Scanned, engine_failure, store_dir};
use crate::repository::Location;

/// How many files are written or removed in one piece of blocking work.
const BATCH: usize = 256;

/// The regions of the repository as the server gives them now to the user of `remote`, as
/// the working copy keeps them.
///
/// # Errors
///
/// The failures of the server.
pub async fn ask<E: Env>(remote: &Remote<E>, location: &Location) -> Result<RegionAccess, Failure> {
    let now = remote
        .client()
        .region_access()
        .await
        .map_err(|error| engine_failure(&error, location))?;
    Ok(access::kept(&now))
}

/// Refuses a move of the working copy of `remote` whose status `scanned`, taken with the
/// regions it knew, holds changes the move would write over once the regions are `now`:
/// `uncommitted-changes`, with the paths of the first of them if `named`, for the move
/// `what`. Those in a folder the user reads both before and now are in the way, unless the
/// move is the regions' `alone`, with no other after it; those in a folder the user reads
/// now, and didn't, where the base holds another file, or a file above them; never those
/// in a folder the user doesn't read now.
///
/// # Errors
///
/// `uncommitted-changes`; the failures of the server.
pub async fn clean<E: Env>(
    remote: &Remote<E>,
    location: &Location,
    scanned: &Scanned,
    now: &RegionAccess,
    alone: bool,
    (what, named): (&str, bool),
) -> Result<(), Failure> {
    let base = scanned.workspace.head;
    let mut in_the_way = Vec::new();
    for change in &scanned.status.changes {
        let path = change.path();
        if now.unread(path).is_some() {
            continue;
        }
        let blocks = match (scanned.access.unread(path), base) {
            (None, _) => !alone,
            (Some(_), None) => false,
            (Some(_), Some(base)) => written_over(remote, location, base, change).await?,
        };
        if blocks {
            in_the_way.push(change);
        }
    }
    refuse(&in_the_way, what, named)
}

/// Follows the regions in the working copy at `location` of `remote`, after a command that
/// found them changed on the server, as a sync does but with no other move: the files of
/// the folders the user reads now, or no longer, are written or removed, and the working
/// copy goes by them. Gives whether it does: a change in the way, or a failure, stops
/// nothing of the command, and the working copy keeps going by the regions it knew, with a
/// warning in `warnings` that says why.
pub async fn after_change<E: Env>(
    env: &E,
    remote: &Remote<E>,
    location: &Location,
    rules: &IgnoreRules,
    warnings: &mut Vec<String>,
) -> bool {
    let mut notes = Vec::new();
    let followed = async {
        let scanned = Box::pin(repo::scan(env, remote, location, rules, &mut notes)).await?;
        let now = ask(remote, location).await?;
        let what = ("following the regions", true);
        Box::pin(clean(remote, location, &scanned, &now, true, what)).await?;
        let mut quiet = io::sink();
        let mut line = Line::new(&mut quiet, false);
        let both = (Some(&scanned), now);
        Box::pin(follow(env, remote, location, both, &mut line, &mut notes)).await
    }
    .await;
    warnings.append(&mut notes);
    match followed {
        Ok(_) => true,
        Err(failure) => {
            warnings.push(format!(
                "the working copy goes by the regions it knew until `urd sync` follows them: {}",
                failure.message
            ));
            false
        }
    }
}

/// Whether writing the files the changeset `base` holds would write over `change`, made in
/// a folder the working copy left out: the base holds another file at its path, a
/// directory there, or a file above it.
async fn written_over<E: Env>(
    remote: &Remote<E>,
    location: &Location,
    base: ChangesetId,
    change: &Change,
) -> Result<bool, Failure> {
    let failed = |error: Error| engine_failure(&error, location);
    let path = change.path();
    match remote.entry(base, path).await.map_err(failed)? {
        None => {}
        Some(Entry::Dir { .. } | Entry::Conflict { .. }) => return Ok(true),
        Some(Entry::File {
            content,
            size,
            kind,
        }) => {
            let same = change
                .now()
                .is_some_and(|now| (now.content, now.size, now.kind) == (content, size, kind));
            return Ok(!same);
        }
    }
    let mut above = path.parent();
    while let Some(dir) = above {
        if let Some(Entry::File { .. }) = remote.entry(base, &dir).await.map_err(failed)? {
            return Ok(true);
        }
        above = dir.parent();
    }
    Ok(false)
}

/// Moves the files of the working copy at `location` of `remote` from the regions it knows
/// to `now`, at the changeset they are at, as the [module documentation](self) says; then
/// writes `now` as the regions it knows. `scanned` is its status, taken with the regions it
/// knew: the changes it holds in a folder the user no longer reads are kept, and said in
/// `warnings`. With no status, as of a clone, it holds none.
///
/// # Errors
///
/// The failures of the server and of the disk.
pub async fn follow<E: Env>(
    env: &E,
    remote: &Remote<E>,
    location: &Location,
    (scanned, now): (Option<&Scanned>, RegionAccess),
    line: &mut Line<'_>,
    warnings: &mut Vec<String>,
) -> Result<Moved, Failure> {
    let was = remote.regions();
    if was == now {
        return Ok(Moved::default());
    }
    let mut moved = Moved::default();
    if let Some(base) = remote.checkout().base {
        let failed = |error: Error| engine_failure(&error, location);
        let root = remote.root_tree(base).await.map_err(failed)?;
        let hidden = |access: &RegionAccess| -> Vec<RepoPath> {
            access
                .hidden()
                .into_iter()
                .map(|region| region.folder.clone())
                .collect()
        };
        let (before, after) = (hidden(&was), hidden(&now));
        let shown: Vec<&RepoPath> = before.iter().filter(|f| !after.contains(f)).collect();
        let left: Vec<&RepoPath> = after.iter().filter(|f| !before.contains(f)).collect();
        // What is fetched next is what the user reads now.
        remote.hold_regions(now.clone());
        if !shown.is_empty() {
            let progress = FetchProgress::default();
            let fetch = remote.fetch(root, &progress);
            let describe = || {
                format!(
                    "fetched {} objects, {}",
                    progress.objects(),
                    progress::size(progress.bytes())
                )
            };
            let fetched = line.during(fetch, describe).await;
            line.end();
            if let Err(error) = fetched {
                remote.hold_regions(was);
                return Err(failed(objects_failure(error)));
            }
        }
        let changed: BTreeSet<&RepoPath> = scanned.map_or_else(BTreeSet::new, |scanned| {
            scanned.status.changes.iter().map(Change::path).collect()
        });
        let moving = Moving {
            env,
            remote,
            location,
        };
        let done = async {
            for folder in shown {
                moved.add(moving.show(base, folder, &now).await?);
            }
            for folder in left {
                let (did, kept) = moving.leave(base, folder, &was, &changed).await?;
                moved.add(did);
                warnings.extend(kept.iter().map(|path| {
                    format!(
                        "{path} is in a region you no longer read: your change to it is kept, \
                         but can't be committed"
                    )
                }));
            }
            Ok::<_, Failure>(())
        }
        .await;
        if let Err(failure) = done {
            remote.hold_regions(was);
            return Err(failure);
        }
    }
    remote.set_regions(now).await?;
    Ok(moved)
}

/// What a move of the folders of the regions works on.
struct Moving<'m, E: Env> {
    env: &'m E,
    remote: &'m Remote<E>,
    location: &'m Location,
}

impl<E: Env> Moving<'_, E> {
    /// The files of the base below `folder`, each with its path, in the order of paths;
    /// none if the base has no such folder.
    async fn files(
        &self,
        base: ChangesetId,
        folder: &RepoPath,
    ) -> Result<Vec<(RepoPath, tree::File)>, Failure> {
        let failed = |error: Error| engine_failure(&error, self.location);
        let Some(Entry::Dir { tree, .. }) =
            self.remote.entry(base, folder).await.map_err(failed)?
        else {
            return Ok(Vec::new());
        };
        let mut diff = tree::diff_files_async(None, Some(tree), self.remote.trees());
        let mut files = Vec::new();
        while let Some(item) = diff.next().await {
            let (below, change) = item.map_err(|error| diff_failure(error, self.location))?;
            if let TreeChange::Added(file) = change {
                let path = RepoPath::new(format!("{folder}/{below}")).map_err(|error| {
                    Failure::new(
                        format!("the repository is damaged: a path below {folder}: {error}"),
                        None,
                        Details::DamagedRepository {
                            path: store_dir(self.location),
                        },
                    )
                })?;
                files.push((path, file));
            }
        }
        Ok(files)
    }

    /// Writes the files of the base below `folder`, but those `now` still leaves out.
    async fn show(
        &self,
        base: ChangesetId,
        folder: &RepoPath,
        now: &RegionAccess,
    ) -> Result<Moved, Failure> {
        let mut moved = Moved::default();
        let mut steps = Vec::new();
        for (path, file) in self.files(base, folder).await? {
            if now.unread(&path).is_some() {
                continue;
            }
            let bytes = materialize::content(self.remote, now, &file, &path, self.location).await?;
            steps.push(Step::Write {
                path: on_disk(&self.location.top, &path),
                kind: file.kind,
                bytes,
            });
            if steps.len() >= BATCH {
                let batch = std::mem::take(&mut steps);
                moved.add(materialize::make(self.env, self.location, batch).await?);
            }
        }
        moved.add(materialize::make(self.env, self.location, steps).await?);
        Ok(moved)
    }

    /// Removes the files of the base below `folder` that `was` did not leave out already,
    /// but those `changed` holds, which are kept: given back.
    async fn leave(
        &self,
        base: ChangesetId,
        folder: &RepoPath,
        was: &RegionAccess,
        changed: &BTreeSet<&RepoPath>,
    ) -> Result<(Moved, Vec<RepoPath>), Failure> {
        let mut steps = Vec::new();
        let mut kept = Vec::new();
        for (path, _) in self.files(base, folder).await? {
            if was.unread(&path).is_some() {
                continue;
            }
            if changed.contains(&path) {
                kept.push(path);
                continue;
            }
            steps.push(Step::Remove {
                path: on_disk(&self.location.top, &path),
            });
        }
        let moved = materialize::make(self.env, self.location, steps).await?;
        Ok((moved, kept))
    }
}
