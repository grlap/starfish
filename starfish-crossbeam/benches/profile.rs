use crate::workload::timing;
use crate::workload::trace::{Op, Trace};

/// Profile the same first logical iteration as the Criterion workload.
/// Keep the CLI's total operation count even when it is not divisible by threads.
pub fn run<M: Sync>(
    map: M,
    trace: Trace,
    threads: Option<usize>,
    total: usize,
    apply: impl Fn(&M, Op, usize) + Sync,
) {
    let workers = threads.unwrap_or(1);
    assert!(workers > 0);
    for key in trace.initial() {
        apply(&map, Op::Insert, key);
    }
    let run = |tid| {
        let count = total / workers + usize::from(tid < total % workers);
        for (op, key) in trace.operations(0, tid, count) {
            apply(&map, op, key);
        }
    };
    if threads.is_some() {
        timing::run_workers(workers, |_| apply(&map, Op::Read, 0), run);
    } else {
        run(0);
    }
}
