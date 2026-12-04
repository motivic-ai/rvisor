//! Public [`PtracePlatform`] and [`Platform`] implementation for Linux x86-64.

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};

use rvisor_kernel_abi::signal::{SEGV_ACCERR, SEGV_MAPERR, SIGCHLD, SIGSEGV, SIGSTOP, SIGUSR1};
use rvisor_kernel_arch::x86_64::{X86_64_LAYOUT, eflags};
use rvisor_kernel_arch::{AddressSpaceLayout, ArchKind, Regs};
use rvisor_kernel_core::{
    Access, DirtyFrames, Exit, GuestRange, MapSource, Platform, PlatformCaps, PlatformError, Prot,
    SignalInfo, SpaceId, VcpuConfig, VcpuId,
};

use crate::host::BackingRegistry;
use crate::ptrace::{
    prot_to_linux, resolve_device_range, resolve_map_source, validate_guest_range,
};
use crate::sys::{
    self, __WALL as WALL, PTRACE_SYSEMU, PTRACE_SYSEMU_SINGLESTEP, errno_to_platform_error,
};
use crate::xsave::HostXsave;

use super::affinity::TracerCpuPin;
use super::pool::{StubPool, env_stub_pool_size};
use super::regs::{
    PTRACE_SYSCALL_STOP, exit_and_reap_vcpu_thread, prepare_sysemu_regs, ptrace_get_fp,
    ptrace_getregs, ptrace_getsiginfo, ptrace_set_fp, ptrace_setregs,
};
use super::space::{AttachedThread, KickState, Space, Vcpu, VcpuInner};
use super::spawner::stub_spawner;
use super::stub_asm::{StubTemplate, stub_template};
use super::{ECHILD, EIO, ESRCH, OP_MMAP, OP_MPROTECT, OP_MUNMAP, StubReq, ptrace_event};

// ---- Public PtracePlatform ----

/// Linux x86-64 `ptrace` implementation of [`rvisor_kernel_core::Platform`].
///
/// Each [`VcpuId`] is pinned to the OS thread that created it
/// (`caps().vcpu_thread_movable == false`); calling `run`, `get_fp_state`,
/// `set_fp_state`, or `destroy_vcpu` from any other OS thread returns
/// `Err(PlatformError::InvalidArgument)`. [`Platform::kick`], [`Platform::map`],
/// [`Platform::protect`], [`Platform::unmap`], [`Platform::new_address_space`],
/// and [`Platform::destroy_address_space`] are safe to call from any thread.
pub struct PtracePlatform {
    registry: Arc<BackingRegistry>,
    template: StubTemplate,
    next_space_id: AtomicU64,
    next_vcpu_id: AtomicU32,
    spaces: RwLock<HashMap<u64, Arc<Space>>>,
    vcpus: RwLock<HashMap<u32, Arc<Vcpu>>>,
    pub(super) stub_pool: Option<StubPool>,
}

impl PtracePlatform {
    /// Maximum number of pre-booted stubs kept in the ptrace stub pool.
    pub const MAX_STUB_POOL_SIZE: usize = 8;

    /// Default number of pre-booted stubs kept in the ptrace stub pool.
    pub const DEFAULT_STUB_POOL_SIZE: usize = 1;

    /// Create a new Linux x86-64 [`PtracePlatform`] wired to the global [`BackingRegistry`].
    pub fn new() -> Result<Self, PlatformError> {
        Self::with_registry(BackingRegistry::global())
    }

    /// Create a new Linux x86-64 [`PtracePlatform`] using a specific [`BackingRegistry`].
    pub fn with_registry(registry: Arc<BackingRegistry>) -> Result<Self, PlatformError> {
        Self::with_registry_and_stub_pool_size(
            registry,
            env_stub_pool_size().unwrap_or(Self::DEFAULT_STUB_POOL_SIZE),
        )
    }

    /// Create a new Linux x86-64 [`PtracePlatform`] using a specific [`BackingRegistry`]
    /// and explicit stub pool target size (`0` disables the pool and spawns no refill thread;
    /// values above [`Self::MAX_STUB_POOL_SIZE`] are capped).
    pub fn with_registry_and_stub_pool_size(
        registry: Arc<BackingRegistry>,
        stub_pool_size: usize,
    ) -> Result<Self, PlatformError> {
        // `ptrace` maps guest pages directly into host stub `mmap`s, so 4 KiB
        // `X86_64_LAYOUT` mappings require a 4 KiB host page size.
        if sys::host_page_size() != X86_64_LAYOUT.page_size as usize {
            return Err(PlatformError::Unsupported);
        }
        let template = stub_template()?;
        let _ = stub_spawner().map_err(errno_to_platform_error)?;
        let stub_pool = StubPool::new(stub_pool_size, template);
        Ok(Self {
            registry,
            template,
            next_space_id: AtomicU64::new(1),
            next_vcpu_id: AtomicU32::new(1),
            spaces: RwLock::new(HashMap::new()),
            vcpus: RwLock::new(HashMap::new()),
            stub_pool,
        })
    }

