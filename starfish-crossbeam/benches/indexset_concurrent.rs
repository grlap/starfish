//! Realistic concurrent index workloads (YCSB-style, shared keyspace, pre-populated):
//! - `Starfish SkipList<MapEntry>` (lock-free value-CAS map)
//! - `Starfish SkipList<Pair>` (lock-free forward-splice node-replacement map)
//! - `Crossbeam SkipMap` (`crossbeam-skiplist`; note: `SkipMap` has no atomic in-place update,
//!   so update workloads use `SkipMap::insert`, which removes the old node and links a replacement,
//!   meaning concurrent `get`s can transiently miss a pre-populated key — labeled
//!   `Crossbeam SkipMap (replace)` in update workloads; churn uses insert-if-absent `get_or_insert`)
//! - `scc::TreeIndex` (concurrent optimistic B+ tree; `upsert_sync` atomically replaces the
//!   entry within a leaf without exposing a missing key)
//! - `SplitOrderedHashMap` (lock-free hash map baseline)
//!
//! Unlike isolated per-thread key ranges or build-and-drop loops, each benchmark:
//! 1. Uses `MiMalloc` (matching the other `starfish-crossbeam` benchmarks).
//! 2. Lazily pre-populates `INITIAL_SIZE` (100K) entries outside the timed region so `--list`
//!    and filtered runs skip unselected setup.
//! 3. Uses a single shared keyspace across all worker threads (uniform and skewed 80/1 hot-spot).
//! 4. Seeds each worker deterministically by `(logical_iter, tid)` (independent of Criterion batch
//!    partitioning) so every backend executes the same workload distribution and churn stays near
//!    ~50% steady-state occupancy across warm-up and samples without trace-replay drift. Note that
//!    Criterion chooses warm-up iteration counts per backend, so measured samples start at each
//!    backend's post-warm-up logical index.
//! 5. Warms each worker with an untimed lookup before readiness (excluding first-pin TLS
//!    registration from timing), releases all workers via one compare-exchange (avoiding condvar
//!    mutex-convoy skew at high core counts), cancels safely on setup/spawn failure, and collects
//!    per-worker finish timestamps via scoped `JoinHandle`s. Finished workers
//!    stay alive without a pin until the last timestamp, even on skewed loads.
//!
//! Run with: `cargo bench --package starfish-crossbeam --bench indexset_concurrent`

pub mod workload;

use criterion::{BenchmarkId, Criterion, Throughput, black_box, criterion_group, criterion_main};
use crossbeam_skiplist::SkipMap;
use mimalloc::MiMalloc;
use scc::TreeIndex;
use starfish_core::common_tests::bench_utils::max_threads;
use starfish_core::data_structures::SplitOrderedHashMap;
use starfish_core::data_structures::hash::MapCollection;
use starfish_core::data_structures::map_entry::MapEntry;
use starfish_core::data_structures::pair::Pair;
use starfish_core::data_structures::sorted::skip_list::SkipList;
use starfish_crossbeam::EpochGuard;
use std::time::Duration;
use workload::{seed::worker_seed, timing};

#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

const INITIAL_SIZE: usize = 100_000;
const OPS_PER_THREAD: usize = 20_000;
const HOT_KEYS: usize = 1_000; // Top 1% of INITIAL_SIZE for 80/1 skewed hot-spot contention

#[derive(Clone, Copy)]
struct WorkloadSpec {
    name: &'static str,
    get_pct: u8,
    update_pct: u8,
    insert_pct: u8,
    /// When true, 80% of operations hit `0..HOT_KEYS` (shared hot-spot across all threads).
    skewed_hot_spot: bool,
    /// When true, pre-populate even keys in `0..INITIAL_SIZE*2` and draw churn keys from that range.
    churn_space: bool,
}

