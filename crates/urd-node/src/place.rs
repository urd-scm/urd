//! Where a daemon is, for its clients: its folder, the file in it that says on which port of
//! the loopback it listens and which secret it asks for, and the lock it holds while it
//! serves.
//!
//! # The folder
//!
//! | Name | What it is |
//! |---|---|
//! | `lock` | held alone by the daemon while it runs: empty, never removed |
//! | `daemon` | where it listens and its secret ([`DAEMON_FILE`]), readable by its owner alone |
//! | `cache/` | a folder per server ([`cache_dir`]), and in it a cache per repository ([`repo_cache_dir`]) |
//!
//! The file `daemon` holds four lines: the mark [`DAEMON_MARK`], `port <port>`,
//! `secret <64 hex digits>` and `limit <bytes>`, the bound of its caches, which a client
//! does without if it is missing or does not read. The daemon writes it once it holds the lock, as a new file
//! renamed over the old one, and removes it at its stop. It is made readable and writable by
//! its owner alone on the systems that have owners of files; on Windows it takes the
//! permissions of its folder, which is in the user's own local application data, that
//! other users don't read.
//!
//! A client finds the daemon by its lock first: a lock it can take is one no daemon holds,
//! whatever file a daemon that died may have left. So a client never waits on a dead
//! daemon's port. It never makes the lock file: a folder without one has no daemon.

use std::ffi::OsString;
use std::fmt;
use std::fmt::Write as _;
use std::io;
use std::path::{Path, PathBuf};

use urd_env::{EntryKind, Env, File as _, Fs, LockKind, OpenOptions};

/// The file that says where the daemon listens, and its secret.
pub const DAEMON_FILE: &str = "daemon";

/// The file a daemon writes before it renames it to [`DAEMON_FILE`].
pub const DAEMON_DRAFT: &str = "daemon.new";

/// The first line of [`DAEMON_FILE`]: its format.
pub const DAEMON_MARK: &str = "urd-node 1";

/// The lock a daemon holds alone while it runs.
pub const LOCK_FILE: &str = "lock";

/// The folder of the caches, one per server.
pub const CACHE_DIR: &str = "cache";

/// The folder of the files virtual working copies read, in the daemon's folder: in it, a
/// folder for each repository read with the same regions, and in that a file for each
/// content, named by its id.
pub const FILES_DIR: &str = "files";

/// The folder of the redirected paths of virtual working copies, in the daemon's folder: in
/// it, a folder for each working copy, by its id, and in that the folder of each path it
/// redirects, at that path; and the trash, [`REDIRECTIONS_TRASH`], whose folders are being
/// removed. They count in what the daemon says it keeps, never toward the bound of its
/// caches: they are evicted with their working copy only.
pub const REDIRECTIONS_DIR: &str = "redirections";

/// The folder of the folders of redirected paths being removed, in [`REDIRECTIONS_DIR`]: no
/// id of a working copy, which is hexadecimal digits.
pub const REDIRECTIONS_TRASH: &str = ".trash";

/// The header in which a client presents the daemon's secret.
pub const SECRET_HEADER: &str = "x-urd-node-secret";

/// The header in which a client names the server the daemon is to stand in for: its
/// origin, as `https://host:port`.
pub const UPSTREAM_HEADER: &str = "x-urd-upstream";

/// The digits of a secret, in hexadecimal.
const SECRET_DIGITS: usize = 64;

/// The secret a daemon asks of every call: 32 random bytes, as 64 hex digits. It never shows
/// in a debug print.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(..)")
    }
}

impl Secret {
    /// A new secret, from the environment's randomness.
    pub(crate) fn generate<E: Env>(env: &E) -> io::Result<Self> {
        let mut bytes = [0; SECRET_DIGITS / 2];
        env.fill_random(&mut bytes)?;
        let mut text = String::with_capacity(SECRET_DIGITS);
        for byte in bytes {
            let _ = write!(text, "{byte:02x}");
        }
        Ok(Self(text))
    }

    /// The secret written as `text`, if it is one.
    fn parse(text: &str) -> Option<Self> {
        let good = text.len() == SECRET_DIGITS
            && text
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
        good.then(|| Self(text.to_owned()))
    }

    /// Its text, for the header [`SECRET_HEADER`].
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether `given` is this secret: compared in a time that does not depend on where
    /// they differ.
    pub(crate) fn matches(&self, given: &[u8]) -> bool {
        let mine = self.0.as_bytes();
        if given.len() != mine.len() {
            return false;
        }
        let differ = mine
            .iter()
            .zip(given)
            .fold(0_u8, |differ, (a, b)| differ | (a ^ b));
        differ == 0
    }
}

