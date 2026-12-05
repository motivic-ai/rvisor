//! [`SeccompTrapPlatform`] arm64 implementation, per-vCPU state machine, and
//! [`Platform`] trait implementation.

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{SIGBUS, SIGFPE, SIGILL, SIGSEGV, SIGSYS, SIGTRAP};
use rvisor_kernel_arch::arm64::{
    ARM64_LAYOUT, DEFAULT_FP_LAYOUT, FPSIMD_MAGIC, FpState, validate_user_pstate,
};
use rvisor_kernel_arch::{AddressSpaceLayout, ArchKind, Regs};
use rvisor_kernel_core::{
    Access, DirtyFrames, Exit, GuestRange, MapSource, Platform, PlatformCaps, PlatformError, Prot,
    SignalInfo, SpaceId, VcpuConfig, VcpuId,
};

use super::super::SeccompTrapConfig;
use super::super::common::{
    EXIT_FAULT, EXIT_KICKED, EXIT_SIGNAL, EXIT_SYSCALL, MAP_RESERVE_FLAGS, SI_CODE_SYS_SECCOMP,
    STATE_STUB_DEAD, STATE_STUB_EXIT, ShardedMap, VcpuKickState, errno_to_platform_error,
    monotonic_nanos,
};
use super::abi::{
    ALTSTACK_GUARD, ALTSTACK_SIZE, ALTSTACK_STRIDE, ALTSTACKS_OFFSET, AUDIT_ARCH_AARCH64,
    ESR_MAGIC, EXIT_NOTIF_SYSCALL, HANDOVER_ABORTING, HANDOVER_COMMITTED, HANDOVER_DESTROYING,
    HANDOVER_EXPORTING, HANDOVER_FENCED, HANDOVER_IDLE, HANDOVER_STAGED, KICK_SIG, MM_REQ_OFFSET,
    SHM_OFFSET, SLOT_RO_OFFSET, SLOT_RO_STRIDE, SLOT_SHM_OFFSET, SLOT_SHM_STRIDE, STUB_CODE_OFFSET,
    STUB_CODE_SIZE, STUB_MM_STACK_TOP, TRAP_DATA_NEG_514, TRAP_DATA_NEG_516, TRAP_DATA_NORMAL,
    TRAP_DATA_ZERO_514, TRAP_DATA_ZERO_516,
};
use super::bpf::{decode_arm64_esr, read_cntvct, stub_code_memfd, stub_section_offsets};
use super::pool::{DyingStubs, StubPool};
use super::spawner::{NotifWatcher, global_spawner};
use super::stub::{Slot, SlotRun, StubMmapArgs, StubProcess, lock_or_kill};
use crate::host::BackingRegistry;
use crate::ptrace::{
    prot_to_linux, resolve_device_range, resolve_map_source, validate_guest_range,
};
use crate::sys;

pub(super) struct VcpuInner {
    pub(super) fp: FpState,
    pub(super) fp_dirty_to_stub: bool,
    /// `(space, slot)` whose signal frame holds this vCPU's live FP state.
    pub(super) live: Option<(SpaceId, u32)>,
}

#[derive(Default)]
pub(super) struct VcpuBinding {
    /// Slot used by the most recent `run()`, keyed by space.
    pub(super) last: Option<(SpaceId, Arc<Slot>)>,
    /// Every space holding a slot bound to this vCPU.
    pub(super) spaces: Vec<SpaceId>,
}

pub(super) struct VcpuState {
    /// True while a thread is currently inside `Platform::run` for this vCPU.
    pub(super) running: AtomicBool,
    /// Atomic mirror of `kick_mu.pending` (always updated under `kick_mu` with Release)
    /// so `Platform::run` entry skips locking `kick_mu` when no kick is pre-latched.
    pub(super) kick_pending: AtomicBool,
    pub(super) kick_mu: Mutex<VcpuKickState<Slot>>,
    /// Atomic mirror of `inner.fp_dirty_to_stub` (always updated under `inner` with Release)
    /// so hot `run()` skips locking `inner` and copying 528-byte `FpState`.
    pub(super) fp_dirty: AtomicBool,
    /// Atomic mirror of `inner.live.map_or(0, |(s, _)| s.0)` (`SpaceId` starts at 1, never 0;
    /// always updated under `inner` with Release) so same-space `run()` skips locking `inner`.
    pub(super) live_space: AtomicU64,
    /// Leaf lock: never acquires any other lock while held.
    pub(super) inner: Mutex<VcpuInner>,
    pub(super) binding: Mutex<VcpuBinding>,
}

pub(super) struct RunningGuard<'a>(&'a VcpuState);

impl Drop for RunningGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        self.0.running.store(false, Ordering::Release);
    }
}

pub(super) struct ActiveGuard<'a> {
    pub(super) vcpu: &'a VcpuState,
    pub(super) armed: bool,
}

impl<'a> ActiveGuard<'a> {
    #[inline]
    fn new(vcpu: &'a VcpuState) -> Self {
        Self { vcpu, armed: true }
    }

    #[inline]
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ActiveGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut ks = self
            .vcpu
            .kick_mu
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ks.active = None;
    }
}

impl VcpuState {
    fn new() -> Self {
        Self {
            running: AtomicBool::new(false),
            kick_pending: AtomicBool::new(false),
            kick_mu: Mutex::new(VcpuKickState {
                pending: false,
                active: None,
            }),
            fp_dirty: AtomicBool::new(false),
            live_space: AtomicU64::new(0),
            inner: Mutex::new(VcpuInner {
                fp: FpState::default(),
                fp_dirty_to_stub: false,
                live: None,
            }),
            binding: Mutex::new(VcpuBinding::default()),
        }
    }
}

// ---------------------------------------------------------------------------
// SeccompTrapPlatform
// ---------------------------------------------------------------------------

