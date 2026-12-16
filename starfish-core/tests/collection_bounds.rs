//! Public collection paths and ownership bounds for live and deferred values.
use starfish_core::DeferredGuard;
use starfish_core::data_structures::{
    self as ds, MapCollection, Pair, SkipTrie, SortedList, SplitOrderedHashMap, YFastTrie,
    concurrent, sequential,
};
use static_assertions::{assert_impl_all, assert_not_impl_any, assert_type_eq_all};
use std::cell::Cell;
use std::rc::Rc;

type List<V> = SortedList<Pair<u32, V>, DeferredGuard>;
type Hash<V> = SplitOrderedHashMap<u32, V, DeferredGuard>;

// Old imports and the access-based modules must name the same types.
type Deadlines = sequential::Treap<u32, u32, u64>;
assert_type_eq_all!(
    Deadlines,
    ds::Treap<u32, u32, u64>,
    ds::sorted::Treap<u32, u32, u64>,
    ds::sorted::treap::Treap<u32, u32, u64>
);
assert_impl_all!(Deadlines: Send, Sync);
assert_impl_all!(sequential::Treap<u32, Cell<u32>, u64>: Send);
assert_not_impl_any!(sequential::Treap<u32, Cell<u32>, u64>: Sync);
assert_not_impl_any!(sequential::Treap<u32, Rc<u32>, u64>: Send, Sync);

type Set = concurrent::SkipList<u32, DeferredGuard>;
assert_type_eq_all!(concurrent::SkipNodePosition<u32>, ds::SkipNodePosition<u32>);
assert_type_eq_all!(concurrent::ListNodePosition<u32>, ds::ListNodePosition<u32>);
assert_type_eq_all!(
    concurrent::SortedCollectionIter<'static, u32, Set>,
    ds::SortedCollectionIter<'static, u32, Set>
);
assert_type_eq_all!(
    concurrent::SortedCollectionRange<'static, u32, Set, std::ops::Range<u32>>,
    ds::SortedCollectionRange<'static, u32, Set, std::ops::Range<u32>>
);
assert_type_eq_all!(
    concurrent::Ordered<std::vec::IntoIter<u32>>,
    ds::Ordered<std::vec::IntoIter<u32>>
);
assert_type_eq_all!(Set, ds::SkipList<u32, DeferredGuard>);
assert_type_eq_all!(
    concurrent::SortedList<Pair<u32, u32>, DeferredGuard>,
    List<u32>
);
assert_type_eq_all!(concurrent::SplitOrderedHashMap<u32, u32, DeferredGuard>, Hash<u32>);
assert_type_eq_all!(concurrent::SkipTrie<u32, DeferredGuard>, SkipTrie<u32, DeferredGuard>);
assert_type_eq_all!(concurrent::YFastTrie<u32, u32, DeferredGuard>, YFastTrie<u32, u32, DeferredGuard>);
assert_type_eq_all!(
    concurrent::queue::mpsc::Producer<u32>,
    ds::queue::mpsc::Producer<u32>
);

assert_not_impl_any!(List<Rc<u32>>: Send, Sync);
assert_not_impl_any!(Hash<Rc<u32>>: Send, Sync);
assert_not_impl_any!(List<Cell<u32>>: Sync);
assert_not_impl_any!(Hash<Cell<u32>>: Sync);
assert_impl_all!(List<Cell<u32>>: Send);
assert_impl_all!(Hash<Cell<u32>>: Send);
assert_impl_all!(List<String>: Send, Sync);
assert_impl_all!(Hash<String>: Send, Sync);
assert_not_impl_any!(SortedList<Rc<u32>, DeferredGuard>: Send, Sync);
assert_not_impl_any!(SplitOrderedHashMap<Rc<u32>, u32, DeferredGuard>: Send, Sync);

#[test]
fn deferred_guard_drains_local_and_borrowed_payloads() {
    type Local<'a> = Rc<Cell<&'a str>>;
    fn replace<'a>(map: impl MapCollection<u32, Local<'a>>, value: &Local<'a>) {
        assert!(map.insert(1, value.clone()));
        assert!(map.update(1, value.clone()));
        assert_eq!(map.remove(&1).as_deref(), Some(value.as_ref()));
        assert!(map.is_empty());
        drop(map);
        assert_eq!(Rc::strong_count(value), 1);
    }

    let text = String::from("local");
    let value = Rc::new(Cell::new(text.as_str()));
    replace(List::default(), &value);
    replace(Hash::with_guard(DeferredGuard::new()), &value);
    replace(
        SkipTrie::<Pair<u32, _>, DeferredGuard>::with_universe_size(16),
        &value,
    );

    let trie = YFastTrie::<u32, _, DeferredGuard>::with_bucket_max(8);
    assert!(trie.insert(1, value.clone()));
    assert_eq!(trie.remove(&1).as_ref(), Some(&value));
    drop(trie);
    assert_eq!(Rc::strong_count(&value), 1);
}
