//! A commit and a tag as the stream writes them, and the bytes `git fast-import` makes of
//! them: the one place that decides what the stream carries, so that what is written and
//! what is predicted can't disagree.
//!
//! What `git fast-import` (2.56) makes of a `commit`:
//!
//! ```text
//! tree <the tree its file commands make>
//! parent <from>
//! parent <each merge>
//! author <the author's line as given>
//! committer <the committer's line as given>
//! encoding <as given>                          if given
//! gpgsig <the sha1 signature, folded>          if given
//! gpgsig-sha256 <the sha256 signature, folded> if given
//!
//! <the message>
//! ```
//!
//! A person's line is copied after git checks it: a name with no `<` or `>`, a space,
//! `<`, an email with neither, `>`, a space, then the date. With no name, git puts a space
//! before `<`. A signature's lines are joined by `\n ` again, as a header continues. Any
//! other header, and a second signature of a kind, has no command.
//!
//! Of a `tag`: `object`, `type` (that of the object), `tag` (the name of the command),
//! `tagger` if given, an empty line and the message.

use urd_engine::{Annotation, RefName};
use urd_git::commit::Commit;
use urd_git::headed::{Headed, Header};
use urd_git::oid::{Kind, Oid, oid};
use urd_git::stream::{
    Data, DateFormat, HashAlgorithm, Ident, MAX_HELD, Signature, SignatureFormat, Text,
};
use urd_types::cbor::{self, Value};
use urd_types::changeset::{Changeset, Person, Timestamp};

use super::report::{Reason, TagReason};
use crate::config::Config;
use crate::convert::{self, GitCommitError, INNER, RAW, Role, SHA1};

/// What can't be read of a changeset or a tag to write it.
#[derive(Debug)]
pub(crate) enum FormError {
    /// A key of `extra` does not hold what it should, or a commit or a tag kept whole does
    /// not read.
    Damaged(String),
    /// A message or a signature is longer than the stream holds.
    TooLarge,
}

impl From<GitCommitError> for FormError {
    fn from(error: GitCommitError) -> Self {
        Self::Damaged(error.to_string())
    }
}

/// A commit as the stream writes it, but for its tree and its parents.
#[derive(Clone, Debug)]
pub(crate) struct CommitForm {
    /// The author.
    pub(crate) author: Ident,
    /// The committer.
    pub(crate) committer: Ident,
    /// The encoding of the message, if it has one.
    pub(crate) encoding: Option<Text>,
    /// The signatures: one of sha1, then one of sha256, each if there is one.
    pub(crate) signatures: Vec<Signature>,
    /// The message.
    pub(crate) message: Vec<u8>,
    /// What of the commit itself the stream can't carry, the first thing.
    pub(crate) lost: Option<Reason>,
    /// Whether a date needs the date format `raw-permissive`.
    pub(crate) permissive: bool,
}

impl CommitForm {
    /// The form of `changeset`: from the commit it keeps whole, or from its keys and its
    /// fields as [`git_commit`](crate::convert::git_commit) writes it.
    pub(crate) fn of(changeset: &Changeset) -> Result<Self, FormError> {
        if let Some(raw) = convert::raw_bytes(changeset)? {
            return Self::of_raw(changeset, &raw);
        }
        let author = match convert::author_line(changeset) {
            Ok(line) => Some(line),
            Err(GitCommitError::Person(_)) => None,
            Err(error) => return Err(error.into()),
        };
        let (author, author_exact) =
            person(author.as_deref(), &changeset.author, changeset.author_time);
        let has_committer = changeset.committer.is_some()
            || changeset.commit_time.is_some()
            || changeset.extra.contains_key(convert::COMMITTER);
        let (committer, committer_exact) = if has_committer {
            let line = match convert::committer_line(changeset, &[]) {
                Ok(line) => Some(line),
                Err(GitCommitError::Person(_)) => None,
                Err(error) => return Err(error.into()),
            };
            person(
                line.as_deref(),
                changeset.committer.as_ref().unwrap_or(&changeset.author),
                changeset.commit_time.unwrap_or(changeset.author_time),
            )
        } else {
            (author.clone(), author_exact)
        };
        let headers = convert::header_bytes(changeset)?;
        let headed = Headed::parse(&headers)
            .map_err(|error| FormError::Damaged(format!("the headers kept: {error}")))?;
        let carried = Carried::of(headed.headers())?;
        let message = convert::message_bytes(changeset)?;
        if message.len() > MAX_HELD {
            return Err(FormError::TooLarge);
        }
        let lost = if !author_exact {
            Some(Reason::Person(Role::Author))
        } else if !committer_exact {
            Some(Reason::Person(Role::Committer))
        } else {
            carried.lost.map(Reason::Header)
        };
        Ok(Self {
            permissive: is_permissive(&author) || is_permissive(&committer),
            author,
            committer,
            encoding: carried.encoding,
            signatures: carried.signatures,
            message,
            lost,
        })
    }

