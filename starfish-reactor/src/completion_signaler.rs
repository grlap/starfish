//! Completion signaling for spawned futures.
//!
//! Provides `CompletionSignaler` and `ExternalCompletionWaiter`, which unify
//! cooperative (reactor-thread) and preemptive (non-reactor-thread) completion
//! signaling for `spawn_external`. Signaling is idempotent, and dropping an
//! unfinished signaler publishes a reason-coded cancellation so task panic,
//! runtime loss, and reactor shutdown cannot leave an external completion
//! waiter blocked or report the wrong terminal cause.

use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use crate::cooperative_synchronization::wait_one_future::CooperativeWaitOneFuture;
use crate::cooperative_synchronization::wait_one_future::CooperativeWaitOneSignaler;
use crate::reactor::{Reactor, ReactorAssigned, ReactorRemote};
use starfish_core::preemptive_synchronization::countdown_event::CountdownEvent;

enum CompletionTarget {
    Cooperative(CooperativeWaitOneSignaler),
    Preemptive(Arc<CountdownEvent>),
}

#[derive(Clone, Copy)]
#[repr(u8)]
pub(crate) enum CancellationReason {
    RuntimeDropped = 1,
    TaskPanicked = 2,
    ReactorShutdown = 3,
}

pub(crate) struct CompletionSignaler {
    target: CompletionTarget,
    cancellation: Option<Arc<AtomicU8>>,
    terminal: Cell<bool>,
}

impl CompletionSignaler {
    pub(crate) fn cooperative(signaler: CooperativeWaitOneSignaler) -> Self {
        Self {
            target: CompletionTarget::Cooperative(signaler),
            cancellation: None,
            terminal: Cell::new(false),
        }
    }

    pub(crate) fn preemptive(completed_event: Arc<CountdownEvent>) -> Self {
        Self {
            target: CompletionTarget::Preemptive(completed_event),
            cancellation: None,
            terminal: Cell::new(false),
        }
    }

    pub(crate) fn external_cooperative(
        wait_one: CooperativeWaitOneFuture,
        signaler: CooperativeWaitOneSignaler,
    ) -> (ExternalCompletionWaiter, Self) {
        let cancellation = Arc::new(AtomicU8::new(0));
        (
            ExternalCompletionWaiter::Cooperative {
                wait_one,
                cancellation: Arc::clone(&cancellation),
            },
            Self {
                target: CompletionTarget::Cooperative(signaler),
                cancellation: Some(cancellation),
                terminal: Cell::new(false),
            },
        )
    }

    pub(crate) fn external_preemptive(
        completed_event: Arc<CountdownEvent>,
    ) -> (ExternalCompletionWaiter, Self) {
        let cancellation = Arc::new(AtomicU8::new(0));
        (
            ExternalCompletionWaiter::Preemptive {
                completed_event: Arc::clone(&completed_event),
                cancellation: Arc::clone(&cancellation),
            },
            Self {
                target: CompletionTarget::Preemptive(completed_event),
                cancellation: Some(cancellation),
                terminal: Cell::new(false),
            },
        )
    }

    pub(crate) fn signal(&self) {
        if self.terminal.replace(true) {
            return;
        }
        self.notify();
    }

    fn notify(&self) {
        match &self.target {
            CompletionTarget::Cooperative(signaler) => {
                signaler.signal();
            }
            CompletionTarget::Preemptive(completed_event) => {
                let signaled = completed_event.signal();
                debug_assert!(signaled, "CompletionSignaler double-signal");
            }
        }
    }

    pub(crate) fn cancel(&self, reason: CancellationReason) {
        if self.terminal.replace(true) {
            return;
        }
        if let Some(cancellation) = self.cancellation.as_ref() {
            cancellation.store(reason as u8, Ordering::Release);
        }
        self.notify();
    }
}

impl Drop for CompletionSignaler {
    fn drop(&mut self) {
        // Every runtime publishes a terminal outcome even when it is released
        // indirectly by a scheduler or I/O-manager container during unwind.
        self.cancel(CancellationReason::RuntimeDropped);
    }
}

impl ReactorAssigned for CompletionSignaler {
    fn assigned_reactor(&self) -> Option<&ReactorRemote> {
        match &self.target {
            CompletionTarget::Cooperative(signaler) => signaler.assigned_reactor(),
            CompletionTarget::Preemptive(_) => None,
        }
    }
}

pub(crate) enum ExternalCompletionWaiter {
    Cooperative {
        wait_one: CooperativeWaitOneFuture,
        cancellation: Arc<AtomicU8>,
    },
    Preemptive {
        completed_event: Arc<CountdownEvent>,
        cancellation: Arc<AtomicU8>,
    },
}

impl ExternalCompletionWaiter {
    pub(crate) async fn wait(self) {
        let cancellation = match self {
            ExternalCompletionWaiter::Cooperative {
                mut wait_one,
                cancellation,
            } => {
                wait_one.cooperative_wait().await;
                cancellation
            }
            ExternalCompletionWaiter::Preemptive {
                completed_event,
                cancellation,
            } => {
                assert!(
                    !Reactor::has_local_instance(),
                    "Preemptive wait must not be called from a reactor thread"
                );
                completed_event.wait();
                cancellation
            }
        };

        match cancellation.load(Ordering::Acquire) {
            0 => {}
            value if value == CancellationReason::RuntimeDropped as u8 => {
                panic!("external reactor work was dropped before completion")
            }
            value if value == CancellationReason::TaskPanicked as u8 => {
                panic!("external reactor task panicked")
            }
            value if value == CancellationReason::ReactorShutdown as u8 => {
                panic!("external reactor work was cancelled during shutdown")
            }
            value => panic!("external reactor work has unknown cancellation reason {value}"),
        }
    }
}
