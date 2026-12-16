//! Multi-waiter cooperative event future.
//!
//! Provides `EventFuture` (wrapped as `CooperativeEventFuture`) for tasks assigned
//! to one reactor. Signaling reschedules every waiter on that assigned reactor;
//! when waiters are parked, owner affinity is validated before the signaled
//! state is changed.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::ptr;
use std::sync::Arc;
use std::task::{Context, Poll};

use crate::rc_pointer::RcPointer;
use crate::reactor::{ParkedFutureId, Reactor, ReactorAssigned, ReactorRemote, ScheduleReason};

// Implements EventFuture.
//
pub type CooperativeEventFuture = RcPointer<EventFuture>;

/// Multi-waiter cooperative event.
///
/// Await the event through [`EventFuture::cooperative_wait`]. The returned
/// per-await guard owns the scheduler registration, so dropping one pending
/// branch cannot leave a stale `EventWait` reason behind or disturb another
/// waiter for the same event.
pub struct EventFuture {
    reactor: Option<Arc<ReactorRemote>>,
    waiting_futures: RefCell<VecDeque<ParkedFutureId>>,
    is_signaled: Cell<bool>,
    next_wait_key: Cell<u64>,
}

impl EventFuture {
    pub fn new(reactor: &Reactor) -> Self {
        EventFuture {
            reactor: Some(reactor.remote()),
            waiting_futures: RefCell::new(VecDeque::default()),
            is_signaled: Cell::new(false),
            next_wait_key: Cell::new(1),
        }
    }

    pub fn new_no_reactor() -> Self {
        EventFuture {
            reactor: None,
            waiting_futures: RefCell::new(VecDeque::default()),
            is_signaled: Cell::new(false),
            next_wait_key: Cell::new(1),
        }
    }

    pub(crate) fn add_to_waiting(&self, parked_id: ParkedFutureId) {
        self.waiting_futures.borrow_mut().push_back(parked_id);
    }

    fn next_wait_key(&self) -> u64 {
        let key = self.next_wait_key.get();
        let next = key.wrapping_add(1);
        // Zero is skipped only to keep diagnostics easy to read. Keys scope
        // one currently published schedule reason; wrapping cannot retain
        // stale registrations or allocate per-key state.
        self.next_wait_key.set(if next == 0 { 1 } else { next });
        key
    }

    fn poll_wait(&self, wait_key: u64) -> Poll<()> {
        if self.is_signaled.get() {
            Poll::Ready(())
        } else {
            Reactor::with_local(|reactor| {
                if let Some(remote) = self.assigned_reactor() {
                    assert!(
                        reactor.owns_remote(remote),
                        "EventFuture must be awaited on its assigned reactor"
                    );
                }
                reactor.set_schedule_reason(ScheduleReason::EventWait {
                    event_future_ptr: ptr::from_ref(self),
                    wait_key,
                });
            });
            Poll::Pending
        }
    }

    /// Signals the event and reschedules all parked waiters.
    ///
    /// # Panics
    ///
    /// Panics when parked waiters exist and the event is signaled outside its
    /// assigned reactor.
    pub fn signal(&self) {
        let has_waiters = !self.waiting_futures.borrow().is_empty();
        if let Some(remote) = self.assigned_reactor()
            && has_waiters
        {
            assert!(
                Reactor::has_local_instance(),
                "EventFuture must be signaled on its assigned reactor"
            );
            Reactor::with_local(|reactor| {
                assert!(
                    reactor.owns_remote(remote),
                    "EventFuture must be signaled on its assigned reactor"
                );
            });
        }

        self.is_signaled.set(true);

        if has_waiters && self.assigned_reactor().is_some() {
            // Move waiters to the active futures.
            // Enqueue waiting futures in the reactor.
            //
            Reactor::with_local(|reactor| {
                reactor.enqueue_parked_futures(&mut self.waiting_futures.borrow_mut());
            });
        }
    }
}

impl ReactorAssigned for EventFuture {
    fn assigned_reactor(&self) -> Option<&ReactorRemote> {
        self.reactor.as_deref()
    }
}

