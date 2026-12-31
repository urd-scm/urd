//! The state of a repository in the metadata store: its keys, and the bytes of its values.
//!
//! The engine owns these prefixes of the keys of the metadata store, and no other (a store
//! of objects may keep its records under another, as `urd-local` keeps them under
//! `once/`):
//!
//! | Key | Value |
//! |---|---|
//! | [`FORMAT_KEY`], `engine/format` | [`FORMAT`], the ASCII bytes `1` |
//! | [`KNOWN_KEY`], `engine/known` | empty: put by every transaction that writes entries of the index |
//! | `ws/<name>` ([`workspace_key`]) | the workspace: its head, owner, base, times, the ref its work goes onto, its bubble and its expiry ([`encode_workspace`]) |
//! | `wsdropped/<name>` ([`dropped_key`]) | the workspace last dropped under the name: its record as it was, when and why it was dropped, and when its bubble was removed ([`encode_dropped`]) |
//! | `wstrash/`, the time of a drop in 8 bytes, then the 16 bytes of a bubble ([`trash_key`]) | the name of the workspace dropped with the bubble, which is in the trash |
//! | `wsexpire/`, a time in 8 bytes, then a workspace's name ([`expiry_key`]) | empty: the workspace expires then |
//! | `wslog/<name>/`, then 8 bytes ([`log_prefix`]) | one move of the head ([`Move`]) |
//! | `wsown/`, the length of an owner's name in one byte, the name, then a workspace's ([`owner_key`]) | empty ([`DIR_VALUE`]): the workspace is the owner's |
//! | `idx/cs/`, then the 32 bytes of an id ([`index_key`]) | empty ([`INDEX_VALUE`]) for a changeset of the permanent store; the 16 bytes of a bubble for one made in a workspace's bubble ([`decode_index`]) |
//! | `ref/<name>` ([`ref_key`]) | the head of the ref and its rules ([`encode_ref`]) |
//! | `reflog/<name>`, the byte 0, then 8 bytes ([`ref_log_prefix`]) | one move of the ref ([`RefMove`]), the lands of one transaction ([`RefLand`]), or a change of its rules ([`RefRulesChange`]); [`RefLogEntry`] reads them all |
//! | `refdir/<directory>` ([`ref_dir_key`]) | empty ([`DIR_VALUE`]): a ref's name is below it |
//! | `tag/<name>` ([`tag_key`]) | the tag ([`encode_tag`]), read whole, or only as far as its changeset ([`decode_tag_changeset`]) |
//! | `tagdir/<directory>` ([`tag_dir_key`]) | empty ([`DIR_VALUE`]): a tag's name is below it |
//! | `src/<source>` ([`source_key`]) | the declaration of the source ([`encode_declaration`]) |
//! | `map/<source>/`, then the bytes of an id ([`map_key`]) | the changeset the id became ([`encode_mapped`]) |
//! | [`REGIONS_KEY`], `regionmap` | every region of the repository ([`encode_regions`]) |
//! | `regionlog/`, then 8 bytes ([`REGION_LOG_PREFIX`]) | one change of a region ([`encode_region_change`]) |
//! | `regioncopy/<region>` ([`region_copy_key`]) | the copy of the history of a region's folder, while it runs ([`CopyJob`]) |
//! | `withdrawn/`, then the 32 bytes of a content's id ([`withdrawn_key`]) | the id of the region whose copy withdrew the public copy of the content ([`decode_withdrawn`]) |
//! | `attest/`, `c` for a change or `t` for a tree, its 32 bytes, the kind, the byte 0, the user; for an agent's, the byte 0, its model, and the byte 0 and its id if it has one ([`attestation_key`]) | the attestation ([`encode_attestation`]) |
//! | `attestlog/`, then 8 bytes ([`ATTESTATION_LOG_PREFIX`]) | one attestation as a call made or revoked it ([`encode_attestation`]) |
//! | `landed/`, then the 32 bytes of a changeset's id ([`landed_key`]) | the changeset it became when its stack landed ([`encode_landed`]), set once |
//! | `attach/`, the subject ([`attach_subject_bytes`]), the kind, the byte 0, the name ([`attachment_key`]) | the attachment ([`encode_attachment`]) |
//! | `attachn/`, then the subject ([`attachment_count_key`]) | how many attachments the subject has, never none ([`encode_attachment_count`]) |
//! | `attachuse/`, then the 32 bytes of a content's id ([`attachment_use_key`]) | how many attachments hold the content, never none ([`encode_attachment_count`]) |
//! | `attachlog/`, then 8 bytes ([`ATTACHMENT_LOG_PREFIX`]) | what one call did to attachments ([`encode_attachment_entry`]) |
//! | `attachhist/`, the subject, the kind, the byte 0, the name, the byte 0, then 8 bytes ([`attachment_history_prefix`]) | the entry of the log of that revision names the attachment: the place of its version in the history, or empty for none ([`encode_attachment_note`]) |
//! | `attachgen/<name>` ([`attachment_generation_key`]) | the generation of the history of the attachments of the workspace ([`encode_attachment_generation`]) |
//! | `attachver/`, the subject, the generation in 8 bytes, the kind, the byte 0, the name, the byte 0, the place in 8 bytes, then 8 bytes ([`attachment_versions_prefix`]) | one version of an attachment, the revision that made it last ([`encode_attachment_version`]) |
//! | `landconflicts/<name>` ([`land_conflicts_key`]) | the files of the workspace's lands refused for conflicts, to learn from ([`encode_land_conflicts`]) |
//! | `known/<ref>`, the byte 0, then 32 bytes ([`known_key`]) | a resolution the ref keeps ([`KnownResolution`]) |
//! | `knownseq/<ref>`, the byte 0, then 8 bytes ([`known_order_key`]) | a place in the order of the ref's resolutions ([`KnownOrder`]) |
//! | `knownn/<ref>` ([`known_count_key`]) | the count of the ref's resolutions ([`KnownCount`]) |
//! | `changever/`, the 16 bytes of a change id, then 8 bytes ([`versions_prefix`]) | the versions of the change one transaction made ([`VersionsEntry`]) |
//!
//! A workspace's name has no `/` (see [`WorkspaceName`]), so the keys of one workspace
//! never start with those of another: `wslog/a/` is not a prefix of `wslog/a.b/`. The keys
//! of an owner's workspaces start with the length of the owner's name, so that the keys of
//! one owner never start with those of another: `wsown/\x01a` is not a prefix of
//! `wsown/\x02ab`. Nor does
//! a source's name, which follows the same rule. The 8 bytes after the prefix of a log are
//! the revision of the transaction that appended the entry, big-endian, as
//! [`urd_meta::append_key`] writes them: the entries of a log sort in the order of their
//! transactions.
//!
//! A ref's name holds `/`, and one name may start another (`a` and `ab`, or `a` and `a/b`
//! once refs can be removed): the prefix of its log ends with [`NAME_END`], a byte no name
//! holds and that sorts before every byte a name holds, so that `reflog/a\0` starts the
//! keys of no other ref. A ref's own key is read whole, never as a prefix, and needs no
//! end: `ref/<name>` keys sort as their names.
//!
//! No name of a ref is the directory of another (`a` and `a/b`): making a ref puts a key
//! `refdir/<directory>` for each directory of its name, in the transaction that makes it,
//! on the conditions that no ref is named as one of those directories, and that no key
//! `refdir/<name>` says a ref is below its own name. So two refs made at once whose names
//! clash can't both be made: each transaction holds a condition the other's writes break.
//! Tags keep their own keys alike, under `tag/` and `tagdir/`.
//!
//! The files of the refused lands of a workspace, which a server learns from once the
//! workspace lands them settled (see [`crate::land`]), are one value: a land reads it with
//! its records of landed changesets, and removes it in its transaction; a deletion of the
//! workspace removes it too. Each resolution a ref keeps is under the hash of its file's path
//! and of its conflict's sides ([`known_hash`]), as a path may be longer than a key; beside
//! it, its place in the order the ref's were kept, and their count, all written together on
//! the condition of the version of the count: so they agree, and the oldest go first.
//!
//! The declaration of a source is written once, by the first declaration, and its value
//! never changes. Each write of entries of its map puts it again, unchanged, on the
//! condition of its version: so its version is the version of the map, and two writes of
//! one map are one after the other, which keeps an entry from being written twice with two
//! changesets.
//!
//! The regions are one value, so that one version covers them all: each changeset is made
//! known on the condition of the version of the regions it was checked against, and each
//! change of the regions is made on the condition of the version it read; it appends the
//! entry of the log in the same transaction. A new region is made on the condition, too,
//! that [`KNOWN_KEY`] is at the version read before its history was scanned: no changeset
//! was made known that the scan may have missed.
//!
//! A region declared over a folder with files in history is written copying, with its job
//! (`regioncopy/<region>`), in one transaction; the job's last transaction makes it active
//! and removes the job. A content whose public copy the job withdrew has a key
//! `withdrawn/<id>`: from the moment its region is active, a read of the public namespace
//! finds no such content. While its region is copying the key withdraws nothing, so the
//! job writes its keys in as many transactions as it needs, and the one that makes the
//! region active withdraws them all at once. A put of the content in the public namespace
//! removes the key: whoever puts the bytes has them.
//!
//! The attestations of a subject lie together under its prefix, by kind and then by user: a
//! kind holds no byte 0, which sorts before every byte a kind holds, and a user no control
//! character, so the key of one user's attestation never starts with another user's. The
//! user's own comes first, then those of the user's agents, by model and id: a model holds
//! no byte 0, nor does an id, so the key of an agent's starts with its user's and with that
//! of the same model without an id, and with no other. Keys are read whole or scanned by
//! kind, never by user. Making an
//! attestation again puts its key again; revoking it puts it on the condition of the
//! version read. Each appends the attestation as it left it to the log, in the same
//! transaction.
//!
//! The attachments of a subject lie together under its prefix, by kind and then by name: a
//! kind holds no byte 0, a workspace's name neither, and a name of an attachment no byte 0,
//! so the key of one attachment never starts with another's. Each write of an attachment is
//! one transaction on the conditions of the versions it read: of the attachment (its
//! version is that of its key, which the caller compares), of the count of its subject
//! (put again by every write, so that writes of one subject are one after the other and the
//! count holds), of the count of its contents, and of the key that would withdraw them. It
//! appends what it did to the log, and notes the entry under the attachment's history. A
//! workspace deleted takes its attachments in the same transaction. A redaction rewrites
//! the entries of its attachment's history without their contents, and withdraws the
//! public copy of each content that no other attachment and no public path holds, with a
//! key `withdrawn/<id>` whose value is empty ([`REDACTED_VALUE`]).
//!
//! The versions of an attachment are kept under `attachver/`, one key each, appended in the
//! transaction of the write with its entry of the log and its note. Their place, the count
//! of versions before and that one, follows the prefix of the attachment as its complement,
//! so that a scan of the prefix finds the newest first; the revision follows it, so that
//! the key says the version. The note of the entry holds the place, so that a version is
//! found from its number. A write reads the newest place after the count of its subject,
//! on whose version its transaction is made: no other write of the subject takes the same
//! place. The versions of a workspace's attachments are under its generation, the revision
//! at which a write of its attachments first found none, kept in `attachgen/<name>`; a
//! deletion of the workspace removes the generation in its transaction, which hides them
//! all at once, and then deletes them, a transaction at a time. A workspace made again
//! under the name gets a later generation, whose versions are those of the new workspace
//! alone.
//!
//! Values are canonical CBOR (see [`urd_types::cbor`]): maps with small unsigned keys, a
//! field left out when it has no value; but a key of `withdrawn/` holds the id of its
//! region as it is, in ASCII, or nothing for a redaction. Decoding is strict: bytes that are not canonical,
//! a key of a map that is not known, a field of the wrong type and an unknown cause are
//! all refused with a [`StateError`] that names the key of the metadata store.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use urd_types::Hash;
use urd_types::agent::{Agent, AgentId, AgentProgram, Model, ModelPattern};
use urd_types::cbor::{self, DecodeError, Value};
use urd_types::changeset::{Person, Timestamp};
use urd_types::id::{ChangeId, ChangesetId, ContentId, PatchId, TreeId};

use urd_store::{BubbleId, RegionId};
use urd_text::Step;
use urd_types::path::RepoPath;

use crate::regions::is_user_name;

mod known;
mod versions;

use crate::{
    Annotation, Approvals, ApproveBy, Approver, AttachSubject, Attachment, AttachmentAction,
    AttachmentKind, AttachmentLogEntry, AttachmentName, AttachmentVersion, Attestation,
    AttestationKind, CopyProgress, Counting, LandMergedFile, LoggedAttachment, Moves, Redaction,
    RefName, RefRules, Region, RegionChange, RegionMap, RegionState, Revoked, SourceId, SourceName,
    Subject, Tag, Tagger, WorkspaceName,
};
pub use known::{
    KNOWN_COUNT_PREFIX, KNOWN_ORDER_PREFIX, KNOWN_PREFIX, KnownCount, KnownOrder, KnownResolution,
    LAND_CONFLICTS_PREFIX, RefusedFile, decode_known_count, decode_land_conflicts,
    encode_known_count, encode_land_conflicts, known_count_key, known_hash, known_key,
    known_order_key, known_order_prefix, known_prefix, land_conflicts_key,
};
pub use versions::{RecordedVersion, VERSIONS_PREFIX, VersionsEntry, versions_prefix};

/// The key of the format of the engine's state.
pub const FORMAT_KEY: &[u8] = b"engine/format";

/// The value of [`FORMAT_KEY`] that this version writes and reads: the ASCII bytes `1`.
pub const FORMAT: &[u8] = b"1";

/// What the key of a workspace starts with.
pub const WORKSPACE_PREFIX: &[u8] = b"ws/";

/// What the key of an entry of the log of a workspace starts with.
pub const LOG_PREFIX: &[u8] = b"wslog/";

/// What the key of an entry of the index of changesets starts with.
pub const INDEX_PREFIX: &[u8] = b"idx/cs/";

/// The key of the regions of the repository.
pub const REGIONS_KEY: &[u8] = b"regionmap";

/// The key of the generation of the changesets known: put, empty, by every transaction that
/// writes entries of the index, so that its version moves with every batch made known.
pub const KNOWN_KEY: &[u8] = b"engine/known";

/// What the key of an entry of the log of the regions starts with: the revision of its
/// transaction follows, in 8 big-endian bytes.
pub const REGION_LOG_PREFIX: &[u8] = b"regionlog/";

/// What the key of the copy of the history of a region's folder starts with: the region's id
/// follows ([`region_copy_key`]).
pub const REGION_COPY_PREFIX: &[u8] = b"regioncopy/";

/// What the key that withdraws the public copy of a content starts with: the 32 bytes of its
/// id follow ([`withdrawn_key`]).
pub const WITHDRAWN_PREFIX: &[u8] = b"withdrawn/";

/// What the key of an attestation starts with: the subject, the kind and the user follow
/// ([`attestation_key`]).
pub const ATTESTATION_PREFIX: &[u8] = b"attest/";

/// What the key of an entry of the log of attestations starts with: the revision of its
/// transaction follows, in 8 big-endian bytes.
pub const ATTESTATION_LOG_PREFIX: &[u8] = b"attestlog/";

/// What the key of an attachment starts with: the subject, the kind and the name follow
/// ([`attachment_key`]).
pub const ATTACHMENT_PREFIX: &[u8] = b"attach/";

/// What the key of the count of the attachments of a subject starts with: the subject
/// follows ([`attachment_count_key`]).
pub const ATTACHMENT_COUNT_PREFIX: &[u8] = b"attachn/";

/// What the key of the count of the attachments of a content starts with: the 32 bytes of
/// its id follow ([`attachment_use_key`]).
pub const ATTACHMENT_USE_PREFIX: &[u8] = b"attachuse/";

/// What the key of an entry of the log of attachments starts with: the revision of its
/// transaction follows, in 8 big-endian bytes.
pub const ATTACHMENT_LOG_PREFIX: &[u8] = b"attachlog/";

/// What the key that notes an entry of the log naming an attachment starts with: the
/// attachment and the entry's revision follow ([`attachment_history_prefix`]).
pub const ATTACHMENT_HISTORY_PREFIX: &[u8] = b"attachhist/";

/// What the key of the generation of the history of a workspace's attachments starts with:
/// the workspace's name follows ([`attachment_generation_key`]).
pub const ATTACHMENT_GENERATION_PREFIX: &[u8] = b"attachgen/";

