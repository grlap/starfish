//! Core reactor implementing cooperative scheduling of futures.
//!
//! `Reactor` is thread-confined and drives futures through owner-thread interior
//! mutability. `ReactorRemote` is the independently `Arc`-owned cross-thread
//! half: it contains the external queue producer, lifecycle atomics, and an OS
//! wake handle; the unique queue consumer stays on the owner-thread `Reactor`.
//! `Reactor::run` installs shared owner-thread TLS for the duration of
//! the event loop, rejects re-entrant entry, and restores the previous TLS value
//! on return or unwind. Runtimes parked on cooperative events stay in an
//! owner-local generational slot table. Cross-thread wait-one signals enqueue a
//! pointer-sized typed activation, so the wake path neither moves thread-affine
//! state nor allocates a type-erased closure. Timed wait-one operations use an
//! owner-local monotonic deadline heap and an atomic signal-versus-timeout race.
//! Parked I/O uses monotonic duration timers. Linux and Windows track
//! absolute deadlines on the wall clock, as does macOS for UDP sends.
//! Other kqueue waits use the interval remaining at registration. For a
//! TCP connect with an armed timer, the first notification dispatched
//! wins. Writability preserves the socket result and timer expiry reports
//! `TimedOut`.
//! Terminal shutdown bypasses both wait-one deadlines and ordinary delayed
//! futures so owner-side drain can cancel their runtimes promptly.

use std::cell::{Cell, RefCell, UnsafeCell};
use std::collections::VecDeque;
use std::ffi::{OsStr, c_void};
use std::fmt::Debug;
use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
use std::time::{Duration, Instant, SystemTime};
use std::{io, ptr};

use crate::completion_signaler::{CancellationReason, CompletionSignaler};
use crate::cooperative_io::io_deadlines::IODeadlines;
use crate::cooperative_io::io_manager::{
    IOManager, IOManagerCreateOptions, IOManagerHolder, IOWaker, terminal_io_deadline,
};
use crate::cooperative_io::io_operation_future::IOOperationFuture;
use crate::cooperative_synchronization::delayed_future::DelayedFuture;
use crate::cooperative_synchronization::event_future::{CooperativeEventFuture, EventFuture};
use crate::cooperative_synchronization::lock::CooperativeFairLock;
use crate::cooperative_synchronization::wait_one_future::{
    CooperativeWaitOneFuture, CooperativeWaitOneSignaler, ParkOutcome, RemoteWaitOneActivation,
    WaitOneDeadlineToken,
};
use crate::rc_pointer::RcPointer;
use binary_heap_plus::{BinaryHeap, MinComparator};
use starfish_core::data_structures::queue::mpsc::{
    self as segmented_mpsc, Consumer as MpscConsumer, Producer as MpscProducer,
};
use starfish_core::preemptive_synchronization::countdown_event::CountdownEvent;

pub(crate) trait ReactorAssigned {
    fn assigned_reactor(&self) -> Option<&ReactorRemote>;
}

const RUN_UNTIL_IDLE: u8 = 1 << 0;
const TERMINAL_SHUTDOWN: u8 = 1 << 1;

/// Why the currently polled future yielded back to its owner reactor.
///
/// Pointer-bearing variants borrow state inside that still-pinned future. They
/// are owner-thread-only and are consumed immediately after the poll that
/// produced them. Each corresponding future/drop guard clears its matching
/// reason before the borrowed state can be destroyed, including select-style
/// poll-then-drop paths. A combinator that clears one pointer-bearing reason
/// must publish the surviving branch's replacement reason before returning
/// `Poll::Pending`; leaving `Pending` means there is nowhere safe to park or
/// requeue the runtime, so the scheduler cancels it with a diagnostic. A later
/// publication in the same top-level poll supersedes an earlier one, so `Yield`
/// replaces a pointer-bearing wait that its parent moved past and a later
/// pointer-bearing wait replaces `Yield`. Polling two distinct pointer-bearing
/// Starfish waits concurrently in one parent poll is ambiguous, however, so the
/// second publication latches `ConflictingWaits`.
/// Publishing `Yield` cannot clear that latch because it does not prove that
/// either borrowed wait registration was safely removed or republished.
/// Dropping either conflicting branch clears that latch so a select-style
/// combinator can repoll its survivor, provided no third exact registration was
/// ignored while the latch was active. Otherwise recovery would forget a live
/// branch, so the conflict remains fail-closed. Multiple guards for one shared
/// event remain one scheduling source, while a conflict records the exact
/// per-guard registration so an unrelated guard cannot clear it.
#[derive(Clone, Copy, Debug)]
pub(crate) enum ScheduleReason {
    Pending,
    // The flag records that another exact registration was published after the
    // conflict latched. Such a publication was not retained, so participant
    // drop cannot safely recover the task and the conflict remains fail-closed.
    ConflictingWaits(WaitRegistration, WaitRegistration, bool),
    Yield,
    EventWait {
        event_future_ptr: *const EventFuture,
        wait_key: u64,
    },
    WaitOne(*const CooperativeWaitOneFuture),
    WaitOneUntil {
        wait_one_future_ptr: *const CooperativeWaitOneFuture,
        deadline: Instant,
    },
    IOWait(*const IOOperationFuture),
    DelayedWait {
        delayed_future_ptr: *const DelayedFuture,
        activate_at: Instant,
        interrupt_on_terminal_shutdown: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WaitSource {
    Event(*const EventFuture),
    WaitOne(*const CooperativeWaitOneFuture),
    IOWait(*const IOOperationFuture),
    Delayed(*const DelayedFuture),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WaitRegistration {
    Event {
        event_future_ptr: *const EventFuture,
        wait_key: u64,
    },
    WaitOne(*const CooperativeWaitOneFuture),
    IOWait(*const IOOperationFuture),
    Delayed(*const DelayedFuture),
}

impl WaitRegistration {
    fn source(self) -> WaitSource {
        match self {
            Self::Event {
                event_future_ptr, ..
            } => WaitSource::Event(event_future_ptr),
            Self::WaitOne(wait_one_future_ptr) => WaitSource::WaitOne(wait_one_future_ptr),
            Self::IOWait(io_wait_future_ptr) => WaitSource::IOWait(io_wait_future_ptr),
            Self::Delayed(delayed_future_ptr) => WaitSource::Delayed(delayed_future_ptr),
        }
    }

    fn is_event_for(self, event_future_ptr: *const EventFuture) -> bool {
        matches!(
            self,
            Self::Event {
                event_future_ptr: current,
                ..
            } if current == event_future_ptr
        )
    }
}

impl ScheduleReason {
    fn wait_registration(self) -> Option<WaitRegistration> {
        match self {
            Self::EventWait {
                event_future_ptr,
                wait_key,
            } => Some(WaitRegistration::Event {
                event_future_ptr,
                wait_key,
            }),
            Self::WaitOne(wait_one_future_ptr)
            | Self::WaitOneUntil {
                wait_one_future_ptr,
                ..
            } => Some(WaitRegistration::WaitOne(wait_one_future_ptr)),
            Self::IOWait(io_wait_future_ptr) => Some(WaitRegistration::IOWait(io_wait_future_ptr)),
            Self::DelayedWait {
                delayed_future_ptr, ..
            } => Some(WaitRegistration::Delayed(delayed_future_ptr)),
            Self::Pending | Self::ConflictingWaits(..) | Self::Yield => None,
        }
    }
}

// Trait for dynamic dispatch over generic FutureRuntime.
// This allows storing different future types in the same queue with a single allocation.
//
pub(crate) trait FutureRuntimeTrait {
    /// Poll the underlying future. Must be called on a pinned reference.
    ///
    fn poll_future(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()>;

    fn is_first_yield(&self) -> bool;
    fn set_first_yield(&mut self, val: bool);
    fn increment_execution_count(&mut self);
    fn signal_completed(&self);
    fn cancel(&self, reason: CancellationReason);
    fn assigned_reactor(&self) -> Option<&ReactorRemote>;
}

// Generic future runtime that stores the future inline (no separate Box allocation).
// Uses either cooperative or preemptive completion signaling.
//
pub struct FutureRuntimeImpl<F: Future<Output = ()>> {
    future: F,
    is_first_yield: bool,
    execution_count: u32,
    completed_signaler: CompletionSignaler,
}

impl<F: Future<Output = ()>> FutureRuntimeImpl<F> {
    fn new(future: F, completed_signaler: CompletionSignaler) -> Self {
        FutureRuntimeImpl {
            future,
            is_first_yield: true,
            execution_count: 0,
            completed_signaler,
        }
    }
}

impl<F: Future<Output = ()>> FutureRuntimeTrait for FutureRuntimeImpl<F> {
    fn poll_future(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        // SAFETY: We're projecting from Pin<&mut Self> to Pin<&mut F>.
        // This is safe because:
        // 1. FutureRuntimeImpl is !Unpin (contains F which may be !Unpin)
        // 2. We never move F after pinning
        // 3. The future field is structurally pinned
        //
        let future = unsafe { self.map_unchecked_mut(|s| &mut s.future) };
        future.poll(cx)
    }

    fn is_first_yield(&self) -> bool {
        self.is_first_yield
    }

    fn set_first_yield(&mut self, val: bool) {
        self.is_first_yield = val;
    }

    fn increment_execution_count(&mut self) {
        self.execution_count += 1;
    }

    fn signal_completed(&self) {
        self.completed_signaler.signal();
    }

    fn cancel(&self, reason: CancellationReason) {
        self.completed_signaler.cancel(reason);
    }

    fn assigned_reactor(&self) -> Option<&ReactorRemote> {
        self.completed_signaler.assigned_reactor()
    }
}

// Type alias for boxed future runtime trait object.
//
pub(crate) type FutureRuntime = Pin<Box<dyn FutureRuntimeTrait>>;
pub(crate) type RemoteFutureFactory = Box<dyn FnOnce() -> FutureRuntime + Send>;

/// A generation-checked handle into one reactor's owner-local parked table.
///
/// The generation prevents a delayed or duplicated activation from waking a
/// different runtime after its slot has been reused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ParkedFutureId {
    slot: usize,
    generation: usize,
}

struct ParkedFutureSlot {
    generation: usize,
    runtime: Option<FutureRuntime>,
}

/// Owner-local storage for runtimes parked on cooperative synchronization.
///
/// Both insertion and removal are direct slot operations. Vacant slots are
/// recycled through `free`, avoiding hashing and steady-state allocation.
#[derive(Default)]
struct ParkedFutures {
    slots: Vec<ParkedFutureSlot>,
    free: Vec<usize>,
    len: usize,
}

impl ParkedFutures {
    fn insert(&mut self, runtime: FutureRuntime) -> ParkedFutureId {
        if let Some(slot_index) = self.free.pop() {
            let slot = &mut self.slots[slot_index];
            debug_assert!(slot.runtime.is_none());
            slot.runtime = Some(runtime);
            self.len += 1;
            return ParkedFutureId {
                slot: slot_index,
                generation: slot.generation,
            };
        }

        let slot = self.slots.len();
        self.slots.push(ParkedFutureSlot {
            generation: 0,
            runtime: Some(runtime),
        });
        self.len += 1;
        ParkedFutureId {
            slot,
            generation: 0,
        }
    }

    fn take(&mut self, id: ParkedFutureId) -> Option<FutureRuntime> {
        let slot = self.slots.get_mut(id.slot)?;
        if slot.generation != id.generation {
            return None;
        }

        let runtime = slot.runtime.take()?;
        slot.generation = slot
            .generation
            .checked_add(1)
            .expect("reactor exhausted a parked-future slot generation");
        self.free.push(id.slot);
        self.len -= 1;
        Some(runtime)
    }

    fn len(&self) -> usize {
        self.len
    }

    fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn drain(&mut self) -> Vec<FutureRuntime> {
        let mut runtimes = Vec::with_capacity(self.len);
        for (slot_index, slot) in self.slots.iter_mut().enumerate() {
            let Some(runtime) = slot.runtime.take() else {
                continue;
            };
            slot.generation = slot
                .generation
                .checked_add(1)
                .expect("reactor exhausted a parked-future slot generation");
            self.free.push(slot_index);
            self.len -= 1;
            runtimes.push(runtime);
        }
        debug_assert_eq!(self.len, 0);
        runtimes
    }
}

enum RemoteMessage {
    Spawn(RemoteFutureFactory),
    ActivateWaitOne(RemoteWaitOneActivation),
}

impl RemoteMessage {
    fn materialize(self) -> FutureRuntime {
        match self {
            Self::Spawn(factory) => factory(),
            Self::ActivateWaitOne(activation) => activation.activate(),
        }
    }
}

impl ReactorAssigned for dyn FutureRuntimeTrait {
    fn assigned_reactor(&self) -> Option<&ReactorRemote> {
        FutureRuntimeTrait::assigned_reactor(self)
    }
}

pub struct ScheduledFutureRuntime {
    activate_at: Instant,
    interrupt_on_terminal_shutdown: bool,
    future_runtime: Option<FutureRuntime>,
}

impl ScheduledFutureRuntime {
    fn new(
        activate_at: Instant,
        interrupt_on_terminal_shutdown: bool,
        future_runtime: FutureRuntime,
    ) -> Self {
        ScheduledFutureRuntime {
            activate_at,
            interrupt_on_terminal_shutdown,
            future_runtime: Some(future_runtime),
        }
    }
}

impl Ord for ScheduledFutureRuntime {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.activate_at.cmp(&other.activate_at)
    }
}

impl Eq for ScheduledFutureRuntime {}

impl PartialOrd for ScheduledFutureRuntime {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for ScheduledFutureRuntime {
    fn eq(&self, other: &Self) -> bool {
        self.activate_at == other.activate_at
    }
}

struct ScheduledWaitOneDeadline {
    deadline: Instant,
    token: Option<WaitOneDeadlineToken>,
}

impl ScheduledWaitOneDeadline {
    fn new(deadline: Instant, token: WaitOneDeadlineToken) -> Self {
        Self {
            deadline,
            token: Some(token),
        }
    }
}

impl Ord for ScheduledWaitOneDeadline {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.deadline.cmp(&other.deadline)
    }
}

impl Eq for ScheduledWaitOneDeadline {}

impl PartialOrd for ScheduledWaitOneDeadline {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for ScheduledWaitOneDeadline {
    fn eq(&self, other: &Self) -> bool {
        self.deadline == other.deadline
    }
}

/// A shared result slot for passing a value from a producer future to a consumer future.
///
/// # Safety
/// `Send + Sync` is sound because access is sequenced by a completion event:
/// the producer writes before signaling, the consumer reads only after the event fires.
/// There is no concurrent access to the inner `UnsafeCell`.
struct ResultExternalFuture<T>(UnsafeCell<Option<T>>);

unsafe impl<T: Send> Send for ResultExternalFuture<T> {}
unsafe impl<T: Send> Sync for ResultExternalFuture<T> {}

impl<T> ResultExternalFuture<T> {
    fn new() -> Self {
        ResultExternalFuture(UnsafeCell::new(None))
    }

    /// # Safety
    /// Must only be called by the producer, before signaling completion.
    unsafe fn set(&self, value: T) {
        unsafe { *self.0.get() = Some(value) }
    }

    /// # Safety
    /// Must only be called by the consumer, after the completion event fires.
    unsafe fn take(&self) -> T {
        unsafe { (*self.0.get()).take().unwrap() }
    }
}

/// Thread-safe scheduling state shared with external reactor handles.
///
/// The owning [`Reactor`] remains thread-confined. Cross-thread code touches
/// only this independently reference-counted queue, atomics, and wake handle.
pub(crate) struct ReactorRemote {
    /// Cloneable producer half; the unique consumer lives on `Reactor`.
    remote_messages: MpscProducer<RemoteMessage>,
    enqueue_state: AtomicUsize,
    enqueue_wait: (Mutex<()>, Condvar),
    shutdown_state: AtomicU8,
    terminal_io_deadline: OnceLock<Instant>,
    sleeping: crossbeam::utils::CachePadded<AtomicBool>,
    io_waker: Mutex<Option<Arc<dyn IOWaker>>>,
}

const REMOTE_CLOSED: usize = 1usize << (usize::BITS - 1);
const REMOTE_ACTIVE_MASK: usize = REMOTE_CLOSED - 1;

struct RemoteEnqueuePermit<'a> {
    remote: &'a ReactorRemote,
}

impl Drop for RemoteEnqueuePermit<'_> {
    fn drop(&mut self) {
        let previous = self.remote.enqueue_state.fetch_sub(1, Ordering::Release);
        debug_assert_ne!(previous & REMOTE_ACTIVE_MASK, 0);

        if previous & REMOTE_CLOSED != 0 && previous & REMOTE_ACTIVE_MASK == 1 {
            let _wait_guard = self
                .remote
                .enqueue_wait
                .0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            self.remote.enqueue_wait.1.notify_all();
        }
    }
}

impl ReactorRemote {
    fn new(io_waker: Arc<dyn IOWaker>, remote_messages: MpscProducer<RemoteMessage>) -> Self {
        Self {
            remote_messages,
            enqueue_state: AtomicUsize::new(0),
            enqueue_wait: (Mutex::new(()), Condvar::new()),
            shutdown_state: AtomicU8::new(RUN_UNTIL_IDLE),
            terminal_io_deadline: OnceLock::new(),
            sleeping: crossbeam::utils::CachePadded::new(AtomicBool::new(false)),
            io_waker: Mutex::new(Some(io_waker)),
        }
    }

