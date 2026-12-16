//! Segmented multi-producer, single-consumer queue with lock-free producer
//! coordination.
//!
//! Producers reserve slots through one non-wrapping global ticket CAS. Normal
//! pushes dereference a block only after winning a ticket; rare tagged block
//! transitions use producer-activity admission so the unique consumer can
//! reclaim drained blocks without an external guard. To preserve reservation
//! FIFO, an unpublished head reservation is temporarily unavailable through
//! [`Consumer::try_pop_published`]. The conventional [`Consumer::pop`]
//! operation waits for that reservation, so `None` means the queue was empty.
//! See `docs/mpsc-segmented-queue.md` for the complete safety argument.

use std::cell::Cell;
use std::marker::PhantomData;
use std::mem::MaybeUninit;
use std::ptr;

use crate::guard::ReclaimPanics;

#[cfg(loom)]
use loom::cell::UnsafeCell;
#[cfg(loom)]
use loom::sync::Arc;
#[cfg(loom)]
use loom::sync::atomic::{AtomicPtr, AtomicU64, AtomicUsize, Ordering};
#[cfg(not(loom))]
use std::cell::UnsafeCell;
#[cfg(not(loom))]
use std::sync::Arc;
#[cfg(not(loom))]
use std::sync::atomic::{AtomicPtr, AtomicU64, AtomicUsize, Ordering};

#[cfg(any(test, loom))]
type OracleArc<T> = std::sync::Arc<T>;

#[cfg(loom)]
const BLOCK_CAP: usize = 2;
#[cfg(not(loom))]
const BLOCK_CAP: usize = 192;

#[cfg(loom)]
const EXCLUSIVE_ACTIVITY_SHARDS: usize = 2;
#[cfg(not(loom))]
const EXCLUSIVE_ACTIVITY_SHARDS: usize = 16;
const ACTIVITY_SHARDS: usize = EXCLUSIVE_ACTIVITY_SHARDS + 1;
const SHARED_ACTIVITY_SHARD: usize = EXCLUSIVE_ACTIVITY_SHARDS;
// Keep the lap power-of-two so every producer/consumer offset is a mask rather
// than an integer division. The unused suffix separates block generations.
const LAP: u64 = (BLOCK_CAP + 1).next_power_of_two() as u64;
const BLOCK_GAP: u64 = LAP - BLOCK_CAP as u64;

#[cfg(not(loom))]
static NEXT_ACTIVITY_SHARD: AtomicUsize = AtomicUsize::new(0);

#[cfg(not(loom))]
std::thread_local! {
    // A thread gets a stable preferred slot. Collisions are handled per-call by
    // the shared fallback, so thread churn cannot permanently exhaust the fast
    // path and assigning the same slot to multiple threads remains correct.
    static ACTIVITY_SHARD: usize = {
        let shard = NEXT_ACTIVITY_SHARD.fetch_add(1, Ordering::Relaxed);
        shard % EXCLUSIVE_ACTIVITY_SHARDS
    };
}

const WRITE: usize = 1;
#[cfg(loom)]
const TRANSITION_HELP_SPINS: usize = 0;
#[cfg(not(loom))]
const TRANSITION_HELP_SPINS: usize = 64;

#[cold]
#[inline(never)]
fn abort_invariant(message: &'static str) -> ! {
    // Invariant failure paths must not acquire locks, allocate, format, or
    // perform fallible I/O: any of those can panic or block before aborting.
    // Materialize the static reason as a best-effort debugger aid; correctness
    // does not depend on it remaining recoverable after the abort.
    std::hint::black_box(message);
    std::process::abort();
}

/// Creates an empty segmented MPSC queue.
///
/// The returned [`Producer`] may be cloned and shared between threads. Exactly
/// one [`Consumer`] is created; it is movable between threads but neither
/// cloneable nor `Sync`.
pub fn channel<T>() -> (Producer<T>, Consumer<T>) {
    #[cfg(any(test, loom))]
    let block_counts = OracleArc::new(BlockCounts::default());

    let initial = allocate_block(
        0,
        #[cfg(any(test, loom))]
        &block_counts,
    );
    let inner = Arc::new(Inner {
        head_index: CachePadded::new(AtomicU64::new(0)),
        tail: CachePadded::new(Tail {
            index: AtomicU64::new(0),
            block: AtomicPtr::new(initial),
        }),
        consumer: CachePadded::new(UnsafeCell::new(ConsumerState {
            block: initial,
            index: 0,
            retired: Vec::new(),
            activity_hint: 0,
        })),
        active_producers: std::array::from_fn(|_| CachePadded::new(AtomicUsize::new(0))),
        #[cfg(loom)]
        next_activity_shard: std::sync::atomic::AtomicUsize::new(1),
        #[cfg(any(test, loom))]
        block_counts,
    });

    (
        Producer {
            inner: Arc::clone(&inner),
            #[cfg(loom)]
            activity_shard: 0,
        },
        Consumer {
            inner,
            _not_sync: PhantomData,
        },
    )
}

/// Cloneable sending half of a segmented MPSC queue.
pub struct Producer<T> {
    inner: Arc<Inner<T>>,
    #[cfg(loom)]
    activity_shard: usize,
}

impl<T> Clone for Producer<T> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            #[cfg(loom)]
            activity_shard: self
                .inner
                .next_activity_shard
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                % EXCLUSIVE_ACTIVITY_SHARDS,
        }
    }
}

impl<T> Producer<T> {
    /// Appends `value` to the queue.
    ///
    /// Producers may complete publication out of order, but the consumer never
    /// returns a later slot before the earliest reservation and therefore
    /// observes reservation FIFO.
    /// Producer-side reservation and helping are lock-free: one producer never
    /// waits for another producer to publish.
    pub fn push(&self, value: T) {
        self.push_with(
            value,
            #[cfg(test)]
            None,
            #[cfg(any(test, feature = "mpsc_test_hooks"))]
            None,
        );
    }

    /// Pushes a value while invoking a test hook after reservation and before
    /// publication.
    ///
    /// This is exposed only to Starfish's cross-crate reactor regression tests.
    /// The hook must return normally. If it panics, the queue aborts rather than
    /// allowing an unwind to strand the unpublished reservation.
    #[cfg(any(test, feature = "mpsc_test_hooks"))]
    #[doc(hidden)]
    pub fn push_after_claim(&self, value: T, after_claim: &mut dyn FnMut()) {
        self.push_with(
            value,
            #[cfg(test)]
            None,
            Some(after_claim),
        );
    }

    #[cfg(all(test, loom))]
    fn push_after_tail_snapshot(&self, value: T, after_snapshot: &mut dyn FnMut()) {
        self.push_with(value, Some(after_snapshot), None);
    }

