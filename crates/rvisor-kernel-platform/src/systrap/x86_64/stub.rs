//! Per-space x86-64 stub process lifecycle, vCPU thread pool, and deferred
//! non-blocking stub reaper (`DyingStubs`).

use core::mem::offset_of;
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::SIGKILL;
use rvisor_kernel_arch::x86_64::X86_64_LAYOUT;
use rvisor_kernel_core::{PlatformError, RegionId, SpaceId, VcpuId};

use super::super::SeccompTrapConfig;
use super::super::common::{
    CMD_MPROTECT, CMD_MUNMAP, INTERNAL_RPC_TIMEOUT_NS, MM_ACK_BOOTING, STATE_BOOTING,
    STATE_STUB_DEAD, STATE_STUB_READY, SharedMapping, SockFprog, SpinBackoff, create_memfd,
    create_socketpair, errno_to_platform_error, futex_wake_shared, monotonic_nanos, ns_to_timespec,
    open_readonly_memfd, pidfd_exited, pidfd_send_signal, poll_in, raw_atomic, try_pidfd_open,
};
use super::abi::{
    ALTSTACK_GUARD, ALTSTACK_OFFSET, ALTSTACK_STRIDE, BOOT_SIG, CMD_CLONE_VCPU, FD_CACHE_SLOTS,
    MAX_VCPU_THREADS, MM_REPLY_SIZE, MM_REQ_OFFSET, MM_REQ_SIZE, MmReqPage, ONLY_BOOT_UNMASKED,
    PROC_SHM_SIZE, ProcShm, RW_SHM_SIZE, STUB_BASE_STEP, STUB_REGION_SIZE, StackT, VCPU_SHM_OFFSET,
    VcpuShm, has_kernel_fsgsbase, host_mxcsr_mask, host_xsave, ns_to_tsc, stub_code_memfd,
    stub_section_offsets,
};
use super::bpf::{build_vcpu_bpf, init_mm_bpf_template};
use super::platform::VcpuState;
use super::spawner::{SpawnParams, global_spawner};
use super::usertrap::{Usertrap, UtIndex, lock_ut};
use crate::host::OwnedFd;
use crate::sys;

/// How long a `run` waiting for a busy vCPU thread sleeps before re-checking kicks.
const POOL_WAIT: std::time::Duration = std::time::Duration::from_millis(10);

/// One vCPU stub thread. `tid` comes from `/proc/<pid>/task` for slots 1+ (and from
/// Thread 0's pre-guest bootstrap `clone` return in `mm_ret` for slot 0).
///
/// `busy` is the lease token, `ready` tracks whether pipelined slot-0 boot has reached
/// `STATE_STUB_READY`, and `fp_owner` is the `VcpuId` (0 = none) whose live FP state
/// sits in this thread's signal frame; all change on this thread's own cache line, so
/// a vCPU re-leasing its own thread touches no state shared with other vCPUs.
#[repr(align(64))]
pub(super) struct StubThread {
    pub(super) slot: u32,
    pub(super) tid: i32,
    pub(super) shm: *mut VcpuShm,
    pub(super) busy: AtomicBool,
    pub(super) ready: AtomicBool,
    pub(super) fp_owner: AtomicU32,
    /// True while this thread's hardware/signal-frame FP state is guaranteed to match
    /// `default_fp_image()` (guest-visible components: `FCW=0x037f`, `MXCSR=0x1f80`,
    /// all vector registers zeroed).
    pub(super) fp_is_default: AtomicBool,
    /// True if guest code has executed on this thread (or the stub was adopted via live
    /// handover) since its FP state was last read or written by the warden.
    pub(super) fp_dirty_from_guest: AtomicBool,
    pub(super) sigsys_exits: AtomicU64,
    pub(super) patched_exits: AtomicU64,
    pub(super) ud_exits: AtomicU64,
    pub(super) backoff: SpinBackoff,
}

// SAFETY: `shm` stays mapped while the owning `StubProcess` lives (every `StubThread`
// is reached through it) and is only accessed through raw volatile/atomic projections
// by the current lease holder.
unsafe impl Send for StubThread {}
unsafe impl Sync for StubThread {}

impl StubThread {
    #[inline]
    pub(super) fn state(&self) -> &AtomicU32 {
        // SAFETY: `shm` is a live, page-aligned `VcpuShm`; only `&AtomicU32` is formed.
        unsafe { raw_atomic(&raw const (*self.shm).state) }
    }

    #[inline]
    pub(super) fn stub_sleeping(&self) -> &AtomicU32 {
        // SAFETY: As in `state`.
        unsafe { raw_atomic(&raw const (*self.shm).stub_sleeping) }
    }

    #[inline]
    pub(super) fn warden_sleeping(&self) -> &AtomicU32 {
        // SAFETY: As in `state`.
        unsafe { raw_atomic(&raw const (*self.shm).warden_sleeping) }
    }

    #[inline]
    pub(super) fn spin_hint(&self) -> &AtomicU32 {
        // SAFETY: As in `state`.
        unsafe { raw_atomic(&raw const (*self.shm).spin_hint) }
    }

    #[inline]
    pub(super) fn owner(&self) -> Option<VcpuId> {
        match self.fp_owner.load(Ordering::Acquire) {
            0 => None,
            id => Some(VcpuId(id)),
        }
    }
}

/// Slow-path pool state: thread creation and waiting.
pub(super) struct ThreadPool {
    pub(super) creating: bool,
}

/// Exclusive use of one vCPU thread; returns it to the pool on drop.
pub(super) struct ThreadLease<'a> {
    pub(super) stub: &'a StubProcess,
    pub(super) thread: &'a StubThread,
}

