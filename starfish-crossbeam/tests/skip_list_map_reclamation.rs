//! Reclamation of held values, interrupted towers and cached iterator nodes in a SkipList map.
//!
//! EpochGuard uses Crossbeam's process-wide collector. Run these bounded
//! reclamation checks in their own test binary so unrelated stress tests
//! cannot keep epochs pinned or queue garbage ahead of the watched nodes.
//! Within this binary, only one test may pin the collector at a time. Worker
//! threads within each test still run concurrently. The gate runs this binary under ASan.

use starfish_core::data_structures::{MapCollection, MapEntry, SkipList, SortedCollection};
use starfish_crossbeam::EpochGuard;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

static COLLECTOR_TEST: Mutex<()> = Mutex::new(());

/// Remove the published Pair while its inserter is linking the third level.
/// Unwinding the inserter must finish the pending unlink under its epoch pin.
#[test]
fn epoch_pair_reclaims_pending_tower_after_link_panic() {
    let _collector = COLLECTOR_TEST.lock().unwrap_or_else(|e| e.into_inner());
    race_pair_remove(Publish::Panic, Removal::First);
}

/// Let the remover's notification and the unwinding inserter's completion
/// swap race. Either thread can inherit retirement.
#[test]
fn epoch_pair_races_remove_with_link_panic() {
    let _collector = COLLECTOR_TEST.lock().unwrap_or_else(|e| e.into_inner());
    for _ in 0..16 {
        race_pair_remove(Publish::Panic, Removal::Race);
    }
}

#[test]
fn epoch_pair_remove_during_insert() {
    let _collector = COLLECTOR_TEST.lock().unwrap_or_else(|e| e.into_inner());
    race_pair_remove(Publish::Insert, Removal::First);
}

#[test]
fn epoch_pair_remove_during_update() {
    let _collector = COLLECTOR_TEST.lock().unwrap_or_else(|e| e.into_inner());
    race_pair_remove(Publish::Update, Removal::First);
}

#[test]
fn epoch_pair_remove_races_normal_completion() {
    let _collector = COLLECTOR_TEST.lock().unwrap_or_else(|e| e.into_inner());
    for _ in 0..16 {
        race_pair_remove(Publish::Insert, Removal::Race);
        race_pair_remove(Publish::Update, Removal::Race);
    }
}

#[derive(Clone, Copy)]
enum Publish {
    Insert,
    Update,
    Panic,
}

#[derive(Clone, Copy)]
enum Removal {
    First,
    Race,
}

