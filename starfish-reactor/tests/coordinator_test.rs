use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::{future::Future, thread};

use starfish_core::preemptive_synchronization::countdown_event::CountdownEvent;
use starfish_core::preemptive_synchronization::future_extension::FutureExtension;
use starfish_reactor::cooperative_synchronization::lock::CooperativeFairLock;
use starfish_reactor::coordinator::{CooperativeInitializer, Coordinator};
use starfish_reactor::reactor::{Reactor, cooperative_yield};

/// Tests the basic lifecycle of a Coordinator instance:
/// 1. Creates a new Coordinator
/// 2. Initializes it with 2 workers
/// 3. Verifies that join_all() completes successfully, ensuring all workers terminate properly
///
/// This test checks the fundamental functionality of creating, initializing, and
/// gracefully shutting down a Coordinator without any errors.
///
#[test]
fn test_create_coordinator() {
    let mut coordinator = Coordinator::new();
    _ = coordinator.initialize(2);

    _ = coordinator.join_all();
}

#[test]
fn zero_reactor_lifecycle_initializes_and_tears_down() {
    let init_count = Arc::new(AtomicUsize::new(0));
    let uninit_count = Arc::new(AtomicUsize::new(0));
    let observed_reactor_counts = Arc::new(Mutex::new(Vec::new()));
    let mut coordinator = Coordinator::new();
    coordinator.register_initializer(LifecycleInitializer {
        init_count: Arc::clone(&init_count),
        uninit_count: Arc::clone(&uninit_count),
        observed_reactor_counts: Arc::clone(&observed_reactor_counts),
    });

    coordinator.initialize(0);
    assert_eq!(coordinator.reactor_count(), 0);
    coordinator.join_all().unwrap();

    assert_eq!(init_count.load(Ordering::Relaxed), 1);
    assert_eq!(uninit_count.load(Ordering::Relaxed), 1);
    assert_eq!(*observed_reactor_counts.lock().unwrap(), [0]);
}

struct LifecycleInitializer {
    init_count: Arc<AtomicUsize>,
    uninit_count: Arc<AtomicUsize>,
    observed_reactor_counts: Arc<Mutex<Vec<usize>>>,
}

struct NoopInitializer;

impl CooperativeInitializer for NoopInitializer {
    fn init(&self, _: &Coordinator) {}

    unsafe fn uninit(&self, _: &Coordinator) {}

    unsafe fn init_reactor(&self, _: &Reactor) {}

    unsafe fn uninit_reactor(&self, _: &Reactor) {}
}

impl CooperativeInitializer for LifecycleInitializer {
    fn init(&self, _: &Coordinator) {
        self.init_count.fetch_add(1, Ordering::Relaxed);
    }

    unsafe fn uninit(&self, coordinator: &Coordinator) {
        self.observed_reactor_counts
            .lock()
            .unwrap()
            .push(coordinator.reactor_count());
        self.uninit_count.fetch_add(1, Ordering::Relaxed);
    }

    unsafe fn init_reactor(&self, _: &Reactor) {}

    unsafe fn uninit_reactor(&self, _: &Reactor) {}
}

#[test]
fn initializer_global_teardown_runs_once_after_reactors_are_dropped() {
    let init_count = Arc::new(AtomicUsize::new(0));
    let uninit_count = Arc::new(AtomicUsize::new(0));
    let observed_reactor_counts = Arc::new(Mutex::new(Vec::new()));
    let mut coordinator = Coordinator::new();
    coordinator.register_initializer(LifecycleInitializer {
        init_count: Arc::clone(&init_count),
        uninit_count: Arc::clone(&uninit_count),
        observed_reactor_counts: Arc::clone(&observed_reactor_counts),
    });

    coordinator.join_all().unwrap();
    assert_eq!(uninit_count.load(Ordering::Relaxed), 0);

    coordinator.initialize(1);
    coordinator.join_all().unwrap();
    assert_eq!(init_count.load(Ordering::Relaxed), 1);
    assert_eq!(uninit_count.load(Ordering::Relaxed), 1);
    assert_eq!(*observed_reactor_counts.lock().unwrap(), [1]);

    coordinator.join_all().unwrap();
    assert_eq!(uninit_count.load(Ordering::Relaxed), 1);

    coordinator.initialize(2);
    coordinator.join_all().unwrap();
    assert_eq!(init_count.load(Ordering::Relaxed), 2);
    assert_eq!(uninit_count.load(Ordering::Relaxed), 2);
    assert_eq!(*observed_reactor_counts.lock().unwrap(), [1, 2]);
}