impl Drop for ThreadLease<'_> {
    fn drop(&mut self) {
        self.thread.busy.store(false, Ordering::SeqCst);
        self.stub.wake_waiters();
    }
}

enum PoolStep<'a> {
    Leased(ThreadLease<'a>),
    Create(u32),
    Wait,
}

pub(super) struct StubMmapArgs {
    pub(super) addr: u64,
    pub(super) len: u64,
    pub(super) prot: u64,
    pub(super) flags: u64,
    pub(super) fd: i32,
    pub(super) offset: u64,
}

/// A backing fd already installed in the stub. `fd` tracks the registry's fd guard, so
/// an entry is valid only while that exact backing is still registered.
pub(super) struct CachedFd {
    pub(super) region: RegionId,
    pub(super) fd: Weak<OwnedFd>,
}

pub(super) struct MmInner {
    /// Monotonic sequence number of the last MM RPC submitted to Thread 0.
    pub(super) mm_seq: u32,
    /// Whether `MmReqPage::vcpu_bpf_*` has been lazily populated for slot 1+ clones.
    pub(super) vcpu_bpf_initialized: bool,
    pub(super) fd_cache: Vec<Option<CachedFd>>,
    pub(super) next_victim: usize,
    /// The stub is reaped: no request can be answered any more, and none is sent.
    pub(super) stub_gone: bool,
}

/// Live handover state machine for [`StubProcess::handover_state`].
pub(super) const HANDOVER_IDLE: u8 = 0;
pub(super) const HANDOVER_EXPORTING: u8 = 1;
pub(super) const HANDOVER_FENCED: u8 = 2;
pub(super) const HANDOVER_COMMITTED: u8 = 3;
pub(super) const HANDOVER_STAGED: u8 = 4;
pub(super) const HANDOVER_DESTROYING: u8 = 5;

pub(super) struct StubProcess {
    pub(super) pid: i32,
    pub(super) space: SpaceId,
    /// `true` if this warden spawned the stub child (reaped via `wait4`);
    /// `false` if this stub was adopted via live handover (reaping is owned by subreaper/init,
    /// liveness is checked strictly via `pidfd` `POLLIN`).
    pub(super) is_child: bool,
    /// Atomic live-handover state machine (`HANDOVER_*`), transitioned via `compare_exchange`.
    pub(super) handover_state: AtomicU8,
    /// Transferable lifeline probe period (ns), or `0` for `PR_SET_PDEATHSIG` mode.
    pub(super) lifeline_ns: u64,
    /// Syscall-site patching state; `None` when patching is off.
    pub(super) ut: Option<Mutex<Usertrap>>,
    pub(super) ut_threshold: u32,
    pub(super) ut_index: Arc<UtIndex>,
    /// Chosen base address of this stub inside `X86_64_LAYOUT.stub_reserved`.
    pub(super) stub_base: u64,
    /// Kernel process handle (Linux 5.3+) preventing PID-reuse signal delivery even
    /// at the kernel level; always combined with `reap_lock`.
    pub(super) pidfd: Option<OwnedFd>,
    /// Gates ALL signal delivery and `wait4` operations on `pid` so `kick()`,
    /// `poll_stub_exited()`, and `terminate_and_reap()` can never race on or signal
    /// a reaped PID (B5). Thread-directed kicks (`tgkill(pid, tid)`) stay safe while
    /// `pid` is unreaped because the zombie leader keeps the thread group id alive.
    pub(super) reap_lock: Mutex<bool>,
    pub(super) spin_tsc: u64,
    pub(super) spin_adaptive: bool,
    pub(super) mm_backoff: SpinBackoff,
    pub(super) parent_sock: OwnedFd,
    pub(super) mm_req_ptr: *mut MmReqPage,
    pub(super) proc_shm_ptr: *mut ProcShm,
    pub(super) vcpu_shm_ptr: *mut VcpuShm,
    /// Serialises MM RPCs only; never held while guest code runs.
    pub(super) mm_lock: Mutex<MmInner>,
    /// Serialises waiting for pipelined slot 0's `STATE_STUB_READY` transition.
    pub(super) slot0_init_lock: Mutex<()>,
    /// vCPU threads by slot; slot `i` is set before `threads` exceeds `i`.
    pub(super) thread_slots: Box<[OnceLock<StubThread>]>,
    /// Number of created vCPU threads (slots `0..threads`).
    pub(super) threads: AtomicU32,
    pub(super) pool: Mutex<ThreadPool>,
    pub(super) pool_cv: Condvar,
    /// Threads blocked on `pool_cv`; wakeups are skipped while zero, since
    /// `Condvar::notify_all` costs a futex syscall even with no waiter.
    pub(super) waiters: AtomicUsize,
    pub(super) _mm_req: SharedMapping,
    pub(super) _rw_shm: SharedMapping,
    pub(super) _mm_reply: SharedMapping,
    pub(super) _reply_fd: OwnedFd,
    pub(super) _mm_req_fd: OwnedFd,
    pub(super) _rw_shm_fd: OwnedFd,
    #[cfg(test)]
    pub(super) fp_get_rpc_count: AtomicU64,
    #[cfg(test)]
    pub(super) fp_set_rpc_count: AtomicU64,
}

// SAFETY: The raw pointers stay mapped for the lifetime of `StubProcess` (owned
// `SharedMapping`s); MM RPC fields are serialised by `mm_lock`, per-thread fields by
// thread leases, and all IPC accesses use raw volatile/atomic projections.
unsafe impl Send for StubProcess {}
unsafe impl Sync for StubProcess {}

