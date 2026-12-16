//! Run the ordered-index contract on reactor threads and drive real epoch
//! reclamation while the index is still alive.
//! The cross-reactor scan runs in a supervised child process. Controls
//! cover a stalled writer, a silent child and an independent child exit.
//! Only this integration test links the global allocator from starfish-epoch.

#![forbid(unsafe_code)]

mod contract;
mod list;
mod supervisor;

use list::ListIndex;
use starfish_core::preemptive_synchronization::future_extension::FutureExtension;
use starfish_epoch::epoch::Epoch;
use starfish_epoch::{Cadence, DomainGuard};
use starfish_reactor::cooperative_io::io_manager::NoopIOManagerCreateOptions;
use starfish_reactor::coordinator::Coordinator;
use starfish_storage::{MvccEntry, MvccKey, VersionIndex};
use std::ops::Bound::{Excluded, Included, Unbounded};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

fn reactors(count: usize) -> Coordinator {
    let mut coordinator = Coordinator::new();
    coordinator.register_initializer(Epoch::new());
    // Only scheduling and epoch services are needed, even on hosts
    // where the platform I/O backend is unavailable.
    coordinator.initialize_with_io_manager(NoopIOManagerCreateOptions::default(), count);
    coordinator
}

#[test]
fn domain_index_obeys_the_shared_contract() {
    let mut coordinator = reactors(1);
    let result = coordinator.reactor_instance(0).spawn_external(async {
        let handle = Epoch::create_domain(Cadence::Manual);
        let empty = || ListIndex::with_guard(DomainGuard::new(&handle));
        contract::bounds(&empty());
        contract::mutations(&empty());
        contract::retained_entry(&empty());
        contract::live_cursor(&empty());
        contract::reinsert_during_scan(&empty());
        // The domain can reclaim on another thread, so use static borrows.
        let strings = ListIndex::with_guard(DomainGuard::new(&handle));
        contract::borrowed(&strings, "user", "write");
    });
    result.unwrap_result();
    coordinator.join_all().unwrap();
}

#[test]
fn deleted_payload_is_reclaimed_once_after_the_last_handle() {
    struct Counted(Arc<AtomicUsize>);
    impl Drop for Counted {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    let mut coordinator = reactors(1);
    let drops = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&drops);
    let result = coordinator.reactor_instance(0).spawn_external(async move {
        let handle = Epoch::create_domain(Cadence::Manual);
        let index = ListIndex::with_guard(DomainGuard::new(&handle));
        let key = MvccKey::new(1, 7);
        assert!(index.insert(MvccEntry::new(key, Some(Counted(Arc::clone(&count))))));
        let mut cursor = index.range(Unbounded, Unbounded);
        let held = cursor.next().unwrap();
        assert!(index.delete(&key));
        drop(cursor);

        // Epoch reclaims after two advances. Only a pin going from
        // depth zero to one catches up, so nested lookups cannot bypass
        // the returned entry's protection of the retiring epoch.
        assert!(handle.try_bump());
        // A fresh lookup would observe the new epoch if no pin were held.
        assert!(index.range(Unbounded, Unbounded).next().is_none());
        assert!(!handle.try_bump());
        assert!(Arc::ptr_eq(&held.value.as_ref().unwrap().0, &count));
        assert_eq!(count.load(Ordering::SeqCst), 0);
        drop(held);
        drop(handle.pin()); // observe the first advance
        assert!(handle.try_bump());
        drop(handle.pin()); // collect the retired node
        assert_eq!(count.load(Ordering::SeqCst), 1);
        drop(index);
        drop(handle);
    });
    result.unwrap_result();
    coordinator.join_all().unwrap();
    assert_eq!(drops.load(Ordering::SeqCst), 1);
}

#[test]
fn bounded_scans_keep_stable_neighbors_during_cross_reactor_reinsertion() {
    supervisor::run(replace_during_scans);
}

#[test]
fn deadline_stops_a_stalled_reactor_without_joining_it() {
    supervisor::check_stall();
}

fn replace_during_scans(stall_writer: bool) {
    const ROUNDS: u16 = 256;
    const TIMEOUT: Duration = Duration::from_secs(10);
    let mut coordinator = reactors(2);
    let reader = coordinator.reactor_instance(0);
    let writer = coordinator.reactor_instance(1);
    let (handle, index) = reader
        .spawn_external_with_result(async {
            let handle = Epoch::create_domain(Cadence::Manual);
            let index = Arc::new(ListIndex::with_guard(DomainGuard::new(&handle)));
            for k in 1u8..=4 {
                assert!(index.insert(MvccEntry::new(MvccKey::last(k), Some(0u16))));
            }
            (handle, index)
        })
        .unwrap_result();

    // These blocking waits require two separate, dedicated reactors.
    // Each scan spans one completed replacement. The second replacement
    // races with the rest of the scan before the next round can begin.
    let (opened, wait_open) = mpsc::channel();
    let (replaced, wait_replace) = mpsc::channel();
    let reading = Arc::clone(&index);
    let scans = reader.spawn_external(async move {
        for round in 1..=ROUNDS {
            let last = 2 * round;
            let mut scan = reading.range(Included(MvccKey::last(1)), Excluded(MvccKey::last(4)));
            assert_eq!(scan.next().unwrap().key, MvccKey::last(1));
            opened.send(()).unwrap();
            wait_replace.recv_timeout(TIMEOUT).unwrap();
            let mut next = scan.next().unwrap();
            if next.key == MvccKey::last(2) {
                // The cursor could have prefetched the previous round's
                // final version. Anything older was gone before it opened.
                let generation = next.value.unwrap();
                assert!(
                    (last - 2..=last).contains(&generation),
                    "round {round}, generation {generation}"
                );
                next = scan.next().unwrap();
            }
            assert_eq!(next.key, MvccKey::last(3));
            assert!(scan.next().is_none());

            wait_replace.recv_timeout(TIMEOUT).unwrap();
            let key = MvccKey::last(2);
            let mut fresh = reading.range(Included(key), Included(key));
            assert_eq!(fresh.next().unwrap().value, Some(last));
            assert!(fresh.next().is_none());
        }
    });
    let domain = handle.share();
    let changes = writer.spawn_external(async move {
        let key = MvccKey::last(2);
        for round in 1..=ROUNDS {
            wait_open.recv_timeout(TIMEOUT).unwrap();
            if stall_writer {
                // Both reactors are running and the reader has a live
                // cursor. Model a collection operation stuck past its deadline.
                supervisor::stall();
            }
            for generation in [2 * round - 1, 2 * round] {
                assert!(index.delete(&key));
                assert!(index.insert(MvccEntry::new(key, Some(generation))));
                let _ = domain.try_bump();
                replaced.send(()).unwrap();
            }
        }
    });
    scans.unwrap_result();
    changes.unwrap_result();
    drop(handle);
    coordinator.join_all().unwrap();
}
