//! Reverse-map maintenance, synchronous invalidation, and snapshot
//! write-protection helpers on [`MmManager`].

use std::collections::BTreeSet;

use rvisor_kernel_core::kind::{AddressSpace, FileContent, Mapping};
use rvisor_kernel_core::{GuestRange, Platform, Prot};
use rvisor_kernel_frames::ExtentSlice;
use rvisor_kernel_table::{Handle, RegisteredThread, held_lock_count};

use crate::error::MmError;
use crate::file_content::{FileContentSlot, PendingRmapUnpin, RmapEntry};
use crate::space::{MmManager, PAGE_SIZE_U64};
use crate::vma::VmaEntry;

/// Preserve `Prot::EXEC` from an existing reverse-map entry across VMA splits/trims/unpins
/// so a concurrent `mprotect` dropping `EXEC` cannot lose its `EXEC` mark before `Platform::protect` completes.
#[inline]
const fn preserve_exec(existing: Option<Prot>, prot: Prot) -> Prot {
    match existing {
        Some(prev) if prev.exec() => prot.union(Prot::EXEC),
        _ => prot,
    }
}

impl<P: Platform> MmManager<P> {
    // =========================================================================
    // Snapshot write-protection helpers
    // =========================================================================

    /// Mark all cached extents of `fc` as copy-on-write (`cow_on_write = true`) and
    /// synchronously write-protect every writable `MAP_SHARED` mapping in `fc`'s `rmap`
    /// (`LockLevel::FileContent (50)` -> `LockLevel::AddressSpaceActive (100)`).
    ///
    /// A subsequent guest write (or `copy_out` / `write_file`) through any `MAP_SHARED`
    /// mapping will perform extent copy-up and synchronously invalidate every other
    /// mapping in `rmap` before returning.
    pub fn write_protect_file_content(&self, fc: Handle<FileContent>) -> Result<(), MmError> {
        let fc_slot = self.get_fc_slot(fc)?;
        let mut fc_w = self
            .fc_lock
            .write(&self.fc_table, fc)
            .ok_or(MmError::InvalidFileContent)?;

        let shared_rmap = {
            let mut st = fc_slot
                .state
                .try_write()
                .expect("fc_lock guarantees exclusivity");
            if st.destroyed {
                return Err(MmError::InvalidFileContent);
            }
            st.extents.mark_all_cow();
            st.rmap.shared_entries()
        };

        self.write_protect_rmap_entries_locked(fc, &shared_rmap)?;

        let meta = fc_w.write(&self.fc_meta);
        meta.content_seq = meta.content_seq.wrapping_add(1);
        Ok(())
    }

