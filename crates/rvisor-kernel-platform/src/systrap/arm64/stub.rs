//! Per-space arm64 `StubProcess` lifecycle, slot table, spawn/adoption, and
//! synchronous teardown.

use core::mem::offset_of;
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::mm::{MAP_SHARED, PROT_READ, PROT_WRITE};
use rvisor_kernel_abi::signal::SIGKILL;
use rvisor_kernel_arch::Regs;
use rvisor_kernel_arch::arm64::ARM64_LAYOUT;
use rvisor_kernel_core::{PlatformError, RegionId, VcpuId};

use super::super::SeccompTrapConfig;
use super::super::common::{
    CMD_MUNMAP, FUTEX_POLL_NS, INTERNAL_RPC_TIMEOUT_NS, MM_ACK_BOOTING, PROT_RW, STATE_BOOTING,
    STATE_STUB_DEAD, STATE_STUB_READY, SharedMapping, SockFprog, SpinBackoff, create_memfd,
    create_socketpair, decode_rpc_i64, errno_to_platform_error, futex_wait_timeout,
    futex_wake_shared, monotonic_nanos, ns_to_timespec, open_readonly_memfd, pidfd_exited,
    pidfd_send_signal, poll_in, raw_atomic, raw_atomic_u64, recv_fd_over_socket_nonblock,
    try_pidfd_open, wait_all_exited,
};
use super::abi::{
    ALTSTACK_GUARD, ALTSTACK_SIZE, ALTSTACK_STRIDE, ALTSTACKS_OFFSET, BOOT_NOTIF_FD_PENDING,
    FD_CACHE_SLOTS, HANDOVER_COMMITTED, HANDOVER_IDLE, HANDOVER_STAGED, KICK_SIG, MAX_VCPU_SLOTS,
    MM_REPLY_SIZE, MM_REQ_OFFSET, MM_REQ_SIZE, MmReqPage, NOTIF_TOKEN_NONE, RO_SIZE,
    SHM_GLOBAL_SIZE, SHM_SIZE, SLOT_RO_STRIDE, SLOT_SHM_STRIDE, SLOT0_SPAWN_SEQ, STUB_REGION_SIZE,
    ShmControl, ShmHeader, SlotRo, VcpuShm,
};
use super::bpf::{
    build_noclone_bpf, init_seccomp_bpf_templates, spin_ns_to_ticks, stub_code_memfd,
    stub_section_offsets,
};
use super::spawner::{NotifWatcherShared, global_spawner};
use crate::host::OwnedFd;
use crate::sys;

// ---------------------------------------------------------------------------
// Per-space stub process (sealed code, reap_lock + pidfd, raw shm/mm_req,
// RO MmReqPage, dedicated MM thread, register-only spawner thread, and one
// vCPU thread per bound slot under split vCPU/MM seccomp filters)
// ---------------------------------------------------------------------------

pub(super) struct StubMmapArgs {
    pub(super) addr: u64,
    pub(super) len: u64,
    pub(super) prot: u64,
    pub(super) flags: u64,
    pub(super) fd: i32,
    pub(super) offset: u64,
}

pub(super) struct StubExitMeta {
    pub(super) exit_kind: u32,
    pub(super) signo: i32,
    pub(super) code: i32,
    pub(super) arch: u32,
    pub(super) addr: u64,
    pub(super) esr: u64,
    pub(super) errno: i32,
}

pub(super) const REGS_U64_LEN: usize = core::mem::size_of::<Regs>() / core::mem::size_of::<u64>();
const _: () = assert!(core::mem::size_of::<Regs>() == 288);
const _: () = assert!(core::mem::align_of::<Regs>() == 8);
const _: () = assert!(core::mem::size_of::<Regs>().is_multiple_of(core::mem::size_of::<u64>()));

/// One vCPU thread (its own thread group sharing the stub's mm) inside a stub, bound to
/// at most one vCPU at a time.
pub(super) struct Slot {
    pub(super) index: u32,
    pub(super) tid: i32,
    /// Process handle of the vCPU thread: kicks never reach a recycled tid, and `POLLIN`
    /// reports its death.
    pub(super) pidfd: OwnedFd,
    /// `monotonic_nanos()` of the first `kick()` of the current `run()`, 0 if none.
    pub(super) kicked_at: AtomicU64,
    /// Held across `run()` and every vCPU-thread RPC on this slot.
    pub(super) run: Mutex<SlotRun>,
    /// Serializes `run_gen` transitions against `NotifWatcher` so late notifications
    /// can never send a stray `KICK_SIG (64)` after `run()` exits.
    pub(super) notif_mu: Mutex<()>,
    /// Warden waits on this slot's thread; touched only under `run` (or before the slot
    /// is shared).
    pub(super) backoff: SpinBackoff,
}

impl Slot {
    pub(super) fn signal(&self, sig: i32) -> Result<(), i32> {
        pidfd_send_signal(self.pidfd.as_raw_fd(), sig)
    }

    pub(super) fn exited(&self) -> bool {
        pidfd_exited(&self.pidfd)
    }
}

pub(super) struct SlotRun {
    /// Which vCPU's live FP state currently resides on this slot's signal frame.
    pub(super) fp_owner: Option<VcpuId>,
    /// `true` iff this slot's signal frame is guaranteed to hold `FpState::default()`
    /// (all-zero `v[0..32]`, `fpcr == 0`, `fpsr == 0`). Fresh slots start zeroed in
    /// `.Lst_arm64_spawn_child`; cleared before `CMD_RESUME`.
    pub(super) fp_is_zero: bool,
    /// `true` iff guest code may have run on this slot since the last warden FP sync
    /// (`CMD_GET_FP` / `CMD_SET_FP` / fresh clean spawn).
    pub(super) fp_dirty_from_guest: bool,
    /// Last even `run_gen` published in this slot's `SlotRo` (0, 2, 4, ...).
    pub(super) run_gen: u64,
}

