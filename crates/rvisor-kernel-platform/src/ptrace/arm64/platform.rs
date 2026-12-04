//! [`PtracePlatform`] struct, vCPU/address-space state, and [`Platform`] trait implementation.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock, Weak};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::{ARM64_LAYOUT, Arm64, FpState};
use rvisor_kernel_arch::{AddressSpaceLayout, Arch, ArchKind, Regs};
use rvisor_kernel_core::{
    DirtyFrames, Exit, GuestRange, MapSource, Platform, PlatformCaps, PlatformError, Prot, SpaceId,
    VcpuConfig, VcpuId,
};

use crate::host::BackingRegistry;
use crate::ptrace::{
    prot_to_linux, resolve_device_range, resolve_map_source, validate_guest_range,
};
use crate::sys;

use super::ctrl::CtrlHandle;
use super::runner::{ExecRunner, SyscallWorkaroundMode, VcpuKickState};
use super::stub::{StubPage, ensure_stub_page};

pub(super) struct VcpuFpState {
    pub(super) cached: FpState,
    /// True when `cached` is newer than any `ExecRunner`'s tracee registers (initial or `set_fp_state`).
    pub(super) dirty: bool,
    /// Runner whose `exec_tid` currently holds this vCPU's live FPSIMD register file.
    pub(super) live_runner: Option<Weak<ExecRunner>>,
}

impl VcpuFpState {
    #[inline]
    pub(super) fn live_runner_matches(&self, runner_id: u64) -> bool {
        self.live_runner
            .as_ref()
            .and_then(Weak::upgrade)
            .is_some_and(|r| r.id == runner_id)
    }
}

pub(super) struct PtraceVcpuState {
    kick: Arc<VcpuKickState>,
    /// Fast atomic mirror of `fp.lock().dirty` so steady-state `run()` avoids locking `fp`.
    fp_dirty: AtomicBool,
    /// Atomic mirror of `fp.lock().live_runner`'s runner id (0 when `None`), so `run()`
    /// does not mistake a runner's stale `call.owner` after `reset_vcpu` or `set_fp_state`
    /// for live ownership of this vCPU's current FP state.
    pub(super) live_runner_id: AtomicU64,
    /// Last `ExecRunner::id` this vCPU ran on, used as a checkout hint to avoid FP ping-pong.
    preferred_runner: AtomicU64,
    pub(super) fp: Mutex<VcpuFpState>,
}

impl PtraceVcpuState {
    fn new() -> Self {
        Self {
            kick: Arc::new(VcpuKickState::new()),
            fp_dirty: AtomicBool::new(true),
            live_runner_id: AtomicU64::new(0),
            preferred_runner: AtomicU64::new(0),
            fp: Mutex::new(VcpuFpState {
                cached: FpState::default(),
                dirty: true,
                live_runner: None,
            }),
        }
    }
}

fn clear_live_runner(vcpu_state: &PtraceVcpuState, runner_id: u64) {
    let mut fp = vcpu_state.fp.lock().unwrap_or_else(|e| e.into_inner());
    if !fp.dirty && fp.live_runner_matches(runner_id) {
        fp.live_runner = None;
        vcpu_state.live_runner_id.store(0, Ordering::Release);
    }
}

/// Arm64 Linux `ptrace` [`Platform`] backend.
pub struct PtracePlatform {
    registry: Arc<BackingRegistry>,
    stub: StubPage,
    next_space_id: AtomicU64,
    spaces: RwLock<HashMap<SpaceId, Arc<PtraceAddressSpace>>>,
    vcpus: RwLock<HashMap<VcpuId, Arc<PtraceVcpuState>>>,
}

impl PtracePlatform {
    /// Create a new arm64 [`PtracePlatform`] wired to the global [`BackingRegistry`].
    pub fn new() -> Result<Self, PlatformError> {
        Self::with_registry(BackingRegistry::global())
    }