#[test]
fn active_lifecycle_rejects_initializer_registration() {
    let mut coordinator = Coordinator::new();
    coordinator.initialize(1);
    let result = catch_unwind(AssertUnwindSafe(|| {
        coordinator.register_initializer(NoopInitializer);
    }));
    assert!(result.is_err());
    coordinator.join_all().unwrap();
}

#[test]
fn active_lifecycle_rejects_double_initialize() {
    let mut coordinator = Coordinator::new();
    coordinator.initialize(1);
    let result = catch_unwind(AssertUnwindSafe(|| coordinator.initialize(1)));
    assert!(result.is_err());
    coordinator.join_all().unwrap();
}

#[test]
fn thread_local_accessor_rejects_nested_active_coordinators() {
    let mut first = Coordinator::new();
    first.initialize(1);

    let mut second = Coordinator::new();
    let payload = catch_unwind(AssertUnwindSafe(|| second.initialize(1)))
        .expect_err("a thread may not install a second active Coordinator lifecycle");
    let message = payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("non-string panic payload");
    assert!(message.contains("another Coordinator lifecycle is already active"));

    first.join_all().unwrap();
    second.initialize(1);
    second.join_all().unwrap();
}

struct RecordingInitializer {
    name: &'static str,
    events: Arc<Mutex<Vec<String>>>,
    panic_in_init: bool,
    panic_in_init_reactor: bool,
}

impl RecordingInitializer {
    fn record(&self, event: &str) {
        self.events
            .lock()
            .unwrap()
            .push(format!("{event}:{}", self.name));
    }
}

impl CooperativeInitializer for RecordingInitializer {
    fn init(&self, _: &Coordinator) {
        self.record("init");
        assert!(!self.panic_in_init, "initializer requested a panic");
    }

    unsafe fn uninit(&self, _: &Coordinator) {
        self.record("uninit");
    }

    unsafe fn init_reactor(&self, _: &Reactor) {
        self.record("init_reactor");
        assert!(
            !self.panic_in_init_reactor,
            "reactor initializer requested a panic"
        );
    }

    unsafe fn uninit_reactor(&self, _: &Reactor) {
        self.record("uninit_reactor");
    }
}

#[test]
fn partial_global_initialization_unwinds_completed_prefix() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut coordinator = Coordinator::new();
    coordinator.register_initializer(RecordingInitializer {
        name: "first",
        events: Arc::clone(&events),
        panic_in_init: false,
        panic_in_init_reactor: false,
    });
    coordinator.register_initializer(RecordingInitializer {
        name: "second",
        events: Arc::clone(&events),
        panic_in_init: true,
        panic_in_init_reactor: false,
    });

    let result = catch_unwind(AssertUnwindSafe(|| coordinator.initialize(1)));
    assert!(result.is_err());
    assert_eq!(
        *events.lock().unwrap(),
        ["init:first", "init:second", "uninit:first"]
    );
}

#[test]
fn initializer_teardown_runs_in_reverse_registration_order() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut coordinator = Coordinator::new();
    for name in ["first", "second"] {
        coordinator.register_initializer(RecordingInitializer {
            name,
            events: Arc::clone(&events),
            panic_in_init: false,
            panic_in_init_reactor: false,
        });
    }

    coordinator.initialize(1);
    coordinator.join_all().unwrap();

    assert_eq!(
        *events.lock().unwrap(),
        [
            "init:first",
            "init:second",
            "init_reactor:first",
            "init_reactor:second",
            "uninit_reactor:second",
            "uninit_reactor:first",
            "uninit:second",
            "uninit:first",
        ]
    );
}