// Exercise the public API. In First mode the publisher cannot complete its
// third link until a second thread returns from remove. Race mode releases
// both without constraining which linked_height operation comes first.
fn race_pair_remove(publish: Publish, timing: Removal) {
    use starfish_core::data_structures::Pair;
    use std::cmp::Ordering as CmpOrdering;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;

    struct Key(i32, Option<Box<dyn Fn() + Send + Sync>>);
    impl PartialEq for Key {
        fn eq(&self, other: &Self) -> bool {
            self.0 == other.0
        }
    }
    impl Eq for Key {}
    impl PartialOrd for Key {
        fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
            Some(self.cmp(other))
        }
    }
    impl Ord for Key {
        fn cmp(&self, other: &Self) -> CmpOrdering {
            if let Some(observe) = &other.1 {
                observe();
            }
            self.0.cmp(&other.0)
        }
    }

    let map = Arc::new(SkipList::<Pair<Key, Arc<str>>, EpochGuard>::default());
    // Two trailing ones request height three. The first insertion clamps
    // to two, then 30 and 20 both get height three. Use the public API.
    let saved = fastrand::get_seed();
    let seed = (0..1024)
        .find(|&s| fastrand::Rng::with_seed(s).u32(..).trailing_ones() == 2)
        .expect("height-three seed");
    for id in [40, 30] {
        fastrand::seed(seed);
        assert!(MapCollection::insert(
            &*map,
            Key(id, None),
            Arc::from("live")
        ));
    }

    let old = if matches!(publish, Publish::Update) {
        let value: Arc<str> = Arc::from("original");
        let watch = Arc::downgrade(&value);
        fastrand::seed(seed);
        assert!(MapCollection::insert(&*map, Key(20, None), value));
        Some(watch)
    } else {
        None
    };
    let weak = Arc::downgrade(&map);
    let links = AtomicUsize::new(0);
    // Rendezvous only after publication. A missing comparison must fail
    // the test even if the map still owns the channel's sender.
    let (signal, start) = mpsc::channel::<mpsc::Sender<()>>();
    const TIMEOUT: Duration = Duration::from_secs(10);
    let key = Key(
        20,
        Some(Box::new(move || {
            // A remover that wins the handoff may compare the same key
            // while unlinking. Never rendezvous with that thread twice.
            if links.load(Ordering::Relaxed) >= 2 {
                return;
            }
            let map = weak.upgrade().unwrap();
            // Ignore search comparisons before publication. Each subsequent
            // comparison against 20 is with successor 30 at an upper level.
            // Nested lookups use plain keys so they cannot re-enter this hook.
            let lookup = Key(20, None);
            // During UPDATE the key was already present. Check the value
            // so searches for the old carrier cannot trigger the rendezvous.
            if MapCollection::get(&*map, &lookup).as_deref() == Some("retired")
                && links.fetch_add(1, Ordering::Relaxed) == 1
            {
                let (done, completed) = mpsc::channel();
                signal.send(done).unwrap();
                if matches!(timing, Removal::First) {
                    completed
                        .recv_timeout(TIMEOUT)
                        .expect("removal must finish");
                }
                if matches!(publish, Publish::Panic) {
                    panic!("interrupted third level");
                }
            }
        })),
    );

    // Pair stores this Arc inline. After remove drops its temporary clone,
    // only destruction of the retired node can release the last strong ref.
    let value: Arc<str> = Arc::from("retired");
    let watch = Arc::downgrade(&value);
    let pin = crossbeam_epoch::pin();
    let result = std::thread::scope(|scope| {
        let list = &*map;
        scope.spawn(move || {
            let done = start
                .recv_timeout(TIMEOUT)
                .expect("inserter must reach level three");
            assert_eq!(
                MapCollection::remove(list, &Key(20, None)).as_deref(),
                Some("retired")
            );
            // In the racing case this thread may have queued retirement.
            crossbeam_epoch::pin().flush();
            if matches!(timing, Removal::First) {
                done.send(()).unwrap();
            }
        });
        fastrand::seed(seed);
        catch_unwind(AssertUnwindSafe(|| match publish {
            Publish::Insert | Publish::Panic => MapCollection::insert(list, key, value),
            Publish::Update => MapCollection::update(list, key, value),
        }))
    });
    fastrand::seed(saved);
    match publish {
        Publish::Panic => {
            let panic = result.expect_err("the third-level comparison must run");
            assert_eq!(
                panic.downcast_ref::<&str>(),
                Some(&"interrupted third level")
            );
        }
        Publish::Insert | Publish::Update => assert!(result.unwrap()),
    }
    assert_eq!(MapCollection::len(&*map), 2);
    pin.flush();
    assert_eq!(watch.strong_count(), 1);
    if let Some(old) = &old {
        assert_eq!(old.strong_count(), 1);
    }
    drop(pin);

    // No traversal may help clean up the node before actual reclamation.
    let deadline = Instant::now() + Duration::from_secs(10);
    let retained =
        || watch.strong_count() != 0 || old.as_ref().is_some_and(|w| w.strong_count() != 0);
    while retained() && Instant::now() < deadline {
        crossbeam_epoch::pin().flush();
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(!retained(), "retired carrier still retained");
    assert!(!MapCollection::contains(&*map, &Key(20, None)));
    for id in [30, 40] {
        assert_eq!(
            MapCollection::get(&*map, &Key(id, None)).as_deref(),
            Some("live")
        );
    }
}