    /// The form of `changeset`, which keeps its commit whole, `raw`: its first author and
    /// committer, the headers the stream carries, its message.
    fn of_raw(changeset: &Changeset, raw: &[u8]) -> Result<Self, FormError> {
        let commit = Commit::parse(raw)
            .map_err(|error| FormError::Damaged(format!("the commit kept whole: {error}")))?;
        let line = |name: &[u8]| {
            commit
                .headers()
                .iter()
                .find(|header| header.name() == name)
                .map(Header::text)
        };
        let (author, _) = person(line(b"author"), &changeset.author, changeset.author_time);
        let (committer, _) = match line(b"committer") {
            Some(line) => person(
                Some(line),
                changeset.committer.as_ref().unwrap_or(&changeset.author),
                changeset.commit_time.unwrap_or(changeset.author_time),
            ),
            None => (author.clone(), true),
        };
        let rest: Vec<Header<'_>> = commit
            .headers()
            .iter()
            .filter(|header| {
                !matches!(
                    header.name(),
                    b"tree" | b"parent" | b"author" | b"committer"
                )
            })
            .cloned()
            .collect();
        let carried = Carried::of(&rest)?;
        let message = commit.message().unwrap_or_default().to_vec();
        if message.len() > MAX_HELD {
            return Err(FormError::TooLarge);
        }
        Ok(Self {
            permissive: is_permissive(&author) || is_permissive(&committer),
            author,
            committer,
            encoding: carried.encoding,
            signatures: carried.signatures,
            message,
            lost: Some(Reason::Irregular),
        })
    }

    /// The bytes of the commit `git fast-import` makes of this form, of the tree `tree`
    /// and the parents `parents`, in order.
    pub(crate) fn bytes(&self, tree: Oid, parents: &[Oid]) -> Vec<u8> {
        let mut out = Vec::with_capacity(256 + self.message.len());
        out.extend_from_slice(b"tree ");
        out.extend_from_slice(tree.to_string().as_bytes());
        out.push(b'\n');
        for parent in parents {
            out.extend_from_slice(b"parent ");
            out.extend_from_slice(parent.to_string().as_bytes());
            out.push(b'\n');
        }
        out.extend_from_slice(b"author ");
        line_of(&mut out, &self.author);
        out.extend_from_slice(b"\ncommitter ");
        line_of(&mut out, &self.committer);
        out.push(b'\n');
        if let Some(encoding) = &self.encoding {
            out.extend_from_slice(b"encoding ");
            out.extend_from_slice(encoding.as_bytes());
            out.push(b'\n');
        }
        for signature in &self.signatures {
            out.extend_from_slice(match signature.algorithm {
                HashAlgorithm::Sha1 => b"gpgsig ",
                HashAlgorithm::Sha256 => b"gpgsig-sha256 ",
            });
            for &byte in &signature.data.bytes {
                out.push(byte);
                if byte == b'\n' {
                    out.push(b' ');
                }
            }
            out.push(b'\n');
        }
        out.push(b'\n');
        out.extend_from_slice(&self.message);
        out
    }
}

