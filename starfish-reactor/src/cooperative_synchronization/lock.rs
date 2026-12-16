//! Cooperative Locks for Async Reactors
//!
//! This module implements cooperative locks designed for use with the starfish reactor.
//! These locks integrate with the cooperative scheduler to yield execution while waiting.
//!
//! # Lock State Machine
//!
//! The lock uses a 3-state atomic to handle race conditions without re-checking:
//!
//! ```text
//!   ┌──────┐  try_acquire_owner()   ┌───────┐
//!   │ None │ ─────────────────────► │ Owned │
//!   └──────┘                        └───────┘
//!       ▲                               │
//!       │                         start_release()
//!       │                               │
//!       │                               ▼
//!       │  finish_release()       ┌───────────┐
//!       └─────────────────────────│ Releasing │
//!                                 └───────────┘
//!                                       │
//!                               transfer_ownership()
//!                                       │
//!                                       ▼
//!                                   ┌───────┐
//!                                   │ Owned │
//!                                   └───────┘
//! ```
//!
//! - **None**: Lock is free, anyone can acquire via CAS.
//! - **Owned**: Lock is held by an owner.
//! - **Releasing**: Owner is checking the queue for waiters. Cooperative
//!   acquirers yield and re-check this state without blocking the reactor.
//!
//! # Ownership Transfer
//!
//! On release, ownership transfers directly to the next waiter (if any).
//! The state stays `Owned` during transfer - no re-acquisition needed. Fair
//! lock waiters additionally use a `Waiting -> Claimed -> policy bookkeeping
//! -> Granted` handshake. `Granted` is published only after policy bookkeeping
//! finishes, so a concurrently dropped waiter cannot recursively release into
//! policy state that the previous owner is still mutating.
//! Dropped waiters publish `Cancelled` (or `CancelledAfterClaim`), and the
//! releaser skips them while retaining ownership until it finds the next live
//! queued waiter or returns the lock to `None`. FIFO applies among entries
//! already in the queue; an uncontended fast-path acquirer may barge before a
//! concurrently publishing waiter, and a scheduler-anomaly retry rejoins at
//! the tail.
//!
//! ```text
//!   ┌─────────┐                              ┌─────────┐
//!   │ Owner A │──release()──► signal(B) ───► │ Owner B │
//!   └─────────┘               (ownership     └─────────┘
//!                              transfer)
//! ```
//!
//! # Acquisition Flow
//!
//! ```text
//!   Task wants lock
//!         │
//!         ▼
//!   ┌───────────────────┐     yes    ┌───────────────────┐
//!   │ CAS None → Owned  ├───────────►│ Lock acquired!    │
//!   └────────┬──────────┘            │ Return immediately│
//!            │ no                    └───────────────────┘
//!            ▼
//!   ┌─────────────────────────┐
//!   │ Create cancellable waiter│
//!   │ Push to waiting queue   │
//!   └───────────┬─────────────┘
//!               │
//!               ▼
//!   ┌─────────────────────────┐
//!   │ Loop: check state       │◄─────────────────┐
//!   └───────────┬─────────────┘                  │
//!               │                                │
//!        ┌──────┼──────────────┐                 │
//!        │      │              │                 │
//!        ▼      ▼              ▼                 │
//!      None   Owned       Releasing              │
//!        │      │              │                 │
//!        ▼      │              └── cooperative_yield() ──┘
//!   ┌──────────┐│
//!   │CAS None  ││
//!   │→ Owned   ││
//!   └────┬─────┘│
//!        │      │
//!   ┌────┴────┐ │
//!   │         │ │
//!   ▼         ▼ ▼
//!  Won      Lost/Owned
//!   │         │
//!   ▼         │
//!  Pop &      │
//!  signal     │
//!  waiter     │
//!   │         │
//!   └────┬────┘
//!        │
//!        ▼
//!   ┌─────────────────────────┐
//!   │ cooperative_wait()      │
//!   │ Yield to reactor        │
//!   └───────────┬─────────────┘
//!               │
//!               ▼
//!   ┌─────────────────────────┐
//!   │ Woken after Granted     │
//!   │ We now OWN the lock     │
//!   └─────────────────────────┘
//! ```
//!
//! # Release Flow
//!
//! ```text
//!   Owner calls release (via Drop)
//!         │
//!         ▼
//!   ┌─────────────────────────┐
//!   │ start_release()         │
//!   │ Owned → Releasing       │
//!   └───────────┬─────────────┘
//!               │
//!               ▼
//!   ┌─────────────────────────┐
//!   │ Pop/claim waiter queue  │
//!   └───────────┬─────────────┘
//!               │
//!        ┌──────┴──────┐
//!        │             │
//!        ▼             ▼
//!      Waiter       No waiter
//!      found        in queue
//!        │             │
//!        ▼             ▼
//!   ┌──────────┐   ┌──────────────────┐
//!   │transfer_ │   │ finish_release() │
//!   │ownership │   │ Releasing → None │
//!   │Releasing │   └──────────────────┘
//!   │→ Owned   │
//!   └────┬─────┘
//!        │
//!        ▼
//!   ┌──────────┐
//!   │ grant +  │
//!   │ signal() │
//!   └──────────┘
//! ```
//!
//! A cancellation racing the claim or the pre-grant policy bookkeeping changes
//! `Claimed` to `CancelledAfterClaim`; `grant` then declines the transfer and
//! the releaser continues directly to the next queue entry. Every lock policy
//! uses this same ownership record, so fair, unfair, and reactor-aware
//! acquisition futures are safe to drop while pending or immediately after a
//! handoff.
//!
//! # Race Condition Handling
//!
//! The `Releasing` state prevents the classic race:
//!
//! ```text
//!   Releaser (A):                      Acquirer (B):
//!   1. Owned → Releasing
//!   2. pop queue → empty
//!                                      1. CAS fails (Releasing, not None)
//!                                      2. push signaler to queue
//!                                      3. settlement CAS observes Releasing
//!                                         → yields
//!   3. Releasing → None
//!                                      4. settlement CAS acquires None
//!                                      5. pops & signals waiter (self or other)
//!                                      6. waits for signal, wakes immediately
//! ```
//!
//! If B pushes while A is in `Releasing`:
//! - B yields until A finishes
//! - If A found no waiter: A → None, B's compare-exchange acquires it
//! - If A found a waiter: A → Owned (via transfer), B's failed RMW observes
//!   that owner and B waits
//!
//! The failed compare-exchange value is load-bearing: a separate state load
//! could observe an older `Owned` value after A already missed the queue and
//! stored `None`, stranding B on an idle lock.
//!
//! # Lock Types
//!
//! ```text
//!   FairLock (FIFO among queued waiters):
//!   ┌─────────────────────────────────────┐
//!   │ Queue: [B, C, D] ──► B gets lock    │
//!   │        (first in, first out)        │
//!   └─────────────────────────────────────┘
//!
//!   UnfairLock (Random selection):
//!   ┌─────────────────────────────────────┐
//!   │ Queue: [B, C, D] ──► random(B,C,D)  │
//!   │        (any waiter may be chosen)   │
//!   └─────────────────────────────────────┘
//!
//!   ReactorAwareLock (Least loaded reactor, round-based):
//!   ┌─────────────────────────────────────────────────────┐
//!   │ Waiters: [B@R0, C@R1, D@R2]                         │
//!   │ Reactor loads: R0=5, R1=1, R2=8                     │
//!   │                     ──► C@R1 gets lock              │
//!   │ (picks waiter on reactor with shortest queue)       │
//!   │                                                     │
//!   │ Round-based scanning prevents starvation:           │
//!   │   counter=0 → new round, counter=waiters.len()      │
//!   │   Each release: scan first `counter` waiters        │
//!   │   Decrement counter after each release              │
//!   │   Window shrinks → old waiters guaranteed progress  │
//!   └─────────────────────────────────────────────────────┘
//! ```
//!
//! # Why No Loop After cooperative_wait()?
//!
//! Traditional locks need a loop because waiters must re-compete after waking.
//! Here, the signal **transfers ownership**, so when `cooperative_wait()` returns,
//! the task already owns the lock - no re-acquisition needed.
//!
//! # Cross-Reactor Safety
//!
//! These locks are safe across reactor boundaries:
//! - `external_waiting_futures` uses `SegQueue` (lock-free, thread-safe)
//! - `state` uses atomic operations with proper memory ordering
//! - Waiters from any reactor can be queued and signaled

use std::cell::RefCell;
use std::cell::UnsafeCell;
use std::ops::Deref;
use std::ops::DerefMut;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use crossbeam::queue::SegQueue;
use rand::Rng;

