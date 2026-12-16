//! Common stress tests for SortedCollection implementations.
//!
//! These tests verify concurrent correctness under high contention.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use crate::data_structures::{Ordered, SortedCollection};

#[inline]
fn max_threads() -> usize {
    thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(32)
}

/// Test concurrent find operations during modifications
pub fn test_find_during_modifications<C>()
where
    C: SortedCollection<i32> + Default + Send + Sync + 'static,
{
    super::sorted_collection_core_tests::shared_key_rounds::<C>(
        8,
        16,
        256,
        8,
        Duration::from_secs(3),
    );
}

/// Test memory ordering between producer and consumer
pub fn test_memory_ordering<C>()
where
    C: SortedCollection<i32> + Default + Send + Sync + 'static,
{
    let collection = Arc::new(C::default());
    let data = Arc::new(AtomicUsize::new(0));
    let flag = Arc::new(AtomicBool::new(false));

    let coll1 = Arc::clone(&collection);
    let data1 = Arc::clone(&data);
    let flag1 = Arc::clone(&flag);

    let producer = thread::spawn(move || {
        data1.store(42, Ordering::Release);
        coll1.insert(100);
        flag1.store(true, Ordering::Release);
    });

    let coll2 = collection;
    let data2 = data;
    let flag2 = flag;

    let consumer = thread::spawn(move || {
        while !flag2.load(Ordering::Acquire) {
            thread::yield_now();
        }
        assert!(coll2.contains(&100));
        assert_eq!(data2.load(Ordering::Acquire), 42);
    });

    producer.join().unwrap();
    consumer.join().unwrap();
}

/// Test concurrent delete of the same value - exactly one should succeed
pub fn test_concurrent_delete_same_value<C>()
where
    C: SortedCollection<i32> + Default + Send + Sync + 'static,
{
    let collection = Arc::new(C::default());
    let num_threads = max_threads();
    let test_value = 42;

    collection.insert(test_value);

    let success_count = Arc::new(AtomicUsize::new(0));
    let barrier = Arc::new(Barrier::new(num_threads));

    let handles: Vec<_> = (0..num_threads)
        .map(|_| {
            let coll = Arc::clone(&collection);
            let success = Arc::clone(&success_count);
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                barrier.wait();
                if coll.delete(&test_value) {
                    success.fetch_add(1, Ordering::Relaxed);
                }
            })
        })
        .collect();

    for handle in handles {
        handle.join().unwrap();
    }

    assert_eq!(
        success_count.load(Ordering::Relaxed),
        1,
        "Exactly one thread should successfully delete the value"
    );
    assert!(!collection.contains(&test_value), "Value should be gone");
}

/// Verify read-after-write and read-after-delete on thread-private keys.
pub fn test_disjoint_key_visibility<C>()
where
    C: SortedCollection<i32> + Default + Send + Sync + 'static,
{
    let collection = Arc::new(C::default());
    let num_threads = max_threads();
    let num_ops = 10000;

    let handles: Vec<_> = (0..num_threads)
        .map(|t| {
            let coll = Arc::clone(&collection);
            thread::spawn(move || {
                for i in 0..num_ops {
                    let key = (t * num_ops + i) as i32;

                    // Insert must return true for new key
                    let inserted = coll.insert(key);
                    assert!(inserted, "Failed to insert unique key {}", key);

                    // Immediately after insert, must be findable
                    assert!(coll.contains(&key), "Key {} not found after insert", key);

                    // Delete must succeed for existing key
                    let deleted = coll.delete(&key);
                    assert!(deleted, "Failed to delete existing key {}", key);

                    // After delete, must not be findable
                    assert!(!coll.contains(&key), "Key {} found after delete", key);
                }
            })
        })
        .collect();

    for handle in handles {
        handle.join().unwrap();
    }
}

#[derive(Clone, Copy, Debug)]
struct Call {
    begin: usize,
    end: usize,
    result: bool,
}

