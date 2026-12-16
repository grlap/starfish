//! `DomainGuard` — the `starfish_core::guard::Guard` implementation backed
//! by epoch domains.
//!
//! Parameterizing a collection as e.g. `SkipList<T, DomainGuard>` runs it on
//! the reactor runtime with **domain-scoped** reclamation: a long pin in one
//! domain (a storage scan) never blocks another domain's reclamation.
//!
//! Key types:
//! - [`DomainGuard`] — the guard stored in the collection; targets either a
//!   specific dynamic domain ([`DomainGuard::new`]) or, via `Default`, the
//!   coordinator lifecycle's **default domain**, bound through reactor TLS on
//!   first use and then shared by every clone
//! - [`DomainRef`] — a guarded reference owning its own overlapping pin
//!
//! # One collection, one domain
//!
//! Collections pin, defer, and create guarded references exclusively through
//! their stored guard instance, so everything a collection does lands in one
//! reclamation domain — the invariant `Guard::make_ref`'s overlap argument
//! relies on. For the `Default` target this holds too: the first pin binds a
//! shared `OnceLock` to that lifecycle's default-domain `Arc` **and lifecycle
//! id**. Every clone keeps the same binding, and a pin from any later or
//! concurrent coordinator lifecycle is rejected before collection traversal
//! begins. Read guards are `!Send`, so
//! both pins of an overlap always resolve identically on one thread.
//!
//! # Thread requirements and failure modes
//!
//! All pinning paths require a **reactor thread** of the active coordinator
//! lifecycle; plain-thread use panics at first operation (use
//! `starfish_core::guard::DeferredGuard` for plain-thread tests). Pinning a
//! domain whose `DomainHandle` was dropped (or whose lifecycle was torn
//! down) panics. Tokens and [`DomainRef`]s are `!Send` and must not be held
//! across `.await` points that can migrate; a long-lived one stalls its
//! domain's advancement — exactly and only its own domain's.

use std::ops::Deref;
use std::sync::{Arc, OnceLock};

use starfish_core::guard::Guard;

use crate::domain::EpochDomain;
use crate::epoch::{DefaultDomainBinding, Epoch, has_epoch_tls};
use crate::registry::{DomainHandle, DomainId};
use crate::token::EpochToken;

/// Which reclamation domain a [`DomainGuard`] targets.
enum DomainTarget {
    /// The first active coordinator lifecycle's default domain to use this
    /// guard. The shared one-time binding makes all clones reject a foreign
    /// lifecycle before traversing collection pointers.
    Default(Arc<OnceLock<DefaultDomainBinding>>),
    /// An explicit dynamic domain; the `Arc` keeps it alive (a closed
    /// domain panics on pin, it can never dangle).
    Custom(Arc<EpochDomain>),
}

