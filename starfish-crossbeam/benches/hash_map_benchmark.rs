//! Benchmark for SplitOrderedHashMap with epoch-based memory reclamation.
//!
//! Run with: cargo bench --package starfish-crossbeam --bench hash_map_benchmark

mod mixed;
mod updates;
pub mod workload;

use criterion::BenchmarkId;
use criterion::Criterion;
use criterion::black_box;
use criterion::criterion_group;
use criterion::criterion_main;
use criterion::{BatchSize, Throughput};
use mimalloc::MiMalloc;
use std::sync::Arc;
use std::thread;
use workload::{hash_ops, plan, trace::Trace};

use starfish_core::common_tests::bench_utils::thread_counts;
use starfish_core::data_structures::SplitOrderedHashMap;
use starfish_core::data_structures::hash::MapCollection;
use starfish_core::data_structures::map_entry::MapEntry;
use starfish_core::data_structures::sorted::skip_list::SkipList;
use starfish_crossbeam::EpochGuard;

#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

// Type aliases for convenience
type EpochHashMap<K, V> = SplitOrderedHashMap<K, V, EpochGuard>;
type EpochSkipMap<K, V> = SkipList<MapEntry<K, V>, EpochGuard>;

// ============================================================================
// Concurrent insert benchmark
// ============================================================================

fn split_ordered_hash_table_insert(thread_count: usize, iteration_count: usize) {
    let table: Arc<EpochHashMap<usize, String>> = Arc::new(EpochHashMap::new());
    let mut handles = vec![];

    for i in 0..thread_count {
        let table_clone = Arc::clone(&table);
        let handle = thread::spawn(move || {
            for j in 0..iteration_count {
                table_clone.insert(
                    i * iteration_count + j,
                    format!("value_{}", i * iteration_count + j),
                );
            }
        });
        handles.push(handle);
    }

    for handle in handles {
        handle.join().unwrap();
    }
}

fn skip_map_insert(thread_count: usize, iteration_count: usize) {
    let map: Arc<EpochSkipMap<usize, String>> = Arc::new(EpochSkipMap::new());
    let mut handles = vec![];

    for i in 0..thread_count {
        let m = Arc::clone(&map);
        let handle = thread::spawn(move || {
            for j in 0..iteration_count {
                m.insert(
                    i * iteration_count + j,
                    format!("value_{}", i * iteration_count + j),
                );
            }
        });
        handles.push(handle);
    }

    for handle in handles {
        handle.join().unwrap();
    }
}

// ============================================================================
// Sequential (single-threaded) benchmarks — use usize values to avoid
// String allocation noise dominating the measurement.
// ============================================================================

fn sequential_insert_benchmark(c: &mut Criterion) {
    let mut group = c.benchmark_group("hash_map_sequential_insert");

    for size in [10_000, 50_000, 100_000, 500_000] {
        group.bench_with_input(
            BenchmarkId::new("split_ordered_hash_map", size),
            &size,
            |b, &size| {
                b.iter(|| {
                    let map: EpochHashMap<usize, usize> = EpochHashMap::new();
                    for i in 0..size {
                        map.insert(i, i);
                    }
                    black_box(&map);
                })
            },
        );

        group.bench_with_input(
            BenchmarkId::new("skip_list_map_entry", size),
            &size,
            |b, &size| {
                b.iter(|| {
                    let map: EpochSkipMap<usize, usize> = EpochSkipMap::new();
                    for i in 0..size {
                        map.insert(i, i);
                    }
                    black_box(&map);
                })
            },
        );
    }

    group.finish();
}

fn sequential_find_benchmark(c: &mut Criterion) {
    let mut group = c.benchmark_group("hash_map_sequential_find");

    for size in [10_000, 50_000, 100_000, 500_000] {
        // Hit
        group.bench_with_input(
            BenchmarkId::new("split_ordered_hash_map_hit", size),
            &size,
            |b, &size| {
                let map: EpochHashMap<usize, usize> = EpochHashMap::new();
                for i in 0..size {
                    map.insert(i, i);
                }
                b.iter(|| {
                    for i in 0..size {
                        black_box(map.contains(&i));
                    }
                })
            },
        );

        group.bench_with_input(
            BenchmarkId::new("skip_list_map_entry_hit", size),
            &size,
            |b, &size| {
                let map: EpochSkipMap<usize, usize> = EpochSkipMap::new();
                for i in 0..size {
                    map.insert(i, i);
                }
                b.iter(|| {
                    for i in 0..size {
                        black_box(map.contains(&i));
                    }
                })
            },
        );

        // Miss
        group.bench_with_input(
            BenchmarkId::new("split_ordered_hash_map_miss", size),
            &size,
            |b, &size| {
                let map: EpochHashMap<usize, usize> = EpochHashMap::new();
                for i in 0..size {
                    map.insert(i, i);
                }
                b.iter(|| {
                    for i in size..2 * size {
                        black_box(map.contains(&i));
                    }
                })
            },
        );

        group.bench_with_input(
            BenchmarkId::new("skip_list_map_entry_miss", size),
            &size,
            |b, &size| {
                let map: EpochSkipMap<usize, usize> = EpochSkipMap::new();
                for i in 0..size {
                    map.insert(i, i);
                }
                b.iter(|| {
                    for i in size..2 * size {
                        black_box(map.contains(&i));
                    }
                })
            },
        );
    }

    group.finish();
}