/// White-box virtual layout of a live stub process inside `ARM64_LAYOUT.stub_reserved`.
#[doc(hidden)]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct StubLayout {
    pub stub_base: u64,
    pub code_start: u64,
    pub mm_code_start: u64,
    pub vcpu_code_start: u64,
    pub code_end: u64,
    pub code_map_end: u64,
    pub mm_req_addr: u64,
    pub shm_addr: u64,
    /// Slot 0's RO `USER_NOTIF` handoff; slot `k` is at `+ k * slot_ro_stride`.
    pub slot_ro_addr: u64,
    pub slot_ro_stride: u64,
    /// Slot 0's RW `VcpuShm`; slot `k` is at `+ k * slot_shm_stride`.
    pub slot_shm_addr: u64,
    pub slot_shm_stride: u64,
    /// Top of the MM thread's RW stack (its `recvmsg` `msghdr` sits just below).
    pub mm_stack_top: u64,
}

/// White-box view of the stub vCPU thread a vCPU is bound to in one space.
#[doc(hidden)]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct VcpuSlotLayout {
    pub index: u32,
    pub tid: i32,
    pub shm_addr: u64,
    pub ro_addr: u64,
    pub altstack_lo: u64,
    pub altstack_hi: u64,
}

/// Linux arm64 (`aarch64`) `SECCOMP_RET_TRAP` execution platform implementing [`Platform`].
pub struct SeccompTrapPlatform {
    pub(super) registry: Arc<BackingRegistry>,
    pub(super) config: SeccompTrapConfig,
    pub(super) notif_watcher: NotifWatcher,
    pub(super) dying: DyingStubs,
    pub(super) stub_pool: Option<StubPool>,
    pub(super) next_space_id: AtomicU64,
    pub(super) next_vcpu_id: AtomicU32,
    pub(super) spaces: ShardedMap<SpaceId, StubProcess>,
    pub(super) vcpus: ShardedMap<VcpuId, VcpuState>,
    #[cfg(test)]
    pub(super) destroy_fast_count: AtomicU64,
    #[cfg(test)]
    pub(super) fp_get_rpc_count: AtomicU64,
    #[cfg(test)]
    pub(super) fp_set_rpc_count: AtomicU64,
}

impl SeccompTrapPlatform {
    /// Create a new arm64 [`SeccompTrapPlatform`] with the global
    /// [`BackingRegistry`] and default [`SeccompTrapConfig`] (adaptive, `spin_ns = 50_000`).
    pub fn new() -> Result<Self, PlatformError> {
        Self::with_registry_and_config(BackingRegistry::global(), SeccompTrapConfig::default())
    }

    /// Create a new arm64 [`SeccompTrapPlatform`] with a custom [`SeccompTrapConfig`].
    pub fn with_config(config: SeccompTrapConfig) -> Result<Self, PlatformError> {
        Self::with_registry_and_config(BackingRegistry::global(), config)
    }

    /// Create a new arm64 [`SeccompTrapPlatform`] using a specific [`BackingRegistry`].
    pub fn with_registry(registry: Arc<BackingRegistry>) -> Result<Self, PlatformError> {
        Self::with_registry_and_config(registry, SeccompTrapConfig::default())
    }

    /// Create a new arm64 [`SeccompTrapPlatform`] using a specific
    /// [`BackingRegistry`] and [`SeccompTrapConfig`].
    pub fn with_registry_and_config(
        registry: Arc<BackingRegistry>,
        config: SeccompTrapConfig,
    ) -> Result<Self, PlatformError> {
        // Guest 4 KiB `ARM64_LAYOUT` mappings require a 4 KiB host page size.
        if sys::host_page_size() != ARM64_LAYOUT.page_size as usize {
            return Err(PlatformError::Unsupported);
        }
        // Warm up sealed stub code memfd, raw-cloned spawner, and NotifWatcher up front.
        let _ = stub_code_memfd()?;
        let _ = global_spawner()?;
        let notif_watcher = NotifWatcher::start()?;

        let mut config = config;
        config.stub_pool_size = config
            .stub_pool_size
            .min(SeccompTrapConfig::MAX_STUB_POOL_SIZE);
        let stub_pool = StubPool::new(config.stub_pool_size, config, notif_watcher.shared());

        Ok(Self {
            registry,
            config,
            notif_watcher,
            dying: DyingStubs::default(),
            stub_pool,
            next_space_id: AtomicU64::new(1),
            next_vcpu_id: AtomicU32::new(1),
            spaces: ShardedMap::new(),
            vcpus: ShardedMap::new(),
            #[cfg(test)]
            destroy_fast_count: AtomicU64::new(0),
            #[cfg(test)]
            fp_get_rpc_count: AtomicU64::new(0),
            #[cfg(test)]
            fp_set_rpc_count: AtomicU64::new(0),
        })
    }

    /// Return the active [`SeccompTrapConfig`].
    pub fn config(&self) -> SeccompTrapConfig {
        self.config
    }

    /// Return the [`BackingRegistry`] associated with this platform.
    pub fn registry(&self) -> Arc<BackingRegistry> {
        Arc::clone(&self.registry)
    }

    /// Return the OS PID of the stub process backing `space`, if it is still alive.
    pub fn stub_pid(&self, space: SpaceId) -> Option<i32> {
        self.spaces.get(space, space.0 as usize).map(|s| s.pid)
    }

    /// Return the OS PIDs of stubs currently sitting ready in the stub pool.
    #[doc(hidden)]
    pub fn debug_pooled_stub_pids(&self) -> Vec<i32> {
        self.stub_pool
            .as_ref()
            .map(StubPool::pooled_pids)
            .unwrap_or_default()
    }

