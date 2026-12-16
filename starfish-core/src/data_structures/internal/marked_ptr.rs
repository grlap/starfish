//! 2-bit marked pointer for lock-free deletion and update protocols.
//!
//! Uses the two least significant bits of a pointer as mark flags:
//! bit 0 (DELETE) indicates logical deletion, bit 1 (UPDATE) indicates
//! the node has been superseded by a replacement.

// Marked pointer operations using two LSBs as mark bits.
//
// Bit layout:
//   Bit 0: DELETE_MARK - node is being deleted (logically removed from list)
//   Bit 1: UPDATE_MARK - node is being updated (follow next pointer to replacement node)
//
// Mark combinations:
//   0b00 (0): Normal, unmarked node
//   0b01 (1): DELETE-marked - node is being deleted
//   0b10 (2): UPDATE-marked - node has been updated, follow next pointer to replacement node
//   0b11 (3): Invalid (update should complete before delete can happen)
//
const DELETE_MARK: usize = 0b01;
const UPDATE_MARK: usize = 0b10;
const ALL_MARKS: usize = 0b11;

/// A pointer that uses the two least significant bits as mark flags.
#[derive(Copy, Clone)]
pub(crate) struct MarkedPtr<T> {
    ptr: *mut T,
}

impl<T> MarkedPtr<T> {
    // =========================================================================
    // Construction
    // =========================================================================

    /// Create a new MarkedPtr from a (possibly marked) pointer.
    #[inline(always)]
    pub(crate) fn new(ptr: *mut T) -> Self {
        MarkedPtr { ptr }
    }

    /// Strip mark bits from a raw pointer without creating a MarkedPtr instance.
    #[inline(always)]
    pub(crate) fn unmask(ptr: *mut T) -> *mut T {
        ptr.map_addr(|addr| addr & !ALL_MARKS)
    }

    // =========================================================================
    // Extraction
    // =========================================================================

    /// Get the clean pointer without mark bits (the one you dereference).
    #[inline(always)]
    pub(crate) fn as_ptr(&self) -> *mut T {
        self.ptr.map_addr(|addr| addr & !ALL_MARKS)
    }

    /// Get the raw pointer with mark bits intact (for CAS operations).
    #[inline(always)]
    pub(crate) fn as_raw(&self) -> *mut T {
        self.ptr
    }

    // =========================================================================
    // Predicates
    // =========================================================================

    /// Check if DELETE-marked (bit 0).
    #[inline(always)]
    pub(crate) fn is_delete_marked(&self) -> bool {
        (self.ptr.addr() & DELETE_MARK) != 0
    }

    /// Check if UPDATE-marked (bit 1).
    #[inline(always)]
    pub(crate) fn is_update_marked(&self) -> bool {
        (self.ptr.addr() & UPDATE_MARK) != 0
    }

    /// Check if any mark bit is set.
    #[inline(always)]
    pub(crate) fn is_any_marked(&self) -> bool {
        (self.ptr.addr() & ALL_MARKS) != 0
    }

    // =========================================================================
    // Transformers
    // =========================================================================

    /// Create DELETE-marked version of this pointer.
    #[inline(always)]
    pub(crate) fn with_mark(&self, mark: bool) -> Self {
        MarkedPtr {
            ptr: self.ptr.map_addr(|addr| {
                if mark {
                    addr | DELETE_MARK
                } else {
                    addr & !DELETE_MARK
                }
            }),
        }
    }

    /// Create UPDATE-marked version of this pointer.
    #[inline(always)]
    pub(crate) fn with_update_mark(&self, mark: bool) -> Self {
        MarkedPtr {
            ptr: self.ptr.map_addr(|addr| {
                if mark {
                    addr | UPDATE_MARK
                } else {
                    addr & !UPDATE_MARK
                }
            }),
        }
    }
}