    fn push_with(
        &self,
        value: T,
        #[cfg(test)] mut after_snapshot: Option<&mut dyn FnMut()>,
        #[cfg(any(test, feature = "mpsc_test_hooks"))] mut after_claim: Option<&mut dyn FnMut()>,
    ) {
        let mut tail = self.inner.tail.0.index.load(Ordering::Acquire);
        let mut block = self.inner.tail.0.block.load(Ordering::Acquire);
        let mut transition_spins = 0;
        let mut reservation_backoff = 0u32;
        #[cfg(test)]
        if let Some(after_snapshot) = after_snapshot.take() {
            after_snapshot();
        }
        loop {
            let offset = (tail % LAP) as usize;
            if offset > BLOCK_CAP {
                abort_invariant("tail index points inside the transition gap");
            }
            if offset == BLOCK_CAP || is_tagged(block) {
                // The last-slot owner normally completes the short transition.
                // Let it do so before joining the rare helping path, which
                // otherwise makes every producer stampede through activity
                // admission and redundant successor allocation.
                if transition_spins < TRANSITION_HELP_SPINS {
                    transition_spins += 1;
                    std::hint::spin_loop();
                    tail = self.inner.tail.0.index.load(Ordering::Acquire);
                    block = self.inner.tail.0.block.load(Ordering::Acquire);
                    continue;
                }
                // A helper may dereference the transition block only after
                // activity admission. The last-slot owner uses its reservation
                // instead and normally completes this transition itself.
                let activity = self.enter_activity();
                let observed_tail = self.inner.tail.0.index.load(Ordering::Acquire);
                let observed_block = self.inner.tail.0.block.load(Ordering::Acquire);
                let confirmed_tail = self.inner.tail.0.index.load(Ordering::Acquire);
                if confirmed_tail == observed_tail
                    && ((observed_tail % LAP) as usize == BLOCK_CAP || is_tagged(observed_block))
                {
                    self.inner
                        .help_tail_transition(observed_tail, observed_block, Some(&activity));
                }
                drop(activity);
                transition_spins = 0;
                tail = self.inner.tail.0.index.load(Ordering::Acquire);
                block = self.inner.tail.0.block.load(Ordering::Acquire);
                continue;
            }

            let Some(next_tail) = tail.checked_add(1) else {
                // Reservation indices deliberately never wrap: repeating an
                // index could let a stalled producer validate a recycled block.
                abort_invariant("reservation index exhausted");
            };
            match self.inner.tail.0.index.compare_exchange_weak(
                tail,
                next_tail,
                Ordering::SeqCst,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    // No recoverable panic may occur after this reservation and
                    // before WRITE publication. Unwinding would strand the FIFO
                    // head and leave final destruction unable to distinguish a
                    // moved/uninitialized slot from a live value.
                    // The successful monotonic ticket validates `block`: if it
                    // had stopped being the tail block, the index CAS could not
                    // have succeeded. The consumer cannot pass this unpublished
                    // reservation, so the block remains allocated until WRITE.
                    let block_ref = unsafe { self.inner.block_ref(block) };
                    if block_ref.start + offset as u64 != tail {
                        abort_invariant("reserved ticket does not match block slot");
                    }

                    #[cfg(any(test, feature = "mpsc_test_hooks"))]
                    if let Some(after_claim) = after_claim.take() {
                        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(after_claim)) {
                            Ok(()) => {}
                            Err(payload) => {
                                // Panic payload destruction is arbitrary user
                                // code and may panic again. Leak it before the
                                // diverging abort so no unwind can cross the
                                // unpublished reservation.
                                std::mem::forget(payload);
                                abort_invariant("post-claim test hook panicked");
                            }
                        }
                    }

                    if offset + 1 == BLOCK_CAP {
                        self.inner.help_tail_transition(next_tail, block, None);
                    }

                    let slot = &block_ref.slots[offset];
                    // SAFETY: the successful ticket is the unique owner of this
                    // slot, and the consumer waits for WRITE before accessing it.
                    unsafe {
                        with_cell_mut(&slot.value, |destination| {
                            (*destination).write(value);
                        });
                    }
                    // The last-slot transition completes before this Release,
                    // so the consumer's Acquire also observes the successor.
                    #[cfg(loom)]
                    self.inner.block_counts.assert_live(block);
                    slot.state.store(WRITE, Ordering::Release);
                    return;
                }
                Err(observed) => {
                    tail = observed;
                    block = self.inner.tail.0.block.load(Ordering::Acquire);
                    for _ in 0..1 << reservation_backoff.min(6) {
                        std::hint::spin_loop();
                    }
                    reservation_backoff = (reservation_backoff + 1).min(7);
                }
            }
        }
    }

    /// Returns an advisory snapshot of the current queue population.
    ///
    /// This is O(1). A concurrent operation may make the result stale
    /// immediately after the sampled atomics.
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner.snapshot_len()
    }

    /// Returns an advisory snapshot indicating whether the queue is empty.
    ///
    /// This is an O(1) structural probe. A concurrent operation may make the
    /// result stale immediately after the sampled atomics.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        // Producer-side callers do not supply the reactor owner's preceding
        // fence, so keep this standalone advisory sample SeqCst.
        let head = self.inner.head_index.0.load(Ordering::SeqCst);
        let tail = self.inner.tail.0.index.load(Ordering::SeqCst);
        head == tail
    }

    #[inline]
    fn enter_activity(&self) -> ActiveProducer<'_, T> {
        ActiveProducer::enter(&self.inner, self.activity_shard())
    }

    #[cfg(not(loom))]
    #[inline]
    fn activity_shard(&self) -> usize {
        ACTIVITY_SHARD.with(|shard| *shard)
    }

    #[cfg(loom)]
    #[inline]
    fn activity_shard(&self) -> usize {
        self.activity_shard
    }
}

/// Unique receiving half of a segmented MPSC queue.
///
/// `Consumer<T>` is `Send` when `T` is `Send`, but it is deliberately not
/// `Sync` and cannot be cloned. These traits make two concurrent consumers
/// unrepresentable through the safe API.
pub struct Consumer<T> {
    inner: Arc<Inner<T>>,
    _not_sync: PhantomData<Cell<()>>,
}

impl<T> Consumer<T> {
    /// Removes the oldest reserved value, returning `None` only when no head
    /// reservation exists.
    ///
    /// If a producer reserved the head slot but has not published it yet, this
    /// bounded-spins and then yields while waiting for publication. Use
    /// [`Self::try_pop_published`] when the caller must not wait.
    pub fn pop(&self) -> Option<T> {
        #[cfg(not(loom))]
        let mut spins = 0;
        loop {
            if let Some(value) = self.try_pop_published() {
                return Some(value);
            }
            if self.is_empty() {
                return None;
            }
            #[cfg(loom)]
            loom::thread::yield_now();
            #[cfg(not(loom))]
            if spins < 64 {
                spins += 1;
                std::hint::spin_loop();
            } else {
                std::thread::yield_now();
            }
        }
    }

    /// Attempts to remove the oldest published reservation without waiting.
    ///
    /// `None` means only that the head is not currently consumable: the queue
    /// may be empty, or its FIFO head may be reserved but unpublished. Use
    /// [`Self::is_empty`] when that distinction matters. This deliberately
    /// named publication probe never consumes a later slot.
    pub fn try_pop_published(&self) -> Option<T> {
        // SAFETY: Consumer is unique, !Clone, and !Sync. No producer touches
        // ConsumerState, and this invokes no user callback while it is borrowed.
        unsafe { with_cell_mut(&self.inner.consumer.0, |state| self.pop_with(&mut *state)) }
    }

    unsafe fn pop_with(&self, state: &mut ConsumerState<T>) -> Option<T> {
        self.inner.try_reclaim_retired(state);

        let block = state.block;
        let offset = (state.index % LAP) as usize;
        if offset >= BLOCK_CAP {
            abort_invariant("consumer index points at a transition sentinel");
        }
        let boundary = offset + 1 == BLOCK_CAP;
        let (value, next) = {
            // SAFETY: the consumer's current block is not placed in `retired`
            // until after this scope ends and state advances to its successor.
            let block_ref = unsafe { self.inner.block_ref(block) };
            let slot = &block_ref.slots[offset];
            // Inspect only publication so both successful pops and polling
            // misses avoid the producer-hot claim count. The method is named
            // as a publication probe rather than an emptiness probe: callers
            // that need the distinction use the separate structural query.
            if slot.state.load(Ordering::Acquire) != WRITE {
                return None;
            }
            // SAFETY: the WRITE Acquire observed the producer's initialized
            // value; the unique consumer reads this slot exactly once.
            let value = unsafe { with_cell_mut(&slot.value, |value| (*value).assume_init_read()) };
            let next = if boundary {
                block_ref.next.load(Ordering::Acquire)
            } else {
                ptr::null_mut()
            };
            (value, next)
        };

        if boundary {
            if next.is_null() {
                // As above, the value has already moved out; fail fast rather
                // than unwind through a state that cannot be dropped safely.
                abort_invariant("published last slot has no successor");
            }
            state.block = next;
            state.index = state
                .index
                .checked_add(1 + BLOCK_GAP)
                .unwrap_or_else(|| abort_invariant("consumer index exhausted at boundary"));
            self.inner
                .head_index
                .0
                .store(state.index, Ordering::Release);
            state.retired.push(block);
            self.inner.try_reclaim_retired(state);
        } else {
            state.index = state
                .index
                .checked_add(1)
                .unwrap_or_else(|| abort_invariant("consumer index exhausted"));
            self.inner
                .head_index
                .0
                .store(state.index, Ordering::Release);
        }

        Some(value)
    }

