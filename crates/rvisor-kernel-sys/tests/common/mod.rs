#![forbid(unsafe_code)]
#![allow(dead_code, unused_imports)]

//! Shared `#![forbid(unsafe_code)]` test harness for `rvisor-kernel-sys` acceptance tests.
//!
//! - On `Linux (aarch64)`, installs a single process-wide [`LinuxHost`] sharing
//!   one [`BackingRegistry`] with [`PtracePlatform`] and `SeccompTrapPlatform` so
//!   live arm64 platform tests and unit/syscall tests coexist in the same test binary with zero
//!   `init_host` conflicts.
//! - On all other targets (`x86_64`, macOS, etc.), installs a page-aligned
//!   `MockHost` with live `AtomicPage` backing, real advancing monotonic/realtime
//!   clocks, console sink capture, and an arm64 instruction-fetching `Arm64MockPlatform`.

use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, RwLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use rvisor_kernel_abi::elf::{
    ELF_MAGIC, ELFCLASS64, ELFDATA2LSB, EM_AARCH64, ET_EXEC, EV_CURRENT, PF_R, PF_X, PT_LOAD,
};
use rvisor_kernel_arch::arm64::{
    ARM64_LAYOUT, Arm64, FpState as Arm64FpState, Regs as Arm64Regs, SVC_0_INSN,
};
use rvisor_kernel_arch::stack::{ELF64_EHDR_SIZE, ELF64_PHDR_SIZE, Elf64Ehdr, Elf64Phdr};
use rvisor_kernel_arch::{AddressSpaceLayout, Arch, ArchKind, Regs as PlatformRegs};
use rvisor_kernel_core::kind::{AddressSpace, Task, ThreadGroup};
use rvisor_kernel_core::{
    Access, DirtyFrames, Exit, GuestRange, Host, HostError, HostRegion, MapSource, Platform,
    PlatformCaps, PlatformError, Prot, RegionId, SpaceId, VcpuConfig, VcpuId, init_host,
};
use rvisor_kernel_frames::{ExtentPool, PAGE_SIZE};
use rvisor_kernel_mm::{MmConfig, MmManager};
use rvisor_kernel_table::{DeferredList, Handle, PrivateOwner, QuiescenceDomain, RegisteredThread};
use rvisor_kernel_task::{SpawnedTask, TaskHandleSet, TaskTables};

pub const PAGE_U64: u64 = PAGE_SIZE as u64;

/// Process-wide unique [`VcpuId`] allocator so parallel tests sharing a single
/// [`PtracePlatform`] never collide on hardcoded `VcpuId(0)`.
pub fn next_vcpu_id() -> VcpuId {
    static NEXT_VCPU_ID: AtomicU32 = AtomicU32::new(1);
    VcpuId(NEXT_VCPU_ID.fetch_add(1, Ordering::Relaxed))
}

/// AArch64 `movz x<rd>, #imm16`.
pub const fn aarch64_movz(rd: u32, imm16: u16) -> u32 {
    0xD280_0000 | ((imm16 as u32) << 5) | (rd & 0x1F)
}

/// AArch64 `mov x0, sp` (`add x0, sp, #0`).
pub const AARCH64_MOV_X0_SP: u32 = 0x9100_03E0;

/// AArch64 `ret` (`ret x30`).
pub const AARCH64_RET: u32 = 0xD65F_03C0;

/// Console sink callback type.
pub type TestConsoleSink = Arc<dyn Fn(&[u8]) + Send + Sync>;

/// RAII guard that serializes console capture across parallel tests in one binary
/// and clears the installed console sink on drop.
pub struct ConsoleCaptureGuard {
    _lock: MutexGuard<'static, ()>,
    clear_fn: fn(),
}

impl Drop for ConsoleCaptureGuard {
    fn drop(&mut self) {
        (self.clear_fn)();
    }
}

fn console_capture_mutex() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

// ============================================================================
// Host-arch <-> Arm64Regs projection for portable arm64 mock platforms
// ============================================================================

#[cfg(not(target_arch = "x86_64"))]
#[inline]
fn platform_to_arm64_regs(regs: &PlatformRegs) -> Arm64Regs {
    *regs
}

