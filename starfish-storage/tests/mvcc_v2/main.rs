//! Executable V2 specification for ST-3 visibility and ST-4 compaction.
//! Histories are deterministic, bounded inputs for future adapter replay.
//! Run with `cargo test -p starfish-storage --test mvcc_v2`.

#![forbid(unsafe_code)]

mod history;
mod index;
mod protocol;

use history::Isolation::{ReadCommitted, Snapshot};
use history::Step::*;
use history::{A, B, Row, Step, Tx, Value, schedules};
use index::Status;
use protocol::{Model, Outcome};

/// Position 7 is a committed value. The initial exclusive cutoff is 8.
fn seeded() -> Model {
    let mut m = Model::new();
    m.run(&[
        Begin(0, ReadCommitted),
        Write(0, A, Some(7)),
        Install(0, A),
        Submit(0),
        Commit(0),
        Persist(0),
        DeliverAndApply(0, A),
    ]);
    assert_eq!(m.cutoff, 8);
    m
}

fn prepare(tx: Tx, value: Value) -> [Step; 3] {
    [Write(tx, A, value), Install(tx, A), Submit(tx)]
}

fn publish(tx: Tx) -> [Step; 3] {
    [Commit(tx), Persist(tx), DeliverAndApply(tx, A)]
}

#[test]
fn st3_private_last_write_wins_and_pending_versions_are_invisible() {
    for first in [Some(1), None] {
        for last in [Some(2), None] {
            for commit in [false, true] {
                let mut m = seeded();
                m.run(&[
                    Open,
                    Begin(1, Snapshot),
                    Write(1, A, first),
                    Write(1, A, last),
                    Write(1, B, Some(3)),
                    Install(1, A),
                    Install(1, B),
                    Submit(1),
                ]);
                assert_eq!(m.recovered().1[0].value, Some(7));
                assert!(!m.flush_ready(1));
                if commit {
                    m.run(&[
                        Commit(1),
                        Persist(1),
                        DeliverAndApply(1, A),
                        DeliverAndApply(1, B),
                    ]);
                } else {
                    m.run(&[Abort(1)]);
                }
                m.run(&[Compact, Read(A), Read(B), Close]);
                assert_eq!(m.reads[0].unwrap().value, Some(7));
                assert_eq!(m.reads[1], None);
                assert_eq!(
                    m.index.point(A, m.cutoff).and_then(|r| r.value),
                    if commit { last } else { Some(7) }
                );
                assert_eq!(m.index.point(B, m.cutoff).is_some(), commit);
            }
        }
    }
}

#[test]
fn st3_commit_order_beats_start_order_across_registration_and_gc() {
    // All 3+3+2+1 merges. Both writers start before either decision.
    let mut count = 0;
    for (left, right) in [(None, Some(2)), (Some(1), None), (Some(1), Some(1))] {
        count += schedules(
            &[&publish(1), &publish(2), &[Open, Close], &[Compact]],
            |trace| {
                let mut m = seeded();
                m.run(&[Begin(1, ReadCommitted), Begin(2, ReadCommitted)]);
                m.run(&prepare(1, left));
                m.run(&prepare(2, right));
                m.run(trace);
                assert_eq!(m.cutoff, 10);
                let last = trace
                    .iter()
                    .rev()
                    .find_map(|s| match s {
                        Commit(tx) => Some(*tx),
                        _ => None,
                    })
                    .unwrap();
                let value = if last == 1 { left } else { right };
                assert_eq!(
                    m.index.point(A, 10),
                    value.map(|_| Row {
                        key: A,
                        tx: last,
                        value
                    })
                );
            },
        );
    }
    assert_eq!(count, 3 * 5040);
}

