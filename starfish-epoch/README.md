# starfish-epoch

Custom epoch-based memory reclamation integrated with the Starfish reactor runtime, organized as independent **epoch domains**.

## Overview

`starfish-epoch` provides a custom epoch-based reclamation system designed to work with the `Coordinator` and `Reactor` from `starfish-reactor`. Unlike `starfish-crossbeam` which uses the crossbeam-epoch library, this crate implements its own epoch tracking with per-reactor counters and cooperative epoch advancement.

Reclamation is organized as **epoch domains**: independent epoch namespaces, each with its own epoch counter, per-reactor counters, and garbage bags. Domains advance independently — a long pin in one domain (e.g. a storage scan) never blocks another domain's reclamation. The pre-domain `Epoch` API operates on a built-in **default domain**; dynamic domains are created with `Epoch::create_domain` and owned by a `DomainHandle`.

## Modules

| Module | Description |
|--------|-------------|
| `epoch` | The default domain and its Coordinator/Reactor lifecycle wiring (`Epoch`, reactor TLS) |
| `domain` | `EpochDomain` + per-reactor `DomainCounter` (epoch observation, lazy join, retirement) |
| `registry` | Dynamic-domain registry: `DomainId`, `Cadence`, `DomainHandle` |
| `token` | `EpochToken` (alias `EpochGuard`) — RAII pin with `repin` and deferral entry points |
| `deferred` | Intrusive deferred-deallocation lists + epoch ring math |
| `destruction` | Non-intrusive deferred-destruction bags (retired nodes stay readable until reclaim) |
| `epoch_alloc` | Global allocator wrapper using MiMalloc for high-frequency alloc/dealloc patterns |

## Key Types & Traits

| Type | Description |
|------|-------------|
| `Epoch` | Default-domain facade + registry — `pin()`, `bump_epoch()`, `local_epoch()`, `deferred_delete()`, `create_domain()` |
| `EpochDomain` | An independent epoch namespace (`pin`, `try_bump`); shared via `Arc` |
| `DomainHandle` | RAII ownership of a dynamic domain — drop closes it (zero-pin asserted) and bulk-frees its garbage |
| `DomainId` / `Cadence` | Domain identity and advancement policy (`Manual` only today) |
| `EpochToken` (alias `EpochGuard`) | RAII pin token (`!Send`) — `repin()`, `defer_destroy()`, `defer_delete()` |
| `DomainGuard` | `starfish_core::guard::Guard` implementation over domains — run any guard-parameterized collection with domain-scoped reclamation |
| `DomainRef` | Guarded reference owning its own domain pin (`!Send`, `Sync` when `T: Sync`) |
| `EpochAlloc` | Global allocator delegating to MiMalloc |

### DomainGuard

With `DomainGuard`, constructors for `SkipList`, `SortedList`, `SkipTrie`,
`YFastTrie` and `SplitOrderedHashMap` require `Send + 'static` payloads,
including map keys and values. A collector may destroy a retired value
on another thread after the collection drops.

```rust,ignore
use starfish_core::data_structures::{SortedCollection, SortedList};
use starfish_epoch::{Cadence, DomainGuard, Epoch};

// On a reactor task: a collection with its own reclamation domain.
let domain = Epoch::create_domain(Cadence::Manual);
let list: SortedList<u64, DomainGuard> =
    SortedList::with_guard(DomainGuard::new(&domain));
list.insert(42);

// Or target the lifecycle's default domain via the Default guard:
let simple: SortedList<u64, DomainGuard> = SortedList::new();
```

A long pin (scan) in one domain never blocks another domain's reclamation.
The default guard binds to the first lifecycle's default-domain `Arc` and
process-unique lifecycle id on first use; all clones share that binding. Both
a different coordinator and a later lifecycle that reuses the same `Epoch`
are rejected before collection traversal. All pinning requires a reactor
thread; plain-thread use panics at first operation (use
`DeferredGuard` for plain-thread tests).

## Usage Example

```rust,ignore
use starfish_epoch::epoch::Epoch;

// Pin the current epoch before accessing lock-free data structures
let guard = Epoch::pin();

// ... traverse data structures safely ...

// Unpin when done (guard's Drop calls unpin automatically)
drop(guard);

// Schedule a previously-dropped object for deferred deallocation
let ptr = Box::into_raw(boxed_node);
unsafe {
    core::ptr::drop_in_place(ptr);
    Epoch::deferred_delete(ptr);
}
```

## Design Notes

**3-state epoch model (per domain).** Three intrusive deferred-deallocation lists per reactor per domain, indexed by `epoch % 3`. Garbage tagged at epoch E is safe to reclaim once the domain epoch reaches E+2 — advancing from E+1 to E+2 requires all joined reactors to have observed E+1, guaranteeing no reactor still holds references from epoch E.

