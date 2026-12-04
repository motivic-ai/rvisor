//! Execution runner OS thread, ptrace register/FP/TLS transfer, kick coordination,
//! and syscall/fault/signal decoding.

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread::{self, JoinHandle};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{SEGV_ACCERR, SEGV_MAPERR, SIGSEGV, SIGSTOP, SIGTRAP, SigInfo};
use rvisor_kernel_arch::Regs;
use rvisor_kernel_arch::arm64::{FpState, UserPtRegs, regset};
use rvisor_kernel_core::{Access, Exit, PlatformError, SignalInfo, VcpuId};

use crate::sys;

use super::platform::PtraceVcpuState;
use super::{
    LocalSpinBackoff, NT_ARM_SYSTEM_CALL, SIG_KICK, SIG_X7_WORKAROUND, SYSCALL_STOP_BIT,
    SpinBackoff, coschedule_tracer_and_tracee, errno_to_platform, handoff_spin_ticks, next_seq,
    publish_seq, wait_for_seq,
};

// ============================================================================
// Ptrace regset & signal helpers
// ============================================================================

#[inline]
pub(super) fn get_pt_regs(tid: i32, out: &mut UserPtRegs) -> Result<(), PlatformError> {
    let expected_len = core::mem::size_of::<UserPtRegs>();
    let mut iov = sys::IoVec {
        iov_base: (out as *mut UserPtRegs).cast::<u8>(),
        iov_len: expected_len,
    };
    // SAFETY: `iov` points to valid writable `UserPtRegs` (272 bytes).
    unsafe {
        sys::ptrace(
            sys::PTRACE_GETREGSET,
            tid,
            regset::NT_PRSTATUS,
            (&mut iov as *mut sys::IoVec) as usize,
        )
    }
    .map_err(errno_to_platform)?;
    if iov.iov_len != expected_len {
        return Err(PlatformError::Backend(Errno::EIO.raw()));
    }
    Ok(())
}

#[inline]
pub(super) fn set_pt_regs(tid: i32, regs: &UserPtRegs) -> Result<(), PlatformError> {
    let mut iov = sys::IoVec {
        iov_base: (regs as *const UserPtRegs as *mut UserPtRegs).cast::<u8>(),
        iov_len: core::mem::size_of::<UserPtRegs>(),
    };
    // SAFETY: `PTRACE_SETREGSET` only reads `regs`; `iov` is valid for the syscall duration.
    unsafe {
        sys::ptrace(
            sys::PTRACE_SETREGSET,
            tid,
            regset::NT_PRSTATUS,
            (&mut iov as *mut sys::IoVec) as usize,
        )
    }
    .map(|_| ())
    .map_err(errno_to_platform)
}

#[inline]
fn get_fp_regs(tid: i32, out: &mut FpState) -> Result<(), PlatformError> {
    let expected_len = core::mem::size_of::<FpState>();
    let mut iov = sys::IoVec {
        iov_base: (out as *mut FpState).cast::<u8>(),
        iov_len: expected_len,
    };
    // SAFETY: `iov` points to valid writable `FpState` (528 bytes).
    unsafe {
        sys::ptrace(
            sys::PTRACE_GETREGSET,
            tid,
            regset::NT_PRFPREG,
            (&mut iov as *mut sys::IoVec) as usize,
        )
    }
    .map_err(errno_to_platform)?;
    if iov.iov_len != expected_len {
        return Err(PlatformError::Backend(Errno::EIO.raw()));
    }
    out._reserved = [0, 0];
    Ok(())
}

#[inline]
fn set_fp_regs(tid: i32, fp: &FpState) -> Result<(), PlatformError> {
    let mut iov = sys::IoVec {
        iov_base: (fp as *const FpState as *mut FpState).cast::<u8>(),
        iov_len: core::mem::size_of::<FpState>(),
    };
    // SAFETY: `PTRACE_SETREGSET` only reads `fp`; `iov` is valid for the syscall duration.
    unsafe {
        sys::ptrace(
            sys::PTRACE_SETREGSET,
            tid,
            regset::NT_PRFPREG,
            (&mut iov as *mut sys::IoVec) as usize,
        )
    }
    .map(|_| ())
    .map_err(errno_to_platform)
}