#[cfg(not(target_arch = "x86_64"))]
#[inline]
fn apply_arm64_to_platform_regs(dst: &mut PlatformRegs, src: &Arm64Regs) {
    *dst = *src;
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn platform_to_arm64_regs(regs: &PlatformRegs) -> Arm64Regs {
    let mut out = Arm64Regs::default();
    out.pt.x[0] = regs.rdi;
    out.pt.x[1] = regs.rsi;
    out.pt.x[2] = regs.rdx;
    out.pt.x[3] = regs.r10;
    out.pt.x[4] = regs.r8;
    out.pt.x[5] = regs.r9;
    out.pt.x[8] = regs.orig_rax;
    out.pt.x[29] = regs.rbp;
    out.pt.x[30] = regs.r15;
    out.pt.pc = regs.rip;
    out.pt.sp = regs.rsp;
    out.pt.pstate = regs.eflags;
    out.tpidr_el0 = regs.fs_base;
    out.orig_x0 = regs.gs_base;
    out
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn apply_arm64_to_platform_regs(dst: &mut PlatformRegs, src: &Arm64Regs) {
    dst.rdi = src.pt.x[0];
    dst.rsi = src.pt.x[1];
    dst.rdx = src.pt.x[2];
    dst.r10 = src.pt.x[3];
    dst.r8 = src.pt.x[4];
    dst.r9 = src.pt.x[5];
    dst.rax = src.pt.x[0];
    dst.orig_rax = src.pt.x[8];
    dst.rbp = src.pt.x[29];
    dst.r15 = src.pt.x[30];
    dst.rip = src.pt.pc;
    dst.rsp = src.pt.sp;
    dst.eflags = src.pt.pstate;
    dst.fs_base = src.tpidr_el0;
    dst.gs_base = src.orig_x0;
}

// ============================================================================
// Host initialization (LinuxHost on Linux aarch64, MockHost everywhere else)
// ============================================================================

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
mod host_impl {
    use super::*;
    use rvisor_kernel_platform::{BackingRegistry, LinuxHost, PtracePlatform, SeccompTrapPlatform};

    struct Arm64HostState {
        host: &'static LinuxHost,
        platform: Arc<PtracePlatform>,
        registry: Arc<BackingRegistry>,
    }

    fn state() -> &'static Arm64HostState {
        static STATE: OnceLock<Arm64HostState> = OnceLock::new();
        STATE.get_or_init(|| {
            let registry = Arc::new(BackingRegistry::new());
            let host: &'static LinuxHost =
                Box::leak(Box::new(LinuxHost::with_registry(Arc::clone(&registry))));
            let _ = init_host(host);
            let platform = Arc::new(
                PtracePlatform::with_registry(Arc::clone(&registry))
                    .expect("PtracePlatform::with_registry"),
            );
            Arm64HostState {
                host,
                platform,
                registry,
            }
        })
    }

    pub fn ensure_test_host() {
        let _ = state();
    }

    pub fn ptrace_platform() -> Arc<PtracePlatform> {
        Arc::clone(&state().platform)
    }

    /// `None` when the host cannot run `SeccompTrapPlatform` (non-4 KiB host pages).
    pub fn systrap_platform() -> Option<Arc<SeccompTrapPlatform>> {
        static SYSTRAP: OnceLock<Option<Arc<SeccompTrapPlatform>>> = OnceLock::new();
        SYSTRAP
            .get_or_init(|| {
                match SeccompTrapPlatform::with_registry(Arc::clone(&state().registry)) {
                    Ok(p) => Some(Arc::new(p)),
                    Err(PlatformError::Unsupported) => None,
                    Err(err) => panic!("SeccompTrapPlatform::with_registry failed: {err}"),
                }
            })
            .clone()
    }

    pub fn install_console_sink(sink: TestConsoleSink) -> ConsoleCaptureGuard {
        let lock = console_capture_mutex()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        state().host.set_console_sink(Some(sink));
        ConsoleCaptureGuard {
            _lock: lock,
            clear_fn: || state().host.set_console_sink(None),
        }
    }
}

#[cfg(not(all(target_os = "linux", target_arch = "aarch64")))]
mod host_impl {
    use super::*;

    #[repr(C, align(4096))]
    struct AtomicPage([AtomicU8; PAGE_SIZE]);

    impl AtomicPage {
        fn new_zeroed() -> Self {
            Self([const { AtomicU8::new(0) }; PAGE_SIZE])
        }
    }

    pub struct MockHost {
        next_region_id: AtomicU64,
        regions: Mutex<HashMap<RegionId, Arc<Vec<AtomicPage>>>>,
        start_instant: Instant,
        mono_base_nanos: u64,
        console_sink: RwLock<Option<TestConsoleSink>>,
    }

    impl MockHost {
        fn new() -> Self {
            Self {
                next_region_id: AtomicU64::new(1),
                regions: Mutex::new(HashMap::new()),
                start_instant: Instant::now(),
                mono_base_nanos: 10_000_000_000,
                console_sink: RwLock::new(None),
            }
        }

        pub fn set_console_sink(&self, sink: Option<TestConsoleSink>) {
            *self.console_sink.write().unwrap_or_else(|e| e.into_inner()) = sink;
        }

        pub fn read_backing(&self, region: RegionId, offset: u64, dst: &mut [u8]) -> Option<()> {
            let pages = {
                let guard = self.regions.lock().unwrap();
                Arc::clone(guard.get(&region)?)
            };
            let total_len = pages.len() * PAGE_SIZE;
            let off = usize::try_from(offset).ok()?;
            let end = off.checked_add(dst.len())?;
            if end > total_len {
                return None;
            }
            for (i, slot) in dst.iter_mut().enumerate() {
                let abs = off + i;
                let p = abs / PAGE_SIZE;
                let p_off = abs % PAGE_SIZE;
                *slot = pages[p].0[p_off].load(Ordering::Acquire);
            }
            Some(())
        }
    }

    impl Host for MockHost {
        fn page_size(&self) -> usize {
            PAGE_SIZE
        }

        fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError> {
            if len == 0 {
                return Err(HostError::InvalidArgument);
            }
            let page_count = len.div_ceil(PAGE_SIZE);
            let actual_len = page_count
                .checked_mul(PAGE_SIZE)
                .ok_or(HostError::OutOfMemory)?;
            let mut pages = Vec::with_capacity(page_count);
            for _ in 0..page_count {
                pages.push(AtomicPage::new_zeroed());
            }
            let arc = Arc::new(pages);
            let base = arc.as_ptr().expose_provenance();
            let id = RegionId(self.next_region_id.fetch_add(1, Ordering::Relaxed));
            self.regions.lock().unwrap().insert(id, arc);
            Ok(HostRegion {
                id,
                base,
                len: actual_len,
            })
        }

        fn alloc_backing(&self, len: usize) -> Result<HostRegion, HostError> {
            self.alloc_region(len)
        }

        fn map_readonly_private(
            &self,
            _source_id: u64,
            _offset: u64,
            _len: usize,
        ) -> Result<HostRegion, HostError> {
            Err(HostError::Unsupported)
        }

        fn release_region(&self, region: RegionId) -> Result<(), HostError> {
            self.regions
                .lock()
                .unwrap()
                .remove(&region)
                .map(|_| ())
                .ok_or(HostError::NotFound)
        }

        fn discard_pages(
            &self,
            _region: RegionId,
            _page_offset: usize,
            _page_count: usize,
        ) -> Result<(), HostError> {
            Err(HostError::Unsupported)
        }

        fn dirty_pages(
            &self,
            _region: RegionId,
            _page_offset: usize,
            _page_count: usize,
            bitmap_out: &mut [u64],
        ) -> Result<usize, HostError> {
            bitmap_out.fill(0);
            Ok(0)
        }

        fn fill_random(&self, buf: &mut [u8]) -> Result<(), HostError> {
            for (i, b) in buf.iter_mut().enumerate() {
                *b = 0x5Au8.wrapping_add(i as u8);
            }
            Ok(())
        }

        fn monotonic_nanos(&self) -> u64 {
            let elapsed = self.start_instant.elapsed();
            let nanos = u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX);
            self.mono_base_nanos.saturating_add(nanos)
        }

        fn boottime_nanos(&self) -> u64 {
            self.monotonic_nanos()
        }

        fn realtime_nanos(&self) -> u64 {
            let dur = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default();
            u64::try_from(dur.as_nanos()).unwrap_or(u64::MAX)
        }

        fn write_console(&self, bytes: &[u8]) {
            if let Some(sink) = self
                .console_sink
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .cloned()
            {
                sink(bytes);
            }
        }
    }

    pub fn mock_host() -> &'static MockHost {
        static HOST: OnceLock<MockHost> = OnceLock::new();
        let h = HOST.get_or_init(MockHost::new);
        let _ = init_host(h);
        h
    }

    pub fn ensure_test_host() {
        let _ = mock_host();
    }

    pub fn install_console_sink(sink: TestConsoleSink) -> ConsoleCaptureGuard {
        let lock = console_capture_mutex()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        mock_host().set_console_sink(Some(sink));
        ConsoleCaptureGuard {
            _lock: lock,
            clear_fn: || mock_host().set_console_sink(None),
        }
    }
}

