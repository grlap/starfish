//! Compare short, concurrent single-key histories with a sequential map.
//! The schedule is free to vary. Only a result inconsistent with every
//! legal ordering fails the history check. Forced tower schedules live in
//! skip_list_map_reclamation.rs.
use starfish_core::DeferredGuard;
use starfish_core::data_structures::{MapCollection, MapEntry, Pair, SkipList, SortedList};
use starfish_crossbeam::EpochGuard;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, mpsc};
use std::thread;
use std::time::{Duration, Instant};

const KEY: u32 = 7;
const WORKERS: usize = 4;

#[derive(Clone, Copy, Debug)]
enum Op {
    Insert(u32),
    Update(u32),
    Remove,
    Get,
    Contains,
    IsEmpty,
}
use Op::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Answer {
    Flag(bool),
    Value(Option<u32>),
}
use Answer::*;

impl Op {
    fn execute(self, map: &impl MapCollection<u32, u32>) -> Answer {
        match self {
            Insert(v) => Flag(map.insert(KEY, v)),
            Update(v) => Flag(map.update(KEY, v)),
            Remove => Value(map.remove(&KEY)),
            Get => Value(map.get(&KEY)),
            Contains => Flag(map.contains(&KEY)),
            IsEmpty => Flag(map.is_empty()),
        }
    }

    fn model(self, state: &mut Option<u32>) -> Answer {
        match self {
            Insert(v) if state.is_none() => {
                *state = Some(v);
                Flag(true)
            }
            Update(v) if state.is_some() => {
                *state = Some(v);
                Flag(true)
            }
            Insert(_) | Update(_) => Flag(false),
            Remove => Value(state.take()),
            Get => Value(*state),
            Contains => Flag(state.is_some()),
            IsEmpty => Flag(state.is_none()),
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Call {
    op: Op,
    begin: usize,
    end: usize,
    answer: Answer,
}

// At most 4! candidate orders. A completed call must precede any call
// that started later. Overlapping calls can be ordered either way.
fn linearizable(state: Option<u32>, pending: &mut [Call], final_value: Option<u32>) -> bool {
    if pending.is_empty() {
        return state == final_value;
    }
    for i in 0..pending.len() {
        let call = pending[i];
        if pending.iter().any(|other| other.end < call.begin) {
            continue;
        }
        let mut next = state;
        if call.op.model(&mut next) != call.answer {
            continue;
        }
        pending.swap(0, i);
        let valid = linearizable(next, &mut pending[1..], final_value);
        pending.swap(0, i);
        if valid {
            return true;
        }
    }
    false
}

#[test]
fn oracle_rejects_lost_updates_and_respects_real_time() {
    let mut calls = [
        Call {
            op: Update(2),
            begin: 0,
            end: 5,
            answer: Flag(true),
        },
        Call {
            op: Remove,
            begin: 1,
            end: 4,
            answer: Value(Some(1)),
        },
        Call {
            op: Insert(3),
            begin: 2,
            end: 3,
            answer: Flag(true),
        },
    ];
    // Removing 1 rules out an earlier successful update to 2. That update
    // must follow reinsertion, so the final value must be 2.
    assert!(!linearizable(Some(1), &mut calls, Some(3)));
    assert!(linearizable(Some(1), &mut calls, Some(2)));
    // Make the update finish before either other call starts.
    calls[0].end = 1;
    calls[1].begin = 2;
    calls[2].begin = 3;
    calls[2].end = 5;
    assert!(!linearizable(Some(1), &mut calls, Some(2)));
    calls[1].answer = Value(Some(2));
    assert!(linearizable(Some(1), &mut calls, Some(3)));
}

fn check<M: MapCollection<u32, u32> + Default + Send + Sync + 'static>() {
    let start = Arc::new(Barrier::new(WORKERS));
    let clock = Arc::new(AtomicUsize::new(0));
    let (results, received) = mpsc::channel();
    let mut jobs = Vec::new();
    let mut workers = Vec::new();
    for _ in 0..WORKERS {
        let (submit, work) = mpsc::channel::<(Arc<M>, Op)>();
        jobs.push(submit);
        let start = start.clone();
        let clock = clock.clone();
        let results = results.clone();
        workers.push(thread::spawn(move || {
            for (map, op) in work {
                start.wait();
                let begin = clock.fetch_add(1, Ordering::SeqCst);
                let answer = op.execute(&*map);
                let end = clock.fetch_add(1, Ordering::SeqCst);
                if results
                    .send(Call {
                        op,
                        begin,
                        end,
                        answer,
                    })
                    .is_err()
                {
                    break;
                }
            }
        }));
    }
    drop(results);

    // Only dispatch another round once all four calls have returned. The
    // controller stays outside the barrier so a stuck call can time out.
    let deadline = Instant::now() + Duration::from_secs(30);
    for rotation in 0..8 {
        for initial in [None, Some(1)] {
            for fourth in [Get, Contains, IsEmpty, Update(4), Remove, Insert(4)] {
                let map = Arc::new(M::default());
                if let Some(v) = initial {
                    assert!(map.insert(KEY, v));
                }
                let mut ops = [Insert(3), Update(2), Remove, fourth];
                ops.rotate_left(rotation % WORKERS);
                for (job, op) in jobs.iter().zip(ops) {
                    job.send((map.clone(), op)).unwrap();
                }
                let mut calls = Vec::with_capacity(WORKERS);
                for _ in 0..WORKERS {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    let call = received.recv_timeout(remaining).unwrap_or_else(|e| {
                        panic!(
                            "{} {e}, {initial:?} {ops:?}, completed {calls:?}",
                            std::any::type_name::<M>()
                        )
                    });
                    calls.push(call);
                }
                let value = map.get(&KEY);
                assert!(
                    linearizable(initial, &mut calls, value),
                    "{} {initial:?} -> {calls:?} -> {value:?}",
                    std::any::type_name::<M>()
                );
                assert_eq!(map.len(), usize::from(value.is_some()));
                assert_eq!(map.is_empty(), value.is_none());
                assert_eq!(map.contains(&KEY), value.is_some());
            }
        }
    }
    drop(jobs);
    for worker in workers {
        worker.join().unwrap();
    }
}

#[test]
fn sorted_list_pair() {
    check::<SortedList<Pair<u32, u32>, DeferredGuard>>();
    check::<SortedList<Pair<u32, u32>, EpochGuard>>();
}

#[test]
fn skip_list_pair() {
    check::<SkipList<Pair<u32, u32>, DeferredGuard>>();
    check::<SkipList<Pair<u32, u32>, EpochGuard>>();
}

#[test]
fn skip_list_map_entry() {
    check::<SkipList<MapEntry<u32, u32>, DeferredGuard>>();
    check::<SkipList<MapEntry<u32, u32>, EpochGuard>>();
}