#[derive(Default)]
pub(super) struct SlotTable {
    pub(super) slots: Vec<Arc<Slot>>,
    pub(super) by_vcpu: HashMap<VcpuId, u32>,
    pub(super) free: Vec<u32>,
}

/// A backing fd already installed in the stub. `fd` tracks the registry's fd guard, so an
/// entry matches only while that exact backing is still registered.
pub(super) struct CachedFd {
    pub(super) region: RegionId,
    pub(super) fd: Weak<OwnedFd>,
}

pub(super) struct MmInner {
    /// Monotonic sequence number of the last MM RPC submitted to Thread 0.
    pub(super) mm_seq: u32,
    /// Monotonic sequence number of the last spawn submitted to the spawner thread.
    pub(super) spawn_seq: u32,
    /// Slot 0's spawn (sequence [`SLOT0_SPAWN_SEQ`]) was kicked by `StubProcess::kick_slot0`
    /// (during inline `StubProcess::spawn` or when `new_address_space` takes a pooled stub)
    /// and its thread is not adopted yet; the first `bind_slot`, export, or teardown adopts
    /// it. While set, no slot exists and no guest code has run in this stub. On orderly
    /// teardown, warden adopts (or waits bounded for) slot 0 and lets the stub auto-reap it
    /// before killing the stub; if the stub dies unexpectedly first, slot 0 dies with it via
    /// `PR_SET_PDEATHSIG(SIGKILL)` or its immediate `getppid() == stub_pid` check.
    pub(super) slot0_pending: bool,
    pub(super) fd_cache: Vec<Option<CachedFd>>,
    pub(super) next_victim: usize,
}

/// Lock order:
/// `vcpu.binding` -> `stub.mm_lock` -> `stub.slots`, and
/// `slot.run` -> `vcpu.kick_mu` -> `slot.notif_mu`; `vcpu.inner` and `stub.reap_lock` are leaves.
/// `mm_lock` is never held across `run()`, so `map`/`protect`/`unmap` proceed while vCPUs
/// execute; Linux `mmap`/`mprotect`/`munmap` in the stub return only after the TLB
/// shootdown that hides the previous mapping from every vCPU thread.
pub(super) struct StubProcess {
    pub(super) pid: i32,
    /// Chosen base address of this stub inside `ARM64_LAYOUT.stub_reserved`.
    pub(super) stub_base: u64,
    /// `true` if this warden spawned the stub (and therefore owns `wait4` reaping);
    /// `false` if this stub was adopted via live handover (reaping is owned by subreaper/init,
    /// liveness is checked strictly via `pidfd` `POLLIN`).
    pub(super) is_child: bool,
    /// Atomic live-handover state machine (`HANDOVER_*`), transitioned via `compare_exchange`:
    /// - `Idle`: normal execution and teardown ownership.
    /// - `Exporting` / `Fenced` / `Aborting`: fenced against `map`/`protect`/`unmap`/`run`/
    ///   `bind_slot`/`get_fp_state`/`pull_fp_from_other_space_slow`/`destroy_address_space` (`EBUSY`).
    /// - `Committed` / `Staged`: ownership transferred (Blue) or not yet activated (Green);
    ///   teardown/drop only unmaps and closes fds without killing or reaping the stub.
    pub(super) handover_state: AtomicU8,
    /// Lifeline probe interval in nanoseconds (`0` = `PR_SET_PDEATHSIG` mode, non-handoverable).
    pub(super) lifeline_ns: u64,
    /// Kernel process handle (Linux 5.3+) preventing PID-reuse signal delivery even
    /// at the kernel level; always combined with `reap_lock`.
    pub(super) pidfd: Option<OwnedFd>,
    /// Gates every signal and `wait4` on `pid` so `poll_stub_exited()` and
    /// `terminate_and_reap()` can never race on or signal a reaped PID. vCPU threads are
    /// signalled through their own `Slot::pidfd`.
    pub(super) reap_lock: Mutex<bool>,
    /// `true` from `kick_slot0` until slot 0 is pushed into `slots`: `terminate_and_reap()`
    /// reads it to find a pending slot 0 without `mm_lock`, which its caller may hold.
    pub(super) slot0_unadopted: AtomicBool,
    pub(super) notif_watcher: Arc<NotifWatcherShared>,
    /// Monotonic token registered with `NotifWatcherShared` (`NOTIF_TOKEN_NONE = 0` when unregistered).
    pub(super) notif_token: AtomicU64,
    /// Owned handle to the `SECCOMP_FILTER_FLAG_NEW_LISTENER` fd so live handover export
    /// can duplicate it and rollback can re-register it after `unregister_notif()`.
    pub(super) notif_fd: Option<Arc<OwnedFd>>,
    pub(super) spin_ticks: u64,
    pub(super) spin_adaptive: bool,
    /// MM RPC waits; touched only under `mm_lock` (or before the stub is shared).
    pub(super) mm_backoff: SpinBackoff,
    pub(super) parent_sock: OwnedFd,
    pub(super) _ro_fd: OwnedFd,
    pub(super) ro_ptr: *mut u8,
    pub(super) _shm_fd: OwnedFd,
    pub(super) shm_ptr: *mut u8,
    /// Warden's mapping of the MM reply memfd; the stub holds it as `STUB_REPLY_FD` and
    /// never maps it.
    pub(super) mm_reply: SharedMapping,
    pub(super) _reply_fd: OwnedFd,
    pub(super) mm_lock: Mutex<MmInner>,
    pub(super) slots: Mutex<SlotTable>,
}

