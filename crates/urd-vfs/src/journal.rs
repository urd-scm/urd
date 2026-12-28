//! The journal: every change to the workspace, in order, and the tokens that say how far a
//! reader has seen it.
//!
//! Each change appends an entry `(seq, kind, path)`. The numbers go up by one, across runs of
//! the daemon too. A token names a point of the journal: the run that gave it, and the number
//! of the last entry before it. Entries are kept in the overlay's state with the changes
//! they describe, in the same groups, so that after a crash the journal and the state agree:
//! both end at the same change.
//!
//! A run starts at an opening of the workspace, and its first number is recorded, durably,
//! before any token is given. A token of an earlier run is still good if the journal kept
//! every entry that run numbered up to the token: the next run starts after the last entry
//! the overlay kept, so a token past it saw changes that a crash took away, and the journal
//! can't say what changed since. The answer then says so ([`Since::complete`]), and the
//! caller takes a whole status instead.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::str::FromStr;

use urd_types::path::RepoPath;

/// What a change did to its path.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum JournalKind {
    /// A file, link or directory was made at the path.
    Created,
    /// The file, link or directory at the path was removed.
    Removed,
    /// The content or the attributes of the file at the path changed.
    Modified,
    /// The entry at `from` moved to the path (with `RENAME_EXCHANGE`, the one at the path
    /// moved to `from` as well, which a second entry says).
    Renamed {
        /// Where it was.
        from: RepoPath,
    },
    /// The path, and everything below it, may have changed without a call of the mount:
    /// someone outside the core said so, or a move of the base changed it.
    Notified,
}

/// An entry of the journal.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct JournalEntry {
    /// Its number: one more than the entry before.
    pub seq: u64,
    /// What happened.
    pub kind: JournalKind,
    /// Where.
    pub path: RepoPath,
}

impl JournalEntry {
    /// The paths the entry names: its path, and where it came from for a rename.
    pub fn paths(&self) -> impl Iterator<Item = &RepoPath> {
        let from = match &self.kind {
            JournalKind::Renamed { from } => Some(from),
            _ => None,
        };
        std::iter::once(&self.path).chain(from)
    }
}

/// A point of the journal: what a reader has seen.
///
/// Its text form, which a person or a script may keep, is `<run>.<seq>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct JournalToken {
    /// The run of the daemon that gave it.
    pub run: u64,
    /// The number of the last entry it has seen.
    pub seq: u64,
}

impl fmt::Display for JournalToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.run, self.seq)
    }
}

/// A text that is not a token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseTokenError;

impl fmt::Display for ParseTokenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a journal token is <run>.<seq>, two numbers")
    }
}

impl std::error::Error for ParseTokenError {}

impl FromStr for JournalToken {
    type Err = ParseTokenError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let (run, seq) = text.split_once('.').ok_or(ParseTokenError)?;
        Ok(Self {
            run: run.parse().map_err(|_| ParseTokenError)?,
            seq: seq.parse().map_err(|_| ParseTokenError)?,
        })
    }
}

/// The changes after a token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Since {
    /// Every entry after the token, in order. Empty when not [`complete`](Self::complete).
    pub entries: Vec<JournalEntry>,
    /// Whether `entries` are every change since the token. `false` when the journal can't
    /// tell: a token of a run that a crash cut short past it, one older than the entries the
    /// journal keeps, or one it never gave. A caller then takes a whole status.
    pub complete: bool,
    /// The token of now, for the next call.
    pub token: JournalToken,
}

/// The journal in memory.
#[derive(Debug)]
pub(crate) struct Journal {
    /// The current run.
    run: u64,
    /// The first number of each run: a token of run `r` is good up to the first number of
    /// run `r + 1`, less one.
    runs: BTreeMap<u64, u64>,
    /// The entries kept, in order.
    entries: VecDeque<JournalEntry>,
    /// The number of the last entry, kept or not.
    last: u64,
    /// The entries before this number are no longer kept.
    kept_from: u64,
    /// The most entries kept.
    limit: usize,
    /// The number of the last entry when a token was last given: an entry after it may
    /// stand for later changes of the same kind and path, since no reader can tell them
    /// apart.
    token_at: u64,
}

impl Journal {
    /// The journal as the overlay kept it, for a new run `run` that starts after `last`.
    pub(crate) fn new(
        run: u64,
        runs: BTreeMap<u64, u64>,
        mut entries: Vec<JournalEntry>,
        limit: usize,
    ) -> Self {
        entries.sort_by_key(|entry| entry.seq);
        let last = entries.last().map_or_else(
            || {
                runs.values()
                    .copied()
                    .max()
                    .map_or(0, |start| start.saturating_sub(1))
            },
            |entry| entry.seq,
        );
        let kept_from = entries.first().map_or(last + 1, |entry| entry.seq);
        let mut runs = runs;
        runs.insert(run, last + 1);
        Self {
            run,
            runs,
            entries: entries.into(),
            last,
            kept_from,
            limit: limit.max(1),
            token_at: last,
        }
    }

    /// The first number of the current run.
    pub(crate) fn run_start(&self) -> u64 {
        self.last + 1
    }

    /// The number of the last entry.
    pub(crate) fn last(&self) -> u64 {
        self.last
    }

    /// The token of now.
    pub(crate) fn token(&mut self) -> JournalToken {
        self.token_at = self.last;
        JournalToken {
            run: self.run,
            seq: self.last,
        }
    }