#[test]
fn st3_read_only_transactions_refresh_statements_and_release_snapshots() {
    let mut m = seeded();
    m.run(&[
        Begin(1, Snapshot),
        Begin(2, ReadCommitted),
        ExpectRead(1, A, Some(7)),
        ExpectRead(2, A, Some(7)),
        Begin(3, ReadCommitted),
    ]);
    m.run(&prepare(3, Some(8)));
    m.run(&publish(3));
    m.run(&[
        Compact,
        ExpectRead(1, A, Some(7)),
        ExpectRead(2, A, Some(8)),
    ]);
    let committed = m.recovered();
    assert_eq!(committed.0, 9);
    assert!(!m.can_reply(1) && !m.can_reply(2));
    assert!(!m.flush_ready(1) && !m.flush_ready(2));

    // Keep the read-committed transaction open. Only the snapshot reader
    // can prevent collection of writer 0 between statements.
    m.run(&[FinishReadOnly(1)]);
    assert!(m.flush_ready(1) && !m.flush_ready(2));
    m.run(&[Compact]);
    assert!(!m.index.contains(A, 0));
    assert_eq!(m.removals, 1);
    m.run(&[ExpectRead(2, A, Some(8)), FinishReadOnly(2)]);
    for tx in [1, 2] {
        assert_eq!(m.outcome(tx), Outcome::ReadOnly);
        assert!(m.can_reply(tx));
        assert!(m.flush_ready(tx));
        assert!(!m.index.clog.contains_key(&(A, tx)));
    }
    assert_eq!(m.cutoff, 9);
    assert_eq!(m.recovered(), committed);

    // An unpersisted position reserved by either reader would leave a gap
    // that the live and recovered prefixes above cannot expose.
    m.run(&[Begin(4, ReadCommitted)]);
    m.run(&prepare(4, Some(9)));
    m.run(&publish(4));
    assert_eq!(m.outcome(4), Outcome::Committed(9));
    assert!(m.can_reply(4) && m.flush_ready(4));
    assert_eq!(m.cutoff, 10);
    assert_eq!(m.recovered().0, 10);
}

#[test]
fn st3_read_only_finish_interleaves_with_publication_and_compaction() {
    let count = schedules(
        &[
            &[ExpectRead(1, A, Some(7)), FinishReadOnly(1)],
            &publish(2),
            &[Compact],
        ],
        |trace| {
            let mut m = seeded();
            m.run(&[Begin(1, Snapshot), Begin(2, ReadCommitted)]);
            m.run(&prepare(2, Some(8)));
            let mut finished = false;
            let mut published = false;
            for &step in trace {
                m.run(&[step]);
                finished |= step == FinishReadOnly(1);
                published |= step == DeliverAndApply(2, A);
                assert_eq!(m.can_reply(1), finished);
                assert_eq!(m.flush_ready(1), finished, "read-only flush readiness");
                if step == Compact {
                    // The old row stays until both the snapshot closes
                    // and the new winner becomes visible.
                    assert_eq!(m.index.contains(A, 0), !(finished && published));
                }
            }
            assert_eq!(m.outcome(1), Outcome::ReadOnly);
            assert_eq!(m.outcome(2), Outcome::Committed(8));
            m.run(&[Compact]);
            assert!(!m.index.contains(A, 0));
            assert_eq!(m.removals, 1);
        },
    );
    assert_eq!(count, 60);
}

#[test]
fn st3_snapshot_conflicts_include_tombstones_and_different_cutoffs() {
    for value in [Some(9), None] {
        for (winner, loser) in [(1, 3), (3, 1)] {
            let mut m = seeded();
            m.run(&[
                Begin(1, Snapshot),
                Begin(2, Snapshot),
                Write(2, B, Some(8)),
                Install(2, B),
                Submit(2),
                Commit(2),
                Persist(2),
                DeliverAndApply(2, B),
                Begin(3, Snapshot),
                // Only the later snapshot includes B's commit at position 8.
                ExpectRead(1, B, None),
                ExpectRead(3, B, Some(8)),
            ]);
            m.run(&prepare(winner, value));
            m.run(&prepare(loser, Some(10)));
            m.run(&[Commit(winner), Commit(loser)]);
            assert_eq!(m.outcome(loser), Outcome::Aborted);
            m.run(&[Persist(winner), DeliverAndApply(winner, A), Compact]);
            assert_eq!(m.outcome(winner), Outcome::Committed(9));
            assert_eq!(m.cutoff, 10);
        }
    }
}

