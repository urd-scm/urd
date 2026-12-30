//! The sign-ins a user made with an SSH key: `logins.toml`, beside the file of tokens (see
//! [`tokens`](crate::tokens)), one per server's origin:
//!
//! ```toml
//! ["https://forge.example"]
//! user = "ada"
//! key = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAI... ada@laptop"
//! file = "/home/ada/.ssh/id_ed25519"
//! expires = 1798650000
//! ```
//!
//! `urd login` writes it, with the token it got; a command whose token is about to expire
//! reads it to sign in again by itself, with the same key, when that asks nothing of anyone:
//! a key the agent holds, or a key file with no passphrase. `file` is the private key the
//! sign-in was given, if one was; `expires` is when the token expires, in seconds since 1970.
//! It holds no secret, and is written as the file of tokens is, readable by its owner alone.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use toml::de::{DeTable, DeValue};
use urd_auth::ssh::KeyLine;
use urd_env::Env;

use crate::config;
use crate::failure::Failure;

/// The name of the file, beside the file of tokens.
pub const LOGINS_FILE: &str = "logins.toml";

/// The largest file read.
const MAX_LEN: u64 = 1 << 20;

/// A sign-in with an SSH key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Login {
    /// Who signed in.
    pub user: String,
    /// The key that signed.
    pub key: KeyLine,
    /// The private key given to the sign-in, if one was.
    pub file: Option<PathBuf>,
    /// When the token expires, in seconds since 1970.
    pub expires: u64,
}

/// The file of sign-ins beside the file of tokens `tokens`.
pub fn file_beside(tokens: &Path) -> PathBuf {
    tokens.with_file_name(LOGINS_FILE)
}

/// The sign-ins `file` keeps, by origin; none if it is missing.
///
/// # Errors
///
/// `invalid-config` if it is not valid; `io` if it can't be read.
pub async fn read<E: Env>(env: &E, file: &Path) -> Result<BTreeMap<String, Login>, Failure> {
    let (fs, at) = (env.fs().clone(), file.to_path_buf());
    let bytes = env
        .blocking(move || crate::tokens::read_bounded(&fs, &at, MAX_LEN))
        .await
        .map_err(|error| Failure::io("can't read", Some(file), &error))?;
    let Some(bytes) = bytes else {
        return Ok(BTreeMap::new());
    };
    let invalid = |key: Option<String>, why: &str| config::invalid_config(file, None, key, why);
    let text = std::str::from_utf8(&bytes).map_err(|_| invalid(None, "it is not UTF-8"))?;
    let table = DeTable::parse(text).map_err(|_| invalid(None, "it is not valid TOML"))?;
    let mut logins = BTreeMap::new();
    for (origin, entry) in table.get_ref() {
        let origin = origin.get_ref().to_string();
        let DeValue::Table(entry) = entry.get_ref() else {
            return Err(invalid(Some(origin), "a sign-in is a table"));
        };
        let login = parse(entry).map_err(|why| invalid(Some(origin.clone()), &why))?;
        logins.insert(origin, login);
    }
    Ok(logins)
}

/// The sign-in `entry` holds.
fn parse(entry: &DeTable<'_>) -> Result<Login, String> {
    let (mut user, mut key, mut file, mut expires) = (None, None, None, 0);
    for (name, value) in entry {
        let name: &str = name.get_ref();
        match (name, value.get_ref()) {
            ("user", DeValue::String(text)) => user = Some(text.to_string()),
            ("key", DeValue::String(text)) => {
                key = Some(
                    text.parse::<KeyLine>()
                        .map_err(|error| format!("key: {error}"))?,
                );
            }
            ("file", DeValue::String(text)) => file = Some(PathBuf::from(text.as_ref())),
            ("expires", DeValue::Integer(integer)) => {
                expires = u64::from_str_radix(integer.as_str(), integer.radix())
                    .map_err(|_| "expires: not a number of seconds".to_owned())?;
            }
            (name, _) => return Err(format!("{name}: unknown, or of the wrong type")),
        }
    }
    Ok(Login {
        user: user.ok_or("user: missing")?,
        key: key.ok_or("key: missing")?,
        file,
        expires,
    })
}

/// Writes `logins` as the file `file`, readable by its owner only, durably.
///
/// # Errors
///
/// `io` if the disk fails: then the file is as it was.
pub async fn write<E: Env>(
    env: &E,
    file: &Path,
    logins: &BTreeMap<String, Login>,
) -> Result<(), Failure> {
    let mut text = String::from(
        "# The sign-ins of `urd login` with an SSH key, by server's origin: who signed in, with\n\
         # which key, and when the token expires, to sign in again by itself.\n",
    );
    for (origin, login) in logins {
        let _ = write!(
            text,
            "\n[{}]\nuser = {}\nkey = {}\n",
            config::toml_string(origin),
            config::toml_string(&login.user),
            config::toml_string(&login.key.to_string())
        );
        if let Some(file) = &login.file {
            let _ = writeln!(
                text,
                "file = {}",
                config::toml_string(&file.to_string_lossy())
            );
        }
        let _ = writeln!(text, "expires = {}", login.expires);
    }
    let (fs, at) = (env.fs().clone(), file.to_path_buf());
    env.blocking(move || crate::tokens::write_private(&fs, &at, text.as_bytes()))
        .await
        .map_err(|error| Failure::io("can't write", Some(file), &error))
}
