//! Intrusive deferred-deallocation lists and epoch ring arithmetic.
//!
//! Key types:
//! - [`DeferredAllocation`] — 16-byte intrusive node written into the freed
//!   allocation's own memory (zero extra allocations; `EpochAlloc` enforces a
//!   16-byte minimum allocation so every type fits)
//! - [`DeferredList`] — intrusive singly-linked list of deferred deallocations
//! - [`EpochGenerations`] — three deferred lists cycling through epochs
//!
//! This is the **intrusive** deferral path backing `Epoch::deferred_delete`:
//! the caller drops the value first, then defers only the memory
//! deallocation; appending immediately reuses the object's first 16 bytes for
//! list bookkeeping. Retired objects that must remain readable by concurrent
//! pinned readers (collection nodes) must NOT use this path.
//!
//! The module also owns the epoch ring math: active epochs use the ring
//! `0..=u32::MAX - 1` (excluding `u32::MAX`); the ring length is divisible by
//! three, so `epoch % 3` garbage-bag rotation remains continuous across
//! wraparound.

use std::alloc::{Layout, dealloc};
use std::ptr::null_mut;

pub(crate) const MAX_ACTIVE_EPOCH: u32 = u32::MAX - 1;
const _: () = assert!((MAX_ACTIVE_EPOCH as u64 + 1).is_multiple_of(3));

pub(crate) fn next_epoch(epoch: u32) -> u32 {
    if epoch == MAX_ACTIVE_EPOCH {
        0
    } else {
        epoch + 1
    }
}

pub(crate) fn epoch_distance(old_epoch: u32, current_epoch: u32) -> u64 {
    if current_epoch >= old_epoch {
        u64::from(current_epoch - old_epoch)
    } else {
        u64::from(MAX_ACTIVE_EPOCH - old_epoch) + 1 + u64::from(current_epoch)
    }
}

// Intrusive node written into the freed allocation's memory.
// 16 bytes on 64-bit: next pointer (8) + size (4) + align (4).
// EpochAlloc enforces a minimum allocation of 16 bytes, so all types fit.
//
#[repr(C)]
pub(crate) struct DeferredAllocation {
    next: *mut DeferredAllocation,
    size: u32,
    align: u32,
}

// Intrusive singly-linked list of deferred deallocations.
//
pub(crate) struct DeferredList {
    pub(crate) head: *mut DeferredAllocation,
}

impl DeferredList {
    pub(crate) fn new() -> Self {
        DeferredList { head: null_mut() }
    }

    pub(crate) fn append(&mut self, ptr: *mut u8, layout: Layout) {
        let node = ptr as *mut DeferredAllocation;
        let (size, align) = encode_layout(layout);

        // SAFETY: `ptr` points to a previously-allocated object whose value
        // has been dropped. We reuse its memory for the intrusive list node.
        // EpochAlloc enforces a minimum allocation of 16 bytes, matching
        // size_of::<DeferredAllocation>() (next ptr + size u32 + align u32).
        unsafe {
            (*node).next = self.head;
            (*node).size = size;
            (*node).align = align;
        }

        self.head = node;
    }

    // Walks the list, deallocating each node, then resets the head.
    //
    pub(crate) fn reclaim(&mut self) {
        let mut node = self.head;
        while !node.is_null() {
            // SAFETY: Each node was written by `append` into a valid allocation.
            // We read fields before deallocating to avoid use-after-free.
            // The stored size/align were produced from Layout::new::<T>() in
            // deferred_delete, so they satisfy from_size_align's preconditions:
            // align is a power of two and size is a multiple of align (both
            // invariants of Layout, preserved through the u32 round-trip because
            // append rejects unrepresentable layouts in every build).
            //
            // Note: we store the *original* type layout, not the padded layout.
            // This is correct because dealloc routes through EpochAlloc::dealloc,
            // which re-pads the layout identically before forwarding to MiMalloc.
            unsafe {
                let next = (*node).next;
                let layout = Layout::from_size_align_unchecked(
                    (*node).size as usize,
                    (*node).align as usize,
                );
                dealloc(node as *mut u8, layout);
                node = next;
            }
        }

        self.head = null_mut();
    }
}

fn encode_layout(layout: Layout) -> (u32, u32) {
    assert!(
        layout.size() <= u32::MAX as usize && layout.align() <= u32::MAX as usize,
        "deferred deallocation layout does not fit u32 fields (size={}, align={})",
        layout.size(),
        layout.align(),
    );
    (layout.size() as u32, layout.align() as u32)
}

impl Drop for DeferredList {
    fn drop(&mut self) {
        self.reclaim();
    }
}

// Three deferred-deallocation lists cycling through epochs.
//
// Garbage tagged at epoch E goes into slot `E % 3`. When the global
// epoch reaches E+2, slot `(E+2 + 1) % 3 == (E % 3)` is reclaimed.
//
pub(crate) struct EpochGenerations {
    pub(crate) bags: [DeferredList; 3],
}

impl EpochGenerations {
    pub(crate) fn new() -> Self {
        EpochGenerations {
            bags: [
                DeferredList::new(),
                DeferredList::new(),
                DeferredList::new(),
            ],
        }
    }

    // Appends a deferred deallocation to the bag for the given epoch.
    //
    pub(crate) fn defer(&mut self, epoch: u32, ptr: *mut u8, layout: Layout) {
        self.bags[epoch as usize % 3].append(ptr, layout);
    }

    // Reclaims all garbage bags that have become safe since `old_epoch`.
    //
    // When transitioning from `old_epoch` to `current_epoch`, each epoch
    // advance E makes slot (E+1)%3 safe to reclaim. The active ring excludes
    // u32::MAX so its length is divisible by three and bag rotation remains
    // continuous across wraparound. Replay at most three advances because
    // that covers every bag.
    //
    pub(crate) fn reclaim(&mut self, old_epoch: u32, current_epoch: u32) {
        let advances = epoch_distance(old_epoch, current_epoch).min(3);
        let mut epoch = old_epoch;
        for _ in 0..advances {
            epoch = next_epoch(epoch);
            self.bags[((epoch % 3) + 1) as usize % 3].reclaim();
        }
    }

    // Reclaims every bag regardless of epoch (domain close / teardown).
    //
    pub(crate) fn reclaim_all(&mut self) {
        for bag in &mut self.bags {
            bag.reclaim();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::alloc::Layout;

    use super::encode_layout;

    #[test]
    fn deferred_layout_encoding_accepts_regular_layouts() {
        let layout = Layout::from_size_align(1024, 64).unwrap();
        assert_eq!(encode_layout(layout), (1024, 64));
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn deferred_layout_encoding_accepts_u32_boundaries() {
        let layout = Layout::from_size_align(u32::MAX as usize, 1).unwrap();
        assert_eq!(encode_layout(layout), (u32::MAX, 1));
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    #[should_panic(expected = "deferred deallocation layout does not fit u32 fields")]
    fn deferred_layout_encoding_rejects_oversized_size() {
        let layout = Layout::from_size_align(u32::MAX as usize + 1, 1).unwrap();
        let _ = encode_layout(layout);
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    #[should_panic(expected = "deferred deallocation layout does not fit u32 fields")]
    fn deferred_layout_encoding_rejects_oversized_alignment() {
        let oversized_alignment = 1_usize << 32;
        let layout = Layout::from_size_align(oversized_alignment, oversized_alignment).unwrap();
        let _ = encode_layout(layout);
    }
}
