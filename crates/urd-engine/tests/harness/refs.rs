//! The clients of the trial that name changesets: they race moves of refs from the versions
//! they read, make tags, make changesets known without a head and map them; and the checks
//! of what they were answered, after each opening.

use std::collections::BTreeMap;
use std::sync::Mutex;

use urd_engine::{
    Annotation, Engine, Error, Moves, Ref, RefName, RefRules, Refusal, RepoApi, SourceId,
    SourceName, Tag, Tagger,
};
use urd_env::sim::{SimEnv, SimRng};
use urd_local::Local;
use urd_meta::MetaBackend;
use urd_types::Hash;
use urd_types::changeset::{Person, Timestamp};
use urd_types::id::ChangesetId;

use super::{Record, Shared, build, by_the_disk, failed, lock, lock_rng, stranger};
use crate::common::rules::State;

/// The refs the clients move: two names that start each other, and how each moves.
pub(super) const REFS: &[(&str, Moves)] = &[
    ("fwd", Moves::Forward),
    ("fwd-2", Moves::Forward),
    ("any", Moves::Anywhere),
];

/// The source the clients map the changesets they put from.
pub(super) const SOURCE: &str = "git";

/// The hash of the configuration of the source.
fn config() -> Hash {
    Hash::from_bytes([7; 32])
}

type TrialEngine<M> = Engine<SimEnv, Local<SimEnv>, M>;

impl Record {
    /// Notes an answered making or move of the ref `name`, to `head` at `version`.
    pub(super) fn answer_ref(&mut self, name: &str, version: u64, head: ChangesetId) {
        self.ref_answered.push((name.to_owned(), version, head));
        let last = self
            .ref_last
            .entry(name.to_owned())
            .or_insert((version, head));
        if version >= last.0 {
            *last = (version, head);
        }
    }

    /// Checks that `found`, the ref `name` as read, is not before `floor`, its last
    /// answered making or move when the read was sent.
    fn check_ref(
        &mut self,
        name: &str,
        floor: Option<(u64, ChangesetId)>,
        found: Option<Ref>,
        how: &str,
    ) {
        let Some((version, head)) = floor else {
            return;
        };
        match found {
            Some(r) if r.version > version => {}
            Some(r) if r.version == version && r.head == head => {}
            found => self.violation(format!(
                "{how}: the ref {name} is {found:?}, before its answered move to {head} at \
                 {version}"
            )),
        }
    }

    /// A changeset known for sure, by `draw`; and, if it can, one that descends from
    /// `from` among the last ones known.
    fn target(&self, draw: u64, from: Option<ChangesetId>) -> Option<ChangesetId> {
        if self.known.is_empty() {
            return None;
        }
        if let Some(from) = from {
            let descends: Vec<ChangesetId> = self
                .known
                .iter()
                .rev()
                .take(24)
                .copied()
                .filter(|&k| k != from && self.history.is_ancestor(from, k))
                .collect();
            if !descends.is_empty() && !draw.is_multiple_of(4) {
                return Some(descends[usize::try_from(draw % 97).unwrap_or(0) % descends.len()]);
            }
        }
        let at = usize::try_from(draw % self.known.len() as u64).unwrap_or(0);
        Some(self.known[at])
    }
}