/// What the key of a version of an attachment starts with: the attachment, its generation,
/// the place of the version and its revision follow ([`attachment_versions_prefix`]).
pub const ATTACHMENT_VERSION_PREFIX: &[u8] = b"attachver/";

/// The value of an entry of the index of changesets of the permanent store: empty. The
/// metadata store takes an empty value as a value.
pub const INDEX_VALUE: &[u8] = b"";

/// The value of the entry of the index of a changeset made in a bubble, `bubble`, or in
/// the permanent store for `None`.
pub fn encode_index(bubble: Option<BubbleId>) -> Vec<u8> {
    bubble.map_or_else(|| INDEX_VALUE.to_vec(), |bubble| bubble.as_bytes().to_vec())
}

/// Where the changeset of the index entry `key` is, as its value `value` says: the bubble
/// it was made in, `None` for the permanent store.
///
/// # Errors
///
/// [`StateProblem::Malformed`] for a value that is neither empty nor the 16 bytes of a
/// bubble.
pub fn decode_index(key: &[u8], value: &[u8]) -> Result<Option<BubbleId>, StateError> {
    if value.is_empty() {
        return Ok(None);
    }
    let bytes: [u8; BubbleId::LEN] = value.try_into().map_err(|_| StateError {
        key: key.to_vec(),
        problem: StateProblem::Malformed(0),
    })?;
    Ok(Some(BubbleId::from_bytes(bytes)))
}

/// What the key that says a workspace is an owner's starts with.
pub const OWNER_PREFIX: &[u8] = b"wsown/";

/// The longest name of an owner, in bytes: its length is one byte of the keys of its
/// workspaces.
pub const MAX_OWNER_LEN: usize = 255;

/// The key of the workspace `name`: `ws/<name>`.
pub fn workspace_key(name: &WorkspaceName) -> Vec<u8> {
    [WORKSPACE_PREFIX, name.as_str().as_bytes()].concat()
}

/// What the key of a workspace dropped starts with: the name follows.
pub const DROPPED_PREFIX: &[u8] = b"wsdropped/";

/// What the key of a bubble in the trash starts with: the time of its drop and its id follow.
pub const TRASH_PREFIX: &[u8] = b"wstrash/";

/// What the key of a workspace's expiry starts with: the time and the name follow.
pub const EXPIRY_PREFIX: &[u8] = b"wsexpire/";

/// The key of the workspace last dropped under the name `name`: `wsdropped/<name>`.
pub fn dropped_key(name: &WorkspaceName) -> Vec<u8> {
    [DROPPED_PREFIX, name.as_str().as_bytes()].concat()
}

/// The bytes a time takes in a key: its milliseconds since the Unix epoch, big-endian, so
/// that keys sort as their times; a time before the epoch as the epoch.
fn time_bytes(millis: i64) -> [u8; 8] {
    u64::try_from(millis).unwrap_or(0).to_be_bytes()
}

/// The key of the bubble `bubble`, in the trash since a drop at `dropped`: `wstrash/`, the
/// time in 8 bytes, then the 16 bytes of the bubble. The keys sort by the time of their
/// drop, so that a sweep reads the oldest first and stops at the first too young.
pub fn trash_key(dropped: i64, bubble: &BubbleId) -> Vec<u8> {
    [TRASH_PREFIX, &time_bytes(dropped), bubble.as_bytes()].concat()
}

/// The time and the bubble of a key of the trash, or `None` if it is not one.
pub fn decode_trash_key(key: &[u8]) -> Option<(i64, BubbleId)> {
    let rest = key.strip_prefix(TRASH_PREFIX)?;
    let (time, bubble) = rest.split_first_chunk::<8>()?;
    let bubble = <[u8; BubbleId::LEN]>::try_from(bubble).ok()?;
    let millis = i64::try_from(u64::from_be_bytes(*time)).ok()?;
    Some((millis, BubbleId::from_bytes(bubble)))
}

/// The key that says the workspace `name` expires at `expires`: `wsexpire/`, the time in 8
/// bytes, then the name. The keys sort by time, so that the expired are read first.
pub fn expiry_key(expires: i64, name: &WorkspaceName) -> Vec<u8> {
    [
        EXPIRY_PREFIX,
        &time_bytes(expires),
        name.as_str().as_bytes(),
    ]
    .concat()
}

/// The time and the workspace of a key of expiry, or `None` if it is not one.
pub fn decode_expiry_key(key: &[u8]) -> Option<(i64, WorkspaceName)> {
    let rest = key.strip_prefix(EXPIRY_PREFIX)?;
    let (time, name) = rest.split_first_chunk::<8>()?;
    let millis = i64::try_from(u64::from_be_bytes(*time)).ok()?;
    let name = WorkspaceName::new(std::str::from_utf8(name).ok()?).ok()?;
    Some((millis, name))
}

/// The prefix of the log of the workspace `name`: `wslog/<name>/`. Each entry's key is it,
/// followed by the revision of its transaction in 8 big-endian bytes.
pub fn log_prefix(name: &WorkspaceName) -> Vec<u8> {
    [LOG_PREFIX, name.as_str().as_bytes(), b"/"].concat()
}

/// The prefix of the keys of the workspaces of `owner`: `wsown/`, the length of the
/// owner's name in one byte, then the name. `None` for a name longer than
/// [`MAX_OWNER_LEN`].
pub fn owner_prefix(owner: &str) -> Option<Vec<u8>> {
    let len = u8::try_from(owner.len()).ok()?;
    Some([OWNER_PREFIX, &[len], owner.as_bytes()].concat())
}

/// The key that says the workspace `name` is `user`'s: [`owner_prefix`], then the name.
/// `None` for an owner's name longer than [`MAX_OWNER_LEN`].
pub fn owner_key(user: &str, name: &WorkspaceName) -> Option<Vec<u8>> {
    owner_prefix(user).map(|prefix| [&prefix[..], name.as_str().as_bytes()].concat())
}

/// The key of the entry of changeset `id` in the index of changesets: `idx/cs/`, then the
/// 32 bytes of the id.
pub fn index_key(id: ChangesetId) -> Vec<u8> {
    [INDEX_PREFIX, id.hash().as_bytes()].concat()
}

/// What the key of a ref starts with.
pub const REF_PREFIX: &[u8] = b"ref/";

/// What the key of a directory of refs starts with.
pub const REF_DIR_PREFIX: &[u8] = b"refdir/";

/// What the key of an entry of the log of a ref starts with.
pub const REF_LOG_PREFIX: &[u8] = b"reflog/";

/// What the key of a tag starts with.
pub const TAG_PREFIX: &[u8] = b"tag/";

/// What the key of a directory of tags starts with.
pub const TAG_DIR_PREFIX: &[u8] = b"tagdir/";

/// What the key of the declaration of a source starts with.
pub const SOURCE_PREFIX: &[u8] = b"src/";

/// What the key of an entry of the map of a source starts with.
pub const MAP_PREFIX: &[u8] = b"map/";

/// The byte that ends a ref's name in the prefix of its log: no name holds it, and it
/// sorts before every byte a name holds.
pub const NAME_END: u8 = 0;

/// The value of the key of a directory of refs or of tags: empty.
pub const DIR_VALUE: &[u8] = b"";

/// The key of the ref `name`: `ref/<name>`.
pub fn ref_key(name: &RefName) -> Vec<u8> {
    [REF_PREFIX, name.as_str().as_bytes()].concat()
}

/// The key that says a ref is named below the directory `dir`: `refdir/<dir>`.
pub fn ref_dir_key(dir: &str) -> Vec<u8> {
    [REF_DIR_PREFIX, dir.as_bytes()].concat()
}

/// The prefix of the log of the ref `name`: `reflog/<name>`, then [`NAME_END`]. Each
/// entry's key is it, followed by the revision of its transaction in 8 big-endian bytes.
pub fn ref_log_prefix(name: &RefName) -> Vec<u8> {
    [REF_LOG_PREFIX, name.as_str().as_bytes(), &[NAME_END]].concat()
}

/// The key of the tag `name`: `tag/<name>`.
pub fn tag_key(name: &RefName) -> Vec<u8> {
    [TAG_PREFIX, name.as_str().as_bytes()].concat()
}

/// The key that says a tag is named below the directory `dir`: `tagdir/<dir>`.
pub fn tag_dir_key(dir: &str) -> Vec<u8> {
    [TAG_DIR_PREFIX, dir.as_bytes()].concat()
}

/// The key of the declaration of the source `source`: `src/<source>`.
pub fn source_key(source: &SourceName) -> Vec<u8> {
    [SOURCE_PREFIX, source.as_str().as_bytes()].concat()
}

/// The prefix of the map of the source `source`: `map/<source>/`.
pub fn map_prefix(source: &SourceName) -> Vec<u8> {
    [MAP_PREFIX, source.as_str().as_bytes(), b"/"].concat()
}

/// The key of the entry of `id` in the map of the source `source`: `map/<source>/`, then
/// the bytes of the id.
pub fn map_key(source: &SourceName, id: &SourceId) -> Vec<u8> {
    [&map_prefix(source)[..], id.as_bytes()].concat()
}

/// The bytes of a ref at `head` with `rules`: the map `{0: id, 1: rules}`, the 32 bytes of
/// the id, and the rules a map ([`rules_value`]).
///
/// ```
/// use urd_engine::RefRules;
/// use urd_engine::state::{decode_ref, encode_ref};
/// use urd_types::Hash;
/// use urd_types::id::ChangesetId;
///
/// let head = ChangesetId::from_hash(Hash::from_bytes([1; 32]));
/// let bytes = encode_ref(head, &RefRules::default());
/// assert_eq!(bytes[bytes.len() - 4..], [0x01, 0xa1, 0x00, 0x00]);
/// assert_eq!(decode_ref(b"ref/main", &bytes), Ok((head, RefRules::default())));
/// ```
pub fn encode_ref(head: ChangesetId, rules: &RefRules) -> Vec<u8> {
    encode(&Value::Map(vec![
        (0, id_value(head)),
        (1, rules_value(rules)),
    ]))
}

/// The rules of a ref, as its value and its log hold them: the map `{0: how it moves, 1:
/// tested, 2: approvals, 3: strict, 4: squash}`. How it moves is always written, `0` only
/// forward and `1` anywhere; each rule of lands is left out when it is off, so the rules of a
/// ref made before rules of lands existed are what they were. `tested` is the map `{0:
/// kind, 1: users}`, the kind of attestation that counts and the users whose attestations
/// do; `approvals` the map `{0: count, 1: kind, 2: paths, 3: approvers, 4: refuse self, 5:
/// by, 6: counting}`, the paths and the approvers each left out when there are none; each
/// list an array of texts in their order, each once; refuse self `true`, left out when the
/// changeset's own people count; by an array of maps `{0: user, 1: approver, 2: models}`,
/// the entry for everyone first, without a user, then by user, each once, the approver `0`
/// either, `1` the person, `2` an agent, the models an array of texts in their order, each
/// once, left out when there are none, and the whole left out when there is no entry;
/// counting `1` for once per person, left out for once per identity. A rule written before
/// the last three existed is read with their defaults. `strict` and `squash` are `true`.
pub fn rules_value(rules: &RefRules) -> Value {
    let moves = match rules.moves {
        Moves::Forward => 0,
        Moves::Anywhere => 1,
    };
    let mut fields = vec![(0, Value::Unsigned(moves))];
    if let Some(tested) = &rules.tested {
        fields.push((
            1,
            Value::Map(vec![
                (0, Value::Text(tested.kind.as_str().to_owned())),
                (1, texts_value(&tested.by)),
            ]),
        ));
    }
    if let Some(approvals) = &rules.approvals {
        let mut entry = vec![
            (0, Value::Unsigned(u64::from(approvals.count))),
            (1, Value::Text(approvals.kind.as_str().to_owned())),
        ];
        if !approvals.paths.is_empty() {
            let paths = approvals
                .paths
                .iter()
                .map(|path| Value::Text(path.as_str().to_owned()))
                .collect();
            entry.push((2, Value::Array(paths)));
        }
        if !approvals.approvers.is_empty() {
            entry.push((3, texts_value(&approvals.approvers)));
        }
        if approvals.refuse_self {
            entry.push((4, Value::Bool(true)));
        }
        if !approvals.by.is_empty() {
            entry.push((
                5,
                Value::Array(approvals.by.iter().map(approve_by_value).collect()),
            ));
        }
        if approvals.counting == Counting::PerPerson {
            entry.push((6, Value::Unsigned(1)));
        }
        fields.push((2, Value::Map(entry)));
    }
    if rules.strict {
        fields.push((3, Value::Bool(true)));
    }
    if rules.squash {
        fields.push((4, Value::Bool(true)));
    }
    Value::Map(fields)
}

/// The map of an entry of a rule of who approves, as [`rules_value`] writes it.
fn approve_by_value(entry: &ApproveBy) -> Value {
    let mut fields = Vec::new();
    if let Some(user) = &entry.user {
        fields.push((0, Value::Text(user.clone())));
    }
    let approver = match entry.approver {
        Approver::Either => 0,
        Approver::Person => 1,
        Approver::Agent => 2,
    };
    fields.push((1, Value::Unsigned(approver)));
    if !entry.models.is_empty() {
        let models = entry
            .models
            .iter()
            .map(|model| Value::Text(model.to_string()))
            .collect();
        fields.push((2, Value::Array(models)));
    }
    Value::Map(fields)
}

/// An entry of a rule of who approves, from its map: `None` if it is not one
/// [`rules_value`] writes.
fn decode_approve_by(value: Value) -> Option<ApproveBy> {
    let Value::Map(fields) = value else {
        return None;
    };
    let mut fields = fields.into_iter().peekable();
    let user = match fields.next_if(|(key, _)| *key == 0) {
        Some((_, Value::Text(user))) if is_user_name(&user) => Some(user),
        Some(_) => return None,
        None => None,
    };
    let approver = match fields.next() {
        Some((1, Value::Unsigned(0))) => Approver::Either,
        Some((1, Value::Unsigned(1))) => Approver::Person,
        Some((1, Value::Unsigned(2))) => Approver::Agent,
        _ => return None,
    };
    let models = match fields.next() {
        Some((2, Value::Array(items))) if !items.is_empty() => {
            let mut models: Vec<ModelPattern> = Vec::with_capacity(items.len());
            for item in items {
                let Value::Text(text) = item else {
                    return None;
                };
                let model = ModelPattern::new(&text).ok()?;
                if models.last().is_some_and(|last| *last >= model) {
                    return None;
                }
                models.push(model);
            }
            models
        }
        Some(_) => return None,
        None => Vec::new(),
    };
    let person = approver == Approver::Person && !models.is_empty();
    (fields.next().is_none() && !person).then_some(ApproveBy {
        user,
        approver,
        models,
    })
}

/// The entries of a rule of who approves, from the array `items`: `None` unless there is
/// one at least, the one for everyone first, then by user, each once.
fn decode_by(items: Vec<Value>) -> Option<Vec<ApproveBy>> {
    if items.is_empty() {
        return None;
    }
    let mut by: Vec<ApproveBy> = Vec::with_capacity(items.len());
    for item in items {
        let entry = decode_approve_by(item)?;
        if by.last().is_some_and(|last| last.user >= entry.user) {
            return None;
        }
        by.push(entry);
    }
    Some(by)
}

/// The array of the texts `texts`.
fn texts_value(texts: &[String]) -> Value {
    Value::Array(texts.iter().cloned().map(Value::Text).collect())
}

/// The users of a rule, from the array `items` [`rules_value`] writes: `None` unless it
/// names at least one, each a user's name, in their order, each once.
fn decode_users(items: Vec<Value>) -> Option<Vec<String>> {
    if items.is_empty() {
        return None;
    }
    let mut users: Vec<String> = Vec::with_capacity(items.len());
    for item in items {
        let Value::Text(user) = item else {
            return None;
        };
        if !is_user_name(&user) || users.last().is_some_and(|last| *last >= user) {
            return None;
        }
        users.push(user);
    }
    Some(users)
}

/// The rule of a tested tree of a ref, from its map: `None` if it is not one
/// [`rules_value`] writes.
fn decode_tested(entry: Vec<(u64, Value)>) -> Option<crate::Tested> {
    let mut entry = entry.into_iter();
    let kind = match entry.next() {
        Some((0, Value::Text(kind))) => AttestationKind::new(kind).ok()?,
        _ => return None,
    };
    let by = match entry.next() {
        Some((1, Value::Array(items))) => decode_users(items)?,
        _ => return None,
    };
    entry.next().is_none().then_some(crate::Tested { kind, by })
}

