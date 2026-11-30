#![forbid(unsafe_code)]
#![allow(dead_code)]

//! 100% safe (`#![forbid(unsafe_code)]`) page-aligned `MockHost` and realistic
//! `MockPlatform` for `rvisor-kernel-mm` acceptance and stress tests.
//!
//! `MockHost` backs every allocated region with 4096-byte-aligned `AtomicPage`s
//! inside `Arc<Vec<AtomicPage>>`, allowing `rvisor-kernel-table`, `rvisor-kernel-frames`,
//! and `MockPlatform` to share live backing memory safely with zero `unsafe` and
//! full teardown leak verification.

use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard};

use rvisor_kernel_arch::arm64::{ARM64_LAYOUT, Arm64};
use rvisor_kernel_arch::{ActiveArch, AddressSpaceLayout, Arch, ArchKind, Regs};
use rvisor_kernel_core::{
    Access, DirtyFrames, Exit, GuestRange, Host, HostError, HostRegion, LockLevel, MapSource,
    Platform, PlatformCaps, PlatformError, Prot, RegionId, SpaceId, VcpuConfig, VcpuId, init_host,
};
use rvisor_kernel_frames::PAGE_SIZE;
use rvisor_kernel_table::{held_lock_count, is_holding_lock_level, max_held_lock_level};

const PAGE_SIZE_U64: u64 = PAGE_SIZE as u64;

#[repr(C, align(4096))]
struct AtomicPage([AtomicU8; PAGE_SIZE]);

impl AtomicPage {
    fn new_zeroed() -> Self {
        Self([const { AtomicU8::new(0) }; PAGE_SIZE])
    }
}

/// Safe, page-aligned mock [`Host`] backing live regions for `rvisor-kernel-mm` tests.
pub struct MockHost {
    next_region_id: AtomicU64,
    alloc_calls: AtomicU64,
    release_calls: AtomicU64,
    regions: Mutex<HashMap<RegionId, Arc<Vec<AtomicPage>>>>,
    test_gate: RwLock<()>,
}

impl MockHost {
    fn new() -> Self {
        Self {
            next_region_id: AtomicU64::new(1),
            alloc_calls: AtomicU64::new(0),
            release_calls: AtomicU64::new(0),
            regions: Mutex::new(HashMap::new()),
            test_gate: RwLock::new(()),
        }
    }

    pub fn shared_guard(&self) -> RwLockReadGuard<'_, ()> {
        self.test_gate.read().unwrap()
    }

    pub fn exclusive_guard(&self) -> RwLockWriteGuard<'_, ()> {
        self.test_gate.write().unwrap()
    }

    pub fn live_region_count(&self) -> usize {
        self.regions.lock().unwrap().len()
    }

    /// Read bytes directly from a live host backing region (simulating hardware DMA / guest CPU).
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

    /// Write bytes directly into a live host backing region (simulating guest CPU store).
    pub fn write_backing(&self, region: RegionId, offset: u64, src: &[u8]) -> Option<()> {
        let pages = {
            let guard = self.regions.lock().unwrap();
            Arc::clone(guard.get(&region)?)
        };
        let total_len = pages.len() * PAGE_SIZE;
        let off = usize::try_from(offset).ok()?;
        let end = off.checked_add(src.len())?;
        if end > total_len {
            return None;
        }
        for (i, &byte) in src.iter().enumerate() {
            let abs = off + i;
            let p = abs / PAGE_SIZE;
            let p_off = abs % PAGE_SIZE;
            pages[p].0[p_off].store(byte, Ordering::Release);
        }
        Some(())
    }
}

impl Host for MockHost {
    fn page_size(&self) -> usize {
        PAGE_SIZE
    }

    fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError> {
        self.alloc_calls.fetch_add(1, Ordering::Relaxed);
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
        self.release_calls.fetch_add(1, Ordering::Relaxed);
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
        buf.fill(0x5A);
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

    fn write_console(&self, _bytes: &[u8]) {}
}

static MOCK_HOST: OnceLock<MockHost> = OnceLock::new();

pub fn mock_host() -> &'static MockHost {
    let h = MOCK_HOST.get_or_init(MockHost::new);
    let _ = init_host(h);
    h
}