/// Reads one of the refs and makes it at a changeset known for sure, or moves it to one,
/// from the version read or an older one; checks the answer against the history the trial
/// built.
pub(super) async fn move_ref<M: MetaBackend>(
    engine: &TrialEngine<M>,
    record: &Shared,
    rng: &Mutex<SimRng>,
) -> bool {
    let (which, draw, stale, twice) = {
        let mut rng = lock_rng(rng);
        let which = rng.index(REFS.len());
        (which, rng.next_u64(), rng.chance(0.15), rng.chance(0.3))
    };
    let (text, moves) = REFS[which];
    let name = RefName::new(text).unwrap();
    let floor = lock(record).ref_last.get(text).copied();
    let now = match engine.reference(&name).await {
        Ok(now) => now,
        Err(error) => return failed(record, "a read of a ref", &error),
    };
    lock(record).check_ref(text, floor, now.clone(), "a read of a ref");
    let Some(to) = lock(record).target(draw, now.as_ref().map(|r| r.head)) else {
        return true;
    };
    let rules = RefRules {
        moves,
        ..RefRules::default()
    };
    let Some(now) = now else {
        let answer = engine.make_ref(&name, to, rules.clone()).await;
        let mut record = lock(record);
        return match answer {
            Ok(made) if made.head == to && made.rules == rules => {
                record.stats.ref_moves += 1;
                record.answer_ref(text, made.version, to);
                true
            }
            Err(Error::RefMoved { now: Some(there) }) if there.rules == rules => {
                record.stats.ref_races += 1;
                true
            }
            Err(error) if by_the_disk(&error) => {
                record.stats.failed_calls += 1;
                false
            }
            answer => {
                record.violation(format!("a making of the ref {text} at {to}: {answer:?}"));
                false
            }
        };
    };
    let expected = if stale && now.version > 1 {
        now.version - 1
    } else {
        now.version
    };
    let floor = lock(record).ref_last.get(text).copied();
    // Sometimes two moves at once from the version read, to two targets: one wins.
    let other = lock(record)
        .target(draw.rotate_left(17), Some(now.head))
        .filter(|other| twice && *other != to);
    let Some(other) = other else {
        let answer = engine.move_ref(&name, to, expected).await;
        return check_move(
            &mut lock(record),
            &name,
            &rules,
            to,
            expected,
            floor,
            answer,
        );
    };
    let (first, second) = tokio::join!(
        engine.move_ref(&name, to, expected),
        engine.move_ref(&name, other, expected)
    );
    // Both moving it breaks its log: the check after the next opening finds it.
    let mut record = lock(record);
    check_move(&mut record, &name, &rules, to, expected, floor, first)
        && check_move(&mut record, &name, &rules, other, expected, floor, second)
}

/// Checks the answer to a move of the ref `name`, of `rules`, to `to` from version
/// `expected`, when its last answered move was `floor`: notes it, and says whether the
/// client goes on.
fn check_move(
    record: &mut Record,
    name: &RefName,
    rules: &RefRules,
    to: ChangesetId,
    expected: u64,
    floor: Option<(u64, ChangesetId)>,
    answer: Result<Ref, Error>,
) -> bool {
    let text = name.as_str();
    match answer {
        Ok(there) if there.head == to && there.rules == *rules => {
            record.stats.ref_moves += 1;
            record.answer_ref(text, there.version, to);
            true
        }
        Err(Error::RefMoved { now: found }) => {
            record.stats.ref_races += 1;
            // A ref is never removed, and was read.
            if found
                .as_ref()
                .is_none_or(|r| r.version == expected && r.head != to)
            {
                record.violation(format!(
                    "a lost race on the ref {text} at {expected} found it there: {found:?}"
                ));
            }
            record.check_ref(text, floor, found, "a lost race of a ref");
            true
        }
        Err(Error::Refused(Refusal::NotForward {
            name: refused,
            head,
            to: target,
        })) if refused == *name && target == to => {
            record.stats.ref_refusals += 1;
            if rules.moves != Moves::Forward || record.history.is_ancestor(head, to) {
                record.violation(format!(
                    "the ref {text} was refused a move from {head} to {to}, forward"
                ));
            }
            true
        }
        Err(error) if by_the_disk(&error) => {
            record.stats.failed_calls += 1;
            false
        }
        answer => {
            record.violation(format!(
                "a move of the ref {text} to {to} at {expected}: {answer:?}"
            ));
            false
        }
    }
}

/// A tag at `at`, annotated by `note`: one note in four has no tagger, as git's oldest tags.
fn tag_of(at: ChangesetId, note: Option<u64>) -> Tag {
    Tag {
        changeset: at,
        annotation: note.map(|n| Annotation {
            tagger: (!n.is_multiple_of(4)).then(|| Tagger {
                person: Person {
                    name: "client".into(),
                    email: "client@example.com".into(),
                },
                time: Timestamp {
                    millis: i64::try_from(n).unwrap_or(0),
                    offset_minutes: 60,
                },
            }),
            message: format!("tag {n}\n"),
            extra: BTreeMap::from([("n".to_owned(), n.to_be_bytes().to_vec())]),
        }),
    }
}

