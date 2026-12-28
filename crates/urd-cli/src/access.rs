//! The regions of a remote repository as its working copy knows them: what the server said
//! of them at the last clone, sync or switch, with which of them the user reads and
//! writes. A status, a commit and the moves of the files go by it, and ask the server
//! nothing for it. It is the file `.urd/wc/regions`, a line per region:
//!
//! ```text
//! region hr rw people
//! region keys -- deploy/keys
//! ```
//!
//! `region`, the region's id, then `r` if the user reads its files and `w` if the user
//! writes them, `-` for each the user doesn't, then its folder, to the end of the line. No
//! file is no region: a working copy made before regions, or of a repository without them.
//! It is written whole, as a new file renamed over the old one, and the directory synced: a
//! crash leaves the one or the other.
//!
//! A folder of a region the user doesn't read is left out of the working copy, with every
//! folder inside it ([`RegionAccess::hidden`]): the user's commits keep it as their base
//! holds it, and a status never says its files are removed. See
//! [`follow`](crate::follow) for how a working copy follows the changes of the regions.

use std::fmt::Write as _;
use std::path::PathBuf;

use urd_engine::{Region, RegionAccess, RegionMap};
use urd_env::Env;
use urd_store::RegionId;
use urd_types::path::RepoPath;

use crate::config::{self, Read};
use crate::failure::{Details, Failure};
use crate::repo::wc_dir;
use crate::repository::Location;

/// The file of the regions, in `.urd/wc`.
pub const REGIONS_FILE: &str = "regions";

/// The text of `access`, as the file holds it.
pub fn text(access: &RegionAccess) -> String {
    let mut text = String::new();
    for region in access.map.regions() {
        let reads = if access.reads.contains(&region.id) {
            'r'
        } else {
            '-'
        };
        let writes = if access.writes.contains(&region.id) {
            'w'
        } else {
            '-'
        };
        let _ = writeln!(
            text,
            "region {} {reads}{writes} {}",
            region.id, region.folder
        );
    }
    text
}

/// The regions that `text` writes; or what is wrong with it.
///
/// # Errors
///
/// What is wrong with a line, or with the regions it makes.
pub fn parse(text: &str) -> Result<RegionAccess, String> {
    let mut access = RegionAccess::default();
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let Some(rest) = line.strip_prefix("region ") else {
            // A line of a later version.
            continue;
        };
        let mut parts = rest.splitn(3, ' ');
        let (Some(id), Some(flags), Some(folder)) = (parts.next(), parts.next(), parts.next())
        else {
            return Err(format!("a region without its access and folder: {line:?}"));
        };
        let id = RegionId::new(id).map_err(|error| format!("{id:?}: {error}"))?;
        let folder = RepoPath::new(folder).map_err(|error| format!("{folder:?}: {error}"))?;
        let (reads, writes) = match flags {
            "rw" => (true, true),
            "r-" => (true, false),
            "-w" => (false, true),
            "--" => (false, false),
            _ => return Err(format!("not an access: {flags:?}")),
        };
        if access.map.contains(&id) || access.map.at(&folder).is_some() {
            return Err(format!("the region {id}, or its folder, twice"));
        }
        if reads {
            access.reads.insert(id.clone());
        }
        if writes {
            access.writes.insert(id.clone());
        }
        access.map = std::mem::take(&mut access.map).with(Region::new(id, folder));
    }
    Ok(access)
}

/// The file of the regions of the working copy at `location`.
pub fn file(location: &Location) -> PathBuf {
    wc_dir(location).join(REGIONS_FILE)
}

/// The regions of the working copy at `location`, as it knows them: none if it has no file
/// of them.
///
/// # Errors
///
/// `damaged-repository` if the file does not read as regions; `io` if it can't be read.
pub async fn read<E: Env>(env: &E, location: &Location) -> Result<RegionAccess, Failure> {
    let path = file(location);
    let at = path.clone();
    let fs = env.fs().clone();
    let read = env
        .blocking(move || config::read_capped(&fs, &at))
        .await
        .map_err(|error| Failure::io("can't read", Some(&path), &error))?;
    let bytes = match read {
        Read::Missing => return Ok(RegionAccess::default()),
        Read::Bytes(bytes) => bytes,
        Read::TooLarge => return Err(damaged(&path, "it is too large")),
    };
    let text = std::str::from_utf8(&bytes).map_err(|_| damaged(&path, "it is not UTF-8"))?;
    parse(text).map_err(|why| damaged(&path, &why))
}

