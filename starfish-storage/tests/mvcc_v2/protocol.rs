//! V2 state transitions. Decisions serialize validation, but delivery to
//! each participant and durability can lag independently. No real WAL or
//! reactor runs here. Each key represents a different shard.

use super::history::{
    Commit, FIRST, Isolation, KEYS, Key, Position, Row, Step, Tx, Value, Write, replay,
};
use super::index::{Index, Scan, Status};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use std::rc::Rc;

#[derive(Debug, PartialEq)]
enum Phase {
    Editing,
    Installing,
    Aborting,
    Submitted,
    Aborted,
    ReadOnly,
    Committed(Position),
}

/// A successful reader has no participant CLOG entry or commit position.
#[derive(Debug, PartialEq)]
pub enum Outcome {
    Pending,
    Aborted,
    ReadOnly,
    Committed(Position),
}

struct Transaction {
    snapshot: Option<Position>,
    original: Vec<Write>,
    writes: BTreeMap<Key, Value>,
    attempted: BTreeSet<Key>,
    in_flight: BTreeSet<Key>,
    replies: BTreeSet<Key>,
    phase: Phase,
    waiting: bool,
    persisted: bool,
    delivered: BTreeSet<Key>,
    applied: BTreeSet<Key>,
}

impl Transaction {
    fn ready(&self) -> bool {
        self.persisted && self.writes.keys().all(|k| self.applied.contains(k))
    }
}

pub struct Model {
    pub index: Index,
    transactions: BTreeMap<Tx, Transaction>,
    decisions: Vec<Commit>,
    // Keep conflict evidence even when compaction drops a winning tombstone.
    last_write: BTreeMap<Key, Position>,
    pub cutoff: Position,
    reader: Option<Position>,
    scan: Option<Scan>,
    cached: Option<Rc<Row>>,
    pub reads: Vec<Option<Row>>,
    pending_removals: BTreeSet<(Key, Tx)>,
    pub removals: usize,
    trace: Vec<Step>,
    report_failure: bool,
}

impl Drop for Model {
    fn drop(&mut self) {
        if self.report_failure && std::thread::panicking() {
            let _ = writeln!(std::io::stderr().lock(), "V2 history: {:?}", self.trace);
        }
    }
}

impl Model {
    pub fn new() -> Self {
        Self {
            index: Index::default(),
            transactions: BTreeMap::new(),
            decisions: vec![],
            last_write: BTreeMap::new(),
            cutoff: FIRST,
            reader: None,
            scan: None,
            cached: None,
            reads: vec![],
            pending_removals: BTreeSet::new(),
            removals: 0,
            trace: vec![],
            report_failure: true,
        }
    }

    /// A negative control expects this step to panic. Keep successful
    /// test output free of replay traces from these intentional failures.
    pub fn expect_rejection(&mut self, step: Step) {
        self.report_failure = false;
        self.run(&[step]);
    }

    pub fn run(&mut self, steps: &[Step]) {
        for &step in steps {
            if let Step::DeliverAndApply(tx, key) = step {
                self.run(&[Step::Deliver(tx, key), Step::Apply(tx, key)]);
                continue;
            }
            self.trace.push(step);
            self.apply(step);
            self.check();
        }
    }

    fn txn(&mut self, tx: Tx) -> &mut Transaction {
        self.transactions.get_mut(&tx).unwrap()
    }