#[inline]
fn get_tls_reg(tid: i32) -> Result<u64, PlatformError> {
    let expected_len = core::mem::size_of::<u64>();
    let mut tls: u64 = 0;
    let mut iov = sys::IoVec {
        iov_base: (&mut tls as *mut u64).cast::<u8>(),
        iov_len: expected_len,
    };
    // SAFETY: `iov` points to valid writable `u64` (`tpidr_el0`).
    unsafe {
        sys::ptrace(
            sys::PTRACE_GETREGSET,
            tid,
            regset::NT_ARM_TLS,
            (&mut iov as *mut sys::IoVec) as usize,
        )
    }
    .map_err(errno_to_platform)?;
    if iov.iov_len != expected_len {
        return Err(PlatformError::Backend(Errno::EIO.raw()));
    }
    Ok(tls)
}

#[inline]
fn set_tls_reg(tid: i32, tls: u64) -> Result<(), PlatformError> {
    let mut val = tls;
    let mut iov = sys::IoVec {
        iov_base: (&mut val as *mut u64).cast::<u8>(),
        iov_len: core::mem::size_of::<u64>(),
    };
    // SAFETY: `PTRACE_SETREGSET` only reads `val`.
    unsafe {
        sys::ptrace(
            sys::PTRACE_SETREGSET,
            tid,
            regset::NT_ARM_TLS,
            (&mut iov as *mut sys::IoVec) as usize,
        )
    }
    .map(|_| ())
    .map_err(errno_to_platform)
}

/// Clear `pt_regs->syscallno = -1` (`NO_SYSCALL`) via `NT_ARM_SYSTEM_CALL`.
///
/// Leaving `syscallno != -1` across the `x7` signal-delivery stop causes Linux
/// arm64 `do_signal()` (`arch/arm64/kernel/signal.c`) to treat the guest's `x0`
/// as a syscall return value: for `-ERESTARTSYS`/`-ERESTARTNOINTR`/`-ERESTARTNOHAND`/
/// `-ERESTART_RESTARTBLOCK` (with ANY `w8 != -1`, including `w8 < -1`), Linux falsely
/// rewinds `pc -= 4`, and for `-ERESTART_RESTARTBLOCK` (`-516`) it also overwrites
/// `x8 = __NR_restart_syscall (128)` when signal delivery is suppressed.
///
/// Setting `NT_ARM_SYSTEM_CALL = -1` clears `in_syscall(regs)` cleanly without
/// modifying `pt_regs->regs[8]` (`x8`), eliminating both bugs at the source.
#[inline]
fn clear_arm_syscallno(tid: i32) -> Result<(), PlatformError> {
    let mut no_syscall: i32 = -1;
    let mut iov = sys::IoVec {
        iov_base: (&mut no_syscall as *mut i32).cast::<u8>(),
        iov_len: core::mem::size_of::<i32>(),
    };
    // SAFETY: `PTRACE_SETREGSET(NT_ARM_SYSTEM_CALL)` reads 4 bytes (`int syscallno`).
    unsafe {
        sys::ptrace(
            sys::PTRACE_SETREGSET,
            tid,
            NT_ARM_SYSTEM_CALL,
            (&mut iov as *mut sys::IoVec) as usize,
        )
    }
    .map(|_| ())
    .map_err(errno_to_platform)
}

#[inline]
fn get_siginfo(tid: i32) -> Result<SigInfo, PlatformError> {
    let mut si = SigInfo::default();
    // SAFETY: `SigInfo` matches Linux 64-bit `siginfo_t` (128 bytes).
    unsafe {
        sys::ptrace(
            sys::PTRACE_GETSIGINFO,
            tid,
            0,
            (&mut si as *mut SigInfo) as usize,
        )
    }
    .map_err(errno_to_platform)?;
    Ok(si)
}

#[inline]
fn read_pt_and_tls(tid: i32, regs: &mut Regs) -> Result<(), PlatformError> {
    get_pt_regs(tid, &mut regs.pt)?;
    regs.tpidr_el0 = get_tls_reg(tid)?;
    Ok(())
}

#[inline]
fn is_restart_errno(x0: u64) -> bool {
    let v = x0 as i32;
    v == -Errno::ERESTARTSYS.raw()
        || v == -Errno::ERESTARTNOINTR.raw()
        || v == -Errno::ERESTARTNOHAND.raw()
        || v == -Errno::ERESTART_RESTARTBLOCK.raw()
}

// ============================================================================
// Cross-thread Vcpu kick coordination
// ============================================================================

