//! Set operations on SkipList, SkipTrie and Crossbeam SkipMap.
//! Map value updates on SortedList<Pair>, SkipList<Pair> and SkipList<MapEntry>.
//!
//! Run with: cargo bench --package starfish-crossbeam --bench sorted_collection_benchmark

mod mixed;
mod updates;
pub mod workload;

use criterion::BenchmarkId;
use criterion::Criterion;
use criterion::Throughput;
use criterion::black_box;
use criterion::criterion_group;
use criterion::criterion_main;
use crossbeam_skiplist::SkipMap;
use mimalloc::MiMalloc;
use starfish_core::data_structures::{MapEntry, Pair};
use std::sync::Arc;
use std::thread;
use workload::{
    plan::{self, Plan},
    sets,
    trace::Trace,
};

use starfish_core::common_tests::bench_utils::thread_counts;
use starfish_core::data_structures::Ordered;
use starfish_core::data_structures::SkipList;
use starfish_core::data_structures::SkipTrie;
use starfish_core::data_structures::SortedCollection;
use starfish_core::data_structures::SortedList;
use starfish_crossbeam::EpochGuard;

#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

const OPS_PER_THREAD: usize = 10_000;

// Type aliases for convenience
type EpochSkipList = SkipList<i64, EpochGuard>;
type EpochSortedList = SortedList<i64, EpochGuard>;
type EpochSkipTrie = SkipTrie<i64, EpochGuard>;

// ============================================================================
// Sequential (single-threaded) benchmarks
// ============================================================================

fn shuffled_keys(n: usize) -> Vec<i64> {
    let mut keys: Vec<i64> = (0..n as i64).collect();
    for i in (1..keys.len()).rev() {
        keys.swap(i, fastrand::usize(..=i));
    }
    keys
}

fn sequential_insert_benchmark(c: &mut Criterion) {
    let mut group = c.benchmark_group("sequential_insert_sorted_collection");
    group.sample_size(30);

    for size in [10_000, 50_000, 100_000, 500_000] {
        group.throughput(Throughput::Elements(size as u64));
        group.bench_with_input(BenchmarkId::new("skiplist", size), &size, |b, &size| {
            b.iter(|| {
                let list = EpochSkipList::default();
                for i in 0..size as i64 {
                    list.insert(i);
                }
                black_box(&list);
            })
        });

        group.bench_with_input(
            BenchmarkId::new("skiptrie", size),
            &size,
            |b, &size: &usize| {
                b.iter(|| {
                    let trie = EpochSkipTrie::with_universe_size(size.next_power_of_two());
                    for i in 0..size as i64 {
                        trie.insert(i);
                    }
                    black_box(&trie);
                })
            },
        );

        group.bench_with_input(
            BenchmarkId::new("crossbeam", size),
            &size,
            |b, &size: &usize| {
                b.iter(|| {
                    let map = SkipMap::new();
                    for i in 0..size as i64 {
                        map.insert(i, ());
                    }
                    black_box(&map);
                })
            },
        );
    }

    group.finish();
}

fn random_insert_benchmark(c: &mut Criterion) {
    let mut group = c.benchmark_group("random_insert_sorted_collection");
    group.sample_size(30);

    for size in [10_000, 50_000, 100_000, 500_000] {
        group.throughput(Throughput::Elements(size as u64));
        let keys = shuffled_keys(size);

        group.bench_with_input(BenchmarkId::new("skiplist", size), &size, |b, _| {
            b.iter(|| {
                let list = EpochSkipList::default();
                for &k in &keys {
                    list.insert(k);
                }
                black_box(&list);
            })
        });

        group.bench_with_input(
            BenchmarkId::new("skiptrie", size),
            &size,
            |b, &size: &usize| {
                b.iter(|| {
                    let trie = EpochSkipTrie::with_universe_size(size.next_power_of_two());
                    for &k in &keys {
                        trie.insert(k);
                    }
                    black_box(&trie);
                })
            },
        );

        group.bench_with_input(BenchmarkId::new("crossbeam", size), &size, |b, _| {
            b.iter(|| {
                let map = SkipMap::new();
                for &k in &keys {
                    map.insert(k, ());
                }
                black_box(&map);
            })
        });
    }

    group.finish();
}