#[test]
fn st4_compaction_keeps_the_middle_winner_until_its_snapshot_closes() {
    let mut m = seeded();
    // Transaction 1 pins cutoff 8. The separate reader pins cutoff 9.
    m.run(&[Begin(1, Snapshot), Begin(2, ReadCommitted)]);
    m.run(&prepare(2, Some(8)));
    m.run(&publish(2));
    m.run(&[Open, Begin(3, ReadCommitted)]);
    m.run(&prepare(3, Some(9)));
    m.run(&publish(3));

    m.run(&[Compact, ExpectRead(1, A, Some(7)), Read(A)]);
    assert_eq!(m.cutoff, 10);
    assert_eq!(m.index.point(A, 8).unwrap().tx, 0);
    assert_eq!(m.reads[0].unwrap().tx, 2);
    assert_eq!(m.index.point(A, m.cutoff).unwrap().tx, 3);
    assert_eq!(m.removals, 0);

    m.run(&[Close, Compact, ExpectRead(1, A, Some(7))]);
    assert!(m.index.contains(A, 0));
    assert!(!m.index.contains(A, 2));
    assert!(m.index.contains(A, 3));
    assert_eq!(m.removals, 1);

    m.run(&[Cancel(1), Compact]);
    assert!(!m.index.contains(A, 0));
    assert_eq!(m.index.point(A, m.cutoff).unwrap().tx, 3);
    assert_eq!(m.removals, 2);
}

#[test]
fn st4_delete_still_conflicts_after_the_last_index_entry_is_gone() {
    let mut m = Model::new();
    m.run(&[Begin(1, Snapshot), Begin(2, Snapshot)]);
    m.run(&prepare(2, None));
    m.run(&publish(2));
    m.run(&[Compact]);
    assert!(!m.index.contains(A, 2));
    m.run(&prepare(1, Some(1)));
    m.run(&[Commit(1)]);
    assert_eq!(m.outcome(1), Outcome::Aborted);
}

#[test]
fn st3_tombstone_for_an_absent_key_survives_until_publication() {
    let mut m = Model::new();
    m.run(&[Begin(1, Snapshot)]);
    m.run(&prepare(1, None));
    m.run(&[Compact, Commit(1), DeliverAndApply(1, A), Compact]);
    assert!(m.index.contains(A, 1));
    assert!(!m.can_reply(1));
    m.run(&[Persist(1), Compact]);
    assert!(m.can_reply(1));
    assert!(!m.index.contains(A, 1));
    assert_eq!(m.removals, 1);
}

#[test]
fn st4_abort_cleanup_reconciles_each_writer_independently() {
    let mut m = seeded();
    for tx in [1, 2] {
        m.run(&[
            Begin(tx, Snapshot),
            Write(tx, A, None),
            Install(tx, A),
            Cancel(tx),
        ]);
    }
    m.run(&[InterruptBeforeMark(A, 1), InterruptDelete(A, 2)]);
    assert_eq!(m.removals, 0);
    m.run(&[CleanAbort(2)]);
    assert!(m.index.contains(A, 1) && m.removal_pending(A, 1));
    assert!(!m.index.contains(A, 2) && !m.removal_pending(A, 2));
    assert_eq!(m.removals, 1);

    m.run(&[CleanAbort(1), CleanAbort(1), CleanAbort(2)]);
    assert!(!m.index.contains(A, 1) && !m.removal_pending(A, 1));
    assert_eq!(m.removals, 2);
    assert_eq!(m.index.point(A, m.cutoff).unwrap().tx, 0);
}

#[test]
fn st4_compaction_rechecks_eligibility_before_retrying_a_mark() {
    let mut m = Model::new();
    m.run(&[Begin(1, Snapshot)]);
    m.run(&prepare(1, None));
    m.run(&publish(1));
    // A new snapshot protects the winning tombstone after the first attempt.
    m.run(&[InterruptBeforeMark(A, 1), Open, Compact]);
    assert!(m.index.contains(A, 1) && m.removal_pending(A, 1));
    assert_eq!(m.removals, 0);

    m.run(&[Close, Compact, Compact]);
    assert!(!m.index.contains(A, 1) && !m.removal_pending(A, 1));
    assert_eq!(m.removals, 1);
}

#[test]
fn st4_cached_pending_entry_outlives_interrupted_abort_cleanup() {
    let mut m = seeded();
    m.run(&[Begin(1, Snapshot), Write(1, A, None), Install(1, A), Open]);
    m.run(&[Fetch(A, 1), Cancel(1), InterruptDelete(A, 1)]);
    assert!(!m.index.contains(A, 1));
    assert_eq!(m.removals, 0);
    m.run(&[CleanAbort(1), CleanAbort(1)]);
    assert_eq!(m.removals, 1);
    assert_eq!(m.index.clog[&(A, 1)], Status::Aborted);
    m.run(&[Process, FinishScan, Close, Compact]);
    assert!(!m.index.clog.contains_key(&(A, 1)));
}