fn sequential_remove_benchmark(c: &mut Criterion) {
    let mut group = c.benchmark_group("hash_map_sequential_remove");

    for size in [10_000, 50_000, 100_000, 500_000] {
        group.bench_with_input(
            BenchmarkId::new("split_ordered_hash_map", size),
            &size,
            |b, &size| {
                b.iter_batched(
                    || {
                        let map: EpochHashMap<usize, usize> = EpochHashMap::new();
                        for i in 0..size {
                            map.insert(i, i);
                        }
                        map
                    },
                    |map| {
                        for i in 0..size {
                            black_box(map.remove(&i));
                        }
                    },
                    BatchSize::PerIteration,
                )
            },
        );

        group.bench_with_input(
            BenchmarkId::new("skip_list_map_entry", size),
            &size,
            |b, &size| {
                b.iter_batched(
                    || {
                        let map: EpochSkipMap<usize, usize> = EpochSkipMap::new();
                        for i in 0..size {
                            map.insert(i, i);
                        }
                        map
                    },
                    |map| {
                        for i in 0..size {
                            black_box(map.remove(&i));
                        }
                    },
                    BatchSize::PerIteration,
                )
            },
        );
    }

    group.finish();
}

fn register_mixed(
    group: &mut criterion::BenchmarkGroup<'_, criterion::measurement::WallTime>,
    trace: Trace,
    threads: Option<usize>,
    ops: usize,
) {
    let n = threads.unwrap_or(ops);
    group.throughput(Throughput::Elements((threads.unwrap_or(1) * ops) as u64));
    mixed::register(
        group,
        BenchmarkId::new("split_ordered_hash_map", n),
        trace,
        threads,
        ops,
        EpochHashMap::new,
        hash_ops::apply,
    );
    mixed::register(
        group,
        BenchmarkId::new("skip_list_map_entry", n),
        trace,
        threads,
        ops,
        EpochSkipMap::new,
        hash_ops::apply,
    );
}

fn sequential_mixed_benchmark(c: &mut Criterion) {
    let mut group = c.benchmark_group("hash_map_sequential_shared_mixed");
    for size in [10_000, 50_000, 100_000, 500_000] {
        register_mixed(&mut group, Trace::new(size, true), None, size);
    }
}

fn register_hash_updates(
    group: &mut criterion::BenchmarkGroup<'_, criterion::measurement::WallTime>,
    workers: Option<usize>,
    ops: usize,
) {
    let n = workers.unwrap_or(ops);
    let plan = plan::Plan {
        workers,
        keys: workers.unwrap_or(1) * ops,
        ops_per_worker: ops,
        pattern: plan::Pattern::PartitionedSweep,
    };
    updates::starfish(
        group,
        BenchmarkId::new("split_ordered_hash_map", n),
        plan,
        EpochHashMap::new,
        false,
    );
    updates::starfish(
        group,
        BenchmarkId::new("skip_list_map_entry", n),
        plan,
        EpochSkipMap::new,
        false,
    );
}

fn sequential_update_benchmark(c: &mut Criterion) {
    let mut group = c.benchmark_group("hash_map_sequential_value_update");
    for size in [10_000, 50_000, 100_000, 500_000] {
        register_hash_updates(&mut group, None, size);
    }
}

// ============================================================================
// Concurrent benchmark groups
// ============================================================================

fn concurrent_insert_benchmark(c: &mut Criterion) {
    let mut group = c.benchmark_group("hash_map_concurrent_insert");
    group.sample_size(10);

    for thread_count in thread_counts() {
        let bench_name = format!("split_ordered_hash_map_{:0>3}_10000", thread_count);
        group.bench_function(&bench_name, |b| {
            b.iter(|| split_ordered_hash_table_insert(black_box(thread_count), black_box(10_000)))
        });

        let bench_name = format!("skip_list_map_entry_{:0>3}_10000", thread_count);
        group.bench_function(&bench_name, |b| {
            b.iter(|| skip_map_insert(black_box(thread_count), black_box(10_000)))
        });
    }

    group.finish();
}

fn mixed_operations_benchmark(c: &mut Criterion) {
    let mut group = c.benchmark_group("hash_map_concurrent_shared_mixed");
    group.sample_size(10);
    for threads in thread_counts() {
        register_mixed(
            &mut group,
            Trace::new(threads * 10_000, true),
            Some(threads),
            10_000,
        );
    }
}

fn contention_benchmark(c: &mut Criterion) {
    let mut group = c.benchmark_group("hash_map_concurrent_churn_100_keys");
    group.sample_size(10);
    for threads in thread_counts() {
        register_mixed(&mut group, Trace::CONTENTION, Some(threads), 10_000);
    }
}

fn concurrent_update_benchmark(c: &mut Criterion) {
    let mut group = c.benchmark_group("hash_map_concurrent_value_update");
    group.sample_size(10);
    for workers in thread_counts() {
        register_hash_updates(&mut group, Some(workers), 10_000);
    }
}

criterion_group!(
    benches,
    sequential_insert_benchmark,
    sequential_find_benchmark,
    sequential_remove_benchmark,
    sequential_update_benchmark,
    sequential_mixed_benchmark,
    concurrent_insert_benchmark,
    concurrent_update_benchmark,
    mixed_operations_benchmark,
    contention_benchmark
);
criterion_main!(benches);