    /// Appends a change, and gives the entry to keep, unless the last entry already says
    /// the same and no token was given since. Also gives the numbers of the entries that
    /// are no longer kept.
    pub(crate) fn append(
        &mut self,
        kind: JournalKind,
        path: RepoPath,
    ) -> (Option<JournalEntry>, Vec<u64>) {
        if let Some(back) = self.entries.back()
            && back.seq > self.token_at
            && back.kind == kind
            && back.path == path
        {
            return (None, Vec::new());
        }
        self.last += 1;
        let entry = JournalEntry {
            seq: self.last,
            kind,
            path,
        };
        self.entries.push_back(entry.clone());
        let mut dropped = Vec::new();
        if self.entries.len() > self.limit {
            // Drop a tenth at once, so that the overlay deletes in batches.
            let drop = (self.limit / 10).max(1).min(self.entries.len() - 1);
            for _ in 0..drop {
                if let Some(old) = self.entries.pop_front() {
                    dropped.push(old.seq);
                }
            }
            self.kept_from = self
                .entries
                .front()
                .map_or(self.last + 1, |entry| entry.seq);
        }
        (Some(entry), dropped)
    }

    /// The entries after `token`, if the journal can tell them.
    pub(crate) fn since(&mut self, token: JournalToken) -> Since {
        let good = self.good_through(token.run);
        let now = self.token();
        let complete = good.is_some_and(|good| token.seq <= good)
            && token.seq.saturating_add(1) >= self.kept_from;
        let entries = if complete {
            self.entries
                .iter()
                .filter(|entry| entry.seq > token.seq)
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        Since {
            entries,
            complete,
            token: now,
        }
    }

    /// The last number a token of run `run` can have seen while the journal still holds what
    /// came after it.
    fn good_through(&self, run: u64) -> Option<u64> {
        if run == self.run {
            return Some(self.last);
        }
        self.runs.get(&run)?;
        let next = self.runs.range(run + 1..).next().map(|(_, next)| *next)?;
        Some(next.saturating_sub(1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(text: &str) -> RepoPath {
        RepoPath::new(text).unwrap()
    }

    #[test]
    fn a_token_gives_the_entries_after_it() {
        let mut journal = Journal::new(1, BTreeMap::new(), Vec::new(), 100);
        journal.append(JournalKind::Created, path("a"));
        let token = journal.token();
        journal.append(JournalKind::Modified, path("a"));
        journal.append(JournalKind::Removed, path("b"));
        let since = journal.since(token);
        assert!(since.complete);
        let paths: Vec<&str> = since.entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, ["a", "b"]);
    }

    #[test]
    fn a_repeated_change_is_one_entry_until_a_token_is_given() {
        let mut journal = Journal::new(1, BTreeMap::new(), Vec::new(), 100);
        assert!(journal.append(JournalKind::Modified, path("a")).0.is_some());
        assert!(journal.append(JournalKind::Modified, path("a")).0.is_none());
        let token = journal.token();
        assert!(journal.append(JournalKind::Modified, path("a")).0.is_some());
        assert_eq!(journal.since(token).entries.len(), 1);
    }

    #[test]
    fn a_token_past_what_a_crash_kept_is_not_complete() {
        // Run 1 numbered up to 5, then a crash kept entries up to 3.
        let kept: Vec<JournalEntry> = (1..=3)
            .map(|seq| JournalEntry {
                seq,
                kind: JournalKind::Modified,
                path: path("a"),
            })
            .collect();
        let runs = BTreeMap::from([(1, 1)]);
        let mut journal = Journal::new(2, runs, kept, 100);
        assert_eq!(journal.run_start(), 4);
        let late = journal.since(JournalToken { run: 1, seq: 5 });
        assert!(!late.complete);
        let early = journal.since(JournalToken { run: 1, seq: 2 });
        assert!(early.complete);
        assert_eq!(early.entries.len(), 1);
        assert!(!journal.since(JournalToken { run: 7, seq: 0 }).complete);
    }

    #[test]
    fn a_token_older_than_the_entries_kept_is_not_complete() {
        let mut journal = Journal::new(1, BTreeMap::new(), Vec::new(), 10);
        let token = journal.token();
        for n in 0..20 {
            journal.append(JournalKind::Created, path(&format!("f{n}")));
        }
        assert!(!journal.since(token).complete);
        assert_eq!("3.14".parse(), Ok(JournalToken { run: 3, seq: 14 }));
    }

    #[test]
    fn past_its_limit_the_journal_drops_a_tenth_of_it_at_once() {
        let mut journal = Journal::new(1, BTreeMap::new(), Vec::new(), 30);
        for n in 0..30 {
            let (entry, dropped) = journal.append(JournalKind::Created, path(&format!("f{n}")));
            assert!(entry.is_some());
            assert_eq!(dropped, [0_u64; 0], "the limit is not passed yet");
        }
        let (_, dropped) = journal.append(JournalKind::Created, path("f30"));
        assert_eq!(dropped, [1, 2, 3]);
        let since = journal.since(JournalToken { run: 1, seq: 3 });
        assert!(since.complete);
        assert_eq!(since.entries.len(), 28);
        assert!(!journal.since(JournalToken { run: 1, seq: 2 }).complete);
    }

    #[test]
    fn a_text_that_is_not_a_token_says_what_one_is() {
        assert_eq!("3".parse::<JournalToken>(), Err(ParseTokenError));
        assert_eq!(
            ParseTokenError.to_string(),
            "a journal token is <run>.<seq>, two numbers"
        );
    }
}