/// The head and the rules of a ref, from the bytes of its value at `key`: the reverse of
/// [`encode_ref`].
///
/// # Errors
///
/// A [`StateError`] naming `key` if `bytes` are not exactly what [`encode_ref`] writes; a
/// rule this version does not know is [`StateProblem::UnknownRule`].
pub fn decode_ref(key: &[u8], bytes: &[u8]) -> Result<(ChangesetId, RefRules), StateError> {
    let mut fields = Fields::decode(key, bytes)?;
    let head = fields.required_id(0)?;
    let rules = match fields.take(1) {
        None => return Err(fields.error(StateProblem::MissingField(1))),
        Some(value) => decode_rules(&fields, 1, value)?,
    };
    fields.finish()?;
    Ok((head, rules))
}

/// The rules of a ref, from their map, the field `n` of the value `fields` reads.
fn decode_rules(fields: &Fields<'_>, n: u64, value: Value) -> Result<RefRules, StateError> {
    let malformed = || fields.error(StateProblem::Malformed(n));
    let Value::Map(rules) = value else {
        return Err(malformed());
    };
    let mut rules = rules.into_iter();
    let moves = match rules.next() {
        Some((0, Value::Unsigned(0))) => Moves::Forward,
        Some((0, Value::Unsigned(1))) => Moves::Anywhere,
        Some((0, Value::Unsigned(_))) => return Err(fields.error(StateProblem::UnknownRule(0))),
        Some((0, _)) => return Err(malformed()),
        _ => return Err(fields.error(StateProblem::MissingRule(0))),
    };
    let mut decoded = RefRules {
        moves,
        ..RefRules::default()
    };
    let mut last = 0;
    for (key, value) in rules {
        if key <= last {
            return Err(fields.error(StateProblem::NotCanonical));
        }
        last = key;
        match (key, value) {
            (1, Value::Map(entry)) => {
                decoded.tested = Some(Box::new(decode_tested(entry).ok_or_else(malformed)?));
            }
            (2, Value::Map(entry)) => {
                decoded.approvals = Some(Box::new(decode_approvals(entry).ok_or_else(malformed)?));
            }
            (3, Value::Bool(true)) => decoded.strict = true,
            (4, Value::Bool(true)) => decoded.squash = true,
            // Off is written by leaving the rule out.
            (3 | 4, Value::Bool(false)) => return Err(fields.error(StateProblem::NotCanonical)),
            (1..=4, _) => return Err(malformed()),
            (key, _) => return Err(fields.error(StateProblem::UnknownRule(key))),
        }
    }
    Ok(decoded)
}

/// The rule of approvals of a ref, from its map: `None` if it is not one
/// [`rules_value`] writes.
fn decode_approvals(entry: Vec<(u64, Value)>) -> Option<Approvals> {
    let mut entry = entry.into_iter();
    let count = match entry.next() {
        Some((0, Value::Unsigned(count))) if count > 0 => u32::try_from(count).ok()?,
        _ => return None,
    };
    let kind = match entry.next() {
        Some((1, Value::Text(kind))) => AttestationKind::new(kind).ok()?,
        _ => return None,
    };
    let mut next = entry.next();
    let paths = match next {
        Some((2, Value::Array(items))) if !items.is_empty() => {
            next = entry.next();
            let mut paths: Vec<RepoPath> = Vec::with_capacity(items.len());
            for item in items {
                let Value::Text(text) = item else {
                    return None;
                };
                let path = RepoPath::new(text).ok()?;
                // In their order, each once.
                if paths.last().is_some_and(|last| *last >= path) {
                    return None;
                }
                paths.push(path);
            }
            paths
        }
        Some((2, _)) => return None,
        _ => Vec::new(),
    };
    let approvers = match next {
        Some((3, Value::Array(items))) => {
            next = entry.next();
            decode_users(items)?
        }
        _ => Vec::new(),
    };
    let refuse_self = match next {
        Some((4, Value::Bool(true))) => {
            next = entry.next();
            true
        }
        Some((4, _)) => return None,
        _ => false,
    };
    let by = match next {
        Some((5, Value::Array(items))) => {
            next = entry.next();
            decode_by(items)?
        }
        Some((5, _)) => return None,
        _ => Vec::new(),
    };
    let counting = match next {
        Some((6, Value::Unsigned(1))) => {
            next = entry.next();
            Counting::PerPerson
        }
        Some((6, _)) => return None,
        _ => Counting::PerIdentity,
    };
    next.is_none().then_some(Approvals {
        count,
        kind,
        paths,
        approvers,
        refuse_self,
        by,
        counting,
    })
}

/// One move of a ref: an entry of its log.
///
/// Its bytes are the map `{0: before, 1: after, 2: time, 3: cause}`, as a workspace's
/// moves: the heads before and after the move, each the 32 bytes of an id, the one before
/// left out when the move made the ref; the time, in milliseconds since the Unix epoch; and
/// the cause, `0` for [`RefCause::Made`] and `1` for [`RefCause::Moved`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RefMove {
    /// The head before the move: none when the move made the ref.
    pub before: Option<ChangesetId>,
    /// The head after the move.
    pub after: ChangesetId,
    /// When it moved, in milliseconds since the Unix epoch, as the clock of the engine
    /// said. Clocks jump: the times of a log need not grow.
    pub millis: i64,
    /// Why it moved.
    pub cause: RefCause,
}

/// Why a ref moved.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RefCause {
    /// The ref was made, at the head after: the first entry of its log.
    Made,
    /// The ref was moved from the head before to the head after.
    Moved,
}

impl RefMove {
    /// The bytes of the move.
    pub fn encode(&self) -> Vec<u8> {
        let mut fields = Vec::new();
        if let Some(before) = self.before {
            fields.push((0, id_value(before)));
        }
        fields.push((1, id_value(self.after)));
        fields.push((2, Value::int(self.millis)));
        let cause = match self.cause {
            RefCause::Made => 0,
            RefCause::Moved => 1,
        };
        fields.push((3, Value::Unsigned(cause)));
        encode(&Value::Map(fields))
    }

    /// The move whose bytes are `bytes`, at `key`: the reverse of [`encode`](Self::encode).
    /// A move that made the ref has no head before; one that moved it has.
    ///
    /// # Errors
    ///
    /// A [`StateError`] naming `key` if `bytes` are not exactly what
    /// [`encode`](Self::encode) writes for a move.
    pub fn decode(key: &[u8], bytes: &[u8]) -> Result<Self, StateError> {
        let mut fields = Fields::decode(key, bytes)?;
        let before = fields.id(0)?;
        let after = fields.required_id(1)?;
        let millis = fields.millis(2)?;
        let cause = match fields.unsigned(3)? {
            0 => RefCause::Made,
            1 => RefCause::Moved,
            code => return Err(fields.error(StateProblem::UnknownCause(code))),
        };
        fields.finish()?;
        if (cause == RefCause::Made) != before.is_none() {
            return Err(fields.error(StateProblem::Inconsistent));
        }
        Ok(Self {
            before,
            after,
            millis,
            cause,
        })
    }
}

/// The bytes of a tag: the map `{0: id, 1: annotation}`, the annotation left out when there
/// is none. An annotation is the map `{0: tagger, 1: time, 2: message, 3: extra}`, as a
/// changeset keeps them: a person `{0: name, 1: email}`, a time `[milliseconds, offset in
/// minutes]`, a text, a list of `[text key, bytes]` sorted by key. The tagger's person and
/// time are both there or both left out, with no tagger; a text, a list and a person's name
/// or email are left out when empty.
pub fn encode_tag(tag: &Tag) -> Vec<u8> {
    let mut fields = vec![(0, id_value(tag.changeset))];
    if let Some(annotation) = &tag.annotation {
        fields.push((1, annotation_value(annotation)));
    }
    encode(&Value::Map(fields))
}

fn annotation_value(annotation: &Annotation) -> Value {
    let mut fields = Vec::new();
    if let Some(tagger) = &annotation.tagger {
        fields.push((0, person_value(&tagger.person)));
        fields.push((
            1,
            Value::Array(vec![
                Value::int(tagger.time.millis),
                Value::int(tagger.time.offset_minutes.into()),
            ]),
        ));
    }
    if !annotation.message.is_empty() {
        fields.push((2, Value::Text(annotation.message.clone())));
    }
    if !annotation.extra.is_empty() {
        let extra = annotation
            .extra
            .iter()
            .map(|(key, value)| {
                Value::Array(vec![Value::Text(key.clone()), Value::Bytes(value.clone())])
            })
            .collect();
        fields.push((3, Value::Array(extra)));
    }
    Value::Map(fields)
}

fn person_value(person: &Person) -> Value {
    let mut fields = Vec::new();
    if !person.name.is_empty() {
        fields.push((0, Value::Text(person.name.clone())));
    }
    if !person.email.is_empty() {
        fields.push((1, Value::Text(person.email.clone())));
    }
    Value::Map(fields)
}

/// The tag whose bytes, at `key`, are `bytes`: the reverse of [`encode_tag`].
///
/// # Errors
///
/// A [`StateError`] naming `key` if `bytes` are not exactly what [`encode_tag`] writes: an
/// annotation that does not read as one is [`StateProblem::Malformed`], bytes that read but
/// are not the one encoding of what they hold (an empty field written, the keys of `extra`
/// out of order or twice) are [`StateProblem::NotCanonical`].
pub fn decode_tag(key: &[u8], bytes: &[u8]) -> Result<Tag, StateError> {
    let mut fields = Fields::decode(key, bytes)?;
    let changeset = fields.required_id(0)?;
    let annotation = match fields.take(1) {
        None => None,
        Some(value) => {
            Some(decode_annotation(value).ok_or_else(|| fields.error(StateProblem::Malformed(1)))?)
        }
    };
    fields.finish()?;
    let tag = Tag {
        changeset,
        annotation,
    };
    if encode_tag(&tag) != bytes {
        return Err(fields.error(StateProblem::NotCanonical));
    }
    Ok(tag)
}

/// The head [`encode_tag`] writes before the 32 bytes of the changeset: a map, the key `0`,
/// and a byte string of 32 bytes, its length in the one byte that follows its head. The map's
/// head is `0xa1` for one field, `0xa2` for two.
const TAG_HEAD: [u8; 3] = [0x00, 0x58, 0x20];

/// Where the changeset ends in the bytes of a tag: the map's head, [`TAG_HEAD`], 32 bytes.
const TAG_ID_END: usize = 1 + TAG_HEAD.len() + Hash::LEN;

/// The changeset that the tag whose bytes, at `key`, are `bytes` names, read only as far as
/// it: what a caller that names changesets by their tags needs, without the annotation.
///
/// It checks that the bytes up to the changeset, and the first byte after it, are those
/// [`encode_tag`] writes: the head of a map of one field, the key `0`, a byte string of 32
/// bytes in its shortest form, the 32 bytes; then, for a map of one field, nothing more; for
/// a map of two, the key `1` and the head of a map. Canonical CBOR has one encoding of a
/// value, so a tag's value starts with these bytes and with no others: whatever
/// [`decode_tag`] reads, this reads the same changeset, from the same 32 bytes.
///
/// What it leaves to [`decode_tag`] is the annotation past its first byte: whether it is
/// whole, canonical, of known fields, and the last item of the value. A value damaged there
/// gives its changeset here, and is refused by the full read. That is sound for a name: the
/// changeset is read where the full read reads it, under the same rules, and nothing in an
/// annotation names a changeset. A value damaged before it is never read as a changeset.
///
/// ```
/// use urd_engine::Tag;
/// use urd_engine::state::{decode_tag_changeset, encode_tag};
/// use urd_types::Hash;
/// use urd_types::id::ChangesetId;
///
/// let changeset = ChangesetId::from_hash(Hash::from_bytes([7; 32]));
/// let bytes = encode_tag(&Tag { changeset, annotation: None });
/// assert_eq!(decode_tag_changeset(b"tag/v1", &bytes), Ok(changeset));
/// assert!(decode_tag_changeset(b"tag/v1", &bytes[..20]).is_err());
/// ```
///
/// # Errors
///
/// A [`StateError`] naming `key` if the head is not a tag's: [`StateProblem::NotAMap`] if
/// the value is not a map; [`StateProblem::MissingField`] if it has no field `0` first;
/// [`StateProblem::Malformed`] if that field is not 32 bytes, or a second field is not a
/// map; [`StateProblem::UnknownField`] if the second field is not `1`;
/// [`StateProblem::NotCanonical`] for a map of a head a tag never has; and
/// [`StateProblem::Cbor`] if the value ends too soon, or goes on after its one field. Where
/// [`decode_tag`] names a problem more precisely, this names it in these terms.
pub fn decode_tag_changeset(key: &[u8], bytes: &[u8]) -> Result<ChangesetId, StateError> {
    let error = |problem| StateError {
        key: key.to_vec(),
        problem,
    };
    let cut = || error(StateProblem::Cbor(DecodeError::UnexpectedEnd));
    let fields = match bytes.first() {
        None => return Err(cut()),
        Some(0xa1) => 1,
        Some(0xa2) => 2,
        Some(0xa0) => return Err(error(StateProblem::MissingField(0))),
        Some(head) if head >> 5 == 5 => return Err(error(StateProblem::NotCanonical)),
        Some(_) => return Err(error(StateProblem::NotAMap)),
    };
    let head = bytes.get(1..=TAG_HEAD.len()).ok_or_else(cut)?;
    if head[0] != TAG_HEAD[0] {
        return Err(error(StateProblem::MissingField(0)));
    }
    if head[1..] != TAG_HEAD[1..] {
        return Err(error(StateProblem::Malformed(0)));
    }
    let id = bytes
        .get(1 + TAG_HEAD.len()..TAG_ID_END)
        .and_then(|id| <[u8; Hash::LEN]>::try_from(id).ok())
        .ok_or_else(cut)?;
    let rest = &bytes[TAG_ID_END..];
    match (fields, rest) {
        (1, []) => {}
        (1, _) => return Err(error(StateProblem::Cbor(DecodeError::TrailingBytes))),
        // The annotation, a map: its first byte, of major type 5.
        (_, [0x01, annotation, ..]) if annotation >> 5 == 5 => {}
        (_, [0x01, _, ..]) => return Err(error(StateProblem::Malformed(1))),
        (_, [] | [0x01]) => return Err(cut()),
        (_, [other, ..]) => return Err(error(StateProblem::UnknownField(u64::from(*other)))),
    }
    Ok(ChangesetId::from_hash(Hash::from_bytes(id)))
}

/// The annotation of a tag, if `value` reads as one.
fn decode_annotation(value: Value) -> Option<Annotation> {
    let Value::Map(fields) = value else {
        return None;
    };
    let (mut person, mut time) = (None, None);
    let (mut message, mut extra) = (String::new(), BTreeMap::new());
    for (key, value) in fields {
        match (key, value) {
            (0, Value::Map(fields)) => person = Some(decode_person(fields)?),
            (1, Value::Array(time_fields)) => {
                let [millis, offset] = <[Value; 2]>::try_from(time_fields).ok()?;
                time = Some(Timestamp {
                    millis: signed(&millis)?,
                    offset_minutes: i16::try_from(signed(&offset)?).ok()?,
                });
            }
            (2, Value::Text(text)) => message = text,
            (3, Value::Array(items)) => {
                for item in items {
                    let Value::Array(pair) = item else {
                        return None;
                    };
                    let [Value::Text(key), Value::Bytes(value)] =
                        <[Value; 2]>::try_from(pair).ok()?
                    else {
                        return None;
                    };
                    extra.insert(key, value);
                }
            }
            _ => return None,
        }
    }
    // The tagger's person and time come together, or not at all.
    let tagger = match (person, time) {
        (Some(person), Some(time)) => Some(Tagger { person, time }),
        (None, None) => None,
        _ => return None,
    };
    Some(Annotation {
        tagger,
        message,
        extra,
    })
}

fn decode_person(fields: Vec<(u64, Value)>) -> Option<Person> {
    let mut person = Person {
        name: String::new(),
        email: String::new(),
    };
    for (key, value) in fields {
        match (key, value) {
            (0, Value::Text(name)) => person.name = name,
            (1, Value::Text(email)) => person.email = email,
            _ => return None,
        }
    }
    Some(person)
}

/// The integer `value`, if it is one of 64 bits.
fn signed(value: &Value) -> Option<i64> {
    match *value {
        Value::Unsigned(n) => i64::try_from(n).ok(),
        // `-1 - m`, which fits in an `i64` exactly when `m` does.
        Value::Negative(m) => i64::try_from(m).ok().map(|m| -1 - m),
        _ => None,
    }
}