#[test]
fn partial_reactor_initialization_unwinds_completed_prefix() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut coordinator = Coordinator::new();
    coordinator.register_initializer(RecordingInitializer {
        name: "first",
        events: Arc::clone(&events),
        panic_in_init: false,
        panic_in_init_reactor: false,
    });
    coordinator.register_initializer(RecordingInitializer {
        name: "second",
        events: Arc::clone(&events),
        panic_in_init: false,
        panic_in_init_reactor: true,
    });

    // Two reactors exercises initialization fan-in and abort teardown. A
    // worker failure must prevent initialize() from publishing an active
    // lifecycle rather than leaving an open remote for a dead worker.
    let payload = catch_unwind(AssertUnwindSafe(|| coordinator.initialize(2)))
        .expect_err("per-reactor initialization failure must abort initialize");
    let message = payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("non-string panic payload");
    assert!(message.contains("reactor initializer requested a panic"));
    assert_eq!(coordinator.reactor_count(), 0);
    coordinator.join_all().unwrap();
    let events = events.lock().unwrap();
    for expected in ["init:first", "init:second", "uninit:second", "uninit:first"] {
        assert_eq!(events.iter().filter(|event| *event == expected).count(), 1);
    }
    for expected in [
        "init_reactor:first",
        "init_reactor:second",
        "uninit_reactor:first",
    ] {
        assert_eq!(events.iter().filter(|event| *event == expected).count(), 2);
    }
}

#[test]
fn dropping_active_coordinator_runs_full_teardown() {
    let init_count = Arc::new(AtomicUsize::new(0));
    let uninit_count = Arc::new(AtomicUsize::new(0));
    let observed_reactor_counts = Arc::new(Mutex::new(Vec::new()));
    {
        let mut coordinator = Coordinator::new();
        coordinator.register_initializer(LifecycleInitializer {
            init_count: Arc::clone(&init_count),
            uninit_count: Arc::clone(&uninit_count),
            observed_reactor_counts: Arc::clone(&observed_reactor_counts),
        });
        coordinator.initialize(2);
    }

    assert_eq!(init_count.load(Ordering::Relaxed), 1);
    assert_eq!(uninit_count.load(Ordering::Relaxed), 1);
    assert_eq!(*observed_reactor_counts.lock().unwrap(), [2]);
}

struct ReactorTeardownCounter(Arc<AtomicUsize>);

impl CooperativeInitializer for ReactorTeardownCounter {
    fn init(&self, _: &Coordinator) {}

    unsafe fn uninit(&self, _: &Coordinator) {}

    unsafe fn init_reactor(&self, _: &Reactor) {}

    unsafe fn uninit_reactor(&self, _: &Reactor) {
        self.0.fetch_add(1, Ordering::Release);
    }
}

#[test]
fn reactor_panic_still_runs_per_reactor_teardown() {
    let teardown_count = Arc::new(AtomicUsize::new(0));
    let mut coordinator = Coordinator::new();
    coordinator.register_initializer(ReactorTeardownCounter(Arc::clone(&teardown_count)));
    coordinator.initialize(1);
    let _panic_task = coordinator
        .reactor_instance(0)
        .spawn_external(async { panic!("intentional reactor panic") });

    assert!(coordinator.join_all().is_err());
    assert_eq!(teardown_count.load(Ordering::Acquire), 1);
}

#[test]
fn retained_external_reactor_rejects_work_after_join() {
    let mut coordinator = Coordinator::new();
    coordinator.initialize(1);
    let reactor = coordinator.reactor_instance(0);
    coordinator.join_all().unwrap();

    let result = catch_unwind(AssertUnwindSafe(|| {
        drop(reactor.spawn_external(async {}));
    }));
    assert!(result.is_err());
}

