//! The state machine of a group: the repository's metadata store, a [`LocalMeta`], to
//! which each committed entry's transaction is applied in the log's order.
//!
//! # Applying
//!
//! A batch of entries is applied in **one commit of the store, with the group's record**:
//! the last entry applied and the last membership ([`LocalMeta::apply_logged`]). The commit
//! is held back, without a sync: the entries are durable in the log already, and a crash
//! that loses the commit loses its record with it, so that the group applies those entries
//! again, from the entry after the record, each once.
//!
//! # Snapshots
//!
//! A snapshot is built from a picture of the store ([`LocalMeta::picture`]): everything
//! applied made durable first, then the state, with its record, streamed to a file (see
//! [`crate::snapshot`]). So a snapshot never holds more than the durable store, and the
//! log is purged only up to a snapshot: **every entry after the durable record stays in the
//! log**. An install checks the file's hash, puts the file in place, then replaces the whole
//! store with its entries and record in one durable commit ([`LocalMeta::install`]).

use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use futures_util::{Stream, StreamExt as _};
use openraft::storage::{ApplyResponder, EntryResponder, RaftStateMachine};
use openraft::{EntryPayload, OptionalSend, RaftSnapshotBuilder, Snapshot};
use urd_env::{Env, Fs as _};
use urd_meta::{GroupState, LocalMeta, MetaError, Txn};

use crate::codec;
use crate::snapshot::{self, SNAPSHOT_FILE, SnapshotFile};
use crate::types::{
    Entry, GroupTypes, LeaderId, LogId, Membership, Request, Response, SnapshotMeta,
    StoredMembership,
};

/// The most entries applied in one commit of the store.
const MAX_BATCH: usize = 256;

/// A snapshot of a group.
pub type GroupSnapshot = Snapshot<LeaderId, Membership, SnapshotFile>;

/// The state machine of a group: openraft's [`RaftStateMachine`], over the repository's
/// metadata store. Its clones share the store; each is also a builder of snapshots.
pub struct StateMachine<E: Env> {
    env: E,
    meta: LocalMeta<E>,
    /// The group's directory, where the snapshot is.
    dir: PathBuf,
    /// The last membership applied: the record of each batch carries it.
    membership: StoredMembership,
    /// The first membership the store recorded, or the one of the last snapshot
    /// installed: what the planted bug records.
    #[cfg(feature = "bugs")]
    opened: StoredMembership,
    #[cfg(feature = "bugs")]
    bug: crate::Bug,
}

impl<E: Env> Clone for StateMachine<E> {
    fn clone(&self) -> Self {
        Self {
            env: self.env.clone(),
            meta: self.meta.clone(),
            dir: self.dir.clone(),
            membership: self.membership.clone(),
            #[cfg(feature = "bugs")]
            opened: self.opened.clone(),
            #[cfg(feature = "bugs")]
            bug: self.bug,
        }
    }
}

impl<E: Env> std::fmt::Debug for StateMachine<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StateMachine")
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

impl<E: Env> StateMachine<E> {
    /// The state machine over `meta`, opened to defer durability, of the group whose
    /// directory is `dir`.
    ///
    /// # Errors
    ///
    /// If the store fails, or its record is not one this crate wrote.
    pub async fn new(env: E, meta: LocalMeta<E>, dir: PathBuf) -> io::Result<Self> {
        let state = meta.group_state().await.map_err(meta_io)?;
        let (_, membership) = decode_record(&state)?;
        Ok(Self {
            env,
            meta,
            dir,
            #[cfg(feature = "bugs")]
            opened: membership.clone(),
            membership,
            #[cfg(feature = "bugs")]
            bug: crate::Bug::None,
        })
    }

    /// The same, with the deliberate bug `bug`.
    #[cfg(feature = "bugs")]
    #[must_use]
    pub fn with_bug(mut self, bug: crate::Bug) -> Self {
        self.bug = bug;
        self
    }

    /// Whether the deliberate bug `bug` is planted.
    #[cfg(feature = "bugs")]
    fn planted(&self, bug: crate::Bug) -> bool {
        self.bug == bug
    }

    /// Applies `batch` in one commit with its record, and answers its entries. The record
    /// holds the last membership applied.
    async fn apply_batch(&mut self, batch: Batch) -> io::Result<()> {
        #[cfg(feature = "bugs")]
        let recorded = if self.planted(crate::Bug::CountsRemovedVoter) {
            if self.opened.log_id().is_none() {
                self.opened = self.membership.clone();
            }
            &self.opened
        } else {
            &self.membership
        };
        #[cfg(not(feature = "bugs"))]
        let recorded = &self.membership;
        let state = GroupState {
            applied: batch.last.as_ref().map(codec::encode_log_id),
            membership: Some(codec::encode_stored_membership(recorded)),
        };
        let answers = self
            .meta
            .apply_logged(batch.txns, state)
            .await
            .map_err(meta_io)?;
        for (responder, answer) in batch.responders.into_iter().zip(answers) {
            if let Some(responder) = responder {
                let answer = answer.unwrap_or_else(|| {
                    Err(MetaError::Internal(
                        "an entry without a transaction".to_owned(),
                    ))
                });
                responder.send(Response(answer));
            }
        }
        Ok(())
    }
}

/// Entries waiting for their commit.
#[derive(Default)]
struct Batch {
    txns: Vec<Option<Txn>>,
    responders: Vec<Option<ApplyResponder<GroupTypes>>>,
    last: Option<LogId>,
}