/// The headers after the committer that the stream carries, and the first it does not.
struct Carried {
    encoding: Option<Text>,
    signatures: Vec<Signature>,
    lost: Option<Vec<u8>>,
}

impl Carried {
    /// What the stream carries of `headers`: the first `encoding`, `gpgsig` and
    /// `gpgsig-sha256`, which git writes back in that order. The first header lost is any
    /// other, a second of these, or one of them after one that git writes after it.
    fn of(headers: &[Header<'_>]) -> Result<Self, FormError> {
        let mut carried = Self {
            encoding: None,
            signatures: Vec::new(),
            lost: None,
        };
        let mut sha1: Option<Signature> = None;
        let mut sha256: Option<Signature> = None;
        // The rank of the last header carried: git writes them in the order of their rank.
        let mut rank = 0;
        for header in headers {
            let (taken, at) = match header.name() {
                b"encoding" if carried.encoding.is_none() => {
                    match Text::new(header.value().into_owned()) {
                        Ok(text) => {
                            carried.encoding = Some(text);
                            (true, 1)
                        }
                        Err(_) => (false, 0),
                    }
                }
                b"gpgsig" if sha1.is_none() => {
                    sha1 = Some(signature(header, HashAlgorithm::Sha1)?);
                    (true, 2)
                }
                b"gpgsig-sha256" if sha256.is_none() => {
                    sha256 = Some(signature(header, HashAlgorithm::Sha256)?);
                    (true, 3)
                }
                _ => (false, 0),
            };
            if !taken || at < rank {
                carried.lost.get_or_insert_with(|| header.name().to_vec());
            }
            rank = rank.max(at);
        }
        carried.signatures.extend(sha1);
        carried.signatures.extend(sha256);
        Ok(carried)
    }
}

/// The signature `header` holds, of `algorithm`: its lines joined by `\n`, which git
/// folds again as it writes it.
fn signature(header: &Header<'_>, algorithm: HashAlgorithm) -> Result<Signature, FormError> {
    let bytes = header.value().into_owned();
    if bytes.len() > MAX_HELD {
        return Err(FormError::TooLarge);
    }
    let format = if bytes.starts_with(b"-----BEGIN PGP SIGNATURE-----") {
        SignatureFormat::OpenPgp
    } else if bytes.starts_with(b"-----BEGIN SSH SIGNATURE-----") {
        SignatureFormat::Ssh
    } else if bytes.starts_with(b"-----BEGIN SIGNED MESSAGE-----") {
        SignatureFormat::X509
    } else {
        SignatureFormat::Unknown
    };
    Ok(Signature {
        algorithm,
        format: Some(format),
        data: Data {
            bytes,
            line_feed: true,
        },
    })
}

/// The person of the line `line`, kept as it was if the stream carries it, and whether it
/// does; else made from `person` at `time`, without the bytes no line holds.
fn person(line: Option<&[u8]>, person: &Person, time: Timestamp) -> (Ident, bool) {
    if let Some(ident) = line.and_then(carried_line) {
        return (ident, true);
    }
    (from_fields(person, time), false)
}

/// The line `line` as the stream carries it, unchanged by git: `name <email> date`, the
/// name with no `<` or `>`, the email with no `<`, the date seconds and a zone. `None` for
/// a line git would change or refuse.
pub(crate) fn carried_line(line: &[u8]) -> Option<Ident> {
    let lt = line.iter().position(|&b| b == b'<')?;
    // Git puts a space before `<` when the line has none.
    if lt == 0 || line[lt - 1] != b' ' {
        return None;
    }
    let name = &line[..lt - 1];
    let rest = &line[lt + 1..];
    let gt = rest.iter().position(|&b| b == b'>')?;
    let email = &rest[..gt];
    let date = rest[gt + 1..].strip_prefix(b" ")?;
    Ident::new(Some(name), email, date, DateFormat::Raw)
        .or_else(|_| Ident::new(Some(name), email, date, DateFormat::RawPermissive))
        .ok()
}

/// The line of `person` at `time`, as git would write it, but for the bytes no line holds
/// (`<`, `>`, a line feed, a NUL), which are left out.
pub(crate) fn from_fields(person: &Person, time: Timestamp) -> Ident {
    let clean = |text: &str| -> Vec<u8> {
        text.bytes()
            .filter(|b| !matches!(b, b'<' | b'>' | b'\n' | 0))
            .collect()
    };
    let minutes = i32::from(time.offset_minutes);
    let date = format!(
        "{} {}{:02}{:02}",
        time.millis.div_euclid(1000),
        if minutes < 0 { '-' } else { '+' },
        minutes.abs() / 60,
        minutes.abs() % 60
    );
    let (name, email) = (clean(&person.name), clean(&person.email));
    Ident::new(Some(&name), &email, date.as_bytes(), DateFormat::Raw)
        .or_else(|_| {
            Ident::new(
                Some(&name),
                &email,
                date.as_bytes(),
                DateFormat::RawPermissive,
            )
        })
        .unwrap_or_else(|_| unreachable_ident())
}

/// A name and an email without the bytes no line holds, and a date of seconds and a zone,
/// always make a person: this is never reached.
#[allow(clippy::panic, reason = "the parts of the person are made valid above")]
fn unreachable_ident() -> Ident {
    panic!("a person made of valid parts is refused")
}

/// Whether the date of `ident` needs `raw-permissive`: a zone past 14 hours.
pub(crate) fn is_permissive(ident: &Ident) -> bool {
    DateFormat::Raw.check(ident.date()).is_err()
}

/// Appends the line git writes for `ident`: with no name, a space before `<`.
fn line_of(out: &mut Vec<u8>, ident: &Ident) {
    out.extend_from_slice(ident.name().unwrap_or_default());
    out.extend_from_slice(b" <");
    out.extend_from_slice(ident.email());
    out.extend_from_slice(b"> ");
    out.extend_from_slice(ident.date());
}

/// One tag object as the stream writes it: a `tag` command.
#[derive(Clone, Debug)]
pub(crate) struct TagLayer {
    /// The tagger, if there is one.
    pub(crate) tagger: Option<Ident>,
    /// The message.
    pub(crate) message: Vec<u8>,
    /// What of the tag itself the stream can't carry, the first thing.
    pub(crate) lost: Option<TagReason>,
}

impl TagLayer {
    /// The bytes of the tag `git fast-import` makes of this layer, named `name`, of the
    /// object `object` of kind `kind`.
    pub(crate) fn bytes(&self, name: &RefName, object: Oid, kind: Kind) -> Vec<u8> {
        let mut out = Vec::with_capacity(128 + self.message.len());
        out.extend_from_slice(format!("object {object}\ntype {}\ntag ", kind.name()).as_bytes());
        out.extend_from_slice(name.as_str().as_bytes());
        out.push(b'\n');
        if let Some(tagger) = &self.tagger {
            out.extend_from_slice(b"tagger ");
            line_of(&mut out, tagger);
            out.push(b'\n');
        }
        out.push(b'\n');
        out.extend_from_slice(&self.message);
        out
    }

