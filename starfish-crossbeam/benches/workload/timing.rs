//! Concurrent wall time, excluding worker startup, warm-up and TLS teardown.
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const WAITING: u8 = 0;
const RUNNING: u8 = 1;
const ABORTED: u8 = 2;

#[derive(Default)]
struct Counts {
    ready: usize,
    finished: usize,
}

#[derive(Default)]
struct Gate {
    phase: AtomicU8,
    counts: Mutex<Counts>,
    changed: Condvar,
}

impl Gate {
    fn ready(&self, workers: usize) -> bool {
        {
            let mut counts = self.counts.lock().unwrap();
            counts.ready += 1;
            if counts.ready == workers {
                self.changed.notify_one();
            }
        }
        // A single release starts all workers without a mutex convoy.
        while self.phase.load(Ordering::Acquire) == WAITING {
            thread::yield_now();
        }
        self.phase.load(Ordering::Acquire) == RUNNING
    }

    fn start(&self, workers: usize) -> Option<Instant> {
        let _counts = self
            .changed
            .wait_while(self.counts.lock().unwrap(), |counts| {
                counts.ready < workers && self.phase.load(Ordering::Acquire) == WAITING
            })
            .unwrap();
        let start = Instant::now();
        self.phase
            .compare_exchange(WAITING, RUNNING, Ordering::Release, Ordering::Acquire)
            .ok()
            .map(|_| start)
    }

    // Called after capturing the finish timestamp. All per-operation pins
    // must have been dropped before parking here.
    fn finish(&self, workers: usize) {
        let mut counts = self.counts.lock().unwrap();
        counts.finished += 1;
        if counts.finished == workers {
            self.changed.notify_all();
        } else {
            drop(
                self.changed
                    .wait_while(counts, |counts| {
                        counts.finished < workers && self.phase.load(Ordering::Acquire) == RUNNING
                    })
                    .unwrap(),
            );
        }
    }
}

// Cover spawn failure, worker warm-up and the timed loop. Unlike Barrier,
// both rendezvous can release their waiters if a participant panics.
struct AbortOnPanic<'a>(&'a Gate);

impl Drop for AbortOnPanic<'_> {
    fn drop(&mut self) {
        if thread::panicking() {
            let _guard = self.0.counts.lock().unwrap_or_else(|e| e.into_inner());
            self.0.phase.store(ABORTED, Ordering::Release);
            self.0.changed.notify_all();
        }
    }
}

pub fn run_workers(
    workers: usize,
    warm: impl Fn(usize) + Sync,
    work: impl Fn(usize) + Sync,
) -> Duration {
    assert!(workers > 0);
    let gate = Gate::default();
    thread::scope(|scope| {
        let _abort = AbortOnPanic(&gate);
        let mut handles = Vec::with_capacity(workers);
        for id in 0..workers {
            let (gate, warm, work) = (&gate, &warm, &work);
            handles.push(scope.spawn(move || {
                let _abort = AbortOnPanic(gate);
                warm(id);
                if !gate.ready(workers) {
                    return None;
                }
                work(id);
                let end = Instant::now();
                gate.finish(workers);
                Some(end)
            }));
        }
        let start = gate.start(workers);
        // Always join, including on a cancelled start, to propagate the panic.
        let end = handles
            .into_iter()
            .filter_map(|h| h.join().unwrap_or_else(|e| std::panic::resume_unwind(e)))
            .max();
        end.unwrap().duration_since(start.unwrap())
    })
}
