//! The messages of `urd.meta.v1` to and from the store's own types, both ways, for the
//! service and its client alike.

use std::ops::Bound;

use connectrpc::ConnectError;
use urd_meta::{Cond, Entry, InvalidTxn, Key, KeyRange, Outcome, Part, Txn, Write};

use super::pb;
use super::pb::__buffa::oneof::{txn_response, write};

/// The request of `txn` to the group `group`.
pub(crate) fn txn_request(group: u64, txn: &Txn) -> pb::TxnRequest {
    let conditions = txn
        .conditions
        .iter()
        .map(|cond| match cond {
            Cond::Absent(key) => pb::Condition {
                key: key.clone(),
                version: None,
                ..Default::default()
            },
            Cond::VersionEq(key, version) => pb::Condition {
                key: key.clone(),
                version: Some(*version),
                ..Default::default()
            },
        })
        .collect();
    let writes = txn
        .writes
        .iter()
        .map(|w| pb::Write {
            write: Some(match w {
                Write::Put(key, value) => pb::Put {
                    key: key.clone(),
                    value: value.clone(),
                    ..Default::default()
                }
                .into(),
                Write::Delete(key) => pb::Delete {
                    key: key.clone(),
                    ..Default::default()
                }
                .into(),
                Write::Append { prefix, value } => pb::Append {
                    prefix: prefix.clone(),
                    value: value.clone(),
                    ..Default::default()
                }
                .into(),
            }),
            ..Default::default()
        })
        .collect();
    pb::TxnRequest {
        group,
        conditions,
        writes,
        ..Default::default()
    }
}

/// The transaction of `request`.
///
/// # Errors
///
/// `invalid_argument` if a write has no kind.
pub(crate) fn txn_of(request: pb::TxnRequest) -> Result<Txn, ConnectError> {
    let conditions = request
        .conditions
        .into_iter()
        .map(|cond| match cond.version {
            Some(version) => Cond::VersionEq(cond.key, version),
            None => Cond::Absent(cond.key),
        })
        .collect();
    let writes = request
        .writes
        .into_iter()
        .enumerate()
        .map(|(at, w)| match w.write {
            Some(write::Write::Put(put)) => Ok(Write::Put(put.key, put.value)),
            Some(write::Write::Delete(delete)) => Ok(Write::Delete(delete.key)),
            Some(write::Write::Append(append)) => Ok(Write::Append {
                prefix: append.prefix,
                value: append.value,
            }),
            None => Err(ConnectError::invalid_argument(format!(
                "write {at} has no kind: a put, a delete or an append"
            ))),
        })
        .collect::<Result<_, _>>()?;
    Ok(Txn::new(conditions, writes))
}

/// The outcome of a transaction, as answered.
pub(crate) fn outcome(outcome: &Outcome) -> txn_response::Outcome {
    match outcome {
        Outcome::Committed { revision } => txn_response::Outcome::Committed(*revision),
        Outcome::Conflict { failed } => pb::Conflict {
            failed: failed
                .iter()
                .map(|&at| u32::try_from(at).unwrap_or(u32::MAX))
                .collect(),
            ..Default::default()
        }
        .into(),
    }
}

/// Why a transaction breaks a rule, as answered.
pub(crate) fn invalid(why: &InvalidTxn) -> txn_response::Outcome {
    let wide = |n: usize| u64::try_from(n).unwrap_or(u64::MAX);
    let (rule, condition, at, len, max, second) = match *why {
        InvalidTxn::TooManyOps { count, max } => {
            (pb::Rule::RULE_TOO_MANY_OPS, false, 0, count, max, 0)
        }
        InvalidTxn::KeyLength { at, len, max } => match at {
            Part::Condition(at) => (pb::Rule::RULE_KEY_LENGTH, true, at, len, max, 0),
            Part::Write(at) => (pb::Rule::RULE_KEY_LENGTH, false, at, len, max, 0),
        },
        InvalidTxn::ValueTooLong { at, len, max } => {
            (pb::Rule::RULE_VALUE_TOO_LONG, false, at, len, max, 0)
        }
        InvalidTxn::PrefixTooLong { at, len, max } => {
            (pb::Rule::RULE_PREFIX_TOO_LONG, false, at, len, max, 0)
        }
        InvalidTxn::TooLarge { bytes, max } => (pb::Rule::RULE_TOO_LARGE, false, 0, bytes, max, 0),
        InvalidTxn::KeyWrittenTwice { first, second } => {
            (pb::Rule::RULE_KEY_WRITTEN_TWICE, false, first, 0, 0, second)
        }
    };
    pb::Invalid {
        rule: rule.into(),
        condition,
        at: wide(at),
        len: wide(len),
        max: wide(max),
        second: wide(second),
        ..Default::default()
    }
    .into()
}