/// The bytes of the declaration of a source whose configuration hashes to `config`: the map
/// `{0: the 32 bytes of the hash}`.
pub fn encode_declaration(config: Hash) -> Vec<u8> {
    encode(&Value::Map(vec![(
        0,
        Value::Bytes(config.as_bytes().to_vec()),
    )]))
}

/// The hash of the configuration a source was declared with, from the bytes of its
/// declaration at `key`: the reverse of [`encode_declaration`].
///
/// # Errors
///
/// A [`StateError`] naming `key` if `bytes` are not exactly what [`encode_declaration`]
/// writes.
pub fn decode_declaration(key: &[u8], bytes: &[u8]) -> Result<Hash, StateError> {
    let mut fields = Fields::decode(key, bytes)?;
    let config = fields.required_id(0)?;
    fields.finish()?;
    Ok(config.hash())
}

/// The bytes of an entry of a map, the changeset `id` an id became: the map `{0: id}`.
pub fn encode_mapped(id: ChangesetId) -> Vec<u8> {
    encode(&Value::Map(vec![(0, id_value(id))]))
}

/// The changeset of an entry of a map, from the bytes of its value at `key`: the reverse of
/// [`encode_mapped`].
///
/// # Errors
///
/// A [`StateError`] naming `key` if `bytes` are not exactly what [`encode_mapped`] writes.
pub fn decode_mapped(key: &[u8], bytes: &[u8]) -> Result<ChangesetId, StateError> {
    let mut fields = Fields::decode(key, bytes)?;
    let id = fields.required_id(0)?;
    fields.finish()?;
    Ok(id)
}

/// A workspace as its key holds it: its head, and what is known of it besides. The
/// version is the key's, not in the value.
///
/// Its bytes are the map `{0: head, 1: owner, 2: base, 3: made, 4: moved, 5: onto, 6:
/// bubble, 7: expires}`: the head and the base, each the 32 bytes of an id; the owner's
/// name, a text; the times it was made and last moved, in milliseconds since the Unix
/// epoch; the name of the ref its work goes onto, a text; the 16 bytes of its bubble; the
/// time it expires, in milliseconds since the Unix epoch. Each field is left out when it
/// has no value: a workspace made before owners were kept holds its head alone, and reads
/// as a workspace of no owner, no base and no times; one made before the ref was kept reads
/// as one of no ref; one made before bubbles as one of no bubble, whose objects go to the
/// permanent store; and one that nobody gave an expiry never expires.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct WorkspaceRecord {
    /// The changeset it is at: `None` in a repository without history.
    pub head: Option<ChangesetId>,
    /// Who owns it: the user who made it. `None` for a workspace made before owners were
    /// kept, as the workspace a repository starts with.
    pub owner: Option<String>,
    /// Where its work started: the changeset it was made at.
    pub base: Option<ChangesetId>,
    /// When it was made, in milliseconds since the Unix epoch.
    pub made: Option<i64>,
    /// When its head last moved, in milliseconds since the Unix epoch.
    pub moved: Option<i64>,
    /// The ref its work goes onto: the one it was made from, or set since. `None` for a
    /// workspace made from a changeset alone, or before the ref was kept.
    pub onto: Option<RefName>,
    /// The bubble its unlanded objects go to: `None` for a workspace made before bubbles,
    /// whose objects go to the permanent store.
    pub bubble: Option<BubbleId>,
    /// When it expires, in milliseconds since the Unix epoch: `None`, unless someone set
    /// one. Once it passes, the workspace is dropped, as a deletion drops it.
    pub expires: Option<i64>,
}

/// The bytes of `record`, a workspace: see [`WorkspaceRecord`].
///
/// ```
/// use urd_engine::state::{WorkspaceRecord, encode_workspace};
///
/// assert_eq!(encode_workspace(&WorkspaceRecord::default()), [0xa0]);
/// ```
pub fn encode_workspace(record: &WorkspaceRecord) -> Vec<u8> {
    let mut fields = Vec::new();
    if let Some(head) = record.head {
        fields.push((0, id_value(head)));
    }
    if let Some(user) = &record.owner {
        fields.push((1, Value::Text(user.clone())));
    }
    if let Some(base) = record.base {
        fields.push((2, id_value(base)));
    }
    if let Some(made) = record.made {
        fields.push((3, Value::int(made)));
    }
    if let Some(moved) = record.moved {
        fields.push((4, Value::int(moved)));
    }
    if let Some(onto) = &record.onto {
        fields.push((5, Value::Text(onto.as_str().to_owned())));
    }
    if let Some(bubble) = &record.bubble {
        fields.push((6, Value::Bytes(bubble.as_bytes().to_vec())));
    }
    if let Some(expires) = record.expires {
        fields.push((7, Value::int(expires)));
    }
    encode(&Value::Map(fields))
}

/// The workspace whose bytes, at `key`, are `bytes`: the reverse of [`encode_workspace`].
///
/// # Errors
///
/// A [`StateError`] naming `key` if `bytes` are not exactly what [`encode_workspace`]
/// writes.
pub fn decode_workspace(key: &[u8], bytes: &[u8]) -> Result<WorkspaceRecord, StateError> {
    let mut fields = Fields::decode(key, bytes)?;
    let head = fields.id(0)?;
    let owner = fields.text(1)?;
    let base = fields.id(2)?;
    let made = fields.optional_millis(3)?;
    let moved = fields.optional_millis(4)?;
    let onto = fields.reference(5)?;
    let bubble = fields.bubble(6)?;
    let expires = fields.optional_millis(7)?;
    fields.finish()?;
    Ok(WorkspaceRecord {
        head,
        owner,
        base,
        made,
        moved,
        onto,
        bubble,
        expires,
    })
}

/// The bytes of a workspace whose head is `head`, and nothing more: the map `{0: id}`, with
/// the 32 bytes of the id, or the empty map when there is no head. What a workspace made
/// before owners were kept holds.
///
/// ```
/// use urd_engine::state::encode_head;
///
/// assert_eq!(encode_head(None), [0xa0]);
/// ```
pub fn encode_head(head: Option<ChangesetId>) -> Vec<u8> {
    encode_workspace(&WorkspaceRecord {
        head,
        ..WorkspaceRecord::default()
    })
}

/// The head of a workspace, from the bytes of its value: its head, whatever else it holds.
///
/// # Errors
///
/// A [`StateError`] naming `key` if `bytes` are not exactly what [`encode_workspace`]
/// writes.
pub fn decode_head(key: &[u8], bytes: &[u8]) -> Result<Option<ChangesetId>, StateError> {
    decode_workspace(key, bytes).map(|record| record.head)
}

/// Why a workspace was dropped.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DropCause {
    /// Someone deleted it.
    Deleted,
    /// The expiry someone set passed.
    Expired,
}

/// A workspace dropped, under the key [`dropped_key`]: what it was, and what became of its
/// bubble.
///
/// Its bytes are the map `{0: workspace, 1: dropped, 2: cause, 3: removed}`: the record
/// of the workspace as it was ([`encode_workspace`]'s map, nested); the time of the drop,
/// in milliseconds since the Unix epoch; the cause, `0` for [`DropCause::Deleted`] and `1`
/// for [`DropCause::Expired`]; the time its bubble was removed from the trash, left out
/// while it is there.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct DroppedWorkspace {
    /// The workspace as it was when it was dropped, its bubble and its head included.
    pub record: WorkspaceRecord,
    /// When it was dropped, in milliseconds since the Unix epoch.
    pub dropped: i64,
    /// Why.
    pub cause: DropCause,
    /// When its bubble was removed from the trash: `None` while the workspace can still be
    /// brought back.
    pub removed: Option<i64>,
}

/// The bytes of `dropped`: see [`DroppedWorkspace`].
pub fn encode_dropped(dropped: &DroppedWorkspace) -> Vec<u8> {
    let record = cbor::decode(&encode_workspace(&dropped.record)).unwrap_or(Value::Map(Vec::new()));
    let cause = match dropped.cause {
        DropCause::Deleted => 0,
        DropCause::Expired => 1,
    };
    let mut fields = vec![
        (0, record),
        (1, Value::int(dropped.dropped)),
        (2, Value::Unsigned(cause)),
    ];
    if let Some(removed) = dropped.removed {
        fields.push((3, Value::int(removed)));
    }
    encode(&Value::Map(fields))
}

/// The workspace dropped whose bytes, at `key`, are `bytes`: the reverse of
/// [`encode_dropped`].
///
/// # Errors
///
/// A [`StateError`] naming `key` if `bytes` are not exactly what [`encode_dropped`]
/// writes.
pub fn decode_dropped(key: &[u8], bytes: &[u8]) -> Result<DroppedWorkspace, StateError> {
    let mut fields = Fields::decode(key, bytes)?;
    let record = match fields.take(0) {
        Some(value @ Value::Map(_)) => decode_workspace(key, &encode(&value))?,
        Some(_) => return Err(fields.error(StateProblem::Malformed(0))),
        None => return Err(fields.error(StateProblem::MissingField(0))),
    };
    let dropped = fields.millis(1)?;
    let cause = match fields.unsigned(2)? {
        0 => DropCause::Deleted,
        1 => DropCause::Expired,
        _ => return Err(fields.error(StateProblem::Malformed(2))),
    };
    let removed = fields.optional_millis(3)?;
    fields.finish()?;
    Ok(DroppedWorkspace {
        record,
        dropped,
        cause,
        removed,
    })
}

/// One move of the head of a workspace: an entry of its log.
///
/// Its bytes are the map `{0: before, 1: after, 2: time, 3: cause, 4: by, 5: previous, 6:
/// restored, 7: how}`: the heads before and after the move, each the 32 bytes of an id and
/// left out when there was none; the time of the move, in milliseconds since the Unix epoch
/// (an integer, negative before it); the cause, `0` for [`Cause::Made`], `1` for
/// [`Cause::Created`], [`Cause::Amended`] and [`Cause::Synced`], `2` for
/// [`Cause::Restored`] and [`Cause::Undone`], `3` for [`Cause::Deleted`], `4` for
/// [`Cause::Landed`] and `5` for [`Cause::Retargeted`]; who moved it, a text, left out when
/// the engine acted for no one; the version of the workspace before the move, left out when
/// there was none; for a restore or an undo, the version whose head it restored; and how
/// the move did what its cause says, `1` for an amend among creations and for an undo among
/// restores, `2` for a sync among creations, left out otherwise. A move written before
/// owners were kept has none of the keys from 4; one written before amends and undos has no
/// key 7, and reads as a creation or a restore.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Move {
    /// The head before the move.
    pub before: Option<ChangesetId>,
    /// The head after the move.
    pub after: Option<ChangesetId>,
    /// When it moved, in milliseconds since the Unix epoch, as the clock of the engine
    /// said. Clocks jump: the times of a log need not grow.
    pub millis: i64,
    /// Why it moved.
    pub cause: Cause,
    /// Who moved it: the user the engine acted for, if any.
    pub by: Option<String>,
    /// The version of the workspace before the move: the key of the entry before it in its
    /// log. `None` for the first entry of a workspace, and for an entry written before the
    /// versions were kept.
    pub previous: Option<u64>,
}

/// Why the head of a workspace moved.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Cause {
    /// The workspace was made: at the head after, or with no head, as the workspace a
    /// repository starts with. There is no head before.
    Made,
    /// Changesets were created on it: the head after is the last of them.
    Created,
    /// Its head was put back to that of an entry of its log.
    Restored {
        /// The version of the entry whose head it is.
        version: u64,
    },
    /// The workspace was deleted: there is no head after. Its changesets stay.
    Deleted,
    /// Its stack landed on a ref: the head after is the last changeset the land made, and
    /// the workspace's base. The entry of the ref's log of the same transaction says what
    /// landed.
    Landed,
    /// A changeset of its stack was amended ([`RepoApi::amend`](crate::RepoApi::amend)): a
    /// new version of it made, and those above it rebased onto it; the head after is the
    /// new version, or the last changeset rebased.
    Amended,
    /// Its head was put back to that of the version before the last move of its log: that
    /// move undone, by a restore of the version it moved from.
    Undone {
        /// The version of the entry whose head it is.
        version: u64,
    },
    /// Its stack was rebased onto a newer base ([`RepoApi::sync`](crate::RepoApi::sync)):
    /// the head after is the last changeset rebased, or the base itself for a workspace of
    /// no changesets of its own.
    Synced,
    /// The ref its work goes onto was set
    /// ([`RepoApi::set_workspace_onto`](crate::RepoApi::set_workspace_onto)), or its expiry
    /// ([`RepoApi::set_workspace_expiry`](crate::RepoApi::set_workspace_expiry)): the head
    /// after is the head before, which did not move; the workspace's record holds the ref
    /// and the expiry.
    Retargeted,
}

impl Cause {
    const fn code(self) -> u64 {
        match self {
            Self::Made => 0,
            Self::Created | Self::Amended | Self::Synced => 1,
            Self::Restored { .. } | Self::Undone { .. } => 2,
            Self::Deleted => 3,
            Self::Landed => 4,
            Self::Retargeted => 5,
        }
    }

    /// The key 7 of the entry: how a creation or a restore moved the head, when it was not
    /// the plain one.
    const fn how(self) -> Option<u64> {
        match self {
            Self::Amended | Self::Undone { .. } => Some(HOW_OTHER),
            Self::Synced => Some(HOW_SYNCED),
            Self::Made
            | Self::Created
            | Self::Restored { .. }
            | Self::Deleted
            | Self::Landed
            | Self::Retargeted => None,
        }
    }

    /// The version a restore or an undo put the head back to.
    pub const fn restored(self) -> Option<u64> {
        match self {
            Self::Restored { version } | Self::Undone { version } => Some(version),
            Self::Made
            | Self::Created
            | Self::Deleted
            | Self::Landed
            | Self::Amended
            | Self::Synced
            | Self::Retargeted => None,
        }
    }
}

/// The value of key 7 of an entry of a workspace's log: an amend, among creations; an
/// undo, among restores.
const HOW_OTHER: u64 = 1;

/// The value of key 7 of an entry of a workspace's log: a sync, among creations.
const HOW_SYNCED: u64 = 2;

impl Move {
    /// The bytes of the move.
    pub fn encode(&self) -> Vec<u8> {
        let mut fields = Vec::new();
        if let Some(before) = self.before {
            fields.push((0, id_value(before)));
        }
        if let Some(after) = self.after {
            fields.push((1, id_value(after)));
        }
        fields.push((2, Value::int(self.millis)));
        fields.push((3, Value::Unsigned(self.cause.code())));
        if let Some(by) = &self.by {
            fields.push((4, Value::Text(by.clone())));
        }
        if let Some(previous) = self.previous {
            fields.push((5, Value::Unsigned(previous)));
        }
        if let Some(version) = self.cause.restored() {
            fields.push((6, Value::Unsigned(version)));
        }
        if let Some(how) = self.cause.how() {
            fields.push((7, Value::Unsigned(how)));
        }
        encode(&Value::Map(fields))
    }

    /// The move whose bytes are `bytes`, at `key`: the reverse of [`encode`](Self::encode).
    ///
    /// A move that made the workspace has no head before; one of created changesets, or of
    /// an amend, has a head after; a deletion has none after; a setting of the ref has the
    /// same head before and after; a restore or an undo, and only they, name the version
    /// they restored; key 7 is only of an amend, a sync or an undo.
    ///
    /// # Errors
    ///
    /// A [`StateError`] naming `key` if `bytes` are not exactly what
    /// [`encode`](Self::encode) writes for a move.
    pub fn decode(key: &[u8], bytes: &[u8]) -> Result<Self, StateError> {
        let mut fields = Fields::decode(key, bytes)?;
        let before = fields.id(0)?;
        let after = fields.id(1)?;
        let millis = fields.millis(2)?;
        let code = fields.unsigned(3)?;
        let by = fields.text(4)?;
        let previous = fields.optional_unsigned(5)?;
        let restored = fields.optional_unsigned(6)?;
        let how = fields.optional_unsigned(7)?;
        fields.finish()?;
        let cause = match (code, restored, how) {
            (0, None, None) => Cause::Made,
            (1, None, None) => Cause::Created,
            (1, None, Some(HOW_OTHER)) => Cause::Amended,
            (1, None, Some(HOW_SYNCED)) => Cause::Synced,
            (2, Some(version), None) => Cause::Restored { version },
            (2, Some(version), Some(HOW_OTHER)) => Cause::Undone { version },
            (3, None, None) => Cause::Deleted,
            (4, None, None) => Cause::Landed,
            (5, None, None) => Cause::Retargeted,
            (0..=5, _, _) => return Err(fields.error(StateProblem::Inconsistent)),
            (code, _, _) => return Err(fields.error(StateProblem::UnknownCause(code))),
        };
        let consistent = match cause {
            Cause::Made => before.is_none(),
            Cause::Created | Cause::Landed | Cause::Amended | Cause::Synced => after.is_some(),
            Cause::Restored { .. } | Cause::Undone { .. } => true,
            Cause::Deleted => after.is_none(),
            Cause::Retargeted => before == after,
        };
        if !consistent {
            return Err(fields.error(StateProblem::Inconsistent));
        }
        Ok(Self {
            before,
            after,
            millis,
            cause,
            by,
            previous,
        })
    }
}

