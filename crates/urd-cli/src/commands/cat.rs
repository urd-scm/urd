//! `urd cat REVISION:PATH`: the bytes of a file of a changeset.
//!
//! For a person, the bytes of the file and nothing else; a link gives its target, as
//! stored. For a program, the document `urd.cat.v1`: the changeset, the path, the kind,
//! the content's id and size, and the bytes under exactly one of two keys: `text` when
//! they are valid UTF-8, `base64` otherwise (the standard alphabet of RFC 4648, padded).
//!
//! A file in a region the user doesn't read is restricted: for a person, a line that says
//! so, with its path, its size and its content's id; for a program, `restricted` is true,
//! and the document holds neither `text` nor `base64`. The contents of a file in a region
//! are read in the region.
//!
//! A path that the tree lacks is `no-such-path`; a directory, the top included, is
//! `not-a-file`. A revision without `:PATH` is a usage failure. The file is read whole:
//! it is at most the largest object a store holds.

use std::io;

use serde::Serialize;
use urd_engine::RepoApi;
use urd_env::Env;
use urd_types::id::ChangesetId;
use urd_types::path::RepoPath;
use urd_types::tree::Entry;

use crate::cli::CatArgs;
use crate::commands::commit::short;
use crate::commands::diff::{content_at, regions};
use crate::commands::status::kind_word;
use crate::context::Context;
use crate::failure::{Details, Failure};
use crate::output::{Answer, Document};
use crate::repo::{self, engine_failure};
use crate::repository::Location;
use crate::resolve::Resolver;
use crate::revision::{self, AtPath};

/// The answer of `urd cat`: a file, and its bytes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Cat {
    /// The changeset whose tree holds the file.
    pub changeset: String,
    /// The path of the file, from the top.
    pub path: String,
    /// `regular`, `executable` or `symlink`.
    pub kind: &'static str,
    /// The id of its content.
    pub content: String,
    /// The size of its content, in bytes.
    pub size: u64,
    /// The bytes, when they are valid UTF-8.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// The bytes in base64, when they are not valid UTF-8.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base64: Option<String>,
    /// Whether the file is in a region the user doesn't read: then neither `text` nor
    /// `base64` is written. Written only when it is.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub restricted: bool,
    /// The bytes, for a person.
    #[serde(skip)]
    pub bytes: Vec<u8>,
}

impl Document for Cat {
    const SCHEMA: &'static str = "urd.cat.v1";
}

impl Answer for Cat {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        if self.restricted {
            return writeln!(
                out,
                "{}: restricted, in a region you don't read ({} bytes, {})",
                self.path, self.size, self.content
            );
        }
        out.write_all(&self.bytes)
    }
}

/// Runs `urd cat`.
///
/// # Errors
///
/// `usage` without `:PATH`; the failures of the revision; `no-such-path`, `not-a-file`;
/// the failures of finding and opening the repository, and of the engine.
pub async fn run<E: Env>(args: &CatArgs, context: &mut Context<E>) -> Result<Cat, Failure> {
    let at_path = at_path(&args.file)?;
    let location = context.repository().await?;
    let repo = repo::open_api(context, &location, repo::Access::Reading).await?;
    let cat = cat(&repo.engine, &location, &args.file, &at_path).await;
    repo.close(context).await;
    cat
}

/// Parses the argument of `urd cat`, which must name a path.
fn at_path(text: &str) -> Result<AtPath, Failure> {
    if !text.contains(':') {
        // A revision alone, or not even one: say what it is first.
        revision::revision(text)?;
        return Err(Failure::new(
            format!("`{text}` names a changeset, not a file in it"),
            Some("name the file as REVISION:PATH, its path from the top".to_owned()),
            Details::Usage {
                problem: "invalid-value",
                argument: Some("REVISION:PATH".to_owned()),
                value: Some(text.to_owned()),
                suggestions: Vec::new(),
            },
        ));
    }
    revision::at_path(text)
}