fn sequential_find_benchmark(c: &mut Criterion) {
    let mut group = c.benchmark_group("sequential_find_sorted_collection");
    group.sample_size(30);

    for size in [10_000, 50_000, 100_000, 500_000] {
        group.throughput(Throughput::Elements(size as u64));
        group.bench_with_input(BenchmarkId::new("skiplist", size), &size, |b, &size| {
            let list = EpochSkipList::default();
            for i in 0..size as i64 {
                list.insert(i);
            }
            b.iter(|| {
                for i in 0..size as i64 {
                    black_box(list.contains(&i));
                }
            })
        });

        group.bench_with_input(
            BenchmarkId::new("skiptrie", size),
            &size,
            |b, &size: &usize| {
                let trie = EpochSkipTrie::with_universe_size(size.next_power_of_two());
                for i in 0..size as i64 {
                    trie.insert(i);
                }
                b.iter(|| {
                    for i in 0..size as i64 {
                        black_box(trie.contains(&i));
                    }
                })
            },
        );

        group.bench_with_input(
            BenchmarkId::new("crossbeam", size),
            &size,
            |b, &size: &usize| {
                let map = SkipMap::new();
                for i in 0..size as i64 {
                    map.insert(i, ());
                }
                b.iter(|| {
                    for i in 0..size as i64 {
                        black_box(map.contains_key(&i));
                    }
                })
            },
        );
    }

    group.finish();
}

fn random_find_benchmark(c: &mut Criterion) {
    let mut group = c.benchmark_group("random_find_sorted_collection");
    group.sample_size(30);

    for size in [10_000, 50_000, 100_000, 500_000] {
        group.throughput(Throughput::Elements(size as u64));
        let keys = shuffled_keys(size);

        group.bench_with_input(BenchmarkId::new("skiplist", size), &size, |b, &size| {
            let list = EpochSkipList::default();
            for i in 0..size as i64 {
                list.insert(i);
            }
            b.iter(|| {
                for &k in &keys {
                    black_box(list.contains(&k));
                }
            })
        });

        group.bench_with_input(
            BenchmarkId::new("skiptrie", size),
            &size,
            |b, &size: &usize| {
                let trie = EpochSkipTrie::with_universe_size(size.next_power_of_two());
                for i in 0..size as i64 {
                    trie.insert(i);
                }
                b.iter(|| {
                    for &k in &keys {
                        black_box(trie.contains(&k));
                    }
                })
            },
        );

        group.bench_with_input(
            BenchmarkId::new("crossbeam", size),
            &size,
            |b, &size: &usize| {
                let map = SkipMap::new();
                for i in 0..size as i64 {
                    map.insert(i, ());
                }
                b.iter(|| {
                    for &k in &keys {
                        black_box(map.contains_key(&k));
                    }
                })
            },
        );
    }

    group.finish();
}