    /// Synchronously write-protect all writable mappings in `as_handle` (for M3 snapshots
    /// and Hazard A:F6 testing).
    ///
    /// For every file mapping in `as_handle` (shared or private), also marks the underlying
    /// `FileContent` copy-on-write and write-protects every `MAP_SHARED` mapper via
    /// [`Self::write_protect_file_content`], so a later `write_file` copies up instead of
    /// changing a clean page a snapshot still reads (issue 347). Strictly preserves lock
    /// order and never holds `AddressSpaceMapping (40)` across `Platform::protect`.
    pub fn write_protect_address_space(
        &self,
        as_handle: Handle<AddressSpace>,
    ) -> Result<(), MmError> {
        let slot = self.get_slot(as_handle)?;
        self.platform_agrees(&slot)?;

        // Step 1: Under AddressSpaceMapping (40, read), collect all distinct mapped FileContents.
        let mapped_fcs: BTreeSet<Handle<FileContent>> = {
            let _map_r = self
                .mapping_lock
                .read(&self.as_table, as_handle)
                .ok_or(MmError::InvalidAddressSpace)?;
            let idx = slot
                .vma_index
                .try_read()
                .expect("mapping_lock guarantees reader safety");
            idx.entries()
                .iter()
                .filter(|e| e.is_file_backed())
                .map(|e| e.file_content)
                .collect()
        };

        // Step 2: With Level 40 dropped, write-protect every referenced FileContent
        // (strictly Level 50 -> Level 100 across all mappers).
        for fc in mapped_fcs {
            match self.write_protect_file_content(fc) {
                Ok(()) | Err(MmError::InvalidFileContent) => {}
                Err(e) => return Err(e),
            }
        }

        // Step 3: Under AddressSpaceActive (100, write), strip WRITE from all remaining
        // non-immutable installed runs in `as_handle`.
        let mut active_w = self
            .active_lock
            .write(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;

        let protect_ops: Vec<(usize, GuestRange, Prot)> = {
            let active = slot
                .active
                .try_read()
                .expect("active_lock guarantees exclusivity");
            let mut ops = Vec::new();
            for (i, run) in active.runs().iter().enumerate() {
                if !run.flags.is_immutable()
                    && let Some(cur) = run.installed_prot
                    && cur.write()
                {
                    ops.push((i, run.guest_range(), Prot(cur.0 & !Prot::WRITE.0)));
                }
            }
            ops
        };

        for &(_, guest_range, ro_prot) in &protect_ops {
            self.platform
                .protect(slot.platform_space, guest_range, ro_prot)?;
        }

        if !protect_ops.is_empty() {
            let (backed, installed) = {
                let mut active = slot
                    .active
                    .try_write()
                    .expect("active_lock guarantees exclusivity");
                let total = active.runs().len();
                for (i, _, ro_prot) in protect_ops {
                    active.runs_mut()[i].installed_prot = Some(ro_prot);
                }
                active.finish_bulk_update(0..total);
                (active.backed_pages(), active.installed_pages())
            };
            self.bump_active_meta(&mut active_w, backed, installed);
        }

        Ok(())
    }

    /// Synchronously invalidate every `AddressSpace` in `entries` overlapping
    /// `[file_page_start, file_page_end)` while holding `LockLevel::FileContent (50)` (write).
    ///
    /// - When `include_cow_private == true` (`truncate_file`): removes BOTH clean/shared runs
    ///   AND already-CoW-broken `MAP_PRIVATE` runs belonging to `fc`.
    /// - When `include_cow_private == false` (`replace_extent` / copy-up): removes ONLY
    ///   clean/shared runs (`!run.is_cow_private`), preserving private CoW copies untouched.
    ///
    /// Always processes all remaining runs/entries and returns every extracted [`ExtentSlice`]
    /// alongside the first `Platform::unmap` error so callers NEVER leak extent refcounts.
    ///
    /// Strictly obeys `FileContent (50)` -> `AddressSpaceActive (100)` with zero
    /// `AddressSpaceMapping (40)` held!
    pub(super) fn invalidate_rmap_entries_locked(
        &self,
        fc: Handle<FileContent>,
        entries: &[RmapEntry],
        file_page_start: u64,
        file_page_end: u64,
        include_cow_private: bool,
    ) -> (Vec<ExtentSlice>, Option<MmError>) {
        let mut slices_to_release = Vec::new();
        let mut first_err: Option<MmError> = None;
        for entry in entries {
            let Some((va_start, va_end)) =
                entry.overlap_guest_range(file_page_start, file_page_end)
            else {
                continue;
            };
            let Ok(as_slot) = self.get_slot(entry.as_handle) else {
                continue;
            };
            let Some(mut active_w) = self.active_lock.write(&self.as_table, entry.as_handle) else {
                continue;
            };

            let removed = {
                let mut active = as_slot
                    .active
                    .try_write()
                    .expect("active_lock guarantees exclusivity");
                let extracted = active.extract_range_matching(va_start, va_end, |run| {
                    let expected_file_page =
                        entry.file_page_start + (run.start_va - entry.guest_start) / PAGE_SIZE_U64;
                    run.file_content == fc
                        && run.file_page == expected_file_page
                        && (include_cow_private || !run.is_cow_private)
                });
                if !extracted.is_empty() {
                    let backed = active.backed_pages();
                    let installed = active.installed_pages();
                    drop(active);
                    self.bump_active_meta(&mut active_w, backed, installed);
                }
                extracted
            };

            for run in removed {
                if run.installed_prot.is_some()
                    && let Err(e) = self
                        .platform
                        .unmap(as_slot.platform_space, run.guest_range())
                {
                    first_err.get_or_insert(MmError::from(e));
                    as_slot.hold_unconfirmed(run.slice);
                } else {
                    slices_to_release.push(run.slice);
                }
            }
            drop(active_w);
        }
        (slices_to_release, first_err)
    }

    /// Synchronously downgrade `installed_prot` (stripping `Prot::WRITE`) on every writable
    /// `MAP_SHARED` `ActiveRun` belonging to `fc` across `entries`, while holding
    /// `LockLevel::FileContent (50)` (write) -> `LockLevel::AddressSpaceActive (100)` (write).
    pub(super) fn write_protect_rmap_entries_locked(
        &self,
        fc: Handle<FileContent>,
        entries: &[RmapEntry],
    ) -> Result<(), MmError> {
        for entry in entries {
            if !entry.is_shared {
                continue;
            }
            let Ok(as_slot) = self.get_slot(entry.as_handle) else {
                continue;
            };
            let Some(mut active_w) = self.active_lock.write(&self.as_table, entry.as_handle) else {
                continue;
            };

            let va_start = entry.guest_start;
            let va_end = entry.guest_end();
            let (idx_range, protect_ops): (
                core::ops::Range<usize>,
                Vec<(usize, GuestRange, Prot)>,
            ) = {
                let mut active = as_slot
                    .active
                    .try_write()
                    .expect("active_lock guarantees exclusivity");
                let range = active.split_boundaries(va_start, va_end);
                let mut ops = Vec::new();
                for i in range.clone() {
                    let run = active.runs()[i];
                    let expected_file_page =
                        entry.file_page_start + (run.start_va - entry.guest_start) / PAGE_SIZE_U64;
                    if run.file_content == fc
                        && run.file_page == expected_file_page
                        && !run.is_cow_private
                        && run.flags.is_shared()
                        && let Some(cur) = run.installed_prot
                        && cur.write()
                    {
                        ops.push((i, run.guest_range(), Prot(cur.0 & !Prot::WRITE.0)));
                    }
                }
                (range, ops)
            };

            for &(_, guest_range, ro_prot) in &protect_ops {
                self.platform
                    .protect(as_slot.platform_space, guest_range, ro_prot)?;
            }

            if !protect_ops.is_empty() {
                let (backed, installed) = {
                    let mut active = as_slot
                        .active
                        .try_write()
                        .expect("active_lock guarantees exclusivity");
                    for (i, _, ro_prot) in protect_ops {
                        active.runs_mut()[i].installed_prot = Some(ro_prot);
                    }
                    active.finish_bulk_update(idx_range);
                    (active.backed_pages(), active.installed_pages())
                };
                self.bump_active_meta(&mut active_w, backed, installed);
            }
            drop(active_w);
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Reverse-map update helpers (called strictly under AddressSpaceMapping 40 -> 50,
    // except `release_pending_rmap_unpins` which runs with ZERO locks held)
    // -------------------------------------------------------------------------

    pub(super) fn rmap_insert_under_mapping_lock(
        &self,
        fc: Handle<FileContent>,
        fc_slot: &FileContentSlot,
        entry: RmapEntry,
    ) -> Result<(), MmError> {
        let mut fc_w = self
            .fc_lock
            .write(&self.fc_table, fc)
            .ok_or(MmError::InvalidFileContent)?;
        let rmap_len = {
            let mut st = fc_slot
                .state
                .try_write()
                .expect("fc_lock guarantees exclusivity");
            if st.destroyed {
                return Err(MmError::InvalidFileContent);
            }
            st.rmap.insert(entry);
            st.rmap.len()
        };
        fc_w.write(&self.fc_meta).rmap_count = rmap_len as u32;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn rmap_replace_with_unpin_under_mapping_lock(
        &self,
        fc: Handle<FileContent>,
        old_file_page_start: u64,
        as_handle: Handle<AddressSpace>,
        vma_handle: Handle<Mapping>,
        unmapped_va_start: u64,
        unmapped_len: u64,
        unmapped_file_offset: u64,
        is_shared: bool,
        prot: Prot,
    ) -> Option<PendingRmapUnpin> {
        let Ok(fc_slot) = self.get_fc_slot(fc) else {
            return None;
        };
        let mut fc_w = self.fc_lock.write(&self.fc_table, fc)?;
        let token_handle = self.alloc_unmap_token_handle();
        let (rmap_len, unpin_page_start) = {
            let mut st = fc_slot
                .state
                .try_write()
                .expect("fc_lock guarantees exclusivity");
            if st.destroyed {
                return None;
            }
            let prev = st
                .rmap
                .remove_returning(old_file_page_start, as_handle, vma_handle);
            let effective_prot = preserve_exec(prev.map(|e| e.prot), prot);
            let unpin_entry = RmapEntry::new(
                as_handle,
                token_handle,
                unmapped_va_start,
                unmapped_len,
                unmapped_file_offset,
                is_shared,
                effective_prot,
            );
            let unpin_page_start = unpin_entry.file_page_start;
            st.rmap.insert(unpin_entry);
            (st.rmap.len(), unpin_page_start)
        };
        fc_w.write(&self.fc_meta).rmap_count = rmap_len as u32;
        Some(PendingRmapUnpin {
            file_content: fc,
            file_page_start: unpin_page_start,
            as_handle,
            token_handle,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn rmap_update_with_unpin_under_mapping_lock(
        &self,
        fc: Handle<FileContent>,
        old_file_page_start: u64,
        as_handle: Handle<AddressSpace>,
        updated_vma: VmaEntry,
        unmapped_va_start: u64,
        unmapped_len: u64,
        unmapped_file_offset: u64,
    ) -> Option<PendingRmapUnpin> {
        let Ok(fc_slot) = self.get_fc_slot(fc) else {
            return None;
        };
        let mut fc_w = self.fc_lock.write(&self.fc_table, fc)?;
        let token_handle = self.alloc_unmap_token_handle();
        let (rmap_len, unpin_page_start) = {
            let mut st = fc_slot
                .state
                .try_write()
                .expect("fc_lock guarantees exclusivity");
            if st.destroyed {
                return None;
            }
            let prev = st
                .rmap
                .remove_returning(old_file_page_start, as_handle, updated_vma.handle);
            let effective_prot = preserve_exec(prev.map(|e| e.prot), updated_vma.prot);
            let unpin_entry = RmapEntry::new(
                as_handle,
                token_handle,
                unmapped_va_start,
                unmapped_len,
                unmapped_file_offset,
                updated_vma.flags.is_shared(),
                effective_prot,
            );
            let unpin_page_start = unpin_entry.file_page_start;
            st.rmap.insert(RmapEntry::new(
                as_handle,
                updated_vma.handle,
                updated_vma.start,
                updated_vma.len(),
                updated_vma.file_offset,
                updated_vma.flags.is_shared(),
                effective_prot,
            ));
            st.rmap.insert(unpin_entry);
            (st.rmap.len(), unpin_page_start)
        };
        fc_w.write(&self.fc_meta).rmap_count = rmap_len as u32;
        Some(PendingRmapUnpin {
            file_content: fc,
            file_page_start: unpin_page_start,
            as_handle,
            token_handle,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn rmap_split_with_unpin_under_mapping_lock(
        &self,
        fc: Handle<FileContent>,
        old_file_page_start: u64,
        as_handle: Handle<AddressSpace>,
        left_vma: VmaEntry,
        right_vma: VmaEntry,
        unmapped_va_start: u64,
        unmapped_len: u64,
        unmapped_file_offset: u64,
    ) -> Option<PendingRmapUnpin> {
        let Ok(fc_slot) = self.get_fc_slot(fc) else {
            return None;
        };
        let mut fc_w = self.fc_lock.write(&self.fc_table, fc)?;
        let token_handle = self.alloc_unmap_token_handle();
        let (rmap_len, unpin_page_start) = {
            let mut st = fc_slot
                .state
                .try_write()
                .expect("fc_lock guarantees exclusivity");
            if st.destroyed {
                return None;
            }
            let prev = st
                .rmap
                .remove_returning(old_file_page_start, as_handle, left_vma.handle);
            let effective_prot = preserve_exec(prev.map(|e| e.prot), left_vma.prot);
            let unpin_entry = RmapEntry::new(
                as_handle,
                token_handle,
                unmapped_va_start,
                unmapped_len,
                unmapped_file_offset,
                left_vma.flags.is_shared(),
                effective_prot,
            );
            let unpin_page_start = unpin_entry.file_page_start;
            st.rmap.insert(RmapEntry::new(
                as_handle,
                left_vma.handle,
                left_vma.start,
                left_vma.len(),
                left_vma.file_offset,
                left_vma.flags.is_shared(),
                effective_prot,
            ));
            st.rmap.insert(RmapEntry::new(
                as_handle,
                right_vma.handle,
                right_vma.start,
                right_vma.len(),
                right_vma.file_offset,
                right_vma.flags.is_shared(),
                effective_prot,
            ));
            st.rmap.insert(unpin_entry);
            (st.rmap.len(), unpin_page_start)
        };
        fc_w.write(&self.fc_meta).rmap_count = rmap_len as u32;
        Some(PendingRmapUnpin {
            file_content: fc,
            file_page_start: unpin_page_start,
            as_handle,
            token_handle,
        })
    }

    /// Remove temporary `PendingRmapUnpin` entries after `Platform::unmap` completes,
    /// acquiring `fc_lock (50)` with ZERO other locks held.
    pub(crate) fn release_pending_rmap_unpins(
        &self,
        thread: &RegisteredThread,
        unpins: &[PendingRmapUnpin],
    ) {
        if unpins.is_empty() {
            return;
        }
        debug_assert_eq!(
            held_lock_count(),
            0,
            "release_pending_rmap_unpins must be invoked with zero kernel locks held"
        );
        let mut unmapped_orphans = Vec::new();
        for unpin in unpins {
            let Ok(fc_slot) = self.get_fc_slot(unpin.file_content) else {
                continue;
            };
            let Some(mut fc_w) = self.fc_lock.write(&self.fc_table, unpin.file_content) else {
                continue;
            };
            let rmap_len = {
                let mut st = fc_slot
                    .state
                    .try_write()
                    .expect("fc_lock guarantees exclusivity");
                if st.destroyed {
                    continue;
                }
                st.rmap
                    .remove(unpin.file_page_start, unpin.as_handle, unpin.token_handle);
                if st.orphaned && st.rmap.is_empty() {
                    unmapped_orphans.push(unpin.file_content);
                }
                st.rmap.len()
            };
            fc_w.write(&self.fc_meta).rmap_count = rmap_len as u32;
        }
        for fc in unmapped_orphans {
            let _ = self.destroy_file_content(thread, fc);
        }
    }

    pub(crate) fn rmap_split_under_mapping_lock(
        &self,
        fc: Handle<FileContent>,
        old_file_page_start: u64,
        as_handle: Handle<AddressSpace>,
        left_vma: VmaEntry,
        right_vma: VmaEntry,
    ) {
        let Ok(fc_slot) = self.get_fc_slot(fc) else {
            return;
        };
        let Some(mut fc_w) = self.fc_lock.write(&self.fc_table, fc) else {
            return;
        };
        let rmap_len = {
            let mut st = fc_slot
                .state
                .try_write()
                .expect("fc_lock guarantees exclusivity");
            if st.destroyed {
                return;
            }
            let prev = st
                .rmap
                .remove_returning(old_file_page_start, as_handle, left_vma.handle);
            let effective_prot = preserve_exec(prev.map(|e| e.prot), left_vma.prot);
            st.rmap.insert(RmapEntry::new(
                as_handle,
                left_vma.handle,
                left_vma.start,
                left_vma.len(),
                left_vma.file_offset,
                left_vma.flags.is_shared(),
                effective_prot,
            ));
            st.rmap.insert(RmapEntry::new(
                as_handle,
                right_vma.handle,
                right_vma.start,
                right_vma.len(),
                right_vma.file_offset,
                right_vma.flags.is_shared(),
                effective_prot,
            ));
            st.rmap.len()
        };
        fc_w.write(&self.fc_meta).rmap_count = rmap_len as u32;
    }

    pub(crate) fn rmap_update_prot_under_mapping_lock(
        &self,
        fc: Handle<FileContent>,
        as_handle: Handle<AddressSpace>,
        entry: VmaEntry,
    ) {
        let Ok(fc_slot) = self.get_fc_slot(fc) else {
            return;
        };
        let Some(_fc_w) = self.fc_lock.write(&self.fc_table, fc) else {
            return;
        };
        let mut st = fc_slot
            .state
            .try_write()
            .expect("fc_lock guarantees exclusivity");
        if st.destroyed {
            return;
        }
        let file_page_start = entry.file_offset / PAGE_SIZE_U64;
        st.rmap.update(
            file_page_start,
            RmapEntry::new(
                as_handle,
                entry.handle,
                entry.start,
                entry.len(),
                entry.file_offset,
                entry.flags.is_shared(),
                entry.prot,
            ),
        );
    }
}