struct KickInner {
    pending: bool,
    sent_sig: bool,
    running: Option<(i32, i32)>,
}

pub(super) struct VcpuKickState {
    /// Fast atomic mirror of `inner.pending` so uncontended `run()` skips locking `inner`.
    pending_fast: AtomicBool,
    inner: Mutex<KickInner>,
}

impl VcpuKickState {
    pub(super) fn new() -> Self {
        Self {
            pending_fast: AtomicBool::new(false),
            inner: Mutex::new(KickInner {
                pending: false,
                sent_sig: false,
                running: None,
            }),
        }
    }

    pub(super) fn request_kick(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.pending = true;
        self.pending_fast.store(true, Ordering::Release);
        if let Some((tgid, tid)) = guard.running
            && !guard.sent_sig
        {
            // Sending `tgkill` while holding `inner` guarantees `Runner` cannot
            // clear `running` and race with an in-flight `tgkill`.
            if sys::tgkill(tgid, tid, SIG_KICK).is_ok() {
                guard.sent_sig = true;
            }
        }
    }

    #[inline]
    pub(super) fn take_pending(&self) -> bool {
        if !self.pending_fast.load(Ordering::Acquire) {
            return false;
        }
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.pending_fast.store(false, Ordering::Release);
        core::mem::replace(&mut guard.pending, false)
    }
}

// ============================================================================
// Execution runner OS thread (owns one cloned exec_tid in stub_pid)
// ============================================================================

const RUNNER_STATE_INIT: u32 = 0;
const RUNNER_SEQ_READY: u32 = 1;

static NEXT_RUNNER_ID: AtomicU64 = AtomicU64::new(1);

/// Strategy for handling arm64 `PTRACE_SYSEMU` `x7` clobber + `do_signal()` restart quirks.
#[derive(Copy, Clone, Eq, PartialEq)]
pub(super) enum SyscallWorkaroundMode {
    /// Production path: unconditionally clear `NT_ARM_SYSTEM_CALL = -1`, trigger the
    /// signal-delivery-stop to recover `x7`, and read regs once afterward.
    UnconditionalClearSyscallno,
    /// Benchmark comparison variant: read `NT_PRSTATUS` at syscall-enter stop and only
    /// clear `NT_ARM_SYSTEM_CALL = -1` when `w8 != -1 && is_restart_errno(x0)`.
    ConditionalClearSyscallno,
    /// Benchmark comparison variant: skip the `x7` workaround entirely (isolates raw
    /// `PTRACE_SYSEMU` baseline cost; does NOT recover `x7`).
    SkipForBench,
}

#[derive(Copy, Clone)]
enum RunnerCmd {
    Run {
        regs: *mut Regs,
        /// Non-null only when FPSIMD registers must be loaded into `exec_tid` before resuming.
        fp_to_load: *const FpState,
        kick: *const VcpuKickState,
        workaround: SyscallWorkaroundMode,
    },
    PullFp {
        out: *mut FpState,
    },
    Shutdown,
}

enum RunnerResp {
    Run(Result<Exit, PlatformError>),
    Unit(Result<(), PlatformError>),
}

struct RunnerShared {
    /// Monotonic 31-bit sequence number + `WAIT_BIT`, synchronized via `AcqRel` + futex.
    state: AtomicU32,
    caller_spin_ticks: u64,
    peer_spin_ticks: u64,
    init_res: UnsafeCell<Result<(), PlatformError>>,
    cmd: UnsafeCell<RunnerCmd>,
    resp: UnsafeCell<RunnerResp>,
}

// SAFETY: Access to `init_res`, `cmd`, and `resp` is strictly sequenced by
// `AcqRel` sequence transitions on `state` and caller-side `ExecRunner::call_lock`.
// Raw pointers inside `RunnerCmd::Run`/`PullFp` remain valid for the duration of
// the synchronous call until `exec_runner_main` publishes the response sequence.
unsafe impl Send for RunnerShared {}
unsafe impl Sync for RunnerShared {}

pub(super) struct RunnerCallState {
    seq: u32,
    /// Which vCPU's live FPSIMD register file currently resides in `exec_tid`.
    pub(super) owner: Option<(VcpuId, Weak<PtraceVcpuState>)>,
    pub(super) shut_down: bool,
}

