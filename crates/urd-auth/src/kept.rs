//! The tokens a user keeps for servers: the file `tokens.toml` ([`TOKENS_FILE`]), one token
//! per server's origin, which the command line writes (`urd login`) and reads, and the
//! daemon of the machine reads too:
//!
//! ```toml
//! [tokens]
//! "https://forge.example" = "…"
//! ```
//!
//! An origin is a scheme, a host and a port, the port left out when it is the scheme's own:
//! `https://forge.example`, `http://127.0.0.1:7700`. No error says what a token is, nor what
//! is wrong with one.

use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::path::Path;

use toml::de::DeValue;
use urd_env::{File as _, Fs, OpenOptions};

use crate::Token;

/// The name of the file of tokens, in the directory of the user's file of configuration.
pub const TOKENS_FILE: &str = "tokens.toml";

/// The most bytes a file of tokens holds: one larger is not read.
pub const MAX_TOKENS_LEN: u64 = 1 << 20;

/// Why a file of tokens can't be read.
#[derive(Debug)]
pub enum KeptError {
    /// It is not a file of tokens.
    Invalid {
        /// The key at fault, if one is.
        key: Option<String>,
        /// What is wrong, which shows no token.
        why: String,
    },
    /// The disk failed.
    Io(io::Error),
}

impl fmt::Display for KeptError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid { why, .. } => f.write_str(why),
            Self::Io(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for KeptError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Invalid { .. } => None,
            Self::Io(error) => Some(error),
        }
    }
}

/// The error of a file that is not one of tokens, for `why`.
fn invalid(key: Option<&str>, why: impl Into<String>) -> KeptError {
    KeptError::Invalid {
        key: key.map(ToOwned::to_owned),
        why: why.into(),
    }
}

/// The tokens the file `file` keeps, by origin; none if it is missing. Read on the
/// calling thread.
///
/// # Errors
///
/// [`KeptError::Invalid`] if it is larger than [`MAX_TOKENS_LEN`], or not a file of tokens
/// ([`parse`]); [`KeptError::Io`] if it can't be read.
pub fn read<F: Fs>(fs: &F, file: &Path) -> Result<BTreeMap<String, String>, KeptError> {
    let opened = match fs.open(file, &OpenOptions::read_only()) {
        Ok(opened) => opened,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(KeptError::Io(error)),
    };
    let too_large = || invalid(None, "it is too large");
    if opened.len().map_err(KeptError::Io)? > MAX_TOKENS_LEN {
        return Err(too_large());
    }
    // Read up to a byte past the bound, so that a file that grows while it is read is
    // caught.
    let mut bytes = Vec::new();
    let mut chunk = [0; 8192];
    loop {
        match opened.read_at(&mut chunk, bytes.len() as u64) {
            Ok(0) => break,
            Ok(n) => bytes.extend_from_slice(&chunk[..n]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(KeptError::Io(error)),
        }
        if bytes.len() as u64 > MAX_TOKENS_LEN {
            return Err(too_large());
        }
    }
    parse(&bytes)
}

/// The tokens that `bytes`, the content of a file of tokens, keep, by origin.
///
/// # Errors
///
/// [`KeptError::Invalid`] if they are not UTF-8, not TOML, or keep something else than a
/// string in the table `tokens`.
pub fn parse(bytes: &[u8]) -> Result<BTreeMap<String, String>, KeptError> {
    let text = std::str::from_utf8(bytes).map_err(|_| invalid(None, "it is not UTF-8"))?;
    let table =
        toml::de::DeTable::parse(text).map_err(|_| invalid(None, "it is not valid TOML"))?;
    let mut tokens = BTreeMap::new();
    let Some(section) = table.get_ref().get("tokens") else {
        return Ok(tokens);
    };
    let DeValue::Table(section) = section.get_ref() else {
        return Err(invalid(Some("tokens"), "`tokens` is not a table"));
    };
    for (origin, value) in section {
        // The value itself is never shown.
        let DeValue::String(token) = value.get_ref() else {
            return Err(invalid(
                None,
                format!("the token of {} is not a string", origin.get_ref()),
            ));
        };
        tokens.insert(origin.get_ref().to_string(), token.to_string());
    }
    Ok(tokens)
}

/// The token `tokens` keep for the server of `origin`, if they keep one.
///
/// # Errors
///
/// [`KeptError::Invalid`] if the one kept does not read as a token.
pub fn token(tokens: &BTreeMap<String, String>, origin: &str) -> Result<Option<Token>, KeptError> {
    let Some(text) = tokens.get(origin) else {
        return Ok(None);
    };
    text.parse::<Token>()
        .map(Some)
        .map_err(|_| invalid(None, format!("the token of {origin} does not read as one")))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What is wrong with the file `text`, if it is not one of tokens.
    fn wrong(text: &[u8]) -> String {
        match parse(text) {
            Err(KeptError::Invalid { why, .. }) => why,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_file_of_tokens_keeps_one_token_per_origin_and_shows_none_in_its_errors() {
        let text = b"[tokens]\n\"https://forge.example\" = \"abc-_=\"\n\"http://127.0.0.1:7700\" = \"!\"\n";
        let tokens = parse(text).unwrap();
        assert_eq!(tokens.len(), 2);
        let token = token(&tokens, "https://forge.example").unwrap().unwrap();
        assert_eq!(token.as_str(), "abc-_=");
        assert!(
            super::token(&tokens, "https://other.example")
                .unwrap()
                .is_none()
        );
        let error = super::token(&tokens, "http://127.0.0.1:7700").unwrap_err();
        assert_eq!(
            error.to_string(),
            "the token of http://127.0.0.1:7700 does not read as one"
        );
        assert!(parse(b"").unwrap().is_empty());
        assert!(parse(b"[other]\nkey = 1\n").unwrap().is_empty());
    }

    #[test]
    fn a_file_that_is_not_one_of_tokens_says_why() {
        assert_eq!(wrong(b"\xff"), "it is not UTF-8");
        assert_eq!(wrong(b"[tokens"), "it is not valid TOML");
        assert_eq!(wrong(b"tokens = 1\n"), "`tokens` is not a table");
        match parse(b"tokens = 1\n") {
            Err(KeptError::Invalid { key, .. }) => assert_eq!(key.as_deref(), Some("tokens")),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            wrong(b"[tokens]\n\"https://forge.example\" = 7\n"),
            "the token of https://forge.example is not a string"
        );
    }
}