    /// Return the exact stub virtual layout and PIC section boundaries for `space`.
    /// Intended for white-box sandbox-boundary and adversarial tests.
    #[doc(hidden)]
    pub fn debug_stub_layout(&self, space: SpaceId) -> Option<StubLayout> {
        let stub = self.get_space(space).ok()?;
        let (_, mm_off, vcpu_off, end_off) = stub_section_offsets();
        Some(StubLayout {
            stub_base: stub.stub_base,
            code_start: stub.stub_base + STUB_CODE_OFFSET,
            mm_code_start: stub.stub_base + mm_off,
            vcpu_code_start: stub.stub_base + vcpu_off,
            code_end: stub.stub_base + end_off,
            code_map_end: stub.stub_base + STUB_CODE_SIZE,
            mm_req_addr: stub.stub_base + MM_REQ_OFFSET,
            shm_addr: stub.stub_base + SHM_OFFSET,
            slot_ro_addr: stub.stub_base + SLOT_RO_OFFSET,
            slot_ro_stride: SLOT_RO_STRIDE,
            slot_shm_addr: stub.stub_base + SLOT_SHM_OFFSET,
            slot_shm_stride: SLOT_SHM_STRIDE,
            mm_stack_top: stub.stub_base + STUB_MM_STACK_TOP,
        })
    }

    /// Return the stub vCPU thread `vcpu` is bound to in `space` (after its first `run`).
    #[doc(hidden)]
    pub fn debug_vcpu_slot(&self, space: SpaceId, vcpu: VcpuId) -> Option<VcpuSlotLayout> {
        let stub = self.get_space(space).ok()?;
        let index = *stub
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .by_vcpu
            .get(&vcpu)?;
        let slot = stub.slot_at(index)?;
        let altstack_lo =
            stub.stub_base + ALTSTACKS_OFFSET + (index as u64) * ALTSTACK_STRIDE + ALTSTACK_GUARD;
        Some(VcpuSlotLayout {
            index,
            tid: slot.tid,
            shm_addr: stub.stub_base + SLOT_SHM_OFFSET + (index as u64) * SLOT_SHM_STRIDE,
            ro_addr: stub.stub_base + SLOT_RO_OFFSET + (index as u64) * SLOT_RO_STRIDE,
            altstack_lo,
            altstack_hi: altstack_lo + ALTSTACK_SIZE,
        })
    }

    #[inline]
    pub(super) fn get_space(&self, space: SpaceId) -> Result<Arc<StubProcess>, PlatformError> {
        self.spaces
            .get(space, space.0 as usize)
            .ok_or(PlatformError::InvalidArgument)
    }

    #[inline]
    pub(super) fn get_vcpu(&self, vcpu: VcpuId) -> Result<Arc<VcpuState>, PlatformError> {
        self.vcpus
            .get(vcpu, vcpu.0 as usize)
            .ok_or(PlatformError::InvalidArgument)
    }
}

impl Drop for SeccompTrapPlatform {
    fn drop(&mut self) {
        // Stop and join the refill thread and reap all pooled stubs first so no new
        // stub is spawned while live and dying spaces are torn down.
        drop(self.stub_pool.take());
        // Kill and synchronously reap all remaining non-handed-off stub processes before
        // joining `NotifWatcher`.
        let remaining = self.spaces.drain_values();
        for stub in remaining {
            stub.unregister_notif();
            if !stub.skips_teardown() {
                stub.terminate_and_reap();
            }
        }
        drop(self.dying.take_all());
        self.notif_watcher.shutdown_and_join();
    }
}

impl Platform for SeccompTrapPlatform {
    fn caps(&self) -> PlatformCaps {
        PlatformCaps {
            arch: ArchKind::Arm64,
            cpu_feature_masking: false,
            native_dirty_tracking: false,
            precise_fault_access: true,
            device_mapping: true,
            vcpu_thread_movable: true,
            fp_state: DEFAULT_FP_LAYOUT,
        }
    }

    fn layout(&self) -> AddressSpaceLayout {
        ARM64_LAYOUT
    }

    fn new_address_space(&self) -> Result<SpaceId, PlatformError> {
        drop(self.dying.sweep(None));
        let stub = if let Some(pooled) = self.stub_pool.as_ref().and_then(StubPool::take) {
            pooled.kick_slot0();
            pooled
        } else {
            StubProcess::spawn(self.config, self.notif_watcher.shared(), true)?
        };
        let stub = Arc::new(stub);
        if let Err(e) = stub.register_notif() {
            stub.terminate_and_reap();
            return Err(e);
        }
        let id = SpaceId(self.next_space_id.fetch_add(1, Ordering::Relaxed));
        self.spaces.insert(id, id.0 as usize, stub);
        Ok(id)
    }

