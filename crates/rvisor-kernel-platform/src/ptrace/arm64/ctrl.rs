//! Stub process lifecycle and raw kernel tracer control thread (`CtrlHandle`).
//!
//! Why a raw `clone(CLONE_VM | CLONE_THREAD | ...)` control thread instead of
//! `std::thread::spawn`?
//!
//! On glibc 2.35+, `pthread_create` registers a per-thread `rseq` (restartable
//! sequences) area inside glibc's TLS block. On Linux, `clone(CLONE_FILES |
//! SIGCHLD)` (without `CLONE_VM`) inherits `current->rseq` into the stub child.
//! When the stub later unmaps the inherited warden memory (including glibc's
//! TLS page), the kernel's `rseq_handle_notify_resume` faults trying to update
//! `rseq->cpu_id` in unmapped memory and kills/stops the stub with
//! `SIGSEGV (SI_KERNEL, addr = 0)`.
//!
//! Spawning the control thread via raw `clone(CLONE_VM | CLONE_THREAD | ...)`
//! causes Linux `rseq_fork()` to clear `ctrl_thread->rseq = NULL`. Every stub
//! spawned by `ctrl_thread` therefore inherits `rseq == NULL` automatically,
//! without needing `GLIBC_TUNABLES` or glibc-version-specific symbols.

use core::arch::asm;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Mutex;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::mm::{MAP_ANONYMOUS, MAP_PRIVATE, PROT_NONE, PROT_READ, PROT_WRITE};
use rvisor_kernel_abi::signal::{SIG_SETMASK, SIGCHLD, SIGKILL, SIGSTOP, SIGTRAP};
use rvisor_kernel_arch::arm64::{ARM64_LAYOUT, UserPtRegs};
use rvisor_kernel_core::PlatformError;

use crate::sys;

use super::runner::{get_pt_regs, set_pt_regs};
use super::stub::{StubPage, clear_stub_address_space, clone_to_stub};
use super::{
    LocalSpinBackoff, SIG_KICK, SIG_X7_WORKAROUND, SpinBackoff, coschedule_tracer_and_tracee,
    errno_to_platform, handoff_spin_ticks, next_seq, platform_err_to_errno, publish_seq,
    wait_for_seq,
};

const CTRL_GUARD_SIZE: usize = ARM64_LAYOUT.page_size as usize;
const CTRL_STACK_SIZE: usize = 64 * 1024;
const CTRL_MAP_SIZE: usize = CTRL_GUARD_SIZE + CTRL_STACK_SIZE;

const CTRL_STATE_INIT: u32 = 0;
const CTRL_SEQ_READY: u32 = 1;

#[derive(Copy, Clone)]
enum CtrlCmd {
    Map {
        addr: u64,
        len: u64,
        prot: usize,
        flags: usize,
        fd: i32,
        offset: u64,
    },
    Protect {
        addr: u64,
        len: u64,
        prot: usize,
    },
    Unmap {
        addr: u64,
        len: u64,
    },
    CloneExecThread,
    Shutdown,
}

#[derive(Copy, Clone)]
enum CtrlResp {
    Unit(Result<(), PlatformError>),
    Tid(Result<i32, PlatformError>),
}

struct CtrlShared {
    /// Cleared to `0` and futex-woken by Linux on thread exit (`CLONE_CHILD_CLEARTID`).
    ctid: AtomicU32,
    /// Monotonic 31-bit sequence number + `WAIT_BIT`, synchronized via `AcqRel` + futex.
    state: AtomicU32,
    spin_ticks: u64,
    stub: StubPage,
    init_res: UnsafeCell<Result<i32, PlatformError>>,
    cmd: UnsafeCell<CtrlCmd>,
    resp: UnsafeCell<CtrlResp>,
}

// SAFETY: Access to `init_res`, `cmd`, and `resp` is strictly sequenced by
// `AcqRel` sequence transitions on `state` and caller-side `call_lock`.
unsafe impl Sync for CtrlShared {}