pub use host_impl::{ensure_test_host, install_console_sink};

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
pub use host_impl::{ptrace_platform, systrap_platform};

#[cfg(not(all(target_os = "linux", target_arch = "aarch64")))]
pub use host_impl::mock_host;

// ============================================================================
// Portable StubPlatform (works with BOTH LinuxHost & MockHost)
// ============================================================================

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct MappedPageMeta {
    pub region: RegionId,
    pub offset: u64,
    pub prot: Prot,
}

pub struct StubAddressSpace {
    pages: RwLock<BTreeMap<u64, MappedPageMeta>>,
}

impl StubAddressSpace {
    fn new() -> Self {
        Self {
            pages: RwLock::new(BTreeMap::new()),
        }
    }

    pub fn lookup_page(&self, page_va: u64) -> Option<MappedPageMeta> {
        self.pages.read().unwrap().get(&page_va).copied()
    }
}

pub type ScriptStep = Box<dyn FnMut(&StubAddressSpace, &mut Arm64Regs) -> Exit + Send>;

struct StubVcpuState {
    steps: VecDeque<ScriptStep>,
    repeating_step: Option<ScriptStep>,
}

struct StubVcpuEntry {
    script: Mutex<StubVcpuState>,
    fp: Mutex<[u8; Arm64FpState::SIZE]>,
}

impl StubVcpuEntry {
    fn new() -> Self {
        Self {
            script: Mutex::new(StubVcpuState {
                steps: VecDeque::new(),
                repeating_step: None,
            }),
            fp: Mutex::new([0u8; Arm64FpState::SIZE]),
        }
    }
}

struct KickSlot {
    kicked: Mutex<bool>,
    cv: Condvar,
}

impl KickSlot {
    fn new() -> Self {
        Self {
            kicked: Mutex::new(false),
            cv: Condvar::new(),
        }
    }

    fn latch(&self) {
        let mut g = self.kicked.lock().unwrap();
        *g = true;
        self.cv.notify_all();
    }

    fn take(&self) -> bool {
        let mut g = self.kicked.lock().unwrap();
        let was = *g;
        *g = false;
        was
    }

    fn wait_kicked(&self) {
        let mut g = self.kicked.lock().unwrap();
        while !*g {
            g = self.cv.wait(g).unwrap();
        }
        *g = false;
    }
}

/// Host-agnostic arm64 [`Platform`] for unit, syscall, and scripted run-loop tests.
///
/// Works cleanly alongside BOTH `LinuxHost` (on arm64 Linux) and `MockHost`
/// (on x86-64 / macOS).
pub struct StubPlatform {
    layout: AddressSpaceLayout,
    next_space_id: AtomicU64,
    spaces: RwLock<HashMap<SpaceId, Arc<StubAddressSpace>>>,
    vcpus: RwLock<HashMap<VcpuId, Arc<StubVcpuEntry>>>,
    kicks: RwLock<HashMap<VcpuId, Arc<KickSlot>>>,
    wait_on_empty_script: AtomicBool,
}