/// Makes a new tag at a changeset known for sure, or makes an answered one again, with its
/// value or another.
pub(super) async fn make_tag<M: MetaBackend>(
    engine: &TrialEngine<M>,
    record: &Shared,
    rng: &Mutex<SimRng>,
) -> bool {
    let (draw, again, other) = {
        let mut rng = lock_rng(rng);
        (rng.next_u64(), rng.chance(0.4), rng.chance(0.7))
    };
    let (text, tag, there) = {
        let mut record = lock(record);
        let Some(at) = record.target(draw, None) else {
            return true;
        };
        let answered: Vec<String> = record.tags_answered.iter().cloned().collect();
        if again && !answered.is_empty() {
            let text = answered[usize::try_from(draw % 89).unwrap_or(0) % answered.len()].clone();
            let there = record.tags_sent[&text].clone();
            let tag = if other {
                tag_of(at, Some(draw % 1000 + 1))
            } else {
                there.clone()
            };
            (text, tag, Some(there))
        } else {
            let n = record.next_tag;
            record.next_tag += 1;
            let text = if n.is_multiple_of(2) {
                format!("v{n}")
            } else {
                format!("rel/{n}")
            };
            let tag = tag_of(at, draw.is_multiple_of(3).then_some(n));
            record.tags_sent.insert(text.clone(), tag.clone());
            (text, tag, None)
        }
    };
    let name = RefName::new(text.clone()).unwrap();
    let answer = engine.make_tag(&name, tag.clone()).await;
    let mut record = lock(record);
    match (answer, there) {
        (Ok(()), None) => {
            record.stats.tags += 1;
            if tag.annotation.as_ref().is_some_and(|a| a.tagger.is_none()) {
                record.stats.untagged += 1;
            }
            record.tags_answered.insert(text);
            true
        }
        (Ok(()), Some(there)) if there == tag => true,
        (
            Err(Error::Refused(Refusal::TagExists {
                name: found,
                there: was,
            })),
            Some(there),
        ) if found == name && *was == there && there != tag => {
            record.stats.tag_refusals += 1;
            true
        }
        (Err(error), _) if by_the_disk(&error) => {
            record.stats.failed_calls += 1;
            false
        }
        (answer, there) => {
            record.violation(format!(
                "a making of the tag {text}, {tag:?}, there {there:?}: {answer:?}"
            ));
            false
        }
    }
}

/// Declares the source, builds a batch on a changeset known for sure, puts its contents,
/// makes it known without a head, and maps its changesets; or writes an entry broken on
/// purpose: an answered id again with its changeset or another, a new id to a changeset no
/// one made, or the source declared with another configuration.
pub(super) async fn put_and_map<M: MetaBackend>(
    engine: &TrialEngine<M>,
    record: &Shared,
    rng: &Mutex<SimRng>,
) -> bool {
    let source = SourceName::new(SOURCE).unwrap();
    let (draw, broken) = {
        let mut rng = lock_rng(rng);
        (rng.next_u64(), rng.below(10))
    };
    // Declared at each write: a declaration a crash took back is made again.
    match engine.declare_source(&source, config()).await {
        Ok(()) => {}
        Err(error) => return failed(record, "a declaration", &error),
    }
    if broken == 0 {
        let other = Hash::from_bytes([8; 32]);
        let answer = engine.declare_source(&source, other).await;
        let mut record = lock(record);
        return match answer {
            Err(Error::Refused(Refusal::SourceDeclared {
                source: found,
                recorded,
            })) if found == source && recorded == config() => {
                record.stats.entry_refusals += 1;
                true
            }
            Err(error) if by_the_disk(&error) => {
                record.stats.failed_calls += 1;
                false
            }
            answer => {
                record.violation(format!("a declaration with another hash: {answer:?}"));
                false
            }
        };
    }
    if broken == 1 {
        return map_broken(engine, record, &source, draw).await;
    }
    let batch = {
        let mut record = lock(record);
        let base = record.target(draw, None);
        let mut rng = lock_rng(rng);
        build(&mut record, &mut rng, base)
    };
    if !batch.contents.is_empty() {
        match engine.put_contents(batch.contents.clone()).await {
            Ok(ids) => lock(record).put.extend(ids),
            Err(error) => return failed(record, "a put of contents", &error),
        }
    }
    let answer = engine.put_changesets(batch.bytes.clone()).await;
    let known = {
        let mut record = lock(record);
        match (answer, &batch.refusal) {
            (Ok(ids), None) if ids == batch.ids => {
                record.stats.puts += ids.len();
                record.known.extend(&ids);
                ids
            }
            (Err(Error::Refused(refusal)), Some(expected)) if refusal == *expected => {
                record.stats.refused += 1;
                if let Refusal::Changeset { index, .. } = refusal {
                    record.known.extend(&batch.ids[..index]);
                    batch.ids[..index].to_vec()
                } else {
                    Vec::new()
                }
            }
            (Err(error), _) if by_the_disk(&error) => {
                record.stats.failed_calls += 1;
                return false;
            }
            (answer, refusal) => {
                record.violation(format!(
                    "a put of {:?}, to be refused as {refusal:?}: {answer:?}",
                    batch.ids
                ));
                return false;
            }
        }
    };
    map_new(engine, record, &source, &known).await
}