#[test]
fn st4_suspended_scan_keeps_its_cutoff_when_a_pending_delete_commits() {
    let mut m = seeded();
    m.run(&[
        Begin(1, Snapshot),
        Write(1, A, None),
        Dispatch(1, A),
        Link(1, A),
        SettleWithReply(1, A),
        Submit(1),
    ]);
    m.run(&[Open, Fetch(A, 1)]);
    m.run(&publish(1));
    m.run(&[Compact, Process, FinishScan, Read(A)]);
    assert_eq!(m.reads[0].unwrap().value, Some(7));
    assert_eq!(m.index.point(A, m.cutoff), None);
    m.run(&[Close, Compact, Compact]);
    assert!(m.index.clog.is_empty());
}

#[test]
fn st4_cached_value_cannot_resurface_after_compaction() {
    for processed in [false, true] {
        let mut m = Model::new();
        m.run(&[Begin(1, ReadCommitted), Begin(2, ReadCommitted)]);
        m.run(&prepare(2, Some(42)));
        m.run(&publish(2));
        m.run(&prepare(1, None));
        m.run(&publish(1));
        m.run(&[Open, Fetch(A, 2)]);
        // The older commit sorts first. Test both a prefetched entry and
        // an owned winner copy after the cursor has advanced past it.
        if processed {
            m.run(&[Process]);
        }
        m.run(&[InterruptDelete(A, 2)]);
        assert!(!m.index.contains(A, 2));
        assert_eq!(m.removals, 0);
        m.run(&[Compact, Compact]);
        assert!(m.index.contains(A, 1));
        assert_eq!(m.removals, 1);
        assert_eq!(m.index.clog[&(A, 2)], Status::Committed(7));
        if !processed {
            m.run(&[Process]);
        }
        m.run(&[FinishScan]);
        assert_eq!(m.index.point(A, m.cutoff), None);
        m.run(&[Close, Compact, Compact]);
        assert!(!m.index.contains(A, 1));
        assert_eq!(m.removals, 2);
        assert!(m.index.clog.is_empty());
    }
}

#[test]
fn st3_cancellation_waits_for_all_dispatched_installs() {
    for late_link in [false, true] {
        let mut m = seeded();
        m.run(&[
            Begin(1, Snapshot),
            Write(1, A, None),
            Write(1, B, Some(8)),
            Dispatch(1, A),
            Dispatch(1, B),
            Link(1, A),
            Cancel(1),
        ]);
        // A linked before cancellation, B is still allowed to link afterwards.
        assert!(!m.flush_ready(1));
        m.run(&[SettleWithoutReply(1, A), Compact]);
        assert!(!m.flush_ready(1));
        assert_eq!(m.outcome(1), Outcome::Pending);
        assert!(m.index.contains(A, 1));
        if late_link {
            m.run(&[Link(1, B), Compact]);
            assert!(m.index.contains(B, 1));
            assert!(!m.flush_ready(1));
        }
        m.run(&[SettleWithoutReply(1, B)]);
        assert_eq!(m.outcome(1), Outcome::Aborted);
        assert!(m.flush_ready(1));
        m.run(&[CleanAbort(1), CleanAbort(1)]);
        assert_eq!(m.removals, 1 + usize::from(late_link));
        assert!(!m.index.contains(A, 1) && !m.index.contains(B, 1));
        assert_eq!(m.recovered().0, 8);
    }
}

#[test]
fn st3_lost_install_reply_aborts_without_caller_cancellation() {
    for linked in [false, true] {
        let mut m = seeded();
        m.run(&[
            Begin(1, Snapshot),
            Write(1, A, None),
            Write(1, B, Some(8)),
            Install(1, A),
            Dispatch(1, B),
        ]);
        if linked {
            m.run(&[Link(1, B)]);
        }
        m.run(&[SettleWithoutReply(1, B)]);
        assert_eq!(m.outcome(1), Outcome::Aborted);
        assert!(m.can_reply(1) && m.flush_ready(1));
        assert_eq!(m.index.clog[&(A, 1)], Status::Aborted);
        m.run(&[CleanAbort(1), CleanAbort(1)]);
        assert_eq!(m.removals, 1 + usize::from(linked));
        assert!(!m.index.contains(A, 1) && !m.index.contains(B, 1));
        // No registered snapshot remains to hold detached status records.
        assert!(!m.index.clog.keys().any(|&(_, tx)| tx == 1));
        assert_eq!(m.recovered().0, 8);
    }
}