/// The bytes of `regions`, every region of a repository.
///
/// They are the map `{0: regions}`, the regions an array in the order of their ids, each
/// the map `{0: id, 1: folder, 2: readers, 3: writers, 4: state}`: the id and the folder,
/// texts; the readers and the writers, arrays of texts in increasing order, each left out
/// when empty; the state, 1 for a region copying the history of its folder, left out for an
/// active one. The map of no region is `{}`.
///
/// ```
/// use urd_engine::RegionMap;
/// use urd_engine::state::encode_regions;
///
/// assert_eq!(encode_regions(&RegionMap::new()), [0xa0]);
/// ```
pub fn encode_regions(regions: &RegionMap) -> Vec<u8> {
    let regions: Vec<Value> = regions.regions().into_iter().map(region_value).collect();
    let mut fields = Vec::new();
    if !regions.is_empty() {
        fields.push((0, Value::Array(regions)));
    }
    encode(&Value::Map(fields))
}

/// The regions whose bytes, at `key`, are `bytes`: the reverse of [`encode_regions`].
///
/// # Errors
///
/// A [`StateError`] naming `key` if `bytes` are not exactly what [`encode_regions`] writes:
/// an id, a folder or a user that breaks its rules, regions out of the order of their ids,
/// two over one folder, a writer that is not a reader, or users out of order.
pub fn decode_regions(key: &[u8], bytes: &[u8]) -> Result<RegionMap, StateError> {
    let mut fields = Fields::decode(key, bytes)?;
    let values = match fields.take(0) {
        None => Vec::new(),
        Some(Value::Array(values)) if !values.is_empty() => values,
        Some(Value::Array(_)) => return Err(fields.error(StateProblem::NotCanonical)),
        Some(_) => return Err(fields.error(StateProblem::Malformed(0))),
    };
    fields.finish()?;
    let mut map = RegionMap::new();
    let mut last: Option<RegionId> = None;
    for value in values {
        let region = decode_region(key, value)?;
        if last.as_ref().is_some_and(|last| *last >= region.id) || map.at(&region.folder).is_some()
        {
            return Err(fields.error(StateProblem::NotCanonical));
        }
        last = Some(region.id.clone());
        map = map.with(region);
    }
    Ok(map)
}

/// The value of `region`: the map `{0: id, 1: folder, 2: readers, 3: writers, 4: state}`.
fn region_value(region: &Region) -> Value {
    let users =
        |users: &BTreeSet<String>| Value::Array(users.iter().cloned().map(Value::Text).collect());
    let mut fields = vec![
        (0, Value::Text(region.id.as_str().to_owned())),
        (1, Value::Text(region.folder.as_str().to_owned())),
    ];
    if !region.readers.is_empty() {
        fields.push((2, users(&region.readers)));
    }
    if !region.writers.is_empty() {
        fields.push((3, users(&region.writers)));
    }
    if region.state.is_copying() {
        fields.push((4, Value::Unsigned(COPYING)));
    }
    Value::Map(fields)
}

/// The value of the field of the state of a region that is copying the history of its
/// folder; an active region leaves the field out.
const COPYING: u64 = 1;

/// The region whose value, in the value at `key`, is `value`: the reverse of
/// [`region_value`], with every writer among the readers.
fn decode_region(key: &[u8], value: Value) -> Result<Region, StateError> {
    let error = |problem| StateError {
        key: key.to_vec(),
        problem,
    };
    let Value::Map(fields) = value else {
        return Err(error(StateProblem::NotAMap));
    };
    let mut fields = Fields {
        key,
        fields: fields.into_iter().peekable(),
    };
    let id = fields
        .text(0)?
        .ok_or_else(|| fields.error(StateProblem::MissingField(0)))?;
    let id = RegionId::new(&id).map_err(|_| fields.error(StateProblem::Malformed(0)))?;
    let folder = fields
        .text(1)?
        .ok_or_else(|| fields.error(StateProblem::MissingField(1)))?;
    let folder = RepoPath::new(&folder).map_err(|_| fields.error(StateProblem::Malformed(1)))?;
    let readers = fields.users(2)?;
    let writers = fields.users(3)?;
    let state = match fields.optional_unsigned(4)? {
        None => RegionState::Active,
        Some(COPYING) => RegionState::Copying(CopyProgress::default()),
        Some(_) => return Err(fields.error(StateProblem::Malformed(4))),
    };
    fields.finish()?;
    if !writers.is_subset(&readers) {
        return Err(fields.error(StateProblem::NotCanonical));
    }
    Ok(Region {
        id,
        folder,
        readers,
        writers,
        state,
    })
}

/// The bytes of `change`, an entry of the log of the regions; its sequence is its key's.
///
/// They are the map `{0: time, 1: by, 2: region, 3: before, 4: after}`: the time of the
/// change, in milliseconds since the Unix epoch; who made it, a text, left out when the
/// engine acted for no one; the region's id, a text; the region before and after, each as
/// [`encode_regions`] writes a region, the first left out when the change made the region,
/// the second when it removed it.
pub fn encode_region_change(change: &RegionChange) -> Vec<u8> {
    let mut fields = vec![(0, Value::int(change.millis))];
    if let Some(by) = &change.by {
        fields.push((1, Value::Text(by.clone())));
    }
    fields.push((2, Value::Text(change.region.as_str().to_owned())));
    if let Some(before) = &change.before {
        fields.push((3, region_value(before)));
    }
    if let Some(after) = &change.after {
        fields.push((4, region_value(after)));
    }
    encode(&Value::Map(fields))
}

/// The change whose bytes, at `key`, are `bytes`, with `sequence` as its sequence: the
/// reverse of [`encode_region_change`].
///
/// # Errors
///
/// A [`StateError`] naming `key` if `bytes` are not exactly what [`encode_region_change`]
/// writes, with a region before or after, each of the id of the change.
pub fn decode_region_change(
    key: &[u8],
    sequence: u64,
    bytes: &[u8],
) -> Result<RegionChange, StateError> {
    let mut fields = Fields::decode(key, bytes)?;
    let millis = fields.millis(0)?;
    let by = fields.text(1)?;
    let region = fields
        .text(2)?
        .ok_or_else(|| fields.error(StateProblem::MissingField(2)))?;
    let region = RegionId::new(&region).map_err(|_| fields.error(StateProblem::Malformed(2)))?;
    let before = fields
        .take(3)
        .map(|value| decode_region(key, value))
        .transpose()?;
    let after = fields
        .take(4)
        .map(|value| decode_region(key, value))
        .transpose()?;
    fields.finish()?;
    let of_region = |found: &Option<Region>| found.as_ref().is_none_or(|found| found.id == region);
    if (before.is_none() && after.is_none()) || !of_region(&before) || !of_region(&after) {
        return Err(fields.error(StateProblem::Inconsistent));
    }
    Ok(RegionChange {
        sequence,
        millis,
        by,
        region,
        before,
        after,
    })
}

/// The key of the copy of the history of the folder of `region`: [`REGION_COPY_PREFIX`],
/// then its id.
pub fn region_copy_key(region: &RegionId) -> Vec<u8> {
    [REGION_COPY_PREFIX, region.as_str().as_bytes()].concat()
}

/// The key that withdraws the public copy of `content`: [`WITHDRAWN_PREFIX`], then the 32
/// bytes of its id.
pub fn withdrawn_key(content: ContentId) -> Vec<u8> {
    [WITHDRAWN_PREFIX, content.hash().as_bytes()].concat()
}

/// The value of a key that withdraws a public copy for a redaction: empty, which no region's
/// id is.
pub const REDACTED_VALUE: &[u8] = b"";

/// What withdrew a public copy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WithdrawnBy {
    /// The copy of the history of a region's folder: withdrawn from the moment the region
    /// is active.
    Region(RegionId),
    /// The redaction of an attachment ([`REDACTED_VALUE`]): withdrawn at once, whatever the
    /// regions.
    Redaction,
}

/// What wrote the key `key` that withdraws a public copy, from its value `bytes`: the id of
/// a region, in ASCII, or [`REDACTED_VALUE`].
///
/// # Errors
///
/// A [`StateError`] naming `key` if `bytes` are neither.
pub fn decode_withdrawn(key: &[u8], bytes: &[u8]) -> Result<WithdrawnBy, StateError> {
    if bytes == REDACTED_VALUE {
        return Ok(WithdrawnBy::Redaction);
    }
    std::str::from_utf8(bytes)
        .ok()
        .and_then(|id| RegionId::new(id).ok())
        .map(WithdrawnBy::Region)
        .ok_or_else(|| StateError {
            key: key.to_vec(),
            problem: StateProblem::NotCanonical,
        })
}

/// The prefix of the keys of the attestations of `subject`: [`ATTESTATION_PREFIX`], `c` for
/// a change or `t` for a tree, then the 32 bytes of its id.
pub fn attestation_prefix(subject: &Subject) -> Vec<u8> {
    let (tag, hash) = match subject {
        Subject::Change(patch) => (b'c', patch.hash()),
        Subject::Tree(tree) => (b't', tree.hash()),
    };
    [ATTESTATION_PREFIX, &[tag], hash.as_bytes()].concat()
}

/// The key of the attestation of `subject` of the kind `kind` by `user`, made by `agent`
/// for them if given: the prefix of the subject ([`attestation_prefix`]), the kind, the
/// byte 0, then the user; for an agent's, the byte 0 and its model, then the byte 0 and its
/// id if it has one. Its program is not part of it.
pub fn attestation_key(
    subject: &Subject,
    kind: &AttestationKind,
    user: &str,
    agent: Option<&Agent>,
) -> Vec<u8> {
    let mut key = [
        &attestation_prefix(subject)[..],
        kind.as_str().as_bytes(),
        &[NAME_END],
        user.as_bytes(),
    ]
    .concat();
    if let Some(agent) = agent {
        key.push(NAME_END);
        key.extend_from_slice(agent.model.as_str().as_bytes());
        if let Some(id) = &agent.id {
            key.push(NAME_END);
            key.extend_from_slice(id.as_str().as_bytes());
        }
    }
    key
}

/// The bytes of `attestation`, the value of its key and of an entry of the log.
///
/// They are the map `{0: about, 1: subject, 2: kind, 3: by, 4: made, 5: expires, 6: note,
/// 7: revoked by, 8: revoked at, 9: writer, 10: model, 11: agent's id, 12: program}`: what
/// the subject is, `0` a change or `1` a
/// tree; its 32 bytes, the patch id or the tree's id; the kind and the author, texts; the
/// times, in milliseconds since the Unix epoch, the expiry left out when there is none; the
/// note, a text left out when there is none; who revoked it and when, both left out while it
/// is not revoked; `true` if its author wrote the repository, left out if not, as in the
/// values written before it was recorded; the agent that made it, texts, all left out for
/// the author as a person, as in the values written before agents, and its id and its
/// program each left out when it gave none.
pub fn encode_attestation(attestation: &Attestation) -> Vec<u8> {
    let (about, hash) = match attestation.subject {
        Subject::Change(patch) => (CHANGE, patch.hash()),
        Subject::Tree(tree) => (TREE, tree.hash()),
    };
    let mut fields = vec![
        (0, Value::Unsigned(about)),
        (1, Value::Bytes(hash.as_bytes().to_vec())),
        (2, Value::Text(attestation.kind.as_str().to_owned())),
        (3, Value::Text(attestation.by.clone())),
        (4, Value::int(attestation.made)),
    ];
    if let Some(expires) = attestation.expires {
        fields.push((5, Value::int(expires)));
    }
    if let Some(note) = &attestation.note {
        fields.push((6, Value::Text(note.clone())));
    }
    if let Some(revoked) = &attestation.revoked {
        fields.push((7, Value::Text(revoked.by.clone())));
        fields.push((8, Value::int(revoked.millis)));
    }
    if attestation.writer {
        fields.push((9, Value::Bool(true)));
    }
    if let Some(agent) = &attestation.agent {
        fields.push((10, Value::Text(agent.model.as_str().to_owned())));
        if let Some(id) = &agent.id {
            fields.push((11, Value::Text(id.as_str().to_owned())));
        }
        if let Some(program) = &agent.program {
            fields.push((12, Value::Text(program.as_str().to_owned())));
        }
    }
    encode(&Value::Map(fields))
}

/// The agent of an attestation, from the fields 10 to 12 `fields` reads: none if none is
/// there.
fn decode_agent(fields: &mut Fields<'_>) -> Result<Option<Agent>, StateError> {
    let model = fields.text(10)?;
    let id = fields.text(11)?;
    let program = fields.text(12)?;
    let Some(model) = model else {
        return match (id, program) {
            (None, None) => Ok(None),
            _ => Err(fields.error(StateProblem::Inconsistent)),
        };
    };
    let model = Model::new(&model).map_err(|_| fields.error(StateProblem::Malformed(10)))?;
    let id = id
        .map(|id| AgentId::new(&id).map_err(|_| fields.error(StateProblem::Malformed(11))))
        .transpose()?;
    let program = program
        .map(|text| AgentProgram::new(&text).map_err(|_| fields.error(StateProblem::Malformed(12))))
        .transpose()?;
    Ok(Some(Agent { model, id, program }))
}

/// The value of the field of an attestation's subject that says it is a change.
const CHANGE: u64 = 0;

/// The value of the field of an attestation's subject that says it is a tree.
const TREE: u64 = 1;

/// The attestation whose bytes, at `key`, are `bytes`: the reverse of
/// [`encode_attestation`].
///
/// # Errors
///
/// A [`StateError`] naming `key` if `bytes` are not exactly what [`encode_attestation`]
/// writes: a kind or a user that breaks its rules, an empty note, a revocation without its
/// time or its author.
pub fn decode_attestation(key: &[u8], bytes: &[u8]) -> Result<Attestation, StateError> {
    let mut fields = Fields::decode(key, bytes)?;
    let about = fields.unsigned(0)?;
    let hash = fields
        .hash(1)?
        .ok_or_else(|| fields.error(StateProblem::MissingField(1)))?;
    let subject = match about {
        CHANGE => Subject::Change(PatchId::from_hash(hash)),
        TREE => Subject::Tree(TreeId::from_hash(hash)),
        _ => return Err(fields.error(StateProblem::Malformed(0))),
    };
    let kind = fields
        .text(2)?
        .ok_or_else(|| fields.error(StateProblem::MissingField(2)))?;
    let kind = AttestationKind::new(kind).map_err(|_| fields.error(StateProblem::Malformed(2)))?;
    let by = fields
        .text(3)?
        .ok_or_else(|| fields.error(StateProblem::MissingField(3)))?;
    if !is_user_name(&by) {
        return Err(fields.error(StateProblem::Malformed(3)));
    }
    let made = fields.millis(4)?;
    let expires = fields.optional_millis(5)?;
    let note = fields.text(6)?;
    if note.as_deref() == Some("") {
        return Err(fields.error(StateProblem::NotCanonical));
    }
    let revoked_by = fields.text(7)?;
    let revoked_at = fields.optional_millis(8)?;
    let writer = match fields.take(9) {
        None => false,
        Some(Value::Bool(true)) => true,
        // Not a writer's is written by leaving the field out.
        Some(Value::Bool(false)) => return Err(fields.error(StateProblem::NotCanonical)),
        Some(_) => return Err(fields.error(StateProblem::Malformed(9))),
    };
    let agent = decode_agent(&mut fields)?;
    fields.finish()?;
    let revoked = match (revoked_by, revoked_at) {
        (None, None) => None,
        (Some(by), Some(millis)) if is_user_name(&by) => Some(Revoked { by, millis }),
        (Some(_), Some(_)) => return Err(fields.error(StateProblem::Malformed(7))),
        _ => return Err(fields.error(StateProblem::Inconsistent)),
    };
    Ok(Attestation {
        subject,
        kind,
        by,
        made,
        expires,
        note,
        revoked,
        writer,
        agent,
    })
}

