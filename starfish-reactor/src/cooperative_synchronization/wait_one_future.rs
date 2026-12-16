//! One-shot cooperative wait/signal future.
//!
//! Provides `CooperativeWaitOneFuture` for a single producer-consumer synchronization
//! pattern where one task signals completion and exactly one waiting task is woken.
//! Safe for cross-reactor (cross-thread) signaling and owner-local monotonic
//! deadlines via a seven-state atomic handshake that publishes at most one
//! activation. Dropping a pending waiter is cancellation: it publishes a
//! terminal state that makes every later use of its paired signaler a no-op.

use std::cell::UnsafeCell;
use std::future::Future;
use std::pin::Pin;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::task::{Context, Poll};
use std::time::Instant;

use crate::rc_pointer::ArcPointer;
use crate::reactor::{
    FutureRuntime, ParkedFutureId, Reactor, ReactorAssigned, ReactorRemote, ScheduleReason,
};

#[cfg(all(test, loom))]
use loom::sync::atomic::{AtomicBool, AtomicU8};
#[cfg(not(all(test, loom)))]
use std::sync::atomic::{AtomicBool, AtomicU8};

// Implements WaitOneFuture.
//

struct WaitOneSharedState {
    reactor: Arc<ReactorRemote>,
    waiting_future: UnsafeCell<Option<ParkedFutureId>>,
    state: WaitOneAtomicState,
    scheduled_deadline: AtomicBool,
}

const WAIT_ONE_EMPTY: u8 = 0;
const WAIT_ONE_SIGNALED: u8 = 1;
const WAIT_ONE_WAITING: u8 = 2;
const WAIT_ONE_ACTIVATED: u8 = 3;
const WAIT_ONE_TIMED_OUT: u8 = 4;
const WAIT_ONE_DELIVERED: u8 = 5;
const WAIT_ONE_ENQUEUE_REFUSED: u8 = 6;

struct WaitOneAtomicState {
    state: AtomicU8,
}

impl WaitOneAtomicState {
    fn new(initial: u8) -> Self {
        Self {
            state: AtomicU8::new(initial),
        }
    }

    fn load(&self) -> u8 {
        self.state.load(Ordering::Acquire)
    }

