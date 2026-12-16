//! Multi-reactor coordination for parallel cooperative scheduling.
//!
//! Provides the `Coordinator` struct for spawning and managing multiple `Reactor`
//! instances across threads, and the `CooperativeInitializer` trait for user-defined
//! per-reactor initialization plus coordinator-wide setup and teardown. The
//! coordinator is intentionally owner-thread-bound: workers own their reactors,
//! while the non-`Send` coordinator joins them before global teardown.
//! Coordinator-initiated shutdown publishes the reactor's one-way terminal
//! lifecycle signal; clearing the separate run-until-idle flag cannot resume a
//! worker once that shutdown has begun.

use std::cell::RefCell;
use std::future::Future;
use std::marker::PhantomData;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier, BarrierWaitResult, Condvar, Mutex, OnceLock};

use crate::arc_pointer_dyn;
use crate::cooperative_io::DefaultIOManagerCreateOptions;
use crate::cooperative_io::io_manager::IOManagerCreateOptions;
use crate::cooperative_synchronization::init_barrier::InitBarrier;
use crate::rc_pointer::ArcPointer;
use crate::reactor::{ExternalReactor, Reactor, ReactorRemote};

pub trait CooperativeInitializer {
    /// Initializes coordinator-wide state.
    ///
    /// [`Coordinator::reactor_count`] is available during this hook, but
    /// per-reactor handles are not published until their owning worker has
    /// completed initialization.
    ///
    /// If a later initializer panics, [`Coordinator`] invokes [`Self::uninit`]
    /// for every initializer whose `init` call completed successfully.
    fn init(&self, coordinator: &Coordinator);

    /// Releases coordinator-wide state after every reactor has been destroyed.
    ///
    /// `Coordinator` invokes this once for each successful [`Coordinator::initialize`]
    /// lifecycle. It does not invoke it for an uninitialized or already-joined
    /// coordinator.
    ///
    /// # Safety
    ///
    /// The caller must guarantee that every reactor thread has terminated and
    /// joined, no per-reactor hook is still executing, and every `Reactor`
    /// value has been dropped by its owning worker. The coordinator still
    /// reports the lifecycle's reactor count and owns inert remote handles, but
    /// no worker remains to execute newly scheduled work. Implementations may
    /// reclaim shared state that reactor threads accessed.
    unsafe fn uninit(&self, coordinator: &Coordinator);

    /// Initializes state owned by one reactor thread.
    ///
    /// # Safety
    ///
    /// The caller must run this on the owning reactor thread while that
    /// reactor's TLS environment is installed, and at most once for the
    /// lifecycle.
    unsafe fn init_reactor(&self, reactor: &Reactor);