const WORKLOADS: &[WorkloadSpec] = &[
    WorkloadSpec {
        name: "YCSB-B Uniform 95R/5U",
        get_pct: 95,
        update_pct: 5,
        insert_pct: 0,
        skewed_hot_spot: false,
        churn_space: false,
    },
    WorkloadSpec {
        name: "YCSB-A Uniform 50R/50U",
        get_pct: 50,
        update_pct: 50,
        insert_pct: 0,
        skewed_hot_spot: false,
        churn_space: false,
    },
    WorkloadSpec {
        name: "YCSB-A HotSpot-80/1 50R/50U",
        get_pct: 50,
        update_pct: 50,
        insert_pct: 0,
        skewed_hot_spot: true,
        churn_space: false,
    },
    WorkloadSpec {
        name: "Mixed Churn Shared 70R/15I/15D",
        get_pct: 70,
        update_pct: 0,
        insert_pct: 15,
        skewed_hot_spot: false,
        churn_space: true,
    },
];

/// Uniform map adapter so every structure runs the exact same timed harness.
///
/// Contract:
/// - `bench_insert` must be **insert-if-absent** (leaving an existing key's value unchanged).
/// - `bench_update` updates an existing key's value (see `CrossbeamSkipMapBench` for the
///   remove+reinsert caveat on `crossbeam_skiplist::SkipMap`).
trait BenchMap: Send + Sync + 'static {
    fn create_empty() -> Self;
    fn create_prepopulated(churn_space: bool) -> Self;
    fn bench_get(&self, key: usize) -> Option<usize>;
    fn bench_update(&self, key: usize, val: usize);
    fn bench_insert(&self, key: usize, val: usize);
    fn bench_remove(&self, key: usize);
}

fn prepopulate_keys(churn_space: bool) -> impl Iterator<Item = usize> {
    (0..INITIAL_SIZE).map(move |i| if churn_space { i * 2 } else { i })
}

/// Verifies once per selected backend that `bench_insert` enforces insert-if-absent semantics.
fn verify_insert_if_absent<M: BenchMap>() {
    let map = M::create_empty();
    map.bench_insert(1, 100);
    map.bench_insert(1, 200);
    assert_eq!(
        map.bench_get(1),
        Some(100),
        "BenchMap::bench_insert must preserve the existing value on duplicate insert"
    );
}

struct SkipListMapEntryBench(SkipList<MapEntry<usize, usize>, EpochGuard>);

impl BenchMap for SkipListMapEntryBench {
    fn create_empty() -> Self {
        Self(SkipList::new())
    }

    fn create_prepopulated(churn_space: bool) -> Self {
        let map = SkipList::new();
        for k in prepopulate_keys(churn_space) {
            MapCollection::insert(&map, k, k);
        }
        Self(map)
    }

    #[inline]
    fn bench_get(&self, key: usize) -> Option<usize> {
        MapCollection::get(&self.0, &key)
    }

    #[inline]
    fn bench_update(&self, key: usize, val: usize) {
        black_box(MapCollection::update(&self.0, key, val));
    }

    #[inline]
    fn bench_insert(&self, key: usize, val: usize) {
        black_box(MapCollection::insert(&self.0, key, val));
    }

    #[inline]
    fn bench_remove(&self, key: usize) {
        black_box(MapCollection::remove(&self.0, &key));
    }
}

struct SkipListPairBench(SkipList<Pair<usize, usize>, EpochGuard>);

impl BenchMap for SkipListPairBench {
    fn create_empty() -> Self {
        Self(SkipList::new())
    }

    fn create_prepopulated(churn_space: bool) -> Self {
        let map = SkipList::new();
        for k in prepopulate_keys(churn_space) {
            MapCollection::insert(&map, k, k);
        }
        Self(map)
    }

    #[inline]
    fn bench_get(&self, key: usize) -> Option<usize> {
        MapCollection::get(&self.0, &key)
    }

