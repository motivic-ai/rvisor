#![forbid(unsafe_code)]
#![allow(dead_code)]

//! Shared helpers (`TestLazyBacking`, `HookPlatform`, vCPU fault runner) for Package F3
//! file-backed mapping integration tests.

use core::sync::atomic::{AtomicUsize, Ordering};
use rvisor_kernel_arch::{AddressSpaceLayout, Regs};
use rvisor_kernel_core::{
    Access, DirtyFrames, Exit, GuestRange, MapSource, Platform, PlatformCaps, PlatformError, Prot,
    SpaceId, VcpuConfig, VcpuId,
};
use rvisor_kernel_frames::{ExtentPool, PAGE_SIZE};
use rvisor_kernel_mm::{
    FaultError, FaultResolution, FileBacking, MmConfig, MmError, MmManager, PageInExtent,
    PageInOutcome,
};
use rvisor_kernel_table::{Handle, QuiescenceDomain, TableSet, held_lock_count};
use std::sync::{Arc, Mutex};

use crate::common::MockPlatform;

pub const PAGE_U64: u64 = PAGE_SIZE as u64;

pub fn vcpu_cfg(id: u32) -> VcpuConfig {
    VcpuConfig {
        id: VcpuId(id),
        cpu_features: Default::default(),
    }
}

/// Helper: run a `MockPlatform` vCPU program to completion, resolving any page faults via `mm.handle_fault`
/// and returning all `FaultResolution`s (or the first `FaultError`).
pub fn run_vcpu_resolving_faults(
    mm: &MmManager<MockPlatform>,
    platform: &MockPlatform,
    as_h: Handle<rvisor_kernel_core::kind::AddressSpace>,
    vcpu: VcpuId,
    regs: &mut Regs,
) -> Result<Vec<FaultResolution>, FaultError> {
    let pspace = mm.platform_space(as_h).expect("platform_space");
    let mut resolutions = Vec::new();
    loop {
        match platform.run(vcpu, pspace, regs).expect("platform.run") {
            Exit::Syscall => return Ok(resolutions),
            Exit::Fault { addr, access } => {
                let res = mm.handle_fault(as_h, addr, access)?;
                resolutions.push(res);
            }
            other => panic!("unexpected vCPU exit: {other:?}"),
        }
    }
}

/// Pluggable lazy `FileBacking` for tests that asserts `held_lock_count() == 0` on every
/// `page_in`, supports read-ahead extents, sparse holes, and injected I/O errors.
pub struct TestLazyBacking {
    /// Backing bytes (may be shorter than file size; pages beyond or marked hole return `Ok(None)`).
    pub data: Vec<u8>,
    /// Number of pages to return per read-ahead call (1 or 2).
    pub readahead_pages: u32,
    /// Optional page index that returns `Err(MmError::BackingIo)`.
    pub io_error_page: Option<u64>,
    /// Optional page index that explicitly reports a sparse hole (`Ok(None)`).
    pub hole_page: Option<u64>,
    /// Whether returned extents are marked `cow_on_write = true`.
    pub cow_on_write: bool,
    /// Counts how many times `page_in` was called.
    pub page_in_calls: AtomicUsize,
}

impl FileBacking for TestLazyBacking {
    fn page_in(&self, file_page: u64, pool: &ExtentPool) -> Result<PageInOutcome, MmError> {
        assert_eq!(
            held_lock_count(),
            0,
            "FileBacking::page_in MUST be invoked with zero kernel locks held!"
        );
        self.page_in_calls.fetch_add(1, Ordering::Relaxed);

        if self.io_error_page == Some(file_page) {
            return Err(MmError::BackingIo);
        }
        if self.hole_page == Some(file_page) {
            return Ok(PageInOutcome::ZeroRun {
                file_page_start: file_page,
                page_count: 1,
                direct_private: false,
            });
        }

        let start_byte = (file_page as usize).saturating_mul(PAGE_SIZE);
        if start_byte >= self.data.len() {
            return Ok(PageInOutcome::ZeroRun {
                file_page_start: file_page,
                page_count: 1,
                direct_private: false,
            });
        }

        let total_pages = self.data.len().div_ceil(PAGE_SIZE) as u64;
        let max_ra = (total_pages - file_page).min(self.readahead_pages as u64) as u32;
        // Stop read-ahead before an explicit hole or error page.
        let mut count = 1u32;
        while count < max_ra {
            let p = file_page + (count as u64);
            if self.hole_page == Some(p) || self.io_error_page == Some(p) {
                break;
            }
            count += 1;
        }

        let slice = pool.alloc_extent(count)?;
        let copy_end = (start_byte + (count as usize) * PAGE_SIZE).min(self.data.len());
        let src = &self.data[start_byte..copy_end];
        if !src.is_empty() && pool.copy_to_guest(slice.extent, 0, src).is_err() {
            let _ = pool.release_range(slice);
            return Err(MmError::BackingIo);
        }

        Ok(PageInOutcome::Loaded(PageInExtent {
            file_page_start: file_page,
            slice,
            cow_on_write: self.cow_on_write,
        }))
    }
}

