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

/// Stable backing identity for a non-private (`!FUTEX_PRIVATE_FLAG`) futex word.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum SharedFutexBacking {
    /// `MAP_PRIVATE` mapping: scoped to `(address_space, uaddr)` so it survives
    /// CoW breaks, does not match across `fork()`, and stays distinct from
    /// `FUTEX_PRIVATE_FLAG`.
    PrivateMapping,
    /// `MAP_SHARED` file-backed mapping: keyed by `(FileContent::to_u64(), file_offset)`.
    File { file_content_id: u64, offset: u64 },
    /// `MAP_SHARED | MAP_ANONYMOUS` mapping: keyed by materialized `(ExtentId, byte_offset)`.
    SharedAnon { extent_id: u64, offset: u64 },
}

impl<P: Platform> MmManager<P> {
    /// Resolve the stable backing identity for a non-private (`!FUTEX_PRIVATE_FLAG`)
    /// futex at `uaddr`.
    ///
    /// Returns:
    /// - `Err(MmError::InvalidArgument)` if `uaddr` is not 4-byte aligned.
    /// - `Err(MmError::Fault { addr: uaddr, copied: 0 })` if `uaddr` is unmapped.
    /// - `Ok(None)` if `uaddr` is in an anonymous `MAP_SHARED` VMA whose page is
    ///   not yet materialized; the caller should fault it in (outside all locks)
    ///   and retry.
    /// - `Ok(Some(backing))` otherwise.
    ///
    /// Takes and drops `AddressSpaceMapping` (and `AddressSpaceActive` for
    /// anonymous `MAP_SHARED` VMAs), so call with no kernel lock held.
    pub fn resolve_shared_futex_key(
        &self,
        as_handle: Handle<AddressSpace>,
        uaddr: u64,
    ) -> Result<Option<SharedFutexBacking>, MmError> {
        if !uaddr.is_multiple_of(4) {
            return Err(MmError::InvalidArgument);
        }
        let vma = {
            let slot = self.get_slot(as_handle)?;
            let _map_r = self
                .mapping_lock
                .read(&self.as_table, as_handle)
                .ok_or(MmError::InvalidAddressSpace)?;
            let idx = slot
                .vma_index
                .try_read()
                .expect("mapping_lock guarantees reader safety");
            idx.lookup(uaddr)
        };
        let Some(vma) = vma else {
            return Err(MmError::Fault {
                addr: uaddr,
                copied: 0,
            });
        };
        if !vma.flags.is_shared() {
            return Ok(Some(SharedFutexBacking::PrivateMapping));
        }
        if vma.is_file_backed() {
            return Ok(Some(SharedFutexBacking::File {
                file_content_id: vma.file_content.to_u64(),
                offset: vma.file_offset_at(uaddr),
            }));
        }
        let page_size = self.layout().page_size;
        let page_va = uaddr & !(page_size - 1);
        let Some(slice) = self.backing_slice_for_page(as_handle, page_va)? else {
            return Ok(None);
        };
        Ok(Some(SharedFutexBacking::SharedAnon {
            extent_id: slice.extent.0,
            offset: slice.byte_offset() + (uaddr - page_va),
        }))
    }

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

impl<P: Platform> MmManager<P> {
    /// Run `f` with a non-faulting `u32` reader over the resident, readable pages
    /// of `as_handle`, holding `AddressSpaceActive` shared for the whole call so no
    /// remap or CoW break can interleave with what `f` reads.
    ///
    /// `f` may take locks above `AddressSpaceActive` (for example `FutexBucket`)
    /// but must not block. The reader returns `None` for an unaligned, unmapped,
    /// unreadable or non-resident word; fault it in outside this call and retry.
    pub fn with_resident_u32_reader<R>(
        &self,
        as_handle: Handle<AddressSpace>,
        f: impl FnOnce(&dyn Fn(u64) -> Option<u32>) -> R,
    ) -> Result<R, MmError> {
        let slot = self.get_slot(as_handle)?;
        let _active_r = self
            .active_lock
            .read(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;
        let active = slot
            .active
            .try_read()
            .expect("active_lock guarantees reader safety");
        let page_size = self.layout().page_size;
        let load = |uaddr: u64| -> Option<u32> {
            if !uaddr.is_multiple_of(4) {
                return None;
            }
            let run = active.find(uaddr)?;
            if !crate::space::prot_allows_read(run.vma_prot) {
                return None;
            }
            let page_va = uaddr & !(page_size - 1);
            let slice = run.slice_for_page(page_va);
            self.pool
                .load_u32(
                    slice.extent,
                    slice.byte_offset() + (uaddr - page_va),
                    Ordering::SeqCst,
                )
                .ok()
        };
        Ok(f(&load))
    }

    /// Run `f` with non-faulting atomic `u32` load and CAS closures over a single
    /// resident, writable guest word at `uaddr`, holding `AddressSpaceActive`
    /// shared for the entire call so no concurrent `fork_cow`, `mprotect`,
    /// `munmap`, or dirty-tracking downgrade can interleave with the atomic RMW.
    ///
    /// Returns:
    /// - `Err(MmError::InvalidArgument)` if `uaddr` is not 4-byte aligned.
    /// - `Err(MmError::Fault { addr: uaddr, copied: 0 })` if `uaddr` is mapped
    ///   without `Prot::WRITE` (avoiding futile fault-retry loops).
    /// - `Ok(None)` if `uaddr` is not yet resident, not yet installed writable,
    ///   or still points at an externally shared private CoW extent (caller
    ///   should drop locks, fault `uaddr` with `Access::WRITE`, and retry).
    /// - `Ok(Some(r))` if `f` ran against a private/shared writable extent.
    ///
    /// `f` may take locks above `AddressSpaceActive` (such as `FutexBucket`)
    /// but must not block.
    pub fn with_writable_u32_word<R>(
        &self,
        as_handle: Handle<AddressSpace>,
        uaddr: u64,
        f: impl FnOnce(
            &dyn Fn(u64) -> Option<u32>,
            &dyn Fn(u64, u32, u32) -> Option<Result<u32, u32>>,
        ) -> R,
    ) -> Result<Option<R>, MmError> {
        if !uaddr.is_multiple_of(4) {
            return Err(MmError::InvalidArgument);
        }
        let slot = self.get_slot(as_handle)?;
        let _active_r = self
            .active_lock
            .read(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;
        let active = slot
            .active
            .try_read()
            .expect("active_lock guarantees reader safety");
        let Some(run) = active.find(uaddr) else {
            return Ok(None);
        };
        if !run.vma_prot.write() {
            return Err(MmError::Fault {
                addr: uaddr,
                copied: 0,
            });
        }
        let Some(installed) = run.installed_prot else {
            return Ok(None);
        };
        if !installed.write() {
            return Ok(None);
        }
        let page_size = self.layout().page_size;
        let page_va = uaddr & !(page_size - 1);
        let slice = run.slice_for_page(page_va);
        // Never mutate an externally-shared private CoW extent in place.
        if run.flags.is_private() && self.pool.is_shared(slice) {
            return Ok(None);
        }
        let extent = slice.extent;
        let offset = slice.byte_offset() + (uaddr - page_va);
        let load = |addr: u64| -> Option<u32> {
            if addr != uaddr {
                return None;
            }
            self.pool.load_u32(extent, offset, Ordering::SeqCst).ok()
        };
        let cas = |addr: u64, expected: u32, desired: u32| -> Option<Result<u32, u32>> {
            if addr != uaddr {
                return None;
            }
            self.pool
                .cas_u32(
                    extent,
                    offset,
                    expected,
                    desired,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                )
                .ok()
        };
        Ok(Some(f(&load, &cas)))
    }
}
