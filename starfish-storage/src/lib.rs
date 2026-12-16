//! # starfish-storage
//!
//! Planned storage engine for starfish-db.
//!
//! The [`mvcc`] module defines the ordered [`VersionIndex`] interface.
//! The visibility model lives in `tests/mvcc_v2`. The transaction engine
//! and production index adapters are still planned.
//!
//! Planned components:
//! - **WAL (Write-Ahead Log)** - Durability and crash recovery
//! - **Transactions & MVCC** - One engine for reactor-local and concurrent indexes
//! - **Buffer Pool** - LRU-K page cache with dirty page tracking
//! - **Pages** - Slotted page format for variable-length records
//! - **Indexes** - SkipList, Hash, LSM Tree (leveraging starfish-core)
//!
//! ## Architecture
//!
//! ```text
//! ┌─────────────────────────────────────────┐
//! │           Transaction Layer             │
//! │  MvccEngine, transaction coordinator    │
//! │  and registered snapshots               │
//! ├─────────────────────────────────────────┤
//! │             Index Layer                 │
//! │  (SkipListIndex, HashIndex, LSMTree)    │
//! ├─────────────────────────────────────────┤
//! │            Buffer Pool                  │
//! │  (PageCache, DirtyPages, Eviction)      │
//! ├─────────────────────────────────────────┤
//! │           Page Manager                  │
//! │  (SlottedPages, Allocation, I/O)        │
//! ├─────────────────────────────────────────┤
//! │              WAL Layer                  │
//! │  (LogWriter, Recovery, Checkpoints)     │
//! └─────────────────────────────────────────┘
//! ```
//!
//! ## References
//!
//! - [ARIES Recovery Algorithm](https://cs.stanford.edu/people/chr101/cs345/aries.pdf)
//! - [Architecture of a Database System](https://dsf.berkeley.edu/papers/fntdb07-architecture.pdf)

#![forbid(unsafe_code)]

pub mod mvcc;

pub use mvcc::{MvccEntry, MvccKey, MvccValue, VersionIndex};