    fn publish_waiting(&self) -> bool {
        match self.state.compare_exchange(
            WAIT_ONE_EMPTY,
            WAIT_ONE_WAITING,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => false,
            Err(WAIT_ONE_SIGNALED) => {
                self.state
                    .compare_exchange(
                        WAIT_ONE_SIGNALED,
                        WAIT_ONE_ACTIVATED,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .expect("wait-one state changed without another waiter");
                true
            }
            Err(_) => panic!("CooperativeWaitOneFuture can only be parked once"),
        }
    }

    fn signal(&self) -> bool {
        loop {
            match self.load() {
                WAIT_ONE_EMPTY => {
                    if self
                        .state
                        .compare_exchange_weak(
                            WAIT_ONE_EMPTY,
                            WAIT_ONE_SIGNALED,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                    {
                        return false;
                    }
                }
                WAIT_ONE_WAITING => {
                    if self
                        .state
                        .compare_exchange_weak(
                            WAIT_ONE_WAITING,
                            WAIT_ONE_ACTIVATED,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                    {
                        return true;
                    }
                }
                WAIT_ONE_SIGNALED
                | WAIT_ONE_ACTIVATED
                | WAIT_ONE_TIMED_OUT
                | WAIT_ONE_DELIVERED
                | WAIT_ONE_ENQUEUE_REFUSED => return false,
                _ => unreachable!("invalid wait-one state"),
            }
        }
    }

    fn try_timeout(&self) -> bool {
        loop {
            match self.load() {
                WAIT_ONE_EMPTY => {
                    if self
                        .state
                        .compare_exchange_weak(
                            WAIT_ONE_EMPTY,
                            WAIT_ONE_TIMED_OUT,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                    {
                        return true;
                    }
                }
                WAIT_ONE_WAITING => {
                    if self
                        .state
                        .compare_exchange_weak(
                            WAIT_ONE_WAITING,
                            WAIT_ONE_TIMED_OUT,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                    {
                        return true;
                    }
                }
                WAIT_ONE_SIGNALED
                | WAIT_ONE_ACTIVATED
                | WAIT_ONE_TIMED_OUT
                | WAIT_ONE_DELIVERED
                | WAIT_ONE_ENQUEUE_REFUSED => return false,
                _ => unreachable!("invalid wait-one state"),
            }
        }
    }

    fn deliver_activation(&self) -> bool {
        self.state
            .compare_exchange(
                WAIT_ONE_ACTIVATED,
                WAIT_ONE_DELIVERED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    fn refuse_activation(&self) -> bool {
        self.state
            .compare_exchange(
                WAIT_ONE_ACTIVATED,
                WAIT_ONE_ENQUEUE_REFUSED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }
}

pub(crate) struct CooperativeWaitOneFuture {
    state: ArcPointer<WaitOneSharedState>,
    deadline: Option<Instant>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ParkOutcome {
    Parked,
    AlreadySignaled,
}

// SAFETY: The future may move between threads only before it is polled.
// `set_waiting` enforces owner-reactor affinity before touching owner-local
// scheduler state. Once parked, the reactor owns the runtime and the shared
// state stores only its integer ID, not the non-Send runtime itself.
unsafe impl Send for CooperativeWaitOneFuture {}
// SAFETY: Shared access touches only atomics, immutable remote ownership, and
// owner-thread state behind an affinity check. The UnsafeCell containing the
// parked ID is written and removed only by the assigned reactor.
unsafe impl Sync for CooperativeWaitOneFuture {}

pub(crate) struct CooperativeWaitOneSignaler {
    state: ArcPointer<WaitOneSharedState>,
}

/// Owner-reactor timer token for a parked one-shot waiter.
///
/// The shared state keeps the rendezvous alive after the awaiting future is
/// signaled and dropped; the atomic race decides whether signal or timeout may
/// retrieve the generation-checked parked runtime.
pub(crate) struct WaitOneDeadlineToken {
    state: ArcPointer<WaitOneSharedState>,
    parked_id: ParkedFutureId,
}

impl WaitOneDeadlineToken {
    pub(crate) fn is_complete(&self) -> bool {
        !matches!(
            self.state.state.load(),
            WAIT_ONE_WAITING | WAIT_ONE_ACTIVATED
        )
    }

    pub(crate) fn expire(self) -> Option<ParkedFutureId> {
        self.state.try_timeout().then_some(self.parked_id)
    }
}

impl Drop for WaitOneDeadlineToken {
    fn drop(&mut self) {
        // This owner-local token is the only reason the shared state should
        // charge a terminal completion against the deadline heap. Clear the
        // marker when the token expires, is compacted, or is discarded during
        // reactor shutdown so a later future drop cannot charge an empty heap.
        self.state
            .scheduled_deadline
            .store(false, Ordering::Release);
    }
}

// SAFETY: Cross-thread signaling updates only the atomic one-shot state and
// publishes a pointer-only activation. It never reads or writes the
// owner-local parked ID.
unsafe impl Send for CooperativeWaitOneSignaler {}
// SAFETY: Concurrent signalers and the owner-local deadline synchronize through the seven-state atomic
// handshake; exactly one can transition WAITING -> ACTIVATED, while
// owner-only state remains untouched.
unsafe impl Sync for CooperativeWaitOneSignaler {}

/// A pointer-only activation message transferred to the assigned reactor.
///
/// The non-`Send` future runtime stays in its owner reactor's parked-runtime
/// registry; this wrapper carries no ownership across the remote queue.
/// `WaitOneSharedState` stores only the stable registry ID. The atomic
/// handshake permits at most one activation, so the waiter-owned `ArcPointer`
/// keeps this uncounted pointer live until that activation is consumed. A
/// terminal reactor may reject it without leaking the runtime because
/// owner-thread teardown drains the registry directly.
pub(crate) struct RemoteWaitOneActivation(*const WaitOneSharedState);

// SAFETY: This message never dereferences the pointer while in transit and has
// no destructor that touches the pointee. The caller of `set_waiting` must be
// the assigned reactor; that precondition is checked before the activation can
// be enqueued, so `activate` recovers the parked runtime on its owner.
unsafe impl Send for RemoteWaitOneActivation {}

impl RemoteWaitOneActivation {
    pub(crate) fn completes_scheduled_deadline(&self) -> bool {
        // SAFETY: The signaler/future ArcPointer keeps the shared state live
        // through activation. This atomic-only read does not touch the parked
        // runtime, which remains assigned to and materialized by its owner
        // reactor while that reactor's TLS is installed.
        unsafe { (&*self.0).scheduled_deadline.load(Ordering::Acquire) }
    }

    pub(crate) fn activate(self) -> FutureRuntime {
        // SAFETY: The signaler/future ArcPointer keeps the state live through
        // activation, and the factory is materialized only by the assigned
        // reactor while its TLS is installed.
        let parked_id = unsafe { (&*self.0).take_waiting() };
        Reactor::with_local(|reactor| {
            reactor
                .take_parked_future(parked_id)
                .expect("signaled waiter must remain parked on its assigned reactor")
        })
    }
}

impl WaitOneSharedState {
    pub(crate) fn new(reactor: &Reactor) -> Self {
        WaitOneSharedState {
            reactor: reactor.remote(),
            waiting_future: UnsafeCell::new(None),
            state: WaitOneAtomicState::new(WAIT_ONE_EMPTY),
            scheduled_deadline: AtomicBool::new(false),
        }
    }

    pub(crate) fn set_waiting(&self, parked_id: ParkedFutureId, scheduled_deadline: bool) -> bool {
        assert!(
            matches!(self.state.load(), WAIT_ONE_EMPTY | WAIT_ONE_SIGNALED),
            "CooperativeWaitOneFuture can only be parked once"
        );

        // Publish the deadline marker and owner-reactor registry ID BEFORE the
        // state becomes WAITING. A remote signal that wins immediately after
        // publication must already know whether its activation completes a
        // heap-backed deadline token so compaction accounting cannot miss it.
        self.scheduled_deadline
            .store(scheduled_deadline, Ordering::Release);

        // Store the owner-reactor registry ID BEFORE the swap so signal() can
        // publish an activation that retrieves the runtime.
        //
        unsafe {
            *self.waiting_future.get() = Some(parked_id);
        }

        self.state.publish_waiting()
    }

    pub(super) fn signal(&self) -> bool {
        self.state.signal()
    }

    fn is_complete(&self) -> bool {
        matches!(
            self.state.load(),
            WAIT_ONE_SIGNALED
                | WAIT_ONE_ACTIVATED
                | WAIT_ONE_TIMED_OUT
                | WAIT_ONE_DELIVERED
                | WAIT_ONE_ENQUEUE_REFUSED
        )
    }

    fn was_signaled(&self) -> bool {
        matches!(
            self.state.load(),
            WAIT_ONE_SIGNALED | WAIT_ONE_ACTIVATED | WAIT_ONE_DELIVERED
        )
    }

    fn try_timeout(&self) -> bool {
        self.state.try_timeout()
    }

    fn take_waiting(&self) -> ParkedFutureId {
        // SAFETY: Called only by the assigned reactor after the remote queue
        // transfers execution back to that owner thread.
        let parked_id = unsafe {
            (*self.waiting_future.get())
                .take()
                .expect("signaled waiter must store its future runtime")
        };
        // Enqueue refusal is possible only when publication to the owner
        // failed, so no refusal can race this owner-only delivery path.
        assert!(
            self.state.deliver_activation(),
            "wait-one activation must be delivered exactly once"
        );
        parked_id
    }

    fn activation_enqueue_refused(&self) {
        // Delivery is possible only after successful publication to the owner;
        // this path runs exclusively when that publication was refused.
        assert!(
            self.state.refuse_activation(),
            "only an activated wait-one can have its enqueue refused"
        );
    }
}

impl ReactorAssigned for WaitOneSharedState {
    fn assigned_reactor(&self) -> Option<&ReactorRemote> {
        Some(&self.reactor)
    }
}

impl ReactorAssigned for CooperativeWaitOneFuture {
    fn assigned_reactor(&self) -> Option<&ReactorRemote> {
        self.state.assigned_reactor()
    }
}

impl ReactorAssigned for CooperativeWaitOneSignaler {
    fn assigned_reactor(&self) -> Option<&ReactorRemote> {
        self.state.assigned_reactor()
    }
}

impl CooperativeWaitOneSignaler {
    pub(crate) fn signal(&self) {
        if self.state.signal() {
            self.enqueue_waiting();
        }
    }

    fn enqueue_waiting(&self) {
        let activation = RemoteWaitOneActivation(self.state.get_raw());
        if self
            .state
            .reactor
            .try_enqueue_internal_activation(activation)
            .is_err()
        {
            // The owner is terminal. Its parked-runtime registry remains
            // authoritative and will cancel/drop this waiter on the owner
            // thread. Publish a terminal state so a deadline token cannot keep
            // the shutting-down reactor alive after publication was refused.
            self.state.activation_enqueue_refused();
        }
    }

    #[cfg(all(test, not(loom)))]
    pub(crate) fn activation_was_refused(&self) -> bool {
        self.state.state.load() == WAIT_ONE_ENQUEUE_REFUSED
    }
}

impl Future for CooperativeWaitOneFuture {
    type Output = ();

    fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Self::Output> {
        // Get the reactor from the context.
        //
        if self.state.is_complete() {
            Poll::Ready(())
        } else {
            if self
                .deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
                && self.state.try_timeout()
            {
                return Poll::Ready(());
            }
            let wait_one_future_ptr: *const CooperativeWaitOneFuture = ptr::addr_of!(*self);

            // Update the reactor with rescheduling reason.
            // The raw pointer borrows this pinned future only until the owner
            // reactor consumes ScheduleReason immediately after this poll. The
            // scheduler parks this same runtime before using the pointer, so
            // the pointee cannot move or be dropped during registration.
            Reactor::with_local(|reactor| {
                reactor.set_schedule_reason(match self.deadline {
                    Some(deadline) => ScheduleReason::WaitOneUntil {
                        wait_one_future_ptr,
                        deadline,
                    },
                    None => ScheduleReason::WaitOne(wait_one_future_ptr),
                });
            });

            Poll::Pending
        }
    }
}

impl Drop for CooperativeWaitOneFuture {
    fn drop(&mut self) {
        // Dropping any pending waiter is cancellation, including an untimed
        // waiter. Publish one terminal state so a later signal becomes a no-op;
        // for timed waiters this also makes any heap token immediately stale.
        let completed_deadline = self.state.try_timeout();
        if !Reactor::has_local_instance() {
            // An off-owner drop cannot mutate the owner's local compaction
            // counter. The terminal state still makes the token stale, so the
            // owner removes it at the heap root or during a later compaction.
            return;
        }
        let wait_one_future_ptr = ptr::from_ref(self);
        Reactor::with_local(|reactor| {
            if reactor.owns_remote(&self.state.reactor) {
                reactor.clear_wait_one_schedule_reason(wait_one_future_ptr);
                if completed_deadline
                    && self.deadline.is_some()
                    && self.state.scheduled_deadline.load(Ordering::Acquire)
                {
                    reactor.note_wait_one_completion();
                }
            }
            // An off-owner drop cannot clear this reactor's schedule reason or
            // charge the owner's local counter; terminal state is sufficient.
        });
    }
}

impl CooperativeWaitOneFuture {
    pub(crate) fn new(reactor: &Reactor) -> (Self, CooperativeWaitOneSignaler) {
        let wait_one_shared_state = ArcPointer::new(WaitOneSharedState::new(reactor));

        (
            CooperativeWaitOneFuture {
                state: wait_one_shared_state.clone(),
                deadline: None,
            },
            CooperativeWaitOneSignaler {
                state: wait_one_shared_state,
            },
        )
    }

    pub(crate) fn set_waiting(
        &self,
        parked_id: ParkedFutureId,
        scheduled_deadline: bool,
    ) -> ParkOutcome {
        Reactor::with_local(|reactor| {
            assert!(
                reactor.owns_remote(&self.state.reactor),
                "CooperativeWaitOneFuture must be awaited on its assigned reactor"
            );
        });
        if self.state.set_waiting(parked_id, scheduled_deadline) {
            // A signal that preceded publication needs no heap token. Clear the
            // pre-published marker before its owner-local activation is queued.
            if scheduled_deadline {
                self.state
                    .scheduled_deadline
                    .store(false, Ordering::Release);
            }
            let activation = RemoteWaitOneActivation(self.state.get_raw());
            if self
                .state
                .reactor
                .try_enqueue_internal_activation(activation)
                .is_err()
            {
                // Terminal owner teardown retrieves the runtime by parked ID.
                self.state.activation_enqueue_refused();
            }
            ParkOutcome::AlreadySignaled
        } else {
            ParkOutcome::Parked
        }
    }

    pub(crate) async fn cooperative_wait(&mut self) {
        if !self.state.is_complete() {
            self.await;
        }
    }

    /// Wait until signaled or `deadline`, returning true only for a signal.
    pub(crate) async fn cooperative_wait_before(&mut self, deadline: Instant) -> bool {
        self.deadline = Some(deadline);
        if !self.state.is_complete() {
            (&mut *self).await;
        }
        self.state.was_signaled()
    }

    pub(crate) fn deadline_token(&self, parked_id: ParkedFutureId) -> WaitOneDeadlineToken {
        self.state.scheduled_deadline.store(true, Ordering::Release);
        WaitOneDeadlineToken {
            state: self.state.clone(),
            parked_id,
        }
    }

    #[cfg(all(test, not(loom)))]
    pub(crate) fn has_scheduled_deadline(&self) -> bool {
        self.state.scheduled_deadline.load(Ordering::Acquire)
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};
    use std::time::{Duration, Instant};

    use super::{CooperativeWaitOneFuture, WAIT_ONE_WAITING};
    use crate::reactor::Reactor;
    use starfish_core::preemptive_synchronization::future_extension::FutureExtension;

    #[test]
    fn waiter_rejects_polling_on_a_different_reactor() {
        let owner = Reactor::new();
        let runner = Reactor::new();
        let (mut waiter, _signaler) = CooperativeWaitOneFuture::new(&owner);

        let _completion = runner.spawn(async move {
            waiter.cooperative_wait().await;
        });

        let payload = catch_unwind(AssertUnwindSafe(|| runner.run()))
            .expect_err("polling a waiter on another reactor must panic");
        let message = payload
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
            .unwrap_or("non-string panic payload");
        assert!(
            message.contains("CooperativeWaitOneFuture must be awaited on its assigned reactor")
        );
        assert!(
            catch_unwind(AssertUnwindSafe(|| Reactor::with_local(|_| ()))).is_err(),
            "run must restore TLS while unwinding"
        );
    }

    #[test]
    fn duplicate_signal_before_wait_is_idempotent() {
        let reactor = Reactor::new();
        let (mut waiter, signaler) = CooperativeWaitOneFuture::new(&reactor);
        signaler.signal();
        signaler.signal();

        let completed = Arc::new(AtomicBool::new(false));
        let completed_task = Arc::clone(&completed);
        let _completion = reactor.spawn(async move {
            waiter.cooperative_wait().await;
            completed_task.store(true, Ordering::Release);
        });
        reactor.run();

        assert!(completed.load(Ordering::Acquire));
    }

    #[test]
    fn duplicate_signal_after_wait_is_idempotent() {
        let reactor = Reactor::new();
        let (mut waiter, signaler) = CooperativeWaitOneFuture::new(&reactor);
        let completed = Arc::new(AtomicBool::new(false));
        let completed_task = Arc::clone(&completed);
        let _completion = reactor.spawn(async move {
            waiter.cooperative_wait().await;
            completed_task.store(true, Ordering::Release);
        });

        reactor.run();
        signaler.signal();
        signaler.signal();
        reactor.run();

        assert!(completed.load(Ordering::Acquire));
    }

    #[test]
    fn deadline_activation_resumes_a_parked_waiter_without_a_timer_task() {
        let reactor = Reactor::new();
        let (mut waiter, _signaler) = CooperativeWaitOneFuture::new(&reactor);
        let completed = reactor.spawn_with_result(async move {
            waiter
                .cooperative_wait_before(Instant::now() + Duration::from_millis(5))
                .await
        });

        reactor.run();

        assert!(!completed.unwrap_result());
    }

    #[test]
    fn signal_wins_and_stale_deadline_does_not_keep_the_reactor_alive() {
        let reactor = Reactor::new();
        let (mut waiter, signaler) = CooperativeWaitOneFuture::new(&reactor);
        let completed = reactor.spawn_with_result(async move {
            waiter
                .cooperative_wait_before(Instant::now() + Duration::from_secs(30))
                .await
        });
        let _signaler_task = reactor.spawn(async move {
            crate::cooperative_synchronization::delayed_future::cooperative_sleep(
                Duration::from_millis(1),
            )
            .await;
            signaler.signal();
        });

        reactor.run();

        assert!(completed.unwrap_result());
    }

    #[test]
    fn cross_thread_signal_races_with_wait_registration_without_lost_wakeups() {
        const WAITER_COUNT: usize = 4_096;

        let reactor = Reactor::new();
        let completed = Arc::new(AtomicUsize::new(0));
        let mut signalers = Vec::with_capacity(WAITER_COUNT);

        for _ in 0..WAITER_COUNT {
            let (mut waiter, signaler) = CooperativeWaitOneFuture::new(&reactor);
            let completed = Arc::clone(&completed);
            let _completion = reactor.spawn(async move {
                waiter.cooperative_wait().await;
                completed.fetch_add(1, Ordering::AcqRel);
            });
            signalers.push(signaler);
        }

        let start = Arc::new(Barrier::new(2));
        let signal_start = Arc::clone(&start);
        let signal_thread = std::thread::spawn(move || {
            signal_start.wait();
            for (index, signaler) in signalers.into_iter().enumerate() {
                if index % 2 == 1 {
                    let deadline = Instant::now() + Duration::from_secs(30);
                    while signaler.state.state.load() != WAIT_ONE_WAITING {
                        assert!(
                            Instant::now() < deadline,
                            "waiter {index} did not publish WAIT_ONE_WAITING"
                        );
                        std::thread::yield_now();
                    }
                }
                signaler.signal();
            }
        });

        start.wait();
        reactor.run();
        signal_thread.join().unwrap();
        // The first run may exit during a transient empty window before the
        // signal thread publishes its remaining activations.
        reactor.run();

        assert_eq!(completed.load(Ordering::Acquire), WAITER_COUNT);
    }
}

#[cfg(all(test, loom))]
mod loom_model_tests {
    use loom::model::Builder;
    use loom::sync::Arc;
    use loom::thread;

    use super::{
        AtomicBool, WAIT_ONE_ACTIVATED, WAIT_ONE_DELIVERED, WAIT_ONE_ENQUEUE_REFUSED,
        WAIT_ONE_TIMED_OUT, WAIT_ONE_WAITING, WaitOneAtomicState,
    };
    use std::sync::atomic::Ordering;

    fn check_model(model: impl Fn() + Send + Sync + 'static) {
        let mut builder = Builder::new();
        builder.max_branches = 10_000;
        builder.check(model);
    }

    #[test]
    fn signal_and_timeout_publish_exactly_one_activation_decision() {
        check_model(|| {
            let state = Arc::new(WaitOneAtomicState::new(WAIT_ONE_WAITING));

            let signal_state = Arc::clone(&state);
            let signal = thread::spawn(move || signal_state.signal());
            let timeout_state = Arc::clone(&state);
            let timeout = thread::spawn(move || timeout_state.try_timeout());

            let signal_won = signal.join().unwrap();
            let timeout_won = timeout.join().unwrap();
            assert_ne!(signal_won, timeout_won);

            let observed = state.load();
            if signal_won {
                assert_eq!(observed, WAIT_ONE_ACTIVATED);
                assert!(state.deliver_activation());
                assert_eq!(state.load(), WAIT_ONE_DELIVERED);
            } else {
                assert_eq!(observed, WAIT_ONE_TIMED_OUT);
            }
        });
    }

    #[test]
    fn deadline_marker_is_visible_before_waiting_can_be_signaled() {
        check_model(|| {
            let state = Arc::new(WaitOneAtomicState::new(super::WAIT_ONE_EMPTY));
            let scheduled_deadline = Arc::new(AtomicBool::new(false));

            let publish_state = Arc::clone(&state);
            let publish_marker = Arc::clone(&scheduled_deadline);
            let publish = thread::spawn(move || {
                publish_marker.store(true, Ordering::Release);
                publish_state.publish_waiting()
            });

            let signal_state = Arc::clone(&state);
            let signal_marker = Arc::clone(&scheduled_deadline);
            let signal = thread::spawn(move || {
                let activated = signal_state.signal();
                if activated {
                    assert!(signal_marker.load(Ordering::Acquire));
                }
                activated
            });

            let published_after_signal = publish.join().unwrap();
            let signal_activated = signal.join().unwrap();
            assert_ne!(published_after_signal, signal_activated);
        });
    }

    #[test]
    fn activation_delivery_and_shutdown_refusal_are_mutually_exclusive() {
        check_model(|| {
            let state = Arc::new(WaitOneAtomicState::new(WAIT_ONE_ACTIVATED));

            let delivery_state = Arc::clone(&state);
            let delivery = thread::spawn(move || delivery_state.deliver_activation());
            let refusal_state = Arc::clone(&state);
            let refusal = thread::spawn(move || refusal_state.refuse_activation());

            let delivered = delivery.join().unwrap();
            let refused = refusal.join().unwrap();
            assert_ne!(delivered, refused);
            assert!(matches!(
                state.load(),
                WAIT_ONE_DELIVERED | WAIT_ONE_ENQUEUE_REFUSED
            ));
        });
    }
}
