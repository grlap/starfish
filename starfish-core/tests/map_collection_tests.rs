//! Tests for SkipList (value-CAS and node-replacement backends), SortedList,
//! SplitOrderedHashMap, and SkipTrie `MapCollection` implementations.
//!
//! Thin instantiation layer — generic test logic lives in
//! `src/common_tests/map_collection_core_tests.rs`.

use rstest::rstest;
use starfish_core::DeferredGuard;
use starfish_core::common_tests::map_collection_core_tests as map_tests;
use starfish_core::data_structures::hash::MapCollection;
use starfish_core::data_structures::hash::split_ordered_hash_map::SplitOrderedHashMap;
use starfish_core::data_structures::map_entry::MapEntry;
use starfish_core::data_structures::pair::Pair;
use starfish_core::data_structures::sorted::skip_list::SkipList;
use starfish_core::data_structures::sorted::sorted_list::SortedList;
use starfish_core::data_structures::trie::skip_trie::SkipTrie;

type SkipListMap<K, V> = SkipList<MapEntry<K, V>, DeferredGuard>;
type SkipListPairMap<K, V> = SkipList<Pair<K, V>, DeferredGuard>;
type SortedListMap<K, V> = SortedList<Pair<K, V>, DeferredGuard>;
type HashMap<K, V> = SplitOrderedHashMap<K, V, DeferredGuard>;
type SkipTrieMap<K, V> = SkipTrie<Pair<K, V>, DeferredGuard>;

#[test]
fn skip_list_deferred_guard_keeps_local_payloads_until_list_drop() {
    use std::rc::Rc;

    let text = String::from("local");
    let local = Rc::new(text.as_str());
    let map = SkipListPairMap::new();
    assert!(MapCollection::insert(&map, 1, Rc::clone(&local)));
    assert_eq!(MapCollection::remove(&map, &1), Some(Rc::clone(&local)));
    assert_eq!(Rc::strong_count(&local), 2);
    drop(map);
    assert_eq!(Rc::strong_count(&local), 1);
}

// ============================================================================
// Tests that create their own collection internally.
// `_m` is constructed only for rstest type inference; the generic test
// functions build their own instances (often Arc-wrapped for threading).
// ============================================================================

#[rstest]
#[case::skip_list(SkipListMap::<usize, String>::default())]
#[case::skip_list_pair(SkipListPairMap::<usize, String>::default())]
#[case::sorted_list(SortedListMap::<usize, String>::default())]
#[case::hash_map(HashMap::<usize, String>::default())]
#[case::skip_trie(SkipTrieMap::<usize, String>::default())]
fn test_insert_contains_get<M: MapCollection<usize, String> + Default + Send + Sync>(
    #[case] _m: M,
) {
    map_tests::test_insert_contains_get::<M>();
}

#[rstest]
#[case::skip_list(SkipListMap::<usize, String>::default())]
#[case::skip_list_pair(SkipListPairMap::<usize, String>::default())]
#[case::sorted_list(SortedListMap::<usize, String>::default())]
#[case::hash_map(HashMap::<usize, String>::default())]
#[case::skip_trie(SkipTrieMap::<usize, String>::default())]
fn test_remove_returns_value<M: MapCollection<usize, String> + Default + Send + Sync>(
    #[case] _m: M,
) {
    map_tests::test_remove_returns_value::<M>();
}

#[rstest]
#[case::skip_list(SkipListMap::<usize, usize>::default())]
#[case::skip_list_pair(SkipListPairMap::<usize, usize>::default())]
#[case::sorted_list(SortedListMap::<usize, usize>::default())]
#[case::hash_map(HashMap::<usize, usize>::default())]
#[case::skip_trie(SkipTrieMap::<usize, usize>::default())]
fn test_len_accuracy<M: MapCollection<usize, usize> + Default + Send + Sync>(#[case] _m: M) {
    map_tests::test_len_accuracy::<M>();
}

#[rstest]
#[case::skip_list(SkipListMap::<usize, String>::default())]
#[case::skip_list_pair(SkipListPairMap::<usize, String>::default())]
#[case::sorted_list(SortedListMap::<usize, String>::default())]
#[case::hash_map(HashMap::<usize, String>::default())]
#[case::skip_trie(SkipTrieMap::<usize, String>::default())]
fn test_update_value_replacement<M: MapCollection<usize, String> + Default + Send + Sync>(
    #[case] _m: M,
) {
    map_tests::test_update_value_replacement::<M>();
}