    /// Releases per-reactor state.
    ///
    /// Hooks run in reverse registration order, including when reactor
    /// execution unwinds. This preserves dependencies established during
    /// forward-order initialization.
    ///
    /// # Safety
    ///
    /// The caller must run this on the owning reactor thread after
    /// [`Self::init_reactor`] completed, while that reactor's TLS environment
    /// remains installed, and at most once for the lifecycle.
    unsafe fn uninit_reactor(&self, reactor: &Reactor);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InitializerState {
    Inactive,
    Initializing,
    Active,
    Joining,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StartupDecision {
    Pending,
    Start,
    Abort,
}

fn wait_for_startup(startup: &(Mutex<StartupDecision>, Condvar)) -> StartupDecision {
    let (startup_lock, startup_ready) = startup;
    let mut decision = startup_lock
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    while *decision == StartupDecision::Pending {
        decision = startup_ready
            .wait(decision)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
    }
    *decision
}

/// Stable, heap-owned state shared with reactor threads.
///
/// Reactor objects themselves stay owned by their worker threads. Slots
/// publish only independently owned remote scheduling state, never a pointer
/// or reference to the thread-confined `Reactor`.
struct CoordinatorShared {
    reactors: Box<[OnceLock<Arc<ReactorRemote>>]>,
    active: AtomicBool,
}

impl CoordinatorShared {
    fn new(reactor_count: usize) -> Self {
        Self {
            reactors: (0..reactor_count).map(|_| OnceLock::new()).collect(),
            active: AtomicBool::new(true),
        }
    }

    fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    fn deactivate(&self) {
        self.active.store(false, Ordering::Release);
    }

    fn reactor_count(&self) -> usize {
        self.reactors.len()
    }

    fn publish(&self, index: usize, remote: Arc<ReactorRemote>) {
        self.reactors[index]
            .set(remote)
            .unwrap_or_else(|_| panic!("reactor slot {index} is already initialized"));
    }

    fn reactor(&self, index: usize) -> Arc<ReactorRemote> {
        Arc::clone(
            self.reactors[index]
                .get()
                .unwrap_or_else(|| panic!("reactor {index} is not initialized")),
        )
    }

    fn request_shutdown(&self) {
        for slot in &self.reactors {
            if let Some(remote) = slot.get() {
                remote.request_terminal_shutdown();
            }
        }
    }
}

struct ReactorRegistration {
    reactor: Box<Reactor>,
}

impl ReactorRegistration {
    fn new(shared: Arc<CoordinatorShared>, index: usize, reactor: Box<Reactor>) -> Self {
        shared.publish(index, reactor.remote());
        Self { reactor }
    }

    fn reactor(&self) -> &Reactor {
        self.reactor.as_ref()
    }
}

impl Drop for ReactorRegistration {
    fn drop(&mut self) {
        Reactor::reset_local_instance();
        // The Box drops on this owning worker thread. Remote state remains
        // alive in CoordinatorShared until join_all releases the lifecycle.
    }
}

/// Keeps a worker's reactor allocation alive until every worker has stopped.
///
/// Completion signalers may enqueue work onto another reactor while their own
/// reactor is unwinding. Waiting before dropping any registration ensures all
/// target queues remain allocated until no worker can signal them anymore.
struct WorkerLifetime {
    exit_barrier: Arc<Barrier>,
    registration: Option<ReactorRegistration>,
    remote_closed: bool,
    terminal_drained: bool,
    terminal_synchronized: bool,
}

impl WorkerLifetime {
    fn new(exit_barrier: Arc<Barrier>) -> Self {
        Self {
            exit_barrier,
            registration: None,
            remote_closed: false,
            terminal_drained: false,
            terminal_synchronized: false,
        }
    }

    fn register(&mut self, registration: ReactorRegistration) {
        debug_assert!(self.registration.is_none());
        self.registration = Some(registration);
    }

    fn reactor(&self) -> &Reactor {
        self.registration
            .as_ref()
            .expect("reactor registration is not installed")
            .reactor()
    }

    fn close_remote(&mut self) -> Option<Box<dyn std::any::Any + Send>> {
        if self.remote_closed {
            return None;
        }
        // `stop_accepting_external_futures` publishes the closed bit before
        // releasing the wake handle, so retrying after a panicking handle Drop
        // cannot improve the terminal state.
        self.remote_closed = true;
        self.registration.as_ref().and_then(|registration| {
            catch_unwind(AssertUnwindSafe(|| {
                registration.reactor().stop_accepting_external_futures();
            }))
            .err()
        })
    }

    /// Closes and drains this owner without waiting for sibling run loops.
    ///
    /// Used after a reactor panic so its initializer can publish retirement
    /// while surviving reactors are still completing their own work. Remote
    /// activations produced by cancellation can still target those live
    /// siblings; activations targeting this closed owner are unnecessary
    /// because its complete parked table is drained here.
    fn drain_local_after_panic(&mut self) -> Option<Box<dyn std::any::Any + Send>> {
        if self.terminal_drained {
            return None;
        }

        let mut first_panic = self.close_remote();
        self.terminal_drained = true;
        if let Some(registration) = self.registration.as_ref() {
            match catch_unwind(AssertUnwindSafe(|| {
                registration.reactor().drain_terminated_futures()
            })) {
                Ok(Some(payload)) | Err(payload) if first_panic.is_none() => {
                    first_panic = Some(payload);
                }
                Ok(_) | Err(_) => {}
            }
        }
        first_panic
    }

    /// Closes every worker's remote queue, then cancels owner-local work while
    /// cooperative initializer TLS is still installed.
    fn drain_terminal(&mut self) -> Option<Box<dyn std::any::Any + Send>> {
        if self.terminal_synchronized {
            return None;
        }

        self.exit_barrier.wait();
        let mut first_panic = self.close_remote();
        // Phase two: every remote queue is terminal before any owner starts
        // cancelling work. Cross-reactor completion signaling therefore cannot
        // race into a sibling that has already finished its drain.
        self.exit_barrier.wait();

        if let Some(payload) = self.drain_local_after_panic()
            && first_panic.is_none()
        {
            first_panic = Some(payload);
        }
        self.terminal_synchronized = true;
        first_panic
    }
}

impl Drop for WorkerLifetime {
    fn drop(&mut self) {
        let already_panicking = std::thread::panicking();
        let mut cleanup_panic = self.drain_terminal();

        let registration = self.registration.take();
        if let Err(payload) = catch_unwind(AssertUnwindSafe(|| drop(registration)))
            && cleanup_panic.is_none()
        {
            cleanup_panic = Some(payload);
        }

        if let Some(payload) = cleanup_panic {
            if already_panicking {
                eprintln!(
                    "reactor cleanup also panicked during unwind: {}",
                    panic_payload_message(payload.as_ref())
                );
            } else {
                resume_unwind(payload);
            }
        }
    }
}

/// Owns and joins a fixed set of reactor worker threads.
///
/// `Coordinator` is intentionally not [`Send`]. Its owner must remain outside
/// the managed reactor set so `join_all` and `Drop` can join every worker
/// before global initializer teardown.
///
/// ```compile_fail
/// use starfish_reactor::coordinator::Coordinator;
///
/// fn require_send<T: Send>() {}
/// require_send::<Coordinator>();
/// ```
pub struct Coordinator {
    shared: Option<Arc<CoordinatorShared>>,
    handles: Vec<std::thread::JoinHandle<()>>,
    initializers: Vec<ArcPointer<dyn CooperativeInitializer + Send + Sync>>,
    initializer_state: InitializerState,
    /// A coordinator owns thread join handles and must be joined/dropped by a
    /// non-worker owner. Making it `!Send` prevents safe code from moving it
    /// into one of its managed `Send` tasks and self-joining.
    _not_send: PhantomData<Rc<()>>,
}

impl Default for Coordinator {
    fn default() -> Self {
        Self::new()
    }
}

impl Coordinator {
    pub fn new() -> Self {
        Coordinator {
            shared: None,
            handles: vec![],
            initializers: vec![],
            initializer_state: InitializerState::Inactive,
            _not_send: PhantomData,
        }
    }

    /// Initializes the Coordinator with multiple reactor threads.
    ///
    pub fn initialize(&mut self, reactor_count: usize) -> BarrierWaitResult {
        self.initialize_with_io_manager(DefaultIOManagerCreateOptions::new(), reactor_count)
    }

    pub fn initialize_with_io_manager<
        T: IOManagerCreateOptions + std::marker::Send + std::marker::Sync + 'static,
    >(
        &mut self,
        io_manager_create_options: T,
        reactor_count: usize,
    ) -> BarrierWaitResult {
        assert!(
            self.initializer_state == InitializerState::Inactive
                && self.handles.is_empty()
                && self.shared.is_none(),
            "Coordinator is already initialized; call join_all before initializing it again"
        );

        // Complete all potentially panicking allocations before entering the
        // lifecycle. If any allocation fails, Drop still observes Inactive.
        let io_manager_create_options: Arc<T> = Arc::new(io_manager_create_options);
        let initializers = Arc::new(self.initializers.clone());
        let shared = Arc::new(CoordinatorShared::new(reactor_count));
        self.handles.reserve(reactor_count);
        Coordinator::assert_local_instance_available(&shared);

        // Enter the lifecycle before invoking user code. Re-entrant calls to
        // register_initializer must fail before they can mutate initializer
        // storage.
        self.initializer_state = InitializerState::Initializing;
        self.shared = Some(Arc::clone(&shared));
        Coordinator::set_local_instance(&shared);

        // Worker threads use this immutable initializer snapshot for the
        // complete lifecycle.
        let mut initialized_count = 0;
        let init_result = catch_unwind(AssertUnwindSafe(|| {
            for initializer in initializers.iter() {
                initializer.init(self);
                initialized_count += 1;
            }
        }));
        if let Err(payload) = init_result {
            for initializer in initializers[..initialized_count].iter().rev() {
                let _ = catch_unwind(AssertUnwindSafe(|| {
                    // SAFETY: No reactor thread has been spawned. This hook is
                    // paired with a coordinator-wide init call that completed.
                    unsafe {
                        initializer.uninit(self);
                    }
                }));
            }
            shared.deactivate();
            Coordinator::reset_local_instance(&shared);
            self.shared = None;
            self.initializer_state = InitializerState::Inactive;
            resume_unwind(payload);
        }
        self.initializer_state = InitializerState::Active;

        // Pass Coordinator to the Reactor threads.
        //
        let init_barrier = InitBarrier::new(reactor_count);
        let exit_barrier = (reactor_count != 0).then(|| Arc::new(Barrier::new(reactor_count)));
        let startup = Arc::new((Mutex::new(StartupDecision::Pending), Condvar::new()));
        let worker_init_error: Arc<Mutex<Option<Box<dyn std::any::Any + Send>>>> =
            Arc::new(Mutex::new(None));
        let worker_init_failed = Arc::new(AtomicBool::new(false));

        // For each reactor create a thread to and store the handles.
        //
        for reactor_index in 0..reactor_count {
            let worker_shared = Arc::clone(&shared);
            let worker_initializers = Arc::clone(&initializers);
            let init_barrier = init_barrier.clone();
            let worker_exit_barrier =
                Arc::clone(exit_barrier.as_ref().expect("reactor count is non-zero"));
            let worker_startup = Arc::clone(&startup);
            let worker_init_error = Arc::clone(&worker_init_error);
            let worker_init_failed = Arc::clone(&worker_init_failed);
            let io_manager_create_options_clone = io_manager_create_options.clone();

            let spawn_result = spawn_reactor_thread(reactor_index, move || {
                if wait_for_startup(&worker_startup) == StartupDecision::Abort {
                    return;
                }

                let thread_result = catch_unwind(AssertUnwindSafe(|| unsafe {
                    // The startup wait above recovers poisoned locks rather
                    // than unwinding. From this point the barrier guard is
                    // installed before any fallible worker initialization.
                    let mut worker_lifetime = WorkerLifetime::new(worker_exit_barrier);
                    // Declared after WorkerLifetime so it drops first during
                    // unwind and releases the initialization countdown before
                    // WorkerLifetime can wait at the exit barrier.
                    let mut guard = init_barrier.guard();

                    let mut initialized_count = 0;
                    let init_result = catch_unwind(AssertUnwindSafe(|| {
                        // Install coordinator TLS before any backend or
                        // initializer code can run.
                        Coordinator::set_local_instance(&worker_shared);

                        let io_manager = io_manager_create_options_clone
                            .as_ref()
                            .try_new_io_manager()
                            .unwrap();
                        let local_reactor = Box::new(Reactor::with_io_manager(io_manager));
                        local_reactor.set_reactor_index(reactor_index);
                        local_reactor.set_is_in_shutdown_flag(false);
                        worker_lifetime.register(ReactorRegistration::new(
                            Arc::clone(&worker_shared),
                            reactor_index,
                            local_reactor,
                        ));
                        Reactor::set_local_instance(worker_lifetime.reactor());

                        for initializer in worker_initializers.iter() {
                            // SAFETY: This is the owning reactor thread, its TLS
                            // environment is installed, and each hook runs once.
                            initializer.init_reactor(worker_lifetime.reactor());
                            initialized_count += 1;
                        }
                    }));
                    let initialized = init_result.is_ok();
                    if let Err(payload) = init_result {
                        if worker_lifetime.registration.is_some() {
                            for initializer in worker_initializers[..initialized_count].iter().rev()
                            {
                                if let Err(cleanup_payload) = catch_unwind(AssertUnwindSafe(|| {
                                    // SAFETY: This hook completed on the
                                    // current owner and TLS is still installed.
                                    initializer.uninit_reactor(worker_lifetime.reactor());
                                })) {
                                    eprintln!(
                                        "reactor initialization rollback also panicked: {}",
                                        panic_payload_message(cleanup_payload.as_ref())
                                    );
                                }
                            }
                        }
                        let mut first_error = worker_init_error
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        if first_error.is_none() {
                            *first_error = Some(payload);
                        }
                        worker_init_failed.store(true, Ordering::Release);
                    }

                    // Every worker publishes its initialization outcome before
                    // the barrier. No worker may enter run() until the main
                    // thread has observed the complete set of outcomes.
                    guard.ready();

                    let startup_failed = worker_init_failed.load(Ordering::Acquire);
                    if startup_failed {
                        let cleanup_panic = worker_lifetime.drain_terminal();
                        if initialized {
                            for initializer in worker_initializers.iter().rev() {
                                if let Err(payload) = catch_unwind(AssertUnwindSafe(|| {
                                    // SAFETY: All hooks initialized on this
                                    // owner thread and TLS remains installed.
                                    initializer.uninit_reactor(worker_lifetime.reactor());
                                })) {
                                    eprintln!(
                                        "reactor initialization abort teardown panicked: {}",
                                        panic_payload_message(payload.as_ref())
                                    );
                                }
                            }
                        }
                        if let Some(payload) = cleanup_panic {
                            resume_unwind(payload);
                        }
                        return;
                    }

                    let run_result =
                        catch_unwind(AssertUnwindSafe(|| worker_lifetime.reactor().run()));

                    // Reactor::run restores this preinstalled owner-thread TLS
                    // value on return or unwind. Reinstall defensively before
                    // terminal cancellation. Parked task destructors may still
                    // use initializer-owned TLS, so drain them before releasing
                    // hooks in reverse registration order. A panicked owner
                    // drains locally first so its hooks can publish retirement
                    // while surviving reactors are still finishing; it joins
                    // the global close/drain barriers after those hooks.
                    Reactor::set_local_instance(worker_lifetime.reactor());
                    let run_panicked = run_result.is_err();
                    let mut teardown_panic = if run_panicked {
                        worker_lifetime.drain_local_after_panic()
                    } else {
                        worker_lifetime.drain_terminal()
                    };
                    for initializer in worker_initializers.iter().rev() {
                        if let Err(payload) = catch_unwind(AssertUnwindSafe(|| {
                            // SAFETY: All per-reactor init hooks completed
                            // on this owning thread, its TLS environment is
                            // installed, and teardown runs exactly once.
                            initializer.uninit_reactor(worker_lifetime.reactor());
                        })) && teardown_panic.is_none()
                        {
                            teardown_panic = Some(payload);
                        }
                    }

                    if let Err(payload) = run_result {
                        if let Some(sync_payload) = worker_lifetime.drain_terminal()
                            && teardown_panic.is_none()
                        {
                            teardown_panic = Some(sync_payload);
                        }
                        if let Some(teardown_payload) = teardown_panic {
                            eprintln!(
                                "reactor execution and teardown both panicked; teardown panic: {}",
                                panic_payload_message(teardown_payload.as_ref())
                            );
                        }
                        resume_unwind(payload);
                    }
                    if let Some(payload) = teardown_panic {
                        resume_unwind(payload);
                    }
                }));
                Coordinator::reset_local_instance(&worker_shared);
                if let Err(payload) = thread_result {
                    resume_unwind(payload);
                }
            });

            match spawn_result {
                Ok(handle) => self.handles.push(handle),
                Err(error) => {
                    let (startup_lock, startup_ready) = &*startup;
                    *startup_lock
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner()) = StartupDecision::Abort;
                    startup_ready.notify_all();

                    for handle in std::mem::take(&mut self.handles) {
                        let _ = handle.join();
                    }
                    for initializer in initializers.iter().rev() {
                        let _ = catch_unwind(AssertUnwindSafe(|| {
                            // SAFETY: No worker passed the startup gate, all
                            // successfully spawned workers were joined, and
                            // every global init hook completed.
                            unsafe {
                                initializer.uninit(self);
                            }
                        }));
                    }
                    shared.deactivate();
                    Coordinator::reset_local_instance(&shared);
                    self.shared = None;
                    self.initializer_state = InitializerState::Inactive;
                    panic!("failed to spawn reactor thread {reactor_index}: {error}");
                }
            }
        }

        {
            let (startup_lock, startup_ready) = &*startup;
            *startup_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = StartupDecision::Start;
            startup_ready.notify_all();
        }

        let barrier_result = init_barrier.wait();
        let init_error = worker_init_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(payload) = init_error {
            shared.request_shutdown();
            for handle in std::mem::take(&mut self.handles) {
                if let Err(worker_payload) = handle.join() {
                    eprintln!(
                        "reactor worker also panicked during initialization abort: {}",
                        panic_payload_message(worker_payload.as_ref())
                    );
                }
            }
            for initializer in initializers.iter().rev() {
                if let Err(uninit_payload) = catch_unwind(AssertUnwindSafe(|| {
                    // SAFETY: Every worker completed the abort barrier, was
                    // joined above, and dropped its owner-thread Reactor.
                    unsafe {
                        initializer.uninit(self);
                    }
                })) {
                    eprintln!(
                        "global initialization abort teardown panicked: {}",
                        panic_payload_message(uninit_payload.as_ref())
                    );
                }
            }
            shared.deactivate();
            Coordinator::reset_local_instance(&shared);
            self.shared = None;
            self.initializer_state = InitializerState::Inactive;
            resume_unwind(payload);
        }

        barrier_result
    }

    pub fn register_initializer<T: CooperativeInitializer + Sync + Send + 'static>(
        &mut self,
        initializer: T,
    ) {
        assert!(
            self.initializer_state == InitializerState::Inactive,
            "cannot register an initializer while the Coordinator is initializing, active, or joining"
        );
        self.initializers.push(arc_pointer_dyn!(
            initializer,
            dyn CooperativeInitializer + Send + Sync
        ));
    }