type PlatformHookFn = Box<dyn Fn(SpaceId, GuestRange) -> bool + Send + Sync>;
type DestroySpaceHookFn = Box<dyn Fn(SpaceId) -> bool + Send + Sync>;

/// Delegating [`Platform`] wrapper around [`MockPlatform`] supporting deterministic
/// `unmap` / `protect` / `destroy_address_space` hooks and injected `Platform::unmap`
/// failures for audit tests.
pub struct HookPlatform {
    inner: Arc<MockPlatform>,
    fail_next_maps: AtomicUsize,
    fail_next_unmaps: AtomicUsize,
    fail_protect_at: AtomicUsize,
    on_unmap: Mutex<Option<PlatformHookFn>>,
    on_protect: Mutex<Option<PlatformHookFn>>,
    on_destroy_address_space: Mutex<Option<DestroySpaceHookFn>>,
}

impl HookPlatform {
    pub fn new(inner: Arc<MockPlatform>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            fail_next_maps: AtomicUsize::new(0),
            fail_next_unmaps: AtomicUsize::new(0),
            fail_protect_at: AtomicUsize::new(0),
            on_unmap: Mutex::new(None),
            on_protect: Mutex::new(None),
            on_destroy_address_space: Mutex::new(None),
        })
    }

    pub fn set_fail_next_maps(&self, count: usize) {
        self.fail_next_maps.store(count, Ordering::SeqCst);
    }

    pub fn set_fail_next_unmaps(&self, count: usize) {
        self.fail_next_unmaps.store(count, Ordering::SeqCst);
    }

    /// Refuse the `nth` `protect` call from now (1 is the next one).
    pub fn set_fail_protect_at(&self, nth: usize) {
        self.fail_protect_at.store(nth, Ordering::SeqCst);
    }

    pub fn set_on_unmap<F>(&self, f: Option<F>)
    where
        F: Fn(SpaceId, GuestRange) -> bool + Send + Sync + 'static,
    {
        *self.on_unmap.lock().unwrap() = f.map(|cb| Box::new(cb) as PlatformHookFn);
    }

    pub fn set_on_protect<F>(&self, f: Option<F>)
    where
        F: Fn(SpaceId, GuestRange) -> bool + Send + Sync + 'static,
    {
        *self.on_protect.lock().unwrap() = f.map(|cb| Box::new(cb) as PlatformHookFn);
    }

    pub fn set_on_destroy_address_space<F>(&self, f: Option<F>)
    where
        F: Fn(SpaceId) -> bool + Send + Sync + 'static,
    {
        *self.on_destroy_address_space.lock().unwrap() =
            f.map(|cb| Box::new(cb) as DestroySpaceHookFn);
    }
}