/// Thread ids of `pid` as reported by the kernel.
fn list_tids(pid: i32) -> Result<Vec<i32>, PlatformError> {
    let dir = std::fs::read_dir(format!("/proc/{pid}/task"))
        .map_err(|e| PlatformError::Backend(e.raw_os_error().unwrap_or(Errno::EIO.raw())))?;
    Ok(dir
        .filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
        .collect())
}

impl StubProcess {
    pub(super) fn spawn(
        config: SeccompTrapConfig,
        space: SpaceId,
        ut_index: Arc<UtIndex>,
    ) -> Result<Self, PlatformError> {
        let code_fd = stub_code_memfd()?;
        let spawner = global_spawner()?;
        let mm_req_fd = create_memfd(b"rvisor-systrap-mmreq\0", sys::MFD_CLOEXEC, MM_REQ_SIZE)?;
        let rw_shm_fd = create_memfd(b"rvisor-systrap-shm\0", sys::MFD_CLOEXEC, RW_SHM_SIZE)?;
        let reply_fd = create_memfd(b"rvisor-systrap-reply\0", sys::MFD_CLOEXEC, MM_REPLY_SIZE)?;
        let mm_req = SharedMapping::new(&mm_req_fd, MM_REQ_SIZE)?;
        let rw_shm = SharedMapping::new(&rw_shm_fd, RW_SHM_SIZE)?;
        let mm_reply = SharedMapping::new(&reply_fd, MM_REPLY_SIZE)?;
        let mm_req_ptr = mm_req.addr as *mut MmReqPage;
        let proc_shm_ptr = rw_shm.addr as *mut ProcShm;
        let vcpu_shm_ptr = (rw_shm.addr + PROC_SHM_SIZE) as *mut VcpuShm;
        let (parent_sock, child_sock) = create_socketpair()?;

        // Read-only file description for `mm_req_fd` so the stub's mapping has
        // `VM_MAYWRITE` cleared at the kernel level (fails closed if unavailable).
        let mm_req_ro = open_readonly_memfd(mm_req_fd.as_raw_fd())?;

        let spin_tsc = ns_to_tsc(config.spin_ns);
        let (lifeline_tv_sec, lifeline_tv_nsec) = ns_to_timespec(config.handover_lifeline_ns);
        let has_fsgsbase = has_kernel_fsgsbase();
        // The patched entry identifies its thread through `rdgsbase`.
        let ut_on = has_fsgsbase && config.patch_threshold != 0;

        // SAFETY: Fresh zero-filled pages, uniquely accessed by the warden before `clone`.
        unsafe {
            raw_atomic(&raw const (*mm_req_ptr).mm_seq).store(0, Ordering::Relaxed);
            core::ptr::write_volatile(&raw mut (*mm_req_ptr).has_fsgsbase, u32::from(has_fsgsbase));
            core::ptr::write_volatile(&raw mut (*mm_req_ptr).ut_on, u32::from(ut_on));
            let xs = host_xsave();
            core::ptr::write_volatile(&raw mut (*mm_req_ptr).has_xsave, u32::from(xs.has_header()));
            core::ptr::write_volatile(&raw mut (*mm_req_ptr).mxcsr_mask, host_mxcsr_mask());
            core::ptr::write_volatile(&raw mut (*mm_req_ptr).fp_size, xs.size as u32);
            core::ptr::write_volatile(&raw mut (*mm_req_ptr).fp_user_mask, xs.user_mask);
            core::ptr::write_volatile(&raw mut (*mm_req_ptr).fp_guest_mask, xs.guest_mask);
            core::ptr::write_volatile(&raw mut (*mm_req_ptr).fp_ranges, xs.guest_ranges());
            core::ptr::write_volatile(&raw mut (*mm_req_ptr).spin_tsc, spin_tsc);
            core::ptr::write_volatile(&raw mut (*mm_req_ptr).lifeline_tv_sec, lifeline_tv_sec);
            core::ptr::write_volatile(&raw mut (*mm_req_ptr).lifeline_tv_nsec, lifeline_tv_nsec);
            core::ptr::write_volatile(&raw mut (*mm_req_ptr).stub_pid, 0);
            core::ptr::write_volatile(&raw mut (*mm_req_ptr).boot_sigmask, ONLY_BOOT_UNMASKED);
            raw_atomic(&raw const (*proc_shm_ptr).proc_state)
                .store(STATE_BOOTING, Ordering::Relaxed);
            raw_atomic(&raw const (*proc_shm_ptr).mm_ack_seq)
                .store(MM_ACK_BOOTING, Ordering::Relaxed);
            // Initialize slot 0's `VcpuShm` before spawning so there is zero race with
            // slot 0 waking on `BOOT_SIG`.
            raw_atomic(&raw const (*vcpu_shm_ptr).state).store(STATE_BOOTING, Ordering::Relaxed);
            raw_atomic(&raw const (*vcpu_shm_ptr).stub_sleeping).store(0, Ordering::Relaxed);
            raw_atomic(&raw const (*vcpu_shm_ptr).warden_sleeping).store(0, Ordering::Relaxed);
            core::ptr::write_volatile(&raw mut (*vcpu_shm_ptr).stub_err, 0);
        }
        init_mm_bpf_template(proc_shm_ptr, has_fsgsbase);

        let pid = spawner.spawn_stub(SpawnParams {
            code_fd: code_fd.as_raw_fd(),
            mm_req_fd: mm_req_ro.as_raw_fd(),
            rw_shm_fd: rw_shm_fd.as_raw_fd(),
            reply_fd: reply_fd.as_raw_fd(),
            parent_sock_fd: parent_sock.as_raw_fd(),
            child_sock_fd: child_sock.as_raw_fd(),
            skip_pdeathsig: config.handover_lifeline_ns > 0,
        })?;
        drop(child_sock);
        drop(mm_req_ro);

        // Open `pidfd` immediately while `pid` is owned by us and unreaped.
        let pidfd = try_pidfd_open(pid);
        // Record `stub_pid` in stub-RO `MmReqPage` for Green's passive import cross-check.
        // SAFETY: `mm_req_ptr` is mapped and uniquely written by the warden.
        unsafe {
            core::ptr::write_volatile(&raw mut (*mm_req_ptr).stub_pid, pid as u32);
        }

        let mut stub = Self {
            pid,
            space,
            is_child: true,
            handover_state: AtomicU8::new(HANDOVER_IDLE),
            lifeline_ns: config.handover_lifeline_ns,
            ut: ut_on.then(|| Mutex::new(Usertrap::default())),
            ut_threshold: config.patch_threshold,
            ut_index,
            stub_base: 0,
            pidfd,
            reap_lock: Mutex::new(false),
            spin_tsc,
            spin_adaptive: config.adaptive,
            mm_backoff: SpinBackoff::default(),
            parent_sock,
            mm_req_ptr,
            proc_shm_ptr,
            vcpu_shm_ptr,
            mm_lock: Mutex::new(MmInner {
                mm_seq: 0,
                vcpu_bpf_initialized: false,
                fd_cache: (0..FD_CACHE_SLOTS).map(|_| None).collect(),
                next_victim: 0,
                stub_gone: false,
            }),
            slot0_init_lock: Mutex::new(()),
            thread_slots: (0..MAX_VCPU_THREADS).map(|_| OnceLock::new()).collect(),
            threads: AtomicU32::new(0),
            pool: Mutex::new(ThreadPool { creating: false }),
            pool_cv: Condvar::new(),
            waiters: AtomicUsize::new(0),
            _mm_req: mm_req,
            _rw_shm: rw_shm,
            _mm_reply: mm_reply,
            _reply_fd: reply_fd,
            _mm_req_fd: mm_req_fd,
            _rw_shm_fd: rw_shm_fd,
            #[cfg(test)]
            fp_get_rpc_count: AtomicU64::new(0),
            #[cfg(test)]
            fp_set_rpc_count: AtomicU64::new(0),
        };

        // Thread 0 replies 0 on the reply memfd once its MM filter is installed and slot 0
        // has been cloned.
        match stub.wait_mm_reply() {
            Ok(0) => {}
            Ok(254) => {
                stub.terminate_and_reap();
                return Err(PlatformError::Backend(Errno::EIO.raw()));
            }
            Ok(errno) => {
                stub.terminate_and_reap();
                return Err(errno_to_platform_error(i32::from(errno)));
            }
            Err(e) => {
                stub.terminate_and_reap();
                return Err(e);
            }
        }

        // No guest code has run yet, so `stub_base` and `mm_ret` (slot 0's tid from
        // Thread 0's bootstrap `clone`) in ProcShm are still trustworthy.
        // SAFETY: Thread 0 wrote `stub_base` and `mm_ret` before `pwrite64`ing its reply byte.
        let (stub_base, cloned_tid) = unsafe {
            (
                core::ptr::read_volatile(&raw const (*stub.proc_shm_ptr).stub_base),
                core::ptr::read_volatile(&raw const (*stub.proc_shm_ptr).mm_ret),
            )
        };
        if !X86_64_LAYOUT
            .stub_reserved
            .contains_range(stub_base, STUB_REGION_SIZE)
            || !stub_base.is_multiple_of(STUB_BASE_STEP)
        {
            stub.terminate_and_reap();
            return Err(PlatformError::InvalidAddress);
        }
        let Some(slot0_tid) = i32::try_from(cloned_tid).ok().filter(|&t| t > 0) else {
            stub.terminate_and_reap();
            return Err(PlatformError::Backend(Errno::EIO.raw()));
        };
        stub.stub_base = stub_base;

        // SAFETY: The RO page is warden-writable; no guest code has run yet.
        // `vcpu_bpf_*` is lazily populated on the first slot 1+ `create_thread` call;
        // slot 0 installs its standalone vCPU filter after self-queuing `BOOT_SIG` in
        // parallel with Thread 0's bootstrap.
        unsafe {
            core::ptr::write_volatile(
                &raw mut (*stub.mm_req_ptr).ut_shm_base,
                stub_base + VCPU_SHM_OFFSET,
            );
        }

        let slot0 = StubThread {
            slot: 0,
            tid: slot0_tid,
            shm: stub.vcpu_shm(0),
            busy: AtomicBool::new(false),
            ready: AtomicBool::new(false),
            fp_owner: AtomicU32::new(0),
            fp_is_default: AtomicBool::new(true),
            fp_dirty_from_guest: AtomicBool::new(false),
            sigsys_exits: AtomicU64::new(0),
            patched_exits: AtomicU64::new(0),
            ud_exits: AtomicU64::new(0),
            backoff: SpinBackoff::default(),
        };
        stub.publish_thread(slot0);
        Ok(stub)
    }

