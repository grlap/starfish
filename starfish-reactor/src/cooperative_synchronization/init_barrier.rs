//! Panic-safe initialization barrier for multi-thread startup.
//!
//! Provides `InitBarrier`, which combines a `CountdownEvent` and `Barrier`
//! so that if any worker thread panics during initialization, remaining
//! threads are unblocked rather than hanging forever.

use std::sync::{Arc, Barrier, BarrierWaitResult};

use starfish_core::preemptive_synchronization::countdown_event::CountdownEvent;

/// Panic-safe synchronization barrier for multi-thread initialization.
///
/// Wraps a `CountdownEvent` and `Barrier`. Each worker thread calls
/// `guard().ready()` to signal completion and synchronize. If a thread
/// panics, the guard's `Drop` completes the remaining steps so no
/// thread hangs.
#[derive(Clone)]
pub(crate) struct InitBarrier {
    countdown: Arc<CountdownEvent>,
    barrier: Arc<Barrier>,
}

impl InitBarrier {
    /// Creates a barrier for `thread_count` worker threads plus one main thread.
    pub(crate) fn new(thread_count: usize) -> Self {
        Self {
            countdown: Arc::new(CountdownEvent::new(thread_count)),
            barrier: Arc::new(Barrier::new(thread_count + 1)),
        }
    }

    /// Creates a guard for a worker thread.
    pub(crate) fn guard(&self) -> InitBarrierGuard {
        InitBarrierGuard {
            countdown: Arc::clone(&self.countdown),
            barrier: Arc::clone(&self.barrier),
            signaled: false,
            barrier_entered: false,
        }
    }

    /// Main thread: wait for all workers to signal, then synchronize.
    pub(crate) fn wait(&self) -> BarrierWaitResult {
        self.countdown.wait();
        self.barrier.wait()
    }
}

pub(crate) struct InitBarrierGuard {
    countdown: Arc<CountdownEvent>,
    barrier: Arc<Barrier>,
    signaled: bool,
    barrier_entered: bool,
}

impl InitBarrierGuard {
    /// Signal that this thread's initialization is complete, then wait
    /// for all threads and the main thread to synchronize.
    pub(crate) fn ready(&mut self) {
        self.synchronize(|| {});
    }

    fn synchronize(&mut self, after_barrier: impl FnOnce()) {
        self.countdown.signal();
        self.signaled = true;
        self.countdown.wait();
        // Set before entering the non-panicking Barrier::wait call. If code
        // after the wait unwinds, Drop must not enter the next generation.
        self.barrier_entered = true;
        self.barrier.wait();
        after_barrier();
    }
}

impl Drop for InitBarrierGuard {
    fn drop(&mut self) {
        if !self.signaled {
            self.countdown.signal();
        }
        if !self.barrier_entered {
            self.countdown.wait();
            self.barrier_entered = true;
            self.barrier.wait();
        }
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::thread;

    use super::InitBarrier;

    #[test]
    fn unwind_after_barrier_release_does_not_enter_next_generation() {
        let barrier = InitBarrier::new(1);
        let worker_barrier = barrier.clone();
        let worker = thread::spawn(move || {
            catch_unwind(AssertUnwindSafe(|| {
                let mut guard = worker_barrier.guard();
                guard.synchronize(|| panic!("after barrier release"));
            }))
            .is_err()
        });

        barrier.wait();
        assert!(worker.join().unwrap());
    }
}