    pub(crate) fn external_queue_len(&self) -> usize {
        self.remote_messages.len()
    }

    pub(crate) fn enqueue_external_future(&self, future_factory: RemoteFutureFactory) {
        self.enqueue_remote_message(RemoteMessage::Spawn(future_factory));
    }

    fn enqueue_remote_message(&self, message: RemoteMessage) {
        let permit = self.begin_external_enqueue();
        self.remote_messages.push(message);
        self.finish_enqueue(permit);
    }

    #[cfg(all(test, not(loom)))]
    fn enqueue_remote_message_after_claim(
        &self,
        message: RemoteMessage,
        after_claim: &mut dyn FnMut(),
    ) {
        let permit = self.begin_external_enqueue();
        self.remote_messages.push_after_claim(message, after_claim);
        self.finish_enqueue(permit);
    }

    pub(crate) fn try_enqueue_internal_activation(
        &self,
        activation: RemoteWaitOneActivation,
    ) -> Result<(), RemoteWaitOneActivation> {
        match self.try_enqueue_remote_message(RemoteMessage::ActivateWaitOne(activation)) {
            Ok(()) => Ok(()),
            Err(RemoteMessage::ActivateWaitOne(activation)) => Err(activation),
            Err(RemoteMessage::Spawn(_)) => unreachable!("activation changed remote message kind"),
        }
    }

    fn try_enqueue_remote_message(&self, message: RemoteMessage) -> Result<(), RemoteMessage> {
        let Some(permit) = self.try_begin_external_enqueue() else {
            return Err(message);
        };
        self.remote_messages.push(message);
        self.finish_enqueue(permit);
        Ok(())
    }

    fn finish_enqueue(&self, permit: RemoteEnqueuePermit<'_>) {
        drop(permit);
        // [MPSC_SLEEP_HANDSHAKE] Sender half of the sleeping handshake (see
        // Reactor::run and the same-tagged starfish-core Loom model).
        std::sync::atomic::fence(Ordering::SeqCst);
        self.wake_if_sleeping();
    }

    fn begin_external_enqueue(&self) -> RemoteEnqueuePermit<'_> {
        self.try_begin_external_enqueue()
            .expect("cannot schedule work on a terminated reactor")
    }

    fn try_begin_external_enqueue(&self) -> Option<RemoteEnqueuePermit<'_>> {
        let mut state = self.enqueue_state.load(Ordering::Acquire);
        loop {
            if state & REMOTE_CLOSED != 0 {
                return None;
            }
            assert!(
                state & REMOTE_ACTIVE_MASK != REMOTE_ACTIVE_MASK,
                "too many concurrent reactor enqueues"
            );

            match self.enqueue_state.compare_exchange_weak(
                state,
                state + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(RemoteEnqueuePermit { remote: self }),
                Err(observed) => state = observed,
            }
        }
    }

    fn stop_accepting_external_futures(&self) {
        // Closed and the active-enqueue count share one atomic modification
        // order. This avoids the store-buffering/lost-publication pattern that
        // separate accepting/count atomics would permit.
        let previous = self.enqueue_state.fetch_or(REMOTE_CLOSED, Ordering::AcqRel);
        if previous & REMOTE_ACTIVE_MASK != 0 {
            let mut wait_guard = self
                .enqueue_wait
                .0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            while self.enqueue_state.load(Ordering::Acquire) & REMOTE_ACTIVE_MASK != 0 {
                wait_guard = self
                    .enqueue_wait
                    .1
                    .wait(wait_guard)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
        }

        // The owner has stopped, and no publisher can still use the wake
        // handle. Release the OS fd/handle even if an old ExternalReactor or
        // coordinator TLS Arc keeps the remote scheduling state alive.
        self.io_waker
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
    }

    fn wake_if_sleeping(&self) {
        if !self.sleeping.load(Ordering::Relaxed) {
            return;
        }

        let waker = self
            .io_waker
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    fn enqueue_external<F: Future<Output = ()> + 'static + Send>(
        &self,
        future: F,
        completed_event_signaler: CompletionSignaler,
    ) {
        self.enqueue_external_future(Box::new(move || {
            Box::pin(FutureRuntimeImpl::new(future, completed_event_signaler))
        }));
    }

    fn spawn_external<F: Future<Output = ()> + 'static + Send>(
        &self,
        future: F,
    ) -> impl Future<Output = ()> + 'static + Send + use<F> {
        let (completed_event_wait, completed_event_signaler) = match Reactor::has_local_instance() {
            true => {
                let (completed_event_wait, completed_event_signaler) =
                    Reactor::with_local(|reactor| reactor.create_wait_one());

                CompletionSignaler::external_cooperative(
                    completed_event_wait,
                    completed_event_signaler,
                )
            }
            false => {
                let completed_event = Arc::new(CountdownEvent::new(1));
                CompletionSignaler::external_preemptive(completed_event)
            }
        };

        self.enqueue_external(future, completed_event_signaler);

        async move {
            completed_event_wait.wait().await;
        }
    }

    fn spawn_external_with_result<T: 'static + Send, F: Future<Output = T> + 'static + Send>(
        &self,
        future: F,
    ) -> impl Future<Output = T> + 'static + Send + use<T, F> {
        let result_consumer = Arc::new(ResultExternalFuture::new());
        let result_producer = Arc::clone(&result_consumer);

        let local_completed_event = self.spawn_external(async move {
            let result = future.await;

            // SAFETY: Producer writes before signaling completion.
            unsafe { result_producer.set(result) };
        });

        async move {
            local_completed_event.await;

            // SAFETY: Completion event has fired — producer is done.
            unsafe { result_consumer.take() }
        }
    }

    pub(crate) fn set_is_in_shutdown_flag(&self, value: bool) {
        if value {
            self.shutdown_state
                .fetch_or(RUN_UNTIL_IDLE, std::sync::atomic::Ordering::Release);
        } else {
            // The terminal bit shares this atomic word, so clearing ordinary
            // run-until-idle mode can never transiently hide or overwrite a
            // concurrent one-way terminal-shutdown request.
            self.shutdown_state
                .fetch_and(!RUN_UNTIL_IDLE, std::sync::atomic::Ordering::Release);
        }

        std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
        self.wake_if_sleeping();
    }

    pub(crate) fn request_terminal_shutdown(&self) {
        // Terminal shutdown is a one-way lifecycle transition. Its bit shares
        // an atomic word with ordinary run-until-idle mode so a concurrent
        // attempt to clear that mode cannot overwrite or briefly hide it.
        self.terminal_io_deadline.get_or_init(terminal_io_deadline);
        self.shutdown_state
            .fetch_or(TERMINAL_SHUTDOWN, std::sync::atomic::Ordering::Release);

        std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
        self.wake_if_sleeping();
    }

    fn is_in_shutdown(&self) -> bool {
        self.shutdown_state
            .load(std::sync::atomic::Ordering::Acquire)
            & (RUN_UNTIL_IDLE | TERMINAL_SHUTDOWN)
            != 0
    }

    fn terminal_shutdown_requested(&self) -> bool {
        self.shutdown_state
            .load(std::sync::atomic::Ordering::Acquire)
            & TERMINAL_SHUTDOWN
            != 0
    }
}

// Defines a Cooperative Reactor.
//
pub struct Reactor {
    active_futures: RefCell<VecDeque<FutureRuntime>>,
    parked_futures: RefCell<ParkedFutures>,
    delayed_futures: RefCell<BinaryHeap<ScheduledFutureRuntime, MinComparator>>,
    wait_one_deadlines: RefCell<BinaryHeap<ScheduledWaitOneDeadline, MinComparator>>,
    wait_one_completions_since_compaction: Cell<usize>,
    schedule_reason: Cell<ScheduleReason>,
    io_futures_with_timeout: RefCell<IODeadlines>,
    yield_count: Cell<u32>,
    io_manager: RefCell<Box<dyn IOManager>>,
    index: Cell<usize>,
    remote: Arc<ReactorRemote>,
    /// Owner-thread half of the external queue. Its !Sync handle type encodes
    /// the single-consumer invariant independently of Reactor's other state.
    remote_messages: MpscConsumer<RemoteMessage>,
    /// Consecutive external futures executed; bounds external priority so a
    /// sustained cross-reactor feed cannot starve I/O completion delivery.
    external_streak: Cell<u32>,
    /// Consecutive loop iterations that found nothing runnable; gates the
    /// idle-spin window before the reactor blocks in `wait_for_io`.
    idle_streak: Cell<u32>,
    /// Prevents recursively driving the same owner-thread scheduler.
    is_running: Cell<bool>,
    /// Latches the production-visible first report of a pending task that did
    /// not publish a Starfish scheduling reason. Later reports retain the
    /// opt-in/debug diagnostic policy so a broken task cannot flood stderr.
    pending_without_reason_reported: Cell<bool>,
    terminal_delays_interrupted: Cell<bool>,
    terminal_io_timed_out: Cell<bool>,
}

/// After this many consecutive external picks, I/O completions get one turn.
/// Externals keep ~STREAK/(STREAK+1) of the reactor under sustained pressure.
const EXTERNAL_PRIORITY_STREAK: u32 = 8;

/// Idle loop iterations before the reactor blocks in the kernel. Each idle
/// iteration is a few hundred nanoseconds of queue checks, so this absorbs
/// transient lulls of tens of microseconds without paying the sleep/wake
/// syscall round-trip (Seastar's "idle polling" phase).
const IDLE_SPIN_ITERATIONS: u32 = 256;

/// Requests a short sleep while the structural snapshot says a reservation
/// exists but the state-only pop probe cannot consume it yet. Backends may
/// round this upward: Windows IOCP clamps finite waits to at least one
/// millisecond and the effective system timer granularity may be coarser.
/// A value may have published just before the probe without its sender
/// observing `sleeping`, so this path cannot use an unbounded kernel wait.
const MPSC_UNAVAILABLE_RECHECK: Duration = Duration::from_micros(50);

/// Bound signal-completed wait-one timer tokens retained behind an earlier live
/// deadline without scanning the whole heap on every activation. Timed-out and
/// enqueue-refused tokens are removed when they reach the heap root (or during
/// terminal reactor teardown), rather than contributing to this batch counter.
const WAIT_ONE_DEADLINE_COMPACTION_BATCH: usize = 64;

impl Reactor {
    pub fn new() -> Self {
        Self::try_new().unwrap()
    }

    pub fn try_new() -> io::Result<Self> {
        Ok(Self::with_io_manager(
            crate::cooperative_io::DefaultIOManagerCreateOptions::default().try_new_io_manager()?,
        ))
    }

