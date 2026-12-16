use super::seed;
use starfish_core::data_structures::MapCollection;
use std::hint::black_box;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Pattern {
    Sweep,
    PartitionedSweep,
    ReadUpdate { update_pct: u8 },
    SharedMutations,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    Update(usize),
    Insert(usize),
    Remove,
}

#[derive(Clone, Copy)]
pub struct Plan {
    // None keeps the sequential case on the calling thread.
    pub workers: Option<usize>,
    pub keys: usize,
    pub ops_per_worker: usize,
    pub pattern: Pattern,
}

impl Plan {
    pub fn single_writer(self) -> bool {
        self.workers.is_none() || self.pattern == Pattern::PartitionedSweep
    }

    // Start the insert/remove mix at equilibrium, with half the keys present.
    pub fn initial(self) -> impl Iterator<Item = usize> {
        (0..self.keys).step_by(if self.pattern == Pattern::SharedMutations {
            2
        } else {
            1
        })
    }

    pub fn operations(self) -> usize {
        self.workers.unwrap_or(1) * self.ops_per_worker
    }

    /// None represents a read. Inserts and updates carry a distinct value per step.
    pub fn stream(
        self,
        iteration: u64,
        tid: usize,
    ) -> impl Iterator<Item = (usize, Option<Change>)> {
        let workers = self.workers.unwrap_or(1);
        let partitioned = self.pattern == Pattern::PartitionedSweep;
        let width = if partitioned {
            self.keys / workers
        } else {
            self.keys
        };
        let base = if partitioned { tid * width } else { 0 };
        let mut rng = fastrand::Rng::with_seed(seed::worker_seed(iteration, tid));
        // Zero is reserved for prepopulation. Different workers and iterations
        // write different values even when they visit the same key.
        let first = (iteration as usize)
            .wrapping_mul(self.operations())
            .wrapping_add(tid * self.ops_per_worker);
        (0..self.ops_per_worker).map(move |step| {
            let value = first.wrapping_add(step + 1);
            match self.pattern {
                Pattern::Sweep | Pattern::PartitionedSweep => {
                    (base + step % width, Some(Change::Update(value)))
                }
                Pattern::ReadUpdate { update_pct } => (
                    rng.usize(0..width),
                    (rng.u8(0..100) < update_pct).then_some(Change::Update(value)),
                ),
                Pattern::SharedMutations => {
                    let key = rng.usize(0..width);
                    let change = match rng.u8(0..3) {
                        0 => Change::Insert(value),
                        1 => Change::Remove,
                        _ => Change::Update(value),
                    };
                    (key, Some(change))
                }
            }
        })
    }
}

// The single-writer baseline counts a remove and reinsert as one logical
// replacement. The map-update path always goes through MapCollection.
pub fn apply_change<M: MapCollection<usize, usize>>(
    map: &M,
    key: usize,
    change: Change,
    remove_insert: bool,
) {
    match change {
        Change::Insert(value) => {
            black_box(map.insert(key, value));
        }
        Change::Remove => {
            black_box(map.remove(&key));
        }
        Change::Update(value) if remove_insert => {
            black_box(map.remove(&key));
            black_box(map.insert(key, value));
        }
        Change::Update(value) => {
            black_box(map.update(key, value));
        }
    }
}