/// The bytes of `subject` in the keys of attachments: `r` for the repository; `w`, the
/// workspace's name and the byte 0 for a workspace; `c` and the 16 bytes of the change id
/// for a change. No subject's bytes start another's.
pub fn attach_subject_bytes(subject: &AttachSubject) -> Vec<u8> {
    match subject {
        AttachSubject::Repo => vec![b'r'],
        AttachSubject::Workspace(name) => [b"w", name.as_str().as_bytes(), &[NAME_END]].concat(),
        AttachSubject::Change(change) => [&b"c"[..], change.as_bytes()].concat(),
    }
}

/// The prefix of the keys of the attachments of `subject`, and of those of the kind `kind`
/// alone if given: [`ATTACHMENT_PREFIX`], the subject's bytes ([`attach_subject_bytes`]),
/// then the kind and the byte 0.
pub fn attachment_prefix(subject: &AttachSubject, kind: Option<&AttachmentKind>) -> Vec<u8> {
    let mut prefix = [ATTACHMENT_PREFIX, &attach_subject_bytes(subject)].concat();
    if let Some(kind) = kind {
        prefix.extend_from_slice(kind.as_str().as_bytes());
        prefix.push(NAME_END);
    }
    prefix
}

/// The key of the attachment of `subject` of the kind `kind` named `name`: the prefix of
/// its subject and kind ([`attachment_prefix`]), then the name.
pub fn attachment_key(
    subject: &AttachSubject,
    kind: &AttachmentKind,
    name: &AttachmentName,
) -> Vec<u8> {
    [
        &attachment_prefix(subject, Some(kind))[..],
        name.as_str().as_bytes(),
    ]
    .concat()
}

/// The key of the count of the attachments of `subject`: [`ATTACHMENT_COUNT_PREFIX`], then
/// the subject's bytes.
pub fn attachment_count_key(subject: &AttachSubject) -> Vec<u8> {
    [ATTACHMENT_COUNT_PREFIX, &attach_subject_bytes(subject)].concat()
}

/// The key of the count of the attachments whose contents are `content`:
/// [`ATTACHMENT_USE_PREFIX`], then the 32 bytes of its id.
pub fn attachment_use_key(content: ContentId) -> Vec<u8> {
    [ATTACHMENT_USE_PREFIX, content.hash().as_bytes()].concat()
}

/// The prefix of the keys that note the entries of the log that name the attachment of
/// `subject` of the kind `kind` named `name`: [`ATTACHMENT_HISTORY_PREFIX`], the subject's
/// bytes, the kind, the byte 0, the name, the byte 0. The revision of the entry follows.
pub fn attachment_history_prefix(
    subject: &AttachSubject,
    kind: &AttachmentKind,
    name: &AttachmentName,
) -> Vec<u8> {
    [
        ATTACHMENT_HISTORY_PREFIX,
        &attach_subject_bytes(subject),
        kind.as_str().as_bytes(),
        &[NAME_END],
        name.as_str().as_bytes(),
        &[NAME_END],
    ]
    .concat()
}

/// The bytes of a note of an entry of the log ([`attachment_history_prefix`]): the place
/// of the version the entry made in the history of the attachment, the map `{0: place}`;
/// empty for an entry with no version there (a workspace deleted, which takes the history
/// with it, or a redaction of an attachment with no history).
pub fn encode_attachment_note(place: Option<u64>) -> Vec<u8> {
    match place {
        None => Vec::new(),
        Some(place) => encode(&Value::Map(vec![(0, Value::Unsigned(place))])),
    }
}

/// The place a note at `key` holds: the reverse of [`encode_attachment_note`].
///
/// # Errors
///
/// A [`StateError`] naming `key` if `bytes` are not what [`encode_attachment_note`]
/// writes: a place is never 0.
pub fn decode_attachment_note(key: &[u8], bytes: &[u8]) -> Result<Option<u64>, StateError> {
    if bytes.is_empty() {
        return Ok(None);
    }
    let mut fields = Fields::decode(key, bytes)?;
    let place = fields.unsigned(0)?;
    fields.finish()?;
    if place == 0 {
        return Err(fields.error(StateProblem::Malformed(0)));
    }
    Ok(Some(place))
}

/// The key of the generation of the history of the attachments of the workspace `name`:
/// [`ATTACHMENT_GENERATION_PREFIX`], then the name.
pub fn attachment_generation_key(name: &WorkspaceName) -> Vec<u8> {
    [ATTACHMENT_GENERATION_PREFIX, name.as_str().as_bytes()].concat()
}

/// The bytes of a generation: the map `{0: generation}`, a revision, never 0.
pub fn encode_attachment_generation(generation: u64) -> Vec<u8> {
    encode(&Value::Map(vec![(0, Value::Unsigned(generation))]))
}

/// The generation whose bytes, at `key`, are `bytes`: the reverse of
/// [`encode_attachment_generation`].
///
/// # Errors
///
/// A [`StateError`] naming `key` if `bytes` are not what [`encode_attachment_generation`]
/// writes.
pub fn decode_attachment_generation(key: &[u8], bytes: &[u8]) -> Result<u64, StateError> {
    let mut fields = Fields::decode(key, bytes)?;
    let generation = fields.unsigned(0)?;
    fields.finish()?;
    if generation == 0 {
        return Err(fields.error(StateProblem::Malformed(0)));
    }
    Ok(generation)
}

/// The prefix of the keys of the versions of the attachment of `subject` of the kind `kind`
/// named `name`, of the generation `generation`: [`ATTACHMENT_VERSION_PREFIX`], the
/// subject's bytes ([`attach_subject_bytes`]), the generation in 8 bytes, big-endian, the
/// kind, the byte 0, the name, the byte 0. The generation of a workspace's attachments is
/// that of its key ([`attachment_generation_key`]); the repository and a change have one,
/// 0. Each version's place follows ([`attachment_version_prefix`]), then its revision.
pub fn attachment_versions_prefix(
    subject: &AttachSubject,
    generation: u64,
    kind: &AttachmentKind,
    name: &AttachmentName,
) -> Vec<u8> {
    [
        ATTACHMENT_VERSION_PREFIX,
        &attach_subject_bytes(subject),
        &generation.to_be_bytes(),
        kind.as_str().as_bytes(),
        &[NAME_END],
        name.as_str().as_bytes(),
        &[NAME_END],
    ]
    .concat()
}

/// The prefix of the versions of the workspace `name`'s attachments of every generation:
/// [`ATTACHMENT_VERSION_PREFIX`] and the workspace's bytes; the generation follows.
pub fn workspace_versions_prefix(name: &WorkspaceName) -> Vec<u8> {
    [
        ATTACHMENT_VERSION_PREFIX,
        &attach_subject_bytes(&AttachSubject::Workspace(name.clone())),
    ]
    .concat()
}

/// The prefix to which the version of place `place` of an attachment whose versions start
/// with `versions` ([`attachment_versions_prefix`]) is appended: `versions`, then the
/// complement of the place in 8 bytes, big-endian, so that the newest sorts first.
pub fn attachment_version_prefix(versions: &[u8], place: u64) -> Vec<u8> {
    [versions, &(!place).to_be_bytes()].concat()
}

/// The place and the revision a key of a version under `versions` says; `None` if it is not
/// such a key.
pub fn attachment_version_of(versions: &[u8], key: &[u8]) -> Option<(u64, u64)> {
    let rest = key.strip_prefix(versions)?;
    let place = <[u8; 8]>::try_from(rest.get(..8)?).ok()?;
    let version = <[u8; 8]>::try_from(rest.get(8..)?).ok()?;
    Some((!u64::from_be_bytes(place), u64::from_be_bytes(version)))
}

/// The bytes of `version`, a version of an attachment; its number is that of its key.
///
/// They are the map `{0: action, 1: by, 2: time, 3: contents, 4: size, 5: redacted by, 6:
/// redacted at, 7: reason}`: what was done, as [`encode_attachment_entry`] writes it; who,
/// a text; when, in milliseconds since the Unix epoch; the 32 bytes of the contents' id and
/// their length, left out for none; who redacted it, when and why, left out until then.
pub fn encode_attachment_version(version: &AttachmentVersion) -> Vec<u8> {
    let mut fields = vec![
        (0, Value::Unsigned(action_code(version.action))),
        (1, Value::Text(version.by.clone())),
        (2, Value::int(version.millis)),
    ];
    if let Some(content) = version.content {
        fields.push((3, Value::Bytes(content.hash().as_bytes().to_vec())));
    }
    if let Some(size) = version.size {
        fields.push((4, Value::Unsigned(size)));
    }
    if let Some(redaction) = &version.redaction {
        fields.push((5, Value::Text(redaction.by.clone())));
        fields.push((6, Value::int(redaction.millis)));
        fields.push((7, Value::Text(redaction.reason.clone())));
    }
    encode(&Value::Map(fields))
}

/// The version of an attachment whose bytes, at `key` under `versions`, are `bytes`, and
/// its place: the reverse of [`encode_attachment_version`].
///
/// # Errors
///
/// A [`StateError`] naming `key` if `key` is not a key of a version under `versions`, or
/// if `bytes` are not exactly what [`encode_attachment_version`] writes: contents with
/// their size and no redaction, or a redaction with neither.
pub fn decode_attachment_version(
    versions: &[u8],
    key: &[u8],
    bytes: &[u8],
) -> Result<(u64, AttachmentVersion), StateError> {
    let mut fields = Fields::decode(key, bytes)?;
    let (place, number) = attachment_version_of(versions, key)
        .ok_or_else(|| fields.error(StateProblem::Inconsistent))?;
    let code = fields.unsigned(0)?;
    let action = action_of(&fields, code)?;
    let by = fields
        .text(1)?
        .filter(|by| is_user_name(by))
        .ok_or_else(|| fields.error(StateProblem::Malformed(1)))?;
    let millis = fields.millis(2)?;
    let content = fields.hash(3)?.map(ContentId::from_hash);
    let size = fields.optional_unsigned(4)?;
    let redacted_by = fields.text(5)?;
    let redacted_at = fields.optional_millis(6)?;
    let reason = fields.text(7)?;
    fields.finish()?;
    let redaction = match (redacted_by, redacted_at, reason) {
        (Some(by), Some(millis), Some(reason)) if is_user_name(&by) => {
            Some(Redaction { by, millis, reason })
        }
        (None, None, None) => None,
        _ => return Err(fields.error(StateProblem::Malformed(5))),
    };
    if content.is_some() != size.is_some() || content.is_some() == redaction.is_some() {
        return Err(fields.error(StateProblem::Inconsistent));
    }
    Ok((
        place,
        AttachmentVersion {
            version: number,
            action,
            by,
            millis,
            content,
            size,
            redaction,
        },
    ))
}

/// The action whose code is `code`, as [`action_code`] gives it.
fn action_of(fields: &Fields<'_>, code: u64) -> Result<AttachmentAction, StateError> {
    match code {
        0 => Ok(AttachmentAction::Set),
        1 => Ok(AttachmentAction::Removed),
        2 => Ok(AttachmentAction::WentWithWorkspace),
        3 => Ok(AttachmentAction::Redacted),
        code => Err(fields.error(StateProblem::UnknownCause(code))),
    }
}

/// The value of the field of a subject that says it is the repository.
const SUBJECT_REPO: u64 = 0;

/// The value of the field of a subject that says it is a workspace.
const SUBJECT_WORKSPACE: u64 = 1;

/// The value of the field of a subject that says it is a change.
const SUBJECT_CHANGE: u64 = 2;

/// The fields `n` and `n + 1` of `subject`: what it is (`0` the repository, `1` a workspace,
/// `2` a change), then its workspace's name as a text or its change id's 16 bytes, left out
/// for the repository.
fn subject_fields(n: u64, subject: &AttachSubject) -> Vec<(u64, Value)> {
    match subject {
        AttachSubject::Repo => vec![(n, Value::Unsigned(SUBJECT_REPO))],
        AttachSubject::Workspace(name) => vec![
            (n, Value::Unsigned(SUBJECT_WORKSPACE)),
            (n + 1, Value::Text(name.as_str().to_owned())),
        ],
        AttachSubject::Change(change) => vec![
            (n, Value::Unsigned(SUBJECT_CHANGE)),
            (n + 1, Value::Bytes(change.as_bytes().to_vec())),
        ],
    }
}

/// The bytes of `attachment`, the value of its key.
///
/// They are the map `{0: subject, 1: workspace or change, 2: kind, 3: name, 4: contents, 5:
/// size, 6: by, 7: time}`: the subject, `0` the repository, `1` a workspace, `2` a change,
/// then its workspace's name, a text, or its change id's 16 bytes; the kind and the
/// name, texts; the 32 bytes of the contents' id and their length; who set it, a text; when,
/// in milliseconds since the Unix epoch. Its version is that of its key.
pub fn encode_attachment(attachment: &Attachment) -> Vec<u8> {
    let mut fields = subject_fields(0, &attachment.subject);
    fields.extend([
        (2, Value::Text(attachment.kind.as_str().to_owned())),
        (3, Value::Text(attachment.name.as_str().to_owned())),
        (
            4,
            Value::Bytes(attachment.content.hash().as_bytes().to_vec()),
        ),
        (5, Value::Unsigned(attachment.size)),
        (6, Value::Text(attachment.by.clone())),
        (7, Value::int(attachment.millis)),
    ]);
    encode(&Value::Map(fields))
}

/// The attachment whose bytes, at `key`, are `bytes`, of the version `version`: the reverse
/// of [`encode_attachment`].
///
/// # Errors
///
/// A [`StateError`] naming `key` if `bytes` are not exactly what [`encode_attachment`]
/// writes, or name another attachment than the key.
pub fn decode_attachment(key: &[u8], bytes: &[u8], version: u64) -> Result<Attachment, StateError> {
    let mut fields = Fields::decode(key, bytes)?;
    let subject = fields.subject(0)?;
    let kind = fields.kind(2)?;
    let name = fields.name(3)?;
    let content = fields
        .hash(4)?
        .map(ContentId::from_hash)
        .ok_or_else(|| fields.error(StateProblem::MissingField(4)))?;
    let size = fields.unsigned(5)?;
    let by = fields
        .text(6)?
        .ok_or_else(|| fields.error(StateProblem::MissingField(6)))?;
    if !is_user_name(&by) {
        return Err(fields.error(StateProblem::Malformed(6)));
    }
    let millis = fields.millis(7)?;
    fields.finish()?;
    if attachment_key(&subject, &kind, &name) != key {
        return Err(fields.error(StateProblem::Inconsistent));
    }
    Ok(Attachment {
        subject,
        kind,
        name,
        content,
        size,
        version,
        by,
        millis,
    })
}

/// The bytes of a count of attachments: the map `{0: count}`, never written for none.
pub fn encode_attachment_count(count: u64) -> Vec<u8> {
    encode(&Value::Map(vec![(0, Value::Unsigned(count))]))
}

/// The count whose bytes, at `key`, are `bytes`: the reverse of
/// [`encode_attachment_count`].
///
/// # Errors
///
/// A [`StateError`] naming `key` if `bytes` are not exactly what
/// [`encode_attachment_count`] writes: a count of none is not written.
pub fn decode_attachment_count(key: &[u8], bytes: &[u8]) -> Result<u64, StateError> {
    let mut fields = Fields::decode(key, bytes)?;
    let count = fields.unsigned(0)?;
    fields.finish()?;
    if count == 0 {
        return Err(fields.error(StateProblem::NotCanonical));
    }
    Ok(count)
}

/// The value of the field of an entry of the log of attachments that says what was done.
fn action_code(action: AttachmentAction) -> u64 {
    match action {
        AttachmentAction::Set => 0,
        AttachmentAction::Removed => 1,
        AttachmentAction::WentWithWorkspace => 2,
        AttachmentAction::Redacted => 3,
    }
}

/// The bytes of `entry`, an entry of the log of attachments; its sequence is that of its
/// key.
///
/// They are the map `{0: action, 1: subject, 2: workspace or change, 3: by, 4: time, 5:
/// attachments}`: what was done, `0` set, `1` removed, `2` gone with its workspace, `3`
/// redacted; the subject as [`encode_attachment`] writes it; who did it, a text left out for
/// no one; when, in milliseconds since the Unix epoch; and the attachments, an array of
/// maps `{0: kind, 1: name, 2: contents, 3: redacted by, 4: redacted at, 5: reason}`, the 32
/// bytes of the contents left out once redacted, the last three left out until then.
pub fn encode_attachment_entry(entry: &AttachmentLogEntry) -> Vec<u8> {
    let mut fields = vec![(0, Value::Unsigned(action_code(entry.action)))];
    fields.extend(subject_fields(1, &entry.subject));
    if let Some(by) = &entry.by {
        fields.push((3, Value::Text(by.clone())));
    }
    fields.push((4, Value::int(entry.millis)));
    let items = entry
        .attachments
        .iter()
        .map(|item| {
            let mut fields = vec![
                (0, Value::Text(item.kind.as_str().to_owned())),
                (1, Value::Text(item.name.as_str().to_owned())),
            ];
            if let Some(content) = item.content {
                fields.push((2, Value::Bytes(content.hash().as_bytes().to_vec())));
            }
            if let Some(redaction) = &item.redaction {
                fields.push((3, Value::Text(redaction.by.clone())));
                fields.push((4, Value::int(redaction.millis)));
                fields.push((5, Value::Text(redaction.reason.clone())));
            }
            Value::Map(fields)
        })
        .collect();
    fields.push((5, Value::Array(items)));
    encode(&Value::Map(fields))
}