    pub fn try_new_with_io_manager<T: IOManagerCreateOptions + Send + Sync + 'static>(
        io_manager_create_options: T,
    ) -> io::Result<Self> {
        let io_manager = io_manager_create_options.try_new_io_manager()?;

        Ok(Self::with_io_manager(io_manager))
    }

    pub(crate) fn with_io_manager(io_manager_holder: IOManagerHolder) -> Self {
        let io_waker = io_manager_holder.io_manager.waker();
        let (remote_producer, remote_messages) = segmented_mpsc::channel();
        Reactor {
            active_futures: RefCell::new(VecDeque::default()),
            parked_futures: RefCell::new(ParkedFutures::default()),
            delayed_futures: RefCell::new(BinaryHeap::new_min()),
            wait_one_deadlines: RefCell::new(BinaryHeap::new_min()),
            wait_one_completions_since_compaction: Cell::new(0),
            schedule_reason: Cell::new(ScheduleReason::Pending),
            io_futures_with_timeout: RefCell::new(IODeadlines::default()),
            yield_count: Cell::new(0),
            io_manager: RefCell::new(io_manager_holder.io_manager),
            index: Cell::new(0),
            remote: Arc::new(ReactorRemote::new(io_waker, remote_producer)),
            remote_messages,
            external_streak: Cell::new(0),
            idle_streak: Cell::new(0),
            is_running: Cell::new(false),
            pending_without_reason_reported: Cell::new(false),
            terminal_delays_interrupted: Cell::new(false),
            terminal_io_timed_out: Cell::new(false),
        }
    }

    /// Sets the scheduling reason for a given future.
    ///
    #[inline]
    pub(super) fn set_schedule_reason(&self, reason: ScheduleReason) {
        let current = self.schedule_reason.get();
        if let ScheduleReason::ConflictingWaits(first, second, ignored_publication) = current {
            if !ignored_publication
                && reason
                    .wait_registration()
                    .is_some_and(|registration| registration != first && registration != second)
            {
                self.schedule_reason
                    .set(ScheduleReason::ConflictingWaits(first, second, true));
            }
            return;
        }
        if let (Some(current_registration), Some(new_registration)) =
            (current.wait_registration(), reason.wait_registration())
            && current_registration.source() != new_registration.source()
        {
            self.schedule_reason.set(ScheduleReason::ConflictingWaits(
                current_registration,
                new_registration,
                false,
            ));
            return;
        }
        self.schedule_reason.set(reason);
    }

    fn clear_schedule_reason_for_registration(
        &self,
        registration: WaitRegistration,
        matches_exact_reason: impl FnOnce(ScheduleReason) -> bool,
    ) {
        let current = self.schedule_reason.get();
        let matches_conflict = matches!(
            current,
            ScheduleReason::ConflictingWaits(first, second, false)
                if first == registration || second == registration
        );
        if matches_conflict || matches_exact_reason(current) {
            self.schedule_reason.set(ScheduleReason::Pending);
        }
    }

    pub(crate) fn clear_wait_one_schedule_reason(
        &self,
        wait_one_future_ptr: *const CooperativeWaitOneFuture,
    ) {
        self.clear_schedule_reason_for_registration(
            WaitRegistration::WaitOne(wait_one_future_ptr),
            |reason| {
                matches!(
                    reason,
                    ScheduleReason::WaitOne(current) if current == wait_one_future_ptr
                ) || matches!(
                    reason,
                    ScheduleReason::WaitOneUntil {
                        wait_one_future_ptr: current,
                        ..
                    } if current == wait_one_future_ptr
                )
            },
        );
    }

    pub(crate) fn clear_event_schedule_reason(
        &self,
        event_future_ptr: *const EventFuture,
        wait_key: u64,
    ) {
        self.clear_schedule_reason_for_registration(
            WaitRegistration::Event {
                event_future_ptr,
                wait_key,
            },
            |reason| {
                matches!(
                    reason,
                    ScheduleReason::EventWait {
                        event_future_ptr: current,
                        wait_key: current_key,
                    } if current == event_future_ptr && current_key == wait_key
                )
            },
        );
    }

    pub(crate) fn clear_event_schedule_reason_for_future(
        &self,
        event_future_ptr: *const EventFuture,
    ) {
        let current = self.schedule_reason.get();
        let matches_conflict = matches!(
            current,
            ScheduleReason::ConflictingWaits(first, second, false)
                if first.is_event_for(event_future_ptr) || second.is_event_for(event_future_ptr)
        );
        let matches_exact_reason = matches!(
            current,
            ScheduleReason::EventWait {
                event_future_ptr: current,
                ..
            } if current == event_future_ptr
        );
        if matches_conflict || matches_exact_reason {
            self.schedule_reason.set(ScheduleReason::Pending);
        }
    }

    pub(crate) fn clear_io_schedule_reason(&self, io_wait_future_ptr: *const IOOperationFuture) {
        self.clear_schedule_reason_for_registration(
            WaitRegistration::IOWait(io_wait_future_ptr),
            |reason| {
                matches!(
                    reason,
                    ScheduleReason::IOWait(current) if current == io_wait_future_ptr
                )
            },
        );
    }

    pub(crate) fn clear_delayed_schedule_reason(&self, delayed_future_ptr: *const DelayedFuture) {
        self.clear_schedule_reason_for_registration(
            WaitRegistration::Delayed(delayed_future_ptr),
            |reason| {
                matches!(
                    reason,
                    ScheduleReason::DelayedWait {
                        delayed_future_ptr: current,
                        ..
                    } if current == delayed_future_ptr
                )
            },
        );
    }

    fn materialize_remote_message(&self, message: RemoteMessage) -> FutureRuntime {
        let completes_wait_one_deadline = matches!(
            &message,
            RemoteMessage::ActivateWaitOne(activation)
                if activation.completes_scheduled_deadline()
        );
        let runtime = message.materialize();
        if completes_wait_one_deadline {
            self.note_wait_one_completion();
        }
        runtime
    }

    /// Record that a wait-one deadline token became terminal before reaching
    /// the heap root. Both remote signal delivery and owner-local cancellation
    /// use this path so either source is included in the bounded compaction
    /// policy. Off-owner drops cannot charge this owner-local counter, but their
    /// terminal token state is still removed at the root or by later compaction.
    /// The counter is intentionally conservative: if a completed token later
    /// reaches the root and is popped naturally, its prior completion is not
    /// subtracted. That can trigger an early O(n) compaction but cannot retain
    /// tokens or affect correctness.
    pub(crate) fn note_wait_one_completion(&self) {
        let completions = self
            .wait_one_completions_since_compaction
            .get()
            .saturating_add(1);
        if completions < WAIT_ONE_DEADLINE_COMPACTION_BATCH {
            self.wait_one_completions_since_compaction.set(completions);
            return;
        }

        let heap = {
            let mut deadlines = self.wait_one_deadlines.borrow_mut();
            std::mem::replace(&mut *deadlines, BinaryHeap::new_min())
        };
        let mut scheduled = heap.into_vec();
        // The heap is temporarily detached, so this filtering window must not
        // panic. A tokenless entry is an invalidated deadline and is discarded;
        // the remaining predicate and token drops perform atomic operations only.
        scheduled.retain(|deadline| {
            deadline
                .token
                .as_ref()
                .is_some_and(|token| !token.is_complete())
        });
        *self.wait_one_deadlines.borrow_mut() = BinaryHeap::from_vec_cmp(scheduled, MinComparator);
        self.wait_one_completions_since_compaction.set(0);
    }

    fn cancel_expired_io(&self, now: impl Fn() -> Instant, wall: impl Fn() -> SystemTime) {
        let mut refused = Vec::new();
        loop {
            let Some(key) = self
                .io_futures_with_timeout
                .borrow_mut()
                .pop_expired(&now, &wall)
            else {
                break;
            };
            if let Err(error) = self.io_manager.borrow_mut().cancel_io_wait(key)
                && error.kind() == io::ErrorKind::WouldBlock
            {
                refused.push(key);
            }
        }
        // No completion is delivered during this pass. Rearm only after all
        // expired waits got a turn, so a full queue cannot trap us in this loop.
        if !refused.is_empty() {
            let now = now();
            let mut timers = self.io_futures_with_timeout.borrow_mut();
            for key in refused {
                timers.retry_cancel(key, now);
            }
        }
    }

    /// Disarm any timeout or cancellation retry before the operation key
    /// can be reused, even when the backend managed the original timer.
    fn take_completed_io(&self) -> Option<FutureRuntime> {
        if !self.io_manager.borrow().has_active_io() {
            return None;
        }

        let (future_runtime, io_wait_future_ptr) = self.io_manager.borrow_mut().completed_io()?;

        self.io_futures_with_timeout
            .borrow_mut()
            .remove(io_wait_future_ptr);

        Some(future_runtime)
    }

    /// Takes the parked runtime whose wait-one deadline is already due.
    ///
    /// Due deadlines are selected before remote and I/O work in the main loop.
    /// Otherwise a continuously published remote queue can keep the deadline
    /// branch unreachable and turn a bounded wait into an unbounded one.
    fn take_due_wait_one_deadline(&self) -> Option<FutureRuntime> {
        if self.wait_one_deadlines.borrow().is_empty() {
            return None;
        }

        loop {
            let complete = self
                .wait_one_deadlines
                .borrow()
                .peek()
                .is_some_and(|scheduled| {
                    scheduled
                        .token
                        .as_ref()
                        .expect("queued wait-one deadline retains its token")
                        .is_complete()
                });
            if complete {
                let completed = { self.wait_one_deadlines.borrow_mut().pop() };
                drop(completed);
                continue;
            }

            if self.remote.terminal_shutdown_requested() {
                return None;
            }

            let due = self
                .wait_one_deadlines
                .borrow()
                .peek()
                .is_some_and(|scheduled| Instant::now() >= scheduled.deadline);
            if !due {
                return None;
            }

            let mut scheduled = {
                self.wait_one_deadlines
                    .borrow_mut()
                    .pop()
                    .expect("due wait-one deadline remains queued")
            };
            let Some(parked_id) = scheduled
                .token
                .take()
                .expect("popped wait-one deadline retains its token")
                .expire()
            else {
                continue;
            };
            if let Some(runtime) = self.take_parked_future(parked_id) {
                // A deadline completion is non-external work. End any prior
                // remote-work streak so it cannot donate an immediate I/O turn
                // after the deadline has already broken that streak.
                self.external_streak.set(0);
                return Some(runtime);
            }

            // Terminal drain can detach the parked table before a stale
            // deadline token is popped. Keep that expected shutdown race
            // observable when tracing is enabled; outside drain it would
            // indicate a stranded-runtime invariant violation.
            trace_reactor_event(format_args!(
                "reactor {:p}: expired wait-one deadline for detached parked future {parked_id:?}",
                self
            ));
        }
    }

    /// Reactivate only delays whose callers opted into terminal interruption.
    ///
    /// Ordinary sleeps deliberately remain parked for owner-side cancellation,
    /// preserving the terminal-shutdown contract that timers do not prolong the
    /// loop. Interruptible protocol waits get one final poll so they can surface
    /// shutdown or bypass pacing for a best-effort close.
    fn reactivate_terminal_interruptible_delays(&self) {
        if !self.remote.terminal_shutdown_requested()
            || self.terminal_delays_interrupted.replace(true)
        {
            return;
        }

        let mut interrupted = Vec::new();
        {
            let mut delayed = self.delayed_futures.borrow_mut();
            let mut retained = BinaryHeap::new_min();
            while let Some(mut scheduled) = delayed.pop() {
                if scheduled.interrupt_on_terminal_shutdown {
                    if let Some(runtime) = scheduled.future_runtime.take() {
                        interrupted.push(runtime);
                    }
                } else {
                    retained.push(scheduled);
                }
            }
            *delayed = retained;
        }
        self.active_futures.borrow_mut().extend(interrupted);
    }

    // Main event loop for the reactor.
    // Executes active features.
    //
    pub fn run(&self) {
        assert!(
            !self.terminal_io_timed_out.get(),
            "reactor I/O shutdown already timed out"
        );
        assert!(
            !self.is_running.replace(true),
            "Reactor::run cannot be called re-entrantly"
        );
        let _run_guard = ReactorRunGuard {
            is_running: &self.is_running,
        };

        // Restore the previous TLS value even if polling or I/O completion
        // unwinds. Standalone reactors therefore cannot leave a dangling
        // pointer behind, while coordinator-owned reactors restore the
        // already-installed owner-thread instance for teardown hooks.
        let _tls_guard = ReactorTlsGuard::install(self);

        let waker = create_waker(self);

        let mut context = Context::from_waker(&waker);

        let mut should_run = true;
        let mut terminal_io_cancel_requested = false;

        while should_run {
            self.reactivate_terminal_interruptible_delays();
            if self.remote.terminal_shutdown_requested() {
                // Cancel existing waits on the first turn. Cleanup tasks may issue
                // more I/O; drain that on idle or at the original deadline.
                let deadline = *self.remote.terminal_io_deadline.get().unwrap();
                if (!terminal_io_cancel_requested || Instant::now() >= deadline)
                    && self.io_manager.borrow().has_active_io()
                {
                    self.drain_terminal_io();
                }
                terminal_io_cancel_requested = true;
            }

            self.cancel_expired_io(Instant::now, SystemTime::now);

            // An already-due wait-one deadline wins before accepting more
            // remote or I/O work. This is the scheduler fairness bound behind
            // `cooperative_wait_before`: a sustained ready source cannot defer
            // expiration indefinitely.
            let mut option_future_runtime = self.take_due_wait_one_deadline();

            // External futures otherwise run first and directly: a cross-reactor spawn
            // has another CPU blocked on the handoff, so every queue hop is
            // cross-core latency. The priority is bounded by a streak valve —
            // after EXTERNAL_PRIORITY_STREAK consecutive external picks, I/O
            // completions get one turn — so a sustained external feed cannot
            // strand in-flight I/O forever (including the cancellation
            // completion that resumes a timed-out task).
            //
            let give_io_turn = self.external_streak.get() >= EXTERNAL_PRIORITY_STREAK;

            if option_future_runtime.is_none() {
                option_future_runtime = if give_io_turn {
                    self.take_completed_io()
                } else {
                    None
                };

                if option_future_runtime.is_some() {
                    self.external_streak.set(0);
                }
            }

            if option_future_runtime.is_none() {
                option_future_runtime = self
                    .remote_messages
                    .try_pop_published()
                    .map(|message| self.materialize_remote_message(message));

                if option_future_runtime.is_some() {
                    // Saturating: only the >= EXTERNAL_PRIORITY_STREAK
                    // comparison matters, and a sustained feed with no I/O
                    // active would otherwise overflow the counter.
                    self.external_streak
                        .set(self.external_streak.get().saturating_add(1));
                } else {
                    self.external_streak.set(0);

                    if !give_io_turn {
                        option_future_runtime = self.take_completed_io();
                    }
                }
            }

            // Handle ordinary delayed futures.
            if option_future_runtime.is_none()
                && !self.remote.terminal_shutdown_requested()
                && !self.delayed_futures.borrow().is_empty()
            {
                let now = Instant::now();

                let due = self
                    .delayed_futures
                    .borrow()
                    .peek()
                    .is_some_and(|delayed_future| now >= delayed_future.activate_at);
                if due {
                    option_future_runtime = self
                        .delayed_futures
                        .borrow_mut()
                        .pop()
                        .unwrap()
                        .future_runtime
                        .take();
                }
            }

            if option_future_runtime.is_none() {
                option_future_runtime = self.active_futures.borrow_mut().pop_front();
            }

            if option_future_runtime.is_none() {
                let terminal_shutdown_requested = self.remote.terminal_shutdown_requested();
                if terminal_shutdown_requested && self.io_manager.borrow().has_active_io() {
                    self.drain_terminal_io();
                    continue;
                }
                should_run = !self.remote.is_in_shutdown()
                    || self.io_manager.borrow().has_active_io()
                    || !self.remote_messages.is_empty()
                    || (!terminal_shutdown_requested
                        && (!self.delayed_futures.borrow().is_empty()
                            || !self.wait_one_deadlines.borrow().is_empty()));

                if !should_run {
                    continue;
                }

                // Idle phases: spin briefly for
                // latency, then block in the kernel instead of burning the
                // core.
                //
                // Phase 1 — spin window: absorb transient lulls without the
                // sleep/wake syscall round-trip.
                //
                self.idle_streak
                    .set(self.idle_streak.get().saturating_add(1));
                if self.idle_streak.get() < IDLE_SPIN_ITERATIONS {
                    continue;
                }

                // Phase 2 — wake for the earliest delayed future, I/O
                // cancellation or wait-one timeout. With no deadlines,
                // sleep until I/O completes or a wake arrives.
                //
                let timer_deadline = (!terminal_shutdown_requested)
                    .then(|| {
                        self.delayed_futures
                            .borrow()
                            .peek()
                            .map(|delayed_future| delayed_future.activate_at)
                    })
                    .flatten();
                // Only durations are comparable across these clock domains.
                let timer_timeout =
                    timer_deadline.map(|end| end.saturating_duration_since(Instant::now()));
                let io_timeout = self
                    .io_futures_with_timeout
                    .borrow()
                    .next_wait(Instant::now, SystemTime::now);
                let wait_one_timeout = (!terminal_shutdown_requested)
                    .then(|| {
                        self.wait_one_deadlines.borrow().peek().map(|scheduled| {
                            scheduled.deadline.saturating_duration_since(Instant::now())
                        })
                    })
                    .flatten();
                let sleep_timeout = timer_timeout
                    .into_iter()
                    .chain(io_timeout)
                    .chain(wait_one_timeout)
                    .min();

                if matches!(sleep_timeout, Some(duration) if duration.is_zero()) {
                    // A deadline is already due; loop around and service it.
                    continue;
                }

                // [MPSC_SLEEP_HANDSHAKE] Phase 3 — sleeping-flag handshake,
                // then block. Keep the same-tagged starfish-core Loom model in
                // sync with these exact Relaxed accesses and SeqCst fences.
                //
                // Sender side (ReactorRemote::enqueue_remote_message): reserve
                // and publish the slot, drop the enqueue permit, SeqCst fence,
                // then wake if `sleeping`. Sleeper side (here): store sleeping,
                // SeqCst fence, then the state-only `try_pop_published` probe followed by
                // structural `is_empty` when no value is consumable. A truly
                // empty snapshot may use the ordinary sender wake handshake; a
                // nonempty snapshot gets only a bounded wait because the pop
                // probe may have raced with publication. The paired fences
                // guarantee an enqueue racing the empty case cannot also miss
                // `sleeping` — without them this is the classic store-buffering
                // lost wakeup. I/O completions need no flag: entering the kernel
                // wait observes already-arrived CQEs atomically.
                //
                self.remote
                    .sleeping
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);

                let terminal_shutdown_requested = self.remote.terminal_shutdown_requested();
                let shutdown_exit_ready = terminal_shutdown_requested
                    || (self.remote.is_in_shutdown()
                        && !self.io_manager.borrow().has_active_io()
                        && self.delayed_futures.borrow().is_empty()
                        && self.wait_one_deadlines.borrow().is_empty());

                match self.remote_messages.try_pop_published() {
                    Some(message) => {
                        // Work was already published before the sender could
                        // observe `sleeping`; consume it without entering the
                        // kernel and continue through the normal dispatch path.
                        self.remote
                            .sleeping
                            .store(false, std::sync::atomic::Ordering::Relaxed);
                        self.idle_streak.set(0);
                        self.external_streak
                            .set(self.external_streak.get().saturating_add(1));
                        option_future_runtime = Some(self.materialize_remote_message(message));
                    }
                    None => {
                        let queue_is_empty = self.remote_messages.is_empty();
                        if queue_is_empty && shutdown_exit_ready {
                            // Shutdown setters wake us, but may have checked the
                            // flag before we set it. This re-check closes that
                            // half of the race and lets the next loop exit.
                            self.remote
                                .sleeping
                                .store(false, std::sync::atomic::Ordering::Relaxed);
                            self.idle_streak.set(0);
                            continue;
                        }

                        let wait_timeout = if queue_is_empty {
                            sleep_timeout
                        } else {
                            Some(
                                sleep_timeout
                                    .unwrap_or(MPSC_UNAVAILABLE_RECHECK)
                                    .min(MPSC_UNAVAILABLE_RECHECK),
                            )
                        };
                        // A nonempty structural snapshot may mean the head is
                        // still unpublished, or that the state-only probe raced
                        // with publication. Bound the wait so correctness does
                        // not depend on that sender observing `sleeping`.
                        let _ = self.io_manager.borrow_mut().wait_for_io(wait_timeout);

                        self.remote
                            .sleeping
                            .store(false, std::sync::atomic::Ordering::Relaxed);
                        self.idle_streak.set(0);
                        continue;
                    }
                }
            }

            self.idle_streak.set(0);

            // Process Future.
            //
            let mut future_runtime = option_future_runtime.unwrap();

            // SAFETY: We can use get_unchecked_mut because we won't move the future out.
            //
            unsafe {
                future_runtime
                    .as_mut()
                    .get_unchecked_mut()
                    .increment_execution_count()
            };

            self.schedule_reason.set(ScheduleReason::Pending);
            if future_runtime.is_first_yield() {
                self.yield_count.set(0);
            } else {
                self.yield_count.set(1);
            }

            // Do an initial poll.
            //
            let poll_result = catch_unwind(AssertUnwindSafe(|| {
                future_runtime.as_mut().poll_future(&mut context)
            }));
            let poll = match poll_result {
                Ok(poll) => poll,
                Err(payload) => {
                    let cancellation = catch_unwind(AssertUnwindSafe(|| {
                        future_runtime
                            .as_ref()
                            .get_ref()
                            .cancel(CancellationReason::TaskPanicked);
                    }));
                    let destruction = catch_unwind(AssertUnwindSafe(|| drop(future_runtime)));
                    if let Err(cancellation_payload) = cancellation {
                        eprintln!(
                            "future cancellation also panicked after task panic: {}",
                            panic_payload_message(cancellation_payload.as_ref())
                        );
                    }
                    if let Err(destruction_payload) = destruction {
                        eprintln!(
                            "future destruction also panicked after task panic: {}",
                            panic_payload_message(destruction_payload.as_ref())
                        );
                    }
                    std::panic::resume_unwind(payload);
                }
            };

            if poll.is_pending() {
                // Reschedule the future.
                // Figure out the reason why we enqueue the future in the scheduler.
                //
                match self.schedule_reason.get() {
                    ScheduleReason::Pending | ScheduleReason::ConflictingWaits(..) => {
                        // This is an invariant violation rather than ordinary
                        // tracing: a pending task with nowhere to park would
                        // otherwise disappear. The first occurrence is always
                        // production-visible; later occurrences follow the
                        // opt-in/debug invariant-diagnostic policy.
                        let diagnostic = if matches!(
                            self.schedule_reason.get(),
                            ScheduleReason::ConflictingWaits(..)
                        ) {
                            "future returned Poll::Pending after concurrently polling multiple Starfish waits; cancelling task"
                        } else {
                            "future returned Poll::Pending without publishing a scheduling reason; cancelling task"
                        };
                        let message = format_args!("reactor {:p}: {diagnostic}", self);
                        if !self.pending_without_reason_reported.replace(true) {
                            eprintln!("starfish-reactor: {message}");
                        } else {
                            report_reactor_invariant(message);
                        }
                        if let Some(payload) = cancel_and_drop_future(
                            future_runtime,
                            CancellationReason::RuntimeDropped,
                        ) {
                            eprintln!(
                                "future cancellation or destruction panicked after a missing scheduling reason: {}",
                                panic_payload_message(payload.as_ref())
                            );
                        }
                    }
                    ScheduleReason::Yield => {
                        // Move future to the end of the active ones.
                        //
                        unsafe {
                            future_runtime
                                .as_mut()
                                .get_unchecked_mut()
                                .set_first_yield(false)
                        };
                        self.active_futures.borrow_mut().push_back(future_runtime);
                    }
                    ScheduleReason::EventWait {
                        event_future_ptr,
                        wait_key: _,
                    } => {
                        // SAFETY: `future_runtime` remains pinned in this
                        // owner-reactor scheduler; changing only its scheduling
                        // flag cannot move or replace the pinned future.
                        unsafe {
                            future_runtime
                                .as_mut()
                                .get_unchecked_mut()
                                .set_first_yield(true)
                        };

                        let parked_id = self.park_future(future_runtime);
                        // SAFETY: the shared pointer was produced by the
                        // currently polled `EventWait`. Its guard remains in the
                        // still-pinned parked runtime, so the pointee is live and
                        // owner-local while interior-mutating its waiting list.
                        let event_future = unsafe { &*event_future_ptr };
                        event_future.add_to_waiting(parked_id);
                    }
                    ScheduleReason::WaitOne(wait_one_future_ptr) => {
                        // SAFETY: `future_runtime` remains pinned in this
                        // owner-reactor scheduler; changing only its scheduling
                        // flag cannot move or replace the pinned future.
                        unsafe {
                            future_runtime
                                .as_mut()
                                .get_unchecked_mut()
                                .set_first_yield(true)
                        };

                        let parked_id = self.park_future(future_runtime);
                        // SAFETY: the pointer was produced by the currently
                        // polled `CooperativeWaitOneFuture`. Parking transfers
                        // its still-pinned runtime into this owner's
                        // generation-checked registry, so it remains live,
                        // pinned, and owner-local while recording `parked_id`.
                        let wait_one_future = unsafe { &*wait_one_future_ptr };
                        let _ = wait_one_future.set_waiting(parked_id, false);
                    }
                    ScheduleReason::WaitOneUntil {
                        wait_one_future_ptr,
                        deadline,
                    } => {
                        // SAFETY: `future_runtime` remains pinned in this
                        // owner-reactor scheduler; changing only its scheduling
                        // flag cannot move or replace the pinned future.
                        unsafe {
                            future_runtime
                                .as_mut()
                                .get_unchecked_mut()
                                .set_first_yield(true)
                        };

                        let parked_id = self.park_future(future_runtime);
                        // SAFETY: the pointer was produced by the currently
                        // polled `CooperativeWaitOneFuture`. Parking transfers
                        // its still-pinned runtime into this owner's
                        // generation-checked registry, so the pointee remains
                        // live, pinned, and owner-local while `set_waiting`
                        // records `parked_id` and creates its deadline token.
                        let wait_one_future = unsafe { &*wait_one_future_ptr };
                        if wait_one_future.set_waiting(parked_id, true) == ParkOutcome::Parked {
                            self.wait_one_deadlines.borrow_mut().push(
                                ScheduledWaitOneDeadline::new(
                                    deadline,
                                    wait_one_future.deadline_token(parked_id),
                                ),
                            );
                        }
                    }
                    ScheduleReason::IOWait(io_wait_future_ptr) => {
                        unsafe {
                            future_runtime
                                .as_mut()
                                .get_unchecked_mut()
                                .set_first_yield(true)
                        };

                        let wait = io_wait_future_ptr as *mut IOOperationFuture;
                        // SAFETY: this is the pinned wait published by the task.
                        // End the reborrow before the backend accesses the wait.
                        unsafe { (*wait).park(future_runtime) };

                        // The enclosing task can keep running after publishing
                        // this wait. Refuse an expired handoff before the manager
                        // can start new I/O. On macOS an already issued connect
                        // still needs the manager to resolve its socket result.
                        // SAFETY: the task just parked above still owns the wait.
                        let ready = unsafe { (*wait).check_deadline() };
                        let io_result = ready.and_then(|()| {
                            self.io_manager
                                .borrow_mut()
                                .register_io_wait(io_wait_future_ptr)
                        });

                        match io_result {
                            Ok(()) => {
                                // The manager can update the parked wait while it is pending.
                                // Keep its original pointer as the timer's cancellation key.
                                // SAFETY: registration keeps this wait alive until delivery.
                                let operation = unsafe { &*wait };
                                let deadlines = operation.reactor_deadlines();
                                if !deadlines.is_empty() {
                                    self.io_futures_with_timeout
                                        .borrow_mut()
                                        .insert(io_wait_future_ptr, deadlines);
                                }
                            }
                            Err(io_error) => {
                                // SAFETY: the manager refused the wait before taking ownership.
                                let io_wait_future = unsafe { &mut *wait };
                                io_wait_future.set_io_result(Err(io_error));
                                if let Some(future_runtime) = io_wait_future.take_future_runtime() {
                                    self.active_futures.borrow_mut().push_front(future_runtime);
                                }
                            }
                        }
                    }
                    ScheduleReason::DelayedWait {
                        activate_at,
                        interrupt_on_terminal_shutdown,
                        ..
                    } => {
                        unsafe {
                            future_runtime
                                .as_mut()
                                .get_unchecked_mut()
                                .set_first_yield(true)
                        };

                        self.delayed_futures
                            .borrow_mut()
                            .push(ScheduledFutureRuntime::new(
                                activate_at,
                                interrupt_on_terminal_shutdown,
                                future_runtime,
                            ));
                        if interrupt_on_terminal_shutdown {
                            // Terminal shutdown can race the delay's own flag
                            // check and this scheduler-side park. Rearm the
                            // sweep after publication so the next loop cannot
                            // miss an interruptible delay parked after an
                            // earlier one-shot sweep.
                            self.terminal_delays_interrupted.set(false);
                        }
                    }
                };
            } else {
                future_runtime.signal_completed();

                // Drop the future runtime as it has been fully executed.
                //
                drop(future_runtime);
            }
        }
    }

    pub(crate) fn set_reactor_index(&self, index: usize) {
        self.index.set(index);
    }

    pub fn reactor_index(&self) -> usize {
        self.index.get()
    }

    /// Returns an advisory count of queued remote messages.
    ///
    /// The count includes both external future factories and wait-one
    /// activations. It is an O(1) structural index snapshot and may be stale as
    /// soon as it is returned.
    pub fn external_queue_len(&self) -> usize {
        self.remote.external_queue_len()
    }

    pub fn create_event(&self) -> CooperativeEventFuture {
        CooperativeEventFuture::new(EventFuture::new(self))
    }

    pub(crate) fn create_wait_one(&self) -> (CooperativeWaitOneFuture, CooperativeWaitOneSignaler) {
        CooperativeWaitOneFuture::new(self)
    }

    pub fn create_fair_lock<T>(&self, data: T) -> CooperativeFairLock<T> {
        CooperativeFairLock::new(data)
    }

    pub(crate) fn with_concrete_io_manager<T, R>(
        &self,
        operation: impl FnOnce(&mut T) -> R,
    ) -> Option<R>
    where
        T: IOManager + 'static,
    {
        let mut manager = self.io_manager.borrow_mut();
        manager.as_mut().as_any().downcast_mut::<T>().map(operation)
    }

    /// Adds a future to the active queue.
    ///
    /// A future that returns `Poll::Pending` must park through a Starfish
    /// cooperative primitive, which publishes the scheduler reason used to
    /// retain it. Generic waker-only futures are cancelled as
    /// `RuntimeDropped`. A select-style combinator that drops one pending
    /// Starfish branch must repoll its surviving branch so that branch
    /// republishes its reason before the combinator returns `Poll::Pending`.
    pub fn spawn<F: Future<Output = ()> + 'static>(
        &self,
        future: F,
    ) -> impl Future<Output = ()> + use<F> {
        let (mut completed_event_wait, completed_event_signaler) = self.create_wait_one();

        // Single allocation: Box contains both FutureRuntimeImpl and the future inline.
        //
        self.active_futures
            .borrow_mut()
            .push_back(Box::pin(FutureRuntimeImpl::new(
                future,
                CompletionSignaler::cooperative(completed_event_signaler),
            )));

        async move {
            completed_event_wait.cooperative_wait().await;
        }
    }

    pub(crate) fn park_future(&self, future_runtime: FutureRuntime) -> ParkedFutureId {
        self.parked_futures.borrow_mut().insert(future_runtime)
    }

    pub(crate) fn take_parked_future(&self, parked_id: ParkedFutureId) -> Option<FutureRuntime> {
        self.parked_futures.borrow_mut().take(parked_id)
    }

    pub(crate) fn enqueue_parked_futures(&self, parked_ids: &mut VecDeque<ParkedFutureId>) {
        let mut parked = self.parked_futures.borrow_mut();
        let mut active = self.active_futures.borrow_mut();
        while let Some(parked_id) = parked_ids.pop_front() {
            if let Some(runtime) = parked.take(parked_id) {
                active.push_back(runtime);
            }
        }
    }

    /// Closes the remotely published queue after the event loop, before
    /// per-reactor teardown hooks release task-visible TLS and runtime state.
    pub(crate) fn stop_accepting_external_futures(&self) {
        self.remote.stop_accepting_external_futures();
    }

    /// Detach only owners whose kernel operations ended. Keep them parked until
    /// the ordinary terminal sweep can run their destructors outside the manager
    /// borrow and, for coordinator workers, after closing the remote queues.
    fn drain_terminal_io(&self) {
        if self.terminal_io_timed_out.get() {
            return;
        }
        let deadline = *self
            .remote
            .terminal_io_deadline
            .get_or_init(terminal_io_deadline);
        let mut manager = self.io_manager.borrow_mut();
        let released = manager.drain_terminated_io(deadline);
        let timed_out = manager.has_active_io();
        drop(manager);

        *self.io_futures_with_timeout.borrow_mut() = IODeadlines::default();
        for runtime in released {
            self.park_future(runtime);
        }
        if timed_out {
            self.terminal_io_timed_out.set(true);
            panic!("reactor shutdown timed out after 30 seconds with I/O still outstanding");
        }
    }

    /// Cancels work that raced with the final shutdown check on its assigned
    /// owner thread.
    ///
    /// The coordinator first closes every reactor queue, then synchronizes all
    /// workers a second time. Consequently cancellation cannot publish a new
    /// cross-reactor activation while this drain runs. Queued, active, delayed,
    /// event/wait-one parked, and safely released I/O runtimes are first
    /// detached from every owner-local container, then cancelled and destroyed
    /// without crossing threads or holding scheduler borrows across user
    /// destructors.
    pub(crate) fn drain_terminated_futures(&self) -> Option<Box<dyn std::any::Any + Send>> {
        let mut first_panic = None;
        let mut terminated = Vec::new();

        while let Some(message) = self.remote_messages.pop() {
            match message {
                RemoteMessage::Spawn(factory) => match catch_unwind(AssertUnwindSafe(factory)) {
                    Ok(future_runtime) => terminated.push(future_runtime),
                    Err(payload) if first_panic.is_none() => first_panic = Some(payload),
                    Err(_) => {}
                },
                // The runtime remains in the owner-local parked table and is
                // cancelled below. Avoid touching shared wait state during
                // terminal teardown.
                RemoteMessage::ActivateWaitOne(_) => {}
            }
        }

        // Detach every owner-local container before running cancellation or
        // user destructors. Those destructors may signal events and re-enter
        // the same reactor's parked/active storage.
        terminated.extend(std::mem::take(&mut *self.active_futures.borrow_mut()));
        if let Err(payload) = catch_unwind(AssertUnwindSafe(|| self.drain_terminal_io()))
            && first_panic.is_none()
        {
            first_panic = Some(payload);
        }
        terminated.extend(self.parked_futures.borrow_mut().drain());
        while let Some(mut delayed) = self.delayed_futures.borrow_mut().pop() {
            if let Some(future_runtime) = delayed.future_runtime.take() {
                terminated.push(future_runtime);
            }
        }
        self.wait_one_deadlines.borrow_mut().clear();
        self.wait_one_completions_since_compaction.set(0);

        for future_runtime in terminated {
            if let Some(payload) =
                cancel_and_drop_future(future_runtime, CancellationReason::ReactorShutdown)
                && first_panic.is_none()
            {
                first_panic = Some(payload);
            }
        }

        first_panic
    }

    /// Adds a result-producing future to the active queue.
    ///
    /// The same cooperative-pending contract as [`Self::spawn`] applies.
    pub fn spawn_with_result<T: 'static, F: Future<Output = T> + 'static>(
        &self,
        future: F,
    ) -> impl Future<Output = T> + use<T, F> {
        let result_consumer = Arc::new(ResultExternalFuture::new());
        let result_producer = Arc::clone(&result_consumer);

        let cooperative_future = async move {
            let result = future.await;

            // SAFETY: Producer writes before signaling completion.
            unsafe { result_producer.set(result) };
        };

        let completed_event = self.spawn(cooperative_future);

        async move {
            completed_event.await;

            // SAFETY: Completion event has fired — producer is done.
            unsafe { result_consumer.take() }
        }
    }

    // Spawns a Future from the external Reactor.
    //
    pub(super) fn spawn_external<F: Future<Output = ()> + 'static + Send>(
        &self,
        future: F,
    ) -> impl Future<Output = ()> + 'static + Send + use<F> {
        self.remote.spawn_external(future)
    }

    // Spawns a Future with the result from the external Reactor.
    // This method assumes the Reactor has been created from the Coordinator and the local instance is set.
    //
    pub(crate) fn spawn_external_with_result<
        T: 'static + Send,
        F: Future<Output = T> + 'static + Send,
    >(
        &self,
        future: F,
    ) -> impl Future<Output = T> + 'static + Send + use<T, F> {
        self.remote.spawn_external_with_result(future)
    }

    /// Checks if given cooperative future is stil active.
    ///
    pub(crate) fn is_active_future<T: ReactorAssigned>(&self, cooperative_future: &T) -> bool {
        let cooperative_future_ptr = cooperative_future as *const T as *const c_void;
        self.active_futures.borrow().iter().any(|runtime| {
            // Get the raw pointer from the pinned boxed runtime.
            //
            let runtime_ptr =
                runtime.as_ref().get_ref() as *const dyn FutureRuntimeTrait as *const c_void;

            // And compare the pointers.
            //
            ptr::eq(runtime_ptr, cooperative_future_ptr)
        })
    }

    /// Select whether [`Self::run`] exits after ordinary live work is exhausted.
    ///
    /// Setting this to `true` selects run-until-idle mode. Timed wait-one
    /// deadlines remain live work and are allowed to fire. This does not request
    /// terminal lifecycle shutdown; use [`Self::request_terminal_shutdown`] when
    /// parked timed waiters must be cancelled instead of keeping the loop alive.
    /// Once terminal shutdown has been requested, passing `false` here cannot
    /// resume that one-way lifecycle transition.
    pub fn set_is_in_shutdown_flag(&self, value: bool) {
        self.remote.set_is_in_shutdown_flag(value);
    }

    /// Request one-way terminal shutdown of this reactor lifecycle.
    ///
    /// Terminal shutdown bypasses future timers and wait-one deadlines. The
    /// owner requests cancellation of pending I/O when it observes shutdown.
    /// All outstanding operations, including I/O started by cleanup tasks,
    /// share a 30-second deadline measured from the first terminal request.
    /// The reactor panics if the backend still owns an operation at expiry.
    pub fn request_terminal_shutdown(&self) {
        self.remote.request_terminal_shutdown();
    }

    /// Return whether this reactor has entered one-way terminal shutdown.
    ///
    /// This query is primarily used by shutdown-aware cooperative primitives.
    /// Ordinary application work should arrange explicit cancellation rather
    /// than polling lifecycle state.
    pub(crate) fn is_terminal_shutdown_requested(&self) -> bool {
        self.remote.terminal_shutdown_requested()
    }

    /// Whether this thread is currently driving a Starfish reactor.
    pub fn has_local_instance() -> bool {
        REACTOR_INSTANCE.with(|slot| !slot.get().is_null())
    }

    /// Runs `operation` with the reactor installed on the current thread.
    ///
    /// The callback is higher-ranked so its reactor reference cannot escape in
    /// the return value. `ReactorTlsGuard` keeps the pointed-to reactor alive for
    /// the duration of every valid cooperative execution scope.
    ///
    /// # Panics
    ///
    /// Panics when cooperative code executes without an active reactor.
    ///
    /// The scoped reference cannot be retained after this call:
    ///
    /// ```compile_fail
    /// use starfish_reactor::reactor::Reactor;
    ///
    /// let escaped: &'static Reactor = Reactor::with_local(|reactor| reactor);
    /// ```
    #[inline]
    pub fn with_local<R, F>(operation: F) -> R
    where
        F: for<'reactor> FnOnce(&'reactor Self) -> R,
    {
        REACTOR_INSTANCE.with(|slot| {
            let reactor_ptr = slot.get();

            assert!(
                !reactor_ptr.is_null(),
                "cooperative code executed without an active Reactor"
            );

            // SAFETY: `ReactorTlsGuard` installs the pointer only while the
            // Reactor allocation is alive on its owning thread. The higher-
            // ranked callback prevents the resulting reference from escaping
            // this invocation, and mutable owner state uses interior mutability.
            unsafe { operation(&*reactor_ptr) }
        })
    }

    pub(crate) fn remote(&self) -> Arc<ReactorRemote> {
        Arc::clone(&self.remote)
    }

    pub(crate) fn owns_remote(&self, remote: &ReactorRemote) -> bool {
        ptr::eq(self.remote.as_ref(), remote)
    }

    pub(super) fn set_local_instance(&self) {
        REACTOR_INSTANCE.with(|slot| slot.set(self));
    }

    pub(super) fn reset_local_instance() {
        REACTOR_INSTANCE.with(|slot| slot.set(ptr::null()));
    }
}

