#![forbid(unsafe_code)]

//! Columnar address-space manager (`MmManager<P>`), mapping syscalls, page-fault
//! resolution, copy-on-write fork, and virtual-address guest copy.

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, RwLock};

use rvisor_kernel_abi::mm::{
    MAP_ANONYMOUS, MAP_FIXED, MAP_FIXED_NOREPLACE, MAP_PRIVATE, MAP_SHARED, MAP_STACK,
};
use rvisor_kernel_arch::AddressSpaceLayout;
use rvisor_kernel_core::kind::{AddressSpace, FileContent, Mapping};
use rvisor_kernel_core::{Access, GuestRange, LockLevel, Platform, Prot, SpaceId};
use rvisor_kernel_frames::{ExtentPool, ExtentSlice, GuestAccessError, PAGE_SIZE};
use rvisor_kernel_table::{
    AtomicColumn, ContainerGuardedColumn, GuardedColumn, Handle, ListHead, ListLinks, LockColumn,
    OwnerColumn, QuiescenceDomain, RegisteredThread, RowWriteGuard, Table, TableConfig, TableSet,
    TableSetId, held_lock_count,
};

use crate::active::{ActiveRun, ActiveState};
use crate::device::{DeviceInstall, DeviceRun, DeviceRuns};
use crate::error::{FaultError, FaultResolution, MmError};
use crate::file_content::{FileContentSlot, PendingRmapUnpin, RmapEntry};
use crate::pinned::{PinnedRanges, split_run_by_pinned};
use crate::platform_ops::PlatformOps;
use crate::trampoline::{TrampolineConfig, resolve_and_validate_trampoline};
use crate::types::{
    AddressSpaceActiveMeta, AddressSpaceMappingMeta, FileContentMeta, Madvise, MappingFlags,
    MappingKind, MappingRow, NamedVmaInfo, VmaInfo, VmaOrigin, align_down, align_up, prot_from_abi,
};
use crate::vma::{VmaEntry, VmaIndex, validate_and_align_len, validate_user_range};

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

