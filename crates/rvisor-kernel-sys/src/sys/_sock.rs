//! Shared helpers for socket, FD, `openat`, `epoll`, and `poll` syscalls.
//!
//! Underscore-prefixed so `build.rs` does NOT register this file as a syscall.

use std::sync::Arc;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::fcntl::{
    AT_FDCWD, O_ACCMODE, O_APPEND, O_CLOEXEC, O_CREAT, O_EXCL, O_NOCTTY, O_NONBLOCK, O_PATH,
    O_TRUNC,
};
use rvisor_kernel_abi::signal::{SIGPIPE, SigInfo};
use rvisor_kernel_arch::ArchKind;
use rvisor_kernel_core::HostError;
use rvisor_kernel_core::kind::{FileDescription, FsContext, WaitEntry, WaitQueue};
use rvisor_kernel_fs::{
    EpollEvent, EpollWaitOutcome, FdTable, FileKind, OpenFlags, PATH_MAX, PathHandle, PinnedFile,
    PollEvents, PollFd, PollOutcome, S_ALLPERMS, SelectReady, Vfs,
};
use rvisor_kernel_net::abi::{PeerCredentials, SOL_SOCKET};
use rvisor_kernel_net::vfs_seam::NetSubsystem;
use rvisor_kernel_table::{Handle, RegisteredThread};
use rvisor_kernel_task::{ClockId, Deadline, TaskTables, WaitKind, WaitResult, WakeKind};

use crate::signal::restart_record_matches;
use crate::{RestartKind, SyscallCtx, SyscallOutcome};

// Linux arm64 (`include/uapi/asm-generic/unistd.h`) socket syscall numbers.
pub(crate) const ARM64_SYS_SOCKET: usize = 198;
pub(crate) const ARM64_SYS_SOCKETPAIR: usize = 199;
pub(crate) const ARM64_SYS_BIND: usize = 200;
pub(crate) const ARM64_SYS_LISTEN: usize = 201;
pub(crate) const ARM64_SYS_ACCEPT: usize = 202;
pub(crate) const ARM64_SYS_CONNECT: usize = 203;
pub(crate) const ARM64_SYS_GETSOCKNAME: usize = 204;
pub(crate) const ARM64_SYS_GETPEERNAME: usize = 205;
pub(crate) const ARM64_SYS_SENDTO: usize = 206;
pub(crate) const ARM64_SYS_RECVFROM: usize = 207;
pub(crate) const ARM64_SYS_SETSOCKOPT: usize = 208;
pub(crate) const ARM64_SYS_GETSOCKOPT: usize = 209;
pub(crate) const ARM64_SYS_SHUTDOWN: usize = 210;
pub(crate) const ARM64_SYS_SENDMSG: usize = 211;
pub(crate) const ARM64_SYS_RECVMSG: usize = 212;
pub(crate) const ARM64_SYS_ACCEPT4: usize = 242;
pub(crate) const ARM64_SYS_EPOLL_PWAIT2: usize = 441;

/// Linux `SOL_SOCKET` option number for `SO_TYPE`.
pub(crate) const SO_TYPE: i32 = 3;
/// Linux `SOL_SOCKET` option number for `SO_ERROR`.
pub(crate) const SO_ERROR: i32 = 4;
/// Linux `SOL_SOCKET` option number for `SO_RCVTIMEO`.
pub(crate) const SO_RCVTIMEO: i32 = 20;
/// Linux `SOL_SOCKET` option number for `SO_SNDTIMEO`.
pub(crate) const SO_SNDTIMEO: i32 = 21;
/// Linux `MSG_ERRQUEUE` (`0x2000`) flag for `recvmsg(2)` / `recvfrom(2)`.
/// Always non-blocking on Linux even when `MSG_DONTWAIT` is not set.
pub(crate) const MSG_ERRQUEUE: u32 = 0x2000;

/// Linux `UIO_MAXIOV` (`1024`).
pub(crate) const UIO_MAXIOV: usize = 1024;
/// Linux `MAX_RW_COUNT` (`0x7fff_f000`).
pub(crate) const MAX_RW_COUNT: usize = 0x7fff_f000;
/// Bounded per-call socket payload copy limit (4 MiB) to avoid unbounded kernel allocations.
pub(crate) const MAX_SOCK_IO: usize = 4 * 1024 * 1024;
/// Bounded per-call `setsockopt`/`getsockopt` buffer size (64 KiB).
pub(crate) const MAX_SOCKOPT_LEN: usize = 64 * 1024;
/// Bounded per-call `msg_control` buffer size (64 KiB).
pub(crate) const MAX_CMSG_LEN: usize = 64 * 1024;
/// Bounded per-call `epoll_wait`/`epoll_pwait` event batch.
pub(crate) const MAX_EPOLL_EVENTS: usize = 4096;
/// Bounded per-call `poll`/`ppoll` `nfds` cap.
pub(crate) const MAX_POLL_NFDS: usize = 65_536;

/// Size in bytes of Linux `struct pollfd` (`fd: i32, events: i16, revents: i16`).
const POLLFD_WIRE_LEN: usize = 8;

/// Convert a raw syscall register argument into a non-negative `u32` FD, or `EBADF`.
#[inline]
pub(crate) fn fd_from_arg(raw: u64) -> Result<u32, Errno> {
    let signed = raw as i32;
    u32::try_from(signed).map_err(|_| Errno::EBADF)
}

/// Convert a raw `socklen_t` syscall argument into a non-negative `u32`, or `EINVAL`.
#[inline]
pub(crate) fn socklen_from_arg(raw: u64) -> Result<u32, Errno> {
    let signed = raw as i32;
    u32::try_from(signed).map_err(|_| Errno::EINVAL)
}

/// Extract attached `(Vfs, FdTable)` from `ctx`, returning `ENOSYS` if absent.
#[inline]
pub(crate) fn require_vfs<'a>(ctx: &SyscallCtx<'a>) -> Result<(&'a Vfs, &'a FdTable), Errno> {
    match (ctx.vfs, ctx.fd_table) {
        (Some(vfs), Some(fd_table)) => Ok((vfs, fd_table)),
        _ => Err(Errno::ENOSYS),
    }
}

/// Extract attached `(Vfs, FdTable, NetSubsystem)` from `ctx`, returning `ENOSYS` if absent.
#[inline]
pub(crate) fn require_net<'a>(
    ctx: &SyscallCtx<'a>,
) -> Result<(&'a Vfs, &'a FdTable, &'a Arc<NetSubsystem>), Errno> {
    match (ctx.vfs, ctx.fd_table, ctx.net) {
        (Some(vfs), Some(fd_table), Some(net)) => Ok((vfs, fd_table, net)),
        _ => Err(Errno::ENOSYS),
    }
}