    /// Returns an advisory snapshot of the current queue population.
    ///
    /// This is O(1).
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner.snapshot_len()
    }

    /// Returns an advisory snapshot indicating whether the queue is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        // Reactor::run supplies the preceding SeqCst fence used by the
        // [MPSC_SLEEP_HANDSHAKE]. These Acquire loads observe queue structure;
        // the fence pair, not stronger loads here, carries the lost-wake proof.
        let head = self.inner.head_index.0.load(Ordering::Acquire);
        let tail = self.inner.tail.0.index.load(Ordering::Acquire);
        head == tail
    }

    #[cfg(test)]
    fn retired_len(&self) -> usize {
        // SAFETY: tests call this through the unique Consumer and never
        // concurrently with another consumer operation.
        unsafe { with_cell_mut(&self.inner.consumer.0, |state| (*state).retired.len()) }
    }
}

#[repr(align(128))]
struct CachePadded<T>(T);

impl<T> CachePadded<T> {
    fn new(value: T) -> Self {
        Self(value)
    }
}

#[inline]
fn tag<T>(block: *mut Block<T>) -> *mut Block<T> {
    block.map_addr(|address| address | 1)
}

#[inline]
fn untag<T>(block: *mut Block<T>) -> *mut Block<T> {
    block.map_addr(|address| address & !1)
}

#[inline]
fn is_tagged<T>(block: *mut Block<T>) -> bool {
    block.addr() & 1 != 0
}

struct Slot<T> {
    value: UnsafeCell<MaybeUninit<T>>,
    state: AtomicUsize,
}

impl<T> Slot<T> {
    fn new() -> Self {
        Self {
            value: UnsafeCell::new(MaybeUninit::uninit()),
            state: AtomicUsize::new(0),
        }
    }
}

#[repr(align(64))]
struct Block<T> {
    next: AtomicPtr<Block<T>>,
    start: u64,
    slots: [Slot<T>; BLOCK_CAP],
    #[cfg(any(test, loom))]
    block_counts: OracleArc<BlockCounts>,
}

