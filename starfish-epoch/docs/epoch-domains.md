# Epoch Domains

Independent epoch namespaces with per-domain reclamation cadence, token-based pinning,
and repin support.

**Status:** IN PROGRESS
**Crate:** starfish-epoch
**Key files:** src/epoch.rs, src/domain.rs, src/domain_guard.rs, src/registry.rs, src/token.rs, src/destruction.rs, src/deferred.rs, src/lib.rs

### Implementation boundary

Implemented (Phases 1–2 + Manual cadence):

- `EpochDomain` + per-reactor `DomainCounter` (src/domain.rs); the old global
  `Epoch` is a thin wrapper around the built-in **default domain** plus the
  registry, with its static API unchanged.
- `EpochToken` (src/token.rs) replaces `EpochGuard` (kept as a type alias),
  holds its domain `Arc`, caches its counter pointer, and carries `repin`,
  `defer_delete` (intrusive) and `defer_destroy` (non-intrusive).
- `DomainRegistry` + `DomainHandle` + `Epoch::create_domain` (src/registry.rs)
  with lazy join, close-on-drop bulk-free, and coordinator-shutdown
  integration (`uninit_reactor` retires every joined domain; `uninit` closes
  and drains domains whose handles outlive the lifecycle).
- **Non-intrusive destruction bags** (src/destruction.rs) — an addition not in
  the original proposal, required for `Guard::defer_destroy` (see the
  deviations below).
- Retired reactors are excluded through an out-of-band flag while their
  counter slots remain published until coordinator-wide teardown; the active
  epoch ring wraps per domain without breaking bag rotation; one `Epoch` is
  reusable across coordinator lifecycles with different reactor counts.
- Dynamic domains carry a process-unique coordinator lifecycle id; pinning
  compares it with reactor TLS before indexing a counter slot, so equal
  reactor indices in concurrently-live coordinators cannot alias owner-local
  bag state. Per-reactor teardown filters its registry snapshot by the same
  lifecycle id before retiring counters.

Also implemented (Phase 4): `DomainGuard`/`DomainRef` (src/domain_guard.rs)
bridging domains to `starfish_core::guard::Guard` — the trait's `pin` and
`make_ref` are instance methods (`&self`) so the guard stored in a collection
carries its domain; collections gained `with_guard` constructors.

Not yet implemented:

- Cadence policies beyond `Manual` (Periodic/Threshold/Flush) — w-74783e3dddbd.
- Hot-add reactors / growable counter arrays (open question 1).

### Deviations from the proposal (as implemented)

- **`Arc<EpochDomain>` instead of raw domain pointers.** `EpochToken`,
  `DomainHandle`, `DomainGuard`, and registry entries hold `Arc`s: collections
  and tokens can outlive a carelessly dropped handle while `DomainGuard`
  remains genuinely `Send + Sync`. Misuse degrades to a pin-after-close or
  foreign-lifecycle panic, never a dangling pointer. Final memory is reclaimed
  by `Drop for EpochDomain` at the last `Arc`.
- **Lock-free registry (append-only segment chain), not the doc's
  `Vec<AtomicPtr>` slab and not a `Mutex`.** Registry touchpoints
  (`DomainHandle::drop`, coordinator-thread create/teardown) are synchronous
  non-reactor contexts: an OS mutex could block a reactor and a cooperative
  lock cannot be awaited there. Safe lock-free *removal* is avoided rather
  than solved: deregistration only publishes a slot state
  (live/retired/abandoned), and slot strong references are released solely at
  exclusive lifecycle points — so snapshot readers clone `Arc`s with no
  reclamation machinery. A handle drop that panics on live pins publishes
  `abandoned` via an unwind guard, letting the exclusive sweep claim, drain,
  and release the slot once the pins are provably gone. Registry operations
  are rare and never on the pin path — tokens and guards hold the domain
  `Arc` directly.
