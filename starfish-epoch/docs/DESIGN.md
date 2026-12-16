# starfish-epoch — Design

**Status:** IN PROGRESS (domain refactor + DomainGuard landed; Cadence phase pending)
**Crate:** starfish-epoch
**Key files:** `src/domain.rs`, `src/domain_guard.rs`, `src/deferred.rs`, `src/destruction.rs`, `src/token.rs`, `src/registry.rs`, `src/epoch.rs`, `src/epoch_alloc.rs`

> Crate-level design rationale. Feature-level design, phase plan, and the
> authoritative "Deviations from the proposal" list: [epoch-domains.md](epoch-domains.md).
> Verification: [VERIFICATION.md](VERIFICATION.md). Cross-crate view: [docs/DESIGN.md](../../docs/DESIGN.md).

## 1. What this crate is

A reactor-integrated epoch-based memory reclaimer, organized around **epoch domains** so
independent subsystems (a memtable, a connection table) reclaim on independent cadences instead
of one global epoch coupling everyone's latency. It is the planned production reclaimer for
starfish-storage, and the bridge exists: [`DomainGuard`](../src/domain_guard.rs)
implements `starfish_core::guard::Guard`, so any guard-parameterized collection
runs with domain-scoped reclamation (`Default` targets the lifecycle's default
domain; `DomainGuard::new(&handle)` binds a dynamic domain).
Default-target guards bind their shared clones to one default-domain `Arc` and
process-unique lifecycle id on first use. They reject both concurrent foreign
coordinators and later lifecycles that reuse the same `Epoch` before traversal.

## 2. The protocol

- **Epoch ring**: per-domain `AtomicU32`, excluding `u32::MAX` so the ring length is divisible
  by 3 (compile-time asserted) — the `epoch % 3` bag rotation survives wraparound.
- **Per-reactor `DomainCounter`**: `local_epoch` (read cross-thread by `try_bump`), `retired`
  flag (out-of-band retirement), single-writer `pin_count` (owner thread only; plain load+store
  is a complete RMW), plus the two garbage-bag generations.
- **Advancement** (`try_bump`): E → E+1 CAS only after every published, non-retired counter has
  observed E. Null slots (never joined) are not participants.
- **The safety rule**: garbage retired at E is freed at **E+2** — advancing E+1 → E+2 proves no
  reactor still holds epoch-E references.
- **Race closure**: pin-vs-close and join-vs-bump are SeqCst Dekker handshakes; a joiner can
  miss at most one advance, harmless since reclamation needs two. A bump publishes an active
  participant before checking `closed`; close publishes `closed` and waits for participants
  before draining, so no epoch CAS can occur after a completed close.
- **Lifecycle ownership**: every dynamic domain stores a process-unique coordinator lifecycle
  id. `pin` compares it with reactor TLS before using the reactor index, preventing equal
  indices from two concurrently-live coordinators from co-owning one counter's bags. Reactor
  teardown applies the same stamp when snapshotting domains for retirement.
- **Pins are `!Send` tokens** (`EpochToken`): the drop decrement must land on the pinning
  reactor's counter. Pins may span `.await` in reactor-local tasks only (`spawn_external`
  requires `Send`, so the type system forbids it there). A long-lived pin freezes the domain;
  `repin` is the escape hatch — it reclaims only when it is the sole pin.

## 3. Two garbage paths

| | intrusive (`deferred.rs`) | non-intrusive (`destruction.rs`) |
|---|---|---|
| bookkeeping | written into the freed object's own first 16 bytes | side memory: `(node, destroy fn)` in 1 KB chunked segments |
| allocation requirement | `EpochAlloc` pads to ≥16 B / 8-align so every type fits | none |
| object state until E+2 | value already dropped; memory must never be read again | **completely untouched** — pinned readers may still traverse it |
| intended use | plain deferred frees (values, buffers) | **lock-free collection nodes** (keys and marked next pointers stay readable) |

