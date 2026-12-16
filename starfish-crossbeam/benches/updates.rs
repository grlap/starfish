//! A throughput element is a logical key operation. For the explicitly
//! labelled remove+insert baseline it is one whole replacement pair.
use crate::workload::plan::{Change, Plan, apply_change};
use crate::workload::timing;
use criterion::{BenchmarkGroup, BenchmarkId, Throughput, measurement::WallTime};
use starfish_core::data_structures::MapCollection;
use std::hint::black_box;
use std::time::Instant;

pub fn register<M: Sync>(
    group: &mut BenchmarkGroup<'_, WallTime>,
    id: BenchmarkId,
    plan: Plan,
    create: impl Fn() -> M,
    get: impl Fn(&M, usize) -> Option<usize> + Sync,
    write: impl Fn(&M, usize, Change) + Sync,
) {
    let mut state = None;
    let mut iteration = 0u64;
    group.throughput(Throughput::Elements(plan.operations() as u64));
    group.bench_function(id, |b| {
        let map: &M = state.get_or_insert_with(|| {
            let map = create();
            // Reject a presence-only implementation before starting the clock.
            assert_eq!(get(&map, 0), Some(0));
            write(&map, 0, Change::Update(1));
            assert_eq!(get(&map, 0), Some(1));
            write(&map, 0, Change::Update(0));
            assert_eq!(get(&map, 0), Some(0));
            map
        });
        b.iter_custom(|iters| {
            let first = iteration;
            iteration = iteration.wrapping_add(iters);
            let run = |tid| {
                for i in 0..iters {
                    for (key, change) in plan.stream(first.wrapping_add(i), tid) {
                        if let Some(change) = change {
                            write(map, key, change);
                        } else {
                            black_box(get(map, key));
                        }
                    }
                }
            };
            if let Some(n) = plan.workers {
                timing::run_workers(
                    n,
                    |_| {
                        black_box(get(map, 0));
                    },
                    run,
                )
            } else {
                let start = Instant::now();
                run(0);
                start.elapsed()
            }
        });
    });
}

pub fn starfish<M: MapCollection<usize, usize> + Sync>(
    group: &mut BenchmarkGroup<'_, WallTime>,
    id: BenchmarkId,
    plan: Plan,
    create: impl Fn() -> M,
    remove_insert: bool,
) {
    // A non-atomic remove/insert pair can lose reinsertion to another writer.
    // Use it only for single-writer keys.
    assert!(!remove_insert || plan.single_writer());
    register(
        group,
        id,
        plan,
        || {
            let map = create();
            for k in plan.initial() {
                assert!(map.insert(k, 0));
            }
            map
        },
        |m, k| m.get(&k),
        |m, k, change| apply_change(m, k, change, remove_insert),
    );
}