    // Joins for all Reactor threads.
    //
    pub fn join_all(&mut self) -> Result<(), Box<dyn std::any::Any + Send>> {
        if self.initializer_state == InitializerState::Initializing {
            // Initializing covers only the coordinator-wide callback phase;
            // workers are spawned after the state becomes Active. All callback
            // panics are caught and unwind their completed prefix, so this is a
            // defensive cleanup path for future early failures rather than a
            // normal re-entrant API.
            debug_assert!(self.handles.is_empty());
            if let Some(shared) = self.shared.as_ref() {
                shared.deactivate();
                Coordinator::reset_local_instance(shared);
            }
            self.shared = None;
            self.initializer_state = InitializerState::Inactive;
            return Err(Box::new(
                "cannot join a Coordinator while it is initializing",
            ));
        }

        let initialized = matches!(
            self.initializer_state,
            InitializerState::Active | InitializerState::Joining
        );
        if initialized {
            self.initializer_state = InitializerState::Joining;
        }

        if let Some(shared) = self.shared.as_ref() {
            shared.request_shutdown();
        }

        // Take ownership of the handles vector, replacing it with an empty vector.
        //
        let handles = std::mem::take(&mut self.handles);

        // Join ALL threads before touching self.reactors. If we returned early
        // on the first panic, remaining threads would be detached and could
        // still reference reactors we're about to clear.
        //
        let mut first_error = None;
        for handle in handles {
            if let Err(e) = handle.join()
                && first_error.is_none()
            {
                first_error = Some(e);
            }
        }

        if initialized {
            // SAFETY: Every reactor thread terminated and was joined above, so
            // no per-reactor hook can still be executing. Each worker crossed
            // the shared exit barrier and dropped its Reactor before exiting.
            for initializer in self.initializers.iter().rev() {
                if let Err(payload) = catch_unwind(AssertUnwindSafe(|| {
                    // SAFETY: The lifecycle preconditions above are satisfied.
                    unsafe {
                        initializer.uninit(self);
                    }
                })) && first_error.is_none()
                {
                    first_error = Some(payload);
                }
            }
        }
        // Remove this lifecycle from the joining thread's TLS. If the
        // Coordinator moved between threads, the initializing thread retains
        // an Arc to inert shared state rather than a dangling raw pointer.
        if let Some(shared) = self.shared.as_ref() {
            shared.deactivate();
            Coordinator::reset_local_instance(shared);
        }
        self.shared = None;
        self.initializer_state = InitializerState::Inactive;

        match first_error {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    #[inline]
    pub fn reactor(index: usize) -> ExternalReactor {
        let shared = Coordinator::local_instance();
        ExternalReactor::new(shared.reactor(index))
    }

    // Gets a reference-counted pointer to the Reactor at the specified index.
    //
    #[inline]
    pub fn reactor_instance(&self, index: usize) -> ExternalReactor {
        ExternalReactor::new(self.shared().reactor(index))
    }

    // Gets reactor count.
    //
    #[inline]
    pub fn reactor_count(&self) -> usize {
        self.shared
            .as_ref()
            .map_or(0, |shared| shared.reactor_count())
    }

    pub fn for_each_reactor<F: Fn() -> R, R: Future<Output = ()> + 'static + Send>(
        &self,
        future_factory: F,
    ) -> Vec<impl Future<Output = ()> + 'static + Send> {
        let reactor_count = self.reactor_count();

        (0..reactor_count)
            .map(|reactor_id| {
                let future = future_factory();
                self.reactor_instance(reactor_id).spawn_external(future)
            })
            .collect()
    }