// Release builds retain this drop glue because clearing a matching borrowed
// schedule reason is required for pointer safety. The owner-TLS lookup is
// skipped when no local reactor exists.
impl Drop for EventFuture {
    fn drop(&mut self) {
        if Reactor::has_local_instance() {
            let event_future_ptr = ptr::from_ref(self);
            Reactor::with_local(|reactor| {
                if self
                    .assigned_reactor()
                    .is_none_or(|remote| reactor.owns_remote(remote))
                {
                    reactor.clear_event_schedule_reason_for_future(event_future_ptr);
                }
            });
        }

        #[cfg(debug_assertions)]
        {
            // Do not diagnose a non-empty `waiting_futures` list here. Every
            // ordinarily parked waiter owns an RcPointer clone, so the EventFuture
            // cannot reach its final Drop while that waiter remains parked. During
            // terminal cancellation the reactor first detaches the parked runtime
            // from its slot table and then drops it; the final clone may therefore
            // observe its now-stale ID here, but the runtime has already been
            // cancelled rather than stranded.
            // Verify the EventFuture is no longer part of cooperative scheduler.
            //
            match self.assigned_reactor() {
                Some(remote)
                    if Reactor::has_local_instance()
                        && Reactor::with_local(|reactor| reactor.owns_remote(remote)) =>
                {
                    let is_active = Reactor::with_local(|reactor| reactor.is_active_future(self));

                    if is_active {
                        panic!(
                            "Unable to drop EventFuture. The future is still active in the reactor."
                        );
                    }
                }
                None => {
                    // EventFuture was created on preemptive thread without Reactor.
                    //
                }
                Some(_) => {
                    // Dropping from another thread cannot inspect owner-local
                    // scheduler storage; the remote assignment remains valid.
                }
            }
        }
    }
}

impl EventFuture {
    /// Waits until this event is signaled.
    ///
    /// # Panics
    ///
    /// Panics when polled by a reactor other than the one that created the
    /// event.
    pub fn cooperative_wait(&self) -> impl Future<Output = ()> + '_ {
        EventWait {
            event: self,
            wait_key: self.next_wait_key(),
        }
    }
}

struct EventWait<'a> {
    event: &'a EventFuture,
    wait_key: u64,
}

impl Future for EventWait<'_> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Self::Output> {
        self.event.poll_wait(self.wait_key)
    }
}