#[cfg(any(test, loom))]
impl<T> Drop for Block<T> {
    fn drop(&mut self) {
        self.block_counts
            .dropped
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

struct ConsumerState<T> {
    block: *mut Block<T>,
    index: u64,
    retired: Vec<*mut Block<T>>,
    activity_hint: usize,
}

struct Tail<T> {
    index: AtomicU64,
    block: AtomicPtr<Block<T>>,
}

struct Inner<T> {
    head_index: CachePadded<AtomicU64>,
    tail: CachePadded<Tail<T>>,
    consumer: CachePadded<UnsafeCell<ConsumerState<T>>>,
    // Preferred slots are zero/one flags acquired by CAS and released by a
    // Release store. Colliding callers use the final RMW-only shared counter.
    active_producers: [CachePadded<AtomicUsize>; ACTIVITY_SHARDS],
    #[cfg(loom)]
    next_activity_shard: std::sync::atomic::AtomicUsize,
    #[cfg(any(test, loom))]
    block_counts: OracleArc<BlockCounts>,
}

// SAFETY: T crosses threads only by unique slot ownership followed by a
// Release/Acquire publication. Producers never access ConsumerState; the sole
// Consumer or final exclusive Inner::drop is its only accessor.
unsafe impl<T: Send> Send for Inner<T> {}
// SAFETY: the same invariants permit shared producer access. Every field that
// producers mutate is atomic or belongs to a uniquely claimed slot.
unsafe impl<T: Send> Sync for Inner<T> {}

impl<T> Inner<T> {
    fn snapshot_len(&self) -> usize {
        // Read head first. Observing a published head imports the reservation
        // ticket that enabled it, so the following tail load cannot precede
        // that ticket in the tail index's modification order. Saturation keeps
        // this advisory API non-fatal even if a future ordering change violates
        // that proof.
        let head = self.head_index.0.load(Ordering::SeqCst);
        let tail = self.tail.0.index.load(Ordering::SeqCst);
        snapshot_len_from(head, tail)
    }

    fn allocate_block(&self, start: u64) -> *mut Block<T> {
        allocate_block(
            start,
            #[cfg(any(test, loom))]
            &self.block_counts,
        )
    }

    fn ensure_next(&self, block: &Block<T>, start: u64) -> *mut Block<T> {
        let existing = block.next.load(Ordering::Acquire);
        if !existing.is_null() {
            return existing;
        }

        let candidate = self.allocate_block(start);
        match block.next.compare_exchange(
            ptr::null_mut(),
            candidate,
            Ordering::Release,
            Ordering::Acquire,
        ) {
            Ok(_) => candidate,
            Err(installed) => {
                // SAFETY: this allocation was never published; no other thread
                // can hold or access it.
                unsafe { self.drop_unpublished_block(candidate) };
                if installed.is_null() {
                    abort_invariant("successor installation lost its winner");
                }
                installed
            }
        }
    }

    fn help_tail_transition(
        &self,
        sentinel: u64,
        observed_block: *mut Block<T>,
        activity: Option<&ActiveProducer<'_, T>>,
    ) {
        // `activity` is the lifetime proof for helpers. The last-slot owner
        // passes None because its unpublished reservation pins the old block.
        let _ = activity;
        if (sentinel % LAP) as usize != BLOCK_CAP {
            if is_tagged(observed_block) {
                let untagged = untag(observed_block);
                let _ = self.tail.0.block.compare_exchange(
                    observed_block,
                    untagged,
                    Ordering::Release,
                    Ordering::Relaxed,
                );
            }
            return;
        }

        let next_start = sentinel
            .checked_add(BLOCK_GAP)
            .unwrap_or_else(|| abort_invariant("tail transition index exhausted"));
        let old_start = sentinel - BLOCK_CAP as u64;
        let mut current = observed_block;
        loop {
            if self.tail.0.index.load(Ordering::Acquire) != sentinel {
                return;
            }

            let raw = untag(current);
            // SAFETY: the last-slot owner keeps its block live through WRITE;
            // every other helper holds producer activity before sampling the
            // transition pointer. The immutable start distinguishes the old
            // and successor blocks without separately published metadata.
            let current_ref = unsafe { self.block_ref(raw) };
            if current_ref.start == next_start {
                let _ = self.tail.0.index.compare_exchange(
                    sentinel,
                    next_start,
                    Ordering::Release,
                    Ordering::Acquire,
                );
                let tagged_next = tag(raw);
                let _ = self.tail.0.block.compare_exchange(
                    tagged_next,
                    raw,
                    Ordering::Release,
                    Ordering::Relaxed,
                );
                return;
            }
            if current_ref.start != old_start {
                return;
            }

            // The last-slot owner must always link the successor before WRITE,
            // even if another helper wins every tail-publication CAS.
            let next = self.ensure_next(current_ref, next_start);
            let tagged_old = tag(raw);
            if !is_tagged(current) {
                match self.tail.0.block.compare_exchange(
                    raw,
                    tagged_old,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => {}
                    Err(observed) => {
                        current = observed;
                        continue;
                    }
                }
            }

            let tagged_next = tag(next);
            match self.tail.0.block.compare_exchange(
                tagged_old,
                tagged_next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {}
                Err(observed) => {
                    current = observed;
                    continue;
                }
            }

            let _ = self.tail.0.index.compare_exchange(
                sentinel,
                next_start,
                Ordering::Release,
                Ordering::Acquire,
            );
            let _ = self.tail.0.block.compare_exchange(
                tagged_next,
                next,
                Ordering::Release,
                Ordering::Relaxed,
            );
            return;
        }
    }

    fn try_reclaim_retired(&self, state: &mut ConsumerState<T>) {
        self.try_reclaim_retired_with(state, |_| {});
    }

    fn try_reclaim_retired_with(
        &self,
        state: &mut ConsumerState<T>,
        mut after_zero_observation: impl FnMut(usize),
    ) {
        if state.retired.is_empty() {
            return;
        }
        // Cheaply reject the common non-quiescent case before paying for a
        // SeqCst zero-to-zero RMW on every shard. These loads never authorize
        // reclamation; stale zeros are caught by the proof scan below.
        for offset in 0..ACTIVITY_SHARDS {
            let shard = (state.activity_hint + offset) % ACTIVITY_SHARDS;
            if self.active_producers[shard].0.load(Ordering::Relaxed) != 0 {
                state.activity_hint = shard;
                return;
            }
        }

        // On a preferred slot, a successful zero-to-zero RMW reads either its
        // producer's Release exit or the preceding zero scan; on the shared
        // fallback it extends the RMW-only activity release sequence. A caller
        // admitted after its slot was checked acquires the head publication
        // before loading a block pointer; one admitted earlier keeps either its
        // preferred slot or the shared fallback nonzero.
        for (index, shard) in self.active_producers.iter().enumerate() {
            if shard
                .0
                .compare_exchange(0, 0, Ordering::SeqCst, Ordering::Relaxed)
                .is_err()
            {
                return;
            }
            after_zero_observation(index);
        }

        #[cfg(debug_assertions)]
        {
            let tail = untag(self.tail.0.block.load(Ordering::Relaxed));
            if state.retired.contains(&tail) {
                abort_invariant("retired list contains the current tail block");
            }
        }

        for retired in state.retired.drain(..) {
            // SAFETY: the block is detached from consumer traversal and the
            // complete SeqCst zero scan proves no producer can retain it.
            unsafe { self.reclaim_retired_block(retired) };
        }
    }

    #[inline]
    unsafe fn block_ref(&self, block: *mut Block<T>) -> &Block<T> {
        #[cfg(loom)]
        self.block_counts.assert_live(block);
        // SAFETY: producer callers either own a monotonic reservation ticket,
        // hold transition-helper activity, or are the last-slot owner. The
        // unique consumer and final Inner drop own their traversal state.
        // Under Loom the external registry also checks logical liveness.
        unsafe { &*block }
    }

    unsafe fn drop_unpublished_block(&self, block: *mut Block<T>) {
        #[cfg(loom)]
        self.block_counts.remove_live(block);
        // SAFETY: the caller proves this block was never published.
        unsafe { drop(Box::from_raw(block)) };
    }

    unsafe fn reclaim_retired_block(&self, block: *mut Block<T>) {
        #[cfg(loom)]
        {
            // Loom does not track the liveness of ordinary Box allocations.
            // Mark the address dead for the external oracle, but retain the
            // allocation until final drop so allocator reuse cannot hide ABA.
            self.block_counts.defer_block(block);
        }
        #[cfg(not(loom))]
        {
            // SAFETY: the caller proved producer quiescence for this detached
            // block, so no raw pointer can still be dereferenced.
            unsafe { drop(Box::from_raw(block)) };
        }
    }

    unsafe fn drop_live_block(&self, block: *mut Block<T>) {
        #[cfg(loom)]
        self.block_counts.remove_live(block);
        // SAFETY: final Inner drop is exclusive, or the allocation was never
        // published, and the caller has finished every contained value.
        unsafe { drop(Box::from_raw(block)) };
    }
}

fn snapshot_len_from(head: u64, tail: u64) -> usize {
    // The multiplication and usize conversion cannot saturate on supported
    // 64-bit targets for this LAP/BLOCK_GAP relationship; retain the guards so
    // the advisory API stays non-fatal if either representation changes.
    let physical = tail.saturating_sub(head);
    let crossed_laps = (tail / LAP).saturating_sub(head / LAP);
    let logical = physical.saturating_sub(crossed_laps.saturating_mul(BLOCK_GAP));
    usize::try_from(logical).unwrap_or(usize::MAX)
}

impl<T> Drop for Inner<T> {
    fn drop(&mut self) {
        if self
            .active_producers
            .iter()
            .any(|shard| shard.0.load(Ordering::Relaxed) != 0)
        {
            abort_invariant("final queue drop observed an active producer");
        }
        let mut panics = ReclaimPanics::new();
        // SAFETY: the final Arc drop has exclusive access to ConsumerState.
        unsafe {
            with_cell_mut(&self.consumer.0, |state| {
                self.drop_remaining(&mut *state, &mut panics);
            });
        }
        panics.finish();
    }
}

impl<T> Inner<T> {
    unsafe fn drop_remaining(&self, state: &mut ConsumerState<T>, panics: &mut ReclaimPanics) {
        #[cfg(loom)]
        // SAFETY: final Arc drop is exclusive. These blocks were already
        // logically reclaimed and retained only for Loom's liveness oracle.
        unsafe {
            self.block_counts.drop_deferred::<T>();
        }

        for retired in state.retired.drain(..) {
            // SAFETY: final Arc drop gives exclusive access and retired blocks
            // contain only values already moved out by the consumer.
            unsafe { self.drop_live_block(retired) };
        }

        let mut block = state.block;
        let mut index = state.index;
        let tail = self.tail.0.index.load(Ordering::Relaxed);
        while index < tail {
            let offset = (index % LAP) as usize;
            if offset >= BLOCK_CAP {
                abort_invariant("final drop index points at a transition sentinel");
            }
            let next = {
                // SAFETY: final Arc drop is exclusive (the external Arc/thread
                // ownership synchronization happens before this destructor),
                // and the linked chain owns each remaining block exactly once.
                // The reference ends before the allocation is released below.
                let block_ref = unsafe { self.block_ref(block) };
                let slot = &block_ref.slots[offset];
                if slot.state.load(Ordering::Acquire) == WRITE {
                    panics.run(|| {
                        // SAFETY: WRITE marks a published value, and `index`
                        // excludes every slot already consumed. It is dropped once.
                        unsafe {
                            with_cell_mut(&slot.value, |value| {
                                (*value).assume_init_drop();
                            });
                        }
                    });
                }
                if offset + 1 == BLOCK_CAP {
                    block_ref.next.load(Ordering::Relaxed)
                } else {
                    ptr::null_mut()
                }
            };
            index = index
                .checked_add(1)
                .unwrap_or_else(|| abort_invariant("drop index exhausted"));
            if offset + 1 == BLOCK_CAP {
                if next.is_null() {
                    abort_invariant("final drop reached an unlinked successor");
                }
                // SAFETY: all published values owned by this block were consumed
                // or dropped above, and no handle can retain the block.
                unsafe { self.drop_live_block(block) };
                block = next;
                index = index
                    .checked_add(BLOCK_GAP)
                    .unwrap_or_else(|| abort_invariant("drop index exhausted at boundary"));
            }
        }
        if !block.is_null() {
            // SAFETY: final Inner drop is exclusive and this is the last live block.
            unsafe { self.drop_live_block(block) };
        }
    }
}

struct ActiveProducer<'a, T> {
    inner: &'a Inner<T>,
    shard: usize,
}

impl<'a, T> ActiveProducer<'a, T> {
    fn enter(inner: &'a Inner<T>, shard: usize) -> Self {
        Self::enter_with(inner, shard, || {})
    }

    #[cfg(all(test, loom))]
    fn enter_after_collision(
        inner: &'a Inner<T>,
        shard: usize,
        after_collision: impl FnOnce(),
    ) -> Self {
        Self::enter_with(inner, shard, after_collision)
    }

    fn enter_with(inner: &'a Inner<T>, shard: usize, after_collision: impl FnOnce()) -> Self {
        let counter = &inner.active_producers[shard].0;
        let shard = if counter
            .compare_exchange(0, 1, Ordering::SeqCst, Ordering::Relaxed)
            .is_ok()
        {
            shard
        } else {
            after_collision();
            let counter = &inner.active_producers[SHARED_ACTIVITY_SHARD].0;
            let previous = counter.fetch_add(1, Ordering::SeqCst);
            if previous == usize::MAX {
                // Reaching the fallback counter boundary would require
                // usize::MAX simultaneous calls, which cannot fit in memory.
                abort_invariant("shared activity counter exhausted");
            }
            SHARED_ACTIVITY_SHARD
        };
        Self { inner, shard }
    }
}

impl<T> Drop for ActiveProducer<'_, T> {
    fn drop(&mut self) {
        // This runs after the producer's final raw block access (including the
        // last-slot tail CAS and WRITE publication). A preferred owner releases
        // its zero/one flag; a colliding caller extends the shared counter's
        // unbroken RMW release sequence.
        let counter = &self.inner.active_producers[self.shard].0;
        if self.shard < EXCLUSIVE_ACTIVITY_SHARDS {
            #[cfg(debug_assertions)]
            if counter.load(Ordering::Relaxed) != 1 {
                abort_invariant("preferred activity owner lost exclusivity");
            }
            counter.store(0, Ordering::Release);
        } else {
            let previous = counter.fetch_sub(1, Ordering::Release);
            if previous == 0 {
                abort_invariant("shared activity counter underflowed");
            }
        }
    }
}