    /// Return the OS PIDs of stubs currently sitting ready in the stub pool.
    #[doc(hidden)]
    pub fn debug_pooled_stub_pids(&self) -> Vec<i32> {
        self.stub_pool
            .as_ref()
            .map(StubPool::pooled_pids)
            .unwrap_or_default()
    }

    /// Return the [`BackingRegistry`] associated with this platform.
    pub fn registry(&self) -> Arc<BackingRegistry> {
        Arc::clone(&self.registry)
    }

    /// Return the host PID of the isolated stub process backing `space`, if live.
    pub fn stub_pid(&self, space: SpaceId) -> Option<i32> {
        let spaces = self
            .spaces
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        spaces
            .get(&space.0)
            .filter(|s| s.alive.load(Ordering::Acquire))
            .map(|s| s.tgid)
    }

    /// Return the number of live stub address spaces currently owned by this platform.
    pub fn live_stub_count(&self) -> usize {
        let spaces = self
            .spaces
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        spaces.len()
    }

    fn lookup_space(&self, space: SpaceId) -> Result<Arc<Space>, PlatformError> {
        let spaces = self
            .spaces
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let sp = spaces
            .get(&space.0)
            .cloned()
            .ok_or(PlatformError::InvalidArgument)?;
        if !sp.alive.load(Ordering::Acquire) {
            return Err(PlatformError::InvalidArgument);
        }
        Ok(sp)
    }

    fn lookup_vcpu(&self, vcpu: VcpuId) -> Result<Arc<Vcpu>, PlatformError> {
        let vcpus = self
            .vcpus
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        vcpus
            .get(&vcpu.0)
            .cloned()
            .ok_or(PlatformError::InvalidArgument)
    }

    fn ensure_vcpu_attached<'a>(
        &self,
        vcpu: &Vcpu,
        inner: &'a mut VcpuInner,
        space: SpaceId,
    ) -> Result<&'a mut AttachedThread, PlatformError> {
        // Fast path: already attached to the exact requested live address space.
        let same_live = inner
            .attached
            .as_ref()
            .is_some_and(|a| a.space.id == space && a.space.alive.load(Ordering::Acquire));

        if !same_live {
            let target_space = self.lookup_space(space)?;
            if inner.tracer_pin.is_none() {
                inner.tracer_pin = TracerCpuPin::acquire(vcpu.owner_tid);
            }
            let pin_cpu = inner.tracer_pin.as_ref().map(|p| p.cpu);
            if let Some(old) = inner.attached.take() {
                // Preserve live FP state when migrating an existing vCPU across spaces.
                if old.space.alive.load(Ordering::Acquire)
                    && !inner.fp_pending_load
                    && ptrace_get_fp(old.tid, &mut inner.cached_fp).is_ok()
                {
                    inner.fp_pending_load = true;
                }
                vcpu.kick.set_active_space(None);
                exit_and_reap_vcpu_thread(old);
            }

            let new_tid = target_space.spawn_vcpu_thread(pin_cpu)?;
            vcpu.kick.set_active_space(Some(Arc::clone(&target_space)));
            inner.attached = Some(AttachedThread {
                space: target_space,
                tid: new_tid,
            });
            // Always load the cached/default image once into a freshly spawned stub thread.
            inner.fp_pending_load = true;
        }

        let attached = inner
            .attached
            .as_mut()
            .ok_or(PlatformError::InvalidArgument)?;

        if inner.fp_pending_load {
            ptrace_set_fp(attached.tid, &inner.cached_fp)?;
            inner.fp_pending_load = false;
        }

        Ok(attached)
    }
}

impl Drop for PtracePlatform {
    fn drop(&mut self) {
        let spaces: Vec<Arc<Space>> = {
            let mut guard = self
                .spaces
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.drain().map(|(_, s)| s).collect()
        };
        for sp in spaces {
            sp.destroy();
        }
        drop(self.stub_pool.take());
        let mut vcpus = self
            .vcpus
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        vcpus.clear();
    }
}

