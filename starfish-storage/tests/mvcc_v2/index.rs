//! ST-3 and ST-4 model of ordered versions, detached entries and CLOG lifetime.
//! Rc protects a prefetched entry. Once examined, a candidate is an owned
//! copy. Only snapshot registration is visible to the compactor.

use super::history::{Key, Position, Row, Tx, Value};
use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::ops::Bound::{Excluded, Included, Unbounded};
use std::rc::Rc;

type Id = (Key, Reverse<Tx>);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Status {
    Pending,
    Aborted,
    Committed(Position),
}

#[derive(Default)]
pub struct Index {
    entries: BTreeMap<Id, Rc<Row>>,
    // One local CLOG view per shard. The same transaction can already be
    // committed on A while the entry on B is still locally pending.
    pub clog: BTreeMap<(Key, Tx), Status>,
    marked: BTreeMap<Id, Rc<Row>>,
}

impl Index {
    pub fn install(&mut self, row: Row) {
        assert!(
            self.clog
                .insert((row.key, row.tx), Status::Pending)
                .is_none()
        );
        let id = (row.key, Reverse(row.tx));
        assert!(self.entries.insert(id, Rc::new(row)).is_none());
    }

    pub fn contains(&self, key: Key, tx: Tx) -> bool {
        self.entries.contains_key(&(key, Reverse(tx)))
    }

    pub fn exact(&self, key: Key, tx: Tx) -> Option<Row> {
        self.entries.get(&(key, Reverse(tx))).map(|row| **row)
    }

    /// Negative controls can corrupt the stored row while leaving its
    /// lookup key and participant status intact.
    pub fn corrupt_row(&mut self, key: Key, tx: Tx, corrupt: impl FnOnce(&mut Row)) {
        let row = Rc::make_mut(self.entries.get_mut(&(key, Reverse(tx))).unwrap());
        let original = *row;
        corrupt(row);
        assert_ne!(*row, original);
    }

    fn visible(&self, row: &Row, cutoff: Position) -> Option<Position> {
        match self.clog[&(row.key, row.tx)] {
            Status::Committed(p) if p < cutoff => Some(p),
            _ => None,
        }
    }

    /// Point lookup uses the complete inclusive composite group.
    fn winner(&self, key: Key, cutoff: Position) -> Option<Row> {
        self.entries
            .range((key, Reverse(Tx::MAX))..=(key, Reverse(Tx::MIN)))
            .filter_map(|(_, row)| self.visible(row, cutoff).map(|p| (p, **row)))
            .max_by_key(|(p, _)| *p)
            .map(|(_, row)| row)
    }

    pub fn point(&self, key: Key, cutoff: Position) -> Option<Row> {
        self.winner(key, cutoff).filter(|r| r.value.is_some())
    }

    /// Logical removal changes only index membership. Storage may never see
    /// the return value, and physical unlink can occur later.
    pub fn mark(&mut self, key: Key, tx: Tx) -> bool {
        let id = (key, Reverse(tx));
        let Some(row) = self.entries.remove(&id) else {
            return false;
        };
        assert!(self.marked.insert(id, row).is_none());
        true
    }

    pub fn unlink(&mut self, quiescent: bool) {
        self.marked.clear();
        // A detached entry may still need its status until the scan ends.
        if quiescent {
            self.clog
                .retain(|&(key, tx), _| self.entries.contains_key(&(key, Reverse(tx))));
        }
    }

    /// Keep winners for the published prefix and each registered snapshot.
    /// Keep a winning delete while any reader can see it or an older
    /// value could resurface. A cutoff at or below the delete excludes it.
    pub fn obsolete(&self, current: Position, registered: &[Position]) -> Vec<(Key, Tx)> {
        let mut obsolete = Vec::new();
        for row in self.entries.values() {
            let remove = match self.clog[&(row.key, row.tx)] {
                Status::Pending => false,
                Status::Aborted => true,
                Status::Committed(p) if p >= current => false,
                Status::Committed(p) => {
                    let needed = std::iter::once(current)
                        .chain(registered.iter().copied())
                        .any(|c| self.winner(row.key, c) == Some(**row));
                    let older = |r: &Row| r.key == row.key && self.visible(r, p).is_some();
                    !needed
                        || (row.value.is_none()
                            && registered.iter().all(|&cutoff| cutoff <= p)
                            && !self.entries.values().any(|r| older(r)))
                }
            };
            if remove {
                obsolete.push((row.key, row.tx));
            }
        }
        obsolete
    }
}

/// One physical version per batch. Fetch and status resolution are separate
/// so a schedule can unlink a cached entry before the scan examines it.
pub struct Scan {
    cutoff: Position,
    after: Option<Id>,
    winners: BTreeMap<Key, (Position, Row)>,
}

impl Scan {
    pub fn new(cutoff: Position) -> Self {
        Self {
            cutoff,
            after: None,
            winners: BTreeMap::new(),
        }
    }

    pub fn fetch(&self, index: &Index) -> Option<Rc<Row>> {
        let start = self
            .after
            .map_or(Included((Key::MIN, Reverse(Tx::MAX))), Excluded);
        index
            .entries
            .range((start, Unbounded))
            .next()
            .map(|(_, row)| row.clone())
    }

    pub fn process(&mut self, index: &Index, row: Rc<Row>) {
        self.after = Some((row.key, Reverse(row.tx)));
        if let Some(position) = index.visible(&row, self.cutoff)
            && self
                .winners
                .get(&row.key)
                .is_none_or(|(p, _)| *p < position)
        {
            self.winners.insert(row.key, (position, *row));
        }
    }

    pub fn finish(
        mut self,
        index: &Index,
        private: Option<(Tx, &BTreeMap<Key, Value>)>,
    ) -> Vec<Row> {
        while let Some(row) = self.fetch(index) {
            self.process(index, row);
        }
        let mut rows: BTreeMap<_, _> = self
            .winners
            .into_iter()
            .map(|(k, (_, row))| (k, row))
            .collect();
        if let Some((tx, writes)) = private {
            for (&key, &value) in writes {
                rows.insert(key, Row { key, tx, value });
            }
        }
        rows.into_values()
            .filter(|row| row.value.is_some())
            .collect()
    }
}