// SAFETY: `ro_ptr` and `shm_ptr` stay mapped for the lifetime of `StubProcess`;
// all non-atomic IPC accesses are serialized by `mm_lock`/`slot.run`/`slot.notif_mu`
// and performed via raw volatile pointers without forming references to IPC structs.
unsafe impl Send for StubProcess {}
unsafe impl Sync for StubProcess {}

impl StubProcess {
    pub(super) fn spawn(
        config: SeccompTrapConfig,
        notif_watcher: Arc<NotifWatcherShared>,
        kick_slot0: bool,
    ) -> Result<Self, PlatformError> {
        let code_fd = stub_code_memfd()?;
        let spawner = global_spawner()?;
        let reply_fd = create_memfd(
            b"rvisor-arm64-systrap-reply\0",
            sys::MFD_CLOEXEC,
            MM_REPLY_SIZE,
        )?;
        let mm_reply = SharedMapping::new(&reply_fd, MM_REPLY_SIZE)?;
        let ro_fd = create_memfd(b"rvisor-arm64-systrap-mmreq\0", sys::MFD_CLOEXEC, RO_SIZE)?;
        let shm_fd = create_memfd(b"rvisor-arm64-systrap-shm\0", sys::MFD_CLOEXEC, SHM_SIZE)?;

        // SAFETY: Map `ro_fd` RW in warden (stub maps it `PROT_READ` via `O_RDONLY` fd).
        let ro_raw = unsafe {
            sys::mmap(
                0,
                RO_SIZE,
                (PROT_READ | PROT_WRITE) as usize,
                MAP_SHARED as usize,
                ro_fd.as_raw_fd(),
                0,
            )
        }
        .map_err(errno_to_platform_error)?;

        // SAFETY: Map `shm_fd` RW in warden.
        let shm_raw = match unsafe {
            sys::mmap(
                0,
                SHM_SIZE,
                (PROT_READ | PROT_WRITE) as usize,
                MAP_SHARED as usize,
                shm_fd.as_raw_fd(),
                0,
            )
        } {
            Ok(ptr) => ptr,
            Err(e) => {
                // SAFETY: Clean up `ro_raw` on partial failure.
                unsafe {
                    let _ = sys::munmap(ro_raw, RO_SIZE);
                }
                return Err(errno_to_platform_error(e));
            }
        };
        let unmap_both = || {
            // SAFETY: Both mappings were created above and are not yet owned by a `StubProcess`.
            unsafe {
                let _ = sys::munmap(shm_raw, SHM_SIZE);
                let _ = sys::munmap(ro_raw, RO_SIZE);
            }
        };

        let (parent_sock, child_sock) = match create_socketpair() {
            Ok(pair) => pair,
            Err(e) => {
                unmap_both();
                return Err(e);
            }
        };

        // Open a read-only file description for `ro_fd` so the stub's mapping has
        // `VM_MAYWRITE` cleared at the kernel level (fails closed if unavailable).
        let ro_ro = match open_readonly_memfd(ro_fd.as_raw_fd()) {
            Ok(fd) => fd,
            Err(e) => {
                unmap_both();
                return Err(e);
            }
        };

        let spin_ticks = spin_ns_to_ticks(config.spin_ns);
        let (lifeline_tv_sec, lifeline_tv_nsec) = ns_to_timespec(config.handover_lifeline_ns);
        let mm_req_ptr = ro_raw as *mut MmReqPage;
        let shm_ptr = shm_raw as *mut ShmControl;

        // Initialize the RO MM request page, global RW control page, and both seccomp
        // BPF templates. Fresh memfd pages are zero, so only non-zero fields are written.
        // SAFETY: Both pages are uniquely accessed by warden before `clone`.
        unsafe {
            core::ptr::write_volatile(&raw mut (*mm_req_ptr).spin_ticks, spin_ticks);
            core::ptr::write_volatile(&raw mut (*mm_req_ptr).lifeline_tv_sec, lifeline_tv_sec);
            core::ptr::write_volatile(&raw mut (*mm_req_ptr).lifeline_tv_nsec, lifeline_tv_nsec);
            raw_atomic(&raw const (*mm_req_ptr).mm_spin_hint)
                .store(u32::from(!config.adaptive), Ordering::Relaxed);
            raw_atomic(&raw const (*shm_ptr).hdr.state).store(STATE_BOOTING, Ordering::Relaxed);
            raw_atomic(&raw const (*shm_ptr).boot_notif_fd)
                .store(BOOT_NOTIF_FD_PENDING, Ordering::Relaxed);
            raw_atomic(&raw const (*shm_ptr).mm_ack_seq).store(MM_ACK_BOOTING, Ordering::Relaxed);
        }
        init_seccomp_bpf_templates(shm_ptr);

        let pid = match spawner.spawn_stub(
            code_fd.as_raw_fd(),
            ro_ro.as_raw_fd(),
            shm_fd.as_raw_fd(),
            parent_sock.as_raw_fd(),
            child_sock.as_raw_fd(),
            reply_fd.as_raw_fd(),
            config.handover_lifeline_ns > 0,
        ) {
            Ok(pid) => pid,
            Err(e) => {
                unmap_both();
                return Err(e);
            }
        };
        // SAFETY: `mm_req_ptr` is our RW mapping of the stub-RO page; vCPU threads read
        // `stub_pid` only after the first spawn request.
        unsafe { core::ptr::write_volatile(&raw mut (*mm_req_ptr).stub_pid, pid as u32) };
        // Parent no longer needs the child's socket end or the temporary RO fd.
        drop(child_sock);
        drop(ro_ro);

        // Open `pidfd` immediately while `pid` is owned by us and unreaped.
        let pidfd = try_pidfd_open(pid);

        let mut stub = Self {
            pid,
            stub_base: 0,
            is_child: true,
            handover_state: AtomicU8::new(HANDOVER_IDLE),
            lifeline_ns: config.handover_lifeline_ns,
            pidfd,
            reap_lock: Mutex::new(false),
            slot0_unadopted: AtomicBool::new(false),
            notif_watcher,
            notif_token: AtomicU64::new(NOTIF_TOKEN_NONE),
            notif_fd: None,
            spin_ticks,
            spin_adaptive: config.adaptive,
            mm_backoff: SpinBackoff::default(),
            parent_sock,
            _ro_fd: ro_fd,
            ro_ptr: ro_raw as *mut u8,
            _shm_fd: shm_fd,
            shm_ptr: shm_raw as *mut u8,
            mm_reply,
            _reply_fd: reply_fd,
            mm_lock: Mutex::new(MmInner {
                mm_seq: 0,
                spawn_seq: 0,
                slot0_pending: false,
                fd_cache: (0..FD_CACHE_SLOTS).map(|_| None).collect(),
                next_victim: 0,
            }),
            slots: Mutex::new(SlotTable::default()),
        };

        // Wait until parallel stub bootstrap has completed: Thread 0 unmapped warden VMAs
        // and installed signal handlers, Thread 1 installed `vcpu_bpf_fprog` with
        // `NEW_LISTENER` and published `boot_notif_fd`, and Thread 0 published
        // `STATE_STUB_READY` after recording `stub_base`.
        let hdr = stub.global_hdr();
        if let Err(e) =
            stub.wait_for_state_inner(hdr, STATE_STUB_READY, Some(INTERNAL_RPC_TIMEOUT_NS), None)
        {
            stub.terminate_and_reap();
            return Err(e);
        }

        // SAFETY: Stub published `STATE_STUB_READY` with Release semantics after writing `stub_base`.
        let stub_base = unsafe { core::ptr::read_volatile(&raw const (*hdr).stub_base) };
        if !ARM64_LAYOUT
            .stub_reserved
            .contains_range(stub_base, STUB_REGION_SIZE)
        {
            stub.terminate_and_reap();
            return Err(PlatformError::InvalidAddress);
        }
        stub.stub_base = stub_base;
        stub.write_noclone_filter();

        // Kick slot 0's spawn now when spawning inline (its altstack is already RW from
        // the bootstrap), so the spawner clones it while Thread 0 finishes booting and the
        // caller maps; the first `bind_slot` adopts it. Pooled stubs defer this kick until
        // `new_address_space` takes them so idle pooled stubs carry no extra vCPU process.
        if kick_slot0 {
            stub.kick_slot0();
        }

        // Thread 0 (MM) sends `notif_fd` over `STUB_SOCK_FD`, closes `notif_fd`, installs
        // `mm_bpf_fprog`, and publishes `mm_ack_seq == 0`. `STUB_REPLY_FD (4)` is already
        // installed from child bootstrap, so no post-boot `CMD_FD_INSTALL` RPC is needed.
        if let Err(e) = stub.wait_for_mm_ack(0) {
            stub.terminate_and_reap();
            return Err(e);
        }

        // Receive the spawner's `SECCOMP_FILTER_FLAG_NEW_LISTENER` fd queued by Thread 0.
        let notif_fd = match recv_fd_over_socket_nonblock(stub.parent_sock.as_raw_fd()) {
            Ok(fd) => Arc::new(fd),
            Err(e) => {
                stub.terminate_and_reap();
                return Err(e);
            }
        };
        stub.notif_fd = Some(notif_fd);

        Ok(stub)
    }

