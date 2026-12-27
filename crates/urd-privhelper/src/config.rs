//! The administrator's settings: `/etc/urd/privhelper.toml` ([`PATH`]), read once when the
//! helper starts.
//!
//! Every setting is off unless the file turns it on, and a helper without the file allows
//! nothing more than its verbs' fixed options. The file is a small part of TOML: blank
//! lines, comments (`#` to the end of the line), and lines `key = value`, each key at most
//! once; anything else (a table, another key, a value that is not `true` or `false`) stops
//! the helper with the line it didn't take, rather than run with settings the administrator
//! didn't mean. The one key:
//!
//! - `allow_root = true`: `mount-fuse` may be asked for a mount root may enter as well
//!   (`allow_other`, as `user_allow_other` in `/etc/fuse.conf` lets `fusermount3` grant),
//!   for a rootful container runtime that bind-mounts a working copy. The caller's daemon
//!   then refuses every request whose user is neither the mount's nor root.
//!
//! The file must be root's, a regular file reached without a link, that no one else may
//! write (no group or other write bit): a file another user could change would let them
//! grant themselves what only the administrator may.

use std::fmt;
#[cfg(unix)]
use std::path::Path;

/// Where the settings are.
pub const PATH: &str = "/etc/urd/privhelper.toml";

/// What the administrator allows past the verbs' fixed options.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Settings {
    /// Whether `mount-fuse` may make a mount root may enter (`allow_other`).
    pub allow_root: bool,
}

/// Why the settings can't be taken.
#[derive(Debug)]
pub enum ConfigError {
    /// A line that is not one the file takes.
    Line {
        /// Its number, from 1.
        line: usize,
        /// What is wrong with it.
        why: String,
    },
    /// The file is not root's alone to write, or not a regular file reached without a link.
    Unsafe(String),
    /// The file can't be read.
    Io(std::io::Error),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigError::Line { line, why } => write!(f, "line {line}: {why}"),
            ConfigError::Unsafe(why) => f.write_str(why),
            ConfigError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for ConfigError {}

/// Reads the settings from `text`.
///
/// # Errors
///
/// [`ConfigError::Line`] for the first line it doesn't take.
pub fn parse(text: &str) -> Result<Settings, ConfigError> {
    let mut settings = Settings::default();
    let mut seen = false;
    for (index, raw) in text.lines().enumerate() {
        let line = index + 1;
        let refuse = |why: &str| ConfigError::Line {
            line,
            why: why.to_owned(),
        };
        let content = raw.split_once('#').map_or(raw, |(before, _)| before).trim();
        if content.is_empty() {
            continue;
        }
        let Some((key, value)) = content.split_once('=') else {
            return Err(refuse("not `key = value`"));
        };
        let (key, value) = (key.trim(), value.trim());
        match key {
            "allow_root" => {
                if seen {
                    return Err(refuse("allow_root is set twice"));
                }
                seen = true;
                settings.allow_root = match value {
                    "true" => true,
                    "false" => false,
                    _ => return Err(refuse("allow_root takes true or false")),
                };
            }
            "" => return Err(refuse("a value without a key")),
            other => {
                return Err(ConfigError::Line {
                    line,
                    why: format!("unknown key {other:?} (the one key is allow_root)"),
                });
            }
        }
    }
    Ok(settings)
}

/// Reads the settings of the file at `path`: `None` if there is none.
///
/// # Errors
///
/// [`ConfigError::Unsafe`] for a file that is not root's alone to write, a link or not a
/// regular file; [`ConfigError::Io`] if it can't be read; [`ConfigError::Line`] for a line
/// it doesn't take.
#[cfg(unix)]
pub fn read(path: &Path) -> Result<Option<Settings>, ConfigError> {
    use rustix::fs::{FileType, Mode, OFlags};

    // The file is opened without following a link, and checked through the descriptor read.
    let file = match rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(file) => file,
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(rustix::io::Errno::LOOP) => {
            return Err(ConfigError::Unsafe(format!(
                "{} is a symbolic link: the settings are a file of root's",
                path.display()
            )));
        }
        Err(e) => return Err(ConfigError::Io(e.into())),
    };
    let st = rustix::fs::fstat(&file).map_err(|e| ConfigError::Io(e.into()))?;
    if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
        return Err(ConfigError::Unsafe(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    if st.st_uid != 0 {
        return Err(ConfigError::Unsafe(format!(
            "{} belongs to uid {}, not to root",
            path.display(),
            st.st_uid
        )));
    }
    if st.st_mode & 0o022 != 0 {
        return Err(ConfigError::Unsafe(format!(
            "{} may be written by others than root (mode {:o})",
            path.display(),
            st.st_mode & 0o7777
        )));
    }
    // A few lines: at most 64 KiB are read.
    let mut bytes = vec![0u8; 64 << 10];
    let mut len = 0;
    while len < bytes.len() {
        let rest = bytes.get_mut(len..).unwrap_or_default();
        match rustix::io::read(&file, rest) {
            Ok(0) => break,
            Ok(n) => len += n,
            Err(rustix::io::Errno::INTR) => {}
            Err(e) => return Err(ConfigError::Io(e.into())),
        }
    }
    bytes.truncate(len);
    let text = String::from_utf8(bytes).map_err(|_| ConfigError::Line {
        line: 1,
        why: "the file is not UTF-8".to_owned(),
    })?;
    parse(&text).map(Some)
}