impl StubPlatform {
    pub fn new_arm64() -> Arc<Self> {
        Arc::new(Self {
            layout: ARM64_LAYOUT,
            next_space_id: AtomicU64::new(1),
            spaces: RwLock::new(HashMap::new()),
            vcpus: RwLock::new(HashMap::new()),
            kicks: RwLock::new(HashMap::new()),
            wait_on_empty_script: AtomicBool::new(false),
        })
    }

    pub fn set_wait_on_empty_script(&self, wait: bool) {
        self.wait_on_empty_script.store(wait, Ordering::Release);
    }

    /// Block until [`Platform::kick`] is called for `id` (consuming any latched kick).
    pub fn wait_for_kick(&self, id: VcpuId) {
        self.kick_slot(id).wait_kicked();
    }

    /// Enqueue a scripted step for `vcpu`.
    pub fn push_step<F>(&self, vcpu: VcpuId, f: F)
    where
        F: FnMut(&StubAddressSpace, &mut Arm64Regs) -> Exit + Send + 'static,
    {
        let entry = self
            .vcpus
            .read()
            .unwrap()
            .get(&vcpu)
            .cloned()
            .expect("valid StubPlatform VcpuId");
        entry.script.lock().unwrap().steps.push_back(Box::new(f));
    }

    /// Install a repeating fallback step invoked whenever `vcpu`'s step queue is empty.
    pub fn set_repeating_step<F>(&self, vcpu: VcpuId, f: F)
    where
        F: FnMut(&StubAddressSpace, &mut Arm64Regs) -> Exit + Send + 'static,
    {
        let entry = self
            .vcpus
            .read()
            .unwrap()
            .get(&vcpu)
            .cloned()
            .expect("valid StubPlatform VcpuId");
        entry.script.lock().unwrap().repeating_step = Some(Box::new(f));
    }

    /// Read the live FP/SIMD state currently held by `vcpu`.
    pub fn read_fp_state(&self, vcpu: VcpuId) -> Arm64FpState {
        let mut buf = [0u8; Arm64FpState::SIZE];
        self.get_fp_state(vcpu, &mut buf).expect("get_fp_state");
        Arm64FpState::from_le_bytes(&buf)
    }

    fn kick_slot(&self, id: VcpuId) -> Arc<KickSlot> {
        let mut guard = self.kicks.write().unwrap();
        Arc::clone(guard.entry(id).or_insert_with(|| Arc::new(KickSlot::new())))
    }

    fn get_space(&self, space: SpaceId) -> Result<Arc<StubAddressSpace>, PlatformError> {
        self.spaces
            .read()
            .unwrap()
            .get(&space)
            .cloned()
            .ok_or(PlatformError::InvalidArgument)
    }

    fn get_vcpu(&self, vcpu: VcpuId) -> Result<Arc<StubVcpuEntry>, PlatformError> {
        self.vcpus
            .read()
            .unwrap()
            .get(&vcpu)
            .cloned()
            .ok_or(PlatformError::InvalidArgument)
    }

    fn validate_range(&self, at: GuestRange, allow_trampoline: bool) -> Result<(), PlatformError> {
        if at.len == 0 || !at.is_page_aligned(self.layout.page_size) || at.end().is_none() {
            return Err(PlatformError::InvalidAddress);
        }
        if allow_trampoline
            && at.start == self.layout.sigreturn_trampoline_page
            && at.len == self.layout.page_size
        {
            return Ok(());
        }
        if self.layout.is_user_mappable(at.start, at.len) {
            Ok(())
        } else {
            Err(PlatformError::InvalidAddress)
        }
    }
}

impl Platform for StubPlatform {
    fn caps(&self) -> PlatformCaps {
        PlatformCaps {
            arch: ArchKind::Arm64,
            cpu_feature_masking: false,
            native_dirty_tracking: false,
            precise_fault_access: false,
            device_mapping: false,
            vcpu_thread_movable: true,
            fp_state: Arm64::DEFAULT_FP_LAYOUT,
        }
    }

    fn layout(&self) -> AddressSpaceLayout {
        self.layout
    }

    fn new_address_space(&self) -> Result<SpaceId, PlatformError> {
        let id = SpaceId(self.next_space_id.fetch_add(1, Ordering::Relaxed));
        self.spaces
            .write()
            .unwrap()
            .insert(id, Arc::new(StubAddressSpace::new()));
        Ok(id)
    }

    fn destroy_address_space(&self, space: SpaceId) -> Result<(), PlatformError> {
        self.spaces
            .write()
            .unwrap()
            .remove(&space)
            .map(|_| ())
            .ok_or(PlatformError::InvalidArgument)
    }

    fn new_vcpu(&self, cfg: &VcpuConfig) -> Result<VcpuId, PlatformError> {
        let mut map = self.vcpus.write().unwrap();
        if map.contains_key(&cfg.id) {
            return Err(PlatformError::InvalidArgument);
        }
        let _ = self.kick_slot(cfg.id);
        map.insert(cfg.id, Arc::new(StubVcpuEntry::new()));
        Ok(cfg.id)
    }

    fn destroy_vcpu(&self, vcpu: VcpuId) -> Result<(), PlatformError> {
        self.vcpus
            .write()
            .unwrap()
            .remove(&vcpu)
            .map(|_| ())
            .ok_or(PlatformError::InvalidArgument)
    }