/// Restores the prior thread-local reactor pointer on normal return and unwind.
struct ReactorTlsGuard {
    previous: *const Reactor,
}

impl ReactorTlsGuard {
    fn install(reactor: &Reactor) -> Self {
        let previous = REACTOR_INSTANCE.with(|slot| slot.replace(reactor));
        Self { previous }
    }
}

impl Drop for ReactorTlsGuard {
    fn drop(&mut self) {
        REACTOR_INSTANCE.with(|slot| slot.set(self.previous));
    }
}

struct ReactorRunGuard<'a> {
    is_running: &'a Cell<bool>,
}

impl Drop for ReactorRunGuard<'_> {
    fn drop(&mut self) {
        self.is_running.set(false);
    }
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

static REACTOR_TRACE_ENABLED: OnceLock<bool> = OnceLock::new();
static REACTOR_INVARIANT_DIAGNOSTICS_ENABLED: OnceLock<bool> = OnceLock::new();

fn environment_flag_value_enabled(value: Option<&OsStr>) -> bool {
    value.is_some_and(|value| {
        let value = value.to_string_lossy();
        !["", "0", "false", "off", "no"]
            .iter()
            .any(|disabled| value.eq_ignore_ascii_case(disabled))
    })
}

fn environment_flag_enabled(name: &str) -> bool {
    environment_flag_value_enabled(std::env::var_os(name).as_deref())
}

