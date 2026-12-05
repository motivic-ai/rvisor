//! Address-space reference counting, creation, and destruction.

use super::{KernelPage, MmManager, PAGE_SIZE_U64, SpaceSlot};
use crate::active::{ActiveRun, ActiveState};
use crate::device::DeviceRuns;
use crate::error::MmError;
use crate::pinned::PinnedRanges;
use crate::types::{AddressSpaceActiveMeta, AddressSpaceMappingMeta, MappingFlags, MappingKind};
use crate::vma::VmaIndex;
use core::sync::atomic::Ordering;
use rvisor_kernel_core::kind::AddressSpace;
use rvisor_kernel_core::{GuestRange, Platform, Prot, SpaceId};
use rvisor_kernel_frames::ExtentSlice;
use rvisor_kernel_table::{Handle, ListHead, RegisteredThread};
use std::sync::{Arc, Mutex, RwLock};

impl<P: Platform> MmManager<P> {
    /// Retrieve the platform-side [`SpaceId`] backing a live `Handle<AddressSpace>`.
    pub fn platform_space(&self, as_handle: Handle<AddressSpace>) -> Result<SpaceId, MmError> {
        let slot = self.get_slot(as_handle)?;
        Ok(slot.platform_space)
    }

    /// Verify with the underlying [`Platform`] that no guest code in `as_handle` is still
    /// executing on host CPUs (e.g. after all vCPU threads have parked at a stop-the-world
    /// safe point, before snapshot memory capture).
    ///
    /// Holds no internal `MmManager` locks across [`Platform::quiesce`].
    pub fn quiesce_address_space(&self, as_handle: Handle<AddressSpace>) -> Result<(), MmError> {
        let space_id = self.platform_space(as_handle)?;
        self.platform.quiesce(space_id).map_err(MmError::from)
    }

    /// Current shared-ownership reference count of `as_handle`, or `None` if stale.
    pub fn refcount(&self, as_handle: Handle<AddressSpace>) -> Option<u32> {
        self.refcount
            .get_guarded(&self.as_table, as_handle)
            .map(|c| c.load(Ordering::Acquire))
    }