    fn map(
        &self,
        space: SpaceId,
        at: GuestRange,
        src: MapSource,
        prot: Prot,
    ) -> Result<(), PlatformError> {
        let space = self.get_space(space)?;
        self.validate_range(at, true)?;
        let MapSource::Extents(run) = src else {
            return Err(PlatformError::Unsupported);
        };
        let mut pages = space.pages.write().unwrap();
        let page_count = at.len / self.layout.page_size;
        for p in 0..page_count {
            let va = at.start + p * self.layout.page_size;
            pages.insert(
                va,
                MappedPageMeta {
                    region: run.region,
                    offset: run.offset + p * self.layout.page_size,
                    prot,
                },
            );
        }
        Ok(())
    }

    fn protect(&self, space: SpaceId, at: GuestRange, prot: Prot) -> Result<(), PlatformError> {
        let space = self.get_space(space)?;
        self.validate_range(at, false)?;
        let mut pages = space.pages.write().unwrap();
        let page_count = at.len / self.layout.page_size;
        for p in 0..page_count {
            let va = at.start + p * self.layout.page_size;
            if let Some(entry) = pages.get_mut(&va) {
                entry.prot = prot;
            }
        }
        Ok(())
    }

    fn unmap(&self, space: SpaceId, at: GuestRange) -> Result<(), PlatformError> {
        let space = self.get_space(space)?;
        self.validate_range(at, true)?;
        let mut pages = space.pages.write().unwrap();
        let page_count = at.len / self.layout.page_size;
        for p in 0..page_count {
            let va = at.start + p * self.layout.page_size;
            pages.remove(&va);
        }
        Ok(())
    }

    fn run(
        &self,
        vcpu: VcpuId,
        space: SpaceId,
        regs: &mut PlatformRegs,
    ) -> Result<Exit, PlatformError> {
        let space = self.get_space(space)?;
        let entry = self.get_vcpu(vcpu)?;
        let slot = self.kick_slot(vcpu);
        if slot.take() {
            return Ok(Exit::Kicked);
        }
        let mut arm_regs = platform_to_arm64_regs(regs);
        let popped = entry.script.lock().unwrap().steps.pop_front();
        if let Some(mut step) = popped {
            let exit = step(&space, &mut arm_regs);
            apply_arm64_to_platform_regs(regs, &arm_regs);
            return Ok(exit);
        }
        {
            let mut guard = entry.script.lock().unwrap();
            if let Some(step) = guard.repeating_step.as_mut() {
                let exit = step(&space, &mut arm_regs);
                apply_arm64_to_platform_regs(regs, &arm_regs);
                return Ok(exit);
            }
        }
        if self.wait_on_empty_script.load(Ordering::Acquire) {
            slot.wait_kicked();
            return Ok(Exit::Kicked);
        }
        Ok(Exit::Kicked)
    }

    fn get_fp_state(&self, vcpu: VcpuId, out: &mut [u8]) -> Result<(), PlatformError> {
        if out.len() < Arm64FpState::SIZE {
            return Err(PlatformError::InvalidArgument);
        }
        let entry = self.get_vcpu(vcpu)?;
        let fp = entry.fp.lock().unwrap();
        out[..Arm64FpState::SIZE].copy_from_slice(&*fp);
        Ok(())
    }

    fn set_fp_state(&self, vcpu: VcpuId, data: &[u8]) -> Result<(), PlatformError> {
        if data.len() < Arm64FpState::SIZE {
            return Err(PlatformError::InvalidArgument);
        }
        let entry = self.get_vcpu(vcpu)?;
        let mut fp = entry.fp.lock().unwrap();
        fp.copy_from_slice(&data[..Arm64FpState::SIZE]);
        Ok(())
    }

    fn kick(&self, vcpu: VcpuId) -> Result<(), PlatformError> {
        self.kick_slot(vcpu).latch();
        Ok(())
    }

    fn set_dirty_tracking(&self, _enabled: bool) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
    }

    fn take_dirty(&self) -> Option<DirtyFrames> {
        None
    }
}

// ============================================================================
// Instruction-fetching Arm64MockPlatform for non-arm64 hosts (x86_64 / macOS)
// ============================================================================

#[cfg(not(all(target_os = "linux", target_arch = "aarch64")))]
pub struct Arm64MockPlatform {
    host: &'static host_impl::MockHost,
    layout: AddressSpaceLayout,
    next_space_id: AtomicU64,
    spaces: RwLock<HashMap<SpaceId, Arc<StubAddressSpace>>>,
    vcpus: RwLock<HashMap<VcpuId, Arc<Mutex<[u8; Arm64FpState::SIZE]>>>>,
    kicks: RwLock<HashMap<VcpuId, Arc<KickSlot>>>,
}

#[cfg(not(all(target_os = "linux", target_arch = "aarch64")))]
impl Arm64MockPlatform {
    pub fn new(host: &'static host_impl::MockHost) -> Arc<Self> {
        Arc::new(Self {
            host,
            layout: ARM64_LAYOUT,
            next_space_id: AtomicU64::new(1),
            spaces: RwLock::new(HashMap::new()),
            vcpus: RwLock::new(HashMap::new()),
            kicks: RwLock::new(HashMap::new()),
        })
    }

    fn kick_slot(&self, id: VcpuId) -> Arc<KickSlot> {
        let mut guard = self.kicks.write().unwrap();
        Arc::clone(guard.entry(id).or_insert_with(|| Arc::new(KickSlot::new())))
    }

    fn get_space(&self, space: SpaceId) -> Result<Arc<StubAddressSpace>, PlatformError> {
        self.spaces
            .read()
            .unwrap()
            .get(&space)
            .cloned()
            .ok_or(PlatformError::InvalidArgument)
    }