fn trace_reactor_event(message: std::fmt::Arguments<'_>) {
    // Environment configuration is intentionally sampled on first use and
    // latched process-wide. Set it before any Reactor begins running; later
    // environment changes have no effect.
    if *REACTOR_TRACE_ENABLED.get_or_init(|| environment_flag_enabled("STARFISH_REACTOR_TRACE")) {
        eprintln!("starfish-reactor: {message}");
    }
}

pub(crate) fn report_reactor_invariant(message: std::fmt::Arguments<'_>) {
    // The first pending-without-reason report per reactor deliberately bypasses
    // this gate; README "Diagnostics" documents that production-visible policy.
    // Environment configuration is intentionally sampled on first use and
    // latched process-wide. Set it before any Reactor begins running; later
    // environment changes have no effect.
    if *REACTOR_INVARIANT_DIAGNOSTICS_ENABLED.get_or_init(|| {
        cfg!(debug_assertions) || environment_flag_enabled("STARFISH_REACTOR_INVARIANT_DIAGNOSTICS")
    }) {
        eprintln!("starfish-reactor: {message}");
    }
}

fn cancel_and_drop_future(
    future_runtime: FutureRuntime,
    reason: CancellationReason,
) -> Option<Box<dyn std::any::Any + Send>> {
    let cancellation = catch_unwind(AssertUnwindSafe(|| {
        future_runtime.as_ref().get_ref().cancel(reason);
    }))
    .err();
    let destruction = catch_unwind(AssertUnwindSafe(|| drop(future_runtime))).err();
    cancellation.or(destruction)
}

impl Drop for Reactor {
    fn drop(&mut self) {
        let already_panicking = std::thread::panicking();
        let mut tls_guard = ReactorTlsGuard::install(self);
        if ptr::eq(tls_guard.previous, self) {
            // Restoring the pointer after this Drop would leave dangling TLS.
            tls_guard.previous = ptr::null();
        }

        let mut cleanup_panic = catch_unwind(AssertUnwindSafe(|| {
            self.stop_accepting_external_futures();
        }))
        .err();
        match catch_unwind(AssertUnwindSafe(|| self.drain_terminated_futures())) {
            Ok(Some(payload)) | Err(payload) if cleanup_panic.is_none() => {
                cleanup_panic = Some(payload);
            }
            Ok(_) | Err(_) => {}
        }
        if let Some(payload) = cleanup_panic {
            if already_panicking {
                eprintln!(
                    "standalone reactor cleanup also panicked during unwind: {}",
                    panic_payload_message(payload.as_ref())
                );
            } else {
                resume_unwind(payload);
            }
        }
    }
}

impl Default for Reactor {
    fn default() -> Self {
        Self::new()
    }
}

pub type CooperativeReactor = RcPointer<Reactor>;

// Reactor Thread Instance.
//
thread_local! {
    static REACTOR_INSTANCE: Cell<*const Reactor> = const { Cell::new(ptr::null()) };
}

// Wrapper for the Reactor so it could be used from the other cooperative threads.
//
pub struct ExternalReactor {
    remote: Arc<ReactorRemote>,
}

impl ExternalReactor {
    pub(crate) fn new(remote: Arc<ReactorRemote>) -> Self {
        ExternalReactor { remote }
    }

    /// Spawns a future on the referenced reactor.
    ///
    /// A future that returns `Poll::Pending` must use a Starfish cooperative
    /// primitive to publish its scheduler reason. Generic waker-only futures
    /// are cancelled as `RuntimeDropped`; select-style combinators must repoll
    /// their surviving Starfish branch before returning `Poll::Pending`.
    ///
    /// # Panics
    ///
    /// Panics if the reactor's terminal queue is already closed. Work accepted
    /// concurrently with shutdown may instead be cancelled; awaiting the
    /// returned future then panics with a terminal-cancellation message.
    pub fn spawn_external<F: Future<Output = ()> + 'static + Send>(
        &self,
        future: F,
    ) -> impl Future<Output = ()> + 'static + Send + use<F> {
        self.remote.spawn_external(future)
    }

    /// Spawns a result-producing future on the referenced reactor.
    ///
    /// The same cooperative-pending contract as [`Self::spawn_external`]
    /// applies.
    ///
    /// # Panics
    ///
    /// Panics if the reactor's terminal queue is already closed. Work accepted
    /// concurrently with shutdown may instead be cancelled; awaiting the
    /// returned future then panics with a terminal-cancellation message.
    pub fn spawn_external_with_result<T: 'static + Send, F: Future<Output = T> + 'static + Send>(
        &self,
        future: F,
    ) -> impl Future<Output = T> + 'static + Send + use<T, F> {
        self.remote.spawn_external_with_result(future)
    }
}

// Waker implementation.
//
fn create_waker(reactor: &Reactor) -> Waker {
    unsafe { Waker::from_raw(create_raw_waker(reactor)) }
}

unsafe fn create_raw_waker(reactor: &Reactor) -> RawWaker {
    RawWaker::new(
        ptr::from_ref(reactor) as *const (),
        &RawWakerVTable::new(clone_waker, wake, wake_by_ref, drop_waker),
    )
}

unsafe fn clone_waker(ptr: *const ()) -> RawWaker {
    unsafe {
        let reactor = (ptr as *const Reactor).as_ref().unwrap();
        create_raw_waker(reactor)
    }
}

unsafe fn wake(_: *const ()) {
    // Noop.
}

unsafe fn wake_by_ref(_: *const ()) {
    // Noop.
}

unsafe fn drop_waker(_: *const ()) {
    // Noop.
}

// Implements YieldFuture.
// Polling this future allows the reactor to stop executing the future, put it at the end of the active queue and execute next future in the queue.
//
struct YieldFuture {}

impl YieldFuture {
    fn new() -> Self {
        YieldFuture {}
    }
}

impl Future for YieldFuture {
    type Output = ();

    fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Self::Output> {
        // Get the reactor from the context.
        //
        let should_continue = Reactor::with_local(|reactor| {
            // Update the reactor with rescheduling reason.
            //
            reactor.set_schedule_reason(ScheduleReason::Yield);

            if reactor.yield_count.get() > 0 {
                reactor.yield_count.set(reactor.yield_count.get() - 1);
                true
            } else {
                false
            }
        });

        if should_continue {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }
}

#[inline]
pub async fn cooperative_yield() {
    YieldFuture::new().await;
}

#[cfg(all(test, not(loom)))]
mod lifecycle_tests {
    use std::future;
    use std::future::Future;
    use std::io;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::ptr;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, mpsc};
    use std::task::{Context, Poll};
    use std::time::{Duration, Instant};

    use starfish_core::preemptive_synchronization::countdown_event::CountdownEvent;
    use starfish_core::preemptive_synchronization::future_extension::FutureExtension;

    use super::{
        CompletionSignaler, EXTERNAL_PRIORITY_STREAK, FutureRuntime, FutureRuntimeImpl, IOWaker,
        MPSC_UNAVAILABLE_RECHECK, ParkedFutureId, REMOTE_CLOSED, Reactor, ReactorRemote,
        ReactorTlsGuard, RemoteMessage, ScheduleReason, ScheduledWaitOneDeadline,
        WAIT_ONE_DEADLINE_COMPACTION_BATCH, cooperative_yield, create_waker,
        environment_flag_value_enabled, panic_payload_message, segmented_mpsc,
    };
    use crate::cooperative_io::io_manager::WaitResult;
    use crate::cooperative_io::io_manager::{IOManager, IOManagerHolder};
    use crate::cooperative_io::io_operation_future::IOOperationFuture;
    use crate::cooperative_synchronization::delayed_future::{
        cooperative_sleep, cooperative_sleep_interruptible, cooperative_sleep_until_interruptible,
    };
    use crate::cooperative_synchronization::event_future::{CooperativeEventFuture, EventFuture};
    use crate::cooperative_synchronization::wait_one_future::ParkOutcome;

    struct TestWaker {
        dropped: Arc<AtomicBool>,
    }

    #[test]
    fn environment_flags_accept_explicit_false_values() {
        use std::ffi::OsStr;

        assert!(!environment_flag_value_enabled(None));
        for value in ["", "0", "false", "FALSE", "off", "NO"] {
            assert!(!environment_flag_value_enabled(Some(OsStr::new(value))));
        }
        for value in ["1", "true", "yes"] {
            assert!(environment_flag_value_enabled(Some(OsStr::new(value))));
        }
    }

