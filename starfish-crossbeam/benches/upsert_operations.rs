//! Benchmark comparing concurrent update operations:
//! - SkipList (MapEntry and Pair), SkipTrie (Pair) and Crossbeam SkipMap replacement.
//!
//! Run with: cargo bench --package starfish-crossbeam --bench upsert_operations
//!
//! (Named "upsert", not "update": Windows UAC Installer Detection flags unsigned
//! executables whose names contain "update"/"setup"/"install"/"patch" as installers
//! and refuses to run them without elevation — os error 740 from a bare
//! `update_operations-<hash>.exe`.)

mod updates;
pub mod workload;

use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use crossbeam_skiplist::SkipMap;
use mimalloc::MiMalloc;
use starfish_core::common_tests::bench_utils::max_threads;
use starfish_core::data_structures::{MapEntry, Pair, SkipList, SkipTrie};
use starfish_crossbeam::EpochGuard;
use std::hint::black_box;
use std::time::Duration;
use workload::plan;

#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

const OPERATIONS_PER_THREAD: usize = 100_000;
const INITIAL_SIZE: usize = 500_000;

fn bench_updates(c: &mut Criterion) {
    let workers = max_threads().max(2);
    for pct in [1, 10, 50, 100] {
        let mut group = c.benchmark_group(format!("shared_random_{pct}pct_value_updates"));
        group.warm_up_time(Duration::from_millis(500));
        group.measurement_time(Duration::from_secs(3));
        group.sample_size(10);
        let plan = plan::Plan {
            workers: Some(workers),
            keys: INITIAL_SIZE,
            ops_per_worker: OPERATIONS_PER_THREAD,
            pattern: plan::Pattern::ReadUpdate { update_pct: pct },
        };
        let id = |name: &str| BenchmarkId::new(name, workers);
        updates::starfish(
            &mut group,
            id("skip_list_map_entry"),
            plan,
            SkipList::<MapEntry<usize, usize>, EpochGuard>::new,
            false,
        );
        updates::starfish(
            &mut group,
            id("skip_list_pair"),
            plan,
            SkipList::<Pair<usize, usize>, EpochGuard>::new,
            false,
        );
        updates::starfish(
            &mut group,
            id("skip_trie_pair"),
            plan,
            SkipTrie::<Pair<usize, usize>, EpochGuard>::new,
            false,
        );
        // SkipMap replaces a node. A racing read can transiently see absence.
        updates::register(
            &mut group,
            id("crossbeam_skipmap_replace"),
            plan,
            || {
                let map = SkipMap::new();
                for k in 0..plan.keys {
                    map.insert(k, 0);
                }
                map
            },
            |map, key| map.get(&key).map(|e| *e.value()),
            |map, k, change| {
                let plan::Change::Update(v) = change else {
                    unreachable!("read/update workload only replaces existing entries")
                };
                black_box(*map.insert(k, v).value());
            },
        );
    }
}

criterion_group!(benches, bench_updates);
criterion_main!(benches);
