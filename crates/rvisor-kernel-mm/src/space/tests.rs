use core::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use rvisor_kernel_abi::mm::{MAP_ANONYMOUS, MAP_FIXED, MAP_PRIVATE, MAP_SHARED};
use rvisor_kernel_arch::arm64::{ARM64_LAYOUT, Arm64};
use rvisor_kernel_arch::{AddressSpaceLayout, Arch, ArchKind, Regs};
use rvisor_kernel_core::{
    Access, DirtyFrames, Exit, GuestRange, Host, HostError, HostRegion, MapSource, Platform,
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
    unmap_calls: Mutex<Vec<(SpaceId, GuestRange)>>,
    quiesce_calls: Mutex<Vec<SpaceId>>,
    quiesce_result: Mutex<Result<(), PlatformError>>,
}

impl UnitPlatform {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            next_space: AtomicU64::new(1),
            unmap_calls: Mutex::new(Vec::new()),
            quiesce_calls: Mutex::new(Vec::new()),
            quiesce_result: Mutex::new(Ok(())),
        })
    }

    fn take_unmaps(&self) -> Vec<(SpaceId, GuestRange)> {
        core::mem::take(&mut *self.unmap_calls.lock().unwrap())
    }

    fn take_quiesces(&self) -> Vec<SpaceId> {
        core::mem::take(&mut *self.quiesce_calls.lock().unwrap())
    }

    fn set_quiesce_result(&self, res: Result<(), PlatformError>) {
        *self.quiesce_result.lock().unwrap() = res;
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
    fn map(&self, _: SpaceId, _: GuestRange, _: MapSource, _: Prot) -> Result<(), PlatformError> {
        Ok(())
    }
    fn protect(&self, _: SpaceId, _: GuestRange, _: Prot) -> Result<(), PlatformError> {
        Ok(())
    }
    fn unmap(&self, space: SpaceId, at: GuestRange) -> Result<(), PlatformError> {
        self.unmap_calls.lock().unwrap().push((space, at));
        Ok(())
    }
    fn run(&self, _: VcpuId, _: SpaceId, _: &mut Regs) -> Result<Exit, PlatformError> {
        Ok(Exit::Syscall)
    }
    fn quiesce(&self, space: SpaceId) -> Result<(), PlatformError> {
        self.quiesce_calls.lock().unwrap().push(space);
        *self.quiesce_result.lock().unwrap()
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

#[test]
fn quiesce_address_space_invokes_platform_and_propagates_error() {
    static HOST: std::sync::OnceLock<UnitHost> = std::sync::OnceLock::new();
    with_scoped_host(HOST.get_or_init(UnitHost::new), || {
        let q = QuiescenceDomain::new();
        let ts = TableSet::new(Arc::clone(&q));
        let plat = UnitPlatform::new();
        let mm = MmManager::new(
            &ts,
            Arc::new(ExtentPool::new()),
            Arc::clone(&plat),
            MmConfig::default(),
        )
        .unwrap();
        let reg = q.register();

        assert_eq!(
            mm.quiesce_address_space(Handle::INVALID),
            Err(MmError::InvalidAddressSpace)
        );
        assert!(plat.take_quiesces().is_empty());

        let as_h = mm.create_address_space(&reg).unwrap();
        let space_id = mm.platform_space(as_h).unwrap();

        assert_eq!(mm.quiesce_address_space(as_h), Ok(()));
        assert_eq!(plat.take_quiesces(), vec![space_id]);

        plat.set_quiesce_result(Err(PlatformError::Backend(16)));
        assert_eq!(
            mm.quiesce_address_space(as_h),
            Err(MmError::Platform(PlatformError::Backend(16)))
        );
        assert_eq!(plat.take_quiesces(), vec![space_id]);

        plat.set_quiesce_result(Err(PlatformError::OutOfMemory));
        assert_eq!(mm.quiesce_address_space(as_h), Err(MmError::OutOfMemory));
        assert_eq!(plat.take_quiesces(), vec![space_id]);

        plat.set_quiesce_result(Ok(()));
        mm.destroy_address_space(&reg, as_h).unwrap();
        assert_eq!(
            mm.quiesce_address_space(as_h),
            Err(MmError::InvalidAddressSpace)
        );
        assert!(plat.take_quiesces().is_empty());
    });
}

#[test]
fn write_file_to_exec_mapped_page_forces_cow_copy_up_and_unmap() {
    static HOST: std::sync::OnceLock<UnitHost> = std::sync::OnceLock::new();
    with_scoped_host(HOST.get_or_init(UnitHost::new), || {
        let q = QuiescenceDomain::new();
        let ts = TableSet::new(Arc::clone(&q));
        let pool = Arc::new(ExtentPool::new());
        let plat = UnitPlatform::new();
        let mm = MmManager::new(
            &ts,
            Arc::clone(&pool),
            Arc::clone(&plat),
            MmConfig::default(),
        )
        .unwrap();
        let reg = q.register();

        let as_h = mm.create_address_space(&reg).unwrap();
        let space_id = mm.platform_space(as_h).unwrap();

        // Test both MAP_PRIVATE and MAP_SHARED R|X mappings of a non-cow_on_write file.
        for (i, map_flag) in [MAP_PRIVATE, MAP_SHARED].into_iter().enumerate() {
            let fc = mm.create_file_content(&reg, PAGE_SIZE_U64).unwrap();
            let init = [0x11u8; PAGE_SIZE];
            assert_eq!(mm.write_file(fc, 0, &init).unwrap(), PAGE_SIZE);

            let va = 0x2000_0000u64 + (i as u64) * 0x0010_0000;
            let rx = Prot::READ.union(Prot::EXEC);
            mm.mmap_file(
                &reg,
                as_h,
                va,
                PAGE_SIZE_U64,
                rx,
                map_flag | MAP_FIXED,
                fc,
                0,
            )
            .unwrap();
            mm.handle_fault(as_h, va, Access::EXEC).unwrap();

            let (old_slice, old_cow) = mm.file_content_extent_for_page(fc, 0).unwrap().unwrap();
            assert!(
                !old_cow,
                "fresh writable file extent must not be cow_on_write"
            );
            // Keep an observation reference so we can verify the old executable backing frame
            // is NEVER mutated in place. Because `rmap` is non-empty, `rmap_empty && is_shared`
            // is false, so copy-up is triggered solely by `has_exec_overlapping`.
            let old_pin = pool.share_range(old_slice).unwrap();
            let _ = plat.take_unmaps();

            let patch = [0x22u8; 64];
            assert_eq!(mm.write_file(fc, 0, &patch).unwrap(), patch.len());

            let (new_slice, _) = mm.file_content_extent_for_page(fc, 0).unwrap().unwrap();
            assert_ne!(
                new_slice.extent, old_slice.extent,
                "write_file to R|X-mapped page must copy up to a fresh extent"
            );

            // Old backing frame must remain untouched (`0x11`).
            let mut old_bytes = [0u8; 64];
            pool.copy_from_guest(old_pin.extent, old_pin.byte_offset(), &mut old_bytes)
                .unwrap();
            assert_eq!(old_bytes, [0x11u8; 64]);
            pool.release_range(old_pin).unwrap();

            // Platform::unmap must have been issued synchronously for the R|X mapping.
            let unmaps = plat.take_unmaps();
            assert_eq!(unmaps, vec![(space_id, GuestRange::new(va, PAGE_SIZE_U64))]);

            // Both read_file and re-faulting the guest mapping see the updated bytes.
            let mut file_buf = [0u8; 64];
            assert_eq!(mm.read_file(fc, 0, &mut file_buf).unwrap(), 64);
            assert_eq!(file_buf, patch);

            let mut guest_buf = [0u8; 64];
            mm.copy_in(as_h, va, &mut guest_buf).unwrap();
            assert_eq!(guest_buf, patch);

            mm.munmap(&reg, as_h, va, PAGE_SIZE_U64).unwrap();
            mm.destroy_file_content(&reg, fc).unwrap();
        }

        mm.destroy_address_space(&reg, as_h).unwrap();
    });
}

#[test]
fn truncate_file_tail_zeroing_on_exec_mapped_page_forces_cow_copy_up_and_unmap() {
    static HOST: std::sync::OnceLock<UnitHost> = std::sync::OnceLock::new();
    with_scoped_host(HOST.get_or_init(UnitHost::new), || {
        let q = QuiescenceDomain::new();
        let ts = TableSet::new(Arc::clone(&q));
        let pool = Arc::new(ExtentPool::new());
        let plat = UnitPlatform::new();
        let mm = MmManager::new(
            &ts,
            Arc::clone(&pool),
            Arc::clone(&plat),
            MmConfig::default(),
        )
        .unwrap();
        let reg = q.register();

        let as_h = mm.create_address_space(&reg).unwrap();
        let space_id = mm.platform_space(as_h).unwrap();
        let fc = mm.create_file_content(&reg, PAGE_SIZE_U64).unwrap();
        assert_eq!(
            mm.write_file(fc, 0, &[0xAAu8; PAGE_SIZE]).unwrap(),
            PAGE_SIZE
        );

        let va = 0x2100_0000u64;
        let rx = Prot::READ.union(Prot::EXEC);
        mm.mmap_file(
            &reg,
            as_h,
            va,
            PAGE_SIZE_U64,
            rx,
            MAP_PRIVATE | MAP_FIXED,
            fc,
            0,
        )
        .unwrap();
        mm.handle_fault(as_h, va, Access::EXEC).unwrap();

        let (old_slice, old_cow) = mm.file_content_extent_for_page(fc, 0).unwrap().unwrap();
        assert!(!old_cow);
        let old_pin = pool.share_range(old_slice).unwrap();
        let _ = plat.take_unmaps();

        // Shrink mid-page: tail bytes 128..PAGE_SIZE must be zeroed via copy-up + unmap.
        mm.truncate_file(fc, 128).unwrap();

        let (new_slice, _) = mm.file_content_extent_for_page(fc, 0).unwrap().unwrap();
        assert_ne!(
            new_slice.extent, old_slice.extent,
            "truncate_file tail-zeroing on R|X-mapped page must copy up"
        );

        let mut old_tail = [0u8; 64];
        pool.copy_from_guest(old_pin.extent, old_pin.byte_offset() + 128, &mut old_tail)
            .unwrap();
        assert_eq!(
            old_tail, [0xAAu8; 64],
            "old live text frame must not be mutated in place"
        );
        pool.release_range(old_pin).unwrap();

        let unmaps = plat.take_unmaps();
        assert_eq!(unmaps, vec![(space_id, GuestRange::new(va, PAGE_SIZE_U64))]);

        let mut guest_page = [0u8; PAGE_SIZE];
        mm.copy_in(as_h, va, &mut guest_page).unwrap();
        assert_eq!(&guest_page[..128], &[0xAAu8; 128]);
        assert_eq!(&guest_page[128..], &[0u8; PAGE_SIZE - 128]);

        mm.munmap(&reg, as_h, va, PAGE_SIZE_U64).unwrap();
        mm.destroy_file_content(&reg, fc).unwrap();
        mm.destroy_address_space(&reg, as_h).unwrap();
    });
}

#[test]
fn write_file_to_non_exec_rw_mapped_page_stays_in_place_and_mprotect_updates_rmap() {
    static HOST: std::sync::OnceLock<UnitHost> = std::sync::OnceLock::new();
    with_scoped_host(HOST.get_or_init(UnitHost::new), || {
        let q = QuiescenceDomain::new();
        let ts = TableSet::new(Arc::clone(&q));
        let pool = Arc::new(ExtentPool::new());
        let plat = UnitPlatform::new();
        let mm = MmManager::new(
            &ts,
            Arc::clone(&pool),
            Arc::clone(&plat),
            MmConfig::default(),
        )
        .unwrap();
        let reg = q.register();

        let as_h = mm.create_address_space(&reg).unwrap();
        let space_id = mm.platform_space(as_h).unwrap();
        let fc = mm.create_file_content(&reg, PAGE_SIZE_U64).unwrap();
        assert_eq!(
            mm.write_file(fc, 0, &[0x33u8; PAGE_SIZE]).unwrap(),
            PAGE_SIZE
        );

        let va = 0x2200_0000u64;
        let rw = Prot::READ.union(Prot::WRITE);
        mm.mmap_file(
            &reg,
            as_h,
            va,
            PAGE_SIZE_U64,
            rw,
            MAP_SHARED | MAP_FIXED,
            fc,
            0,
        )
        .unwrap();
        mm.handle_fault(as_h, va, Access::READ).unwrap();

        let (slice_before, _) = mm.file_content_extent_for_page(fc, 0).unwrap().unwrap();
        let _ = plat.take_unmaps();

        // Non-exec R|W mapping: write_file takes the fast in-place path (same extent, no unmap).
        assert_eq!(mm.write_file(fc, 0, &[0x44u8; 64]).unwrap(), 64);
        let (slice_after, _) = mm.file_content_extent_for_page(fc, 0).unwrap().unwrap();
        assert_eq!(
            slice_after.extent, slice_before.extent,
            "non-exec R|W mapped page must write in place without copy-up"
        );
        assert!(plat.take_unmaps().is_empty());

        // mprotect R|W -> R|X updates rmap so a subsequent write_file forces copy-up + unmap.
        mm.mprotect(&reg, as_h, va, PAGE_SIZE_U64, Prot::READ.union(Prot::EXEC))
            .unwrap();
        let _ = plat.take_unmaps();
        assert_eq!(mm.write_file(fc, 0, &[0x55u8; 64]).unwrap(), 64);
        let (slice_exec, _) = mm.file_content_extent_for_page(fc, 0).unwrap().unwrap();
        assert_ne!(
            slice_exec.extent, slice_after.extent,
            "mprotect adding EXEC must make write_file copy up"
        );
        assert_eq!(
            plat.take_unmaps(),
            vec![(space_id, GuestRange::new(va, PAGE_SIZE_U64))]
        );

        // Re-fault, then mprotect R|X -> R|W: rmap drops EXEC so write_file returns to in-place.
        mm.handle_fault(as_h, va, Access::READ).unwrap();
        mm.mprotect(&reg, as_h, va, PAGE_SIZE_U64, rw).unwrap();
        let _ = plat.take_unmaps();
        assert_eq!(mm.write_file(fc, 0, &[0x66u8; 64]).unwrap(), 64);
        let (slice_rw_again, _) = mm.file_content_extent_for_page(fc, 0).unwrap().unwrap();
        assert_eq!(
            slice_rw_again.extent, slice_exec.extent,
            "mprotect dropping EXEC must allow fast in-place write_file again"
        );
        assert!(plat.take_unmaps().is_empty());

        mm.munmap(&reg, as_h, va, PAGE_SIZE_U64).unwrap();
        mm.destroy_file_content(&reg, fc).unwrap();
        mm.destroy_address_space(&reg, as_h).unwrap();
    });
}