    pub fn for_each_reactor_with_result<
        T: 'static + Send,
        F: Fn() -> R,
        R: Future<Output = T> + 'static + Send,
    >(
        &self,
        future_factory: F,
    ) -> Vec<impl Future<Output = T> + 'static> {
        let reactor_count = self.reactor_count();

        (0..reactor_count)
            .map(|reactor_id| {
                let future = future_factory();
                self.reactor_instance(reactor_id)
                    .spawn_external_with_result(future)
            })
            .collect()
    }

    fn shared(&self) -> &CoordinatorShared {
        self.shared
            .as_deref()
            .expect("Coordinator is not initialized")
    }

    fn local_instance() -> Arc<CoordinatorShared> {
        COORDINATOR_INSTANCE.with(|slot| {
            let shared = slot
                .borrow()
                .as_ref()
                .cloned()
                .expect("Coordinator not initialized");
            assert!(
                shared.is_active(),
                "Coordinator lifecycle is no longer active"
            );
            shared
        })
    }

    fn assert_local_instance_available(shared: &Arc<CoordinatorShared>) {
        COORDINATOR_INSTANCE.with(|slot| {
            if let Some(current) = slot.borrow().as_ref() {
                assert!(
                    Arc::ptr_eq(current, shared) || !current.is_active(),
                    "another Coordinator lifecycle is already active on this thread"
                );
            }
        });
    }

    fn set_local_instance(shared: &Arc<CoordinatorShared>) {
        Coordinator::assert_local_instance_available(shared);
        COORDINATOR_INSTANCE.with(|slot| {
            slot.replace(Some(Arc::clone(shared)));
        });
    }

    fn reset_local_instance(shared: &Arc<CoordinatorShared>) {
        COORDINATOR_INSTANCE.with(|slot| {
            let should_clear = slot
                .borrow()
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, shared));
            if should_clear {
                slot.replace(None);
            }
        });
    }
}