    /// Wait until pipelined slot 0 has installed its vCPU seccomp filter and published
    /// `STATE_STUB_READY`. Lock-free on the hot path once ready.
    pub(super) fn ensure_slot0_ready(&self) -> Result<(), PlatformError> {
        let Some(t0) = self.thread(0) else {
            return Ok(());
        };
        if t0.ready.load(Ordering::Acquire) {
            return Ok(());
        }
        let _guard = self
            .slot0_init_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if t0.ready.load(Ordering::Acquire) {
            return Ok(());
        }
        match self.wait_for_thread_state(t0, STATE_STUB_READY, Some(INTERNAL_RPC_TIMEOUT_NS)) {
            Ok(()) => {
                t0.ready.store(true, Ordering::Release);
                Ok(())
            }
            Err(e) => {
                self.terminate_and_reap();
                Err(e)
            }
        }
    }

    pub(super) fn lock_pool(&self) -> std::sync::MutexGuard<'_, ThreadPool> {
        self.pool
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn vcpu_shm(&self, slot: u32) -> *mut VcpuShm {
        debug_assert!(u64::from(slot) < MAX_VCPU_THREADS);
        self.vcpu_shm_ptr.wrapping_add(slot as usize)
    }

    /// Clone the vCPU thread for `slot` (`slot >= 1`) and wait until it parks in its command loop.
    ///
    /// Callers guarantee exclusivity (`ThreadPool::creating`).
    ///
    /// Waits for pipelined slot 0 first (`ensure_slot0_ready`) so slot 0 has already consumed
    /// its process-directed `BOOT_SIG` and re-blocked `BOOT_SIG` before a second `BOOT_SIG`
    /// is sent. Once guest code may have run in the stub (`guest_may_have_run`), nothing in
    /// its RW memory proves anything, so the thread id and the thread's vCPU filter are read
    /// from `/proc`.
    fn create_thread(
        &self,
        slot: u32,
        guest_may_have_run: bool,
    ) -> Result<StubThread, PlatformError> {
        if slot > 0 {
            self.ensure_slot0_ready()?;
        }
        let shm = self.vcpu_shm(slot);
        let thread = StubThread {
            slot,
            tid: 0,
            shm,
            busy: AtomicBool::new(false),
            ready: AtomicBool::new(true),
            fp_owner: AtomicU32::new(0),
            fp_is_default: AtomicBool::new(true),
            fp_dirty_from_guest: AtomicBool::new(false),
            sigsys_exits: AtomicU64::new(0),
            patched_exits: AtomicU64::new(0),
            ud_exits: AtomicU64::new(0),
            backoff: SpinBackoff::default(),
        };
        thread.state().store(STATE_BOOTING, Ordering::Relaxed);
        thread.stub_sleeping().store(0, Ordering::Relaxed);
        thread.warden_sleeping().store(0, Ordering::Relaxed);
        // SAFETY: Slot `slot` has no thread yet; raw volatile write into our mapping.
        unsafe { core::ptr::write_volatile(&raw mut (*shm).stub_err, 0) };

        let before = if guest_may_have_run {
            list_tids(self.pid)?
        } else {
            Vec::new()
        };
        let slot_base = self.stub_base + ALTSTACK_OFFSET + u64::from(slot) * ALTSTACK_STRIDE;
        let cloned_tid = {
            let mut mm = self
                .mm_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // Guard page at the bottom of the slot, so no signal frame can ever spill into
            // the slot below (whose `rsp` would then name the wrong thread).
            self.mm_rpc_locked(
                &mut mm,
                CMD_MPROTECT,
                [slot_base, ALTSTACK_GUARD, 0, 0, 0, 0],
                None,
            )?;
            // Lazily populate `vcpu_bpf_*` in the RO page on the first slot 1+ clone.
            if !mm.vcpu_bpf_initialized {
                let (_, _, vcpu_start, code_end) = stub_section_offsets();
                let (filters, len) =
                    build_vcpu_bpf(self.stub_base, vcpu_start as u32, code_end as u32);
                let fprog = SockFprog {
                    len,
                    _pad: [0; 3],
                    filter: self.stub_base
                        + MM_REQ_OFFSET
                        + offset_of!(MmReqPage, vcpu_bpf_filters) as u64,
                };
                // SAFETY: `mm_lock` serialises RO-page writes; no slot 1+ thread exists yet.
                unsafe {
                    core::ptr::write_volatile(
                        &raw mut (*self.mm_req_ptr).vcpu_bpf_filters,
                        filters,
                    );
                    core::ptr::write_volatile(&raw mut (*self.mm_req_ptr).vcpu_bpf_fprog, fprog);
                }
                mm.vcpu_bpf_initialized = true;
            }
            // SAFETY: `mm_lock` serialises RO-page writes; the previous child has consumed
            // `clone_ss` (its creation waited until the kernel reported its vCPU filter).
            unsafe {
                core::ptr::write_volatile(
                    &raw mut (*self.mm_req_ptr).clone_ss,
                    StackT {
                        ss_sp: slot_base + ALTSTACK_GUARD,
                        ss_flags: 0,
                        _pad: 0,
                        ss_size: ALTSTACK_STRIDE - ALTSTACK_GUARD,
                    },
                );
            }
            self.mm_rpc_locked(
                &mut mm,
                CMD_CLONE_VCPU,
                [slot_base + ALTSTACK_STRIDE, 0, 0, 0, 0, 0],
                None,
            )?;
            // SAFETY: Raw volatile read from our mapping, still under `mm_lock`.
            unsafe { core::ptr::read_volatile(&raw const (*self.proc_shm_ptr).mm_ret) }
        };
        let tid = if guest_may_have_run {
            let mut fresh = list_tids(self.pid)?
                .into_iter()
                .filter(|t| !before.contains(t));
            match (fresh.next(), fresh.next()) {
                (Some(tid), None) => Some(tid),
                _ => None,
            }
        } else {
            i32::try_from(cloned_tid).ok().filter(|&t| t > 0)
        };
        let Some(tid) = tid else {
            self.terminate_and_reap();
            return Err(PlatformError::Backend(Errno::EIO.raw()));
        };
        // Every other thread blocks BOOT_SIG, so the kernel delivers it to the new thread
        // as soon as it reaches `rt_sigsuspend`.
        self.send_signal(BOOT_SIG)
            .map_err(errno_to_platform_error)?;
        // The slot page is guest-writable, so `STATE_STUB_READY` alone proves nothing: wait
        // until the kernel reports the thread's second filter, which it installs only after
        // `sigaltstack` consumed `clone_ss`.
        if guest_may_have_run && let Err(e) = self.wait_for_vcpu_filter(tid) {
            self.terminate_and_reap();
            return Err(e);
        }
        self.wait_for_thread_state(&thread, STATE_STUB_READY, Some(INTERNAL_RPC_TIMEOUT_NS))?;
        Ok(StubThread { tid, ..thread })
    }

