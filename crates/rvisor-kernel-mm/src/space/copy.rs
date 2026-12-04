//! Virtual-address guest copy (`copy_in`, `copy_out`, `zero_user`) and CoW write breaking.

use super::{MAX_COW_BATCH_PAGES, MmManager, SpaceSlot, ZERO_PAGE, prot_allows_read};
use crate::active::ActiveRun;
use crate::error::{FaultError, MmError};
use crate::pinned::split_run_by_pinned;
use crate::types::{align_down, align_up};
use rvisor_kernel_core::kind::AddressSpace;
use rvisor_kernel_core::{Access, Platform, Prot};
use rvisor_kernel_frames::{ExtentSlice, GuestAccessError};
use rvisor_kernel_table::{Handle, held_lock_count};

impl<P: Platform> MmManager<P> {
    // =========================================================================
    // Virtual-address guest copy (copy_in / copy_out / zero_user)
    // =========================================================================

    /// Copy bytes from guest virtual memory `[guest_addr, guest_addr + dst.len())`
    /// into warden slice `dst`.
    ///
    /// Holds `AddressSpaceActive` **shared** across resident reads; if any page is
    /// non-resident (`WouldFault`), drops all locks, faults the page in, and retries.
    pub fn copy_in(
        &self,
        as_handle: Handle<AddressSpace>,
        guest_addr: u64,
        dst: &mut [u8],
    ) -> Result<(), MmError> {
        if dst.is_empty() {
            let _ = self.get_slot(as_handle)?;
            return Ok(());
        }
        if guest_addr.checked_add(dst.len() as u64).is_none() {
            return Err(MmError::Fault {
                addr: guest_addr,
                copied: 0,
            });
        }

        let slot = self.get_slot(as_handle)?;
        let mut copied = 0usize;

        while copied < dst.len() {
            let need_fault_page = {
                let _active_r = self
                    .active_lock
                    .read(&self.as_table, as_handle)
                    .ok_or(MmError::InvalidAddressSpace)?;
                let active = slot
                    .active
                    .try_read()
                    .expect("active_lock guarantees reader safety");

                let mut fault_page: Option<u64> = None;
                while copied < dst.len() {
                    let cur_va = guest_addr + (copied as u64);
                    let remaining = dst.len() - copied;
                    match active.find(cur_va) {
                        Some(run) => {
                            if !prot_allows_read(run.vma_prot) {
                                return Err(MmError::Fault {
                                    addr: cur_va,
                                    copied,
                                });
                            }
                            let chunk_len = remaining.min((run.end_va() - cur_va) as usize);
                            let extent_off = run.slice.byte_offset() + (cur_va - run.start_va);
                            match self.pool.copy_from_guest(
                                run.slice.extent,
                                extent_off,
                                &mut dst[copied..copied + chunk_len],
                            ) {
                                Ok(()) => copied += chunk_len,
                                Err(GuestAccessError::WouldFault) => {
                                    fault_page = Some(align_down(cur_va, self.layout.page_size));
                                    break;
                                }
                                Err(GuestAccessError::Misaligned) => {
                                    unreachable!("copy_from_guest is byte-granular")
                                }
                            }
                        }
                        None => {
                            let devices = slot
                                .devices
                                .try_read()
                                .expect("active_lock guarantees reader safety");
                            if let Some(dev_run) = devices.find(cur_va) {
                                if !prot_allows_read(dev_run.prot) {
                                    return Err(MmError::Fault {
                                        addr: cur_va,
                                        copied,
                                    });
                                }
                                let Some(io) = dev_run.map.io.as_ref() else {
                                    return Err(MmError::Fault {
                                        addr: cur_va,
                                        copied,
                                    });
                                };
                                let chunk_len = remaining.min((dev_run.end - cur_va) as usize);
                                let off = dev_run.io_offset + (cur_va - dev_run.start);
                                match io.read(off, &mut dst[copied..copied + chunk_len]) {
                                    Ok(n) if n == chunk_len => copied += chunk_len,
                                    Ok(n) => {
                                        let n = n.min(chunk_len);
                                        return Err(MmError::Fault {
                                            addr: cur_va + n as u64,
                                            copied: copied + n,
                                        });
                                    }
                                    Err(_) => {
                                        return Err(MmError::Fault {
                                            addr: cur_va,
                                            copied,
                                        });
                                    }
                                }
                                continue;
                            }
                            fault_page = Some(align_down(cur_va, self.layout.page_size));
                            break;
                        }
                    }
                }
                fault_page
            };

            if let Some(page_va) = need_fault_page {
                debug_assert_eq!(
                    held_lock_count(),
                    0,
                    "must hold zero locks before faulting non-resident page"
                );
                let cur_va = guest_addr + (copied as u64);
                self.fault_for_copy(as_handle, page_va, Access::READ, cur_va, copied)?;
            }
        }

        Ok(())
    }