#[test]
fn st3_lost_install_reply_waits_for_a_late_link() {
    for settlement in [SettleWithReply(1, B), SettleWithoutReply(1, B)] {
        let mut m = seeded();
        m.run(&[
            Begin(1, Snapshot),
            Write(1, A, None),
            Write(1, B, Some(8)),
            Dispatch(1, A),
            Dispatch(1, B),
            Link(1, A),
            SettleWithoutReply(1, A),
            Compact,
        ]);
        assert!(m.is_aborting(1));
        assert_eq!(m.index.clog[&(A, 1)], Status::Pending);
        assert!(!m.can_reply(1) && !m.flush_ready(1));
        m.run(&[Link(1, B), Compact]);
        assert_eq!(m.index.clog[&(B, 1)], Status::Pending);
        assert_eq!(m.outcome(1), Outcome::Pending);
        m.run(&[settlement]);
        assert_eq!(m.outcome(1), Outcome::Aborted);
        assert!(m.can_reply(1) && m.flush_ready(1));
        m.run(&[CleanAbort(1), CleanAbort(1)]);
        assert_eq!(m.removals, 2);
        assert!(!m.index.contains(A, 1) && !m.index.contains(B, 1));
    }
}

#[test]
fn st3_cancelled_waiter_cannot_change_an_accepted_decision() {
    for commit in [false, true] {
        let decision: &[Step] = if commit { &publish(1) } else { &[Abort(1)] };
        let count = schedules(&[decision, &[Cancel(1)]], |steps| {
            let mut m = seeded();
            m.run(&[Begin(1, Snapshot)]);
            m.run(&prepare(1, Some(8)));
            let mut settled = false;
            for &step in steps {
                m.run(&[step]);
                settled |= matches!(step, Abort(1) | DeliverAndApply(1, A));
                assert_eq!(m.flush_ready(1), settled);
                assert_eq!(m.outcome(1) == Outcome::Pending, !settled);
                m.recovered();
            }
            assert!(!m.can_reply(1));
            assert!(m.flush_ready(1));
            assert_eq!(
                m.outcome(1),
                if commit {
                    Outcome::Committed(8)
                } else {
                    Outcome::Aborted
                }
            );
        });
        assert_eq!(count, decision.len() + 1);
    }
}

fn publication_gap(first: Value) -> Model {
    let mut m = seeded();
    m.run(&[Begin(1, ReadCommitted), Begin(2, ReadCommitted)]);
    m.run(&prepare(1, first));
    m.run(&prepare(2, Some(9)));
    m.run(&[Commit(1), Commit(2), Persist(2), DeliverAndApply(2, A)]);
    m
}

#[test]
fn st3_v1_gaps_block_publication_flush_and_acknowledgement() {
    for [first, last] in [
        [Persist(1), DeliverAndApply(1, A)],
        [DeliverAndApply(1, A), Persist(1)],
    ] {
        let mut m = publication_gap(Some(8));
        m.run(&[Open]);
        assert_eq!(m.cutoff, 8);
        assert_eq!(m.recovered().0, 8);
        assert!(!m.can_reply(2) && !m.flush_ready(2));

        m.run(&[first]);
        assert_eq!(m.recovered().0, if first == Persist(1) { 10 } else { 8 });
        assert_eq!(m.cutoff, 8);
        for tx in [1, 2] {
            assert!(!m.can_reply(tx) && !m.flush_ready(tx));
        }

        m.run(&[last]);
        assert_eq!(m.cutoff, 10);
        for tx in [1, 2] {
            assert!(m.can_reply(tx) && m.flush_ready(tx));
        }
        m.run(&[Read(A), Close]);
        assert_eq!(m.reads[0].unwrap().value, Some(7));
        assert_eq!(m.index.point(A, m.cutoff).unwrap().value, Some(9));
    }
}