/// Derive Linux [`PeerCredentials`] for the calling task (`pid = tgid`, `uid = euid`, `gid = egid`).
#[inline]
pub(crate) fn caller_creds(ctx: &SyscallCtx<'_>) -> PeerCredentials {
    let pid = ctx
        .tasks
        .task_meta(ctx.thread, ctx.owner.handle())
        .map_or(0, |m| m.tgid as i32);
    let creds = ctx.tasks.task_credentials(ctx.owner);
    PeerCredentials::new(pid, creds.euid, creds.egid)
}

/// Check whether `fd` is currently installed in `fd_table`.
#[inline]
pub(crate) fn fd_exists(fd_table: &FdTable, fd: u32) -> bool {
    fd_table.get_fd_flags(fd).is_ok()
}

/// Check whether the open `FileDescription` referenced by `fd` has `O_NONBLOCK` set.
pub(crate) fn is_fd_nonblock(
    vfs: &Vfs,
    thread: &RegisteredThread,
    fd_table: &FdTable,
    fd: u32,
) -> Result<bool, Errno> {
    let pinned = fd_table.get_and_pin(thread, vfs.file_table(), fd)?;
    let flags = {
        let pin = thread.pin();
        vfs.file_table().status_flags(&pin, pinned.handle())
    };
    vfs.unpin_file(thread, pinned);
    Ok(flags.ok_or(Errno::EBADF)?.contains(OpenFlags::NONBLOCK))
}

#[inline]
fn host_err_to_errno(err: HostError) -> Errno {
    match err {
        HostError::OutOfMemory => Errno::ENOMEM,
        HostError::InvalidArgument => Errno::EINVAL,
        HostError::NotFound => Errno::ENOENT,
        HostError::Unsupported => Errno::ENOSYS,
        HostError::Io(raw) if raw > 0 => Errno(raw),
        HostError::Io(_) => Errno::EIO,
    }
}

/// Panic-safe RAII unpin guard for a pinned [`FileDescription`] across blocking waits.
struct PinnedFileGuard<'a> {
    vfs: &'a Vfs,
    file: Option<PinnedFile>,
}

impl<'a> PinnedFileGuard<'a> {
    fn new(vfs: &'a Vfs, file: PinnedFile) -> Self {
        Self {
            vfs,
            file: Some(file),
        }
    }

    #[inline]
    fn handle(&self) -> Handle<FileDescription> {
        self.file.as_ref().expect("pinned file active").handle()
    }

    fn unpin(mut self, thread: &RegisteredThread) {
        if let Some(pinned) = self.file.take() {
            self.vfs.unpin_file(thread, pinned);
        }
    }
}

impl Drop for PinnedFileGuard<'_> {
    fn drop(&mut self) {
        if let Some(pinned) = self.file.take() {
            let tmp = self.vfs.quiescence().register();
            self.vfs.unpin_file(&tmp, pinned);
        }
    }
}

/// Panic-safe RAII detach guard for attached [`WaitEntry`] rows across blocking waits.
struct WaitEntriesGuard<'a> {
    tasks: &'a TaskTables,
    entries: Vec<(Handle<WaitQueue>, Handle<WaitEntry>)>,
}

impl<'a> WaitEntriesGuard<'a> {
    fn new(tasks: &'a TaskTables) -> Self {
        Self {
            tasks,
            entries: Vec::new(),
        }
    }

    fn push(&mut self, queue: Handle<WaitQueue>, entry: Handle<WaitEntry>) {
        self.entries.push((queue, entry));
    }

    fn detach_all(mut self, thread: &RegisteredThread) {
        for (q, e) in self.entries.drain(..) {
            let _ = self.tasks.wait_table().detach(q, e, thread);
        }
    }
}

impl Drop for WaitEntriesGuard<'_> {
    fn drop(&mut self) {
        if !self.entries.is_empty() {
            let tmp = self.tasks.quiescence().register();
            for (q, e) in self.entries.drain(..) {
                let _ = self.tasks.wait_table().detach(q, e, &tmp);
            }
        }
    }
}

/// Queue a task-directed `SIGPIPE` on the calling task (POSIX `EPIPE` delivery).
#[inline]
pub(crate) fn queue_sigpipe(ctx: &SyscallCtx<'_>) {
    let _ =
        ctx.tasks
            .queue_task_signal(ctx.owner.handle(), SIGPIPE, SigInfo::default(), ctx.thread);
}

/// Return any armed absolute [`Deadline`] persisted in `RestartRecord` for the
/// current `(syscall_nr, post_svc_pc)` call site so transparent STW restarts
/// never reset relative timeouts.
#[inline]
pub(crate) fn resumed_restart_deadline(ctx: &SyscallCtx<'_>, current_pc: u64) -> Option<Deadline> {
    let rec = ctx.tasks.restart_record(ctx.owner);
    if restart_record_matches(rec, ctx.syscall_nr, current_pc) {
        rec.deadline()
    } else {
        None
    }
}

/// Clear `RestartRecord` only if it matches the current `(syscall_nr, post_svc_pc)`
/// call site, preserving any outer syscall's record (e.g. when called from a signal handler).
#[inline]
pub(crate) fn clear_matching_restart_record(ctx: &mut SyscallCtx<'_>, current_pc: u64) {
    let rec = ctx.tasks.restart_record_mut(ctx.owner);
    if restart_record_matches(rec, ctx.syscall_nr, current_pc) {
        rec.clear();
    }
}

/// Arm `RestartRecord` for a transparent stop-the-world pause, optionally persisting
/// an absolute `deadline` so resuming never resets a relative timeout.
#[inline]
pub(crate) fn arm_stw_deadline_restart(
    ctx: &mut SyscallCtx<'_>,
    current_pc: u64,
    deadline: Option<Deadline>,
) {
    let rec = ctx.tasks.restart_record_mut(ctx.owner);
    rec.clear();
    rec.arm(
        ctx.syscall_nr,
        rvisor_kernel_task::RestartKind::StopTheWorld,
        0,
    );
    rec.pinned_aux = current_pc;
    if let Some(dl) = deadline {
        rec.set_deadline(dl);
    }
    rec.set_bypass_seccomp(true);
}

/// Compute the wait-queue wake mask for `wanted_events`: always include
/// `ERR | HUP | NVAL`, and include `RDHUP` ONLY when waiting for readability (`IN`).
#[inline]
fn readiness_wake_mask(wanted_events: PollEvents) -> PollEvents {
    let mut mask = wanted_events | PollEvents::ERR | PollEvents::HUP | PollEvents::NVAL;
    if wanted_events.contains(PollEvents::IN) {
        mask |= PollEvents::RDHUP;
    }
    mask
}

