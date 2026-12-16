//! Common mutation stream and end-state checks for SkipList and SortedList maps.
use super::{Map, keys};
use starfish_core::data_structures::MapCollection;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};

pub const STABLE: i32 = 256;
pub const CHURN: i32 = 64;
const WORKERS: u64 = 6;
const BATCH: usize = 4096;

fn operations(worker: u64) -> impl Iterator<Item = (usize, bool, u64)> {
    let mut s = 0xDEADBEEFu64 ^ (worker << 32);
    std::iter::from_fn(move || {
        s = s.wrapping_mul(6364136223846793005).wrapping_add(1);
        // Bit zero selects the operation. Reusing it for the key would
        // partition the keys into remove-only and insert-only subsets.
        let index = ((s >> 32) % CHURN as u64) as usize;
        Some((index, s & 1 == 0, s))
    })
}

#[test]
fn each_writer_inserts_and_removes_every_churn_key() {
    for worker in 0..WORKERS {
        let mut seen = [[false; 2]; CHURN as usize];
        for (index, remove, _) in operations(worker).take(BATCH) {
            seen[index][usize::from(remove)] = true;
        }
        assert!(
            seen.iter().all(|ops| *ops == [true, true]),
            "worker {worker}"
        );
    }
}

#[derive(Default, Clone, Copy)]
pub struct Counts {
    inserts: u64,
    removes: u64,
}

type Totals = [Counts; CHURN as usize];

pub fn spawn_writers(map: &Arc<Map>, stop: &Arc<AtomicBool>) -> Vec<JoinHandle<Totals>> {
    (0..WORKERS)
        .map(|worker| {
            let map = Arc::clone(map);
            let stop = Arc::clone(stop);
            thread::spawn(move || {
                let mut counts = [Counts::default(); CHURN as usize];
                let mut stream = operations(worker);
                // Finish at least one full batch, even under scheduler pressure.
                loop {
                    for (index, remove, value) in stream.by_ref().take(BATCH) {
                        let key = STABLE + index as i32;
                        if remove {
                            if map.remove(&key).is_some() {
                                counts[index].removes += 1;
                            }
                        } else if map.insert(key, value) {
                            counts[index].inserts += 1;
                        }
                    }
                    if stop.load(Ordering::Relaxed) {
                        return counts;
                    }
                }
            })
        })
        .collect()
}

pub fn check(map: &Map, writers: Vec<JoinHandle<Totals>>) {
    let mut totals = [Counts::default(); CHURN as usize];
    for writer in writers {
        for (total, local) in totals.iter_mut().zip(writer.join().unwrap()) {
            total.inserts += local.inserts;
            total.removes += local.removes;
        }
    }
    let mut expected: Vec<_> = (0..STABLE).collect();
    for key in &expected {
        assert!(map.contains(key), "missing stable key {key}");
    }
    for (index, counts) in totals.iter().enumerate() {
        let key = STABLE + index as i32;
        let present = map.contains(&key);
        assert!(
            counts.inserts > 1 && counts.removes > 1,
            "no repeated churn on {key}"
        );
        assert_eq!(
            1 + counts.inserts,
            counts.removes + u64::from(present),
            "key {key}"
        );
        if present {
            expected.push(key);
        }
    }
    eprintln!(
        "inserts_ok={} removes_ok={}",
        totals.iter().map(|c| c.inserts).sum::<u64>(),
        totals.iter().map(|c| c.removes).sum::<u64>()
    );
    assert_eq!(map.len(), expected.len());
    assert_eq!(keys(map), expected);
}

// All churn keys in the long test are above the stable keys. Exercise the
// opposite order too, so is_empty can race a claim, splice or mark at HEAD.
#[test]
fn is_empty_with_a_stable_key_behind_a_changing_front() {
    let map = Map::default();
    assert!(map.insert(100, 123));
    let start = std::sync::Barrier::new(4);
    thread::scope(|scope| {
        scope.spawn(|| {
            start.wait();
            for i in 0..20_000 {
                map.insert(10, i);
            }
        });
        scope.spawn(|| {
            start.wait();
            for _ in 0..20_000 {
                map.remove(&10);
            }
        });
        scope.spawn(|| {
            start.wait();
            for i in 0..20_000 {
                map.update(10, i);
            }
        });
        start.wait();
        for _ in 0..20_000 {
            assert!(!map.is_empty());
        }
    });
    assert_eq!(map.get(&100), Some(123));
    assert_eq!(map.len(), 1 + usize::from(map.contains(&10)));
    map.remove(&10);
    assert_eq!(map.remove(&100), Some(123));
    assert!(map.is_empty());
}
