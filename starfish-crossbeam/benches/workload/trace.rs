//! The profilers and Criterion targets use the same per-worker operation stream.
use super::seed;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Op {
    Insert,
    Remove,
    Read,
}

#[derive(Clone, Copy)]
pub struct Trace {
    pub(crate) keys: usize,
    reads: bool,
}

impl Trace {
    pub const CONTENTION: Self = Self::new(100, false);

    pub const fn new(keys: usize, reads: bool) -> Self {
        assert!(keys > 0);
        Self { keys, reads }
    }

    pub fn initial(self) -> impl Iterator<Item = usize> {
        (0..self.keys).step_by(2)
    }

    pub fn operations(
        self,
        iteration: u64,
        worker: usize,
        count: usize,
    ) -> impl Iterator<Item = (Op, usize)> {
        let mut rng = fastrand::Rng::with_seed(seed::worker_seed(iteration, worker));
        (0..count).map(move |_| {
            let key = rng.usize(0..self.keys);
            let op = match rng.u8(0..if self.reads { 3 } else { 2 }) {
                0 => Op::Insert,
                1 => Op::Remove,
                _ => Op::Read,
            };
            (op, key)
        })
    }
}
