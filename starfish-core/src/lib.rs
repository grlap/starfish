//! Core data structures and utilities for the Starfish runtime.
//!
//! [`data_structures::sequential`] provides the `Treap` that the reactor uses
//! to track pending I/O timeouts.
//! [`data_structures::concurrent`] groups guard-backed lists, maps and tries
//! with the segmented MPSC queue. The crate also provides [`Guard`] for
//! memory reclamation and preemptive synchronization primitives.

pub mod common_tests;
pub mod data_structures;
pub mod guard;
pub mod preemptive_synchronization;

// Re-export guard types for convenience
pub use guard::{DeferredGuard, DeferredRef, Guard, Reclaims};

/*
Task list:

Benchmark:

- [ ] https://github.com/bheisler/iai

*/

/*

cargo llvm-cov --html

sudo CARGO_PROFILE_RELEASE_DEBUG=true cargo flamegraph --bench my_benchmark --root --

cargo valgrind test

WSL:

- [ ] Upgrade to kernel v6.6x:
https://learn.microsoft.com/en-us/community/content/wsl-user-msft-kernel-v6
*/
