//! Integration tests for `DomainGuard`: starfish-core collections running on
//! the reactor runtime with domain-scoped epoch reclamation.
//!
//! Modeled on `epoch_test.rs`: a real `Coordinator` with the `Epoch`
//! initializer, driving collection operations from reactor tasks. Run under
//! MallocScribble/ASan for reclamation regressions; assertions here cover
//! logical correctness and domain independence.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};

use starfish_core::data_structures::{SortedCollection, SortedList};
use starfish_core::guard::Guard;
use starfish_core::preemptive_synchronization::future_extension::FutureExtension;
use starfish_epoch::epoch::Epoch;
use starfish_epoch::{Cadence, DomainGuard};
use starfish_reactor::coordinator::Coordinator;

static FIRST_PIN_PANIC_DESTROYS: AtomicUsize = AtomicUsize::new(0);
static DEFAULT_FIRST_PIN_PANIC_DESTROYS: AtomicUsize = AtomicUsize::new(0);
static REPIN_PANIC_DESTROYS: AtomicUsize = AtomicUsize::new(0);
static TERMINAL_PANIC_DESTROYS: AtomicUsize = AtomicUsize::new(0);
static DEFAULT_TERMINAL_PANIC_DESTROYS: AtomicUsize = AtomicUsize::new(0);

unsafe fn destroy_for_first_pin_panic(node: *mut u64) {
    // SAFETY: Each test transfers one Box exactly once to this callback.
    unsafe { drop(Box::from_raw(node)) };
    FIRST_PIN_PANIC_DESTROYS.fetch_add(1, Ordering::SeqCst);
    panic!("expected first-pin destroy callback panic");
}

unsafe fn destroy_for_default_first_pin_panic(node: *mut u64) {
    // SAFETY: Each test transfers one Box exactly once to this callback.
    unsafe { drop(Box::from_raw(node)) };
    DEFAULT_FIRST_PIN_PANIC_DESTROYS.fetch_add(1, Ordering::SeqCst);
    panic!("expected default first-pin destroy callback panic");
}

unsafe fn destroy_for_repin_panic(node: *mut u64) {
    // SAFETY: Each test transfers one Box exactly once to this callback.
    unsafe { drop(Box::from_raw(node)) };
    REPIN_PANIC_DESTROYS.fetch_add(1, Ordering::SeqCst);
    panic!("expected repin destroy callback panic");
}

unsafe fn destroy_for_terminal_panic(node: *mut u64) {
    // SAFETY: Each test transfers one Box exactly once to this callback.
    unsafe { drop(Box::from_raw(node)) };
    TERMINAL_PANIC_DESTROYS.fetch_add(1, Ordering::SeqCst);
    panic!("expected terminal destroy callback panic");
}

unsafe fn destroy_for_default_terminal_panic(node: *mut u64) {
    // SAFETY: Each test transfers one Box exactly once to this callback.
    unsafe { drop(Box::from_raw(node)) };
    DEFAULT_TERMINAL_PANIC_DESTROYS.fetch_add(1, Ordering::SeqCst);
    panic!("expected default terminal destroy callback panic");
}

