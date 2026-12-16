//! Apples-to-apples throughput comparison between the Starfish segmented MPSC
//! queue and Crossbeam's general-purpose `SegQueue`.
//!
//! The contended cases keep worker threads alive across Criterion iterations so
//! thread creation and joining do not dominate the queue measurements.
//! Windows affinity is best-effort: restricted processor masks or small hosts
//! run unpinned rather than panicking a worker before the benchmark barriers.

use std::hint::spin_loop;
use std::io::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};
use std::thread::{self, JoinHandle};

use criterion::{BenchmarkId, Criterion, Throughput, black_box, criterion_group, criterion_main};
use crossbeam_queue::SegQueue;
use starfish_core::data_structures::queue::mpsc;

const BURST_ITEMS: usize = 4_096;
const ITEMS_PER_PRODUCER: usize = 4_096;
const PRODUCER_COUNTS: [usize; 4] = [1, 2, 4, 8];
static PIN_FAILURE_REPORTED: AtomicBool = AtomicBool::new(false);

#[cfg(windows)]
fn pin_current_thread(logical_processor: usize) -> bool {
    use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadAffinityMask};

    let Some(mask) = 1usize.checked_shl(logical_processor as u32) else {
        return false;
    };
    // SAFETY: GetCurrentThread returns the current thread's pseudo-handle and
    // `mask` names one logical processor in its processor group.
    let previous = unsafe { SetThreadAffinityMask(GetCurrentThread(), mask) };
    previous != 0
}

#[cfg(not(windows))]
fn pin_current_thread(_logical_processor: usize) -> bool {
    true
}

fn pin_current_thread_or_report(logical_processor: usize) {
    if !pin_current_thread(logical_processor) && !PIN_FAILURE_REPORTED.swap(true, Ordering::Relaxed)
    {
        let _ = writeln!(
            std::io::stderr(),
            "warning: at least one MPSC benchmark thread could not be pinned (first requested logical processor: {logical_processor}); continuing with affected threads unpinned"
        );
    }
}

trait BenchProducer: Clone + Send + 'static {
    fn push(&self, value: usize);
}

trait BenchConsumer {
    fn pop(&self) -> Option<usize>;
}

impl BenchProducer for mpsc::Producer<usize> {
    fn push(&self, value: usize) {
        mpsc::Producer::push(self, value);
    }
}

impl BenchConsumer for mpsc::Consumer<usize> {
    fn pop(&self) -> Option<usize> {
        mpsc::Consumer::try_pop_published(self)
    }
}

#[derive(Clone)]
struct SegQueueProducer(Arc<SegQueue<usize>>);

struct SegQueueConsumer(Arc<SegQueue<usize>>);

impl BenchProducer for SegQueueProducer {
    fn push(&self, value: usize) {
        self.0.push(value);
    }
}

impl BenchConsumer for SegQueueConsumer {
    fn pop(&self) -> Option<usize> {
        self.0.pop()
    }
}

struct ContendedHarness<C> {
    consumer: C,
    start: Arc<Barrier>,
    finished: Arc<Barrier>,
    stop: Arc<AtomicBool>,
    workers: Vec<JoinHandle<()>>,
    total_items: usize,
}

impl<C: BenchConsumer> ContendedHarness<C> {
    fn new<P: BenchProducer>(producer: P, consumer: C, producer_count: usize) -> Self {
        let start = Arc::new(Barrier::new(producer_count + 1));
        let finished = Arc::new(Barrier::new(producer_count + 1));
        let stop = Arc::new(AtomicBool::new(false));
        let mut workers = Vec::with_capacity(producer_count);

        for producer_id in 0..producer_count {
            let producer = producer.clone();
            let start = Arc::clone(&start);
            let finished = Arc::clone(&finished);
            let stop = Arc::clone(&stop);
            workers.push(
                thread::Builder::new()
                    .name(format!("mpsc-bench-producer-{producer_id}"))
                    .spawn(move || {
                        pin_current_thread_or_report(producer_id + 1);
                        loop {
                            start.wait();
                            if stop.load(Ordering::Acquire) {
                                break;
                            }

                            for sequence in 0..ITEMS_PER_PRODUCER {
                                producer.push((producer_id << 24) ^ sequence);
                            }
                            finished.wait();
                        }
                    })
                    .expect("benchmark producer thread must start"),
            );
        }

        Self {
            consumer,
            start,
            finished,
            stop,
            workers,
            total_items: producer_count * ITEMS_PER_PRODUCER,
        }
    }

    fn run_batch(&self) {
        self.start.wait();

        let mut received = 0;
        let mut checksum = 0usize;
        let mut empty_polls = 0;
        while received != self.total_items {
            if let Some(value) = self.consumer.pop() {
                checksum ^= value;
                received += 1;
                empty_polls = 0;
            } else {
                empty_polls += 1;
                if empty_polls < 64 {
                    spin_loop();
                } else {
                    thread::yield_now();
                    empty_polls = 0;
                }
            }
        }

        self.finished.wait();
        black_box(checksum);
    }
}

impl<C> Drop for ContendedHarness<C> {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.start.wait();
        for worker in self.workers.drain(..) {
            worker.join().expect("benchmark producer must not panic");
        }
    }
}

fn burst_comparison(c: &mut Criterion) {
    pin_current_thread_or_report(0);
    let mut group = c.benchmark_group("mpsc_burst");
    group.throughput(Throughput::Elements(BURST_ITEMS as u64));

    group.bench_function("starfish_mpsc", |b| {
        let (producer, consumer) = mpsc::channel();
        b.iter(|| {
            for value in 0..BURST_ITEMS {
                producer.push(black_box(value));
            }
            for _ in 0..BURST_ITEMS {
                black_box(BenchConsumer::pop(&consumer).expect("the burst is fully populated"));
            }
        });
    });

    group.bench_function("crossbeam_segqueue", |b| {
        let queue = SegQueue::new();
        b.iter(|| {
            for value in 0..BURST_ITEMS {
                queue.push(black_box(value));
            }
            for _ in 0..BURST_ITEMS {
                black_box(queue.pop().expect("the burst is fully populated"));
            }
        });
    });

    group.finish();
}

fn contended_comparison(c: &mut Criterion) {
    pin_current_thread_or_report(0);
    let mut group = c.benchmark_group("mpsc_contended");

    for producer_count in PRODUCER_COUNTS {
        let total_items = producer_count * ITEMS_PER_PRODUCER;
        group.throughput(Throughput::Elements(total_items as u64));

        let (producer, consumer) = mpsc::channel();
        let starfish = ContendedHarness::new(producer, consumer, producer_count);
        group.bench_with_input(
            BenchmarkId::new("starfish_mpsc", producer_count),
            &producer_count,
            |b, _| b.iter(|| starfish.run_batch()),
        );
        drop(starfish);

        let queue = Arc::new(SegQueue::new());
        let crossbeam = ContendedHarness::new(
            SegQueueProducer(Arc::clone(&queue)),
            SegQueueConsumer(queue),
            producer_count,
        );
        group.bench_with_input(
            BenchmarkId::new("crossbeam_segqueue", producer_count),
            &producer_count,
            |b, _| b.iter(|| crossbeam.run_batch()),
        );
        drop(crossbeam);
    }

    group.finish();
}

criterion_group!(benches, burst_comparison, contended_comparison);
criterion_main!(benches);