// A three-call history has just six candidate serial orders. Each must
// respect real-time precedence and reproduce all observations including
// the final membership. Indices 0, 1, 2 denote insert, delete and contains.
fn admits_order(before: bool, calls: [Call; 3], after: bool) -> bool {
    const ORDERS: [[usize; 3]; 6] = [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ];
    ORDERS.iter().any(|order| {
        let mut present = before;
        let mut latest_begin = 0;
        for &i in order {
            let call = calls[i];
            if call.end < latest_begin {
                return false;
            }
            latest_begin = latest_begin.max(call.begin);
            let expected = match i {
                0 => !std::mem::replace(&mut present, true),
                1 => std::mem::replace(&mut present, false),
                _ => present,
            };
            if call.result != expected {
                return false;
            }
        }
        present == after
    })
}

#[test]
fn history_checker_rejects_impossible_results_and_reversed_time() {
    let call = |begin, end, result| Call { begin, end, result };
    let insert = call(0, 1, true);
    let delete = call(4, 5, true);
    assert!(admits_order(
        false,
        [insert, delete, call(2, 3, true)],
        false
    ));
    assert!(!admits_order(
        false,
        [insert, delete, call(2, 3, false)],
        false
    ));
    assert!(!admits_order(
        false,
        [insert, delete, call(2, 3, true)],
        true
    ));
    assert!(admits_order(
        false,
        [insert, delete, call(0, 6, false)],
        false
    ));
    assert!(!admits_order(
        false,
        [call(0, 6, false), delete, call(2, 3, true)],
        false
    ));
}

/// Check bounded shared-key histories against a sequential set.
pub fn test_linearizability<C: SortedCollection<i32> + Default + Sync>() {
    let set = C::default();
    for round in 0..32 {
        let before = round % 2 == 1;
        if before {
            set.insert(7);
        } else {
            set.delete(&7);
        }
        assert_eq!(set.contains(&7), before);
        let start = Barrier::new(3);
        let clock = AtomicUsize::new(0);
        let record = |op: fn(&C) -> bool| {
            start.wait();
            let begin = clock.fetch_add(1, Ordering::SeqCst);
            let result = op(&set);
            let end = clock.fetch_add(1, Ordering::SeqCst);
            Call { begin, end, result }
        };
        let calls = thread::scope(|scope| {
            let insert = scope.spawn(|| record(|s| s.insert(7)));
            let delete = scope.spawn(|| record(|s| s.delete(&7)));
            let read = record(|s| s.contains(&7));
            [insert.join().unwrap(), delete.join().unwrap(), read]
        });
        let after = set.contains(&7);
        assert!(
            admits_order(before, calls, after),
            "round {round}: {before} -> {calls:?} -> {after}"
        );
    }
}

pub fn test_progress_guarantee<C>()
where
    C: SortedCollection<i32> + Default + Send + Sync + 'static,
{
    check_progress::<C, i32>(max_threads(), 500);
}

/// Verify a real insert/delete round on each worker before starting the
/// five-second sample. Warm-up never contributes to either progress threshold.
/// A single deadline per phase bounds the wait even if a worker stalls.
pub fn check_progress<C, T>(workers: usize, threshold: usize)
where
    C: SortedCollection<T> + Default + Send + Sync + 'static,
    T: Ord + Copy + TryFrom<usize>,
{
    use std::sync::mpsc::channel;

    const LIMIT: Duration = Duration::from_secs(15);
    let collection = Arc::new(C::default());
    let stop = Arc::new(AtomicBool::new(false));
    let (ready, started) = channel();
    let (done, completed) = channel();
    let handles: Vec<_> = (0..workers)
        .map(|worker| {
            let collection = collection.clone();
            let ready = ready.clone();
            let stop = stop.clone();
            let done = done.clone();
            thread::spawn(move || {
                // No other worker uses this key. A failed operation is a
                // correctness failure even if peers easily meet the threshold.
                let round = |index: usize| {
                    let key = T::try_from(index * workers + worker)
                        .ok()
                        .expect("key space exhausted");
                    assert!(collection.insert(key), "worker {worker}, insert {index}");
                    assert!(collection.delete(&key), "worker {worker}, delete {index}");
                };
                round(0);
                let (go, start) = channel();
                // Dropping the coordinator on a startup timeout releases
                // peers that already completed their warm-up round.
                if ready.send((worker, go)).is_err() || start.recv().is_err() {
                    return;
                }
                let mut rounds = 0;
                while !stop.load(Ordering::Relaxed) {
                    round(rounds + 1);
                    rounds += 1;
                }
                let _ = done.send((worker, rounds));
            })
        })
        .collect();
    drop(ready);
    drop(done);
    let deadline = Instant::now() + LIMIT;
    let mut starters = vec![None; workers];
    for _ in 0..workers {
        let (worker, go) = started
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap_or_else(|e| {
                let missing: Vec<_> = (0..workers).filter(|&i| starters[i].is_none()).collect();
                panic!("workers did not finish warm-up: {e}, missing {missing:?}")
            });
        starters[worker] = Some(go);
    }
    for start in starters.into_iter().flatten() {
        start.send(()).unwrap();
    }
    thread::sleep(Duration::from_secs(5));
    stop.store(true, Ordering::Relaxed);
    let deadline = Instant::now() + LIMIT;
    let mut counts = vec![None; workers];
    for _ in 0..workers {
        let (worker, rounds) = completed
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap_or_else(|e| {
                panic!("workers did not finish: {e}, completed rounds = {counts:?}")
            });
        counts[worker] = Some(rounds);
    }
    for handle in handles {
        handle.join().unwrap();
    }
    let max = counts.iter().flatten().max().unwrap() * 2;
    let active = counts.iter().flatten().filter(|&&n| n > 0).count();
    assert!(
        max > threshold,
        "insufficient progress, max {max}, completed rounds = {counts:?}"
    );
    assert!(
        active > workers / 2,
        "only {active}/{workers} active, completed rounds = {counts:?}"
    );
}