    #[test]
    fn relative_deadline_wakes_a_parked_read_and_releases_the_buffer() {
        use crate::cooperative_io::async_read::AsyncRead;
        use crate::cooperative_io::io_timeout::IOTimeout;
        use crate::cooperative_io::tcp_listener::TcpListener;
        use std::io::Write;

        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            let watchdog = Duration::from_secs(5);
            let timeout = Some(IOTimeout::Duration(watchdog));
            let mut listener = TcpListener::bind("127.0.0.1:0").await?;
            let mut peer = std::net::TcpStream::connect_timeout(&listener.local_addr()?, watchdog)?;
            let (mut stream, _) = listener.accept_with_timeout(&timeout).await?;

            // A missed cancellation releases the first read with data instead
            // of leaving the test blocked on a quiet socket.
            let (send, receive) = mpsc::channel();
            let writer = std::thread::spawn(move || {
                let _ = receive.recv_timeout(watchdog);
                peer.write_all(b"x")
            });
            let interval = Duration::from_secs(60);
            // This task can run only after the reader yields. No other I/O
            // is outstanding, so early refusal cannot satisfy the check.
            let expiry = Reactor::with_local(|r| {
                r.spawn_with_result(async move {
                    Reactor::with_local(|r| {
                        assert!(r.io_manager.borrow().has_active_io());
                        #[cfg(not(target_os = "macos"))]
                        {
                            let now = Instant::now();
                            let wall = std::time::SystemTime::now;
                            let next =
                                || r.io_futures_with_timeout.borrow().next_wait(|| now, wall);
                            assert!(next().is_some_and(|d| !d.is_zero() && d <= interval));
                            r.cancel_expired_io(|| now + interval, wall);
                            assert_eq!(next(), None);
                        }
                        #[cfg(target_os = "macos")]
                        r.with_concrete_io_manager::<crate::cooperative_io::DefaultIOManager, _>(
                            |manager| manager.shorten_registered_timer(),
                        )
                        .unwrap();
                    });
                })
            });
            let mut buf = [0];
            let result = stream
                .read_with_timeout(&mut buf, &Some(IOTimeout::Duration(interval)))
                .await;
            expiry.await;
            send.send(())
                .expect("the watchdog fired before cancellation");
            writer.join().unwrap()?;
            let error = result.unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::TimedOut);
            #[cfg(not(target_os = "macos"))]
            assert!(crate::cooperative_io::udp_socket::is_io_cancelled_by_kernel(&error));
            // Only this read may consume the byte, using the same buffer.
            assert_eq!(stream.read_with_timeout(&mut buf, &timeout).await?, 1);
            assert_eq!(buf, *b"x");
            Ok::<(), io::Error>(())
        });
        reactor.run();
        task.unwrap_result().unwrap();
        assert!(!reactor.io_manager.borrow().has_active_io());
    }

    #[cfg(windows)]
    #[test]
    fn dual_clock_udp_cancellation_keeps_the_iocp_owner_until_delivery() {
        use crate::cooperative_io::io_timeout::IODeadline;
        use crate::cooperative_io::udp_socket::UdpSocket;
        use std::sync::OnceLock;
        use std::time::SystemTime;

        for buffer_completion in [false, true] {
            let reactor = Reactor::new();
            let receiver = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            receiver
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let destination = receiver.local_addr().unwrap();
            let receipt = Arc::new(OnceLock::new());
            let submitted = receipt.clone();
            let checked = Arc::new(OnceLock::new());
            let observed = checked.clone();
            let send = reactor.spawn_with_result(async move {
                let mut socket = UdpSocket::bind("127.0.0.1:0".parse().unwrap())
                    .await
                    .unwrap();
                let end = SystemTime::now() + Duration::from_secs(60);
                let cutoff = Instant::now() + Duration::from_secs(120);
                let pending = submitted.clone();
                // External work runs after registration and before delivery.
                // In the second case, let IOCP buffer the result first so
                // cancellation deterministically loses to completion.
                Reactor::with_local(|reactor| {
                    drop(reactor.spawn_external(async move {
                        Reactor::with_local(|reactor| {
                            let stamp = *pending.get().expect("Winsock accepted the datagram");
                            assert!(reactor.io_manager.borrow().has_active_io());
                            if buffer_completion {
                                let limit = Instant::now() + Duration::from_secs(2);
                                loop {
                                    let remaining = limit.saturating_duration_since(Instant::now());
                                    assert!(!remaining.is_zero(), "no IOCP completion");
                                    if reactor.io_manager.borrow_mut().wait_for_io(Some(remaining))
                                        == WaitResult::IoCompleted
                                    {
                                        break;
                                    }
                                }
                            }
                            let next = || {
                                reactor
                                    .io_futures_with_timeout
                                    .borrow()
                                    .next_wait(Instant::now, || end)
                            };
                            assert_eq!(next(), Some(Duration::ZERO));
                            reactor.cancel_expired_io(Instant::now, || end);
                            assert_eq!(next(), None);
                            assert!(reactor.io_manager.borrow().has_active_io());
                            observed.set(stamp).unwrap();
                        });
                    }));
                });
                socket
                    .send_to_with_submission_until_capped(
                        destination,
                        &mut [42],
                        Some(IODeadline::Absolute(end)),
                        Some(cutoff),
                        None,
                        submitted,
                    )
                    .await
            });
            reactor.run();
            assert_eq!(checked.get().unwrap(), receipt.get().unwrap());
            assert!(!reactor.io_manager.borrow().has_active_io());
            match send.unwrap_result() {
                Ok(1) => {
                    let mut data = [0];
                    assert_eq!(receiver.recv(&mut data).unwrap(), 1);
                    assert_eq!(data, [42]);
                }
                Err(error) if !buffer_completion => {
                    assert_eq!(error.kind(), io::ErrorKind::TimedOut)
                }
                other => panic!("unexpected UDP result {other:?}"),
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn terminal_drain_releases_registered_udp_owners_once() {
        use crate::cooperative_io::pooling_io_manager::PoolingIOManagerCreateOptions;
        use crate::cooperative_io::udp_socket::UdpSocket;
        use std::sync::OnceLock;

        for reactor in [
            Reactor::new(),
            Reactor::try_new_with_io_manager(PoolingIOManagerCreateOptions::new()).unwrap(),
        ] {
            let receiver = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let destination = receiver.local_addr().unwrap();
            let receipt = Arc::new(OnceLock::new());
            let owner = Arc::new(());
            let read_owner = Arc::clone(&owner);
            let _read = reactor.spawn(async move {
                let mut socket = UdpSocket::bind("127.0.0.1:0".parse().unwrap())
                    .await
                    .unwrap();
                let _ = socket.recv_from(&mut [0]).await;
                drop(read_owner);
                panic!("terminal drain resumed the pending receive");
            });
            let send_owner = Arc::clone(&owner);
            let submitted = Arc::clone(&receipt);
            let _send = reactor.spawn(async move {
                let mut socket = UdpSocket::bind("127.0.0.1:0".parse().unwrap())
                    .await
                    .unwrap();
                let receipt_at_drain = Arc::clone(&submitted);
                // The external task runs after registration and before the next
                // normal completion delivery, even if Winsock sends immediately.
                Reactor::with_local(|reactor| {
                    drop(reactor.spawn_external(async move {
                        Reactor::with_local(|reactor| {
                            assert!(receipt_at_drain.get().is_some());
                            reactor.request_terminal_shutdown();
                        });
                    }));
                });
                let _ = socket
                    .send_to_with_submission(destination, &mut [1], &None, None, submitted)
                    .await;
                drop(send_owner);
                panic!("terminal drain resumed the send");
            });
            reactor.run();
            assert!(receipt.get().is_some());
            assert!(!reactor.io_manager.borrow().has_active_io());
            assert_eq!(reactor.parked_futures.borrow().len(), 2);
            assert_eq!(Arc::strong_count(&owner), 3);
            assert!(reactor.drain_terminated_futures().is_none());
            assert!(reactor.drain_terminated_futures().is_none());
            assert_eq!(Arc::strong_count(&owner), 1);
        }
    }

    #[test]
    fn poll_then_drop_wait_one_clears_its_borrowed_schedule_reason() {
        let reactor = Reactor::new();
        let (waiter, _signaler) = reactor.create_wait_one();
        let task = reactor.spawn_with_result(async move {
            let mut waiter = Some(Box::pin(waiter));
            future::poll_fn(move |context| {
                if let Some(mut waiter) = waiter.take() {
                    assert!(waiter.as_mut().poll(context).is_pending());
                    drop(waiter);
                    Reactor::with_local(|reactor| {
                        assert!(matches!(
                            reactor.schedule_reason.get(),
                            ScheduleReason::Pending
                        ));
                        // Model a select-style combinator whose surviving branch
                        // remains runnable after dropping the pending waiter.
                        reactor.set_schedule_reason(ScheduleReason::Yield);
                    });
                    Poll::Pending
                } else {
                    Poll::Ready(())
                }
            })
            .await;
        });

        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn poll_then_drop_direct_event_wait_guard_clears_its_schedule_reason() {
        let reactor = Reactor::new();
        let event = EventFuture::new(&reactor);
        let task = reactor.spawn_with_result(async move {
            let mut wait = Some(Box::pin(event.cooperative_wait()));
            future::poll_fn(move |context| {
                if let Some(mut wait) = wait.take() {
                    assert!(wait.as_mut().poll(context).is_pending());
                    drop(wait);
                    Reactor::with_local(|reactor| {
                        assert!(matches!(
                            reactor.schedule_reason.get(),
                            ScheduleReason::Pending
                        ));
                        // Model a select-style combinator whose surviving branch
                        // remains runnable after dropping the pending event wait.
                        reactor.set_schedule_reason(ScheduleReason::Yield);
                    });
                    Poll::Pending
                } else {
                    Poll::Ready(())
                }
            })
            .await;
        });

        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn dropping_event_future_clears_a_matching_nonzero_wait_key() {
        let reactor = Reactor::new();
        let event = reactor.create_event();
        let event_future_ptr = ptr::from_ref(&*event);
        reactor.set_schedule_reason(ScheduleReason::EventWait {
            event_future_ptr,
            wait_key: 7,
        });

        reactor.clear_event_schedule_reason_for_future(event_future_ptr);

        assert!(matches!(
            reactor.schedule_reason.get(),
            ScheduleReason::Pending
        ));
    }

    #[test]
    fn poll_then_drop_io_wait_clears_its_borrowed_schedule_reason() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut io_wait = Some(Box::pin(IOOperationFuture::new_for_test(&None)));
            future::poll_fn(move |context| {
                if let Some(mut io_wait) = io_wait.take() {
                    assert!(io_wait.as_mut().poll(context).is_pending());
                    drop(io_wait);
                    Reactor::with_local(|reactor| {
                        assert!(matches!(
                            reactor.schedule_reason.get(),
                            ScheduleReason::Pending
                        ));
                        // Model a select-style combinator whose surviving branch
                        // remains runnable after dropping the pending I/O waiter.
                        reactor.set_schedule_reason(ScheduleReason::Yield);
                    });
                    Poll::Pending
                } else {
                    Poll::Ready(())
                }
            })
            .await;
        });

        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn poll_then_drop_delayed_wait_clears_its_schedule_reason() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut delay = Some(Box::pin(cooperative_sleep(Duration::from_secs(30))));
            future::poll_fn(move |context| {
                if let Some(mut delay) = delay.take() {
                    assert!(delay.as_mut().poll(context).is_pending());
                    drop(delay);
                    Reactor::with_local(|reactor| {
                        assert!(matches!(
                            reactor.schedule_reason.get(),
                            ScheduleReason::Pending
                        ));
                        reactor.set_schedule_reason(ScheduleReason::Yield);
                    });
                    Poll::Pending
                } else {
                    Poll::Ready(())
                }
            })
            .await;
        });

        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn dropping_last_polled_branch_without_republishing_survivor_cancels_task() {
        let reactor = Reactor::new();
        let (doomed, _signaler) = reactor.create_wait_one();
        let completion = reactor.spawn_external(async move {
            let mut survivor = Box::pin(cooperative_yield());
            let mut doomed = Some(Box::pin(doomed));

            future::poll_fn(|context| {
                assert!(survivor.as_mut().poll(context).is_pending());
                let mut doomed = doomed
                    .take()
                    .expect("the deliberately doomed branch is polled once");
                assert!(doomed.as_mut().poll(context).is_pending());
                drop(doomed);

                // The doomed branch was polled last and therefore owned the
                // single pointer-bearing schedule reason. A select-style
                // combinator must repoll its survivor before returning Pending;
                // this deliberately omits that step to pin fail-closed teardown.
                Poll::<()>::Pending
            })
            .await;
        });

        reactor.run();
        let cancellation = catch_unwind(AssertUnwindSafe(|| completion.unwrap_result()))
            .expect_err("a survivor without a republished reason must be cancelled");
        assert_eq!(
            panic_payload_message(cancellation.as_ref()),
            "external reactor work was dropped before completion"
        );
    }

    #[test]
    fn concurrently_polled_starfish_waits_cancel_instead_of_losing_one_registration() {
        let reactor = Reactor::new();
        let first = reactor.create_event();
        let second = reactor.create_event();
        let completion = reactor.spawn(async move {
            let mut first = Box::pin(first.cooperative_wait());
            let mut second = Box::pin(second.cooperative_wait());

            future::poll_fn(move |context| {
                assert!(first.as_mut().poll(context).is_pending());
                assert!(second.as_mut().poll(context).is_pending());
                Reactor::with_local(|reactor| {
                    assert!(matches!(
                        reactor.schedule_reason.get(),
                        ScheduleReason::ConflictingWaits(..)
                    ));
                });
                Poll::<()>::Pending
            })
            .await;
        });

        reactor.run();
        assert!(reactor.pending_without_reason_reported.get());
        completion.unwrap_result();
    }

    #[test]
    fn dropping_one_conflicting_wait_and_repolling_the_survivor_recovers() {
        let reactor = Reactor::new();
        let first = reactor.create_event();
        let first_signaler = first.clone();
        let second = reactor.create_event();
        let completion = reactor.spawn_with_result(async move {
            let mut first = Box::pin(first.cooperative_wait());
            let mut second = Some(Box::pin(second.cooperative_wait()));

            future::poll_fn(move |context| {
                if let Some(mut second) = second.take() {
                    assert!(first.as_mut().poll(context).is_pending());
                    assert!(second.as_mut().poll(context).is_pending());
                    Reactor::with_local(|reactor| {
                        assert!(matches!(
                            reactor.schedule_reason.get(),
                            ScheduleReason::ConflictingWaits(..)
                        ));
                    });

                    drop(second);
                    Reactor::with_local(|reactor| {
                        assert!(matches!(
                            reactor.schedule_reason.get(),
                            ScheduleReason::Pending
                        ));
                    });
                    assert!(first.as_mut().poll(context).is_pending());
                    Poll::Pending
                } else {
                    first.as_mut().poll(context)
                }
            })
            .await;
        });
        let _signaler = reactor.spawn(async move {
            first_signaler.signal();
        });

        reactor.run();
        completion.unwrap_result();
    }

    #[test]
    fn dropping_unpolled_same_event_guard_preserves_an_existing_conflict() {
        let reactor = Reactor::new();
        let shared = reactor.create_event();
        let other = reactor.create_event();
        let completion = reactor.spawn_with_result(async move {
            let mut participating = Box::pin(shared.cooperative_wait());
            let mut unrelated = Some(Box::pin(shared.cooperative_wait()));
            let mut other = Box::pin(other.cooperative_wait());

            future::poll_fn(move |context| {
                assert!(participating.as_mut().poll(context).is_pending());
                assert!(other.as_mut().poll(context).is_pending());
                Reactor::with_local(|reactor| {
                    assert!(matches!(
                        reactor.schedule_reason.get(),
                        ScheduleReason::ConflictingWaits(..)
                    ));
                });

                drop(unrelated.take());
                Reactor::with_local(|reactor| {
                    assert!(matches!(
                        reactor.schedule_reason.get(),
                        ScheduleReason::ConflictingWaits(..)
                    ));
                });
                Poll::Ready(())
            })
            .await;
        });

        reactor.run();
        completion.unwrap_result();
    }

    #[test]
    fn an_ignored_third_registration_keeps_the_conflict_fail_closed() {
        let reactor = Reactor::new();
        let shared = reactor.create_event();
        let other = reactor.create_event();
        let completion = reactor.spawn_with_result(async move {
            let mut participating = Some(Box::pin(shared.cooperative_wait()));
            let mut ignored = Some(Box::pin(shared.cooperative_wait()));
            let mut other = Box::pin(other.cooperative_wait());

            future::poll_fn(move |context| {
                assert!(
                    participating
                        .as_mut()
                        .unwrap()
                        .as_mut()
                        .poll(context)
                        .is_pending()
                );
                assert!(other.as_mut().poll(context).is_pending());
                assert!(
                    ignored
                        .as_mut()
                        .unwrap()
                        .as_mut()
                        .poll(context)
                        .is_pending()
                );
                Reactor::with_local(|reactor| {
                    assert!(matches!(
                        reactor.schedule_reason.get(),
                        ScheduleReason::ConflictingWaits(_, _, true)
                    ));
                });

                drop(ignored.take());
                drop(participating.take());
                Reactor::with_local(|reactor| {
                    assert!(matches!(
                        reactor.schedule_reason.get(),
                        ScheduleReason::ConflictingWaits(_, _, true)
                    ));
                });
                Poll::Ready(())
            })
            .await;
        });

        reactor.run();
        completion.unwrap_result();
    }

    #[test]
    fn yielding_cannot_clear_a_conflicting_wait_latch() {
        let reactor = Reactor::new();
        let first = reactor.create_event();
        let second = reactor.create_event();
        let completion = reactor.spawn(async move {
            let mut first = Box::pin(first.cooperative_wait());
            let mut second = Box::pin(second.cooperative_wait());
            let mut yield_now = Box::pin(cooperative_yield());

            future::poll_fn(move |context| {
                assert!(first.as_mut().poll(context).is_pending());
                assert!(second.as_mut().poll(context).is_pending());
                assert!(yield_now.as_mut().poll(context).is_pending());
                Reactor::with_local(|reactor| {
                    assert!(matches!(
                        reactor.schedule_reason.get(),
                        ScheduleReason::ConflictingWaits(..)
                    ));
                });
                Poll::<()>::Pending
            })
            .await;
        });

        reactor.run();
        assert!(reactor.pending_without_reason_reported.get());
        completion.unwrap_result();
    }

    #[test]
    fn yield_supersedes_a_retained_pointer_bearing_wait() {
        let reactor = Reactor::new();
        let (mut waiter, _signaler) = reactor.create_wait_one();
        let completion = reactor.spawn_with_result(async move {
            let mut wait = Box::pin(waiter.cooperative_wait());
            future::poll_fn(|context| {
                assert!(wait.as_mut().poll(context).is_pending());
                Poll::Ready(())
            })
            .await;

            // The retained waiter is still pending, but its parent has moved
            // past it. Yield is the later, authoritative publication.
            cooperative_yield().await;
            drop(wait);
        });

        reactor.run();
        completion.unwrap_result();
        assert!(reactor.parked_futures.borrow().is_empty());
    }

    #[test]
    fn pending_without_a_schedule_reason_is_cancelled_as_runtime_dropped() {
        let reactor = Reactor::new();
        let completion = reactor.spawn_external(future::pending::<()>());

        reactor.run();

        assert!(reactor.pending_without_reason_reported.get());

        let cancellation = catch_unwind(AssertUnwindSafe(|| completion.unwrap_result()))
            .expect_err("a task with no scheduling reason must be cancelled");
        assert_eq!(
            panic_payload_message(cancellation.as_ref()),
            "external reactor work was dropped before completion"
        );
    }

    #[test]
    fn pending_without_a_schedule_reason_contains_destructor_panics() {
        struct PendingDropPanic;

        impl Future for PendingDropPanic {
            type Output = ();

            fn poll(
                self: std::pin::Pin<&mut Self>,
                _context: &mut Context<'_>,
            ) -> Poll<Self::Output> {
                Poll::Pending
            }
        }

        impl Drop for PendingDropPanic {
            fn drop(&mut self) {
                panic!("pending future destructor panic");
            }
        }

        let reactor = Reactor::new();
        let _completion = reactor.spawn(PendingDropPanic);

        assert!(catch_unwind(AssertUnwindSafe(|| reactor.run())).is_ok());
        assert!(reactor.pending_without_reason_reported.get());
    }

    struct TerminalIOManager {
        runtime: Option<FutureRuntime>,
        waker_dropped: Arc<AtomicBool>,
    }

    struct UnpublishedHeadIOManager {
        release_publisher: Option<Arc<AtomicBool>>,
        publication_complete: mpsc::Receiver<()>,
        observed_waits: Arc<std::sync::Mutex<Vec<Option<Duration>>>>,
        waker_dropped: Arc<AtomicBool>,
    }

    impl IOManager for TerminalIOManager {
        fn has_active_io(&self) -> bool {
            self.runtime.is_some()
        }

        fn completed_io(&mut self) -> Option<(FutureRuntime, *const IOOperationFuture)> {
            None
        }

        fn register_io_wait(&mut self, _: *const IOOperationFuture) -> Result<(), io::Error> {
            Ok(())
        }

        fn cancel_io_wait(&mut self, _: *const IOOperationFuture) -> Result<(), io::Error> {
            Ok(())
        }

        fn drain_terminated_io(&mut self, deadline: Instant) -> Vec<FutureRuntime> {
            if deadline <= Instant::now() {
                return Vec::new();
            }
            self.runtime.take().into_iter().collect()
        }

        fn waker(&self) -> Arc<dyn IOWaker> {
            Arc::new(TestWaker {
                dropped: Arc::clone(&self.waker_dropped),
            })
        }

        fn as_any(&mut self) -> &mut dyn std::any::Any {
            self
        }
    }

    impl IOManager for UnpublishedHeadIOManager {
        fn has_active_io(&self) -> bool {
            false
        }

        fn completed_io(&mut self) -> Option<(FutureRuntime, *const IOOperationFuture)> {
            None
        }

        fn register_io_wait(&mut self, _: *const IOOperationFuture) -> Result<(), io::Error> {
            Ok(())
        }

        fn cancel_io_wait(&mut self, _: *const IOOperationFuture) -> Result<(), io::Error> {
            Ok(())
        }

        fn wait_for_io(&mut self, timeout: Option<Duration>) -> WaitResult {
            self.observed_waits
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(timeout);
            if let Some(release_publisher) = self.release_publisher.take() {
                release_publisher.store(true, Ordering::Release);
                self.publication_complete
                    .recv_timeout(Duration::from_secs(1))
                    .expect("publisher must finish after the bounded wait releases it");
            }
            WaitResult::Woken
        }

        fn waker(&self) -> Arc<dyn IOWaker> {
            Arc::new(TestWaker {
                dropped: Arc::clone(&self.waker_dropped),
            })
        }

        fn as_any(&mut self) -> &mut dyn std::any::Any {
            self
        }
    }

    impl IOWaker for TestWaker {
        fn wake(&self) {}
    }

    impl Drop for TestWaker {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::Release);
        }
    }

    struct ReentrantDrop {
        remote: Arc<ReactorRemote>,
        rejected: Arc<AtomicBool>,
    }

    impl Drop for ReentrantDrop {
        fn drop(&mut self) {
            let result = self
                .remote
                .try_enqueue_remote_message(RemoteMessage::Spawn(Box::new(|| -> FutureRuntime {
                    panic!("a terminal reactor must reject destructor re-entry")
                })));
            self.rejected.store(result.is_err(), Ordering::Release);
        }
    }

    struct SignalEventOnDrop(CooperativeEventFuture);

    impl Drop for SignalEventOnDrop {
        fn drop(&mut self) {
            self.0.signal();
        }
    }

    fn assert_external_cancelled(completion: impl Future<Output = ()>) {
        let cancellation = catch_unwind(AssertUnwindSafe(|| completion.unwrap_result()))
            .expect_err("terminal shutdown must cancel external work");
        assert_eq!(
            panic_payload_message(cancellation.as_ref()),
            "external reactor work was cancelled during shutdown"
        );
    }

    #[test]
    fn unpublished_remote_head_uses_bounded_wait_then_dispatches() {
        let release_publisher = Arc::new(AtomicBool::new(false));
        let (publication_complete, wait_for_publication) = mpsc::channel();
        let claimed = Arc::new(AtomicBool::new(false));
        let observed_waits = Arc::new(std::sync::Mutex::new(Vec::new()));
        let executed = Arc::new(AtomicBool::new(false));
        let waker_dropped = Arc::new(AtomicBool::new(false));
        let reactor = Reactor::with_io_manager(IOManagerHolder {
            io_manager: Box::new(UnpublishedHeadIOManager {
                release_publisher: Some(Arc::clone(&release_publisher)),
                publication_complete: wait_for_publication,
                observed_waits: Arc::clone(&observed_waits),
                waker_dropped: Arc::clone(&waker_dropped),
            }),
        });

        let remote = reactor.remote();
        let executed_by_remote = Arc::clone(&executed);
        let completed_event = Arc::new(CountdownEvent::new(1));
        let (_completion_waiter, completion_signaler) =
            CompletionSignaler::external_preemptive(completed_event);
        let publisher_claimed = Arc::clone(&claimed);
        let publisher_release = Arc::clone(&release_publisher);
        let publisher = std::thread::spawn(move || {
            let mut after_claim = || {
                publisher_claimed.store(true, Ordering::Release);
                while !publisher_release.load(Ordering::Acquire) {
                    std::thread::yield_now();
                }
            };
            remote.enqueue_remote_message_after_claim(
                RemoteMessage::Spawn(Box::new(move || -> FutureRuntime {
                    Box::pin(FutureRuntimeImpl::new(
                        async move {
                            executed_by_remote.store(true, Ordering::Release);
                        },
                        completion_signaler,
                    ))
                })),
                &mut after_claim,
            );
            publication_complete
                .send(())
                .expect("reactor wait must remain active until publication completes");
        });

        let deadline = Instant::now() + Duration::from_secs(1);
        while !claimed.load(Ordering::Acquire) {
            assert!(
                Instant::now() < deadline,
                "producer must pause after claiming the FIFO head"
            );
            std::thread::yield_now();
        }
        reactor.run();
        publisher.join().expect("publisher must not panic");

        assert!(executed.load(Ordering::Acquire));
        assert_eq!(
            *observed_waits
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
            vec![Some(MPSC_UNAVAILABLE_RECHECK)]
        );
    }

    #[test]
    fn terminal_shutdown_waits_for_publishers_then_rejects_new_work() {
        let waker_dropped = Arc::new(AtomicBool::new(false));
        let (remote_messages, _consumer) = segmented_mpsc::channel();
        let remote = Arc::new(ReactorRemote::new(
            Arc::new(TestWaker {
                dropped: Arc::clone(&waker_dropped),
            }),
            remote_messages,
        ));
        let permit = remote.begin_external_enqueue();
        let terminal_remote = Arc::clone(&remote);
        let (terminated, wait_for_termination) = mpsc::channel();

        let terminator = std::thread::spawn(move || {
            terminal_remote.stop_accepting_external_futures();
            terminated.send(()).unwrap();
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        while remote.enqueue_state.load(Ordering::Acquire) & REMOTE_CLOSED == 0 {
            assert!(
                Instant::now() < deadline,
                "terminal shutdown did not publish the closed state"
            );
            std::thread::yield_now();
        }
        assert!(
            wait_for_termination.try_recv().is_err(),
            "terminal shutdown must wait for an in-progress publisher"
        );

        drop(permit);
        wait_for_termination
            .recv_timeout(Duration::from_secs(5))
            .expect("terminal shutdown did not resume after the publisher exited");
        terminator.join().unwrap();

        assert!(
            waker_dropped.load(Ordering::Acquire),
            "terminal shutdown must release the OS wake handle"
        );
        assert!(
            catch_unwind(AssertUnwindSafe(|| remote.begin_external_enqueue())).is_err(),
            "new work must fail after terminal shutdown"
        );
    }

    #[test]
    fn standalone_reactor_drop_closes_remote_and_drains_work() {
        let runtime_dropped = Arc::new(AtomicBool::new(false));
        let waker_dropped = Arc::new(AtomicBool::new(false));
        let reactor = Reactor::with_io_manager(IOManagerHolder {
            io_manager: Box::new(TerminalIOManager {
                runtime: None,
                waker_dropped: Arc::clone(&waker_dropped),
            }),
        });
        let retained_event = reactor.create_event();
        let drop_probe = TestWaker {
            dropped: Arc::clone(&runtime_dropped),
        };
        let completion = reactor.spawn(async move {
            let _drop_probe = drop_probe;
            future::pending::<()>().await;
        });
        let remote = reactor.remote();

        drop(reactor);
        drop(completion);

        assert!(runtime_dropped.load(Ordering::Acquire));
        assert!(
            waker_dropped.load(Ordering::Acquire),
            "standalone drop must release the OS wake handle even while synchronization state retains the remote"
        );
        assert!(
            catch_unwind(AssertUnwindSafe(|| remote.begin_external_enqueue())).is_err(),
            "standalone drop must close remote publication"
        );
        retained_event.signal();
    }

    #[test]
    fn terminal_drain_cancels_waiters_and_rejects_destructor_reentry() {
        let reactor = Reactor::new();
        let rejected = Arc::new(AtomicBool::new(false));
        let guard = ReentrantDrop {
            remote: reactor.remote(),
            rejected: Arc::clone(&rejected),
        };
        let completion = reactor.spawn_external(async move {
            let _guard = guard;
            future::pending::<()>().await;
        });

        reactor.stop_accepting_external_futures();
        assert!(
            reactor.drain_terminated_futures().is_none(),
            "terminal cancellation must not turn destructor re-entry into a cleanup panic"
        );
        assert!(rejected.load(Ordering::Acquire));

        let payload = catch_unwind(AssertUnwindSafe(|| completion.unwrap_result()))
            .expect_err("cancelled external work must fail its waiter");
        let message = payload
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
            .unwrap_or("non-string panic payload");
        assert!(message.contains("external reactor work was cancelled during shutdown"));
    }

    #[test]
    fn run_rejects_reentrant_scheduler_entry() {
        let reactor = Reactor::new();
        let _completion = reactor.spawn(async {
            Reactor::with_local(Reactor::run);
        });

        let payload = catch_unwind(AssertUnwindSafe(|| reactor.run()))
            .expect_err("a task must not recursively drive its reactor");
        assert_eq!(
            panic_payload_message(payload.as_ref()),
            "Reactor::run cannot be called re-entrantly"
        );
        let missing_tls = catch_unwind(AssertUnwindSafe(|| Reactor::with_local(|_| ())));
        assert!(missing_tls.is_err(), "unwinding must restore Reactor TLS");
    }

    #[test]
    fn with_local_rejects_execution_without_reactor_tls() {
        let payload = catch_unwind(AssertUnwindSafe(|| Reactor::with_local(|_| ())))
            .expect_err("cooperative execution without Reactor TLS must panic");
        assert_eq!(
            panic_payload_message(payload.as_ref()),
            "cooperative code executed without an active Reactor"
        );
    }

    #[test]
    fn panicking_external_task_cancels_its_preemptive_waiter() {
        let reactor = Reactor::new();
        let completion = reactor.spawn_external(async {
            panic!("external task panic");
        });

        let payload = catch_unwind(AssertUnwindSafe(|| reactor.run()))
            .expect_err("the reactor must surface the task panic");
        assert_eq!(
            panic_payload_message(payload.as_ref()),
            "external task panic"
        );

        let cancellation = catch_unwind(AssertUnwindSafe(|| completion.unwrap_result()))
            .expect_err("the external completion waiter must be cancelled");
        assert_eq!(
            panic_payload_message(cancellation.as_ref()),
            "external reactor task panicked"
        );
    }

    #[test]
    fn terminal_drain_cancels_materialized_wait_one_waiter() {
        let reactor = Reactor::new();
        let (mut waiter, _signaler) = reactor.create_wait_one();
        let completion = reactor.spawn_external(async move {
            waiter.cooperative_wait().await;
        });

        reactor.set_is_in_shutdown_flag(true);
        reactor.run();
        assert_eq!(
            reactor.parked_futures.borrow().len(),
            1,
            "the external runtime must be owner-parked before terminal drain"
        );

        reactor.stop_accepting_external_futures();
        assert!(reactor.drain_terminated_futures().is_none());
        assert!(reactor.parked_futures.borrow().is_empty());

        let cancellation = catch_unwind(AssertUnwindSafe(|| completion.unwrap_result()))
            .expect_err("terminal drain must release the external completion waiter");
        assert_eq!(
            panic_payload_message(cancellation.as_ref()),
            "external reactor work was cancelled during shutdown"
        );
    }

    #[test]
    fn live_wait_one_deadline_does_not_pin_reactor_shutdown() {
        let reactor = Reactor::new();
        let (mut waiter, _signaler) = reactor.create_wait_one();
        let deadline = Instant::now() + Duration::from_secs(30);
        let completion = reactor.spawn_external(async move {
            waiter.cooperative_wait_before(deadline).await;
        });

        reactor.request_terminal_shutdown();
        reactor.run();

        assert!(
            Instant::now() < deadline,
            "shutdown must not wait for a live wait-one deadline"
        );
        assert_eq!(reactor.parked_futures.borrow().len(), 1);
        assert_eq!(reactor.wait_one_deadlines.borrow().len(), 1);

        reactor.stop_accepting_external_futures();
        assert!(reactor.drain_terminated_futures().is_none());
        assert!(reactor.parked_futures.borrow().is_empty());
        assert!(reactor.wait_one_deadlines.borrow().is_empty());

        let cancellation = catch_unwind(AssertUnwindSafe(|| completion.unwrap_result()))
            .expect_err("terminal drain must cancel the timed waiter");
        assert_eq!(
            panic_payload_message(cancellation.as_ref()),
            "external reactor work was cancelled during shutdown"
        );
    }

    #[test]
    fn due_wait_one_deadline_preempts_sustained_remote_work() {
        let reactor = Reactor::new();
        let remote = Arc::clone(&reactor.remote);
        let (mut waiter, _signaler) = reactor.create_wait_one();
        let deadline = Instant::now() + Duration::from_millis(10);
        let remote_tasks_completed = Arc::new(AtomicUsize::new(0));
        let completed_before_deadline = Arc::new(AtomicUsize::new(usize::MAX));
        let observed_completion = Arc::clone(&completed_before_deadline);

        let completion = reactor.spawn_external(async move {
            for _ in 0..64 {
                let remote_tasks_completed = Arc::clone(&remote_tasks_completed);
                std::mem::drop(remote.spawn_external(async move {
                    std::thread::sleep(Duration::from_millis(2));
                    remote_tasks_completed.fetch_add(1, Ordering::SeqCst);
                }));
            }

            assert!(!waiter.cooperative_wait_before(deadline).await);
            observed_completion.store(
                remote_tasks_completed.load(Ordering::SeqCst),
                Ordering::SeqCst,
            );
        });

        reactor.run();
        completion.unwrap_result();

        let completed_before_deadline = completed_before_deadline.load(Ordering::SeqCst);
        assert!(
            completed_before_deadline < 64,
            "due wait-one deadline was starved until the entire remote backlog drained"
        );
    }

    #[test]
    fn due_wait_one_deadline_resets_the_external_priority_streak() {
        let reactor = Reactor::new();
        let deadline = Instant::now() + Duration::from_millis(5);
        let (mut waiter, _signaler) = reactor.create_wait_one();
        let completion = reactor.spawn_with_result(async move {
            assert!(!waiter.cooperative_wait_before(deadline).await);
        });
        let set_streak = reactor.spawn_with_result(async move {
            cooperative_yield().await;
            Reactor::with_local(|reactor| {
                reactor.external_streak.set(EXTERNAL_PRIORITY_STREAK);
            });
        });

        reactor.run();

        completion.unwrap_result();
        set_streak.unwrap_result();
        assert_eq!(reactor.external_streak.get(), 0);
    }

    #[test]
    fn live_delayed_future_does_not_pin_reactor_shutdown() {
        let reactor = Reactor::new();
        let deadline = Instant::now() + Duration::from_secs(30);
        let completion = reactor.spawn_external(async move {
            cooperative_sleep(Duration::from_secs(30)).await;
        });

        reactor.request_terminal_shutdown();
        reactor.run();

        assert!(
            Instant::now() < deadline,
            "terminal shutdown must not wait for a live delayed future"
        );
        assert_eq!(reactor.delayed_futures.borrow().len(), 1);

        reactor.stop_accepting_external_futures();
        assert!(reactor.drain_terminated_futures().is_none());
        assert!(reactor.delayed_futures.borrow().is_empty());

        let cancellation = catch_unwind(AssertUnwindSafe(|| completion.unwrap_result()))
            .expect_err("terminal drain must cancel the delayed future");
        assert_eq!(
            panic_payload_message(cancellation.as_ref()),
            "external reactor work was cancelled during shutdown"
        );
    }

    #[test]
    fn interruptible_sleep_until_resolves_on_first_poll_for_expiry_and_shutdown() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async {
            let now = Instant::now();
            let mut cx = Context::from_waker(std::task::Waker::noop());
            let mut elapsed = std::pin::pin!(cooperative_sleep_until_interruptible(now));
            assert_eq!(elapsed.as_mut().poll(&mut cx), Poll::Ready(true));

            let mut sleep = std::pin::pin!(cooperative_sleep_until_interruptible(
                now + Duration::from_secs(60)
            ));
            Reactor::with_local(Reactor::request_terminal_shutdown);
            assert_eq!(sleep.as_mut().poll(&mut cx), Poll::Ready(false));
        });
        reactor.run();
        task.unwrap_result();
        assert!(reactor.delayed_futures.borrow().is_empty());
    }

    #[test]
    fn terminal_shutdown_reactivates_an_interruptible_delay() {
        let reactor = Reactor::new();
        let delayed = reactor.spawn_with_result(async move {
            assert!(
                !cooperative_sleep_interruptible(Duration::MAX).await,
                "terminal shutdown must interrupt the opted-in delay"
            );
        });
        let shutdown = reactor.spawn_with_result(async move {
            super::cooperative_yield().await;
            Reactor::with_local(Reactor::request_terminal_shutdown);
        });

        reactor.run();

        delayed.unwrap_result();
        shutdown.unwrap_result();
        assert!(reactor.delayed_futures.borrow().is_empty());
    }

    #[test]
    fn terminal_shutdown_between_interruptible_delay_poll_and_park_is_observed() {
        let reactor = Reactor::new();
        let delayed = reactor.spawn_with_result(async move {
            let mut delay = Box::pin(cooperative_sleep_interruptible(Duration::from_secs(30)));
            let mut requested_shutdown = false;
            let completed = future::poll_fn(move |context| match delay.as_mut().poll(context) {
                Poll::Pending if !requested_shutdown => {
                    requested_shutdown = true;
                    Reactor::with_local(Reactor::request_terminal_shutdown);
                    Poll::Pending
                }
                outcome => outcome,
            })
            .await;

            assert!(
                !completed,
                "a shutdown published after delay polling but before parking must interrupt it"
            );
        });

        reactor.run();

        delayed.unwrap_result();
        assert!(reactor.delayed_futures.borrow().is_empty());
    }

    #[test]
    fn terminal_shutdown_cannot_be_cleared_by_the_run_until_idle_flag() {
        let reactor = Reactor::new();

        reactor.request_terminal_shutdown();
        reactor.set_is_in_shutdown_flag(false);

        assert!(reactor.remote.terminal_shutdown_requested());
        assert!(reactor.remote.is_in_shutdown());
    }

    #[test]
    fn run_until_idle_mode_keeps_a_live_wait_one_deadline() {
        let reactor = Reactor::new();
        reactor.set_is_in_shutdown_flag(false);
        let deadline = Instant::now() + Duration::from_millis(5);
        let (mut waiter, _signaler) = reactor.create_wait_one();
        let completion = reactor
            .spawn_with_result(async move { waiter.cooperative_wait_before(deadline).await });

        reactor.set_is_in_shutdown_flag(true);
        reactor.run();

        assert!(!completion.unwrap_result());
    }

    #[test]
    fn clearing_wait_one_deadlines_clears_the_shared_scheduled_marker() {
        let reactor = Reactor::new();
        let (waiter, _signaler) = reactor.create_wait_one();
        let parked_id = ParkedFutureId {
            slot: 0,
            generation: 0,
        };
        reactor
            .wait_one_deadlines
            .borrow_mut()
            .push(ScheduledWaitOneDeadline::new(
                Instant::now() + Duration::from_secs(60),
                waiter.deadline_token(parked_id),
            ));
        assert!(waiter.has_scheduled_deadline());
        assert_eq!(reactor.wait_one_deadlines.borrow().len(), 1);

        reactor.wait_one_deadlines.borrow_mut().clear();

        assert!(!waiter.has_scheduled_deadline());
        assert!(reactor.wait_one_deadlines.borrow().is_empty());
        assert_eq!(reactor.wait_one_completions_since_compaction.get(), 0);
    }

    #[test]
    fn untimed_wait_one_activation_does_not_charge_deadline_compaction() {
        let reactor = Reactor::new();
        let (mut waiter, signaler) = reactor.create_wait_one();
        let _waiter = reactor.spawn(async move {
            waiter.cooperative_wait().await;
        });
        let _signaler = reactor.spawn(async move {
            cooperative_yield().await;
            signaler.signal();
        });

        reactor.set_is_in_shutdown_flag(true);
        reactor.run();

        assert_eq!(reactor.wait_one_completions_since_compaction.get(), 0);
        assert!(reactor.wait_one_deadlines.borrow().is_empty());
    }

    #[test]
    fn completed_wait_one_deadlines_are_compacted_behind_a_live_root() {
        let reactor = Reactor::new();
        let blocker_deadline = Instant::now() + Duration::from_secs(30);
        let later_deadline = Instant::now() + Duration::from_secs(60);

        let (mut blocker, blocker_signaler) = reactor.create_wait_one();
        let _blocker = reactor.spawn(async move {
            let _ = blocker.cooperative_wait_before(blocker_deadline).await;
        });

        let mut signalers = Vec::new();
        for _ in 0..WAIT_ONE_DEADLINE_COMPACTION_BATCH {
            let (mut waiter, signaler) = reactor.create_wait_one();
            signalers.push(signaler);
            let _waiter = reactor.spawn(async move {
                let _ = waiter.cooperative_wait_before(later_deadline).await;
            });
        }
        let _signaler = reactor.spawn(async move {
            for signaler in signalers {
                signaler.signal();
            }
        });

        let retained = Arc::new(AtomicUsize::new(usize::MAX));
        let retained_observer = Arc::clone(&retained);
        let _observer = reactor.spawn(async move {
            for _ in 0..1024 {
                let count =
                    Reactor::with_local(|reactor| reactor.wait_one_deadlines.borrow().len());
                if count == 1 {
                    retained_observer.store(count, Ordering::Release);
                    blocker_signaler.signal();
                    return;
                }
                cooperative_yield().await;
            }
            panic!("completed wait-one deadlines were not compacted");
        });

        reactor.set_is_in_shutdown_flag(true);
        reactor.run();

        assert_eq!(retained.load(Ordering::Acquire), 1);
    }

    #[test]
    fn tokenless_wait_one_deadline_is_compacted_without_losing_live_entries() {
        let reactor = Reactor::new();
        let (waiter, _signaler) = reactor.create_wait_one();
        let parked_id = ParkedFutureId {
            slot: 0,
            generation: 0,
        };
        {
            let _tls = ReactorTlsGuard::install(&reactor);
            assert_eq!(waiter.set_waiting(parked_id, true), ParkOutcome::Parked);
        }
        reactor
            .wait_one_deadlines
            .borrow_mut()
            .push(ScheduledWaitOneDeadline::new(
                Instant::now() + Duration::from_secs(60),
                waiter.deadline_token(parked_id),
            ));
        reactor
            .wait_one_deadlines
            .borrow_mut()
            .push(ScheduledWaitOneDeadline {
                deadline: Instant::now() + Duration::from_secs(120),
                token: None,
            });

        for _ in 0..WAIT_ONE_DEADLINE_COMPACTION_BATCH {
            reactor.note_wait_one_completion();
        }

        assert_eq!(reactor.wait_one_deadlines.borrow().len(), 1);
        assert!(waiter.has_scheduled_deadline());
        reactor.wait_one_deadlines.borrow_mut().clear();
        assert!(!waiter.has_scheduled_deadline());
    }

    #[test]
    fn owner_local_waiter_cancellation_compacts_deadlines_behind_a_live_root() {
        let reactor = Reactor::new();
        let blocker_deadline = Instant::now() + Duration::from_secs(30);
        let later_deadline = Instant::now() + Duration::from_secs(60);
        let waker = create_waker(&reactor);
        let mut context = Context::from_waker(&waker);

        let mut prepare_deadline = |waiter: &mut crate::cooperative_synchronization::wait_one_future::CooperativeWaitOneFuture,
                                    deadline: Instant| {
            let _tls = ReactorTlsGuard::install(&reactor);
            let mut wait = Box::pin(waiter.cooperative_wait_before(deadline));
            assert!(wait.as_mut().poll(&mut context).is_pending());
            drop(wait);
            reactor.schedule_reason.set(ScheduleReason::Pending);
        };

        let (mut blocker, _blocker_signaler) = reactor.create_wait_one();
        prepare_deadline(&mut blocker, blocker_deadline);
        let blocker_id = ParkedFutureId {
            slot: usize::MAX,
            generation: 0,
        };
        {
            let _tls = ReactorTlsGuard::install(&reactor);
            assert_eq!(blocker.set_waiting(blocker_id, true), ParkOutcome::Parked);
        }
        reactor
            .wait_one_deadlines
            .borrow_mut()
            .push(ScheduledWaitOneDeadline::new(
                blocker_deadline,
                blocker.deadline_token(blocker_id),
            ));

        for slot in 0..WAIT_ONE_DEADLINE_COMPACTION_BATCH {
            let (mut waiter, _signaler) = reactor.create_wait_one();
            prepare_deadline(&mut waiter, later_deadline);
            let parked_id = ParkedFutureId {
                slot,
                generation: 0,
            };
            {
                let _tls = ReactorTlsGuard::install(&reactor);
                assert_eq!(waiter.set_waiting(parked_id, true), ParkOutcome::Parked);
            }
            reactor
                .wait_one_deadlines
                .borrow_mut()
                .push(ScheduledWaitOneDeadline::new(
                    later_deadline,
                    waiter.deadline_token(parked_id),
                ));
            let _tls = ReactorTlsGuard::install(&reactor);
            drop(waiter);
        }

        assert_eq!(reactor.wait_one_deadlines.borrow().len(), 1);
        assert_eq!(reactor.wait_one_completions_since_compaction.get(), 0);
        assert!(blocker.has_scheduled_deadline());

        reactor.wait_one_deadlines.borrow_mut().clear();
        drop(blocker);
    }

    #[test]
    fn refused_wait_one_activation_does_not_pin_shutdown() {
        let reactor = Reactor::new();
        let deadline = Instant::now() + Duration::from_secs(30);
        let (mut waiter, signaler) = reactor.create_wait_one();
        let _waiter = reactor.spawn(async move {
            let _ = waiter.cooperative_wait_before(deadline).await;
        });
        let _closer = reactor.spawn(async move {
            Reactor::with_local(|reactor| {
                reactor.stop_accepting_external_futures();
                reactor.request_terminal_shutdown();
            });
            signaler.signal();
        });

        reactor.run();

        assert!(reactor.wait_one_deadlines.borrow().is_empty());
        assert_eq!(reactor.parked_futures.borrow().len(), 1);
        assert!(reactor.drain_terminated_futures().is_none());
        assert!(reactor.parked_futures.borrow().is_empty());
    }

    #[test]
    fn signal_before_parking_records_owner_side_enqueue_refusal() {
        let reactor = Reactor::new();
        let (waiter, signaler) = reactor.create_wait_one();
        let dropped = Arc::new(AtomicBool::new(false));
        let parked_id = reactor.park_future(super::test_support::test_future_runtime(Arc::clone(
            &dropped,
        )));

        signaler.signal();
        reactor.stop_accepting_external_futures();
        reactor.request_terminal_shutdown();
        {
            let _tls = ReactorTlsGuard::install(&reactor);
            assert_eq!(
                waiter.set_waiting(parked_id, true),
                ParkOutcome::AlreadySignaled
            );
        }

        assert!(signaler.activation_was_refused());
        assert!(!waiter.has_scheduled_deadline());
        assert!(reactor.wait_one_deadlines.borrow().is_empty());
        assert_eq!(reactor.parked_futures.borrow().len(), 1);
        assert!(reactor.drain_terminated_futures().is_none());
        assert!(reactor.parked_futures.borrow().is_empty());
        assert!(dropped.load(Ordering::Acquire));
    }

    #[test]
    fn terminal_drain_detaches_parked_table_before_destructors_run() {
        let reactor = Reactor::new();
        let event = reactor.create_event();
        let event_waiter = event.clone();
        let (mut blocker, _blocker_signaler) = reactor.create_wait_one();

        let _destructor_completion = reactor.spawn(async move {
            let _signal_on_drop = SignalEventOnDrop(event);
            blocker.cooperative_wait().await;
        });
        let _event_completion = reactor.spawn(async move {
            event_waiter.cooperative_wait().await;
        });

        reactor.set_is_in_shutdown_flag(true);
        reactor.run();
        assert_eq!(reactor.parked_futures.borrow().len(), 2);

        reactor.stop_accepting_external_futures();
        let _tls = ReactorTlsGuard::install(&reactor);
        assert!(
            reactor.drain_terminated_futures().is_none(),
            "destructor-driven event signaling must not reborrow the parked table"
        );
    }

    #[test]
    fn panic_shutdown_cancels_active_and_delayed_siblings() {
        let reactor = Reactor::new();
        let active_completion = reactor.spawn_external(async {
            loop {
                super::cooperative_yield().await;
            }
        });
        let delayed_completion = reactor.spawn_external(async {
            cooperative_sleep(Duration::from_secs(60)).await;
        });
        let _panicking_completion = reactor.spawn_external(async {
            panic!("terminate sibling work");
        });

        let payload = catch_unwind(AssertUnwindSafe(|| reactor.run()))
            .expect_err("the reactor must surface the task panic");
        assert_eq!(
            panic_payload_message(payload.as_ref()),
            "terminate sibling work"
        );

        reactor.stop_accepting_external_futures();
        assert!(reactor.drain_terminated_futures().is_none());
        assert_external_cancelled(active_completion);
        assert_external_cancelled(delayed_completion);
    }

    #[test]
    fn stalled_io_panics_at_the_original_terminal_deadline() {
        let dropped = Arc::new(AtomicBool::new(false));
        let reactor = Reactor::with_io_manager(IOManagerHolder {
            io_manager: Box::new(TerminalIOManager {
                runtime: Some(super::test_support::test_future_runtime(dropped.clone())),
                waker_dropped: Arc::new(AtomicBool::new(false)),
            }),
        });
        let expired = Instant::now();
        reactor.remote.terminal_io_deadline.set(expired).unwrap();
        reactor.request_terminal_shutdown();
        reactor.request_terminal_shutdown();
        let error = catch_unwind(AssertUnwindSafe(|| reactor.run())).unwrap_err();
        assert_eq!(
            panic_payload_message(error.as_ref()),
            "reactor shutdown timed out after 30 seconds with I/O still outstanding"
        );
        assert_eq!(reactor.remote.terminal_io_deadline.get(), Some(&expired));
        assert!(reactor.io_manager.borrow().has_active_io());
        assert!(!dropped.load(Ordering::Acquire));
        // A subsequent teardown still sweeps other tasks without a second timeout.
        assert!(reactor.drain_terminated_futures().is_none());
        assert!(!dropped.load(Ordering::Acquire));
    }

    #[test]
    fn terminal_drain_cancels_backend_owned_io_runtime() {
        let completed_event = Arc::new(CountdownEvent::new(1));
        let (completion, signaler) = CompletionSignaler::external_preemptive(completed_event);
        let runtime = Box::pin(FutureRuntimeImpl::new(future::pending(), signaler));
        let reactor = Reactor::with_io_manager(IOManagerHolder {
            io_manager: Box::new(TerminalIOManager {
                runtime: Some(runtime),
                waker_dropped: Arc::new(AtomicBool::new(false)),
            }),
        });

        reactor.stop_accepting_external_futures();
        assert!(reactor.drain_terminated_futures().is_none());

        let cancellation = catch_unwind(AssertUnwindSafe(|| completion.wait().unwrap_result()))
            .expect_err("terminal I/O drain must cancel its external waiter");
        assert_eq!(
            panic_payload_message(cancellation.as_ref()),
            "external reactor work was cancelled during shutdown"
        );
    }

    #[test]
    fn parked_slot_reuse_rejects_stale_activation_ids() {
        let reactor = Reactor::new();
        let first_dropped = Arc::new(AtomicBool::new(false));
        let first_id = reactor.park_future(super::test_support::test_future_runtime(Arc::clone(
            &first_dropped,
        )));

        let first_runtime = reactor
            .take_parked_future(first_id)
            .expect("the first parked runtime must be retrievable");
        drop(first_runtime);
        assert!(first_dropped.load(Ordering::Acquire));

        let second_dropped = Arc::new(AtomicBool::new(false));
        let second_id = reactor.park_future(super::test_support::test_future_runtime(Arc::clone(
            &second_dropped,
        )));

        assert_eq!(
            first_id.slot, second_id.slot,
            "the vacant slot must be reused"
        );
        assert_ne!(
            first_id.generation, second_id.generation,
            "slot reuse must advance its generation"
        );
        assert!(
            reactor.take_parked_future(first_id).is_none(),
            "a stale activation ID must not take the replacement runtime"
        );
        assert!(!second_dropped.load(Ordering::Acquire));

        let second_runtime = reactor
            .take_parked_future(second_id)
            .expect("the current generation must retrieve its runtime");
        drop(second_runtime);
        assert!(second_dropped.load(Ordering::Acquire));
        assert_eq!(reactor.parked_futures.borrow().slots.len(), 1);
        assert!(reactor.parked_futures.borrow().is_empty());
    }
}