#[test]
fn cross_reactor_terminal_cancellation_releases_parked_waiter() {
    let blocker = CooperativeFairLock::new(());
    let blocker_guard = blocker.try_acquire().unwrap();
    let target_scheduled = Arc::new(CountdownEvent::new(1));
    let mut coordinator = Coordinator::new();
    coordinator.initialize(2);

    let target = coordinator.reactor_instance(0);
    let source = coordinator.reactor_instance(1);
    let task_target_scheduled = Arc::clone(&target_scheduled);
    let target_blocker = blocker.clone();
    let completion = source.spawn_external(async move {
        let target_completion = target.spawn_external(async move {
            let _guard = target_blocker.acquire().await;
            panic!("the terminally parked target must not acquire the blocker");
        });
        let _ = task_target_scheduled.signal();
        target_completion.await;
    });

    target_scheduled.wait();
    coordinator.join_all().unwrap();
    drop(blocker_guard);

    let payload = catch_unwind(AssertUnwindSafe(|| completion.unwrap_result()))
        .expect_err("cross-reactor terminal cancellation must release the root waiter");
    let message = payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("non-string panic payload");
    assert!(message.contains("external reactor work was cancelled during shutdown"));
}

async fn compute(n: char) -> i32 {
    for i in 0..10 {
        println!("{:?}[.] {} {}", thread::current().id(), n, i);
        cooperative_yield().await;
    }

    println!("{:?}[x] {} []", thread::current().id(), n);
    1
}

async fn compute_test() {
    let (result_future_1, result_future_2) = Reactor::with_local(|reactor| {
        (
            reactor.spawn_with_result(compute('A')),
            reactor.spawn_with_result(compute('B')),
        )
    });

    let result_1 = result_future_1.await;
    let result_2 = result_future_2.await;

    assert_eq!(1, result_1);
    assert_eq!(1, result_2);
}

#[test]
fn test_create_coordinator2() {
    let mut coordinator = Coordinator::new();
    _ = coordinator.initialize(2);

    let w1 = Coordinator::reactor(0).spawn_external(compute_test());
    let w2 = Coordinator::reactor(1).spawn_external(compute_test());

    w1.unwrap_result();
    w2.unwrap_result();

    _ = coordinator.join_all();
}

async fn execute_async() {
    let a = Coordinator::reactor(1).spawn_external(compute_test());
    let b = Coordinator::reactor(2).spawn_external(compute_test());
    let c = Coordinator::reactor(3).spawn_external(compute_test());

    // Test.
    a.await;
    b.await;
    c.await;
}

#[test]
fn test_execute_async() {
    // Test.
    //
    let mut coordinator = Coordinator::new();
    _ = coordinator.initialize(4);

    let wait = Coordinator::reactor(0).spawn_external(execute_async());

    wait.unwrap_result();

    _ = coordinator.join_all();
}

#[test]
fn test_spawn_external() {
    // Test.
    //
    let mut coordinator = Coordinator::new();
    _ = coordinator.initialize(1);

    let result_wait = Coordinator::reactor(0).spawn_external_with_result(compute('|'));

    _ = coordinator.join_all();

    let result = result_wait.unwrap_result();
    assert_eq!(1, result);
}

#[allow(clippy::manual_async_fn)]
fn fibonacci_spawn_external(n: u64) -> impl Future<Output = u64> + Send {
    async move {
        match n {
            0 => 1,
            1 => 1,
            n => {
                let result_future_1 = Coordinator::reactor(0)
                    .spawn_external_with_result(fibonacci_spawn_external(n - 1));
                let result_future_2 = Coordinator::reactor(0)
                    .spawn_external_with_result(fibonacci_spawn_external(n - 2));

                let n_1 = Box::pin(result_future_1).await;
                let n_2 = Box::pin(result_future_2).await;
                n_1 + n_2
            }
        }
    }
}