    fn get_vcpu_fp(
        &self,
        vcpu: VcpuId,
    ) -> Result<Arc<Mutex<[u8; Arm64FpState::SIZE]>>, PlatformError> {
        self.vcpus
            .read()
            .unwrap()
            .get(&vcpu)
            .cloned()
            .ok_or(PlatformError::InvalidArgument)
    }

    /// Read a little-endian 32-bit AArch64 instruction from a mapped `Prot::EXEC` page.
    pub fn fetch_insn(&self, space: SpaceId, pc: u64) -> Result<u32, Exit> {
        let space = self.get_space(space).map_err(|_| Exit::Fault {
            addr: pc,
            access: Access::EXEC,
        })?;
        self.fetch_insn_space(&space, pc)
    }

    fn fetch_insn_space(&self, space: &StubAddressSpace, pc: u64) -> Result<u32, Exit> {
        let page_va = pc & !(self.layout.page_size - 1);
        let page_off = pc - page_va;
        let Some(meta) = space.lookup_page(page_va) else {
            return Err(Exit::Fault {
                addr: pc,
                access: Access::EXEC,
            });
        };
        if !meta.prot.exec() {
            return Err(Exit::Fault {
                addr: pc,
                access: Access::EXEC,
            });
        }
        let mut bytes = [0u8; 4];
        self.host
            .read_backing(meta.region, meta.offset + page_off, &mut bytes)
            .ok_or(Exit::Fault {
                addr: pc,
                access: Access::EXEC,
            })?;
        Ok(u32::from_le_bytes(bytes))
    }
}

#[cfg(not(all(target_os = "linux", target_arch = "aarch64")))]
impl Platform for Arm64MockPlatform {
    fn caps(&self) -> PlatformCaps {
        PlatformCaps {
            arch: ArchKind::Arm64,
            cpu_feature_masking: false,
            native_dirty_tracking: false,
            precise_fault_access: false,
            device_mapping: false,
            vcpu_thread_movable: true,
            fp_state: Arm64::DEFAULT_FP_LAYOUT,
        }
    }

    fn layout(&self) -> AddressSpaceLayout {
        self.layout
    }

    fn new_address_space(&self) -> Result<SpaceId, PlatformError> {
        let id = SpaceId(self.next_space_id.fetch_add(1, Ordering::Relaxed));
        self.spaces
            .write()
            .unwrap()
            .insert(id, Arc::new(StubAddressSpace::new()));
        Ok(id)
    }

    fn destroy_address_space(&self, space: SpaceId) -> Result<(), PlatformError> {
        self.spaces
            .write()
            .unwrap()
            .remove(&space)
            .map(|_| ())
            .ok_or(PlatformError::InvalidArgument)
    }

    fn new_vcpu(&self, cfg: &VcpuConfig) -> Result<VcpuId, PlatformError> {
        let mut map = self.vcpus.write().unwrap();
        if map.contains_key(&cfg.id) {
            return Err(PlatformError::InvalidArgument);
        }
        let _ = self.kick_slot(cfg.id);
        map.insert(cfg.id, Arc::new(Mutex::new([0u8; Arm64FpState::SIZE])));
        Ok(cfg.id)
    }

    fn destroy_vcpu(&self, vcpu: VcpuId) -> Result<(), PlatformError> {
        self.vcpus
            .write()
            .unwrap()
            .remove(&vcpu)
            .map(|_| ())
            .ok_or(PlatformError::InvalidArgument)
    }

    fn map(
        &self,
        space: SpaceId,
        at: GuestRange,
        src: MapSource,
        prot: Prot,
    ) -> Result<(), PlatformError> {
        let space = self.get_space(space)?;
        let MapSource::Extents(run) = src else {
            return Err(PlatformError::Unsupported);
        };
        let mut pages = space.pages.write().unwrap();
        let page_count = at.len / self.layout.page_size;
        for p in 0..page_count {
            let va = at.start + p * self.layout.page_size;
            pages.insert(
                va,
                MappedPageMeta {
                    region: run.region,
                    offset: run.offset + p * self.layout.page_size,
                    prot,
                },
            );
        }
        Ok(())
    }

    fn protect(&self, space: SpaceId, at: GuestRange, prot: Prot) -> Result<(), PlatformError> {
        let space = self.get_space(space)?;
        let mut pages = space.pages.write().unwrap();
        let page_count = at.len / self.layout.page_size;
        for p in 0..page_count {
            let va = at.start + p * self.layout.page_size;
            if let Some(entry) = pages.get_mut(&va) {
                entry.prot = prot;
            }
        }
        Ok(())
    }

    fn unmap(&self, space: SpaceId, at: GuestRange) -> Result<(), PlatformError> {
        let space = self.get_space(space)?;
        let mut pages = space.pages.write().unwrap();
        let page_count = at.len / self.layout.page_size;
        for p in 0..page_count {
            let va = at.start + p * self.layout.page_size;
            pages.remove(&va);
        }
        Ok(())
    }