#[rstest]
#[case::skip_list(SkipListMap::<usize, usize>::default())]
#[case::skip_list_pair(SkipListPairMap::<usize, usize>::default())]
#[case::sorted_list(SortedListMap::<usize, usize>::default())]
#[case::hash_map(HashMap::<usize, usize>::default())]
#[case::skip_trie(SkipTrieMap::<usize, usize>::default())]
fn test_find_and_apply<M: MapCollection<usize, usize> + Default + Send + Sync>(#[case] _m: M) {
    map_tests::test_find_and_apply::<M>();
}

#[rstest]
#[case::skip_list(SkipListMap::<usize, usize>::default())]
#[case::skip_list_pair(SkipListPairMap::<usize, usize>::default())]
#[case::sorted_list(SortedListMap::<usize, usize>::default())]
#[case::hash_map(HashMap::<usize, usize>::default())]
#[case::skip_trie(SkipTrieMap::<usize, usize>::default())]
fn test_concurrent_insert_get_remove<
    M: MapCollection<usize, usize> + Default + Send + Sync + 'static,
>(
    #[case] _m: M,
) {
    map_tests::test_concurrent_insert_get_remove::<M>();
}

#[rstest]
#[case::skip_list(SkipListMap::<usize, usize>::default())]
#[case::skip_list_pair(SkipListPairMap::<usize, usize>::default())]
#[case::sorted_list(SortedListMap::<usize, usize>::default())]
#[case::hash_map(HashMap::<usize, usize>::default())]
#[case::skip_trie(SkipTrieMap::<usize, usize>::default())]
fn test_concurrent_update<M: MapCollection<usize, usize> + Default + Send + Sync + 'static>(
    #[case] _m: M,
) {
    map_tests::test_concurrent_update::<M>();
}

// ============================================================================
// Signed-key tests — exercises KeyBits sign-bit flip through MapCollection API
// ============================================================================

#[test]
fn test_skip_trie_signed_keys() {
    let map = SkipTrieMap::<i32, String>::default();

    // Insert negative, zero, and positive keys
    assert!(map.insert(-10, "neg10".into()));
    assert!(map.insert(-1, "neg1".into()));
    assert!(map.insert(0, "zero".into()));
    assert!(map.insert(1, "pos1".into()));
    assert!(map.insert(i32::MIN, "min".into()));
    assert!(map.insert(i32::MAX, "max".into()));

    // Find all
    assert_eq!(map.get(&-10), Some("neg10".into()));
    assert_eq!(map.get(&-1), Some("neg1".into()));
    assert_eq!(map.get(&0), Some("zero".into()));
    assert_eq!(map.get(&1), Some("pos1".into()));
    assert_eq!(map.get(&i32::MIN), Some("min".into()));
    assert_eq!(map.get(&i32::MAX), Some("max".into()));

    // Duplicate insert for negative key
    assert!(!map.insert(-1, "dup_neg1".into()));
    assert_eq!(map.get(&-1), Some("neg1".into()));

    // Update across sign boundary
    assert!(map.update(-1, "updated_neg1".into()));
    assert_eq!(map.get(&-1), Some("updated_neg1".into()));
    assert!(map.update(0, "updated_zero".into()));
    assert_eq!(map.get(&0), Some("updated_zero".into()));

    // Remove and verify
    assert_eq!(map.remove(&-10), Some("neg10".into()));
    assert!(!map.contains(&-10));
    assert_eq!(map.remove(&i32::MIN), Some("min".into()));
    assert!(!map.contains(&i32::MIN));

    assert_eq!(map.len(), 4);
}

// ============================================================================
// SkipList<MapEntry> get_ref (TST-6) & repin_key / repin_with tests
// ============================================================================

/// Deliberately non-Clone, non-Default value type to prove `get_ref`,
/// `repin_key`, and `repin_with` never require `V: Clone` or `V: Default`.
#[derive(Debug, PartialEq, Eq)]
struct NonCloneValue(u64);