    /// Wait until `/proc/<pid>/task/<tid>/status` shows two seccomp filters (MM-thread
    /// filter + vCPU filter). Kernels without `Seccomp_filters` (< 5.9) are accepted as is.
    fn wait_for_vcpu_filter(&self, tid: i32) -> Result<(), PlatformError> {
        let path = format!("/proc/{}/task/{tid}/status", self.pid);
        let start = monotonic_nanos();
        loop {
            let status = std::fs::read_to_string(&path).map_err(|e| {
                PlatformError::Backend(e.raw_os_error().unwrap_or(Errno::EIO.raw()))
            })?;
            match status
                .lines()
                .find_map(|l| l.strip_prefix("Seccomp_filters:"))
                .map(|v| v.trim().parse::<u32>())
            {
                None | Some(Ok(2)) => return Ok(()),
                Some(Ok(n)) if n < 2 => {}
                _ => return Err(PlatformError::Backend(Errno::EIO.raw())),
            }
            if monotonic_nanos().saturating_sub(start) >= INTERNAL_RPC_TIMEOUT_NS {
                return Err(PlatformError::Backend(Errno::EIO.raw()));
            }
            std::thread::sleep(std::time::Duration::from_micros(20));
        }
    }

    /// Make a created thread visible to leases (`slot == threads`, creation is exclusive).
    fn publish_thread(&self, thread: StubThread) {
        let slot = thread.slot;
        let _ = self.thread_slots[slot as usize].set(thread);
        self.threads.store(slot + 1, Ordering::Release);
    }