/// Block interruptibly until `fd` reports any bit in `wanted_events` (or `ERR | HUP | NVAL`,
/// plus `RDHUP` ONLY when `wanted_events` includes `IN`).
///
/// Registers on the file's `WaitQueue`(s) (`FileOps::wait_queues`) and re-checks
/// `FileOps::poll_readiness` after `prepare_wait` so wakeups can never be lost.
/// If the file exposes no wait queues, returns `Err(SyscallOutcome::Error(Errno::EAGAIN))`
/// unconditionally rather than spinning.
///
/// - On `WaitResult::Woken` (or already ready): returns `Ok(())` so the caller proceeds.
/// - On `WaitResult::InterruptedBySignal`: returns `Err(SyscallOutcome::Restart(RestartKind::Sys))`.
/// - On `WaitResult::InterruptedByStop`: returns `Err(SyscallOutcome::Restart(RestartKind::StopTheWorld))`.
pub(crate) fn wait_for_fd_readiness(
    ctx: &mut SyscallCtx<'_>,
    fd: u32,
    wanted_events: PollEvents,
) -> Result<(), SyscallOutcome> {
    let (vfs, fd_table) = require_vfs(ctx).map_err(SyscallOutcome::Error)?;
    let pinned = fd_table
        .get_and_pin(ctx.thread, vfs.file_table(), fd)
        .map_err(SyscallOutcome::Error)?;
    let pinned_guard = PinnedFileGuard::new(vfs, pinned);
    let file_h = pinned_guard.handle();

    let queues =
        match vfs.with_pinned_file_ops(ctx.thread, file_h, |ops, fctx| Ok(ops.wait_queues(fctx))) {
            Ok(q) => q,
            Err(err) => {
                pinned_guard.unpin(ctx.thread);
                return Err(SyscallOutcome::Error(err));
            }
        };

    if queues.is_empty() {
        pinned_guard.unpin(ctx.thread);
        return Err(SyscallOutcome::Error(Errno::EAGAIN));
    }

    let ready_mask = readiness_wake_mask(wanted_events);
    let task = ctx.owner.handle();
    let mut entries_guard = WaitEntriesGuard::new(ctx.tasks);
    for q in queues {
        match ctx.tasks.wait_table().attach(
            q,
            WakeKind::Task { task },
            ready_mask.bits(),
            0,
            ctx.thread,
        ) {
            Ok(entry) => entries_guard.push(q, entry),
            Err(err) => {
                entries_guard.detach_all(ctx.thread);
                pinned_guard.unpin(ctx.thread);
                return Err(SyscallOutcome::Error(host_err_to_errno(err)));
            }
        }
    }

    let wait_outcome = loop {
        let ticket = ctx.tasks.prepare_wait(task);
        let ev = match vfs
            .with_pinned_file_ops(ctx.thread, file_h, |ops, fctx| Ok(ops.poll_readiness(fctx)))
        {
            Ok(ev) => ev,
            Err(err) => break Err(SyscallOutcome::Error(err)),
        };
        if !(ev & ready_mask).is_empty() {
            break Ok(());
        }

        match ctx.tasks.wait_with_ticket(
            ctx.owner,
            ctx.thread,
            ticket,
            WaitKind::Interruptible,
            None,
        ) {
            WaitResult::Woken => {
                // Re-check readiness on the next loop iteration (handles spurious wakeups).
                continue;
            }
            WaitResult::TimedOut => break Ok(()),
            WaitResult::InterruptedBySignal => {
                break Err(SyscallOutcome::Restart(RestartKind::Sys));
            }
            WaitResult::InterruptedByStop => {
                break Err(SyscallOutcome::Restart(RestartKind::StopTheWorld));
            }
        }
    };

    entries_guard.detach_all(ctx.thread);
    pinned_guard.unpin(ctx.thread);
    wait_outcome
}