#[test]
fn test_skip_list_map_get_ref_deferred_guard() {
    let map = SkipListMap::<usize, String>::default();

    // Absent key returns None.
    assert!(map.get_ref(&42).is_none());

    // Present key returns a guarded reference to the inserted value.
    assert!(map.insert(42, "v1".to_string()));
    let held_v1 = map.get_ref(&42).expect("inserted key must be present");
    assert_eq!(held_v1.as_str(), "v1");

    // Updating the key replaces the value; a fresh get_ref sees the new value,
    // while the previously held GuardedRef continues observing the old value.
    assert!(map.update(42, "v2".to_string()));
    let held_v2 = map.get_ref(&42).expect("updated key must be present");
    assert_eq!(held_v2.as_str(), "v2");
    assert_eq!(held_v1.as_str(), "v1");

    // Removing the key makes subsequent get_ref return None, while previously
    // acquired handles stay valid under DeferredGuard until the map drops.
    assert_eq!(map.remove(&42), Some("v2".to_string()));
    assert!(map.get_ref(&42).is_none());
    assert_eq!(held_v1.as_str(), "v1");
    assert_eq!(held_v2.as_str(), "v2");
}

#[test]
fn test_skip_list_map_get_ref_and_repin_key_non_clone_value() {
    use starfish_core::data_structures::SortedCollection;

    let map = SkipList::<MapEntry<i32, NonCloneValue>, DeferredGuard>::default();
    for k in [10, 20, 30, 40, 50] {
        assert!(MapCollection::insert(&map, k, NonCloneValue(k as u64 * 10)));
    }

    // Zero-copy get_ref works for non-Clone values.
    assert_eq!(map.get_ref(&20).as_deref(), Some(&NonCloneValue(200)));
    assert!(MapCollection::update(&map, 20, NonCloneValue(202)));
    assert_eq!(map.get_ref(&20).as_deref(), Some(&NonCloneValue(202)));

    // SortedCollectionIter::repin_key requires only K: Clone (V is !Clone).
    let mut iter = SortedCollection::iter(&map);
    assert_eq!(*iter.next().unwrap().key(), 10);
    // Pending key is 20; update 20 before repin_key and verify traversal resumes at 20.
    assert!(MapCollection::update(&map, 20, NonCloneValue(203)));
    iter.repin_key();
    assert_eq!(*iter.next().unwrap().key(), 20);
    // Pending key is 30; repin_key while present resumes at 30.
    iter.repin_key();
    assert_eq!(*iter.next().unwrap().key(), 30);
    assert_eq!(*iter.next().unwrap().key(), 40);
    assert_eq!(*iter.next().unwrap().key(), 50);
    assert!(iter.next().is_none());
    // Repinning an exhausted iterator stays exhausted.
    iter.repin_key();
    assert!(iter.next().is_none());

    // SortedCollectionRange::repin_key preserves the upper bound on non-Clone V.
    let start = MapEntry::new(10, NonCloneValue(0));
    let end = MapEntry::new(40, NonCloneValue(0));
    let mut range = SortedCollection::range(&map, start..=end);
    assert_eq!(*range.next().unwrap().key(), 10);
    range.repin_key();
    assert_eq!(*range.next().unwrap().key(), 20);
    range.repin_key();
    assert_eq!(*range.next().unwrap().key(), 30);
    assert_eq!(*range.next().unwrap().key(), 40);
    assert!(range.next().is_none());

    // Verify repin_key advances past a concurrently removed pending key, and
    // stops cleanly in a range when the next surviving key is past end_bound.
    let map_removable = SkipListMap::<i32, String>::default();
    for k in [10, 20, 30] {
        assert!(MapCollection::insert(&map_removable, k, format!("v{k}")));
    }
    let mut iter = SortedCollection::iter(&map_removable);
    assert_eq!(*iter.next().unwrap().key(), 10);
    assert_eq!(
        MapCollection::remove(&map_removable, &20),
        Some("v20".to_string())
    );
    iter.repin_key();
    assert_eq!(*iter.next().unwrap().key(), 30);
    assert!(iter.next().is_none());

    assert!(MapCollection::insert(&map_removable, 20, "v20".to_string()));
    let mut range = SortedCollection::range(
        &map_removable,
        MapEntry::new(10, String::new())..=MapEntry::new(25, String::new()),
    );
    assert_eq!(*range.next().unwrap().key(), 10);
    // Pending key is 20 (inside ..=25); removing 20 leaves only 30 (> 25).
    assert_eq!(
        MapCollection::remove(&map_removable, &20),
        Some("v20".to_string())
    );
    range.repin_key();
    assert!(range.next().is_none());
}