    #[inline]
    fn bench_update(&self, key: usize, val: usize) {
        black_box(MapCollection::update(&self.0, key, val));
    }

    #[inline]
    fn bench_insert(&self, key: usize, val: usize) {
        black_box(MapCollection::insert(&self.0, key, val));
    }

    #[inline]
    fn bench_remove(&self, key: usize) {
        black_box(MapCollection::remove(&self.0, &key));
    }
}

struct CrossbeamSkipMapBench(SkipMap<usize, usize>);

impl BenchMap for CrossbeamSkipMapBench {
    fn create_empty() -> Self {
        Self(SkipMap::new())
    }

    fn create_prepopulated(churn_space: bool) -> Self {
        let map = SkipMap::new();
        for k in prepopulate_keys(churn_space) {
            map.insert(k, k);
        }
        Self(map)
    }

    #[inline]
    fn bench_get(&self, key: usize) -> Option<usize> {
        self.0.get(&key).map(|entry| *entry.value())
    }

    /// `crossbeam_skiplist::SkipMap` has no atomic in-place value update; `SkipMap::insert`
    /// removes the old node before linking its replacement, so concurrent readers may
    /// transiently observe `None` for a pre-populated key during an update.
    #[inline]
    fn bench_update(&self, key: usize, val: usize) {
        black_box(*self.0.insert(key, val).value());
    }

    /// Insert-if-absent via `SkipMap::get_or_insert` to match `MapCollection::insert` and
    /// `TreeIndex::insert_sync`. A duplicate preserves the stored value.
    /// Racing insertions can still allocate and discard a candidate node.
    #[inline]
    fn bench_insert(&self, key: usize, val: usize) {
        black_box(*self.0.get_or_insert(key, val).value());
    }

    #[inline]
    fn bench_remove(&self, key: usize) {
        black_box(self.0.remove(&key).map(|entry| *entry.value()));
    }
}

struct SccTreeIndexBench(TreeIndex<usize, usize>);

impl BenchMap for SccTreeIndexBench {
    fn create_empty() -> Self {
        Self(TreeIndex::new())
    }

    fn create_prepopulated(churn_space: bool) -> Self {
        let map = TreeIndex::new();
        for k in prepopulate_keys(churn_space) {
            let _ = map.insert_sync(k, k);
        }
        Self(map)
    }

    #[inline]
    fn bench_get(&self, key: usize) -> Option<usize> {
        self.0.peek_with(&key, |_, v| *v)
    }

    #[inline]
    fn bench_update(&self, key: usize, val: usize) {
        self.0.upsert_sync(key, val);
    }

    #[inline]
    fn bench_insert(&self, key: usize, val: usize) {
        let _ = black_box(self.0.insert_sync(key, val));
    }

    #[inline]
    fn bench_remove(&self, key: usize) {
        black_box(self.0.remove_sync(&key));
    }
}

struct SplitOrderedHashMapBench(SplitOrderedHashMap<usize, usize, EpochGuard>);

impl BenchMap for SplitOrderedHashMapBench {
    fn create_empty() -> Self {
        Self(SplitOrderedHashMap::new())
    }

    fn create_prepopulated(churn_space: bool) -> Self {
        let map = SplitOrderedHashMap::new();
        for k in prepopulate_keys(churn_space) {
            MapCollection::insert(&map, k, k);
        }
        Self(map)
    }

    #[inline]
    fn bench_get(&self, key: usize) -> Option<usize> {
        MapCollection::get(&self.0, &key)
    }

    #[inline]
    fn bench_update(&self, key: usize, val: usize) {
        black_box(MapCollection::update(&self.0, key, val));
    }

    #[inline]
    fn bench_insert(&self, key: usize, val: usize) {
        black_box(MapCollection::insert(&self.0, key, val));
    }

    #[inline]
    fn bench_remove(&self, key: usize) {
        black_box(MapCollection::remove(&self.0, &key));
    }
}

