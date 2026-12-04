#![forbid(unsafe_code)]

//! Columnar address-space manager (`MmManager<P>`), mapping syscalls, page-fault
//! resolution, copy-on-write fork, and virtual-address guest copy.

mod copy;
mod fault;
mod fork;
mod initial;
mod lifecycle;
mod mmap;
mod protect;
mod query;
#[cfg(test)]
mod tests;
mod vma_ops;

use crate::active::ActiveState;
use crate::device::DeviceRuns;
use crate::error::MmError;
use crate::file_content::FileContentSlot;
use crate::pinned::PinnedRanges;
use crate::platform_ops::PlatformOps;
use crate::trampoline::{TrampolineConfig, resolve_and_validate_trampoline};
use crate::types::{
    AddressSpaceActiveMeta, AddressSpaceMappingMeta, FileContentMeta, MappingKind, MappingRow,
};
use crate::vma::VmaIndex;
use core::sync::atomic::{AtomicU32, AtomicU64};
use rvisor_kernel_arch::AddressSpaceLayout;
use rvisor_kernel_core::kind::{AddressSpace, FileContent, Mapping};
use rvisor_kernel_core::{Access, LockLevel, Platform, Prot, SpaceId};
use rvisor_kernel_frames::{ExtentPool, ExtentSlice, PAGE_SIZE};
use rvisor_kernel_table::{
    AtomicColumn, ContainerGuardedColumn, GuardedColumn, Handle, ListLinks, LockColumn,
    OwnerColumn, QuiescenceDomain, RowWriteGuard, Table, TableConfig, TableSet, TableSetId,
};
use std::sync::{Arc, Mutex, RwLock};

pub(crate) const PAGE_SIZE_U64: u64 = PAGE_SIZE as u64;
pub(crate) const ZERO_PAGE: [u8; PAGE_SIZE] = [0u8; PAGE_SIZE];
pub(crate) const MAX_COW_BATCH_PAGES: u32 = 64;

/// Configuration for creating an [`MmManager`].
#[derive(Clone, Debug)]
pub struct MmConfig {
    /// Table configuration for `Table<AddressSpace>`.
    pub as_table_config: TableConfig,
    /// Table configuration for `Table<Mapping>`.
    pub mapping_table_config: TableConfig,
    /// Table configuration for `Table<FileContent>`.
    pub file_content_table_config: TableConfig,
    /// Signal-return trampoline byte source.
    pub trampoline: TrampolineConfig,
    /// Optional guest vDSO mapped into every address space (`None` maps nothing).
    pub vdso: Option<VdsoConfig>,
    /// Demand-zero anonymous faults back and install the unbacked run of up to this
    /// many pages around the fault (aligned window, clipped to the VMA) in one
    /// `Platform::map`. `1` disables fault-around. See `BENCHMARKS.md` (`fault_path`).
    pub fault_around_pages: u32,
    /// Upper bound for a fault that extends an adjacent backed run, which backs as
    /// many pages as that run already holds (sequential growth). Clamped to
    /// `>= fault_around_pages`; equal values disable growth.
    pub fault_around_max_pages: u32,
    /// Resident read/exec file faults map up to this many already-cached contiguous
    /// pages (aligned window, clipped to the VMA, `file_size`, and unoccupied
    /// `ActiveState` gap) in a single `Platform::map`. `1` disables file fault-around.
    /// Never invokes `FileBacking::page_in` for surrounding pages and never widens
    /// write/CoW faults. See `BENCHMARKS.md` (`fork_exec_cost`).
    pub file_fault_around_pages: u32,
}

/// Default [`MmConfig::fault_around_pages`].
pub const DEFAULT_FAULT_AROUND_PAGES: u32 = 16;
/// Default [`MmConfig::fault_around_max_pages`].
pub const DEFAULT_FAULT_AROUND_MAX_PAGES: u32 = 512;
/// Default [`MmConfig::file_fault_around_pages`].
pub const DEFAULT_FILE_FAULT_AROUND_PAGES: u32 = 64;

/// Optional hints for [`MmManager::fork_cow_with_hints`] to avoid predictable
/// post-`fork` guest page faults in both parent and child.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct ForkHints {
    /// Child instruction pointer after `fork` returns (`0` if unknown).
    pub ip: u64,
    /// Child stack pointer after `fork` returns (`0` if unknown).
    pub sp: u64,
    /// Eagerly duplicate the single private writable anonymous page at `sp`
    /// so neither parent nor child faults on its first stack write, and
    /// eagerly install bounded child mappings read-only into `Platform`.
    pub prefault_child: bool,
}

