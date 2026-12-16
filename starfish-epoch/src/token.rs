//! RAII epoch pin token.
//!
//! [`EpochToken`] keeps an epoch domain pinned (in use) on the reactor that
//! created it, and supports [`EpochToken::repin`] for long-running
//! operations. `EpochGuard` remains available as a backwards-compatible
//! alias.
//!
//! The token holds an `Arc` to its domain (so the domain can never dangle)
//! and caches its reactor's `DomainCounter` pointer at pin time, so `Drop`
//! and `repin` do not repeat thread-local lookups. The cached pointer is
//! sound because the token is `!Send` (it can only be used and dropped on the
//! pinning reactor) and reactor teardown asserts that every counter has zero
//! pins before reclaiming it. Dynamic-domain counters additionally remain
//! published until the last domain `Arc` drops; default-domain counter
//! lifetime is owned by the coordinator lifecycle, not by the token's `Arc`.

use std::marker::PhantomData;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use crate::domain::{DomainCounter, EpochDomain};

/// An RAII token that keeps an epoch domain pinned (in use).
///
/// `!Send + !Sync`: the token's `Drop` decrements the pinning reactor's
/// `pin_count` through the cached counter pointer. Sending a token to another
/// thread would decrement the wrong reactor's pin count.
pub struct EpochToken {
    domain: Arc<EpochDomain>,
    counter: *mut DomainCounter,
    epoch_index: u32,
    _not_send: PhantomData<*const ()>,
}

/// Backwards-compatible alias for the pre-domain guard name.
pub type EpochGuard = EpochToken;

impl EpochToken {
    pub(crate) fn new(
        domain: Arc<EpochDomain>,
        counter: *mut DomainCounter,
        epoch_index: u32,
    ) -> Self {
        EpochToken {
            domain,
            counter,
            epoch_index,
            _not_send: PhantomData,
        }
    }

    pub fn epoch_index(&self) -> u32 {
        self.epoch_index
    }

    /// The id of the domain this token pins.
    ///
    /// Useful for asserting that two pins share one reclamation domain —
    /// the invariant `Guard::make_ref`'s overlap argument relies on.
    pub fn domain_id(&self) -> crate::registry::DomainId {
        self.domain.id()
    }

    /// Re-observe the domain's current epoch while staying pinned.
    ///
    /// Returns the previously observed epoch index.
    pub fn repin(&mut self) -> u32 {
        let previous_epoch = self.epoch_index;
        let global_epoch = self.domain.current_epoch_index.load(Ordering::Acquire);

        let counter = self.counter;
        // SAFETY: The owning reactor is the sole writer of pin_count and the
        // exclusive owner of generations. Sibling reactors perform only
        // atomic reads of the disjoint atomic fields. The cached counter
        // pointer is valid: the token is !Send, and lifecycle teardown cannot
        // reclaim a counter until its pin_count reaches zero.
        let pin_count = unsafe { &*ptr::addr_of!((*counter).pin_count) };
        let local_epoch = unsafe { &*ptr::addr_of!((*counter).local_epoch) };

        let local = local_epoch.load(Ordering::Relaxed);
        // Only the sole remaining pin may advance reactor-local state and
        // reclaim. Compare against local_epoch rather than this guard: a
        // formerly nested guard may already have observed the global epoch
        // before the original outer guard was dropped.
        if pin_count.load(Ordering::Relaxed) == 1 && global_epoch != local {
            // Detach under a short mutable borrow, publish the observed epoch,
            // and reclaim old intrusive bags before invoking callbacks. A
            // re-entrant callback may append intrusive garbage to the current
            // bag, which the outer catch-up pass must not reclaim.
            // SAFETY: This token is on the owning reactor and is the sole pin,
            // so no other access can mutate the bags. The temporary mutable
            // borrow ends when the detached batch is returned.
            let destructions = unsafe {
                (&mut *ptr::addr_of_mut!((*counter).destructions))
                    .take_reclaimable(local, global_epoch)
            };
            local_epoch.store(global_epoch, Ordering::Release);
            // Keep the token's public observation coherent with the counter
            // before callbacks run: a supported callback panic leaves this
            // live token available to the caller after catch_unwind.
            self.epoch_index = global_epoch;
            // SAFETY: owner-thread-only access. This borrow ends before the
            // detached callback batch runs below.
            unsafe {
                (&mut *ptr::addr_of_mut!((*counter).generations)).reclaim(local, global_epoch)
            };
            destructions.reclaim();
        } else {
            self.epoch_index = global_epoch;
        }

        previous_epoch
    }

