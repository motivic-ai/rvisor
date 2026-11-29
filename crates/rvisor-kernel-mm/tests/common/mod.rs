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

use rvisor_kernel_arch::arm64::ARM64_LAYOUT;
use rvisor_kernel_arch::{AddressSpaceLayout, ArchKind, Regs};
use rvisor_kernel_core::{
    Access, BackingId, DirtyFrames, Exit, GuestRange, Host, HostError, HostRegion, LockLevel,
    MapSource, Platform, PlatformCaps, PlatformError, Prot, RegionId, VcpuConfig, VcpuId,
    init_host,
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
    pub fn read_backing(&self, backing: BackingId, offset: u64, dst: &mut [u8]) -> Option<()> {
        let pages = {
            let guard = self.regions.lock().unwrap();
            Arc::clone(guard.get(&RegionId(backing.0))?)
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
    pub fn write_backing(&self, backing: BackingId, offset: u64, src: &[u8]) -> Option<()> {
        let pages = {
            let guard = self.regions.lock().unwrap();
            Arc::clone(guard.get(&RegionId(backing.0))?)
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

    fn monotonic_nanos(&self) -> u64 {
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
    pub backing: Option<BackingId>,
    pub held_locks: usize,
    pub holding_mapping_lock: bool,
    pub holding_active_lock: bool,
    pub max_held_level: Option<LockLevel>,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct MappedPage {
    pub backing: BackingId,
    pub offset: u64,
    pub prot: Prot,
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
    /// Guest loads a little-endian `u64` at `addr`, writing it into `regs.general.pt.x[0]`.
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

impl MockVcpu {
    pub fn push_op(&mut self, op: GuestOp) {
        self.program.push_back(op);
    }
}

pub struct MockPlatform {
    host: &'static MockHost,
    caps: PlatformCaps,
    layout: AddressSpaceLayout,
    events: Mutex<Vec<PlatformOpEvent>>,
    enforce_no_mapping_lock: AtomicBool,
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
            },
            layout: ARM64_LAYOUT,
            events: Mutex::new(Vec::new()),
            enforce_no_mapping_lock: AtomicBool::new(true),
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
            events: Mutex::new(Vec::new()),
            enforce_no_mapping_lock: AtomicBool::new(true),
        })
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
        backing: Option<BackingId>,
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
            backing,
            held_locks,
            holding_mapping_lock,
            holding_active_lock,
            max_held_level,
        });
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
}

impl Platform for MockPlatform {
    type AddressSpace = MockAddressSpace;
    type Vcpu = MockVcpu;

    fn caps(&self) -> PlatformCaps {
        self.caps
    }

    fn layout(&self) -> AddressSpaceLayout {
        self.layout
    }

    fn new_address_space(&self) -> Result<Self::AddressSpace, PlatformError> {
        Ok(MockAddressSpace::new())
    }

    fn new_vcpu(&self, cfg: &VcpuConfig) -> Result<Self::Vcpu, PlatformError> {
        Ok(MockVcpu {
            id: cfg.id,
            program: VecDeque::new(),
            fetched_insn_bytes: Vec::new(),
        })
    }

    fn map(
        &self,
        space: &Self::AddressSpace,
        at: GuestRange,
        src: MapSource,
        prot: Prot,
    ) -> Result<(), PlatformError> {
        self.validate_range(at, true)?;
        if at.start == self.layout.sigreturn_trampoline_page && prot.write() {
            return Err(PlatformError::InvalidArgument);
        }
        let run = match src {
            MapSource::Extents(r) => r,
            MapSource::Device(_) => return Err(PlatformError::Unsupported),
        };
        if run.len != at.len {
            return Err(PlatformError::InvalidArgument);
        }
        self.record_event(PlatformOpKind::Map, at, Some(prot), Some(run.backing));

        let mut pages = space.pages.write().unwrap();
        let count = at.len / self.layout.page_size;
        for i in 0..count {
            let page_va = at.start + i * self.layout.page_size;
            pages.insert(
                page_va,
                MappedPage {
                    backing: run.backing,
                    offset: run.offset + i * self.layout.page_size,
                    prot,
                },
            );
        }
        Ok(())
    }

    fn protect(
        &self,
        space: &Self::AddressSpace,
        at: GuestRange,
        prot: Prot,
    ) -> Result<(), PlatformError> {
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

    fn unmap(&self, space: &Self::AddressSpace, at: GuestRange) -> Result<(), PlatformError> {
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

    fn run(
        &self,
        vcpu: &mut Self::Vcpu,
        space: &Self::AddressSpace,
        regs: &mut Regs,
    ) -> Result<Exit, PlatformError> {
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
                                .read_backing(m.backing, m.offset + page_off, &mut buf)
                                .ok_or(PlatformError::InvalidAddress)?;
                            regs.general.pt.x[0] = u64::from_le_bytes(buf);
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
                                .write_backing(m.backing, m.offset + page_off, &val.to_le_bytes())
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
                                .read_backing(m.backing, m.offset + page_off, &mut buf)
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

    fn kick(&self, _vcpu: VcpuId) -> Result<(), PlatformError> {
        Ok(())
    }

    fn take_dirty(&self) -> Option<DirtyFrames> {
        None
    }
}