impl Default for MmConfig {
    fn default() -> Self {
        Self {
            as_table_config: TableConfig::small(),
            mapping_table_config: TableConfig::default(),
            file_content_table_config: TableConfig::default(),
            trampoline: TrampolineConfig::DefaultForArch,
            vdso: None,
            fault_around_pages: DEFAULT_FAULT_AROUND_PAGES,
            fault_around_max_pages: DEFAULT_FAULT_AROUND_MAX_PAGES,
            file_fault_around_pages: DEFAULT_FILE_FAULT_AROUND_PAGES,
        }
    }
}

/// A one-page vDSO image and its one-page `vvar` data page, both placed inside
/// `layout.vdso_reserved` and shared read-only by every address space.
///
/// The `vvar` page starts zeroed; its writer is the warden (see
/// [`MmManager::vvar_slice`]).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VdsoConfig {
    /// Guest address of the read-only `vvar` page.
    pub vvar_va: u64,
    /// Guest address of the read+exec vDSO ELF image (`AT_SYSINFO_EHDR`).
    pub vdso_va: u64,
    /// vDSO ELF image bytes (at most one page).
    pub image: Vec<u8>,
}

/// Immutable page mapped into every address space next to the trampoline.
#[derive(Copy, Clone, Debug)]
pub(crate) struct KernelPage {
    va: u64,
    slice: ExtentSlice,
    prot: Prot,
    kind: MappingKind,
}

fn validate_kernel_page(
    layout: &AddressSpaceLayout,
    va: u64,
    expected: Option<u64>,
) -> Result<(), MmError> {
    let ps = layout.page_size;
    let Some(slot) = expected else {
        return Err(MmError::InvalidLayout);
    };
    if va != slot
        || !va.is_multiple_of(ps)
        || !layout.vdso_reserved.contains_range(va, ps)
        || layout.is_user_mappable(va, ps)
        || va == layout.sigreturn_trampoline_page
        || layout.vdso_guard_page() == Some(va)
    {
        return Err(MmError::InvalidLayout);
    }
    Ok(())
}

fn alloc_vdso_pages(
    pool: &ExtentPool,
    layout: &AddressSpaceLayout,
    cfg: &VdsoConfig,
) -> Result<Vec<KernelPage>, MmError> {
    validate_kernel_page(layout, cfg.vvar_va, layout.vvar_page())?;
    validate_kernel_page(layout, cfg.vdso_va, layout.vdso_page())?;
    if cfg.vvar_va == cfg.vdso_va || cfg.image.is_empty() || cfg.image.len() > PAGE_SIZE {
        return Err(MmError::InvalidLayout);
    }
    let vvar = pool.alloc_extent(1)?;
    let vdso = match pool.alloc_extent(1) {
        Ok(s) => s,
        Err(e) => {
            let _ = pool.release_range(vvar);
            return Err(e.into());
        }
    };
    if pool.copy_to_guest(vdso.extent, 0, &cfg.image).is_err() {
        let _ = pool.release_range(vvar);
        let _ = pool.release_range(vdso);
        return Err(MmError::InvalidLayout);
    }
    Ok(vec![
        KernelPage {
            va: cfg.vvar_va,
            slice: vvar,
            prot: Prot::READ,
            kind: MappingKind::Vvar,
        },
        KernelPage {
            va: cfg.vdso_va,
            slice: vdso,
            prot: Prot::READ.union(Prot::EXEC),
            kind: MappingKind::Vdso,
        },
    ])
}

