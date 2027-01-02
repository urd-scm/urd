//! The registry as the directory holds it: its keys, under the prefix the directory keeps
//! for the servers ([`urd_raft::directory::REGISTRY`]), and their values.
//!
//! ```text
//! a/imported       the import of the files of a server alone, done (u64 BE: when, in
//!                  seconds since 1970)
//! a/n/<name>       a repository's name, or one of its old names: its id (16 bytes) ‖ 0
//!                  for its name, 1 for an old name
//! a/r/<id>         a repository's record (its id in hexadecimal): the TOML of its
//!                  `repo.toml`, with the node that holds its data
//! a/t/<token id>   a revoked token (its id's bytes): when it expires (u64 BE, in seconds
//!                  since 1970), 0 if unknown
//! a/u/<name>       a user: the TOML of its file, its repositories by id
//! ```
//!
//! The names are the records' own: each record's name and old names have their key, and
//! no other key is there. They are what makes a name taken once: a change that takes a
//! name is conditional on its key, absent or as it read it, so that of two changes that
//! take one name at once, one fails, and is read and made again, or refused.

use std::io;

use urd_meta::Key;
use urd_raft::directory::REGISTRY;

use crate::registry::{Record, Registry, RepoId};
use crate::users::{Ids, User, UserName, UsersError};

/// The key of the import's mark.
pub(crate) const IMPORTED: &[u8] = b"a/imported";

/// The prefix of the names.
pub(crate) const NAMES: &[u8] = b"a/n/";

/// The prefix of the records.
pub(crate) const RECORDS: &[u8] = b"a/r/";

/// The prefix of the revoked tokens.
pub(crate) const REVOKED: &[u8] = b"a/t/";

/// The prefix of the users.
pub(crate) const USERS: &[u8] = b"a/u/";

const _: () = assert!(REGISTRY.len() == 2 && REGISTRY[0] == b'a' && REGISTRY[1] == b'/');

/// `prefix` followed by `rest`.
fn key(prefix: &[u8], rest: &[u8]) -> Key {
    let mut key = Vec::with_capacity(prefix.len() + rest.len());
    key.extend_from_slice(prefix);
    key.extend_from_slice(rest);
    key
}

/// The key of the record of the repository `id`.
pub(crate) fn record_key(id: RepoId) -> Key {
    key(RECORDS, id.to_string().as_bytes())
}

/// The key of the name `name`.
pub(crate) fn name_key(name: &str) -> Key {
    key(NAMES, name.as_bytes())
}

/// The key of the user `name`.
pub(crate) fn user_key(name: &str) -> Key {
    key(USERS, name.as_bytes())
}

/// The key of the revoked token whose id is `id`.
pub(crate) fn revoked_key(id: &[u8]) -> Key {
    key(REVOKED, id)
}

/// What holds a name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Named {
    /// The repository of that name.
    Name(RepoId),
    /// The repository that had it.
    Old(RepoId),
}

impl Named {
    /// The repository that holds it.
    pub(crate) fn id(self) -> RepoId {
        match self {
            Self::Name(id) | Self::Old(id) => id,
        }
    }

    /// Its value.
    pub(crate) fn encode(self) -> Vec<u8> {
        let (id, old) = match self {
            Self::Name(id) => (id, 0),
            Self::Old(id) => (id, 1),
        };
        let mut value = id.bytes().to_vec();
        value.push(old);
        value
    }

    /// The name that `value` says.
    ///
    /// # Errors
    ///
    /// If it is not as [`Named::encode`] writes it.
    pub(crate) fn decode(value: &[u8]) -> io::Result<Self> {
        let invalid = || io::Error::new(io::ErrorKind::InvalidData, "not a name of the registry");
        let (id, kind) = value.split_first_chunk::<16>().ok_or_else(invalid)?;
        let id = RepoId::from_bytes(*id);
        match kind {
            [0] => Ok(Self::Name(id)),
            [1] => Ok(Self::Old(id)),
            _ => Err(invalid()),
        }
    }
}

/// The keys of the names `record` holds, with what each says: its name, then its old names.
pub(crate) fn names_of(record: &Record) -> Vec<(Key, Named)> {
    let mut names = vec![(name_key(record.name.as_str()), Named::Name(record.id))];
    for old in &record.old_names {
        names.push((name_key(old.as_str()), Named::Old(record.id)));
    }
    names
}

/// The value of `record`.
pub(crate) fn encode_record(record: &Record) -> Vec<u8> {
    record.to_toml().into_bytes()
}

/// The record of the key `key`, whose value is `value`.
///
/// # Errors
///
/// What is wrong with it.
pub(crate) fn decode_record(key: &[u8], value: &[u8]) -> Result<Record, String> {
    let text = std::str::from_utf8(value).map_err(|_| "not UTF-8 text".to_owned())?;
    let record = Record::parse(text)?;
    if record_key(record.id) != key {
        return Err(format!("the record of {} under another key", record.id));
    }
    Ok(record)
}

/// The value of `user`, its repositories by the ids `names` gives them.
///
/// # Errors
///
/// [`UsersError::Invalid`] for a repository `names` does not hold.
pub(crate) fn encode_user(user: &User, names: &dyn Ids) -> Result<Vec<u8>, UsersError> {
    user.to_stored(names).map(String::into_bytes)
}