- **Non-intrusive destruction bags.** `deferred_delete` immediately overwrites
  the freed object's first 16 bytes and requires the value pre-dropped, which
  is incompatible with `Guard::defer_destroy` (concurrent pinned readers must
  keep traversing retired nodes). Each `DomainCounter` therefore also carries
  three destruction bags of `(node, destroy fn)` entries in side memory,
  reclaimed at the same hook points (first-pin observation, sole-pin repin,
  and teardown/close drains). Type erasure stores the typed fn pointer in
  fn-pointer-sized storage read back by a monomorphized invoker: no fn-pointer
  transmute, no mismatched-signature call. Reactor-side catch-up detaches
  callback batches, publishes the observed epoch, and finishes its old
  intrusive-bag pass before invoking user code, so a callback may re-enter
  pin/defer APIs without aliasing the counter bags or having new intrusive
  garbage swept early. Terminal drains do not support callback re-entry. A
  panic accumulator normally finishes all callbacks, counters, and registry
  slots that the reclaim owner can exclusively drain before resuming the first
  panic. If cleanup is already running during an existing unwind, the first
  callback panic is reported to stderr on a best-effort basis and aborts the
  process immediately without invoking later callbacks; continuing from
  potentially corrupt destructor state is unsupported.
- **F1 — shutdown reclaim correction (strengthened).** The original step
  "reclaim all 3 garbage bags" at `uninit_reactor` is unsafe: a sibling
  pinned at E may still reference this reactor's epoch-E garbage. The
  implementation goes further and makes retirement **flag-only** (no bag
  access at all): even an epoch-safe catch-up at retire time would race a
  concurrent `DomainHandle::drop` on another thread — retirement holds no
  pin, so it is invisible to the dropper's zero-pin scan, and both sides
  would mutate the same bags. Bags are drained only under the pin-published
  Dekker (pin/repin catch-up) or in exclusive contexts (coordinator `uninit`
  for the close-winner, handle drop after a clean zero-pin close, last-Arc
  `Drop for EpochDomain`); `uninit` and the handle drop arbitrate via the
  single `closed` swap so exactly one side cleans up.
- **F2 — `pin_count` is `AtomicU32`.** Handle drop reads pin counts
  cross-thread; a plain field would be a data race. The owner remains the sole
  writer (plain load+store increments); dynamic-domain pins publish with
  SeqCst to pair with the close-side scan (Dekker handshake: pin publishes its
  count then checks `closed`; close publishes `closed` then scans counts).
- **F3 — handle drop asserts, never waits.** Waiting for pins can deadlock
  against same-thread tokens. A live pin at `DomainHandle::drop` panics
  *before* deregistration, deliberately leaking the domain (the registry keeps
  its `Arc`) so protected memory is never freed; coordinator teardown later
  reclaims it safely.
- **Lazy-join race protocol.** `join` publishes the counter stamped with a
  SeqCst-observed epoch and re-reads the domain epoch afterwards (SeqCst
  scan/CAS in `try_bump`): a concurrent bump can be missed at most once, which
  is harmless — reclamation needs two advances. New counters start at the
  domain's *current* epoch, not 1.
- **Bump-vs-close participation protocol.** `try_bump` publishes an active
  participant before checking `closed`; the close winner publishes `closed`
  before waiting for all active bumps. An overlapping scan/CAS completes
  before the terminal drain, while a later bump returns false without reading
  counters or advancing the epoch.
- **Domains are lifecycle-scoped.** Coordinator teardown closes any domain
  whose handle outlived the lifecycle (pending garbage drained); pinning a
  closed domain panics and dropping its handle afterwards is a clean
  deregistration. Each domain is stamped with a process-unique lifecycle id,
  which `pin` checks before counter-slot access; cross-lifecycle pins are
  rejected even when the foreign reactor has the same numeric index.
  `uninit_reactor` likewise snapshots only domains stamped for its lifecycle,
  avoiding stale live slots from a prior lifecycle's concurrent handle drop.
- **Teardown drains bags but never frees domain memory.** Public read-side
  operations (`try_bump`) are callable from any thread holding a shared
  `Arc<EpochDomain>`, so the lifecycle-end sweep must not free counter or
  slot-array storage (a concurrent reader could be scanning it — review
  finding). Bags are drained (readers never touch bags); the memory itself is
  reclaimed only by `Drop for EpochDomain` at the last `Arc`, which is
  exclusive by definition. Default-target `DomainGuard`s may retain the
  default domain's identity `Arc`, but cannot expose it or pin without
  matching reactor TLS; the default domain keeps reclaiming its slots at
  `uninit`, as its lifecycle reuse requires.