**Two deferral paths.** `deferred_delete`/`defer_delete` is **intrusive**: the caller drops the value first, and the freed object's own first 16 bytes are immediately reused for list bookkeeping — no concurrent reader may still dereference the object. `EpochToken::defer_destroy` is **non-intrusive**: `(node, destroy fn)` entries live in side memory (segmented ~1 KiB chunks), the retired node stays fully readable (keys, marked next pointers) by concurrent pinned readers until its epoch quiesces, and the destroy fn then runs exactly once. The destroy fn may run on a non-reactor thread (teardown, handle drop) and must not rely on reactor TLS. If a user destructor panics during normal execution, reclamation finishes every callback and terminal counter/slot drain it exclusively owns before resuming the first panic. If a callback panics while reclamation is already running during another unwind, it reports the failure to stderr on a best-effort basis and aborts immediately without invoking later callbacks; continuing from potentially corrupt destructor state is unsupported. A callback that panics before freeing its own node may still leak that node during the recoverable normal path. Type erasure stores the typed fn pointer in fn-pointer-sized storage read back by a monomorphized invoker — no fn-pointer transmute, no mismatched-signature call.

**Epoch domains.** Dynamic domains are created against the active coordinator lifecycle (`Epoch::create_domain(Cadence::Manual)`), stamped with its process-unique lifecycle id, sized to its reactor count, and joined lazily on first pin. The stamp is checked before a reactor index can address a counter slot, so reactors from concurrently-live coordinators cannot alias one domain's owner-local bags. Lazy join publishes the reactor's counter stamped with a SeqCst-observed epoch and re-reads the domain epoch afterwards, so a concurrent `try_bump` can be missed at most once — harmless, since reclamation needs two advances. Dropping the `DomainHandle` closes the domain via a SeqCst Dekker handshake (pins publish their count before checking `closed`; the closer publishes `closed` before scanning counts), asserts zero pins (panicking — and leaking the domain — otherwise), bulk-frees both bag sets on every counter, and deregisters. If a live-pin handle drop happens during an existing unwind, it preserves the abandoned-domain leak for the lifecycle sweep without causing a second panic. Domains are lifecycle-scoped: coordinator teardown closes and drains any domain whose handle outlived it; pinning a closed or foreign-lifecycle domain panics.

**Incremental reclamation.** On `pin()`, if the global epoch has advanced past the reactor's `local_epoch`, all stale garbage bags are drained before the reactor proceeds. No separate GC pass is needed.

**Long-lived pins.** `EpochGuard::repin()` lets the sole active guard observe a newer global epoch and reclaim newly safe garbage without ending the surrounding operation. Nested guards may update their own observed epoch but cannot advance the reactor-local epoch until the other guards drop.

**Intrusive lists.** Deferred allocations reuse the freed object's own memory for list bookkeeping (next pointer + size u32 + align u32 = 16 bytes). `EpochAlloc` enforces a minimum allocation of 16 bytes, so all types fit with zero extra allocations. Size and alignment are checked for `u32` representability in every build before the intrusive write; unrepresentable layouts are rejected rather than truncated.

**`deferred_delete` semantics.** Defers memory deallocation only — the caller drops the value synchronously before scheduling. The allocation is tagged with the owning reactor's currently observed local epoch.

**Cooperative integration.** The epoch system integrates with the Starfish runtime via the `CooperativeInitializer` trait. Each `Reactor` thread gets its own `DomainCounter` per joined domain, and a domain's epoch advances only when all live, joined reactors have observed its current epoch. Per-reactor teardown retires this reactor's counter in **every** joined domain, touching only the atomic pin/retired fields (flag-only): bags are drained solely under the pin-published Dekker or in exclusive contexts after all reactor threads have stopped, so retirement can never race a concurrent `DomainHandle::drop`; a dying reactor's pending garbage drains at coordinator-wide teardown. During shutdown, retirement is published in a separate atomic flag while the counter remains allocated, so sibling reactors can continue advancing safely while they drain. The active epoch ring excludes `u32::MAX`; its length is divisible by three, so garbage-bag rotation remains continuous when the epoch wraps. After every reactor thread has joined and every worker-owned `Reactor` has been dropped, coordinator-wide teardown reclaims the counters and their slot array. A later coordinator lifecycle recreates that array for its new reactor count.

Terminal reactor cancellation drains scheduler-owned parked tasks while Epoch
TLS is still installed, so their `EpochGuard`s drop before the counter retires.
Any pin that remains after that drain (for example, a deliberately forgotten
guard) violates the lifecycle contract; shutdown returns a
`Coordinator::join_all` error instead of retiring a counter that may still
protect shared memory.

**API migration.** `Epoch::instance()` was removed. Use the static operations
such as `Epoch::pin`, `Epoch::local_epoch`, and `Epoch::deferred_delete`;
initializer implementations that need shared state should retain their own
`Arc<Epoch>`.

Initializer dependencies follow registration order: prerequisites register
first, dependents later, and teardown runs in reverse. An observer that must see
an epoch counter retired before its own teardown therefore registers before the
Epoch initializer.

## Dependencies

```toml
[dependencies]
mimalloc = "0.1"
starfish-reactor = "0.1"
```

## Related Crates

| Crate | Description |
|-------|-------------|
| `starfish-crossbeam` | Alternative epoch reclamation using crossbeam-epoch |
| `starfish-core` | Lock-free data structures that use epoch-based reclamation |
| `starfish-reactor` | Reactor runtime providing Coordinator integration |