This split is the crate's central contract: retired collection nodes must remain readable to
concurrent pinned readers until quiescence, so their reclamation records cannot live in the
object itself. Reclaim detaches destruction batches, publishes the observed epoch, and finishes
the old intrusive-bag pass before running user callbacks. Callbacks can therefore safely re-enter
pin/defer APIs without aliasing the counter's bags or having newly queued intrusive garbage swept
by the outer catch-up pass. Re-entry is supported during ordinary reactor-side catch-up, not
terminal close/teardown drains. During normal execution, reclaim collects callback panics across
the complete detached batch and, for terminal cleanup, across every exclusively owned counter and
registry slot before resuming the first panic. If cleanup is already running during another
unwind, the first callback panic is reported to stderr on a best-effort basis and aborts the
process immediately without invoking later callbacks; continuing from potentially corrupt
destructor state is unsupported.

## 4. Reactor integration

`Epoch` implements `CooperativeInitializer`: `init` sizes the default domain's slot array to the
reactor count; `init_reactor` publishes this reactor's counter and installs TLS (epoch pointer,
default counter, reactor index); `uninit_reactor` retires this reactor's counter in **every**
joined domain — **flag-only** (asserts zero pins, publishes `retired` out-of-band, touches no
bags) and deliberately **leaves the counter allocated** (siblings may still be draining and
scanning every counter); `uninit` reclaims the default domain's slots and counters after all
workers joined, then runs the registry's lifecycle-end sweep: dynamic domains are closed and
their bags **drained but their counter/slot memory is never freed there** — public read-side
operations (`try_bump`) may run concurrently on any thread holding a shared `Arc`, so that
memory is reclaimed only by `Drop for EpochDomain` at the last `Arc`. A pin that survives
terminal drain is a reported lifecycle error and a conservative stall — never a forced free.
Default-domain slot arrays are rebuilt per coordinator lifecycle, so one `Epoch` survives
reactor-count changes.

There is **no automatic advancement**: `Cadence` currently offers only `Manual`; the reactor
loop never bumps epochs. Periodic/Threshold/Flush cadences are Phase 3; the idle-reactor stall
(issue `w-f94e6f5ed3ab`) is the motivating problem.

## 5. Design decisions and their reasons

- **Stall over free**: every ambiguous teardown path (live pin at retirement, live pin at
  domain close) chooses leak/stall + report, never reclamation. Wrong-direction failures here
  are UAFs in every collection above.
- **Out-of-band retirement flag** instead of nulling the slot: a null would race with sibling
  scans; a published-but-retired counter is always safe to read.
- **`u32` ring, not `u64`**: wraparound is handled (divisible-by-3 ring + `epoch_distance`)
  rather than assumed unreachable; the wrap path is tested.
- **Type erasure without transmute** in the destruction path (typed read-back through
  `MaybeUninit` slots) — contrast `DeferredGuard`'s fn-pointer transmute in starfish-core.
- **Panic-before-deregister** in the registry: a domain with live pins is leaked with its `Arc`
  retained, so memory a live token may protect is never freed by teardown. During an existing
  unwind, Drop avoids a second panic (and process abort) while the armed abandoned-slot guard
  preserves the same lifecycle-sweep recovery path.
- **Flag-only retirement / exclusive-context drains**: garbage bags are mutated only on the
  owner thread under a pin-published Dekker, or in provably exclusive contexts (close-winner
  handle drop, lifecycle-end sweep, last-`Arc` drop). Per-reactor shutdown never touches bags —
  that is what makes a concurrent external-thread `DomainHandle::drop` safe.
- **Lock-free registry**: append-only atomic segment chain, deregistration is a retired flag,
  slot strong references released only at exclusive lifecycle points. No `Mutex` — registry
  touchpoints (`Drop`, coordinator thread) can neither block a reactor nor await a cooperative
  lock. `DomainId`s are monotonic (never reused); `Arc::ptr_eq` is the identity test.

## 6. Open design work

| Item | Phase | Notes |
|---|---|---|
| `Cadence::{Periodic, Threshold, Flush}` | 3 | reactor-loop integration points tabled in epoch-domains.md; issue `w-74783e3dddbd` |
| Idle-reactor epoch observation | — | issue `w-f94e6f5ed3ab`; interacts with reactor idle sleep |