impl Drop for Coordinator {
    fn drop(&mut self) {
        if self.initializer_state != InitializerState::Inactive
            || !self.handles.is_empty()
            || self.shared.is_some()
        {
            let _ = self.join_all();
        }
    }
}

thread_local! {
    static COORDINATOR_INSTANCE: RefCell<Option<Arc<CoordinatorShared>>> =
        const { RefCell::new(None) };
}

fn panic_payload_message(payload: &(dyn std::any::Any + Send)) -> &str {
    if let Some(message) = payload.downcast_ref::<&'static str>() {
        message
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.as_str()
    } else {
        "non-string panic payload"
    }
}

fn spawn_reactor_thread<F>(
    _reactor_index: usize,
    worker: F,
) -> std::io::Result<std::thread::JoinHandle<()>>
where
    F: FnOnce() + Send + 'static,
{
    #[cfg(all(test, not(loom)))]
    if FAIL_REACTOR_SPAWN_AT.with(|slot| {
        let should_fail = slot.get() == _reactor_index;
        if should_fail {
            slot.set(usize::MAX);
        }
        should_fail
    }) {
        return Err(std::io::Error::other("injected reactor spawn failure"));
    }

    std::thread::Builder::new()
        .name(format!("starfish-reactor-{_reactor_index}"))
        .spawn(worker)
}