pub(super) struct ExecRunner {
    pub(super) id: u64,
    shared: *mut RunnerShared,
    /// Serializes all RPCs to `exec_runner_main` and guards `owner`/`shut_down`.
    ///
    /// Lock order: `ExecRunner::call_lock` MUST be acquired before `PtraceVcpuState::fp`,
    /// never nested with another `ExecRunner::call_lock` or `PtraceAddressSpace::idle_runners`.
    pub(super) call_lock: Mutex<RunnerCallState>,
    backoff: SpinBackoff,
    join: Mutex<Option<JoinHandle<()>>>,
}

// SAFETY: `ExecRunner` exclusively owns `shared` until `Drop` (which calls `shutdown()`
// and joins `exec_runner_main` before freeing `shared`). All requests are serialized by
// `call_lock`.
unsafe impl Send for ExecRunner {}
unsafe impl Sync for ExecRunner {}

impl Drop for ExecRunner {
    fn drop(&mut self) {
        self.shutdown();
        // SAFETY: `shutdown()` has joined `exec_runner_main`, so no other thread can access `shared`.
        unsafe {
            drop(Box::from_raw(self.shared));
        }
    }
}

impl ExecRunner {
    pub(super) fn spawn(stub_tgid: i32, exec_tid: i32) -> Result<Arc<Self>, PlatformError> {
        let shared_box = Box::new(RunnerShared {
            state: AtomicU32::new(RUNNER_STATE_INIT),
            caller_spin_ticks: handoff_spin_ticks(),
            peer_spin_ticks: handoff_spin_ticks(),
            init_res: UnsafeCell::new(Err(PlatformError::Backend(Errno::EIO.raw()))),
            cmd: UnsafeCell::new(RunnerCmd::Shutdown),
            resp: UnsafeCell::new(RunnerResp::Unit(Ok(()))),
        });
        let shared_ptr = Box::into_raw(shared_box);
        let shared_addr = shared_ptr as usize;

        let join = match thread::Builder::new()
            .name("rvisor-ptrace-exec".to_owned())
            .spawn(move || {
                exec_runner_main(stub_tgid, exec_tid, shared_addr as *const RunnerShared)
            }) {
            Ok(h) => h,
            Err(e) => {
                // SAFETY: Thread was never spawned; safe to reclaim immediately.
                unsafe {
                    drop(Box::from_raw(shared_ptr));
                }
                return Err(errno_to_platform(
                    e.raw_os_error().unwrap_or(Errno::ENOMEM.raw()),
                ));
            }
        };

        // SAFETY: `shared_ptr` remains valid until `join` completes.
        let shared = unsafe { &*shared_ptr };
        let _ = wait_for_seq(&shared.state, RUNNER_SEQ_READY, 0);
        // SAFETY: `exec_runner_main` wrote `init_res` before publishing `RUNNER_SEQ_READY`.
        let init_res = unsafe { *shared.init_res.get() };

        match init_res {
            Ok(()) => Ok(Arc::new(Self {
                id: NEXT_RUNNER_ID.fetch_add(1, Ordering::Relaxed),
                shared: shared_ptr,
                call_lock: Mutex::new(RunnerCallState {
                    seq: RUNNER_SEQ_READY,
                    owner: None,
                    shut_down: false,
                }),
                backoff: SpinBackoff::default(),
                join: Mutex::new(Some(join)),
            })),
            Err(err) => {
                let _ = join.join();
                // SAFETY: `exec_runner_main` exited on attach failure and has been joined.
                unsafe {
                    drop(Box::from_raw(shared_ptr));
                }
                Err(err)
            }
        }
    }

    #[inline]
    fn call_locked(&self, call: &mut RunnerCallState, cmd: RunnerCmd) -> RunnerResp {
        // SAFETY: `self.shared` remains live until `Drop` after `join`.
        let shared = unsafe { &*self.shared };
        let req_seq = next_seq(call.seq);
        let resp_seq = next_seq(req_seq);
        // SAFETY: `call_lock` guarantees exclusive caller access while peer is idle at `call.seq`.
        unsafe { *shared.cmd.get() = cmd };
        publish_seq(&shared.state, req_seq);

        let spin_ticks = if self.backoff.try_spin() {
            shared.caller_spin_ticks
        } else {
            0
        };
        let hit = wait_for_seq(&shared.state, resp_seq, spin_ticks);
        if spin_ticks > 0 {
            if hit {
                self.backoff.hit();
            } else {
                self.backoff.miss();
            }
        }

        // SAFETY: `exec_runner_main` wrote `resp` before publishing `resp_seq`.
        let resp = unsafe { core::ptr::replace(shared.resp.get(), RunnerResp::Unit(Ok(()))) };
        call.seq = resp_seq;
        resp
    }

