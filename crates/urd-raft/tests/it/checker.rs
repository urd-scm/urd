//! The checker of linearizability against histories whose verdicts are known: the classic
//! examples of registers, and small random histories against a search of every order.

#![allow(clippy::panic, reason = "test helpers may panic on bad fixtures")]

use std::time::Duration;

use proptest::prelude::*;
use urd_raft::check::{Call, Op, Value, Verdict, check};

fn at(millis: u64) -> Duration {
    Duration::from_millis(millis)
}

/// A call on the register 0, invoked at `invoked` and answered at `answered`, in ms.
fn call(op: Op, invoked: u64, answered: u64) -> Call {
    Call {
        key: 0,
        op,
        invoked: at(invoked),
        answered: Some(at(answered)),
    }
}

/// A call on the register 0 whose answer never came.
fn lost(op: Op, invoked: u64) -> Call {
    Call {
        key: 0,
        op,
        invoked: at(invoked),
        answered: None,
    }
}

fn read(value: Option<Value>) -> Op {
    Op::Read(value)
}

fn cas(expected: Option<Value>, new: Value, done: bool) -> Op {
    Op::Cas {
        expected,
        new,
        done,
    }
}

fn is_linearizable(calls: &[Call]) -> bool {
    match check(calls) {
        Verdict::Linearizable => true,
        Verdict::NotLinearizable { .. } => false,
        Verdict::TooHard { key } => panic!("too hard on register {key}"),
    }
}

#[test]
fn an_empty_history_and_calls_one_after_another_are_linearizable() {
    assert!(is_linearizable(&[]));
    assert!(is_linearizable(&[
        call(read(None), 0, 1),
        call(Op::Write(1), 2, 3),
        call(read(Some(1)), 4, 5),
        call(cas(Some(1), 2, true), 6, 7),
        call(cas(Some(1), 3, false), 8, 9),
        call(read(Some(2)), 10, 11),
    ]));
}

/// Herlihy and Wing's register: a read that overlaps a write may see either value, but once
/// a read saw the new one, no read that starts after it may see the old one.
#[test]
fn a_new_value_seen_is_never_followed_by_the_old_one() {
    // The second read overlaps the first: it may come before the write.
    assert!(is_linearizable(&[
        call(Op::Write(1), 0, 10),
        call(read(Some(1)), 1, 2),
        call(read(None), 1, 4),
    ]));
    // The second read starts after the first ended: it may not.
    assert!(!is_linearizable(&[
        call(Op::Write(1), 0, 10),
        call(read(Some(1)), 1, 2),
        call(read(None), 3, 4),
    ]));
}

/// The stale read: a write answered, then a read that starts later misses it.
#[test]
fn a_read_after_an_answered_write_sees_it() {
    assert!(!is_linearizable(&[
        call(Op::Write(1), 0, 1),
        call(read(None), 2, 3),
    ]));
    assert!(!is_linearizable(&[
        call(Op::Write(1), 0, 1),
        call(Op::Write(2), 2, 3),
        call(read(Some(1)), 4, 5),
    ]));
}

/// Reads of values never written, or in an order no write order explains.
#[test]
fn reads_must_be_explained_by_some_order_of_the_writes() {
    assert!(!is_linearizable(&[call(read(Some(7)), 0, 1)]));
    // Two concurrent writes: reads may see them in either order, but all reads agree.
    assert!(is_linearizable(&[
        call(Op::Write(1), 0, 10),
        call(Op::Write(2), 0, 10),
        call(read(Some(1)), 11, 12),
        call(read(Some(1)), 13, 14),
    ]));
    assert!(!is_linearizable(&[
        call(Op::Write(1), 0, 10),
        call(Op::Write(2), 0, 10),
        call(read(Some(2)), 11, 12),
        call(read(Some(1)), 13, 14),
    ]));
    // While they overlap, one reader may see 1 then 2 while another sees 2: not 2 then 1.
    assert!(is_linearizable(&[
        call(Op::Write(1), 0, 10),
        call(Op::Write(2), 0, 10),
        call(read(Some(1)), 1, 2),
        call(read(Some(2)), 3, 4),
        call(read(Some(2)), 5, 6),
    ]));
    assert!(!is_linearizable(&[
        call(Op::Write(1), 0, 10),
        call(Op::Write(2), 0, 10),
        call(read(Some(1)), 1, 2),
        call(read(Some(2)), 3, 4),
        call(read(Some(1)), 5, 6),
    ]));
}

/// Compare-and-set: two that expect the same value can't both succeed, and one that fails
/// must have seen another value.
#[test]
fn compare_and_set_succeeds_once_and_fails_only_on_another_value() {
    assert!(!is_linearizable(&[
        call(Op::Write(1), 0, 1),
        call(cas(Some(1), 2, true), 2, 5),
        call(cas(Some(1), 3, true), 3, 6),
    ]));
    assert!(is_linearizable(&[
        call(Op::Write(1), 0, 1),
        call(cas(Some(1), 2, true), 2, 5),
        call(cas(Some(1), 3, false), 3, 6),
        call(read(Some(2)), 7, 8),
    ]));
    // Nothing else wrote: a failure is not explained.
    assert!(!is_linearizable(&[
        call(Op::Write(1), 0, 1),
        call(cas(Some(1), 2, false), 2, 3),
    ]));
    // A failure explained by a concurrent write.
    assert!(is_linearizable(&[
        call(Op::Write(1), 0, 1),
        call(Op::Write(5), 2, 4),
        call(cas(Some(1), 2, false), 3, 5),
        call(read(Some(5)), 6, 7),
    ]));
    // Creation: only one of two creators succeeds.
    assert!(!is_linearizable(&[
        call(cas(None, 1, true), 0, 3),
        call(cas(None, 2, true), 1, 4),
    ]));
}