/// Execute a single real Linux syscall inside a stopped stub thread using its
/// `svc #0; brk #0` instruction pair at `init_regs.pc`, retrying kernel restart codes.
pub(super) fn inject_syscall(
    tid: i32,
    init_regs: &UserPtRegs,
    nr: usize,
    args: [u64; 6],
) -> Result<usize, i32> {
    loop {
        let mut regs = *init_regs;
        regs.x[8] = nr as u64;
        regs.x[0] = args[0];
        regs.x[1] = args[1];
        regs.x[2] = args[2];
        regs.x[3] = args[3];
        regs.x[4] = args[4];
        regs.x[5] = args[5];

        set_pt_regs(tid, &regs).map_err(platform_err_to_errno)?;

        loop {
            // SAFETY: `tid` is stopped and traced by the current OS thread.
            unsafe { sys::ptrace(sys::PTRACE_CONT, tid, 0, 0) }?;
            let (_, status) = sys::wait4(tid, sys::__WALL | sys::WUNTRACED)?;
            if !sys::wifstopped(status) {
                return Err(Errno::ESRCH.raw());
            }
            let sig = sys::wstopsig(status);
            if sig == SIGTRAP {
                break;
            }
            // Ignore group-stop (`SIGSTOP`) or stray ignorable signals while injecting.
            if sig == SIGSTOP || sig == SIG_KICK || sig == SIG_X7_WORKAROUND {
                continue;
            }
            return Err(Errno::EIO.raw());
        }

        get_pt_regs(tid, &mut regs).map_err(platform_err_to_errno)?;
        match sys::decode_ret(regs.x[0] as isize) {
            Err(e)
                if e == Errno::ERESTARTSYS.raw()
                    || e == Errno::ERESTARTNOINTR.raw()
                    || e == Errno::ERESTARTNOHAND.raw() =>
            {
                continue;
            }
            other => return other,
        }
    }
}

/// Kill `stub_pid` and reap it synchronously until it is completely gone.
fn kill_and_reap_stub(stub_pid: i32) {
    let _ = sys::kill(stub_pid, SIGKILL);
    loop {
        match sys::wait4(stub_pid, sys::__WALL) {
            Ok((pid, status)) if pid == stub_pid => {
                if sys::wifexited(status) || sys::wifsignaled(status) {
                    break;
                }
                if sys::wifstopped(status) {
                    // Push SIGKILL through any pending stop.
                    let _ = unsafe { sys::ptrace(sys::PTRACE_CONT, stub_pid, 0, SIGKILL as usize) };
                    continue;
                }
            }
            Ok(_) => break,
            Err(e) if e == Errno::ECHILD.raw() => break,
            Err(_) => break,
        }
    }
}

/// Spawn a raw kernel thread via `SYS_CLONE` on `aarch64` (`CONFIG_CLONE_BACKWARDS`:
/// `x0=flags, x1=stack_top, x2=ptid, x3=tls, x4=ctid`).
///
/// The child immediately invokes `entry(arg)` on `stack_top` and MUST exit via
/// `SYS_EXIT` without ever returning.
///
/// # Safety
/// `stack_top` must be 16-byte aligned top of a valid writable stack mapping,
/// `ctid` must point to a valid aligned `AtomicU32` that outlives the thread,
/// and `entry` must never return or access thread-local storage.
#[inline(never)]
unsafe fn clone_raw_ctrl_thread(
    flags: usize,
    stack_top: usize,
    ctid: *mut u32,
    entry: extern "C" fn(*const CtrlShared) -> !,
    arg: *const CtrlShared,
) -> isize {
    let ret: isize;
    unsafe {
        asm!(
            "svc #0",
            "cbnz x0, 2f",
            // Child thread runs on `stack_top` with `current->rseq == NULL`.
            "mov x29, #0",
            "mov x30, #0",
            "mov x0, x10",
            "br x9",
            "2:",
            inlateout("x8") sys::SYS_CLONE => _,
            inlateout("x0") flags as isize => ret,
            in("x1") stack_top,
            in("x2") 0usize,
            in("x3") 0usize, // tls = 0 (with CLONE_SETTLS so ctrl_thread never aliases parent TLS)
            in("x4") ctid as usize,
            in("x9") entry as usize,
            in("x10") arg as usize,
            options(nostack),
        );
    }
    ret
}

pub(super) struct CtrlHandle {
    pub(super) stub_pid: i32,
    shared: *mut CtrlShared,
    stack_map_base: usize,
    /// Serializes concurrent callers issuing control commands and tracks the current odd seq.
    call_lock: Mutex<u32>,
    backoff: SpinBackoff,
    shut_down: AtomicBool,
}