/// Writes `access` as the regions of the working copy at `location`, durably.
///
/// # Errors
///
/// `io` if the disk fails: then the file is as it was.
pub async fn write<E: Env>(
    env: &E,
    location: &Location,
    access: &RegionAccess,
) -> Result<(), Failure> {
    let (fs, dir, path) = (env.fs().clone(), wc_dir(location), file(location));
    let text = text(access);
    env.blocking(move || config::write_durably(&fs, &dir, &path, text.as_bytes()))
        .await
}

/// The failure of a file of regions at `path` that does not read, as `why` says.
fn damaged(path: &std::path::Path, why: &str) -> Failure {
    Failure::new(
        format!(
            "the regions of the working copy, {}, do not read: {why}",
            path.display()
        ),
        Some("`urd sync` writes them again".to_owned()),
        Details::DamagedRepository {
            path: path.to_path_buf(),
        },
    )
}

/// `access` as the working copy keeps it: each region's id and folder, and what the user
/// does with it, without its people or its state. A region that copies the history of its
/// folder is read, written and left out as an active one is, so the working copy follows
/// it as it would follow that one, and nothing more when the copy ends.
pub fn kept(access: &RegionAccess) -> RegionAccess {
    let mut map = RegionMap::new();
    for region in access.map.regions() {
        map = map.with(Region::new(region.id.clone(), region.folder.clone()));
    }
    RegionAccess {
        map,
        reads: access.reads.clone(),
        writes: access.writes.clone(),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]

    use std::collections::BTreeSet;

    use urd_engine::{CopyProgress, RegionState};
    use urd_store::Namespace;

    use super::*;

    fn region(id: &str, folder: &str) -> Region {
        Region::new(RegionId::new(id).unwrap(), RepoPath::new(folder).unwrap())
    }

    #[test]
    fn regions_read_back_as_they_were_written() {
        let id = |id: &str| RegionId::new(id).unwrap();
        let access = RegionAccess {
            map: RegionMap::new()
                .with(region("hr", "people"))
                .with(region("pay", "people/pay"))
                .with(region("keys", "deploy/my keys"))
                .with(region("ops", "deploy/ops")),
            reads: [id("hr"), id("keys")].into(),
            writes: [id("keys"), id("ops")].into(),
        };
        let text = text(&access);
        assert_eq!(
            text,
            "region hr r- people\nregion keys rw deploy/my keys\nregion ops -w deploy/ops\n\
             region pay -- people/pay\n"
        );
        assert_eq!(parse(&text), Ok(access));
        assert_eq!(parse(""), Ok(RegionAccess::default()));
        // A line of a later version is skipped.
        assert_eq!(parse("later x\n"), Ok(RegionAccess::default()));
        for bad in [
            "region hr\n",
            "region hr rx people\n",
            "region hr r- people\nregion hr r- staff\n",
            "region hr r- people\nregion staff r- people\n",
            "region h/r r- people\n",
            "region hr r- /people\n",
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_region_copying_its_history_is_kept_as_an_active_one() {
        let id = |id: &str| RegionId::new(id).unwrap();
        let mut copying = region("wiki", "wiki");
        copying.state = RegionState::Copying(CopyProgress::default());
        let of = |region: Region, reads: &[&str]| RegionAccess {
            map: RegionMap::new().with(region),
            reads: reads.iter().map(|text| id(text)).collect(),
            writes: BTreeSet::new(),
        };
        // A reader reads it in its namespace; anyone else leaves its folder out; and once
        // active, the working copy has nothing to follow.
        let reader = kept(&of(copying.clone(), &["wiki"]));
        assert_eq!(reader, kept(&of(region("wiki", "wiki"), &["wiki"])));
        let guide = RepoPath::new("wiki/guide.md").unwrap();
        assert_eq!(reader.namespace_of(&guide), Namespace::Region(id("wiki")));
        assert!(reader.may_read_namespace(&Namespace::Region(id("wiki"))));
        assert_eq!(reader.hidden().len(), 0);
        let other = kept(&of(copying, &[]));
        assert_eq!(
            other.unread(&guide).map(|region| &region.id),
            Some(&id("wiki"))
        );
        assert_eq!(other.hidden().len(), 1);
        assert_eq!(parse(&text(&other)), Ok(other));
    }
}
