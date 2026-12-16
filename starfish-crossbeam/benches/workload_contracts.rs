//! Small correctness checks for operation generators and worker coordination.
//! No Criterion groups or profiler entry points are linked into this test.

pub mod workload;

use starfish_core::DeferredGuard;
use starfish_core::data_structures::{
    MapCollection, MapEntry, Pair, SkipList, SkipTrie, SortedList,
};
use std::collections::BTreeSet;
use std::sync::mpsc;
use std::time::Duration;
use workload::{
    hash_ops,
    plan::{self, Change, Plan, apply_change},
    sets, timing,
    trace::{Op, Trace},
};

#[test]
fn both_writers_can_insert_and_remove_every_contended_key() {
    let trace = Trace::CONTENTION;
    let mut set: BTreeSet<_> = trace.initial().collect();
    for worker in 0..2 {
        let mut counts = vec![[0; 2]; trace.keys];
        for (op, key) in trace.operations(0, worker, 4096) {
            match op {
                Op::Insert => counts[key][0] += usize::from(set.insert(key)),
                Op::Remove => counts[key][1] += usize::from(set.remove(&key)),
                Op::Read => panic!("unexpected lookup"),
            }
        }
        assert!(counts.iter().all(|[i, d]| *i > 1 && *d > 1));
    }
}

#[test]
fn mixed_trace_is_shared_and_reproducible() {
    let trace = Trace::new(8, true);
    let stream = |i, t| trace.operations(i, t, 256).collect::<Vec<_>>();
    let first = stream(0, 0);
    assert_eq!(first, stream(0, 0));
    assert_ne!(first, stream(0, 1));
    assert_ne!(first, stream(1, 0));
    for key in 0..trace.keys {
        for action in [Op::Insert, Op::Remove, Op::Read] {
            assert!(first.contains(&(action, key)));
        }
    }
}

#[test]
fn duplicate_inserts_preserve_the_existing_entry() {
    let map = SkipList::<MapEntry<usize, usize>, DeferredGuard>::default();
    assert!(MapCollection::insert(&map, 7, 42));
    hash_ops::apply(&map, Op::Insert, 7);
    assert_eq!(map.get(&7), Some(42));

    let cb = crossbeam_skiplist::SkipMap::new();
    let original = cb.insert(7, ());
    let set = SkipList::<i64, DeferredGuard>::default();
    sets::apply(&set, Op::Insert, 7);
    sets::apply(&set, Op::Insert, 7);
    sets::crossbeam(&cb, Op::Insert, 7);
    assert!(!original.is_removed());
    assert_eq!(
        starfish_core::data_structures::SortedCollection::len(&set),
        1
    );
}

#[test]
fn throughput_counts_every_key_in_a_sweep() {
    let plan = Plan {
        workers: Some(2),
        keys: 8,
        ops_per_worker: 3 * 4,
        pattern: plan::Pattern::PartitionedSweep,
    };
    let mut values = BTreeSet::new();
    for worker in 0..2 {
        let mut visits = [0; 4];
        for (key, value) in plan.stream(0, worker) {
            visits[key - 4 * worker] += 1;
            let Some(Change::Update(value)) = value else {
                panic!("expected an update")
            };
            assert!(values.insert(value));
        }
        assert_eq!(visits, [3; 4]);
    }
    assert_eq!(values.len(), plan.operations());
    assert_eq!(plan.operations(), 24);
    assert!(
        plan.stream(1, 0)
            .all(|(_, v)| matches!(v, Some(Change::Update(value)) if !values.contains(&value)))
    );
}

#[test]
fn reads_and_writes_share_the_random_key_space() {
    let plan = Plan {
        workers: Some(2),
        keys: 4,
        ops_per_worker: 128,
        pattern: plan::Pattern::ReadUpdate { update_pct: 50 },
    };
    for worker in 0..2 {
        let mut seen = [[false; 2]; 4];
        for (k, value) in plan.stream(0, worker) {
            seen[k][usize::from(value.is_some())] = true;
        }
        assert_eq!(seen, [[true; 2]; 4]);
    }
}

