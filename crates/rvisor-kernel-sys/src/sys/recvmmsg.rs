//! `recvmmsg(2)` — receive multiple messages on a socket in one syscall.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::HostError;
use rvisor_kernel_core::kind::{FileDescription, WaitEntry, WaitQueue};
use rvisor_kernel_fs::{FileKind, PinnedFile, PollEvents, Vfs};
use rvisor_kernel_net::abi::{MsgFlags, net_errno};
use rvisor_kernel_net::sockabi::LinuxMsgHdr;
use rvisor_kernel_table::{Handle, RegisteredThread};
use rvisor_kernel_task::{
    ClockId, Deadline, TaskTables, WaitKind, WaitResult, WakeKind, timespec_to_nanos,
};

use crate::sys::_fs::file_info;
use crate::sys::_sock::{
    arm_stw_deadline_restart, clear_matching_restart_record, fd_from_arg, is_fd_nonblock,
    require_net, resumed_restart_deadline,
};
use crate::{RestartKind, SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "recvmmsg";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(243);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(299);

/// Size of 64-bit Linux `struct mmsghdr` (`struct msghdr` (56 B) + `u32 msg_len` + 4 B pad).
const MMSGHDR_WIRE_LEN: usize = 64;
const MSG_LEN_OFFSET: u64 = LinuxMsgHdr::WIRE_LEN as u64;
/// Linux `MSG_WAITFORONE`: turn on `MSG_DONTWAIT` after the first message is received.
const MSG_WAITFORONE: u32 = 0x10000;

#[inline]
fn is_socket_kind(kind: FileKind) -> bool {
    matches!(
        kind,
        FileKind::UNIX_SOCKET | FileKind::INET_SOCKET | FileKind::NETLINK_SOCKET
    )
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
    fn new(tasks: &'a TaskTables, capacity: usize) -> Self {
        Self {
            tasks,
            entries: Vec::with_capacity(capacity),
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

/// Receive one message via `recvmsg::handle`, honouring an optional monotonic `deadline`.
fn recv_one_with_deadline(
    ctx: &mut SyscallCtx<'_>,
    fd: u32,
    entry_ptr: u64,
    msg_flags: u32,
    deadline: Option<Deadline>,
) -> SyscallOutcome {
    let Some(deadline) = deadline else {
        let recv_args = SyscallArgs {
            args: [u64::from(fd), entry_ptr, u64::from(msg_flags), 0, 0, 0],
        };
        return crate::sys::recvmsg::handle(ctx, &recv_args);
    };

    let dontwait_flags = msg_flags | MsgFlags::DONTWAIT.bits();
    let nonblock_args = SyscallArgs {
        args: [u64::from(fd), entry_ptr, u64::from(dontwait_flags), 0, 0, 0],
    };

    // Fast path: attempt a non-blocking receive first.
    match crate::sys::recvmsg::handle(ctx, &nonblock_args) {
        SyscallOutcome::Error(Errno::EAGAIN) => {}
        other => return other,
    }

    let caller_dontwait = (msg_flags & MsgFlags::DONTWAIT.bits()) != 0;
    if caller_dontwait || ctx.tasks.clock_rebase().remaining_nanos(deadline) == 0 {
        return Errno::EAGAIN.into();
    }

    let (vfs, fd_table, _net) = match require_net(ctx) {
        Ok(v) => v,
        Err(err) => return err.into(),
    };
    match is_fd_nonblock(vfs, ctx.thread, fd_table, fd) {
        Ok(true) => return Errno::EAGAIN.into(),
        Ok(false) => {}
        Err(err) => return err.into(),
    }

    let pinned = match fd_table.get_and_pin(ctx.thread, vfs.file_table(), fd) {
        Ok(p) => p,
        Err(err) => return err.into(),
    };
    let pinned_guard = PinnedFileGuard::new(vfs, pinned);
    let file_h = pinned_guard.handle();
    let queues =
        match vfs.with_pinned_file_ops(ctx.thread, file_h, |ops, fctx| Ok(ops.wait_queues(fctx))) {
            Ok(q) => q,
            Err(err) => {
                pinned_guard.unpin(ctx.thread);
                return err.into();
            }
        };
    if queues.is_empty() {
        pinned_guard.unpin(ctx.thread);
        return Errno::EAGAIN.into();
    }

    let ready_mask =
        PollEvents::IN | PollEvents::ERR | PollEvents::HUP | PollEvents::NVAL | PollEvents::RDHUP;
    let task = ctx.owner.handle();
    let mut entries_guard = WaitEntriesGuard::new(ctx.tasks, queues.len());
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
                return host_err_to_errno(err).into();
            }
        }
    }

    let outcome = loop {
        let ticket = ctx.tasks.prepare_wait(task);
        match crate::sys::recvmsg::handle(ctx, &nonblock_args) {
            SyscallOutcome::Error(Errno::EAGAIN) => {}
            other => break other,
        }
        if is_fd_nonblock(vfs, ctx.thread, fd_table, fd).unwrap_or(true) {
            break Errno::EAGAIN.into();
        }
        match ctx.tasks.wait_with_ticket(
            ctx.owner,
            ctx.thread,
            ticket,
            WaitKind::Interruptible,
            Some(deadline),
        ) {
            WaitResult::Woken => continue,
            WaitResult::TimedOut => break Errno::EAGAIN.into(),
            // Per Linux `signal(7)`, `recvmmsg` with non-NULL `timeout` never auto-restarts
            // under `SA_RESTART` (`ERESTARTNOHAND` -> `EINTR` when a handler runs).
            WaitResult::InterruptedBySignal => break SyscallOutcome::Restart(RestartKind::NoHand),
            WaitResult::InterruptedByStop => {
                break SyscallOutcome::Restart(RestartKind::StopTheWorld);
            }
        }
    };

    entries_guard.detach_all(ctx.thread);
    pinned_guard.unpin(ctx.thread);
    outcome
}

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let current_pc = ctx.tasks.general_regs(ctx.owner).pc;
    let (vfs, fd_table, _net) = match require_net(ctx) {
        Ok(v) => v,
        Err(err) => {
            clear_matching_restart_record(ctx, current_pc);
            return err.into();
        }
    };
    let fd = match fd_from_arg(args.args[0]) {
        Ok(f) => f,
        Err(err) => {
            clear_matching_restart_record(ctx, current_pc);
            return err.into();
        }
    };
    let msgvec = args.args[1];
    let vlen = (args.args[2] as u32) as usize;
    let flags = args.args[3] as u32;
    let timeout_ptr = args.args[4];

    // Resume any deadline persisted across a transparent STW pause; otherwise validate
    // and compute the monotonic deadline from guest memory.
    let deadline = if let Some(saved) = resumed_restart_deadline(ctx, current_pc) {
        Some(saved)
    } else if timeout_ptr != 0 {
        let ts = match ctx.read_timespec(timeout_ptr) {
            Ok(t) => t,
            Err(err) => {
                clear_matching_restart_record(ctx, current_pc);
                return err.into();
            }
        };
        let ns = match timespec_to_nanos(ts) {
            Ok(n) => n,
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
    } else {
        None
    };

    // Validate the descriptor so `vlen == 0` still reports `EBADF` / `ENOTSOCK`.
    let info = match file_info(vfs, ctx.thread, fd_table, fd) {
        Ok(i) => i,
        Err(err) => {
            clear_matching_restart_record(ctx, current_pc);
            return err.into();
        }
    };
    if !is_socket_kind(info.kind) {
        clear_matching_restart_record(ctx, current_pc);
        return net_errno::ENOTSOCK.into();
    }

    if vlen == 0 {
        clear_matching_restart_record(ctx, current_pc);
        return SyscallOutcome::Return(0);
    }

    let base_flags = flags & !MSG_WAITFORONE;
    let wait_for_one = (flags & MSG_WAITFORONE) != 0;
    let mut received = 0usize;
    let mut final_outcome: Option<SyscallOutcome> = None;

    for i in 0..vlen {
        let Some(entry_ptr) = (i as u64)
            .checked_mul(MMSGHDR_WIRE_LEN as u64)
            .and_then(|off| msgvec.checked_add(off))
        else {
            final_outcome = Some(Errno::EFAULT.into());
            break;
        };

        if received > 0
            && let Some(dl) = deadline
            && ctx.tasks.clock_rebase().remaining_nanos(dl) == 0
        {
            break;
        }

        let mut msg_flags = base_flags;
        if received > 0 && wait_for_one {
            msg_flags |= MsgFlags::DONTWAIT.bits();
        }

        match recv_one_with_deadline(ctx, fd, entry_ptr, msg_flags, deadline) {
            SyscallOutcome::Return(n) => {
                let len_bytes = (n as u32).to_le_bytes();
                let Some(len_ptr) = entry_ptr.checked_add(MSG_LEN_OFFSET) else {
                    final_outcome = Some(Errno::EFAULT.into());
                    break;
                };
                if let Err(err) = ctx.copy_out(len_ptr, &len_bytes) {
                    final_outcome = Some(err.into());
                    break;
                }
                received += 1;
            }
            outcome => {
                final_outcome = Some(outcome);
                break;
            }
        }
    }

    // Transparent stop-the-world pause with zero messages received: persist the remaining
    // monotonic deadline in `RestartRecord` and do NOT mutate guest `*timeout`.
    if received == 0
        && matches!(
            final_outcome,
            Some(SyscallOutcome::Restart(RestartKind::StopTheWorld))
        )
    {
        arm_stw_deadline_restart(ctx, current_pc, deadline);
        return SyscallOutcome::Restart(RestartKind::StopTheWorld);
    }

    clear_matching_restart_record(ctx, current_pc);

    // Update remaining timeout in guest memory before returning, matching Linux `recvmmsg`.
    if timeout_ptr != 0
        && let Some(dl) = deadline
    {
        let rem = ctx.tasks.clock_rebase().remaining_timespec(dl);
        if let Err(err) = ctx.write_timespec(timeout_ptr, rem)
            && received == 0
        {
            return err.into();
        }
    }

    if received > 0 {
        SyscallOutcome::Return(received as u64)
    } else {
        final_outcome.unwrap_or(SyscallOutcome::Return(0))
    }
}
