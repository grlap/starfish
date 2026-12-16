use super::trace::Op;
use crossbeam_skiplist::SkipMap;
use starfish_core::data_structures::SortedCollection;
use std::hint::black_box;

pub fn apply<S: SortedCollection<i64>>(set: &S, op: Op, key: usize) {
    let k = key as i64;
    black_box(match op {
        Op::Insert => set.insert(k),
        Op::Remove => set.delete(&k),
        Op::Read => set.contains(&k),
    });
}

pub fn crossbeam(map: &SkipMap<i64, ()>, op: Op, key: usize) {
    let k = key as i64;
    match op {
        Op::Insert => {
            black_box(map.get_or_insert(k, ()));
        }
        Op::Remove => {
            black_box(map.remove(&k));
        }
        Op::Read => {
            black_box(map.contains_key(&k));
        }
    }
}
