//! Release-speed stress coverage for the segmented MPSC queue.

#![cfg(not(loom))]

use std::sync::{Arc, Barrier};
use std::thread;

use starfish_core::data_structures::queue::mpsc;

#[test]
fn concurrent_producers_deliver_exactly_once_in_per_producer_order() {
    const PRODUCERS: usize = 4;
    let items_per_producer = if cfg!(debug_assertions) {
        20_000
    } else {
        250_000
    };
    let total = PRODUCERS * items_per_producer;

    let (producer, consumer) = mpsc::channel();
    let snapshot = producer.clone();
    let start = Arc::new(Barrier::new(PRODUCERS + 1));
    let mut producers = Vec::new();
    for producer_id in 0..PRODUCERS {
        let producer = producer.clone();
        let start = Arc::clone(&start);
        producers.push(thread::spawn(move || {
            start.wait();
            for sequence in 0..items_per_producer {
                producer.push((producer_id, sequence));
            }
        }));
    }
    drop(producer);
    start.wait();

    let mut next = vec![0; PRODUCERS];
    let mut received = 0;
    while received != total {
        if let Some((producer_id, sequence)) = consumer.pop() {
            assert_eq!(sequence, next[producer_id]);
            next[producer_id] += 1;
            received += 1;
            if received % 1_024 == 0 {
                let remaining = total - received;
                assert!(snapshot.len() <= remaining);
                assert!(consumer.len() <= remaining);
                let _ = snapshot.is_empty();
            }
        } else {
            thread::yield_now();
        }
    }

    for producer in producers {
        producer.join().unwrap();
    }
    assert_eq!(next, vec![items_per_producer; PRODUCERS]);
    assert_eq!(consumer.pop(), None);
    assert_eq!(snapshot.len(), 0);
    assert!(snapshot.is_empty());
    assert_eq!(consumer.len(), 0);
}