    fn destroy_address_space(&self, space: SpaceId) -> Result<(), PlatformError> {
        {
            let stub = self.get_space(space)?;
            if let Err(cur) = stub.handover_state.compare_exchange(
                HANDOVER_IDLE,
                HANDOVER_DESTROYING,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                return match cur {
                    HANDOVER_EXPORTING | HANDOVER_FENCED | HANDOVER_ABORTING => {
                        Err(PlatformError::Backend(Errno::EBUSY.raw()))
                    }
                    HANDOVER_COMMITTED | HANDOVER_STAGED => {
                        let _ = self.spaces.remove(space, space.0 as usize);
                        Ok(())
                    }
                    _ => Err(PlatformError::InvalidArgument),
                };
            }
        }
        let Some(stub) = self.spaces.remove(space, space.0 as usize) else {
            return Err(PlatformError::InvalidArgument);
        };

        // Pull every vCPU's live FP state out of this stub's signal frames before killing,
        // skipping `CMD_GET_FP` when the slot's FP state is clean (no guest execution since
        // last sync) or the owning vCPU already has dirty/overridden FP state or left this space.
        for slot in stub.all_slots() {
            let saved = {
                let mut run = lock_or_kill(&slot.run, &stub);
                let owner = run.fp_owner.take();
                let needs_pull = owner.is_some_and(|vcpu_id| {
                    run.fp_dirty_from_guest
                        && self.get_vcpu(vcpu_id).is_ok_and(|vcpu| {
                            !vcpu.fp_dirty.load(Ordering::Acquire)
                                && vcpu.live_space.load(Ordering::Acquire) == space.0
                        })
                });
                let can_pull = needs_pull
                    && stub.global_state().load(Ordering::Acquire) != STATE_STUB_DEAD
                    && !stub.poll_stub_exited();
                let fp = if can_pull {
                    #[cfg(test)]
                    self.fp_get_rpc_count.fetch_add(1, Ordering::Relaxed);
                    let pulled = stub.rpc_get_fp_locked(slot.index, &mut run).ok();
                    if let Some(ref f) = pulled {
                        run.fp_dirty_from_guest = false;
                        run.fp_is_zero = *f == FpState::default();
                    }
                    pulled
                } else {
                    None
                };
                owner.map(|id| (id, fp))
            };
            if let Some((vcpu_id, fp_opt)) = saved
                && let Ok(vcpu) = self.get_vcpu(vcpu_id)
            {
                let mut vi = vcpu
                    .inner
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if vi.live == Some((space, slot.index)) {
                    if let Some(fp) = fp_opt
                        && !vi.fp_dirty_to_stub
                    {
                        vi.fp = fp;
                    }
                    vi.live = None;
                    vcpu.live_space.store(0, Ordering::Release);
                }
            }
        }

        // Unregister `notif_token` BEFORE killing the stub process so orderly teardown
        // doesn't generate spurious `EPOLLHUP` wakeups on `NotifWatcher`.
        stub.unregister_notif();

        let bound: Vec<VcpuId> = stub
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .by_vcpu
            .keys()
            .copied()
            .collect();
        for vcpu in bound {
            let Ok(state) = self.get_vcpu(vcpu) else {
                continue;
            };
            let mut binding = state
                .binding
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            binding.spaces.retain(|&s| s != space);
            if binding.last.as_ref().is_some_and(|(s, _)| *s == space) {
                binding.last = None;
            }
        }

        // Fast path: if no concurrent `run()` still holds `stub` and slot 0 is not still
        // being cloned, kill the vCPU processes, synchronously unmap all guest memory
        // (flushing TLBs across all CPUs), wait until the vCPU processes have exited, send
        // `SIGKILL` to the stub, and leave `wait4` reaping to a later sweep. Otherwise fall
        // back to synchronous reap.
        match Arc::try_unwrap(stub) {
            Ok(stub) if stub.revoke_guest_memory_and_kill() => {
                #[cfg(test)]
                self.destroy_fast_count.fetch_add(1, Ordering::Relaxed);
                drop(self.dying.sweep(Some(stub)));
            }
            Ok(stub) => drop(stub),
            Err(stub) => stub.terminate_and_reap(),
        }
        Ok(())
    }

    fn new_vcpu(&self, cfg: &VcpuConfig) -> Result<VcpuId, PlatformError> {
        let vcpu = Arc::new(VcpuState::new());
        if cfg.id.0 != 0 {
            if !self.vcpus.insert_if_absent(cfg.id, cfg.id.0 as usize, vcpu) {
                return Err(PlatformError::InvalidArgument);
            }
            return Ok(cfg.id);
        }
        loop {
            let cand = VcpuId(self.next_vcpu_id.fetch_add(1, Ordering::Relaxed));
            if cand.0 != 0
                && self
                    .vcpus
                    .insert_if_absent(cand, cand.0 as usize, Arc::clone(&vcpu))
            {
                return Ok(cand);
            }
        }
    }

    fn destroy_vcpu(&self, vcpu: VcpuId) -> Result<(), PlatformError> {
        let Some(state) = self.vcpus.remove(vcpu, vcpu.0 as usize) else {
            return Err(PlatformError::InvalidArgument);
        };
        self.release_vcpu(vcpu, &state);
        Ok(())
    }

    fn reset_vcpu(&self, vcpu: VcpuId) -> Result<(), PlatformError> {
        let state = self.get_vcpu(vcpu)?;
        self.release_vcpu(vcpu, &state);
        {
            let mut ks = state
                .kick_mu
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            ks.pending = false;
            state.kick_pending.store(false, Ordering::Release);
        }
        Ok(())
    }

    fn map(
        &self,
        space: SpaceId,
        at: GuestRange,
        src: MapSource,
        prot: Prot,
    ) -> Result<(), PlatformError> {
        validate_guest_range(&ARM64_LAYOUT, at)?;
        let stub = self.get_space(space)?;
        if stub.is_fenced() {
            return Err(PlatformError::Backend(Errno::EBUSY.raw()));
        }
        // Keep `resolved._fd_guard` alive across `sendmsg(SCM_RIGHTS)` and the stub `mmap` RPC.
        // A device descriptor never enters the fd cache: it is passed, mapped and closed.
        let (resolved, region) = match src {
            MapSource::Extents(run) => (
                resolve_map_source(&self.registry, &ARM64_LAYOUT, at, src)?,
                Some(run.region),
            ),
            MapSource::Device(dev) => (
                resolve_device_range(&self.registry, &ARM64_LAYOUT, at, dev)?,
                None,
            ),
        };
        let linux_prot = prot_to_linux(prot) as u64;
        let linux_flags = resolved.flags as u64;

        let mut mm = stub
            .mm_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if stub.is_fenced() {
            return Err(PlatformError::Backend(Errno::EBUSY.raw()));
        }
        let res = stub.rpc_mmap_locked(
            &mut mm,
            StubMmapArgs {
                addr: at.start,
                len: at.len,
                prot: linux_prot,
                flags: linux_flags,
                fd: resolved.fd,
                offset: resolved.file_offset,
            },
            region.zip(resolved._fd_guard.as_ref()),
        );
        drop(resolved);
        res
    }