/// A dynamic-domain-bound collection works across reactors: concurrent
/// inserts, guarded reads, deletes, and reclamation via domain bumps.
#[test]
fn sorted_list_over_domain_guard_across_reactors() {
    let mut coordinator = Coordinator::new();
    coordinator.register_initializer(Epoch::new());
    coordinator.initialize(2);

    let (setup_tx, setup_rx) = std::sync::mpsc::channel();
    let setup = coordinator.reactor_instance(0).spawn_external(async move {
        let handle = Epoch::create_domain(Cadence::Manual);
        let list: Arc<SortedList<u64, DomainGuard>> =
            Arc::new(SortedList::with_guard(DomainGuard::new(&handle)));
        setup_tx.send((handle, list)).unwrap();
    });
    setup.unwrap_result();
    let (handle, list) = setup_rx.recv().unwrap();

    // Concurrent inserts of disjoint ranges from both reactors (both lazily
    // join the domain on their first pin).
    let writers: Vec<_> = (0..2u64)
        .map(|reactor| {
            let list = Arc::clone(&list);
            coordinator
                .reactor_instance(reactor as usize)
                .spawn_external(async move {
                    let base = reactor * 500;
                    for key in base..base + 500 {
                        assert!(list.insert(key));
                    }
                })
        })
        .collect();
    for writer in writers {
        writer.unwrap_result();
    }

    // Guarded reads: find (make_ref path) and zero-copy iteration.
    let list_reader = Arc::clone(&list);
    let reader = coordinator.reactor_instance(1).spawn_external(async move {
        assert_eq!(list_reader.len(), 1000);
        let item = list_reader.find(&777).expect("777 was inserted");
        assert_eq!(*item, 777);
        drop(item); // release the item-owned pin promptly

        let mut expected = 0u64;
        for value in list_reader.iter() {
            assert_eq!(*value, expected);
            expected += 1;
        }
        assert_eq!(expected, 1000);
    });
    reader.unwrap_result();

    // Delete everything (retires nodes into the domain's destruction bags).
    let list_deleter = Arc::clone(&list);
    let deleter = coordinator.reactor_instance(0).spawn_external(async move {
        for key in 0..1000u64 {
            assert!(list_deleter.delete(&key));
        }
        assert!(list_deleter.is_empty());
    });
    deleter.unwrap_result();

    // Advance the domain twice so reclamation provably runs while the
    // collection is still alive. Both joined reactors must observe each
    // epoch before the next advance — alternate pins across them.
    for _ in 0..2 {
        let domain = handle.share();
        let bumper = coordinator.reactor_instance(0).spawn_external(async move {
            assert!(domain.try_bump());
            drop(domain.pin());
        });
        bumper.unwrap_result();

        let domain = handle.share();
        let observer = coordinator.reactor_instance(1).spawn_external(async move {
            drop(domain.pin());
        });
        observer.unwrap_result();
    }

    drop(list); // drop the collection (and its guard Arc) before the handle
    drop(handle);
    coordinator.join_all().unwrap();
}

/// Readers, deleters, and domain advancement overlap on different threads.
/// Under ASan/MallocScribble this is the primary regression for the
/// non-intrusive destruction-bag path used by DomainGuard.
#[test]
fn domain_guard_reader_delete_and_bump_stress() {
    const KEYS: u64 = 128;
    const ITERATIONS: usize = 4_000;

    let mut coordinator = Coordinator::new();
    coordinator.register_initializer(Epoch::new());
    coordinator.initialize(2);

    let (setup_tx, setup_rx) = std::sync::mpsc::channel();
    let setup = coordinator.reactor_instance(0).spawn_external(async move {
        let handle = Epoch::create_domain(Cadence::Manual);
        let list: Arc<SortedList<u64, DomainGuard>> =
            Arc::new(SortedList::with_guard(DomainGuard::new(&handle)));
        for key in 0..KEYS {
            assert!(list.insert(key));
        }
        setup_tx.send((handle, list)).unwrap();
    });
    setup.unwrap_result();
    let (handle, list) = setup_rx.recv().unwrap();

    let start = Arc::new(Barrier::new(3));
    let finished = Arc::new(AtomicUsize::new(0));
    let bump_count = Arc::new(AtomicUsize::new(0));

    let reader_list = Arc::clone(&list);
    let reader_start = Arc::clone(&start);
    let reader_finished = Arc::clone(&finished);
    let reader = coordinator.reactor_instance(0).spawn_external(async move {
        reader_start.wait();
        for iteration in 0..ITERATIONS {
            let key = (iteration as u64) % KEYS;
            if let Some(value) = reader_list.find(&key) {
                assert_eq!(*value, key);
            }

            if iteration % 128 == 0 {
                let mut previous = None;
                for value in reader_list.iter() {
                    if let Some(previous) = previous {
                        assert!(previous < *value);
                    }
                    previous = Some(*value);
                }
            }
        }
        reader_finished.fetch_add(1, Ordering::Release);
    });

    let writer_list = Arc::clone(&list);
    let writer_start = Arc::clone(&start);
    let writer_finished = Arc::clone(&finished);
    let writer = coordinator.reactor_instance(1).spawn_external(async move {
        writer_start.wait();
        for iteration in 0..ITERATIONS {
            let key = (iteration as u64) % KEYS;
            assert!(writer_list.delete(&key));
            assert!(writer_list.insert(key));
        }
        writer_finished.fetch_add(1, Ordering::Release);
    });

    let bump_domain = handle.share();
    let bump_start = Arc::clone(&start);
    let bump_finished = Arc::clone(&finished);
    let observed_bumps = Arc::clone(&bump_count);
    let bumper = std::thread::spawn(move || {
        bump_start.wait();
        while bump_finished.load(Ordering::Acquire) != 2 {
            if bump_domain.try_bump() {
                observed_bumps.fetch_add(1, Ordering::Relaxed);
            }
            std::thread::yield_now();
        }
    });

    reader.unwrap_result();
    writer.unwrap_result();
    bumper.join().unwrap();
    assert!(
        bump_count.load(Ordering::Relaxed) > 0,
        "the stress run must advance the domain while operations overlap"
    );

    let validation_list = Arc::clone(&list);
    let validation = coordinator.reactor_instance(0).spawn_external(async move {
        for key in 0..KEYS {
            assert!(validation_list.contains(&key));
        }
    });
    validation.unwrap_result();
    drop(list);
    drop(handle);
    coordinator.join_all().unwrap();
}