/// Maps each of `known`, changesets put, from a new id of `source`.
async fn map_new<M: MetaBackend>(
    engine: &TrialEngine<M>,
    record: &Shared,
    source: &SourceName,
    known: &[ChangesetId],
) -> bool {
    if known.is_empty() {
        return true;
    }
    let entries: Vec<(SourceId, ChangesetId)> = {
        let mut record = lock(record);
        known
            .iter()
            .map(|&changeset| {
                let n = record.next_id;
                record.next_id += 1;
                let id = n.to_be_bytes().to_vec();
                record.entries_sent.insert(id.clone(), changeset);
                (SourceId::new(id).unwrap(), changeset)
            })
            .collect()
    };
    let answer = engine.map_ids(source, entries.clone()).await;
    let mut record = lock(record);
    match answer {
        Ok(()) => {
            record.stats.entries += entries.len();
            record
                .entries_answered
                .extend(entries.iter().map(|(id, _)| id.as_bytes().to_vec()));
            true
        }
        Err(error) if by_the_disk(&error) => {
            record.stats.failed_calls += 1;
            false
        }
        answer => {
            record.violation(format!("a write of the map of {entries:?}: {answer:?}"));
            false
        }
    }
}

/// Writes one entry broken on purpose, by `draw`: an answered id again with its changeset,
/// or with another, or a new id to a changeset no one made.
async fn map_broken<M: MetaBackend>(
    engine: &TrialEngine<M>,
    record: &Shared,
    source: &SourceName,
    draw: u64,
) -> bool {
    let (entry, expected) = {
        let mut record = lock(record);
        let answered: Vec<Vec<u8>> = record.entries_answered.iter().cloned().collect();
        let other = record
            .target(draw >> 8, None)
            .filter(|_| draw % 3 != 2 && !answered.is_empty());
        if let Some(other) = other {
            let at = usize::try_from((draw >> 2) % 83).unwrap_or(0) % answered.len();
            let id = answered[at].clone();
            let mapped = record.entries_sent[&id];
            let sid = SourceId::new(id).unwrap();
            if draw.is_multiple_of(3) || other == mapped {
                ((sid, mapped), Ok(()))
            } else {
                let refusal = Refusal::MapConflict {
                    index: 0,
                    id: sid.clone(),
                    mapped,
                    given: other,
                };
                ((sid, other), Err(refusal))
            }
        } else {
            let n = record.next_id;
            record.next_id += 1;
            let id = n.to_be_bytes().to_vec();
            record.entries_sent.insert(id.clone(), stranger());
            let sid = SourceId::new(id).unwrap();
            let refusal = Refusal::MapUnknown {
                index: 0,
                id: sid.clone(),
                changeset: stranger(),
            };
            ((sid, stranger()), Err(refusal))
        }
    };
    let answer = engine.map_ids(source, vec![entry.clone()]).await;
    let mut record = lock(record);
    match (answer, expected) {
        (Ok(()), Ok(())) => true,
        (Err(Error::Refused(found)), Err(expected)) if found == expected => {
            record.stats.entry_refusals += 1;
            true
        }
        (Err(error), _) if by_the_disk(&error) => {
            record.stats.failed_calls += 1;
            false
        }
        (answer, expected) => {
            record.violation(format!(
                "a write of the entry {entry:?}, to answer {expected:?}: {answer:?}"
            ));
            false
        }
    }
}