    /// Schedules a node for deferred **destruction** in this token's domain.
    ///
    /// Unlike [`Epoch::deferred_delete`](crate::epoch::Epoch::deferred_delete),
    /// the node is left completely untouched until reclaim: concurrent pinned
    /// readers may keep traversing it (keys, marked next pointers) until no
    /// pin from its epoch remains. `destroy` then runs exactly once and must
    /// fully destroy and free the node.
    ///
    /// # Safety
    ///
    /// - `node` must be a valid pointer whose allocation outlives reclaim and
    ///   is destroyed only by `destroy`.
    /// - `node` must already be unlinked: unreachable to operations that
    ///   begin after this call (existing pinned readers may still reach it).
    /// - `destroy` must be safe to call exactly once with `node` and may run
    ///   on a different thread (domain teardown), so it must not require
    ///   reactor TLS to exist. It may unwind; the destruction-bag reclaim walk
    ///   finishes all other detached callbacks before resuming the first
    ///   panic. During ordinary reactor-side
    ///   catch-up it may re-enter epoch APIs; both old garbage paths finish
    ///   their reclaim pass before detached callbacks run. Re-entry during a
    ///   terminal close/teardown drain is unsupported.
    pub unsafe fn defer_destroy<N>(&self, node: *mut N, destroy: unsafe fn(*mut N)) {
        let counter = self.counter;
        // SAFETY: This token is an active pin on the owning reactor, so the
        // owner-only destructions/local_epoch borrows cannot race: the owner
        // is the sole writer, and this call runs on the owning thread
        // (token is !Send).
        unsafe {
            let local_epoch = &*ptr::addr_of!((*counter).local_epoch);
            let destructions = &mut *ptr::addr_of_mut!((*counter).destructions);
            destructions.defer(local_epoch.load(Ordering::Relaxed), node, destroy);
        }
    }

    /// Type-erased form of [`EpochToken::defer_destroy`].
    ///
    /// # Safety
    ///
    /// Same contract as [`EpochToken::defer_destroy`], with `destroy` already
    /// erased to operate on the raw node pointer.
    pub unsafe fn defer_destroy_raw(&self, node: *mut u8, destroy: unsafe fn(*mut u8)) {
        let counter = self.counter;
        // SAFETY: See defer_destroy.
        unsafe {
            let local_epoch = &*ptr::addr_of!((*counter).local_epoch);
            let destructions = &mut *ptr::addr_of_mut!((*counter).destructions);
            destructions.defer_raw(local_epoch.load(Ordering::Relaxed), node, destroy);
        }
    }

    /// Schedules a deferred **deallocation** (intrusive path) in this token's
    /// domain.
    ///
    /// # Safety
    ///
    /// Same contract as [`Epoch::deferred_delete`](crate::epoch::Epoch::deferred_delete):
    /// the value must already be dropped, the allocation must come from the
    /// global allocator (`EpochAlloc`), and `T` must not be zero-sized. The
    /// object's first 16 bytes are reused for bookkeeping immediately, so no
    /// concurrent reader may dereference it after this call.
    ///
    /// # Panics
    ///
    /// Panics before touching `object` when `T` is zero-sized or its layout's
    /// size or alignment cannot be represented by the intrusive list's `u32`
    /// fields.
    pub unsafe fn defer_delete<T>(&self, object: *mut T) {
        let layout = std::alloc::Layout::new::<T>();
        assert!(
            layout.size() > 0,
            "defer_delete: ZSTs have no allocation to defer"
        );
        let counter = self.counter;
        // SAFETY: See defer_destroy for the aliasing argument; the intrusive
        // append contract is upheld by this method's safety requirements.
        unsafe {
            let local_epoch = &*ptr::addr_of!((*counter).local_epoch);
            let generations = &mut *ptr::addr_of_mut!((*counter).generations);
            generations.defer(
                local_epoch.load(Ordering::Relaxed),
                object as *mut u8,
                layout,
            );
        }
    }
}

impl Drop for EpochToken {
    fn drop(&mut self) {
        DomainCounter::unpin(self.counter);
    }
}
