//! V2 inputs and reference answers for replay against either storage adapter.
//! The oracle replays the original writes in decision order. It knows nothing
//! about composite keys, status lookup, cursor position or garbage collection.

use std::collections::BTreeMap;

pub type Tx = u8;
pub type Key = u8;
pub type Position = u8;
pub type Value = Option<u8>;
pub type Write = (Key, Value);

pub const A: Key = 0;
pub const B: Key = 1;
pub const KEYS: [Key; 2] = [A, B];
pub const FIRST: Position = 7;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Row {
    pub key: Key,
    pub tx: Tx,
    pub value: Value,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Isolation {
    ReadCommitted,
    Snapshot,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Step {
    Begin(Tx, Isolation),
    /// Expected point read fixed by the history, independent of the captured cutoff.
    ExpectRead(Tx, Key, Value),
    /// Release a reader's snapshot without a write or a commit position.
    FinishReadOnly(Tx),
    Write(Tx, Key, Value),
    Install(Tx, Key),
    Dispatch(Tx, Key),
    Link(Tx, Key),
    SettleWithReply(Tx, Key),
    SettleWithoutReply(Tx, Key),
    Submit(Tx),
    Cancel(Tx),
    Commit(Tx),
    Abort(Tx),
    Persist(Tx),
    Deliver(Tx, Key),
    Apply(Tx, Key),
    DeliverAndApply(Tx, Key),
    Open,
    Read(Key),
    Fetch(Key, Tx),
    Process,
    FinishScan,
    Close,
    /// The intent is recorded but the version is still indexed.
    InterruptBeforeMark(Key, Tx),
    /// The version is marked but the removal has not been counted.
    InterruptDelete(Key, Tx),
    /// Negative controls bypass the eligibility check to simulate premature removal.
    ForceMark(Key, Tx),
    CleanAbort(Tx),
    Compact,
}

/// One decision in the append-only reference history, with repeated writes intact.
#[derive(Debug)]
pub struct Commit {
    pub tx: Tx,
    pub writes: Vec<Write>,
}

/// The result preserves the identity of the winning writer even for equal values.
pub fn replay(history: &[Commit], cutoff: Position, private: Option<(Tx, &[Write])>) -> Vec<Row> {
    let mut rows = BTreeMap::new();
    let mut apply = |tx, writes: &[Write]| {
        for &(key, value) in writes {
            if value.is_some() {
                rows.insert(key, Row { key, tx, value });
            } else {
                rows.remove(&key);
            }
        }
    };
    for commit in &history[..usize::from(cutoff - FIRST)] {
        apply(commit.tx, &commit.writes);
    }
    if let Some((tx, writes)) = private {
        apply(tx, writes);
    }
    rows.into_values().collect()
}

/// Enumerate every interleaving preserving program order within each lane.
/// The exact input sequence doubles as a reproducible failure trace for V3.
pub fn schedules(lanes: &[&[Step]], mut check: impl FnMut(&[Step])) -> usize {
    fn visit(
        lanes: &mut [&[Step]],
        trace: &mut Vec<Step>,
        check: &mut impl FnMut(&[Step]),
    ) -> usize {
        let mut count = 0;
        for i in 0..lanes.len() {
            let lane = lanes[i];
            if let Some((&step, rest)) = lane.split_first() {
                lanes[i] = rest;
                trace.push(step);
                count += visit(lanes, trace, check);
                trace.pop();
                lanes[i] = lane;
            }
        }
        if count == 0 {
            check(trace);
            return 1;
        }
        count
    }
    visit(&mut lanes.to_vec(), &mut Vec::new(), &mut check)
}