// ---------------------------------------------------------------------------
// Realistic MockPlatform with real page table, live MockHost memory access,
// simulated guest CPU ops, and LockLevel assertion recording!
// ---------------------------------------------------------------------------

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum PlatformOpKind {
    Map,
    Protect,
    Unmap,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct PlatformOpEvent {
    pub kind: PlatformOpKind,
    pub range: GuestRange,
    pub prot: Option<Prot>,
    pub region: Option<RegionId>,
    pub held_locks: usize,
    pub holding_mapping_lock: bool,
    pub holding_active_lock: bool,
    pub max_held_level: Option<LockLevel>,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct MappedPage {
    pub region: RegionId,
    pub offset: u64,
    pub prot: Prot,
    /// `MapSource::Device` id (then `region` is the default and `offset` the device offset).
    pub device: Option<u32>,
}

pub struct MockAddressSpace {
    pages: RwLock<BTreeMap<u64, MappedPage>>,
}

impl MockAddressSpace {
    fn new() -> Self {
        Self {
            pages: RwLock::new(BTreeMap::new()),
        }
    }

    pub fn lookup_page(&self, page_va: u64) -> Option<MappedPage> {
        self.pages.read().unwrap().get(&page_va).copied()
    }

    pub fn mapped_page_count(&self) -> usize {
        self.pages.read().unwrap().len()
    }
}

/// Simulated guest CPU instruction executed by [`MockPlatform::run`].
#[derive(Clone, Debug)]
pub enum GuestOp {
    /// Guest loads a little-endian `u64` at `addr`, writing it into the return register.
    ReadU64(u64),
    /// Guest stores a little-endian `u64` `value` at `addr`.
    WriteU64(u64, u64),
    /// Guest fetches `len` instruction bytes from `addr`, checking `Prot::EXEC` and recording them.
    ExecFetch { addr: u64, len: usize },
}

pub struct MockVcpu {
    pub id: VcpuId,
    pub program: VecDeque<GuestOp>,
    pub fetched_insn_bytes: Vec<u8>,
}

pub struct MockPlatform {
    host: &'static MockHost,
    caps: PlatformCaps,
    layout: AddressSpaceLayout,
    next_space_id: AtomicU64,
    spaces: RwLock<HashMap<SpaceId, Arc<MockAddressSpace>>>,
    vcpus: RwLock<HashMap<VcpuId, Mutex<MockVcpu>>>,
    events: Mutex<Vec<PlatformOpEvent>>,
    enforce_no_mapping_lock: AtomicBool,
    /// Runs once inside the next `MapSource::Device` map, as a second guest thread would.
    on_device_map: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Makes the next `MapSource::Device` map fail, as a driver refusing the descriptor.
    pub fail_next_device_map: AtomicBool,
}

impl MockPlatform {
    /// Create a mock arm64 `ptrace`-style platform (`precise_fault_access == false`,
    /// reporting `Access::UNKNOWN` on all page faults).
    pub fn new_arm64_ptrace(host: &'static MockHost) -> Arc<Self> {
        Arc::new(Self {
            host,
            caps: PlatformCaps {
                arch: ArchKind::Arm64,
                cpu_feature_masking: false,
                native_dirty_tracking: false,
                precise_fault_access: false,
                device_mapping: false,
                vcpu_thread_movable: true,
                fp_state: Arm64::DEFAULT_FP_LAYOUT,
            },
            layout: ARM64_LAYOUT,
            next_space_id: AtomicU64::new(1),
            spaces: RwLock::new(HashMap::new()),
            vcpus: RwLock::new(HashMap::new()),
            events: Mutex::new(Vec::new()),
            enforce_no_mapping_lock: AtomicBool::new(true),
            on_device_map: Mutex::new(None),
            fail_next_device_map: AtomicBool::new(false),
        })
    }

    /// Create a mock platform with a custom architecture and Rule H2 layout.
    pub fn new_custom(
        host: &'static MockHost,
        caps: PlatformCaps,
        layout: AddressSpaceLayout,
    ) -> Arc<Self> {
        Arc::new(Self {
            host,
            caps,
            layout,
            next_space_id: AtomicU64::new(1),
            spaces: RwLock::new(HashMap::new()),
            vcpus: RwLock::new(HashMap::new()),
            events: Mutex::new(Vec::new()),
            enforce_no_mapping_lock: AtomicBool::new(true),
            on_device_map: Mutex::new(None),
            fail_next_device_map: AtomicBool::new(false),
        })
    }

    pub fn lookup_page(&self, space: SpaceId, page_va: u64) -> Option<MappedPage> {
        let s = self.spaces.read().unwrap().get(&space).cloned()?;
        s.lookup_page(page_va)
    }

    pub fn mapped_page_count(&self, space: SpaceId) -> usize {
        self.spaces
            .read()
            .unwrap()
            .get(&space)
            .map_or(0, |s| s.mapped_page_count())
    }

    pub fn push_op(&self, vcpu: VcpuId, op: GuestOp) {
        let map = self.vcpus.read().unwrap();
        let entry = map.get(&vcpu).expect("valid MockVcpu");
        entry.lock().unwrap().program.push_back(op);
    }

    pub fn fetched_insn_bytes(&self, vcpu: VcpuId) -> Vec<u8> {
        let map = self.vcpus.read().unwrap();
        let entry = map.get(&vcpu).expect("valid MockVcpu");
        entry.lock().unwrap().fetched_insn_bytes.clone()
    }

    /// Run `hook` inside the next device map.
    pub fn on_next_device_map(&self, hook: impl FnOnce() + Send + 'static) {
        *self.on_device_map.lock().unwrap() = Some(Box::new(hook));
    }

    pub fn take_events(&self) -> Vec<PlatformOpEvent> {
        core::mem::take(&mut *self.events.lock().unwrap())
    }

    pub fn events(&self) -> Vec<PlatformOpEvent> {
        self.events.lock().unwrap().clone()
    }

    fn record_event(
        &self,
        kind: PlatformOpKind,
        range: GuestRange,
        prot: Option<Prot>,
        region: Option<RegionId>,
    ) {
        let holding_mapping_lock = is_holding_lock_level(LockLevel::AddressSpaceMapping);
        let holding_active_lock = is_holding_lock_level(LockLevel::AddressSpaceActive);
        let held_locks = held_lock_count();
        let max_held_level = max_held_lock_level();

        if self.enforce_no_mapping_lock.load(Ordering::Relaxed) {
            assert!(
                !holding_mapping_lock,
                "Rule violation: Platform::{kind:?}({range:?}) invoked while holding LockLevel::AddressSpaceMapping!"
            );
        }

        self.events.lock().unwrap().push(PlatformOpEvent {
            kind,
            range,
            prot,
            region,
            held_locks,
            holding_mapping_lock,
            holding_active_lock,
            max_held_level,
        });
    }

    /// `allow_kernel_page` admits one page inside `vdso_reserved` (the trampoline,
    /// `vvar` and vDSO pages that `MmManager` maps eagerly).
    fn validate_range(&self, at: GuestRange, allow_kernel_page: bool) -> Result<(), PlatformError> {
        if at.len == 0 || !at.is_page_aligned(self.layout.page_size) || at.end().is_none() {
            return Err(PlatformError::InvalidAddress);
        }
        if allow_kernel_page
            && at.len == self.layout.page_size
            && self.layout.vdso_reserved.contains_range(at.start, at.len)
        {
            return Ok(());
        }
        if !self.layout.is_user_mappable(at.start, at.len)
            || self.layout.overlaps_reserved(at.start, at.len)
        {
            return Err(PlatformError::InvalidAddress);
        }
        Ok(())
    }

    fn fault_access(&self, precise: Access) -> Access {
        if self.caps.precise_fault_access {
            precise
        } else {
            Access::UNKNOWN
        }
    }

    fn get_space(&self, space: SpaceId) -> Result<Arc<MockAddressSpace>, PlatformError> {
        self.spaces
            .read()
            .unwrap()
            .get(&space)
            .cloned()
            .ok_or(PlatformError::InvalidArgument)
    }
}

impl Platform for MockPlatform {
    fn caps(&self) -> PlatformCaps {
        self.caps
    }

    fn layout(&self) -> AddressSpaceLayout {
        self.layout
    }

    fn new_address_space(&self) -> Result<SpaceId, PlatformError> {
        let id = SpaceId(self.next_space_id.fetch_add(1, Ordering::Relaxed));
        self.spaces
            .write()
            .unwrap()
            .insert(id, Arc::new(MockAddressSpace::new()));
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
        map.insert(
            cfg.id,
            Mutex::new(MockVcpu {
                id: cfg.id,
                program: VecDeque::new(),
                fetched_insn_bytes: Vec::new(),
            }),
        );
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
        if self.layout.vdso_reserved.contains_range(at.start, at.len) && prot.write() {
            return Err(PlatformError::InvalidArgument);
        }
        let (region, offset, len, device) = match src {
            MapSource::Extents(r) => (Some(r.region), r.offset, r.len, None),
            MapSource::Device(d) => (None, d.offset, d.len, Some(d.device_id)),
        };
        let hook = match device {
            Some(_) => self.on_device_map.lock().unwrap().take(),
            None => None,
        };
        if let Some(hook) = hook {
            hook();
        }
        if device.is_some() && self.fail_next_device_map.swap(false, Ordering::SeqCst) {
            return Err(PlatformError::Backend(19));
        }
        if len != at.len {
            return Err(PlatformError::InvalidArgument);
        }
        self.record_event(PlatformOpKind::Map, at, Some(prot), region);

        let mut pages = space.pages.write().unwrap();
        let count = at.len / self.layout.page_size;
        for i in 0..count {
            let page_va = at.start + i * self.layout.page_size;
            pages.insert(
                page_va,
                MappedPage {
                    region: region.unwrap_or_default(),
                    offset: offset + i * self.layout.page_size,
                    prot,
                    device,
                },
            );
        }
        Ok(())
    }

    fn protect(&self, space: SpaceId, at: GuestRange, prot: Prot) -> Result<(), PlatformError> {
        let space = self.get_space(space)?;
        self.validate_range(at, false)?;
        self.record_event(PlatformOpKind::Protect, at, Some(prot), None);

        let mut pages = space.pages.write().unwrap();
        let count = at.len / self.layout.page_size;
        for i in 0..count {
            let page_va = at.start + i * self.layout.page_size;
            if let Some(entry) = pages.get_mut(&page_va) {
                entry.prot = prot;
            }
        }
        Ok(())
    }

    fn unmap(&self, space: SpaceId, at: GuestRange) -> Result<(), PlatformError> {
        let space = self.get_space(space)?;
        self.validate_range(at, true)?;
        self.record_event(PlatformOpKind::Unmap, at, None, None);

        let mut pages = space.pages.write().unwrap();
        let count = at.len / self.layout.page_size;
        for i in 0..count {
            let page_va = at.start + i * self.layout.page_size;
            pages.remove(&page_va);
        }
        Ok(())
    }

    fn run(&self, vcpu: VcpuId, space: SpaceId, regs: &mut Regs) -> Result<Exit, PlatformError> {
        let space = self.get_space(space)?;
        let vcpus = self.vcpus.read().unwrap();
        let vcpu_lock = vcpus.get(&vcpu).ok_or(PlatformError::InvalidArgument)?;
        let mut vcpu = vcpu_lock.lock().unwrap();
        while let Some(op) = vcpu.program.front().cloned() {
            match op {
                GuestOp::ReadU64(addr) => {
                    let page_va = addr & !(PAGE_SIZE_U64 - 1);
                    let page_off = addr - page_va;
                    assert!(page_off + 8 <= PAGE_SIZE_U64, "cross-page op unsupported");
                    let mapped = space.lookup_page(page_va);
                    match mapped {
                        Some(m) if m.prot.read() => {
                            let mut buf = [0u8; 8];
                            self.host
                                .read_backing(m.region, m.offset + page_off, &mut buf)
                                .ok_or(PlatformError::InvalidAddress)?;
                            ActiveArch::set_syscall_ret(regs, u64::from_le_bytes(buf));
                            vcpu.program.pop_front();
                        }
                        _ => {
                            return Ok(Exit::Fault {
                                addr,
                                access: self.fault_access(Access::READ),
                            });
                        }
                    }
                }
                GuestOp::WriteU64(addr, val) => {
                    let page_va = addr & !(PAGE_SIZE_U64 - 1);
                    let page_off = addr - page_va;
                    assert!(page_off + 8 <= PAGE_SIZE_U64, "cross-page op unsupported");
                    let mapped = space.lookup_page(page_va);
                    match mapped {
                        Some(m) if m.prot.write() => {
                            self.host
                                .write_backing(m.region, m.offset + page_off, &val.to_le_bytes())
                                .ok_or(PlatformError::InvalidAddress)?;
                            vcpu.program.pop_front();
                        }
                        _ => {
                            return Ok(Exit::Fault {
                                addr,
                                access: self.fault_access(Access::WRITE),
                            });
                        }
                    }
                }
                GuestOp::ExecFetch { addr, len } => {
                    let page_va = addr & !(PAGE_SIZE_U64 - 1);
                    let page_off = addr - page_va;
                    assert!(
                        page_off + (len as u64) <= PAGE_SIZE_U64,
                        "cross-page exec unsupported"
                    );
                    let mapped = space.lookup_page(page_va);
                    match mapped {
                        Some(m) if m.prot.exec() => {
                            let mut buf = vec![0u8; len];
                            self.host
                                .read_backing(m.region, m.offset + page_off, &mut buf)
                                .ok_or(PlatformError::InvalidAddress)?;
                            vcpu.fetched_insn_bytes = buf;
                            vcpu.program.pop_front();
                        }
                        _ => {
                            return Ok(Exit::Fault {
                                addr,
                                access: self.fault_access(Access::EXEC),
                            });
                        }
                    }
                }
            }
        }
        Ok(Exit::Syscall)
    }

    fn get_fp_state(&self, _vcpu: VcpuId, out: &mut [u8]) -> Result<(), PlatformError> {
        let sz = self.caps.fp_state.size as usize;
        if out.len() < sz {
            return Err(PlatformError::InvalidArgument);
        }
        out[..sz].fill(0);
        Ok(())
    }

    fn set_fp_state(&self, _vcpu: VcpuId, data: &[u8]) -> Result<(), PlatformError> {
        let sz = self.caps.fp_state.size as usize;
        if data.len() < sz {
            return Err(PlatformError::InvalidArgument);
        }
        Ok(())
    }

    fn kick(&self, _vcpu: VcpuId) -> Result<(), PlatformError> {
        Ok(())
    }

    fn set_dirty_tracking(&self, _enabled: bool) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
    }

    fn take_dirty(&self) -> Option<DirtyFrames> {
        None
    }
}