// SAFETY: `CtrlHandle` exclusively owns `shared` and `stack_map_base` until `shutdown`
// waits for the kernel thread to exit (`ctid == 0`) and frees both. All calls
// into `shared` are serialized by `call_lock`.
unsafe impl Send for CtrlHandle {}
unsafe impl Sync for CtrlHandle {}

impl Drop for CtrlHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl CtrlHandle {
    pub(super) fn spawn(stub: StubPage) -> Result<Self, PlatformError> {
        // Reserve a `PROT_NONE` guard page directly below the 64 KiB control stack.
        // SAFETY: `addr == 0` allocates a fresh anonymous mapping.
        let stack_map_base = unsafe {
            sys::mmap(
                0,
                CTRL_MAP_SIZE,
                PROT_NONE as usize,
                (MAP_PRIVATE | MAP_ANONYMOUS) as usize,
                -1,
                0,
            )
        }
        .map_err(errno_to_platform)?;
        // SAFETY: `[stack_map_base + CTRL_GUARD_SIZE, stack_map_base + CTRL_MAP_SIZE)`
        // lies strictly inside the fresh anonymous mapping we just created.
        if let Err(e) = unsafe {
            sys::mprotect(
                stack_map_base + CTRL_GUARD_SIZE,
                CTRL_STACK_SIZE,
                (PROT_READ | PROT_WRITE) as usize,
            )
        } {
            let _ = unsafe { sys::munmap(stack_map_base, CTRL_MAP_SIZE) };
            return Err(errno_to_platform(e));
        }
        let stack_top = (stack_map_base + CTRL_MAP_SIZE) & !15usize;

        let shared_box = Box::new(CtrlShared {
            ctid: AtomicU32::new(1),
            state: AtomicU32::new(CTRL_STATE_INIT),
            spin_ticks: handoff_spin_ticks(),
            stub,
            init_res: UnsafeCell::new(Err(PlatformError::Backend(Errno::EIO.raw()))),
            cmd: UnsafeCell::new(CtrlCmd::Shutdown),
            resp: UnsafeCell::new(CtrlResp::Unit(Ok(()))),
        });
        let shared_ptr = Box::into_raw(shared_box);

        let flags = sys::CLONE_VM
            | sys::CLONE_FS
            | sys::CLONE_FILES
            | sys::CLONE_SIGHAND
            | sys::CLONE_THREAD
            | sys::CLONE_SETTLS
            | sys::CLONE_CHILD_SETTID
            | sys::CLONE_CHILD_CLEARTID;

        // Block all signals across `clone` so the raw control thread starts with
        // all signals masked from instruction 0 (preventing host signal handlers
        // from ever executing on a thread with `TPIDR_EL0 == 0`), then restore
        // the calling thread's original signal mask immediately afterward.
        let all_masked = !0u64;
        let mut old_mask = 0u64;
        if let Err(e) = sys::rt_sigprocmask(SIG_SETMASK, Some(&all_masked), Some(&mut old_mask)) {
            // SAFETY: Control thread was never cloned; safe to reclaim immediately.
            unsafe {
                let _ = sys::munmap(stack_map_base, CTRL_MAP_SIZE);
                drop(Box::from_raw(shared_ptr));
            }
            return Err(errno_to_platform(e));
        }

        // SAFETY: `stack_top` is 16-byte aligned top of `CTRL_STACK_SIZE` RW mapping;
        // `shared_ptr` stays valid until `ctid` drops to 0.
        let raw = unsafe {
            let ctid_ptr = (*shared_ptr).ctid.as_ptr();
            clone_raw_ctrl_thread(flags, stack_top, ctid_ptr, ctrl_thread_entry, shared_ptr)
        };

        let _ = sys::rt_sigprocmask(SIG_SETMASK, Some(&old_mask), None);

        if let Err(e) = sys::decode_ret(raw) {
            // SAFETY: Thread was never created; safe to reclaim immediately.
            unsafe {
                let _ = sys::munmap(stack_map_base, CTRL_MAP_SIZE);
                drop(Box::from_raw(shared_ptr));
            }
            return Err(errno_to_platform(e));
        }

        // Wait for `ctrl_thread_entry` to complete `start_stub_leader`.
        // SAFETY: `shared_ptr` is live and valid.
        let shared = unsafe { &*shared_ptr };
        let _ = wait_for_seq(&shared.state, CTRL_SEQ_READY, 0);

        // SAFETY: `ctrl_thread_entry` wrote `init_res` before publishing `CTRL_SEQ_READY`.
        let init_res = unsafe { *shared.init_res.get() };
        match init_res {
            Ok(stub_pid) => Ok(Self {
                stub_pid,
                shared: shared_ptr,
                stack_map_base,
                call_lock: Mutex::new(CTRL_SEQ_READY),
                backoff: SpinBackoff::default(),
                shut_down: AtomicBool::new(false),
            }),
            Err(err) => {
                // Thread exits immediately on startup failure; wait for `CLONE_CHILD_CLEARTID`.
                wait_ctrl_thread_exit(shared);
                // SAFETY: Kernel cleared `ctid == 0`; thread is completely gone.
                unsafe {
                    let _ = sys::munmap(stack_map_base, CTRL_MAP_SIZE);
                    drop(Box::from_raw(shared_ptr));
                }
                Err(err)
            }
        }
    }

