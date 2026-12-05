//! [`SeccompTrapPlatform`] implementation of [`Platform`] and per-vCPU state
//! management for Linux x86-64 `systrap`.

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{SI_KERNEL, SIGBUS, SIGFPE, SIGILL, SIGSEGV, SIGSYS, SIGTRAP};
use rvisor_kernel_arch::x86_64::{UserRegs, X86_64_LAYOUT, eflags, is_canonical_user_addr};
use rvisor_kernel_arch::{AddressSpaceLayout, ArchKind, Regs};
use rvisor_kernel_core::{
    Access, DirtyFrames, Exit, GuestRange, MapSource, Platform, PlatformCaps, PlatformError, Prot,
    RegionId, SignalInfo, SpaceId, VcpuConfig, VcpuId,
};

use super::super::SeccompTrapConfig;
use super::super::common::{
    EXIT_FAULT, EXIT_KICKED, EXIT_SIGNAL, EXIT_SYSCALL, ShardedMap, errno_to_platform_error,
};
use super::abi::{
    ALTSTACK_OFFSET, ALTSTACK_STRIDE, EXIT_SYSCALL_PATCHED, KICK_SIG, LINUX_TASK_SIZE_MAX,
    MAX_VCPU_THREADS, MM_REQ_OFFSET, MprotectBatchOp, PROC_SHM_OFFSET, STUB_CODE_OFFSET,
    STUB_CODE_SIZE, UT_MAX_NR, VCPU_SHM_OFFSET, VCPU_SHM_STRIDE, decode_x86_fault_access,
    default_fp_image, has_kernel_fsgsbase, host_mxcsr_mask, host_xsave, mm_range_pieces,
    stub_code_memfd, stub_section_offsets, tsc_ticks_per_ns_q16,
};
use super::pool::StubPool;
use super::spawner::global_spawner;
use super::stub::{
    DyingStubs, HANDOVER_COMMITTED, HANDOVER_DESTROYING, HANDOVER_IDLE, HANDOVER_STAGED,
    StubMmapArgs, StubProcess, ThreadLease,
};
use super::usertrap::{MapEntry, UsertrapStats, UtIndex, lock_ut};
use crate::host::BackingRegistry;
use crate::ptrace::{
    prot_to_linux, resolve_device_range, resolve_map_source, validate_guest_range,
};
use crate::sys;

/// Snapshot all values currently stored in a [`ShardedMap`].
pub(super) fn sharded_map_values<K, V>(map: &ShardedMap<K, V>) -> Vec<Arc<V>> {
    let mut out = Vec::new();
    for shard in map.shards.iter() {
        let guard = shard
            .0
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        out.extend(guard.iter().map(|(_, v)| Arc::clone(v)));
    }
    out
}

struct VcpuKickState {
    /// True if a kick is pending (either pre-latched before `run()` or fired during `run()`).
    pending: bool,
    /// Raw pointer to the `StubProcess` and thread id currently executing this vCPU.
    /// Populated ONLY after acquiring the thread's `ThreadLease` from a live
    /// `&Arc<StubProcess>` owned by `Platform::run`, and ALWAYS cleared under `kick_mu`
    /// before releasing the lease or returning from `run_in_stub` (`ActiveGuard`, B5 + M1).
    active: Option<(*const StubProcess, i32)>,
}

// SAFETY: `active`'s raw pointer is only dereferenced while holding `VcpuState::kick_mu`, and
// `ActiveGuard` guarantees it is cleared under `kick_mu` before the `ThreadLease` is released
// and before the backing `Arc<StubProcess>` owned by `Platform::run` can be dropped.
unsafe impl Send for VcpuKickState {}

pub(super) struct VcpuInner {
    /// `host_xsave().size`-byte image.
    pub(super) fp: Vec<u8>,
    /// True while `fp` equals `default_fp_image()`.
    pub(super) fp_is_default: bool,
    fp_dirty_to_stub: bool,
    /// `(space, slot)` of the vCPU thread whose signal frame holds this vCPU's live FP state.
    pub(super) live: Option<(SpaceId, u32)>,
}

pub(super) struct VcpuState {
    /// True while a thread is currently inside `Platform::run` for this vCPU.
    running: AtomicBool,
    /// Atomic mirror of `kick_mu.pending` (always updated under `kick_mu` with Release)
    /// so `Platform::run` entry skips locking `kick_mu` when no kick is pre-latched.
    pub(super) kick_pending: AtomicBool,
    /// Lock order: `vcpu.kick_mu` -> `stub.reap_lock`.
    kick_mu: Mutex<VcpuKickState>,
    /// Atomic mirror of `inner.fp_dirty_to_stub` (always updated under `inner` with Release)
    /// so hot `run()` skips locking `inner`.
    pub(super) fp_dirty: AtomicBool,
    /// Atomic mirror of `inner.live.map_or(0, |(s, _)| s.0)` (`SpaceId` starts at 1, never 0;
    /// always updated under `inner` with Release) so same-space `run()` skips locking `inner`.
    pub(super) live_space: AtomicU64,
    /// Atomic hint mirror of `inner.live.map_or(0, |(_, slot)| slot)` (written with Relaxed
    /// under `inner` before `live_space.store(..., Release)`) so `lease_for_run` locates the
    /// vCPU's own thread without locking `inner`.
    pub(super) live_slot: AtomicU32,
    /// Leaf lock: never acquires any other lock while held.
    inner: Mutex<VcpuInner>,
}

struct RunningGuard<'a>(&'a VcpuState);

impl Drop for RunningGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        self.0.running.store(false, Ordering::Release);
    }
}

struct ActiveGuard<'a> {
    vcpu: &'a VcpuState,
    armed: bool,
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
        let mut ks = self.vcpu.lock_kick();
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
            live_slot: AtomicU32::new(0),
            inner: Mutex::new(VcpuInner {
                fp: default_fp_image().to_vec(),
                fp_is_default: true,
                fp_dirty_to_stub: false,
                live: None,
            }),
        }
    }

    fn lock_kick(&self) -> std::sync::MutexGuard<'_, VcpuKickState> {
        self.kick_mu
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn lock_inner(&self) -> std::sync::MutexGuard<'_, VcpuInner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn take_pending_kick(&self) -> bool {
        if !self.kick_pending.load(Ordering::Acquire) {
            return false;
        }
        let mut ks = self.lock_kick();
        let was = core::mem::take(&mut ks.pending);
        if was {
            self.kick_pending.store(false, Ordering::Release);
        }
        was
    }
}

