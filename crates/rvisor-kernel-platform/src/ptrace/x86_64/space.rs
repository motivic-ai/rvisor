//! Per-address-space isolated stub process and vCPU thread management.

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::sync::{Arc, Mutex, RwLock};

use rvisor_kernel_abi::signal::{SIGKILL, SIGTRAP, SIGUSR1};
use rvisor_kernel_core::{PlatformError, SpaceId};

use crate::sys::{
    self, __WALL as WALL, MSG_NOSIGNAL, PTRACE_CONT, PTRACE_O_EXITKILL, PTRACE_O_TRACESYSGOOD,
    PTRACE_SEIZE, errno_to_platform_error,
};

use super::affinity::{TracerCpuPin, pin_tid_to_cpu};
use super::spawner::{PooledStub, spawn_raw_stub};
use super::stub_asm::StubTemplate;
use super::{
    ECHILD, EINTR, EIO, ESRCH, OP_SPAWN_VCPU, StubReq, create_socketpair, kill_and_reap_tid,
    ptrace_event, recv_stub_resp, send_stub_req,
};

const SYS_SENDTO: usize = 44;

/// One isolated stub process backing a guest [`SpaceId`].
pub(super) struct Space {
    pub(super) id: SpaceId,
    pub(super) tgid: i32,
    pub(super) template: StubTemplate,
    pub(super) alive: AtomicBool,
    /// Set to `true` under `reap_lock.write()` only AFTER every registered
    /// `vcpu_tid` and `tgid` have been reaped.
    pub(super) reaped: AtomicBool,
    /// CPU to which the stub MM control thread (`tgid`) has been pinned once,
    /// or `u32::MAX` if not yet pinned.
    mm_pinned_cpu: AtomicU32,
    /// Serializes RPCs over the control socketpair.
    ctrl: Mutex<Option<OwnedFd>>,
    /// All live traced vCPU thread IDs inside this stub process.
    vcpu_tids: Mutex<Vec<i32>>,
    /// Held for read around cross-thread `tgkill` in `kick()`, `PTRACE_SEIZE`,
    /// and tracer-side vCPU reaping, and for write during `destroy()` before
    /// reaping `vcpu_tids` and `tgid`, preventing both PID-reuse races and
    /// tracer threads exiting (`exit_ptrace`) while `destroy()` waits on them.
    pub(super) reap_lock: RwLock<()>,
}

impl Space {
    pub(super) fn from_pooled(id: SpaceId, template: StubTemplate, stub: PooledStub) -> Arc<Self> {
        let (tgid, parent_sock) = stub.into_parts();
        Arc::new(Self {
            id,
            tgid,
            template,
            alive: AtomicBool::new(true),
            reaped: AtomicBool::new(false),
            mm_pinned_cpu: AtomicU32::new(u32::MAX),
            ctrl: Mutex::new(Some(parent_sock)),
            vcpu_tids: Mutex::new(Vec::new()),
            reap_lock: RwLock::new(()),
        })
    }

    pub(super) fn spawn(id: SpaceId, template: StubTemplate) -> Result<Arc<Self>, PlatformError> {
        Ok(Self::from_pooled(id, template, spawn_raw_stub(template)?))
    }

    pub(super) fn rpc(&self, req: &StubReq, fd: Option<RawFd>) -> Result<i64, PlatformError> {
        if !self.alive.load(Ordering::Acquire) {
            return Err(PlatformError::InvalidArgument);
        }
        let guard = self
            .ctrl
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(ref sock) = *guard else {
            return Err(PlatformError::InvalidArgument);
        };
        send_stub_req(sock.as_raw_fd(), req, fd).map_err(errno_to_platform_error)?;
        let resp = recv_stub_resp(sock.as_raw_fd()).map_err(errno_to_platform_error)?;
        Ok(resp.result)
    }