/// The entry of the log of attachments whose bytes, at `key`, are `bytes`, of the sequence
/// `sequence`: the reverse of [`encode_attachment_entry`].
///
/// # Errors
///
/// A [`StateError`] naming `key` if `bytes` are not exactly what
/// [`encode_attachment_entry`] writes.
pub fn decode_attachment_entry(
    key: &[u8],
    bytes: &[u8],
    sequence: u64,
) -> Result<AttachmentLogEntry, StateError> {
    let mut fields = Fields::decode(key, bytes)?;
    let code = fields.unsigned(0)?;
    let action = action_of(&fields, code)?;
    let subject = fields.subject(1)?;
    let by = fields.text(3)?;
    if by.as_deref().is_some_and(|by| !is_user_name(by)) {
        return Err(fields.error(StateProblem::Malformed(3)));
    }
    let millis = fields.millis(4)?;
    let Some(Value::Array(items)) = fields.take(5) else {
        return Err(fields.error(StateProblem::MissingField(5)));
    };
    fields.finish()?;
    let attachments = items
        .into_iter()
        .map(|item| match item {
            Value::Map(item) => decode_logged(item, sequence),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| fields.error(StateProblem::Malformed(5)))?;
    Ok(AttachmentLogEntry {
        sequence,
        action,
        subject,
        by,
        millis,
        attachments,
    })
}

/// An attachment of an entry of the log of the sequence `sequence`, the version it made,
/// from the fields of its map; `None` if they are not what [`encode_attachment_entry`]
/// writes.
fn decode_logged(fields: Vec<(u64, Value)>, sequence: u64) -> Option<LoggedAttachment> {
    let mut kind = None;
    let mut name = None;
    let mut content = None;
    let mut redacted_by = None;
    let mut redacted_at = None;
    let mut reason = None;
    let mut last = None;
    for (key, value) in fields {
        if last.is_some_and(|last| last >= key) {
            return None;
        }
        last = Some(key);
        match (key, value) {
            (0, Value::Text(text)) => kind = Some(AttachmentKind::new(text).ok()?),
            (1, Value::Text(text)) => name = Some(AttachmentName::new(text).ok()?),
            (2, Value::Bytes(bytes)) => {
                let bytes = <[u8; Hash::LEN]>::try_from(bytes).ok()?;
                content = Some(ContentId::from_hash(Hash::from_bytes(bytes)));
            }
            (3, Value::Text(user)) if is_user_name(&user) => redacted_by = Some(user),
            (4, value) => redacted_at = Some(signed(&value)?),
            (5, Value::Text(text)) => reason = Some(text),
            _ => return None,
        }
    }
    let redaction = match (redacted_by, redacted_at, reason) {
        (Some(by), Some(millis), Some(reason)) => Some(Redaction { by, millis, reason }),
        (None, None, None) => None,
        _ => return None,
    };
    Some(LoggedAttachment {
        kind: kind?,
        name: name?,
        version: sequence,
        content,
        redaction,
    })
}

/// The copy of the history of the folder of a region, while it runs: what the job has done,
/// so that it goes on from there after a restart.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CopyJob {
    /// Whether every content is copied, and the job withdraws the public copies no public
    /// path uses.
    pub withdrawing: bool,
    /// The last changeset whose files the copy put in the region, in the order of the
    /// index; `None` before the first.
    pub after: Option<ChangesetId>,
    /// The changesets whose trees the copy read.
    pub changesets: u64,
    /// The changesets the repository knew when the copy started; zero until counted.
    pub known: u64,
    /// The contents copied.
    pub copied: u64,
}

impl CopyJob {
    /// How far it is, as a region's state says it.
    pub fn progress(&self) -> CopyProgress {
        CopyProgress {
            changesets: self.changesets,
            known: self.known,
            copied: self.copied,
            withdrawing: self.withdrawing,
        }
    }

    /// Its bytes: the map `{0: withdrawing, 1: after, 2: changesets, 3: known, 4: copied}`,
    /// the first `true` or left out, the second the 32 bytes of an id or left out, each
    /// count left out when zero.
    pub fn encode(&self) -> Vec<u8> {
        let mut fields = Vec::new();
        if self.withdrawing {
            fields.push((0, Value::Bool(true)));
        }
        if let Some(after) = self.after {
            fields.push((1, id_value(after)));
        }
        for (n, count) in [(2, self.changesets), (3, self.known), (4, self.copied)] {
            if count != 0 {
                fields.push((n, Value::Unsigned(count)));
            }
        }
        encode(&Value::Map(fields))
    }

    /// The job whose bytes, at `key`, are `bytes`: the reverse of [`encode`](Self::encode).
    ///
    /// # Errors
    ///
    /// A [`StateError`] naming `key` if `bytes` are not exactly what `encode` writes.
    pub fn decode(key: &[u8], bytes: &[u8]) -> Result<Self, StateError> {
        let mut fields = Fields::decode(key, bytes)?;
        let withdrawing = match fields.take(0) {
            None => false,
            Some(Value::Bool(true)) => true,
            Some(Value::Bool(false)) => return Err(fields.error(StateProblem::NotCanonical)),
            Some(_) => return Err(fields.error(StateProblem::Malformed(0))),
        };
        let after = fields.id(1)?;
        let mut count = |n| match fields.optional_unsigned(n) {
            Ok(Some(0)) => Err(fields.error(StateProblem::NotCanonical)),
            Ok(count) => Ok(count.unwrap_or(0)),
            Err(error) => Err(error),
        };
        let changesets = count(2)?;
        let known = count(3)?;
        let copied = count(4)?;
        fields.finish()?;
        Ok(Self {
            withdrawing,
            after,
            changesets,
            known,
            copied,
        })
    }
}

/// A value of the state that does not decode: its key, and what is wrong with it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StateError {
    /// The key of the metadata store whose value is wrong.
    pub key: Vec<u8>,
    /// What is wrong.
    pub problem: StateProblem,
}

/// What is wrong with a value of the state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StateProblem {
    /// The bytes are not canonical CBOR.
    Cbor(DecodeError),
    /// The value is not a map.
    NotAMap,
    /// The map has a key that this version does not know.
    UnknownField(u64),
    /// A field that must be there is not.
    MissingField(u64),
    /// A field is not of its type: an id that is not 32 bytes, a time that is not an
    /// integer of 64 bits, a cause that is not an unsigned integer.
    Malformed(u64),
    /// A cause that this version does not know.
    UnknownCause(u64),
    /// A move whose heads do not fit its cause.
    Inconsistent,
    /// The rules of a ref lack this rule: every rule is written.
    MissingRule(u64),
    /// The rules of a ref hold a rule this version does not know, or a value of it that
    /// this version does not know: a later version wrote them.
    UnknownRule(u64),
    /// The value reads, but is not the one encoding of what it holds: an empty field
    /// written, keys of a list out of order or twice.
    NotCanonical,
}

impl fmt::Display for StateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the value of \"{}\" ", self.key.escape_ascii())?;
        match self.problem {
            StateProblem::Cbor(error) => write!(f, "is not canonical CBOR: {error}"),
            StateProblem::NotAMap => f.write_str("is not a map"),
            StateProblem::UnknownField(key) => write!(f, "has an unknown field, {key}"),
            StateProblem::MissingField(key) => write!(f, "lacks its field {key}"),
            StateProblem::Malformed(key) => write!(f, "has a field {key} of the wrong type"),
            StateProblem::UnknownCause(code) => write!(f, "has an unknown cause, {code}"),
            StateProblem::Inconsistent => f.write_str("has heads that do not fit its cause"),
            StateProblem::MissingRule(key) => write!(f, "lacks its rule {key}"),
            StateProblem::UnknownRule(key) => {
                write!(f, "has a rule {key}, or a value of it, that is not known")
            }
            StateProblem::NotCanonical => f.write_str("is not the one encoding of what it holds"),
        }
    }
}

impl std::error::Error for StateError {}

fn id_value(id: ChangesetId) -> Value {
    Value::Bytes(id.hash().as_bytes().to_vec())
}

fn encode(value: &Value) -> Vec<u8> {
    match cbor::encode(value) {
        Ok(bytes) => bytes,
        // The values above are maps of a few fields in increasing order, one level deep.
        Err(error) => unreachable!("a value of the state does not encode: {error}"),
    }
}

/// The fields of a map being decoded, taken one at a time in increasing order.
struct Fields<'a> {
    key: &'a [u8],
    fields: std::iter::Peekable<std::vec::IntoIter<(u64, Value)>>,
}

impl<'a> Fields<'a> {
    fn decode(key: &'a [u8], bytes: &[u8]) -> Result<Self, StateError> {
        let error = |problem| StateError {
            key: key.to_vec(),
            problem,
        };
        match cbor::decode(bytes) {
            Ok(Value::Map(fields)) => Ok(Self {
                key,
                fields: fields.into_iter().peekable(),
            }),
            Ok(_) => Err(error(StateProblem::NotAMap)),
            Err(cbor) => Err(error(StateProblem::Cbor(cbor))),
        }
    }

    /// The fields of `value`, a map inside the value at `key`.
    fn nested(key: &'a [u8], value: Value) -> Result<Self, StateError> {
        match value {
            Value::Map(fields) => Ok(Self {
                key,
                fields: fields.into_iter().peekable(),
            }),
            _ => Err(StateError {
                key: key.to_vec(),
                problem: StateProblem::NotAMap,
            }),
        }
    }

    fn error(&self, problem: StateProblem) -> StateError {
        StateError {
            key: self.key.to_vec(),
            problem,
        }
    }

    /// The field `n`, if the map has it. Keys are strictly increasing in canonical CBOR, so
    /// a key below `n` that was not taken is unknown, and is found by [`finish`].
    fn take(&mut self, n: u64) -> Option<Value> {
        let (key, _) = self.fields.peek()?;
        if *key != n {
            return None;
        }
        self.fields.next().map(|(_, value)| value)
    }

    /// The field `n`, which must be there, of the rules of a ref ([`rules_value`]).
    fn rules(&mut self, n: u64) -> Result<RefRules, StateError> {
        match self.take(n) {
            None => Err(self.error(StateProblem::MissingField(n))),
            Some(value) => decode_rules(self, n, value),
        }
    }

    /// The field `n`, which must be there, of the 32 bytes of an id.
    fn required_id(&mut self, n: u64) -> Result<ChangesetId, StateError> {
        self.id(n)?
            .ok_or_else(|| self.error(StateProblem::MissingField(n)))
    }

    fn id(&mut self, n: u64) -> Result<Option<ChangesetId>, StateError> {
        match self.take(n) {
            None => Ok(None),
            Some(Value::Bytes(bytes)) => match <[u8; Hash::LEN]>::try_from(bytes) {
                Ok(bytes) => Ok(Some(ChangesetId::from_hash(Hash::from_bytes(bytes)))),
                Err(_) => Err(self.error(StateProblem::Malformed(n))),
            },
            Some(_) => Err(self.error(StateProblem::Malformed(n))),
        }
    }

    /// The field `n`, if the map has it, of the 16 bytes of a bubble.
    fn bubble(&mut self, n: u64) -> Result<Option<BubbleId>, StateError> {
        match self.take(n) {
            None => Ok(None),
            Some(Value::Bytes(bytes)) => match <[u8; BubbleId::LEN]>::try_from(bytes) {
                Ok(bytes) => Ok(Some(BubbleId::from_bytes(bytes))),
                Err(_) => Err(self.error(StateProblem::Malformed(n))),
            },
            Some(_) => Err(self.error(StateProblem::Malformed(n))),
        }
    }

    /// The field `n`, if the map has it, of 32 bytes.
    fn hash(&mut self, n: u64) -> Result<Option<Hash>, StateError> {
        match self.take(n) {
            None => Ok(None),
            Some(Value::Bytes(bytes)) => match <[u8; Hash::LEN]>::try_from(bytes) {
                Ok(bytes) => Ok(Some(Hash::from_bytes(bytes))),
                Err(_) => Err(self.error(StateProblem::Malformed(n))),
            },
            Some(_) => Err(self.error(StateProblem::Malformed(n))),
        }
    }

    fn millis(&mut self, n: u64) -> Result<i64, StateError> {
        let millis = match self.take(n) {
            None => return Err(self.error(StateProblem::MissingField(n))),
            Some(Value::Unsigned(n)) => i64::try_from(n).ok(),
            // `-1 - m`, which fits in an `i64` exactly when `m` does.
            Some(Value::Negative(m)) => i64::try_from(m).ok().map(|m| -1 - m),
            Some(_) => None,
        };
        millis.ok_or_else(|| self.error(StateProblem::Malformed(n)))
    }

    fn optional_millis(&mut self, n: u64) -> Result<Option<i64>, StateError> {
        if self.fields.peek().is_none_or(|(key, _)| *key != n) {
            return Ok(None);
        }
        self.millis(n).map(Some)
    }

    fn text(&mut self, n: u64) -> Result<Option<String>, StateError> {
        match self.take(n) {
            None => Ok(None),
            Some(Value::Text(text)) => Ok(Some(text)),
            Some(_) => Err(self.error(StateProblem::Malformed(n))),
        }
    }

    fn optional_unsigned(&mut self, n: u64) -> Result<Option<u64>, StateError> {
        match self.take(n) {
            None => Ok(None),
            Some(Value::Unsigned(value)) => Ok(Some(value)),
            Some(_) => Err(self.error(StateProblem::Malformed(n))),
        }
    }

    fn unsigned(&mut self, n: u64) -> Result<u64, StateError> {
        match self.take(n) {
            None => Err(self.error(StateProblem::MissingField(n))),
            Some(Value::Unsigned(value)) => Ok(value),
            Some(_) => Err(self.error(StateProblem::Malformed(n))),
        }
    }

    /// The field `n`, an array of user names in increasing order, each once; empty if the
    /// map lacks it, and never written empty.
    fn users(&mut self, n: u64) -> Result<BTreeSet<String>, StateError> {
        let values = match self.take(n) {
            None => return Ok(BTreeSet::new()),
            Some(Value::Array(values)) if !values.is_empty() => values,
            Some(Value::Array(_)) => return Err(self.error(StateProblem::NotCanonical)),
            Some(_) => return Err(self.error(StateProblem::Malformed(n))),
        };
        let mut users = BTreeSet::new();
        let mut last: Option<String> = None;
        for value in values {
            let Value::Text(user) = value else {
                return Err(self.error(StateProblem::Malformed(n)));
            };
            if !is_user_name(&user) {
                return Err(self.error(StateProblem::Malformed(n)));
            }
            if last.as_ref().is_some_and(|last| *last >= user) {
                return Err(self.error(StateProblem::NotCanonical));
            }
            last = Some(user.clone());
            users.insert(user);
        }
        Ok(users)
    }

    /// The fields `n` and `n + 1`, a subject of attachments as [`subject_fields`] writes it.
    fn subject(&mut self, n: u64) -> Result<AttachSubject, StateError> {
        match self.unsigned(n)? {
            SUBJECT_REPO => Ok(AttachSubject::Repo),
            SUBJECT_WORKSPACE => {
                let name = self
                    .text(n + 1)?
                    .ok_or_else(|| self.error(StateProblem::MissingField(n + 1)))?;
                WorkspaceName::new(name)
                    .map(AttachSubject::Workspace)
                    .map_err(|_| self.error(StateProblem::Malformed(n + 1)))
            }
            SUBJECT_CHANGE => match self.take(n + 1) {
                Some(Value::Bytes(bytes)) => <[u8; ChangeId::LEN]>::try_from(bytes)
                    .map(|bytes| AttachSubject::Change(ChangeId::from_bytes(bytes)))
                    .map_err(|_| self.error(StateProblem::Malformed(n + 1))),
                Some(_) => Err(self.error(StateProblem::Malformed(n + 1))),
                None => Err(self.error(StateProblem::MissingField(n + 1))),
            },
            _ => Err(self.error(StateProblem::Malformed(n))),
        }
    }