fn run_timed<M: BenchMap>(
    map: &M,
    spec: WorkloadSpec,
    num_threads: usize,
    logical_iter_start: u64,
    iters: u64,
) -> Duration {
    let key_space = if spec.churn_space {
        INITIAL_SIZE * 2
    } else {
        INITIAL_SIZE
    };
    let update_end = spec.get_pct + spec.update_pct;
    let insert_end = update_end + spec.insert_pct;

    timing::run_workers(
        num_threads,
        |_| {
            black_box(map.bench_get(0));
        },
        |tid| {
            for iter_offset in 0..iters {
                let logical_iter = logical_iter_start.wrapping_add(iter_offset);
                // Seed by logical iteration so stream generation is independent of how
                // Criterion partitions iterations into batches.
                let mut rng = fastrand::Rng::with_seed(worker_seed(logical_iter, tid));
                let val_prefix = ((logical_iter as usize) << 24) ^ (tid << 16);
                for step in 0..OPS_PER_THREAD {
                    let key = if spec.skewed_hot_spot {
                        if rng.u8(0..100) < 80 {
                            rng.usize(0..HOT_KEYS)
                        } else {
                            rng.usize(HOT_KEYS..key_space)
                        }
                    } else {
                        rng.usize(0..key_space)
                    };
                    let roll = rng.u8(0..100);
                    if roll < spec.get_pct {
                        black_box(map.bench_get(key));
                    } else if roll < update_end {
                        map.bench_update(key, val_prefix ^ step);
                    } else if roll < insert_end {
                        map.bench_insert(key, val_prefix ^ step);
                    } else {
                        map.bench_remove(key);
                    }
                }
            }
        },
    )
}

fn bench_backend<M: BenchMap>(
    group: &mut criterion::BenchmarkGroup<'_, criterion::measurement::WallTime>,
    label: &str,
    spec: WorkloadSpec,
    num_threads: usize,
) {
    let mut map: Option<M> = None;
    let mut logical_iter: u64 = 0;
    group.bench_function(BenchmarkId::new(label, num_threads), |b| {
        let map = map.get_or_insert_with(|| {
            verify_insert_if_absent::<M>();
            M::create_prepopulated(spec.churn_space)
        });
        b.iter_custom(|iters| {
            let start_iter = logical_iter;
            logical_iter = logical_iter.wrapping_add(iters);
            run_timed(map, spec, num_threads, start_iter, iters)
        });
    });
}

fn bench_realistic_workloads(c: &mut Criterion) {
    let num_threads = max_threads().max(2);
    let total_ops = (num_threads * OPS_PER_THREAD) as u64;

    for &spec in WORKLOADS {
        let cb_label = if spec.update_pct > 0 {
            "Crossbeam SkipMap (replace)"
        } else {
            "Crossbeam SkipMap"
        };

        let mut group = c.benchmark_group(format!("{} ({}T)", spec.name, num_threads));
        group.warm_up_time(Duration::from_millis(500));
        group.measurement_time(Duration::from_secs(2));
        group.sample_size(10);
        group.throughput(Throughput::Elements(total_ops));

        bench_backend::<SkipListMapEntryBench>(
            &mut group,
            "Starfish SkipList<MapEntry>",
            spec,
            num_threads,
        );
        bench_backend::<SkipListPairBench>(
            &mut group,
            "Starfish SkipList<Pair>",
            spec,
            num_threads,
        );
        bench_backend::<CrossbeamSkipMapBench>(&mut group, cb_label, spec, num_threads);
        bench_backend::<SccTreeIndexBench>(&mut group, "scc::TreeIndex", spec, num_threads);
        bench_backend::<SplitOrderedHashMapBench>(
            &mut group,
            "SplitOrderedHashMap",
            spec,
            num_threads,
        );

        group.finish();
    }
}

criterion_group!(benches, bench_realistic_workloads);
criterion_main!(benches);
