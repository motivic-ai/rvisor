//! Shared helpers for socket, FD, `openat`, `epoll`, and `poll` syscalls.
//!
//! Underscore-prefixed so `build.rs` does NOT register this file as a syscall.

use std::sync::Arc;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::fcntl::{
    AT_FDCWD, O_ACCMODE, O_APPEND, O_CLOEXEC, O_CREAT, O_EXCL, O_NOCTTY, O_NONBLOCK, O_PATH,
    O_TRUNC,
};
use rvisor_kernel_arch::ArchKind;
use rvisor_kernel_core::HostError;
use rvisor_kernel_core::kind::{FileDescription, WaitEntry, WaitQueue};
use rvisor_kernel_fs::{
    EpollEvent, EpollWaitOutcome, FdTable, FileKind, OpenFlags, PATH_MAX, PathHandle, PinnedFile,
    PollEvents, PollFd, PollOutcome, S_ALLPERMS, Vfs,
};
use rvisor_kernel_net::abi::PeerCredentials;
use rvisor_kernel_net::vfs_seam::NetSubsystem;
use rvisor_kernel_table::{Handle, RegisteredThread};
use rvisor_kernel_task::{ClockId, Deadline, TaskTables, WaitKind, WaitResult, WakeKind};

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

/// Linux `SOL_SOCKET` option number for `SO_ERROR`.
pub(crate) const SO_ERROR: i32 = 4;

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