    /// Kick slot 0's vCPU clone without waiting so the spawner thread clones it in
    /// parallel with subsequent setup and mapping; the first `bind_slot` or export adopts it.
    pub(super) fn kick_slot0(&self) {
        let mut mm = self
            .mm_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let seq = self.kick_spawn_locked(&mut mm, 0);
        debug_assert_eq!(seq, SLOT0_SPAWN_SEQ);
        mm.slot0_pending = true;
        self.slot0_unadopted.store(true, Ordering::Release);
    }

    /// Register this stub's `notif_fd` with `NotifWatcherShared` and store its token.
    pub(super) fn register_notif(self: &Arc<Self>) -> Result<(), PlatformError> {
        let notif_fd = self
            .notif_fd
            .as_ref()
            .ok_or(PlatformError::InvalidArgument)?;
        let token = self
            .notif_watcher
            .register(Arc::clone(notif_fd), Arc::downgrade(self))?;
        self.notif_token.store(token, Ordering::Release);
        Ok(())
    }

    /// Publish the no-clone filter (absolute IP window and `fprog.filter`) in stub-RO memory.
    pub(super) fn write_noclone_filter(&self) {
        let (_, _, vcpu_off, end_off) = stub_section_offsets();
        let (filters, len) = build_noclone_bpf(self.stub_base, vcpu_off as u32, end_off as u32);
        let fprog = SockFprog {
            len,
            _pad: [0; 3],
            filter: self.stub_base + MM_REQ_OFFSET + offset_of!(MmReqPage, noclone_filters) as u64,
        };
        let req = self.mm_req();
        // SAFETY: Warden-only writable page; no vCPU thread exists yet to read it.
        unsafe {
            core::ptr::write_volatile(&raw mut (*req).noclone_filters, filters);
            core::ptr::write_volatile(&raw mut (*req).noclone_fprog, fprog);
        }
    }

    #[inline]
    pub(super) fn mm_req(&self) -> *mut MmReqPage {
        self.ro_ptr.cast()
    }

    #[inline]
    pub(super) fn shm(&self) -> *mut ShmControl {
        self.shm_ptr.cast()
    }

    #[inline]
    pub(super) fn global_hdr(&self) -> *mut ShmHeader {
        self.shm_ptr.cast()
    }

    #[inline]
    pub(super) fn slot_ro(&self, index: u32) -> *mut SlotRo {
        self.ro_ptr
            .wrapping_add(MM_REQ_SIZE + index as usize * SLOT_RO_STRIDE as usize)
            .cast()
    }