- **Lock-free registry, monotonic `DomainId`s.** The registry is an
  append-only atomic segment chain (no `Mutex`): deregistration only sets a
  retired flag, and slot strong references are released solely at exclusive
  lifecycle points, so snapshot readers can clone `Arc`s without any
  reclamation machinery. `DomainId`s are never reused (monotonic), so an id
  can never denote two domains within one `Epoch`; `Arc::ptr_eq` remains the
  authoritative identity test.

The remaining sections keep the original proposal text for the parts not yet
implemented (cadences, Guard integration); where they conflict with the
deviations above, the deviations are authoritative.

---

## Problem

Today `starfish-epoch` has a **single global epoch** shared by all reactors. Advancing from
epoch E to E+1 requires *every* reactor to have observed E. This creates two problems:

1. **Cross-subsystem blocking** — a reactor doing a long memtable scan pins epoch E. Every
   other subsystem (hot indexes, WAL cleanup, buffer pool eviction) is blocked from
   reclaiming garbage until that scan completes, even though their garbage is completely
   unrelated.

2. **One cadence fits none** — a hot B-tree index wants aggressive reclamation (low memory
   overhead). A memtable wants *no* reclamation (bulk-free the whole thing on flush). A
   single global epoch can't serve both.

```
                         Global Epoch (today)
                   ┌──────────────────────────┐
                   │  current_epoch_index: E  │
                   │                          │
  Reactor 0 ──────►│  counters[0] ──► EpochCounter { local: E, bags[3] }
  Reactor 1 ──────►│  counters[1] ──► EpochCounter { local: E, bags[3] }
  Reactor 2 ──────►│  counters[2] ──► EpochCounter { local: E-1, bags[3] }  ← lagging
                    └──────────────────────────┘
                     bump_epoch() blocked: min_local < global
                     ALL reclamation stalled across ALL subsystems
```

## Design: Epoch Domains

An **EpochDomain** is an independent epoch namespace. Each domain has its own epoch
counter, per-reactor counters, and garbage bags. Domains advance independently — one
domain's lagging reactor doesn't block another domain's reclamation.

```
  Domain A (hot index)          Domain B (memtable)
  ┌──────────────────┐          ┌──────────────────┐
  │ epoch: 42        │          │ epoch: 3         │
  │ cadence: 10ms    │          │ cadence: Flush   │
  │                  │          │                  │
  │ R0: local=42     │          │ R0: local=3      │
  │ R1: local=42     │          │ R1: local=3      │
  │ R2: local=41     │          │ R2: (not joined) │
  └──────────────────┘          └──────────────────┘
  ▲ advancing freely            ▲ never advances — bulk-free on drop
```

Domains are **dynamic**: created at runtime, destroyed when no longer needed. A memtable
creates a domain at birth and drops it on flush. A long-lived index creates a domain once
and keeps it for the process lifetime.

### EpochDomain

```rust
/// An independent epoch namespace.
///
/// Each domain has its own epoch counter and per-reactor state.
/// Domains are created dynamically and can be destroyed (bulk-frees all garbage).
pub struct EpochDomain {
    id: DomainId,
    current_epoch_index: AtomicU32,
    cadence: Cadence,
    /// Per-reactor counters. Slot count = max reactor count at creation time.
    /// Null slots = reactor not participating in this domain.
    counters: Box<[AtomicPtr<DomainCounter>]>,
}
```

`DomainId` is a unique identifier (likely `u32`) assigned by the domain registry.

### DomainCounter (per-reactor, per-domain)

```rust
/// Per-reactor state within a single domain.
///
/// Same 3-state model as today's EpochCounter, but scoped to one domain.
struct DomainCounter {
    local_epoch: AtomicU32,
    retired: AtomicBool,
    pin_count: u32,
    generations: EpochGenerations,   // reuse existing 3-bag implementation
}
```