/// Query `SO_RCVTIMEO` (for `PollEvents::IN`) or `SO_SNDTIMEO` (for `PollEvents::OUT`)
/// on socket `fd` and convert a non-zero `timeval` into a monotonic [`Deadline`].
///
/// Returns `None` if `fd` is not a socket, `ctx.net` is absent, or the configured
/// timeout is zero (`tv_sec == 0 && tv_usec == 0`, meaning infinite wait).
fn socket_timeout_deadline(
    ctx: &SyscallCtx<'_>,
    vfs: &Vfs,
    fd_table: &FdTable,
    fd: u32,
    wanted_events: PollEvents,
) -> Option<Deadline> {
    let net = ctx.net?;
    let optname = if wanted_events.contains(PollEvents::IN) {
        SO_RCVTIMEO
    } else if wanted_events.contains(PollEvents::OUT) {
        SO_SNDTIMEO
    } else {
        return None;
    };
    let mut tv_buf = [0u8; 16];
    let n = net
        .getsockopt(
            vfs,
            ctx.thread,
            fd_table,
            fd,
            SOL_SOCKET,
            optname,
            &mut tv_buf,
        )
        .ok()?;
    if n < 16 {
        return None;
    }
    let tv_sec = i64::from_ne_bytes(tv_buf[0..8].try_into().unwrap());
    let tv_usec = i64::from_ne_bytes(tv_buf[8..16].try_into().unwrap());
    if tv_sec < 0 || tv_usec < 0 || (tv_sec == 0 && tv_usec == 0) {
        return None;
    }
    let ns = (tv_sec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add((tv_usec as u64).saturating_mul(1_000));
    Some(
        ctx.tasks
            .clock_rebase()
            .deadline_after(ClockId::Monotonic, ns),
    )
}

/// Unified blocking-I/O retry loop (mirroring `rvisor-kernel-fs/src/pipe.rs`).
///
/// 1. Fast path: runs `op(ctx)` once BEFORE pinning or attaching to wait queues.
///    Returns immediately on `Ok`, non-`EAGAIN` error, or `EAGAIN` with `dontwait`/`O_NONBLOCK`.
/// 2. Blocking path: pins `fd`, queries any non-zero `SO_RCVTIMEO`/`SO_SNDTIMEO` deadline,
///    attaches to `FileOps::wait_queues` using `readiness_wake_mask(wanted_events)` (`RDHUP`
///    included ONLY for `PollEvents::IN`), and loops:
///    - `ticket = prepare_wait(task)`
///    - retry `op(ctx)` directly (never skipping `wait_with_ticket` based on noisy `poll_readiness`!)
///    - on `EAGAIN`, block in `wait_with_ticket(WaitKind::Interruptible, deadline)` so signals,
///      timeouts, and transparent STW are always observed immediately with zero busy-spin livelock.
pub(crate) fn retry_fd_blocking<'a, T>(
    ctx: &mut SyscallCtx<'a>,
    fd: u32,
    wanted_events: PollEvents,
    dontwait: bool,
    mut op: impl FnMut(&mut SyscallCtx<'a>) -> Result<T, Errno>,
) -> Result<T, SyscallOutcome> {
    let current_pc = ctx.tasks.general_regs(ctx.owner).pc;

    match op(ctx) {
        Ok(val) => {
            clear_matching_restart_record(ctx, current_pc);
            return Ok(val);
        }
        Err(Errno::EAGAIN) => {}
        Err(err) => {
            clear_matching_restart_record(ctx, current_pc);
            return Err(SyscallOutcome::Error(err));
        }
    }

    if dontwait {
        clear_matching_restart_record(ctx, current_pc);
        return Err(SyscallOutcome::Error(Errno::EAGAIN));
    }

    let (vfs, fd_table) = match require_vfs(ctx) {
        Ok(v) => v,
        Err(err) => {
            clear_matching_restart_record(ctx, current_pc);
            return Err(SyscallOutcome::Error(err));
        }
    };
    let tasks = ctx.tasks;
    let pinned = match fd_table.get_and_pin(ctx.thread, vfs.file_table(), fd) {
        Ok(p) => p,
        Err(err) => {
            clear_matching_restart_record(ctx, current_pc);
            return Err(SyscallOutcome::Error(err));
        }
    };
    let pinned_guard = PinnedFileGuard::new(vfs, pinned);
    let file_h = pinned_guard.handle();

    let nonblock = {
        let pin = ctx.thread.pin();
        vfs.file_table()
            .status_flags(&pin, file_h)
            .map(|flags| flags.contains(OpenFlags::NONBLOCK))
    };
    let Some(nonblock) = nonblock else {
        pinned_guard.unpin(ctx.thread);
        clear_matching_restart_record(ctx, current_pc);
        return Err(SyscallOutcome::Error(Errno::EBADF));
    };
    if nonblock {
        pinned_guard.unpin(ctx.thread);
        clear_matching_restart_record(ctx, current_pc);
        return Err(SyscallOutcome::Error(Errno::EAGAIN));
    }

    let queues =
        match vfs.with_pinned_file_ops(ctx.thread, file_h, |ops, fctx| Ok(ops.wait_queues(fctx))) {
            Ok(q) => q,
            Err(err) => {
                pinned_guard.unpin(ctx.thread);
                clear_matching_restart_record(ctx, current_pc);
                return Err(SyscallOutcome::Error(err));
            }
        };

    if queues.is_empty() {
        pinned_guard.unpin(ctx.thread);
        clear_matching_restart_record(ctx, current_pc);
        return Err(SyscallOutcome::Error(Errno::EAGAIN));
    }

    let deadline = resumed_restart_deadline(ctx, current_pc)
        .or_else(|| socket_timeout_deadline(ctx, vfs, fd_table, fd, wanted_events));

    let ready_mask = readiness_wake_mask(wanted_events);
    let task = ctx.owner.handle();
    let mut entries_guard = WaitEntriesGuard::new(tasks);
    for q in queues {
        match tasks.wait_table().attach(
            q,
            WakeKind::Task { task },
            ready_mask.bits(),
            0,
            ctx.thread,
        ) {
            Ok(entry) => entries_guard.push(q, entry),
            Err(err) => {
                entries_guard.detach_all(ctx.thread);
                pinned_guard.unpin(ctx.thread);
                clear_matching_restart_record(ctx, current_pc);
                return Err(SyscallOutcome::Error(host_err_to_errno(err)));
            }
        }
    }

    let result = loop {
        let ticket = tasks.prepare_wait(task);
        match op(ctx) {
            Ok(val) => break Ok(val),
            Err(Errno::EAGAIN) => {}
            Err(err) => break Err(SyscallOutcome::Error(err)),
        }

        // Re-check `O_NONBLOCK` in case another thread toggled it via `fcntl`/`FIONBIO`.
        let now_nonblock = {
            let pin = ctx.thread.pin();
            vfs.file_table()
                .status_flags(&pin, file_h)
                .is_some_and(|f| f.contains(OpenFlags::NONBLOCK))
        };
        if now_nonblock {
            break Err(SyscallOutcome::Error(Errno::EAGAIN));
        }

        match tasks.wait_with_ticket(
            ctx.owner,
            ctx.thread,
            ticket,
            WaitKind::Interruptible,
            deadline,
        ) {
            WaitResult::Woken => continue,
            WaitResult::TimedOut if deadline.is_some() => match op(ctx) {
                Ok(val) => break Ok(val),
                Err(err) => break Err(SyscallOutcome::Error(err)),
            },
            WaitResult::TimedOut => continue,
            WaitResult::InterruptedBySignal => {
                let kind = if deadline.is_some() {
                    RestartKind::NoHand
                } else {
                    RestartKind::Sys
                };
                break Err(SyscallOutcome::Restart(kind));
            }
            WaitResult::InterruptedByStop => {
                arm_stw_deadline_restart(ctx, current_pc, deadline);
                break Err(SyscallOutcome::Restart(RestartKind::StopTheWorld));
            }
        }
    };

    entries_guard.detach_all(ctx.thread);
    pinned_guard.unpin(ctx.thread);
    if !matches!(
        result,
        Err(SyscallOutcome::Restart(RestartKind::StopTheWorld))
    ) {
        clear_matching_restart_record(ctx, current_pc);
    }
    result
}

/// Shared blocking VFS read helper used by `read(2)`.
pub(crate) fn vfs_read_blocking<'a>(
    ctx: &mut SyscallCtx<'a>,
    vfs: &'a Vfs,
    fd_table: &'a FdTable,
    fd: u32,
    buf: &mut [u8],
) -> Result<usize, SyscallOutcome> {
    match retry_fd_blocking(ctx, fd, PollEvents::IN, false, |ctx| {
        vfs.read_blocking(fd_table, fd, buf, ctx.owner, ctx.thread)
    }) {
        Ok(n) => Ok(n),
        Err(SyscallOutcome::Error(Errno::EINTR)) => Err(SyscallOutcome::Restart(RestartKind::Sys)),
        Err(SyscallOutcome::Error(Errno::ERESTARTNOINTR)) => {
            Err(SyscallOutcome::Restart(RestartKind::StopTheWorld))
        }
        Err(other) => Err(other),
    }
}

/// Shared blocking VFS write helper used by `write(2)` and `writev(2)`.
pub(crate) fn vfs_write_blocking<'a>(
    ctx: &mut SyscallCtx<'a>,
    vfs: &'a Vfs,
    fd_table: &'a FdTable,
    fd: u32,
    data: &[u8],
) -> Result<usize, SyscallOutcome> {
    match retry_fd_blocking(ctx, fd, PollEvents::OUT, false, |ctx| {
        vfs.write_blocking(fd_table, fd, data, ctx.owner, ctx.thread)
    }) {
        Ok(n) => Ok(n),
        Err(SyscallOutcome::Error(Errno::EINTR)) => Err(SyscallOutcome::Restart(RestartKind::Sys)),
        Err(SyscallOutcome::Error(Errno::ERESTARTNOINTR)) => {
            Err(SyscallOutcome::Restart(RestartKind::StopTheWorld))
        }
        Err(SyscallOutcome::Error(Errno::EPIPE)) => {
            queue_sigpipe(ctx);
            Err(SyscallOutcome::Error(Errno::EPIPE))
        }
        Err(other) => Err(other),
    }
}

