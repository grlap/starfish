use super::trace::Op;
use starfish_core::data_structures::MapCollection;
use std::hint::black_box;

pub fn apply<M: MapCollection<usize, usize>>(map: &M, op: Op, key: usize) {
    black_box(match op {
        Op::Insert => map.insert(key, key),
        Op::Remove => map.remove(&key).is_some(),
        Op::Read => map.contains(&key),
    });
}