use crate::cooperative_synchronization::delayed_future::{
    cooperative_sleep, cooperative_sleep_interruptible,
};
use crate::cooperative_synchronization::wait_one_future::{
    CooperativeWaitOneFuture, CooperativeWaitOneSignaler,
};
use crate::rc_pointer::ArcPointer;
use crate::reactor::{Reactor, ReactorAssigned, cooperative_yield};

#[cfg(all(test, loom))]
use loom::sync::atomic::AtomicU8;
#[cfg(not(all(test, loom)))]
use std::sync::atomic::AtomicU8;

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum LockState {
    /// Lock is free, no owner.
    None = 0,
    /// Lock is held by an owner.
    Owned = 1,
    /// Owner is releasing, checking queue for waiters.
    Releasing = 2,
}

impl LockState {
    fn from_u8(value: u8) -> Self {
        match value {
            0 => LockState::None,
            1 => LockState::Owned,
            2 => LockState::Releasing,
            _ => panic!("Invalid LockState value: {}", value),
        }
    }
}

// The waiter type is part of the lock policy. Every current policy queues the
// same cancellable ownership-handoff record, while each release path remains
// free to choose a different waiter-selection order.
struct LockSync<W> {
    external_waiting_futures: SegQueue<W>,
    state: AtomicU8,
}

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum LockWaiterState {
    Waiting = 0,
    Claimed = 1,
    Granted = 2,
    Cancelled = 3,
    CancelledAfterClaim = 4,
}

// One cancellable ownership-handoff record backs plain and deadline-bounded
// acquisition for every lock policy.
struct LockWaiter {
    state: LockWaiterAtomicState,
    wake: CooperativeWaitOneSignaler,
}

struct LockWaiterAtomicState {
    state: AtomicU8,
}

impl LockWaiterAtomicState {
    fn new() -> Self {
        Self {
            state: AtomicU8::new(LockWaiterState::Waiting as u8),
        }
    }

    fn state(&self) -> LockWaiterState {
        match self.state.load(Ordering::Acquire) {
            0 => LockWaiterState::Waiting,
            1 => LockWaiterState::Claimed,
            2 => LockWaiterState::Granted,
            3 => LockWaiterState::Cancelled,
            4 => LockWaiterState::CancelledAfterClaim,
            _ => unreachable!("lock-waiter state is written only by this module"),
        }
    }

    fn try_claim(&self) -> bool {
        self.state
            .compare_exchange(
                LockWaiterState::Waiting as u8,
                LockWaiterState::Claimed as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    fn grant(&self) -> bool {
        match self.state.compare_exchange(
            LockWaiterState::Claimed as u8,
            LockWaiterState::Granted as u8,
            Ordering::Release,
            Ordering::Acquire,
        ) {
            Ok(_) => true,
            Err(state) if state == LockWaiterState::CancelledAfterClaim as u8 => {
                self.state
                    .store(LockWaiterState::Cancelled as u8, Ordering::Release);
                false
            }
            Err(_) => unreachable!("only a claimed lock waiter can receive ownership"),
        }
    }

    fn cancel(&self) -> bool {
        self.state
            .compare_exchange(
                LockWaiterState::Waiting as u8,
                LockWaiterState::Cancelled as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    fn cancel_after_claim(&self) -> bool {
        self.state
            .compare_exchange(
                LockWaiterState::Claimed as u8,
                LockWaiterState::CancelledAfterClaim as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }
}

impl LockWaiter {
    fn new(wake: CooperativeWaitOneSignaler) -> Self {
        Self {
            state: LockWaiterAtomicState::new(),
            wake,
        }
    }

    fn state(&self) -> LockWaiterState {
        self.state.state()
    }

    fn try_claim(&self) -> bool {
        self.state.try_claim()
    }

    fn cancel(&self) -> bool {
        self.state.cancel()
    }

    fn cancel_after_claim(&self) -> bool {
        self.state.cancel_after_claim()
    }
}

struct LockQueueGuard<'a, T: ?Sized, L: Lock<T> + ?Sized> {
    lock: &'a L,
    lock_sync: &'a LockSync<Arc<LockWaiter>>,
    waiter: Arc<LockWaiter>,
    // Structural cancellation invariant: `Drop::drop` settles or releases any
    // ownership handoff before Rust drops this one-shot future and permanently
    // disarms its signaler. Keeping both halves in one guard prevents a local
    // binding reorder from stranding the lock in `Owned`.
    wake_waiter: CooperativeWaitOneFuture,
    armed: bool,
    marker: std::marker::PhantomData<fn() -> T>,
}

impl<T: ?Sized, L: Lock<T> + ?Sized> LockQueueGuard<'_, T, L> {
    fn disarm(&mut self) {
        self.armed = false;
    }

    async fn cooperative_wait(&mut self) {
        self.wake_waiter.cooperative_wait().await;
    }

    async fn cooperative_wait_before(&mut self, deadline: Instant) -> bool {
        self.wake_waiter.cooperative_wait_before(deadline).await
    }
}

impl<T: ?Sized, L: Lock<T> + ?Sized> Drop for LockQueueGuard<'_, T, L> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }

        loop {
            match self.waiter.state() {
                LockWaiterState::Waiting => {
                    if self.waiter.cancel() {
                        settle_cancelled_lock_waiter::<T, L>(self.lock, self.lock_sync);
                        return;
                    }
                }
                LockWaiterState::Claimed => {
                    if self.waiter.cancel_after_claim() {
                        return;
                    }
                }
                LockWaiterState::Granted => {
                    self.lock.release();
                    return;
                }
                LockWaiterState::Cancelled | LockWaiterState::CancelledAfterClaim => {
                    return;
                }
            }
        }
    }
}

// LockSync.
//
impl<W> LockSync<W> {
    pub(self) fn new() -> Self {
        LockSync {
            external_waiting_futures: SegQueue::new(),
            state: AtomicU8::new(LockState::None as u8),
        }
    }

    #[must_use]
    pub(self) fn state(&self) -> LockState {
        LockState::from_u8(self.state.load(Ordering::Acquire))
    }

    /// Try to acquire the lock. Returns true if successful.
    #[must_use]
    pub(self) fn try_acquire_owner(&self) -> bool {
        self.try_acquire_owner_or_state().is_ok()
    }

    /// Try to acquire the lock, returning the state observed by the failed RMW.
    ///
    /// Enqueue settlement must use this compare-exchange observation rather
    /// than a later load. A plain load may legally observe an older `Owned`
    /// value after a concurrent releaser missed the newly published queue entry
    /// and stored `None`, which would strand that waiter on an idle lock.
    fn try_acquire_owner_or_state(&self) -> Result<(), LockState> {
        self.state
            .compare_exchange(
                LockState::None as u8,
                LockState::Owned as u8,
                Ordering::Acquire,
                Ordering::Acquire,
            )
            .map(|_| ())
            .map_err(LockState::from_u8)
    }

    /// Transition from Owned to Releasing.
    /// Only the owner calls this, so we just store directly.
    pub(self) fn start_release(&self) {
        debug_assert!(
            self.state() == LockState::Owned,
            "start_release called when not owned"
        );
        self.state
            .store(LockState::Releasing as u8, Ordering::Release);
    }

    /// Transition from Releasing to None (no waiter found).
    pub(self) fn finish_release(&self) {
        self.state.store(LockState::None as u8, Ordering::Release);
    }

    /// Transition from Releasing back to Owned (waiter found, transferring).
    pub(self) fn transfer_ownership(&self) {
        self.state.store(LockState::Owned as u8, Ordering::Release);
    }
}

trait QueuedWaiter {
    fn try_claim(&self) -> bool;
    fn grant_with<F: FnOnce()>(self, before_publish: F) -> bool;
}

/// Operations consumed by the shared ownership-release state machine.
///
/// Production and Loom provide different queue/atomic implementations, but
/// both execute `run_release_owned_to_waiter` below. Keeping the transition
/// order in one function makes the validation model sensitive to production
/// reorderings instead of relying on a mirrored hand-written loop.
trait ReleaseOwnedToWaiter {
    type Waiter: QueuedWaiter;

    fn begin_release(&self);
    fn next_claimed_waiter(&self) -> Option<Self::Waiter>;
    fn retain_ownership(&self);
    fn before_grant_publish(&self) {}
    fn finish_release_without_waiter(&self);
}

fn run_release_owned_to_waiter<R: ReleaseOwnedToWaiter>(release: &R) {
    loop {
        release.begin_release();
        match release.next_claimed_waiter() {
            Some(waiter) => {
                release.retain_ownership();
                if waiter.grant_with(|| release.before_grant_publish()) {
                    return;
                }
                // A deadline expired after this waiter was claimed. The
                // releaser still owns the lock and continues directly to the
                // next FIFO entry without exposing an idle owner.
            }
            None => {
                release.finish_release_without_waiter();
                return;
            }
        }
    }
}

impl QueuedWaiter for Arc<LockWaiter> {
    fn try_claim(&self) -> bool {
        LockWaiter::try_claim(self)
    }