/// The answer to a transaction: its outcome, or why it breaks a rule.
///
/// # Errors
///
/// `internal` if the answer holds neither, or a rule this version does not know.
pub(crate) fn answer(
    outcome: Option<txn_response::Outcome>,
) -> Result<Result<Outcome, InvalidTxn>, ConnectError> {
    let narrow = |n: u64| usize::try_from(n).unwrap_or(usize::MAX);
    match outcome {
        Some(txn_response::Outcome::Committed(revision)) => Ok(Ok(Outcome::Committed { revision })),
        Some(txn_response::Outcome::Conflict(conflict)) => Ok(Ok(Outcome::Conflict {
            failed: conflict.failed.iter().map(|&at| at as usize).collect(),
        })),
        Some(txn_response::Outcome::Invalid(invalid)) => {
            let (at, len, max) = (narrow(invalid.at), narrow(invalid.len), narrow(invalid.max));
            let why = match invalid.rule.as_known() {
                Some(pb::Rule::RULE_TOO_MANY_OPS) => InvalidTxn::TooManyOps { count: len, max },
                Some(pb::Rule::RULE_KEY_LENGTH) => InvalidTxn::KeyLength {
                    at: if invalid.condition {
                        Part::Condition(at)
                    } else {
                        Part::Write(at)
                    },
                    len,
                    max,
                },
                Some(pb::Rule::RULE_VALUE_TOO_LONG) => InvalidTxn::ValueTooLong { at, len, max },
                Some(pb::Rule::RULE_PREFIX_TOO_LONG) => InvalidTxn::PrefixTooLong { at, len, max },
                Some(pb::Rule::RULE_TOO_LARGE) => InvalidTxn::TooLarge { bytes: len, max },
                Some(pb::Rule::RULE_KEY_WRITTEN_TWICE) => InvalidTxn::KeyWrittenTwice {
                    first: at,
                    second: narrow(invalid.second),
                },
                Some(pb::Rule::RULE_UNSPECIFIED) | None => {
                    return Err(ConnectError::internal(
                        "the node answered a rule of the store this version does not know",
                    ));
                }
            };
            Ok(Err(why))
        }
        None => Err(ConnectError::internal(
            "the node answered a transaction with no outcome",
        )),
    }
}

/// The range `range` as sent.
pub(crate) fn range(range: &KeyRange) -> pb::Range {
    let bound = |bound: &Bound<Key>| match bound {
        Bound::Included(key) => Some(pb::Bound {
            key: key.clone(),
            inclusive: true,
            ..Default::default()
        }),
        Bound::Excluded(key) => Some(pb::Bound {
            key: key.clone(),
            inclusive: false,
            ..Default::default()
        }),
        Bound::Unbounded => None,
    };
    pb::Range {
        start: bound(&range.start).into(),
        end: bound(&range.end).into(),
        ..Default::default()
    }
}

/// The range `range` names: every key if none.
pub(crate) fn range_of(range: Option<&pb::Range>) -> KeyRange {
    let bound = |bound: Option<&pb::Bound>| match bound {
        Some(bound) if bound.inclusive => Bound::Included(bound.key.clone()),
        Some(bound) => Bound::Excluded(bound.key.clone()),
        None => Bound::Unbounded,
    };
    match range {
        Some(range) => KeyRange::new(bound(range.start.as_option()), bound(range.end.as_option())),
        None => KeyRange::all(),
    }
}

/// An entry as sent.
pub(crate) fn entry(entry: &Entry) -> pb::Entry {
    pb::Entry {
        value: entry.value.clone(),
        version: entry.version,
        ..Default::default()
    }
}

/// The entry sent as `entry`.
pub(crate) fn entry_of(entry: &pb::Entry) -> Entry {
    Entry {
        value: entry.value.clone(),
        version: entry.version,
    }
}

/// A node's number as sent: 16 hexadecimal digits.
pub(crate) fn node(node: u64) -> String {
    format!("{node:016x}")
}

/// The number of the node `text` names.
pub(crate) fn node_of(text: &str) -> Option<u64> {
    u64::from_str_radix(text, 16).ok().filter(|&node| node != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_transaction_and_every_rule_read_back_as_sent() {
        let txn = Txn::new(
            vec![
                Cond::Absent(b"a".to_vec()),
                Cond::VersionEq(b"b".to_vec(), 3),
            ],
            vec![
                Write::Put(b"a".to_vec(), b"1".to_vec()),
                Write::Delete(b"b".to_vec()),
                Write::Append {
                    prefix: b"l/".to_vec(),
                    value: Vec::new(),
                },
            ],
        );
        assert_eq!(txn_of(txn_request(7, &txn)).unwrap(), txn);
        let rules = [
            InvalidTxn::TooManyOps { count: 9, max: 8 },
            InvalidTxn::KeyLength {
                at: Part::Condition(1),
                len: 0,
                max: 4,
            },
            InvalidTxn::KeyLength {
                at: Part::Write(2),
                len: 9,
                max: 4,
            },
            InvalidTxn::ValueTooLong {
                at: 1,
                len: 10,
                max: 5,
            },
            InvalidTxn::PrefixTooLong {
                at: 0,
                len: 9,
                max: 1,
            },
            InvalidTxn::TooLarge { bytes: 99, max: 9 },
            InvalidTxn::KeyWrittenTwice {
                first: 0,
                second: 2,
            },
        ];
        for why in rules {
            assert_eq!(answer(Some(invalid(&why))).unwrap(), Err(why));
        }
        let conflict = Outcome::Conflict { failed: vec![0, 2] };
        assert_eq!(answer(Some(outcome(&conflict))).unwrap(), Ok(conflict));
    }

    #[test]
    fn a_range_reads_back_as_sent() {
        let ranges = [
            KeyRange::all(),
            KeyRange::prefix(b"l/"),
            KeyRange::new(
                Bound::Excluded(b"a".to_vec()),
                Bound::Included(b"c".to_vec()),
            ),
        ];
        for sent in ranges {
            assert_eq!(range_of(Some(&range(&sent))), sent);
        }
    }
}