/// A write whose answer never came may have taken effect at any instant after it was
/// invoked, or never: but not before it was invoked.
#[test]
fn a_write_never_answered_may_take_effect_late_or_never() {
    assert!(is_linearizable(&[
        lost(Op::Write(1), 0),
        call(read(None), 5, 6),
        call(read(Some(1)), 100, 101),
        call(read(Some(1)), 200, 201),
    ]));
    assert!(is_linearizable(&[
        lost(Op::Write(1), 0),
        call(read(None), 5, 6)
    ]));
    assert!(!is_linearizable(&[
        call(read(Some(1)), 0, 1),
        lost(Op::Write(1), 2),
    ]));
    // Once seen, it took effect: it can't be undone.
    assert!(!is_linearizable(&[
        lost(Op::Write(1), 0),
        call(read(Some(1)), 5, 6),
        call(read(None), 7, 8),
    ]));
    // A lost compare-and-set took effect only if it could.
    assert!(!is_linearizable(&[
        call(Op::Write(1), 0, 1),
        lost(cas(Some(9), 2, false), 2),
        call(read(Some(2)), 5, 6),
    ]));
    assert!(is_linearizable(&[
        call(Op::Write(1), 0, 1),
        lost(cas(Some(1), 2, false), 2),
        call(read(Some(2)), 5, 6),
    ]));
}

/// Registers are checked apart: each is linearizable on its own.
#[test]
fn registers_are_checked_one_by_one() {
    let mut calls = vec![
        call(Op::Write(1), 0, 1),
        Call {
            key: 1,
            ..call(read(None), 2, 3)
        },
    ];
    assert!(is_linearizable(&calls));
    calls.push(call(read(None), 4, 5));
    assert!(matches!(
        check(&calls),
        Verdict::NotLinearizable { key: 0, .. }
    ));
}

/// Whether some order of `calls` that respects their times explains them: every order
/// tried, for a few calls.
fn brute_force(calls: &[Call]) -> bool {
    fn search(calls: &[Call], done: &mut Vec<bool>, state: Option<Value>) -> bool {
        let known_left = calls
            .iter()
            .zip(done.iter())
            .any(|(call, &done)| !done && call.answered.is_some());
        if !known_left {
            return true;
        }
        for i in 0..calls.len() {
            if done[i] {
                continue;
            }
            // Each call must start before every call not yet placed has ended.
            let first_end = calls
                .iter()
                .zip(done.iter())
                .filter(|(_, done)| !**done)
                .filter_map(|(call, _)| call.answered)
                .min();
            if first_end.is_some_and(|end| calls[i].invoked > end) {
                continue;
            }
            let next = match (calls[i].op, calls[i].answered.is_some()) {
                (Op::Read(value), _) => (value == state).then_some(state),
                (Op::Write(value), _) => Some(Some(value)),
                (Op::Cas { expected, new, .. }, false) => (expected == state).then_some(Some(new)),
                (
                    Op::Cas {
                        expected,
                        new,
                        done,
                    },
                    true,
                ) => {
                    if done {
                        (expected == state).then_some(Some(new))
                    } else {
                        (expected != state).then_some(state)
                    }
                }
            };
            if let Some(next) = next {
                done[i] = true;
                if search(calls, done, next) {
                    return true;
                }
                done[i] = false;
            }
        }
        false
    }
    search(calls, &mut vec![false; calls.len()], None)
}

fn random_op() -> impl Strategy<Value = Op> {
    let value = || prop_oneof![Just(None), (1u64..4).prop_map(Some)];
    prop_oneof![
        value().prop_map(Op::Read),
        (1u64..4).prop_map(Op::Write),
        (value(), 1u64..4, any::<bool>()).prop_map(|(expected, new, done)| Op::Cas {
            expected,
            new,
            done
        }),
    ]
}

fn random_call() -> impl Strategy<Value = Call> {
    (random_op(), 0u64..20, 0u64..8, 0u8..8).prop_map(|(op, invoked, length, lost)| Call {
        key: 0,
        op,
        invoked: at(invoked),
        // A read whose answer was lost is left out of histories; one call in eight of the
        // others loses its answer.
        answered: (lost != 0 || matches!(op, Op::Read(_))).then_some(at(invoked + length)),
    })
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 2000, ..ProptestConfig::default() })]

    /// The checker agrees with a search of every order on small histories.
    #[test]
    fn the_checker_agrees_with_every_order_tried(calls in prop::collection::vec(random_call(), 0..7)) {
        prop_assert_eq!(is_linearizable(&calls), brute_force(&calls), "{:?}", calls);
    }
}