    fn protect(&self, space: SpaceId, at: GuestRange, prot: Prot) -> Result<(), PlatformError> {
        validate_guest_range(&ARM64_LAYOUT, at)?;
        let stub = self.get_space(space)?;
        let mut mm = stub
            .mm_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if stub.is_fenced() {
            return Err(PlatformError::Backend(Errno::EBUSY.raw()));
        }
        stub.rpc_mprotect_locked(&mut mm, at.start, at.len, prot_to_linux(prot) as u64)
    }

    fn protect_batch(
        &self,
        space: SpaceId,
        ops: &[(GuestRange, Prot)],
    ) -> Result<(), PlatformError> {
        for &(at, _) in ops {
            validate_guest_range(&ARM64_LAYOUT, at)?;
        }
        let stub = self.get_space(space)?;
        if ops.is_empty() {
            if stub.is_fenced() {
                return Err(PlatformError::Backend(Errno::EBUSY.raw()));
            }
            return Ok(());
        }
        let mut mm = stub
            .mm_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if stub.is_fenced() {
            return Err(PlatformError::Backend(Errno::EBUSY.raw()));
        }
        stub.rpc_mprotect_batch_locked(&mut mm, ops)
    }

    fn unmap(&self, space: SpaceId, at: GuestRange) -> Result<(), PlatformError> {
        validate_guest_range(&ARM64_LAYOUT, at)?;
        let stub = self.get_space(space)?;
        let mut mm = stub
            .mm_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if stub.is_fenced() {
            return Err(PlatformError::Backend(Errno::EBUSY.raw()));
        }
        stub.rpc_munmap_locked(&mut mm, at.start, at.len)
    }

    fn run(&self, vcpu: VcpuId, space: SpaceId, regs: &mut Regs) -> Result<Exit, PlatformError> {
        let vcpu_state = self.get_vcpu(vcpu)?;
        let stub = self.get_space(space)?;
        if stub.is_fenced() {
            return Err(PlatformError::Backend(Errno::EBUSY.raw()));
        }

        // 1. Mark vCPU running & consume pre-latched kick BEFORE blocking on `slot.run`
        //    (without publishing `active` yet, preventing cross-vCPU spurious kicks).
        if vcpu_state.running.swap(true, Ordering::Acquire) {
            return Err(PlatformError::InvalidArgument);
        }
        let _running_guard = RunningGuard(&vcpu_state);
        if vcpu_state.kick_pending.load(Ordering::Acquire) {
            let mut ks = vcpu_state
                .kick_mu
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if ks.pending {
                ks.pending = false;
                vcpu_state.kick_pending.store(false, Ordering::Release);
                return Ok(Exit::Kicked);
            }
        }

        // 2. Pre-validate guest registers BEFORE touching the stub:
        //    - Reject invalid/privileged `PSTATE` without killing the stub.
        if validate_user_pstate(regs.pt.pstate).is_err() {
            return Err(PlatformError::InvalidArgument);
        }
        //    - Reject PCs inside Rule H2 `stub_reserved` (including TBI0-tagged pointers
        //      whose untagged VA targets `stub_reserved`), while still allowing TBI0-tagged
        //      guest PCs (e.g. `0x0100_0000_0040_0000`) to run and trap normally.
        let pc = regs.pt.pc;
        let untagged_pc = pc & 0x00FF_FFFF_FFFF_FFFF;
        if (pc & (1u64 << 55)) == 0 && ARM64_LAYOUT.stub_reserved.contains(untagged_pc) {
            return Ok(Exit::Fault {
                addr: pc,
                access: Access::EXEC,
            });
        }

        // 3. Pull `vcpu`'s live FP state from any previous space BEFORE acquiring this
        //    space's slot so two `slot.run` locks are never held simultaneously (B6).
        self.pull_fp_from_other_space(vcpu, &vcpu_state, space)?;

        // 4. Execute on `vcpu`'s own stub thread in `space`.
        let slot = self.slot_for(vcpu, &vcpu_state, space, &stub)?;
        self.run_in_slot(vcpu, &vcpu_state, space, &stub, &slot, regs)
    }

    fn quiesce(&self, space: SpaceId) -> Result<(), PlatformError> {
        let stub = self.get_space(space)?;
        stub.quiesce()
    }

    fn get_fp_state(&self, vcpu: VcpuId, out: &mut [u8]) -> Result<(), PlatformError> {
        let sz = DEFAULT_FP_LAYOUT.size as usize;
        if out.len() < sz {
            return Err(PlatformError::InvalidArgument);
        }
        let vcpu_state = self.get_vcpu(vcpu)?;
        let (live, dirty, cached_fp) = {
            let vi = vcpu_state
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (vi.live, vi.fp_dirty_to_stub, vi.fp)
        };

        let fp = if let Some((space_id, index)) = live
            && !dirty
            && let Ok(stub) = self.get_space(space_id)
            && let Some(slot) = stub.slot_at(index)
        {
            let mut run = slot
                .run
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if stub.is_fenced() {
                return Err(PlatformError::Backend(Errno::EBUSY.raw()));
            }
            if run.fp_owner == Some(vcpu) {
                if !run.fp_dirty_from_guest {
                    vcpu_state
                        .inner
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .fp
                } else {
                    #[cfg(test)]
                    self.fp_get_rpc_count.fetch_add(1, Ordering::Relaxed);
                    let live_fp = stub.rpc_get_fp_locked(index, &mut run)?;
                    run.fp_dirty_from_guest = false;
                    run.fp_is_zero = live_fp == FpState::default();
                    let mut vi = vcpu_state
                        .inner
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if !vi.fp_dirty_to_stub {
                        vi.fp = live_fp;
                    }
                    vi.fp
                }
            } else {
                vcpu_state
                    .inner
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .fp
            }
        } else {
            cached_fp
        };

        out[..sz].copy_from_slice(&fp.to_le_bytes());
        Ok(())
    }