impl Drop for EventWait<'_> {
    fn drop(&mut self) {
        if Reactor::has_local_instance() {
            let event_future_ptr = ptr::from_ref(self.event);
            Reactor::with_local(|reactor| {
                if self
                    .event
                    .assigned_reactor()
                    .is_none_or(|remote| reactor.owns_remote(remote))
                {
                    reactor.clear_event_schedule_reason(event_future_ptr, self.wait_key);
                }
            });
        }
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use std::cell::Cell;
    use std::future::{Future, poll_fn};
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::pin::Pin;
    use std::rc::Rc;
    use std::task::Poll;

    use super::EventFuture;
    use crate::reactor::Reactor;

    fn panic_message(payload: &(dyn std::any::Any + Send)) -> &str {
        payload
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
            .unwrap_or("non-string panic payload")
    }

    #[test]
    fn no_tls_signal_rejects_before_mutating_event() {
        let owner = Reactor::new();
        let event = owner.create_event();
        let waiter = event.clone();
        let _completion = owner.spawn(async move {
            waiter.cooperative_wait().await;
        });
        owner.run();

        let payload = catch_unwind(AssertUnwindSafe(|| event.signal()))
            .expect_err("a parked event requires its owner-reactor TLS");
        assert_eq!(
            panic_message(payload.as_ref()),
            "EventFuture must be signaled on its assigned reactor"
        );
        assert!(!event.is_signaled.get());

        let valid_signal = event.clone();
        let _owner_completion = owner.spawn(async move {
            valid_signal.signal();
        });
        owner.run();
        assert!(event.is_signaled.get());
        assert!(event.waiting_futures.borrow().is_empty());
    }

    #[test]
    fn wrong_reactor_signal_rejects_before_mutating_event() {
        let owner = Reactor::new();
        let runner = Reactor::new();
        let event = owner.create_event();
        let waiter = event.clone();
        let _completion = owner.spawn(async move {
            waiter.cooperative_wait().await;
        });
        owner.run();

        let invalid_signal = event.clone();
        let _runner_completion = runner.spawn(async move {
            invalid_signal.signal();
        });
        let payload = catch_unwind(AssertUnwindSafe(|| runner.run()))
            .expect_err("a parked event rejects a foreign reactor");
        assert_eq!(
            panic_message(payload.as_ref()),
            "EventFuture must be signaled on its assigned reactor"
        );
        assert!(!event.is_signaled.get());

        let valid_signal = event.clone();
        let _owner_completion = owner.spawn(async move {
            valid_signal.signal();
        });
        owner.run();
        assert!(event.is_signaled.get());
        assert!(event.waiting_futures.borrow().is_empty());
    }

    #[test]
    fn wrong_reactor_wait_rejects_before_parking_event() {
        let owner = Reactor::new();
        let runner = Reactor::new();
        let event = owner.create_event();

        let invalid_waiter = event.clone();
        let _runner_completion = runner.spawn(async move {
            invalid_waiter.cooperative_wait().await;
        });
        let payload = catch_unwind(AssertUnwindSafe(|| runner.run()))
            .expect_err("an event waiter rejects a foreign reactor");
        assert_eq!(
            panic_message(payload.as_ref()),
            "EventFuture must be awaited on its assigned reactor"
        );
        assert!(!event.is_signaled.get());
        assert!(event.waiting_futures.borrow().is_empty());

        let completed = Rc::new(Cell::new(false));
        let valid_waiter = event.clone();
        let completed_waiter = Rc::clone(&completed);
        let _owner_wait = owner.spawn(async move {
            valid_waiter.cooperative_wait().await;
            completed_waiter.set(true);
        });
        owner.run();

        assert!(!completed.get());
        assert_eq!(event.waiting_futures.borrow().len(), 1);

        let valid_signal = event.clone();
        let _owner_signal = owner.spawn(async move {
            valid_signal.signal();
        });
        owner.run();

        assert!(completed.get());
        assert!(event.is_signaled.get());
        assert!(event.waiting_futures.borrow().is_empty());
    }

    #[test]
    fn direct_event_type_remains_constructible_without_reactor() {
        let event = EventFuture::new_no_reactor();
        event.signal();
        assert!(event.is_signaled.get());
    }

    #[test]
    fn multiple_waiters_share_event_without_mutable_aliases() {
        let reactor = Reactor::new();
        let event = reactor.create_event();
        let completions = Rc::new(Cell::new(0));

        for _ in 0..2 {
            let waiter = event.clone();
            let completions = Rc::clone(&completions);
            let _completion = reactor.spawn(async move {
                waiter.cooperative_wait().await;
                completions.set(completions.get() + 1);
            });
        }
        reactor.run();

        let signal = event.clone();
        let _completion = reactor.spawn(async move {
            signal.signal();
        });
        reactor.run();

        assert_eq!(completions.get(), 2);
    }

    #[test]
    fn dropping_one_same_event_guard_preserves_the_surviving_schedule_reason() {
        let reactor = Reactor::new();
        let event = reactor.create_event();
        let completed = Rc::new(Cell::new(false));

        let task_event = event.clone();
        let task_completed = Rc::clone(&completed);
        let _completion = reactor.spawn(async move {
            let mut dropped = Some(Box::pin(task_event.cooperative_wait()));
            let mut survivor = Box::pin(task_event.cooperative_wait());
            let mut first_poll = true;

            poll_fn(|cx| {
                if first_poll {
                    first_poll = false;
                    assert!(matches!(
                        dropped.as_mut().unwrap().as_mut().poll(cx),
                        Poll::Pending
                    ));
                    assert!(matches!(survivor.as_mut().poll(cx), Poll::Pending));
                    drop(dropped.take());
                    Poll::Pending
                } else {
                    Pin::new(&mut survivor).poll(cx)
                }
            })
            .await;
            task_completed.set(true);
        });

        reactor.run();
        assert!(!completed.get());
        assert_eq!(event.waiting_futures.borrow().len(), 1);

        let signal = event.clone();
        let _signal_completion = reactor.spawn(async move {
            signal.signal();
        });
        reactor.run();

        assert!(completed.get());
        assert!(event.waiting_futures.borrow().is_empty());
    }
}