#[test]
fn updates_change_values_without_changing_membership() {
    fn check<M: MapCollection<usize, usize> + Default>() {
        let map = M::default();
        assert!(map.insert(1, 0));
        for (value, reinsert) in [(1, false), (2, true), (3, false)] {
            apply_change(&map, 1, Change::Update(value), reinsert);
            assert_eq!(map.get(&1), Some(value));
            assert_eq!(map.len(), 1);
        }
    }
    check::<SkipList<MapEntry<usize, usize>, DeferredGuard>>();
    check::<SkipList<Pair<usize, usize>, DeferredGuard>>();
    check::<SortedList<Pair<usize, usize>, DeferredGuard>>();
    check::<SkipTrie<Pair<usize, usize>, DeferredGuard>>();
}

#[test]
fn shared_mutations_match_a_map_for_each_list_backend() {
    fn check<M: MapCollection<usize, usize> + Default>() {
        let plan = Plan {
            workers: Some(2),
            keys: 4,
            ops_per_worker: 512,
            pattern: plan::Pattern::SharedMutations,
        };
        let map = M::default();
        let mut model = [Some(0), None, Some(0), None];
        for k in plan.initial() {
            assert!(map.insert(k, 0));
        }
        assert_eq!(map.len(), 2);
        for worker in 0..2 {
            let mut successes = [[false; 3]; 4];
            for (key, change) in plan.stream(0, worker) {
                let change = change.unwrap();
                match (change, model[key]) {
                    (Change::Insert(v), None) => {
                        successes[key][0] = true;
                        model[key] = Some(v);
                    }
                    (Change::Update(v), Some(_)) => {
                        successes[key][1] = true;
                        model[key] = Some(v);
                    }
                    (Change::Remove, Some(_)) => {
                        successes[key][2] = true;
                        model[key] = None;
                    }
                    _ => {}
                }
                apply_change(&map, key, change, false);
                assert_eq!(map.get(&key), model[key]);
            }
            assert_eq!(successes, [[true; 3]; 4]);
        }
    }
    check::<SortedList<Pair<usize, usize>, DeferredGuard>>();
    check::<SkipList<Pair<usize, usize>, DeferredGuard>>();
    check::<SkipList<MapEntry<usize, usize>, DeferredGuard>>();
}

#[test]
fn tls_teardown_waits_for_the_last_worker() {
    use std::cell::RefCell;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    struct OnExit(Arc<AtomicUsize>, mpsc::Sender<usize>);
    impl Drop for OnExit {
        fn drop(&mut self) {
            let _ = self.1.send(self.0.load(Ordering::SeqCst));
        }
    }
    thread_local! {
        static SENTINEL: RefCell<Option<OnExit>> = const { RefCell::new(None) };
    }
    let finished = Arc::new(AtomicUsize::new(0));
    let (send, results) = mpsc::channel();
    timing::run_workers(
        2,
        |_| {
            SENTINEL.set(Some(OnExit(finished.clone(), send.clone())));
        },
        |worker| {
            if worker == 1 {
                while finished.load(Ordering::SeqCst) == 0 {
                    std::thread::yield_now();
                }
            }
            finished.fetch_add(1, Ordering::SeqCst);
        },
    );
    drop(send);
    assert_eq!(results.into_iter().collect::<Vec<_>>(), [2, 2]);
}

#[test]
fn a_worker_panic_releases_both_rendezvous() {
    for during_warmup in [true, false] {
        let (send, result) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let failure = std::panic::catch_unwind(|| {
                timing::run_workers(
                    2,
                    |id| {
                        if during_warmup && id == 1 {
                            panic!("warm-up");
                        }
                    },
                    |id| {
                        if !during_warmup && id == 1 {
                            panic!("worker");
                        }
                    },
                );
            });
            send.send(failure.is_err()).unwrap();
        });
        assert!(
            result
                .recv_timeout(Duration::from_secs(5))
                .expect("blocked peer")
        );
        handle.join().unwrap();
    }
}