/// `DomainGuard::default()` targets the lifecycle's default domain and works
/// with the plain `new()` constructors.
#[test]
fn default_target_uses_the_default_domain() {
    let mut coordinator = Coordinator::new();
    coordinator.register_initializer(Epoch::new());
    coordinator.initialize(1);

    let result = coordinator.reactor_instance(0).spawn_external(async {
        let list: SortedList<u64, DomainGuard> = SortedList::new();
        for key in 0..100 {
            assert!(list.insert(key));
        }
        assert!(list.contains(&42));
        let value = list.find(&42).expect("42 was inserted");
        assert_eq!(*value, 42);
        drop(value);

        for key in 0..100 {
            assert!(list.delete(&key));
        }
        assert!(list.is_empty());

        // Default-domain advancement reclaims the retired nodes.
        assert!(Epoch::bump_epoch());
        drop(Epoch::pin());
        assert!(Epoch::bump_epoch());
        drop(Epoch::pin());
    });

    coordinator.join_all().unwrap();
    result.unwrap_result();
}

/// A default-target collection binds to the first lifecycle that uses it.
/// A foreign lifecycle must fail before collection traversal, even while the
/// owner lifecycle holds a guarded reference into the collection.
#[test]
fn default_target_rejects_cross_lifecycle_use_before_traversal() {
    let mut owner = Coordinator::new();
    owner.register_initializer(Epoch::new());
    owner.initialize(1);

    let (setup_tx, setup_rx) = std::sync::mpsc::channel();
    let setup = owner.reactor_instance(0).spawn_external(async move {
        let guard = DomainGuard::default();
        let list = Arc::new(SortedList::with_guard(guard.clone()));
        assert!(list.insert(1));
        assert!(
            guard.domain_id().is_some(),
            "the collection pin must bind the cloned default guard"
        );
        setup_tx.send(list).unwrap();
    });
    setup.unwrap_result();
    let list = setup_rx.recv().unwrap();

    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let owner_list = Arc::clone(&list);
    let holder = owner.reactor_instance(0).spawn_external(async move {
        let held = owner_list.find(&1).expect("owner value must exist");
        held_tx.send(()).unwrap();
        release_rx.recv().unwrap();
        assert_eq!(*held, 1);
    });
    held_rx.recv().unwrap();

    let foreign_list = Arc::clone(&list);
    std::thread::spawn(move || {
        let mut foreign = Coordinator::new();
        foreign.register_initializer(Epoch::new());
        foreign.initialize(1);

        let rejected = foreign.reactor_instance(0).spawn_external(async move {
            assert!(
                catch_unwind(AssertUnwindSafe(|| foreign_list.delete(&1))).is_err(),
                "a foreign lifecycle must be rejected before deleting or traversing"
            );
        });
        foreign.join_all().unwrap();
        rejected.unwrap_result();
    })
    .join()
    .expect("foreign coordinator thread must not panic");

    release_tx.send(()).unwrap();
    holder.unwrap_result();

    drop(list);
    owner.join_all().unwrap();
}