    #[inline]
    pub(super) fn slot_shm(&self, index: u32) -> *mut VcpuShm {
        self.shm_ptr
            .wrapping_add(SHM_GLOBAL_SIZE + index as usize * SLOT_SHM_STRIDE as usize)
            .cast()
    }

    #[inline]
    pub(super) fn slot_hdr(&self, index: u32) -> *mut ShmHeader {
        self.slot_shm(index).cast()
    }

    #[inline]
    pub(super) fn mm_req_seq(&self) -> &AtomicU32 {
        // SAFETY: `ro_ptr` stays mapped and page-aligned for the lifetime of `StubProcess`.
        unsafe { raw_atomic(&raw const (*self.mm_req()).mm_seq) }
    }

    #[inline]
    pub(super) fn spawn_seq(&self) -> &AtomicU32 {
        // SAFETY: `ro_ptr` stays mapped and page-aligned for the lifetime of `StubProcess`.
        unsafe { raw_atomic(&raw const (*self.mm_req()).spawn_seq) }
    }

    #[inline]
    pub(super) fn slot_run_gen(&self, index: u32) -> &AtomicU64 {
        // SAFETY: `index < MAX_VCPU_SLOTS` lies inside the RO mapping owned by `self`.
        unsafe { raw_atomic_u64(&raw const (*self.slot_ro(index)).run_gen) }
    }

    #[inline]
    pub(super) fn slot_spin_hint(&self, index: u32) -> &AtomicU32 {
        // SAFETY: `index < MAX_VCPU_SLOTS` lies inside the RO mapping owned by `self`.
        unsafe { raw_atomic(&raw const (*self.slot_ro(index)).spin_hint) }
    }

    #[inline]
    pub(super) fn slot_notif_gen(&self, index: u32) -> &AtomicU64 {
        // SAFETY: `index < MAX_VCPU_SLOTS` lies inside the RO mapping owned by `self`.
        unsafe { raw_atomic_u64(&raw const (*self.slot_ro(index)).notif_gen) }
    }

    #[inline]
    pub(super) fn global_state(&self) -> &AtomicU32 {
        // SAFETY: `shm_ptr` stays mapped and page-aligned for the lifetime of `StubProcess`.
        unsafe { raw_atomic(&raw const (*self.global_hdr()).state) }
    }

    #[inline]
    pub(super) fn shm_mm_ack_seq(&self) -> &AtomicU32 {
        // SAFETY: `shm_ptr` stays mapped and page-aligned for the lifetime of `StubProcess`.
        unsafe { raw_atomic(&raw const (*self.shm()).mm_ack_seq) }
    }

    #[inline]
    pub(super) fn shm_mm_sleeping(&self) -> &AtomicU32 {
        // SAFETY: `shm_ptr` stays mapped and page-aligned for the lifetime of `StubProcess`.
        unsafe { raw_atomic(&raw const (*self.shm()).mm_sleeping) }
    }

    /// Return `vcpu`'s slot in this stub, binding a free slot or spawning a new vCPU thread.
    pub(super) fn bind_slot(&self, vcpu: VcpuId) -> Result<Arc<Slot>, PlatformError> {
        let mut mm = self
            .mm_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.is_fenced() {
            return Err(PlatformError::Backend(Errno::EBUSY.raw()));
        }
        if mm.slot0_pending {
            // First bind in this stub: slot 0 was kicked by `StubProcess::kick_slot0` and no
            // slot has been adopted since, so no guest code has ever run here and only sealed
            // stub code has written `spawn_ret`.
            mm.slot0_pending = false;
            let slot = self.adopt_kicked_locked(SLOT0_SPAWN_SEQ, 0, false)?;
            let mut table = self
                .slots
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            debug_assert!(table.slots.len() == 1 && table.by_vcpu.is_empty());
            table.by_vcpu.insert(vcpu, 0);
            return Ok(slot);
        }
        let index = {
            let mut table = self
                .slots
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(&i) = table.by_vcpu.get(&vcpu) {
                return Ok(Arc::clone(&table.slots[i as usize]));
            }
            if let Some(i) = table.free.pop() {
                table.by_vcpu.insert(vcpu, i);
                return Ok(Arc::clone(&table.slots[i as usize]));
            }
            if table.slots.len() as u64 >= MAX_VCPU_SLOTS {
                return Err(PlatformError::OutOfMemory);
            }
            table.slots.len() as u32
        };
        let slot = self.spawn_slot_locked(&mut mm, index, true)?;
        self.slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .by_vcpu
            .insert(vcpu, index);
        Ok(slot)
    }

    /// Make slot `index`'s altstack RW, ask the spawner thread to clone its vCPU thread,
    /// and wait until that thread parks in its command loop.
    ///
    /// The kernel confirms via `/proc/<tid>/status` that the `tid` in `spawn_ret` is a live
    /// child vCPU of this stub: once guest code may have run in this stub
    /// (`guest_may_have_run`), `spawn_ret` in RW memory is untrusted; before that (slot 0,
    /// kicked by `StubProcess::kick_slot0` and adopted on the first bind or export) only
    /// sealed stub code has written it, but a slot 0 that died since was reaped at once and
    /// its tid may have been reused, which is then reported as `ESRCH`.
    pub(super) fn spawn_slot_locked(
        &self,
        mm: &mut MmInner,
        index: u32,
        guest_may_have_run: bool,
    ) -> Result<Arc<Slot>, PlatformError> {
        let stack_lo =
            self.stub_base + ALTSTACKS_OFFSET + (index as u64) * ALTSTACK_STRIDE + ALTSTACK_GUARD;
        self.rpc_mprotect_locked(mm, stack_lo, ALTSTACK_SIZE, PROT_RW as u64)?;
        let next = self.kick_spawn_locked(mm, index);
        self.adopt_kicked_locked(next, index, guest_may_have_run)
    }

