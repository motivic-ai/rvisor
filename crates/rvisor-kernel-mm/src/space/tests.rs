use core::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use rvisor_kernel_abi::mm::{MAP_ANONYMOUS, MAP_FIXED, MAP_PRIVATE};
use rvisor_kernel_arch::arm64::{ARM64_LAYOUT, Arm64};
use rvisor_kernel_arch::{AddressSpaceLayout, Arch, ArchKind, Regs};
use rvisor_kernel_core::{
    DirtyFrames, Exit, GuestRange, Host, HostError, HostRegion, MapSource, Platform, PlatformCaps,
    PlatformError, Prot, RegionId, SpaceId, VcpuConfig, VcpuId, with_scoped_host,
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
    fn map(&self, _: SpaceId, _: GuestRange, _: MapSource, _: Prot) -> Result<(), PlatformError> {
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