    pub(super) fn thread(&self, slot: u32) -> Option<&StubThread> {
        if slot < self.threads.load(Ordering::Acquire) {
            self.thread_slots[slot as usize].get()
        } else {
            None
        }
    }

    pub(super) fn created_threads(&self) -> impl Iterator<Item = &StubThread> {
        (0..self.threads.load(Ordering::Acquire)).filter_map(|s| self.thread(s))
    }

    pub(super) fn try_lease(&self, thread: &StubThread) -> Option<ThreadLease<'_>> {
        let t = self.thread(thread.slot)?;
        t.busy
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::Relaxed)
            .ok()?;
        Some(ThreadLease {
            stub: self,
            thread: t,
        })
    }

    pub(super) fn wake_waiters(&self) {
        if self.waiters.load(Ordering::SeqCst) != 0 {
            let _pool = self.lock_pool();
            self.pool_cv.notify_all();
        }
    }

    /// Lease a vCPU thread for `run(vcpu)`. Preference: the thread already holding
    /// `vcpu`'s FP state (lock-free), an idle unowned thread, a new thread, an idle thread
    /// owned by another vCPU. Returns `Ok(None)` if a kick arrives while waiting.
    pub(super) fn lease_for_run(
        &self,
        vcpu: VcpuId,
        vcpu_state: &VcpuState,
        space: SpaceId,
    ) -> Result<Option<ThreadLease<'_>>, PlatformError> {
        // `run` consumed any pending kick just before; re-check only after waiting.
        let mut waited = false;
        loop {
            if waited && vcpu_state.take_pending_kick() {
                return Ok(None);
            }
            waited = true;
            let own = if vcpu_state.live_space.load(Ordering::Acquire) == space.0 {
                let slot = vcpu_state.live_slot.load(Ordering::Relaxed);
                self.thread(slot).filter(|t| t.owner() == Some(vcpu))
            } else {
                None
            };
            if let Some(t) = own
                && let Some(lease) = self.try_lease(t)
            {
                if self.is_fenced() {
                    return Err(PlatformError::Backend(Errno::EBUSY.raw()));
                }
                if !lease.thread.ready.load(Ordering::Acquire) {
                    self.ensure_slot0_ready()?;
                }
                return Ok(Some(lease));
            }

            let mut pool = self.lock_pool();
            if self.is_fenced() {
                return Err(PlatformError::Backend(Errno::EBUSY.raw()));
            }
            self.waiters.fetch_add(1, Ordering::SeqCst);
            let step = self.pick_for_run(vcpu, own.is_some(), &pool);
            if let PoolStep::Create(_) = step {
                pool.creating = true;
            }
            match step {
                PoolStep::Leased(lease) => {
                    self.waiters.fetch_sub(1, Ordering::SeqCst);
                    drop(pool);
                    if self.is_fenced() {
                        return Err(PlatformError::Backend(Errno::EBUSY.raw()));
                    }
                    if !lease.thread.ready.load(Ordering::Acquire) {
                        self.ensure_slot0_ready()?;
                    }
                    return Ok(Some(lease));
                }
                PoolStep::Create(slot) => {
                    self.waiters.fetch_sub(1, Ordering::SeqCst);
                    drop(pool);
                    let created = self.create_thread(slot, true);
                    let lease = created.map(|t| {
                        t.busy.store(true, Ordering::SeqCst);
                        self.publish_thread(t);
                        ThreadLease {
                            stub: self,
                            thread: self.thread(slot).expect("published thread"),
                        }
                    });
                    self.lock_pool().creating = false;
                    self.wake_waiters();
                    return lease.map(Some);
                }
                PoolStep::Wait => {
                    let pool = self
                        .pool_cv
                        .wait_timeout(pool, POOL_WAIT)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    self.waiters.fetch_sub(1, Ordering::SeqCst);
                    drop(pool);
                }
            }
        }
    }

    fn pick_for_run(&self, vcpu: VcpuId, own_busy: bool, pool: &ThreadPool) -> PoolStep<'_> {
        // The thread holding this vCPU's FP state was busy a moment ago: wait for it (or
        // for whoever leased it to move the FP state out) rather than copy FP state.
        if own_busy && let Some(t) = self.created_threads().find(|t| t.owner() == Some(vcpu)) {
            return match self.try_lease(t) {
                Some(lease) => PoolStep::Leased(lease),
                None => PoolStep::Wait,
            };
        }
        for t in self.created_threads().filter(|t| t.owner().is_none()) {
            if let Some(lease) = self.try_lease(t) {
                return PoolStep::Leased(lease);
            }
        }
        if pool.creating {
            return PoolStep::Wait;
        }
        let count = self.threads.load(Ordering::Acquire);
        if u64::from(count) < MAX_VCPU_THREADS {
            return PoolStep::Create(count);
        }
        self.created_threads()
            .find_map(|t| self.try_lease(t))
            .map_or(PoolStep::Wait, PoolStep::Leased)
    }

    /// Lease `slot` once idle, as long as it still holds `vcpu`'s FP state.
    pub(super) fn lease_if_owner(
        &self,
        slot: u32,
        vcpu: VcpuId,
        block: bool,
    ) -> Option<ThreadLease<'_>> {
        loop {
            let t = self.thread(slot)?;
            if t.owner() != Some(vcpu) {
                return None;
            }
            if let Some(lease) = self.try_lease(t) {
                return (t.owner() == Some(vcpu)).then_some(lease);
            }
            if !block {
                return None;
            }
            let pool = self.lock_pool();
            self.waiters.fetch_add(1, Ordering::SeqCst);
            if t.busy.load(Ordering::SeqCst) && t.owner() == Some(vcpu) {
                let pool = self
                    .pool_cv
                    .wait_timeout(pool, POOL_WAIT)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                drop(pool);
            }
            self.waiters.fetch_sub(1, Ordering::SeqCst);
        }
    }

    pub(super) fn set_fp_owner(&self, t: &StubThread, owner: Option<VcpuId>) {
        t.fp_owner
            .store(owner.map_or(0, |v| v.0), Ordering::Release);
        self.wake_waiters();
    }

    pub(super) fn clear_fp_owner_if(&self, slot: u32, vcpu: VcpuId) {
        if let Some(t) = self.thread(slot) {
            let _ = t
                .fp_owner
                .compare_exchange(vcpu.0, 0, Ordering::AcqRel, Ordering::Relaxed);
            self.wake_waiters();
        }
    }

    #[inline]
    pub(super) fn is_fenced(&self) -> bool {
        self.handover_state.load(Ordering::Acquire) != HANDOVER_IDLE
    }

    #[inline]
    pub(super) fn skips_teardown(&self) -> bool {
        matches!(
            self.handover_state.load(Ordering::Acquire),
            HANDOVER_COMMITTED | HANDOVER_STAGED
        )
    }

    /// Send a process-directed `sig` under `reap_lock` (using `pidfd_send_signal` when
    /// available) so a signal can never be delivered to a reaped or reused PID (B5).
    pub(super) fn send_signal(&self, sig: i32) -> Result<(), i32> {
        let reaped = self
            .reap_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *reaped {
            return Err(Errno::ESRCH.raw());
        }
        if let Some(ref pidfd) = self.pidfd {
            pidfd_send_signal(pidfd.as_raw_fd(), sig)
        } else if self.is_child {
            sys::kill(self.pid, sig)
        } else {
            Err(Errno::ESRCH.raw())
        }
    }

    /// Send `sig` to vCPU thread `tid` only, under `reap_lock`.
    /// On adopted stubs (`!is_child`), verifies `pidfd` is still alive (`POLLIN == 0`)
    /// before calling `tgkill` so it can never signal a reused PID.
    pub(super) fn send_thread_signal(&self, tid: i32, sig: i32) -> Result<(), i32> {
        let reaped = self
            .reap_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *reaped {
            return Err(Errno::ESRCH.raw());
        }
        if !self.is_child && self.pidfd.as_ref().is_none_or(pidfd_exited) {
            return Err(Errno::ESRCH.raw());
        }
        sys::tgkill(self.pid, tid, sig)
    }

    pub(super) fn reaped(&self) -> bool {
        *self
            .reap_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Non-blocking check whether the stub has exited; reaps under `reap_lock` when `is_child`,
    /// or polls `pidfd` (`POLLIN`) when adopted (`!is_child`, where `wait4` would return `ECHILD`).
    pub(super) fn poll_stub_exited(&self) -> bool {
        let mut reaped = self
            .reap_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *reaped {
            return true;
        }
        if !self.is_child {
            let exited = self.pidfd.as_ref().is_none_or(pidfd_exited);
            if exited {
                *reaped = true;
            }
            return exited;
        }
        match sys::wait4(self.pid, sys::WNOHANG) {
            Ok((rc, _)) if rc == self.pid => {
                *reaped = true;
                true
            }
            Err(e) if e == Errno::ECHILD.raw() => {
                *reaped = true;
                true
            }
            _ => false,
        }
    }

    /// Unmap everything below the stub window (every guest mapping) on Thread 0, then send
    /// `SIGKILL` without waiting for the stub to die. `munmap` returns only after every CPU
    /// running the stub's mm has flushed its TLB, so no stub thread, parked or not, can
    /// touch a guest frame afterwards. Returns false if either step failed.
    pub(super) fn revoke_guest_memory_and_kill(&self) -> bool {
        if self.skips_teardown() {
            return false;
        }
        let revoked = {
            let mut mm = self.lock_mm();
            self.mm_rpc_locked(&mut mm, CMD_MUNMAP, [0, self.stub_base, 0, 0, 0, 0], None)
                .is_ok()
        };
        revoked && self.send_signal(SIGKILL).is_ok()
    }

    /// Kill (`SIGKILL`) and synchronously reap (`wait4`) the stub child under `reap_lock`
    /// (or wait via bounded `pidfd` `POLLIN` for an adopted non-child stub), then mark every
    /// vCPU slot dead so concurrent waiters return promptly. Idempotent (B5), and a no-op
    /// when `Committed` or `Staged`.
    pub(super) fn terminate_and_reap(&self) {
        if self.skips_teardown() {
            return;
        }
        let mut reaped = self
            .reap_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *reaped {
            return;
        }
        if let Some(ref pidfd) = self.pidfd {
            let _ = pidfd_send_signal(pidfd.as_raw_fd(), SIGKILL);
        } else if self.is_child {
            let _ = sys::kill(self.pid, SIGKILL);
        }
        if self.is_child {
            loop {
                match sys::wait4(self.pid, 0) {
                    Ok((rc, _)) if rc == self.pid => break,
                    Err(e) if e == Errno::EINTR.raw() => continue,
                    _ => break,
                }
            }
        } else if let Some(ref pidfd) = self.pidfd {
            let _ = poll_in(pidfd.as_raw_fd(), INTERNAL_RPC_TIMEOUT_NS);
        }
        *reaped = true;
        drop(reaped);
        for slot in 0..self.threads.load(Ordering::Acquire) {
            // SAFETY: Slot `slot` was created, so its page is part of our live mapping.
            let state = unsafe { raw_atomic(&raw const (*self.vcpu_shm(slot)).state) };
            state.store(STATE_STUB_DEAD, Ordering::SeqCst);
            futex_wake_shared(state, i32::MAX as u32);
        }
    }
}