    fn set_fp_state(&self, vcpu: VcpuId, data: &[u8]) -> Result<(), PlatformError> {
        let sz = DEFAULT_FP_LAYOUT.size as usize;
        if data.len() < sz {
            return Err(PlatformError::InvalidArgument);
        }
        let vcpu_state = self.get_vcpu(vcpu)?;
        let fp_arr: &[u8; FpState::SIZE] = data[..sz]
            .try_into()
            .map_err(|_| PlatformError::InvalidArgument)?;
        let mut fp = FpState::from_le_bytes(fp_arr);
        fp._reserved = [0; 2];

        let mut vi = vcpu_state
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        vi.fp = fp;
        vi.fp_dirty_to_stub = true;
        vcpu_state.fp_dirty.store(true, Ordering::Release);
        Ok(())
    }

    fn kick(&self, vcpu: VcpuId) -> Result<(), PlatformError> {
        let vcpu_state = self.get_vcpu(vcpu)?;
        // Hold `kick_mu` across the pidfd-directed `KICK_SIG`
        // so `run()` exit + `rpc_drain_kick_locked()` can never run before `KICK_SIG` is enqueued,
        // and the slot pidfd can never signal a recycled tid.
        let mut ks = vcpu_state
            .kick_mu
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if ks.pending {
            return Ok(());
        }
        ks.pending = true;
        vcpu_state.kick_pending.store(true, Ordering::Release);
        if let Some(slot_ptr) = ks.active {
            // SAFETY: Holding `kick_mu` guarantees `run_in_slot` cannot return and drop
            // the `Arc<Slot>` backing `slot_ptr` until we release `kick_mu`.
            let slot = unsafe { &*slot_ptr };
            let _ = slot.kicked_at.compare_exchange(
                0,
                monotonic_nanos().max(1),
                Ordering::AcqRel,
                Ordering::Relaxed,
            );
            match slot.signal(KICK_SIG) {
                Ok(()) => {}
                Err(e) if e == Errno::ESRCH.raw() => {}
                Err(e) => return Err(errno_to_platform_error(e)),
            }
        }
        Ok(())
    }

    fn set_dirty_tracking(&self, _enabled: bool) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
    }

    fn take_dirty(&self) -> Option<DirtyFrames> {
        None
    }
}