impl Platform for PtracePlatform {
    fn caps(&self) -> PlatformCaps {
        PlatformCaps {
            arch: ArchKind::X86_64,
            cpu_feature_masking: false,
            native_dirty_tracking: false,
            precise_fault_access: false,
            device_mapping: true,
            vcpu_thread_movable: false,
            fp_state: HostXsave::get().layout(),
        }
    }

    fn layout(&self) -> AddressSpaceLayout {
        X86_64_LAYOUT
    }

    fn new_address_space(&self) -> Result<SpaceId, PlatformError> {
        let raw_id = self.next_space_id.fetch_add(1, Ordering::Relaxed);
        if raw_id == 0 || raw_id == u64::MAX {
            return Err(PlatformError::OutOfMemory);
        }
        let id = SpaceId(raw_id);
        let space = if let Some(stub) = self.stub_pool.as_ref().and_then(StubPool::take) {
            Space::from_pooled(id, self.template, stub)
        } else {
            Space::spawn(id, self.template)?
        };
        let mut spaces = self
            .spaces
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        spaces.insert(raw_id, space);
        Ok(id)
    }

    fn destroy_address_space(&self, space: SpaceId) -> Result<(), PlatformError> {
        let removed = {
            let mut spaces = self
                .spaces
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            spaces.remove(&space.0)
        };
        let Some(sp) = removed else {
            return Err(PlatformError::InvalidArgument);
        };
        sp.destroy();
        Ok(())
    }

    fn new_vcpu(&self, cfg: &VcpuConfig) -> Result<VcpuId, PlatformError> {
        let vcpu = Arc::new(Vcpu {
            owner_tid: sys::gettid(),
            kick: Arc::new(KickState::new()),
            inner: Mutex::new(VcpuInner {
                attached: None,
                tracer_pin: None,
                cached_fp: HostXsave::get().init_image(),
                fp_pending_load: true,
            }),
        });
        let mut vcpus = self
            .vcpus
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let raw_id = if cfg.id.0 != 0 {
            if vcpus.contains_key(&cfg.id.0) {
                return Err(PlatformError::InvalidArgument);
            }
            if cfg.id.0 < u32::MAX - 1 {
                self.next_vcpu_id.fetch_max(cfg.id.0 + 1, Ordering::Relaxed);
            }
            cfg.id.0
        } else {
            loop {
                let cand = self.next_vcpu_id.fetch_add(1, Ordering::Relaxed);
                if cand == 0 || cand == u32::MAX {
                    return Err(PlatformError::OutOfMemory);
                }
                if !vcpus.contains_key(&cand) {
                    break cand;
                }
            }
        };
        vcpus.insert(raw_id, vcpu);
        Ok(VcpuId(raw_id))
    }

    fn destroy_vcpu(&self, vcpu: VcpuId) -> Result<(), PlatformError> {
        let caller = sys::gettid();
        let entry = {
            let vcpus = self
                .vcpus
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(v) = vcpus.get(&vcpu.0) else {
                return Err(PlatformError::InvalidArgument);
            };
            if v.owner_tid != caller {
                return Err(PlatformError::InvalidArgument);
            }
            Arc::clone(v)
        };

        {
            let mut vcpus = self
                .vcpus
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if vcpus.remove(&vcpu.0).is_none() {
                return Err(PlatformError::InvalidArgument);
            }
        }

        let mut inner = entry
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        entry.kick.running_target.store(0, Ordering::SeqCst);
        entry.kick.set_active_space(None);
        if let Some(attached) = inner.attached.take() {
            exit_and_reap_vcpu_thread(attached);
        }
        inner.tracer_pin = None;
        Ok(())
    }

    fn map(
        &self,
        space: SpaceId,
        at: GuestRange,
        src: MapSource,
        prot: Prot,
    ) -> Result<(), PlatformError> {
        let sp = self.lookup_space(space)?;
        validate_guest_range(&X86_64_LAYOUT, at)?;
        let resolved = match src {
            MapSource::Device(dev) => {
                resolve_device_range(&self.registry, &X86_64_LAYOUT, at, dev)?
            }
            src => resolve_map_source(&self.registry, &X86_64_LAYOUT, at, src)?,
        };

        let req = StubReq {
            op: OP_MMAP,
            addr: at.start,
            len: at.len,
            prot: prot_to_linux(prot) as u64,
            flags: resolved.flags as u64,
            offset: resolved.file_offset,
        };

        // Keep `resolved` (and its `_fd_guard: Option<Arc<OwnedFd>>`) alive across the RPC.
        let res = sp.rpc(&req, Some(resolved.fd))?;
        drop(resolved);

        if res < 0 {
            return Err(errno_to_platform_error((-res) as i32));
        }
        if res as u64 != at.start {
            return Err(PlatformError::Backend(EIO));
        }
        Ok(())
    }