    /// Copy bytes from warden slice `src` into guest virtual memory
    /// `[guest_addr, guest_addr + src.len())`.
    ///
    /// Guarantees:
    /// 1. Holds `AddressSpaceActive` **shared** across resident unshared writes so a
    ///    concurrent `fork_cow` (which takes `AddressSpaceActive` **exclusive**) cannot
    ///    interleave mid-copy.
    /// 2. Breaks copy-on-write sharing before writing to any shared private extent
    ///    (leaving the original shared extent untouched), atomically downgrading
    ///    `AddressSpaceActive` from exclusive to shared to write without a race window.
    /// 3. Delegates writes through `rvisor-kernel-frames`, marking every touched 4 KiB
    ///    page in R2's software `DirtyPageSet`.
    /// 4. Drops all locks before faulting any non-resident page.
    pub fn copy_out(
        &self,
        as_handle: Handle<AddressSpace>,
        guest_addr: u64,
        src: &[u8],
    ) -> Result<(), MmError> {
        if src.is_empty() {
            let _ = self.get_slot(as_handle)?;
            return Ok(());
        }
        if guest_addr.checked_add(src.len() as u64).is_none() {
            return Err(MmError::Fault {
                addr: guest_addr,
                copied: 0,
            });
        }

        let slot = self.get_slot(as_handle)?;
        let mut copied = 0usize;

        while copied < src.len() {
            enum Step {
                Done,
                NeedFault(u64),
                NeedCowBreak {
                    start_va: u64,
                    page_count: u32,
                    chunk_len: usize,
                },
            }

            let step = {
                let _active_r = self
                    .active_lock
                    .read(&self.as_table, as_handle)
                    .ok_or(MmError::InvalidAddressSpace)?;
                let active = slot
                    .active
                    .try_read()
                    .expect("active_lock guarantees reader safety");

                let mut outcome = Step::Done;
                while copied < src.len() {
                    let cur_va = guest_addr + (copied as u64);
                    let remaining = src.len() - copied;
                    let Some(first_run) = active.find(cur_va) else {
                        let devices = slot
                            .devices
                            .try_read()
                            .expect("active_lock guarantees reader safety");
                        if let Some(dev_run) = devices.find(cur_va) {
                            if !dev_run.prot.write() {
                                return Err(MmError::Fault {
                                    addr: cur_va,
                                    copied,
                                });
                            }
                            let Some(io) = dev_run.map.io.as_ref() else {
                                return Err(MmError::Fault {
                                    addr: cur_va,
                                    copied,
                                });
                            };
                            let chunk_len = remaining.min((dev_run.end - cur_va) as usize);
                            let off = dev_run.io_offset + (cur_va - dev_run.start);
                            match io.write(off, &src[copied..copied + chunk_len]) {
                                Ok(n) if n == chunk_len => copied += chunk_len,
                                Ok(n) => {
                                    let n = n.min(chunk_len);
                                    return Err(MmError::Fault {
                                        addr: cur_va + n as u64,
                                        copied: copied + n,
                                    });
                                }
                                Err(_) => {
                                    return Err(MmError::Fault {
                                        addr: cur_va,
                                        copied,
                                    });
                                }
                            }
                            continue;
                        }
                        outcome = Step::NeedFault(align_down(cur_va, self.layout.page_size));
                        break;
                    };
                    if !first_run.vma_prot.write() {
                        return Err(MmError::Fault {
                            addr: cur_va,
                            copied,
                        });
                    }

                    // Pre-scan the contiguous resident writable span (up to MAX_COW_BATCH_PAGES)
                    // BEFORE mutating any bytes so we never partially write an unshared leading
                    // page and then drop `AddressSpaceActive` to break CoW on a following shared
                    // page (which would let a concurrent `fork_cow` observe a torn copy!).
                    let batch_start_va = align_down(cur_va, self.layout.page_size);
                    let max_batch_end = batch_start_va
                        .saturating_add((MAX_COW_BATCH_PAGES as u64) * self.layout.page_size);
                    let target_end = (cur_va + (remaining as u64)).min(max_batch_end);

                    let mut scan_va = cur_va;
                    let mut any_shared = false;
                    let mut need_fault: Option<u64> = None;
                    while scan_va < target_end {
                        let Some(run) = active.find(scan_va) else {
                            break;
                        };
                        if !run.vma_prot.write() {
                            break;
                        }
                        if run.file_content.is_valid()
                            && run.flags.is_shared()
                            && !run.installed_prot.is_some_and(|p| p.write())
                        {
                            if scan_va == cur_va {
                                need_fault = Some(align_down(scan_va, self.layout.page_size));
                            }
                            break;
                        }
                        let sub_end = run.end_va().min(target_end);
                        let rel_start_page =
                            ((scan_va - run.start_va) / self.layout.page_size) as u32;
                        let rel_last_page =
                            (((sub_end - 1) - run.start_va) / self.layout.page_size) as u32;
                        let page_count = rel_last_page - rel_start_page + 1;
                        let target_slice = run
                            .slice
                            .subrange(rel_start_page, page_count)
                            .map_err(MmError::from)?;
                        let needs_cow = run.flags.is_private()
                            && ((run.file_content.is_valid() && !run.is_cow_private)
                                || self.is_slice_externally_shared(&slot, target_slice));
                        if !needs_cow && stale_exec_view(&run) {
                            if scan_va == cur_va {
                                need_fault = Some(align_down(scan_va, self.layout.page_size));
                            }
                            break;
                        }
                        any_shared |= needs_cow;
                        scan_va = sub_end;
                    }

                    if let Some(fault_va) = need_fault {
                        outcome = Step::NeedFault(fault_va);
                        break;
                    }

                    let span_len = (scan_va - cur_va) as usize;
                    if any_shared {
                        let cow_end_va =
                            align_up(scan_va, self.layout.page_size).unwrap_or(scan_va);
                        let total_pages =
                            ((cow_end_va - batch_start_va) / self.layout.page_size) as u32;
                        outcome = Step::NeedCowBreak {
                            start_va: batch_start_va,
                            page_count: total_pages,
                            chunk_len: span_len,
                        };
                        break;
                    }

                    // Every run in `[cur_va, scan_va)` is resident, writable, and unshared:
                    // write the entire span atomically under this single shared `AddressSpaceActive`.
                    let mut write_va = cur_va;
                    while write_va < scan_va {
                        let run = active
                            .find(write_va)
                            .expect("pre-scanned resident run must still exist under active_r");
                        let chunk_len =
                            ((scan_va - write_va) as usize).min((run.end_va() - write_va) as usize);
                        let extent_off = run.slice.byte_offset() + (write_va - run.start_va);
                        match self.pool.copy_to_guest(
                            run.slice.extent,
                            extent_off,
                            &src[copied..copied + chunk_len],
                        ) {
                            Ok(()) => {
                                copied += chunk_len;
                                write_va += chunk_len as u64;
                            }
                            Err(GuestAccessError::WouldFault) => {
                                outcome =
                                    Step::NeedFault(align_down(write_va, self.layout.page_size));
                                break;
                            }
                            Err(GuestAccessError::Misaligned) => {
                                unreachable!("copy_to_guest is byte-granular")
                            }
                        }
                    }
                    if !matches!(outcome, Step::Done) {
                        break;
                    }
                }
                outcome
            };

            match step {
                Step::Done => break,
                Step::NeedFault(page_va) => {
                    debug_assert_eq!(
                        held_lock_count(),
                        0,
                        "must hold zero locks before faulting non-resident page"
                    );
                    let cur_va = guest_addr + (copied as u64);
                    self.fault_for_copy(as_handle, page_va, Access::WRITE, cur_va, copied)?;
                }
                Step::NeedCowBreak {
                    start_va,
                    page_count,
                    chunk_len,
                } => {
                    debug_assert_eq!(
                        held_lock_count(),
                        0,
                        "must hold zero locks before CoW break lock escalation"
                    );
                    let cur_va = guest_addr + (copied as u64);
                    let written = self.break_cow_and_write(
                        &slot,
                        as_handle,
                        start_va,
                        page_count,
                        cur_va,
                        &src[copied..copied + chunk_len],
                        copied,
                    )?;
                    copied += written;
                }
            }
        }

        Ok(())
    }