/// Epoch-domain implementation of [`Guard`].
///
/// `Default::default()` (used by the collections' `new()`) targets the
/// lifecycle's default domain; [`DomainGuard::new`] binds a collection to a
/// specific dynamic domain — pass it to the collection's `with_guard`
/// constructor:
///
/// ```rust,ignore
/// let domain = Epoch::create_domain(Cadence::Manual);
/// let list: SortedList<u64, DomainGuard> =
///     SortedList::with_guard(DomainGuard::new(&domain));
/// ```
///
/// `DomainGuard` is genuinely `Send + Sync` (it holds at most an
/// `Arc<EpochDomain>`), which the collections' blanket `Send`/`Sync`
/// implementations over `G: Guard` rely on.
///
/// The domain may reclaim a retired node on another thread after its
/// collection drops. Lists, tries and split-ordered hash maps therefore
/// require `Send + 'static` payloads.
///
/// A reference to static data satisfies both requirements.
///
/// ```no_run
/// use starfish_core::data_structures::{MapEntry, SkipList};
/// use starfish_epoch::DomainGuard;
///
/// fn make() -> SkipList<MapEntry<i32, &'static str>, DomainGuard> {
///     SkipList::new()
/// }
/// let _ = make();
/// ```
///
/// A thread-bound value or a shorter-lived reference cannot be stored.
///
/// ```compile_fail,E0277
/// use starfish_core::data_structures::{Pair, SkipList};
/// use starfish_epoch::DomainGuard;
/// use std::rc::Rc;
///
/// let _ = SkipList::<Pair<i32, Rc<i32>>, _>::with_guard(DomainGuard::default());
/// ```
///
/// ```compile_fail
/// use starfish_core::data_structures::{MapEntry, SkipList};
/// use starfish_epoch::DomainGuard;
///
/// fn make<'a>() -> SkipList<MapEntry<i32, &'a str>, DomainGuard> {
///     SkipList::new()
/// }
/// ```
///
/// The same constraints apply to sorted lists, hash maps and tries. Each
/// constructor checks the payload that the collection hands to this guard.
///
/// ```compile_fail
/// use starfish_core::data_structures::SortedList;
/// use starfish_epoch::DomainGuard as G;
/// use std::rc::Rc;
/// let _ = SortedList::<Rc<u32>, _>::with_guard(G::default());
/// ```
///
/// ```compile_fail
/// use starfish_core::data_structures::SplitOrderedHashMap;
/// use starfish_epoch::DomainGuard as G;
/// use std::rc::Rc;
/// let _ = SplitOrderedHashMap::<u32, Rc<u32>, _>::with_hasher_capacity_and_guard(
///     std::collections::hash_map::RandomState::new(), 16, G::default(),
/// );
/// ```
///
/// ```compile_fail
/// use starfish_core::data_structures::{Pair, SkipTrie};
/// use starfish_epoch::DomainGuard as G;
/// use std::rc::Rc;
/// let _ = SkipTrie::<Pair<u32, Rc<u32>>, _>::with_universe_size_and_guard(16, G::default());
/// ```
///
/// ```compile_fail
/// use starfish_core::data_structures::YFastTrie;
/// use starfish_epoch::DomainGuard as G;
/// use std::rc::Rc;
/// let _ = YFastTrie::<u32, Rc<u32>, _>::with_bucket_max_and_guard(8, G::default());
/// ```
///
/// A borrowed value cannot escape through a constructor with a shorter lifetime.
///
/// ```compile_fail
/// use starfish_core::data_structures::SortedList;
/// use starfish_epoch::DomainGuard as G;
/// fn make<'a>() -> SortedList<&'a str, G> {
///     SortedList::new()
/// }
/// ```
///
/// ```compile_fail
/// use starfish_core::data_structures::SplitOrderedHashMap;
/// use starfish_epoch::DomainGuard as G;
/// fn make<'a>() -> SplitOrderedHashMap<u32, &'a str, G> {
///     Default::default()
/// }
/// ```
///
/// ```compile_fail
/// use starfish_core::data_structures::{Pair, SkipTrie};
/// use starfish_epoch::DomainGuard as G;
/// fn make<'a>() -> SkipTrie<Pair<u32, &'a str>, G> {
///     SkipTrie::with_universe_size(16)
/// }
/// ```
///
/// ```compile_fail
/// use starfish_core::data_structures::YFastTrie;
/// use starfish_epoch::DomainGuard as G;
/// fn make<'a>() -> YFastTrie<u32, &'a str, G> {
///     YFastTrie::with_guard(G::default())
/// }
/// ```
pub struct DomainGuard {
    target: DomainTarget,
}

impl DomainGuard {
    /// A guard bound to the dynamic domain owned by `handle`.
    pub fn new(handle: &DomainHandle) -> Self {
        DomainGuard {
            target: DomainTarget::Custom(handle.share()),
        }
    }

    /// A guard bound to an explicitly shared domain.
    pub fn from_domain(domain: Arc<EpochDomain>) -> Self {
        DomainGuard {
            target: DomainTarget::Custom(domain),
        }
    }

    /// The bound domain's id.
    ///
    /// Returns `None` only when a default-target guard has not yet been used
    /// on a reactor and therefore has not selected its default domain.
    pub fn domain_id(&self) -> Option<DomainId> {
        match &self.target {
            DomainTarget::Default(binding) => binding.get().map(DefaultDomainBinding::domain_id),
            DomainTarget::Custom(domain) => Some(domain.id()),
        }
    }

    fn pin_target(&self) -> EpochToken {
        match &self.target {
            DomainTarget::Default(binding) => {
                assert!(
                    has_epoch_tls(),
                    "DomainGuard requires a reactor thread with an installed Epoch; \
                     use DeferredGuard for plain-thread tests"
                );
                let binding = binding.get_or_init(Epoch::bind_default_domain);
                Epoch::pin_bound_default(binding)
            }
            DomainTarget::Custom(domain) => domain.pin(),
        }
    }
}

impl Default for DomainGuard {
    fn default() -> Self {
        DomainGuard {
            target: DomainTarget::Default(Arc::new(OnceLock::new())),
        }
    }
}

