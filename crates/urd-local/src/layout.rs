//! The names of a repository's directory, its format mark, and the work on them that runs
//! inside blocking work: making the directory, reading and writing `format`, and checking
//! that the stores are there.

use std::io;
use std::path::Path;

use urd_env::{EntryKind, File, Fs, OpenOptions};
use urd_meta::LOCAL_FILE;

use crate::OpenError;

/// The format mark: what `format` holds, exactly, in a repository of this version.
pub const FORMAT_MARK: &[u8] = b"urd-local 1\n";

/// The name of the format mark's file.
pub const FORMAT_FILE: &str = "format";

/// The name of the lock file: empty, never removed, never renamed.
pub const LOCK_FILE: &str = "lock";

/// The name of the turnstile of the lock, a lock file of its own that every opening passes
/// before it takes the lock (see the [crate documentation](crate#the-lock)): empty, never
/// removed, never renamed, made by the first opening that needs it.
pub const INTENT_FILE: &str = "intent";

/// The name of the directory of the store of objects.
pub const OBJECTS_DIR: &str = "objects";

/// The name of the directory of the metadata store. Its file is
/// [`urd_meta::LOCAL_FILE`].
pub const META_DIR: &str = "meta";

/// The name `format` is written under, before it is renamed into place.
pub const FORMAT_DRAFT: &str = "format.new";

/// The most bytes of an unknown `format` that an error carries.
pub(crate) const MAX_FOUND: usize = 64;

/// Makes the directory `dir`, unless it is there, and makes its entry durable in its
/// parent, whoever made it. The parent must exist: only `dir` is made.
pub(crate) fn make_dir<F: Fs>(fs: &F, dir: &Path) -> Result<(), OpenError> {
    let parent = dir.parent().filter(|parent| !parent.as_os_str().is_empty());
    if let Some(parent) = parent {
        fs.metadata(parent)
            .map_err(|error| OpenError::io(parent.to_path_buf(), error))?;
    }
    fs.create_dir_all(dir)
        .map_err(|error| OpenError::io(dir.to_path_buf(), error))?;
    if let Some(parent) = parent {
        fs.sync_dir(parent)
            .map_err(|error| OpenError::io(parent.to_path_buf(), error))?;
    }
    Ok(())
}

/// What `format` holds in `dir`: `None` if it is missing, else its first bytes, one more
/// than an error carries, so that a longer file never passes for the mark.
pub(crate) fn read_format<F: Fs>(fs: &F, dir: &Path) -> Result<Option<Vec<u8>>, OpenError> {
    let path = dir.join(FORMAT_FILE);
    let failed = |error| OpenError::io(path.clone(), error);
    let file = match fs.open(&path, &OpenOptions::read_only()) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(failed(error)),
    };
    let mut found = vec![0; MAX_FOUND + 1];
    let mut len = 0;
    while len < found.len() {
        match file.read_at(&mut found[len..], len as u64) {
            Ok(0) => break,
            Ok(read) => len += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(failed(error)),
        }
    }
    found.truncate(len);
    Ok(Some(found))
}

/// Writes `format` in `dir`: the mark under another name, synced, renamed into place, and
/// the directory synced. So `format` is always whole, or missing.
pub(crate) fn write_format<F: Fs>(fs: &F, dir: &Path) -> Result<(), OpenError> {
    let (draft, path) = (dir.join(FORMAT_DRAFT), dir.join(FORMAT_FILE));
    let at = |path: &Path| {
        let path = path.to_path_buf();
        move |error| OpenError::io(path, error)
    };
    // A draft that an earlier attempt left is overwritten.
    let options = OpenOptions {
        truncate: true,
        ..OpenOptions::create()
    };
    let file = fs.open(&draft, &options).map_err(at(&draft))?;
    file.write_all_at(FORMAT_MARK, 0).map_err(at(&draft))?;
    file.sync_data().map_err(at(&draft))?;
    // Closed before the rename, which Windows refuses for an open file.
    drop(file);
    fs.rename(&draft, &path).map_err(at(&path))?;
    fs.sync_dir(dir).map_err(at(dir))
}

/// Checks that both stores of the repository in `dir` are there: opening one never makes
/// it anew in a repository.
pub(crate) fn check_stores<F: Fs>(fs: &F, dir: &Path) -> Result<(), OpenError> {
    let objects = dir.join(OBJECTS_DIR);
    let meta = dir.join(META_DIR).join(LOCAL_FILE);
    for (path, kind) in [(objects, EntryKind::Dir), (meta, EntryKind::File)] {
        match fs.metadata(&path) {
            // A link, to another disk say, is followed when the store opens.
            Ok(found) if found.kind == kind || found.kind == EntryKind::Symlink => {}
            Ok(_) => return Err(OpenError::MissingStore { path }),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(OpenError::MissingStore { path });
            }
            Err(error) => return Err(OpenError::io(path, error)),
        }
    }
    Ok(())
}