    /// Reset slot `index`'s handshake fields and ask the spawner thread to clone its vCPU
    /// thread, without waiting. Returns the spawn sequence number its ack will carry. The
    /// caller holds `mm_lock` (or owns the stub exclusively) and adopts the thread with
    /// [`Self::adopt_kicked_locked`] before the next kick.
    pub(super) fn kick_spawn_locked(&self, mm: &mut MmInner, index: u32) -> u32 {
        let hdr = self.slot_hdr(index);
        let shm = self.shm();
        let prev = mm.spawn_seq;
        let next = prev.wrapping_add(1);
        // SAFETY: Slot `index` has no thread yet; the global spawn channel is serialized by
        // `mm_lock`. Resetting `spawn_ack_seq` defeats a value pre-written by a hostile guest.
        unsafe {
            raw_atomic(&raw const (*hdr).state).store(STATE_BOOTING, Ordering::Relaxed);
            raw_atomic(&raw const (*hdr).stub_sleeping).store(0, Ordering::Relaxed);
            raw_atomic(&raw const (*hdr).warden_sleeping).store(0, Ordering::Relaxed);
            core::ptr::write_volatile(&raw mut (*hdr).stub_err, 0);
            self.slot_run_gen(index).store(0, Ordering::Relaxed);
            self.slot_notif_gen(index).store(0, Ordering::Relaxed);
            self.slot_spin_hint(index)
                .store(u32::from(!self.spin_adaptive), Ordering::Relaxed);
            core::ptr::write_volatile(&raw mut (*shm).spawn_ret, -(Errno::EIO.raw() as i64));
            core::ptr::write_volatile(&raw mut (*self.mm_req()).spawn_slot, index);
            raw_atomic(&raw const (*shm).spawn_ack_seq).store(prev, Ordering::Relaxed);
        }
        mm.spawn_seq = next;
        let request = self.spawn_seq();
        request.store(next, Ordering::SeqCst);
        futex_wake_shared(request, 1);
        next
    }

    /// Adopt the vCPU thread of the spawn kicked as `next` for slot `index`.
    ///
    /// From the kick on a vCPU thread may exist for this slot: any failure kills the stub,
    /// so no unadopted thread is left on the slot's altstack and `VcpuShm`.
    pub(super) fn adopt_kicked_locked(
        &self,
        next: u32,
        index: u32,
        guest_may_have_run: bool,
    ) -> Result<Arc<Slot>, PlatformError> {
        let shm = self.shm();
        // SAFETY: `shm_ptr` stays mapped and page-aligned for the lifetime of `StubProcess`.
        let (ack, sleeping) = unsafe {
            (
                raw_atomic(&raw const (*shm).spawn_ack_seq),
                raw_atomic(&raw const (*shm).spawn_warden_sleeping),
            )
        };
        let request = self.spawn_seq();
        let slot = self.adopt_spawned(ack, sleeping, request, next, index, guest_may_have_run);
        if slot.is_err() {
            let died = self.poll_stub_exited();
            self.terminate_and_reap();
            if died {
                return Err(PlatformError::Backend(Errno::ESRCH.raw()));
            }
        }
        slot
    }

    pub(super) fn adopt_spawned(
        &self,
        ack: &AtomicU32,
        sleeping: &AtomicU32,
        request: &AtomicU32,
        next: u32,
        index: u32,
        guest_may_have_run: bool,
    ) -> Result<Arc<Slot>, PlatformError> {
        let eio = PlatformError::Backend(Errno::EIO.raw());
        self.wait_for_ack(ack, sleeping, request, next)?;
        // SAFETY: `shm_ptr` stays mapped for the lifetime of `StubProcess`.
        let ret = unsafe { core::ptr::read_volatile(&raw const (*self.shm()).spawn_ret) };
        // `spawn_ret` is RW and a running guest vCPU can forge it: it only names a candidate.
        let tid = i32::try_from(decode_rpc_i64(ret)?)
            .ok()
            .filter(|&t| t > 0)
            .ok_or(eio)?;
        let pidfd = if guest_may_have_run {
            self.verify_vcpu_process(tid).ok_or(eio)?
        } else {
            // Only sealed stub code has written `spawn_ret`, so a `tid` that is not (or no
            // longer) a vCPU process of this stub means slot 0 or the stub has died. A slot
            // 0 that died was reaped at once and its tid may name another process by now.
            self.verify_vcpu_process(tid)
                .ok_or(PlatformError::Backend(Errno::ESRCH.raw()))?
        };
        let slot = Arc::new(Slot {
            index,
            tid,
            pidfd,
            kicked_at: AtomicU64::new(0),
            run: Mutex::new(SlotRun {
                fp_owner: None,
                fp_is_zero: true,
                fp_dirty_from_guest: false,
                run_gen: 0,
            }),
            notif_mu: Mutex::new(()),
            backoff: SpinBackoff::default(),
        });
        // In the table before the wait, so that a teardown from here on kills this vCPU
        // process and waits for it before the stub. The caller adds it to `by_vcpu` or `free`.
        {
            let mut table = self
                .slots
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            debug_assert_eq!(table.slots.len(), index as usize);
            table.slots.push(Arc::clone(&slot));
        }
        if index == 0 {
            self.slot0_unadopted.store(false, Ordering::Release);
        }
        self.wait_for_state_inner(
            self.slot_hdr(index),
            STATE_STUB_READY,
            Some(INTERNAL_RPC_TIMEOUT_NS),
            None,
        )?;
        Ok(slot)
    }