fn find_miss_benchmark(c: &mut Criterion) {
    let mut group = c.benchmark_group("find_miss_sorted_collection");
    group.sample_size(10);

    for size in [10_000, 50_000, 100_000, 500_000] {
        group.throughput(Throughput::Elements(size as u64));
        group.bench_with_input(BenchmarkId::new("skiplist", size), &size, |b, &size| {
            let list = EpochSkipList::default();
            for i in 0..size as i64 {
                list.insert(i);
            }
            b.iter(|| {
                let n = size as i64;
                for i in n..2 * n {
                    black_box(list.contains(&i));
                }
            })
        });

        // SkipTrie find-miss is pathologically slow at large sizes (~156s/iter at 500K)
        // due to full PrefixTable scan on missing keys. Cap at 100K.
        if size <= 100_000 {
            group.bench_with_input(
                BenchmarkId::new("skiptrie", size),
                &size,
                |b, &size: &usize| {
                    let universe = (size * 2).next_power_of_two();
                    let trie = EpochSkipTrie::with_universe_size(universe);
                    for i in 0..size as i64 {
                        trie.insert(i);
                    }
                    b.iter(|| {
                        let n = size as i64;
                        for i in n..2 * n {
                            black_box(trie.contains(&i));
                        }
                    })
                },
            );
        }

        group.bench_with_input(BenchmarkId::new("crossbeam", size), &size, |b, &size| {
            let map = SkipMap::new();
            for i in 0..size as i64 {
                map.insert(i, ());
            }
            b.iter(|| {
                let n = size as i64;
                for i in n..2 * n {
                    black_box(map.contains_key(&i));
                }
            })
        });
    }

    group.finish();
}

fn register_mixed(
    group: &mut criterion::BenchmarkGroup<'_, criterion::measurement::WallTime>,
    threads: Option<usize>,
    ops: usize,
    trace: Trace,
) {
    let n = threads.unwrap_or(ops);
    group.throughput(Throughput::Elements((threads.unwrap_or(1) * ops) as u64));
    mixed::register(
        group,
        BenchmarkId::new("skiplist", n),
        trace,
        threads,
        ops,
        EpochSkipList::default,
        sets::apply,
    );
    mixed::register(
        group,
        BenchmarkId::new("skiptrie", n),
        trace,
        threads,
        ops,
        || EpochSkipTrie::with_universe_size(trace.keys.next_power_of_two()),
        sets::apply,
    );
    mixed::register(
        group,
        BenchmarkId::new("crossbeam", n),
        trace,
        threads,
        ops,
        SkipMap::new,
        sets::crossbeam,
    );
}

fn mixed_contention_sequential_benchmark(c: &mut Criterion) {
    let mut group = c.benchmark_group("sorted_sequential_churn_100_keys");
    group.sample_size(30);
    for size in [100_000, 500_000] {
        register_mixed(&mut group, None, size, Trace::CONTENTION);
    }
}

// ============================================================================
// Concurrent insert-only benchmarks
// ============================================================================

fn bench_starfish_skiplist_insert(thread_count: usize, ops_per_thread: usize) {
    let list: Arc<EpochSkipList> = Arc::new(EpochSkipList::default());
    let mut handles = vec![];

    for t in 0..thread_count {
        let list_clone = Arc::clone(&list);
        let handle = thread::spawn(move || {
            let base = (t * ops_per_thread) as i64;
            for i in 0..ops_per_thread {
                list_clone.insert(base + i as i64);
            }
        });
        handles.push(handle);
    }

    for handle in handles {
        handle.join().unwrap();
    }
}

fn bench_starfish_skiptrie_insert(thread_count: usize, ops_per_thread: usize) {
    let universe = (thread_count * ops_per_thread).next_power_of_two();
    let trie: Arc<EpochSkipTrie> = Arc::new(EpochSkipTrie::with_universe_size(universe));
    let mut handles = vec![];

    for t in 0..thread_count {
        let trie_clone = Arc::clone(&trie);
        let handle = thread::spawn(move || {
            let base = (t * ops_per_thread) as i64;
            for i in 0..ops_per_thread {
                trie_clone.insert(base + i as i64);
            }
        });
        handles.push(handle);
    }

    for handle in handles {
        handle.join().unwrap();
    }
}

fn bench_crossbeam_insert(thread_count: usize, ops_per_thread: usize) {
    let map: Arc<SkipMap<i64, ()>> = Arc::new(SkipMap::new());
    let mut handles = vec![];

    for t in 0..thread_count {
        let map_clone = Arc::clone(&map);
        let handle = thread::spawn(move || {
            let base = (t * ops_per_thread) as i64;
            for i in 0..ops_per_thread {
                map_clone.insert(base + i as i64, ());
            }
        });
        handles.push(handle);
    }

    for handle in handles {
        handle.join().unwrap();
    }
}