/// The name of the user of the key `key`.
///
/// # Errors
///
/// If the key is not a user's, or the name breaks the rule.
pub(crate) fn user_of_key(key: &[u8]) -> Result<UserName, String> {
    let name = key
        .strip_prefix(USERS)
        .and_then(|name| std::str::from_utf8(name).ok())
        .ok_or_else(|| "not the key of a user".to_owned())?;
    UserName::new(name).map_err(|error| error.to_string())
}

/// The user `name` of the value `value`, its repositories named by `names`, and the
/// repositories it names that `names` does not hold.
///
/// # Errors
///
/// What is wrong with it.
pub(crate) fn decode_user(
    name: &UserName,
    value: &[u8],
    names: &Registry,
) -> Result<(User, Vec<String>), String> {
    let text = std::str::from_utf8(value).map_err(|_| "not UTF-8 text".to_owned())?;
    User::parse_all(name, text, names)
}

/// The value of a revoked token that expires at `expires`, in seconds since 1970; 0 if
/// unknown.
pub(crate) fn encode_revoked(expires: u64) -> Vec<u8> {
    expires.to_be_bytes().to_vec()
}

/// When the revoked token of the value `value` expires; 0 if unknown.
///
/// # Errors
///
/// If it is not as [`encode_revoked`] writes it.
pub(crate) fn decode_revoked(value: &[u8]) -> io::Result<u64> {
    let bytes: [u8; 8] = value
        .try_into()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "not a revoked token"))?;
    Ok(u64::from_be_bytes(bytes))
}

/// The value of the import's mark, made at `when`, in seconds since 1970.
pub(crate) fn encode_imported(when: u64) -> Vec<u8> {
    when.to_be_bytes().to_vec()
}

#[cfg(test)]
mod tests {
    use urd_auth::Op;

    use super::*;
    use crate::names::RepoName;
    use crate::users::Access;

    fn record(id: u8, name: &str, old: &[&str]) -> Record {
        let mut record = Record::first(
            RepoId::from_bytes([id; 16]),
            RepoName::new(name).unwrap(),
            true,
            "ada",
            1_798_650_000,
        );
        record.old_names = old.iter().map(|old| RepoName::new(*old).unwrap()).collect();
        record.holder = 0x5eed;
        record
    }

    #[test]
    fn a_record_reads_back_with_its_holder_under_its_own_key_alone() {
        let record = record(7, "ada/web", &["web"]);
        let key = record_key(record.id);
        assert_eq!(key, b"a/r/07070707070707070707070707070707".to_vec());
        let value = encode_record(&record);
        assert_eq!(decode_record(&key, &value), Ok(record.clone()));
        let other = record_key(RepoId::from_bytes([8; 16]));
        assert!(decode_record(&other, &value).is_err());
        assert!(decode_record(&key, b"\xff").is_err());
    }

    #[test]
    fn a_record_holds_the_keys_of_its_name_and_of_its_old_names() {
        let record = record(1, "web", &["site", "old"]);
        let id = record.id;
        assert_eq!(
            names_of(&record),
            vec![
                (b"a/n/web".to_vec(), Named::Name(id)),
                (b"a/n/site".to_vec(), Named::Old(id)),
                (b"a/n/old".to_vec(), Named::Old(id)),
            ]
        );
        for named in [Named::Name(id), Named::Old(id)] {
            assert_eq!(Named::decode(&named.encode()).unwrap(), named);
        }
        let mut bad = Named::Name(id).encode();
        bad[16] = 2;
        assert!(Named::decode(&bad).is_err());
        assert!(Named::decode(&bad[..16]).is_err());
    }

    #[test]
    fn a_user_reads_back_by_the_ids_of_its_repositories() {
        let names = Registry::of([record(1, "web", &[]), record(2, "docs", &[])]);
        let name = UserName::new("ada").unwrap();
        let mut user = User::new(name.clone());
        user.set("web", Access::Op(Op::Write)).unwrap();
        user.set("*", Access::Op(Op::Read)).unwrap();
        user.set("docs", Access::Users).unwrap();
        let value = encode_user(&user, &names).unwrap();
        let text = String::from_utf8(value.clone()).unwrap();
        assert!(!text.contains("web") && !text.contains('#'), "{text}");
        assert_eq!(user_of_key(&user_key("ada")).unwrap(), name);
        assert!(user_of_key(b"a/u/Ada").is_err());
        let (read, left_out) = decode_user(&name, &value, &names).unwrap();
        assert_eq!((read, left_out), (user, Vec::new()));
        // Renamed, the same entry names it by its new name.
        let renamed = Registry::of([record(1, "site", &["web"]), record(2, "docs", &[])]);
        let (read, _) = decode_user(&name, &value, &renamed).unwrap();
        assert_eq!(read.grants.get("site"), Some(&Op::Write));
    }

    #[test]
    fn a_revoked_token_reads_back_with_its_expiry() {
        assert_eq!(revoked_key(&[1, 2]), b"a/t/\x01\x02".to_vec());
        for expires in [0, 1, u64::MAX] {
            assert_eq!(decode_revoked(&encode_revoked(expires)).unwrap(), expires);
        }
        assert!(decode_revoked(b"short").is_err());
    }
}