    fn grant_with<F: FnOnce()>(self, before_publish: F) -> bool {
        // Keep the waiter in Claimed while policy bookkeeping runs. A
        // concurrently dropped acquisition can then publish
        // CancelledAfterClaim, but it cannot observe Granted and recursively
        // release the lock while the previous owner still has policy RefCell
        // state borrowed. The Release transition to Granted publishes both
        // protected data and completed policy bookkeeping before either the
        // guard's Acquire load or the one-shot wake can expose ownership; it
        // does not need to read waiter-published data, so AcqRel would add no
        // ordering. The return value reports ownership transfer, not wake
        // delivery. If the future was dropped concurrently, LockQueueGuard
        // observes Granted and releases that ownership.
        before_publish();
        if self.state.grant() {
            self.wake.signal();
            true
        } else {
            false
        }
    }
}

impl<W: QueuedWaiter> ReleaseOwnedToWaiter for LockSync<W> {
    type Waiter = W;

    fn begin_release(&self) {
        self.start_release();
    }

    fn next_claimed_waiter(&self) -> Option<W> {
        while let Some(waiter) = self.external_waiting_futures.pop() {
            if waiter.try_claim() {
                return Some(waiter);
            }
        }
        None
    }

    fn retain_ownership(&self) {
        self.transfer_ownership();
    }

    fn finish_release_without_waiter(&self) {
        self.finish_release();
    }
}

impl<W: QueuedWaiter> LockSync<W> {
    fn release_owned_to_waiter(&self) {
        run_release_owned_to_waiter(self);
    }
}

/// Internal ownership-release contract.
///
/// Implementations are deliberately fail-stop rather than unwind-safe: once
/// `release` publishes `Releasing`, it must run the transfer handshake to
/// completion. Panicking in policy selection or queue bookkeeping strands the
/// lock in `Releasing` and violates this contract.
trait Lock<T: ?Sized> {
    fn release(&self);
}

const RELEASE_HANDSHAKE_YIELD_BUDGET: usize = 64;
const RELEASE_HANDSHAKE_BACKOFF: Duration = Duration::from_micros(50);
const MAX_RELEASE_HANDSHAKE_BACKOFF: Duration = Duration::from_millis(1);
const RELEASE_HANDSHAKE_DIAGNOSTIC_BACKOFFS: usize = 4_096;

fn next_release_handshake_backoff(
    rounds: &mut usize,
    next_diagnostic_round: &mut usize,
    delay: &mut Duration,
) -> (Duration, Option<usize>) {
    *rounds = rounds.saturating_add(1);
    let diagnostic_round = if *rounds == *next_diagnostic_round {
        let current = *rounds;
        *next_diagnostic_round = next_diagnostic_round.saturating_mul(2);
        Some(current)
    } else {
        None
    };
    let current_delay = *delay;
    *delay = delay.saturating_mul(2).min(MAX_RELEASE_HANDSHAKE_BACKOFF);
    (current_delay, diagnostic_round)
}

/// Drain cancelled queue entries when a waiter leaves an otherwise idle lock.
///
/// Cancellation never waits for a concurrent `Releasing` handshake: that
/// releaser will consume the tombstone or leave the lock idle for a later
/// acquirer. Both future-drop and explicit-deadline paths use this helper so
/// their ownership transition cannot drift apart.
fn settle_cancelled_lock_waiter<T: ?Sized, L: Lock<T> + ?Sized>(
    lock: &L,
    lock_sync: &LockSync<Arc<LockWaiter>>,
) {
    if lock_sync.try_acquire_owner() {
        lock.release();
    }
}

trait LockExt<T: ?Sized>: Lock<T> {
    /// Settle the enqueue/release race for an untimed acquisition.
    ///
    /// Once terminal reactor shutdown begins, delayed futures are deliberately
    /// no longer serviced. A waiter sleeping in the bounded release-handshake
    /// backoff is then cancelled by terminal task teardown; its armed queue
    /// guard publishes the tombstone and the active releaser completes the
    /// fail-stop handshake.
    async fn settle_enqueued_waiter(&self, lock_sync: &LockSync<Arc<LockWaiter>>)
    where
        Self: Sized,
    {
        let mut releasing_yields = 0;
        let mut releasing_backoffs = 0;
        let mut next_diagnostic_round = RELEASE_HANDSHAKE_DIAGNOSTIC_BACKOFFS;
        let mut releasing_backoff = RELEASE_HANDSHAKE_BACKOFF;
        loop {
            match lock_sync.try_acquire_owner_or_state() {
                Ok(()) => {
                    // Route the missed-release handshake through the concrete
                    // lock policy. Fair, random, and reactor-aware selection
                    // must remain identical to a normal owner release.
                    self.release();
                    break;
                }
                Err(LockState::Owned) => break,
                Err(LockState::Releasing) => {
                    if releasing_yields < RELEASE_HANDSHAKE_YIELD_BUDGET {
                        releasing_yields += 1;
                        cooperative_yield().await;
                    } else {
                        let (delay, diagnostic_round) = next_release_handshake_backoff(
                            &mut releasing_backoffs,
                            &mut next_diagnostic_round,
                            &mut releasing_backoff,
                        );
                        if let Some(round) = diagnostic_round {
                            crate::reactor::report_reactor_invariant(format_args!(
                                "cooperative lock release handshake remained stalled after \
                                 {round} backoff rounds"
                            ));
                        }
                        cooperative_sleep(delay).await;
                    }
                }
                Err(LockState::None) => unreachable!(
                    "a strong None-to-Owned compare-exchange cannot fail while observing None"
                ),
            }
        }
    }

    /// Settle the enqueue/release race without overrunning a caller deadline.
    ///
    /// Returning `false` leaves the armed queue guard responsible for
    /// cancelling this waiter (or releasing ownership if a concurrent grant
    /// won). The releaser that currently owns the `Releasing` handshake will
    /// drain that tombstone, so timing out never needs to wait for it. The
    /// backoff delay uses the same monotonic clock as the deadline.
    async fn settle_enqueued_waiter_before(
        &self,
        lock_sync: &LockSync<Arc<LockWaiter>>,
        deadline: Instant,
    ) -> bool
    where
        Self: Sized,
    {
        let mut releasing_yields = 0;
        let mut releasing_backoffs = 0;
        let mut next_diagnostic_round = RELEASE_HANDSHAKE_DIAGNOSTIC_BACKOFFS;
        let mut releasing_backoff = RELEASE_HANDSHAKE_BACKOFF;
        loop {
            match lock_sync.try_acquire_owner_or_state() {
                Ok(()) => {
                    self.release();
                    return true;
                }
                Err(LockState::Owned) => return true,
                Err(LockState::Releasing) => {
                    let now = Instant::now();
                    if now >= deadline {
                        return false;
                    }
                    if releasing_yields < RELEASE_HANDSHAKE_YIELD_BUDGET {
                        releasing_yields += 1;
                        cooperative_yield().await;
                    } else {
                        let (delay, diagnostic_round) = next_release_handshake_backoff(
                            &mut releasing_backoffs,
                            &mut next_diagnostic_round,
                            &mut releasing_backoff,
                        );
                        if let Some(round) = diagnostic_round {
                            crate::reactor::report_reactor_invariant(format_args!(
                                "deadline-bounded cooperative lock release handshake remained \
                                 stalled after {round} backoff rounds"
                            ));
                        }
                        if !cooperative_sleep_interruptible(
                            delay.min(deadline.saturating_duration_since(now)),
                        )
                        .await
                        {
                            return false;
                        }
                    }
                }
                Err(LockState::None) => unreachable!(
                    "a strong None-to-Owned compare-exchange cannot fail while observing None"
                ),
            }
        }
    }

    /// Drain a cancelled tombstone when the lock is already idle.
    ///
    /// Unlike enqueue settlement, cancellation never needs to wait for a
    /// concurrent `Releasing` handshake: that releaser will either consume the
    /// tombstone or leave the lock idle for a later acquirer. This distinction
    /// keeps future-drop paths nonblocking on cooperative reactor threads.
    /// Tombstones cancelled while the lock remains owned are deliberately
    /// retained until release drains the policy-specific queue; their
    /// temporary count is therefore bounded by cancellations during that
    /// ownership interval.
    fn settle_cancelled_waiter(&self, lock_sync: &LockSync<Arc<LockWaiter>>)
    where
        Self: Sized,
    {
        settle_cancelled_lock_waiter::<T, Self>(self, lock_sync);
    }