/// Per-address-space side state (platform handle + derived VMA index + active page map).
///
/// Lock invariants (verified via `try_read`/`try_write`):
/// - `vma_index` is accessed ONLY while holding `AddressSpace`'s `mapping_lock` (Level 40).
/// - `active` is accessed ONLY while holding `AddressSpace`'s `active_lock` (Level 100).
/// - Neither inner `RwLock` is ever held across external `Platform::*` or `ExtentPool::*` calls.
pub(crate) struct SpaceSlot {
    pub(crate) generation: u32,
    pub(crate) platform_space: SpaceId,
    pub(crate) vma_index: RwLock<VmaIndex>,
    pub(crate) active: RwLock<ActiveState>,
    /// Installed device mappings; accessed ONLY under `active_lock`, like `active`.
    pub(crate) devices: RwLock<DeviceRuns>,
    /// Active guest backing-extent pins (leaf `Mutex`; cloned into `PinHold` so drops
    /// never acquire any `MmManager` lock).
    pub(crate) pinned: Arc<Mutex<PinnedRanges>>,
    /// Slices of spans the platform did not confirm unmapped (leaf `Mutex`); it may
    /// still map them, so they are released only when the space is destroyed.
    pub(crate) unconfirmed: Mutex<Vec<ExtentSlice>>,
}

impl SpaceSlot {
    pub(crate) fn hold_unconfirmed(&self, slice: ExtentSlice) {
        self.unconfirmed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(slice);
    }