/// White-box virtual layout of a live stub process inside `stub_reserved`.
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
    /// Process-wide RW page (`proc_state` at `+0x00`, `mm_ack_seq` / `mm_sleeping` /
    /// `mm_warden_sleeping` / `mm_ret` at `+0x40` / `+0x44` / `+0x48` / `+0x50`).
    pub proc_shm_addr: u64,
    /// Per-thread RW pages, slot `i` at `vcpu_shm_addr + i * 0x1000` (`state` at `+0x00`,
    /// `stub_sleeping` at `+0x04`, `rpc_ret` at `+0x28`, `stub_err` at `+0x30`,
    /// `sig_exit_kind` at `+0x80`; the same offsets the single-thread `ShmControl` used).
    pub vcpu_shm_addr: u64,
    pub vcpu_shm_stride: u64,
    pub altstack_addr: u64,
    pub altstack_stride: u64,
    pub max_vcpu_threads: u64,
    pub has_fsgsbase: bool,
}

/// Linux x86-64 `SECCOMP_RET_TRAP` execution platform implementing [`Platform`].
pub struct SeccompTrapPlatform {
    pub(super) registry: Arc<BackingRegistry>,
    pub(super) config: SeccompTrapConfig,
    pub(super) next_space_id: AtomicU64,
    next_vcpu_id: AtomicU32,
    pub(super) spaces: ShardedMap<SpaceId, StubProcess>,
    pub(super) vcpus: ShardedMap<VcpuId, VcpuState>,
    pub(super) ut_index: Arc<UtIndex>,
    pub(super) dying: DyingStubs,
    pub(super) stub_pool: Option<StubPool>,
    #[cfg(test)]
    pub(super) destroy_fast_count: AtomicU64,
    #[cfg(test)]
    pub(super) destroy_fallback_count: AtomicU64,
    #[cfg(test)]
    pub(super) destroy_shared_blocking_count: AtomicU64,
}

impl SeccompTrapPlatform {
    /// Create a new x86-64 [`SeccompTrapPlatform`] with the global
    /// [`BackingRegistry`] and default [`SeccompTrapConfig`] (adaptive, `spin_ns = 50_000`).
    pub fn new() -> Result<Self, PlatformError> {
        Self::with_registry_and_config(BackingRegistry::global(), SeccompTrapConfig::default())
    }

    /// Create a new x86-64 [`SeccompTrapPlatform`] with a custom [`SeccompTrapConfig`].
    pub fn with_config(config: SeccompTrapConfig) -> Result<Self, PlatformError> {
        Self::with_registry_and_config(BackingRegistry::global(), config)
    }

    /// Create a new x86-64 [`SeccompTrapPlatform`] using a specific [`BackingRegistry`].
    pub fn with_registry(registry: Arc<BackingRegistry>) -> Result<Self, PlatformError> {
        Self::with_registry_and_config(registry, SeccompTrapConfig::default())
    }