Each reactor gets a `DomainCounter` when it **joins** a domain (not at domain creation).
Reactors that never touch a domain have no overhead for it.

As in the shipped default domain, active epochs use the ring
`0..=u32::MAX - 1` and skip `u32::MAX`. That ring has a length divisible by
three, so `epoch % 3` garbage-bag rotation remains continuous across wraparound.

### Relationship to existing Epoch

The existing `Epoch` struct becomes a thin wrapper: one pre-created `EpochDomain` (the
"default domain") plus the domain registry. Existing call sites (`Epoch::pin()`,
`Epoch::bump_epoch()`) continue to work against the default domain.

```rust
pub struct Epoch {
    default_domain: EpochDomain,
    registry: DomainRegistry,
}

impl Epoch {
    /// Pin the default domain (backwards compatible).
    pub fn pin() -> EpochToken { Self::instance().default_domain.pin() }

    /// Bump the default domain (backwards compatible).
    pub fn bump_epoch() -> bool { Self::instance().default_domain.bump() }
}
```

---

## Domain Registry

Domains are registered and discovered through a lock-free registry on the `Epoch` struct.

```rust
struct DomainRegistry {
    /// Active domains, indexed by DomainId.
    /// Uses a lock-free data structure (slab or Vec<AtomicPtr<EpochDomain>>).
    domains: Vec<AtomicPtr<EpochDomain>>,
    next_id: AtomicU32,
}

impl Epoch {
    /// Create a new domain with the given cadence policy.
    /// Returns a handle that owns the domain's lifetime.
    pub fn create_domain(cadence: Cadence) -> DomainHandle {
        // Allocate DomainId, Box::leak an EpochDomain, store in registry.
        // Returns DomainHandle (RAII — drop destroys the domain).
    }
}
```

### DomainHandle (ownership)

```rust
/// Owns an EpochDomain's lifetime.
///
/// When dropped, waits for all pins to release, reclaims all garbage bags,
/// and removes the domain from the registry.
pub struct DomainHandle {
    domain: *const EpochDomain,
}

impl Drop for DomainHandle {
    fn drop(&mut self) {
        // 1. Assert no active pins (pin_count == 0 on all reactors)
        // 2. Reclaim all 3 garbage bags on all reactor counters
        // 3. Dealloc all DomainCounters
        // 4. Remove from registry
        // 5. Dealloc EpochDomain
    }
}
```

### Joining a domain

A reactor must **join** a domain before pinning it. Joining allocates a `DomainCounter`
for that reactor in the domain's counter array.

```rust
impl EpochDomain {
    /// Join this reactor to the domain. Allocates a DomainCounter.
    /// Idempotent — joining twice returns the existing counter.
    pub fn join(&self) -> &mut DomainCounter {
        let idx = Reactor::with_local(Reactor::reactor_index);
        let slot = &self.counters[idx];
        let ptr = slot.load(Ordering::Acquire);
        if !ptr.is_null() {
            return unsafe { &mut *ptr };
        }
        // Allocate, store with Release.
        let counter = Box::leak(Box::new(DomainCounter::new()));
        slot.store(counter, Ordering::Release);
        counter
    }
}
```

Joining is lazy — happens on first `pin()` for this domain on this reactor.

---

## Cadence Policy

Each domain is created with a cadence that controls epoch advancement.

```rust
/// How a domain's epoch advances.
pub enum Cadence {
    /// Application calls `domain.bump()` explicitly. (Current behavior.)
    Manual,

    /// Reactor event loop bumps every `interval` duration.
    /// Registered as a timer on each reactor that has joined the domain.
    Periodic { interval: Duration },

    /// Bump after `threshold` deferred deletions accumulate on this reactor.
    /// Checked inline during `deferred_delete`.
    Threshold { count: u32 },

    /// Never advance. All garbage is bulk-freed when the domain is dropped.
    /// Ideal for memtables: write-heavy, short-lived, flush = drop.
    Flush,
}
```

### Cadence integration points