    /// Spawn a new vCPU execution thread inside this stub process, seize it
    /// from the calling OS thread (`PTRACE_SEIZE`), optionally co-pin the new
    /// vCPU thread and (once) the stub MM thread to `pin_cpu`, wake it cleanly
    /// out of its bootstrap `read()`, and wait until it traps at `int3` in
    /// userspace.
    pub(super) fn spawn_vcpu_thread(&self, pin_cpu: Option<u32>) -> Result<i32, PlatformError> {
        let (wake_rfd, wake_wfd) = create_socketpair().map_err(errno_to_platform_error)?;

        let req = StubReq {
            op: OP_SPAWN_VCPU,
            ..StubReq::default()
        };
        let res = self.rpc(&req, Some(wake_rfd.as_raw_fd()))?;
        // Parent no longer needs the read end; the stub owns its received copy.
        drop(wake_rfd);

        if res < 0 {
            return Err(errno_to_platform_error((-res) as i32));
        }
        let vcpu_tid = i32::try_from(res).map_err(|_| PlatformError::Backend(EIO))?;

        // Hold `reap_lock.read()` across the `alive` check, `PTRACE_SEIZE`,
        // one-time affinity co-pinning, and `vcpu_tids.push(vcpu_tid)` (matching
        // `destroy()`'s `reap_lock` -> `vcpu_tids` lock order). This prevents
        // both PID-reuse races and `destroy()` draining `vcpu_tids` before
        // seeing a newly seized thread.
        {
            let _reap_read = self
                .reap_lock
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !self.alive.load(Ordering::Acquire) {
                drop(wake_wfd);
                return Err(PlatformError::InvalidArgument);
            }
            // Attach via PTRACE_SEIZE (no SIGSTOP group-stop!) from the calling OS thread.
            // SAFETY: `vcpu_tid` is a live thread inside our stub process (guarded by
            // `reap_lock` and `self.alive == true`).
            if let Err(err) = unsafe {
                sys::ptrace(
                    PTRACE_SEIZE,
                    vcpu_tid,
                    0,
                    PTRACE_O_TRACESYSGOOD | PTRACE_O_EXITKILL,
                )
            } {
                // Dropping `wake_wfd` without sending causes the stub thread's
                // `read()` to observe EOF and exit cleanly via `SYS_exit(0)`.
                drop(wake_wfd);
                return Err(errno_to_platform_error(err));
            }

            if let Some(cpu) = pin_cpu {
                let _ = pin_tid_to_cpu(vcpu_tid, cpu);
                if self
                    .mm_pinned_cpu
                    .compare_exchange(u32::MAX, cpu, Ordering::AcqRel, Ordering::Relaxed)
                    .is_ok()
                {
                    let _ = pin_tid_to_cpu(self.tgid, cpu);
                }
            }

            let mut tids = self
                .vcpu_tids
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            tids.push(vcpu_tid);
        }

        // Send 1 wake byte with `MSG_NOSIGNAL` (never raising `SIGPIPE` even if
        // `SIGPIPE = SIG_DFL`) so the thread finishes `read()`, closes `wake_fd`,
        // and executes `int3` cleanly in userspace.
        let wake_byte = 1u8;
        let write_res = loop {
            // SAFETY: `wake_wfd` is a valid connected AF_UNIX socket and `wake_byte` is 1 byte.
            let rc = sys::decode_ret(unsafe {
                sys::syscall6(
                    SYS_SENDTO,
                    wake_wfd.as_raw_fd() as usize,
                    core::ptr::from_ref(&wake_byte) as usize,
                    1,
                    MSG_NOSIGNAL,
                    0,
                    0,
                )
            });
            match rc {
                Ok(1) => break Ok(()),
                Ok(_) => break Err(EIO),
                Err(EINTR) => continue,
                Err(e) => break Err(e),
            }
        };
        drop(wake_wfd);
        if let Err(err) = write_res {
            // Closing `wake_wfd` wakes the child's `read()` with EOF -> `SYS_exit(0)`,
            // or concurrent `Space::destroy()` sent `SIGKILL`. Reap cleanly (or defer
            // to `destroy()` if `!alive`) so no unreaped ptraced zombie can deadlock `tgid`.
            self.reap_exiting_vcpu_tid(vcpu_tid);
            return Err(errno_to_platform_error(err));
        }

        // Wait for the clean userspace `int3` (`SIGTRAP`, ptrace_event == 0).
        loop {
            match sys::wait4(vcpu_tid, WALL) {
                Ok((_, status)) => {
                    if sys::wifstopped(status) {
                        let sig = sys::wstopsig(status);
                        let ev = ptrace_event(status);
                        if sig == SIGTRAP && ev == 0 {
                            return Ok(vcpu_tid);
                        }
                        // Suppress any stray startup signal and continue to `int3`.
                        // SAFETY: `vcpu_tid` is stopped and seized by this thread.
                        if let Err(err) = unsafe { sys::ptrace(PTRACE_CONT, vcpu_tid, 0, 0) } {
                            if err == ESRCH {
                                self.reap_exiting_vcpu_tid(vcpu_tid);
                            }
                            return Err(errno_to_platform_error(err));
                        }
                    } else {
                        // Thread terminated and was just reaped by this `wait4`.
                        self.remove_vcpu_tid(vcpu_tid);
                        return Err(PlatformError::Backend(ESRCH));
                    }
                }
                Err(err) => {
                    if err == ECHILD {
                        self.remove_vcpu_tid(vcpu_tid);
                    }
                    return Err(errno_to_platform_error(err));
                }
            }
        }
    }