    /// Create a new arm64 [`PtracePlatform`] using a specific [`BackingRegistry`].
    pub fn with_registry(registry: Arc<BackingRegistry>) -> Result<Self, PlatformError> {
        // `ptrace` maps guest pages directly into host stub `mmap`s, so 4 KiB
        // `ARM64_LAYOUT` mappings require a 4 KiB host page size.
        if sys::host_page_size() != ARM64_LAYOUT.page_size as usize {
            return Err(PlatformError::Unsupported);
        }
        let stub = ensure_stub_page()?;
        Ok(Self {
            registry,
            stub,
            next_space_id: AtomicU64::new(1),
            spaces: RwLock::new(HashMap::new()),
            vcpus: RwLock::new(HashMap::new()),
        })
    }

    /// Return the [`BackingRegistry`] associated with this platform.
    pub fn registry(&self) -> Arc<BackingRegistry> {
        Arc::clone(&self.registry)
    }

    /// Return the fixed virtual address of the stub code page (inside `ARM64_LAYOUT.stub_reserved`).
    pub fn stub_page_addr(&self) -> u64 {
        self.stub.start as u64
    }

    /// Return the host PID of the stub process backing `space`, if live.
    pub fn stub_pid(&self, space: SpaceId) -> Option<i32> {
        self.spaces
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&space)
            .map(|s| s.ctrl.stub_pid)
    }

    /// Internal measurement helper for benchmarking raw `PTRACE_SYSEMU` without
    /// the arm64 `x7` workaround to isolate workaround overhead.
    #[doc(hidden)]
    pub fn run_without_x7_workaround_for_bench(
        &self,
        vcpu: VcpuId,
        space: SpaceId,
        regs: &mut Regs,
    ) -> Result<Exit, PlatformError> {
        self.run_inner(vcpu, space, regs, SyscallWorkaroundMode::SkipForBench)
    }

    /// Internal measurement helper comparing conditional `NT_ARM_SYSTEM_CALL = -1`
    /// (extra `PTRACE_GETREGSET` pre-check) vs the production unconditional path.
    #[doc(hidden)]
    pub fn run_with_conditional_syscallno_clear_for_bench(
        &self,
        vcpu: VcpuId,
        space: SpaceId,
        regs: &mut Regs,
    ) -> Result<Exit, PlatformError> {
        self.run_inner(
            vcpu,
            space,
            regs,
            SyscallWorkaroundMode::ConditionalClearSyscallno,
        )
    }

    fn get_space(&self, space: SpaceId) -> Result<Arc<PtraceAddressSpace>, PlatformError> {
        self.spaces
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&space)
            .cloned()
            .ok_or(PlatformError::InvalidArgument)
    }

    fn get_vcpu(&self, vcpu: VcpuId) -> Result<Arc<PtraceVcpuState>, PlatformError> {
        self.vcpus
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&vcpu)
            .cloned()
            .ok_or(PlatformError::InvalidArgument)
    }

    fn run_inner(
        &self,
        vcpu: VcpuId,
        space: SpaceId,
        regs: &mut Regs,
        workaround: SyscallWorkaroundMode,
    ) -> Result<Exit, PlatformError> {
        let vcpu_state = self.get_vcpu(vcpu)?;
        let space_arc = self.get_space(space)?;
        if vcpu_state.kick.take_pending() {
            return Ok(Exit::Kicked);
        }
        let preferred = vcpu_state.preferred_runner.load(Ordering::Relaxed);
        let checkout = space_arc.checkout_runner(preferred)?;
        let runner = checkout.runner();

        let mut call = runner.call_lock.lock().unwrap_or_else(|e| e.into_inner());

        // Fast path: same vCPU back on the same runner with no intervening `set_fp_state`
        // or `reset_vcpu`. Skips `vcpu.fp` locking and both `PTRACE_{GET,SET}REGSET(NT_PRFPREG)`.
        if !call.shut_down
            && call.owner.as_ref().is_some_and(|(id, weak)| {
                *id == vcpu && core::ptr::eq(weak.as_ptr(), Arc::as_ptr(&vcpu_state))
            })
            && vcpu_state.live_runner_id.load(Ordering::Acquire) == runner.id
            && !vcpu_state.fp_dirty.load(Ordering::Acquire)
        {
            let res = runner.send_run_locked(&mut call, regs, None, &vcpu_state.kick, workaround);
            if res.is_err() {
                call.owner = None;
                clear_live_runner(&vcpu_state, runner.id);
            }
            return res;
        }

        // Slow path: first run, `set_fp_state`, runner switch, or vCPU eviction.
        loop {
            if call.shut_down {
                return Err(PlatformError::Backend(Errno::ESRCH.raw()));
            }
            if let Some((other_id, other_weak)) = call.owner.as_ref() {
                if *other_id != vcpu
                    || !core::ptr::eq(other_weak.as_ptr(), Arc::as_ptr(&vcpu_state))
                {
                    let other_weak = Weak::clone(other_weak);
                    if let Some(other_state) = other_weak.upgrade()
                        && let Ok(pulled) = runner.send_pull_fp_locked(&mut call)
                    {
                        let mut fp = other_state.fp.lock().unwrap_or_else(|e| e.into_inner());
                        if !fp.dirty && fp.live_runner_matches(runner.id) {
                            fp.cached = pulled;
                            fp.live_runner = None;
                            other_state.live_runner_id.store(0, Ordering::Release);
                        }
                    }
                    call.owner = None;
                } else if vcpu_state.live_runner_id.load(Ordering::Acquire) != runner.id {
                    // Stale ownership left on this runner from before `set_fp_state`;
                    // drop it so `prev_runner` eviction below still runs.
                    call.owner = None;
                }
            }
            if call.owner.is_none() {
                let prev_runner = {
                    let fp = vcpu_state.fp.lock().unwrap_or_else(|e| e.into_inner());
                    if fp.dirty {
                        None
                    } else {
                        fp.live_runner.as_ref().and_then(Weak::upgrade)
                    }
                };
                if let Some(prev) = prev_runner
                    && prev.id != runner.id
                {
                    // Drop `runner.call_lock` before locking `prev.call_lock` (and drop `prev`
                    // before re-locking `runner.call_lock` in case `prev` is the last `Arc`
                    // and invokes `ExecRunner::drop` -> `shutdown`) to keep lock order acyclic.
                    drop(call);
                    prev.evict_if_owner(vcpu, &vcpu_state);
                    drop(prev);
                    call = runner.call_lock.lock().unwrap_or_else(|e| e.into_inner());
                    continue;
                }
            }

            let fp_to_load = {
                let mut fp = vcpu_state.fp.lock().unwrap_or_else(|e| e.into_inner());
                let cached = fp.cached;
                fp.dirty = false;
                vcpu_state.fp_dirty.store(false, Ordering::Release);
                fp.live_runner = Some(Arc::downgrade(runner));
                vcpu_state
                    .live_runner_id
                    .store(runner.id, Ordering::Release);
                vcpu_state
                    .preferred_runner
                    .store(runner.id, Ordering::Relaxed);
                cached
            };
            call.owner = Some((vcpu, Arc::downgrade(&vcpu_state)));
            let res = runner.send_run_locked(
                &mut call,
                regs,
                Some(&fp_to_load),
                &vcpu_state.kick,
                workaround,
            );
            if res.is_err() {
                call.owner = None;
                clear_live_runner(&vcpu_state, runner.id);
            }
            return res;
        }
    }
}