    fn accept_acquired_ownership(&self, deadline: Option<Instant>) -> bool
    where
        Self: Sized,
    {
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            self.release();
            false
        } else {
            true
        }
    }

    /// Shared queue, cancellation, and ownership-transfer path for untimed and
    /// deadline-bounded acquisition. Keeping one state loop prevents the drop
    /// guard and `Waiting -> Claimed -> Granted` protocol from drifting between
    /// `acquire` and `FairLock::acquire_before`.
    async fn acquire_internal_with_deadline(
        &self,
        lock_sync: &LockSync<Arc<LockWaiter>>,
        deadline: Option<Instant>,
    ) -> bool
    where
        Self: Sized,
    {
        'acquire: loop {
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return false;
            }
            if lock_sync.try_acquire_owner() {
                return self.accept_acquired_ownership(deadline);
            }

            let (wake_waiter, wake_signaler) =
                Reactor::with_local(|reactor| reactor.create_wait_one());
            let waiter = Arc::new(LockWaiter::new(wake_signaler));
            lock_sync.external_waiting_futures.push(waiter.clone());
            let mut queue_guard = LockQueueGuard {
                lock: self,
                lock_sync,
                waiter: waiter.clone(),
                wake_waiter,
                armed: true,
                marker: std::marker::PhantomData,
            };

            // A releaser may have checked the queue immediately before this
            // waiter was published. Settle that handshake without monopolizing
            // the owner reactor while another thread is in Releasing.
            let settled = match deadline {
                Some(deadline) => {
                    self.settle_enqueued_waiter_before(lock_sync, deadline)
                        .await
                }
                None => {
                    self.settle_enqueued_waiter(lock_sync).await;
                    true
                }
            };
            if !settled {
                return false;
            }

            loop {
                match waiter.state() {
                    LockWaiterState::Granted => {
                        queue_guard.disarm();
                        return self.accept_acquired_ownership(deadline);
                    }
                    LockWaiterState::Waiting | LockWaiterState::Claimed
                        if deadline.is_some_and(|deadline| Instant::now() >= deadline) =>
                    {
                        return false;
                    }
                    LockWaiterState::Waiting | LockWaiterState::Claimed => {
                        let completed = match deadline {
                            Some(deadline) => queue_guard.cooperative_wait_before(deadline).await,
                            None => {
                                queue_guard.cooperative_wait().await;
                                true
                            }
                        };
                        if !completed {
                            return false;
                        }
                        if waiter.state() != LockWaiterState::Granted {
                            // Defensive recovery if the one-shot contract ever
                            // grows a non-grant completion path. Dropping the
                            // armed guard cancels or releases any concurrent
                            // handoff before retrying with a fresh waiter.
                            drop(queue_guard);
                            cooperative_yield().await;
                            continue 'acquire;
                        }
                    }
                    LockWaiterState::Cancelled | LockWaiterState::CancelledAfterClaim => {
                        // Defensive only: the armed queue guard is the sole
                        // production publisher of these states, so this arm is
                        // unreachable while it remains alive. A retry creates a
                        // fresh waiter and parks again; no extra yield is needed.
                        if deadline.is_some() {
                            return false;
                        }
                        continue 'acquire;
                    }
                }
            }
        }
    }

    async fn acquire_internal(&self, lock_sync: &LockSync<Arc<LockWaiter>>)
    where
        Self: Sized,
    {
        assert!(
            self.acquire_internal_with_deadline(lock_sync, None).await,
            "untimed cooperative lock acquisition cannot expire"
        );
    }
}

// Blanket implementation: ALL Lock<T> types get these methods.
//
impl<T: ?Sized, L: Lock<T>> LockExt<T> for L {}

// Implements Synchronization FairLock.
//
/// Cooperative fair lock backed by an `Arc<FairLock<T>>`.
///
/// `CooperativeFairLock<T>` is `Send + Sync` only when `T: Send`, matching
/// `std::sync::Mutex` semantics. Non-`Send` payloads are rejected at compile time:
///
/// ```compile_fail
/// use std::rc::Rc;
/// use starfish_reactor::cooperative_synchronization::lock::CooperativeFairLock;
/// fn assert_send<T: Send>() {}
/// // Rc is !Send, so CooperativeFairLock<Rc<()>> must not be Send.
/// assert_send::<CooperativeFairLock<Rc<()>>>();
/// ```
pub struct CooperativeFairLock<T: ?Sized>(ArcPointer<FairLock<T>>);

impl<T> CooperativeFairLock<T> {
    pub fn new(data: T) -> Self {
        Self(ArcPointer::new(FairLock::new(data)))
    }
}

impl<T: ?Sized> Clone for CooperativeFairLock<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T: ?Sized> Deref for CooperativeFairLock<T> {
    type Target = FairLock<T>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

pub struct FairLock<T: ?Sized> {
    lock_sync: LockSync<Arc<LockWaiter>>,
    data: UnsafeCell<T>,
}

// FairLock.
//
impl<T> FairLock<T> {
    fn new(data: T) -> Self {
        FairLock {
            lock_sync: LockSync::new(),
            data: UnsafeCell::new(data),
        }
    }

    #[must_use]
    pub fn try_acquire(&self) -> Option<LockResult<'_, T>> {
        match self.lock_sync.try_acquire_owner() {
            true => Some(LockResult {
                lock: self,
                // SAFETY: We just acquired ownership via successful CAS in
                // try_acquire_owner(), guaranteeing exclusive access to the
                // UnsafeCell contents.
                data: unsafe { &mut *self.data.get() },
            }),
            false => None,
        }
    }

    #[must_use]
    /// Acquire the lock, waiting cooperatively in FIFO order when contended.
    ///
    /// Terminal reactor shutdown cancels a pending untimed acquisition with its
    /// task rather than returning a value. Use [`Self::acquire_before`] when the
    /// caller needs an observable `None` outcome for deadline expiry or shutdown.
    pub async fn acquire(&self) -> LockResult<'_, T> {
        self.acquire_internal(&self.lock_sync).await;

        LockResult {
            lock: self,
            // SAFETY: acquire_internal() returned only after the fast-path CAS
            // or a policy-specific releaser transferred exclusive ownership
            // and published Granted with Release ordering, observed by the
            // waiter with Acquire ordering.
            data: unsafe { &mut *self.data.get() },
        }
    }

    /// Acquire before a monotonic deadline, in FIFO order among queued waiters.
    ///
    /// A timed-out or dropped waiter cancels its queue entry. If ownership
    /// transfer has already claimed that entry, a drop guard accepts and
    /// immediately releases the lock, so cancellation can never strand the
    /// lock in the owned state. A grant that arrives at or after `deadline`
    /// is likewise accepted and immediately released before this method
    /// returns `None`; `None` therefore does not imply that ownership was
    /// never transferred to this waiter. Terminal reactor shutdown can also
    /// interrupt a release-handshake backoff and return `None` before the
    /// deadline; callers that distinguish shutdown from timeout must consult
    /// their lifecycle state. The uncontended fast path may acquire before a
    /// concurrently publishing waiter, and a recoverable scheduler retry
    /// rejoins at the queue tail. The release-handshake backoff uses the
    /// reactor's monotonic delay queue.
    #[must_use]
    pub async fn acquire_before(&self, deadline: Instant) -> Option<LockResult<'_, T>> {
        if !self
            .acquire_internal_with_deadline(&self.lock_sync, Some(deadline))
            .await
        {
            return None;
        }

        Some(LockResult {
            lock: self,
            // SAFETY: the shared acquisition path returned true only after the
            // fast-path CAS or a releaser transferred exclusive ownership and
            // the deadline acceptance check retained it.
            data: unsafe { &mut *self.data.get() },
        })
    }
}

impl<T: ?Sized> Lock<T> for FairLock<T> {
    fn release(&self) {
        self.lock_sync.release_owned_to_waiter();
    }
}

// SAFETY: FairLock<T> is Send when T: Send because the Acquire/Release
// `LockSync<Arc<LockWaiter>>` state machine transfers exclusive
// ownership of T between threads. Its queue carries only Arc-backed waiter
// state; each waiter transfers/cancels ownership through its atomic state and
// wakes through CooperativeWaitOneSignaler's seven-state atomic handshake. That
// signal sends only a generational parked ID to the assigned ReactorRemote; the
// non-Send FutureRuntime never leaves its owner.
unsafe impl<T: ?Sized + Send> Send for FairLock<T> {}
// SAFETY: The same atomic/queue chain serializes successive cross-thread
// releases, and mutual exclusion permits only one thread to access T. T: Sync
// is not required (matching std::sync::Mutex semantics).
unsafe impl<T: ?Sized + Send> Sync for FairLock<T> {}