    fn apply(&mut self, step: Step) {
        use Step::*;
        match step {
            Begin(tx, isolation) => {
                let transaction = Transaction {
                    snapshot: (isolation == Isolation::Snapshot).then_some(self.cutoff),
                    original: vec![],
                    writes: BTreeMap::new(),
                    attempted: BTreeSet::new(),
                    in_flight: BTreeSet::new(),
                    replies: BTreeSet::new(),
                    phase: Phase::Editing,
                    waiting: true,
                    persisted: false,
                    delivered: BTreeSet::new(),
                    applied: BTreeSet::new(),
                };
                assert!(self.transactions.insert(tx, transaction).is_none());
            }
            ExpectRead(tx, key, expected) => {
                assert_eq!(
                    self.private_point(tx, key).and_then(|row| row.value),
                    expected,
                    "ST-3 transaction {tx} reading key {key}"
                );
            }
            FinishReadOnly(tx) => {
                let t = self.txn(tx);
                assert_eq!(t.phase, Phase::Editing, "read-only finish outside editing");
                assert!(
                    t.original.is_empty(),
                    "read-only finish with private writes"
                );
                t.snapshot = None;
                t.phase = Phase::ReadOnly;
            }
            Write(tx, key, value) => {
                assert!(KEYS.contains(&key));
                let t = self.txn(tx);
                assert_eq!(t.phase, Phase::Editing);
                t.original.push((key, value));
                t.writes.insert(key, value);
            }
            Install(tx, key) | Dispatch(tx, key) => {
                let t = self.txn(tx);
                assert!(
                    matches!(t.phase, Phase::Editing | Phase::Installing),
                    "V2 forbids installation after preparation stops"
                );
                t.phase = Phase::Installing;
                let value = t.writes[&key];
                assert!(
                    t.attempted.insert(key),
                    "V2 forbids redispatch of the same installation"
                );
                if step == Dispatch(tx, key) {
                    t.in_flight.insert(key);
                } else {
                    t.replies.insert(key);
                    self.index.install(Row { tx, key, value });
                }
            }
            Link(tx, key) => {
                let t = self.txn(tx);
                assert!(t.in_flight.contains(&key));
                let value = t.writes[&key];
                self.index.install(Row { tx, key, value });
            }
            SettleWithReply(tx, key) | SettleWithoutReply(tx, key) => {
                let replied = step == SettleWithReply(tx, key);
                if replied {
                    self.require_prepared_version(tx, key);
                }
                let t = self.txn(tx);
                assert!(t.in_flight.remove(&key));
                if replied {
                    t.replies.insert(key);
                }
                // A missing reply stops preparation even if the caller is
                // still waiting. A later success must finish an existing
                // abort once all outstanding installs have settled.
                if !replied || t.phase == Phase::Aborting {
                    self.abort(tx);
                }
            }
            Submit(tx) => {
                let t = self.txn(tx);
                assert_eq!(t.phase, Phase::Installing);
                assert!(t.in_flight.is_empty());
                assert_eq!(t.replies.len(), t.writes.len());
                t.phase = Phase::Submitted;
            }
            Cancel(tx) => {
                let t = self.txn(tx);
                t.waiting = false;
                // An accepted submission can still commit after the waiter leaves.
                if matches!(t.phase, Phase::Editing | Phase::Installing) {
                    self.abort(tx);
                }
            }
            Abort(tx) => self.abort(tx),
            Commit(tx) => self.decide(tx),
            Persist(tx) => {
                let t = self.txn(tx);
                assert!(matches!(t.phase, Phase::Committed(_)));
                t.persisted = true;
            }
            Deliver(tx, key) => {
                let t = self.txn(tx);
                assert!(matches!(t.phase, Phase::Committed(_)) && t.writes.contains_key(&key));
                t.delivered.insert(key);
            }
            Apply(tx, key) => {
                self.require_prepared_version(tx, key);
                let t = self.txn(tx);
                let Phase::Committed(position) = t.phase else {
                    panic!("participant applied an undecided transaction");
                };
                assert!(t.delivered.contains(&key) && t.applied.insert(key));
                self.index
                    .clog
                    .insert((key, tx), Status::Committed(position));
            }
            DeliverAndApply(..) => unreachable!("expanded by run"),
            Open => {
                assert!(self.reader.replace(self.cutoff).is_none());
                self.reads.clear();
            }
            Read(key) => {
                let cutoff = self.reader.unwrap();
                self.reads.push(self.index.point(key, cutoff));
            }
            Fetch(key, tx) => {
                let cutoff = self.reader.unwrap();
                let scan = self.scan.get_or_insert_with(|| Scan::new(cutoff));
                let row = scan.fetch(&self.index).unwrap();
                assert_eq!((row.key, row.tx), (key, tx));
                assert!(self.cached.replace(row).is_none());
            }
            Process => {
                let row = self.cached.take().unwrap();
                self.scan.as_mut().unwrap().process(&self.index, row);
            }
            FinishScan => {
                assert!(self.cached.is_none());
                let rows = self.scan.take().unwrap().finish(&self.index, None);
                assert_eq!(rows, replay(&self.decisions, self.reader.unwrap(), None));
            }
            Close => {
                assert!(self.reader.take().is_some());
                self.cached = None;
                self.scan = None;
            }
            InterruptBeforeMark(key, tx) | InterruptDelete(key, tx) => {
                assert!(self.obsolete_versions().contains(&(key, tx)));
                if step == InterruptBeforeMark(key, tx) {
                    self.record_removal_intent(key, tx);
                } else {
                    self.request_removal(key, tx);
                }
            }
            ForceMark(key, tx) => assert!(self.index.mark(key, tx)),
            CleanAbort(tx) => self.clean_abort(tx),
            Compact => {
                for (key, tx) in self.obsolete_versions() {
                    self.request_removal(key, tx);
                }
                self.finish_cleanup();
            }
        }
        // A later decision can become ready before the head of the queue.
        while let Some(c) = self.decisions.get(usize::from(self.cutoff - FIRST)) {
            if !self.transactions[&c.tx].ready() {
                break;
            }
            // A later decision in this batch can hide an earlier one.
            // Derive the final payload from the original write history.
            for key in KEYS {
                let Some(&(_, value)) = c.writes.iter().rev().find(|&&(k, _)| k == key) else {
                    continue;
                };
                let row = self.require_prepared_version(c.tx, key);
                assert_eq!(
                    row.value, value,
                    "ST-3 publication payload for {key}, tx {}",
                    c.tx
                );
                assert_eq!(
                    self.index.clog.get(&(key, c.tx)),
                    Some(&Status::Committed(self.cutoff)),
                    "ST-3 publication position for {key}, tx {}",
                    c.tx
                );
            }
            self.cutoff += 1;
        }
    }