fn allocate_block<T>(
    start: u64,
    #[cfg(any(test, loom))] block_counts: &OracleArc<BlockCounts>,
) -> *mut Block<T> {
    // Allocate the full block before initializing it. `Box::new(Block { .. })`
    // is permitted to materialize the BLOCK_CAP-sized value on the stack,
    // which is undesirable for a public generic queue with a large `T`.
    let block = Box::into_raw(Box::<Block<T>>::new_uninit()).cast::<Block<T>>();
    // SAFETY: `block` points to a fresh, correctly aligned allocation large
    // enough for Block<T>. Every field and array element is initialized exactly
    // once before the pointer is published or reconstructed as a Box<Block<T>>.
    unsafe {
        ptr::addr_of_mut!((*block).next).write(AtomicPtr::new(ptr::null_mut()));
        ptr::addr_of_mut!((*block).start).write(start);
        let slots = ptr::addr_of_mut!((*block).slots).cast::<Slot<T>>();
        for index in 0..BLOCK_CAP {
            slots.add(index).write(Slot::new());
        }
        #[cfg(any(test, loom))]
        ptr::addr_of_mut!((*block).block_counts).write(OracleArc::clone(block_counts));
    }
    #[cfg(any(test, loom))]
    block_counts
        .allocated
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    #[cfg(loom)]
    block_counts.register(block);
    block
}

#[cfg(not(loom))]
unsafe fn with_cell_mut<T, R>(cell: &UnsafeCell<T>, f: impl FnOnce(*mut T) -> R) -> R {
    f(cell.get())
}

#[cfg(loom)]
unsafe fn with_cell_mut<T, R>(cell: &UnsafeCell<T>, f: impl FnOnce(*mut T) -> R) -> R {
    cell.with_mut(f)
}

#[cfg(any(test, loom))]
struct BlockCounts {
    allocated: std::sync::atomic::AtomicUsize,
    dropped: std::sync::atomic::AtomicUsize,
    #[cfg(loom)]
    live: std::sync::Mutex<Vec<usize>>,
    #[cfg(loom)]
    deferred: std::sync::Mutex<Vec<usize>>,
}

#[cfg(any(test, loom))]
impl Default for BlockCounts {
    fn default() -> Self {
        Self {
            allocated: std::sync::atomic::AtomicUsize::new(0),
            dropped: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(loom)]
            live: std::sync::Mutex::new(Vec::new()),
            #[cfg(loom)]
            deferred: std::sync::Mutex::new(Vec::new()),
        }
    }
}

#[cfg(loom)]
impl BlockCounts {
    fn register<T>(&self, block: *mut Block<T>) {
        let address = block as usize;
        let mut live = self.live.lock().unwrap();
        assert!(
            !live.contains(&address),
            "Loom block address was reused while still live"
        );
        live.push(address);
    }

    fn assert_live<T>(&self, block: *mut Block<T>) {
        let address = block as usize;
        assert!(
            self.live.lock().unwrap().contains(&address),
            "MPSC queue attempted to dereference a logically freed block"
        );
    }

    fn remove_live<T>(&self, block: *mut Block<T>) {
        let address = block as usize;
        let mut live = self.live.lock().unwrap();
        let index = live
            .iter()
            .position(|candidate| *candidate == address)
            .expect("MPSC queue block was freed twice or after logical reclamation");
        live.swap_remove(index);
    }

    fn defer_block<T>(&self, block: *mut Block<T>) {
        self.remove_live(block);
        self.deferred.lock().unwrap().push(block as usize);
    }

    unsafe fn drop_deferred<T>(&self) {
        let deferred = std::mem::take(&mut *self.deferred.lock().unwrap());
        for address in deferred {
            // SAFETY: logically reclaimed blocks stay allocated only in this
            // list, which final exclusive Inner drop drains exactly once.
            unsafe { drop(Box::from_raw(address as *mut Block<T>)) };
        }
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use std::collections::HashSet;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::rc::Rc;
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicUsize as StdAtomicUsize, Ordering as StdOrdering};
    use std::thread;

    use static_assertions::{assert_impl_all, assert_not_impl_any};

    use super::{
        BLOCK_CAP, Block, Consumer, EXCLUSIVE_ACTIVITY_SHARDS, LAP, Ordering, Producer,
        SHARED_ACTIVITY_SHARD, abort_invariant, channel, is_tagged, snapshot_len_from, untag,
    };