// Implements Synchronization Unfair Lock.
//
pub struct CooperativeUnfairLock<T: ?Sized>(ArcPointer<UnfairLock<T>>);

impl<T> CooperativeUnfairLock<T> {
    pub fn new(data: T) -> Self {
        Self(ArcPointer::new(UnfairLock::new(data)))
    }
}

impl<T: ?Sized> Clone for CooperativeUnfairLock<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T: ?Sized> Deref for CooperativeUnfairLock<T> {
    type Target = UnfairLock<T>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

pub struct UnfairLock<T: ?Sized> {
    lock_sync: LockSync<Arc<LockWaiter>>,
    external_waiting_futures: RefCell<Vec<Arc<LockWaiter>>>,
    data: UnsafeCell<T>,
}

// UnfairLock.
//
impl<T> UnfairLock<T> {
    fn new(data: T) -> Self {
        UnfairLock {
            lock_sync: LockSync::new(),
            external_waiting_futures: RefCell::new(vec![]),
            data: UnsafeCell::new(data),
        }
    }

    #[must_use]
    pub fn try_acquire(&self) -> Option<LockResult<'_, T>> {
        match self.lock_sync.try_acquire_owner() {
            true => Some(LockResult {
                lock: self,
                // SAFETY: We just acquired ownership via successful CAS in
                // try_acquire_owner(), guaranteeing exclusive access to the
                // UnsafeCell contents.
                data: unsafe { &mut *self.data.get() },
            }),
            false => None,
        }
    }

    #[must_use]
    /// Acquire using the random-waiter policy.
    ///
    /// Deadline-bounded `acquire_before` is intentionally available only on
    /// [`FairLock`], where its queued-order contract is well defined.
    pub async fn acquire(&self) -> LockResult<'_, T> {
        self.acquire_internal(&self.lock_sync).await;

        LockResult {
            lock: self,
            // SAFETY: acquire_internal() completed, meaning we own the lock
            // and have exclusive access to the UnsafeCell contents.
            data: unsafe { &mut *self.data.get() },
        }
    }
}

impl<T: Sized> Lock<T> for UnfairLock<T> {
    fn release(&self) {
        run_release_owned_to_waiter(self);
    }
}

impl<T: ?Sized> ReleaseOwnedToWaiter for UnfairLock<T> {
    type Waiter = Arc<LockWaiter>;

    fn begin_release(&self) {
        self.lock_sync.start_release();
    }

    fn next_claimed_waiter(&self) -> Option<Self::Waiter> {
        loop {
            let candidate = {
                let mut waiters = self.external_waiting_futures.borrow_mut();
                while let Some(waiter) = self.lock_sync.external_waiting_futures.pop() {
                    waiters.push(waiter);
                }
                waiters.retain(|waiter| waiter.state() != LockWaiterState::Cancelled);
                if waiters.is_empty() {
                    None
                } else {
                    let random_index = rand::rng().random_range(0..waiters.len());
                    Some(waiters.swap_remove(random_index))
                }
            };
            match candidate {
                Some(waiter) if waiter.try_claim() => return Some(waiter),
                Some(_) => continue,
                None => return None,
            }
        }
    }

    fn retain_ownership(&self) {
        self.lock_sync.transfer_ownership();
    }

    fn finish_release_without_waiter(&self) {
        self.lock_sync.finish_release();
    }
}

// SAFETY: UnfairLock<T> transfers exclusive ownership through
// `LockSync<Arc<LockWaiter>>`'s Acquire/Release state. Its queued
// waiters use a cancellable ownership handshake and send only a generational
// parked ID through ReactorRemote, never the non-Send runtime. The RefCell
// waiters field is touched only by release() while ownership is exclusive.
unsafe impl<T: ?Sized + Send> Send for UnfairLock<T> {}
// SAFETY: The same state/SegQueue/atomic-signaler chain serializes ownership
// transfers, so only one thread accesses T and the RefCell waiters at a time.
unsafe impl<T: ?Sized + Send> Sync for UnfairLock<T> {}

// Implements Synchronization Reactor-Aware Lock.
// Selects the waiter on the least loaded reactor.
//
pub struct CooperativeReactorAwareLock<T: ?Sized>(ArcPointer<ReactorAwareLock<T>>);

impl<T> CooperativeReactorAwareLock<T> {
    pub fn new(data: T) -> Self {
        Self(ArcPointer::new(ReactorAwareLock::new(data)))
    }
}

impl<T: ?Sized> Clone for CooperativeReactorAwareLock<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T: ?Sized> Deref for CooperativeReactorAwareLock<T> {
    type Target = ReactorAwareLock<T>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

pub struct ReactorAwareLock<T: ?Sized> {
    lock_sync: LockSync<Arc<LockWaiter>>,
    external_waiting_futures: RefCell<Vec<Arc<LockWaiter>>>,
    /// Round-based scan counter. When 0, starts new round with current waiter count.
    /// Decrements each release, limiting scan window to prevent starvation.
    scan_counter: RefCell<usize>,
    data: UnsafeCell<T>,
}

// ReactorAwareLock.
//
impl<T> ReactorAwareLock<T> {
    fn new(data: T) -> Self {
        ReactorAwareLock {
            lock_sync: LockSync::new(),
            external_waiting_futures: RefCell::new(vec![]),
            scan_counter: RefCell::new(0),
            data: UnsafeCell::new(data),
        }
    }

    #[must_use]
    pub fn try_acquire(&self) -> Option<LockResult<'_, T>> {
        match self.lock_sync.try_acquire_owner() {
            true => Some(LockResult {
                lock: self,
                // SAFETY: We just acquired ownership via successful CAS in
                // try_acquire_owner(), guaranteeing exclusive access to the
                // UnsafeCell contents.
                data: unsafe { &mut *self.data.get() },
            }),
            false => None,
        }
    }

    #[must_use]
    /// Acquire using the least-loaded-reactor policy.
    ///
    /// Deadline-bounded `acquire_before` is intentionally available only on
    /// [`FairLock`], where its queued-order contract is well defined.
    pub async fn acquire(&self) -> LockResult<'_, T> {
        self.acquire_internal(&self.lock_sync).await;

        LockResult {
            lock: self,
            // SAFETY: acquire_internal() completed, meaning we own the lock
            // and have exclusive access to the UnsafeCell contents.
            data: unsafe { &mut *self.data.get() },
        }
    }
}

impl<T: ?Sized> ReactorAwareLock<T> {
    /// Claim one waiter already removed from the current scan window.
    ///
    /// A cancellation can win after the retain pass but before this CAS. That
    /// waiter still consumed one slot from the current round, so account for it
    /// exactly like a cancelled tombstone removed during the retain pass.
    fn try_claim_scanned_waiter(&self, waiter: &LockWaiter) -> bool {
        if waiter.try_claim() {
            true
        } else {
            let mut counter = self.scan_counter.borrow_mut();
            *counter = counter.saturating_sub(1);
            false
        }
    }
}

impl<T: Sized> Lock<T> for ReactorAwareLock<T> {
    fn release(&self) {
        run_release_owned_to_waiter(self);
    }
}

impl<T: ?Sized> ReleaseOwnedToWaiter for ReactorAwareLock<T> {
    type Waiter = Arc<LockWaiter>;

    fn begin_release(&self) {
        self.lock_sync.start_release();
    }

    fn next_claimed_waiter(&self) -> Option<Self::Waiter> {
        loop {
            let candidate = {
                let mut waiters = self.external_waiting_futures.borrow_mut();
                // Only entries already inside the current scan window belong
                // to this anti-starvation round. Newly drained tail entries and
                // older entries beyond the window must not shorten the round.
                let scan_window = (*self.scan_counter.borrow()).min(waiters.len());
                while let Some(waiter) = self.lock_sync.external_waiting_futures.pop() {
                    waiters.push(waiter);
                }
                let mut index = 0;
                let mut removed_in_window = 0usize;
                waiters.retain(|waiter| {
                    let live = waiter.state() != LockWaiterState::Cancelled;
                    if !live && index < scan_window {
                        removed_in_window += 1;
                    }
                    index += 1;
                    live
                });
                if removed_in_window != 0 {
                    let mut counter = self.scan_counter.borrow_mut();
                    *counter = counter.saturating_sub(removed_in_window);
                }
                if waiters.is_empty() {
                    self.scan_counter.replace(0);
                    None
                } else {
                    let mut counter = self.scan_counter.borrow_mut();
                    if *counter == 0 {
                        *counter = waiters.len();
                    }
                    let scan_window = (*counter).min(waiters.len());
                    let best_index = waiters
                        .iter()
                        .take(scan_window)
                        .enumerate()
                        .min_by_key(|(_, waiter)| {
                            waiter
                                .wake
                                .assigned_reactor()
                                .map(|reactor| reactor.external_queue_len())
                                .unwrap_or(usize::MAX)
                        })
                        .map(|(index, _)| index)
                        .expect("a nonempty waiter set has a least-loaded entry");
                    Some(waiters.swap_remove(best_index))
                }
            };
            match candidate {
                Some(waiter) if self.try_claim_scanned_waiter(&waiter) => return Some(waiter),
                Some(_) => continue,
                None => return None,
            }
        }
    }