/// Guest address space backed by a dedicated Linux stub process (`mm_struct`).
struct PtraceAddressSpace {
    ctrl: CtrlHandle,
    idle_runners: Mutex<Vec<Arc<ExecRunner>>>,
}

impl PtraceAddressSpace {
    fn checkout_runner(&self, preferred_id: u64) -> Result<RunnerCheckout<'_>, PlatformError> {
        let existing = {
            let mut guard = self.idle_runners.lock().unwrap_or_else(|e| e.into_inner());
            if preferred_id != 0 {
                if guard.last().is_some_and(|r| r.id == preferred_id) {
                    guard.pop()
                } else if let Some(idx) = guard.iter().position(|r| r.id == preferred_id) {
                    Some(guard.swap_remove(idx))
                } else {
                    guard.pop()
                }
            } else {
                guard.pop()
            }
        };
        let runner = match existing {
            Some(r) => r,
            None => {
                let exec_tid = self.ctrl.clone_exec_thread()?;
                ExecRunner::spawn(self.ctrl.stub_pid, exec_tid)?
            }
        };
        Ok(RunnerCheckout {
            space: self,
            runner: Some(runner),
        })
    }
}

impl Drop for PtraceAddressSpace {
    fn drop(&mut self) {
        let runners = {
            let mut guard = self.idle_runners.lock().unwrap_or_else(|e| e.into_inner());
            core::mem::take(&mut *guard)
        };
        for runner in runners {
            runner.shutdown();
        }
        self.ctrl.shutdown();
    }
}