    fn protect(&self, space: SpaceId, at: GuestRange, prot: Prot) -> Result<(), PlatformError> {
        let sp = self.lookup_space(space)?;
        validate_guest_range(&X86_64_LAYOUT, at)?;

        let req = StubReq {
            op: OP_MPROTECT,
            addr: at.start,
            len: at.len,
            prot: prot_to_linux(prot) as u64,
            flags: 0,
            offset: 0,
        };
        let res = sp.rpc(&req, None)?;
        if res < 0 {
            return Err(errno_to_platform_error((-res) as i32));
        }
        Ok(())
    }

    fn unmap(&self, space: SpaceId, at: GuestRange) -> Result<(), PlatformError> {
        let sp = self.lookup_space(space)?;
        validate_guest_range(&X86_64_LAYOUT, at)?;

        let req = StubReq {
            op: OP_MUNMAP,
            addr: at.start,
            len: at.len,
            prot: 0,
            flags: 0,
            offset: 0,
        };
        let res = sp.rpc(&req, None)?;
        if res < 0 {
            return Err(errno_to_platform_error((-res) as i32));
        }
        Ok(())
    }

    fn run(&self, vcpu: VcpuId, space: SpaceId, regs: &mut Regs) -> Result<Exit, PlatformError> {
        let v = self.lookup_vcpu(vcpu)?;
        if v.owner_tid != sys::gettid() {
            return Err(PlatformError::InvalidArgument);
        }

        let mut inner = v
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        // Validate space and ensure the vCPU is attached (also catches destroyed space).
        let attached = self.ensure_vcpu_attached(&v, &mut inner, space)?;
        let stub_tgid = attached.space.tgid;
        let vcpu_tid = attached.tid;

        // Check for a pre-latched kick before modifying tracee state or entering the stub.
        if v.kick.pending.load(Ordering::Acquire) && v.kick.pending.swap(false, Ordering::SeqCst) {
            return Ok(Exit::Kicked);
        }

        let load_regs = prepare_sysemu_regs(regs);
        ptrace_setregs(vcpu_tid, &load_regs)?;

        // Dekker handshake: publish running_target (SeqCst) then re-check pending.
        let target = ((stub_tgid as u64) << 32) | (vcpu_tid as u32 as u64);
        v.kick.running_target.store(target, Ordering::SeqCst);
        if v.kick.pending.load(Ordering::SeqCst) && v.kick.pending.swap(false, Ordering::SeqCst) {
            v.kick.running_target.store(0, Ordering::Release);
            return Ok(Exit::Kicked);
        }

        let single_step = (load_regs.eflags & eflags::TF) != 0;
        let resume_op = if single_step {
            PTRACE_SYSEMU_SINGLESTEP
        } else {
            PTRACE_SYSEMU
        };

        loop {
            // SAFETY: `vcpu_tid` is stopped and seized by the calling thread.
            if let Err(err) = unsafe { sys::ptrace(resume_op, vcpu_tid, 0, 0) } {
                v.kick.running_target.store(0, Ordering::Release);
                return Err(errno_to_platform_error(err));
            }

            let status = match sys::wait4(vcpu_tid, WALL) {
                Ok((_, st)) => st,
                Err(err) => {
                    v.kick.running_target.store(0, Ordering::Release);
                    if err == ECHILD {
                        v.kick.set_active_space(None);
                        if let Some(dead) = inner.attached.take() {
                            dead.space.remove_vcpu_tid(dead.tid);
                        }
                    }
                    return Err(errno_to_platform_error(err));
                }
            };

            if !sys::wifstopped(status) {
                v.kick.running_target.store(0, Ordering::Release);
                v.kick.set_active_space(None);
                if let Some(dead) = inner.attached.take() {
                    dead.space.remove_vcpu_tid(dead.tid);
                }
                return Err(PlatformError::Backend(ESRCH));
            }

            let sig = sys::wstopsig(status);
            let ev = ptrace_event(status);

            // Fast path: PTRACE_SYSEMU syscall-enter stop (SIGTRAP | 0x80).
            if sig == PTRACE_SYSCALL_STOP {
                v.kick.running_target.store(0, Ordering::Release);
                ptrace_getregs(vcpu_tid, regs)?;
                // Linux puts -ENOSYS in rax on syscall-enter-stop and preserves
                // the syscall number in orig_rax. Restore rax = orig_rax.
                regs.rax = regs.orig_rax;
                return Ok(Exit::Syscall);
            }

            // Non-guest ptrace events (including `PTRACE_EVENT_STOP` on any stop
            // signal) and non-guest stops (`SIGSTOP`, `SIGCHLD`): suppress and
            // resume without calling `PTRACE_GETSIGINFO` (which returns `EINVAL`
            // on `PTRACE_EVENT_STOP`).
            if ev != 0 || sig == SIGSTOP || sig == SIGCHLD {
                if v.kick.pending.load(Ordering::Acquire)
                    && v.kick.pending.swap(false, Ordering::SeqCst)
                {
                    v.kick.running_target.store(0, Ordering::Release);
                    ptrace_getregs(vcpu_tid, regs)?;
                    return Ok(Exit::Kicked);
                }
                continue;
            }

            // Cross-thread kick signal (SIGUSR1).
            if sig == SIGUSR1 {
                if v.kick.pending.swap(false, Ordering::SeqCst) {
                    v.kick.running_target.store(0, Ordering::Release);
                    ptrace_getregs(vcpu_tid, regs)?;
                    return Ok(Exit::Kicked);
                }
                // Stale SIGUSR1 from an already-consumed kick: suppress and continue.
                continue;
            }

            // Synchronous traps, faults, and signals: capture registers and `siginfo_t`.
            v.kick.running_target.store(0, Ordering::Release);
            ptrace_getregs(vcpu_tid, regs)?;
            let siginfo = ptrace_getsiginfo(vcpu_tid)?;

            // Only address/protection faults (`SIGSEGV` + `SEGV_MAPERR`/`SEGV_ACCERR`) produce
            // `Exit::Fault`. General protection faults (`SIGSEGV` + `SI_KERNEL`) and every
            // `SIGBUS` are `Exit::Signal`, as on systrap: a `BUS_ADRERR` is an access the
            // backing cannot serve (past the end of a device or a shrunk file), never one
            // a fix-up and retry would cure.
            if sig == SIGSEGV && (siginfo.code == SEGV_MAPERR || siginfo.code == SEGV_ACCERR) {
                return Ok(Exit::Fault {
                    addr: siginfo.addr(),
                    access: Access::UNKNOWN,
                });
            }

            return Ok(Exit::Signal(SignalInfo {
                signo: siginfo.signo,
                code: siginfo.code,
                addr: siginfo.addr(),
            }));
        }
    }