#[cfg(all(test, not(loom)))]
thread_local! {
    static FAIL_REACTOR_SPAWN_AT: std::cell::Cell<usize> = const { std::cell::Cell::new(usize::MAX) };
}

#[cfg(all(test, not(loom)))]
mod tests {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::{CooperativeInitializer, Coordinator, FAIL_REACTOR_SPAWN_AT};
    use crate::reactor::Reactor;

    struct LifecycleCounts {
        initialized: Arc<AtomicUsize>,
        uninitialized: Arc<AtomicUsize>,
    }

    impl CooperativeInitializer for LifecycleCounts {
        fn init(&self, _: &Coordinator) {
            self.initialized.fetch_add(1, Ordering::Relaxed);
        }

        unsafe fn uninit(&self, _: &Coordinator) {
            self.uninitialized.fetch_add(1, Ordering::Relaxed);
        }

        unsafe fn init_reactor(&self, _: &Reactor) {}

        unsafe fn uninit_reactor(&self, _: &Reactor) {}
    }

    #[test]
    fn reactor_spawn_failure_rolls_back_global_lifecycle() {
        let initialized = Arc::new(AtomicUsize::new(0));
        let uninitialized = Arc::new(AtomicUsize::new(0));
        let mut coordinator = Coordinator::new();
        coordinator.register_initializer(LifecycleCounts {
            initialized: Arc::clone(&initialized),
            uninitialized: Arc::clone(&uninitialized),
        });

        FAIL_REACTOR_SPAWN_AT.with(|slot| slot.set(1));
        let result = catch_unwind(AssertUnwindSafe(|| coordinator.initialize(2)));
        assert!(result.is_err());
        assert_eq!(initialized.load(Ordering::Relaxed), 1);
        assert_eq!(uninitialized.load(Ordering::Relaxed), 1);
        assert_eq!(coordinator.reactor_count(), 0);

        coordinator.initialize(1);
        coordinator.join_all().unwrap();
        assert_eq!(initialized.load(Ordering::Relaxed), 2);
        assert_eq!(uninitialized.load(Ordering::Relaxed), 2);
    }
}