impl Drop for StubProcess {
    fn drop(&mut self) {
        if !self.skips_teardown() {
            self.terminate_and_reap();
        }
        if let Some(ut) = &self.ut {
            for (&page, pp) in &lock_ut(ut).pages {
                self.ut_index.remove(pp.key, (self.space, page));
            }
        }
    }
}

/// Destroyed stubs left for a later sweep beyond which `destroy_address_space` reaps itself.
pub(super) const MAX_DYING_STUBS: usize = 8;

/// Stubs already killed by `destroy_address_space` (guest memory unmapped, `SIGKILL` sent)
/// and not yet reaped. Swept without blocking on every space creation and destruction.
#[derive(Default)]
pub(super) struct DyingStubs {
    stubs: Mutex<Vec<StubProcess>>,
    #[cfg(test)]
    pub(super) defer_poll_exited: AtomicBool,
    #[cfg(test)]
    evicted_count: AtomicU64,
    #[cfg(test)]
    last_evicted_pid: core::sync::atomic::AtomicI32,
}

impl DyingStubs {
    /// Add `killed` (if any), reap every stub that has exited, and return the ones the
    /// caller must drop (reaping them) outside the lock: those exited, plus the oldest
    /// if more than [`MAX_DYING_STUBS`] remain.
    pub(super) fn sweep(&self, killed: Option<StubProcess>) -> Vec<StubProcess> {
        let mut dying = self
            .stubs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        dying.extend(killed);
        #[cfg(test)]
        let mut done: Vec<StubProcess> = if self.defer_poll_exited.load(Ordering::Acquire) {
            Vec::new()
        } else {
            dying.extract_if(.., |s| s.poll_stub_exited()).collect()
        };
        #[cfg(not(test))]
        let mut done: Vec<StubProcess> = dying.extract_if(.., |s| s.poll_stub_exited()).collect();
        if dying.len() > MAX_DYING_STUBS {
            let oldest = dying.remove(0);
            #[cfg(test)]
            {
                self.evicted_count.fetch_add(1, Ordering::Relaxed);
                self.last_evicted_pid.store(oldest.pid, Ordering::Relaxed);
            }
            done.push(oldest);
        }
        done
    }

    pub(super) fn take_all(&self) -> Vec<StubProcess> {
        std::mem::take(
            &mut *self
                .stubs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.stubs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    #[cfg(test)]
    pub(super) fn evicted_count(&self) -> u64 {
        self.evicted_count.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(super) fn last_evicted_pid(&self) -> i32 {
        self.last_evicted_pid.load(Ordering::Relaxed)
    }
}