    fn run(
        &self,
        vcpu: VcpuId,
        space: SpaceId,
        regs: &mut PlatformRegs,
    ) -> Result<Exit, PlatformError> {
        let space = self.get_space(space)?;
        let _ = self.get_vcpu_fp(vcpu)?;
        let slot = self.kick_slot(vcpu);
        let mut arm_regs = platform_to_arm64_regs(regs);
        loop {
            if slot.take() {
                apply_arm64_to_platform_regs(regs, &arm_regs);
                return Ok(Exit::Kicked);
            }
            let pc = arm_regs.pt.pc;
            let insn = match self.fetch_insn_space(&space, pc) {
                Ok(w) => w,
                Err(fault) => {
                    apply_arm64_to_platform_regs(regs, &arm_regs);
                    return Ok(fault);
                }
            };
            arm_regs.pt.pc = pc.wrapping_add(4);

            if insn == SVC_0_INSN {
                apply_arm64_to_platform_regs(regs, &arm_regs);
                return Ok(Exit::Syscall);
            }
            if insn == AARCH64_MOV_X0_SP {
                arm_regs.pt.x[0] = arm_regs.pt.sp;
                continue;
            }
            if insn == AARCH64_RET {
                arm_regs.pt.pc = arm_regs.pt.x[30];
                continue;
            }
            // Decode `movz Xd, #imm16` (hw=00): top 11 bits == 0b1101_0010_100
            if (insn & 0xFFE0_0000) == 0xD280_0000 {
                let rd = (insn & 0x1F) as usize;
                let imm16 = ((insn >> 5) & 0xFFFF) as u64;
                if rd < 31 {
                    arm_regs.pt.x[rd] = imm16;
                }
                continue;
            }
            apply_arm64_to_platform_regs(regs, &arm_regs);
            return Err(PlatformError::Unsupported);
        }
    }

    fn get_fp_state(&self, vcpu: VcpuId, out: &mut [u8]) -> Result<(), PlatformError> {
        if out.len() < Arm64FpState::SIZE {
            return Err(PlatformError::InvalidArgument);
        }
        let fp = self.get_vcpu_fp(vcpu)?;
        let guard = fp.lock().unwrap();
        out[..Arm64FpState::SIZE].copy_from_slice(&*guard);
        Ok(())
    }

    fn set_fp_state(&self, vcpu: VcpuId, data: &[u8]) -> Result<(), PlatformError> {
        if data.len() < Arm64FpState::SIZE {
            return Err(PlatformError::InvalidArgument);
        }
        let fp = self.get_vcpu_fp(vcpu)?;
        let mut guard = fp.lock().unwrap();
        guard.copy_from_slice(&data[..Arm64FpState::SIZE]);
        Ok(())
    }

    fn kick(&self, vcpu: VcpuId) -> Result<(), PlatformError> {
        self.kick_slot(vcpu).latch();
        Ok(())
    }

    fn set_dirty_tracking(&self, _enabled: bool) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
    }

    fn take_dirty(&self) -> Option<DirtyFrames> {
        None
    }
}

// ============================================================================
// Fixture & ELF builders + KernelTestEnv helper
// ============================================================================

/// Locate and read a built musl-static arm64 gate fixture (`spinloop` or `spinloop-raw-sigaction`).
///
/// Checks `RVISOR_FIXTURES_DIR` and `target/fixtures/aarch64-linux-musl/` first;
/// if the fixture has not been prebuilt (for example under plain `cargo test --workspace`
/// before `cargo xtask fixtures` runs), compiles it on demand with `rustc` into a
/// fresh per-process temporary file and cleans up the temp file before returning.
pub fn load_arm64_fixture(name: &str) -> Vec<u8> {
    if let Some(dir) = std::env::var_os("RVISOR_FIXTURES_DIR") {
        let p = PathBuf::from(dir).join(name);
        if p.is_file() {
            return fs::read(&p)
                .unwrap_or_else(|e| panic!("failed to read fixture {}: {e}", p.display()));
        }
    }
    let workspace_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root")
        .to_path_buf();
    let fallback = workspace_root
        .join("target")
        .join("fixtures")
        .join("aarch64-linux-musl")
        .join(name);
    if fallback.is_file() {
        return fs::read(&fallback).unwrap_or_else(|e| {
            panic!(
                "failed to read arm64 fixture `{name}` from {}: {e}",
                fallback.display()
            )
        });
    }

    let src_rel = match name {
        "spinloop" => "fixtures/spinloop.rs",
        "spinloop-raw-sigaction" => "fixtures/spinloop_raw_sigaction.rs",
        other => panic!(
            "unknown arm64 fixture `{other}` and {} does not exist (run `cargo xtask fixtures`)",
            fallback.display()
        ),
    };
    let src = workspace_root.join(src_rel);
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_out = std::env::temp_dir().join(format!(
        "rvisor-sys-fixture-{name}-{}-{seq}",
        std::process::id()
    ));

    let status = std::process::Command::new("rustc")
        .current_dir(&workspace_root)
        .args([
            "--edition=2024",
            "--target",
            "aarch64-unknown-linux-musl",
            "-C",
            "linker=rust-lld",
            "-C",
            "target-feature=+crt-static",
            "-C",
            "relocation-model=static",
            "-O",
            "-o",
        ])
        .arg(&tmp_out)
        .arg(&src)
        .status()
        .unwrap_or_else(|e| {
            panic!(
                "failed to invoke rustc to build arm64 fixture `{name}` (run `cargo xtask fixtures`): {e}"
            )
        });
    let bytes = if status.success() {
        fs::read(&tmp_out)
    } else {
        let _ = fs::remove_file(&tmp_out);
        panic!(
            "arm64 fixture `{name}` missing at {} and on-demand rustc build exited with {status} (run `cargo xtask fixtures`)",
            fallback.display()
        );
    };
    let _ = fs::remove_file(&tmp_out);
    bytes.unwrap_or_else(|e| panic!("failed to read compiled fixture `{name}`: {e}"))
}