#[test]
fn test_repin_with_custom_non_clone_type_and_range_upper_bound() {
    use starfish_core::data_structures::SortedCollection;
    use std::cmp::Ordering;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    /// Non-Clone element ordered solely by `id`.
    #[derive(Debug)]
    struct NonCloneItem {
        id: i32,
        _payload: NonCloneValue,
    }

    impl PartialEq for NonCloneItem {
        fn eq(&self, other: &Self) -> bool {
            self.id == other.id
        }
    }
    impl Eq for NonCloneItem {}
    impl PartialOrd for NonCloneItem {
        fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
            Some(self.cmp(other))
        }
    }
    impl Ord for NonCloneItem {
        fn cmp(&self, other: &Self) -> Ordering {
            self.id.cmp(&other.id)
        }
    }

    let list = SkipList::<NonCloneItem, DeferredGuard>::default();
    for id in [10, 20, 30] {
        assert!(list.insert(NonCloneItem {
            id,
            _payload: NonCloneValue(id as u64),
        }));
    }

    // Direct repin_with on SortedCollectionIter with a non-Clone element.
    let mut iter = list.iter();
    assert_eq!(iter.next().unwrap().id, 10);
    let calls = AtomicUsize::new(0);
    iter.repin_with(|item| {
        calls.fetch_add(1, AtomicOrdering::Relaxed);
        NonCloneItem {
            id: item.id,
            _payload: NonCloneValue(0),
        }
    });
    assert_eq!(calls.load(AtomicOrdering::Relaxed), 1);
    assert_eq!(iter.next().unwrap().id, 20);
    assert_eq!(iter.next().unwrap().id, 30);
    assert!(iter.next().is_none());

    // Range 10..20: after yielding 10, the internal cursor sits on 20 (excluded).
    // repin_with must NOT call the extractor for out-of-range key 20.
    let start = NonCloneItem {
        id: 10,
        _payload: NonCloneValue(0),
    };
    let end = NonCloneItem {
        id: 20,
        _payload: NonCloneValue(0),
    };
    let mut range = list.range(start..end);
    assert_eq!(range.next().unwrap().id, 10);
    let out_of_bound_calls = AtomicUsize::new(0);
    range.repin_with(|item| {
        out_of_bound_calls.fetch_add(1, AtomicOrdering::Relaxed);
        NonCloneItem {
            id: item.id,
            _payload: NonCloneValue(0),
        }
    });
    assert_eq!(
        out_of_bound_calls.load(AtomicOrdering::Relaxed),
        0,
        "repin_with must not invoke extractor past range upper bound"
    );
    assert!(range.next().is_none());
}

#[test]
fn test_repin_with_panics_on_mismatched_extractor_key() {
    use starfish_core::data_structures::SortedCollection;

    let list = SkipList::<i32, DeferredGuard>::default();
    for k in [10, 20, 30] {
        assert!(list.insert(k));
    }

    // Iter: mismatched extractor must panic in both debug and release builds.
    let iter_err = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut iter = list.iter();
        assert_eq!(*iter.next().unwrap(), 10);
        iter.repin_with(|k| *k - 1);
    }))
    .expect_err("SortedCollectionIter::repin_with must panic on mismatched search key");
    let iter_msg = iter_err
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| iter_err.downcast_ref::<&str>().copied())
        .unwrap_or("");
    assert!(
        iter_msg.contains("repin_with extractor must return a key comparing equal"),
        "unexpected iter panic message: {iter_msg}"
    );

    // Range: mismatched extractor on an in-range pending key must panic too.
    let range_err = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut range = list.range(10..30);
        assert_eq!(*range.next().unwrap(), 10);
        range.repin_with(|k| *k + 1);
    }))
    .expect_err("SortedCollectionRange::repin_with must panic on mismatched search key");
    let range_msg = range_err
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| range_err.downcast_ref::<&str>().copied())
        .unwrap_or("");
    assert!(
        range_msg.contains("repin_with extractor must return a key comparing equal"),
        "unexpected range panic message: {range_msg}"
    );
}