impl SeccompTrapPlatform {
    /// Drop `vcpu`'s FP state and return every slot it holds across spaces to its free list.
    /// Shared by `destroy_vcpu` and `reset_vcpu`.
    fn release_vcpu(&self, vcpu: VcpuId, state: &VcpuState) {
        {
            let mut vi = state
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            vi.fp = FpState::default();
            vi.fp_dirty_to_stub = false;
            vi.live = None;
            state.fp_dirty.store(false, Ordering::Release);
            state.live_space.store(0, Ordering::Release);
        }
        let spaces = core::mem::take(
            &mut *state
                .binding
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
        .spaces;
        for space in spaces {
            let Ok(stub) = self.get_space(space) else {
                continue;
            };
            if let Some(slot) = stub.unbind_slot(vcpu) {
                let mut run = slot
                    .run
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if run.fp_owner == Some(vcpu) {
                    run.fp_owner = None;
                }
            }
        }
    }

    /// Return `vcpu`'s slot in `space`, hitting the per-vCPU cache on the hot path.
    fn slot_for(
        &self,
        vcpu: VcpuId,
        vcpu_state: &VcpuState,
        space: SpaceId,
        stub: &StubProcess,
    ) -> Result<Arc<Slot>, PlatformError> {
        let mut binding = vcpu_state
            .binding
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((cached_space, ref slot)) = binding.last
            && cached_space == space
        {
            return Ok(Arc::clone(slot));
        }
        let slot = stub.bind_slot(vcpu)?;
        if !binding.spaces.contains(&space) {
            binding.spaces.push(space);
        }
        binding.last = Some((space, Arc::clone(&slot)));
        Ok(slot)
    }

    /// Pull `vcpu`'s live FP state out of a different space BEFORE acquiring the target
    /// space's slot, eliminating AB-BA deadlocks during concurrent A<->B migrations (B6).
    #[inline]
    fn pull_fp_from_other_space(
        &self,
        vcpu: VcpuId,
        vcpu_state: &VcpuState,
        target_space: SpaceId,
    ) -> Result<(), PlatformError> {
        let live_space = vcpu_state.live_space.load(Ordering::Acquire);
        if live_space == 0
            || live_space == target_space.0
            || vcpu_state.fp_dirty.load(Ordering::Acquire)
        {
            return Ok(());
        }
        self.pull_fp_from_other_space_slow(vcpu, vcpu_state, target_space)
    }

    #[cold]
    #[inline(never)]
    fn pull_fp_from_other_space_slow(
        &self,
        vcpu: VcpuId,
        vcpu_state: &VcpuState,
        target_space: SpaceId,
    ) -> Result<(), PlatformError> {
        let (dirty, live) = {
            let vi = vcpu_state
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (vi.fp_dirty_to_stub, vi.live)
        };
        if dirty {
            return Ok(());
        }
        let Some((other_space, index)) = live else {
            return Ok(());
        };
        if other_space == target_space {
            return Ok(());
        }
        let Ok(other_stub) = self.get_space(other_space) else {
            return Ok(());
        };
        let Some(slot) = other_stub.slot_at(index) else {
            return Ok(());
        };

        let mut need_clear_live = false;
        let pulled_opt = {
            let mut run = slot
                .run
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if other_stub.is_fenced() {
                return Err(PlatformError::Backend(Errno::EBUSY.raw()));
            }
            if run.fp_owner == Some(vcpu) {
                need_clear_live = true;
                if !run.fp_dirty_from_guest {
                    run.fp_owner = None;
                    None
                } else {
                    #[cfg(test)]
                    self.fp_get_rpc_count.fetch_add(1, Ordering::Relaxed);
                    let pulled = other_stub.rpc_get_fp_locked(index, &mut run)?;
                    run.fp_dirty_from_guest = false;
                    run.fp_is_zero = pulled == FpState::default();
                    run.fp_owner = None;
                    Some(pulled)
                }
            } else {
                None
            }
        };

        if need_clear_live {
            let mut vi = vcpu_state
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if vi.live == Some((other_space, index)) {
                if let Some(pulled) = pulled_opt
                    && !vi.fp_dirty_to_stub
                {
                    vi.fp = pulled;
                }
                vi.live = None;
                vcpu_state.live_space.store(0, Ordering::Release);
            }
        }
        Ok(())
    }

    fn run_in_slot(
        &self,
        vcpu: VcpuId,
        vcpu_state: &VcpuState,
        space: SpaceId,
        stub: &Arc<StubProcess>,
        slot: &Arc<Slot>,
        regs: &mut Regs,
    ) -> Result<Exit, PlatformError> {
        let mut run = slot
            .run
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if stub.is_fenced() {
            return Err(PlatformError::Backend(Errno::EBUSY.raw()));
        }

        // Hot path: same vCPU, same slot, FP untouched by warden -> zero syscalls,
        // zero `vcpu_state.inner` lock, zero 528-byte `FpState` copy!
        // On the cold path, re-check pending kick under `kick_mu` before issuing an FP RPC (M1).
        if run.fp_owner != Some(vcpu) || vcpu_state.fp_dirty.load(Ordering::Acquire) {
            {
                let mut ks = vcpu_state
                    .kick_mu
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if ks.pending {
                    ks.pending = false;
                    vcpu_state.kick_pending.store(false, Ordering::Release);
                    return Ok(Exit::Kicked);
                }
            }
            self.sync_fp_on_slot_slow(vcpu, vcpu_state, space, stub, slot.index, &mut run)?;
        }

        // Publish `active` ONLY now that we own `slot.run` and are entering the stub;
        // re-check `pending` atomically under `kick_mu` so no kick during slot bind/FP sync is lost.
        {
            let mut ks = vcpu_state
                .kick_mu
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if ks.pending {
                ks.pending = false;
                vcpu_state.kick_pending.store(false, Ordering::Release);
                return Ok(Exit::Kicked);
            }
            slot.kicked_at.store(0, Ordering::Release);
            ks.active = Some(core::ptr::from_ref(slot.as_ref()));
        }
        let mut active_guard = ActiveGuard::new(vcpu_state);

        // Publish odd `run_gen` in the slot's stub-RO `SlotRo` before `CMD_RESUME`.
        // `notif_mu` is NOT needed here: the vCPU thread is parked in `cmd_loop` (not in
        // `seccomp_do_user_notification`), and the previous `run()` already synchronized
        // `notif_mu` on exit, so any stale `NotifWatcher` event fails `NOTIF_ID_VALID`.
        let mut odd_gen = run.run_gen.wrapping_add(1);
        if (odd_gen & 1) == 0 {
            odd_gen = odd_gen.wrapping_add(1);
        }
        stub.slot_run_gen(slot.index)
            .store(odd_gen, Ordering::Release);

        // Guest execution may modify FPSIMD registers; mark the slot dirty before `CMD_RESUME`.
        run.fp_is_zero = false;
        run.fp_dirty_from_guest = true;

        let hdr = stub.slot_hdr(slot.index);
        stub.write_resume_cmd(slot.index, regs);
        stub.signal_cmd_to_stub(slot.index, Some(slot));
        let wait_res = stub.wait_for_state_inner(hdr, STATE_STUB_EXIT, None, Some(slot));
        if stub.spin_adaptive {
            slot.backoff.done(read_cntvct());
        }
        slot.kicked_at.store(0, Ordering::Release);

        // Transition `run_gen` to even under `notif_mu` so `NotifWatcher` cannot send a late
        // `KICK_SIG (64)` after we exit, and snapshot whether `NotifWatcher` fired for `odd_gen`.
        let (notif_fired, notif_x0, notif_pc) = {
            let _ng = slot
                .notif_mu
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let next_even = odd_gen.wrapping_add(1);
            stub.slot_run_gen(slot.index)
                .store(next_even, Ordering::Release);
            run.run_gen = next_even;
            let fired = stub.slot_notif_gen(slot.index).load(Ordering::Acquire) == odd_gen;
            if fired {
                let ro = stub.slot_ro(slot.index);
                // SAFETY: `NotifWatcher` wrote `notif_x0`/`notif_pc` before Release-storing
                // `notif_gen = odd_gen`, and we hold `notif_mu`.
                unsafe {
                    (
                        true,
                        core::ptr::read_volatile(&raw const (*ro).notif_x0),
                        core::ptr::read_volatile(&raw const (*ro).notif_pc),
                    )
                }
            } else {
                (false, 0, 0)
            }
        };

        let mut exit_kind_opt: Option<u32> = None;
        let result = match wait_res {
            Ok(()) => {
                let st = stub.read_exit_meta(slot.index);
                exit_kind_opt = Some(st.exit_kind);
                match st.exit_kind {
                    EXIT_SYSCALL => {
                        if st.signo == SIGSYS
                            && st.code == SI_CODE_SYS_SECCOMP
                            && st.arch == AUDIT_ARCH_AARCH64
                        {
                            // Restore exact `x0` for sign-/zero-extended `-514` (`-ERESTARTNOHAND`)
                            // and `-516` (`-ERESTART_RESTARTBLOCK`) clobbered to `-EINTR` by Linux
                            // arm64 `do_signal()` on the fast `SECCOMP_RET_TRAP | tag` path.
                            let x0_override = match st.errno as u32 {
                                TRAP_DATA_NORMAL => Some(None),
                                TRAP_DATA_NEG_514 => Some(Some((-514i64) as u64)),
                                TRAP_DATA_ZERO_514 => Some(Some(0x0000_0000_FFFF_FDFE)),
                                TRAP_DATA_NEG_516 => Some(Some((-516i64) as u64)),
                                TRAP_DATA_ZERO_516 => Some(Some(0x0000_0000_FFFF_FDFC)),
                                _ => None,
                            };
                            if let Some(override_x0) = x0_override {
                                stub.read_exit_regs_into(slot.index, regs);
                                if let Some(x0) = override_x0 {
                                    regs.pt.x[0] = x0;
                                }
                                // Always use `si_call_addr` (captured before arm64 `do_signal()`
                                // rewinds `pc -= 4` on `-ERESTARTSYS`/`-ERESTARTNOINTR`).
                                regs.pt.pc = st.addr;
                                regs.save_orig_x0();
                                Ok(Exit::Syscall)
                            } else {
                                // Forged `sig_errno` tag in RW SHM; kill stub fail-closed.
                                stub.terminate_and_reap();
                                Err(PlatformError::Backend(Errno::EIO.raw()))
                            }
                        } else {
                            // Forged `EXIT_SYSCALL` in RW SHM; kill stub fail-closed.
                            stub.terminate_and_reap();
                            Err(PlatformError::Backend(Errno::EIO.raw()))
                        }
                    }
                    EXIT_NOTIF_SYSCALL => {
                        if notif_fired {
                            stub.read_exit_regs_into(slot.index, regs);
                            regs.pt.x[0] = notif_x0;
                            regs.pt.pc = notif_pc;
                            regs.save_orig_x0();
                            Ok(Exit::Syscall)
                        } else {
                            // Hostile guest forged `EXIT_NOTIF_SYSCALL` without matching `notif_gen`.
                            stub.terminate_and_reap();
                            Err(PlatformError::Backend(Errno::EIO.raw()))
                        }
                    }
                    EXIT_FAULT => {
                        stub.read_exit_regs_into(slot.index, regs);
                        Ok(Exit::Fault {
                            addr: st.addr,
                            access: decode_arm64_esr(st.esr),
                        })
                    }
                    EXIT_SIGNAL => {
                        stub.read_exit_regs_into(slot.index, regs);
                        Ok(Exit::Signal(SignalInfo {
                            signo: st.signo,
                            code: st.code,
                            addr: st.addr,
                        }))
                    }
                    EXIT_KICKED => {
                        stub.read_exit_regs_into(slot.index, regs);
                        Ok(Exit::Kicked)
                    }
                    _ => {
                        // Invalid `sig_exit_kind` indicates corrupted/forged SHM; kill fail-closed.
                        stub.terminate_and_reap();
                        Err(PlatformError::Backend(Errno::EIO.raw()))
                    }
                }
            }
            Err(e) => Err(e),
        };

        // Clear `active` BEFORE releasing `slot.run` (B5 + M1).
        // If `kick()` raced with a non-Kicked exit (including `EXIT_NOTIF_SYSCALL`!),
        // leave `ks.pending = true` so the next `run()` returns `Exit::Kicked`.
        let kick_fired = {
            let mut ks = vcpu_state
                .kick_mu
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            ks.active = None;
            active_guard.disarm();
            let was_pending = ks.pending;
            if matches!(result, Ok(Exit::Kicked)) {
                ks.pending = false;
                vcpu_state.kick_pending.store(false, Ordering::Release);
            }
            was_pending
        };

        // Drain any excess queued `KICK_SIG (64)` signals before releasing `slot.run`:
        // - If `kick()` raced with a non-Kicked exit, or
        // - If both `kick()` and `NotifWatcher` sent `KICK_SIG (64)` in the same `run_gen`.
        let signals_sent = u8::from(kick_fired) + u8::from(notif_fired);
        let signals_consumed = u8::from(matches!(
            exit_kind_opt,
            Some(EXIT_KICKED | EXIT_NOTIF_SYSCALL)
        ));
        if signals_sent > signals_consumed && result.is_ok() {
            let _ = stub.rpc_drain_kick_locked(slot.index, &mut run);
        }

        result
    }

    #[cold]
    #[inline(never)]
    fn sync_fp_on_slot_slow(
        &self,
        vcpu: VcpuId,
        vcpu_state: &VcpuState,
        space: SpaceId,
        stub: &StubProcess,
        index: u32,
        run: &mut SlotRun,
    ) -> Result<(), PlatformError> {
        let (dirty, fp_to_load) = {
            let vi = vcpu_state
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (vi.fp_dirty_to_stub, vi.fp)
        };

        if run.fp_owner == Some(vcpu) && !dirty {
            return Ok(());
        }

        // A slot is rebound only after its previous vCPU had `destroy_vcpu` or `reset_vcpu`, so a
        // foreign owner's state is discarded. Fresh slots start with zeroed `fpsimd_context` in
        // `.Lst_arm64_spawn_child` (`run.fp_is_zero == true`), so skip `CMD_SET_FP` when the
        // target FP state is also clean zero (`FpState::default()`).
        let target_is_zero = fp_to_load == FpState::default();
        if !(run.fp_is_zero && target_is_zero) {
            #[cfg(test)]
            self.fp_set_rpc_count.fetch_add(1, Ordering::Relaxed);
            stub.rpc_set_fp_locked(index, run, &fp_to_load)?;
            run.fp_is_zero = target_is_zero;
            run.fp_dirty_from_guest = false;
        }
        run.fp_owner = Some(vcpu);
        let mut vi = vcpu_state
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        vi.fp_dirty_to_stub = false;
        vcpu_state.fp_dirty.store(false, Ordering::Release);
        vi.live = Some((space, index));
        vcpu_state.live_space.store(space.0, Ordering::Release);
        Ok(())
    }
}

// Keep unused-signal-constant warnings away while documenting handled signal set & ABI constants.
const _: [i32; 7] = [SIGSYS, SIGSEGV, SIGBUS, SIGFPE, SIGILL, SIGTRAP, KICK_SIG];
const _: [u32; 3] = [ESR_MAGIC, FPSIMD_MAGIC, MAP_RESERVE_FLAGS];