// ============================================================================
// Criterion benchmark groups
// ============================================================================

fn insert_benchmark(c: &mut Criterion) {
    let mut group = c.benchmark_group("insert_benchmark_sorted_collection");
    group.sample_size(10);

    for threads in thread_counts() {
        group.throughput(Throughput::Elements((threads * OPS_PER_THREAD) as u64));
        group.bench_with_input(
            BenchmarkId::new("insert_benchmark_skiplist", threads),
            &threads,
            |b, &threads| {
                b.iter(|| {
                    bench_starfish_skiplist_insert(black_box(threads), black_box(OPS_PER_THREAD))
                })
            },
        );

        group.bench_with_input(
            BenchmarkId::new("insert_benchmark_skiptrie", threads),
            &threads,
            |b, &threads| {
                b.iter(|| {
                    bench_starfish_skiptrie_insert(black_box(threads), black_box(OPS_PER_THREAD))
                })
            },
        );

        group.bench_with_input(
            BenchmarkId::new("insert_benchmark_crossbeam", threads),
            &threads,
            |b, &threads| {
                b.iter(|| bench_crossbeam_insert(black_box(threads), black_box(OPS_PER_THREAD)))
            },
        );
    }

    group.finish();
}

fn mixed_benchmark(c: &mut Criterion) {
    let mut group = c.benchmark_group("sorted_shared_insert_remove");
    group.sample_size(10);
    for threads in thread_counts() {
        register_mixed(
            &mut group,
            Some(threads),
            OPS_PER_THREAD,
            Trace::new(threads * OPS_PER_THREAD, false),
        );
    }
}

fn contention_benchmark(c: &mut Criterion) {
    let mut group = c.benchmark_group("sorted_concurrent_churn_100_keys");
    group.sample_size(10);
    for threads in thread_counts() {
        register_mixed(&mut group, Some(threads), OPS_PER_THREAD, Trace::CONTENTION);
    }
}

// ============================================================================
// Batch insert benchmarks - comparing sequential vs batch insert
// ============================================================================

/// Sequential insert - one at a time
fn bench_sequential_insert_skiplist(count: usize) {
    let list: EpochSkipList = EpochSkipList::default();
    for i in 0..count {
        list.insert(i as i64);
    }
}

fn bench_sequential_insert_crossbeam(count: usize) {
    let map: SkipMap<i64, ()> = SkipMap::new();
    for i in 0..count {
        map.insert(i as i64, ());
    }
}

/// Batch insert - using insert_batch with Ordered iterator
fn bench_batch_insert_skiplist(count: usize) {
    let list: EpochSkipList = EpochSkipList::default();
    let data: Vec<i64> = (0..count as i64).collect();
    let ordered = Ordered::new(data.into_iter());
    list.insert_batch(ordered);
}

fn bench_batch_insert_skiptrie(count: usize) {
    let trie: EpochSkipTrie = EpochSkipTrie::with_universe_size(count.next_power_of_two());
    let data: Vec<i64> = (0..count as i64).collect();
    let ordered = Ordered::new(data.into_iter());
    trie.insert_batch(ordered);
}

fn bench_batch_insert_sorted_list(count: usize) {
    let list: EpochSortedList = EpochSortedList::default();
    let data: Vec<i64> = (0..count as i64).collect();
    let ordered = Ordered::new(data.into_iter());
    list.insert_batch(ordered);
}