    fn abort(&mut self, tx: Tx) {
        let t = self.txn(tx);
        assert!(!matches!(
            t.phase,
            Phase::Committed(_) | Phase::Aborted | Phase::ReadOnly
        ));
        // Forbid new dispatches, but preserve pending status while a previously
        // dispatched operation could still publish a version.
        if !t.in_flight.is_empty() {
            t.phase = Phase::Aborting;
            return;
        }
        t.phase = Phase::Aborted;
        t.snapshot = None;
        for key in KEYS {
            if let Some(status) = self.index.clog.get_mut(&(key, tx)) {
                *status = Status::Aborted;
            }
        }
    }

    fn decide(&mut self, tx: Tx) {
        let t = &self.transactions[&tx];
        assert_eq!(t.phase, Phase::Submitted);
        if let Some(cutoff) = t.snapshot
            && t.writes
                .keys()
                .any(|k| self.last_write.get(k).is_some_and(|p| *p >= cutoff))
        {
            self.abort(tx);
            return;
        }
        let position = FIRST + Position::try_from(self.decisions.len()).unwrap();
        for &key in t.writes.keys() {
            self.last_write.insert(key, position);
        }
        self.decisions.push(Commit {
            tx,
            writes: t.original.clone(),
        });
        let t = self.txn(tx);
        t.phase = Phase::Committed(position);
        t.snapshot = None;
    }

    fn obsolete_versions(&self) -> Vec<(Key, Tx)> {
        let readers: Vec<_> = self.registered().collect();
        self.index.obsolete(self.cutoff, &readers)
    }

    pub fn removal_pending(&self, key: Key, tx: Tx) -> bool {
        self.pending_removals.contains(&(key, tx))
    }

    /// A retry reuses the intent for this exact version. Only the caller's
    /// fresh eligibility check can authorize another attempt.
    fn record_removal_intent(&mut self, key: Key, tx: Tx) {
        assert!(self.index.contains(key, tx));
        self.pending_removals.insert((key, tx));
    }

    fn request_removal(&mut self, key: Key, tx: Tx) {
        self.record_removal_intent(key, tx);
        let _ = self.index.mark(key, tx);
    }

    /// Count confirmed absences once. A present entry may belong to a
    /// different cleanup pass or have become protected since the attempt.
    fn finish_cleanup(&mut self) {
        let quiescent = self.registered().next().is_none();
        self.index.unlink(quiescent);
        let before = self.pending_removals.len();
        self.pending_removals
            .retain(|&(key, tx)| self.index.contains(key, tx));
        self.removals += before - self.pending_removals.len();
    }

    /// Reconcile all possible installs, including ones missing from replies.
    fn clean_abort(&mut self, tx: Tx) {
        let t = &self.transactions[&tx];
        assert_eq!(t.phase, Phase::Aborted);
        for key in KEYS {
            if self.transactions[&tx].writes.contains_key(&key) && self.index.contains(key, tx) {
                self.request_removal(key, tx);
            }
        }
        self.finish_cleanup();
    }

    pub fn flush_ready(&self, tx: Tx) -> bool {
        match self.transactions[&tx].phase {
            Phase::Aborted | Phase::ReadOnly => true,
            Phase::Committed(p) => p < self.cutoff,
            _ => false,
        }
    }

    pub fn can_reply(&self, tx: Tx) -> bool {
        self.transactions[&tx].waiting && self.outcome(tx) != Outcome::Pending
    }

