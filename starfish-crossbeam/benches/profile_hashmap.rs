//! Profiling-only binary for hash map collections.
//!
//! Runs a single data structure doing a single operation in a tight loop.
//! Attach an external profiler (samply, Instruments, perf, callgrind).
//!
//! `profile_hashmap <n> <hashmap|skiplist-map-entry> <operation> [threads]`
//!
//! Operations:
//!   seq-insert, seq-find-hit, seq-find-miss, seq-remove, seq-mixed,
//!   concurrent-insert, concurrent-mixed, concurrent-contention

mod profile;
pub mod workload;

use starfish_core::data_structures::SplitOrderedHashMap;
use starfish_core::data_structures::hash::MapCollection;
use starfish_core::data_structures::map_entry::MapEntry;
use starfish_core::data_structures::sorted::skip_list::SkipList;
use starfish_crossbeam::EpochGuard;
use std::hint::black_box;
use std::sync::Arc;
use workload::{hash_ops, trace::Trace};

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

type EpochHashMap<K, V> = SplitOrderedHashMap<K, V, EpochGuard>;
type EpochSkipMap<K, V> = SkipList<MapEntry<K, V>, EpochGuard>;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 4 {
        eprintln!("Usage: profile_hashmap <n> <hashmap|skiplist-map-entry> <operation> [threads]");
        eprintln!("Operations: seq-insert, seq-find-hit, seq-find-miss, seq-remove, seq-mixed,");
        eprintln!("            concurrent-insert, concurrent-mixed, concurrent-contention");
        std::process::exit(1);
    }

    let n: usize = args[1].parse().expect("n must be an integer");
    let ds = &args[2];
    let op = &args[3];
    let threads: usize = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(8);

    match (ds.as_str(), op.as_str()) {
        // SplitOrderedHashMap
        ("hashmap", "seq-insert") => {
            eprintln!("Profiling hashmap seq-insert ({n} elements)...");
            let map: EpochHashMap<usize, usize> = EpochHashMap::new();
            for i in 0..n {
                black_box(map.insert(i, i));
            }
        }
        ("hashmap", "seq-find-hit") => {
            let map: EpochHashMap<usize, usize> = EpochHashMap::new();
            for i in 0..n {
                map.insert(i, i);
            }
            eprintln!("Profiling hashmap seq-find-hit ({n} elements)...");
            for i in 0..n {
                black_box(map.contains(&i));
            }
        }
        ("hashmap", "seq-find-miss") => {
            let map: EpochHashMap<usize, usize> = EpochHashMap::new();
            for i in 0..n {
                map.insert(i, i);
            }
            eprintln!("Profiling hashmap seq-find-miss ({n} elements)...");
            for i in n..2 * n {
                black_box(map.contains(&i));
            }
        }
        ("hashmap", "seq-remove") => {
            let map: EpochHashMap<usize, usize> = EpochHashMap::new();
            for i in 0..n {
                map.insert(i, i);
            }
            eprintln!("Profiling hashmap seq-remove ({n} elements)...");
            for i in 0..n {
                black_box(map.remove(&i));
            }
        }
        ("hashmap", "seq-mixed") => {
            eprintln!("Profiling hashmap seq-mixed ({n} ops)...");
            profile::run(
                EpochHashMap::new(),
                Trace::new(n, true),
                None,
                n,
                hash_ops::apply,
            );
        }
        ("hashmap", "concurrent-insert") => {
            let ops = n / threads;
            eprintln!(
                "Profiling hashmap concurrent-insert ({threads} threads, {ops} ops/thread)..."
            );
            let map = Arc::new(EpochHashMap::<usize, usize>::new());
            std::thread::scope(|s| {
                for t in 0..threads {
                    let m = Arc::clone(&map);
                    s.spawn(move || {
                        let base = t * ops;
                        for i in 0..ops {
                            black_box(m.insert(base + i, i));
                        }
                    });
                }
            });
        }
        ("hashmap", "concurrent-mixed") => {
            eprintln!("Profiling hashmap concurrent-mixed ({n} ops)...");
            profile::run(
                EpochHashMap::new(),
                Trace::new(n, true),
                Some(threads),
                n,
                hash_ops::apply,
            );
        }
        ("hashmap", "concurrent-contention") => {
            eprintln!("Profiling hashmap concurrent-contention ({n} ops)...");
            profile::run(
                EpochHashMap::new(),
                Trace::CONTENTION,
                Some(threads),
                n,
                hash_ops::apply,
            );
        }

        // SkipList<MapEntry> via MapCollection (value-CAS update)
        ("skiplist-map-entry", "seq-insert") => {
            eprintln!("Profiling skiplist-map-entry seq-insert ({n} elements)...");
            let map: EpochSkipMap<usize, usize> = EpochSkipMap::new();
            for i in 0..n {
                black_box(map.insert(i, i));
            }
        }
        ("skiplist-map-entry", "seq-find-hit") => {
            let map: EpochSkipMap<usize, usize> = EpochSkipMap::new();
            for i in 0..n {
                map.insert(i, i);
            }
            eprintln!("Profiling skiplist-map-entry seq-find-hit ({n} elements)...");
            for i in 0..n {
                black_box(map.contains(&i));
            }
        }
        ("skiplist-map-entry", "seq-find-miss") => {
            let map: EpochSkipMap<usize, usize> = EpochSkipMap::new();
            for i in 0..n {
                map.insert(i, i);
            }
            eprintln!("Profiling skiplist-map-entry seq-find-miss ({n} elements)...");
            for i in n..2 * n {
                black_box(map.contains(&i));
            }
        }
        ("skiplist-map-entry", "seq-remove") => {
            let map: EpochSkipMap<usize, usize> = EpochSkipMap::new();
            for i in 0..n {
                map.insert(i, i);
            }
            eprintln!("Profiling skiplist-map-entry seq-remove ({n} elements)...");
            for i in 0..n {
                black_box(map.remove(&i));
            }
        }
        ("skiplist-map-entry", "seq-mixed") => {
            eprintln!("Profiling skiplist-map-entry seq-mixed ({n} ops)...");
            profile::run(
                EpochSkipMap::new(),
                Trace::new(n, true),
                None,
                n,
                hash_ops::apply,
            );
        }
        ("skiplist-map-entry", "concurrent-insert") => {
            let ops = n / threads;
            eprintln!(
                "Profiling skiplist-map-entry concurrent-insert ({threads} threads, {ops} ops/thread)..."
            );
            let map = Arc::new(EpochSkipMap::<usize, usize>::new());
            std::thread::scope(|s| {
                for t in 0..threads {
                    let m = Arc::clone(&map);
                    s.spawn(move || {
                        let base = t * ops;
                        for i in 0..ops {
                            black_box(m.insert(base + i, i));
                        }
                    });
                }
            });
        }
        ("skiplist-map-entry", "concurrent-mixed") => {
            eprintln!("Profiling skiplist-map-entry concurrent-mixed ({n} ops)...");
            profile::run(
                EpochSkipMap::new(),
                Trace::new(n, true),
                Some(threads),
                n,
                hash_ops::apply,
            );
        }
        ("skiplist-map-entry", "concurrent-contention") => {
            eprintln!("Profiling skiplist-map-entry concurrent-contention ({n} ops)...");
            profile::run(
                EpochSkipMap::new(),
                Trace::CONTENTION,
                Some(threads),
                n,
                hash_ops::apply,
            );
        }

        _ => {
            eprintln!("Unknown: {ds} {op}");
            eprintln!("Data structures: hashmap, skiplist-map-entry");
            eprintln!(
                "Operations: seq-insert, seq-find-hit, seq-find-miss, seq-remove, seq-mixed,"
            );
            eprintln!("            concurrent-insert, concurrent-mixed, concurrent-contention");
            std::process::exit(1);
        }
    }

    eprintln!("Done.");
}