/// Batch insert benchmark group
fn batch_insert_benchmark(c: &mut Criterion) {
    let mut group = c.benchmark_group("batch_insert_benchmark_sorted_collection");
    group.sample_size(10);

    for size in [1_000, 10_000, 100_000, 200_000, 500_000] {
        group.throughput(Throughput::Elements(size as u64));
        // Sequential inserts
        group.bench_with_input(
            BenchmarkId::new("batch_insert_benchmark_skiplist_sequential", size),
            &size,
            |b, &size| b.iter(|| bench_sequential_insert_skiplist(black_box(size))),
        );

        group.bench_with_input(
            BenchmarkId::new("batch_insert_benchmark_crossbeam_sequential", size),
            &size,
            |b, &size| b.iter(|| bench_sequential_insert_crossbeam(black_box(size))),
        );

        // Batch inserts (only for our collections - crossbeam doesn't have batch API)
        group.bench_with_input(
            BenchmarkId::new("batch_insert_benchmark_skiplist_batch", size),
            &size,
            |b, &size| b.iter(|| bench_batch_insert_skiplist(black_box(size))),
        );

        group.bench_with_input(
            BenchmarkId::new("batch_insert_benchmark_sorted_list_batch", size),
            &size,
            |b, &size| b.iter(|| bench_batch_insert_sorted_list(black_box(size))),
        );

        group.bench_with_input(
            BenchmarkId::new("batch_insert_benchmark_skiptrie_sequential", size),
            &size,
            |b, &size| {
                b.iter(|| {
                    let trie = EpochSkipTrie::with_universe_size(size.next_power_of_two());
                    for i in 0..size {
                        trie.insert(i as i64);
                    }
                })
            },
        );

        group.bench_with_input(
            BenchmarkId::new("batch_insert_benchmark_skiptrie_batch", size),
            &size,
            |b, &size| b.iter(|| bench_batch_insert_skiptrie(black_box(size))),
        );
    }

    group.finish();
}

/// SkipList-focused benchmark: O(log n) sequential vs O(1) amortized batch
/// Using larger sizes to see the difference more clearly
fn skiplist_batch_benchmark(c: &mut Criterion) {
    let mut group = c.benchmark_group("skiplist_batch_large_benchmark_sorted_collection");
    group.sample_size(10);

    for size in [10_000, 50_000, 100_000, 200_000] {
        group.throughput(Throughput::Elements(size as u64));
        // SkipList - sequential
        group.bench_with_input(
            BenchmarkId::new("skiplist_batch_large_benchmark_skiplist_sequential", size),
            &size,
            |b, &size| b.iter(|| bench_sequential_insert_skiplist(black_box(size))),
        );

        // SkipList - batch
        group.bench_with_input(
            BenchmarkId::new("skiplist_batch_large_benchmark_skiplist_batch", size),
            &size,
            |b, &size| b.iter(|| bench_batch_insert_skiplist(black_box(size))),
        );

        // Crossbeam for comparison (sequential only)
        group.bench_with_input(
            BenchmarkId::new("skiplist_batch_large_benchmark_crossbeam_sequential", size),
            &size,
            |b, &size| b.iter(|| bench_sequential_insert_crossbeam(black_box(size))),
        );
    }

    group.finish();
}

// ============================================================================
// Concurrent batch insert benchmarks
// ============================================================================

fn bench_concurrent_sequential_insert<C>(thread_count: usize, ops_per_thread: usize)
where
    C: SortedCollection<i64> + Default + Send + Sync + 'static,
{
    let list: Arc<C> = Arc::new(C::default());
    let mut handles = vec![];

    for t in 0..thread_count {
        let list_clone = Arc::clone(&list);
        let handle = thread::spawn(move || {
            let base = (t * ops_per_thread) as i64;
            for i in 0..ops_per_thread {
                list_clone.insert(base + i as i64);
            }
        });
        handles.push(handle);
    }

    for handle in handles {
        handle.join().unwrap();
    }
}