    #[inline]
    pub(super) fn send_run_locked(
        &self,
        call: &mut RunnerCallState,
        regs: &mut Regs,
        fp_to_load: Option<&FpState>,
        kick: &VcpuKickState,
        workaround: SyscallWorkaroundMode,
    ) -> Result<Exit, PlatformError> {
        let cmd = RunnerCmd::Run {
            regs: regs as *mut Regs,
            fp_to_load: fp_to_load.map_or(core::ptr::null(), |fp| fp as *const FpState),
            kick: kick as *const VcpuKickState,
            workaround,
        };
        match self.call_locked(call, cmd) {
            RunnerResp::Run(res) => res,
            RunnerResp::Unit(_) => unreachable!(),
        }
    }

    pub(super) fn send_pull_fp_locked(
        &self,
        call: &mut RunnerCallState,
    ) -> Result<FpState, PlatformError> {
        let mut out = FpState::default();
        let cmd = RunnerCmd::PullFp {
            out: &mut out as *mut FpState,
        };
        match self.call_locked(call, cmd) {
            RunnerResp::Unit(res) => res.map(|()| out),
            RunnerResp::Run(_) => unreachable!(),
        }
    }

    /// Flush live FPSIMD state from this runner back into `target_state` if this runner
    /// currently owns `target_vcpu` (`target_state`) and has not shut down.
    pub(super) fn evict_if_owner(&self, target_vcpu: VcpuId, target_state: &PtraceVcpuState) {
        let mut call = self.call_lock.lock().unwrap_or_else(|e| e.into_inner());
        if call.shut_down {
            return;
        }
        if !call.owner.as_ref().is_some_and(|(id, weak)| {
            *id == target_vcpu && core::ptr::eq(weak.as_ptr(), target_state)
        }) {
            return;
        }
        if let Ok(pulled) = self.send_pull_fp_locked(&mut call) {
            let mut fp = target_state.fp.lock().unwrap_or_else(|e| e.into_inner());
            if !fp.dirty && fp.live_runner_matches(self.id) {
                fp.cached = pulled;
                fp.live_runner = None;
                target_state.live_runner_id.store(0, Ordering::Release);
            }
        }
        call.owner = None;
    }

    pub(super) fn shutdown(&self) {
        {
            let mut call = self.call_lock.lock().unwrap_or_else(|e| e.into_inner());
            if call.shut_down {
                drop(call);
                if let Some(handle) = self.join.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    let _ = handle.join();
                }
                return;
            }
            // Save any live vCPU FPSIMD state before detaching and tearing down `exec_tid`
            // so `get_fp_state` or moving that vCPU to another space stays exact after
            // `destroy_address_space`.
            if let Some((_, weak_state)) = call.owner.take()
                && let Some(state) = weak_state.upgrade()
                && let Ok(pulled) = self.send_pull_fp_locked(&mut call)
            {
                let mut fp = state.fp.lock().unwrap_or_else(|e| e.into_inner());
                if !fp.dirty && fp.live_runner_matches(self.id) {
                    fp.cached = pulled;
                    fp.live_runner = None;
                    state.live_runner_id.store(0, Ordering::Release);
                }
            }
            call.shut_down = true;
            // SAFETY: `self.shared` remains live until `handle.join()` finishes below.
            let shared = unsafe { &*self.shared };
            let req_seq = next_seq(call.seq);
            unsafe { *shared.cmd.get() = RunnerCmd::Shutdown };
            publish_seq(&shared.state, req_seq);
            call.seq = req_seq;
        }
        if let Some(handle) = self.join.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = handle.join();
        }
    }
}