/// Shared implementation for `accept(2)` (`flags = 0`) and `accept4(2)`.
pub(crate) fn accept_impl(
    ctx: &mut SyscallCtx<'_>,
    fd_raw: u64,
    addr_ptr: u64,
    addrlen_ptr: u64,
    flags: i32,
) -> SyscallOutcome {
    let (vfs, fd_table, net) = match require_net(ctx) {
        Ok(v) => v,
        Err(err) => return err.into(),
    };
    let fd = match fd_from_arg(fd_raw) {
        Ok(f) => f,
        Err(err) => return err.into(),
    };

    // Pre-validate `addrlen_ptr` before accepting so bad pointers don't drop a connection.
    if addr_ptr != 0 {
        match ctx.read_i32(addrlen_ptr) {
            Ok(len) if len >= 0 => {}
            Ok(_) => return Errno::EINVAL.into(),
            Err(err) => return err.into(),
        }
    }

    let (child_fd, peer_addr) = match retry_fd_blocking(ctx, fd, PollEvents::IN, false, |ctx| {
        net.accept4(vfs, ctx.thread, fd_table, fd, flags)
    }) {
        Ok(pair) => pair,
        Err(outcome) => return outcome,
    };

    if addr_ptr != 0
        && let Err(err) = ctx.write_sockaddr(addr_ptr, addrlen_ptr, &peer_addr)
    {
        let _ = vfs.close(ctx.thread, fd_table, child_fd);
        return err.into();
    }
    SyscallOutcome::Return(u64::from(child_fd))
}

/// Translate architecture-specific Linux `open(2)`/`openat(2)` flags into [`OpenFlags`].
pub(crate) fn translate_open_flags(arch: ArchKind, raw: u32) -> OpenFlags {
    let common_mask = O_ACCMODE
        | O_CREAT
        | O_EXCL
        | O_NOCTTY
        | O_TRUNC
        | O_APPEND
        | O_NONBLOCK
        | O_CLOEXEC
        | O_PATH;
    let mut bits = raw & common_mask;
    let (arch_dir, arch_nofollow) = match arch {
        ArchKind::Arm64 => (
            rvisor_kernel_abi::arm64::O_DIRECTORY,
            rvisor_kernel_abi::arm64::O_NOFOLLOW,
        ),
        ArchKind::X86_64 => (
            rvisor_kernel_abi::x86_64::O_DIRECTORY,
            rvisor_kernel_abi::x86_64::O_NOFOLLOW,
        ),
    };
    if (raw & arch_dir) != 0 {
        bits |= rvisor_kernel_fs::O_DIRECTORY;
    }
    if (raw & arch_nofollow) != 0 {
        bits |= rvisor_kernel_fs::O_NOFOLLOW;
    }
    let arch_direct = match arch {
        ArchKind::Arm64 => rvisor_kernel_abi::arm64::O_DIRECT,
        ArchKind::X86_64 => rvisor_kernel_abi::x86_64::O_DIRECT,
    };
    if (raw & arch_direct) != 0 {
        bits |= rvisor_kernel_fs::O_DIRECT;
    }
    // 64-bit Linux opens every file `O_LARGEFILE` (`force_o_largefile`), except `O_PATH`.
    if bits & O_PATH == 0 {
        bits |= rvisor_kernel_fs::O_LARGEFILE;
    }
    OpenFlags::from_bits(bits)
}

/// [`Vfs::open_waiting`] for the calling task, mapping an interrupted FIFO open to a restart,
/// and attaching a PTY replica as controlling terminal when opened without `O_NOCTTY`.
fn open_for_task(
    ctx: &mut SyscallCtx<'_>,
    vfs: &Vfs,
    fs_ctx: Handle<FsContext>,
    fd_table: &FdTable,
    path: &[u8],
    flags: OpenFlags,
    perms: u32,
) -> SyscallOutcome {
    let cred = crate::sys::_fs::caller_cred(ctx);
    match vfs.open_waiting_with_cred(
        ctx.thread, ctx.owner, fs_ctx, fd_table, path, flags, perms, cred,
    ) {
        Ok(fd) => {
            if (flags.bits() & (O_NOCTTY | O_PATH)) == 0
                && let Some(real_fs_ctx) = ctx.fs_ctx
                && let Ok((pty_id, false)) = vfs.pty_of_fd(ctx.thread, fd_table, fd)
            {
                let tgid = crate::sys::_task::self_tgid(ctx);
                let (pgid, sid) = ctx
                    .tasks
                    .thread_group_pgid_sid(ctx.thread_group)
                    .unwrap_or((tgid, tgid));
                let ptys = vfs.pty_registry();
                if sid == tgid
                    && vfs.controlling_tty(real_fs_ctx).ok().flatten().is_none()
                    && ptys.session(pty_id).is_some_and(|(s, _)| s == 0)
                {
                    let _ = ptys.set_session(pty_id, sid, pgid as i32);
                    let _ = vfs.set_controlling_tty(real_fs_ctx, Some(pty_id));
                }
            }
            SyscallOutcome::Return(u64::from(fd))
        }
        Err(Errno::EINTR) => SyscallOutcome::Restart(RestartKind::Sys),
        Err(Errno::ERESTARTNOINTR) => SyscallOutcome::Restart(RestartKind::StopTheWorld),
        Err(err) => err.into(),
    }
}