fn bench_concurrent_batch_insert<C>(thread_count: usize, ops_per_thread: usize)
where
    C: SortedCollection<i64> + Default + Send + Sync + 'static,
{
    let list: Arc<C> = Arc::new(C::default());
    let mut handles = vec![];

    for t in 0..thread_count {
        let list_clone = Arc::clone(&list);
        let handle = thread::spawn(move || {
            let base = (t * ops_per_thread) as i64;
            let data: Vec<i64> = (base..base + ops_per_thread as i64).collect();
            let ordered = Ordered::new(data.into_iter());
            list_clone.insert_batch(ordered);
        });
        handles.push(handle);
    }

    for handle in handles {
        handle.join().unwrap();
    }
}

fn bench_concurrent_sequential_insert_skiptrie(thread_count: usize, ops_per_thread: usize) {
    let universe = (thread_count * ops_per_thread).next_power_of_two();
    let list: Arc<EpochSkipTrie> = Arc::new(EpochSkipTrie::with_universe_size(universe));
    let mut handles = vec![];

    for t in 0..thread_count {
        let list_clone = Arc::clone(&list);
        let handle = thread::spawn(move || {
            let base = (t * ops_per_thread) as i64;
            for i in 0..ops_per_thread {
                list_clone.insert(base + i as i64);
            }
        });
        handles.push(handle);
    }

    for handle in handles {
        handle.join().unwrap();
    }
}

fn bench_concurrent_batch_insert_skiptrie(thread_count: usize, ops_per_thread: usize) {
    let universe = (thread_count * ops_per_thread).next_power_of_two();
    let list: Arc<EpochSkipTrie> = Arc::new(EpochSkipTrie::with_universe_size(universe));
    let mut handles = vec![];

    for t in 0..thread_count {
        let list_clone = Arc::clone(&list);
        let handle = thread::spawn(move || {
            let base = (t * ops_per_thread) as i64;
            let data: Vec<i64> = (base..base + ops_per_thread as i64).collect();
            let ordered = Ordered::new(data.into_iter());
            list_clone.insert_batch(ordered);
        });
        handles.push(handle);
    }

    for handle in handles {
        handle.join().unwrap();
    }
}

fn concurrent_batch_benchmark(c: &mut Criterion) {
    let mut group = c.benchmark_group("concurrent_batch_insert_benchmark_sorted_collection");
    group.sample_size(10);
    let ops_per_thread = 5_000;

    for threads in thread_counts() {
        group.throughput(Throughput::Elements((threads * ops_per_thread) as u64));
        // SkipList
        group.bench_with_input(
            BenchmarkId::new(
                "concurrent_batch_insert_benchmark_skiplist_sequential",
                threads,
            ),
            &threads,
            |b, &threads| {
                b.iter(|| {
                    bench_concurrent_sequential_insert::<EpochSkipList>(
                        black_box(threads),
                        black_box(ops_per_thread),
                    )
                })
            },
        );

        group.bench_with_input(
            BenchmarkId::new("concurrent_batch_insert_benchmark_skiplist_batch", threads),
            &threads,
            |b, &threads| {
                b.iter(|| {
                    bench_concurrent_batch_insert::<EpochSkipList>(
                        black_box(threads),
                        black_box(ops_per_thread),
                    )
                })
            },
        );

        group.bench_with_input(
            BenchmarkId::new(
                "concurrent_batch_insert_benchmark_sorted_list_batch",
                threads,
            ),
            &threads,
            |b, &threads| {
                b.iter(|| {
                    bench_concurrent_batch_insert::<EpochSortedList>(
                        black_box(threads),
                        black_box(ops_per_thread),
                    )
                })
            },
        );

        group.bench_with_input(
            BenchmarkId::new(
                "concurrent_batch_insert_benchmark_skiptrie_sequential",
                threads,
            ),
            &threads,
            |b, &threads| {
                b.iter(|| {
                    bench_concurrent_sequential_insert_skiptrie(
                        black_box(threads),
                        black_box(ops_per_thread),
                    )
                })
            },
        );

        group.bench_with_input(
            BenchmarkId::new("concurrent_batch_insert_benchmark_skiptrie_batch", threads),
            &threads,
            |b, &threads| {
                b.iter(|| {
                    bench_concurrent_batch_insert_skiptrie(
                        black_box(threads),
                        black_box(ops_per_thread),
                    )
                })
            },
        );
    }

    group.finish();
}