/// Reads a ref, a few answered tags and entries, and an id never mapped; checks them
/// against what the trial was answered.
pub(super) async fn read_named<M: MetaBackend>(
    engine: &TrialEngine<M>,
    record: &Shared,
    draw: u64,
) -> bool {
    let source = SourceName::new(SOURCE).unwrap();
    let (tags, ids) = {
        let record = lock(record);
        let tags: Vec<String> = record.tags_answered.iter().rev().take(3).cloned().collect();
        let mut ids: Vec<Vec<u8>> = record
            .entries_answered
            .iter()
            .rev()
            .take(usize::try_from(draw % 5).unwrap_or(0) + 1)
            .cloned()
            .collect();
        ids.push(u64::MAX.to_be_bytes().to_vec());
        (tags, ids)
    };
    let sids: Vec<SourceId> = ids
        .iter()
        .map(|id| SourceId::new(id.clone()).unwrap())
        .collect();
    let mapped = match engine.mapped_ids(&source, &sids).await {
        Ok(mapped) => mapped,
        Err(error) => return failed(record, "a read of the map", &error),
    };
    let mut found_tags = Vec::new();
    for text in &tags {
        match engine.tag(&RefName::new(text.clone()).unwrap()).await {
            Ok(found) => found_tags.push(found),
            Err(error) => return failed(record, "a read of a tag", &error),
        }
    }
    let mut record = lock(record);
    record.stats.reads += 1;
    for (id, found) in ids.iter().zip(mapped) {
        let expected = record.entries_sent.get(id).copied();
        let answered = record.entries_answered.contains(id);
        if found != expected.filter(|_| answered) {
            record.violation(format!(
                "the entry {id:02x?} is {found:?}, not {expected:?}"
            ));
        }
    }
    for (text, found) in tags.iter().zip(found_tags) {
        let sent = record.tags_sent.get(text).cloned();
        if found != sent {
            record.violation(format!("the tag {text} is {found:?}, not {sent:?}"));
        }
    }
    true
}

/// Checks the refs, tags and entries of `state` against what the trial was answered: each
/// answered making or move of a ref is in its log, at the version answered, and no ref is
/// before its last; every tag and entry is the one first sent for its name or id, and each
/// answered is there.
pub(super) fn check_named(record: &mut Record, state: &State) {
    let mut broken = Vec::new();
    for (name, version, head) in &record.ref_answered {
        let log = state.ref_logs.get(name).map_or(&[][..], Vec::as_slice);
        if !log
            .iter()
            .any(|(revision, moved)| revision == version && moved.after() == *head)
        {
            broken.push(format!(
                "after opening: the answered move of the ref {name} to {head}, at {version}, \
                 is not in its log"
            ));
        }
    }
    for (name, &(version, head)) in &record.ref_last {
        match state.refs.get(name) {
            Some(&(now, _, at)) if at > version || (at == version && now == head) => {}
            found => broken.push(format!(
                "after opening: the ref {name} is {found:?}, before its last answered move, \
                 {head} at {version}"
            )),
        }
    }
    for (name, tag) in &state.tags {
        if record.tags_sent.get(name) != Some(tag) {
            broken.push(format!(
                "after opening: the tag {name} is {tag:?}, not {:?}",
                record.tags_sent.get(name)
            ));
        }
    }
    for name in &record.tags_answered {
        if !state.tags.contains_key(name) {
            broken.push(format!(
                "after opening: the answered tag {name} is not there"
            ));
        }
    }
    for ((source, id), changeset) in &state.map {
        if source != SOURCE || record.entries_sent.get(id) != Some(changeset) {
            broken.push(format!(
                "after opening: the entry {id:02x?} of {source} is {changeset}, not {:?}",
                record.entries_sent.get(id)
            ));
        }
    }
    for id in &record.entries_answered {
        if !state.map.contains_key(&(SOURCE.to_owned(), id.clone())) {
            broken.push(format!(
                "after opening: the answered entry {id:02x?} is not there"
            ));
        }
    }
    for what in broken {
        record.violation(what);
    }
}