/// Derive Linux [`PeerCredentials`] for the calling task (`pid = tgid, uid = 0, gid = 0`).
#[inline]
pub(crate) fn caller_creds(ctx: &SyscallCtx<'_>) -> PeerCredentials {
    let pid = ctx
        .tasks
        .task_meta(ctx.thread, ctx.owner.handle())
        .map_or(0, |m| m.tgid as i32);
    PeerCredentials::new(pid, 0, 0)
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

/// Block interruptibly until `fd` reports any bit in `wanted_events` (or `ERR | HUP | RDHUP | NVAL`).
///
/// Registers on the file's `WaitQueue`(s) (`FileOps::wait_queues`) and re-checks
/// `FileOps::poll_readiness` after `prepare_wait` so wakeups can never be lost.
///
/// - On `WaitResult::Woken` (or already ready): returns `Ok(())` so the caller retries.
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

    let ready_mask =
        wanted_events | PollEvents::ERR | PollEvents::HUP | PollEvents::RDHUP | PollEvents::NVAL;

    if queues.is_empty() {
        let ev = vfs
            .with_pinned_file_ops(ctx.thread, file_h, |ops, fctx| Ok(ops.poll_readiness(fctx)))
            .map_err(SyscallOutcome::Error);
        pinned_guard.unpin(ctx.thread);
        return match ev {
            Ok(mask) if !(mask & ready_mask).is_empty() => Ok(()),
            Ok(_) => Err(SyscallOutcome::Error(Errno::EAGAIN)),
            Err(outcome) => Err(outcome),
        };
    }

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

/// Shared blocking VFS read helper used by `read(2)`.
pub(crate) fn vfs_read_blocking(
    ctx: &mut SyscallCtx<'_>,
    vfs: &Vfs,
    fd_table: &FdTable,
    fd: u32,
    buf: &mut [u8],
) -> Result<usize, SyscallOutcome> {
    loop {
        match vfs.read_blocking(fd_table, fd, buf, ctx.owner, ctx.thread) {
            Ok(n) => return Ok(n),
            Err(Errno::EAGAIN) => {
                let nonblock =
                    is_fd_nonblock(vfs, ctx.thread, fd_table, fd).map_err(SyscallOutcome::Error)?;
                if nonblock {
                    return Err(SyscallOutcome::Error(Errno::EAGAIN));
                }
                wait_for_fd_readiness(ctx, fd, PollEvents::IN)?;
            }
            Err(Errno::EINTR) => return Err(SyscallOutcome::Restart(RestartKind::Sys)),
            Err(Errno::ERESTARTNOINTR) => {
                return Err(SyscallOutcome::Restart(RestartKind::StopTheWorld));
            }
            Err(err) => return Err(SyscallOutcome::Error(err)),
        }
    }
}

/// Shared blocking VFS write helper used by `write(2)` and `writev(2)`.
pub(crate) fn vfs_write_blocking(
    ctx: &mut SyscallCtx<'_>,
    vfs: &Vfs,
    fd_table: &FdTable,
    fd: u32,
    data: &[u8],
) -> Result<usize, SyscallOutcome> {
    loop {
        match vfs.write_blocking(fd_table, fd, data, ctx.owner, ctx.thread) {
            Ok(n) => return Ok(n),
            Err(Errno::EAGAIN) => {
                let nonblock =
                    is_fd_nonblock(vfs, ctx.thread, fd_table, fd).map_err(SyscallOutcome::Error)?;
                if nonblock {
                    return Err(SyscallOutcome::Error(Errno::EAGAIN));
                }
                wait_for_fd_readiness(ctx, fd, PollEvents::OUT)?;
            }
            Err(Errno::EINTR) => return Err(SyscallOutcome::Restart(RestartKind::Sys)),
            Err(Errno::ERESTARTNOINTR) => {
                return Err(SyscallOutcome::Restart(RestartKind::StopTheWorld));
            }
            Err(err) => return Err(SyscallOutcome::Error(err)),
        }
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

    loop {
        match net.accept4(vfs, ctx.thread, fd_table, fd, flags) {
            Ok((child_fd, peer_addr)) => {
                if addr_ptr != 0
                    && let Err(err) = ctx.write_sockaddr(addr_ptr, addrlen_ptr, &peer_addr)
                {
                    let _ = vfs.close(ctx.thread, fd_table, child_fd);
                    return err.into();
                }
                return SyscallOutcome::Return(u64::from(child_fd));
            }
            Err(Errno::EAGAIN) => {
                let nonblock = match is_fd_nonblock(vfs, ctx.thread, fd_table, fd) {
                    Ok(nb) => nb,
                    Err(err) => return err.into(),
                };
                if nonblock {
                    return Errno::EAGAIN.into();
                }
                if let Err(outcome) = wait_for_fd_readiness(ctx, fd, PollEvents::IN) {
                    return outcome;
                }
            }
            Err(err) => return err.into(),
        }
    }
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
    OpenFlags::from_bits(bits)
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
        return match vfs.open(ctx.thread, fs_ctx, fd_table, &path, flags, perms) {
            Ok(fd) => SyscallOutcome::Return(u64::from(fd)),
            Err(err) => err.into(),
        };
    }

    let Ok(dirfd_u32) = u32::try_from(dirfd) else {
        return Errno::EBADF.into();
    };
    let pinned = match fd_table.get_and_pin(ctx.thread, vfs.file_table(), dirfd_u32) {
        Ok(p) => p,
        Err(err) => return err.into(),
    };
    let meta = {
        let pin = ctx.thread.pin();
        vfs.file_table().meta_lockfree(&pin, pinned.handle())
    };
    vfs.unpin_file(ctx.thread, pinned);
    let Some(meta) = meta else {
        return Errno::EBADF.into();
    };
    if FileKind::from_raw(meta.kind) != FileKind::DIRECTORY || !meta.mount.is_valid() {
        return Errno::ENOTDIR.into();
    }

    let (root, old_cwd) = match vfs
        .fs_contexts()
        .pin_root_and_cwd(ctx.thread, vfs.mounts(), fs_ctx)
    {
        Ok(pair) => pair,
        Err(err) => return err.into(),
    };
    vfs.unpin_path(ctx.thread, old_cwd);
    let umask = vfs.fs_contexts().umask(fs_ctx).unwrap_or(0o022);
    let dir_ph = PathHandle {
        mount: meta.mount,
        dentry: meta.dentry,
        inode: meta.inode,
    };
    let Some(new_cwd) = vfs.mounts().pin_path(ctx.thread, dir_ph) else {
        vfs.unpin_path(ctx.thread, root);
        return Errno::ENOENT.into();
    };
    let tmp_fs_ctx = match vfs
        .fs_contexts()
        .create(ctx.thread, vfs.mounts(), root, new_cwd, umask)
    {
        Ok(h) => h,
        Err(err) => return err.into(),
    };
    let res = vfs.open(ctx.thread, tmp_fs_ctx, fd_table, &path, flags, perms);
    vfs.unpin_fs_context(ctx.thread, tmp_fs_ctx);
    match res {
        Ok(fd) => SyscallOutcome::Return(u64::from(fd)),
        Err(err) => err.into(),
    }
}

/// Convert a Linux millisecond `timeout` (`< 0` infinite, `== 0` immediate, `> 0` relative)
/// into an optional [`Deadline`].
#[inline]
pub(crate) fn millis_to_deadline(timeout_ms: i32) -> Option<Deadline> {
    if timeout_ms < 0 {
        None
    } else if timeout_ms == 0 {
        Some(Deadline::new(ClockId::Monotonic, 0))
    } else {
        let ns = (timeout_ms as u64).saturating_mul(1_000_000);
        Some(ClockId::Monotonic.deadline_after(ns))
    }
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

    let installed_sigmask = if sigmask_ptr != 0 {
        if sigsetsize != 8 {
            return Errno::EINVAL.into();
        }
        let temp_mask = match ctx.read_sigset(sigmask_ptr) {
            Ok(m) => m,
            Err(err) => return err.into(),
        };
        ctx.tasks.enter_saved_sigmask(ctx.owner, temp_mask);
        true
    } else {
        false
    };

    let deadline = millis_to_deadline(timeout_ms);
    let mut out = vec![EpollEvent::default(); count];
    let res = vfs.epoll_wait(fd_table, epfd, &mut out, deadline, ctx.owner, ctx.thread);

    match res {
        Ok(EpollWaitOutcome::Ready(n)) => {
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
            if installed_sigmask {
                let _ = ctx.tasks.restore_saved_sigmask(ctx.owner);
            }
            SyscallOutcome::Return(0)
        }
        Ok(EpollWaitOutcome::InterruptedBySignal) => {
            // Preserve `saved_sigmask` (if installed) so `deliver_pending_signals`
            // embeds the original mask in the signal frame and restores it cleanly.
            SyscallOutcome::Restart(RestartKind::NoHand)
        }
        Ok(EpollWaitOutcome::InterruptedByStop) => {
            if installed_sigmask {
                let _ = ctx.tasks.restore_saved_sigmask(ctx.owner);
            }
            SyscallOutcome::Restart(RestartKind::StopTheWorld)
        }
        Err(err) => {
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
    deadline: Option<Deadline>,
    sigmask_ptr: u64,
    sigsetsize: u64,
) -> SyscallOutcome {
    let (vfs, fd_table) = match require_vfs(ctx) {
        Ok(v) => v,
        Err(err) => return err.into(),
    };
    let Ok(nfds) = usize::try_from(nfds_raw) else {
        return Errno::EINVAL.into();
    };
    let max_nfds = (fd_table.nofile_limit() as usize).clamp(1024, MAX_POLL_NFDS);
    if nfds > max_nfds {
        return Errno::EINVAL.into();
    }

    let mut entries = Vec::with_capacity(nfds);
    if nfds > 0 {
        let total_bytes = match nfds.checked_mul(POLLFD_WIRE_LEN) {
            Some(b) => b,
            None => return Errno::EFAULT.into(),
        };
        if fds_ptr == 0 || fds_ptr.checked_add(total_bytes as u64).is_none() {
            return Errno::EFAULT.into();
        }
        let mut raw = vec![0u8; total_bytes];
        if let Err(err) = ctx.copy_in(fds_ptr, &mut raw) {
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
            return Errno::EINVAL.into();
        }
        let temp_mask = match ctx.read_sigset(sigmask_ptr) {
            Ok(m) => m,
            Err(err) => return err.into(),
        };
        ctx.tasks.enter_saved_sigmask(ctx.owner, temp_mask);
        true
    } else {
        false
    };

    let res = vfs.poll_fds(fd_table, &mut entries, deadline, ctx.owner, ctx.thread);

    match res {
        Ok(PollOutcome::Ready(n)) => {
            if installed_sigmask {
                let _ = ctx.tasks.restore_saved_sigmask(ctx.owner);
            }
            if nfds > 0
                && let Err(err) = write_pollfds(ctx, fds_ptr, &entries)
            {
                return err.into();
            }
            SyscallOutcome::Return(n as u64)
        }
        Ok(PollOutcome::TimedOut) => {
            if installed_sigmask {
                let _ = ctx.tasks.restore_saved_sigmask(ctx.owner);
            }
            if nfds > 0
                && let Err(err) = write_pollfds(ctx, fds_ptr, &entries)
            {
                return err.into();
            }
            SyscallOutcome::Return(0)
        }
        Ok(PollOutcome::InterruptedBySignal) => SyscallOutcome::Restart(RestartKind::NoHand),
        Ok(PollOutcome::InterruptedByStop) => {
            if installed_sigmask {
                let _ = ctx.tasks.restore_saved_sigmask(ctx.owner);
            }
            SyscallOutcome::Restart(RestartKind::StopTheWorld)
        }
        Err(err) => {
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