    /// Reap an already-exiting traced vCPU thread while holding `reap_lock.read()`,
    /// removing `tid` from `vcpu_tids` ONLY once confirmed reaped (`wifexited`,
    /// `wifsignaled`, or `ECHILD`).
    ///
    /// If `self.reaped` is already `true`, `Space::destroy()` has already finished
    /// reaping every `vcpu_tid` and `tgid`, so we return immediately without
    /// touching a possibly recycled TID. If `!self.alive` while `!self.reaped`,
    /// `Space::destroy()` has sent `SIGKILL` and is waiting on `reap_lock.write()`:
    /// reap our own tracee here BEFORE releasing `reap_lock.read()` so our OS
    /// thread never exits into `exit_ptrace()` while `Space::destroy()` waits on `tid`.
    fn reap_exiting_vcpu_tid(&self, tid: i32) {
        let _reap_read = self
            .reap_lock
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.reaped.load(Ordering::Acquire) {
            return;
        }
        if !self.alive.load(Ordering::Acquire) {
            kill_and_reap_tid(self.tgid, tid);
            self.remove_vcpu_tid(tid);
            return;
        }
        self.reap_exiting_vcpu_tid_locked(tid);
    }

    /// Reap an already-exiting traced vCPU thread with `self.reap_lock.read()` held.
    pub(super) fn reap_exiting_vcpu_tid_locked(&self, tid: i32) {
        let mut reaped = false;
        loop {
            match sys::wait4(tid, WALL) {
                Ok((_, status)) => {
                    if sys::wifexited(status) || sys::wifsignaled(status) {
                        reaped = true;
                        break;
                    }
                    if sys::wifstopped(status) {
                        // Suppress any racing signal (e.g. kick SIGUSR1) and continue to exit.
                        // If `PTRACE_CONT` fails with `ESRCH`, a concurrent `SIGKILL` killed
                        // `tid`: keep looping on `wait4` until confirmed reaped!
                        // SAFETY: `tid` is our seized vCPU thread stopped in ptrace-stop.
                        if let Err(err) = unsafe { sys::ptrace(PTRACE_CONT, tid, 0, 0) }
                            && err != ESRCH
                        {
                            break;
                        }
                    }
                }
                Err(ECHILD) => {
                    reaped = true;
                    break;
                }
                Err(_) => break,
            }
        }
        if reaped {
            self.remove_vcpu_tid(tid);
        }
    }