/// Reusing one `Epoch` initializer creates a new lifecycle even though its
/// reusable default-domain allocation has the same `Arc` identity. A guard
/// bound in the first lifecycle must therefore reject the second before it
/// can traverse collection pointers.
#[test]
fn default_target_rejects_later_lifecycle_of_the_same_epoch() {
    let list = Arc::new(SortedList::<u64, DomainGuard>::new());
    let mut coordinator = Coordinator::new();
    coordinator.register_initializer(Epoch::new());

    coordinator.initialize(1);
    let first_list = Arc::clone(&list);
    let first = coordinator.reactor_instance(0).spawn_external(async move {
        assert!(first_list.insert(1));
        assert!(first_list.contains(&1));
    });
    coordinator.join_all().unwrap();
    first.unwrap_result();

    // The Coordinator retains the same Epoch initializer but allocates a new
    // process-unique lifecycle id and a differently sized counter-slot array.
    coordinator.initialize(2);
    let second_list = Arc::clone(&list);
    let second = coordinator.reactor_instance(1).spawn_external(async move {
        assert!(
            catch_unwind(AssertUnwindSafe(|| second_list.contains(&1))).is_err(),
            "a later lifecycle of the same Epoch must be rejected before traversal"
        );
    });
    coordinator.join_all().unwrap();
    second.unwrap_result();

    // Collection Drop directly frees still-linked nodes and does not pin the
    // lifecycle-bound guard.
    drop(list);
}

/// Explicitly shared guards preserve their domain across clones and surface
/// both off-reactor and closed-domain failures through the Guard API.
#[test]
fn custom_target_clone_and_failure_paths() {
    let mut coordinator = Coordinator::new();
    coordinator.register_initializer(Epoch::new());
    coordinator.initialize(1);

    let (setup_tx, setup_rx) = std::sync::mpsc::channel();
    let setup = coordinator.reactor_instance(0).spawn_external(async move {
        let handle = Epoch::create_domain(Cadence::Manual);
        let guard = DomainGuard::from_domain(handle.share());
        let clone = guard.clone();
        assert_eq!(guard.domain_id(), Some(handle.id()));
        assert_eq!(clone.domain_id(), Some(handle.id()));
        drop(guard.pin());
        drop(clone.pin());
        setup_tx.send((handle, guard, clone)).unwrap();
    });
    setup.unwrap_result();
    let (handle, guard, clone) = setup_rx.recv().unwrap();

    assert!(
        catch_unwind(AssertUnwindSafe(|| guard.pin())).is_err(),
        "custom guards must reject plain-thread pinning"
    );
    drop(handle);

    let closed = coordinator.reactor_instance(0).spawn_external(async move {
        let first = catch_unwind(AssertUnwindSafe(|| guard.pin())).is_err();
        let second = catch_unwind(AssertUnwindSafe(|| clone.pin())).is_err();
        assert!(
            first && second,
            "guard clones must reject pinning after their handle closes"
        );
    });
    closed.unwrap_result();

    coordinator.join_all().unwrap();
}

/// A panic from dynamic-domain first-pin catch-up must retract only the pin
/// published by that failed `pin()` call. Otherwise the counter remains
/// permanently pinned and both future reclamation and teardown wedge.
#[test]
fn dynamic_first_pin_panic_retracts_its_published_pin() {
    FIRST_PIN_PANIC_DESTROYS.store(0, Ordering::SeqCst);
    let mut coordinator = Coordinator::new();
    coordinator.register_initializer(Epoch::new());
    coordinator.initialize(1);

    let result = coordinator.reactor_instance(0).spawn_external(async {
        let handle = Epoch::create_domain(Cadence::Manual);
        let guard = DomainGuard::new(&handle);

        let token = guard.pin();
        // SAFETY: The Box is unreachable and transferred exactly once to the
        // matching destroy callback.
        unsafe {
            token.defer_destroy(Box::into_raw(Box::new(1)), destroy_for_first_pin_panic);
        }
        drop(token);

        assert!(handle.try_bump());
        drop(guard.pin()); // Observe E+1; the callback is not safe yet.
        assert!(handle.try_bump());

        let panic = catch_unwind(AssertUnwindSafe(|| drop(guard.pin())));
        assert!(panic.is_err(), "the destroy callback panic must propagate");
        assert_eq!(FIRST_PIN_PANIC_DESTROYS.load(Ordering::SeqCst), 1);

        // The failed outer pin was retracted, so a later pin and clean handle
        // teardown both remain possible.
        drop(guard.pin());
        drop(handle);
    });

    coordinator.join_all().unwrap();
    result.unwrap_result();
}