fn exec_runner_main(stub_tgid: i32, exec_tid: i32, shared_ptr: *const RunnerShared) {
    // SAFETY: `shared_ptr` stays live until this thread exits and is joined.
    let shared = unsafe { &*shared_ptr };
    let attach_res = (|| -> Result<(), PlatformError> {
        // SAFETY: `exec_tid` is a stopped thread inside `stub_tgid` detached with `SIGSTOP`.
        unsafe { sys::ptrace(sys::PTRACE_ATTACH, exec_tid, 0, 0) }.map_err(errno_to_platform)?;
        let (_, status) =
            sys::wait4(exec_tid, sys::__WALL | sys::WUNTRACED).map_err(errno_to_platform)?;
        if !sys::wifstopped(status) || sys::wstopsig(status) != SIGSTOP {
            return Err(PlatformError::Backend(Errno::EIO.raw()));
        }
        // Do NOT set `PTRACE_O_EXITKILL` on sibling threads; the leader `stub_pid`
        // already carries `PTRACE_O_EXITKILL` + `PR_SET_PDEATHSIG(SIGKILL)`.
        unsafe {
            sys::ptrace(
                sys::PTRACE_SETOPTIONS,
                exec_tid,
                0,
                sys::PTRACE_O_TRACESYSGOOD,
            )
        }
        .map_err(errno_to_platform)?;
        Ok(())
    })();

    // SAFETY: Caller is blocked in `spawn` waiting for `RUNNER_SEQ_READY`.
    unsafe { *shared.init_res.get() = attach_res };
    publish_seq(&shared.state, RUNNER_SEQ_READY);
    if attach_res.is_err() {
        return;
    }

    coschedule_tracer_and_tracee(exec_tid);
    let mut cur_seq = RUNNER_SEQ_READY;
    let mut cached_tpidr_el0: Option<u64> = None;
    let mut peer_backoff = LocalSpinBackoff::default();

    loop {
        let req_seq = next_seq(cur_seq);
        let spin = if peer_backoff.try_spin() {
            shared.peer_spin_ticks
        } else {
            0
        };
        let hit = wait_for_seq(&shared.state, req_seq, spin);
        if spin > 0 {
            if hit {
                peer_backoff.hit();
            } else {
                peer_backoff.miss();
            }
        }

        // SAFETY: Caller wrote `cmd` before publishing `req_seq` and remains blocked
        // until we publish `resp_seq` (or exits on `Shutdown`).
        let cmd = unsafe { *shared.cmd.get() };
        let resp = match cmd {
            RunnerCmd::Run {
                regs,
                fp_to_load,
                kick,
                workaround,
            } => {
                // SAFETY: Caller holds `&mut Regs`, optional `&FpState`, and `&VcpuKickState`
                // alive across this synchronous call.
                let regs_ref = unsafe { &mut *regs };
                let fp_opt = if fp_to_load.is_null() {
                    None
                } else {
                    Some(unsafe { &*fp_to_load })
                };
                let kick_ref = unsafe { &*kick };
                let res = run_guest_once(
                    stub_tgid,
                    exec_tid,
                    regs_ref,
                    fp_opt,
                    &mut cached_tpidr_el0,
                    kick_ref,
                    workaround,
                );
                RunnerResp::Run(res)
            }
            RunnerCmd::PullFp { out } => {
                // SAFETY: Caller holds `&mut FpState` alive across this synchronous call.
                let out_ref = unsafe { &mut *out };
                RunnerResp::Unit(get_fp_regs(exec_tid, out_ref))
            }
            RunnerCmd::Shutdown => {
                // Detach cleanly with `SIGSTOP` so no non-leader tracee blocks
                // `stub_pid` reaping when `CtrlHandle::shutdown` sends `SIGKILL`.
                if unsafe { sys::ptrace(sys::PTRACE_DETACH, exec_tid, 0, SIGSTOP as usize) }
                    .is_err()
                {
                    let _ = sys::wait4(exec_tid, sys::__WALL | sys::WNOHANG);
                }
                return;
            }
        };

        let resp_seq = next_seq(req_seq);
        // SAFETY: Caller is waiting for `resp_seq`.
        unsafe { *shared.resp.get() = resp };
        publish_seq(&shared.state, resp_seq);
        cur_seq = resp_seq;
    }
}