/// Helpers for unit tests that drive an `IOManager` directly, outside a
/// running reactor.
#[cfg(all(test, not(loom)))]
pub(crate) mod test_support {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use starfish_core::preemptive_synchronization::countdown_event::CountdownEvent;

    use super::{CompletionSignaler, FutureRuntime, FutureRuntimeImpl};

    /// Advance just the cancellation pass's wall clock after registration.
    #[cfg(target_os = "linux")]
    pub(crate) fn expire_registered_io(reactor: &super::Reactor) {
        use std::time::{Duration, SystemTime};
        reactor.cancel_expired_io(std::time::Instant::now, || {
            SystemTime::now() + Duration::from_secs(120)
        });
    }

    /// Observe both timers installed by the normal IOWait handoff, then
    /// advance only the winning clock before the manager delivers the wait.
    #[cfg(target_os = "linux")]
    pub(crate) fn expire_one_of_two_limits(
        reactor: &super::Reactor,
        cutoff: std::time::Instant,
        wall: std::time::SystemTime,
        wall_first: bool,
    ) {
        use std::time::Duration;
        let next = |now, time| {
            reactor
                .io_futures_with_timeout
                .borrow()
                .next_wait(|| now, || time)
        };
        let tick = Duration::from_secs(1);
        assert_eq!(next(cutoff - tick, wall - 2 * tick), Some(tick));
        assert_eq!(next(cutoff - 2 * tick, wall - tick), Some(tick));
        let (now, time) = if wall_first {
            (cutoff - tick, wall)
        } else {
            (cutoff, wall - tick)
        };
        reactor.cancel_expired_io(|| now, || time);
        assert_eq!(next(now, time), None, "sibling timer survived cancellation");
        assert!(reactor.io_manager.borrow().has_active_io());
    }