    fn get_fp_state(&self, vcpu: VcpuId, out: &mut [u8]) -> Result<(), PlatformError> {
        let size = HostXsave::get().size;
        if out.len() < size {
            return Err(PlatformError::InvalidArgument);
        }
        let v = self.lookup_vcpu(vcpu)?;
        if v.owner_tid != sys::gettid() {
            return Err(PlatformError::InvalidArgument);
        }
        let inner = v
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        if let Some(ref attached) = inner.attached
            && attached.space.alive.load(Ordering::Acquire)
            && !inner.fp_pending_load
        {
            ptrace_get_fp(attached.tid, out)?;
        } else {
            out[..size].copy_from_slice(&inner.cached_fp);
        }
        Ok(())
    }

    fn set_fp_state(&self, vcpu: VcpuId, data: &[u8]) -> Result<(), PlatformError> {
        let h = HostXsave::get();
        if data.len() < h.size {
            return Err(PlatformError::InvalidArgument);
        }
        let v = self.lookup_vcpu(vcpu)?;
        if v.owner_tid != sys::gettid() {
            return Err(PlatformError::InvalidArgument);
        }
        let mut inner = v
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        h.filter(data, h.guest_mask, &mut inner.cached_fp);
        inner.fp_pending_load = true;
        if let Some(ref attached) = inner.attached
            && attached.space.alive.load(Ordering::Acquire)
        {
            ptrace_set_fp(attached.tid, &inner.cached_fp)?;
            inner.fp_pending_load = false;
        }
        Ok(())
    }

    fn kick(&self, vcpu: VcpuId) -> Result<(), PlatformError> {
        let v = self.lookup_vcpu(vcpu)?;
        v.kick.kick();
        Ok(())
    }

    fn set_dirty_tracking(&self, _enabled: bool) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
    }

    fn take_dirty(&self) -> Option<DirtyFrames> {
        None
    }
}
