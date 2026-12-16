use crate::workload::timing;
use crate::workload::trace::{Op, Trace};
use criterion::{BenchmarkGroup, BenchmarkId, measurement::WallTime};
use std::time::Instant;

// Replay against a sequential set before timing. A parity-partitioned
// stream would fail this even if its attempted operation counts look right.
fn verify_contention() {
    static CHECK: std::sync::Once = std::sync::Once::new();
    CHECK.call_once(|| {
        let trace = Trace::CONTENTION;
        let mut present = vec![false; trace.keys];
        for key in trace.initial() {
            present[key] = true;
        }
        for worker in 0..2 {
            let mut counts = vec![[0usize; 2]; trace.keys];
            for (op, key) in trace.operations(0, worker, 10_000) {
                let insert = match op {
                    Op::Insert => true,
                    Op::Remove => false,
                    Op::Read => panic!("unexpected lookup in insert/remove workload"),
                };
                if present[key] != insert {
                    counts[key][usize::from(insert)] += 1;
                    present[key] = insert;
                }
            }
            assert!(counts.iter().all(|[i, d]| *i > 1 && *d > 1));
        }
    });
}

/// Keep a half-full map across samples. Advance seeds by logical iteration
/// so Criterion's varying batch sizes do not replay a fixed mutation trace.
pub fn register<M: Sync>(
    group: &mut BenchmarkGroup<'_, WallTime>,
    id: BenchmarkId,
    trace: Trace,
    threads: Option<usize>,
    ops: usize,
    create: impl Fn() -> M,
    apply: impl Fn(&M, Op, usize) + Sync,
) {
    let mut iteration = 0u64;
    let mut state = None;
    group.bench_function(id, |b| {
        let map: &M = state.get_or_insert_with(|| {
            verify_contention();
            let map = create();
            for key in trace.initial() {
                apply(&map, Op::Insert, key);
            }
            map
        });
        b.iter_custom(|iters| {
            let first = iteration;
            iteration = first.wrapping_add(iters);
            let run = |tid| {
                for i in 0..iters {
                    for (op, key) in trace.operations(first.wrapping_add(i), tid, ops) {
                        apply(map, op, key);
                    }
                }
            };
            if let Some(n) = threads {
                timing::run_workers(n, |_| apply(map, Op::Read, 0), run)
            } else {
                let start = Instant::now();
                run(0);
                start.elapsed()
            }
        });
    });
}