/// Shared implementation for `openat(2)` and legacy x86-64 `open(2)`.
pub(crate) fn openat_impl(
    ctx: &mut SyscallCtx<'_>,
    dirfd: i32,
    path_ptr: u64,
    raw_flags: u32,
    mode: u32,
) -> SyscallOutcome {
    let (vfs, fd_table) = match require_vfs(ctx) {
        Ok(v) => v,
        Err(err) => return err.into(),
    };
    let Some(fs_ctx) = ctx.fs_ctx else {
        return Errno::ENOSYS.into();
    };
    let path = match ctx.read_c_string(path_ptr, PATH_MAX) {
        Ok(p) => p,
        Err(err) => return err.into(),
    };
    if path.is_empty() {
        return Errno::ENOENT.into();
    }
    let flags = translate_open_flags(ctx.arch(), raw_flags);
    let perms = mode & S_ALLPERMS;

    if path[0] == b'/' || dirfd == AT_FDCWD {
        return open_for_task(ctx, vfs, fs_ctx, fd_table, &path, flags, perms);
    }

    let Ok(dirfd_u32) = u32::try_from(dirfd) else {
        return Errno::EBADF.into();
    };
    let pinned = match fd_table.get_and_pin(ctx.thread, vfs.file_table(), dirfd_u32) {
        Ok(p) => p,
        Err(err) => return err.into(),
    };
    let pinned_guard = PinnedFileGuard::new(vfs, pinned);
    let meta = {
        let pin = ctx.thread.pin();
        vfs.file_table().meta_lockfree(&pin, pinned_guard.handle())
    };
    let Some(meta) = meta else {
        pinned_guard.unpin(ctx.thread);
        return Errno::EBADF.into();
    };
    if FileKind::from_raw(meta.kind) != FileKind::DIRECTORY || !meta.mount.is_valid() {
        pinned_guard.unpin(ctx.thread);
        return Errno::ENOTDIR.into();
    }

    // Keep `pinned_guard` alive until AFTER `pin_path` succeeds so a concurrent
    // `close` + `rmdir` on a `CLONE_FILES` sibling cannot release `dir_ph` first.
    let dir_ph = PathHandle {
        mount: meta.mount,
        dentry: meta.dentry,
        inode: meta.inode,
    };
    let Some(new_cwd) = vfs.mounts().pin_path(ctx.thread, dir_ph) else {
        pinned_guard.unpin(ctx.thread);
        return Errno::ENOENT.into();
    };
    pinned_guard.unpin(ctx.thread);

    let (root, old_cwd) = match vfs
        .fs_contexts()
        .pin_root_and_cwd(ctx.thread, vfs.mounts(), fs_ctx)
    {
        Ok(pair) => pair,
        Err(err) => {
            vfs.unpin_path(ctx.thread, new_cwd);
            return err.into();
        }
    };
    vfs.unpin_path(ctx.thread, old_cwd);
    let umask = vfs.fs_contexts().umask(fs_ctx).unwrap_or(0o022);
    let ctty = vfs.controlling_tty(fs_ctx).ok().flatten();
    let tmp_fs_ctx = match vfs
        .fs_contexts()
        .create(ctx.thread, vfs.mounts(), root, new_cwd, umask)
    {
        Ok(h) => h,
        Err(err) => return err.into(),
    };
    if let Some(pty_id) = ctty {
        let _ = vfs.set_controlling_tty(tmp_fs_ctx, Some(pty_id));
    }
    let res = open_for_task(ctx, vfs, tmp_fs_ctx, fd_table, &path, flags, perms);
    vfs.unpin_fs_context(ctx.thread, tmp_fs_ctx);
    res
}

/// Convert a Linux millisecond `timeout` (`< 0` infinite, `== 0` immediate, `> 0` relative)
/// into an optional [`Deadline`].
#[inline]
pub(crate) fn millis_to_deadline(tasks: &TaskTables, timeout_ms: i32) -> Option<Deadline> {
    if timeout_ms < 0 {
        None
    } else if timeout_ms == 0 {
        Some(Deadline::new(ClockId::Monotonic, 0))
    } else {
        let ns = (timeout_ms as u64).saturating_mul(1_000_000);
        Some(tasks.clock_rebase().deadline_after(ClockId::Monotonic, ns))
    }
}

/// Timeout argument for `epoll_wait`/`epoll_pwait` (milliseconds) or
/// `epoll_pwait2` (nullable guest `struct timespec` pointer).
#[derive(Copy, Clone)]
pub(crate) enum EpollTimeout {
    Millis(i32),
    TimespecPtr(u64),
}

/// Shared implementation for `epoll_pwait(2)` and x86-64 `epoll_wait(2)`.
pub(crate) fn epoll_wait_impl(
    ctx: &mut SyscallCtx<'_>,
    epfd_raw: u64,
    events_ptr: u64,
    maxevents: i32,
    timeout_ms: i32,
    sigmask_ptr: u64,
    sigsetsize: u64,
) -> SyscallOutcome {
    epoll_wait_timeout_impl(
        ctx,
        epfd_raw,
        events_ptr,
        maxevents,
        EpollTimeout::Millis(timeout_ms),
        sigmask_ptr,
        sigsetsize,
    )
}

/// Shared implementation for `epoll_wait(2)`, `epoll_pwait(2)`, and `epoll_pwait2(2)`.
pub(crate) fn epoll_wait_timeout_impl(
    ctx: &mut SyscallCtx<'_>,
    epfd_raw: u64,
    events_ptr: u64,
    maxevents: i32,
    timeout: EpollTimeout,
    sigmask_ptr: u64,
    sigsetsize: u64,
) -> SyscallOutcome {
    let (vfs, fd_table) = match require_vfs(ctx) {
        Ok(v) => v,
        Err(err) => return err.into(),
    };
    let epfd = match fd_from_arg(epfd_raw) {
        Ok(f) => f,
        Err(err) => return err.into(),
    };
    if maxevents <= 0 {
        return Errno::EINVAL.into();
    }
    if events_ptr == 0 {
        return Errno::EFAULT.into();
    }
    let count = (maxevents as usize).min(MAX_EPOLL_EVENTS);
    let ev_size = ctx.epoll_event_size();
    let total_bytes = match count.checked_mul(ev_size) {
        Some(b) => b,
        None => return Errno::EFAULT.into(),
    };
    if events_ptr.checked_add(total_bytes as u64).is_none() {
        return Errno::EFAULT.into();
    }

    let current_pc = ctx.tasks.general_regs(ctx.owner).pc;
    let deadline = match resumed_restart_deadline(ctx, current_pc) {
        Some(saved) => Some(saved),
        None => match timeout {
            EpollTimeout::Millis(timeout_ms) => millis_to_deadline(ctx.tasks, timeout_ms),
            EpollTimeout::TimespecPtr(0) => None,
            EpollTimeout::TimespecPtr(ptr) => {
                let ts = match ctx.read_timespec(ptr) {
                    Ok(ts) => ts,
                    Err(err) => {
                        clear_matching_restart_record(ctx, current_pc);
                        return err.into();
                    }
                };
                let ns = match rvisor_kernel_task::timespec_to_nanos(ts) {
                    Ok(ns) => ns,
                    Err(err) => {
                        clear_matching_restart_record(ctx, current_pc);
                        return err.into();
                    }
                };
                if ns == 0 {
                    Some(Deadline::new(ClockId::Monotonic, 0))
                } else {
                    Some(
                        ctx.tasks
                            .clock_rebase()
                            .deadline_after(ClockId::Monotonic, ns),
                    )
                }
            }
        },
    };

    let installed_sigmask = if sigmask_ptr != 0 {
        if sigsetsize != 8 {
            clear_matching_restart_record(ctx, current_pc);
            return Errno::EINVAL.into();
        }
        let temp_mask = match ctx.read_sigset(sigmask_ptr) {
            Ok(m) => m,
            Err(err) => {
                clear_matching_restart_record(ctx, current_pc);
                return err.into();
            }
        };
        ctx.tasks.enter_saved_sigmask(ctx.owner, temp_mask);
        true
    } else {
        false
    };

    let mut out = vec![EpollEvent::default(); count];
    let res = vfs.epoll_wait(fd_table, epfd, &mut out, deadline, ctx.owner, ctx.thread);

    match res {
        Ok(EpollWaitOutcome::Ready(n)) => {
            clear_matching_restart_record(ctx, current_pc);
            if installed_sigmask {
                let _ = ctx.tasks.restore_saved_sigmask(ctx.owner);
            }
            for (i, &ev) in out[..n].iter().enumerate() {
                let Some(addr) = events_ptr.checked_add((i * ev_size) as u64) else {
                    return Errno::EFAULT.into();
                };
                if let Err(err) = ctx.write_epoll_event(addr, ev) {
                    return err.into();
                }
            }
            SyscallOutcome::Return(n as u64)
        }
        Ok(EpollWaitOutcome::TimedOut) => {
            clear_matching_restart_record(ctx, current_pc);
            if installed_sigmask {
                let _ = ctx.tasks.restore_saved_sigmask(ctx.owner);
            }
            SyscallOutcome::Return(0)
        }
        Ok(EpollWaitOutcome::InterruptedBySignal) => {
            clear_matching_restart_record(ctx, current_pc);
            // Preserve `saved_sigmask` (if installed) so `deliver_pending_signals`
            // embeds the original mask in the signal frame and restores it cleanly.
            SyscallOutcome::Restart(RestartKind::NoHand)
        }
        Ok(EpollWaitOutcome::InterruptedByStop) => {
            if installed_sigmask {
                let _ = ctx.tasks.restore_saved_sigmask(ctx.owner);
            }
            arm_stw_deadline_restart(ctx, current_pc, deadline);
            SyscallOutcome::Restart(RestartKind::StopTheWorld)
        }
        Err(err) => {
            clear_matching_restart_record(ctx, current_pc);
            if installed_sigmask {
                let _ = ctx.tasks.restore_saved_sigmask(ctx.owner);
            }
            err.into()
        }
    }
}