struct RunnerCheckout<'a> {
    space: &'a PtraceAddressSpace,
    runner: Option<Arc<ExecRunner>>,
}

impl RunnerCheckout<'_> {
    fn runner(&self) -> &Arc<ExecRunner> {
        self.runner
            .as_ref()
            .expect("runner present while checked out")
    }
}

impl Drop for RunnerCheckout<'_> {
    fn drop(&mut self) {
        if let Some(runner) = self.runner.take() {
            self.space
                .idle_runners
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(runner);
        }
    }
}

impl Platform for PtracePlatform {
    fn caps(&self) -> PlatformCaps {
        PlatformCaps {
            arch: ArchKind::Arm64,
            cpu_feature_masking: false,
            native_dirty_tracking: false,
            precise_fault_access: false,
            device_mapping: true,
            vcpu_thread_movable: true,
            fp_state: Arm64::DEFAULT_FP_LAYOUT,
        }
    }

    fn layout(&self) -> AddressSpaceLayout {
        ARM64_LAYOUT
    }

    fn new_address_space(&self) -> Result<SpaceId, PlatformError> {
        let ctrl = CtrlHandle::spawn(self.stub)?;
        let id = SpaceId(self.next_space_id.fetch_add(1, Ordering::Relaxed));
        self.spaces
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                id,
                Arc::new(PtraceAddressSpace {
                    ctrl,
                    idle_runners: Mutex::new(Vec::new()),
                }),
            );
        Ok(id)
    }

    fn destroy_address_space(&self, space: SpaceId) -> Result<(), PlatformError> {
        let removed = self
            .spaces
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&space)
            .ok_or(PlatformError::InvalidArgument)?;
        drop(removed);
        Ok(())
    }

    fn new_vcpu(&self, cfg: &VcpuConfig) -> Result<VcpuId, PlatformError> {
        let mut map = self.vcpus.write().unwrap_or_else(|e| e.into_inner());
        if map.contains_key(&cfg.id) {
            return Err(PlatformError::InvalidArgument);
        }
        map.insert(cfg.id, Arc::new(PtraceVcpuState::new()));
        Ok(cfg.id)
    }

    fn destroy_vcpu(&self, vcpu: VcpuId) -> Result<(), PlatformError> {
        self.vcpus
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&vcpu)
            .ok_or(PlatformError::InvalidArgument)?;
        Ok(())
    }

    fn reset_vcpu(&self, vcpu: VcpuId) -> Result<(), PlatformError> {
        let mut map = self.vcpus.write().unwrap_or_else(|e| e.into_inner());
        let Some(slot) = map.get_mut(&vcpu) else {
            return Err(PlatformError::InvalidArgument);
        };
        *slot = Arc::new(PtraceVcpuState::new());
        Ok(())
    }

    fn map(
        &self,
        space: SpaceId,
        at: GuestRange,
        src: MapSource,
        prot: Prot,
    ) -> Result<(), PlatformError> {
        let space = self.get_space(space)?;
        validate_guest_range(&ARM64_LAYOUT, at)?;
        let resolved = match src {
            MapSource::Device(dev) => resolve_device_range(&self.registry, &ARM64_LAYOUT, at, dev)?,
            src => resolve_map_source(&self.registry, &ARM64_LAYOUT, at, src)?,
        };
        let linux_prot = prot_to_linux(prot);
        space.ctrl.map(
            at.start,
            at.len,
            linux_prot,
            resolved.flags,
            resolved.fd,
            resolved.file_offset,
        )
    }

    fn protect(&self, space: SpaceId, at: GuestRange, prot: Prot) -> Result<(), PlatformError> {
        let space = self.get_space(space)?;
        validate_guest_range(&ARM64_LAYOUT, at)?;
        space.ctrl.protect(at.start, at.len, prot_to_linux(prot))
    }

    fn unmap(&self, space: SpaceId, at: GuestRange) -> Result<(), PlatformError> {
        let space = self.get_space(space)?;
        validate_guest_range(&ARM64_LAYOUT, at)?;
        space.ctrl.unmap(at.start, at.len)
    }

    fn run(&self, vcpu: VcpuId, space: SpaceId, regs: &mut Regs) -> Result<Exit, PlatformError> {
        self.run_inner(
            vcpu,
            space,
            regs,
            SyscallWorkaroundMode::UnconditionalClearSyscallno,
        )
    }

    fn get_fp_state(&self, vcpu: VcpuId, out: &mut [u8]) -> Result<(), PlatformError> {
        if out.len() < FpState::SIZE {
            return Err(PlatformError::InvalidArgument);
        }
        let state = self.get_vcpu(vcpu)?;
        let live = {
            let fp = state.fp.lock().unwrap_or_else(|e| e.into_inner());
            if fp.dirty {
                out[..FpState::SIZE].copy_from_slice(&fp.cached.to_le_bytes());
                return Ok(());
            }
            match fp.live_runner.as_ref().and_then(Weak::upgrade) {
                Some(r) => r,
                None => {
                    out[..FpState::SIZE].copy_from_slice(&fp.cached.to_le_bytes());
                    return Ok(());
                }
            }
        };
        live.evict_if_owner(vcpu, &state);
        let fp = state.fp.lock().unwrap_or_else(|e| e.into_inner());
        out[..FpState::SIZE].copy_from_slice(&fp.cached.to_le_bytes());
        Ok(())
    }

    fn set_fp_state(&self, vcpu: VcpuId, data: &[u8]) -> Result<(), PlatformError> {
        if data.len() < FpState::SIZE {
            return Err(PlatformError::InvalidArgument);
        }
        let state = self.get_vcpu(vcpu)?;
        let bytes: &[u8; FpState::SIZE] = data[..FpState::SIZE]
            .try_into()
            .map_err(|_| PlatformError::InvalidArgument)?;
        let fp = FpState::from_le_bytes(bytes);
        let mut guard = state.fp.lock().unwrap_or_else(|e| e.into_inner());
        guard.cached = fp;
        guard.dirty = true;
        guard.live_runner = None;
        state.live_runner_id.store(0, Ordering::Release);
        state.fp_dirty.store(true, Ordering::Release);
        Ok(())
    }

    fn kick(&self, vcpu: VcpuId) -> Result<(), PlatformError> {
        let state = self.get_vcpu(vcpu)?;
        state.kick.request_kick();
        Ok(())
    }

    fn set_dirty_tracking(&self, _enabled: bool) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
    }

    fn take_dirty(&self) -> Option<DirtyFrames> {
        None
    }
}