| Cadence | Who bumps | When | Integration point |
|---------|-----------|------|-------------------|
| Manual | Application code | Explicit `domain.bump()` | Same as today |
| Periodic | Reactor event loop | Timer fires | `init_reactor` registers a repeating timer |
| Threshold | `deferred_delete` inline | Every N deferrals | Counter in `DomainCounter` |
| Flush | Nobody | Never — bulk-free on `DomainHandle::drop()` | Skip bump entirely |

### Threshold detail

```rust
impl DomainCounter {
    fn defer(&mut self, epoch: u32, ptr: *mut u8, layout: Layout) {
        self.generations.defer(epoch, ptr, layout);
        self.defer_count += 1;
        // Check threshold cadence.
        if self.defer_count >= self.threshold {
            self.defer_count = 0;
            // Attempt domain bump from this reactor.
            self.domain().try_bump();
        }
    }
}
```

### Periodic detail

On `join()`, if the domain has `Cadence::Periodic`, register a repeating timer on the
current reactor. The timer callback calls `domain.try_bump()`. On leave/drop, cancel
the timer.

---

## EpochToken

The `EpochToken` replaces today's `EpochGuard` as the RAII pin handle. It carries a
reference to the domain it's pinned in and supports repin.

```rust
/// RAII token that keeps a domain epoch pinned.
///
/// - `!Send + !Sync` — drop calls thread-local unpin.
/// - Carries the domain reference for repin and deferred_delete.
/// - Replaces EpochGuard (EpochGuard becomes a type alias for backwards compat).
pub struct EpochToken {
    domain: *const EpochDomain,
    epoch_index: u32,
    _not_send: PhantomData<*const ()>,
}
```

### Acquiring a token

```rust
impl EpochDomain {
    /// Pin this domain on the current reactor. Returns a token.
    pub fn pin(&self) -> EpochToken {
        let counter = self.join();  // lazy join
        // Same first-pin logic as today's EpochCounter::pin():
        // if pin_count == 0, observe global epoch, reclaim stale bags.
        counter.pin(self)
    }
}
```

### Token API

```rust
impl EpochToken {
    /// The epoch this token is observing.
    pub fn epoch_index(&self) -> u32 { self.epoch_index }

    /// The domain this token belongs to.
    pub fn domain(&self) -> &EpochDomain {
        unsafe { &*self.domain }
    }

    /// Schedule a deferred deallocation within this token's domain.
    ///
    /// # Safety
    /// Same preconditions as Epoch::deferred_delete, plus:
    /// - The allocation must belong to this domain (not another domain's garbage bags).
    pub unsafe fn defer_delete<T>(&self, object: *mut T) {
        let counter = DomainCounter::local_instance(self.domain);
        let layout = Layout::new::<T>();
        let local = counter.local_epoch.load(Ordering::Relaxed);
        counter.generations.defer(local, object as *mut u8, layout);
    }

    /// Repin: re-observe the domain's global epoch.
    ///
    /// After repin, the token observes a newer (or same) epoch. Garbage between
    /// the old and new epoch may be reclaimed. **All raw pointers obtained before
    /// repin are invalidated.**
    ///
    /// Returns the previous epoch index (for diagnostics/logging).
    pub fn repin(&mut self) -> u32 {
        let prev = self.epoch_index;
        let counter = unsafe { DomainCounter::local_instance(self.domain) };
        let global = unsafe { &*self.domain }
            .current_epoch_index
            .load(Ordering::Acquire);

        let local = counter.local_epoch.load(Ordering::Relaxed);
        // The sole remaining pin may advance reactor-local state even when
        // this token already observed `global` while it was nested.
        if counter.pin_count == 1 && global != local {
            counter.generations.reclaim(local, global);
            counter.local_epoch.store(global, Ordering::Release);
        }
        self.epoch_index = global;
        prev
    }
}

impl Drop for EpochToken {
    fn drop(&mut self) {
        let counter = unsafe { DomainCounter::local_instance(self.domain) };
        counter.unpin();
    }
}
```

### Backwards compatibility

```rust
/// Backwards-compatible alias. Existing code using Epoch::pin() gets an EpochToken
/// pinned to the default domain.
pub type EpochGuard = EpochToken;
```

---

## Repin