#[test]
fn st3_local_application_waits_for_persistence() {
    let mut m = seeded();
    m.run(&[Begin(1, ReadCommitted)]);
    m.run(&prepare(1, None));
    m.run(&[Commit(1), DeliverAndApply(1, A), Compact, Open]);
    assert_eq!(m.cutoff, 8);
    assert_eq!(m.recovered().0, 8);
    assert!(!m.can_reply(1) && !m.flush_ready(1));
    m.run(&[Persist(1), Read(A), Close]);
    assert_eq!(m.reads[0].unwrap().value, Some(7));
    assert!(m.can_reply(1) && m.flush_ready(1));
    assert_eq!(m.index.point(A, m.cutoff), None);
    assert_eq!(m.recovered(), (9, vec![]));
}

fn prepared_shards() -> Model {
    let mut m = Model::new();
    m.run(&[
        Begin(0, Snapshot),
        Write(0, A, Some(10)),
        Write(0, B, Some(20)),
        Install(0, A),
        Install(0, B),
        Submit(0),
        Commit(0),
        Persist(0),
        DeliverAndApply(0, A),
        DeliverAndApply(0, B),
        Begin(1, Snapshot),
        Write(1, A, Some(11)),
        Write(1, B, Some(21)),
    ]);
    m
}

#[test]
fn st3_conflict_on_the_second_key_aborts_both_prepared_versions() {
    let mut m = prepared_shards();
    m.run(&[
        Install(1, A),
        Install(1, B),
        Submit(1),
        // Only B conflicts with the writer's snapshot at cutoff 8.
        Begin(2, Snapshot),
        Write(2, B, Some(22)),
        Install(2, B),
        Submit(2),
        Commit(2),
        Persist(2),
        DeliverAndApply(2, B),
        Commit(1),
    ]);
    assert_eq!(m.outcome(2), Outcome::Committed(8));
    assert_eq!(m.outcome(1), Outcome::Aborted);
    for key in [A, B] {
        assert_eq!(m.index.clog[&(key, 1)], Status::Aborted);
    }

    // The original A and the competing B are the only visible winners.
    let expected = [
        Row {
            key: A,
            tx: 0,
            value: Some(10),
        },
        Row {
            key: B,
            tx: 2,
            value: Some(22),
        },
    ];
    m.run(&[Open, Read(A), Read(B), Close]);
    assert_eq!(m.reads, expected.map(Some));
    assert_eq!(m.recovered(), (9, expected.to_vec()));

    m.run(&[CleanAbort(1), CleanAbort(1)]);
    assert_eq!(m.removals, 2);
    for key in [A, B] {
        assert!(!m.index.contains(key, 1));
    }
}

#[test]
fn st3_delivery_does_not_mean_the_shard_has_applied_the_commit() {
    let mut m = prepared_shards();
    m.run(&[
        Install(1, A),
        Install(1, B),
        Submit(1),
        Commit(1),
        Persist(1),
        Deliver(1, A),
        Deliver(1, B),
        Apply(1, A),
        Open,
        Read(A),
    ]);
    assert_eq!(m.index.clog[&(A, 1)], Status::Committed(8));
    assert_eq!(m.index.clog[&(B, 1)], Status::Pending);
    assert_eq!(m.cutoff, 8);
    assert!(!m.can_reply(1));
    m.run(&[Apply(1, B), Read(B), Close]);
    assert_eq!(m.reads[0].unwrap().value, Some(10));
    assert_eq!(m.reads[1].unwrap().value, Some(20));
    assert!(m.can_reply(1));
    assert_eq!(m.cutoff, 9);
}

#[test]
fn st3_persistence_publishes_both_applied_shards_without_another_apply() {
    let mut m = prepared_shards();
    m.run(&[
        Install(1, A),
        Install(1, B),
        Submit(1),
        Commit(1),
        DeliverAndApply(1, A),
        DeliverAndApply(1, B),
        Open,
        Read(A),
    ]);
    assert_eq!(m.cutoff, 8);
    assert_eq!(m.recovered().0, 8);
    assert!(!m.can_reply(1) && !m.flush_ready(1));
    assert_eq!(m.reads[0].unwrap().value, Some(10));

    m.run(&[Persist(1)]);
    assert_eq!(m.cutoff, 9);
    assert!(m.can_reply(1) && m.flush_ready(1));
    m.run(&[Read(B), Close]);
    assert_eq!(m.reads[1].unwrap().value, Some(20));
    m.run(&[Open, Read(A), Read(B), Close]);
    assert_eq!(m.reads[0].unwrap().value, Some(11));
    assert_eq!(m.reads[1].unwrap().value, Some(21));
    assert_eq!(m.recovered().0, 9);
}