    fn call(&self, cmd: CtrlCmd) -> CtrlResp {
        let mut cur_seq = self.call_lock.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: `self.shared` remains live until `shutdown()` (called in `Drop`).
        let shared = unsafe { &*self.shared };
        let req_seq = next_seq(*cur_seq);
        let resp_seq = next_seq(req_seq);
        // SAFETY: `call_lock` guarantees exclusive caller access while peer is idle at `*cur_seq`.
        unsafe { *shared.cmd.get() = cmd };
        publish_seq(&shared.state, req_seq);

        let spin_ticks = if self.backoff.try_spin() {
            shared.spin_ticks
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

        // SAFETY: Thread wrote `resp` before publishing `resp_seq`.
        let resp = unsafe { *shared.resp.get() };
        *cur_seq = resp_seq;
        resp
    }

    pub(super) fn map(
        &self,
        addr: u64,
        len: u64,
        prot: usize,
        flags: usize,
        fd: i32,
        offset: u64,
    ) -> Result<(), PlatformError> {
        match self.call(CtrlCmd::Map {
            addr,
            len,
            prot,
            flags,
            fd,
            offset,
        }) {
            CtrlResp::Unit(r) => r,
            CtrlResp::Tid(_) => unreachable!(),
        }
    }

    pub(super) fn protect(&self, addr: u64, len: u64, prot: usize) -> Result<(), PlatformError> {
        match self.call(CtrlCmd::Protect { addr, len, prot }) {
            CtrlResp::Unit(r) => r,
            CtrlResp::Tid(_) => unreachable!(),
        }
    }

    pub(super) fn unmap(&self, addr: u64, len: u64) -> Result<(), PlatformError> {
        match self.call(CtrlCmd::Unmap { addr, len }) {
            CtrlResp::Unit(r) => r,
            CtrlResp::Tid(_) => unreachable!(),
        }
    }

    pub(super) fn clone_exec_thread(&self) -> Result<i32, PlatformError> {
        match self.call(CtrlCmd::CloneExecThread) {
            CtrlResp::Tid(r) => r,
            CtrlResp::Unit(_) => unreachable!(),
        }
    }

    pub(super) fn shutdown(&self) {
        if self.shut_down.swap(true, Ordering::AcqRel) {
            return;
        }
        let mut cur_seq = self.call_lock.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: `self.shared` is live until we finish waiting for `ctid == 0`.
        let shared = unsafe { &*self.shared };
        let req_seq = next_seq(*cur_seq);
        unsafe { *shared.cmd.get() = CtrlCmd::Shutdown };
        publish_seq(&shared.state, req_seq);
        *cur_seq = req_seq;

        wait_ctrl_thread_exit(shared);

        // SAFETY: `ctrl_thread_entry` has exited in the kernel (`ctid == 0`), so
        // neither `stack_map_base` nor `self.shared` can be referenced again.
        unsafe {
            let _ = sys::munmap(self.stack_map_base, CTRL_MAP_SIZE);
            drop(Box::from_raw(self.shared));
        }
    }
}

fn wait_ctrl_thread_exit(shared: &CtrlShared) {
    loop {
        let cur = shared.ctid.load(Ordering::Acquire);
        if cur == 0 {
            break;
        }
        // Must use non-private `FUTEX_WAIT` because Linux's `mm_release` wakes
        // `clear_child_tid` on the shared futex hash bucket.
        sys::futex_wait(&shared.ctid, cur);
    }
}

/// Entry point of the raw kernel control thread.
///
/// Touches ZERO thread-local storage, ZERO heap allocations, and ZERO libc/std
/// synchronization primitives; exits exclusively via raw `SYS_EXIT(0)`.
extern "C" fn ctrl_thread_entry(shared_ptr: *const CtrlShared) -> ! {
    // SAFETY: `shared_ptr` remains valid until this thread exits via `SYS_EXIT`.
    let shared = unsafe { &*shared_ptr };
    let stub = shared.stub;

    let (stub_pid, init_regs) = match start_stub_leader(stub) {
        Ok(pair) => {
            unsafe { *shared.init_res.get() = Ok(pair.0) };
            publish_seq(&shared.state, CTRL_SEQ_READY);
            pair
        }
        Err(err) => {
            unsafe { *shared.init_res.get() = Err(err) };
            publish_seq(&shared.state, CTRL_SEQ_READY);
            raw_thread_exit();
        }
    };

    coschedule_tracer_and_tracee(stub_pid);
    let mut cur_seq = CTRL_SEQ_READY;
    let mut peer_backoff = LocalSpinBackoff::default();
    loop {
        let req_seq = next_seq(cur_seq);
        let spin = if peer_backoff.try_spin() {
            shared.spin_ticks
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

        // SAFETY: Caller wrote `cmd` before publishing `req_seq`.
        let cmd = unsafe { *shared.cmd.get() };
        let resp = match cmd {
            CtrlCmd::Map {
                addr,
                len,
                prot,
                flags,
                fd,
                offset,
            } => {
                let res = inject_syscall(
                    stub_pid,
                    &init_regs,
                    sys::SYS_MMAP,
                    [
                        addr,
                        len,
                        prot as u64,
                        flags as u64,
                        fd as i64 as u64,
                        offset,
                    ],
                )
                .map_err(errno_to_platform)
                .and_then(|mapped| {
                    if mapped as u64 == addr {
                        Ok(())
                    } else {
                        Err(PlatformError::InvalidAddress)
                    }
                });
                CtrlResp::Unit(res)
            }
            CtrlCmd::Protect { addr, len, prot } => {
                let res = inject_syscall(
                    stub_pid,
                    &init_regs,
                    sys::SYS_MPROTECT,
                    [addr, len, prot as u64, 0, 0, 0],
                )
                .map(|_| ())
                .map_err(errno_to_platform);
                CtrlResp::Unit(res)
            }
            CtrlCmd::Unmap { addr, len } => {
                let res = inject_syscall(
                    stub_pid,
                    &init_regs,
                    sys::SYS_MUNMAP,
                    [addr, len, 0, 0, 0, 0],
                )
                .map(|_| ())
                .map_err(errno_to_platform);
                CtrlResp::Unit(res)
            }
            CtrlCmd::CloneExecThread => {
                let res = clone_exec_thread_in_stub(stub_pid, &init_regs, stub);
                CtrlResp::Tid(res)
            }
            CtrlCmd::Shutdown => break,
        };

        // SAFETY: Caller is waiting for `resp_seq`.
        let resp_seq = next_seq(req_seq);
        unsafe { *shared.resp.get() = resp };
        publish_seq(&shared.state, resp_seq);
        cur_seq = resp_seq;
    }

    kill_and_reap_stub(stub_pid);
    raw_thread_exit();
}

#[inline(never)]
fn raw_thread_exit() -> ! {
    // SAFETY: Terminates only the current kernel thread (`SYS_EXIT`, NOT `SYS_EXIT_GROUP`),
    // triggering `CLONE_CHILD_CLEARTID` to clear `ctid = 0` and futex-wake the waiter.
    unsafe {
        let _ = sys::syscall1(sys::SYS_EXIT, 0);
    }
    loop {
        core::hint::spin_loop();
    }
}

fn start_stub_leader(stub: StubPage) -> Result<(i32, UserPtRegs), PlatformError> {
    let ppid = sys::getpid() as usize;
    // Pass `SIGCHLD` (NEVER `SIGKILL`!) as the clone exit signal so killing a
    // stub can never kill the warden or test harness.
    let flags = sys::CLONE_FILES | (SIGCHLD as usize);

    // SAFETY: `stub.start` points to our RX stub machine code inside `stub_reserved`.
    let raw = unsafe { clone_to_stub(flags, stub.start, ppid) };
    let stub_pid = sys::decode_ret(raw).map_err(errno_to_platform)? as i32;

    let mut already_reaped = false;
    let setup_res = (|| -> Result<UserPtRegs, i32> {
        // 1. Wait for the child's self-sent `SIGSTOP`.
        let (_, status) = sys::wait4(stub_pid, sys::__WALL | sys::WUNTRACED)?;
        if !sys::wifstopped(status) {
            if sys::wifexited(status) || sys::wifsignaled(status) {
                already_reaped = true;
            }
            return Err(Errno::EIO.raw());
        }
        if sys::wstopsig(status) != SIGSTOP {
            return Err(Errno::EIO.raw());
        }

        // 2. Attach with `PTRACE_ATTACH` and wait for the attach `SIGSTOP`.
        // SAFETY: `stub_pid` is our stopped child process.
        unsafe { sys::ptrace(sys::PTRACE_ATTACH, stub_pid, 0, 0) }?;
        let (_, status) = sys::wait4(stub_pid, sys::__WALL | sys::WUNTRACED)?;
        if !sys::wifstopped(status) {
            if sys::wifexited(status) || sys::wifsignaled(status) {
                already_reaped = true;
            }
            return Err(Errno::EIO.raw());
        }
        if sys::wstopsig(status) != SIGSTOP {
            return Err(Errno::EIO.raw());
        }

        // 3. Enable `PTRACE_O_TRACESYSGOOD | PTRACE_O_EXITKILL` on the stub leader.
        // SAFETY: `stub_pid` is attached and stopped in ptrace-stop.
        unsafe {
            sys::ptrace(
                sys::PTRACE_SETOPTIONS,
                stub_pid,
                0,
                sys::PTRACE_O_TRACESYSGOOD | sys::PTRACE_O_EXITKILL,
            )
        }?;

        // 4. Snapshot initial registers and point `pc` at the reusable `svc #0`.
        let mut init_regs = UserPtRegs::default();
        get_pt_regs(stub_pid, &mut init_regs).map_err(platform_err_to_errno)?;
        init_regs.pc = stub.syscall_pc as u64;

        // 5. Unmap all non-stub mappings so `[0, ARM64_LAYOUT.guest_max_addr)` is 100% empty.
        clear_stub_address_space(stub_pid, &init_regs, stub)?;

        Ok(init_regs)
    })();

    match setup_res {
        Ok(init_regs) => Ok((stub_pid, init_regs)),
        Err(e) => {
            if !already_reaped {
                kill_and_reap_stub(stub_pid);
            }
            Err(errno_to_platform(e))
        }
    }
}

fn clone_exec_thread_in_stub(
    stub_pid: i32,
    init_regs: &UserPtRegs,
    stub: StubPage,
) -> Result<i32, PlatformError> {
    let flags = sys::CLONE_VM
        | sys::CLONE_FS
        | sys::CLONE_FILES
        | sys::CLONE_SIGHAND
        | sys::CLONE_THREAD
        | sys::CLONE_PTRACE;
    // Non-zero 16-byte-aligned dummy stack pointer inside `stub_reserved`;
    // the cloned thread stops immediately at `SIGSTOP` before executing any insn.
    let dummy_sp = stub.end() as u64;

    let new_tid = inject_syscall(
        stub_pid,
        init_regs,
        sys::SYS_CLONE,
        [flags as u64, dummy_sp, 0, 0, 0, 0],
    )
    .map_err(errno_to_platform)? as i32;

    // Wait for the `CLONE_PTRACE` initial `SIGSTOP` on `new_tid`.
    let (_, status) =
        sys::wait4(new_tid, sys::__WALL | sys::WUNTRACED).map_err(errno_to_platform)?;
    if !sys::wifstopped(status) || sys::wstopsig(status) != SIGSTOP {
        return Err(PlatformError::Backend(Errno::EIO.raw()));
    }

    // Detach while delivering `SIGSTOP` so `new_tid` stays safely in group-stop
    // until an `ExecRunner` OS thread calls `PTRACE_ATTACH`.
    // SAFETY: `new_tid` is stopped in ptrace-stop owned by this thread.
    unsafe { sys::ptrace(sys::PTRACE_DETACH, new_tid, 0, SIGSTOP as usize) }
        .map_err(errno_to_platform)?;

    Ok(new_tid)
}