    /// Create a new x86-64 [`SeccompTrapPlatform`] using a specific
    /// [`BackingRegistry`] and [`SeccompTrapConfig`].
    pub fn with_registry_and_config(
        registry: Arc<BackingRegistry>,
        config: SeccompTrapConfig,
    ) -> Result<Self, PlatformError> {
        // Guest 4 KiB `X86_64_LAYOUT` mappings require a 4 KiB host page size.
        if sys::host_page_size() != X86_64_LAYOUT.page_size as usize {
            return Err(PlatformError::Unsupported);
        }
        // Warm up sealed stub code memfd, raw-cloned spawner, TSC calibration,
        // MXCSR mask, and FSGSBASE capability once up front.
        let _ = stub_code_memfd()?;
        let _ = global_spawner()?;
        if config.spin_ns != 0 {
            let _ = tsc_ticks_per_ns_q16();
        }
        let _ = host_mxcsr_mask();
        let _ = has_kernel_fsgsbase();

        let mut config = config;
        config.stub_pool_size = config
            .stub_pool_size
            .min(SeccompTrapConfig::MAX_STUB_POOL_SIZE);
        let ut_index = Arc::default();
        let stub_pool = StubPool::new(config.stub_pool_size, config, Arc::clone(&ut_index));

        Ok(Self {
            registry,
            config,
            next_space_id: AtomicU64::new(1),
            next_vcpu_id: AtomicU32::new(1),
            spaces: ShardedMap::new(),
            vcpus: ShardedMap::new(),
            ut_index,
            dying: DyingStubs::default(),
            stub_pool,
            #[cfg(test)]
            destroy_fast_count: AtomicU64::new(0),
            #[cfg(test)]
            destroy_fallback_count: AtomicU64::new(0),
            #[cfg(test)]
            destroy_shared_blocking_count: AtomicU64::new(0),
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

    /// Apply a batch of guest protection changes to `space`, amortising warden <-> stub
    /// MM-thread IPC across up to [`MAX_MPROTECT_BATCH`](super::abi::MAX_MPROTECT_BATCH)
    /// ranges per RPC.
    ///
    /// Every `(range, prot)` is validated up front before any usertrap restoration or MM
    /// RPC is issued, so invalid input fails cleanly with no partial mutation.
    pub fn protect_batch(
        &self,
        space: SpaceId,
        ops: &[(GuestRange, Prot)],
    ) -> Result<(), PlatformError> {
        let stub = self.get_space(space)?;
        if stub.is_fenced() {
            return Err(PlatformError::Backend(Errno::EBUSY.raw()));
        }
        if ops.is_empty() {
            return Ok(());
        }
        // Validate every range up front before mutating usertrap state or issuing any RPC.
        for &(at, _prot) in ops {
            validate_guest_range(&X86_64_LAYOUT, at)?;
        }
        let mut batch = Vec::with_capacity(ops.len());
        for &(at, prot) in ops {
            let linux_prot = prot_to_linux(prot) as u64;
            for (addr, len) in mm_range_pieces(at.start, at.len) {
                batch.push(MprotectBatchOp {
                    addr,
                    len,
                    prot: linux_prot,
                });
            }
        }
        let Some(ut) = &stub.ut else {
            return stub.rpc_mprotect_batch(&batch);
        };
        let mut u = lock_ut(ut);
        // Patched pages go back to their backing first, whatever the new protection.
        for &(at, _prot) in ops {
            let end = at.start + at.len;
            for page in u.changed(at.start, end) {
                stub.ut_restore(&mut u, &self.registry, page)?;
            }
        }
        let res = stub.rpc_mprotect_batch(&batch);
        let mut written = Vec::new();
        for &(at, prot) in ops {
            let end = at.start + at.len;
            for k in u.carve(at.start, end) {
                let e = u.maps.get_mut(&k).expect("carved entry");
                // On failure Linux may have applied part of the batch: keep the union.
                e.prot = if res.is_ok() {
                    prot
                } else {
                    e.prot.union(prot)
                };
                if prot.write()
                    && let Some((r, o)) = e.src
                {
                    written.push((r, o, o + (e.end - k)));
                }
            }
        }
        drop(u);
        for (r, lo, hi) in written {
            self.ut_drop_aliases(r, lo, hi);
        }
        res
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
            proc_shm_addr: stub.stub_base + PROC_SHM_OFFSET,
            vcpu_shm_addr: stub.stub_base + VCPU_SHM_OFFSET,
            vcpu_shm_stride: VCPU_SHM_STRIDE,
            altstack_addr: stub.stub_base + ALTSTACK_OFFSET,
            altstack_stride: ALTSTACK_STRIDE,
            max_vcpu_threads: MAX_VCPU_THREADS,
            has_fsgsbase: has_kernel_fsgsbase(),
        })
    }

    /// Syscall-site patching counters of `space`.
    #[doc(hidden)]
    pub fn debug_usertrap_stats(&self, space: SpaceId) -> Option<UsertrapStats> {
        self.get_space(space).ok().map(|s| s.ut_stats())
    }

    /// Replace the `MXCSR_MASK` `space`'s stub clamps with (tests of the stub-side clamp).
    #[doc(hidden)]
    pub fn debug_set_stub_mxcsr_mask(&self, space: SpaceId, mask: u32) {
        if let Ok(stub) = self.get_space(space) {
            // SAFETY: `mm_req_ptr` stays mapped for the lifetime of `StubProcess`.
            unsafe { core::ptr::write_volatile(&raw mut (*stub.mm_req_ptr).mxcsr_mask, mask) };
            // Changing the stub's clamp mask behind the platform's back invalidates clean-FP
            // skipping so the next `set_fp_state` pushes through `CMD_SET_FP`.
            for t in stub.created_threads() {
                t.fp_dirty_from_guest.store(true, Ordering::Release);
                t.fp_is_default.store(false, Ordering::Release);
            }
        }
    }

    /// Return `(slot, tid)` of every vCPU thread of `space`'s stub.
    #[doc(hidden)]
    pub fn debug_vcpu_threads(&self, space: SpaceId) -> Vec<(u32, i32)> {
        self.get_space(space)
            .map(|s| s.created_threads().map(|t| (t.slot, t.tid)).collect())
            .unwrap_or_default()
    }

    /// Return `(get_fp_rpcs, set_fp_rpcs)` sent to `space`'s stub.
    #[cfg(test)]
    pub(super) fn debug_fp_rpc_counts(&self, space: SpaceId) -> Option<(u64, u64)> {
        self.get_space(space).ok().map(|s| {
            (
                s.fp_get_rpc_count.load(Ordering::Relaxed),
                s.fp_set_rpc_count.load(Ordering::Relaxed),
            )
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

    /// Drop `vcpu`'s live stub-thread ownership in whichever space it last ran in.
    fn release_vcpu(&self, vcpu: VcpuId, state: &VcpuState) {
        let live = {
            let mut vi = state.lock_inner();
            let live = vi.live.take();
            vi.fp_dirty_to_stub = false;
            state.fp_dirty.store(false, Ordering::Release);
            state.live_slot.store(0, Ordering::Relaxed);
            state.live_space.store(0, Ordering::Release);
            live
        };
        if let Some((space_id, slot)) = live
            && let Ok(stub) = self.get_space(space_id)
        {
            stub.clear_fp_owner_if(slot, vcpu);
        }
    }

    /// Store FP state pulled off `(space, slot)` into `owner`'s cache, if still live there.
    fn store_pulled_fp(&self, owner: VcpuId, space: SpaceId, slot: u32, fp: Option<Vec<u8>>) {
        if let Ok(v) = self.get_vcpu(owner) {
            let mut vi = v.lock_inner();
            if vi.live == Some((space, slot)) {
                if let Some(fp) = fp
                    && !vi.fp_dirty_to_stub
                {
                    vi.fp_is_default = fp.as_slice() == default_fp_image();
                    vi.fp = fp;
                }
                vi.live = None;
                v.live_space.store(0, Ordering::Release);
            }
        }
    }
}

impl Drop for SeccompTrapPlatform {
    fn drop(&mut self) {
        // Stop and join the refill thread and reap all pooled stubs first so no new
        // stub is spawned while live and dying spaces are torn down.
        drop(self.stub_pool.take());
        // Kill and synchronously reap all remaining non-handed-off stub processes.
        let remaining = self.spaces.drain_values();
        for stub in remaining {
            if !stub.skips_teardown() {
                stub.terminate_and_reap();
            }
        }
        drop(self.dying.take_all());
    }
}

impl Platform for SeccompTrapPlatform {
    fn caps(&self) -> PlatformCaps {
        PlatformCaps {
            arch: ArchKind::X86_64,
            cpu_feature_masking: false,
            native_dirty_tracking: false,
            precise_fault_access: true,
            device_mapping: true,
            vcpu_thread_movable: true,
            fp_state: host_xsave().layout(),
        }
    }

    fn layout(&self) -> AddressSpaceLayout {
        X86_64_LAYOUT
    }

    fn new_address_space(&self) -> Result<SpaceId, PlatformError> {
        let id = SpaceId(self.next_space_id.fetch_add(1, Ordering::Relaxed));
        drop(self.dying.sweep(None));
        let stub = if let Some(mut pooled) = self.stub_pool.as_ref().and_then(StubPool::take) {
            pooled.space = id;
            pooled
        } else {
            StubProcess::spawn(self.config, id, Arc::clone(&self.ut_index))?
        };
        self.spaces.insert(id, id.0 as usize, Arc::new(stub));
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
                return Err(match cur {
                    HANDOVER_COMMITTED | HANDOVER_STAGED | HANDOVER_DESTROYING => {
                        PlatformError::InvalidArgument
                    }
                    _ => PlatformError::Backend(Errno::EBUSY.raw()),
                });
            }
        }
        let Some(stub) = self.spaces.remove(space, space.0 as usize) else {
            return Err(PlatformError::InvalidArgument);
        };

        // Pull live FP state out of idle vCPU threads before killing the stub. Threads
        // still running guest code are skipped: their `run` returns an error once the stub
        // dies. Every RPC is bounded by `INTERNAL_RPC_TIMEOUT_NS` (B2).
        let owners: Vec<(u32, VcpuId)> = stub
            .created_threads()
            .filter_map(|t| Some((t.slot, t.owner()?)))
            .collect();
        for (slot, owner) in owners {
            // Skip `CMD_GET_FP` when `owner` already has a pending `set_fp_state`, is no
            // longer live on `(space, slot)`, or the thread has not run guest code since
            // the last sync.
            let needs_pull = self.get_vcpu(owner).is_ok_and(|v| {
                !v.fp_dirty.load(Ordering::Acquire)
                    && v.live_space.load(Ordering::Acquire) == space.0
                    && v.live_slot.load(Ordering::Relaxed) == slot
            });
            let alive = needs_pull && !stub.proc_dead() && !stub.poll_stub_exited();
            let lease = stub.lease_if_owner(slot, owner, false);
            let fp = match lease.as_ref() {
                Some(lease)
                    if alive && lease.thread.fp_dirty_from_guest.load(Ordering::Acquire) =>
                {
                    stub.rpc_get_fp(lease.thread).ok()
                }
                _ => None,
            };
            let pulled = fp.is_some();
            self.store_pulled_fp(owner, space, slot, fp);
            if pulled && let Some(lease) = lease {
                lease
                    .thread
                    .fp_dirty_from_guest
                    .store(false, Ordering::Release);
            }
        }

        // The caller may reuse the guest's frames as soon as this returns, so the stub must
        // have lost them by then. It is reaped by a later sweep, unless a concurrent call
        // still holds the stub and needs to see it dead.
        match Arc::try_unwrap(stub) {
            Ok(stub) if stub.revoke_guest_memory_and_kill() => {
                #[cfg(test)]
                self.destroy_fast_count.fetch_add(1, Ordering::Relaxed);
                drop(self.dying.sweep(Some(stub)));
            }
            Ok(stub) => {
                #[cfg(test)]
                self.destroy_fallback_count.fetch_add(1, Ordering::Relaxed);
                drop(stub);
            }
            Err(stub) => {
                #[cfg(test)]
                self.destroy_shared_blocking_count
                    .fetch_add(1, Ordering::Relaxed);
                stub.terminate_and_reap();
            }
        }
        Ok(())
    }

    fn new_vcpu(&self, cfg: &VcpuConfig) -> Result<VcpuId, PlatformError> {
        let state = Arc::new(VcpuState::new());
        let id = if cfg.id.0 != 0 {
            if !self
                .vcpus
                .insert_if_absent(cfg.id, cfg.id.0 as usize, state)
            {
                return Err(PlatformError::InvalidArgument);
            }
            cfg.id
        } else {
            loop {
                let cand = VcpuId(self.next_vcpu_id.fetch_add(1, Ordering::Relaxed));
                if cand.0 != 0
                    && self
                        .vcpus
                        .insert_if_absent(cand, cand.0 as usize, Arc::clone(&state))
                {
                    break cand;
                }
            }
        };
        Ok(id)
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
            let mut ks = state.lock_kick();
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
        validate_guest_range(&X86_64_LAYOUT, at)?;
        let stub = self.get_space(space)?;
        if stub.is_fenced() {
            return Err(PlatformError::Backend(Errno::EBUSY.raw()));
        }
        // Keep `resolved._fd_guard` alive across `sendmsg(SCM_RIGHTS)` and the stub `mmap` RPC!
        // A device descriptor never enters the fd cache: `CMD_MMAP` maps it and closes it.
        let (resolved, region) = match src {
            MapSource::Extents(run) => (
                resolve_map_source(&self.registry, &X86_64_LAYOUT, at, src)?,
                Some(run.region),
            ),
            MapSource::Device(dev) => (
                resolve_device_range(&self.registry, &X86_64_LAYOUT, at, dev)?,
                None,
            ),
        };
        let cache_key = region.zip(resolved._fd_guard.as_ref());
        let mut ut = stub.ut.as_ref().map(lock_ut);
        let res = stub.rpc_mmap(
            StubMmapArgs {
                addr: at.start,
                len: at.len,
                prot: prot_to_linux(prot) as u64,
                flags: resolved.flags as u64,
                fd: resolved.fd,
                offset: resolved.file_offset,
            },
            cache_key,
        );
        drop(resolved);
        let end = at.start + at.len;
        if let Some(u) = ut.as_deref_mut() {
            for page in u.changed(at.start, end) {
                if res.is_ok() {
                    stub.ut_forget(u, page, true);
                } else if stub.ut_restore(u, &self.registry, page).is_err() {
                    // `ut_restore` failed both remap and unmap and terminated the stub
                    // fail-closed so no untracked private copy survives.
                    break;
                }
            }
            // On failure keep the old entries: the old mapping may still be there, and a
            // stale entry only makes `writable_alias` more conservative.
            if res.is_ok() {
                u.remove(at.start, end);
                let src = match src {
                    MapSource::Extents(run) => Some((run.region, run.offset)),
                    MapSource::Device(_) => None,
                };
                u.maps.insert(at.start, MapEntry { end, src, prot });
            }
        }
        drop(ut);
        if res.is_ok()
            && prot.write()
            && let MapSource::Extents(run) = src
        {
            self.ut_drop_aliases(run.region, run.offset, run.offset + run.len);
        }
        res
    }

    // `mprotect` / `munmap` on Thread 0 return only after Linux has flushed the TLB of
    // every CPU running this mm, so no vCPU thread can observe the old mapping afterwards.
    fn protect(&self, space: SpaceId, at: GuestRange, prot: Prot) -> Result<(), PlatformError> {
        validate_guest_range(&X86_64_LAYOUT, at)?;
        let stub = self.get_space(space)?;
        if stub.is_fenced() {
            return Err(PlatformError::Backend(Errno::EBUSY.raw()));
        }
        let linux_prot = prot_to_linux(prot) as u64;
        let Some(ut) = &stub.ut else {
            return stub.rpc_mprotect(at.start, at.len, linux_prot);
        };
        let end = at.start + at.len;
        let mut u = lock_ut(ut);
        // Patched pages go back to their backing first, whatever the new protection.
        for page in u.changed(at.start, end) {
            stub.ut_restore(&mut u, &self.registry, page)?;
        }
        let res = stub.rpc_mprotect(at.start, at.len, linux_prot);
        let mut written = Vec::new();
        for k in u.carve(at.start, end) {
            let e = u.maps.get_mut(&k).expect("carved entry");
            // On failure Linux may have applied part of it: keep the union.
            e.prot = if res.is_ok() {
                prot
            } else {
                e.prot.union(prot)
            };
            if prot.write()
                && let Some((r, o)) = e.src
            {
                written.push((r, o, o + (e.end - k)));
            }
        }
        drop(u);
        for (r, lo, hi) in written {
            self.ut_drop_aliases(r, lo, hi);
        }
        res
    }

    fn protect_batch(
        &self,
        space: SpaceId,
        ops: &[(GuestRange, Prot)],
    ) -> Result<(), PlatformError> {
        SeccompTrapPlatform::protect_batch(self, space, ops)
    }

    fn quiesce(&self, space: SpaceId) -> Result<(), PlatformError> {
        SeccompTrapPlatform::quiesce(self, space)
    }

    fn unmap(&self, space: SpaceId, at: GuestRange) -> Result<(), PlatformError> {
        validate_guest_range(&X86_64_LAYOUT, at)?;
        let stub = self.get_space(space)?;
        if stub.is_fenced() {
            return Err(PlatformError::Backend(Errno::EBUSY.raw()));
        }
        let Some(ut) = &stub.ut else {
            return stub.rpc_munmap(at.start, at.len);
        };
        let end = at.start + at.len;
        let mut u = lock_ut(ut);
        let res = stub.rpc_munmap(at.start, at.len);
        for page in u.changed(at.start, end) {
            if res.is_ok() {
                stub.ut_forget(&mut u, page, true);
            } else if stub.ut_restore(&mut u, &self.registry, page).is_err() {
                // `ut_restore` failed both remap and unmap and terminated the stub
                // fail-closed so no untracked private copy survives.
                break;
            }
        }
        if res.is_ok() {
            u.remove(at.start, end);
        }
        res
    }

    fn run(&self, vcpu: VcpuId, space: SpaceId, regs: &mut Regs) -> Result<Exit, PlatformError> {
        let vcpu_state = self.get_vcpu(vcpu)?;
        let stub = self.get_space(space)?;
        if stub.is_fenced() {
            return Err(PlatformError::Backend(Errno::EBUSY.raw()));
        }

        // 1. Mark vCPU running & consume a pre-latched kick (without publishing `active`
        //    yet, preventing cross-vCPU spurious kicks — M1).
        if vcpu_state
            .running
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return Err(PlatformError::InvalidArgument);
        }
        let _running_guard = RunningGuard(&vcpu_state);
        if vcpu_state.kick_pending.load(Ordering::Acquire) {
            let mut ks = vcpu_state.lock_kick();
            if ks.pending {
                ks.pending = false;
                vcpu_state.kick_pending.store(false, Ordering::Release);
                return Ok(Exit::Kicked);
            }
        }

        // 2. Validate guest registers before touching the stub (M3):
        //    - Reject non-canonical / >= TASK_SIZE_MAX `fs_base` or `gs_base` cleanly.
        if regs.fs_base >= LINUX_TASK_SIZE_MAX || regs.gs_base >= LINUX_TASK_SIZE_MAX {
            return Err(PlatformError::InvalidArgument);
        }
        //    - Non-canonical or kernel `rip` raises `#GP` (`SIGSEGV`, `SI_KERNEL`, `addr=0`).
        if !is_canonical_user_addr(regs.rip) {
            return Ok(Exit::Signal(SignalInfo {
                signo: SIGSEGV,
                code: SI_KERNEL,
                addr: 0,
            }));
        }
        //    - `rip` inside Rule H2 `stub_reserved` is unmapped from the guest's perspective.
        if X86_64_LAYOUT.stub_reserved.contains(regs.rip) {
            return Ok(Exit::Fault {
                addr: regs.rip,
                access: Access::EXEC,
            });
        }

        //    - Single-stepping onto a patched site: run its `mov` here and resume at the
        //      old `syscall` (`#UD`, turned back into the syscall).
        if regs.eflags & eflags::TF != 0
            && let Some(ut) = &stub.ut
            && let Some(&nr) = lock_ut(ut).sites.get(&regs.rip)
        {
            regs.rax = u64::from(nr);
            regs.rip += 5;
        }

        // 3. B6: pull `vcpu`'s live FP state out of another space BEFORE leasing a thread
        //    here, so one operation never holds two thread leases.
        self.pull_fp_from_other_space(vcpu, &vcpu_state, space)?;

        // 4. Execute on a vCPU thread of the target stub.
        self.run_in_stub(vcpu, &vcpu_state, space, &stub, regs)
    }

    fn get_fp_state(&self, vcpu: VcpuId, out: &mut [u8]) -> Result<(), PlatformError> {
        let sz = host_xsave().size;
        if out.len() < sz {
            return Err(PlatformError::InvalidArgument);
        }
        let vcpu_state = self.get_vcpu(vcpu)?;
        let (live, dirty) = {
            let vi = vcpu_state.lock_inner();
            (vi.live, vi.fp_dirty_to_stub)
        };

        if let Some((space_id, slot)) = live
            && !dirty
            && let Ok(stub) = self.get_space(space_id)
        {
            if stub.is_fenced() {
                return Err(PlatformError::Backend(Errno::EBUSY.raw()));
            }
            if let Some(lease) = stub.lease_if_owner(slot, vcpu, true) {
                if stub.is_fenced() {
                    return Err(PlatformError::Backend(Errno::EBUSY.raw()));
                }
                if lease.thread.fp_dirty_from_guest.load(Ordering::Acquire) {
                    let live_fp = stub.rpc_get_fp(lease.thread)?;
                    let is_default = live_fp.as_slice() == default_fp_image();
                    out[..sz].copy_from_slice(&live_fp);
                    let mut vi = vcpu_state.lock_inner();
                    if !vi.fp_dirty_to_stub {
                        vi.fp_is_default = is_default;
                        vi.fp = live_fp;
                        // Clear `fp_dirty_from_guest` only after `vi.fp` holds the pulled
                        // state so concurrent `set_fp_state` cannot skip against stale `vi.fp`.
                        lease
                            .thread
                            .fp_dirty_from_guest
                            .store(false, Ordering::Release);
                        if is_default {
                            lease.thread.fp_is_default.store(true, Ordering::Release);
                        }
                    }
                } else {
                    out[..sz].copy_from_slice(&vcpu_state.lock_inner().fp);
                }
            } else {
                out[..sz].copy_from_slice(&vcpu_state.lock_inner().fp);
            }
        } else {
            out[..sz].copy_from_slice(&vcpu_state.lock_inner().fp);
        }
        Ok(())
    }

    fn set_fp_state(&self, vcpu: VcpuId, data: &[u8]) -> Result<(), PlatformError> {
        let xs = host_xsave();
        if data.len() < xs.size {
            return Err(PlatformError::InvalidArgument);
        }
        let vcpu_state = self.get_vcpu(vcpu)?;
        let mut filtered = vec![0u8; xs.size];
        xs.filter(data, xs.guest_mask, &mut filtered);
        let is_default = filtered.as_slice() == default_fp_image();
        let live_clean = match vcpu_state.live_space.load(Ordering::Acquire) {
            0 => None,
            ls => {
                let slot = vcpu_state.live_slot.load(Ordering::Relaxed);
                self.get_space(SpaceId(ls)).ok().and_then(|stub| {
                    let t = stub.thread(slot)?;
                    let clean = !vcpu_state.running.load(Ordering::Acquire)
                        && t.owner() == Some(vcpu)
                        && !t.fp_dirty_from_guest.load(Ordering::Acquire);
                    clean.then_some((SpaceId(ls), slot))
                })
            }
        };
        let mut vi = vcpu_state.lock_inner();
        let already_synced = !vi.fp_dirty_to_stub
            && vi.fp == filtered
            && (vi.live.is_none() || vi.live == live_clean);
        if !already_synced {
            vi.fp = filtered;
            vi.fp_is_default = is_default;
            vi.fp_dirty_to_stub = true;
            vcpu_state.fp_dirty.store(true, Ordering::Release);
        }
        Ok(())
    }

    fn kick(&self, vcpu: VcpuId) -> Result<(), PlatformError> {
        let vcpu_state = self.get_vcpu(vcpu)?;
        // Hold `kick_mu` across the thread-directed `tgkill` (lock order: `kick_mu` ->
        // `reap_lock`) so `run()` exit + `rpc_drain_kick()` can never run before `KICK_SIG`
        // is enqueued on this vCPU's own thread, and never on a reaped stub (B5 + M1).
        let mut ks = vcpu_state.lock_kick();
        if ks.pending {
            return Ok(());
        }
        ks.pending = true;
        vcpu_state.kick_pending.store(true, Ordering::Release);
        if let Some((stub_ptr, tid)) = ks.active {
            // SAFETY: Holding `kick_mu` guarantees `run_in_stub` cannot release the
            // `ThreadLease` or return and drop the `Arc<StubProcess>` backing `stub_ptr`
            // until we release `kick_mu`.
            let stub = unsafe { &*stub_ptr };
            match stub.send_thread_signal(tid, KICK_SIG) {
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
    /// Count a `SIGSYS` syscall at its site and patch the site once it is hot.
    fn ut_note_trap(&self, stub: &StubProcess, regs: &UserRegs) {
        let Some(ut) = &stub.ut else {
            return;
        };
        let site = regs.rip.wrapping_sub(7);
        let Ok(nr) = u32::try_from(regs.orig_rax) else {
            return;
        };
        let mut u = lock_ut(ut);
        if nr > UT_MAX_NR || u.sites.contains_key(&site) {
            return;
        }
        if u.hits.len() >= 4096 && !u.hits.contains_key(&site) {
            u.hits.clear();
        }
        let n = u.hits.entry(site).or_insert(0);
        if *n == u32::MAX {
            return;
        }
        *n += 1;
        if *n < stub.ut_threshold {
            return;
        }
        let page = site & !0xfff;
        let backing = u.entry(page).and_then(|(start, e)| {
            let (r, o) = e.src?;
            Some((r, o + (page - start)))
        });
        // A new copy is in the index before the other spaces are checked, so a writable
        // mapping made after the check finds it and drops it (`ut_drop_aliases`).
        let fresh = backing.filter(|_| !u.pages.contains_key(&page));
        if let Some(key) = fresh {
            stub.ut_index.add(key, (stub.space, page));
        }
        let next = match backing.map(|(r, o)| self.ut_writable_elsewhere(stub.space, r, o)) {
            Some(Some(false)) => match stub.ut_patch(&mut u, &self.registry, site, nr) {
                Ok(()) => None,
                Err(_) => Some(u32::MAX),
            },
            Some(None) => Some(0), // another space is busy: count again
            _ => Some(u32::MAX),
        };
        if let Some(key) = fresh
            && !u.pages.contains_key(&page)
        {
            stub.ut_index.remove(key, (stub.space, page));
        }
        match next {
            Some(n) => {
                u.hits.insert(site, n);
            }
            None => {
                u.hits.remove(&site);
            }
        }
    }

    /// Whether the backing page `(region, off)` is mapped writable in another space
    /// (`None` if one of them is busy; the caller holds its own space's state).
    fn ut_writable_elsewhere(&self, me: SpaceId, region: RegionId, off: u64) -> Option<bool> {
        for shard in self.spaces.shards.iter() {
            let guard = shard
                .0
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for &(id, ref stub) in guard.iter() {
                if id == me {
                    continue;
                }
                let Some(ut) = &stub.ut else {
                    continue;
                };
                match ut.try_lock() {
                    Ok(u) if u.writable_alias(region, off, off + 4096) => return Some(true),
                    Ok(_) => {}
                    Err(std::sync::TryLockError::Poisoned(p)) => {
                        if p.into_inner().writable_alias(region, off, off + 4096) {
                            return Some(true);
                        }
                    }
                    Err(std::sync::TryLockError::WouldBlock) => return None,
                }
            }
        }
        Some(false)
    }

    /// `[lo, hi)` of `region` was just mapped writable: drop every patched copy of it.
    fn ut_drop_aliases(&self, region: RegionId, lo: u64, hi: u64) {
        for (space, page) in self.ut_index.hits(region, lo, hi) {
            let Ok(stub) = self.get_space(space) else {
                continue;
            };
            if stub.is_fenced() {
                continue;
            }
            let Some(ut) = &stub.ut else {
                continue;
            };
            let mut u = lock_ut(ut);
            if u.pages
                .get(&page)
                .is_some_and(|pp| pp.key.0 == region && pp.key.1 + 4096 > lo && pp.key.1 < hi)
                && stub.ut_restore(&mut u, &self.registry, page).is_err()
            {
                // `ut_restore` already terminated and reaped the stub fail-closed so no
                // stale patched copy can survive a writable alias in another space.
                continue;
            }
        }
    }

    /// Pull `vcpu`'s live FP state out of a different space BEFORE leasing a thread in the
    /// target space, eliminating lease-order deadlocks during concurrent A<->B migrations (B6).
    #[inline]
    fn pull_fp_from_other_space(
        &self,
        vcpu: VcpuId,
        vcpu_state: &VcpuState,
        target_space: SpaceId,
    ) -> Result<(), PlatformError> {
        if vcpu_state.fp_dirty.load(Ordering::Acquire) {
            return Ok(());
        }
        let ls = vcpu_state.live_space.load(Ordering::Acquire);
        if ls == 0 || ls == target_space.0 {
            return Ok(());
        }
        self.pull_fp_from_other_space_slow(vcpu, vcpu_state, target_space)
    }

    #[cold]
    #[inline(never)]
    pub(super) fn pull_fp_from_other_space_slow(
        &self,
        vcpu: VcpuId,
        vcpu_state: &VcpuState,
        target_space: SpaceId,
    ) -> Result<(), PlatformError> {
        let (dirty, live) = {
            let vi = vcpu_state.lock_inner();
            (vi.fp_dirty_to_stub, vi.live)
        };
        if dirty {
            return Ok(());
        }
        let Some((other_space, slot)) = live else {
            return Ok(());
        };
        if other_space == target_space {
            return Ok(());
        }
        let Ok(other_stub) = self.get_space(other_space) else {
            return Ok(());
        };
        if other_stub.is_fenced() {
            return Err(PlatformError::Backend(Errno::EBUSY.raw()));
        }
        if let Some(lease) = other_stub.lease_if_owner(slot, vcpu, true) {
            if other_stub.is_fenced() {
                return Err(PlatformError::Backend(Errno::EBUSY.raw()));
            }
            let pulled = if lease.thread.fp_dirty_from_guest.load(Ordering::Acquire) {
                Some(other_stub.rpc_get_fp(lease.thread)?)
            } else {
                None
            };
            let did_pull = pulled.is_some();
            // Store before releasing and before clearing `fp_dirty_from_guest` so a concurrent
            // `set_fp_state` cannot observe `!fp_dirty_from_guest` with stale `vi.fp`.
            self.store_pulled_fp(vcpu, other_space, slot, pulled);
            if did_pull {
                lease
                    .thread
                    .fp_dirty_from_guest
                    .store(false, Ordering::Release);
            }
            #[cfg(test)]
            run_fp_handoff_hook();
            other_stub.set_fp_owner(lease.thread, None);
        }
        Ok(())
    }

    fn run_in_stub(
        &self,
        vcpu: VcpuId,
        vcpu_state: &VcpuState,
        space: SpaceId,
        stub: &Arc<StubProcess>,
        regs: &mut Regs,
    ) -> Result<Exit, PlatformError> {
        let Some(lease) = stub.lease_for_run(vcpu, vcpu_state, space)? else {
            return Ok(Exit::Kicked);
        };

        // Lazily synchronize FP state ONLY on vCPU/thread switch or explicit `set_fp_state`.
        self.sync_fp_on_thread(vcpu, vcpu_state, space, stub, &lease)?;

        // Publish `active` only now that we own the thread; re-check `pending` atomically
        // under `kick_mu` so no kick during lease or FP sync is ever lost (M1).
        {
            let mut ks = vcpu_state.lock_kick();
            if ks.pending {
                ks.pending = false;
                vcpu_state.kick_pending.store(false, Ordering::Release);
                return Ok(Exit::Kicked);
            }
            ks.active = Some((core::ptr::from_ref(stub.as_ref()), lease.thread.tid));
        }
        // Declared after `lease` so even on unwind `ks.active` is cleared under `kick_mu`
        // before `lease` is released and before `run_in_stub` returns.
        let mut active_guard = ActiveGuard::new(vcpu_state);

        let t = lease.thread;
        // Guest execution (both SIGSYS and usertrap patched paths) may modify any FP/vector
        // register; mark dirty before resuming so even error/kick exits stay conservative.
        t.fp_is_default.store(false, Ordering::Release);
        t.fp_dirty_from_guest.store(true, Ordering::Release);
        stub.write_resume_cmd(t, regs);
        stub.signal_cmd(t);
        let result = stub.wait_for_guest_exit(t).and_then(|()| {
            let (exit_kind, signo, code, addr, err, trapno) = stub.read_exit_state(t, regs);
            match exit_kind {
                EXIT_SYSCALL => {
                    t.sigsys_exits.fetch_add(1, Ordering::Relaxed);
                    self.ut_note_trap(stub, regs);
                    Ok(Exit::Syscall)
                }
                EXIT_SYSCALL_PATCHED => {
                    t.patched_exits.fetch_add(1, Ordering::Relaxed);
                    Ok(Exit::Syscall)
                }
                EXIT_SIGNAL if signo == SIGILL && stub.ut_fix_sigill(regs) => {
                    t.ud_exits.fetch_add(1, Ordering::Relaxed);
                    Ok(Exit::Syscall)
                }
                EXIT_FAULT => {
                    stub.ut_rewind(regs);
                    Ok(Exit::Fault {
                        addr,
                        access: decode_x86_fault_access(trapno, err),
                    })
                }
                EXIT_SIGNAL => {
                    stub.ut_rewind(regs);
                    Ok(Exit::Signal(SignalInfo { signo, code, addr }))
                }
                EXIT_KICKED => Ok(Exit::Kicked),
                _ => {
                    // Invalid `sig_exit_kind` indicates corrupted/forged SHM; kill fail-closed.
                    stub.terminate_and_reap();
                    Err(PlatformError::Backend(Errno::EIO.raw()))
                }
            }
        });

        // Clear `active` BEFORE releasing the lease (B5 + M1). If `kick()` raced with a
        // non-Kicked exit, leave `pending` set so the next `run()` returns `Exit::Kicked`, and
        // drain any queued `KICK_SIG (64)` so it can never reach the next vCPU on this thread.
        let kick_fired = {
            let mut ks = vcpu_state.lock_kick();
            ks.active = None;
            active_guard.disarm();
            let was_pending = ks.pending;
            if matches!(result, Ok(Exit::Kicked)) {
                ks.pending = false;
                vcpu_state.kick_pending.store(false, Ordering::Release);
            }
            was_pending
        };
        if kick_fired && !matches!(result, Ok(Exit::Kicked)) && result.is_ok() {
            let _ = stub.rpc_drain_kick(t);
        }

        result
    }

    #[inline]
    fn sync_fp_on_thread(
        &self,
        vcpu: VcpuId,
        vcpu_state: &VcpuState,
        space: SpaceId,
        stub: &StubProcess,
        lease: &ThreadLease<'_>,
    ) -> Result<(), PlatformError> {
        // Hot path: same vCPU, same thread, FP untouched by warden -> zero syscalls,
        // zero `vcpu_state.inner` lock, zero XSAVE buffer copy!
        if lease.thread.owner() == Some(vcpu) && !vcpu_state.fp_dirty.load(Ordering::Acquire) {
            return Ok(());
        }
        self.sync_fp_on_thread_slow(vcpu, vcpu_state, space, stub, lease)
    }

    #[cold]
    #[inline(never)]
    pub(super) fn sync_fp_on_thread_slow(
        &self,
        vcpu: VcpuId,
        vcpu_state: &VcpuState,
        space: SpaceId,
        stub: &StubProcess,
        lease: &ThreadLease<'_>,
    ) -> Result<(), PlatformError> {
        let current_owner = lease.thread.owner();
        let (fp_to_load, vcpu_fp_is_default) = {
            let vi = vcpu_state.lock_inner();
            if current_owner == Some(vcpu) && !vi.fp_dirty_to_stub {
                return Ok(());
            }
            (vi.fp.clone(), vi.fp_is_default)
        };

        // 1. If a DIFFERENT vCPU owns this thread's FPU, save its live FP state first
        //    (skipping `CMD_GET_FP` if the thread has not run guest code since last sync).
        if let Some(other) = current_owner
            && other != vcpu
        {
            let saved = if lease.thread.fp_dirty_from_guest.load(Ordering::Acquire) {
                Some(stub.rpc_get_fp(lease.thread)?)
            } else {
                None
            };
            let did_save = saved.is_some();
            // Store before releasing and before clearing `fp_dirty_from_guest` so a concurrent
            // `set_fp_state(other, ...)` cannot observe `!fp_dirty_from_guest` with stale `vi.fp`.
            self.store_pulled_fp(other, space, lease.thread.slot, saved);
            if did_save {
                lease
                    .thread
                    .fp_dirty_from_guest
                    .store(false, Ordering::Release);
            }
            #[cfg(test)]
            run_fp_handoff_hook();
            stub.set_fp_owner(lease.thread, None);
        }

        // 2. Push `vcpu`'s FP state into this thread, skipping `CMD_SET_FP` when both
        //    the vCPU and the thread already hold the architectural initial FP state.
        let skip_set = vcpu_fp_is_default && lease.thread.fp_is_default.load(Ordering::Acquire);
        if !skip_set {
            stub.rpc_set_fp(lease.thread, &fp_to_load)?;
            lease
                .thread
                .fp_is_default
                .store(vcpu_fp_is_default, Ordering::Release);
        }
        lease
            .thread
            .fp_dirty_from_guest
            .store(false, Ordering::Release);
        stub.set_fp_owner(lease.thread, Some(vcpu));
        let mut vi = vcpu_state.lock_inner();
        vi.fp = fp_to_load;
        vi.fp_is_default = vcpu_fp_is_default;
        vi.fp_dirty_to_stub = false;
        let now = (space, lease.thread.slot);
        let left = vi.live.replace(now).filter(|&old| old != now);
        vcpu_state.fp_dirty.store(false, Ordering::Release);
        vcpu_state
            .live_slot
            .store(lease.thread.slot, Ordering::Relaxed);
        vcpu_state.live_space.store(space.0, Ordering::Release);
        drop(vi);
        // A new image replaced what the thread left behind holds: free it for other vCPUs.
        if let Some((old_space, old_slot)) = left
            && let Ok(old) = self.get_space(old_space)
        {
            old.clear_fp_owner_if(old_slot, vcpu);
        }
        Ok(())
    }
}

// Keep unused-signal-constant warnings away while documenting handled signal set.
const _: [i32; 7] = [SIGSYS, SIGSEGV, SIGBUS, SIGFPE, SIGILL, SIGTRAP, KICK_SIG];

#[cfg(test)]
thread_local! {
    /// Runs once on this thread where FP state taken off a stub thread has been stored and
    /// the thread is not yet released.
    pub(super) static FP_HANDOFF_HOOK: core::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { core::cell::RefCell::new(None) };
}

#[cfg(test)]
fn run_fp_handoff_hook() {
    if let Some(hook) = FP_HANDOFF_HOOK.with(|h| h.borrow_mut().take()) {
        hook();
    }
}