    fn retain_ownership(&self) {
        self.lock_sync.transfer_ownership();
    }

    fn before_grant_publish(&self) {
        let mut counter = self.scan_counter.borrow_mut();
        *counter = counter.saturating_sub(1);
    }

    fn finish_release_without_waiter(&self) {
        self.lock_sync.finish_release();
    }
}

// SAFETY: ReactorAwareLock<T> transfers exclusive ownership through
// `LockSync<Arc<LockWaiter>>`'s Acquire/Release state. Cross-thread
// waiters use a cancellable ownership handshake and send only a generational
// parked ID through ReactorRemote; the non-Send runtime stays owner-local. The
// RefCell fields are touched only by release() under exclusive ownership.
unsafe impl<T: ?Sized + Send> Send for ReactorAwareLock<T> {}
// SAFETY: The same state/queue/signaler chain serializes transfers, so only one
// thread accesses T and the RefCell fields at a time.
unsafe impl<T: ?Sized + Send> Sync for ReactorAwareLock<T> {}

// Lock result.
//
pub struct LockResult<'a, T: ?Sized> {
    lock: &'a dyn Lock<T>,
    pub(super) data: &'a mut T,
}

impl<T: ?Sized> Deref for LockResult<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        self.data
    }
}

impl<T: ?Sized> DerefMut for LockResult<'_, T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.data
    }
}

impl<T: ?Sized> Drop for LockResult<'_, T> {
    fn drop(&mut self) {
        self.lock.release();
    }
}

#[cfg(all(test, not(loom)))]
mod cancellation_state_tests {
    use std::cell::Cell;
    use std::collections::VecDeque;
    use std::time::Duration;

    use super::*;
    use starfish_core::preemptive_synchronization::future_extension::FutureExtension;

    #[test]
    fn stalled_release_backoff_is_capped_and_diagnostics_decay() {
        let mut rounds = 0;
        let mut next_diagnostic_round = RELEASE_HANDSHAKE_DIAGNOSTIC_BACKOFFS;
        let mut delay = RELEASE_HANDSHAKE_BACKOFF;
        let mut diagnostics = Vec::new();

        for _ in 0..=(RELEASE_HANDSHAKE_DIAGNOSTIC_BACKOFFS * 2) {
            let (current_delay, diagnostic) =
                next_release_handshake_backoff(&mut rounds, &mut next_diagnostic_round, &mut delay);
            assert!(current_delay <= MAX_RELEASE_HANDSHAKE_BACKOFF);
            diagnostics.extend(diagnostic);
        }

        assert_eq!(
            diagnostics,
            vec![
                RELEASE_HANDSHAKE_DIAGNOSTIC_BACKOFFS,
                RELEASE_HANDSHAKE_DIAGNOSTIC_BACKOFFS * 2,
            ]
        );
        assert_eq!(delay, MAX_RELEASE_HANDSHAKE_BACKOFF);
    }

    #[test]
    fn claimed_cancellation_deterministically_declines_the_grant() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let (_, signaler) = Reactor::with_local(|reactor| reactor.create_wait_one());
            let waiter = Arc::new(LockWaiter::new(signaler));