impl Platform for HookPlatform {
    fn caps(&self) -> PlatformCaps {
        self.inner.caps()
    }
    fn layout(&self) -> AddressSpaceLayout {
        self.inner.layout()
    }
    fn new_address_space(&self) -> Result<SpaceId, PlatformError> {
        self.inner.new_address_space()
    }
    fn destroy_address_space(&self, space: SpaceId) -> Result<(), PlatformError> {
        let cb = self.on_destroy_address_space.lock().unwrap().take();
        if let Some(f) = cb
            && !f(space)
        {
            *self.on_destroy_address_space.lock().unwrap() = Some(f);
        }
        self.inner.destroy_address_space(space)
    }
    fn new_vcpu(&self, cfg: &VcpuConfig) -> Result<VcpuId, PlatformError> {
        self.inner.new_vcpu(cfg)
    }
    fn destroy_vcpu(&self, vcpu: VcpuId) -> Result<(), PlatformError> {
        self.inner.destroy_vcpu(vcpu)
    }
    fn map(
        &self,
        space: SpaceId,
        at: GuestRange,
        src: MapSource,
        prot: Prot,
    ) -> Result<(), PlatformError> {
        let prev = self.fail_next_maps.load(Ordering::SeqCst);
        if prev > 0
            && self
                .fail_next_maps
                .compare_exchange(prev, prev - 1, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
        {
            return Err(PlatformError::InvalidArgument);
        }
        self.inner.map(space, at, src, prot)
    }
    fn protect(&self, space: SpaceId, at: GuestRange, prot: Prot) -> Result<(), PlatformError> {
        let cb = self.on_protect.lock().unwrap().take();
        if let Some(f) = cb
            && !f(space, at)
        {
            *self.on_protect.lock().unwrap() = Some(f);
        }
        let countdown = self.fail_protect_at.load(Ordering::SeqCst);
        if countdown > 0 {
            self.fail_protect_at.store(countdown - 1, Ordering::SeqCst);
            if countdown == 1 {
                return Err(PlatformError::InvalidArgument);
            }
        }
        self.inner.protect(space, at, prot)
    }
    fn unmap(&self, space: SpaceId, at: GuestRange) -> Result<(), PlatformError> {
        let cb = self.on_unmap.lock().unwrap().take();
        if let Some(f) = cb
            && !f(space, at)
        {
            *self.on_unmap.lock().unwrap() = Some(f);
        }
        let prev = self.fail_next_unmaps.load(Ordering::SeqCst);
        if prev > 0
            && self
                .fail_next_unmaps
                .compare_exchange(prev, prev - 1, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
        {
            return Err(PlatformError::InvalidArgument);
        }
        self.inner.unmap(space, at)
    }
    fn run(&self, vcpu: VcpuId, space: SpaceId, regs: &mut Regs) -> Result<Exit, PlatformError> {
        self.inner.run(vcpu, space, regs)
    }
    fn get_fp_state(&self, vcpu: VcpuId, out: &mut [u8]) -> Result<(), PlatformError> {
        self.inner.get_fp_state(vcpu, out)
    }
    fn set_fp_state(&self, vcpu: VcpuId, data: &[u8]) -> Result<(), PlatformError> {
        self.inner.set_fp_state(vcpu, data)
    }
    fn kick(&self, vcpu: VcpuId) -> Result<(), PlatformError> {
        self.inner.kick(vcpu)
    }
    fn set_dirty_tracking(&self, enabled: bool) -> Result<(), PlatformError> {
        self.inner.set_dirty_tracking(enabled)
    }
    fn take_dirty(&self) -> Option<DirtyFrames> {
        self.inner.take_dirty()
    }
}

/// After a refused `Platform::unmap` or `Platform::protect` the space named `refused`
/// answers no fault and is neither forked nor write-protected for a snapshot.
pub fn assert_space_refuses<P: Platform>(
    mm: &MmManager<P>,
    thread: &rvisor_kernel_table::RegisteredThread,
    refused: Handle<rvisor_kernel_core::kind::AddressSpace>,
    probe_va: u64,
) {
    let err = PlatformError::InvalidArgument;
    assert_eq!(
        mm.handle_fault(refused, probe_va, Access::READ),
        Err(FaultError::Platform(err))
    );
    assert_eq!(
        mm.fork_cow(thread, refused).err(),
        Some(MmError::Platform(err))
    );
    assert_eq!(
        mm.write_protect_address_space(refused),
        Err(MmError::Platform(err))
    );
}

/// An `MmManager` whose anonymous faults install one page each, so a test decides
/// which pages are installed.
pub fn one_page_fault_mm(
    pool: &Arc<ExtentPool>,
    platform: &Arc<HookPlatform>,
) -> MmManager<HookPlatform> {
    MmManager::new(
        &TableSet::new(QuiescenceDomain::new()),
        Arc::clone(pool),
        Arc::clone(platform),
        MmConfig {
            fault_around_pages: 1,
            fault_around_max_pages: 1,
            ..MmConfig::default()
        },
    )
    .unwrap()
}