    /// Run exactly one expiry pass, leaving the backend test a chance to
    /// inspect reaped completions before the reactor delivers either task.
    #[cfg(target_os = "linux")]
    pub(crate) fn check_cancel_pass(
        reactor: &super::Reactor,
        waits: [(
            *const super::IOOperationFuture,
            crate::cooperative_io::io_deadlines::WaitDeadlines,
        ); 2],
        after_cancel: impl FnOnce(),
    ) {
        use std::time::{Duration, Instant, SystemTime};

        for (key, deadline) in waits {
            reactor
                .io_futures_with_timeout
                .borrow_mut()
                .insert(key, deadline);
        }
        expire_registered_io(reactor);
        after_cancel();
        let next_wait = || {
            reactor
                .io_futures_with_timeout
                .borrow()
                .next_wait(Instant::now, SystemTime::now)
        };
        assert!(next_wait().is_some(), "first refusal should arm a retry");
        drop(reactor.take_completed_io().expect("first read was reaped"));
        assert_eq!(next_wait(), None, "delivery must disarm the retry");

        let start = Instant::now();
        let mut delivered = 1;
        while reactor.io_manager.borrow().has_active_io() {
            delivered += usize::from(reactor.take_completed_io().is_some());
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "cancel did not complete"
            );
            std::thread::yield_now();
        }
        assert_eq!(delivered, 2);
        assert_eq!(next_wait(), None);
    }

    /// Sets the wrapped flag when dropped, so tests can observe that a parked
    /// task box was actually freed.
    struct DropFlag(Arc<AtomicBool>);

    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    /// Builds a minimal `FutureRuntime` whose destruction is observable via
    /// `dropped_flag`. The future itself never needs to be polled.
    pub(crate) fn test_future_runtime(dropped_flag: Arc<AtomicBool>) -> FutureRuntime {
        let guard = DropFlag(dropped_flag);

        Box::pin(FutureRuntimeImpl::new(
            async move {
                let _guard = guard;
            },
            CompletionSignaler::preemptive(Arc::new(CountdownEvent::new(1))),
        ))
    }
}