#[test]
fn epoch_map_held_get_ref_across_remove_and_reinsert() {
    let _collector = COLLECTOR_TEST.lock().unwrap_or_else(|e| e.into_inner());
    let map = SkipList::<MapEntry<i32, Arc<str>>, EpochGuard>::default();
    let old: Arc<str> = Arc::from("before");
    let watch = Arc::downgrade(&old);
    assert!(MapCollection::insert(&map, 7, old));
    let held = map.get_ref(&7).expect("initial value");

    std::thread::scope(|scope| {
        scope.spawn(|| {
            assert_eq!(MapCollection::remove(&map, &7).as_deref(), Some("before"));
            assert!(map.get_ref(&7).is_none());
            assert!(MapCollection::insert(&map, 7, Arc::from("after")));
            crossbeam_epoch::pin().flush();
        });
    });

    assert_eq!(watch.strong_count(), 1);
    assert_eq!(&**held, "before");
    assert_eq!(&**map.get_ref(&7).expect("replacement"), "after");
    drop(held);
    let deadline = Instant::now() + Duration::from_secs(10);
    while watch.strong_count() != 0 && Instant::now() < deadline {
        crossbeam_epoch::pin().flush();
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(watch.strong_count(), 0, "retired value still retained");
}

/// TST-8: a `get_ref` handle (`EpochRef<V>`) held across thousands of concurrent
/// updates of its own key must keep the borrowed value valid (never freed while
/// pinned) and allow reclamation to resume once the handle is dropped.
#[test]
fn epoch_map_held_get_ref_across_updates_and_reclamation() {
    use std::sync::Barrier;
    use std::sync::atomic::AtomicUsize;

    struct TrackedVal {
        seq: u64,
        held_dropped: Option<Arc<AtomicBool>>,
        total_drops: Arc<AtomicUsize>,
    }

    impl Drop for TrackedVal {
        fn drop(&mut self) {
            if let Some(flag) = &self.held_dropped {
                flag.store(true, Ordering::Release);
            }
            self.total_drops.fetch_add(1, Ordering::Relaxed);
        }
    }

    const HOT: i32 = 1;
    const UPDATERS: usize = 4;
    const UPDATES_PER_THREAD: u64 = 2_000;

    let _collector = COLLECTOR_TEST.lock().unwrap_or_else(|e| e.into_inner());
    let held_dropped = Arc::new(AtomicBool::new(false));
    let total_drops = Arc::new(AtomicUsize::new(0));
    let map = Arc::new(SkipList::<MapEntry<i32, TrackedVal>, EpochGuard>::default());

    assert!(MapCollection::insert(
        &*map,
        HOT,
        TrackedVal {
            seq: 0,
            held_dropped: Some(Arc::clone(&held_dropped)),
            total_drops: Arc::clone(&total_drops),
        },
    ));

    // Hold this EpochRef across the entire update storm on HOT.
    let held = map.get_ref(&HOT).expect("initial HOT entry must exist");
    assert_eq!(held.seq, 0);

    let start = Arc::new(Barrier::new(UPDATERS + 1));
    let mut handles = Vec::with_capacity(UPDATERS);
    for t in 0..UPDATERS {
        let m = Arc::clone(&map);
        let drops = Arc::clone(&total_drops);
        let barrier = Arc::clone(&start);
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            for i in 1..=UPDATES_PER_THREAD {
                let seq = ((t as u64 + 1) << 32) | i;
                assert!(MapCollection::update(
                    &*m,
                    HOT,
                    TrackedVal {
                        seq,
                        held_dropped: None,
                        total_drops: Arc::clone(&drops),
                    },
                ));
            }
        }));
    }

    start.wait();
    for h in handles {
        h.join().unwrap();
    }

    // Even after 8,000 concurrent replacements of HOT, the held EpochRef must
    // still read its original value and must NOT have been dropped/freed.
    assert_eq!(held.seq, 0);
    assert!(
        !held_dropped.load(Ordering::Acquire),
        "held EpochRef value was dropped while handle was still alive"
    );
    // Meanwhile the live map entry has moved on to one of the updates.
    let latest = map.get_ref(&HOT).expect("HOT entry must remain present");
    assert_ne!(latest.seq, 0);
    drop(latest);

    // Release the held EpochRef and advance crossbeam's global epoch within a
    // generous deadline for sanitizer runs. Crossbeam 0.9.21 `Guard::flush()`
    // attempts global collection even with an empty local bag, so paced
    // pin/flush cycles drive reclamation without generating unrelated traffic.
    drop(held);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !held_dropped.load(Ordering::Acquire) && Instant::now() < deadline {
        let guard = crossbeam_epoch::pin();
        guard.flush();
        drop(guard);
        std::thread::sleep(Duration::from_millis(1));
    }

    assert!(
        held_dropped.load(Ordering::Acquire),
        "retired value was not reclaimed within 10s after dropping held EpochRef"
    );
}