impl Batch {
    /// Adds `entry`; a membership's entry changes `membership`, and writes nothing else.
    fn push(
        &mut self,
        entry: Entry,
        responder: Option<ApplyResponder<GroupTypes>>,
        membership: &mut StoredMembership,
    ) {
        self.last = Some(entry.log_id);
        let txn = match entry.payload {
            EntryPayload::Blank => None,
            EntryPayload::Normal(Request(txn)) => Some(txn),
            EntryPayload::Membership(members) => {
                *membership = StoredMembership::new(Some(entry.log_id), members);
                None
            }
        };
        self.txns.push(txn);
        self.responders.push(responder);
    }
}

impl<E: Env> RaftStateMachine<GroupTypes> for StateMachine<E> {
    type SnapshotData = SnapshotFile;
    type SnapshotBuilder = Self;

    /// The last entry and membership applied, as the store's record says.
    async fn applied_state(&mut self) -> io::Result<(Option<LogId>, StoredMembership)> {
        let state = self.meta.group_state().await.map_err(meta_io)?;
        let (applied, membership) = decode_record(&state)?;
        self.membership = membership.clone();
        Ok((applied, membership))
    }

    /// Applies the entries in batches of at most `MAX_BATCH` (256), each in one commit with its
    /// record, and answers each entry once its batch is applied.
    async fn apply<Strm>(&mut self, mut entries: Strm) -> io::Result<()>
    where
        Strm: Stream<Item = io::Result<EntryResponder<GroupTypes>>> + Unpin + OptionalSend,
    {
        let mut batch = Batch::default();
        while let Some(item) = entries.next().await {
            let (entry, responder) = item?;
            batch.push(entry, responder, &mut self.membership);
            if batch.txns.len() >= MAX_BATCH {
                self.apply_batch(std::mem::take(&mut batch)).await?;
            }
        }
        if !batch.txns.is_empty() {
            self.apply_batch(batch).await?;
        }
        Ok(())
    }

    fn get_snapshot_builder(&mut self) -> impl Future<Output = Self::SnapshotBuilder> + Send {
        std::future::ready(self.clone())
    }

    /// Checks the snapshot's file, puts it in place, then replaces the store with its state
    /// in one durable commit.
    async fn install_snapshot(
        &mut self,
        meta: &SnapshotMeta,
        file: SnapshotFile,
    ) -> io::Result<()> {
        let (fs, from, dir) = (
            self.env.fs().clone(),
            file.path().to_path_buf(),
            self.dir.clone(),
        );
        #[cfg(feature = "bugs")]
        let unchecked = self.planted(crate::Bug::InstallBeforeWhole);
        #[cfg(not(feature = "bugs"))]
        let unchecked = false;
        let header = self
            .env
            .blocking(move || -> io::Result<_> {
                let header = if unchecked {
                    snapshot::read_header(&fs, &from)?
                } else {
                    snapshot::verify(&fs, &from)?
                };
                let path = dir.join(SNAPSHOT_FILE);
                if from != path {
                    fs.rename(&from, &path)?;
                    fs.sync_dir(&dir)?;
                }
                Ok(header)
            })
            .await?;
        if header.last_applied != meta.last_log_id {
            return Err(codec::corrupt("a snapshot that is not the one announced"));
        }
        let state = GroupState {
            applied: header.last_applied.as_ref().map(codec::encode_log_id),
            membership: Some(codec::encode_stored_membership(&header.membership)),
        };
        let feed = snapshot::feed(self.env.fs().clone(), self.dir.join(SNAPSHOT_FILE), &header);
        self.meta
            .install(header.revision, state, feed)
            .await
            .map_err(meta_io)?;
        #[cfg(feature = "bugs")]
        {
            self.opened = header.membership.clone();
        }
        self.membership = header.membership;
        Ok(())
    }

    /// The snapshot in place, if any.
    async fn get_current_snapshot(&mut self) -> io::Result<Option<GroupSnapshot>> {
        let (fs, path) = (self.env.fs().clone(), self.dir.join(SNAPSHOT_FILE));
        self.env
            .blocking(move || match snapshot::read_header(&fs, &path) {
                Ok(header) => Ok(Some(Snapshot {
                    meta: header.meta(),
                    snapshot: SnapshotFile::new(path),
                })),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(error),
            })
            .await
    }
}

impl<E: Env> RaftSnapshotBuilder<GroupTypes> for StateMachine<E> {
    type SnapshotData = SnapshotFile;

    /// Pictures the durable store, and writes it to the snapshot's file.
    async fn build_snapshot(&mut self) -> io::Result<GroupSnapshot> {
        let picture = self.meta.picture().await.map_err(meta_io)?;
        let (applied, membership) = decode_record(picture.state())?;
        let (fs, dir) = (self.env.fs().clone(), self.dir.clone());
        let written = membership.clone();
        let file = self
            .env
            .blocking(move || snapshot::write(&fs, &dir, &picture, applied.as_ref(), &written))
            .await?;
        Ok(Snapshot {
            meta: SnapshotMeta {
                last_log_id: applied,
                last_membership: membership,
            },
            snapshot: file,
        })
    }
}

/// The last entry and membership that the store's record names.
fn decode_record(state: &GroupState) -> io::Result<(Option<LogId>, StoredMembership)> {
    let applied = state
        .applied
        .as_deref()
        .map(codec::decode_log_id)
        .transpose()?;
    let membership = state
        .membership
        .as_deref()
        .map(codec::decode_stored_membership)
        .transpose()?
        .unwrap_or_default();
    Ok((applied, membership))
}

pub(crate) fn meta_io(error: MetaError) -> io::Error {
    match error {
        MetaError::Io(error) => io::Error::new(error.kind(), error.to_string()),
        error => io::Error::other(Arc::new(error).to_string()),
    }
}