/// Build a valid static `ET_EXEC` arm64 ELF64 binary containing `code` at `entry_vaddr`.
pub fn build_minimal_arm64_elf(code: &[u32], entry_vaddr: u64) -> Vec<u8> {
    let page_base = entry_vaddr & !(PAGE_U64 - 1);
    let code_off = (entry_vaddr - page_base) as usize;
    assert!(
        code_off >= ELF64_EHDR_SIZE + ELF64_PHDR_SIZE,
        "entry_vaddr page offset must sit after ELF64 header + 1 phdr"
    );
    let total_len = code_off + code.len() * 4;
    let mut img = vec![0u8; total_len];

    let mut e_ident = [0u8; 16];
    e_ident[0..4].copy_from_slice(&ELF_MAGIC);
    e_ident[4] = ELFCLASS64;
    e_ident[5] = ELFDATA2LSB;
    e_ident[6] = EV_CURRENT;

    let ehdr = Elf64Ehdr {
        e_ident,
        e_type: ET_EXEC,
        e_machine: EM_AARCH64,
        e_version: u32::from(EV_CURRENT),
        e_entry: entry_vaddr,
        e_phoff: ELF64_EHDR_SIZE as u64,
        e_shoff: 0,
        e_flags: 0,
        e_ehsize: ELF64_EHDR_SIZE as u16,
        e_phentsize: ELF64_PHDR_SIZE as u16,
        e_phnum: 1,
        e_shentsize: 0,
        e_shnum: 0,
        e_shstrndx: 0,
    };
    img[0..ELF64_EHDR_SIZE].copy_from_slice(&ehdr.to_bytes());

    let phdr = Elf64Phdr {
        p_type: PT_LOAD,
        p_flags: PF_R | PF_X,
        p_offset: 0,
        p_vaddr: page_base,
        p_paddr: page_base,
        p_filesz: total_len as u64,
        p_memsz: total_len as u64,
        p_align: PAGE_U64,
    };
    img[ELF64_EHDR_SIZE..ELF64_EHDR_SIZE + ELF64_PHDR_SIZE].copy_from_slice(&phdr.to_bytes());

    for (i, &insn) in code.iter().enumerate() {
        let off = code_off + i * 4;
        img[off..off + 4].copy_from_slice(&insn.to_le_bytes());
    }
    img
}

/// Complete single-task kernel test environment (`ExtentPool` + `TaskTables` + `MmManager`).
pub struct TestKernelEnv<P: Platform> {
    pub quiescence: Arc<QuiescenceDomain>,
    pub pool: Arc<ExtentPool>,
    pub platform: Arc<P>,
    pub tasks: Arc<TaskTables>,
    pub mm: MmManager<P>,
    pub thread: RegisteredThread,
    pub as_handle: Handle<AddressSpace>,
    pub task: Handle<Task>,
    pub thread_group: Handle<ThreadGroup>,
    pub owner: Option<PrivateOwner<Task>>,
    pub tid: u32,
    pub tgid: u32,
    pub deferred: DeferredList,
}

impl TestKernelEnv<StubPlatform> {
    pub fn new_stub() -> Self {
        ensure_test_host();
        Self::with_platform(StubPlatform::new_arm64())
    }
}

impl<P: Platform> TestKernelEnv<P> {
    pub fn with_platform(platform: Arc<P>) -> Self {
        ensure_test_host();
        let quiescence = QuiescenceDomain::new();
        let pool = Arc::new(ExtentPool::new());
        let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).expect("TaskTables::new"));
        let mm = MmManager::new(
            tasks.table_set(),
            Arc::clone(&pool),
            Arc::clone(&platform),
            MmConfig::default(),
        )
        .expect("MmManager::new");
        let thread = quiescence.register();
        let as_handle = mm
            .create_address_space(&thread)
            .expect("create_address_space");

        let SpawnedTask {
            task,
            thread_group,
            owner,
            tid,
            tgid,
        } = tasks
            .spawn_init_process(
                &thread,
                TaskHandleSet {
                    address_space: as_handle,
                    ..TaskHandleSet::default()
                },
            )
            .expect("spawn_init_process");

        Self {
            quiescence,
            pool,
            platform,
            tasks,
            mm,
            thread,
            as_handle,
            task,
            thread_group,
            owner: Some(owner),
            tid,
            tgid,
            deferred: DeferredList::new(),
        }
    }

    pub fn owner_ref(&self) -> &PrivateOwner<Task> {
        self.owner.as_ref().expect("owner active")
    }

    pub fn owner_mut(&mut self) -> &mut PrivateOwner<Task> {
        self.owner.as_mut().expect("owner active")
    }

    pub fn make_ctx(&mut self) -> rvisor_kernel_sys::SyscallCtx<'_> {
        rvisor_kernel_sys::SyscallCtx {
            mm: &self.mm,
            tasks: &self.tasks,
            owner: self.owner.as_mut().expect("owner active"),
            thread_group: self.thread_group,
            address_space: self.as_handle,
            thread: &mut self.thread,
            deferred: &mut self.deferred,
            syscall_nr: 0,
            orig_arg0: 0,
            fp_restored: false,
            vfs: None,
            fd_table: None,
            fs_ctx: None,
            net: None,
        }
    }

    pub fn teardown(mut self) {
        if let Some(owner) = self.owner.take() {
            self.tasks.exit_task(owner, 0, &self.thread);
        }
        let _ = self
            .tasks
            .reap_thread_group(self.thread_group, &self.thread, &mut self.deferred);
        self.tasks
            .drain_deferred_list(&mut self.deferred, &self.thread, |_| {});
        let _ = self.mm.destroy_address_space(&self.thread, self.as_handle);
        drop(self.mm);
        assert_eq!(self.pool.live_frames(), 0, "no ExtentPool frames leaked");
    }
}