/// Shared implementation for `ppoll(2)` and x86-64 `poll(2)`.
pub(crate) fn poll_impl(
    ctx: &mut SyscallCtx<'_>,
    fds_ptr: u64,
    nfds_raw: u64,
    tmo_p: u64,
    deadline: Option<Deadline>,
    sigmask_ptr: u64,
    sigsetsize: u64,
) -> SyscallOutcome {
    let current_pc = ctx.tasks.general_regs(ctx.owner).pc;
    let (vfs, fd_table) = match require_vfs(ctx) {
        Ok(v) => v,
        Err(err) => {
            clear_matching_restart_record(ctx, current_pc);
            return err.into();
        }
    };
    let Ok(nfds) = usize::try_from(nfds_raw) else {
        clear_matching_restart_record(ctx, current_pc);
        return Errno::EINVAL.into();
    };
    let max_nfds = (fd_table.nofile_limit() as usize).clamp(1024, MAX_POLL_NFDS);
    if nfds > max_nfds {
        clear_matching_restart_record(ctx, current_pc);
        return Errno::EINVAL.into();
    }

    let mut entries = Vec::with_capacity(nfds);
    if nfds > 0 {
        let total_bytes = match nfds.checked_mul(POLLFD_WIRE_LEN) {
            Some(b) => b,
            None => {
                clear_matching_restart_record(ctx, current_pc);
                return Errno::EFAULT.into();
            }
        };
        if fds_ptr == 0 || fds_ptr.checked_add(total_bytes as u64).is_none() {
            clear_matching_restart_record(ctx, current_pc);
            return Errno::EFAULT.into();
        }
        let mut raw = vec![0u8; total_bytes];
        if let Err(err) = ctx.copy_in(fds_ptr, &mut raw) {
            clear_matching_restart_record(ctx, current_pc);
            return err.into();
        }
        for chunk in raw.as_chunks::<POLLFD_WIRE_LEN>().0 {
            let fd = i32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            let events = u16::from_le_bytes([chunk[4], chunk[5]]);
            entries.push(PollFd {
                fd,
                events,
                revents: 0,
            });
        }
    }

    let installed_sigmask = if sigmask_ptr != 0 {
        if sigsetsize != 8 {
            clear_matching_restart_record(ctx, current_pc);
            return Errno::EINVAL.into();
        }
        let temp_mask = match ctx.read_sigset(sigmask_ptr) {
            Ok(m) => m,
            Err(err) => {
                clear_matching_restart_record(ctx, current_pc);
                return err.into();
            }
        };
        ctx.tasks.enter_saved_sigmask(ctx.owner, temp_mask);
        true
    } else {
        false
    };

    let res = vfs.poll_fds(fd_table, &mut entries, deadline, ctx.owner, ctx.thread);

    match res {
        Ok(PollOutcome::Ready(n)) => {
            clear_matching_restart_record(ctx, current_pc);
            if installed_sigmask {
                let _ = ctx.tasks.restore_saved_sigmask(ctx.owner);
            }
            if tmo_p != 0
                && let Some(dl) = deadline
            {
                write_select_timeout(ctx, tmo_p, SelectTimeout::Nanos, dl);
            }
            if nfds > 0
                && let Err(err) = write_pollfds(ctx, fds_ptr, &entries)
            {
                return err.into();
            }
            SyscallOutcome::Return(n as u64)
        }
        Ok(PollOutcome::TimedOut) => {
            clear_matching_restart_record(ctx, current_pc);
            if installed_sigmask {
                let _ = ctx.tasks.restore_saved_sigmask(ctx.owner);
            }
            if tmo_p != 0
                && let Some(dl) = deadline
            {
                write_select_timeout(ctx, tmo_p, SelectTimeout::Nanos, dl);
            }
            if nfds > 0
                && let Err(err) = write_pollfds(ctx, fds_ptr, &entries)
            {
                return err.into();
            }
            SyscallOutcome::Return(0)
        }
        Ok(PollOutcome::InterruptedBySignal) => {
            clear_matching_restart_record(ctx, current_pc);
            if tmo_p != 0
                && let Some(dl) = deadline
            {
                write_select_timeout(ctx, tmo_p, SelectTimeout::Nanos, dl);
            }
            SyscallOutcome::Restart(RestartKind::NoHand)
        }
        Ok(PollOutcome::InterruptedByStop) => {
            if installed_sigmask {
                let _ = ctx.tasks.restore_saved_sigmask(ctx.owner);
            }
            arm_stw_deadline_restart(ctx, current_pc, deadline);
            SyscallOutcome::Restart(RestartKind::StopTheWorld)
        }
        Err(err) => {
            clear_matching_restart_record(ctx, current_pc);
            if installed_sigmask {
                let _ = ctx.tasks.restore_saved_sigmask(ctx.owner);
            }
            err.into()
        }
    }
}

fn write_pollfds(ctx: &SyscallCtx<'_>, fds_ptr: u64, entries: &[PollFd]) -> Result<(), Errno> {
    let mut raw = vec![0u8; entries.len() * POLLFD_WIRE_LEN];
    for (i, entry) in entries.iter().enumerate() {
        let base = i * POLLFD_WIRE_LEN;
        raw[base..base + 4].copy_from_slice(&entry.fd.to_le_bytes());
        raw[base + 4..base + 6].copy_from_slice(&entry.events.to_le_bytes());
        raw[base + 6..base + 8].copy_from_slice(&entry.revents.to_le_bytes());
    }
    ctx.copy_out(fds_ptr, &raw)
}