#[test]
fn st3_two_shards_share_one_cutoff_through_staggered_delivery() {
    let orders = [[A, B], [B, A]];
    let mut outcomes = vec![vec![Abort(1)]];
    // Delivery on each shard precedes its own apply. Neither shard waits
    // for the other to receive the decision before applying it locally.
    let transitions = schedules(
        &[&[Deliver(1, A), Apply(1, A)], &[Deliver(1, B), Apply(1, B)]],
        |steps| {
            let mut commit = vec![Commit(1), Persist(1)];
            commit.extend_from_slice(steps);
            outcomes.push(commit);
        },
    );
    assert_eq!(transitions, 6);
    let mut count = 0;
    for [first, second] in orders {
        for [x, y] in orders {
            for outcome in &outcomes {
                let mut writer = vec![Install(1, first), Install(1, second), Submit(1)];
                writer.extend_from_slice(outcome);
                count += schedules(&[&writer, &[Open, Read(x), Read(y), Close]], |steps| {
                    let mut m = prepared_shards();
                    m.run(steps);
                    let before_open = &steps[..steps.iter().position(|s| *s == Open).unwrap()];
                    let new =
                        before_open.contains(&Apply(1, A)) && before_open.contains(&Apply(1, B));
                    let tx = u8::from(new);
                    assert_eq!(
                        m.reads,
                        [x, y].map(|key| Some(Row {
                            key,
                            tx,
                            value: Some((key + 1) * 10 + tx),
                        }))
                    );
                    let recovered_writer = u8::from(steps.contains(&Persist(1)));
                    assert_eq!(
                        m.recovered().1,
                        [A, B].map(|key| Row {
                            key,
                            tx: recovered_writer,
                            value: Some((key + 1) * 10 + recovered_writer),
                        })
                    );
                });
            }
        }
    }
    assert_eq!(count, 4 * (6 * 715 + 70));
}

// Negative controls. Verify the intended invariant, not just any panic.
#[test]
#[should_panic(expected = "read-only finish with private writes")]
fn rejects_read_only_finish_with_a_private_tombstone() {
    let mut m = Model::new();
    m.run(&[Begin(1, Snapshot), Write(1, A, None)]);
    m.expect_rejection(FinishReadOnly(1));
}

#[test]
#[should_panic(expected = "read-only finish outside editing")]
fn rejects_read_only_finish_after_installation() {
    let mut m = Model::new();
    m.run(&[Begin(1, Snapshot), Write(1, A, Some(1)), Install(1, A)]);
    m.expect_rejection(FinishReadOnly(1));
}

#[test]
#[should_panic(expected = "read-only finish outside editing")]
fn rejects_read_only_finish_after_abort() {
    let mut m = Model::new();
    m.run(&[Begin(1, Snapshot), Abort(1)]);
    m.expect_rejection(FinishReadOnly(1));
}

#[test]
#[should_panic(expected = "read-only finish outside editing")]
fn rejects_a_second_read_only_finish() {
    let mut m = Model::new();
    m.run(&[Begin(1, Snapshot), FinishReadOnly(1)]);
    m.expect_rejection(FinishReadOnly(1));
}

// Both decisions would become visible together. Check that the corrupted
// first decision never publishes, then let should_panic check the cause.
fn reject_first_publication(mut m: Model) -> ! {
    let cutoff = m.cutoff;
    let failure = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        m.expect_rejection(Persist(1));
    }))
    .expect_err("corrupted version accepted");
    assert_eq!(m.cutoff, cutoff, "published a corrupted decision");
    std::panic::resume_unwind(failure)
}

#[test]
#[should_panic(expected = "ST-3 publication payload")]
fn rejects_overwritten_tombstone_corruption_at_publication() {
    let mut m = publication_gap(None);
    m.run(&[DeliverAndApply(1, A)]);
    m.index.corrupt_row(A, 1, |row| row.value = Some(8));
    reject_first_publication(m);
}