/// Maximum number of uninstalled `ActiveRun`s eagerly installed into the child's
/// `Platform` space on `fork` when [`ForkHints::prefault_child`] is set.
const FORK_PREFAULT_MAX_RUNS: usize = 64;
/// Maximum total pages of uninstalled anonymous/CoW-private `ActiveRun`s eagerly
/// installed into the child's `Platform` space on `fork`.
const FORK_PREFAULT_MAX_ANON_PAGES: u64 = 512;
/// Maximum total resident file-backed pages eagerly installed into the child's
/// `Platform` space on `fork`.
const FORK_PREFAULT_MAX_FILE_PAGES: u64 = 1024;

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

    fn take_unconfirmed(&self) -> Vec<ExtentSlice> {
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

    /// Retrieve the platform-side [`SpaceId`] backing a live `Handle<AddressSpace>`.
    pub fn platform_space(&self, as_handle: Handle<AddressSpace>) -> Result<SpaceId, MmError> {
        let slot = self.get_slot(as_handle)?;
        Ok(slot.platform_space)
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

    // =========================================================================
    // Program break (brk)
    // =========================================================================

    /// Initialize the program break (`brk_start` and `brk_current`) for an address space
    /// (typically called by the ELF loader right after mapping `PT_LOAD` segments).
    pub fn init_brk(&self, as_handle: Handle<AddressSpace>, brk_start: u64) -> Result<(), MmError> {
        let _ = validate_user_range(&self.layout, brk_start, self.layout.page_size)?;
        let mut map_w = self
            .mapping_lock
            .write(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;
        let meta = map_w.write(&self.mapping_meta);
        meta.brk_start = brk_start;
        meta.brk_current = brk_start;
        meta.brk_mapped_end = brk_start;
        meta.mapping_seq = meta.mapping_seq.wrapping_add(1);
        Ok(())
    }

    /// Return the initial program break base (`brk_start`) installed by [`Self::init_brk`].
    pub fn brk_start(&self, as_handle: Handle<AddressSpace>) -> Result<u64, MmError> {
        let map_r = self
            .mapping_lock
            .read(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;
        Ok(map_r.read(&self.mapping_meta).brk_start)
    }

    /// Return the current program break value (`brk(0)`).
    pub fn current_brk(&self, as_handle: Handle<AddressSpace>) -> Result<u64, MmError> {
        let map_r = self
            .mapping_lock
            .read(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;
        Ok(map_r.read(&self.mapping_meta).brk_current)
    }

    /// Linux `brk(2)`: adjust the program break to `new_brk`.
    ///
    /// Follows Linux failure semantics: returns the **unchanged** current program break
    /// (`Ok(old_brk)`) on invalid/below-start/overflow/Rule-H2-violating/overlapping/OOM
    /// requests rather than returning a negative errno.
    pub fn brk(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        new_brk: u64,
    ) -> Result<u64, MmError> {
        let slot = self.get_slot(as_handle)?;
        let mut map_w = self
            .mapping_lock
            .write(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;

        let (brk_start, brk_current, old_mapped_end) = {
            let meta = map_w.read(&self.mapping_meta);
            (meta.brk_start, meta.brk_current, meta.brk_mapped_end)
        };

        if brk_start == 0
            || new_brk == 0
            || new_brk == brk_current
            || new_brk < brk_start
            || !self.layout.user_mappable.contains(new_brk)
            || self.layout.overlaps_reserved(new_brk, 1)
        {
            return Ok(brk_current);
        }

        let Some(new_mapped_end) = align_up(new_brk, self.layout.page_size) else {
            return Ok(brk_current);
        };

        // Enforce Rule H2 across the entire [brk_start, new_mapped_end) span.
        if new_mapped_end > brk_start {
            let total_len = new_mapped_end - brk_start;
            if self.layout.overlaps_reserved(brk_start, total_len)
                || !self.layout.is_user_mappable(brk_start, total_len)
            {
                return Ok(brk_current);
            }
        }

        // Case 1: Within the same mapped page — just move exact byte break.
        if new_mapped_end == old_mapped_end {
            let meta = map_w.write(&self.mapping_meta);
            meta.brk_current = new_brk;
            return Ok(new_brk);
        }

        // Case 2: Growing the break.
        if new_mapped_end > old_mapped_end {
            let brk_prot = Prot::READ.union(Prot::WRITE);
            let brk_flags = MappingFlags::PRIVATE
                .union(MappingFlags::ANONYMOUS)
                .union(MappingFlags::BRK);

            let (has_overlap, extendable_idx) = {
                let idx = slot
                    .vma_index
                    .try_read()
                    .expect("mapping_lock guarantees exclusivity");
                if idx.overlaps_any(old_mapped_end, new_mapped_end) {
                    (true, None)
                } else {
                    let ext = idx.index_ending_at(old_mapped_end).filter(|&i| {
                        let e = idx.entries()[i];
                        e.kind == MappingKind::Brk && e.prot == brk_prot && e.flags == brk_flags
                    });
                    (false, ext)
                }
            };

            if has_overlap {
                return Ok(brk_current);
            }

            if let Some(ext_i) = extendable_idx {
                let handle = {
                    let mut idx = slot
                        .vma_index
                        .try_write()
                        .expect("mapping_lock guarantees exclusivity");
                    idx.set_end(ext_i, new_mapped_end)
                };
                *self.mapping_row.write(
                    &mut map_w,
                    &self.mapping_owner,
                    &self.mapping_table,
                    handle.0,
                ) = handle.1;
            } else if self
                .insert_vma_locked(
                    thread,
                    &mut map_w,
                    &slot,
                    old_mapped_end,
                    new_mapped_end,
                    brk_prot,
                    MappingKind::Brk,
                    brk_flags,
                    0,
                    None,
                )
                .is_err()
            {
                // OOM inserting VMA row -> Linux brk returns unchanged current break.
                return Ok(brk_current);
            }

            let meta = map_w.write(&self.mapping_meta);
            meta.brk_current = new_brk;
            meta.brk_mapped_end = new_mapped_end;
            meta.mapping_seq = meta.mapping_seq.wrapping_add(1);
            return Ok(new_brk);
        }

        // Case 3: Shrinking the break — unmap [new_mapped_end, old_mapped_end).
        let (_, pending_unpins) = match self.unmap_vmas_locked(
            thread,
            as_handle,
            &mut map_w,
            &slot,
            new_mapped_end,
            old_mapped_end,
        ) {
            Ok(res) => res,
            Err(_) => return Ok(brk_current),
        };
        {
            let meta = map_w.write(&self.mapping_meta);
            meta.brk_current = new_brk;
            meta.brk_mapped_end = new_mapped_end;
            meta.mapping_seq = meta.mapping_seq.wrapping_add(1);
        }

        // Acquire AddressSpaceActive exclusive before dropping AddressSpaceMapping.
        let Some(active_w) = self.active_lock.write(&self.as_table, as_handle) else {
            drop(map_w);
            self.release_pending_rmap_unpins(thread, &pending_unpins);
            return Err(MmError::InvalidAddressSpace);
        };
        drop(map_w);

        let unmap_res =
            self.unmap_active_range_locked(active_w, &slot, new_mapped_end, old_mapped_end);
        self.release_pending_rmap_unpins(thread, &pending_unpins);
        let released_slices = unmap_res?;
        self.release_slices(released_slices);
        Ok(new_brk)
    }

    // =========================================================================
    // Anonymous mmap / munmap / mprotect
    // =========================================================================

    /// Linux anonymous `mmap(2)` accepting kernel [`Prot`] and UAPI `MAP_*` `flags`.
    pub fn mmap_anonymous(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
        prot: Prot,
        flags: u32,
    ) -> Result<u64, MmError> {
        self.mmap_placed(thread, as_handle, addr, len, prot, flags, None, None)
    }

    /// [`Self::mmap_anonymous`] attaching optional `/proc/<pid>/maps` [`VmaOrigin`] metadata
    /// (for example `/dev/zero`).
    #[allow(clippy::too_many_arguments)]
    pub fn mmap_anonymous_with_origin(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
        prot: Prot,
        flags: u32,
        origin: Option<Arc<VmaOrigin>>,
    ) -> Result<u64, MmError> {
        self.mmap_placed(thread, as_handle, addr, len, prot, flags, None, origin)
    }

    /// Anonymous placement of a new VMA; with `device`, a [`MappingKind::Device`] VMA whose
    /// mapping is installed before the address space can change again.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn mmap_placed(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
        prot: Prot,
        flags: u32,
        device: Option<DeviceInstall>,
        origin: Option<Arc<VmaOrigin>>,
    ) -> Result<u64, MmError> {
        let (kind, extra, file_offset) = match &device {
            Some(d) => (MappingKind::Device, d.flags, d.map.offset),
            None => (MappingKind::Anonymous, MappingFlags::ANONYMOUS, 0),
        };
        let aligned_len = validate_and_align_len(&self.layout, len)?;

        // Validate sharing mode: exactly one of MAP_PRIVATE or MAP_SHARED.
        let is_private = (flags & MAP_PRIVATE) != 0;
        let is_shared = (flags & MAP_SHARED) != 0;
        if is_private == is_shared {
            return Err(MmError::InvalidArgument);
        }
        if (flags & MAP_ANONYMOUS) == 0 {
            return Err(MmError::Unsupported);
        }
        let allowed_flags =
            MAP_PRIVATE | MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED | MAP_FIXED_NOREPLACE | MAP_STACK;
        if (flags & !allowed_flags) != 0 {
            return Err(MmError::InvalidArgument);
        }

        let is_fixed_noreplace = (flags & MAP_FIXED_NOREPLACE) != 0;
        let is_fixed = (flags & MAP_FIXED) != 0;

        let mut vma_flags = extra;
        if is_private {
            vma_flags = vma_flags.union(MappingFlags::PRIVATE);
        } else {
            vma_flags = vma_flags.union(MappingFlags::SHARED);
        }
        if (flags & MAP_STACK) != 0 {
            vma_flags = vma_flags.union(MappingFlags::STACK);
        }

        let slot = self.get_slot(as_handle)?;
        let mut map_w = self
            .mapping_lock
            .write(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;

        if is_fixed || is_fixed_noreplace {
            let range = validate_user_range(&self.layout, addr, aligned_len)?;
            let start = range.start;
            let end = start + range.len;

            if is_fixed_noreplace {
                let overlaps = slot
                    .vma_index
                    .try_read()
                    .expect("mapping_lock guarantees exclusivity")
                    .overlaps_any(start, end);
                if overlaps {
                    return Err(MmError::Exists);
                }
                self.insert_vma_locked(
                    thread,
                    &mut map_w,
                    &slot,
                    start,
                    end,
                    prot,
                    kind,
                    vma_flags,
                    file_offset,
                    origin,
                )?;
                map_w.write(&self.mapping_meta).mapping_seq =
                    map_w.read(&self.mapping_meta).mapping_seq.wrapping_add(1);
                let res = self
                    .finish_placement(thread, as_handle, &slot, map_w, start, end, prot, device);
                return res.map(|()| start);
            }

            // MAP_FIXED: atomically replace any overlapping user VMAs, never touching immutable ones.
            let (had_overlap, pending_unpins) = {
                let overlaps = slot
                    .vma_index
                    .try_read()
                    .expect("mapping_lock guarantees exclusivity")
                    .overlaps_any(start, end);
                if overlaps {
                    self.unmap_vmas_locked(thread, as_handle, &mut map_w, &slot, start, end)?
                } else {
                    (false, Vec::new())
                }
            };
            if let Err(e) = self.insert_vma_locked(
                thread,
                &mut map_w,
                &slot,
                start,
                end,
                prot,
                kind,
                vma_flags,
                file_offset,
                origin,
            ) {
                if had_overlap {
                    self.finish_fixed_unmap_on_error(
                        thread,
                        as_handle,
                        &slot,
                        map_w,
                        start,
                        end,
                        pending_unpins,
                    );
                }
                return Err(e);
            }
            map_w.write(&self.mapping_meta).mapping_seq =
                map_w.read(&self.mapping_meta).mapping_seq.wrapping_add(1);

            if had_overlap {
                let Some(active_w) = self.active_lock.write(&self.as_table, as_handle) else {
                    drop(map_w);
                    self.release_pending_rmap_unpins(thread, &pending_unpins);
                    return Err(MmError::InvalidAddressSpace);
                };
                drop(map_w);
                let is_device = device.is_some();
                let install = device.map(|d| DeviceRun::new(start, end, prot, d.map));
                let ranges = [(start, end)];
                let unmap_res = self.unmap_and_install_locked(active_w, &slot, &ranges, install);
                self.release_pending_rmap_unpins(thread, &pending_unpins);
                let released = unmap_res.map_err(|e| {
                    self.undo_device_vma(thread, as_handle, is_device, start, end, e)
                })?;
                self.release_slices(released);
                return Ok(start);
            }
            let res =
                self.finish_placement(thread, as_handle, &slot, map_w, start, end, prot, device);
            return res.map(|()| start);
        }

        // Non-fixed anonymous mmap: try page-aligned hint first if valid & free, else top-down.
        let mut used_hint = false;
        let chosen_start = {
            let idx = slot
                .vma_index
                .try_read()
                .expect("mapping_lock guarantees exclusivity");
            let mut found = None;
            if addr != 0 {
                let hint = align_down(addr, self.layout.page_size);
                if let Some(hint_end) = hint.checked_add(aligned_len)
                    && self.layout.is_user_mappable(hint, aligned_len)
                    && !self.layout.overlaps_reserved(hint, aligned_len)
                    && !idx.overlaps_any(hint, hint_end)
                {
                    found = Some(hint);
                    used_hint = true;
                }
            }
            if found.is_none() {
                let cursor = map_w.read(&self.mapping_meta).mmap_cursor;
                let floor = self.layout.user_mappable.start;
                found = idx
                    .find_top_down_gap(cursor, floor, aligned_len)
                    .or_else(|| {
                        if cursor < self.layout.default_mmap_top {
                            idx.find_top_down_gap(self.layout.default_mmap_top, floor, aligned_len)
                        } else {
                            None
                        }
                    });
            }
            found.ok_or(MmError::OutOfMemory)?
        };

        let chosen_end = chosen_start + aligned_len;
        self.insert_vma_locked(
            thread,
            &mut map_w,
            &slot,
            chosen_start,
            chosen_end,
            prot,
            kind,
            vma_flags,
            file_offset,
            origin,
        )?;
        let meta = map_w.write(&self.mapping_meta);
        if !used_hint {
            meta.mmap_cursor = chosen_start;
        }
        meta.mapping_seq = meta.mapping_seq.wrapping_add(1);
        let (start, end) = (chosen_start, chosen_end);
        self.finish_placement(thread, as_handle, &slot, map_w, start, end, prot, device)?;
        Ok(chosen_start)
    }

    /// Install `device` over `[start, end)` under `AddressSpaceActive`, taken before `map_w`
    /// (which placed its VMA) is released, so no other mapping change comes in between.
    #[allow(clippy::too_many_arguments)]
    fn finish_placement(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        slot: &SpaceSlot,
        map_w: RowWriteGuard<'_, AddressSpace>,
        start: u64,
        end: u64,
        prot: Prot,
        device: Option<DeviceInstall>,
    ) -> Result<(), MmError> {
        let Some(device) = device else {
            return Ok(());
        };
        let Some(active_w) = self.active_lock.write(&self.as_table, as_handle) else {
            // The space is being freed: its hold must not drop under the mapping lock.
            drop(map_w);
            return Err(MmError::InvalidAddressSpace);
        };
        drop(map_w);
        let install = Some(DeviceRun::new(start, end, prot, device.map));
        let released = self
            .unmap_and_install_locked(active_w, slot, &[], install)
            .map_err(|e| self.undo_device_vma(thread, as_handle, true, start, end, e))?;
        self.release_slices(released);
        Ok(())
    }

    /// A device VMA whose mapping the platform refused is taken out again, but only if it
    /// is still there and uninstalled: another thread may have mapped the range since.
    fn undo_device_vma(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        is_device: bool,
        start: u64,
        end: u64,
        err: MmError,
    ) -> MmError {
        if !is_device {
            return err;
        }
        let Ok(slot) = self.get_slot(as_handle) else {
            return err;
        };
        let Some(mut map_w) = self.mapping_lock.write(&self.as_table, as_handle) else {
            return err;
        };
        let ours = slot
            .vma_index
            .try_read()
            .expect("mapping_lock guarantees exclusivity")
            .lookup(start)
            .is_some_and(|v| v.kind == MappingKind::Device && v.start == start && v.end == end);
        let Some(active_w) = self.active_lock.write(&self.as_table, as_handle) else {
            return err;
        };
        let installed = !slot
            .devices
            .try_read()
            .expect("active_lock guarantees exclusivity")
            .overlapping(start, end)
            .is_empty();
        if !ours || installed {
            return err;
        }
        // A device VMA has no extents or rmap entries: only the row and the platform range go.
        if let Ok((true, _)) =
            self.unmap_vmas_locked(thread, as_handle, &mut map_w, &slot, start, end)
        {
            map_w.write(&self.mapping_meta).mapping_seq =
                map_w.read(&self.mapping_meta).mapping_seq.wrapping_add(1);
        }
        drop(map_w);
        // The driver may have replaced the range before refusing (platform `AGENTS.md` (3)).
        let _ = self
            .platform
            .unmap(slot.platform_space, GuestRange::new(start, end - start));
        drop(active_w);
        err
    }

    /// Convenience wrapper over [`Self::mmap_anonymous`] accepting raw Linux `PROT_*` bits.
    pub fn mmap_anonymous_abi(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
        prot_bits: u32,
        flags: u32,
    ) -> Result<u64, MmError> {
        let prot = prot_from_abi(prot_bits)?;
        self.mmap_anonymous(thread, as_handle, addr, len, prot, flags)
    }

    /// Linux `munmap(2)`: unmap `[addr, align_up(addr + len))`, trimming or splitting
    /// overlapping VMAs, releasing `AddressSpaceMapping` before `Platform::unmap`, and
    /// freeing reclaimed extent subranges in `ExtentPool` with zero locks held.
    pub fn munmap(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
    ) -> Result<(), MmError> {
        let range = validate_user_range(&self.layout, addr, len)?;
        let start = range.start;
        let end = start + range.len;

        let slot = self.get_slot(as_handle)?;
        let mut map_w = self
            .mapping_lock
            .write(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;

        let (changed, pending_unpins) =
            self.unmap_vmas_locked(thread, as_handle, &mut map_w, &slot, start, end)?;
        if !changed {
            debug_assert!(pending_unpins.is_empty());
            return Ok(());
        }
        map_w.write(&self.mapping_meta).mapping_seq =
            map_w.read(&self.mapping_meta).mapping_seq.wrapping_add(1);

        // Acquire AddressSpaceActive exclusive, then drop AddressSpaceMapping BEFORE Platform::unmap.
        let Some(active_w) = self.active_lock.write(&self.as_table, as_handle) else {
            drop(map_w);
            self.release_pending_rmap_unpins(thread, &pending_unpins);
            return Err(MmError::InvalidAddressSpace);
        };
        drop(map_w);

        let unmap_res = self.unmap_active_range_locked(active_w, &slot, start, end);
        self.release_pending_rmap_unpins(thread, &pending_unpins);
        let released = unmap_res?;
        self.release_slices(released);
        Ok(())
    }

    /// Linux `mprotect(2)`: change permissions across `[addr, align_up(addr + len))`,
    /// splitting boundary VMAs as needed, updating installed platform protections after
    /// releasing `AddressSpaceMapping`, and NEVER granting `Prot::WRITE` onto a shared
    /// copy-on-write extent.
    pub fn mprotect(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
        new_prot: Prot,
    ) -> Result<(), MmError> {
        if !addr.is_multiple_of(self.layout.page_size) {
            return Err(MmError::InvalidArgument);
        }
        if len == 0 {
            if self.layout.overlaps_reserved(addr, 1) || !self.layout.user_mappable.contains(addr) {
                return Err(MmError::RuleH2Violation);
            }
            return Ok(());
        }

        let range = validate_user_range(&self.layout, addr, len)?;
        let start = range.start;
        let end = start + range.len;

        let slot = self.get_slot(as_handle)?;
        let mut map_w = self
            .mapping_lock
            .write(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;

        self.protect_vmas_locked(thread, as_handle, &mut map_w, &slot, start, end, new_prot)?;
        map_w.write(&self.mapping_meta).mapping_seq =
            map_w.read(&self.mapping_meta).mapping_seq.wrapping_add(1);

        // Acquire AddressSpaceActive exclusive, then drop AddressSpaceMapping BEFORE Platform::protect.
        let mut active_w = self
            .active_lock
            .write(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;
        drop(map_w);

        // Split ActiveRun boundaries and compute safe platform protection changes without holding `slot.active`
        // across `Platform::protect`.
        let (idx_range, updates) = {
            let mut active = slot
                .active
                .try_write()
                .expect("active_lock guarantees exclusivity");
            let range = active.split_boundaries(start, end);
            let mut ops: Vec<(usize, GuestRange, ExtentSlice, Prot)> = Vec::new();
            for i in range.clone() {
                let run = active.runs()[i];
                if let Some(cur_inst) = run.installed_prot {
                    let safe_prot =
                        self.safe_mprotect_installed_prot(&slot, new_prot, cur_inst, run);
                    if safe_prot != cur_inst {
                        ops.push((i, run.guest_range(), run.slice, safe_prot));
                    }
                }
            }
            (range, ops)
        };

        // Apply Platform::protect with AddressSpaceMapping already released. A refusal
        // stops here; what the platform confirmed before it is still committed below.
        let mut refused = None;
        let mut confirmed = 0;
        for &(_, guest_range, slice, safe_prot) in &updates {
            if safe_prot.write() {
                let _ = self.pool.mark_slice_dirty(slice);
            }
            if let Err(err) = self
                .platform
                .protect(slot.platform_space, guest_range, safe_prot)
            {
                refused = Some(err);
                break;
            }
            confirmed += 1;
        }
        let device_ranges = slot
            .devices
            .try_read()
            .expect("active_lock guarantees exclusivity")
            .overlapping(start, end);
        let has_device_updates = !device_ranges.is_empty();
        if refused.is_none() {
            refused = device_ranges.into_iter().find_map(|range| {
                self.platform
                    .protect(slot.platform_space, range, new_prot)
                    .err()
            });
        }
        if has_device_updates && refused.is_none() {
            slot.devices
                .try_write()
                .expect("active_lock guarantees exclusivity")
                .set_prot(start, end, new_prot);
        }

        // Commit updated vma_prot and installed_prot into ActiveState.
        let (backed, installed) = {
            let mut active = slot
                .active
                .try_write()
                .expect("active_lock guarantees exclusivity");
            for (i, _, _, safe_prot) in updates.into_iter().take(confirmed) {
                active.runs_mut()[i].installed_prot = Some(safe_prot);
            }
            for i in idx_range.clone() {
                active.runs_mut()[i].vma_prot = new_prot;
            }
            active.finish_bulk_update(idx_range);
            (active.backed_pages(), active.installed_pages())
        };

        let meta = active_w.write(&self.active_meta);
        meta.backed_pages = backed;
        meta.installed_pages = installed;
        meta.active_seq = meta.active_seq.wrapping_add(1);
        refused.map_or(Ok(()), |err| Err(MmError::from(err)))
    }

    /// Convenience wrapper over [`Self::mprotect`] accepting raw Linux `PROT_*` bits.
    pub fn mprotect_abi(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
        prot_bits: u32,
    ) -> Result<(), MmError> {
        let prot = prot_from_abi(prot_bits)?;
        self.mprotect(thread, as_handle, addr, len, prot)
    }

    /// Linux `madvise(2)` over `[addr, align_up(addr + len))`. Every op returns `NotMapped`
    /// (`ENOMEM`) if the range has a hole, after doing its work on the mapped parts.
    /// `DontNeed` drops pages that refault correctly (anonymous, brk, `FileContent`) and
    /// leaves ELF and private-extent pages alone. `Free` is anonymous-only.
    /// `DontFork` / `DoFork` split boundary VMAs and toggle [`MappingFlags::DONTFORK`].
    pub fn madvise(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
        op: Madvise,
    ) -> Result<(), MmError> {
        if !addr.is_multiple_of(self.layout.page_size) {
            return Err(MmError::InvalidArgument);
        }
        if len == 0 {
            return Ok(());
        }
        let range = validate_user_range(&self.layout, addr, len)?;
        let start = range.start;
        let end = start + range.len;

        let slot = self.get_slot(as_handle)?;
        let mut map_w = self
            .mapping_lock
            .write(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;

        if matches!(op, Madvise::DontFork | Madvise::DoFork) {
            let dontfork = op == Madvise::DontFork;
            let covered: u64 = {
                let idx = slot
                    .vma_index
                    .try_read()
                    .expect("mapping_lock guarantees exclusivity");
                if idx.overlaps_immutable(start, end) {
                    return Err(MmError::InvalidArgument);
                }
                idx.entries()[idx.overlapping_range(start, end)]
                    .iter()
                    .map(|v| v.end.min(end) - v.start.max(start))
                    .sum()
            };
            if covered > 0 {
                self.split_vma_at_boundary(thread, as_handle, &mut map_w, &slot, start)?;
                self.split_vma_at_boundary(thread, as_handle, &mut map_w, &slot, end)?;
                let targets: Vec<VmaEntry> = {
                    let mut idx = slot
                        .vma_index
                        .try_write()
                        .expect("mapping_lock guarantees exclusivity");
                    idx.set_dontfork_in_range(start, end, dontfork)
                };
                for entry in targets {
                    *self.mapping_row.write(
                        &mut map_w,
                        &self.mapping_owner,
                        &self.mapping_table,
                        entry.handle,
                    ) = entry.to_row();
                }
                map_w.write(&self.mapping_meta).mapping_seq =
                    map_w.read(&self.mapping_meta).mapping_seq.wrapping_add(1);

                let mut active_w = self
                    .active_lock
                    .write(&self.as_table, as_handle)
                    .ok_or(MmError::InvalidAddressSpace)?;
                drop(map_w);
                {
                    let mut active = slot
                        .active
                        .try_write()
                        .expect("active_lock guarantees exclusivity");
                    let idx_range = active.split_boundaries(start, end);
                    for i in idx_range.clone() {
                        let run = &mut active.runs_mut()[i];
                        run.flags = if dontfork {
                            run.flags.union(MappingFlags::DONTFORK)
                        } else {
                            run.flags.without(MappingFlags::DONTFORK)
                        };
                    }
                    active.finish_bulk_update(idx_range);
                }
                active_w.write(&self.active_meta).active_seq =
                    active_w.read(&self.active_meta).active_seq.wrapping_add(1);
                drop(active_w);
            } else {
                drop(map_w);
            }
            if covered < end - start {
                return Err(MmError::NotMapped);
            }
            return Ok(());
        }
        let (covered, discard) = {
            let idx = slot
                .vma_index
                .try_read()
                .expect("mapping_lock guarantees exclusivity");
            let vmas = &idx.entries()[idx.overlapping_range(start, end)];
            if op != Madvise::Check && idx.overlaps_immutable(start, end) {
                return Err(MmError::InvalidArgument);
            }
            let anon = |k| matches!(k, MappingKind::Anonymous | MappingKind::Brk);
            if op == Madvise::Free && vmas.iter().any(|v| !anon(v.kind)) {
                return Err(MmError::InvalidArgument);
            }
            let covered: u64 = vmas
                .iter()
                .map(|v| v.end.min(end) - v.start.max(start))
                .sum();
            let discard: Vec<(u64, u64)> = vmas
                .iter()
                .filter(|v| op != Madvise::Check && (anon(v.kind) || v.kind == MappingKind::File))
                .map(|v| (v.start.max(start), v.end.min(end)))
                .collect();
            (covered, discard)
        };
        if !discard.is_empty() {
            let active_w = self
                .active_lock
                .write(&self.as_table, as_handle)
                .ok_or(MmError::InvalidAddressSpace)?;
            drop(map_w);
            let pinned_slices = slot
                .pinned
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .snapshot_slices();
            if pinned_slices.is_empty() {
                let released = self.unmap_active_ranges_locked(active_w, &slot, &discard)?;
                self.release_slices(released);
            } else {
                // Never discard or relocate pinned backing extents: zero pinned pages
                // in-place for MADV_DONTNEED and leave them untouched for MADV_FREE.
                let mut unpinned_discard: Vec<(u64, u64)> = Vec::new();
                let mut pinned_to_zero: Vec<ExtentSlice> = Vec::new();
                {
                    let active = slot
                        .active
                        .try_read()
                        .expect("active_lock guarantees exclusivity");
                    for &(s, e) in &discard {
                        let r = active.overlapping_range(s, e);
                        for &run in &active.runs()[r] {
                            let ov_start = run.start_va.max(s);
                            let ov_end = run.end_va().min(e);
                            if ov_start >= ov_end {
                                continue;
                            }
                            let rel = ((ov_start - run.start_va) / PAGE_SIZE_U64) as u32;
                            let cnt = ((ov_end - ov_start) / PAGE_SIZE_U64) as u32;
                            let clipped = ActiveRun::new_file(
                                ov_start,
                                run.slice.subrange(rel, cnt)?,
                                run.vma_prot,
                                run.installed_prot,
                                run.flags,
                                run.file_content,
                                if run.file_content.is_valid() {
                                    run.file_page + u64::from(rel)
                                } else {
                                    0
                                },
                                run.is_cow_private,
                            );
                            for (sub, is_pinned) in split_run_by_pinned(clipped, &pinned_slices) {
                                if is_pinned {
                                    if op == Madvise::DontNeed {
                                        pinned_to_zero.push(sub.slice);
                                    }
                                } else {
                                    unpinned_discard.push((sub.start_va, sub.end_va()));
                                }
                            }
                        }
                    }
                }
                for slice in pinned_to_zero {
                    for p in 0..slice.page_count {
                        let off = slice.byte_offset() + u64::from(p) * PAGE_SIZE_U64;
                        let _ = self.pool.copy_to_guest(slice.extent, off, &ZERO_PAGE);
                    }
                    let _ = self.pool.mark_slice_dirty(slice);
                }
                if !unpinned_discard.is_empty() {
                    let released =
                        self.unmap_active_ranges_locked(active_w, &slot, &unpinned_discard)?;
                    self.release_slices(released);
                } else {
                    drop(active_w);
                }
            }
        }
        if covered < end - start {
            return Err(MmError::NotMapped);
        }
        Ok(())
    }

    // =========================================================================
    // ELF segment loading, stack mapping, CoW extent mapping, and fork_cow
    // =========================================================================

    /// Map an initial ELF `PT_LOAD` segment at page-aligned `[start, align_up(start + mem_len))`,
    /// allocating zero-filled backing pages (covering BSS automatically), writing `init_bytes`
    /// starting at `init_offset` inside the segment, and optionally installing the platform
    /// mapping eagerly (`eager_map == true`).
    #[allow(clippy::too_many_arguments)]
    pub fn map_initial_segment(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        start: u64,
        mem_len: u64,
        prot: Prot,
        init_offset: usize,
        init_bytes: &[u8],
        eager_map: bool,
    ) -> Result<GuestRange, MmError> {
        self.map_initial_segment_with_origin(
            thread,
            as_handle,
            start,
            mem_len,
            prot,
            init_offset,
            init_bytes,
            eager_map,
            0,
            None,
        )
    }

    /// [`Self::map_initial_segment`] attaching `file_offset` and optional `/proc/<pid>/maps`
    /// [`VmaOrigin`] metadata.
    #[allow(clippy::too_many_arguments)]
    pub fn map_initial_segment_with_origin(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        start: u64,
        mem_len: u64,
        prot: Prot,
        init_offset: usize,
        init_bytes: &[u8],
        eager_map: bool,
        file_offset: u64,
        origin: Option<Arc<VmaOrigin>>,
    ) -> Result<GuestRange, MmError> {
        let range = validate_user_range(&self.layout, start, mem_len)?;
        let end = range.start + range.len;
        let end_init = init_offset
            .checked_add(init_bytes.len())
            .ok_or(MmError::InvalidArgument)?;
        if (end_init as u64) > range.len {
            return Err(MmError::InvalidArgument);
        }

        let page_count =
            u32::try_from(range.len / self.layout.page_size).map_err(|_| MmError::OutOfMemory)?;
        let slice = self.pool.alloc_extent(page_count)?;
        if !init_bytes.is_empty()
            && self
                .pool
                .copy_to_guest(slice.extent, init_offset as u64, init_bytes)
                .is_err()
        {
            let _ = self.pool.release_range(slice);
            return Err(MmError::InvalidArgument);
        }

        let slot = match self.get_slot(as_handle) {
            Ok(s) => s,
            Err(e) => {
                let _ = self.pool.release_range(slice);
                return Err(e);
            }
        };

        let flags = MappingFlags::PRIVATE;
        let mut map_w = match self.mapping_lock.write(&self.as_table, as_handle) {
            Some(g) => g,
            None => {
                let _ = self.pool.release_range(slice);
                return Err(MmError::InvalidAddressSpace);
            }
        };

        if slot
            .vma_index
            .try_read()
            .expect("mapping_lock guarantees exclusivity")
            .overlaps_any(start, end)
        {
            drop(map_w);
            let _ = self.pool.release_range(slice);
            return Err(MmError::Exists);
        }

        if let Err(e) = self.insert_vma_locked(
            thread,
            &mut map_w,
            &slot,
            start,
            end,
            prot,
            MappingKind::ElfLoad,
            flags,
            file_offset,
            origin,
        ) {
            drop(map_w);
            let _ = self.pool.release_range(slice);
            return Err(e);
        }
        map_w.write(&self.mapping_meta).mapping_seq =
            map_w.read(&self.mapping_meta).mapping_seq.wrapping_add(1);

        let mut active_w = self
            .active_lock
            .write(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;
        drop(map_w);

        let installed_prot = if eager_map && prot != Prot::NONE {
            let run = self.pool.extent_run(slice)?;
            if prot.write() {
                let _ = self.pool.mark_slice_dirty(slice);
            }
            if let Err(e) = self
                .platform
                .map_extent(slot.platform_space, range, run, prot)
            {
                drop(active_w);
                let _ = self.munmap(thread, as_handle, start, range.len);
                let _ = self.pool.release_range(slice);
                return Err(MmError::from(e));
            }
            Some(prot)
        } else {
            None
        };

        let (backed, installed) = {
            let mut active = slot
                .active
                .try_write()
                .expect("active_lock guarantees exclusivity");
            active.insert(ActiveRun::new(start, slice, prot, installed_prot, flags));
            (active.backed_pages(), active.installed_pages())
        };
        let meta = active_w.write(&self.active_meta);
        meta.backed_pages = backed;
        meta.installed_pages = installed;
        meta.active_seq = meta.active_seq.wrapping_add(1);
        Ok(range)
    }

    /// Map an anonymous read+write stack `[stack_top - align_up(size), stack_top)`.
    pub fn map_stack(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        stack_top: u64,
        size: u64,
    ) -> Result<GuestRange, MmError> {
        let aligned_len = validate_and_align_len(&self.layout, size)?;
        if !stack_top.is_multiple_of(self.layout.page_size) {
            return Err(MmError::InvalidArgument);
        }
        let start = stack_top
            .checked_sub(aligned_len)
            .ok_or(MmError::RuleH2Violation)?;
        let range = validate_user_range(&self.layout, start, aligned_len)?;
        let _ = self.mmap_anonymous_with_origin(
            thread,
            as_handle,
            range.start,
            range.len,
            Prot::READ.union(Prot::WRITE),
            MAP_PRIVATE | MAP_ANONYMOUS | MAP_STACK | MAP_FIXED_NOREPLACE,
            Some(VmaOrigin::stack()),
        )?;
        Ok(range)
    }

    /// Map an existing [`ExtentSlice`] as a private copy-on-write VMA at `start`,
    /// incrementing its reference count via `ExtentPool::share_range` so the caller
    /// retains its own reference (`refcount >= 2`, i.e., shared CoW state).
    ///
    /// The mapping starts with `installed_prot = None` so the first guest fault
    /// resolves through `handle_fault` (mapping `Prot::READ` on read/`Access::UNKNOWN`,
    /// then breaking CoW on write/`Access::UNKNOWN`).
    pub fn map_cow_extent(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        start: u64,
        slice: ExtentSlice,
        prot: Prot,
    ) -> Result<GuestRange, MmError> {
        if slice.page_count == 0 {
            return Err(MmError::InvalidArgument);
        }
        let range = validate_user_range(&self.layout, start, slice.byte_len())?;
        let end = range.start + range.len;
        let slot = self.get_slot(as_handle)?;

        let shared_slice = self.pool.share_range(slice)?;
        let flags = MappingFlags::PRIVATE;

        let mut map_w = match self.mapping_lock.write(&self.as_table, as_handle) {
            Some(g) => g,
            None => {
                let _ = self.pool.release_range(shared_slice);
                return Err(MmError::InvalidAddressSpace);
            }
        };

        if slot
            .vma_index
            .try_read()
            .expect("mapping_lock guarantees exclusivity")
            .overlaps_any(start, end)
        {
            drop(map_w);
            let _ = self.pool.release_range(shared_slice);
            return Err(MmError::Exists);
        }

        if let Err(e) = self.insert_vma_locked(
            thread,
            &mut map_w,
            &slot,
            start,
            end,
            prot,
            MappingKind::PrivateExtent,
            flags,
            0,
            None,
        ) {
            drop(map_w);
            let _ = self.pool.release_range(shared_slice);
            return Err(e);
        }
        map_w.write(&self.mapping_meta).mapping_seq =
            map_w.read(&self.mapping_meta).mapping_seq.wrapping_add(1);

        let mut active_w = self
            .active_lock
            .write(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;
        drop(map_w);

        let (backed, installed) = {
            let mut active = slot
                .active
                .try_write()
                .expect("active_lock guarantees exclusivity");
            active.insert(ActiveRun::new(start, shared_slice, prot, None, flags));
            (active.backed_pages(), active.installed_pages())
        };
        let meta = active_w.write(&self.active_meta);
        meta.backed_pages = backed;
        meta.installed_pages = installed;
        meta.active_seq = meta.active_seq.wrapping_add(1);
        Ok(range)
    }

    /// Back the unbacked range at `start` inside one anonymous `MAP_SHARED` VMA with
    /// `slice`, taking a new reference via `ExtentPool::share_range`. Every address space
    /// given the same slice shares those pages, as after `fork_cow`.
    pub fn map_shared_anon_slice(
        &self,
        as_handle: Handle<AddressSpace>,
        start: u64,
        slice: ExtentSlice,
    ) -> Result<(), MmError> {
        if slice.page_count == 0 || !start.is_multiple_of(PAGE_SIZE_U64) {
            return Err(MmError::InvalidArgument);
        }
        let end = start
            .checked_add(slice.byte_len())
            .ok_or(MmError::InvalidArgument)?;
        let slot = self.get_slot(as_handle)?;
        let map_r = self
            .mapping_lock
            .read(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;
        let vma = slot
            .vma_index
            .try_read()
            .expect("mapping_lock guarantees reader safety")
            .lookup(start)
            .ok_or(MmError::NotMapped)?;
        if vma.is_file_backed()
            || !vma.flags.is_anonymous()
            || !vma.flags.is_shared()
            || vma.end < end
        {
            return Err(MmError::InvalidArgument);
        }
        let mut active_w = self
            .active_lock
            .write(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;
        drop(map_r);
        let (backed, installed) = {
            let mut active = slot
                .active
                .try_write()
                .expect("active_lock guarantees exclusivity");
            if !active.overlapping_range(start, end).is_empty() {
                return Err(MmError::Exists);
            }
            let shared_slice = self.pool.share_range(slice)?;
            active.insert(ActiveRun::new(
                start,
                shared_slice,
                vma.prot,
                None,
                vma.flags,
            ));
            (active.backed_pages(), active.installed_pages())
        };
        let meta = active_w.write(&self.active_meta);
        meta.backed_pages = backed;
        meta.installed_pages = installed;
        meta.active_seq = meta.active_seq.wrapping_add(1);
        Ok(())
    }

    /// Fork `parent` into a new copy-on-write child [`AddressSpace`].
    ///
    /// Lock ordering and concurrency invariant:
    /// 1. Reads parent's VMAs under `AddressSpaceMapping` (shared, Level 40).
    /// 2. Acquires parent's `AddressSpaceActive` **exclusive** (Level 100) so NO
    ///    concurrent resident `copy_in`/`copy_out`/`zero_user` (which holds
    ///    `AddressSpaceActive` shared) can interleave mid-copy.
    /// 3. Releases parent's `AddressSpaceMapping` BEFORE calling `Platform::protect`.
    /// 4. Materializes any unbacked `MAP_SHARED` ranges, increments `ExtentPool` range
    ///    refcounts for every user `ActiveRun`, and write-protects every installed
    ///    writable `MAP_PRIVATE` run in `parent` via `Platform::protect`.
    /// 5. Populates the child `AddressSpace` with cloned VMAs and shared `ActiveRun`s
    ///    (uninstalled so child pages fault in lazily).
    pub fn fork_cow(
        &self,
        thread: &RegisteredThread,
        parent: Handle<AddressSpace>,
    ) -> Result<Handle<AddressSpace>, MmError> {
        self.fork_cow_with_hints(thread, parent, ForkHints::default())
    }

    /// Like [`Self::fork_cow`], with optional [`ForkHints`] to eagerly duplicate
    /// the active stack page and install bounded read-only mappings in the child
    /// so `fork` + `execve` avoids predictable post-fork page faults.
    pub fn fork_cow_with_hints(
        &self,
        thread: &RegisteredThread,
        parent: Handle<AddressSpace>,
        hints: ForkHints,
    ) -> Result<Handle<AddressSpace>, MmError> {
        let parent_slot = self.get_slot(parent)?;
        self.platform_agrees(&parent_slot)?;

        // Create the child AddressSpace (with its own trampoline) BEFORE touching parent
        // so an OOM leaves parent completely undisturbed.
        let child = self.create_address_space(thread)?;
        let child_slot = self.get_slot(child)?;

        // Step 1: Read parent VMA metadata, then acquire parent AddressSpaceActive exclusive
        // BEFORE releasing parent AddressSpaceMapping.
        let (parent_meta_snap, user_vmas, shared_vmas, mut parent_active_w) = {
            let parent_map_r = match self.mapping_lock.read(&self.as_table, parent) {
                Some(g) => g,
                None => {
                    let _ = self.destroy_address_space(thread, child);
                    return Err(MmError::InvalidAddressSpace);
                }
            };
            let meta = *parent_map_r.read(&self.mapping_meta);
            let mut user_vmas: Vec<(VmaEntry, Option<Arc<VmaOrigin>>)> = Vec::new();
            let mut shared_vmas = Vec::new();
            {
                let idx = parent_slot
                    .vma_index
                    .try_read()
                    .expect("mapping_lock guarantees reader safety");
                // Device mappings and `MADV_DONTFORK` VMAs are not inherited: the child has a hole.
                for (e, origin) in idx.entries_with_origins() {
                    if !e.flags.is_immutable()
                        && e.kind != MappingKind::Device
                        && !e.flags.is_dontfork()
                    {
                        user_vmas.push((e, origin.cloned()));
                        // Only anonymous MAP_SHARED VMAs need eager zero-frame materialization;
                        // file-backed MAP_SHARED VMAs share backing directly through FileContent.
                        if e.flags.is_shared() && !e.is_file_backed() {
                            shared_vmas.push(e);
                        }
                    }
                }
            }
            let active_w = match self.active_lock.write(&self.as_table, parent) {
                Some(g) => g,
                None => {
                    drop(parent_map_r);
                    let _ = self.destroy_address_space(thread, child);
                    return Err(MmError::InvalidAddressSpace);
                }
            };
            drop(parent_map_r);
            (meta, user_vmas, shared_vmas, active_w)
        };

        // Step 2: Under parent AddressSpaceActive EXCLUSIVE (AddressSpaceMapping already released):
        // 2a. Materialize any unbacked MAP_SHARED demand-zero gaps so parent and child share the same frames.
        for svma in &shared_vmas {
            let gaps = {
                let active = parent_slot
                    .active
                    .try_read()
                    .expect("active_lock guarantees exclusivity");
                active.unbacked_gaps(svma.start, svma.end)
            };
            for (gap_va, page_count) in gaps {
                let slice = match self.pool.alloc_extent(page_count) {
                    Ok(s) => s,
                    Err(e) => {
                        drop(parent_active_w);
                        let _ = self.destroy_address_space(thread, child);
                        return Err(MmError::from(e));
                    }
                };
                let mut active = parent_slot
                    .active
                    .try_write()
                    .expect("active_lock guarantees exclusivity");
                active.insert(ActiveRun::new(gap_va, slice, svma.prot, None, svma.flags));
            }
        }

        // 2b. Collect non-immutable, fork-inheritable parent runs to share and writable private
        // runs to write-protect.
        let parent_user_runs: Vec<ActiveRun> = {
            let active = parent_slot
                .active
                .try_read()
                .expect("active_lock guarantees exclusivity");
            active
                .runs()
                .iter()
                .copied()
                .filter(|r| !r.flags.is_immutable() && !r.flags.is_dontfork())
                .collect()
        };

        let mut child_runs: Vec<ActiveRun> = Vec::with_capacity(parent_user_runs.len());
        let mut protect_ops: Vec<(GuestRange, Prot)> = Vec::new();
        // Capture per-FileContent `truncate_shrink_seq` atomically while holding `parent_active_w`
        // (zero extra locks!) so Step 3 detects any `truncate(shrink)` + `truncate(regrow)` ABA
        // window that occurs after `parent_active_w` drops.
        let mut sampled_trunc_seqs: BTreeMap<Handle<FileContent>, u64> = BTreeMap::new();
        let pinned_slices = parent_slot
            .pinned
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot_slices();

        // On remote-stub backends (`systrap`, `ptrace`, where `native_dirty_tracking`
        // is false), every `Platform::map_extent` / `Platform::protect` is an IPC or
        // injected syscall to the stub process; eager fork prefaulting regressed
        // `ptrace` on `process_churn` by +5.8%..+7.0% and did not improve `systrap`.
        // Gate eager fork prefaulting strictly on in-process page-table backends (KVM).
        let do_prefault = hints.prefault_child && self.platform.caps().native_dirty_tracking;
        let sp_page = if do_prefault && hints.sp != 0 {
            Some(align_down(
                hints.sp.saturating_sub(8),
                self.layout.page_size,
            ))
        } else {
            None
        };
        let mut did_eager_sp_copy = false;

        for run in &parent_user_runs {
            // File-backed MAP_SHARED runs and clean (unmodified) MAP_PRIVATE file runs are
            // faulted lazily by the child directly from `FileContent`; only anonymous runs
            // and already-CoW-broken `MAP_PRIVATE` file runs are shared via `ActiveState`.
            if run.file_content.is_valid() && !run.is_cow_private {
                continue;
            }
            if run.file_content.is_valid()
                && !sampled_trunc_seqs.contains_key(&run.file_content)
                && let Some(cell) = self
                    .fc_trunc_seq
                    .get_guarded(&self.fc_table, run.file_content)
            {
                sampled_trunc_seqs.insert(run.file_content, cell.load(Ordering::Acquire));
            }
            let eager_sp_in_run = sp_page.filter(|&va| {
                !run.file_content.is_valid()
                    && run.flags.is_private()
                    && run.vma_prot.write()
                    && va >= run.start_va
                    && va < run.end_va()
            });
            if run.flags.is_private() && (!pinned_slices.is_empty() || eager_sp_in_run.is_some()) {
                // Any MAP_PRIVATE subrange overlapping an active pin (or the hinted
                // active stack page) is eagerly copied for the child and NEVER
                // write-protected or shared on parent!
                let base_pieces = if !pinned_slices.is_empty() {
                    split_run_by_pinned(*run, &pinned_slices)
                } else {
                    vec![(*run, false)]
                };
                let mut pieces: Vec<(ActiveRun, bool)> = Vec::with_capacity(base_pieces.len() + 2);
                for (sub, is_pinned) in base_pieces {
                    if !is_pinned
                        && let Some(va) = eager_sp_in_run
                        && va >= sub.start_va
                        && va < sub.end_va()
                    {
                        did_eager_sp_copy = true;
                        let rel = ((va - sub.start_va) / PAGE_SIZE_U64) as u32;
                        let mut cur = sub;
                        if rel > 0 {
                            let (left, right) = cur.split_at_page(rel);
                            pieces.push((left, false));
                            cur = right;
                        }
                        if cur.page_count > 1 {
                            let (mid, right) = cur.split_at_page(1);
                            pieces.push((mid, true));
                            pieces.push((right, false));
                        } else {
                            pieces.push((cur, true));
                        }
                    } else {
                        pieces.push((sub, is_pinned));
                    }
                }
                for (sub, eager_copy) in pieces {
                    let child_slice = if eager_copy {
                        self.pool.duplicate_slice(sub.slice)
                    } else {
                        self.pool.share_range(sub.slice)
                    };
                    match child_slice {
                        Ok(slice) => {
                            child_runs.push(ActiveRun::new_file(
                                sub.start_va,
                                slice,
                                sub.vma_prot,
                                None,
                                sub.flags,
                                sub.file_content,
                                sub.file_page,
                                sub.is_cow_private,
                            ));
                            if !eager_copy
                                && let Some(cur_prot) = sub.installed_prot
                                && cur_prot.write()
                            {
                                let ro_prot = Prot(cur_prot.0 & !Prot::WRITE.0);
                                protect_ops.push((sub.guest_range(), ro_prot));
                            }
                        }
                        Err(e) => {
                            drop(parent_active_w);
                            for cr in child_runs {
                                let _ = self.pool.release_range(cr.slice);
                            }
                            let _ = self.destroy_address_space(thread, child);
                            return Err(MmError::from(e));
                        }
                    }
                }
            } else {
                match self.pool.share_range(run.slice) {
                    Ok(shared_slice) => {
                        child_runs.push(ActiveRun::new_file(
                            run.start_va,
                            shared_slice,
                            run.vma_prot,
                            None,
                            run.flags,
                            run.file_content,
                            run.file_page,
                            run.is_cow_private,
                        ));
                        if run.flags.is_private()
                            && let Some(cur_prot) = run.installed_prot
                            && cur_prot.write()
                        {
                            let ro_prot = Prot(cur_prot.0 & !Prot::WRITE.0);
                            protect_ops.push((run.guest_range(), ro_prot));
                        }
                    }
                    Err(e) => {
                        drop(parent_active_w);
                        for cr in child_runs {
                            let _ = self.pool.release_range(cr.slice);
                        }
                        let _ = self.destroy_address_space(thread, child);
                        return Err(MmError::from(e));
                    }
                }
            }
        }

        // 2c. Downgrade installed writable private pages on parent BEFORE releasing parent_active_w.
        for &(guest_range, ro_prot) in &protect_ops {
            if let Err(e) = self
                .platform
                .protect(parent_slot.platform_space, guest_range, ro_prot)
            {
                drop(parent_active_w);
                for cr in child_runs {
                    let _ = self.pool.release_range(cr.slice);
                }
                let _ = self.destroy_address_space(thread, child);
                return Err(MmError::from(e));
            }
        }

        // 2d. Commit downgraded installed_prot on parent ActiveState.
        let (p_backed, p_installed) = {
            let mut active = parent_slot
                .active
                .try_write()
                .expect("active_lock guarantees exclusivity");
            if pinned_slices.is_empty() && !did_eager_sp_copy {
                let total = active.runs().len();
                for run in active.runs_mut() {
                    if !run.flags.is_immutable()
                        && !run.flags.is_dontfork()
                        && run.flags.is_private()
                        && (!run.file_content.is_valid() || run.is_cow_private)
                        && let Some(cur_prot) = run.installed_prot
                        && cur_prot.write()
                    {
                        run.installed_prot = Some(Prot(cur_prot.0 & !Prot::WRITE.0));
                    }
                }
                active.finish_bulk_update(0..total);
            } else {
                for &(guest_range, ro_prot) in &protect_ops {
                    let idx_range = active
                        .split_boundaries(guest_range.start, guest_range.start + guest_range.len);
                    for i in idx_range {
                        active.runs_mut()[i].installed_prot = Some(ro_prot);
                    }
                }
                let total = active.runs().len();
                active.finish_bulk_update(0..total);
            }
            (active.backed_pages(), active.installed_pages())
        };
        {
            let pmeta = parent_active_w.write(&self.active_meta);
            pmeta.backed_pages = p_backed;
            pmeta.installed_pages = p_installed;
            pmeta.active_seq = pmeta.active_seq.wrapping_add(1);
        }
        drop(parent_active_w);

        // Step 3: Populate child's VMAs, FileContent rmap entries, and ActiveState
        // (no parent locks held!).
        let mut discarded_slices: Vec<ExtentSlice> = Vec::new();
        {
            let mut child_map_w = match self.mapping_lock.write(&self.as_table, child) {
                Some(g) => g,
                None => {
                    for cr in child_runs {
                        let _ = self.pool.release_range(cr.slice);
                    }
                    return Err(MmError::InvalidAddressSpace);
                }
            };
            {
                let cmeta = child_map_w.write(&self.mapping_meta);
                cmeta.brk_start = parent_meta_snap.brk_start;
                cmeta.brk_current = parent_meta_snap.brk_current;
                cmeta.brk_mapped_end = parent_meta_snap.brk_mapped_end;
                cmeta.mmap_cursor = parent_meta_snap.mmap_cursor;
            }

            let mut file_vmas_inserted: Vec<VmaEntry> = Vec::new();
            for (e, origin) in user_vmas {
                let inserted = if e.is_file_backed() {
                    self.insert_file_vma_locked(
                        thread,
                        &mut child_map_w,
                        &child_slot,
                        e.start,
                        e.end,
                        e.prot,
                        e.flags,
                        e.file_content,
                        e.file_offset,
                        origin,
                    )
                } else {
                    self.insert_vma_locked(
                        thread,
                        &mut child_map_w,
                        &child_slot,
                        e.start,
                        e.end,
                        e.prot,
                        e.kind,
                        e.flags,
                        e.file_offset,
                        origin,
                    )
                };
                match inserted {
                    Ok(child_vma_h) => {
                        if e.is_file_backed() {
                            file_vmas_inserted.push(VmaEntry::new_file(
                                e.start,
                                e.end,
                                child_vma_h,
                                e.prot,
                                e.kind,
                                e.flags,
                                e.file_content,
                                e.file_offset,
                            ));
                        }
                    }
                    Err(err) => {
                        drop(child_map_w);
                        for cr in child_runs {
                            let _ = self.pool.release_range(cr.slice);
                        }
                        let _ = self.destroy_address_space(thread, child);
                        return Err(err);
                    }
                }
            }
            child_map_w.write(&self.mapping_meta).mapping_seq = child_map_w
                .read(&self.mapping_meta)
                .mapping_seq
                .wrapping_add(1);

            // Partition child runs: file-backed CoW-broken runs vs non-file runs.
            let mut non_file_runs = Vec::with_capacity(child_runs.len());
            let mut file_cow_runs = Vec::new();
            for cr in child_runs {
                if cr.file_content.is_valid() {
                    file_cow_runs.push(cr);
                } else {
                    non_file_runs.push(cr);
                }
            }

            // Register every cloned file VMA in its FileContent's rmap under
            // `child.AddressSpaceMapping (40)` -> `FileContent (50)`.
            // For any VMA carrying inherited CoW-broken private runs, ALSO install
            // the in-bounds runs under `40 -> 50 -> child.AddressSpaceActive (100)`
            // (zero Platform calls!) so a concurrent `truncate_file` cannot race past them.
            for fvma in file_vmas_inserted {
                // Match `file_cow_runs` by VA overlap and split any coalesced run straddling
                // `mprotect`-split VMA boundaries so no CoW-broken pages are ever dropped.
                let matching: Vec<ActiveRun> = {
                    let mut matched = Vec::new();
                    let mut rest = Vec::with_capacity(file_cow_runs.len());
                    for cr in file_cow_runs {
                        if cr.file_content == fvma.file_content
                            && cr.end_va() > fvma.start
                            && cr.start_va < fvma.end
                        {
                            let mut cur = cr;
                            if cur.start_va < fvma.start {
                                let rel = ((fvma.start - cur.start_va) / PAGE_SIZE_U64) as u32;
                                let (left, right) = cur.split_at_page(rel);
                                rest.push(left);
                                cur = right;
                            }
                            if cur.end_va() > fvma.end {
                                let rel = ((fvma.end - cur.start_va) / PAGE_SIZE_U64) as u32;
                                let (mid, right) = cur.split_at_page(rel);
                                matched.push(mid);
                                rest.push(right);
                            } else {
                                matched.push(cur);
                            }
                        } else {
                            rest.push(cr);
                        }
                    }
                    file_cow_runs = rest;
                    matched
                };

                let Ok(fc_slot) = self.get_fc_slot(fvma.file_content) else {
                    for cr in matching {
                        discarded_slices.push(cr.slice);
                    }
                    self.remove_single_vma_locked(
                        thread,
                        &mut child_map_w,
                        &child_slot,
                        fvma.handle,
                    );
                    continue;
                };
                let Some(mut fc_w) = self.fc_lock.write(&self.fc_table, fvma.file_content) else {
                    for cr in matching {
                        discarded_slices.push(cr.slice);
                    }
                    self.remove_single_vma_locked(
                        thread,
                        &mut child_map_w,
                        &child_slot,
                        fvma.handle,
                    );
                    continue;
                };

                let maybe_valid_pages = {
                    let mut fc_state = fc_slot
                        .state
                        .try_write()
                        .expect("fc_lock guarantees exclusivity");
                    if fc_state.destroyed {
                        None
                    } else {
                        fc_state.rmap.insert(RmapEntry::new(
                            child,
                            fvma.handle,
                            fvma.start,
                            fvma.len(),
                            fvma.file_offset,
                            fvma.flags.is_shared(),
                        ));
                        let min_valid = sampled_trunc_seqs
                            .get(&fvma.file_content)
                            .map_or(0, |&seq| fc_state.min_valid_pages_since(seq));
                        Some((min_valid, fc_state.rmap.len()))
                    }
                };
                let Some((valid_pages, rmap_len)) = maybe_valid_pages else {
                    drop(fc_w);
                    for cr in matching {
                        discarded_slices.push(cr.slice);
                    }
                    self.remove_single_vma_locked(
                        thread,
                        &mut child_map_w,
                        &child_slot,
                        fvma.handle,
                    );
                    continue;
                };
                fc_w.write(&self.fc_meta).rmap_count = rmap_len as u32;

                if !matching.is_empty() {
                    let mut child_active_w = self
                        .active_lock
                        .write(&self.as_table, child)
                        .ok_or(MmError::InvalidAddressSpace)?;
                    let (c_backed, c_installed) = {
                        let mut active = child_slot
                            .active
                            .try_write()
                            .expect("active_lock guarantees exclusivity");
                        for cr in matching {
                            let run_file_start = fvma.file_offset_at(cr.start_va) / PAGE_SIZE_U64;
                            debug_assert_eq!(run_file_start, cr.file_page);
                            let run_file_end = run_file_start + (cr.page_count as u64);
                            if run_file_start >= valid_pages {
                                discarded_slices.push(cr.slice);
                            } else if run_file_end <= valid_pages {
                                active.insert(cr);
                            } else {
                                let keep = (valid_pages - run_file_start) as u32;
                                let (kept_run, dropped_run) = cr.split_at_page(keep);
                                active.insert(kept_run);
                                discarded_slices.push(dropped_run.slice);
                            }
                        }
                        (active.backed_pages(), active.installed_pages())
                    };
                    self.bump_active_meta(&mut child_active_w, c_backed, c_installed);
                    drop(child_active_w);
                }
                drop(fc_w);
            }

            // Release any unmatched leftover file_cow_runs defensively.
            for cr in file_cow_runs {
                discarded_slices.push(cr.slice);
            }

            let mut child_active_w = self
                .active_lock
                .write(&self.as_table, child)
                .ok_or(MmError::InvalidAddressSpace)?;
            drop(child_map_w);

            if !non_file_runs.is_empty() {
                let (c_backed, c_installed) = {
                    let mut active = child_slot
                        .active
                        .try_write()
                        .expect("active_lock guarantees exclusivity");
                    for cr in non_file_runs {
                        active.insert(cr);
                    }
                    (active.backed_pages(), active.installed_pages())
                };
                self.bump_active_meta(&mut child_active_w, c_backed, c_installed);
            }
        }
        self.release_slices(discarded_slices);

        if do_prefault {
            self.prefault_forked_child(child, hints.ip, sp_page);
        }

        Ok(child)
    }

    /// Best-effort bounded prefault of a freshly forked child address space.
    ///
    /// Installs:
    /// 1. Backed anonymous and CoW-private runs (all of them if within
    ///    `FORK_PREFAULT_MAX_RUNS` / `FORK_PREFAULT_MAX_ANON_PAGES`, otherwise
    ///    only the run containing `sp_page`), mapping shared private runs
    ///    read-only and unshared private runs (such as the eagerly copied stack
    ///    page) with their full VMA protection.
    /// 2. Already-resident file-backed VMAs (prioritizing the VMA containing
    ///    `ip`), capped at `FORK_PREFAULT_MAX_FILE_PAGES`, read-only for
    ///    `MAP_PRIVATE`.
    fn prefault_forked_child(&self, child: Handle<AddressSpace>, ip: u64, sp_page: Option<u64>) {
        debug_assert_eq!(
            held_lock_count(),
            0,
            "prefault_forked_child must be invoked with zero kernel locks held"
        );
        let Ok(child_slot) = self.get_slot(child) else {
            return;
        };

        // 1. Install backed anonymous & CoW-private ActiveRuns under AddressSpaceActive (write).
        // Caller guarantees `native_dirty_tracking == true` (in-process page tables).
        if let Some(mut active_w) = self.active_lock.write(&self.as_table, child) {
            let candidates: Vec<ActiveRun> = {
                let active = child_slot
                    .active
                    .try_read()
                    .expect("active_lock guarantees exclusivity");
                let install_all = {
                    let mut count = 0usize;
                    let mut pages = 0u64;
                    for r in active.runs() {
                        if !r.flags.is_immutable() && r.installed_prot.is_none() {
                            count += 1;
                            pages += u64::from(r.page_count);
                        }
                    }
                    count <= FORK_PREFAULT_MAX_RUNS && pages <= FORK_PREFAULT_MAX_ANON_PAGES
                };
                active
                    .runs()
                    .iter()
                    .copied()
                    .filter(|r| {
                        if r.flags.is_immutable() || r.installed_prot.is_some() {
                            return false;
                        }
                        if install_all {
                            true
                        } else {
                            sp_page.is_some_and(|va| va >= r.start_va && va < r.end_va())
                        }
                    })
                    .collect()
            };

            let mut installed_updates: Vec<(u64, u64, Prot)> = Vec::with_capacity(candidates.len());
            for run in candidates {
                if run.vma_prot == Prot::NONE {
                    continue;
                }
                let target_prot = if run.flags.is_private() && run.vma_prot.write() {
                    if !run.file_content.is_valid()
                        && !self.is_slice_externally_shared(&child_slot, run.slice)
                    {
                        run.vma_prot
                    } else {
                        Prot(run.vma_prot.0 & !Prot::WRITE.0)
                    }
                } else {
                    run.vma_prot
                };
                if target_prot == Prot::NONE {
                    continue;
                }
                let Ok(extent_run) = self.pool.extent_run(run.slice) else {
                    break;
                };
                if target_prot.write() {
                    let _ = self.pool.mark_slice_dirty(run.slice);
                }
                if self
                    .platform
                    .map_extent(
                        child_slot.platform_space,
                        run.guest_range(),
                        extent_run,
                        target_prot,
                    )
                    .is_err()
                {
                    break;
                }
                installed_updates.push((run.start_va, run.end_va(), target_prot));
            }

            if !installed_updates.is_empty() {
                let (c_backed, c_installed) = {
                    let mut active = child_slot
                        .active
                        .try_write()
                        .expect("active_lock guarantees exclusivity");
                    for (start, end, prot) in installed_updates {
                        let idx_range = active.split_boundaries(start, end);
                        for i in idx_range {
                            active.runs_mut()[i].installed_prot = Some(prot);
                        }
                    }
                    let total = active.runs().len();
                    active.finish_bulk_update(0..total);
                    (active.backed_pages(), active.installed_pages())
                };
                self.bump_active_meta(&mut active_w, c_backed, c_installed);
            }
        }

        // 2. Prefault already-resident file-backed VMAs (prioritizing `ip`),
        // capped at `FORK_PREFAULT_MAX_FILE_PAGES`.
        let mut file_ranges: Vec<(u64, u64, bool)> = Vec::new();
        if let Some(map_r) = self.mapping_lock.read(&self.as_table, child) {
            let idx = child_slot
                .vma_index
                .try_read()
                .expect("mapping_lock guarantees reader safety");
            for e in idx.entries() {
                if !e.is_file_backed() || e.prot == Prot::NONE {
                    continue;
                }
                let ro_prot = Prot(e.prot.0 & !Prot::WRITE.0);
                if e.flags.is_private() && ro_prot == Prot::NONE {
                    continue;
                }
                let contains_ip = ip != 0 && ip >= e.start && ip < e.end;
                file_ranges.push((e.start, e.len(), contains_ip));
            }
            drop(map_r);
        }
        // Put the VMA containing `ip` first so even huge processes prefault their hot code.
        file_ranges.sort_by_key(|&(_, _, has_ip)| !has_ip);

        let page = self.layout.page_size;
        let mut remaining_pages = FORK_PREFAULT_MAX_FILE_PAGES;
        for (start, len, contains_ip) in file_ranges {
            if remaining_pages == 0 {
                break;
            }
            let vma_pages = len / page;
            let (pf_start, pf_len) = if vma_pages <= remaining_pages {
                (start, len)
            } else if contains_ip {
                let win_pages = u64::from(self.file_fault_around_pages).min(remaining_pages);
                let win_bytes = win_pages * page;
                let ip_page = align_down(ip, page);
                let lo = (ip_page - (ip_page % win_bytes)).max(start);
                let hi = lo.saturating_add(win_bytes).min(start + len);
                if hi <= lo {
                    continue;
                }
                (lo, hi - lo)
            } else {
                continue;
            };
            match self.prefault_file_range(child, pf_start, pf_len) {
                Ok(installed) => {
                    remaining_pages = remaining_pages.saturating_sub(installed.max(1));
                }
                Err(_) => break,
            }
        }
    }

    // =========================================================================
    // Page-fault resolution (including imprecise Access::UNKNOWN from ptrace)
    // =========================================================================

    /// Resolve a guest page fault `Exit::Fault { addr, access }`.
    ///
    /// Lock ordering:
    /// 1. Acquires `AddressSpaceMapping` (shared, Level 40) to locate the VMA and
    ///    validate `access` against `vma.prot`.
    /// 2. Acquires `AddressSpaceActive` (exclusive, Level 100) while holding
    ///    `AddressSpaceMapping`.
    /// 3. **Releases `AddressSpaceMapping` BEFORE calling `Platform::map` /
    ///    `Platform::protect`!**
    /// 4. Disambiguates imprecise `Access::UNKNOWN` faults (from `ptrace`) using
    ///    each page's currently installed `Prot`:
    ///    - Unmapped shared writable private page -> maps `Prot::READ` (or `READ|EXEC`),
    ///      never breaking sharing on a read!
    ///    - Already mapped readable without `WRITE` on a writable VMA -> infers a write
    ///      fault, breaks CoW into a private extent (leaving the original shared extent
    ///      untouched), upgrades to full `vma.prot`, and releases the old reference after
    ///      dropping locks.
    ///    - Already mapped with full `vma.prot` (or violating `vma.prot`) -> returns
    ///      `Err(FaultError::SigSegv { code: SEGV_ACCERR, addr })`.
    pub fn handle_fault(
        &self,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        access: Access,
    ) -> Result<FaultResolution, FaultError> {
        let slot = self
            .get_slot(as_handle)
            .map_err(|_| FaultError::InvalidAddressSpace)?;
        if let Some(err) = self.platform.refusal(slot.platform_space) {
            return Err(FaultError::Platform(err));
        }
        let page_va = align_down(addr, self.layout.page_size);
        let page_range = GuestRange::new(page_va, self.layout.page_size);

        // Step 1: Acquire AddressSpaceMapping (read, Level 40), look up VMA and validate permissions.
        let (vma, mut active_w) = {
            let map_r = self
                .mapping_lock
                .read(&self.as_table, as_handle)
                .ok_or(FaultError::InvalidAddressSpace)?;
            let Some(vma) = slot
                .vma_index
                .try_read()
                .expect("mapping_lock guarantees reader safety")
                .lookup(addr)
            else {
                return Err(FaultError::map_error(addr));
            };

            if vma.prot == Prot::NONE {
                return Err(FaultError::access_error(addr));
            }
            if access == Access::READ && !prot_allows_read(vma.prot) {
                return Err(FaultError::access_error(addr));
            }
            if access == Access::WRITE && !vma.prot.write() {
                return Err(FaultError::access_error(addr));
            }
            if access == Access::EXEC && !vma.prot.exec() {
                return Err(FaultError::access_error(addr));
            }

            if vma.is_file_backed() {
                return self.handle_file_fault(as_handle, &slot, addr, page_va, access, map_r, vma);
            }
            // Installed whole at mmap: a fault there is the device backing nothing (or a
            // warden copy, which never reads device memory as guest RAM).
            if vma.kind == MappingKind::Device {
                // An imprecise fault on a read-only device page is taken to be a write, so a
                // driver-side bus error there reaches the guest as SIGSEGV, not Linux's SIGBUS,
                // until the backend reports the host signal (asked of the platform on #365).
                if access.is_imprecise() && !vma.prot.write() {
                    return Err(FaultError::access_error(addr));
                }
                return Err(FaultError::bus_error(addr));
            }

            // Step 2: Acquire AddressSpaceActive (exclusive, Level 100) strictly AFTER Level 40.
            let active_w = self
                .active_lock
                .write(&self.as_table, as_handle)
                .ok_or(FaultError::InvalidAddressSpace)?;

            // Step 3: Release AddressSpaceMapping BEFORE any ExtentPool allocation or Platform call!
            drop(map_r);
            (vma, active_w)
        };

        let existing = {
            let active = slot
                .active
                .try_read()
                .expect("active_lock guarantees exclusivity");
            active
                .find(page_va)
                .map(|r| (r.slice_for_page(page_va), r.installed_prot))
        };

        let mut slice_to_release: Option<ExtentSlice> = None;

        let resolution = match existing {
            // Case 1: Demand-zero page — not yet backed in ActiveState. Back and install
            // the whole unbacked fault-around window in one `Platform::map`; untouched
            // pages stay host zero-fill (uncommitted) until the guest touches them.
            None => {
                let (run_va, run_pages) = self.fault_around_window(&slot, &vma, page_va);
                let new_slice = self.pool.alloc_extent(run_pages)?;
                let extent_run = match self.pool.extent_run(new_slice) {
                    Ok(r) => r,
                    Err(e) => {
                        let _ = self.pool.release_range(new_slice);
                        return Err(FaultError::from(e));
                    }
                };
                let map_prot = vma.prot;
                if map_prot.write() {
                    let _ = self.pool.mark_slice_dirty(new_slice);
                }
                let run_range =
                    GuestRange::new(run_va, u64::from(run_pages) * self.layout.page_size);
                if let Err(e) =
                    self.platform
                        .map_extent(slot.platform_space, run_range, extent_run, map_prot)
                {
                    let _ = self.pool.release_range(new_slice);
                    return Err(FaultError::from(e));
                }
                let (backed, installed) = {
                    let mut active = slot
                        .active
                        .try_write()
                        .expect("active_lock guarantees exclusivity");
                    active.insert(ActiveRun::new(
                        run_va,
                        new_slice,
                        vma.prot,
                        Some(map_prot),
                        vma.flags,
                    ));
                    (active.backed_pages(), active.installed_pages())
                };
                self.bump_active_meta(&mut active_w, backed, installed);
                FaultResolution::Mapped {
                    page_va,
                    installed_prot: map_prot,
                }
            }

            // Case 2: Backed by an existing ExtentSlice, NOT yet mapped into Platform.
            Some((page_slice, None)) => {
                let shared_private =
                    vma.flags.is_private() && self.is_slice_externally_shared(&slot, page_slice);
                if shared_private && vma.prot.write() {
                    let ro_prot = Prot(vma.prot.0 & !Prot::WRITE.0);
                    // Break CoW immediately if explicit WRITE fault or `ro_prot` cannot satisfy `access`.
                    if access == Access::WRITE || ro_prot_needs_write(ro_prot, access) {
                        let (new_slice, new_run) = self.alloc_cow_copy(page_slice)?;
                        if let Err(e) = self.platform.map_extent(
                            slot.platform_space,
                            page_range,
                            new_run,
                            vma.prot,
                        ) {
                            let _ = self.pool.release_range(new_slice);
                            return Err(FaultError::from(e));
                        }
                        let (backed, installed, old) = self.commit_cow_page(
                            &slot,
                            page_va,
                            new_slice,
                            vma.prot,
                            Some(vma.prot),
                            vma.flags,
                        );
                        self.bump_active_meta(&mut active_w, backed, installed);
                        slice_to_release = old;
                        FaultResolution::CowBroken {
                            page_va,
                            installed_prot: vma.prot,
                        }
                    } else {
                        // Read or imprecise Access::UNKNOWN fault on shared writable VMA:
                        // map WITHOUT WRITE so reads never break sharing!
                        let extent_run = self.pool.extent_run(page_slice)?;
                        self.platform.map_extent(
                            slot.platform_space,
                            page_range,
                            extent_run,
                            ro_prot,
                        )?;
                        let (backed, installed) = {
                            let mut active = slot
                                .active
                                .try_write()
                                .expect("active_lock guarantees exclusivity");
                            active.set_page_installed_prot(page_va, Some(ro_prot));
                            (active.backed_pages(), active.installed_pages())
                        };
                        self.bump_active_meta(&mut active_w, backed, installed);
                        FaultResolution::Mapped {
                            page_va,
                            installed_prot: ro_prot,
                        }
                    }
                } else {
                    // Unshared, non-writable, or MAP_SHARED: map directly with full VMA prot.
                    let extent_run = self.pool.extent_run(page_slice)?;
                    if vma.prot.write() {
                        let _ = self.pool.mark_slice_dirty(page_slice);
                    }
                    self.platform.map_extent(
                        slot.platform_space,
                        page_range,
                        extent_run,
                        vma.prot,
                    )?;
                    let (backed, installed) = {
                        let mut active = slot
                            .active
                            .try_write()
                            .expect("active_lock guarantees exclusivity");
                        active.set_page_installed_prot(page_va, Some(vma.prot));
                        (active.backed_pages(), active.installed_pages())
                    };
                    self.bump_active_meta(&mut active_w, backed, installed);
                    FaultResolution::Mapped {
                        page_va,
                        installed_prot: vma.prot,
                    }
                }
            }

            // Case 3: ALREADY mapped in Platform with `cur_prot`.
            Some((page_slice, Some(cur_prot))) => {
                let ro_prot = Prot(vma.prot.0 & !Prot::WRITE.0);
                let wants_write = vma.prot.write()
                    && !cur_prot.write()
                    && (access == Access::WRITE
                        || access.is_imprecise()
                        || ro_prot_needs_write(ro_prot, access));

                if wants_write {
                    // Infer (or confirm) write fault!
                    if vma.flags.is_private() && self.is_slice_externally_shared(&slot, page_slice)
                    {
                        let (new_slice, new_run) = self.alloc_cow_copy(page_slice)?;
                        if let Err(e) = self.platform.map_extent(
                            slot.platform_space,
                            page_range,
                            new_run,
                            vma.prot,
                        ) {
                            let _ = self.pool.release_range(new_slice);
                            return Err(FaultError::from(e));
                        }
                        let (backed, installed, old) = self.commit_cow_page(
                            &slot,
                            page_va,
                            new_slice,
                            vma.prot,
                            Some(vma.prot),
                            vma.flags,
                        );
                        self.bump_active_meta(&mut active_w, backed, installed);
                        slice_to_release = old;
                        FaultResolution::CowBroken {
                            page_va,
                            installed_prot: vma.prot,
                        }
                    } else {
                        // Already unshared (refcount == 1) or MAP_SHARED: upgrade in place!
                        // Mark dirty BEFORE granting WRITE so snapshot delta passes on
                        // platforms without hardware dirty logs (e.g. PtracePlatform)
                        // never miss in-place guest writes after write-protection!
                        let _ = self.pool.mark_slice_dirty(page_slice);
                        self.platform
                            .protect(slot.platform_space, page_range, vma.prot)?;
                        let (backed, installed) = {
                            let mut active = slot
                                .active
                                .try_write()
                                .expect("active_lock guarantees exclusivity");
                            active.set_page_installed_prot(page_va, Some(vma.prot));
                            (active.backed_pages(), active.installed_pages())
                        };
                        self.bump_active_meta(&mut active_w, backed, installed);
                        FaultResolution::Upgraded {
                            page_va,
                            installed_prot: vma.prot,
                        }
                    }
                } else {
                    let safe_prot =
                        self.safe_installed_prot(&slot, vma.prot, vma.flags, page_slice);
                    if !cur_prot.contains(safe_prot) {
                        // Upgrade missing non-write permissions (e.g. PROT_NONE -> READ, READ -> READ|EXEC,
                        // or PROT_NONE -> READ|WRITE on an unshared writable VMA).
                        if safe_prot.write() {
                            let _ = self.pool.mark_slice_dirty(page_slice);
                        }
                        self.platform
                            .protect(slot.platform_space, page_range, safe_prot)?;
                        let (backed, installed) = {
                            let mut active = slot
                                .active
                                .try_write()
                                .expect("active_lock guarantees exclusivity");
                            active.set_page_installed_prot(page_va, Some(safe_prot));
                            (active.backed_pages(), active.installed_pages())
                        };
                        self.bump_active_meta(&mut active_w, backed, installed);
                        FaultResolution::Upgraded {
                            page_va,
                            installed_prot: safe_prot,
                        }
                    } else if !access.is_imprecise() && prot_satisfies_access(cur_prot, access) {
                        // Stale precise fault already satisfied (e.g. concurrent vCPU mapped it).
                        FaultResolution::AlreadyMapped {
                            page_va,
                            installed_prot: cur_prot,
                        }
                    } else {
                        // Page already has maximum permitted protections -> forbidden guest access!
                        return Err(FaultError::access_error(addr));
                    }
                }
            }
        };

        // Release old CoW extent reference with ZERO locks held.
        drop(active_w);
        if let Some(old_slice) = slice_to_release {
            let _ = self.pool.release_range(old_slice);
        }
        Ok(resolution)
    }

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

    // =========================================================================
    // Inspection / diagnostic queries
    // =========================================================================

    /// Snapshot all VMAs in `as_handle` in ascending virtual-address order.
    pub fn list_vmas(&self, as_handle: Handle<AddressSpace>) -> Result<Vec<VmaInfo>, MmError> {
        let slot = self.get_slot(as_handle)?;
        let _map_r = self
            .mapping_lock
            .read(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;
        let idx = slot
            .vma_index
            .try_read()
            .expect("mapping_lock guarantees reader safety");
        Ok(idx.to_infos())
    }

    /// Snapshot all VMAs together with their optional [`VmaOrigin`] metadata in
    /// ascending virtual-address order (for `/proc/<pid>/maps`).
    pub fn list_vmas_with_origins(
        &self,
        as_handle: Handle<AddressSpace>,
    ) -> Result<Vec<NamedVmaInfo>, MmError> {
        let slot = self.get_slot(as_handle)?;
        let _map_r = self
            .mapping_lock
            .read(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;
        let idx = slot
            .vma_index
            .try_read()
            .expect("mapping_lock guarantees reader safety");
        Ok(idx.to_named_infos())
    }

    /// Attach restored [`VmaOrigin`] metadata (and original `file_offset`) to VMAs
    /// matching exact `(start, end)` ranges.
    pub fn restore_vma_origins(
        &self,
        as_handle: Handle<AddressSpace>,
        origins: &[(u64, u64, u64, Arc<VmaOrigin>)],
    ) -> Result<(), MmError> {
        if origins.is_empty() {
            return Ok(());
        }
        let slot = self.get_slot(as_handle)?;
        let _map_w = self
            .mapping_lock
            .write(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;
        let mut idx = slot
            .vma_index
            .try_write()
            .expect("mapping_lock guarantees exclusivity");
        for (start, end, file_offset, origin) in origins {
            let _ = idx.set_origin_exact(*start, *end, *file_offset, Arc::clone(origin));
        }
        Ok(())
    }

    /// Bytes of private writable mappings other than stacks: Linux `mm->data_vm`,
    /// what `RLIMIT_DATA` limits.
    pub fn data_vm(&self, as_handle: Handle<AddressSpace>) -> Result<u64, MmError> {
        let data = |v: &VmaInfo| {
            v.flags.contains(MappingFlags::PRIVATE)
                && !v.flags.contains(MappingFlags::STACK)
                && v.prot.contains(Prot::WRITE)
        };
        Ok(self
            .list_vmas(as_handle)?
            .iter()
            .filter(|v| data(v))
            .map(|v| v.len())
            .sum())
    }

    /// Total bytes of all VMAs in `as_handle`: Linux `mm->total_vm << PAGE_SHIFT`,
    /// what `RLIMIT_AS` limits.
    pub fn total_vm(&self, as_handle: Handle<AddressSpace>) -> Result<u64, MmError> {
        Ok(self.list_vmas(as_handle)?.iter().map(|v| v.len()).sum())
    }

    /// Bytes currently mapped inside `[start, end)` (used for `MAP_FIXED`
    /// replacement accounting under `RLIMIT_AS`).
    pub fn mapped_bytes_in_range(
        &self,
        as_handle: Handle<AddressSpace>,
        start: u64,
        end: u64,
    ) -> Result<u64, MmError> {
        if start >= end {
            return Ok(0);
        }
        Ok(self
            .list_vmas(as_handle)?
            .iter()
            .map(|v| {
                let lo = v.start.max(start);
                let hi = v.end.min(end);
                hi.saturating_sub(lo)
            })
            .sum())
    }

    /// Look up the VMA covering `addr`, if any.
    pub fn lookup_vma(
        &self,
        as_handle: Handle<AddressSpace>,
        addr: u64,
    ) -> Result<Option<VmaInfo>, MmError> {
        let slot = self.get_slot(as_handle)?;
        let _map_r = self
            .mapping_lock
            .read(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;
        let idx = slot
            .vma_index
            .try_read()
            .expect("mapping_lock guarantees reader safety");
        Ok(idx.lookup(addr).map(VmaEntry::to_info))
    }

    /// Return the currently installed hardware/platform [`Prot`] at `addr`, or `None`
    /// if the page is not currently mapped in `Platform`.
    pub fn installed_prot(
        &self,
        as_handle: Handle<AddressSpace>,
        addr: u64,
    ) -> Result<Option<Prot>, MmError> {
        let slot = self.get_slot(as_handle)?;
        let _active_r = self
            .active_lock
            .read(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;
        let active = slot
            .active
            .try_read()
            .expect("active_lock guarantees reader safety");
        Ok(active.find(addr).and_then(|r| r.installed_prot))
    }

    /// Return the 1-page backing [`ExtentSlice`] currently backing `page_va`, if resident.
    pub fn backing_slice_for_page(
        &self,
        as_handle: Handle<AddressSpace>,
        page_va: u64,
    ) -> Result<Option<ExtentSlice>, MmError> {
        if !page_va.is_multiple_of(self.layout.page_size) {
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
        Ok(active.find(page_va).map(|r| r.slice_for_page(page_va)))
    }

    /// Return the current active-mapping sequence number of `as_handle`.
    pub fn active_seq(&self, as_handle: Handle<AddressSpace>) -> Result<u64, MmError> {
        let active_r = self
            .active_lock
            .read(&self.as_table, as_handle)
            .ok_or(MmError::InvalidAddressSpace)?;
        Ok(active_r.read(&self.active_meta).active_seq)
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

    fn install_slot(&self, as_handle: Handle<AddressSpace>, slot: Arc<SpaceSlot>) {
        let mut slots = self.slots.write().expect("slots lock poisoned");
        let idx = as_handle.index as usize;
        if slots.len() <= idx {
            slots.resize(idx + 1, None);
        }
        slots[idx] = Some(slot);
    }

    fn remove_slot(&self, as_handle: Handle<AddressSpace>) {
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
    pub(crate) fn safe_installed_prot(
        &self,
        slot: &SpaceSlot,
        vma_prot: Prot,
        flags: MappingFlags,
        slice: ExtentSlice,
    ) -> Prot {
        if vma_prot.write() && flags.is_private() && self.is_slice_externally_shared(slot, slice) {
            Prot(vma_prot.0 & !Prot::WRITE.0)
        } else {
            vma_prot
        }
    }

    #[inline]
    fn safe_mprotect_installed_prot(
        &self,
        slot: &SpaceSlot,
        new_prot: Prot,
        cur_inst: Prot,
        run: ActiveRun,
    ) -> Prot {
        if run.file_content.is_valid() && !run.is_cow_private {
            if run.flags.is_private() {
                // Clean MAP_PRIVATE file page must never gain WRITE without a CoW break.
                Prot(new_prot.0 & !Prot::WRITE.0)
            } else if run.flags.is_shared() && new_prot.write() && !cur_inst.write() {
                // Do not bypass cow_on_write on a write-protected MAP_SHARED file page;
                // let the next write trap through handle_fault under LockLevel::FileContent.
                Prot(new_prot.0 & !Prot::WRITE.0)
            } else {
                new_prot
            }
        } else {
            self.safe_installed_prot(slot, new_prot, run.flags, run.slice)
        }
    }

    /// Unbacked run `(start_va, pages)` to back for a demand-zero fault at unbacked
    /// `page_va`, clipped to the VMA and to neighbouring backed runs. A fault right at
    /// the edge of contiguous backing extends it by that backing's length (sequential
    /// growth, up to `fault_around_max_pages`); any other fault takes the aligned
    /// `fault_around_pages` window. Caller holds `active_lock` exclusively.
    pub(crate) fn fault_around_window(
        &self,
        slot: &SpaceSlot,
        vma: &VmaEntry,
        page_va: u64,
    ) -> (u64, u32) {
        let page = self.layout.page_size;
        let active = slot
            .active
            .try_read()
            .expect("active_lock guarantees exclusivity");
        let max = u64::from(self.fault_around_max_pages);
        let grow = |pages: u64| pages.clamp(u64::from(self.fault_around_pages), max) * page;
        let below = active.backed_pages_below(page_va, max);
        let above = active.backed_pages_above(page_va + page, max);
        let (lo, hi) = if below > 0 {
            (page_va, page_va.saturating_add(grow(below)))
        } else if above > 0 {
            let end = page_va + page;
            (end.saturating_sub(grow(above)), end)
        } else {
            let window = u64::from(self.fault_around_pages) * page;
            let lo = page_va - page_va % window;
            (lo, lo.saturating_add(window))
        };
        let (start, end) = active.unbacked_span(page_va, lo.max(vma.start), hi.min(vma.end));
        (start, ((end - start) / page) as u32)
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

    pub(crate) fn alloc_cow_copy(
        &self,
        page_slice: ExtentSlice,
    ) -> Result<(ExtentSlice, rvisor_kernel_core::ExtentRun), FaultError> {
        let new_slice = self.pool.duplicate_slice(page_slice)?;
        match self.pool.extent_run(new_slice) {
            Ok(run) => Ok((new_slice, run)),
            Err(e) => {
                let _ = self.pool.release_range(new_slice);
                Err(FaultError::from(e))
            }
        }
    }

    fn commit_cow_page(
        &self,
        slot: &SpaceSlot,
        page_va: u64,
        new_slice: ExtentSlice,
        vma_prot: Prot,
        installed_prot: Option<Prot>,
        flags: MappingFlags,
    ) -> (u64, u64, Option<ExtentSlice>) {
        let mut active = slot
            .active
            .try_write()
            .expect("active_lock guarantees exclusivity");
        let displaced = active.replace_range(ActiveRun::new(
            page_va,
            new_slice,
            vma_prot,
            installed_prot,
            flags,
        ));
        debug_assert!(displaced.len() <= 1);
        let old = displaced.into_iter().next().map(|r| r.slice);
        (active.backed_pages(), active.installed_pages(), old)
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

    /// Unmap all `ActiveRun`s overlapping `[start, end)` while holding `active_w` exclusive
    /// (with `AddressSpaceMapping` already released!), calling `Platform::unmap` on installed
    /// runs, dropping `active_w`, and returning displaced `ExtentSlice`s for lock-free release.
    pub(crate) fn unmap_active_range_locked(
        &self,
        active_w: RowWriteGuard<'_, AddressSpace>,
        slot: &SpaceSlot,
        start: u64,
        end: u64,
    ) -> Result<Vec<ExtentSlice>, MmError> {
        self.unmap_active_ranges_locked(active_w, slot, &[(start, end)])
    }

    /// [`Self::unmap_active_range_locked`] over several disjoint `[start, end)` ranges.
    pub(crate) fn unmap_active_ranges_locked(
        &self,
        active_w: RowWriteGuard<'_, AddressSpace>,
        slot: &SpaceSlot,
        ranges: &[(u64, u64)],
    ) -> Result<Vec<ExtentSlice>, MmError> {
        self.unmap_and_install_locked(active_w, slot, ranges, None)
    }

    /// [`Self::unmap_active_ranges_locked`], then install `device` (inside the ranges)
    /// under the same `active_w`.
    pub(crate) fn unmap_and_install_locked(
        &self,
        mut active_w: RowWriteGuard<'_, AddressSpace>,
        slot: &SpaceSlot,
        ranges: &[(u64, u64)],
        device: Option<DeviceRun>,
    ) -> Result<Vec<ExtentSlice>, MmError> {
        let removed = {
            let mut active = slot
                .active
                .try_write()
                .expect("active_lock guarantees exclusivity");
            let mut extracted = Vec::new();
            for &(start, end) in ranges {
                extracted.extend(active.extract_range(start, end));
            }
            let backed = active.backed_pages();
            let installed = active.installed_pages();
            drop(active);
            self.bump_active_meta(&mut active_w, backed, installed);
            extracted
        };
        let devices: Vec<_> = {
            let mut devs = slot
                .devices
                .try_write()
                .expect("active_lock guarantees exclusivity");
            ranges
                .iter()
                .flat_map(|&(start, end)| devs.extract(start, end))
                .collect()
        };

        // One `Platform::unmap` per contiguous installed span, not per run.
        let mut runs = Vec::with_capacity(removed.len());
        let mut spans: Vec<(u64, u64)> = Vec::new();
        for run in removed {
            let span = run.installed_prot.map(|_| {
                match spans.last_mut() {
                    Some((_, end)) if *end == run.start_va => *end = run.end_va(),
                    _ => spans.push((run.start_va, run.end_va())),
                }
                spans.len() - 1
            });
            runs.push((run.slice, span));
        }
        let mut first_err = None;
        let mut still_mapped = vec![false; spans.len()];
        for (i, (s, e)) in spans.into_iter().enumerate() {
            if let Err(err) = self
                .platform
                .unmap(slot.platform_space, GuestRange::new(s, e - s))
            {
                still_mapped[i] = true;
                first_err.get_or_insert(MmError::from(err));
            }
        }
        // Never release what the platform may still map.
        let mut slices = Vec::with_capacity(runs.len());
        for (slice, span) in runs {
            if span.is_some_and(|i| still_mapped[i]) {
                slot.hold_unconfirmed(slice);
            } else {
                slices.push(slice);
            }
        }
        let mut unmapped_devices = Vec::with_capacity(devices.len());
        for dev in devices {
            match self.platform.unmap(slot.platform_space, dev.range()) {
                Ok(()) => unmapped_devices.push(dev),
                Err(err) => {
                    first_err.get_or_insert(MmError::from(err));
                    // The platform may still map it: never release what keeps it valid.
                    core::mem::forget(dev);
                }
            }
        }
        // On error the new mapping's hold drops after the unlock with the others.
        let mut refused = None;
        if let Some(run) = device {
            let dev = run.device_range();
            let prot = run.prot;
            if first_err.is_some() {
                refused = Some(run);
            } else if let Err(err) =
                self.platform
                    .map_device(slot.platform_space, run.range(), dev, prot)
            {
                first_err = Some(MmError::from(err));
                refused = Some(run);
            } else {
                slot.devices
                    .try_write()
                    .expect("active_lock guarantees exclusivity")
                    .insert(run);
            }
        }
        drop(active_w);
        drop(refused);
        // A device's hold goes only after the platform no longer maps it, with no lock held.
        drop(unmapped_devices);

        if let Some(err) = first_err {
            self.release_slices(slices);
            return Err(err);
        }
        Ok(slices)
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

    /// Allocate a unique synthetic `Handle<Mapping>` with an even, non-zero generation for
    /// temporary `PendingRmapUnpin` entries (guaranteed disjoint from all live odd-generation
    /// `Table<Mapping>` handles and `Handle::INVALID`).
    pub(crate) fn alloc_unmap_token_handle(&self) -> Handle<Mapping> {
        let tok = self.next_unmap_token.fetch_add(1, Ordering::Relaxed);
        let index = (tok & 0xFFFF_FFFF) as u32;
        let generation = (((tok >> 32) as u32).wrapping_shl(1)).wrapping_add(2);
        let generation = if generation == 0 { 2 } else { generation };
        Handle::from_raw_parts(index, generation)
    }

    /// Complete active-state & platform teardown for a `MAP_FIXED` range whose VMAs were
    /// already removed/trimmed by `unmap_vmas_locked` before a subsequent step failed.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn finish_fixed_unmap_on_error(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        slot: &SpaceSlot,
        mut map_w: RowWriteGuard<'_, AddressSpace>,
        start: u64,
        end: u64,
        pending_unpins: Vec<PendingRmapUnpin>,
    ) {
        map_w.write(&self.mapping_meta).mapping_seq =
            map_w.read(&self.mapping_meta).mapping_seq.wrapping_add(1);
        let active_w = self.active_lock.write(&self.as_table, as_handle);
        drop(map_w);
        if let Some(active_w) = active_w
            && let Ok(released) = self.unmap_active_range_locked(active_w, slot, start, end)
        {
            self.release_slices(released);
        }
        self.release_pending_rmap_unpins(thread, &pending_unpins);
    }

    /// Unlink and free a single `Mapping` row from `Table<Mapping>` and `VmaIndex`
    /// while holding `map_w` (does NOT touch any `FileContent` reverse map).
    pub(crate) fn remove_single_vma_locked(
        &self,
        thread: &RegisteredThread,
        map_w: &mut RowWriteGuard<'_, AddressSpace>,
        slot: &SpaceSlot,
        vma_handle: Handle<Mapping>,
    ) {
        let mut head = map_w.read(&self.mapping_meta).mappings;
        head.remove_container(
            map_w,
            &self.mapping_owner,
            &self.mapping_table,
            &self.mapping_links,
            vma_handle,
        );
        map_w.write(&self.mapping_meta).mappings = head;
        self.mapping_table.free(thread, vma_handle);

        let mut idx = slot
            .vma_index
            .try_write()
            .expect("mapping_lock guarantees exclusivity");
        if let Some(pos) = idx.entries().iter().position(|e| e.handle == vma_handle) {
            idx.remove_at(pos);
        }
    }

    // -------------------------------------------------------------------------
    // Table<Mapping> <-> VmaIndex synchronized edit primitives (under map_w)
    // -------------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn insert_vma_locked(
        &self,
        thread: &RegisteredThread,
        map_w: &mut RowWriteGuard<'_, AddressSpace>,
        slot: &SpaceSlot,
        start: u64,
        end: u64,
        prot: Prot,
        kind: MappingKind,
        flags: MappingFlags,
        file_offset: u64,
        origin: Option<Arc<VmaOrigin>>,
    ) -> Result<Handle<Mapping>, MmError> {
        self.insert_vma_inner_locked(
            thread,
            map_w,
            slot,
            start,
            end,
            prot,
            kind,
            flags,
            Handle::INVALID,
            file_offset,
            origin,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn insert_file_vma_locked(
        &self,
        thread: &RegisteredThread,
        map_w: &mut RowWriteGuard<'_, AddressSpace>,
        slot: &SpaceSlot,
        start: u64,
        end: u64,
        prot: Prot,
        flags: MappingFlags,
        file_content: Handle<FileContent>,
        file_offset: u64,
        origin: Option<Arc<VmaOrigin>>,
    ) -> Result<Handle<Mapping>, MmError> {
        self.insert_vma_inner_locked(
            thread,
            map_w,
            slot,
            start,
            end,
            prot,
            MappingKind::File,
            flags,
            file_content,
            file_offset,
            origin,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_vma_inner_locked(
        &self,
        thread: &RegisteredThread,
        map_w: &mut RowWriteGuard<'_, AddressSpace>,
        slot: &SpaceSlot,
        start: u64,
        end: u64,
        prot: Prot,
        kind: MappingKind,
        flags: MappingFlags,
        file_content: Handle<FileContent>,
        file_offset: u64,
        origin: Option<Arc<VmaOrigin>>,
    ) -> Result<Handle<Mapping>, MmError> {
        let (pos, prev_handle, next_handle) = {
            let idx = slot
                .vma_index
                .try_read()
                .expect("mapping_lock guarantees exclusivity");
            let pos = idx.insert_pos(start);
            let prev = if pos > 0 {
                idx.entries()[pos - 1].handle
            } else {
                Handle::INVALID
            };
            let next = idx.entries().get(pos).map_or(Handle::INVALID, |e| e.handle);
            (pos, prev, next)
        };

        let row = if file_content.is_valid() {
            MappingRow::new_file(start, end - start, prot, flags, file_content, file_offset)
        } else if file_offset != 0 {
            MappingRow::new_with_offset(start, end - start, prot, kind, flags, file_offset)
        } else {
            MappingRow::new(start, end - start, prot, kind, flags)
        };
        let mut draft = self.mapping_table.alloc_draft(thread)?;
        self.mapping_links.init(&mut draft, ListLinks::unlinked());
        self.mapping_row.init(&mut draft, row);
        let handle = draft.publish();

        self.mapping_owner
            .attach(map_w, &self.mapping_table, handle)
            .expect("freshly allocated Mapping row cannot already have an owner");

        // Splice into sorted intrusive doubly-linked list in O(1) using VmaIndex neighbors.
        {
            let links =
                self.mapping_links
                    .write(map_w, &self.mapping_owner, &self.mapping_table, handle);
            links.prev = prev_handle;
            links.next = next_handle;
        }
        let mut head = map_w.read(&self.mapping_meta).mappings;
        if prev_handle.is_valid() {
            self.mapping_links
                .write(map_w, &self.mapping_owner, &self.mapping_table, prev_handle)
                .next = handle;
        } else {
            head.head = handle;
        }
        if next_handle.is_valid() {
            self.mapping_links
                .write(map_w, &self.mapping_owner, &self.mapping_table, next_handle)
                .prev = handle;
        } else {
            head.tail = handle;
        }
        head.len += 1;
        map_w.write(&self.mapping_meta).mappings = head;

        let mut idx = slot
            .vma_index
            .try_write()
            .expect("mapping_lock guarantees exclusivity");
        idx.insert_at(
            pos,
            VmaEntry::new_file(
                start,
                end,
                handle,
                prot,
                kind,
                flags,
                file_content,
                file_offset,
            ),
            origin,
        );
        Ok(handle)
    }

    /// Remove, trim, or split all VMAs overlapping `[start, end)` in `Table<Mapping>`,
    /// `VmaIndex`, and any affected `FileContent` reverse maps (strictly `40 -> 50`).
    ///
    /// For every unmapped file-backed subrange, inserts a temporary [`PendingRmapUnpin`]
    /// entry so `rmap` stays covered across `Platform::unmap`; the caller MUST invoke
    /// `release_pending_rmap_unpins` with zero locks held after `unmap_active_range_locked`.
    ///
    /// Returns `Ok((changed, pending_unpins))`.
    pub(crate) fn unmap_vmas_locked(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        map_w: &mut RowWriteGuard<'_, AddressSpace>,
        slot: &SpaceSlot,
        start: u64,
        end: u64,
    ) -> Result<(bool, Vec<PendingRmapUnpin>), MmError> {
        let (ov_range, overlaps) = {
            let idx = slot
                .vma_index
                .try_read()
                .expect("mapping_lock guarantees exclusivity");
            if idx.overlaps_immutable(start, end) {
                return Err(MmError::ImmutableMapping);
            }
            let r = idx.overlapping_range(start, end);
            let entries: Vec<_> = r
                .clone()
                .map(|i| (idx.entries()[i], idx.origin_at(i).cloned()))
                .collect();
            (r, entries)
        };

        if overlaps.is_empty() {
            return Ok((false, Vec::new()));
        }

        let mut pending_unpins: Vec<PendingRmapUnpin> = Vec::new();

        // Special case: single VMA strictly encloses `[start, end)` -> split into left + right!
        if overlaps.len() == 1 && overlaps[0].0.start < start && overlaps[0].0.end > end {
            let orig = overlaps[0].0;
            // Pre-allocate right half row before mutating left half so OOM is atomic.
            let right_draft_entry = orig.trimmed(end, orig.end, Handle::INVALID);
            let mut right_draft = self.mapping_table.alloc_draft(thread)?;
            self.mapping_links
                .init(&mut right_draft, ListLinks::unlinked());
            self.mapping_row
                .init(&mut right_draft, right_draft_entry.to_row());
            let right_handle = right_draft.publish();
            self.mapping_owner
                .attach(map_w, &self.mapping_table, right_handle)
                .expect("freshly allocated Mapping row cannot already have an owner");

            // Shrink left half in Table<Mapping>.
            let left_entry = orig.trimmed(orig.start, start, orig.handle);
            let right_entry = orig.trimmed(end, orig.end, right_handle);
            *self
                .mapping_row
                .write(map_w, &self.mapping_owner, &self.mapping_table, orig.handle) =
                left_entry.to_row();

            // Splice `right_handle` directly after `orig.handle` in intrusive list.
            let orig_next = self
                .mapping_links
                .try_read_from_write(map_w, &self.mapping_owner, &self.mapping_table, orig.handle)
                .expect("orig owned by this AddressSpace")
                .next;
            {
                let rl = self.mapping_links.write(
                    map_w,
                    &self.mapping_owner,
                    &self.mapping_table,
                    right_handle,
                );
                rl.prev = orig.handle;
                rl.next = orig_next;
            }
            self.mapping_links
                .write(map_w, &self.mapping_owner, &self.mapping_table, orig.handle)
                .next = right_handle;
            let mut head = map_w.read(&self.mapping_meta).mappings;
            if orig_next.is_valid() {
                self.mapping_links
                    .write(map_w, &self.mapping_owner, &self.mapping_table, orig_next)
                    .prev = right_handle;
            } else {
                head.tail = right_handle;
            }
            head.len += 1;
            map_w.write(&self.mapping_meta).mappings = head;

            // Update FileContent reverse map under AddressSpaceMapping (40) -> FileContent (50)
            // and pin the unmapped hole `[start, end)` until Platform::unmap finishes.
            if orig.is_file_backed()
                && let Some(unpin) = self.rmap_split_with_unpin_under_mapping_lock(
                    orig.file_content,
                    orig.file_offset / PAGE_SIZE_U64,
                    as_handle,
                    left_entry,
                    right_entry,
                    start,
                    end - start,
                    orig.file_offset_at(start),
                )
            {
                pending_unpins.push(unpin);
            }

            // Update VmaIndex.
            let mut idx = slot
                .vma_index
                .try_write()
                .expect("mapping_lock guarantees exclusivity");
            idx.replace_with_split(ov_range.start, left_entry, right_entry);
            return Ok((true, pending_unpins));
        }

        // General case: 0..=1 left trim, 0..=N full removals, 0..=1 right trim.
        let mut replacement: Vec<(VmaEntry, Option<Arc<VmaOrigin>>)> = Vec::with_capacity(2);
        let mut head = map_w.read(&self.mapping_meta).mappings;

        for (entry, origin) in overlaps {
            if entry.start < start {
                // Trim right tail of left boundary VMA: keep [entry.start, start),
                // unmap [start, entry.end).
                debug_assert!(entry.end <= end);
                let trimmed = entry.trimmed(entry.start, start, entry.handle);
                *self.mapping_row.write(
                    map_w,
                    &self.mapping_owner,
                    &self.mapping_table,
                    entry.handle,
                ) = trimmed.to_row();
                if entry.is_file_backed()
                    && let Some(unpin) = self.rmap_update_with_unpin_under_mapping_lock(
                        entry.file_content,
                        entry.file_offset / PAGE_SIZE_U64,
                        as_handle,
                        trimmed,
                        start,
                        entry.end - start,
                        entry.file_offset_at(start),
                    )
                {
                    pending_unpins.push(unpin);
                }
                replacement.push((trimmed, origin));
            } else if entry.end > end {
                // Trim left head of right boundary VMA: keep [end, entry.end) (advances file_offset!),
                // unmap [entry.start, end).
                let trimmed = entry.trimmed(end, entry.end, entry.handle);
                *self.mapping_row.write(
                    map_w,
                    &self.mapping_owner,
                    &self.mapping_table,
                    entry.handle,
                ) = trimmed.to_row();
                if entry.is_file_backed()
                    && let Some(unpin) = self.rmap_update_with_unpin_under_mapping_lock(
                        entry.file_content,
                        entry.file_offset / PAGE_SIZE_U64,
                        as_handle,
                        trimmed,
                        entry.start,
                        end - entry.start,
                        entry.file_offset,
                    )
                {
                    pending_unpins.push(unpin);
                }
                replacement.push((trimmed, origin));
            } else {
                // Completely covered: replace rmap entry with temporary unpin, unlink, and free row.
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
                    )
                {
                    pending_unpins.push(unpin);
                }
                head.remove_container(
                    map_w,
                    &self.mapping_owner,
                    &self.mapping_table,
                    &self.mapping_links,
                    entry.handle,
                );
                self.mapping_table.free(thread, entry.handle);
            }
        }
        map_w.write(&self.mapping_meta).mappings = head;

        let mut idx = slot
            .vma_index
            .try_write()
            .expect("mapping_lock guarantees exclusivity");
        idx.splice_range(ov_range, replacement);
        Ok((true, pending_unpins))
    }

    /// Split boundary VMAs as needed and update `prot` to `new_prot` across `[start, end)`.
    #[allow(clippy::too_many_arguments)]
    fn protect_vmas_locked(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        map_w: &mut RowWriteGuard<'_, AddressSpace>,
        slot: &SpaceSlot,
        start: u64,
        end: u64,
        new_prot: Prot,
    ) -> Result<(), MmError> {
        {
            let idx = slot
                .vma_index
                .try_read()
                .expect("mapping_lock guarantees exclusivity");
            if idx.overlaps_immutable(start, end) {
                return Err(MmError::ImmutableMapping);
            }
            if !idx.is_fully_covered(start, end) {
                return Err(MmError::NotMapped);
            }
            let denied = |v: &VmaEntry| {
                (new_prot.write() && v.flags.contains(MappingFlags::NO_MAYWRITE))
                    || (new_prot.exec() && v.flags.contains(MappingFlags::DEVICE))
            };
            if idx.entries()[idx.overlapping_range(start, end)]
                .iter()
                .any(denied)
            {
                return Err(MmError::PermissionDenied);
            }
        }

        // Split any VMA strictly straddling `start`, then any VMA strictly straddling `end`.
        self.split_vma_at_boundary(thread, as_handle, map_w, slot, start)?;
        self.split_vma_at_boundary(thread, as_handle, map_w, slot, end)?;

        // Update prot on every VMA strictly within `[start, end)`.
        let targets: Vec<VmaEntry> = {
            let mut idx = slot
                .vma_index
                .try_write()
                .expect("mapping_lock guarantees exclusivity");
            idx.set_prot_in_range(start, end, new_prot)
        };

        for entry in targets {
            *self.mapping_row.write(
                map_w,
                &self.mapping_owner,
                &self.mapping_table,
                entry.handle,
            ) = entry.to_row();
        }
        Ok(())
    }

    /// If an existing VMA strictly contains `boundary` (`vma.start < boundary < vma.end`),
    /// split it into `[vma.start, boundary)` and `[boundary, vma.end)`.
    fn split_vma_at_boundary(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        map_w: &mut RowWriteGuard<'_, AddressSpace>,
        slot: &SpaceSlot,
        boundary: u64,
    ) -> Result<(), MmError> {
        let hit = {
            let idx = slot
                .vma_index
                .try_read()
                .expect("mapping_lock guarantees exclusivity");
            let pos = idx.entries().partition_point(|e| e.end <= boundary);
            idx.entries().get(pos).copied().and_then(|e| {
                if e.start < boundary && e.end > boundary {
                    Some((pos, e))
                } else {
                    None
                }
            })
        };

        let Some((pos, orig)) = hit else {
            return Ok(());
        };

        let right_draft_entry = orig.trimmed(boundary, orig.end, Handle::INVALID);
        let mut right_draft = self.mapping_table.alloc_draft(thread)?;
        self.mapping_links
            .init(&mut right_draft, ListLinks::unlinked());
        self.mapping_row
            .init(&mut right_draft, right_draft_entry.to_row());
        let right_handle = right_draft.publish();
        self.mapping_owner
            .attach(map_w, &self.mapping_table, right_handle)
            .expect("freshly allocated Mapping row cannot already have an owner");

        let left_entry = orig.trimmed(orig.start, boundary, orig.handle);
        let right_entry = orig.trimmed(boundary, orig.end, right_handle);
        *self
            .mapping_row
            .write(map_w, &self.mapping_owner, &self.mapping_table, orig.handle) =
            left_entry.to_row();

        let orig_next = self
            .mapping_links
            .try_read_from_write(map_w, &self.mapping_owner, &self.mapping_table, orig.handle)
            .expect("orig owned by this AddressSpace")
            .next;
        {
            let rl = self.mapping_links.write(
                map_w,
                &self.mapping_owner,
                &self.mapping_table,
                right_handle,
            );
            rl.prev = orig.handle;
            rl.next = orig_next;
        }
        self.mapping_links
            .write(map_w, &self.mapping_owner, &self.mapping_table, orig.handle)
            .next = right_handle;
        let mut head = map_w.read(&self.mapping_meta).mappings;
        if orig_next.is_valid() {
            self.mapping_links
                .write(map_w, &self.mapping_owner, &self.mapping_table, orig_next)
                .prev = right_handle;
        } else {
            head.tail = right_handle;
        }
        head.len += 1;
        map_w.write(&self.mapping_meta).mappings = head;

        if orig.is_file_backed() {
            self.rmap_split_under_mapping_lock(
                orig.file_content,
                orig.file_offset / PAGE_SIZE_U64,
                as_handle,
                left_entry,
                right_entry,
            );
        }

        let mut idx = slot
            .vma_index
            .try_write()
            .expect("mapping_lock guarantees exclusivity");
        idx.replace_with_split(pos, left_entry, right_entry);
        Ok(())
    }

    /// Snapshot all resident backing runs overlapping `[start_va, end_va)` in
    /// ascending virtual-address order, clipped to `[start_va, end_va)`, in
    /// `O(log K + resident_runs)` time without scanning unbacked sparse holes.
    pub fn resident_runs_in_range(
        &self,
        as_handle: Handle<AddressSpace>,
        start_va: u64,
        end_va: u64,
    ) -> Result<Vec<(u64, ExtentSlice)>, MmError> {
        self.resident_runs_filtered(as_handle, start_va, end_va, false)
    }

    /// Resident private CoW overrides of a file mapping. Clean cache mappings will
    /// continue to fault from the backing inode and must retain that identity.
    pub fn private_file_overrides(
        &self,
        as_handle: Handle<AddressSpace>,
        start_va: u64,
        end_va: u64,
    ) -> Result<Vec<(u64, ExtentSlice)>, MmError> {
        self.resident_runs_filtered(as_handle, start_va, end_va, true)
    }

    fn resident_runs_filtered(
        &self,
        as_handle: Handle<AddressSpace>,
        start_va: u64,
        end_va: u64,
        cow_only: bool,
    ) -> Result<Vec<(u64, ExtentSlice)>, MmError> {
        if !start_va.is_multiple_of(self.layout.page_size)
            || !end_va.is_multiple_of(self.layout.page_size)
        {
            return Err(MmError::InvalidArgument);
        }
        if start_va >= end_va {
            let _ = self.get_slot(as_handle)?;
            return Ok(Vec::new());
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
        let range = active.overlapping_range(start_va, end_va);
        let mut out = Vec::with_capacity(range.len());
        for run in &active.runs()[range] {
            if cow_only && !run.is_cow_private {
                continue;
            }
            let ov_start = run.start_va.max(start_va);
            let ov_end = run.end_va().min(end_va);
            if ov_start >= ov_end {
                continue;
            }
            let rel_page = ((ov_start - run.start_va) / PAGE_SIZE_U64) as u32;
            let count = ((ov_end - ov_start) / PAGE_SIZE_U64) as u32;
            let sub = run.slice.subrange(rel_page, count).map_err(MmError::from)?;
            out.push((ov_start, sub));
        }
        Ok(out)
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

#[cfg(test)]
mod tests {
    use core::sync::atomic::{AtomicU8, AtomicU64, Ordering};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use rvisor_kernel_abi::mm::{MAP_ANONYMOUS, MAP_FIXED, MAP_PRIVATE};
    use rvisor_kernel_arch::arm64::{ARM64_LAYOUT, Arm64};
    use rvisor_kernel_arch::{AddressSpaceLayout, Arch, ArchKind, Regs};
    use rvisor_kernel_core::{
        DirtyFrames, Exit, GuestRange, Host, HostError, HostRegion, MapSource, Platform,
        PlatformCaps, PlatformError, Prot, RegionId, SpaceId, VcpuConfig, VcpuId, with_scoped_host,
    };
    use rvisor_kernel_frames::{ExtentPool, PAGE_SIZE};
    use rvisor_kernel_table::{Handle, QuiescenceDomain, TableSet};

    use super::{MmConfig, MmManager, PAGE_SIZE_U64};
    use crate::error::MmError;
    use crate::file_content::{FileBacking, PageInOutcome};

    #[repr(C, align(4096))]
    struct UnitPage([AtomicU8; PAGE_SIZE]);

    struct UnitHost {
        next_id: AtomicU64,
        regions: Mutex<HashMap<RegionId, Arc<Vec<UnitPage>>>>,
    }

    impl UnitHost {
        fn new() -> Self {
            Self {
                next_id: AtomicU64::new(1),
                regions: Mutex::new(HashMap::new()),
            }
        }
    }

    impl Host for UnitHost {
        fn page_size(&self) -> usize {
            PAGE_SIZE
        }
        fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError> {
            let count = len.div_ceil(PAGE_SIZE);
            let mut pages = Vec::with_capacity(count);
            for _ in 0..count {
                pages.push(UnitPage([const { AtomicU8::new(0) }; PAGE_SIZE]));
            }
            let arc = Arc::new(pages);
            let base = arc.as_ptr().expose_provenance();
            let id = RegionId(self.next_id.fetch_add(1, Ordering::Relaxed));
            self.regions.lock().unwrap().insert(id, arc);
            Ok(HostRegion {
                id,
                base,
                len: count * PAGE_SIZE,
            })
        }
        fn alloc_backing(&self, len: usize) -> Result<HostRegion, HostError> {
            self.alloc_region(len)
        }
        fn map_readonly_private(&self, _: u64, _: u64, _: usize) -> Result<HostRegion, HostError> {
            Err(HostError::Unsupported)
        }
        fn release_region(&self, region: RegionId) -> Result<(), HostError> {
            self.regions.lock().unwrap().remove(&region);
            Ok(())
        }
        fn discard_pages(&self, _: RegionId, _: usize, _: usize) -> Result<(), HostError> {
            Ok(())
        }
        fn dirty_pages(
            &self,
            _: RegionId,
            _: usize,
            _: usize,
            bitmap_out: &mut [u64],
        ) -> Result<usize, HostError> {
            bitmap_out.fill(0);
            Ok(0)
        }
        fn fill_random(&self, buf: &mut [u8]) -> Result<(), HostError> {
            buf.fill(0);
            Ok(())
        }
        fn monotonic_nanos(&self) -> u64 {
            0
        }
        fn boottime_nanos(&self) -> u64 {
            0
        }
        fn realtime_nanos(&self) -> u64 {
            0
        }
        fn write_console(&self, _: &[u8]) {}
    }

    struct UnitPlatform {
        next_space: AtomicU64,
    }

    impl UnitPlatform {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                next_space: AtomicU64::new(1),
            })
        }
    }

    impl Platform for UnitPlatform {
        fn caps(&self) -> PlatformCaps {
            PlatformCaps {
                arch: ArchKind::Arm64,
                cpu_feature_masking: false,
                native_dirty_tracking: false,
                precise_fault_access: true,
                device_mapping: false,
                vcpu_thread_movable: true,
                fp_state: Arm64::DEFAULT_FP_LAYOUT,
            }
        }
        fn layout(&self) -> AddressSpaceLayout {
            ARM64_LAYOUT
        }
        fn new_address_space(&self) -> Result<SpaceId, PlatformError> {
            Ok(SpaceId(self.next_space.fetch_add(1, Ordering::Relaxed)))
        }
        fn destroy_address_space(&self, _: SpaceId) -> Result<(), PlatformError> {
            Ok(())
        }
        fn new_vcpu(&self, cfg: &VcpuConfig) -> Result<VcpuId, PlatformError> {
            Ok(cfg.id)
        }
        fn destroy_vcpu(&self, _: VcpuId) -> Result<(), PlatformError> {
            Ok(())
        }
        fn map(
            &self,
            _: SpaceId,
            _: GuestRange,
            _: MapSource,
            _: Prot,
        ) -> Result<(), PlatformError> {
            Ok(())
        }
        fn protect(&self, _: SpaceId, _: GuestRange, _: Prot) -> Result<(), PlatformError> {
            Ok(())
        }
        fn unmap(&self, _: SpaceId, _: GuestRange) -> Result<(), PlatformError> {
            Ok(())
        }
        fn run(&self, _: VcpuId, _: SpaceId, _: &mut Regs) -> Result<Exit, PlatformError> {
            Ok(Exit::Syscall)
        }
        fn get_fp_state(&self, _: VcpuId, out: &mut [u8]) -> Result<(), PlatformError> {
            out.fill(0);
            Ok(())
        }
        fn set_fp_state(&self, _: VcpuId, _: &[u8]) -> Result<(), PlatformError> {
            Ok(())
        }
        fn kick(&self, _: VcpuId) -> Result<(), PlatformError> {
            Ok(())
        }
        fn set_dirty_tracking(&self, _: bool) -> Result<(), PlatformError> {
            Err(PlatformError::Unsupported)
        }
        fn take_dirty(&self) -> Option<DirtyFrames> {
            None
        }
    }

    struct ZeroBacking;
    impl FileBacking for ZeroBacking {
        fn page_in(&self, file_page: u64, _: &ExtentPool) -> Result<PageInOutcome, MmError> {
            Ok(PageInOutcome::ZeroRun {
                file_page_start: file_page,
                page_count: 1,
                direct_private: false,
            })
        }
    }

    #[test]
    fn brk_start_tracks_initial_break_and_rejects_invalid_space() {
        static HOST: std::sync::OnceLock<UnitHost> = std::sync::OnceLock::new();
        with_scoped_host(HOST.get_or_init(UnitHost::new), || {
            let q = QuiescenceDomain::new();
            let ts = TableSet::new(Arc::clone(&q));
            let mm = MmManager::new(
                &ts,
                Arc::new(ExtentPool::new()),
                UnitPlatform::new(),
                MmConfig::default(),
            )
            .unwrap();
            let reg = q.register();

            assert_eq!(
                mm.brk_start(Handle::INVALID),
                Err(MmError::InvalidAddressSpace)
            );

            let as_h = mm.create_address_space(&reg).unwrap();
            assert_eq!(mm.brk_start(as_h), Ok(0));
            assert_eq!(mm.current_brk(as_h), Ok(0));

            let base = 0x2000_0000u64;
            mm.init_brk(as_h, base).unwrap();
            assert_eq!(mm.brk_start(as_h), Ok(base));
            assert_eq!(mm.current_brk(as_h), Ok(base));

            let grown = mm.brk(&reg, as_h, base + 3 * PAGE_SIZE_U64).unwrap();
            assert_eq!(grown, base + 3 * PAGE_SIZE_U64);
            assert_eq!(mm.brk_start(as_h), Ok(base));
            assert_eq!(mm.current_brk(as_h), Ok(base + 3 * PAGE_SIZE_U64));

            let shrunk = mm.brk(&reg, as_h, base + PAGE_SIZE_U64).unwrap();
            assert_eq!(shrunk, base + PAGE_SIZE_U64);
            assert_eq!(mm.brk_start(as_h), Ok(base));
            assert_eq!(mm.current_brk(as_h), Ok(base + PAGE_SIZE_U64));

            mm.destroy_address_space(&reg, as_h).unwrap();
            assert_eq!(mm.brk_start(as_h), Err(MmError::InvalidAddressSpace));
        });
    }

    #[test]
    fn resident_run_and_file_extent_queries_skip_sparse_holes() {
        static HOST: std::sync::OnceLock<UnitHost> = std::sync::OnceLock::new();
        with_scoped_host(HOST.get_or_init(UnitHost::new), || {
            let q = QuiescenceDomain::new();
            let ts = TableSet::new(Arc::clone(&q));
            let mm = MmManager::new(
                &ts,
                Arc::new(ExtentPool::new()),
                UnitPlatform::new(),
                MmConfig {
                    fault_around_pages: 1,
                    fault_around_max_pages: 1,
                    ..MmConfig::default()
                },
            )
            .unwrap();
            let reg = q.register();

            let as_h = mm.create_address_space(&reg).unwrap();
            let va = 0x3000_0000u64;
            let huge_len = 64 * 1024 * 1024u64; // 64 MiB sparse VMA
            mm.mmap_anonymous(
                &reg,
                as_h,
                va,
                huge_len,
                Prot::READ.union(Prot::WRITE),
                MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
            )
            .unwrap();

            // Touch only page 1 and page 16000.
            let pat = [0xABu8; PAGE_SIZE];
            mm.copy_out(as_h, va + PAGE_SIZE_U64, &pat).unwrap();
            mm.copy_out(as_h, va + 16_000 * PAGE_SIZE_U64, &pat)
                .unwrap();

            let runs = mm.resident_runs_in_range(as_h, va, va + huge_len).unwrap();
            assert_eq!(runs.len(), 2);
            assert_eq!(runs[0].0, va + PAGE_SIZE_U64);
            assert_eq!(runs[0].1.page_count, 1);
            assert_eq!(runs[1].0, va + 16_000 * PAGE_SIZE_U64);
            assert_eq!(runs[1].1.page_count, 1);

            // Misaligned range rejected.
            assert_eq!(
                mm.resident_runs_in_range(as_h, va + 1, va + PAGE_SIZE_U64),
                Err(MmError::InvalidArgument)
            );

            // FileContent sparse resident extents & backing_valid_bytes tracking across shrink+regrow.
            let fc = mm
                .create_file_content_with_backing(&reg, 16 * PAGE_SIZE_U64, Arc::new(ZeroBacking))
                .unwrap();
            assert_eq!(
                mm.file_content_backing_valid_bytes(fc).unwrap(),
                16 * PAGE_SIZE_U64
            );
            mm.write_file(fc, 2 * PAGE_SIZE_U64, &pat).unwrap();
            mm.write_file(fc, 10 * PAGE_SIZE_U64, &pat).unwrap();
            let exts = mm.file_content_resident_extents(fc).unwrap();
            assert_eq!(exts.len(), 2);
            assert_eq!(exts[0].0, 2);
            assert_eq!(exts[1].0, 10);

            mm.truncate_file(fc, 4 * PAGE_SIZE_U64).unwrap();
            mm.truncate_file(fc, 16 * PAGE_SIZE_U64).unwrap();
            assert_eq!(
                mm.file_content_backing_valid_bytes(fc).unwrap(),
                4 * PAGE_SIZE_U64
            );
            let exts_after = mm.file_content_resident_extents(fc).unwrap();
            assert_eq!(exts_after.len(), 1);
            assert_eq!(exts_after[0].0, 2);

            mm.destroy_address_space(&reg, as_h).unwrap();
            mm.destroy_file_content(&reg, fc).unwrap();
        });
    }
}
