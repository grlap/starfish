//! Concurrent FIFO queues.
//!
//! The [`mpsc`] queue splits ownership into cloneable producer handles and one
//! non-cloneable, non-`Sync` consumer. Drained blocks are reclaimed only after
//! observing that no producer can retain a raw block pointer. Producer-side
//! coordination is lock-free; the reservation-FIFO consumer exposes an
//! explicitly named nonblocking publication probe whose `None` covers both
//! empty and unpublished-head states. Callers combine that probe with
//! [`mpsc::Consumer::is_empty`] only when they need to distinguish the two.

pub mod mpsc;