#[test]
fn test_repin_deterministic_synchronous_reclaim_ordering_and_upper_bound_refresh() {
    use starfish_core::data_structures::SortedCollection;
    use starfish_core::guard::Guard;
    use std::cmp::Ordering as CmpOrdering;
    use std::marker::PhantomData;
    use std::ops::Deref;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering};
    use std::sync::{Arc, Mutex};

    struct DeferredEntry {
        ptr: *mut (),
        dealloc: unsafe fn(*mut ()),
    }

    // SAFETY: test runs single-threaded; deferred entries execute on the same thread.
    unsafe impl Send for DeferredEntry {}

    struct ReclaimOnRepinState {
        repin_calls: AtomicUsize,
        pending: Mutex<Vec<DeferredEntry>>,
    }

    impl ReclaimOnRepinState {
        fn drain(&self) {
            let batch = std::mem::take(&mut *self.pending.lock().unwrap());
            for entry in batch {
                // SAFETY: each pointer was registered once via `defer_destroy` with a
                // matching erased deallocator; no `TestRef` is held across `repin()`.
                unsafe { (entry.dealloc)(entry.ptr) };
            }
        }
    }

    struct ReclaimOnRepinGuard {
        state: Arc<ReclaimOnRepinState>,
    }

    impl ReclaimOnRepinGuard {
        fn new() -> (Self, Arc<ReclaimOnRepinState>) {
            let state = Arc::new(ReclaimOnRepinState {
                repin_calls: AtomicUsize::new(0),
                pending: Mutex::new(Vec::new()),
            });
            (
                Self {
                    state: Arc::clone(&state),
                },
                state,
            )
        }
    }

    impl Drop for ReclaimOnRepinGuard {
        fn drop(&mut self) {
            self.state.drain();
        }
    }

    struct TestRef<'a, T> {
        ptr: *const T,
        _marker: PhantomData<&'a T>,
    }

    impl<T> Deref for TestRef<'_, T> {
        type Target = T;
        fn deref(&self) -> &T {
            // SAFETY: single-threaded test drops every `TestRef` before invoking `repin()`.
            unsafe { &*self.ptr }
        }
    }

    // SAFETY: the fixture drains after releasing all references on repin
    // or guard drop. Its shared queue accepts only owned, Send payloads.
    unsafe impl<T: Send + 'static> starfish_core::Reclaims<T> for ReclaimOnRepinGuard {}

    impl Guard for ReclaimOnRepinGuard {
        type GuardedRef<'a, T: 'a> = TestRef<'a, T>;
        type ReadGuard = Arc<ReclaimOnRepinState>;

        fn pin(&self) -> Self::ReadGuard {
            Arc::clone(&self.state)
        }

        fn repin(guard: &mut Self::ReadGuard) {
            guard.repin_calls.fetch_add(1, AtomicOrdering::AcqRel);
            guard.drain();
        }

        unsafe fn defer_destroy<N>(&self, node: *mut N, dealloc: unsafe fn(*mut N)) {
            let entry = DeferredEntry {
                ptr: node as *mut (),
                // SAFETY: `*mut N` and `*mut ()` are thin pointers with identical ABI;
                // `ptr` is only ever passed back to this exact `dealloc` function.
                dealloc: unsafe {
                    std::mem::transmute::<unsafe fn(*mut N), unsafe fn(*mut ())>(dealloc)
                },
            };
            self.state.pending.lock().unwrap().push(entry);
        }

        unsafe fn make_ref<'a, T: 'a>(&self, ptr: *const T) -> Self::GuardedRef<'a, T> {
            TestRef {
                ptr,
                _marker: PhantomData,
            }
        }
    }

    struct TrackedKey {
        id: i32,
        node_dropped: Option<Arc<AtomicBool>>,
    }

    impl TrackedKey {
        fn tracked(id: i32) -> (Self, Arc<AtomicBool>) {
            let flag = Arc::new(AtomicBool::new(false));
            (
                Self {
                    id,
                    node_dropped: Some(Arc::clone(&flag)),
                },
                flag,
            )
        }

        fn lookup(id: i32) -> Self {
            Self {
                id,
                node_dropped: None,
            }
        }
    }

    impl Clone for TrackedKey {
        fn clone(&self) -> Self {
            Self {
                id: self.id,
                node_dropped: None,
            }
        }
    }

    impl Drop for TrackedKey {
        fn drop(&mut self) {
            if let Some(flag) = &self.node_dropped {
                flag.store(true, AtomicOrdering::Release);
            }
        }
    }

    impl PartialEq for TrackedKey {
        fn eq(&self, other: &Self) -> bool {
            self.id == other.id
        }
    }
    impl Eq for TrackedKey {}
    impl PartialOrd for TrackedKey {
        fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
            Some(self.cmp(other))
        }
    }
    impl Ord for TrackedKey {
        fn cmp(&self, other: &Self) -> CmpOrdering {
            self.id.cmp(&other.id)
        }
    }

    let (guard, state) = ReclaimOnRepinGuard::new();
    let map = SkipList::<MapEntry<TrackedKey, u64>, ReclaimOnRepinGuard>::with_guard(guard);
    let (k20, node_20_dropped) = TrackedKey::tracked(20);
    let (k40, node_40_dropped) = TrackedKey::tracked(40);
    assert!(MapCollection::insert(&map, TrackedKey::lookup(10), 100));
    assert!(MapCollection::insert(&map, k20, 200));
    assert!(MapCollection::insert(&map, TrackedKey::lookup(30), 300));
    assert!(MapCollection::insert(&map, k40, 400));

    // Case 1 (Iter): extraction and Ord-equality check MUST run BEFORE Guard::repin
    // synchronously frees the removed pending SkipNode(20).
    let mut iter = SortedCollection::iter(&map);
    assert_eq!(iter.next().unwrap().key().id, 10);
    assert_eq!(
        MapCollection::remove(&map, &TrackedKey::lookup(20)),
        Some(200)
    );
    assert!(
        !node_20_dropped.load(AtomicOrdering::Acquire),
        "SkipNode(20) must remain deferred until Guard::repin runs"
    );

    let extracted_before_reclaim = AtomicBool::new(false);
    iter.repin_with(|entry| {
        assert!(
            !node_20_dropped.load(AtomicOrdering::Acquire),
            "extractor ran after SkipNode(20) was already freed"
        );
        extracted_before_reclaim.store(true, AtomicOrdering::Release);
        MapEntry::new(entry.key().clone(), 0)
    });
    assert!(extracted_before_reclaim.load(AtomicOrdering::Acquire));
    assert_eq!(state.repin_calls.load(AtomicOrdering::Acquire), 1);
    assert!(
        node_20_dropped.load(AtomicOrdering::Acquire),
        "single repin_with call must synchronously free SkipNode(20)"
    );
    assert_eq!(iter.next().unwrap().key().id, 30);
    assert_eq!(iter.next().unwrap().key().id, 40);
    assert!(iter.next().is_none());

    // Case 2 (Range): (a) in-range pending SkipNode(20) extracted before
    // synchronous reclamation on a single `range.repin_key()` call, and
    // (b) excluded upper-bound cursor (40) cleared WITHOUT calling the
    // extractor while that SAME single `range.repin_with` call still invokes
    // Guard::repin and synchronously frees removed SkipNode(40).
    let (k20_range, node_20_range_dropped) = TrackedKey::tracked(20);
    assert!(MapCollection::insert(&map, k20_range, 200));

    let mut range = SortedCollection::range(
        &map,
        MapEntry::new(TrackedKey::lookup(10), 0)..MapEntry::new(TrackedKey::lookup(40), 0),
    );
    assert_eq!(range.next().unwrap().key().id, 10);
    assert_eq!(
        MapCollection::remove(&map, &TrackedKey::lookup(20)),
        Some(200)
    );
    assert!(
        !node_20_range_dropped.load(AtomicOrdering::Acquire),
        "in-range SkipNode(20) must remain deferred until Guard::repin runs"
    );

    let before_in_range_repin = state.repin_calls.load(AtomicOrdering::Acquire);
    range.repin_key();
    assert_eq!(
        state.repin_calls.load(AtomicOrdering::Acquire),
        before_in_range_repin + 1,
        "in-range range.repin_key() must invoke Guard::repin once"
    );
    assert!(
        node_20_range_dropped.load(AtomicOrdering::Acquire),
        "single range.repin_key() call must synchronously free SkipNode(20)"
    );
    assert_eq!(range.next().unwrap().key().id, 30);
    // Cached cursor now points at excluded upper-bound SkipNode(40).
    assert_eq!(
        MapCollection::remove(&map, &TrackedKey::lookup(40)),
        Some(400)
    );
    assert!(
        !node_40_dropped.load(AtomicOrdering::Acquire),
        "SkipNode(40) must remain deferred until Guard::repin runs"
    );

    let before_repins = state.repin_calls.load(AtomicOrdering::Acquire);
    range.repin_with(|_| panic!("extractor must not run on excluded upper-bound key 40"));
    assert_eq!(
        state.repin_calls.load(AtomicOrdering::Acquire),
        before_repins + 1,
        "excluded-cursor repin_with must still invoke Guard::repin once"
    );
    assert!(
        node_40_dropped.load(AtomicOrdering::Acquire),
        "single excluded-cursor repin_with call must synchronously free SkipNode(40)"
    );
    assert!(range.next().is_none());
}

#[rstest]
#[case::skip_list(SkipListMap::default())]
#[case::skip_list_pair(SkipListPairMap::default())]
#[case::sorted_list(SortedListMap::default())]
fn update_remove_with_timeout<M: MapCollection<i32, i32> + Send + Sync + 'static>(#[case] map: M) {
    map_tests::test_update_remove_with_timeout(map);
}