#[test]
fn fibonacci_spawn_external_test() {
    let mut coordinator = Coordinator::new();
    coordinator.initialize(1);

    let reactor = coordinator.reactor_instance(0);

    let result_wait = reactor.spawn_external_with_result(async {
        Reactor::with_local(|reactor| reactor.spawn_with_result(fibonacci_spawn_external(20))).await
    });

    coordinator.join_all().unwrap();

    assert_eq!(10946, result_wait.unwrap_result());
}

/// Stress test for spawn_external race condition between set_waiting() and signal().
///
/// This test spawns many short-lived tasks across multiple reactors to maximize
/// the chance of hitting the race window where signal() and set_waiting() execute
/// concurrently on different threads.
///
#[test]
fn test_spawn_external_race_stress() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let mut coordinator = Coordinator::new();
    coordinator.initialize(4);

    let completed = Arc::new(AtomicUsize::new(0));
    let total_tasks = 1000;

    // Spawn tasks from external thread to different reactors.
    //
    let handles: Vec<_> = (0..total_tasks)
        .map(|i| {
            let completed = completed.clone();
            let reactor_id = i % 4;

            Coordinator::reactor(reactor_id).spawn_external_with_result(async move {
                // Minimal work - just increment counter
                completed.fetch_add(1, Ordering::Relaxed);
            })
        })
        .collect();

    coordinator.join_all().unwrap();

    // Verify all tasks completed.
    //
    for handle in handles {
        handle.unwrap_result();
    }

    assert_eq!(total_tasks, completed.load(Ordering::Relaxed));
}

/// Extreme stress test: reactors chain-call other reactors.
///
/// Each task spawns a continuation on a DIFFERENT reactor, creating deep
/// cross-reactor chains. This maximizes concurrent signal()/set_waiting()
/// pairs across different threads.
///
/// Pattern: reactor 0 -> reactor 1 -> reactor 2 -> reactor 3 -> reactor 0 -> ...
///
fn chain_step(
    current_reactor: usize,
    remaining: usize,
    completed: Arc<std::sync::atomic::AtomicUsize>,
    done_event: Arc<starfish_core::preemptive_synchronization::countdown_event::CountdownEvent>,
) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send>> {
    use std::sync::atomic::Ordering;

    Box::pin(async move {
        if remaining == 0 {
            completed.fetch_add(1, Ordering::Relaxed);
            done_event.signal();
            return;
        }

        // Spawn continuation on the NEXT reactor (round-robin).
        //
        let next_reactor = (current_reactor + 1) % 4;
        let handle = Coordinator::reactor(next_reactor).spawn_external_with_result(chain_step(
            next_reactor,
            remaining - 1,
            completed,
            done_event,
        ));

        // Wait for the continuation to complete (need Box::pin for recursive future).
        //
        Box::pin(handle).await;
    })
}

#[test]
fn test_spawn_external_chain_stress() {
    use starfish_core::preemptive_synchronization::countdown_event::CountdownEvent;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let mut coordinator = Coordinator::new();
    coordinator.initialize(4);

    let completed = Arc::new(AtomicUsize::new(0));
    let chain_depth = 10; // Each chain goes 10 reactors deep
    let num_chains = 100; // Start 100 parallel chains

    // Use CountdownEvent to wait for all chains to complete.
    //
    let done_event = Arc::new(CountdownEvent::new(num_chains));

    // Start chains from different reactors.
    //
    for i in 0..num_chains {
        let start_reactor = i % 4;
        let completed = completed.clone();
        let done_event = done_event.clone();

        drop(
            Coordinator::reactor(start_reactor).spawn_external(chain_step(
                start_reactor,
                chain_depth,
                completed,
                done_event,
            )),
        );
    }

    // Wait for all chains to complete before shutdown.
    //
    done_event.wait();

    coordinator.join_all().unwrap();

    assert_eq!(num_chains, completed.load(Ordering::Relaxed));
}