/// A daemon that runs: the port of the loopback it listens on, its secret, and the bound of
/// its caches.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    /// The port.
    pub port: u16,
    /// The secret.
    pub secret: Secret,
    /// The most its caches take on the disk, in bytes, if its file says.
    pub limit: Option<u64>,
}

/// The daemon whose folder is `dir`, if one runs.
///
/// # Errors
///
/// If the disk fails. A folder without a daemon, a missing folder, and a file a dead daemon
/// left are `Ok(None)`.
pub async fn find<E: Env>(env: &E, dir: &Path) -> io::Result<Option<Found>> {
    let (fs, dir) = (env.fs().clone(), dir.to_path_buf());
    env.blocking(move || {
        let lock = dir.join(LOCK_FILE);
        match fs.metadata(&lock) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        }
        // A lock this can take is one no daemon holds.
        if fs.try_lock(&lock, LockKind::Shared)?.is_some() {
            return Ok(None);
        }
        match read(&fs, &dir.join(DAEMON_FILE)) {
            Ok(text) => Ok(parse(&text)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    })
    .await
}

/// Writes `found` as the daemon of the folder `dir`, which it holds the lock of: readable by
/// its owner alone, durably.
pub(crate) async fn write<E: Env>(env: &E, dir: &Path, found: &Found) -> io::Result<()> {
    let (fs, dir, text) = (env.fs().clone(), dir.to_path_buf(), text(found));
    env.blocking(move || {
        let draft = dir.join(DAEMON_DRAFT);
        // A draft a crash left may have other permissions: a new file has the right ones.
        match fs.remove_file(&draft) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let file = fs.open(
            &draft,
            &OpenOptions {
                private: true,
                ..OpenOptions::create_new()
            },
        )?;
        file.write_all_at(text.as_bytes(), 0)?;
        file.sync_data()?;
        drop(file);
        fs.rename(&draft, &dir.join(DAEMON_FILE))?;
        fs.sync_dir(&dir)
    })
    .await
}

/// Removes the file of the daemon of the folder `dir`, at its stop.
pub(crate) async fn remove<E: Env>(env: &E, dir: &Path) -> io::Result<()> {
    let (fs, dir) = (env.fs().clone(), dir.to_path_buf());
    env.blocking(move || match fs.remove_file(&dir.join(DAEMON_FILE)) {
        Ok(()) => fs.sync_dir(&dir),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    })
    .await
}

/// The text of the file of the daemon `found`.
fn text(found: &Found) -> String {
    let mut text = format!(
        "{DAEMON_MARK}\nport {}\nsecret {}\n",
        found.port,
        found.secret.as_str()
    );
    if let Some(limit) = found.limit {
        let _ = writeln!(text, "limit {limit}");
    }
    text
}

/// The daemon the file `text` names, if it reads.
fn parse(text: &str) -> Option<Found> {
    let mut lines = text.lines();
    if lines.next()? != DAEMON_MARK {
        return None;
    }
    let port = lines.next()?.strip_prefix("port ")?.parse().ok()?;
    let secret = Secret::parse(lines.next()?.strip_prefix("secret ")?)?;
    let limit = lines
        .next()
        .and_then(|line| line.strip_prefix("limit ")?.parse().ok());
    (port != 0).then_some(Found {
        port,
        secret,
        limit,
    })
}

/// The bytes of the file `path`, as text: at most a few hundred bytes are read.
fn read<F: Fs>(fs: &F, path: &Path) -> io::Result<String> {
    let file = fs.open(path, &OpenOptions::read_only())?;
    let mut bytes = vec![0; 256];
    let mut len = 0;
    loop {
        let read = file.read_at(&mut bytes[len..], len as u64)?;
        if read == 0 {
            break;
        }
        len += read;
        if len == bytes.len() {
            break;
        }
    }
    bytes.truncate(len);
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// The folder of the caches of the server of `origin`, in the daemon's folder `dir`: a
/// folder of [`CACHE_DIR`] whose name is made of the origin's letters, digits, dots and
/// dashes, and a hash of the whole origin, so that no two origins share one and every
/// system takes the name. It holds a cache per repository ([`repo_cache_dir`]).
pub fn cache_dir(dir: &Path, origin: &str) -> PathBuf {
    dir.join(CACHE_DIR).join(folder_name(origin))
}

/// The cache of the repository `repo` of the server of `origin`, in the daemon's folder
/// `dir`: a folder of the server's ([`cache_dir`]) whose name is made of the repository's
/// letters, digits, dots and dashes, and a hash of its whole name, so that no two
/// repositories share one, and none shares what the daemon holds of another.
pub fn repo_cache_dir(dir: &Path, origin: &str, repo: &str) -> PathBuf {
    cache_dir(dir, origin).join(folder_name(repo))
}

/// The entries of a store of `urd-local` other than its format mark, which goes last, so
/// that a removal stopped half way is found and finished at the next opening.
const OLD_STORE: [&str; 6] = [
    urd_local::OBJECTS_DIR,
    urd_local::META_DIR,
    urd_local::REGIONS_DIR,
    urd_local::LOCK_FILE,
    urd_local::INTENT_FILE,
    urd_local::FORMAT_DRAFT,
];

/// Removes from the folder of caches `cache` each cache of an older daemon: a store of
/// `urd-local` directly in the folder of a server, its format mark there, which nothing
/// reads since the caches are kept per repository. The caches of repositories beside it,
/// in folders of their own, are kept.
///
/// # Errors
///
/// The failure of the disk; what was removed stays removed, and the next opening finishes.
pub(crate) fn remove_old_caches<F: Fs>(fs: &F, cache: &Path) -> io::Result<()> {
    let servers = match fs.read_dir(cache) {
        Ok(servers) => servers,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for server in servers {
        if server.kind != EntryKind::Dir {
            continue;
        }
        let dir = cache.join(&server.name);
        let mark = dir.join(urd_local::FORMAT_FILE);
        match fs.metadata(&mark) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        }
        for name in OLD_STORE {
            remove_tree(fs, &dir.join(name))?;
        }
        remove_tree(fs, &mark)?;
        fs.sync_dir(&dir)?;
    }
    Ok(())
}

/// Makes the folder of each server in the folder of caches `cache`, and each cache in it,
/// its owner's alone, as an older daemon may have left them open, and removes what an
/// eviction a crash cut short left ([`TRASH_PREFIX`]).
///
/// # Errors
///
/// The failure of the disk, or of a folder that can't be made private. A cache that was
/// not removed whole is logged, and removed at the next opening.
///
/// [`TRASH_PREFIX`]: crate::TRASH_PREFIX
pub(crate) fn tidy<F: Fs>(fs: &F, cache: &Path) -> io::Result<()> {
    for server in fs.read_dir(cache)? {
        if server.kind != EntryKind::Dir {
            continue;
        }
        let dir = cache.join(&server.name);
        fs.make_dir_private(&dir)?;
        for entry in fs.read_dir(&dir)? {
            if entry.kind != EntryKind::Dir {
                continue;
            }
            let path = dir.join(&entry.name);
            if crate::room::is_trash(&entry.name) {
                if let Err(error) = remove_tree(fs, &path) {
                    tracing::warn!(path = %path.display(), %error, "an evicted cache was not removed");
                }
            } else {
                fs.make_dir_private(&path)?;
            }
        }
    }
    Ok(())
}

/// Removes `path`, a file or a directory with all it holds, if it is there.
pub(crate) fn remove_tree<F: Fs>(fs: &F, path: &Path) -> io::Result<()> {
    match fs.metadata(path) {
        Ok(found) if found.kind == EntryKind::Dir => {}
        Ok(_) => {
            return match fs.remove_file(path) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
                _ => Ok(()),
            };
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    }
    for entry in fs.read_dir(path)? {
        let inner = path.join(&entry.name);
        match entry.kind {
            EntryKind::Dir => remove_tree(fs, &inner)?,
            _ => match fs.remove_file(&inner) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                _ => {}
            },
        }
    }
    match fs.remove_dir(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// A name of a folder for `text`: its letters, digits, dots and dashes, the others as
/// dashes, at most 64 of them, then 12 hex digits of a hash of the whole of it.
fn folder_name(text: &str) -> String {
    let mut name: String = text
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .take(64)
        .collect();
    let hash = blake3::hash(text.as_bytes());
    for byte in &hash.as_bytes()[..6] {
        let _ = write!(name, "{byte:02x}");
    }
    name
}

/// The family of systems whose rule says where the daemon's folder is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    /// Linux and the other systems of the Unix family but macOS: under
    /// `$XDG_CACHE_HOME`, if it is an absolute path, else `$HOME/.cache`.
    Unix,
    /// macOS: under `$HOME/Library/Caches`.
    Mac,
    /// Windows: under `%LOCALAPPDATA%`.
    Windows,
}

impl Place {
    /// The family of the system this was built for.
    pub const CURRENT: Self = if cfg!(windows) {
        Self::Windows
    } else if cfg!(target_os = "macos") {
        Self::Mac
    } else {
        Self::Unix
    };
}

/// The daemon's folder by the rule of `place`, from the variables `var` gives: `urd/node`
/// in the user's folder of caches. `None` if the variables name no such folder.
pub fn default_folder(place: Place, var: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let set = |name: &str| var(name).filter(|value| !value.is_empty());
    let caches = match place {
        Place::Unix => {
            // An absolute path, by the rule of Unix whatever system this runs on.
            let xdg =
                set("XDG_CACHE_HOME").filter(|dir| dir.as_encoded_bytes().first() == Some(&b'/'));
            match xdg {
                Some(dir) => PathBuf::from(dir),
                None => PathBuf::from(set("HOME")?).join(".cache"),
            }
        }
        Place::Mac => PathBuf::from(set("HOME")?).join("Library").join("Caches"),
        Place::Windows => PathBuf::from(set("LOCALAPPDATA")?),
    };
    Some(caches.join("urd").join("node"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
        let pairs: Vec<(String, OsString)> = pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), OsString::from(value)))
            .collect();
        move |name| {
            pairs
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
        }
    }

    #[test]
    fn the_folder_follows_the_rule_of_each_system() {
        let unix = default_folder(Place::Unix, vars(&[("HOME", "/home/ada")]));
        assert_eq!(
            unix,
            Some(Path::new("/home/ada/.cache").join("urd").join("node"))
        );
        let xdg = default_folder(
            Place::Unix,
            vars(&[("HOME", "/home/ada"), ("XDG_CACHE_HOME", "/var/cache/ada")]),
        );
        assert_eq!(
            xdg,
            Some(Path::new("/var/cache/ada").join("urd").join("node"))
        );
        let relative = default_folder(
            Place::Unix,
            vars(&[("HOME", "/home/ada"), ("XDG_CACHE_HOME", "cache")]),
        );
        assert_eq!(relative, unix);
        let mac = default_folder(Place::Mac, vars(&[("HOME", "/Users/ada")]));
        assert_eq!(
            mac,
            Some(
                Path::new("/Users/ada")
                    .join("Library")
                    .join("Caches")
                    .join("urd")
                    .join("node")
            )
        );
        let windows = default_folder(
            Place::Windows,
            vars(&[("LOCALAPPDATA", r"C:\Users\ada\AppData\Local")]),
        );
        assert_eq!(
            windows,
            Some(
                Path::new(r"C:\Users\ada\AppData\Local")
                    .join("urd")
                    .join("node")
            )
        );
        for place in [Place::Unix, Place::Mac, Place::Windows] {
            assert_eq!(default_folder(place, vars(&[])), None, "{place:?}");
            assert_eq!(
                default_folder(place, vars(&[("HOME", "")])),
                None,
                "{place:?}"
            );
        }
    }

    #[test]
    fn the_file_of_a_daemon_reads_back_and_nothing_else_does() {
        let found = Found {
            port: 40_123,
            secret: Secret::parse(&"0123456789abcdef".repeat(4)).unwrap(),
            limit: Some(10 << 30),
        };
        assert_eq!(parse(&text(&found)), Some(found.clone()));
        let good = text(&found);
        assert!(good.ends_with("\nlimit 10737418240\n"), "{good:?}");
        // A daemon that says no bound, as an older one, or a bound this does not read.
        let unbound = Found {
            limit: None,
            ..found.clone()
        };
        assert_eq!(parse(&text(&unbound)), Some(unbound.clone()));
        for other in ["limit ten\n", "limit -1\n", "speed 9\n", ""] {
            let older = good.replace("limit 10737418240\n", other);
            assert_eq!(parse(&older), Some(unbound.clone()), "{older:?}");
        }
        for bad in [
            String::new(),
            good.replace(DAEMON_MARK, "urd-node 2"),
            good.replace("port 40123", "port 0"),
            good.replace("port 40123", "port 70000"),
            good.replace("port ", "port: "),
            good.replace("0123456789abcdef\n", "0123456789abcde\n"),
            good.replace("0123456789abcdef\n", "0123456789abcdeF\n"),
            good.lines().take(2).collect::<Vec<_>>().join("\n"),
        ] {
            assert_eq!(parse(&bad), None, "{bad:?}");
        }
        assert_eq!(format!("{:?}", found.secret), "Secret(..)");
    }

    #[test]
    fn a_secret_matches_itself_alone() {
        let secret = Secret::parse(&"ab".repeat(32)).unwrap();
        assert!(secret.matches("ab".repeat(32).as_bytes()));
        for other in [
            "",
            "ab",
            &"ab".repeat(33),
            &format!("{}ac", "ab".repeat(31)),
        ] {
            assert!(!secret.matches(other.as_bytes()), "{other}");
        }
    }

    #[test]
    fn each_origin_has_a_cache_of_its_own_with_a_plain_name() {
        let dir = Path::new("/n");
        let origins = [
            "https://forge.example",
            "https://forge.example:443",
            "http://forge.example",
            "http://[::1]:7700",
            "http://127.0.0.1:7700",
            "HTTP://Forge.Example",
        ];
        let mut names = std::collections::BTreeSet::new();
        for origin in origins {
            let path = cache_dir(dir, origin);
            assert_eq!(path.parent(), Some(dir.join(CACHE_DIR).as_path()));
            let name = path.file_name().unwrap().to_str().unwrap().to_owned();
            assert!(
                name.bytes().all(|b| b.is_ascii_lowercase()
                    || b.is_ascii_digit()
                    || b == b'.'
                    || b == b'-'),
                "{name}"
            );
            assert!(names.insert(name), "{origin}");
        }
        assert_eq!(cache_dir(dir, origins[0]), cache_dir(dir, origins[0]));
    }

    #[test]
    fn each_repository_of_a_server_has_a_cache_of_its_own() {
        let dir = Path::new("/n");
        let origin = "https://forge.example";
        let repos = ["mono", "Mono", "team/mono", "team-mono", "a.b"];
        let mut names = std::collections::BTreeSet::new();
        for repo in repos {
            let path = repo_cache_dir(dir, origin, repo);
            assert_eq!(path.parent(), Some(cache_dir(dir, origin).as_path()));
            let name = path.file_name().unwrap().to_str().unwrap().to_owned();
            assert!(
                name.bytes().all(|b| b.is_ascii_lowercase()
                    || b.is_ascii_digit()
                    || b == b'.'
                    || b == b'-'),
                "{name}"
            );
            assert!(names.insert(name), "{repo}");
        }
        assert_ne!(
            repo_cache_dir(dir, origin, "mono"),
            repo_cache_dir(dir, "https://other.example", "mono")
        );
    }

    /// A new, empty folder in the system's temporary folder, named after `what`.
    fn scratch(env: &urd_env::RealEnv, what: &str) -> PathBuf {
        let name = format!("urd-node-{what}-{:016x}", env.random_u64().unwrap());
        let dir = std::env::temp_dir().join(name);
        env.fs().create_dir_all(&dir).unwrap();
        dir
    }

    /// Writes an empty file at `path`.
    fn touch<F: Fs>(fs: &F, path: &Path) {
        drop(fs.open(path, &OpenOptions::create_new()).unwrap());
    }

    #[test]
    fn every_old_cache_is_removed_and_a_folder_of_caches_that_is_missing_holds_none() {
        let env = urd_env::RealEnv::new();
        let fs = env.fs();
        let dir = scratch(&env, "old-caches");
        let cache = dir.join(CACHE_DIR);
        // No folder of caches: nothing to remove.
        remove_old_caches(fs, &cache).unwrap();

        // The folder of a server of the new layout, first in the order of names, holds
        // caches of repositories alone; that of another server, after it, holds a store of
        // the old layout beside the cache of a repository.
        let (new, old) = (cache.join("a-server"), cache.join("b-server"));
        fs.create_dir_all(&new.join("mono").join(urd_local::OBJECTS_DIR))
            .unwrap();
        touch(fs, &new.join("mono").join(urd_local::FORMAT_FILE));
        fs.create_dir_all(&old.join(urd_local::OBJECTS_DIR).join("segments"))
            .unwrap();
        fs.create_dir_all(&old.join("mono")).unwrap();
        touch(fs, &old.join("mono").join(urd_local::FORMAT_FILE));
        for file in [
            urd_local::FORMAT_FILE,
            urd_local::LOCK_FILE,
            urd_local::INTENT_FILE,
        ] {
            touch(fs, &old.join(file));
        }
        touch(
            fs,
            &old.join(urd_local::OBJECTS_DIR).join("segments").join("1"),
        );
        remove_old_caches(fs, &cache).unwrap();
        let names = |path: &Path| -> Vec<OsString> {
            fs.read_dir(path)
                .unwrap()
                .into_iter()
                .map(|entry| entry.name)
                .collect()
        };
        assert_eq!(names(&old), [OsString::from("mono")]);
        assert_eq!(names(&new), [OsString::from("mono")]);
        assert!(
            fs.metadata(&old.join("mono").join(urd_local::FORMAT_FILE))
                .is_ok()
        );
        assert!(
            fs.metadata(&new.join("mono").join(urd_local::FORMAT_FILE))
                .is_ok()
        );

        // A folder of caches that is no folder is a failure of the disk, not an empty one.
        let file = dir.join("file");
        touch(fs, &file);
        assert!(remove_old_caches(fs, &file).is_err());
        remove_tree(fs, &dir).unwrap();
        assert!(fs.metadata(&dir).is_err());
    }

    /// Gives `path` the permission bits `mode`.
    #[cfg(unix)]
    #[allow(
        clippy::disallowed_methods,
        reason = "the test takes away its own rights on a folder, as a disk that refuses"
    )]
    fn set_mode(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn a_tree_that_is_missing_is_removed_and_one_the_disk_refuses_to_remove_is_a_failure() {
        let env = urd_env::RealEnv::new();
        let fs = env.fs();
        let dir = scratch(&env, "remove-tree");
        remove_tree(fs, &dir.join("missing")).unwrap();
        let file = dir.join("file");
        touch(fs, &file);
        #[cfg(unix)]
        {
            // A path through a file is no path the disk can look at.
            let through = remove_tree(fs, &file.join("inner")).unwrap_err();
            assert_eq!(through.kind(), io::ErrorKind::NotADirectory);
        }
        remove_tree(fs, &file).unwrap();
        fs.create_dir_all(&dir.join("tree").join("inner")).unwrap();
        touch(fs, &dir.join("tree").join("inner").join("file"));
        touch(fs, &dir.join("tree").join("file"));
        remove_tree(fs, &dir.join("tree")).unwrap();
        assert!(fs.metadata(&dir.join("tree")).is_err());
        #[cfg(unix)]
        refused_removals(fs, &dir);
        remove_tree(fs, &dir).unwrap();
        assert!(fs.metadata(&dir).is_err());
    }

    /// What can't be removed for want of the rights in the folder `dir` is a failure: a file
    /// or a folder in a folder its owner may not write, a file in a folder it may not
    /// write, a folder it may not search; the folder left as it was found.
    #[cfg(unix)]
    fn refused_removals<F: Fs>(fs: &F, dir: &Path) {
        let (locked, full) = (dir.join("locked"), dir.join("full"));
        fs.create_dir_all(&locked.join("folder")).unwrap();
        touch(fs, &locked.join("file"));
        touch(fs, &locked.join("folder").join("file"));
        fs.create_dir_all(&full).unwrap();
        touch(fs, &full.join("file"));
        set_mode(&locked, 0o500);
        set_mode(&full, 0o500);
        // The owner's rights are not checked for a user who may do anything.
        if fs
            .open(&locked.join("probe"), &OpenOptions::create_new())
            .is_ok()
        {
            set_mode(&locked, 0o700);
            set_mode(&full, 0o700);
            return;
        }
        let refused = |path: &Path| remove_tree(fs, path).unwrap_err().kind();
        assert_eq!(
            refused(&locked.join("file")),
            io::ErrorKind::PermissionDenied
        );
        // The file in the folder goes; the folder itself, in `locked`, can't.
        assert_eq!(
            refused(&locked.join("folder")),
            io::ErrorKind::PermissionDenied
        );
        assert!(fs.metadata(&locked.join("folder").join("file")).is_err());
        // The file the folder refuses to give up is the failure, not the folder left full.
        assert_eq!(refused(&full), io::ErrorKind::PermissionDenied);
        assert!(fs.metadata(&full.join("file")).is_ok());

        // A folder of caches whose server's folder can't be searched: whether it holds a
        // store of the old layout can't be known.
        let cache = dir.join("cache");
        fs.create_dir_all(&cache.join("server")).unwrap();
        set_mode(&cache.join("server"), 0o600);
        assert_eq!(
            remove_old_caches(fs, &cache).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        set_mode(&cache.join("server"), 0o700);
        set_mode(&locked, 0o700);
        set_mode(&full, 0o700);
    }
}