    /// The field `n`, the kind of an attachment.
    fn kind(&mut self, n: u64) -> Result<AttachmentKind, StateError> {
        let text = self
            .text(n)?
            .ok_or_else(|| self.error(StateProblem::MissingField(n)))?;
        AttachmentKind::new(text).map_err(|_| self.error(StateProblem::Malformed(n)))
    }

    /// The field `n`, the name of a ref, if the map has it.
    fn reference(&mut self, n: u64) -> Result<Option<RefName>, StateError> {
        self.text(n)?
            .map(|text| RefName::new(text).map_err(|_| self.error(StateProblem::Malformed(n))))
            .transpose()
    }

    /// The field `n`, the name of an attachment.
    fn name(&mut self, n: u64) -> Result<AttachmentName, StateError> {
        let text = self
            .text(n)?
            .ok_or_else(|| self.error(StateProblem::MissingField(n)))?;
        AttachmentName::new(text).map_err(|_| self.error(StateProblem::Malformed(n)))
    }

    /// Fails if a field was not taken: a key this version does not know, or one out of
    /// place.
    fn finish(&mut self) -> Result<(), StateError> {
        match self.fields.next() {
            None => Ok(()),
            Some((key, _)) => Err(self.error(StateProblem::UnknownField(key))),
        }
    }
}

/// What the key of the record of a landed changeset starts with: the 32 bytes of the id of
/// the changeset of the stack follow ([`landed_key`]).
pub const LANDED_PREFIX: &[u8] = b"landed/";

/// The key of the record of the landing of changeset `id`: `landed/`, then the 32 bytes of
/// the id. Its value names the changeset it became ([`encode_landed`]), set once.
pub fn landed_key(id: ChangesetId) -> Vec<u8> {
    [LANDED_PREFIX, id.hash().as_bytes()].concat()
}

/// The bytes of the record that a changeset landed as `landed`: the map `{0: id}`, the 32
/// bytes of the id.
///
/// ```
/// use urd_engine::state::{decode_landed, encode_landed};
/// use urd_types::Hash;
/// use urd_types::id::ChangesetId;
///
/// let landed = ChangesetId::from_hash(Hash::from_bytes([3; 32]));
/// let bytes = encode_landed(landed);
/// assert_eq!(bytes[..4], [0xa1, 0x00, 0x58, 0x20]);
/// assert_eq!(decode_landed(b"landed/x", &bytes), Ok(landed));
/// ```
pub fn encode_landed(landed: ChangesetId) -> Vec<u8> {
    encode(&Value::Map(vec![(0, id_value(landed))]))
}

/// The changeset a changeset landed as, from the bytes of its record at `key`: the reverse
/// of [`encode_landed`].
///
/// # Errors
///
/// A [`StateError`] naming `key` if `bytes` are not exactly what [`encode_landed`] writes.
pub fn decode_landed(key: &[u8], bytes: &[u8]) -> Result<ChangesetId, StateError> {
    let mut fields = Fields::decode(key, bytes)?;
    let landed = fields.required_id(0)?;
    fields.finish()?;
    Ok(landed)
}

/// The code of the cause of an entry of a ref's log that lands stacks ([`RefLand`]).
const LANDED_CAUSE: u64 = 2;

/// One transaction that landed stacks on a ref: an entry of its log, beside the
/// [`RefMove`]s of its makings and moves.
///
/// Its bytes are the map `{0: before, 1: after, 2: time, 3: cause, 4: previous, 5: lands}`,
/// as a move's for the first four, with the cause `2`; the version of the ref before; and
/// the lands, an array of at least one, in the order they landed, each the map `{0: by, 1:
/// workspace, 2: version, 3: pairs, 4: squashed, 5: merged}`: who landed it, a text left out
/// for no one; the workspace's name and the version it was at; the pairs, an array of
/// arrays of two ids, each changeset of the stack and the changeset it became; `true` for a
/// stack that landed squashed, left out otherwise; and the files the land merged, an array
/// of maps `{0: path, 1: step}`, the step's word left out when the merge by lines settled
/// the file alone, the array left out when the land merged none (so an entry of a land that
/// merged nothing is what it was before lands merged); and the agent that landed it for
/// the user who did, the map `{0: model, 1: id, 2: program}` of texts, the id and the
/// program each left out when it gave none, the whole left out for no agent (so the entry
/// of a land by a person is what it was before agents).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RefLand {
    /// The head before.
    pub before: ChangesetId,
    /// The head after: the last changeset the last land made.
    pub after: ChangesetId,
    /// When it moved, in milliseconds since the Unix epoch.
    pub millis: i64,
    /// The version of the ref before.
    pub previous: u64,
    /// The lands, in the order they landed: never none.
    pub lands: Vec<LandEntry>,
}

/// One land of a [`RefLand`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct LandEntry {
    /// Who landed it: the user the engine acted for, if any.
    pub by: Option<String>,
    /// The workspace whose stack landed.
    pub workspace: WorkspaceName,
    /// The version the workspace was at: the one the request named.
    pub version: u64,
    /// Each changeset of the stack, oldest first, with the changeset it became.
    pub pairs: Vec<(ChangesetId, ChangesetId)>,
    /// Whether the stack landed squashed.
    pub squashed: bool,
    /// The files the land merged, in the order of paths.
    pub merged: Vec<LandMergedFile>,
    /// The agent that landed it for the user who did, as it named itself, if one did.
    pub agent: Option<Agent>,
}

impl RefLand {
    /// The bytes of the entry.
    pub fn encode(&self) -> Vec<u8> {
        let lands = self.lands.iter().map(LandEntry::value).collect();
        encode(&Value::Map(vec![
            (0, id_value(self.before)),
            (1, id_value(self.after)),
            (2, Value::int(self.millis)),
            (3, Value::Unsigned(LANDED_CAUSE)),
            (4, Value::Unsigned(self.previous)),
            (5, Value::Array(lands)),
        ]))
    }
}

impl LandEntry {
    fn value(&self) -> Value {
        let mut fields = Vec::new();
        if let Some(by) = &self.by {
            fields.push((0, Value::Text(by.clone())));
        }
        fields.push((1, Value::Text(self.workspace.as_str().to_owned())));
        fields.push((2, Value::Unsigned(self.version)));
        let pairs = self
            .pairs
            .iter()
            .map(|&(original, landed)| Value::Array(vec![id_value(original), id_value(landed)]))
            .collect();
        fields.push((3, Value::Array(pairs)));
        if self.squashed {
            fields.push((4, Value::Bool(true)));
        }
        if !self.merged.is_empty() {
            let merged = self
                .merged
                .iter()
                .map(|file| {
                    let mut entry = vec![(0, Value::Text(file.path.as_str().to_owned()))];
                    if let Some(step) = file.step {
                        entry.push((1, Value::Text(step.word().to_owned())));
                    }
                    Value::Map(entry)
                })
                .collect();
            fields.push((5, Value::Array(merged)));
        }
        if let Some(agent) = &self.agent {
            fields.push((6, agent_value(agent)));
        }
        Value::Map(fields)
    }

    /// The land whose value is `value`, in the field `n` of the entry `fields` reads.
    fn of(fields: &Fields<'_>, n: u64, value: Value) -> Result<Self, StateError> {
        let malformed = || fields.error(StateProblem::Malformed(n));
        let Value::Map(entries) = value else {
            return Err(malformed());
        };
        let mut by = None;
        let (mut workspace, mut version, mut pairs, mut squashed) = (None, None, None, false);
        let mut merged = Vec::new();
        let mut agent = None;
        let mut last = None;
        for (key, value) in entries {
            if last.is_some_and(|last| last >= key) {
                return Err(fields.error(StateProblem::NotCanonical));
            }
            last = Some(key);
            match (key, value) {
                (0, Value::Text(text)) => by = Some(text),
                (1, Value::Text(text)) => {
                    workspace = Some(WorkspaceName::new(text.as_str()).map_err(|_| malformed())?);
                }
                (2, Value::Unsigned(n)) => version = Some(n),
                (3, Value::Array(items)) => {
                    let mut read = Vec::with_capacity(items.len());
                    for item in items {
                        let Value::Array(two) = item else {
                            return Err(malformed());
                        };
                        let [Value::Bytes(original), Value::Bytes(landed)] = &two[..] else {
                            return Err(malformed());
                        };
                        let id = |bytes: &[u8]| {
                            <[u8; Hash::LEN]>::try_from(bytes)
                                .map(|bytes| ChangesetId::from_hash(Hash::from_bytes(bytes)))
                                .map_err(|_| malformed())
                        };
                        read.push((id(original)?, id(landed)?));
                    }
                    pairs = Some(read);
                }
                (4, Value::Bool(true)) => squashed = true,
                (5, Value::Array(items)) if !items.is_empty() => {
                    for item in items {
                        merged.push(merged_file(item).ok_or_else(malformed)?);
                    }
                }
                (6, value) => agent = Some(decode_agent_value(value).ok_or_else(malformed)?),
                // False and empty are written by leaving the field out.
                (4, Value::Bool(false)) | (5, Value::Array(_)) => {
                    return Err(fields.error(StateProblem::NotCanonical));
                }
                (0..=5, _) => return Err(malformed()),
                (key, _) => return Err(fields.error(StateProblem::UnknownField(key))),
            }
        }
        match (workspace, version, pairs) {
            (Some(workspace), Some(version), Some(pairs)) => Ok(Self {
                by,
                workspace,
                version,
                pairs,
                squashed,
                merged,
                agent,
            }),
            _ => Err(malformed()),
        }
    }
}

/// The map `{0: model, 1: id, 2: program}` of `agent`, the id and the program each left out
/// when it gave none.
fn agent_value(agent: &Agent) -> Value {
    let mut fields = vec![(0, Value::Text(agent.model.as_str().to_owned()))];
    if let Some(id) = &agent.id {
        fields.push((1, Value::Text(id.as_str().to_owned())));
    }
    if let Some(program) = &agent.program {
        fields.push((2, Value::Text(program.as_str().to_owned())));
    }
    Value::Map(fields)
}

/// The agent whose map, as [`agent_value`] writes it, is `value`: `None` if it is not one.
fn decode_agent_value(value: Value) -> Option<Agent> {
    let Value::Map(fields) = value else {
        return None;
    };
    let mut fields = fields.into_iter().peekable();
    let model = match fields.next() {
        Some((0, Value::Text(model))) => Model::new(&model).ok()?,
        _ => return None,
    };
    let id = match fields.next_if(|(key, _)| *key == 1) {
        Some((_, Value::Text(id))) => Some(AgentId::new(&id).ok()?),
        Some(_) => return None,
        None => None,
    };
    let program = match fields.next() {
        Some((2, Value::Text(program))) => Some(AgentProgram::new(&program).ok()?),
        Some(_) => return None,
        None => None,
    };
    Some(Agent { model, id, program })
}

/// A file a land merged, from its value in the entry of the land: the map `{0: path}`, or
/// `{0: path, 1: step}`.
fn merged_file(value: Value) -> Option<LandMergedFile> {
    let Value::Map(fields) = value else {
        return None;
    };
    let mut fields = fields.into_iter();
    let path = match fields.next() {
        Some((0, Value::Text(path))) => RepoPath::new(path).ok()?,
        _ => return None,
    };
    let step = match fields.next() {
        None => None,
        Some((1, Value::Text(word))) => Some(Step::from_word(&word)?),
        Some(_) => return None,
    };
    fields
        .next()
        .is_none()
        .then_some(LandMergedFile { path, step })
}

/// The code of the cause of an entry of a ref's log that changes its rules
/// ([`RefRulesChange`]).
const RULES_CAUSE: u64 = 3;

/// A change of the rules of a ref: an entry of its log, beside its makings, moves and lands.
///
/// Its bytes are the map `{1: head, 2: time, 3: cause, 4: previous, 5: by, 6: before, 7:
/// after}`: the head, which does not move, as a move writes the head after; the time, in
/// milliseconds since the Unix epoch; the cause `3`; the version of the ref before; who
/// changed them, a text left out for no one; and the rules before and after, each a map as
/// [`rules_value`] writes it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RefRulesChange {
    /// The head of the ref, which the change does not move.
    pub head: ChangesetId,
    /// When the rules changed, in milliseconds since the Unix epoch.
    pub millis: i64,
    /// The version of the ref before.
    pub previous: u64,
    /// Who changed them: the user the engine acted for, if any.
    pub by: Option<String>,
    /// The rules before.
    pub before: RefRules,
    /// The rules after.
    pub after: RefRules,
}

impl RefRulesChange {
    /// The bytes of the entry.
    pub fn encode(&self) -> Vec<u8> {
        let mut fields = vec![
            (1, id_value(self.head)),
            (2, Value::int(self.millis)),
            (3, Value::Unsigned(RULES_CAUSE)),
            (4, Value::Unsigned(self.previous)),
        ];
        if let Some(by) = &self.by {
            fields.push((5, Value::Text(by.clone())));
        }
        fields.push((6, rules_value(&self.before)));
        fields.push((7, rules_value(&self.after)));
        encode(&Value::Map(fields))
    }

    /// The entry from the fields of its value.
    fn decode(mut fields: Fields<'_>) -> Result<Self, StateError> {
        let head = fields.required_id(1)?;
        let millis = fields.millis(2)?;
        let _ = fields.unsigned(3)?;
        let previous = fields.unsigned(4)?;
        let by = match fields.take(5) {
            None => None,
            Some(Value::Text(by)) => Some(by),
            Some(_) => return Err(fields.error(StateProblem::Malformed(5))),
        };
        let before = fields.rules(6)?;
        let after = fields.rules(7)?;
        fields.finish()?;
        Ok(Self {
            head,
            millis,
            previous,
            by,
            before,
            after,
        })
    }
}

/// An entry of a ref's log: a making or a move ([`RefMove`]), lands ([`RefLand`]), or a
/// change of its rules ([`RefRulesChange`]).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum RefLogEntry {
    /// A making or a move.
    Move(RefMove),
    /// Lands.
    Land(RefLand),
    /// A change of its rules.
    Rules(RefRulesChange),
}

impl RefLogEntry {
    /// The head before: none for the making.
    pub fn before(&self) -> Option<ChangesetId> {
        match self {
            Self::Move(moved) => moved.before,
            Self::Land(land) => Some(land.before),
            Self::Rules(change) => Some(change.head),
        }
    }

    /// The head after.
    pub fn after(&self) -> ChangesetId {
        match self {
            Self::Move(moved) => moved.after,
            Self::Land(land) => land.after,
            Self::Rules(change) => change.head,
        }
    }

    /// The bytes of the entry.
    pub fn encode(&self) -> Vec<u8> {
        match self {
            Self::Move(moved) => moved.encode(),
            Self::Land(land) => land.encode(),
            Self::Rules(change) => change.encode(),
        }
    }

    /// The entry whose bytes, at `key`, are `bytes`: a move as [`RefMove::decode`] reads
    /// it, lands, or a change of the rules.
    ///
    /// # Errors
    ///
    /// A [`StateError`] naming `key` if `bytes` are not exactly what one of the three
    /// writes.
    pub fn decode(key: &[u8], bytes: &[u8]) -> Result<Self, StateError> {
        let probe = Fields::decode(key, bytes)?;
        let cause = probe
            .fields
            .clone()
            .find(|(n, _)| *n == 3)
            .map(|(_, value)| value);
        if cause == Some(Value::Unsigned(RULES_CAUSE)) {
            return RefRulesChange::decode(probe).map(Self::Rules);
        }
        if cause != Some(Value::Unsigned(LANDED_CAUSE)) {
            return RefMove::decode(key, bytes).map(Self::Move);
        }
        let mut fields = probe;
        let before = fields.required_id(0)?;
        let after = fields.required_id(1)?;
        let millis = fields.millis(2)?;
        let _ = fields.unsigned(3)?;
        let previous = fields.unsigned(4)?;
        let lands = match fields.take(5) {
            None => return Err(fields.error(StateProblem::MissingField(5))),
            Some(Value::Array(lands)) if !lands.is_empty() => lands,
            Some(_) => return Err(fields.error(StateProblem::Malformed(5))),
        };
        let lands = lands
            .into_iter()
            .map(|land| LandEntry::of(&fields, 5, land))
            .collect::<Result<Vec<_>, _>>()?;
        fields.finish()?;
        Ok(Self::Land(RefLand {
            before,
            after,
            millis,
            previous,
            lands,
        }))
    }
}
