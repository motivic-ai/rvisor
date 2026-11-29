//! Lock-free reads of a single resident guest `u32` for futex checks.
//!
//! A futex value check runs under `LockLevel::FutexBucket`, above
//! `AddressSpaceActive`, so it cannot walk the active map itself. The caller
//! resolves the word to its backing extent first (outside all locks), loads it
//! through the extent under the bucket lock, and afterwards re-resolves it to
//! detect a remap or copy-on-write break in between.

use core::sync::atomic::Ordering;

use rvisor_kernel_core::Platform;
use rvisor_kernel_core::kind::AddressSpace;
use rvisor_kernel_frames::ExtentId;
use rvisor_kernel_table::Handle;

use crate::error::MmError;
use crate::space::MmManager;

/// A guest `u32` resolved to its resident backing extent and byte offset.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ResolvedGuestWord {
    extent: ExtentId,
    offset: u64,
}

impl<P: Platform> MmManager<P> {
    /// Resolve the 4-byte-aligned word at `uaddr` to its resident backing.
    ///
    /// Returns `Ok(None)` if the page is not resident; the caller faults it in
    /// (for example with [`MmManager::copy_in`]) and retries. Takes and drops
    /// `AddressSpaceActive`, so call it with no kernel lock held.
    pub fn resolve_guest_word(
        &self,
        as_handle: Handle<AddressSpace>,
        uaddr: u64,
    ) -> Result<Option<ResolvedGuestWord>, MmError> {
        if !uaddr.is_multiple_of(4) {
            return Err(MmError::InvalidArgument);
        }
        let page_size = self.layout().page_size;
        let page_va = uaddr & !(page_size - 1);
        let Some(slice) = self.backing_slice_for_page(as_handle, page_va)? else {
            return Ok(None);
        };
        Ok(Some(ResolvedGuestWord {
            extent: slice.extent,
            offset: slice.byte_offset() + (uaddr - page_va),
        }))
    }

    /// Non-faulting atomic load of a resolved word; `None` if its backing is gone
    /// or no longer resident. Takes no ordered kernel lock.
    pub fn load_resolved_u32(&self, word: &ResolvedGuestWord) -> Option<u32> {
        self.pool()
            .load_u32(word.extent, word.offset, Ordering::SeqCst)
            .ok()
    }
}