            assert!(waiter.try_claim());
            assert_eq!(waiter.state(), LockWaiterState::Claimed);
            assert!(waiter.cancel_after_claim());
            assert_eq!(waiter.state(), LockWaiterState::CancelledAfterClaim);
            let bookkeeping_ran = Cell::new(false);
            assert!(!Arc::clone(&waiter).grant_with(|| bookkeeping_ran.set(true)));
            assert!(bookkeeping_ran.get());
            assert_eq!(waiter.state(), LockWaiterState::Cancelled);
        });

        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn shared_release_runs_policy_bookkeeping_before_each_grant_attempt() {
        #[derive(Clone, Copy)]
        struct SyntheticWaiter {
            grant_succeeds: bool,
        }

        impl QueuedWaiter for SyntheticWaiter {
            fn try_claim(&self) -> bool {
                true
            }

            fn grant_with<F: FnOnce()>(self, before_publish: F) -> bool {
                before_publish();
                self.grant_succeeds
            }
        }

        struct SyntheticRelease {
            waiters: RefCell<VecDeque<SyntheticWaiter>>,
            grant_publication_attempts: Cell<usize>,
        }

        impl ReleaseOwnedToWaiter for SyntheticRelease {
            type Waiter = SyntheticWaiter;

            fn begin_release(&self) {}

            fn next_claimed_waiter(&self) -> Option<Self::Waiter> {
                self.waiters.borrow_mut().pop_front()
            }

            fn retain_ownership(&self) {}

            fn before_grant_publish(&self) {
                self.grant_publication_attempts
                    .set(self.grant_publication_attempts.get() + 1);
            }

            fn finish_release_without_waiter(&self) {}
        }

        let release = SyntheticRelease {
            waiters: RefCell::new(VecDeque::from([
                SyntheticWaiter {
                    grant_succeeds: false,
                },
                SyntheticWaiter {
                    grant_succeeds: true,
                },
            ])),
            grant_publication_attempts: Cell::new(0),
        };

        run_release_owned_to_waiter(&release);

        assert_eq!(release.grant_publication_attempts.get(), 2);
        assert!(release.waiters.borrow().is_empty());
    }

    #[test]
    fn dropping_a_guard_after_grant_releases_transferred_ownership() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let lock = FairLock::new(0usize);
            lock.lock_sync
                .state
                .store(LockState::Owned as u8, Ordering::Release);
            let (wake_waiter, signaler) = Reactor::with_local(|reactor| reactor.create_wait_one());
            let waiter = Arc::new(LockWaiter::new(signaler));
            waiter
                .state
                .state
                .store(LockWaiterState::Granted as u8, Ordering::Release);

            drop(LockQueueGuard {
                lock: &lock,
                lock_sync: &lock.lock_sync,
                waiter,
                wake_waiter,
                armed: true,
                marker: std::marker::PhantomData,
            });

            assert_eq!(lock.lock_sync.state(), LockState::None);
            assert!(lock.try_acquire().is_some());
        });

        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn a_lock_observed_after_its_deadline_is_released_before_returning_none() {
        let lock = FairLock::new(0usize);
        assert!(lock.lock_sync.try_acquire_owner());

        assert!(!lock.accept_acquired_ownership(Some(Instant::now() - Duration::from_millis(1))));
        assert_eq!(lock.lock_sync.state(), LockState::None);
        assert!(lock.try_acquire().is_some());
    }

    #[test]
    fn settling_an_idle_cancelled_deadline_waiter_drains_its_tombstone() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let lock = FairLock::new(0usize);
            let (_, signaler) = Reactor::with_local(|reactor| reactor.create_wait_one());
            let waiter = Arc::new(LockWaiter::new(signaler));
            lock.lock_sync.external_waiting_futures.push(waiter.clone());

            assert!(waiter.cancel());
            lock.settle_cancelled_waiter(&lock.lock_sync);

            assert!(lock.lock_sync.external_waiting_futures.is_empty());
            assert_eq!(lock.lock_sync.state(), LockState::None);
            assert!(lock.try_acquire().is_some());
        });

        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn reactor_aware_cancelled_tombstones_do_not_consume_the_scan_round() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let lock = ReactorAwareLock::new(0usize);
            let owner = lock.try_acquire().unwrap();
            let (_, cancelled_signaler) = Reactor::with_local(|reactor| reactor.create_wait_one());
            let (_, live_signaler) = Reactor::with_local(|reactor| reactor.create_wait_one());
            let cancelled = Arc::new(LockWaiter::new(cancelled_signaler));
            let live = Arc::new(LockWaiter::new(live_signaler));

            lock.lock_sync
                .external_waiting_futures
                .push(cancelled.clone());
            lock.lock_sync.external_waiting_futures.push(live.clone());
            assert!(cancelled.cancel());

            drop(owner);

            assert_eq!(live.state(), LockWaiterState::Granted);
            assert_eq!(
                *lock.scan_counter.borrow(),
                0,
                "removing the tombstone leaves one live waiter, which completes this round"
            );

            // Act as the granted waiter so the synthetic test leaves the lock idle.
            lock.release();
            assert_eq!(lock.lock_sync.state(), LockState::None);
        });

        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn reactor_aware_claim_race_consumes_the_cancelled_scan_slot() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let lock = ReactorAwareLock::new(0usize);
            let (_, signaler) = Reactor::with_local(|reactor| reactor.create_wait_one());
            let cancelled = LockWaiter::new(signaler);

            lock.scan_counter.replace(2);
            assert!(cancelled.cancel());
            assert!(!lock.try_claim_scanned_waiter(&cancelled));
            assert_eq!(
                *lock.scan_counter.borrow(),
                1,
                "a waiter cancelled after selection still consumes its scan-round slot"
            );
        });

        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn unfair_release_eagerly_removes_cancelled_tombstones() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let lock = UnfairLock::new(0usize);
            let owner = lock.try_acquire().unwrap();
            let (_, cancelled_signaler) = Reactor::with_local(|reactor| reactor.create_wait_one());
            let (_, live_signaler) = Reactor::with_local(|reactor| reactor.create_wait_one());
            let cancelled = Arc::new(LockWaiter::new(cancelled_signaler));
            let live = Arc::new(LockWaiter::new(live_signaler));

            lock.lock_sync
                .external_waiting_futures
                .push(cancelled.clone());
            lock.lock_sync.external_waiting_futures.push(live.clone());
            assert!(cancelled.cancel());

            drop(owner);

            assert_eq!(live.state(), LockWaiterState::Granted);
            assert!(lock.external_waiting_futures.borrow().is_empty());

            // Act as the granted waiter so the synthetic test leaves the lock idle.
            lock.release();
            assert_eq!(lock.lock_sync.state(), LockState::None);
        });

        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn reactor_aware_tombstones_outside_the_scan_window_do_not_reset_the_round() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let lock = ReactorAwareLock::new(0usize);
            let owner = lock.try_acquire().unwrap();
            let (_, first_signaler) = Reactor::with_local(|reactor| reactor.create_wait_one());
            let (_, second_signaler) = Reactor::with_local(|reactor| reactor.create_wait_one());
            let (_, cancelled_signaler) = Reactor::with_local(|reactor| reactor.create_wait_one());
            let first = Arc::new(LockWaiter::new(first_signaler));
            let second = Arc::new(LockWaiter::new(second_signaler));
            let cancelled = Arc::new(LockWaiter::new(cancelled_signaler));

            lock.lock_sync.external_waiting_futures.push(first.clone());
            lock.lock_sync.external_waiting_futures.push(second.clone());
            lock.lock_sync
                .external_waiting_futures
                .push(cancelled.clone());
            lock.scan_counter.replace(1);
            assert!(cancelled.cancel());

            drop(owner);

            assert_eq!(first.state(), LockWaiterState::Granted);
            assert_eq!(second.state(), LockWaiterState::Waiting);
            assert_eq!(
                *lock.scan_counter.borrow(),
                0,
                "the out-of-window tombstone must not start a fresh scan round"
            );

            // Act as each granted waiter so the synthetic test leaves the lock idle.
            lock.release();
            assert_eq!(second.state(), LockWaiterState::Granted);
            lock.release();
            assert_eq!(lock.lock_sync.state(), LockState::None);
        });

        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn terminal_drain_drops_an_actually_parked_plain_fair_waiter() {
        let reactor = Reactor::new();
        let lock = CooperativeFairLock::new(0usize);
        let owner = lock.try_acquire().expect("fresh lock must be acquirable");
        let waiting_lock = lock.clone();
        let waiting = reactor.spawn_with_result(async move {
            drop(waiting_lock.acquire().await);
        });
        let cleanup = reactor.spawn_with_result(async {
            crate::reactor::cooperative_yield().await;
            Reactor::with_local(|reactor| {
                reactor.stop_accepting_external_futures();
                assert!(reactor.drain_terminated_futures().is_none());
            });
        });

        reactor.run();
        assert_eq!(lock.lock_sync.external_waiting_futures.len(), 1);
        cleanup.unwrap_result();
        drop(waiting);

        drop(owner);
        assert!(lock.try_acquire().is_some());
    }

    #[test]
    fn terminal_drain_drops_an_actually_parked_deadline_fair_waiter() {
        let reactor = Reactor::new();
        let lock = CooperativeFairLock::new(0usize);
        let owner = lock.try_acquire().expect("fresh lock must be acquirable");
        let waiting_lock = lock.clone();
        let waiting = reactor.spawn_with_result(async move {
            drop(
                waiting_lock
                    .acquire_before(Instant::now() + Duration::from_secs(30))
                    .await,
            );
        });
        let cleanup = reactor.spawn_with_result(async {
            crate::reactor::cooperative_yield().await;
            Reactor::with_local(|reactor| {
                reactor.stop_accepting_external_futures();
                assert!(reactor.drain_terminated_futures().is_none());
            });
        });

        reactor.run();
        assert_eq!(lock.lock_sync.external_waiting_futures.len(), 1);
        cleanup.unwrap_result();
        drop(waiting);

        drop(owner);
        assert!(lock.try_acquire().is_some());
    }

    #[test]
    fn cancelling_during_release_never_spins_on_the_releaser() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let lock = FairLock::new(0usize);
            assert!(lock.lock_sync.try_acquire_owner());
            lock.lock_sync.start_release();

            let (_, signaler) = Reactor::with_local(|reactor| reactor.create_wait_one());
            let waiter = Arc::new(LockWaiter::new(signaler));
            lock.lock_sync.external_waiting_futures.push(waiter.clone());
            assert!(waiter.cancel());

            lock.settle_cancelled_waiter(&lock.lock_sync);
            assert_eq!(lock.lock_sync.state(), LockState::Releasing);
            assert!(!lock.lock_sync.external_waiting_futures.is_empty());

            lock.lock_sync.finish_release();
            lock.settle_cancelled_waiter(&lock.lock_sync);
            assert!(lock.lock_sync.external_waiting_futures.is_empty());
            assert_eq!(lock.lock_sync.state(), LockState::None);
        });

        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn acquire_before_honors_deadline_while_release_handshake_is_stalled() {
        let reactor = Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let lock = FairLock::new(0usize);
            lock.lock_sync
                .state
                .store(LockState::Releasing as u8, Ordering::Release);

            let deadline = Instant::now() + Duration::from_millis(5);
            assert!(lock.acquire_before(deadline).await.is_none());

            // Complete the synthetic release and drain the timed-out waiter so
            // the test also pins the armed guard's tombstone cleanup.
            lock.lock_sync.finish_release();
            lock.settle_cancelled_waiter(&lock.lock_sync);
            assert!(lock.lock_sync.external_waiting_futures.is_empty());
            assert_eq!(lock.lock_sync.state(), LockState::None);
        });

        reactor.run();
        task.unwrap_result();
    }

    #[test]
    fn terminal_shutdown_interrupts_deadline_release_handshake_backoff() {
        let reactor = Reactor::new();
        let deadline = Instant::now() + Duration::from_secs(30);
        let task = reactor.spawn_with_result(async move {
            let lock = FairLock::new(0usize);
            lock.lock_sync
                .state
                .store(LockState::Releasing as u8, Ordering::Release);

            assert!(lock.acquire_before(deadline).await.is_none());

            lock.lock_sync.finish_release();
            lock.settle_cancelled_waiter(&lock.lock_sync);
            assert!(lock.lock_sync.external_waiting_futures.is_empty());
            assert_eq!(lock.lock_sync.state(), LockState::None);
        });

        reactor.request_terminal_shutdown();
        reactor.run();

        task.unwrap_result();
        assert!(Instant::now() < deadline);
    }
}

#[cfg(all(test, loom))]
mod loom_model_tests {
    use std::collections::VecDeque;

    use loom::model::Builder;
    use loom::sync::atomic::{AtomicBool, AtomicU8, Ordering};
    use loom::sync::{Arc, Mutex};
    use loom::thread;

    use super::{
        LockState, LockWaiterAtomicState, LockWaiterState, QueuedWaiter, ReleaseOwnedToWaiter,
        run_release_owned_to_waiter,
    };

    impl QueuedWaiter for Arc<LockWaiterAtomicState> {
        fn try_claim(&self) -> bool {
            LockWaiterAtomicState::try_claim(self)
        }

        fn grant_with<F: FnOnce()>(self, before_publish: F) -> bool {
            before_publish();
            LockWaiterAtomicState::grant(&self)
        }
    }