    /// Zero `len` bytes of guest virtual memory starting at `guest_addr`, breaking CoW
    /// sharing, holding `AddressSpaceActive` shared across resident writes, and marking
    /// every written 4 KiB page in R2's software `DirtyPageSet`.
    pub fn zero_user(
        &self,
        as_handle: Handle<AddressSpace>,
        guest_addr: u64,
        len: usize,
    ) -> Result<(), MmError> {
        if len == 0 {
            let _ = self.get_slot(as_handle)?;
            return Ok(());
        }
        if guest_addr.checked_add(len as u64).is_none() {
            return Err(MmError::Fault {
                addr: guest_addr,
                copied: 0,
            });
        }
        let mut offset = 0usize;
        while offset < len {
            let chunk = (len - offset).min(ZERO_PAGE.len());
            match self.copy_out(as_handle, guest_addr + (offset as u64), &ZERO_PAGE[..chunk]) {
                Ok(()) => offset += chunk,
                Err(MmError::Fault { addr, copied }) => {
                    return Err(MmError::Fault {
                        addr,
                        copied: offset + copied,
                    });
                }
                Err(MmError::BusError { addr, copied }) => {
                    return Err(MmError::BusError {
                        addr,
                        copied: offset + copied,
                    });
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Read a little-endian `u32` from guest virtual address `guest_addr`.
    pub fn read_guest_u32(
        &self,
        as_handle: Handle<AddressSpace>,
        guest_addr: u64,
    ) -> Result<u32, MmError> {
        let mut buf = [0u8; 4];
        self.copy_in(as_handle, guest_addr, &mut buf)?;
        Ok(u32::from_le_bytes(buf))
    }

    /// Read a little-endian `u64` from guest virtual address `guest_addr`.
    pub fn read_guest_u64(
        &self,
        as_handle: Handle<AddressSpace>,
        guest_addr: u64,
    ) -> Result<u64, MmError> {
        let mut buf = [0u8; 8];
        self.copy_in(as_handle, guest_addr, &mut buf)?;
        Ok(u64::from_le_bytes(buf))
    }

    /// Write a little-endian `u32` to guest virtual address `guest_addr`.
    pub fn write_guest_u32(
        &self,
        as_handle: Handle<AddressSpace>,
        guest_addr: u64,
        val: u32,
    ) -> Result<(), MmError> {
        self.copy_out(as_handle, guest_addr, &val.to_le_bytes())
    }

    /// Write a little-endian `u64` to guest virtual address `guest_addr`.
    pub fn write_guest_u64(
        &self,
        as_handle: Handle<AddressSpace>,
        guest_addr: u64,
        val: u64,
    ) -> Result<(), MmError> {
        self.copy_out(as_handle, guest_addr, &val.to_le_bytes())
    }

    fn fault_for_copy(
        &self,
        as_handle: Handle<AddressSpace>,
        page_va: u64,
        access: Access,
        fault_addr: u64,
        copied: usize,
    ) -> Result<(), MmError> {
        match self.handle_fault(as_handle, page_va, access) {
            Ok(_) => Ok(()),
            Err(FaultError::SigSegv { .. }) => Err(MmError::Fault {
                addr: fault_addr,
                copied,
            }),
            Err(FaultError::SigBus { .. }) => Err(MmError::BusError {
                addr: fault_addr,
                copied,
            }),
            Err(FaultError::InvalidAddressSpace) => Err(MmError::InvalidAddressSpace),
            Err(FaultError::OutOfMemory) => Err(MmError::OutOfMemory),
            Err(FaultError::Frame(e)) => Err(MmError::from(e)),
            Err(FaultError::Platform(e)) => Err(MmError::from(e)),
        }
    }

    /// Break copy-on-write sharing on `[start_va, start_va + page_count * PAGE_SIZE)`
    /// under `AddressSpaceActive` exclusive, atomically downgrade `AddressSpaceActive`
    /// to **shared**, and perform the resident write immediately without giving a
    /// concurrent `fork_cow` any race window.
    #[allow(clippy::too_many_arguments)]
    fn break_cow_and_write(
        &self,
        slot: &SpaceSlot,
        as_handle: Handle<AddressSpace>,
        start_va: u64,
        page_count: u32,
        cur_va: u64,
        chunk: &[u8],
        copied_so_far: usize,
    ) -> Result<usize, MmError> {
        let end_va = start_va + (page_count as u64) * self.layout.page_size;

        // Acquire AddressSpaceMapping (read, Level 40) -> AddressSpaceActive (write, Level 100),
        // then drop AddressSpaceMapping BEFORE calling Platform::map.
        let mut active_w = {
            let map_r = self
                .mapping_lock
                .read(&self.as_table, as_handle)
                .ok_or(MmError::InvalidAddressSpace)?;
            {
                let idx = slot
                    .vma_index
                    .try_read()
                    .expect("mapping_lock guarantees reader safety");
                // Verify target byte range is still covered by writable VMA(s).
                let mut probe = start_va;
                while probe < end_va {
                    let Some(vma) = idx.lookup(probe) else {
                        return Err(MmError::Fault {
                            addr: cur_va,
                            copied: copied_so_far,
                        });
                    };
                    if !vma.prot.write() {
                        return Err(MmError::Fault {
                            addr: cur_va,
                            copied: copied_so_far,
                        });
                    }
                    probe = vma.end;
                }
            }
            let active_w = self
                .active_lock
                .write(&self.as_table, as_handle)
                .ok_or(MmError::InvalidAddressSpace)?;
            drop(map_r);
            active_w
        };

        // Split ActiveRun boundaries and find all private sub-runs still shared
        // (including clean MAP_PRIVATE file runs that have not yet broken CoW).
        // Snapshot active pins first so a coalesced run mixing a pinned page with
        // an externally shared unpinned page only breaks CoW on the unpinned sub-runs.
        let pinned_slices = slot
            .pinned
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot_slices();
        let shared_subs: Vec<ActiveRun> = {
            let candidates: Vec<ActiveRun> = {
                let mut active = slot
                    .active
                    .try_write()
                    .expect("active_lock guarantees exclusivity");
                let range = active.split_boundaries(start_va, end_va);
                active.runs()[range]
                    .iter()
                    .copied()
                    .filter(|r| r.flags.is_private())
                    .collect()
            };
            let mut out = Vec::new();
            for r in candidates {
                if pinned_slices.is_empty() {
                    if (r.file_content.is_valid() && !r.is_cow_private)
                        || self.is_slice_externally_shared(slot, r.slice)
                    {
                        out.push(r);
                    }
                } else {
                    for (sub, is_pinned) in split_run_by_pinned(r, &pinned_slices) {
                        if !is_pinned
                            && ((sub.file_content.is_valid() && !sub.is_cow_private)
                                || self.is_slice_externally_shared(slot, sub.slice))
                        {
                            out.push(sub);
                        }
                    }
                }
            }
            out
        };

        let mut old_slices_to_release: Vec<ExtentSlice> = Vec::with_capacity(shared_subs.len());
        for sub in shared_subs {
            let new_slice = match self.pool.duplicate_slice(sub.slice) {
                Ok(s) => s,
                Err(e) => {
                    drop(active_w);
                    self.release_slices(old_slices_to_release);
                    return Err(MmError::from(e));
                }
            };
            let new_installed = match sub.installed_prot {
                None => None,
                Some(Prot::NONE) => {
                    // Unmap the stale PROT_NONE platform mapping that still points at the
                    // old shared extent before releasing `old_slices_to_release`!
                    if let Err(e) = self.platform.unmap(slot.platform_space, sub.guest_range()) {
                        drop(active_w);
                        let _ = self.pool.release_range(new_slice);
                        self.release_slices(old_slices_to_release);
                        return Err(MmError::from(e));
                    }
                    None
                }
                Some(_) => {
                    let run = match self.pool.extent_run(new_slice) {
                        Ok(r) => r,
                        Err(e) => {
                            drop(active_w);
                            let _ = self.pool.release_range(new_slice);
                            self.release_slices(old_slices_to_release);
                            return Err(MmError::from(e));
                        }
                    };
                    if let Err(e) = self.platform.map_extent(
                        slot.platform_space,
                        sub.guest_range(),
                        run,
                        sub.vma_prot,
                    ) {
                        drop(active_w);
                        let _ = self.pool.release_range(new_slice);
                        self.release_slices(old_slices_to_release);
                        return Err(MmError::from(e));
                    }
                    Some(sub.vma_prot)
                }
            };

            let displaced = {
                let mut active = slot
                    .active
                    .try_write()
                    .expect("active_lock guarantees exclusivity");
                active.replace_range(ActiveRun::new_file(
                    sub.start_va,
                    new_slice,
                    sub.vma_prot,
                    new_installed,
                    sub.flags,
                    sub.file_content,
                    sub.file_page,
                    sub.file_content.is_valid(),
                ))
            };
            for d in displaced {
                old_slices_to_release.push(d.slice);
            }
        }

        if !old_slices_to_release.is_empty() {
            let (backed, installed) = {
                let active = slot
                    .active
                    .try_read()
                    .expect("active_lock guarantees exclusivity");
                (active.backed_pages(), active.installed_pages())
            };
            self.bump_active_meta(&mut active_w, backed, installed);
        }

        // Atomically downgrade exclusive -> shared so fork_cow CANNOT sneak in before our write!
        let active_r = active_w.downgrade();

        let write_result = {
            let active = slot
                .active
                .try_read()
                .expect("active_lock guarantees reader safety");
            let mut local_written = 0usize;
            while local_written < chunk.len() {
                let va = cur_va + (local_written as u64);
                let rem = chunk.len() - local_written;
                let Some(run) = active.find(va) else {
                    break;
                };
                if !run.vma_prot.write() {
                    drop(active);
                    drop(active_r);
                    self.release_slices(old_slices_to_release);
                    return Err(MmError::Fault {
                        addr: va,
                        copied: copied_so_far + local_written,
                    });
                }
                if (run.file_content.is_valid()
                    && run.flags.is_shared()
                    && !run.installed_prot.is_some_and(|p| p.write()))
                    || stale_exec_view(&run)
                {
                    break;
                }
                let n = rem.min((run.end_va() - va) as usize);
                let extent_off = run.slice.byte_offset() + (va - run.start_va);
                match self.pool.copy_to_guest(
                    run.slice.extent,
                    extent_off,
                    &chunk[local_written..local_written + n],
                ) {
                    Ok(()) => local_written += n,
                    Err(GuestAccessError::WouldFault) => break,
                    Err(GuestAccessError::Misaligned) => {
                        unreachable!("copy_to_guest is byte-granular")
                    }
                }
            }
            Ok(local_written)
        };

        drop(active_r);
        self.release_slices(old_slices_to_release);
        write_result
    }
}

/// An executable page that a platform may show some guest from its own copy (x86-64
/// systrap patches syscall sites in pages it maps `R|X`): installed here without write
/// (an ended fork or a snapshot write-protected it), or `MAP_SHARED` and not installed
/// here (another space may map it). A kernel write takes the fault path first so the
/// platform's `protect` or writable `map` drops such copies.
#[inline]
fn stale_exec_view(run: &ActiveRun) -> bool {
    run.vma_prot.exec()
        && match run.installed_prot {
            Some(p) => !p.write(),
            None => run.flags.is_shared(),
        }
}