Repin is a lightweight operation: re-read the domain's global epoch and update the
token's `epoch_index`. If this is the outermost pin (`pin_count == 1`), also advance
`local_epoch` and reclaim stale garbage — exactly what `pin()` does on first entry,
but performed while already pinned.

### Safety contract

After `repin()`:
- **All raw pointers obtained before repin are potentially invalid.** Freed nodes from
  the old epoch may have been reclaimed during the repin's `generations.reclaim()` call.
- The caller must re-navigate from a safe starting point (e.g., collection head, or
  re-seek by key).
- Position types (`SkipNodePosition`, `ListNodePosition`) must not be reused across a
  repin boundary. They are already move-only (`!Copy + !Clone`), which helps, but the
  caller must still ensure no stale position is used after repin.

### Why repin matters

Without repin, a long-running scan holds its epoch for the entire duration. Other
reactors can bump the global epoch, but *this* reactor's `local_epoch` won't advance
until it unpins. That blocks `bump_epoch()` for the entire domain once any live
reactor stops observing the current global epoch.

With repin, the scan periodically re-observes the global epoch:

```
Scan starts: pin at epoch 10
  ... read 1000 entries ...
  token.repin()          ← now at epoch 12, stale garbage reclaimed
  ... re-seek to last key ...
  ... read 1000 entries ...
  token.repin()          ← now at epoch 13
  ...
Scan ends: drop token
```

This keeps `local_epoch` close to the global epoch, allowing other reactors' `bump_epoch()`
calls to succeed without waiting for the scan to complete.

### Nested pin behavior

If `pin_count > 1`, repin updates `epoch_index` on the token but does **not** advance
`local_epoch` or reclaim garbage — an outer pin may still hold references from the
earlier epoch. Only the outermost pin (`pin_count == 1`) triggers reclamation.

```
let outer = domain.pin();       // pin_count = 1, epoch = 10
let mut inner = domain.pin();   // pin_count = 2, epoch = 10
inner.repin();                  // inner sees 12, but local_epoch stays 10
drop(outer);                    // inner is now the sole pin
inner.repin();                  // local_epoch → 12 and stale bags reclaim,
                                // even though inner already observed 12
drop(inner);                    // pin_count = 0
```

---

## Guard Trait Integration

The `Guard` trait in `starfish-core/src/guard/mod.rs` abstracts over reclamation
strategies. To support domains, we add a domain-aware guard type.

### Option A: DomainGuard (new type, Guard trait unchanged)

```rust
/// A Guard implementation pinned to a specific EpochDomain.
pub struct DomainGuard {
    domain: Arc<DomainHandle>,
}

impl Guard for DomainGuard {
    type GuardedRef<'a, T: 'a> = DomainRef<'a, T>;
    type ReadGuard = EpochToken;

    fn pin() -> Self::ReadGuard {
        // Problem: needs access to the domain, but pin() is a static method.
        // This doesn't work without additional context.
        todo!()
    }
    ...
}
```

**Resolved prerequisite:** `Guard::pin()` and `Guard::make_ref()` are now instance methods, so
the guard stored in a collection supplies the domain context. `DomainGuard` remains to be
implemented.

### Option B: Guard trait gets domain context

Add a method that provides domain context from the guard stored in the collection:

```rust
pub trait Guard: Sized + Send + Sync {
    type GuardedRef<'a, T: 'a>: Deref<Target = T>;
    type ReadGuard: Sized;

    /// Pin using the context of this guard instance.
    /// For domain-aware guards, this pins the domain stored in self.
    /// For EpochGuard (crossbeam), this ignores self and calls epoch::pin().
    fn pin(&self) -> Self::ReadGuard;  // &self instead of no-self

    unsafe fn defer_destroy<N>(&self, node: *mut N, dealloc: unsafe fn(*mut N));
    unsafe fn make_ref<'a, T: 'a>(&self, ptr: *const T) -> Self::GuardedRef<'a, T>;
}
```

Collections already store a `G: Guard` instance. Changing `pin()` from associated
function to method lets domain-aware guards carry the domain reference:

```rust
pub struct DomainGuard {
    domain: *const EpochDomain,
}

impl Guard for DomainGuard {
    type ReadGuard = EpochToken;

    fn pin(&self) -> EpochToken {
        unsafe { &*self.domain }.pin()
    }

    unsafe fn defer_destroy<N>(&self, node: *mut N, dealloc: unsafe fn(*mut N)) {
        // Use the token from current pin context to defer within this domain.
        let token = unsafe { &*self.domain }.pin();
        // ... defer, token drops
    }
}
```

**This is the selected approach.** The change from `fn pin()` to `fn pin(&self)` has landed,
as has the equivalent `make_ref(&self, ...)` change. `Guard` no longer requires `Default`;
only collection constructors that synthesize a guard add `G: Default`, while `with_guard`
accepts a domain-bound guard with no meaningful default.

**Migration:** `EpochGuard` (crossbeam) and `DeferredGuard` add `&self` parameter but
ignore it — their `pin()` implementations are global, not instance-scoped.

---

## CooperativeInitializer Integration

Domains are dynamic, but the registry itself is initialized with the Coordinator.

```rust
impl CooperativeInitializer for Epoch {
    fn init(&self, coordinator: &Coordinator) {
        // Initialize default domain counters (as today).
        // Initialize domain registry.
    }

    unsafe fn init_reactor(&self, reactor: &Reactor) {
        // Set up default domain's counter for this reactor (as today).
        // Dynamic domains are joined lazily — no per-reactor init needed.
    }

    unsafe fn uninit_reactor(&self, reactor: &Reactor) {
        // Retire the default domain's counter via its atomic retired flag.
        // Retire ALL domain counters for this reactor the same way.
    }

    unsafe fn uninit(&self, coordinator: &Coordinator) {
        // After every reactor thread has joined, reclaim each domain's
        // counters and slot array exactly once.
    }
}
```

### Reactor shutdown and dynamic domains

Before `uninit_reactor`, terminal reactor cancellation drains scheduler-owned
active, delayed, I/O, and parked tasks while their initializer TLS remains
installed. When the hook then runs, it must retire the reactor from every domain
it joined without freeing or unpublishing any counter that a sibling can still
inspect. The registry provides an iterator over active domains. For each domain
with a non-null counter slot for this reactor:

1. Assert `pin_count == 0` as a backstop for pins that survived terminal task
   cancellation (for example, a forgotten guard).
2. Reclaim all 3 garbage bags.
3. Store `true` in the counter's separate atomic `retired` flag (Release ordering)
   so the retired reactor does not constrain advancement without consuming an epoch
   value.
4. Leave the counter pointer allocated and published.

Only coordinator-wide teardown, after every reactor thread has joined and every
per-reactor hook has completed, may null the slots and deallocate their counters. This
matches the current default-domain shutdown invariant and avoids both stale-minimum
reclamation stalls and cross-reactor reads of freed counters.

---

## Example: Memtable Lifecycle

```rust
// Create a memtable with its own epoch domain.
let domain = Epoch::create_domain(Cadence::Flush);
let memtable: SkipList<MvccKey<K>, Option<V>, DomainGuard> =
    SkipList::with_guard(DomainGuard::new(&domain));

// Writes go into the memtable. Deletes defer nodes into the domain's bags.
// Epoch never advances — Flush cadence. No reclamation overhead.
memtable.insert(MvccKey::new(key, txn_id), Some(value));

// Flush to SST...
flush_to_sst(&memtable);

// Drop the memtable, then drop the domain.
// DomainHandle::drop() bulk-frees all garbage bags across all reactors.
drop(memtable);
drop(domain);  // all deferred allocations reclaimed in one sweep
```

## Example: Long Scan with Repin

```rust
let token = hot_index_domain.pin();
let mut cursor_key: Option<K> = None;

loop {
    // Re-seek from last key (or start).
    let iter = match &cursor_key {
        Some(k) => index.range_from(k, &token),
        None => index.iter(&token),
    };

    for (i, entry) in iter.enumerate() {
        process(entry);
        cursor_key = Some(entry.key().clone());

        if i % 1024 == 0 {
            token.repin();  // allow reclamation, invalidates iter
            break;          // must re-seek
        }
    }

    if done { break; }
}
drop(token);
```