    pub(super) fn take_unconfirmed(&self) -> Vec<ExtentSlice> {
        std::mem::take(&mut *self.unconfirmed.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

/// Manager owning the columnar `AddressSpace`, `Mapping`, and `FileContent` tables,
/// shared signal-return trampoline extent, `ExtentPool`, and `Platform` boundary.
pub struct MmManager<P: Platform> {
    pub(crate) quiescence: Arc<QuiescenceDomain>,
    pub(crate) table_set_id: TableSetId,

    pub(crate) as_table: Table<AddressSpace>,
    pub(crate) mapping_lock: LockColumn<AddressSpace>,
    pub(crate) active_lock: LockColumn<AddressSpace>,
    pub(crate) refcount: AtomicColumn<AddressSpace, AtomicU32>,
    pub(crate) mapping_meta: GuardedColumn<AddressSpace, AddressSpaceMappingMeta>,
    pub(crate) active_meta: GuardedColumn<AddressSpace, AddressSpaceActiveMeta>,

    pub(crate) mapping_table: Table<Mapping>,
    pub(crate) mapping_owner: OwnerColumn<Mapping, AddressSpace>,
    pub(crate) mapping_links: ContainerGuardedColumn<AddressSpace, Mapping, ListLinks<Mapping>>,
    pub(crate) mapping_row: ContainerGuardedColumn<AddressSpace, Mapping, MappingRow>,

    pub(crate) fc_table: Table<FileContent>,
    pub(crate) fc_lock: LockColumn<FileContent>,
    pub(crate) fc_size: AtomicColumn<FileContent, AtomicU64>,
    pub(crate) fc_trunc_seq: AtomicColumn<FileContent, AtomicU64>,
    pub(crate) fc_meta: GuardedColumn<FileContent, FileContentMeta>,

    pub(crate) next_unmap_token: AtomicU64,

    pub(crate) slots: RwLock<Vec<Option<Arc<SpaceSlot>>>>,
    pub(crate) fc_slots: RwLock<Vec<Option<Arc<FileContentSlot>>>>,

    pub(crate) pool: Arc<ExtentPool>,
    pub(crate) platform: PlatformOps<P>,
    pub(crate) layout: AddressSpaceLayout,
    pub(crate) trampoline_bytes: Vec<u8>,
    pub(crate) trampoline_slice: ExtentSlice,
    pub(crate) kernel_pages: Vec<KernelPage>,
    pub(crate) fault_around_pages: u32,
    pub(crate) fault_around_max_pages: u32,
    pub(crate) file_fault_around_pages: u32,
}

impl<P: Platform> MmManager<P> {
    /// Construct a new [`MmManager`] registering its `Table<AddressSpace>` and
    /// `Table<Mapping>` inside `table_set`.
    pub fn new(
        table_set: &TableSet,
        pool: Arc<ExtentPool>,
        platform: Arc<P>,
        config: MmConfig,
    ) -> Result<Self, MmError> {
        let platform_ops = PlatformOps::new(platform);
        let caps = platform_ops.caps();
        let layout = platform_ops.layout();
        if layout.page_size != PAGE_SIZE_U64 {
            return Err(MmError::InvalidLayout);
        }

        let (trampoline_bytes, trampoline_offset) =
            resolve_and_validate_trampoline(caps.arch, &layout, &config.trampoline)?;

        // Allocate the single shared read-only trampoline page backing all address spaces.
        let trampoline_slice = pool.alloc_extent(1)?;
        if let Err(_access_err) = pool.copy_to_guest(
            trampoline_slice.extent,
            trampoline_offset as u64,
            &trampoline_bytes,
        ) {
            let _ = pool.release_range(trampoline_slice);
            return Err(MmError::InvalidLayout);
        }

        let as_table = table_set.create_table::<AddressSpace>(config.as_table_config);
        let mapping_lock = match as_table.add_padded_lock_column(LockLevel::AddressSpaceMapping) {
            Ok(c) => c,
            Err(e) => {
                let _ = pool.release_range(trampoline_slice);
                return Err(MmError::from(e));
            }
        };
        let active_lock = match as_table.add_padded_lock_column(LockLevel::AddressSpaceActive) {
            Ok(c) => c,
            Err(e) => {
                let _ = pool.release_range(trampoline_slice);
                return Err(MmError::from(e));
            }
        };
        let refcount = match as_table.add_atomic_column::<AtomicU32>() {
            Ok(c) => c,
            Err(e) => {
                let _ = pool.release_range(trampoline_slice);
                return Err(MmError::from(e));
            }
        };
        let mapping_meta =
            match as_table.add_guarded_column::<AddressSpaceMappingMeta>(mapping_lock.domain()) {
                Ok(c) => c,
                Err(e) => {
                    let _ = pool.release_range(trampoline_slice);
                    return Err(MmError::from(e));
                }
            };
        let active_meta =
            match as_table.add_guarded_column::<AddressSpaceActiveMeta>(active_lock.domain()) {
                Ok(c) => c,
                Err(e) => {
                    let _ = pool.release_range(trampoline_slice);
                    return Err(MmError::from(e));
                }
            };

        let mapping_table = table_set.create_table::<Mapping>(config.mapping_table_config);
        let mapping_owner = match mapping_table.add_owner_column(&mapping_lock) {
            Ok(c) => c,
            Err(e) => {
                let _ = pool.release_range(trampoline_slice);
                return Err(MmError::from(e));
            }
        };
        let mapping_links = match mapping_table
            .add_container_guarded_column::<AddressSpace, ListLinks<Mapping>>(&mapping_lock)
        {
            Ok(c) => c,
            Err(e) => {
                let _ = pool.release_range(trampoline_slice);
                return Err(MmError::from(e));
            }
        };
        let mapping_row = match mapping_table
            .add_container_guarded_column::<AddressSpace, MappingRow>(&mapping_lock)
        {
            Ok(c) => c,
            Err(e) => {
                let _ = pool.release_range(trampoline_slice);
                return Err(MmError::from(e));
            }
        };

        let fc_table = table_set.create_table::<FileContent>(config.file_content_table_config);
        let fc_lock = match fc_table.add_padded_lock_column(LockLevel::FileContent) {
            Ok(c) => c,
            Err(e) => {
                let _ = pool.release_range(trampoline_slice);
                return Err(MmError::from(e));
            }
        };
        let fc_size = match fc_table.add_atomic_column::<AtomicU64>() {
            Ok(c) => c,
            Err(e) => {
                let _ = pool.release_range(trampoline_slice);
                return Err(MmError::from(e));
            }
        };
        let fc_trunc_seq = match fc_table.add_atomic_column::<AtomicU64>() {
            Ok(c) => c,
            Err(e) => {
                let _ = pool.release_range(trampoline_slice);
                return Err(MmError::from(e));
            }
        };
        let fc_meta = match fc_table.add_guarded_column::<FileContentMeta>(fc_lock.domain()) {
            Ok(c) => c,
            Err(e) => {
                let _ = pool.release_range(trampoline_slice);
                return Err(MmError::from(e));
            }
        };
        let kernel_pages = match &config.vdso {
            Some(cfg) => match alloc_vdso_pages(&pool, &layout, cfg) {
                Ok(pages) => pages,
                Err(e) => {
                    let _ = pool.release_range(trampoline_slice);
                    return Err(e);
                }
            },
            None => Vec::new(),
        };

        Ok(Self {
            quiescence: Arc::clone(table_set.quiescence()),
            table_set_id: table_set.id(),
            as_table,
            mapping_lock,
            active_lock,
            refcount,
            mapping_meta,
            active_meta,
            mapping_table,
            mapping_owner,
            mapping_links,
            mapping_row,
            fc_table,
            fc_lock,
            fc_size,
            fc_trunc_seq,
            fc_meta,
            next_unmap_token: AtomicU64::new(0),
            slots: RwLock::new(Vec::new()),
            fc_slots: RwLock::new(Vec::new()),
            pool,
            platform: platform_ops,
            layout,
            trampoline_bytes,
            trampoline_slice,
            kernel_pages,
            fault_around_pages: config.fault_around_pages.max(1),
            fault_around_max_pages: config
                .fault_around_max_pages
                .max(config.fault_around_pages.max(1)),
            file_fault_around_pages: config.file_fault_around_pages.max(1),
        })
    }

    /// Convenience constructor creating a standalone [`QuiescenceDomain`] and [`TableSet`].
    pub fn new_standalone(pool: Arc<ExtentPool>, platform: Arc<P>) -> Result<Self, MmError> {
        let quiescence = QuiescenceDomain::new();
        let table_set = TableSet::new(quiescence);
        Self::new(&table_set, pool, platform, MmConfig::default())
    }

    #[inline]
    pub fn quiescence(&self) -> &Arc<QuiescenceDomain> {
        &self.quiescence
    }

    #[inline]
    pub fn table_set_id(&self) -> TableSetId {
        self.table_set_id
    }

    #[inline]
    pub fn layout(&self) -> AddressSpaceLayout {
        self.layout
    }

    #[inline]
    pub fn platform(&self) -> &Arc<P> {
        self.platform.inner()
    }

    #[inline]
    pub fn pool(&self) -> &Arc<ExtentPool> {
        &self.pool
    }

    #[inline]
    pub fn as_table(&self) -> &Table<AddressSpace> {
        &self.as_table
    }

    #[inline]
    pub fn mapping_table(&self) -> &Table<Mapping> {
        &self.mapping_table
    }

    #[inline]
    pub fn mapping_lock(&self) -> &LockColumn<AddressSpace> {
        &self.mapping_lock
    }

    #[inline]
    pub fn active_lock(&self) -> &LockColumn<AddressSpace> {
        &self.active_lock
    }

    #[inline]
    pub fn file_content_table(&self) -> &Table<FileContent> {
        &self.fc_table
    }

    #[inline]
    pub fn file_content_lock(&self) -> &LockColumn<FileContent> {
        &self.fc_lock
    }

    #[inline]
    pub fn trampoline_bytes(&self) -> &[u8] {
        &self.trampoline_bytes
    }

    #[inline]
    pub fn trampoline_slice(&self) -> ExtentSlice {
        self.trampoline_slice
    }

    /// Guest address of the vDSO image (`AT_SYSINFO_EHDR`), if one is configured.
    pub fn vdso_base(&self) -> Option<u64> {
        self.kernel_page(MappingKind::Vdso).map(|p| p.va)
    }

    /// Shared extent backing the `vvar` page, if a vDSO is configured.
    pub fn vvar_slice(&self) -> Option<ExtentSlice> {
        self.kernel_page(MappingKind::Vvar).map(|p| p.slice)
    }

    fn kernel_page(&self, kind: MappingKind) -> Option<&KernelPage> {
        self.kernel_pages.iter().find(|p| p.kind == kind)
    }

    // =========================================================================
    // Internal helpers
    // =========================================================================

    pub(crate) fn get_slot(
        &self,
        as_handle: Handle<AddressSpace>,
    ) -> Result<Arc<SpaceSlot>, MmError> {
        if !as_handle.is_valid() {
            return Err(MmError::InvalidAddressSpace);
        }
        let slots = self.slots.read().expect("slots lock poisoned");
        let slot = slots
            .get(as_handle.index as usize)
            .and_then(|s| s.as_ref())
            .ok_or(MmError::InvalidAddressSpace)?;
        if slot.generation != as_handle.generation {
            return Err(MmError::InvalidAddressSpace);
        }
        Ok(Arc::clone(slot))
    }

    pub(super) fn install_slot(&self, as_handle: Handle<AddressSpace>, slot: Arc<SpaceSlot>) {
        let mut slots = self.slots.write().expect("slots lock poisoned");
        let idx = as_handle.index as usize;
        if slots.len() <= idx {
            slots.resize(idx + 1, None);
        }
        slots[idx] = Some(slot);
    }

    pub(super) fn remove_slot(&self, as_handle: Handle<AddressSpace>) {
        let mut slots = self.slots.write().expect("slots lock poisoned");
        let idx = as_handle.index as usize;
        if let Some(entry) = slots.get_mut(idx)
            && entry
                .as_ref()
                .is_some_and(|s| s.generation == as_handle.generation)
        {
            *entry = None;
        }
    }

    #[inline]
    pub(crate) fn bump_active_meta(
        &self,
        active_w: &mut RowWriteGuard<'_, AddressSpace>,
        backed_pages: u64,
        installed_pages: u64,
    ) {
        let meta = active_w.write(&self.active_meta);
        meta.backed_pages = backed_pages;
        meta.installed_pages = installed_pages;
        meta.active_seq = meta.active_seq.wrapping_add(1);
    }

    /// Errors once the platform has refused an `unmap` or `protect` on this space.
    pub(crate) fn platform_agrees(&self, slot: &SpaceSlot) -> Result<(), MmError> {
        self.platform
            .refusal(slot.platform_space)
            .map_or(Ok(()), |err| Err(MmError::Platform(err)))
    }

    pub(crate) fn release_slices(&self, slices: Vec<ExtentSlice>) {
        for slice in slices {
            let _ = self.pool.release_range(slice);
        }
    }
}

impl<P: Platform> Drop for MmManager<P> {
    fn drop(&mut self) {
        let slots = match self.slots.get_mut() {
            Ok(s) => core::mem::take(s),
            Err(poisoned) => core::mem::take(poisoned.into_inner()),
        };
        for slot in slots.into_iter().flatten() {
            let runs = match slot.active.write() {
                Ok(mut active) => active.drain_all(),
                Err(poisoned) => poisoned.into_inner().drain_all(),
            };
            for run in runs {
                if run.installed_prot.is_some() {
                    let _ = self.platform.unmap(slot.platform_space, run.guest_range());
                }
                let _ = self.pool.release_range(run.slice);
            }
            let _ = self.platform.destroy_address_space(slot.platform_space);
            for slice in slot.take_unconfirmed() {
                let _ = self.pool.release_range(slice);
            }
        }
        let fc_slots = match self.fc_slots.get_mut() {
            Ok(s) => core::mem::take(s),
            Err(poisoned) => core::mem::take(poisoned.into_inner()),
        };
        for fc_slot in fc_slots.into_iter().flatten() {
            let slices = match fc_slot.state.write() {
                Ok(mut st) => st.extents.drain_all(),
                Err(poisoned) => poisoned.into_inner().extents.drain_all(),
            };
            for slice in slices {
                let _ = self.pool.release_range(slice);
            }
        }
        let _ = self.pool.release_range(self.trampoline_slice);
        for page in &self.kernel_pages {
            let _ = self.pool.release_range(page.slice);
        }
    }
}

/// Whether a mapping with `prot` permits a read access.
///
/// On both Linux x86-64 (without PKU) and Linux arm64 (`AP[2:1]` has no EL0
/// write-only encoding), hardware page tables have no write-only permission bit,
/// so `PROT_WRITE` implies read permission for page faults and guest reads while
/// `VmaEntry.prot` (and `/proc/<pid>/maps`) preserves the requested `w` without `r`.
#[inline]
pub(crate) const fn prot_allows_read(prot: Prot) -> bool {
    prot.read() || prot.write()
}

/// Whether stripping `Prot::WRITE` (`ro_prot`) cannot satisfy `access` — true
/// when the VMA is pure `PROT_WRITE` (`ro_prot == Prot::NONE`) or when a read
/// faults on `PROT_WRITE | PROT_EXEC` (`-wx`, where `ro_prot == Prot::EXEC`
/// does not permit `Access::READ`).
#[inline]
pub(crate) const fn ro_prot_needs_write(ro_prot: Prot, access: Access) -> bool {
    ro_prot.0 == Prot::NONE.0 || (access.0 == Access::READ.0 && !ro_prot.read())
}

#[inline]
pub(crate) const fn prot_satisfies_access(prot: Prot, access: Access) -> bool {
    if access.0 == Access::READ.0 {
        prot_allows_read(prot)
    } else if access.0 == Access::WRITE.0 {
        prot.write()
    } else if access.0 == Access::EXEC.0 {
        prot.exec()
    } else {
        false
    }
}