    fn check_model(model: impl Fn() + Send + Sync + 'static) {
        let mut builder = Builder::new();
        builder.max_branches = 10_000;
        builder.check(model);
    }

    #[test]
    fn cancellation_and_grant_never_strand_lock_ownership() {
        check_model(|| {
            let waiter = Arc::new(LockWaiterAtomicState::new());
            // True means the releasing owner still owns the lock; false means
            // a live waiter received it.
            let releasing_owner_retains_lock = Arc::new(AtomicBool::new(true));

            let release_waiter = Arc::clone(&waiter);
            let release_owner = Arc::clone(&releasing_owner_retains_lock);
            let release = thread::spawn(move || {
                if release_waiter.try_claim() && release_waiter.grant() {
                    release_owner.store(false, Ordering::Release);
                }
            });

            let cancel_waiter = Arc::clone(&waiter);
            let cancel = thread::spawn(move || {
                if !cancel_waiter.cancel() {
                    let _ = cancel_waiter.cancel_after_claim();
                }
            });

            release.join().unwrap();
            cancel.join().unwrap();

            match waiter.state() {
                LockWaiterState::Granted => {
                    assert!(!releasing_owner_retains_lock.load(Ordering::Acquire));
                }
                LockWaiterState::Cancelled => {
                    assert!(releasing_owner_retains_lock.load(Ordering::Acquire));
                }
                state => panic!("non-terminal modeled lock-waiter state {state:?}"),
            }
        });
    }

    #[test]
    fn granted_is_not_observable_until_policy_bookkeeping_finishes() {
        check_model(|| {
            let waiter = Arc::new(LockWaiterAtomicState::new());
            assert!(waiter.try_claim());

            let bookkeeping_active = Arc::new(AtomicBool::new(false));
            let nested_release_during_bookkeeping = Arc::new(AtomicBool::new(false));

            let grant_waiter = Arc::clone(&waiter);
            let grant_bookkeeping = Arc::clone(&bookkeeping_active);
            let grant = thread::spawn(move || {
                assert!(grant_waiter.grant_with(|| {
                    grant_bookkeeping.store(true, Ordering::Release);
                    thread::yield_now();
                    grant_bookkeeping.store(false, Ordering::Release);
                }));
            });

            let observe_waiter = Arc::clone(&waiter);
            let observe_bookkeeping = Arc::clone(&bookkeeping_active);
            let observed_nested_release = Arc::clone(&nested_release_during_bookkeeping);
            let observer = thread::spawn(move || {
                loop {
                    match observe_waiter.state() {
                        LockWaiterState::Claimed => thread::yield_now(),
                        LockWaiterState::Granted => {
                            if observe_bookkeeping.load(Ordering::Acquire) {
                                observed_nested_release.store(true, Ordering::Release);
                            }
                            return;
                        }
                        state => panic!("unexpected modeled waiter state {state:?}"),
                    }
                }
            });

            grant.join().unwrap();
            observer.join().unwrap();
            assert!(!nested_release_during_bookkeeping.load(Ordering::Acquire));
        });
    }

    /// Minimal Loom-backed projection of the production `LockSync` protocol.
    ///
    /// Crossbeam's queue is not instrumented by Loom, so the model uses a Loom
    /// mutex solely for queue publication/pop while preserving the production
    /// atomic owner and waiter transitions. This covers the composite property
    /// that matters: a release racing cancellation and a direct acquirer can
    /// finish owned only by a live grantee/acquirer, never by a tombstone.
    struct ModeledLockSync {
        waiters: Mutex<VecDeque<Arc<LockWaiterAtomicState>>>,
        state: AtomicU8,
    }

    impl ModeledLockSync {
        fn new_owned() -> Self {
            Self {
                waiters: Mutex::new(VecDeque::new()),
                state: AtomicU8::new(LockState::Owned as u8),
            }
        }

        fn state(&self) -> LockState {
            LockState::from_u8(self.state.load(Ordering::Acquire))
        }

        fn enqueue(&self, waiter: Arc<LockWaiterAtomicState>) {
            self.waiters.lock().unwrap().push_back(waiter);
        }

        fn try_acquire_owner(&self) -> bool {
            self.try_acquire_owner_or_state().is_ok()
        }

        fn try_acquire_owner_or_state(&self) -> Result<(), LockState> {
            self.state
                .compare_exchange(
                    LockState::None as u8,
                    LockState::Owned as u8,
                    Ordering::Acquire,
                    Ordering::Acquire,
                )
                .map(|_| ())
                .map_err(LockState::from_u8)
        }

        fn release_owned_to_waiter(&self) {
            run_release_owned_to_waiter(self);
        }

        fn drain_cancelled_if_idle(&self) {
            if self.try_acquire_owner() {
                self.release_owned_to_waiter();
            }
        }
    }

    impl ReleaseOwnedToWaiter for ModeledLockSync {
        type Waiter = Arc<LockWaiterAtomicState>;

        fn begin_release(&self) {
            self.state
                .store(LockState::Releasing as u8, Ordering::Release);
        }

        fn next_claimed_waiter(&self) -> Option<Self::Waiter> {
            while let Some(waiter) = self.waiters.lock().unwrap().pop_front() {
                if waiter.try_claim() {
                    return Some(waiter);
                }
            }
            None
        }

        fn retain_ownership(&self) {
            self.state.store(LockState::Owned as u8, Ordering::Release);
        }

        fn finish_release_without_waiter(&self) {
            self.state.store(LockState::None as u8, Ordering::Release);
        }
    }

    #[test]
    fn composite_release_cancel_and_reacquire_never_leave_tombstone_owned() {
        check_model(|| {
            let lock = Arc::new(ModeledLockSync::new_owned());
            let waiter = Arc::new(LockWaiterAtomicState::new());
            lock.enqueue(Arc::clone(&waiter));
            let direct_owner_live = Arc::new(AtomicBool::new(false));

            let release_lock = Arc::clone(&lock);
            let release = thread::spawn(move || release_lock.release_owned_to_waiter());

            let cancel_lock = Arc::clone(&lock);
            let cancel_waiter = Arc::clone(&waiter);
            let cancel = thread::spawn(move || {
                if !cancel_waiter.cancel() {
                    let _ = cancel_waiter.cancel_after_claim();
                }
                cancel_lock.drain_cancelled_if_idle();
            });

            let acquire_lock = Arc::clone(&lock);
            let acquire_live = Arc::clone(&direct_owner_live);
            let acquire = thread::spawn(move || {
                if acquire_lock.try_acquire_owner() {
                    acquire_live.store(true, Ordering::Release);
                }
            });

            release.join().unwrap();
            cancel.join().unwrap();
            acquire.join().unwrap();

            match lock.state() {
                LockState::None => {}
                LockState::Owned => assert!(
                    waiter.state() == LockWaiterState::Granted
                        || direct_owner_live.load(Ordering::Acquire),
                    "modeled lock ownership must belong to a live waiter/acquirer"
                ),
                LockState::Releasing => panic!("modeled release must reach a terminal state"),
            }
            assert!(!matches!(
                waiter.state(),
                LockWaiterState::Claimed | LockWaiterState::CancelledAfterClaim
            ));
        });
    }

    #[test]
    fn enqueue_after_an_empty_pop_cannot_strand_a_waiter_on_an_idle_lock() {
        check_model(|| {
            let lock = Arc::new(ModeledLockSync::new_owned());
            let waiter = Arc::new(LockWaiterAtomicState::new());

            // The acquisition fast path observed the original owner before it
            // published its waiter. From here Loom may let the releaser pop an
            // empty queue before, during, or after that publication.
            assert_eq!(lock.try_acquire_owner_or_state(), Err(LockState::Owned));

            let release_lock = Arc::clone(&lock);
            let release = thread::spawn(move || release_lock.release_owned_to_waiter());

            let settle_lock = Arc::clone(&lock);
            let settle_waiter = Arc::clone(&waiter);
            let settle = thread::spawn(move || {
                settle_lock.enqueue(settle_waiter);
                loop {
                    match settle_lock.try_acquire_owner_or_state() {
                        Ok(()) => {
                            settle_lock.release_owned_to_waiter();
                            return;
                        }
                        Err(LockState::Owned) => return,
                        Err(LockState::Releasing) => thread::yield_now(),
                        Err(LockState::None) => unreachable!(
                            "a strong None-to-Owned compare-exchange cannot fail while observing None"
                        ),
                    }
                }
            });

            release.join().unwrap();
            settle.join().unwrap();

            assert_eq!(waiter.state(), LockWaiterState::Granted);
            assert_eq!(lock.state(), LockState::Owned);
        });
    }
}