/// Default-domain first-pin catch-up runs callbacks before publishing the new
/// pin. A callback panic must therefore leave the counter unpinned so a later
/// `Epoch::pin()` and lifecycle teardown both remain usable.
#[test]
fn default_first_pin_panic_leaves_the_counter_unpinned() {
    DEFAULT_FIRST_PIN_PANIC_DESTROYS.store(0, Ordering::SeqCst);
    let mut coordinator = Coordinator::new();
    coordinator.register_initializer(Epoch::new());
    coordinator.initialize(1);

    let result = coordinator.reactor_instance(0).spawn_external(async {
        let token = Epoch::pin();
        // SAFETY: The Box is unreachable and transferred exactly once to the
        // matching destroy callback.
        unsafe {
            token.defer_destroy(
                Box::into_raw(Box::new(1)),
                destroy_for_default_first_pin_panic,
            );
        }
        drop(token);

        assert!(Epoch::bump_epoch());
        drop(Epoch::pin()); // Observe E+1; the callback is not safe yet.
        assert!(Epoch::bump_epoch());

        let panic = catch_unwind(AssertUnwindSafe(|| drop(Epoch::pin())));
        assert!(panic.is_err(), "the destroy callback panic must propagate");
        assert_eq!(DEFAULT_FIRST_PIN_PANIC_DESTROYS.load(Ordering::SeqCst), 1);

        // The failed pin never published a count, so the counter remains
        // usable and teardown observes it as unpinned.
        drop(Epoch::pin());
    });

    coordinator.join_all().unwrap();
    result.unwrap_result();
}

/// Sole-pin repin catch-up propagates a destroy panic without losing the
/// existing token or preventing subsequent observation and teardown.
#[test]
fn dynamic_repin_panic_preserves_the_live_token() {
    REPIN_PANIC_DESTROYS.store(0, Ordering::SeqCst);
    let mut coordinator = Coordinator::new();
    coordinator.register_initializer(Epoch::new());
    coordinator.initialize(1);

    let result = coordinator.reactor_instance(0).spawn_external(async {
        let handle = Epoch::create_domain(Cadence::Manual);
        let guard = DomainGuard::new(&handle);
        let mut token = guard.pin();
        // SAFETY: The Box is unreachable and transferred exactly once to the
        // matching destroy callback.
        unsafe {
            token.defer_destroy(Box::into_raw(Box::new(2)), destroy_for_repin_panic);
        }

        let initial_epoch = token.epoch_index();
        assert!(handle.try_bump());
        assert_eq!(token.repin(), initial_epoch); // Observe E+1.
        let first_observed_epoch = token.epoch_index();
        assert!(handle.try_bump());
        let callback_epoch = first_observed_epoch + 1;

        let panic = catch_unwind(AssertUnwindSafe(|| token.repin()));
        assert!(panic.is_err(), "the destroy callback panic must propagate");
        assert_eq!(REPIN_PANIC_DESTROYS.load(Ordering::SeqCst), 1);
        assert_eq!(token.epoch_index(), callback_epoch);

        assert_eq!(token.repin(), callback_epoch);
        drop(token);
        drop(handle);
    });

    coordinator.join_all().unwrap();
    result.unwrap_result();
}

/// Handle-drop terminal draining must attempt every reactor's callback before
/// propagating the first panic, after which the lifecycle sweep can release
/// the abandoned registry slot normally.
#[test]
fn dynamic_terminal_drain_collects_panics_across_counters() {
    TERMINAL_PANIC_DESTROYS.store(0, Ordering::SeqCst);
    let mut coordinator = Coordinator::new();
    coordinator.register_initializer(Epoch::new());
    coordinator.initialize(2);

    let (setup_tx, setup_rx) = std::sync::mpsc::channel();
    let setup = coordinator.reactor_instance(0).spawn_external(async move {
        let handle = Epoch::create_domain(Cadence::Manual);
        let guard = DomainGuard::new(&handle);
        setup_tx.send((handle, guard)).unwrap();
    });
    setup.unwrap_result();
    let (handle, guard) = setup_rx.recv().unwrap();

    let deferrers: Vec<_> = (0..2)
        .map(|reactor_index| {
            let guard = guard.clone();
            coordinator
                .reactor_instance(reactor_index)
                .spawn_external(async move {
                    let token = guard.pin();
                    // SAFETY: Each Box is unreachable and transferred once.
                    unsafe {
                        token.defer_destroy(
                            Box::into_raw(Box::new(reactor_index as u64)),
                            destroy_for_terminal_panic,
                        );
                    }
                })
        })
        .collect();
    for deferrer in deferrers {
        deferrer.unwrap_result();
    }

    assert!(
        catch_unwind(AssertUnwindSafe(|| drop(handle))).is_err(),
        "terminal drain must propagate the first callback panic"
    );
    assert_eq!(TERMINAL_PANIC_DESTROYS.load(Ordering::SeqCst), 2);

    coordinator.join_all().unwrap();
    drop(guard);
}