/// The file that `at_path`, written `text`, names, read through `api`.
///
/// # Errors
///
/// As [`run`].
pub async fn cat<A: RepoApi>(
    api: &A,
    location: &Location,
    text: &str,
    at_path: &AtPath,
) -> Result<Cat, Failure> {
    // A revision holds no `:`: the first one ends it.
    let revision_text = text.split_once(':').map_or(text, |(revision, _)| revision);
    let id = Resolver::new(api, location)
        .resolve(revision_text, &at_path.revision)
        .await?;
    let Some(path) = &at_path.path else {
        return Err(not_a_file(id, None));
    };
    let entry = api
        .entry(id, path)
        .await
        .map_err(|error| engine_failure(&error, location))?;
    let (content_id, size, kind) = match entry {
        None => return Err(no_such_path(id, path)),
        Some(Entry::Dir { .. }) => return Err(not_a_file(id, Some(path))),
        Some(Entry::Conflict { .. }) => return Err(conflicted(id, path)),
        Some(Entry::File {
            content,
            size,
            kind,
        }) => (content, size, kind),
    };
    let access = regions(api, location).await?;
    let read = content_at(api, location, &access, path, content_id).await?;
    let restricted = read.is_none();
    let bytes = read.unwrap_or_default();
    let (text, base64) = match std::str::from_utf8(&bytes) {
        _ if restricted => (None, None),
        Ok(text) => (Some(text.to_owned()), None),
        Err(_) => (None, Some(base64(&bytes))),
    };
    Ok(Cat {
        changeset: id.to_string(),
        path: path.as_str().to_owned(),
        kind: kind_word(kind),
        content: content_id.to_string(),
        size,
        text,
        base64,
        restricted,
        bytes,
    })
}

/// The failure of a path that the tree of `id` lacks.
pub(crate) fn no_such_path(id: ChangesetId, path: &RepoPath) -> Failure {
    Failure::new(
        format!("no `{path}` in {}", short(&id)),
        Some(format!("`urd ls {}` lists what it holds", short(&id))),
        Details::NoSuchPath {
            changeset: id.to_string(),
            path: path.as_str().to_owned(),
        },
    )
}

/// The failure of a path of the tree of `id` that is a directory, where a file is needed:
/// `None` for the top.
/// The failure of `urd cat` of a path that holds a conflict.
fn conflicted(id: ChangesetId, path: &RepoPath) -> Failure {
    Failure::new(
        format!(
            "`{path}` holds a conflict in {}, not a file: the sides of a merge disagree there",
            short(&id)
        ),
        None,
        Details::NotAFile {
            changeset: id.to_string(),
            path: Some(path.as_str().to_owned()),
        },
    )
}

fn not_a_file(id: ChangesetId, path: Option<&RepoPath>) -> Failure {
    let (what, listed) = match path {
        Some(path) => (format!("`{path}`"), format!("{}:{path}", short(&id))),
        None => ("the top".to_owned(), short(&id)),
    };
    Failure::new(
        format!("{what} is a directory in {}, not a file", short(&id)),
        Some(format!("`urd ls {listed}` lists it")),
        Details::NotAFile {
            changeset: id.to_string(),
            path: path.map(|path| path.as_str().to_owned()),
        },
    )
}

/// The standard alphabet of base64 (RFC 4648, section 4).
const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// `bytes` in base64, with the standard alphabet and `=` padding (RFC 4648, section 4).
pub fn base64(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk.first().copied().unwrap_or(0),
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = u32::from(b[0]) << 16 | u32::from(b[1]) << 8 | u32::from(b[2]);
        let digit = |shift: u32| char::from(ALPHABET[(n >> shift & 0x3f) as usize]);
        text.push(digit(18));
        text.push(digit(12));
        text.push(if chunk.len() > 1 { digit(6) } else { '=' });
        text.push(if chunk.len() > 2 { digit(0) } else { '=' });
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The test vectors of RFC 4648, section 10.
    #[test]
    fn base64_gives_the_vectors_of_the_rfc() {
        for (bytes, text) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(bytes.as_bytes()), text, "{bytes:?}");
        }
    }

    #[test]
    fn base64_uses_the_whole_alphabet() {
        let bytes: Vec<u8> = (0..=255).collect();
        let text = base64(&bytes);
        assert_eq!(text.len(), 344);
        assert!(
            text.starts_with("AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8gISIjJCUmJygpKissLS4v")
        );
        assert!(text.ends_with("+/w=="));
        assert_eq!(base64(&[0xfb, 0xff]), "+/8=");
    }
}