/// Units of the second field of a `select(2)` (`timeval`) or `pselect6(2)` (`timespec`) timeout.
#[derive(Clone, Copy)]
pub(crate) enum SelectTimeout {
    Micros,
    Nanos,
}

impl SelectTimeout {
    fn per_sec(self) -> u64 {
        match self {
            Self::Micros => 1_000_000,
            Self::Nanos => 1_000_000_000,
        }
    }
}

fn read_select_timeout(ctx: &SyscallCtx<'_>, ptr: u64, unit: SelectTimeout) -> Result<u64, Errno> {
    let mut raw = [0u8; 16];
    ctx.copy_in(ptr, &mut raw)?;
    let mut sec = i64::from_le_bytes(raw[..8].try_into().unwrap());
    let mut frac = i64::from_le_bytes(raw[8..].try_into().unwrap());
    let per_sec = unit.per_sec();
    // Linux `kern_select` folds whole seconds out of `tv_usec`; `pselect6` is strict.
    if let SelectTimeout::Micros = unit {
        sec = sec.saturating_add(frac / per_sec as i64);
        frac %= per_sec as i64;
    }
    let (Ok(sec), Ok(frac)) = (u64::try_from(sec), u64::try_from(frac)) else {
        return Err(Errno::EINVAL);
    };
    if frac >= per_sec {
        return Err(Errno::EINVAL);
    }
    Ok(sec
        .saturating_mul(1_000_000_000)
        .saturating_add(frac * (1_000_000_000 / per_sec)))
}

/// Linux `poll_select_finish`: the time left is written back to the caller's timeout.
fn write_select_timeout(ctx: &SyscallCtx<'_>, ptr: u64, unit: SelectTimeout, deadline: Deadline) {
    let left = ctx.tasks.clock_rebase().remaining_nanos(deadline);
    let frac = (left % 1_000_000_000) / (1_000_000_000 / unit.per_sec());
    let mut raw = [0u8; 16];
    raw[..8].copy_from_slice(&(left / 1_000_000_000).to_le_bytes());
    raw[8..].copy_from_slice(&frac.to_le_bytes());
    let _ = ctx.copy_out(ptr, &raw);
}

/// `select(2)` / `pselect6(2)` over [`Vfs::select_fds`]: `sets` are the guest
/// `fd_set` pointers (read, write, except; `0` for none), `sigmask` the optional
/// `(sigset_t *, size)` installed for the wait.
pub(crate) fn select_impl(
    ctx: &mut SyscallCtx<'_>,
    nfds_raw: u64,
    sets: [u64; 3],
    tmo_p: u64,
    unit: SelectTimeout,
    sigmask: Option<(u64, u64)>,
) -> SyscallOutcome {
    let current_pc = ctx.tasks.general_regs(ctx.owner).pc;
    let fail = |ctx: &mut SyscallCtx<'_>, err: Errno| {
        clear_matching_restart_record(ctx, current_pc);
        SyscallOutcome::Error(err)
    };
    let (vfs, fd_table) = match require_vfs(ctx) {
        Ok(v) => v,
        Err(err) => return fail(ctx, err),
    };
    let deadline = match resumed_restart_deadline(ctx, current_pc) {
        Some(saved) => Some(saved),
        None if tmo_p == 0 => None,
        None => match read_select_timeout(ctx, tmo_p, unit) {
            Ok(0) => Some(Deadline::new(ClockId::Monotonic, 0)),
            Ok(ns) => Some(
                ctx.tasks
                    .clock_rebase()
                    .deadline_after(ClockId::Monotonic, ns),
            ),
            Err(err) => return fail(ctx, err),
        },
    };
    let Ok(nfds) = usize::try_from(nfds_raw as u32 as i32) else {
        return fail(ctx, Errno::EINVAL);
    };
    let nfds = nfds.min(fd_table.nofile_limit() as usize);
    let words = nfds.div_ceil(64);

    let mut wanted: [Vec<u32>; 3] = Default::default();
    for (ptr, fds) in sets.iter().zip(&mut wanted) {
        if *ptr == 0 || words == 0 {
            continue;
        }
        let mut raw = vec![0u8; words * 8];
        if let Err(err) = ctx.copy_in(*ptr, &mut raw) {
            return fail(ctx, err);
        }
        for (w, chunk) in raw.as_chunks::<8>().0.iter().enumerate() {
            let mut bits = u64::from_le_bytes(*chunk);
            while bits != 0 {
                let fd = w * 64 + bits.trailing_zeros() as usize;
                if fd < nfds {
                    fds.push(fd as u32);
                }
                bits &= bits - 1;
            }
        }
    }

    let mut installed_sigmask = false;
    if let Some((ss, ss_len)) = sigmask
        && ss != 0
    {
        if ss_len != 8 {
            return fail(ctx, Errno::EINVAL);
        }
        match ctx.read_sigset(ss) {
            Ok(mask) => {
                ctx.tasks.enter_saved_sigmask(ctx.owner, mask);
            }
            Err(err) => return fail(ctx, err),
        }
        installed_sigmask = true;
    }

    let res = vfs.select_fds(
        fd_table, &wanted[0], &wanted[1], &wanted[2], deadline, ctx.owner, ctx.thread,
    );
    if matches!(
        res,
        Ok(SelectReady {
            outcome: Some(PollOutcome::InterruptedByStop),
            ..
        })
    ) {
        if installed_sigmask {
            let _ = ctx.tasks.restore_saved_sigmask(ctx.owner);
        }
        arm_stw_deadline_restart(ctx, current_pc, deadline);
        return SyscallOutcome::Restart(RestartKind::StopTheWorld);
    }
    clear_matching_restart_record(ctx, current_pc);
    if tmo_p != 0
        && let Some(deadline) = deadline
    {
        write_select_timeout(ctx, tmo_p, unit, deadline);
    }
    let ready = match res {
        Ok(SelectReady {
            outcome: Some(PollOutcome::InterruptedBySignal),
            ..
        }) => return SyscallOutcome::Restart(RestartKind::NoHand),
        Ok(ready) => ready,
        Err(err) => {
            if installed_sigmask {
                let _ = ctx.tasks.restore_saved_sigmask(ctx.owner);
            }
            return err.into();
        }
    };
    if installed_sigmask {
        let _ = ctx.tasks.restore_saved_sigmask(ctx.owner);
    }
    let out = [&ready.read_fds, &ready.write_fds, &ready.except_fds];
    for (ptr, fds) in sets.iter().zip(out) {
        if *ptr == 0 || words == 0 {
            continue;
        }
        let mut raw = vec![0u8; words * 8];
        for &fd in fds {
            raw[fd as usize / 8] |= 1 << (fd % 8);
        }
        if let Err(err) = ctx.copy_out(*ptr, &raw) {
            return err.into();
        }
    }
    SyscallOutcome::Return(out.iter().map(|f| f.len() as u64).sum())
}