fn drain_pending_signal(exec_tid: i32, expected_sig: i32) -> Result<(), PlatformError> {
    loop {
        // SAFETY: `exec_tid` is stopped in ptrace-stop owned by this thread.
        unsafe { sys::ptrace(sys::PTRACE_SYSEMU, exec_tid, 0, 0) }.map_err(errno_to_platform)?;
        let (_, status) =
            sys::wait4(exec_tid, sys::__WALL | sys::WUNTRACED).map_err(errno_to_platform)?;
        if !sys::wifstopped(status) {
            return Err(PlatformError::Backend(Errno::ESRCH.raw()));
        }
        let sig = sys::wstopsig(status);
        if sig == expected_sig {
            return Ok(());
        }
        if sig == (SIGTRAP | SYSCALL_STOP_BIT) {
            return Err(PlatformError::Backend(Errno::EIO.raw()));
        }
        // Any other stop (e.g. sibling `SIGSTOP` group-stop or unrelated async signal):
        // suppress and keep looping until `expected_sig` is consumed so it cannot leak
        // into the next `Platform::run`.
    }
}

fn run_guest_once(
    stub_tgid: i32,
    exec_tid: i32,
    regs: &mut Regs,
    fp_to_load: Option<&FpState>,
    cached_tpidr_el0: &mut Option<u64>,
    kick: &VcpuKickState,
    workaround: SyscallWorkaroundMode,
) -> Result<Exit, PlatformError> {
    // Load guest general registers, optional FP/SIMD state (on vCPU switch or after
    // `set_fp_state`), and `tpidr_el0` (only when changed from the tracee's last value).
    if let Err(e) = set_pt_regs(exec_tid, &regs.pt) {
        *cached_tpidr_el0 = None;
        return Err(e);
    }
    if let Some(fp) = fp_to_load
        && let Err(e) = set_fp_regs(exec_tid, fp)
    {
        *cached_tpidr_el0 = None;
        return Err(e);
    }
    if *cached_tpidr_el0 != Some(regs.tpidr_el0) {
        if let Err(e) = set_tls_reg(exec_tid, regs.tpidr_el0) {
            *cached_tpidr_el0 = None;
            return Err(e);
        }
        *cached_tpidr_el0 = Some(regs.tpidr_el0);
    }

    // Arm kick tracking atomically. If a kick arrived before we enter
    // `PTRACE_SYSEMU`, consume it immediately without executing guest code.
    {
        let mut guard = kick.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.pending {
            guard.pending = false;
            kick.pending_fast.store(false, Ordering::Release);
            return Ok(Exit::Kicked);
        }
        guard.running = Some((stub_tgid, exec_tid));
        guard.sent_sig = false;
    }

    let (stop_sig, kicked_by_sig, extra_kick_pending) = loop {
        // SAFETY: `exec_tid` is stopped in ptrace-stop owned by this thread.
        if let Err(e) = unsafe { sys::ptrace(sys::PTRACE_SYSEMU, exec_tid, 0, 0) } {
            let mut guard = kick.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.running = None;
            guard.sent_sig = false;
            *cached_tpidr_el0 = None;
            return Err(errno_to_platform(e));
        }

        let (_, status) = match sys::wait4(exec_tid, sys::__WALL | sys::WUNTRACED) {
            Ok(v) => v,
            Err(e) => {
                let mut guard = kick.inner.lock().unwrap_or_else(|e| e.into_inner());
                guard.running = None;
                guard.sent_sig = false;
                *cached_tpidr_el0 = None;
                return Err(errno_to_platform(e));
            }
        };

        if !sys::wifstopped(status) {
            let mut guard = kick.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.running = None;
            guard.sent_sig = false;
            *cached_tpidr_el0 = None;
            return Err(PlatformError::Backend(Errno::ESRCH.raw()));
        }

        let sig = sys::wstopsig(status);
        if sig == SIGSTOP {
            // Group-stop initiated by sibling thread attach/detach; ignore and resume.
            continue;
        }

        if sig == SIG_KICK {
            let mut guard = kick.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.sent_sig {
                guard.running = None;
                guard.sent_sig = false;
                guard.pending = false;
                kick.pending_fast.store(false, Ordering::Release);
                break (sig, true, false);
            }
            // Stray `SIGCHLD` not sent by `kick()`; ignore and keep running.
            continue;
        }

        let mut guard = kick.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.running = None;
        let was_sent = core::mem::replace(&mut guard.sent_sig, false);
        break (sig, false, was_sent);
    };

    if kicked_by_sig {
        if let Err(e) = read_pt_and_tls(exec_tid, regs) {
            *cached_tpidr_el0 = None;
            return Err(e);
        }
        *cached_tpidr_el0 = Some(regs.tpidr_el0);
        return Ok(Exit::Kicked);
    }

    if stop_sig == (SIGTRAP | SYSCALL_STOP_BIT) {
        let read_res = match workaround {
            SyscallWorkaroundMode::UnconditionalClearSyscallno => (|| {
                // Clear `pt_regs->syscallno = -1` (`NO_SYSCALL`) BEFORE triggering
                // the `x7` signal-delivery-stop so Linux `do_signal()` never falsely
                // rewinds `pc` (even for `w8 < -1`) and never clobbers `x8 = 128`
                // on `-ERESTART_RESTARTBLOCK` (`-516`), without modifying `x8`.
                clear_arm_syscallno(exec_tid)?;
                let expected_sig = if extra_kick_pending {
                    SIG_KICK
                } else {
                    sys::tgkill(stub_tgid, exec_tid, SIG_X7_WORKAROUND)
                        .map_err(errno_to_platform)?;
                    SIG_X7_WORKAROUND
                };
                drain_pending_signal(exec_tid, expected_sig)?;
                read_pt_and_tls(exec_tid, regs)
            })(),
            SyscallWorkaroundMode::ConditionalClearSyscallno => (|| {
                // Benchmark comparison variant: inspect `x0`/`x8` at the syscall stop
                // and only clear `NT_ARM_SYSTEM_CALL = -1` when `do_signal()` would
                // trigger restart handling (`w8 != -1 && is_restart_errno(x0)`).
                let mut pre_pt = UserPtRegs::default();
                get_pt_regs(exec_tid, &mut pre_pt)?;
                if (pre_pt.x[8] as i32) != -1 && is_restart_errno(pre_pt.x[0]) {
                    clear_arm_syscallno(exec_tid)?;
                }
                let expected_sig = if extra_kick_pending {
                    SIG_KICK
                } else {
                    sys::tgkill(stub_tgid, exec_tid, SIG_X7_WORKAROUND)
                        .map_err(errno_to_platform)?;
                    SIG_X7_WORKAROUND
                };
                drain_pending_signal(exec_tid, expected_sig)?;
                read_pt_and_tls(exec_tid, regs)
            })(),
            SyscallWorkaroundMode::SkipForBench => (|| {
                read_pt_and_tls(exec_tid, regs)?;
                if extra_kick_pending {
                    drain_pending_signal(exec_tid, SIG_KICK)?;
                }
                Ok(())
            })(),
        };
        if let Err(e) = read_res {
            *cached_tpidr_el0 = None;
            return Err(e);
        }
        *cached_tpidr_el0 = Some(regs.tpidr_el0);
        regs.save_orig_x0();
        return Ok(Exit::Syscall);
    }

    // Synchronous fault or trap: read `siginfo_t` and registers BEFORE draining
    // any concurrent `SIG_KICK` so `siginfo` is not overwritten.
    let siginfo = match get_siginfo(exec_tid) {
        Ok(si) => si,
        Err(e) => {
            *cached_tpidr_el0 = None;
            return Err(e);
        }
    };
    if let Err(e) = read_pt_and_tls(exec_tid, regs) {
        *cached_tpidr_el0 = None;
        return Err(e);
    }
    *cached_tpidr_el0 = Some(regs.tpidr_el0);
    if extra_kick_pending && let Err(e) = drain_pending_signal(exec_tid, SIG_KICK) {
        *cached_tpidr_el0 = None;
        return Err(e);
    }

    Ok(classify_stop_signal(stop_sig, &siginfo))
}

pub(super) fn classify_stop_signal(stop_sig: i32, siginfo: &SigInfo) -> Exit {
    // Only address/protection faults (`SIGSEGV` + `SEGV_MAPERR`/`SEGV_ACCERR`) produce
    // `Exit::Fault`. Non-page-fault `SIGSEGV` (`SI_USER`, `SI_KERNEL`, MTE, etc.) and every
    // `SIGBUS` (`BUS_ADRERR` past the end of a device or a shrunk file, `BUS_ADRALN`
    // alignment faults, etc.) are reported as `Exit::Signal`, matching `ptrace/x86_64.rs`
    // and both systrap backends.
    if stop_sig == SIGSEGV && (siginfo.code == SEGV_MAPERR || siginfo.code == SEGV_ACCERR) {
        return Exit::Fault {
            addr: siginfo.addr(),
            access: Access::UNKNOWN,
        };
    }

    Exit::Signal(SignalInfo {
        signo: siginfo.signo,
        code: siginfo.code,
        addr: siginfo.addr(),
    })
}