    #[test]
    fn handle_traits_encode_one_consumer() {
        assert_impl_all!(Producer<String>: Clone, Send, Sync);
        assert_impl_all!(Consumer<String>: Send);
        assert_not_impl_any!(Consumer<String>: Clone, Sync);
        assert_not_impl_any!(Producer<Rc<()>>: Send, Sync);
        assert_not_impl_any!(Consumer<Rc<()>>: Send, Sync);
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "spawns the current test executable to verify process-abort policy"
    )]
    fn panicking_post_claim_hook_payload_never_unwinds() {
        const CHILD_ENV: &str = "STARFISH_MPSC_PANICKING_HOOK_CHILD";
        const TEST_NAME: &str =
            "data_structures::queue::mpsc::tests::panicking_post_claim_hook_payload_never_unwinds";
        const PAYLOAD_DROP_MARKER: &str = "post-claim panic payload destructor ran";
        const HOOK_RETURN_MARKER: &str = "post-claim hook unexpectedly returned";

        if std::env::var_os(CHILD_ENV).is_none() {
            let output = std::process::Command::new(
                std::env::current_exe().expect("test executable must exist"),
            )
            .args(["--exact", TEST_NAME, "--nocapture"])
            .env(CHILD_ENV, "1")
            .output()
            .expect("post-claim panic child must start");
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);

            assert!(
                !output.status.success(),
                "post-claim panic child unexpectedly survived\nstdout:\n{stdout}\nstderr:\n{stderr}"
            );
            assert!(
                !stderr.contains(PAYLOAD_DROP_MARKER),
                "caught panic payload was dropped before abort\nstdout:\n{stdout}\nstderr:\n{stderr}"
            );
            assert!(
                !stderr.contains(HOOK_RETURN_MARKER),
                "post-claim hook panic was swallowed instead of aborting\nstdout:\n{stdout}\nstderr:\n{stderr}"
            );
            return;
        }

        struct PanickingPayload;

        impl Drop for PanickingPayload {
            fn drop(&mut self) {
                eprintln!("{PAYLOAD_DROP_MARKER}");
                panic!("panic payload destructor must never run");
            }
        }

        let (producer, _consumer) = channel();
        // This deliberately violates the normal atomics-and-yield-only hook
        // discipline so the subprocess can verify the enforced abort policy.
        producer.push_after_claim(1, &mut || std::panic::panic_any(PanickingPayload));
        eprintln!("{HOOK_RETURN_MARKER}");
        panic!("post-claim hook panic must abort the process");
    }

    #[test]
    fn advisory_snapshot_saturates_inconsistent_samples() {
        assert_eq!(snapshot_len_from(1, 0), 0);
        assert_eq!(snapshot_len_from(LAP + 1, 0), 0);
        assert_eq!(snapshot_len_from(LAP - 1, LAP + 1), 0);
    }

    #[test]
    fn large_payload_channel_initializes_the_block_in_place() {
        const TEST_STACK_BYTES: usize = 256 * 1024;
        type LargePayload = [u8; 2048];

        assert!(
            std::mem::size_of::<Block<LargePayload>>() > TEST_STACK_BYTES,
            "one accidental Block<T> stack temporary must exceed the test stack"
        );
        thread::Builder::new()
            .name("mpsc-large-payload-construction".into())
            .stack_size(TEST_STACK_BYTES)
            .spawn(|| {
                let (producer, consumer) = channel::<LargePayload>();
                producer.push([7; 2048]);
                assert_eq!(consumer.pop(), Some([7; 2048]));
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn empty_and_fifo_across_block_boundaries() {
        for count in [1, BLOCK_CAP - 1, BLOCK_CAP, BLOCK_CAP + 1, 1_000] {
            let (producer, consumer) = channel();
            assert!(producer.is_empty());
            assert!(consumer.is_empty());
            assert_eq!(consumer.pop(), None);

            for value in 0..count {
                producer.push(value);
            }
            assert_eq!(producer.len(), count);

            for expected in 0..count {
                assert_eq!(consumer.pop(), Some(expected));
            }
            assert_eq!(consumer.pop(), None);
            assert!(producer.is_empty());
        }
    }

    #[test]
    fn multiple_producers_preserve_per_producer_fifo_and_exact_once() {
        const PRODUCERS: usize = 4;
        let items = if cfg!(miri) { 16 } else { 2_000 };

        let (producer, consumer) = channel();
        let start = std::sync::Arc::new(Barrier::new(PRODUCERS + 1));
        let mut threads = Vec::new();
        for producer_id in 0..PRODUCERS {
            let producer = producer.clone();
            let start = std::sync::Arc::clone(&start);
            threads.push(thread::spawn(move || {
                start.wait();
                for sequence in 0..items {
                    producer.push((producer_id, sequence));
                }
            }));
        }
        drop(producer);
        start.wait();

        let mut seen = HashSet::with_capacity(PRODUCERS * items);
        let mut next = vec![0; PRODUCERS];
        while seen.len() < PRODUCERS * items {
            if let Some((producer_id, sequence)) = consumer.pop() {
                assert_eq!(sequence, next[producer_id]);
                next[producer_id] += 1;
                assert!(seen.insert((producer_id, sequence)));
            } else {
                thread::yield_now();
            }
        }

        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(next, vec![items; PRODUCERS]);
        assert_eq!(consumer.pop(), None);
    }

    #[test]
    fn production_tls_collision_uses_shared_activity_and_defers_reclamation() {
        const HOLDERS: usize = EXCLUSIVE_ACTIVITY_SHARDS + 1;

        let (producer, consumer) = channel();
        let entered = std::sync::Arc::new(Barrier::new(HOLDERS + 1));
        let release = std::sync::Arc::new(Barrier::new(HOLDERS + 1));
        let mut holders = Vec::with_capacity(HOLDERS);
        for _ in 0..HOLDERS {
            let producer = producer.clone();
            let entered = std::sync::Arc::clone(&entered);
            let release = std::sync::Arc::clone(&release);
            holders.push(thread::spawn(move || {
                let activity = producer.enter_activity();
                entered.wait();
                release.wait();
                drop(activity);
            }));
        }

        entered.wait();
        assert!(
            producer.inner.active_producers[SHARED_ACTIVITY_SHARD]
                .0
                .load(Ordering::Acquire)
                > 0,
            "seventeen simultaneous TLS preferences must collide into the shared shard"
        );

        for value in 0..BLOCK_CAP * 2 {
            producer.push(value);
            assert_eq!(consumer.pop(), Some(value));
        }
        assert_eq!(consumer.retired_len(), 2);

        release.wait();
        for holder in holders {
            holder.join().unwrap();
        }
        assert_eq!(consumer.try_pop_published(), None);
        assert_eq!(consumer.retired_len(), 0);
    }

    #[derive(Clone)]
    struct DropProbe(std::sync::Arc<StdAtomicUsize>);

    impl Drop for DropProbe {
        fn drop(&mut self) {
            self.0.fetch_add(1, StdOrdering::Relaxed);
        }
    }

    #[test]
    fn final_drop_cleans_partial_queue_and_each_block_exactly_once() {
        let dropped_values = std::sync::Arc::new(StdAtomicUsize::new(0));
        let (producer, consumer) = channel();
        let block_counts = std::sync::Arc::clone(&producer.inner.block_counts);
        let total = BLOCK_CAP * 2 + 1;
        for _ in 0..total {
            producer.push(DropProbe(std::sync::Arc::clone(&dropped_values)));
        }

        for _ in 0..BLOCK_CAP {
            drop(consumer.pop().unwrap());
        }
        assert_eq!(block_counts.allocated.load(StdOrdering::Relaxed), 3);
        assert_eq!(block_counts.dropped.load(StdOrdering::Relaxed), 1);

        drop(consumer);
        assert_eq!(dropped_values.load(StdOrdering::Relaxed), BLOCK_CAP);
        drop(producer);
        assert_eq!(dropped_values.load(StdOrdering::Relaxed), total);
        assert_eq!(block_counts.dropped.load(StdOrdering::Relaxed), 3);
    }

    #[test]
    fn producers_may_outlive_the_consumer() {
        let dropped_values = std::sync::Arc::new(StdAtomicUsize::new(0));
        let (producer, consumer) = channel();
        drop(consumer);

        for _ in 0..100 {
            producer.push(DropProbe(std::sync::Arc::clone(&dropped_values)));
        }
        assert_eq!(dropped_values.load(StdOrdering::Relaxed), 0);
        drop(producer);
        assert_eq!(dropped_values.load(StdOrdering::Relaxed), 100);
    }

    #[test]
    fn a_full_block_can_be_helped_while_its_last_slot_owner_is_paused() {
        let (producer, consumer) = channel();
        for value in 0..BLOCK_CAP - 1 {
            producer.push(value);
        }

        let last_slot_owner = producer.clone();
        let claimed_block = std::sync::Arc::new(StdAtomicUsize::new(0));
        let resume = std::sync::Arc::new(StdAtomicUsize::new(0));
        let owner_claimed_block = std::sync::Arc::clone(&claimed_block);
        let owner_resume = std::sync::Arc::clone(&resume);
        let owner = thread::spawn(move || {
            let mut pause_after_claim = || {
                let block = last_slot_owner.inner.tail.0.block.load(Ordering::Acquire);
                owner_claimed_block.store(untag(block) as usize, StdOrdering::Release);
                while owner_resume.load(StdOrdering::Acquire) == 0 {
                    thread::yield_now();
                }
            };
            last_slot_owner.push_after_claim(BLOCK_CAP - 1, &mut pause_after_claim);
        });

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        let old_block = loop {
            let old_block = claimed_block.load(StdOrdering::Acquire);
            if old_block != 0 {
                break old_block;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "last-slot owner must pause after claiming"
            );
            thread::yield_now();
        };
        producer.push(BLOCK_CAP);
        assert_ne!(
            untag(producer.inner.tail.0.block.load(Ordering::Acquire)) as usize,
            old_block,
            "a producer that observes a full block must advance the tail"
        );
        assert_eq!(producer.len(), BLOCK_CAP + 1);
        assert_eq!(consumer.len(), BLOCK_CAP + 1);

        for expected in 0..BLOCK_CAP - 1 {
            assert_eq!(consumer.pop(), Some(expected));
        }
        assert!(!consumer.is_empty());
        assert_eq!(
            consumer.try_pop_published(),
            None,
            "an unpublished head must hide the later published block"
        );
        resume.store(1, StdOrdering::Release);
        owner.join().unwrap();
        assert_eq!(consumer.pop(), Some(BLOCK_CAP - 1));
        assert_eq!(consumer.pop(), Some(BLOCK_CAP));
        assert_eq!(consumer.pop(), None);
    }

    struct PanickingDrop {
        label: &'static str,
        visits: std::sync::Arc<std::sync::Mutex<Vec<&'static str>>>,
        panic: bool,
    }

    impl Drop for PanickingDrop {
        fn drop(&mut self) {
            self.visits.lock().unwrap().push(self.label);
            if self.panic {
                std::panic::panic_any(self.label);
            }
        }
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "ReclaimPanics deliberately leaks secondary panic payloads"
    )]
    fn final_drop_finishes_all_values_then_resumes_the_first_panic() {
        let visits = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (producer, consumer) = channel();
        for (label, panic) in [("first", true), ("second", true), ("third", false)] {
            producer.push(PanickingDrop {
                label,
                visits: std::sync::Arc::clone(&visits),
                panic,
            });
        }
        drop(consumer);

        let payload = catch_unwind(AssertUnwindSafe(|| drop(producer)))
            .expect_err("the first queued destructor panic must resume");
        assert_eq!(payload.downcast_ref::<&'static str>(), Some(&"first"));
        assert_eq!(*visits.lock().unwrap(), ["first", "second", "third"]);
    }

    #[test]
    fn structural_snapshots_follow_reservation_and_consumer_indices() {
        let (producer, consumer) = channel();
        let total = BLOCK_CAP * 2 + 1;
        let consumed = BLOCK_CAP + 17;
        for value in 0..total {
            producer.push(value);
        }
        assert_eq!(producer.len(), total);
        assert_eq!(consumer.len(), total);

        for expected in 0..consumed {
            assert_eq!(consumer.pop(), Some(expected));
        }
        assert_eq!(producer.len(), total - consumed);
        assert_eq!(consumer.len(), total - consumed);

        for expected in consumed..total {
            assert_eq!(consumer.pop(), Some(expected));
        }
        assert_eq!(producer.len(), 0);
        assert_eq!(consumer.len(), 0);
        assert!(producer.is_empty());
        assert!(consumer.is_empty());
    }

    #[test]
    #[ignore = "long transition-churn diagnostic"]
    fn repeated_two_producer_batches_keep_tail_transition_live() {
        use std::time::{Duration, Instant};

        const PRODUCERS: usize = 2;
        const ITEMS: usize = 4_096;
        const BATCHES: usize = 4_000;

        let (producer, consumer) = channel();
        let start = std::sync::Arc::new(Barrier::new(PRODUCERS + 1));
        let finished = std::sync::Arc::new(Barrier::new(PRODUCERS + 1));
        let mut workers = Vec::new();
        for producer_id in 0..PRODUCERS {
            let producer = producer.clone();
            let start = std::sync::Arc::clone(&start);
            let finished = std::sync::Arc::clone(&finished);
            workers.push(thread::spawn(move || {
                for batch in 0..BATCHES {
                    start.wait();
                    for sequence in 0..ITEMS {
                        producer.push((producer_id, batch, sequence));
                    }
                    finished.wait();
                }
            }));
        }

        for batch in 0..BATCHES {
            start.wait();
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut received = 0;
            while received != PRODUCERS * ITEMS {
                if consumer.try_pop_published().is_some() {
                    received += 1;
                    continue;
                }
                if Instant::now() >= deadline {
                    let tail = consumer.inner.tail.0.index.load(Ordering::Acquire);
                    let block = consumer.inner.tail.0.block.load(Ordering::Acquire);
                    let head = consumer.inner.head_index.0.load(Ordering::Acquire);
                    eprintln!(
                        "transition stalled: batch={batch} received={received} head={head} tail={tail} tagged={} block={:#x}",
                        is_tagged(block),
                        block.addr()
                    );
                    abort_invariant("repeated transition churn stalled");
                }
                thread::yield_now();
            }
            finished.wait();
        }

        for worker in workers {
            worker.join().unwrap();
        }
    }
}

#[cfg(all(test, loom))]
mod loom_tests {
    use loom::model::Builder;
    use loom::sync::Arc;
    use loom::sync::atomic::{AtomicUsize, Ordering};
    use loom::thread;

    use super::{ActiveProducer, EXCLUSIVE_ACTIVITY_SHARDS, channel, with_cell_mut};

    fn check_model(model: impl Fn() + Send + Sync + 'static) {
        // Builder::new reads LOOM_MAX_PREEMPTIONS, so the documented gate can
        // raise or lower the exploration bound without a code change.
        let mut builder = Builder::new();
        builder.max_branches = 20_000;
        builder.check(model);
    }

    #[test]
    fn two_producers_publish_exactly_once_across_a_block_boundary() {
        check_model(|| {
            let (producer, consumer) = channel();
            let first = producer.clone();
            let second = producer.clone();
            drop(producer);

            let first = thread::spawn(move || first.push(0));
            let second = thread::spawn(move || second.push(1));

            let mut observed = Vec::new();
            while observed.len() != 2 {
                if let Some(value) = consumer.pop() {
                    observed.push(value);
                } else {
                    thread::yield_now();
                }
            }

            first.join().unwrap();
            second.join().unwrap();
            observed.sort_unstable();
            assert_eq!(observed, [0, 1]);
            assert_eq!(consumer.pop(), None);
        });
    }

    #[test]
    fn earlier_reservation_remains_fifo_when_a_later_slot_publishes_first() {
        check_model(|| {
            let (producer, consumer) = channel();
            let claimed = Arc::new(AtomicUsize::new(0));
            let resume = Arc::new(AtomicUsize::new(0));

            let first = producer.clone();
            let first_claimed = Arc::clone(&claimed);
            let first_resume = Arc::clone(&resume);
            let first = thread::spawn(move || {
                let mut pause_after_claim = || {
                    first_claimed.store(1, Ordering::SeqCst);
                    while first_resume.load(Ordering::SeqCst) == 0 {
                        thread::yield_now();
                    }
                };
                first.push_after_claim(0, &mut pause_after_claim);
            });

            while claimed.load(Ordering::SeqCst) == 0 {
                thread::yield_now();
            }
            let second = producer.clone();
            thread::spawn(move || second.push(1)).join().unwrap();

            assert_eq!(
                consumer.try_pop_published(),
                None,
                "the later publication must remain hidden behind the unpublished head"
            );
            assert!(!consumer.is_empty());

            let consumer = thread::spawn(move || {
                let mut observed = Vec::new();
                while observed.len() != 2 {
                    if let Some(value) = consumer.pop() {
                        observed.push(value);
                    } else {
                        thread::yield_now();
                    }
                }
                observed
            });
            resume.store(1, Ordering::SeqCst);

            first.join().unwrap();
            assert_eq!(consumer.join().unwrap(), [0, 1]);
        });
    }

    #[test]
    fn remote_queue_snapshot_is_closed_by_the_reactor_sleeping_handshake() {
        check_model(|| {
            let (producer, consumer) = channel();
            let sleeping = Arc::new(AtomicUsize::new(0));

            let sender_sleeping = Arc::clone(&sleeping);
            let sender = thread::spawn(move || {
                producer.push(7);

                // [MPSC_SLEEP_HANDSHAKE] Mirrors ReactorRemote's actual sender
                // ordering. Keep this and reactor.rs updated together.
                loom::sync::atomic::fence(Ordering::SeqCst);
                sender_sleeping.load(Ordering::Relaxed) != 0
            });

            // [MPSC_SLEEP_HANDSHAKE] Mirrors Reactor::run's actual owner
            // ordering. Loom may preempt the real push at every atomic step,
            // including between reservation and slot publication.
            sleeping.store(1, Ordering::Relaxed);
            loom::sync::atomic::fence(Ordering::SeqCst);
            let pop = consumer.try_pop_published();
            let would_sleep_without_timeout = pop.is_none() && consumer.is_empty();

            let sender_observed_sleeping = sender.join().unwrap();
            assert!(
                !would_sleep_without_timeout || sender_observed_sleeping,
                "owner missed the message and sender missed the sleeping flag"
            );
            match pop {
                Some(value) => assert_eq!(value, 7),
                None => assert_eq!(consumer.pop(), Some(7)),
            }
        });
    }

    #[test]
    fn producer_snapshot_races_head_advance_and_reclamation() {
        check_model(|| {
            let (producer, consumer) = channel();
            producer.push(0);
            producer.push(1);

            let observer = producer.clone();
            let snapshot = thread::spawn(move || observer.len());

            assert_eq!(consumer.pop(), Some(0));
            assert_eq!(consumer.pop(), Some(1));
            assert!(snapshot.join().unwrap() <= 2);

            // If the snapshot held activity across the boundary, this empty
            // pop observes quiescence and reclaims the deferred old head.
            assert_eq!(consumer.pop(), None);
            assert_eq!(consumer.retired_len(), 0);
        });
    }

    #[test]
    fn stale_tail_snapshot_fails_its_ticket_before_dereferencing_reclaimed_memory() {
        check_model(|| {
            let (producer, consumer) = channel();
            let stalled = producer.clone();
            let loaded = Arc::new(AtomicUsize::new(0));
            let resume = Arc::new(AtomicUsize::new(0));
            let stalled_loaded = Arc::clone(&loaded);
            let stalled_resume = Arc::clone(&resume);

            let stalled = thread::spawn(move || {
                let mut pause_after_snapshot = || {
                    stalled_loaded.store(1, Ordering::SeqCst);
                    while stalled_resume.load(Ordering::SeqCst) == 0 {
                        thread::yield_now();
                    }
                };
                stalled.push_after_tail_snapshot(6, &mut pause_after_snapshot);
            });

            while loaded.load(Ordering::SeqCst) == 0 {
                thread::yield_now();
            }

            for value in 0..6 {
                producer.push(value);
                assert_eq!(consumer.pop(), Some(value));
                assert_eq!(consumer.len(), 0);
            }
            assert_eq!(consumer.retired_len(), 0);

            resume.store(1, Ordering::SeqCst);
            stalled.join().unwrap();

            assert_eq!(consumer.pop(), Some(6));
            assert_eq!(consumer.retired_len(), 0);
            assert_eq!(consumer.pop(), None);
        });
    }

    #[test]
    fn zero_observation_races_safely_with_new_producer_admission() {
        check_model(|| {
            let (producer, consumer) = channel();
            let arrived = Arc::new(AtomicUsize::new(0));
            let release = Arc::new(AtomicUsize::new(0));
            let holder = producer.clone();
            let holder_arrived = Arc::clone(&arrived);
            let holder_release = Arc::clone(&release);
            let holder = thread::spawn(move || {
                let activity = holder.enter_activity();
                let old_block = holder.inner.tail.0.block.load(Ordering::Acquire);
                assert!(!old_block.is_null());
                holder_arrived.store(1, Ordering::SeqCst);
                while holder_release.load(Ordering::SeqCst) == 0 {
                    thread::yield_now();
                }
                drop(activity);
            });

            while arrived.load(Ordering::SeqCst) == 0 {
                thread::yield_now();
            }
            producer.push(0);
            producer.push(1);
            assert_eq!(consumer.pop(), Some(0));
            assert_eq!(consumer.pop(), Some(1));
            assert_eq!(consumer.retired_len(), 1);

            release.store(1, Ordering::SeqCst);
            holder.join().unwrap();

            let entrant = producer.clone();
            let entrant = thread::spawn(move || entrant.push(2));
            let raced = consumer.pop();
            entrant.join().unwrap();
            if raced.is_none() {
                assert_eq!(consumer.pop(), Some(2));
            } else {
                assert_eq!(raced, Some(2));
            }
            assert_eq!(consumer.pop(), None);
            assert_eq!(consumer.retired_len(), 0);
        });
    }

    #[test]
    fn reclamation_waits_for_distinct_and_colliding_producer_exit_orders() {
        for collide in [false, true] {
            for first_to_exit in 0..2 {
                check_model(move || {
                    let (producer, consumer) = channel();
                    let arrived = Arc::new(AtomicUsize::new(0));
                    let releases = [Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0))];
                    let mut holders = Vec::new();

                    for release in &releases {
                        let mut holder = producer.clone();
                        if collide {
                            // Force both handles to prefer one slot. Exactly one
                            // owns it; the other must remain visible through the
                            // shared fallback counter until its guard exits.
                            holder.activity_shard = 1;
                        }
                        let arrived = Arc::clone(&arrived);
                        let release = Arc::clone(release);
                        holders.push(thread::spawn(move || {
                            let activity = holder.enter_activity();
                            let old_block = holder.inner.tail.0.block.load(Ordering::Acquire);
                            assert!(!old_block.is_null());
                            arrived.fetch_add(1, Ordering::SeqCst);
                            while release.load(Ordering::SeqCst) == 0 {
                                thread::yield_now();
                            }
                            drop(activity);
                        }));
                    }

                    while arrived.load(Ordering::SeqCst) != 2 {
                        thread::yield_now();
                    }
                    producer.push(0);
                    producer.push(1);
                    assert_eq!(consumer.pop(), Some(0));
                    assert_eq!(consumer.pop(), Some(1));
                    assert_eq!(consumer.retired_len(), 1);

                    releases[first_to_exit].store(1, Ordering::SeqCst);
                    holders.remove(first_to_exit).join().unwrap();
                    assert_eq!(consumer.pop(), None);
                    assert_eq!(consumer.retired_len(), 1);

                    releases[1 - first_to_exit].store(1, Ordering::SeqCst);
                    holders.pop().unwrap().join().unwrap();
                    assert_eq!(consumer.pop(), None);
                    assert_eq!(consumer.retired_len(), 0);
                });
            }
        }
    }

    #[test]
    fn shared_fallback_admission_races_an_in_progress_quiescence_scan() {
        for entrant_released_first in [false, true] {
            check_model(move || {
                let (producer, consumer) = channel();
                let (owner_entered_tx, owner_entered_rx) = loom::sync::mpsc::channel();
                let (release_owner_tx, release_owner_rx) = loom::sync::mpsc::channel();

                let mut owner = producer.clone();
                owner.activity_shard = 1;
                let owner = thread::spawn(move || {
                    let activity = owner.enter_activity();
                    owner_entered_tx.send(()).unwrap();
                    release_owner_rx.recv().unwrap();
                    drop(activity);
                });

                owner_entered_rx.recv().unwrap();
                producer.push(0);
                producer.push(1);
                assert_eq!(consumer.pop(), Some(0));
                assert_eq!(consumer.pop(), Some(1));
                assert_eq!(consumer.retired_len(), 1);

                let (collision_tx, collision_rx) = loom::sync::mpsc::channel();
                let (start_entrant_tx, start_entrant_rx) = loom::sync::mpsc::channel();
                let mut entrant = producer.clone();
                entrant.activity_shard = 1;
                let entrant = thread::spawn(move || {
                    let activity = ActiveProducer::enter_after_collision(
                        &entrant.inner,
                        entrant.activity_shard,
                        || {
                            collision_tx.send(()).unwrap();
                            start_entrant_rx.recv().unwrap();
                        },
                    );
                    let tail = entrant.inner.tail.0.block.load(Ordering::Acquire);
                    // SAFETY: activity admission precedes the tail load, so the
                    // quiescence scan cannot reclaim a transition block while
                    // this helper retains it.
                    let _ = unsafe { entrant.inner.block_ref(super::untag(tail)) };
                    drop(activity);
                });

                collision_rx.recv().unwrap();
                release_owner_tx.send(()).unwrap();
                owner.join().unwrap();

                let (scan_reached_shared_tx, scan_reached_shared_rx) = loom::sync::mpsc::channel();
                let (start_scan_tx, start_scan_rx) = loom::sync::mpsc::channel();
                let scanner = thread::spawn(move || {
                    // SAFETY: this thread owns the unique Consumer for the
                    // entire scan, and no other consumer operation overlaps it.
                    unsafe {
                        with_cell_mut(&consumer.inner.consumer.0, |state| {
                            consumer
                                .inner
                                .try_reclaim_retired_with(&mut *state, |checked_shard| {
                                    if checked_shard + 1 == EXCLUSIVE_ACTIVITY_SHARDS {
                                        scan_reached_shared_tx.send(()).unwrap();
                                        start_scan_rx.recv().unwrap();
                                    }
                                });
                        });
                    }
                    consumer
                });

                scan_reached_shared_rx.recv().unwrap();
                if entrant_released_first {
                    start_entrant_tx.send(()).unwrap();
                    start_scan_tx.send(()).unwrap();
                } else {
                    start_scan_tx.send(()).unwrap();
                    start_entrant_tx.send(()).unwrap();
                }

                entrant.join().unwrap();
                let consumer = scanner.join().unwrap();
                assert_eq!(consumer.try_pop_published(), None);
                assert_eq!(consumer.retired_len(), 0);
            });
        }
    }
}