    pub fn is_aborting(&self, tx: Tx) -> bool {
        self.transactions[&tx].phase == Phase::Aborting
    }

    pub fn outcome(&self, tx: Tx) -> Outcome {
        match self.transactions[&tx].phase {
            Phase::Aborted => Outcome::Aborted,
            Phase::ReadOnly => Outcome::ReadOnly,
            Phase::Committed(p) if p < self.cutoff => Outcome::Committed(p),
            _ => Outcome::Pending,
        }
    }

    fn registered(&self) -> impl Iterator<Item = Position> + '_ {
        self.reader
            .into_iter()
            .chain(self.transactions.values().filter_map(|t| t.snapshot))
    }

    fn private_point(&self, tx: Tx, key: Key) -> Option<Row> {
        let t = &self.transactions[&tx];
        assert_eq!(t.phase, Phase::Editing);
        match t.writes.get(&key) {
            Some(&value) => value.map(|_| Row { key, tx, value }),
            None => self.index.point(key, t.snapshot.unwrap_or(self.cutoff)),
        }
    }

    fn require_prepared_version(&self, tx: Tx, key: Key) -> Row {
        let row = self.index.exact(key, tx).unwrap_or_else(|| {
            panic!("ST-3 missing prepared version for key {key}, transaction {tx}")
        });
        assert_eq!(
            (row.key, row.tx),
            (key, tx),
            "ST-3 prepared version identity"
        );
        row
    }

    fn check(&self) {
        // A link can outlive a lost reply. Use the installation events and
        // the global outcome even if the shard has already applied the decision.
        for &step in &self.trace {
            if let Step::Install(tx, key) | Step::Link(tx, key) = step
                && self.outcome(tx) == Outcome::Pending
            {
                self.require_prepared_version(tx, key);
            }
        }

        // Derive the allowable prefix from input events and original writes,
        // independently of the coordinator's delivery sets and readiness flag.
        let prefix = self
            .decisions
            .iter()
            .take_while(|c| {
                self.trace.contains(&Step::Persist(c.tx))
                    && c.writes
                        .iter()
                        .all(|&(k, _)| self.trace.contains(&Step::Apply(c.tx, k)))
            })
            .count();
        assert_eq!(usize::from(self.cutoff - FIRST), prefix, "ST-3 publication");
        for cutoff in self.registered().chain([self.cutoff]) {
            let expected = replay(&self.decisions, cutoff, None);
            let points: Vec<_> = KEYS
                .into_iter()
                .filter_map(|k| self.index.point(k, cutoff))
                .collect();
            assert_eq!(points, expected, "ST-3 point at {cutoff}");
            assert_eq!(
                Scan::new(cutoff).finish(&self.index, None),
                expected,
                "ST-4 scan at {cutoff}"
            );
        }
        for (&tx, t) in &self.transactions {
            if t.phase != Phase::Editing {
                continue;
            }
            let cutoff = t.snapshot.unwrap_or(self.cutoff);
            let expected = replay(&self.decisions, cutoff, Some((tx, &t.original)));
            let points: Vec<_> = KEYS
                .into_iter()
                .filter_map(|key| self.private_point(tx, key))
                .collect();
            assert_eq!(points, expected, "ST-3 private point");
            assert_eq!(
                Scan::new(cutoff).finish(&self.index, Some((tx, &t.writes))),
                expected,
                "ST-4 private scan"
            );
        }
    }

    /// Persistence of individual records is a V1 input. Only the contiguous
    /// prefix is recoverable, even when later records survived the crash.
    pub fn recovered(&self) -> (Position, Vec<Row>) {
        let mut index = Index::default();
        let mut cutoff = FIRST;
        for c in &self.decisions {
            let t = &self.transactions[&c.tx];
            if !t.persisted {
                break;
            }
            for (&key, &value) in &t.writes {
                index.install(Row {
                    key,
                    tx: c.tx,
                    value,
                });
                index.clog.insert((key, c.tx), Status::Committed(cutoff));
            }
            cutoff += 1;
        }
        assert!(self.cutoff <= cutoff);
        for at in [self.cutoff, cutoff] {
            let expected = replay(&self.decisions, at, None);
            assert_eq!(Scan::new(at).finish(&index, None), expected);
            for key in KEYS {
                assert_eq!(
                    index.point(key, at),
                    expected.iter().find(|r| r.key == key).copied()
                );
            }
        }
        (cutoff, Scan::new(cutoff).finish(&index, None))
    }
}