impl Clone for DomainGuard {
    fn clone(&self) -> Self {
        DomainGuard {
            target: match &self.target {
                DomainTarget::Default(binding) => DomainTarget::Default(Arc::clone(binding)),
                DomainTarget::Custom(domain) => DomainTarget::Custom(Arc::clone(domain)),
            },
        }
    }
}

// SAFETY: the domain can outlive the collection and drain on another
// thread, including at teardown. Send and 'static permit both.
unsafe impl<T: Send + 'static> starfish_core::Reclaims<T> for DomainGuard {}

impl Guard for DomainGuard {
    type GuardedRef<'a, T: 'a> = DomainRef<'a, T>;

    /// An [`EpochToken`]: a real pin on this guard's domain (`!Send`).
    type ReadGuard = EpochToken;

    fn pin(&self) -> Self::ReadGuard {
        self.pin_target()
    }

    fn repin(guard: &mut Self::ReadGuard) {
        // Stays an associated function: the token carries its domain Arc, so
        // it is self-describing.
        guard.repin();
    }

    unsafe fn defer_destroy<N>(&self, node: *mut N, dealloc: unsafe fn(*mut N)) {
        // Route to the domain's NON-INTRUSIVE destruction bags — never the
        // intrusive `deferred_delete` path, which immediately overwrites the
        // object's first 16 bytes while concurrent pinned readers may still
        // traverse the retired node.
        //
        // The short-lived internal pin lands on the same domain as the
        // caller's active ReadGuard (trait contract: same guard instance),
        // so the entry is tagged with a valid epoch of the right domain.
        // Nested pins are supported and cheap.
        let token = self.pin_target();
        // SAFETY: forwarded contract — `node` is unlinked, destroyed exactly
        // once by `dealloc`, and readable until then per the destruction-bag
        // discipline. Per `Guard::defer_destroy`, the deallocation callback
        // may unwind and may run on another thread without reactor TLS; the
        // destruction-bag walk finishes the detached batch before propagating
        // the first panic.
        unsafe { token.defer_destroy(node, dealloc) };
    }

    unsafe fn make_ref<'a, T: 'a>(&self, ptr: *const T) -> Self::GuardedRef<'a, T> {
        // The caller's active ReadGuard (pinned from this same guard, hence
        // the same domain) protects `ptr` until this new, overlapping
        // item-owned pin is established — mirroring crossbeam's EpochRef.
        let token = self.pin_target();
        debug_assert_eq!(
            self.domain_id(),
            Some(token.domain_id()),
            "make_ref pinned a different domain than the guard targets"
        );
        // SAFETY: caller guarantees `ptr` is valid and protected by an
        // active ReadGuard from this guard instance until we return; the
        // overlapping token keeps it protected afterwards.
        DomainRef {
            _token: token,
            reference: unsafe { &*ptr },
        }
    }
}

/// A reference protected by its own epoch-domain pin.
///
/// Owns an [`EpochToken`] (an overlapping pin in the value's domain), so the
/// reference stays valid even if the operation or iterator that produced it
/// ends first.
///
/// # Thread affinity
///
/// Structurally `!Send` (the owned token must unpin on the pinning reactor).
/// Shared access is available when `T: Sync`. Drop promptly: a held
/// `DomainRef` stalls its domain's epoch advancement.
pub struct DomainRef<'a, T> {
    _token: EpochToken,
    reference: &'a T,
}

impl<T> DomainRef<'_, T> {
    /// Get the inner reference.
    pub fn get(&self) -> &T {
        self.reference
    }
}

impl<T> Deref for DomainRef<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        self.reference
    }
}

impl<T: std::fmt::Display> std::fmt::Display for DomainRef<'_, T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.reference)
    }
}

impl<T: std::fmt::Debug> std::fmt::Debug for DomainRef<'_, T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "DomainRef({:?})", self.reference)
    }
}

// SAFETY: sharing `&DomainRef` only exposes `&T`, which requires `T: Sync`.
// The private token is neither accessed nor moved through a shared
// reference, and DomainRef is structurally !Send (it owns an EpochToken), so
// its destructor still runs on the pinning reactor thread.
unsafe impl<T: Sync> Sync for DomainRef<'_, T> {}

#[cfg(test)]
mod tests {
    use super::*;
    use static_assertions::{assert_impl_all, assert_not_impl_any};

    assert_impl_all!(DomainGuard: Send, Sync, Default, Clone);
    assert_not_impl_any!(EpochToken: Send, Sync);
    assert_not_impl_any!(DomainRef<'static, i32>: Send);
    assert_impl_all!(DomainRef<'static, i32>: Sync);
}