#[test]
#[should_panic(expected = "ST-3 prepared version identity")]
fn rejects_a_different_writer_under_the_prepared_key() {
    let mut m = publication_gap(Some(8));
    m.run(&[DeliverAndApply(1, A)]);
    m.index.corrupt_row(A, 1, |row| row.tx = 2);
    reject_first_publication(m);
}

#[test]
#[should_panic(expected = "ST-3 prepared version identity")]
fn rejects_a_different_user_key_under_the_prepared_key() {
    let mut m = publication_gap(Some(8));
    m.run(&[DeliverAndApply(1, A)]);
    m.index.corrupt_row(A, 1, |row| row.key = B);
    reject_first_publication(m);
}

#[test]
#[should_panic(expected = "ST-3 publication position")]
fn rejects_overwritten_participant_position_at_publication() {
    let mut m = publication_gap(Some(8));
    m.run(&[DeliverAndApply(1, A)]);
    m.index.clog.insert((A, 1), Status::Committed(7));
    reject_first_publication(m);
}

#[test]
#[should_panic(expected = "ST-3 missing prepared version")]
fn rejects_removal_of_a_prepared_tombstone_for_an_absent_key() {
    let mut m = Model::new();
    m.run(&[Begin(1, Snapshot)]);
    m.run(&prepare(1, None));
    // Reads of A return absence both with and without the tombstone.
    m.expect_rejection(ForceMark(A, 1));
}

#[test]
#[should_panic(expected = "ST-3 missing prepared version")]
fn rejects_removal_after_local_application_before_publication() {
    let mut m = Model::new();
    m.run(&[Begin(1, Snapshot)]);
    m.run(&prepare(1, None));
    m.run(&[Commit(1), DeliverAndApply(1, A)]);
    m.expect_rejection(ForceMark(A, 1));
}

#[test]
#[should_panic(expected = "ST-3 missing prepared version")]
fn rejects_missing_tombstone_when_persistence_unblocks_two_decisions() {
    let mut m = Model::new();
    m.run(&[Begin(1, ReadCommitted)]);
    m.run(&prepare(1, Some(1)));
    m.run(&[
        Commit(1),
        DeliverAndApply(1, A),
        Begin(2, ReadCommitted),
        Write(2, A, Some(2)),
        Write(2, B, None),
        Install(2, A),
        Install(2, B),
        Submit(2),
        Commit(2),
        Persist(2),
        DeliverAndApply(2, A),
        DeliverAndApply(2, B),
    ]);
    assert_eq!(m.outcome(2), Outcome::Pending);

    // Inject the loss with no intervening step check. Persist(1) would
    // publish both decisions, and reads of B would still report absence.
    assert!(m.index.mark(B, 2));
    m.expect_rejection(Persist(1));
}

#[test]
#[should_panic(expected = "V2 forbids redispatch of the same installation")]
fn rejects_duplicate_dispatch_while_in_flight() {
    let mut m = seeded();
    m.run(&[Begin(1, Snapshot), Write(1, A, None), Dispatch(1, A)]);
    m.expect_rejection(Dispatch(1, A));
}

#[test]
#[should_panic(expected = "V2 forbids installation after preparation stops")]
fn rejects_redispatch_after_losing_an_insert_reply() {
    let mut m = seeded();
    m.run(&[
        Begin(1, Snapshot),
        Write(1, A, None),
        Dispatch(1, A),
        Link(1, A),
        SettleWithoutReply(1, A),
    ]);
    m.expect_rejection(Dispatch(1, A));
}

#[test]
#[should_panic(expected = "ST-3 publication")]
fn rejects_a_cutoff_beyond_a_persistence_gap() {
    let mut m = seeded();
    m.run(&[Begin(1, ReadCommitted)]);
    m.run(&prepare(1, Some(8)));
    m.run(&[Commit(1), DeliverAndApply(1, A)]);
    m.cutoff = 9;
    m.expect_rejection(Open);
}

#[test]
#[should_panic(expected = "ST-3 point")]
fn rejects_removal_of_a_registered_readers_only_version() {
    let mut m = seeded();
    m.run(&[Open, Begin(1, ReadCommitted)]);
    m.run(&prepare(1, None));
    m.run(&publish(1));
    // Deliberately bypass eligibility while the first snapshot still needs A.
    m.expect_rejection(ForceMark(A, 0));
}
