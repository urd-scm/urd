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

use toml::de::DeValue;
use urd_auth::Token;
use urd_env::{Env, File as _, Fs, OpenOptions};

use crate::config::{self, Read};
use crate::context::Vars;
use crate::failure::{Details, Failure};
use crate::url::RepoUrl;

/// The variable whose value is the token to send to any server, over the file.
pub const TOKEN_VAR: &str = "URD_TOKEN";

/// The name of the file of tokens, in the directory of the user's file of configuration.
pub const TOKENS_FILE: &str = "tokens.toml";

/// The file of tokens for the variables `vars` in `cwd`; `None` if they name no user's
/// directory.
pub fn file(vars: &Vars, cwd: &Path) -> Option<PathBuf> {
    let user = config::user_file(vars.system(), vars, cwd)?;
    Some(user.parent()?.join(TOKENS_FILE))
}

/// The token to send to the server of `url`: [`TOKEN_VAR`] if set, else the one kept for
/// its origin in `file`, else none.
///
/// # Errors
///
/// `invalid-config` if the file is not valid, or if the token found does not read as one;
/// `io` if it can't be read.
pub async fn token<E: Env>(
    env: &E,
    vars: &Vars,
    file: Option<&Path>,
    url: &RepoUrl,
) -> Result<Option<Token>, Failure> {
    if let Some(value) = vars.get(TOKEN_VAR).filter(|value| !value.is_empty()) {
        let text = value.to_str().unwrap_or_default();
        return text.parse::<Token>().map(Some).map_err(|_| {
            Failure::new(
                format!("the variable {TOKEN_VAR} does not hold a token"),
                Some(
                    "a token is text of URL-safe base64, as the server's admin minted it"
                        .to_owned(),
                ),
                Details::InvalidToken {
                    problem: "not-a-token",
                },
            )
        });
    }
    let Some(file) = file else {
        return Ok(None);
    };
    let tokens = read(env, file).await?;
    let Some(text) = tokens.get(&url.origin()) else {
        return Ok(None);
    };
    text.parse::<Token>().map(Some).map_err(|_| {
        config::invalid_config(
            file,
            None,
            None,
            &format!("the token of {} does not read as one", url.origin()),
        )
    })
}

/// The tokens `file` keeps, by origin; none if it is missing.
///
/// # Errors
///
/// `invalid-config` if it is not valid; `io` if it can't be read.
pub async fn read<E: Env>(env: &E, file: &Path) -> Result<BTreeMap<String, String>, Failure> {
    let (fs, at) = (env.fs().clone(), file.to_path_buf());
    let read = env
        .blocking(move || config::read_capped(&fs, &at))
        .await
        .map_err(|error| Failure::io("can't read", Some(file), &error))?;
    let bytes = match read {
        Read::Missing => return Ok(BTreeMap::new()),
        Read::TooLarge => {
            return Err(config::invalid_config(file, None, None, "it is too large"));
        }
        Read::Bytes(bytes) => bytes,
    };
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| config::invalid_config(file, None, None, "it is not UTF-8"))?;
    let table = toml::de::DeTable::parse(text)
        .map_err(|_| config::invalid_config(file, None, None, "it is not valid TOML"))?;
    let mut tokens = BTreeMap::new();
    let Some(section) = table.get_ref().get("tokens") else {
        return Ok(tokens);
    };
    let DeValue::Table(section) = section.get_ref() else {
        return Err(config::invalid_config(
            file,
            None,
            Some("tokens".to_owned()),
            "`tokens` is not a table",
        ));
    };
    for (origin, value) in section {
        // The value itself is never shown.
        let DeValue::String(token) = value.get_ref() else {
            return Err(config::invalid_config(
                file,
                None,
                None,
                &format!("the token of {} is not a string", origin.get_ref()),
            ));
        };
        tokens.insert(origin.get_ref().to_string(), token.to_string());
    }
    Ok(tokens)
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
fn write_private<F: Fs>(fs: &F, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    fs.create_dir_all(dir)?;
    let new = dir.join(format!("{TOKENS_FILE}.new"));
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