    /// Ask the kernel whether `tid` is a vCPU process of this stub that is not a slot yet:
    /// its own thread group, a child of the stub (only the spawner clones), and still alive
    /// after `/proc` was read, so the pidfd and the `/proc` entry name the same process; and
    /// the stub still unreaped after that, so its pid named the stub when `/proc` was read.
    pub(super) fn verify_vcpu_process(&self, tid: i32) -> Option<OwnedFd> {
        let pidfd = try_pidfd_open(tid)?;
        let status = std::fs::read_to_string(format!("/proc/{tid}/status")).ok()?;
        let field = |key: &str| {
            status
                .lines()
                .find_map(|l| l.strip_prefix(key))
                .map(str::trim)
                .and_then(|v| v.parse::<i32>().ok())
        };
        let ours = field("Tgid:") == Some(tid)
            && field("PPid:") == Some(self.pid)
            && self.slot_by_tid(tid).is_none()
            && !pidfd_exited(&pidfd)
            && !self.poll_stub_exited();
        ours.then_some(pidfd)
    }

    /// Release `vcpu`'s slot (its thread stays parked for the next binder).
    pub(super) fn unbind_slot(&self, vcpu: VcpuId) -> Option<Arc<Slot>> {
        let mut table = self
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let index = table.by_vcpu.remove(&vcpu)?;
        table.free.push(index);
        Some(Arc::clone(&table.slots[index as usize]))
    }

    pub(super) fn slot_at(&self, index: u32) -> Option<Arc<Slot>> {
        let table = self
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        table.slots.get(index as usize).cloned()
    }

    pub(super) fn slot_by_tid(&self, tid: i32) -> Option<Arc<Slot>> {
        let table = self
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        table.slots.iter().find(|s| s.tid == tid).cloned()
    }

    pub(super) fn all_slots(&self) -> Vec<Arc<Slot>> {
        self.slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .slots
            .clone()
    }