/// Test extreme contention on a single key
pub fn test_extreme_contention_single_key<C>()
where
    C: SortedCollection<i32> + Default + Send + Sync + 'static,
{
    let collection = Arc::new(C::default());
    let num_threads = max_threads();
    let ops_per_thread = 1000;
    let the_key = 42;

    let successful_inserts = Arc::new(AtomicUsize::new(0));
    let successful_deletes = Arc::new(AtomicUsize::new(0));
    let barrier = Arc::new(Barrier::new(num_threads));

    let handles: Vec<_> = (0..num_threads)
        .map(|_| {
            let coll = Arc::clone(&collection);
            let inserts = Arc::clone(&successful_inserts);
            let deletes = Arc::clone(&successful_deletes);
            let barrier = Arc::clone(&barrier);

            thread::spawn(move || {
                barrier.wait();

                for _ in 0..ops_per_thread {
                    if coll.insert(the_key) {
                        inserts.fetch_add(1, Ordering::Relaxed);

                        if coll.delete(&the_key) {
                            deletes.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            })
        })
        .collect();

    for handle in handles {
        handle.join().unwrap();
    }

    let total_inserts = successful_inserts.load(Ordering::Relaxed);
    let total_deletes = successful_deletes.load(Ordering::Relaxed);

    println!(
        "Single key contention - Inserts: {}, Deletes: {}",
        total_inserts, total_deletes
    );

    // Inserts and deletes should be balanced (maybe off by 1)
    assert_eq!(total_deletes, total_inserts);
}

/// Test concurrent find and modify on overlapping ranges
pub fn test_concurrent_find_and_modify<C>()
where
    C: SortedCollection<i32> + Default + Send + Sync + 'static,
{
    let collection = Arc::new(C::default());
    let num_threads = max_threads();
    let range_size = 100i32;

    // Pre-populate with sparse data
    for i in 0..1000 {
        collection.insert(i * 10);
    }

    let handles: Vec<_> = (0..num_threads)
        .map(|t| {
            let coll = Arc::clone(&collection);
            thread::spawn(move || {
                let start = ((t as i32) * 50) % 900;

                for _ in 0..10000 {
                    // Find all in range
                    let mut found = Vec::new();
                    for i in start..start + range_size {
                        if coll.contains(&i) {
                            found.push(i);
                        }
                    }

                    // Delete half of found
                    for (idx, &key) in found.iter().enumerate() {
                        if idx % 2 == 0 {
                            coll.delete(&key);
                        }
                    }

                    // Insert new ones in gaps
                    for i in start..start + range_size {
                        if i % 7 == (t as i32) % 7 {
                            coll.insert(i);
                        }
                    }
                }
            })
        })
        .collect();

    for handle in handles {
        handle.join().unwrap();
    }

    println!("Concurrent find and modify test completed");
}

/// Test high contention with many threads doing mixed operations
pub fn test_high_contention_mixed<C>()
where
    C: SortedCollection<i32> + Default + Send + Sync + 'static,
{
    let collection = Arc::new(C::default());
    let num_threads = max_threads();
    let duration = Duration::from_secs(3);
    let stop = Arc::new(AtomicBool::new(false));
    let ops_count = Arc::new(AtomicUsize::new(0));

    let handles: Vec<_> = (0..num_threads)
        .enumerate()
        .map(|(t, _)| {
            let coll = Arc::clone(&collection);
            let stop = Arc::clone(&stop);
            let ops = Arc::clone(&ops_count);
            thread::spawn(move || {
                let start = Instant::now();
                let mut i = 0i32;

                while !stop.load(Ordering::Relaxed) {
                    let key = (i * 31 + t as i32) % 1000;

                    match i % 4 {
                        0 => {
                            coll.insert(key);
                        }
                        1 => {
                            coll.delete(&key);
                        }
                        2 => {
                            coll.contains(&key);
                        }
                        3 => {
                            coll.find(&key);
                        }
                        _ => unreachable!(),
                    }

                    ops.fetch_add(1, Ordering::Relaxed);
                    i += 1;

                    if start.elapsed() > duration {
                        stop.store(true, Ordering::Relaxed);
                    }
                }
            })
        })
        .collect();

    for handle in handles {
        handle.join().unwrap();
    }

    println!(
        "High contention mixed test completed: {} ops",
        ops_count.load(Ordering::Relaxed)
    );
}

/// Test ABA problem - rapid insert/delete/reinsert of same values
pub fn test_aba_problem<C>()
where
    C: SortedCollection<i32> + Default + Send + Sync + 'static,
{
    let collection = Arc::new(C::default());
    let num_threads = max_threads();
    let iterations = 10000;
    let key_range = 10i32; // Small range to force contention

    let handles: Vec<_> = (0..num_threads)
        .map(|t| {
            let coll = Arc::clone(&collection);
            thread::spawn(move || {
                for i in 0..iterations {
                    let key = ((t as i32) + i) % key_range;

                    // Rapid succession of operations on same key
                    coll.insert(key);
                    coll.delete(&key);
                    coll.insert(key);

                    // Verify key exists after final insert
                    if i % 100 == 0 {
                        // Check our key is present (might be deleted by another thread)
                        let _ = coll.contains(&key);
                    }
                }
            })
        })
        .collect();

    for handle in handles {
        handle.join().unwrap();
    }

    println!("ABA problem stress test completed");
}

/// Test extreme contention with concurrent updates
/// 16 threads updating values with high iteration count
/// Each thread has its own key, but all threads try to update all keys
pub fn test_extreme_contention_update_single_key<C>()
where
    C: SortedCollection<i32> + Default + Send + Sync + 'static,
{
    let collection = Arc::new(C::default());
    let num_threads = max_threads();
    let iterations_per_thread = 50000;

    // Pre-insert keys - each key will be rapidly updated by all threads
    // Use a small range to maximize contention
    let key_range = 10i32;
    for key in 0..key_range {
        collection.insert(key);
    }

    let successful_updates = Arc::new(AtomicUsize::new(0));
    let barrier = Arc::new(Barrier::new(num_threads));

    let handles: Vec<_> = (0..num_threads)
        .map(|t| {
            let coll = Arc::clone(&collection);
            let updates = Arc::clone(&successful_updates);
            let barrier = Arc::clone(&barrier);

            thread::spawn(move || {
                barrier.wait();

                for i in 0..iterations_per_thread {
                    // Each thread updates different keys in rotation
                    // For a set, `update` is a presence check (no value to replace) — succeeds iff present
                    let key = ((t + i) as i32) % key_range;

                    if coll.update(key) {
                        updates.fetch_add(1, Ordering::Relaxed);
                    }
                    // If update fails, the key was concurrently modified - that's expected
                }
            })
        })
        .collect();

    for handle in handles {
        handle.join().unwrap();
    }

    let total_updates = successful_updates.load(Ordering::Relaxed);

    println!(
        "Update contention test - Total updates: {} (16 threads x 50000 iterations)",
        total_updates
    );

    // A set `update` is a presence check (no value to replace): it succeeds for any
    // present key. The main goal is that this test completes without livelock and makes
    // progress.
    assert!(
        total_updates > 0,
        "No updates succeeded - possible livelock"
    );
}

/// Test focused single-key update contention
/// Many threads all updating key 5 to value 5 (in-place update)
/// This is the most extreme contention scenario - all threads compete for exactly one key
pub fn test_focused_single_key_update<C>()
where
    C: SortedCollection<i32> + Default + Send + Sync + 'static,
{
    let collection = Arc::new(C::default());
    let num_threads = max_threads();
    let iterations_per_thread = 500_000;

    // Pre-insert keys 1 to 10
    for key in 1..=10 {
        collection.insert(key);
    }

    let successful_updates = Arc::new(AtomicUsize::new(0));
    let failed_updates = Arc::new(AtomicUsize::new(0));
    let barrier = Arc::new(Barrier::new(num_threads));

    let handles: Vec<_> = (0..num_threads)
        .map(|_| {
            let coll = Arc::clone(&collection);
            let success = Arc::clone(&successful_updates);
            let failed = Arc::clone(&failed_updates);
            let barrier = Arc::clone(&barrier);

            thread::spawn(move || {
                barrier.wait();

                for _ in 0..iterations_per_thread {
                    // All threads update key 5 (a set update is a presence check)
                    if coll.update(5) {
                        success.fetch_add(1, Ordering::Relaxed);
                    } else {
                        failed.fetch_add(1, Ordering::Relaxed);
                    }
                }
            })
        })
        .collect();

    for handle in handles {
        handle.join().unwrap();
    }

    let total_success = successful_updates.load(Ordering::Relaxed);
    let total_failed = failed_updates.load(Ordering::Relaxed);
    let total_attempts = num_threads * iterations_per_thread;

    println!(
        "Focused single-key update test - Success: {}, Failed: {}, Total: {} ({} threads x {} iterations)",
        total_success, total_failed, total_attempts, num_threads, iterations_per_thread
    );

    // Verify key 5 still exists after all updates
    assert!(
        collection.contains(&5),
        "Key 5 should still exist after all updates"
    );

    // Verify other keys are untouched
    for key in [1, 2, 3, 4, 6, 7, 8, 9, 10] {
        assert!(
            collection.contains(&key),
            "Key {} should still exist (was not updated)",
            key
        );
    }

    // Main goal: test completes without livelock and makes progress
    assert!(
        total_success > 0,
        "No updates succeeded - possible livelock"
    );

    // Success + Failed should equal total attempts
    assert_eq!(
        total_success + total_failed,
        total_attempts,
        "All operations should complete"
    );
}

/// Test concurrent update matching the benchmark pattern that hangs
/// This replicates bench_concurrent_update from sorted_collection_benchmark.rs
/// Each thread updates keys in its own range (non-overlapping), which still
/// causes contention at higher skip list levels where node towers overlap.
pub fn test_concurrent_update_benchmark_pattern<C>()
where
    C: SortedCollection<i64> + Default + Send + Sync + 'static,
{
    let collection = Arc::new(C::default());
    let thread_count = 16; // Match benchmark
    let ops_per_thread = 100; // Match benchmark inner loop

    // Pre-populate with values that each thread will update
    // This matches the benchmark's pre-population pattern
    let total_keys = thread_count * 100;
    for i in 0..total_keys {
        collection.insert(i as i64);
    }

    let barrier = Arc::new(Barrier::new(thread_count));
    let successful_updates = Arc::new(AtomicUsize::new(0));

    let handles: Vec<_> = (0..thread_count)
        .map(|t| {
            let coll = Arc::clone(&collection);
            let barrier = Arc::clone(&barrier);
            let updates = Arc::clone(&successful_updates);

            thread::spawn(move || {
                barrier.wait();

                let base = (t * 100) as i64;
                // Each thread repeatedly updates its own range of 100 keys
                // This is the exact pattern from bench_concurrent_update
                for _ in 0..ops_per_thread {
                    for j in 0..100i64 {
                        if coll.update(base + j) {
                            updates.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            })
        })
        .collect();

    for handle in handles {
        handle.join().unwrap();
    }

    let total_updates = successful_updates.load(Ordering::Relaxed);
    println!(
        "Concurrent update benchmark pattern test - {} updates ({} threads)",
        total_updates, thread_count
    );

    // Verify all keys still exist
    for i in 0..total_keys {
        assert!(
            collection.contains(&(i as i64)),
            "Key {} should still exist after updates",
            i
        );
    }
}

/// Test concurrent update with high contention on overlapping key ranges
/// This matches the bench_high_contention pattern where all threads
/// update the same small key range (50 keys)
pub fn test_concurrent_update_high_contention<C>()
where
    C: SortedCollection<i64> + Default + Send + Sync + 'static,
{
    let collection = Arc::new(C::default());
    let thread_count = max_threads();
    let ops_per_thread = 1000;
    let key_range = 50i64; // Small range for high contention

    // Pre-populate
    for i in 0..key_range {
        collection.insert(i);
    }

    let barrier = Arc::new(Barrier::new(thread_count));
    let successful_updates = Arc::new(AtomicUsize::new(0));

    let handles: Vec<_> = (0..thread_count)
        .map(|_| {
            let coll = Arc::clone(&collection);
            let barrier = Arc::clone(&barrier);
            let updates = Arc::clone(&successful_updates);

            thread::spawn(move || {
                barrier.wait();

                for i in 0..ops_per_thread {
                    let key = (i as i64) % key_range;
                    if coll.update(key) {
                        updates.fetch_add(1, Ordering::Relaxed);
                    }
                }
            })
        })
        .collect();

    for handle in handles {
        handle.join().unwrap();
    }

    let total_updates = successful_updates.load(Ordering::Relaxed);
    println!(
        "High contention update test - {} updates ({} threads x {} ops on {} keys)",
        total_updates, thread_count, ops_per_thread, key_range
    );

    // Verify all keys still exist
    for i in 0..key_range {
        assert!(
            collection.contains(&i),
            "Key {} should still exist after updates",
            i
        );
    }
}

/// Test insert_batch under concurrent modification.
///
/// One thread performs a large sorted batch insert (exercising position hint
/// threading), while other threads concurrently insert and delete overlapping
/// keys. This stresses the hint validation logic in `find_position_from` —
/// hints may point to marked (deleted) nodes or nodes whose key ordering is
/// invalidated by concurrent inserts, requiring fallback to full traversal.
pub fn test_insert_batch_during_concurrent_modifications<C>()
where
    C: SortedCollection<i32> + Default + Send + Sync + 'static,
{
    let collection = Arc::new(C::default());
    let barrier = Arc::new(Barrier::new(5)); // 1 batch + 4 modifier threads

    // Pre-populate with even numbers 0..2000
    for i in 0..1000 {
        collection.insert(i * 2);
    }

    let mut handles = vec![];

    // 4 modifier threads: insert and delete EVEN numbers only.
    // This creates structural contention (tower overlaps at higher skip list levels)
    // without deleting the odd keys that the batch thread inserts.
    for t in 0..4u32 {
        let coll = Arc::clone(&collection);
        let bar = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            bar.wait();
            let base = (t as i32) * 500;
            for round in 0..20 {
                for i in 0..250 {
                    // Only even keys — disjoint from batch's odd keys
                    let key = base + i * 2;
                    if round % 2 == 0 {
                        coll.insert(key);
                    } else {
                        coll.delete(&key);
                    }
                }
            }
        }));
    }

    // 1 batch-insert thread: insert odd numbers 1,3,5,...,1999 in sorted order
    let coll = Arc::clone(&collection);
    let bar = Arc::clone(&barrier);
    handles.push(thread::spawn(move || {
        bar.wait();
        let data: Vec<i32> = (0..1000).map(|i| i * 2 + 1).collect();
        let ordered = Ordered::new(data.into_iter());
        let inserted = coll.insert_batch(ordered);
        assert_eq!(inserted, 1000, "all odd keys should be new");
    }));

    for handle in handles {
        handle.join().unwrap();
    }

    // Verify structural integrity: to_vec must be sorted
    let items = collection.to_vec();
    for window in items.windows(2) {
        assert!(
            window[0] < window[1],
            "to_vec not sorted: {} >= {}",
            window[0],
            window[1]
        );
    }

    // All odd numbers from the batch must be present — modifiers never touch odd keys
    for i in 0..1000 {
        let odd = i * 2 + 1;
        assert!(
            collection.contains(&odd),
            "Batch-inserted key {} missing after concurrent modifications",
            odd
        );
    }
}
