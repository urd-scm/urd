//! The tokens a user keeps for servers: `tokens.toml`, beside the user's file of
//! configuration (see [`config::user_file`]), one token per server's origin:
//!
//! ```toml
//! [tokens]
//! "https://forge.example" = "…"
//! ```
//!
//! `urd login` writes it, `urd logout` takes a token out of it. Only its owner can read it:
//! it is made so on systems that have owners of files, and written whole, as a new file
//! renamed over the old one. The variable [`TOKEN_VAR`] wins over it, for every server. A
//! token is never on the command line, and no message shows one.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use urd_auth::Token;
use urd_auth::kept::{self, KeptError};
use urd_env::{Env, File as _, Fs, OpenOptions};

use crate::config;
use crate::context::Vars;
use crate::failure::{Details, Failure};
use crate::url::RepoUrl;

pub use urd_auth::kept::TOKENS_FILE;

/// The variable whose value is the token to send to any server, over the file.
pub const TOKEN_VAR: &str = "URD_TOKEN";

/// The file of tokens for the variables `vars` in `cwd`; `None` if they name no user's
/// directory.
pub fn file(vars: &Vars, cwd: &Path) -> Option<PathBuf> {
    let user = config::user_file(vars.system(), vars, cwd)?;
    Some(user.parent()?.join(TOKENS_FILE))
}

/// The token [`TOKEN_VAR`] holds, if it is set and not empty.
///
/// # Errors
///
/// `invalid-token` if it does not hold a token.
pub fn from_var(vars: &Vars) -> Result<Option<Token>, Failure> {
    let Some(value) = vars.get(TOKEN_VAR).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let text = value.to_str().unwrap_or_default();
    text.parse::<Token>().map(Some).map_err(|_| {
        Failure::new(
            format!("the variable {TOKEN_VAR} does not hold a token"),
            Some("a token is text of URL-safe base64, as the server's admin minted it".to_owned()),
            Details::InvalidToken {
                problem: "not-a-token",
            },
        )
    })
}

/// The token to send to the server of `url`: [`TOKEN_VAR`] if set, else the one kept for
/// its origin in `file`, else none.
///
/// # Errors
///
/// `invalid-config` if the file is not valid, or if the token found does not read as one;
/// `io` if it can't be read; the errors of [`from_var`].
pub async fn token<E: Env>(
    env: &E,
    vars: &Vars,
    file: Option<&Path>,
    url: &RepoUrl,
) -> Result<Option<Token>, Failure> {
    if let Some(token) = from_var(vars)? {
        return Ok(Some(token));
    }
    let Some(file) = file else {
        return Ok(None);
    };
    let tokens = read(env, file).await?;
    kept::token(&tokens, &url.origin()).map_err(|error| failure(file, error))
}

/// The tokens `file` keeps, by origin; none if it is missing.
///
/// # Errors
///
/// `invalid-config` if it is not valid; `io` if it can't be read.
pub async fn read<E: Env>(env: &E, file: &Path) -> Result<BTreeMap<String, String>, Failure> {
    let (fs, at) = (env.fs().clone(), file.to_path_buf());
    env.blocking(move || kept::read(&fs, &at))
        .await
        .map_err(|error| failure(file, error))
}

/// The failure of the file of tokens `file`, for `error`.
fn failure(file: &Path, error: KeptError) -> Failure {
    match error {
        KeptError::Invalid { key, why } => config::invalid_config(file, None, key, &why),
        KeptError::Io(error) => Failure::io("can't read", Some(file), &error),
    }
}

/// Writes `tokens` as the file `file`, readable by its owner only, durably; the directory
/// made if missing.
///
/// # Errors
///
/// `io` if the disk fails: then the file is as it was.
pub async fn write<E: Env>(
    env: &E,
    file: &Path,
    tokens: &BTreeMap<String, String>,
) -> Result<(), Failure> {
    let mut text = String::from(
        "# The tokens of urd's servers, by origin, which `urd login` keeps: for its owner's \
         eyes only.\n[tokens]\n",
    );
    for (origin, token) in tokens {
        let _ = writeln!(
            text,
            "{} = {}",
            config::toml_string(origin),
            config::toml_string(token)
        );
    }
    let (fs, at) = (env.fs().clone(), file.to_path_buf());
    env.blocking(move || write_private(&fs, &at, text.as_bytes()))
        .await
        .map_err(|error| Failure::io("can't write", Some(file), &error))
}

/// Writes `bytes` as the file `path`, readable by its owner only: a new file beside it,
/// made so, synced, renamed over it, and the directory synced.
pub(crate) fn write_private<F: Fs>(fs: &F, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    fs.create_dir_all(dir)?;
    let mut name = path
        .file_name()
        .map_or_else(|| TOKENS_FILE.into(), ToOwned::to_owned);
    name.push(".new");
    let new = dir.join(name);
    // A file left by a crash may have been made by another hand: it is made anew.
    match fs.remove_file(&new) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let options = OpenOptions {
        create_new: true,
        private: true,
        ..OpenOptions::create()
    };
    let file = fs.open(&new, &options)?;
    file.write_all_at(bytes, 0)?;
    file.sync_data()?;
    drop(file);
    fs.rename(&new, path)?;
    fs.sync_dir(dir)
}

/// The bytes of the file `path`, if it is there and holds at most `max` bytes; `None` if
/// it is missing.
///
/// # Errors
///
/// [`std::io::ErrorKind::InvalidData`] if it is larger; the errors of reading it.
pub(crate) fn read_bounded<F: Fs>(
    fs: &F,
    path: &Path,
    max: u64,
) -> std::io::Result<Option<Vec<u8>>> {
    let opened = match fs.open(path, &OpenOptions::read_only()) {
        Ok(opened) => opened,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let too_large = || std::io::Error::new(std::io::ErrorKind::InvalidData, "it is too large");
    if opened.len()? > max {
        return Err(too_large());
    }
    // Up to a byte past the bound, so that a file that grows while it is read is caught.
    let mut bytes = Vec::new();
    let mut chunk = [0; 8192];
    loop {
        match opened.read_at(&mut chunk, bytes.len() as u64) {
            Ok(0) => break,
            Ok(n) => bytes.extend_from_slice(&chunk[..n]),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
        if bytes.len() as u64 > max {
            return Err(too_large());
        }
    }
    Ok(Some(bytes))
}