    /// Kick every slot currently running in guest code (`run_gen` odd) while
    /// holding `slot.notif_mu` so no stray `KICK_SIG` can be delivered after
    /// `Platform::run` transitions `run_gen` back to even.
    pub(super) fn wake_all_active_slots(&self) {
        for slot in self.all_slots() {
            let _guard = slot
                .notif_mu
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if (self.slot_run_gen(slot.index).load(Ordering::Acquire) & 1) != 0 {
                let _ = slot.signal(KICK_SIG);
            }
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

    /// Non-blocking adoption of a pipelined slot 0 whose spawner ack has already landed.
    /// Returns `true` once slot 0 is in `self.slots` (or its `clone` failed); returns `false`
    /// if the clone is still in flight or slot 0 has already died, so that the caller falls
    /// back to synchronous [`Self::terminate_and_reap`].
    pub(super) fn try_adopt_completed_slot0_nonblock(&self, mm: &mut MmInner) -> bool {
        let shm = self.shm();
        // SAFETY: `shm_ptr` stays mapped and page-aligned for the lifetime of `StubProcess`.
        let ack = unsafe { raw_atomic(&raw const (*shm).spawn_ack_seq) }.load(Ordering::Acquire);
        if ack != SLOT0_SPAWN_SEQ {
            return false;
        }
        // SAFETY: Sealed stub code wrote `spawn_ret` before Release-storing `spawn_ack_seq`,
        // and no guest code has ever run while `mm.slot0_pending` is true.
        let ret = unsafe { core::ptr::read_volatile(&raw const (*shm).spawn_ret) };
        if ret < 0 {
            mm.slot0_pending = false;
            self.slot0_unadopted.store(false, Ordering::Release);
            return true;
        }
        // A slot 0 that already died (and whose tid may have been reused) fails this check;
        // the synchronous path then finds nothing to wait for.
        let Some((tid, pidfd)) = i32::try_from(ret)
            .ok()
            .and_then(|tid| Some((tid, self.verify_vcpu_process(tid)?)))
        else {
            return false;
        };
        let slot = Arc::new(Slot {
            index: 0,
            tid,
            pidfd,
            kicked_at: AtomicU64::new(0),
            run: Mutex::new(SlotRun {
                fp_owner: None,
                fp_is_zero: true,
                fp_dirty_from_guest: false,
                run_gen: 0,
            }),
            notif_mu: Mutex::new(()),
            backoff: SpinBackoff::default(),
        });
        {
            let mut table = self
                .slots
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if table.slots.is_empty() {
                table.slots.push(slot);
            }
        }
        mm.slot0_pending = false;
        self.slot0_unadopted.store(false, Ordering::Release);
        true
    }

    /// Wait up to `deadline` for a kicked, unadopted slot 0 (`SLOT0_SPAWN_SEQ`) to publish
    /// its tid without touching `mm_lock` (which the caller may already hold).
    pub(super) fn collect_pending_slot0_pidfd(&self, deadline: u64) -> Option<OwnedFd> {
        let shm = self.shm();
        // SAFETY: `shm_ptr` stays mapped and page-aligned for the lifetime of `StubProcess`.
        let ack = unsafe { raw_atomic(&raw const (*shm).spawn_ack_seq) };
        let request = self.spawn_seq();
        loop {
            if ack.load(Ordering::Acquire) == SLOT0_SPAWN_SEQ {
                break;
            }
            if self.global_state().load(Ordering::Acquire) == STATE_STUB_DEAD
                || self.poll_stub_exited()
            {
                return None;
            }
            let rem = deadline.saturating_sub(monotonic_nanos());
            if rem == 0 {
                return None;
            }
            let cur = ack.load(Ordering::Acquire);
            if cur == SLOT0_SPAWN_SEQ {
                break;
            }
            let err = futex_wait_timeout(ack, cur, rem.min(FUTEX_POLL_NS as u64) as i64);
            if err == Errno::ETIMEDOUT.raw() || err == Errno::EINTR.raw() {
                futex_wake_shared(request, 1);
            }
        }
        // SAFETY: Sealed stub code wrote `spawn_ret` before Release-storing `spawn_ack_seq`;
        // no guest code has ever run while `slot0_unadopted` was set.
        let ret = unsafe { core::ptr::read_volatile(&raw const (*shm).spawn_ret) };
        self.verify_vcpu_process(i32::try_from(ret).ok().filter(|&t| t > 0)?)
    }

    /// `SIGKILL` every vCPU process, unmap everything below the stub window
    /// (`[0, stub_base)`) on Thread 0, wait until the vCPU processes have exited (the
    /// `munmap` round trip covers most of that; see [`Self::terminate_and_reap`] for why and
    /// for the bound), then send `SIGKILL` to the stub without waiting for `wait4`.
    ///
    /// `munmap` returns only after every CPU running the stub's mm has flushed its TLB, so
    /// no stub thread can touch any guest page afterwards. Returns `false` if a step fails,
    /// if a pipelined slot 0 is still being cloned, or if this stub is `Committed`/`Staged`
    /// (caller falls back to synchronous [`Self::terminate_and_reap`]).
    pub(super) fn revoke_guest_memory_and_kill(&self) -> bool {
        if self.skips_teardown() {
            return false;
        }
        let deadline = monotonic_nanos().saturating_add(INTERNAL_RPC_TIMEOUT_NS);
        let slots = {
            let mut mm = self
                .mm_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if mm.slot0_pending && !self.try_adopt_completed_slot0_nonblock(&mut mm) {
                return false;
            }
            let slots = self.all_slots();
            for slot in &slots {
                let _ = slot.signal(SIGKILL);
            }
            self.rpc_mm_prepare_locked(&mm, CMD_MUNMAP, [0, self.stub_base, 0, 0, 0, 0]);
            if self.rpc_mm_submit_locked(&mut mm).is_err() {
                return false;
            }
            slots
        };
        wait_all_exited(slots.iter().map(|s| &s.pidfd), deadline);
        if let Some(ref pidfd) = self.pidfd {
            pidfd_send_signal(pidfd.as_raw_fd(), SIGKILL).is_ok()
        } else if self.is_child {
            sys::kill(self.pid, SIGKILL).is_ok()
        } else {
            false
        }
    }

    /// Kill (`SIGKILL`) every vCPU process and wait until each has exited, then kill the
    /// stub and synchronously reap (`wait4`) the stub child under `reap_lock` (or wait via
    /// bounded `pidfd` `POLLIN` for an adopted non-child stub). Idempotent, and a no-op when
    /// `Committed` or `Staged`.
    ///
    /// The order matters: the stub reaps a vCPU process that exits while the stub lives, and
    /// one still exiting when the stub dies goes to process 1. The wait is bounded by
    /// `INTERNAL_RPC_TIMEOUT_NS` for all of them: past it an orphan beats a hang.
    pub(super) fn terminate_and_reap(&self) {
        if self.skips_teardown() {
            return;
        }
        for slot in self.all_slots() {
            let _ = slot.signal(SIGKILL);
        }
        if !self.poll_stub_exited() {
            let deadline = monotonic_nanos().saturating_add(INTERNAL_RPC_TIMEOUT_NS);
            let slot0 = self
                .slot0_unadopted
                .load(Ordering::Acquire)
                .then(|| self.collect_pending_slot0_pidfd(deadline))
                .flatten();
            if let Some(ref pidfd) = slot0 {
                let _ = pidfd_send_signal(pidfd.as_raw_fd(), SIGKILL);
            }
            // The table is read after the flag: a slot 0 adopted in between is in it (and
            // `collect_pending_slot0_pidfd` refuses a tid that is), as is any slot whose
            // bootstrap a concurrent `bind_slot` has started.
            let slots = self.all_slots();
            for slot in &slots {
                let _ = slot.signal(SIGKILL);
            }
            wait_all_exited(
                slots.iter().map(|s| &s.pidfd).chain(slot0.as_ref()),
                deadline,
            );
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
    }

    /// Idempotently unregister this stub's `USER_NOTIF` token from `NotifWatcherShared`.
    /// Called BEFORE `terminate_and_reap()` during orderly teardown so closing the stub
    /// process doesn't generate spurious `EPOLLHUP` wakeups.
    pub(super) fn unregister_notif(&self) {
        let token = self.notif_token.swap(NOTIF_TOKEN_NONE, Ordering::AcqRel);
        if token != NOTIF_TOKEN_NONE {
            self.notif_watcher.unregister(token);
        }
    }
}

/// Lock `slot.run`, killing the stub if a `run()` holds it past `INTERNAL_RPC_TIMEOUT_NS`
/// (a guest that blocked `KICK_SIG` must not wedge teardown); its `run()` then fails.
pub(super) fn lock_or_kill<'a>(
    m: &'a Mutex<SlotRun>,
    stub: &StubProcess,
) -> std::sync::MutexGuard<'a, SlotRun> {
    let start = monotonic_nanos();
    loop {
        match m.try_lock() {
            Ok(g) => return g,
            Err(std::sync::TryLockError::Poisoned(p)) => return p.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {}
        }
        if monotonic_nanos().saturating_sub(start) >= INTERNAL_RPC_TIMEOUT_NS {
            stub.terminate_and_reap();
            return m.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

impl Drop for StubProcess {
    fn drop(&mut self) {
        self.unregister_notif();
        if !self.skips_teardown() {
            self.terminate_and_reap();
        }
        // SAFETY: `shm_ptr` and `ro_ptr` came from successful `mmap`s owned by `StubProcess`.
        unsafe {
            let _ = sys::munmap(self.shm_ptr as usize, SHM_SIZE);
            let _ = sys::munmap(self.ro_ptr as usize, RO_SIZE);
        }
    }
}