/// Default-domain counter teardown collects callback panics across multiple
/// generation bags, reports one error from `join_all`, and leaves the reusable
/// Epoch initializer ready for the next lifecycle.
#[test]
fn default_terminal_drain_collects_panics_and_allows_reuse() {
    DEFAULT_TERMINAL_PANIC_DESTROYS.store(0, Ordering::SeqCst);
    let mut coordinator = Coordinator::new();
    coordinator.register_initializer(Epoch::new());
    coordinator.initialize(1);

    let deferrer = coordinator.reactor_instance(0).spawn_external(async move {
        let token = Epoch::pin();
        // SAFETY: Each Box is unreachable and transferred once.
        unsafe {
            token.defer_destroy(
                Box::into_raw(Box::new(1)),
                destroy_for_default_terminal_panic,
            );
        }
        drop(token);

        assert!(Epoch::bump_epoch());
        let token = Epoch::pin(); // Observe E+1 without reclaiming the E bag.
        unsafe {
            token.defer_destroy(
                Box::into_raw(Box::new(2)),
                destroy_for_default_terminal_panic,
            );
        }
    });
    deferrer.unwrap_result();

    assert!(
        coordinator.join_all().is_err(),
        "default-domain teardown must report the first callback panic"
    );
    assert_eq!(DEFAULT_TERMINAL_PANIC_DESTROYS.load(Ordering::SeqCst), 2);

    coordinator.initialize(1);
    coordinator.join_all().unwrap();
}

/// A guarded reference pins only its own domain: other domains and the
/// default domain advance freely while it is held.
#[test]
fn guarded_ref_pins_only_its_own_domain() {
    let mut coordinator = Coordinator::new();
    coordinator.register_initializer(Epoch::new());
    coordinator.initialize(1);

    let result = coordinator.reactor_instance(0).spawn_external(async {
        let a = Epoch::create_domain(Cadence::Manual);
        let b = Epoch::create_domain(Cadence::Manual);

        let list_a: SortedList<u64, DomainGuard> = SortedList::with_guard(DomainGuard::new(&a));
        list_a.insert(1);

        // Hold a guarded reference into A — an item-owned pin on A only.
        let held = list_a.find(&1).expect("1 was inserted");

        assert!(a.try_bump(), "first advance sees the pinned reactor at 1");
        assert!(
            !a.try_bump(),
            "the held DomainRef must block A's second advance"
        );

        // B and the default domain are unaffected.
        drop(b.pin());
        assert!(b.try_bump());
        drop(b.pin());
        assert!(b.try_bump());
        drop(Epoch::pin());
        assert!(Epoch::bump_epoch());

        drop(held);
        drop(list_a.find(&1).expect("still present")); // re-observe A
        assert!(a.try_bump(), "A advances once the reference is dropped");

        drop(list_a);
        drop(a);
        drop(b);
    });

    coordinator.join_all().unwrap();
    result.unwrap_result();
}

/// Off-reactor use of a Default-target guard fails fast with a clear panic
/// instead of undefined behavior.
#[test]
fn plain_thread_use_panics() {
    let list: SortedList<u64, DomainGuard> = SortedList::new();
    let result = catch_unwind(AssertUnwindSafe(|| list.insert(1)));
    assert!(
        result.is_err(),
        "DomainGuard must reject plain-thread use at first operation"
    );
    // Collection Drop directly frees its remaining nodes and does not pin
    // through the stored guard, so ordinary cleanup is valid off-reactor.
    drop(list);
}