---

## Phased Implementation

The existing single global domain already supports `EpochGuard::repin()` with
single-reactor and nested-pin coverage. The dynamic-domain types and registry below
remain unimplemented.

### Phase 1: EpochDomain + EpochToken (core) — DONE

Extract `EpochDomain` and `DomainCounter` from the existing `Epoch` and `EpochCounter`.
The existing `Epoch` becomes a wrapper around a default `EpochDomain`. Introduce
`EpochToken` with `repin()`. All existing tests pass unchanged.

- [x] Refactor `Epoch` → `EpochDomain` + thin `Epoch` wrapper
- [x] Rename `EpochGuard` → `EpochToken`, keep type alias
- [x] Implement equivalent `repin()` behavior on the existing `EpochGuard`
- [x] Add tests for repin (single reactor, nested pins)
- [x] Carry that behavior into `EpochToken`
- [x] Non-intrusive destruction bags + `EpochToken::defer_destroy` (addition;
      see deviations)

### Phase 2: Domain Registry + Dynamic Domains — DONE

Add `DomainRegistry`, `DomainHandle`, `Epoch::create_domain()`. Implement lazy
`join()` and reactor shutdown cleanup.

- [x] `DomainRegistry` (lock-free append-only segment chain; see deviations)
- [x] `DomainHandle` with RAII drop (zero-pin assert + bulk-free)
- [x] `uninit_reactor` retires the reactor in every lifecycle-owned domain
      (flag-only; no bag access)
- [x] Tests: create/destroy domains, cross-domain independence, late join,
      lifecycle-surviving handles, panic paths

### Phase 3: Cadence Policies — Manual only (rest: w-74783e3dddbd)

Implement `Cadence` enum and integrate each variant:

- [x] `Manual`: explicit `try_bump()` (`#[non_exhaustive]` enum ships with
      only this variant)
- [ ] `Threshold`: inline check in `defer()`
- [ ] `Periodic`: reactor timer registration on join
- [ ] `Flush`: skip bump, bulk-free on drop
- [ ] Tests: each cadence variant, memory pressure scenarios

### Phase 4: Guard Trait Integration

Add `DomainGuard` on top of the completed instance-method Guard migration.

- [x] `Guard::pin()` and `Guard::make_ref()` instance-method migration
- [x] Remove the trait-wide `Default` bound; retain it only on default constructors
- [x] Update collection call sites to use the stored guard instance
- [x] `DomainGuard` implementation (src/domain_guard.rs: `DomainGuard` +
      `DomainRef`; `Default` binds once through TLS to a shared default-domain
      `Arc` plus lifecycle id and rejects concurrent foreign coordinators or a
      later lifecycle reusing the same `Epoch` before traversal;
      `DomainGuard::new(&handle)` binds a dynamic domain)
- [x] Tests: collections with `DomainGuard`
      (tests/domain_guard_test.rs: overlapping cross-reactor reads, deletes,
      inserts and reclamation bumps; two-coordinator default-target rejection;
      guarded-ref domain isolation; custom clone/off-reactor/closed-domain
      paths; plain-thread fail-fast; static Send/Sync/!Send assertions in the
      module tests)

---

## Open Questions

1. **Domain counter array sizing** — should the counter array be sized to
   `coordinator.reactor_count()` at domain creation time? Or use a growable structure
   for hot-add reactor support?

2. **Cross-domain deferred_delete** — what happens if a node allocated under domain A is
   deferred under domain B? Should we enforce domain affinity at the type level
   (token carries domain) or rely on debug_assert?

3. **Flush domain + deferred_delete** — in `Cadence::Flush`, `deferred_delete` still
   appends to garbage bags (tagged at the current epoch, which never advances). On
   `DomainHandle::drop()`, all bags are drained regardless of epoch. Should Flush
   domains skip the epoch tagging entirely and use a simpler append-only list?

4. **make_ref and domains** — `Guard::make_ref` now receives `&self`, so it can use the same
   domain context as `pin()`. The remaining question is whether `DomainGuard::make_ref`
   should require an already-active domain token or acquire protection itself.