    /// The id of [`bytes`](Self::bytes).
    pub(crate) fn id(&self, name: &RefName, object: Oid, kind: Kind) -> Result<Oid, FormError> {
        oid(Kind::Tag, &self.bytes(name, object, kind)).map_err(|_| {
            FormError::Damaged("a tag refused by SHA-1's detection of collisions".to_owned())
        })
    }
}

/// The layers of the annotated tag `name` of `annotation`, the innermost first: for a tag
/// of a tag, each tag it names in turn, then itself; and the id it had, if imported.
pub(crate) fn tag_layers(
    name: &RefName,
    annotation: &Annotation,
) -> Result<(Vec<TagLayer>, Option<Oid>), FormError> {
    let bytes = |key: &str| -> Result<Option<Vec<u8>>, FormError> {
        annotation
            .extra
            .get(key)
            .map(|value| match cbor::decode(value) {
                Ok(Value::Bytes(bytes)) => Ok(bytes),
                _ => Err(FormError::Damaged(format!(
                    "the key `{key}` of the tag {name}"
                ))),
            })
            .transpose()
    };
    let Some(raw) = bytes(RAW)? else {
        // Made in Urd.
        let tagger = annotation
            .tagger
            .as_ref()
            .map(|tagger| from_fields(&tagger.person, tagger.time));
        let message = annotation.message.as_bytes().to_vec();
        if message.len() > MAX_HELD {
            return Err(FormError::TooLarge);
        }
        let layer = TagLayer {
            tagger,
            message,
            lost: None,
        };
        return Ok((vec![layer], None));
    };
    let original = match bytes(SHA1)? {
        Some(id) => Some(Oid::from_sha1(<[u8; 20]>::try_from(id).map_err(|_| {
            FormError::Damaged(format!("the key `{SHA1}` of the tag {name}"))
        })?)),
        None => None,
    };
    let mut layers = Vec::new();
    if let Some(value) = annotation.extra.get(INNER) {
        let Ok(Value::Array(items)) = cbor::decode(value) else {
            return Err(FormError::Damaged(format!(
                "the key `{INNER}` of the tag {name}"
            )));
        };
        for item in items.into_iter().rev() {
            let Value::Bytes(inner) = item else {
                return Err(FormError::Damaged(format!(
                    "the key `{INNER}` of the tag {name}"
                )));
            };
            layers.push(layer(name, &inner)?);
        }
    }
    layers.push(layer(name, &raw)?);
    Ok((layers, original))
}

/// The layer of the tag object of `bytes`, written under `name`.
fn layer(name: &RefName, bytes: &[u8]) -> Result<TagLayer, FormError> {
    let tag = urd_git::tag::Tag::parse(bytes)
        .map_err(|error| FormError::Damaged(format!("a tag kept whole: {error}")))?;
    let headers = tag.headers();
    let tagger_line = headers
        .iter()
        .find(|header| header.name() == b"tagger")
        .map(Header::text);
    let tagger = tagger_line.and_then(carried_line);
    let message = tag.message().unwrap_or_default().to_vec();
    if message.len() > MAX_HELD {
        return Err(FormError::TooLarge);
    }
    // What git writes: `object`, `type`, `tag`, then `tagger` if there is one, and a
    // message after an empty line. A regular tag has them in that order, and no other of
    // them after: anything after them is a header the stream has no command for.
    let lost = if !tag.is_regular() || tag.message().is_none() {
        Some(TagReason::Irregular)
    } else if tagger_line.is_some() && tagger.is_none() {
        Some(TagReason::Tagger)
    } else if let Some(header) = tag.rest().first() {
        Some(TagReason::Header(header.name().to_vec()))
    } else if tag.name().as_deref() != Some(name.as_str().as_bytes()) {
        Some(TagReason::Name)
    } else {
        None
    };
    let tagger = match (tagger, tagger_line) {
        (Some(tagger), _) => Some(tagger),
        // A line the stream can't carry: the closest one it can.
        (None, Some(line)) => Some(closest(line)),
        (None, None) => None,
    };
    Ok(TagLayer {
        tagger,
        message,
        lost,
    })
}

/// The closest person the stream carries to a line it does not carry as it is: the line
/// read as the import reads a person, as git does (the name before the first `<`, the email
/// up to the `>` after it, then the time and the zone where they can be read), a time that
/// does not fit taking the nearest value.
fn closest(line: &[u8]) -> Ident {
    let (person, time) =
        convert::person(line, Role::Tagger, Config::keep_going()).unwrap_or_else(|_| {
            // Keeping going, the reading does not fail; were it to, nothing of the line.
            let nobody = Person {
                name: String::new(),
                email: String::new(),
            };
            let epoch = Timestamp {
                millis: 0,
                offset_minutes: 0,
            };
            (nobody, epoch)
        });
    from_fields(&person, time)
}