    /// Increment the shared-ownership reference count of `as_handle` (`CLONE_VM`).
    pub fn inc_ref(&self, as_handle: Handle<AddressSpace>) -> Result<u32, MmError> {
        let cell = self
            .refcount
            .get_guarded(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;
        let prev = cell.fetch_add(1, Ordering::AcqRel);
        Ok(prev + 1)
    }

    /// Decrement the shared-ownership reference count of `as_handle`.
    ///
    /// Destroys the address space and returns `Ok(true)` when the final reference drops.
    pub fn dec_ref(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
    ) -> Result<bool, MmError> {
        let cell = self
            .refcount
            .get_guarded(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;
        let prev = cell.fetch_sub(1, Ordering::AcqRel);
        if prev == 1 {
            self.destroy_address_space(thread, as_handle)?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    // =========================================================================
    // AddressSpace creation & destruction
    // =========================================================================

    /// Allocate a fresh [`AddressSpace`] row and platform address space, eagerly
    /// mapping the immutable Rule H2 signal-return trampoline page `Prot::READ | Prot::EXEC`
    /// at `layout.sigreturn_trampoline_page` (and, when configured, the shared `vvar` and
    /// vDSO pages).
    pub fn create_address_space(
        &self,
        thread: &RegisteredThread,
    ) -> Result<Handle<AddressSpace>, MmError> {
        let platform_space = self.platform.new_address_space()?;

        // Acquire a dedicated refcount on the shared trampoline extent for this address space.
        let tramp_slice = match self.pool.share_range(self.trampoline_slice) {
            Ok(s) => s,
            Err(e) => {
                let _ = self.platform.destroy_address_space(platform_space);
                return Err(MmError::from(e));
            }
        };
        let tramp_run = match self.pool.extent_run(tramp_slice) {
            Ok(r) => r,
            Err(e) => {
                let _ = self.pool.release_range(tramp_slice);
                let _ = self.platform.destroy_address_space(platform_space);
                return Err(MmError::from(e));
            }
        };
        let tramp_va = self.layout.sigreturn_trampoline_page;
        let tramp_range = GuestRange::new(tramp_va, self.layout.page_size);
        let tramp_prot = Prot::READ.union(Prot::EXEC);

        // Map the trampoline eagerly into the platform backend with no locks held.
        if let Err(e) = self
            .platform
            .map_extent(platform_space, tramp_range, tramp_run, tramp_prot)
        {
            let _ = self.pool.release_range(tramp_slice);
            let _ = self.platform.destroy_address_space(platform_space);
            return Err(MmError::from(e));
        }

        let mut extras: Vec<(KernelPage, ExtentSlice)> =
            Vec::with_capacity(self.kernel_pages.len());
        for page in &self.kernel_pages {
            match self.map_kernel_page(platform_space, page) {
                Ok(slice) => extras.push((*page, slice)),
                Err(e) => {
                    self.unmap_kernel_pages(platform_space, &extras);
                    let _ = self.platform.unmap(platform_space, tramp_range);
                    let _ = self.pool.release_range(tramp_slice);
                    let _ = self.platform.destroy_address_space(platform_space);
                    return Err(e);
                }
            }
        }

        // Allocate the AddressSpace table row.
        let mut draft = match self.as_table.alloc_draft(thread) {
            Ok(d) => d,
            Err(e) => {
                self.unmap_kernel_pages(platform_space, &extras);
                let _ = self.platform.unmap(platform_space, tramp_range);
                let _ = self.platform.destroy_address_space(platform_space);
                let _ = self.pool.release_range(tramp_slice);
                return Err(MmError::from(e));
            }
        };
        self.refcount
            .init(&draft, |c| c.store(1, Ordering::Relaxed));
        self.mapping_meta.init(
            &mut draft,
            AddressSpaceMappingMeta {
                brk_start: 0,
                brk_current: 0,
                brk_mapped_end: 0,
                mmap_cursor: self.layout.default_mmap_top,
                mapping_seq: 1,
                mappings: ListHead::empty(),
                arch_kind: self.platform.caps().arch as u32,
                flags: 0,
            },
        );
        self.active_meta.init(
            &mut draft,
            AddressSpaceActiveMeta {
                active_seq: 1,
                backed_pages: 1 + extras.len() as u64,
                installed_pages: 1 + extras.len() as u64,
                trampoline_extent: tramp_slice.extent.0,
                trampoline_va: tramp_va,
            },
        );
        let as_handle = draft.publish();

        // Build side slot with the trampoline (and vDSO) ActiveRuns installed.
        let tramp_flags = MappingFlags::PRIVATE.union(MappingFlags::IMMUTABLE);
        let mut active_state = ActiveState::new();
        active_state.insert(ActiveRun::new(
            tramp_va,
            tramp_slice,
            tramp_prot,
            Some(tramp_prot),
            tramp_flags,
        ));
        for (page, slice) in &extras {
            active_state.insert(ActiveRun::new(
                page.va,
                *slice,
                page.prot,
                Some(page.prot),
                tramp_flags,
            ));
        }
        let slot = Arc::new(SpaceSlot {
            generation: as_handle.generation,
            platform_space,
            vma_index: RwLock::new(VmaIndex::new()),
            active: RwLock::new(active_state),
            devices: RwLock::new(DeviceRuns::default()),
            pinned: Arc::new(Mutex::new(PinnedRanges::default())),
            unconfirmed: Mutex::new(Vec::new()),
        });
        self.install_slot(as_handle, Arc::clone(&slot));

        // Insert the canonical immutable trampoline VMA row into `Table<Mapping>` + `VmaIndex`.
        let insert_res = {
            let mut map_w = self
                .mapping_lock
                .write(&self.as_table, as_handle)
                .ok_or(MmError::InvalidAddressSpace)?;
            let mut res = self.insert_vma_locked(
                thread,
                &mut map_w,
                &slot,
                tramp_va,
                tramp_va + self.layout.page_size,
                tramp_prot,
                MappingKind::Trampoline,
                tramp_flags,
                0,
                None,
            );
            for (page, _) in &extras {
                if res.is_err() {
                    break;
                }
                res = self.insert_vma_locked(
                    thread,
                    &mut map_w,
                    &slot,
                    page.va,
                    page.va + self.layout.page_size,
                    page.prot,
                    page.kind,
                    tramp_flags,
                    0,
                    None,
                );
            }
            res
        };
        if let Err(e) = insert_res {
            let _ = self.destroy_address_space(thread, as_handle);
            return Err(e);
        }

        Ok(as_handle)
    }

    /// Take a reference on `page`'s shared extent and map it into `space`.
    fn map_kernel_page(&self, space: SpaceId, page: &KernelPage) -> Result<ExtentSlice, MmError> {
        let slice = self.pool.share_range(page.slice)?;
        let mapped = self
            .pool
            .extent_run(slice)
            .map_err(MmError::from)
            .and_then(|run| {
                self.platform
                    .map_extent(
                        space,
                        GuestRange::new(page.va, self.layout.page_size),
                        run,
                        page.prot,
                    )
                    .map_err(MmError::from)
            });
        if let Err(e) = mapped {
            let _ = self.pool.release_range(slice);
            return Err(e);
        }
        Ok(slice)
    }

    fn unmap_kernel_pages(&self, space: SpaceId, pages: &[(KernelPage, ExtentSlice)]) {
        for (page, slice) in pages {
            let _ = self
                .platform
                .unmap(space, GuestRange::new(page.va, self.layout.page_size));
            let _ = self.pool.release_range(*slice);
        }
    }

    /// Tear down an [`AddressSpace`]: unmap all installed platform mappings, release
    /// every `ExtentSlice` reference (including the trampoline ref), free all `Mapping`
    /// rows, detach its side slot, and free the `AddressSpace` row.
    pub fn destroy_address_space(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
    ) -> Result<(), MmError> {
        let slot = self.get_slot(as_handle)?;

        let (removed_runs, platform_space, pending_unpins, devices) = {
            let mut map_w = self
                .mapping_lock
                .write(&self.as_table, as_handle)
                .ok_or(MmError::InvalidAddressSpace)?;

            // Unlink and free every Mapping row belonging to this address space,
            // replacing each file-backed VMA's rmap entry with a temporary unpin token
            // so rmap stays covered until Platform::unmap completes.
            let entries = {
                let mut idx = slot
                    .vma_index
                    .try_write()
                    .expect("mapping_lock guarantees exclusivity");
                idx.drain_all()
            };
            let mut head = map_w.read(&self.mapping_meta).mappings;
            let mut pending_unpins = Vec::new();
            for entry in entries {
                if entry.is_file_backed()
                    && let Some(unpin) = self.rmap_replace_with_unpin_under_mapping_lock(
                        entry.file_content,
                        entry.file_offset / PAGE_SIZE_U64,
                        as_handle,
                        entry.handle,
                        entry.start,
                        entry.len(),
                        entry.file_offset,
                        entry.flags.is_shared(),
                        entry.prot,
                    )
                {
                    pending_unpins.push(unpin);
                }
                head.remove_container(
                    &mut map_w,
                    &self.mapping_owner,
                    &self.mapping_table,
                    &self.mapping_links,
                    entry.handle,
                );
                self.mapping_table.free(thread, entry.handle);
            }
            map_w.write(&self.mapping_meta).mappings = head;

            // Acquire AddressSpaceActive exclusive before releasing AddressSpaceMapping.
            let Some(mut active_w) = self.active_lock.write(&self.as_table, as_handle) else {
                drop(map_w);
                self.release_pending_rmap_unpins(thread, &pending_unpins);
                return Err(MmError::InvalidAddressSpace);
            };
            drop(map_w);

            let runs = {
                let mut active = slot
                    .active
                    .try_write()
                    .expect("active_lock guarantees exclusivity");
                active.drain_all()
            };
            {
                let meta = active_w.write(&self.active_meta);
                meta.backed_pages = 0;
                meta.installed_pages = 0;
                meta.active_seq = meta.active_seq.wrapping_add(1);
            }
            let devices = slot
                .devices
                .try_write()
                .expect("active_lock guarantees exclusivity")
                .drain();
            for dev in &devices {
                let _ = self.platform.unmap(slot.platform_space, dev.range());
            }
            drop(active_w);
            (runs, slot.platform_space, pending_unpins, devices)
        };

        // Tear down the platform address space in one shot (revoking all guest mappings,
        // TLBs, and platform tables with zero kernel locks held) BEFORE releasing
        // temporary rmap unpins, freeing the AddressSpace row, and releasing backing extents.
        let _ = self.platform.destroy_address_space(platform_space);

        // Release temporary rmap unpins with ZERO locks held AFTER guest mappings are gone,
        // before detaching the slot, freeing the AddressSpace row, and releasing extents.
        self.release_pending_rmap_unpins(thread, &pending_unpins);

        self.remove_slot(as_handle);
        self.as_table.free(thread, as_handle);
        drop(devices);
        for run in removed_runs {
            let _ = self.pool.release_range(run.slice);
        }
        self.release_slices(slot.take_unconfirmed());

        Ok(())
    }
}