// ============================================================================
// Value updates on pre-populated maps
// ============================================================================

fn register_list_updates(
    group: &mut criterion::BenchmarkGroup<'_, criterion::measurement::WallTime>,
    plan: Plan,
) {
    let input = plan.workers.unwrap_or(plan.keys);
    for remove_insert in [false, true] {
        if remove_insert && !plan.single_writer() {
            continue;
        }
        let label = if remove_insert {
            "remove_insert"
        } else if plan.pattern == plan::Pattern::SharedMutations {
            "mutations"
        } else {
            "update"
        };
        let id = |name: &str| BenchmarkId::new(format!("{name}_{label}"), input);
        updates::starfish(
            group,
            id("sorted_list_pair"),
            plan,
            SortedList::<Pair<usize, usize>, EpochGuard>::new,
            remove_insert,
        );
        updates::starfish(
            group,
            id("skip_list_pair"),
            plan,
            SkipList::<Pair<usize, usize>, EpochGuard>::new,
            remove_insert,
        );
        updates::starfish(
            group,
            id("skip_list_map_entry"),
            plan,
            SkipList::<MapEntry<usize, usize>, EpochGuard>::new,
            remove_insert,
        );
    }
}

fn update_benchmark(c: &mut Criterion) {
    let mut group = c.benchmark_group("list_sequential_value_update");
    group.sample_size(30);
    for keys in [100, 500, 1000] {
        register_list_updates(
            &mut group,
            Plan {
                workers: None,
                keys,
                ops_per_worker: keys * 10,
                pattern: plan::Pattern::Sweep,
            },
        );
    }
}

fn concurrent_update_benchmark(c: &mut Criterion) {
    let mut group = c.benchmark_group("list_partitioned_value_update");
    group.sample_size(30);
    for workers in thread_counts() {
        register_list_updates(
            &mut group,
            Plan {
                workers: Some(workers),
                keys: workers * 100,
                // 100 complete sweeps of 100 keys per worker.
                ops_per_worker: 100 * 100,
                pattern: plan::Pattern::PartitionedSweep,
            },
        );
    }
}

fn contention_update_benchmark(c: &mut Criterion) {
    let mut group = c.benchmark_group("list_shared_value_update");
    group.sample_size(30);
    for workers in thread_counts() {
        register_list_updates(
            &mut group,
            Plan {
                workers: Some(workers),
                keys: 50,
                ops_per_worker: 1_000,
                pattern: plan::Pattern::Sweep,
            },
        );
    }
}

fn shared_mutations_benchmark(c: &mut Criterion) {
    let mut group = c.benchmark_group("list_shared_insert_update_remove");
    group.sample_size(10);
    for workers in thread_counts() {
        register_list_updates(
            &mut group,
            Plan {
                workers: Some(workers),
                keys: 64,
                ops_per_worker: 1_000,
                pattern: plan::Pattern::SharedMutations,
            },
        );
    }
}

criterion_group!(
    benches,
    sequential_insert_benchmark,
    random_insert_benchmark,
    sequential_find_benchmark,
    random_find_benchmark,
    find_miss_benchmark,
    mixed_contention_sequential_benchmark,
    insert_benchmark,
    mixed_benchmark,
    contention_benchmark,
    batch_insert_benchmark,
    concurrent_batch_benchmark,
    skiplist_batch_benchmark,
    update_benchmark,
    concurrent_update_benchmark,
    contention_update_benchmark,
    shared_mutations_benchmark,
);
criterion_main!(benches);