    pub(super) fn remove_vcpu_tid(&self, tid: i32) {
        let mut tids = self
            .vcpu_tids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(pos) = tids.iter().position(|&t| t == tid) {
            tids.swap_remove(pos);
        }
    }

    /// Terminate the stub process (`SIGKILL`), reap every traced vCPU thread,
    /// and reap the thread-group leader so zero zombies remain.
    pub(super) fn destroy(&self) {
        if !self.alive.swap(false, Ordering::AcqRel) {
            return;
        }
        // Kill the entire stub process immediately BEFORE acquiring `self.ctrl.lock()`,
        // so any concurrent thread blocked in `Space::rpc()` -> `recv_stub_resp()`
        // wakes immediately with EOF rather than blocking `destroy()`.
        let _ = sys::kill(self.tgid, SIGKILL);

        // Close the control socket.
        {
            let mut ctrl = self
                .ctrl
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *ctrl = None;
        }

        // Wait for any concurrent `kick()` `tgkill`, `spawn_vcpu_thread()` seize/register,
        // or `exit_and_reap_vcpu_thread()` reap to finish before draining `vcpu_tids`
        // and reaping `self.tgid` (Linux will not recycle `self.tgid` until `wait4` reaps it).
        let _reap_guard = self
            .reap_lock
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let tids = {
            let mut guard = self
                .vcpu_tids
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            core::mem::take(&mut *guard)
        };
        for tid in tids {
            kill_and_reap_tid(self.tgid, tid);
        }
        kill_and_reap_tid(self.tgid, self.tgid);
        self.reaped.store(true, Ordering::Release);
    }
}

impl Drop for Space {
    fn drop(&mut self) {
        self.destroy();
    }
}

// ---- vCPU state & lock-free kick latch ----

pub(super) struct KickState {
    /// Latched kick request not yet consumed by `run()`.
    pub(super) pending: AtomicBool,
    /// Packed `(stub_tgid << 32) | vcpu_tid` while `run()` is actively waiting
    /// on guest execution, or `0` otherwise.
    pub(super) running_target: AtomicU64,
    /// Active space for `reap_lock` synchronization during cross-thread `tgkill`.
    active_space: RwLock<Option<Arc<Space>>>,
}

impl KickState {
    pub(super) fn new() -> Self {
        Self {
            pending: AtomicBool::new(false),
            running_target: AtomicU64::new(0),
            active_space: RwLock::new(None),
        }
    }

    pub(super) fn set_active_space(&self, space: Option<Arc<Space>>) {
        let mut guard = self
            .active_space
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = space;
    }

    pub(super) fn kick(&self) {
        self.pending.store(true, Ordering::SeqCst);
        let target = self.running_target.load(Ordering::SeqCst);
        if target == 0 {
            return;
        }
        let tgid = (target >> 32) as i32;
        let tid = (target & 0xffff_ffff) as i32;
        let space_opt = {
            let guard = self
                .active_space
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.clone()
        };
        if let Some(space) = space_opt {
            let _reap_read = space
                .reap_lock
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if space.alive.load(Ordering::Acquire) && space.tgid == tgid {
                let _ = sys::tgkill(tgid, tid, SIGUSR1);
            }
        }
    }
}

pub(super) struct AttachedThread {
    pub(super) space: Arc<Space>,
    pub(super) tid: i32,
}

pub(super) struct VcpuInner {
    pub(super) attached: Option<AttachedThread>,
    /// Lazy, restore-on-drop CPU pin for this vCPU's owning tracer thread.
    pub(super) tracer_pin: Option<TracerCpuPin>,
    /// Cached FP image (`HostXsave::size` bytes) used before first attach or across
    /// address-space switches.
    pub(super) cached_fp: Vec<u8>,
    /// True if `cached_fp` must be loaded into the stub thread before the next run.
    pub(super) fp_pending_load: bool,
}

pub(super) struct Vcpu {
    pub(super) owner_tid: i32,
    pub(super) kick: Arc<KickState>,
    pub(super) inner: Mutex<VcpuInner>,
}
