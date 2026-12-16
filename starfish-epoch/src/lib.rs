//! Custom epoch-based memory reclamation for the Starfish runtime, organized
//! as independent **epoch domains**.
//!
//! Uses a **3-state epoch model** per domain: garbage tagged at epoch E is
//! safe to reclaim once that domain's epoch reaches E+2. Each domain keeps
//! per-reactor counters with two kinds of generation bags:
//! - **intrusive** deferred-deallocation lists (`Epoch::deferred_delete`,
//!   `EpochToken::defer_delete`) — value dropped up front, freed object's
//!   own memory reused for bookkeeping;
//! - **non-intrusive** deferred-destruction bags
//!   (`EpochToken::defer_destroy`) — the retired object stays fully readable
//!   by concurrent pinned readers until reclaim, when its destroy fn runs
//!   exactly once (the contract lock-free collections need).
//!
//! [`Epoch`] wraps the built-in **default domain** (backwards-compatible
//! static API) plus a registry of dynamic domains: [`Epoch::create_domain`]
//! returns a [`DomainHandle`] whose domain advances independently — one
//! domain's long-pinned reactor never blocks another domain's reclamation.
//! Reactors join a dynamic domain lazily on first pin; dropping the handle
//! closes the domain (zero-pin asserted) and bulk-frees its garbage.
//!
//! Integrates with the `Coordinator` and `Reactor` via the
//! `CooperativeInitializer` trait. Counter slots stay published through
//! per-reactor shutdown so siblings can scan them safely; an out-of-band
//! retired flag removes stopped reactors from advancement. Per-reactor
//! teardown is **flag-only** — bags are drained solely under the
//! pin-published Dekker or in exclusive contexts after every reactor thread
//! has stopped, so retirement can never race a concurrent handle drop.
//! Coordinator-wide teardown
//! reclaims the default domain's counters, and closes + drains any dynamic
//! domain whose handle outlived the lifecycle — a dynamic domain's counter
//! and slot storage, however, is freed only when its last `Arc` drops, so
//! public read-side calls (`try_bump`) from other threads can never scan
//! freed memory. Every domain's active epoch ring excludes `u32::MAX` and
//! wraps over `0..=u32::MAX - 1`; that ring length remains divisible by
//! three, preserving long-running reclamation.
//!
//! Terminal reactor cancellation drains scheduler-owned parked tasks while
//! Epoch TLS is still installed, dropping their tokens before counter
//! retirement. Any pin that remains after that drain is a lifecycle violation;
//! shutdown reports an error rather than retiring a still-protected counter.

/*
TODO:
 - [x] Move Epoch to its own crate
 - [x] Integrate Epoch with the Coordinator and Reactor
 - [x] 3-state epoch cycling with incremental reclamation
 - [x] Drop EpochCounters on Coordinator join_all
 - [x] Design resource model (EpochToken acquire/release)
 - [ ] Cadence policies beyond Manual (Periodic/Threshold/Flush) — w-74783e3dddbd
 - [x] DomainGuard: starfish-core Guard impl over domains
*/

mod deferred;
mod destruction;
mod domain;
mod domain_guard;
pub mod epoch;
pub mod epoch_alloc;
mod registry;
mod token;

pub use domain::EpochDomain;
pub use domain_guard::{DomainGuard, DomainRef};
pub use epoch::{Epoch, EpochGuard, EpochToken};
pub use registry::{Cadence, DomainHandle, DomainId};