/// Real `EpochGuard` test for `SortedCollectionIter::repin_key` and
/// `SortedCollectionRange::repin_key` (including the bounded upper-bound
/// pre-clear path): verifies that the old iterator pin retains a removed
/// `SkipNode`, that repinning allows Crossbeam's collector to eventually
/// reclaim the `SkipNode` while the iterator stays alive, and that traversal
/// resumes cleanly at the next surviving key (deterministic synchronous
/// extraction-before-reclaim ordering and single-call upper-bound refresh are
/// additionally verified in `starfish-core::map_collection_tests`).
#[test]
fn epoch_map_repin_key_reclaims_removed_pending_node() {
    use std::cmp::Ordering as CmpOrdering;

    /// Key stored inline in `SkipNode<MapEntry<TrackedKey, u64>>`.
    /// Clones (such as temporary search keys created by `repin_key`) carry
    /// `node_dropped: None`, so `node_dropped` flips to `true` ONLY when the
    /// original `SkipNode` allocation itself is destroyed by `EpochGuard`.
    struct TrackedKey {
        id: i32,
        node_dropped: Option<Arc<AtomicBool>>,
    }

    impl TrackedKey {
        fn tracked(id: i32) -> (Self, Arc<AtomicBool>) {
            let dropped = Arc::new(AtomicBool::new(false));
            (
                Self {
                    id,
                    node_dropped: Some(Arc::clone(&dropped)),
                },
                dropped,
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
                flag.store(true, Ordering::Release);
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

    // --- Part 1: SortedCollectionIter::repin_key reclaims the removed SkipNode ---
    let _collector = COLLECTOR_TEST.lock().unwrap_or_else(|e| e.into_inner());
    {
        let map = Arc::new(SkipList::<MapEntry<TrackedKey, u64>, EpochGuard>::default());
        let (k20, node_20_dropped) = TrackedKey::tracked(20);
        assert!(MapCollection::insert(&*map, TrackedKey::lookup(10), 100));
        assert!(MapCollection::insert(&*map, k20, 200));
        assert!(MapCollection::insert(&*map, TrackedKey::lookup(30), 300));

        let mut iter = SortedCollection::iter(&*map);
        assert_eq!(iter.next().unwrap().key().id, 10);

        // Pending cursor is SkipNode(20). Remove key 20 from another thread while
        // `iter` still holds its original epoch pin: SkipNode(20) must NOT be freed yet.
        let m = Arc::clone(&map);
        std::thread::spawn(move || {
            assert_eq!(
                MapCollection::remove(&*m, &TrackedKey::lookup(20)),
                Some(200)
            );
            let g = crossbeam_epoch::pin();
            g.flush();
        })
        .join()
        .unwrap();
        assert!(
            !node_20_dropped.load(Ordering::Acquire),
            "pending SkipNode(20) must stay alive while old iterator pin is held"
        );

        // Refresh `iter` via `repin_key()` and drive paced epoch flushes until
        // SkipNode(20) itself is physically reclaimed while `iter` remains alive.
        let deadline = Instant::now() + Duration::from_secs(10);
        while !node_20_dropped.load(Ordering::Acquire) && Instant::now() < deadline {
            iter.repin_key();
            let g = crossbeam_epoch::pin();
            g.flush();
            drop(g);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            node_20_dropped.load(Ordering::Acquire),
            "SkipNode(20) was not reclaimed via iter.repin_key() within 10s"
        );

        // Continuing iteration after SkipNode(20) was freed must safely yield 30.
        assert_eq!(iter.next().unwrap().key().id, 30);
        assert!(iter.next().is_none());
    }

    // --- Part 2: SortedCollectionRange::repin_key (in-range + upper-bound clear) ---
    {
        let map = Arc::new(SkipList::<MapEntry<TrackedKey, u64>, EpochGuard>::default());
        let (k20, node_20_dropped) = TrackedKey::tracked(20);
        let (k40, node_40_dropped) = TrackedKey::tracked(40);
        assert!(MapCollection::insert(&*map, TrackedKey::lookup(10), 100));
        assert!(MapCollection::insert(&*map, k20, 200));
        assert!(MapCollection::insert(&*map, TrackedKey::lookup(30), 300));
        assert!(MapCollection::insert(&*map, k40, 400));

        let mut range = SortedCollection::range(
            &*map,
            MapEntry::new(TrackedKey::lookup(10), 0)..MapEntry::new(TrackedKey::lookup(40), 0),
        );
        assert_eq!(range.next().unwrap().key().id, 10);

        // Pending cursor is SkipNode(20). Remove 20 on another thread; old range pin
        // must keep SkipNode(20) alive.
        let m = Arc::clone(&map);
        std::thread::spawn(move || {
            assert_eq!(
                MapCollection::remove(&*m, &TrackedKey::lookup(20)),
                Some(200)
            );
            let g = crossbeam_epoch::pin();
            g.flush();
        })
        .join()
        .unwrap();
        assert!(
            !node_20_dropped.load(Ordering::Acquire),
            "pending SkipNode(20) must stay alive while old range pin is held"
        );

        // Drive `range.repin_key()` until SkipNode(20) is physically freed mid-range.
        let deadline = Instant::now() + Duration::from_secs(10);
        while !node_20_dropped.load(Ordering::Acquire) && Instant::now() < deadline {
            range.repin_key();
            let g = crossbeam_epoch::pin();
            g.flush();
            drop(g);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            node_20_dropped.load(Ordering::Acquire),
            "SkipNode(20) was not reclaimed via range.repin_key() within 10s"
        );

        // Next in-range item is 30; cursor advances onto excluded upper-bound SkipNode(40).
        assert_eq!(range.next().unwrap().key().id, 30);

        // Remove SkipNode(40) from another thread; range's current pin holds it alive.
        let m = Arc::clone(&map);
        std::thread::spawn(move || {
            assert_eq!(
                MapCollection::remove(&*m, &TrackedKey::lookup(40)),
                Some(400)
            );
            let g = crossbeam_epoch::pin();
            g.flush();
        })
        .join()
        .unwrap();
        assert!(
            !node_40_dropped.load(Ordering::Acquire),
            "excluded SkipNode(40) must stay alive while range pin is still held"
        );

        // `range.repin_with` must clear the out-of-range cursor WITHOUT invoking the
        // extractor, while still refreshing the epoch pin.
        range.repin_with(|_| panic!("extractor must not run on out-of-range pending key 40"));

        // Further `range.repin_key()` + paced flushes must allow SkipNode(40) to be
        // reclaimed while `range` remains alive, and `range.next()` must return None.
        let deadline = Instant::now() + Duration::from_secs(10);
        while !node_40_dropped.load(Ordering::Acquire) && Instant::now() < deadline {
            range.repin_key();
            let g = crossbeam_epoch::pin();
            g.flush();
            drop(g);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            node_40_dropped.load(Ordering::Acquire),
            "out-of-range SkipNode(40) was not reclaimed via range.repin_key() within 10s"
        );
        assert!(range.next().is_none());
    }
}
