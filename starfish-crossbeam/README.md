# starfish-crossbeam

Epoch-based memory reclamation for starfish lock-free collections using crossbeam-epoch.

## Overview

`starfish-crossbeam` provides `EpochGuard`, an implementation of the `Guard` trait from `starfish-core` that uses crossbeam-epoch for safe deferred destruction of lock-free data structure nodes. Collections parameterized with `EpochGuard` automatically get epoch-based memory reclamation.

## Modules

| Module | Description |
|--------|-------------|
| `epoch_guard` | `EpochGuard` and `EpochRef` — Guard trait implementation using crossbeam-epoch |
| [`profile_skiplist`](benches/profile_skiplist.rs) | Profiling binary for sorted collections (SkipList, SkipTrie) |
| [`profile_hashmap`](benches/profile_hashmap.rs) | Profiling binary for hash map collections |

The profilers, benchmarks and [contract tests](benches/workload_contracts.rs)
use the same [workload module](benches/workload/mod.rs). Cargo registers
their entry points explicitly so only the five Criterion targets run as
benchmarks.

## Key Types & Traits

| Type | Description |
|------|-------------|
| `EpochGuard` | Zero-sized `Guard` implementation that defers node destruction via crossbeam-epoch |
| `EpochRef<'a, T>` | A thread-bound reference that owns an epoch guard and prevents use-after-free; it is `!Send` and may be shared only when `T: Sync` |

## Usage Example

```rust,ignore
use starfish_core::data_structures::{SortedList, SortedCollection};
use starfish_crossbeam::EpochGuard;

// Create a lock-free sorted list with epoch-based reclamation
let list: SortedList<i32, EpochGuard> = SortedList::new();

// All operations use epoch-based reclamation
list.insert(42);
list.insert(17);

if let Some(val) = list.find(&42) {
    println!("Found: {}", *val);
}

list.delete(&42);
```

## Design Notes

With `EpochGuard`, constructors for `SkipList`, `SortedList`, `SkipTrie`,
`YFastTrie` and `SplitOrderedHashMap` require `Send + 'static` payloads,
including map keys and values. A collector may destroy a retired value
on another thread after the collection drops.

`EpochGuard` is a zero-sized type — it carries no per-instance state. The
`Guard` trait's `pin` and `make_ref` are instance methods (so domain-aware
guard implementations can carry their reclamation domain), but `EpochGuard`
ignores the instance: every `EpochGuard` pins the one global crossbeam-epoch
collector, so all crossbeam-guarded collections share a single reclamation
domain. When a backend proves that a node is unreachable, it calls
`Guard::defer_destroy` to schedule exactly-once destruction through the global
crossbeam-epoch collector.
The `EpochGuard` implementation pins the collector while registering that
deferred work; the caller of a collection operation never retires the node.
With crossbeam-epoch 0.9.21 (minimum version in `Cargo.toml`, re-vetted
`Bag::drop` behavior), a panicking deferred
destructor propagates from whichever participant happens to collect its bag;
that can be an unrelated later collection operation. Crossbeam does not catch
the panic inside the bag walk, so later callbacks in that bag may remain
unexecuted. This backend therefore preserves crossbeam's collector policy
rather than the normal-execution finish-the-batch policy implemented by
starfish-epoch; Starfish's own reclamation paths abort immediately if a
callback panic occurs while another unwind is already active.

`EpochRef` owns a Crossbeam guard created while the collection operation's read
pin is still active. That overlapping pin lets the reference outlive the
operation or iterator that produced it. Crossbeam guards are participant-local,
so an `EpochRef` must be dropped on its originating thread and deliberately does
not implement `Send`; shared access is available only when `T: Sync`.

This design means:
- **No per-collection state** — pinning happens for operations and guarded references
- **Thread-safe reclamation** — nodes are freed only when no thread can hold a reference
- **Payloads** — use `Send + 'static` keys and values for epoch reclamation. List, trie and hash map constructors check these bounds.

## Dependencies

```toml
[dependencies]
crossbeam-epoch = "0.9"
starfish-core = "0.1"
```

## Related Crates

| Crate | Description |
|-------|-------------|
| `starfish-core` | Lock-free data structure algorithms |
| `starfish-epoch` | Custom epoch-based memory reclamation (alternative to crossbeam) |
| `starfish-reactor` | Async I/O reactor |
