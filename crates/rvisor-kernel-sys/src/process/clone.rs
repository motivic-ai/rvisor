//! `clone`, `clone3`, `fork`, and `vfork` implementation and flag definitions.

use std::sync::Arc;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::ArchKind;
use rvisor_kernel_arch::x86_64::is_guest_user_addr;
use rvisor_kernel_fs::ProcProcessProvider;
use rvisor_kernel_table::{Handle, RegisteredThread};
use rvisor_kernel_task::{CAP_SYS_ADMIN, ForkOptions, ThreadCloneOptions};

use crate::runloop::sync_fp_from_platform;
use crate::{SyscallCtx, SyscallOutcome};

use super::NewTask;

pub const CSIGNAL: u64 = 0x0000_00ff;
pub const CLONE_VM: u64 = 0x0000_0100;
pub const CLONE_FS: u64 = 0x0000_0200;
pub const CLONE_FILES: u64 = 0x0000_0400;
pub const CLONE_SIGHAND: u64 = 0x0000_0800;
pub const CLONE_PIDFD: u64 = 0x0000_1000;
pub const CLONE_PTRACE: u64 = 0x0000_2000;
pub const CLONE_VFORK: u64 = 0x0000_4000;
pub const CLONE_PARENT: u64 = 0x0000_8000;
pub const CLONE_THREAD: u64 = 0x0001_0000;
pub const CLONE_NEWNS: u64 = 0x0002_0000;
pub const CLONE_SYSVSEM: u64 = 0x0004_0000;
pub const CLONE_SETTLS: u64 = 0x0008_0000;
pub const CLONE_PARENT_SETTID: u64 = 0x0010_0000;
pub const CLONE_CHILD_CLEARTID: u64 = 0x0020_0000;
pub const CLONE_DETACHED: u64 = 0x0040_0000;
pub const CLONE_UNTRACED: u64 = 0x0080_0000;
pub const CLONE_CHILD_SETTID: u64 = 0x0100_0000;
pub const CLONE_NEWCGROUP: u64 = 0x0200_0000;
pub const CLONE_NEWUTS: u64 = 0x0400_0000;
pub const CLONE_NEWIPC: u64 = 0x0800_0000;
pub const CLONE_NEWUSER: u64 = 0x1000_0000;
pub const CLONE_NEWPID: u64 = 0x2000_0000;
pub const CLONE_NEWNET: u64 = 0x4000_0000;
pub const CLONE_IO: u64 = 0x8000_0000;
pub const CLONE_CLEAR_SIGHAND: u64 = 0x1_0000_0000;

const CLONE_NEW_PRIV_NS: u64 =
    CLONE_NEWNS | CLONE_NEWUTS | CLONE_NEWIPC | CLONE_NEWPID | CLONE_NEWNET | CLONE_NEWCGROUP;

const SUPPORTED_CLONE_FLAGS: u64 = CSIGNAL
    | CLONE_VM
    | CLONE_FS
    | CLONE_FILES
    | CLONE_SIGHAND
    | CLONE_PTRACE
    | CLONE_VFORK
    | CLONE_PARENT
    | CLONE_THREAD
    | CLONE_SYSVSEM
    | CLONE_SETTLS
    | CLONE_PARENT_SETTID
    | CLONE_CHILD_CLEARTID
    | CLONE_DETACHED
    | CLONE_UNTRACED
    | CLONE_CHILD_SETTID
    | CLONE_IO
    | CLONE_CLEAR_SIGHAND;

/// Decoded arguments shared by `clone`, `clone3`, `fork`, and `vfork`.
#[derive(Copy, Clone, Debug, Default)]
pub struct CloneArgs {
    pub flags: u64,
    pub exit_signal: u64,
    pub stack: u64,
    pub parent_tid: u64,
    pub child_tid: u64,
    pub tls: u64,
}

impl CloneArgs {
    /// `clone(2)` raw register form (`flags` carries `exit_signal` in `CSIGNAL`).
    pub const fn from_clone(
        flags: u64,
        stack: u64,
        parent_tid: u64,
        child_tid: u64,
        tls: u64,
    ) -> Self {
        Self {
            flags: flags & !CSIGNAL,
            exit_signal: flags & CSIGNAL,
            stack,
            parent_tid,
            child_tid,
            tls,
        }
    }
}

/// Common implementation of `clone`, `clone3`, `fork`, and `vfork`.
pub fn do_clone(ctx: &mut SyscallCtx<'_>, args: CloneArgs) -> SyscallOutcome {
    match clone_inner(ctx, args) {
        Ok(tid) => SyscallOutcome::Return(u64::from(tid)),
        Err(e) => SyscallOutcome::Error(e),
    }
}

fn clone_inner(ctx: &mut SyscallCtx<'_>, a: CloneArgs) -> Result<u32, Errno> {
    let kernel = ctx.kernel.ok_or(Errno::ENOSYS)?;
    let flags = a.flags;
    // Namespace creation without `CLONE_NEWUSER` requires `CAP_SYS_ADMIN` (Linux returns `EPERM`).
    if flags & CLONE_NEW_PRIV_NS != 0
        && flags & CLONE_NEWUSER == 0
        && (ctx.tasks.caps(ctx.owner.handle()).effective & (1u64 << CAP_SYS_ADMIN)) == 0
    {
        return Err(Errno::EPERM);
    }
    if flags & !SUPPORTED_CLONE_FLAGS != 0 || a.exit_signal > 64 {
        return Err(Errno::EINVAL);
    }
    if flags & CLONE_THREAD != 0 && flags & CLONE_SIGHAND == 0 {
        return Err(Errno::EINVAL);
    }
    if flags & CLONE_SIGHAND != 0 && flags & CLONE_VM == 0 {
        return Err(Errno::EINVAL);
    }
    if flags & CLONE_CLEAR_SIGHAND != 0 && flags & CLONE_SIGHAND != 0 {
        return Err(Errno::EINVAL);
    }
    if flags & CLONE_PARENT != 0 && flags & CLONE_NEWPID != 0 {
        return Err(Errno::EINVAL);
    }
    // Linux x86-64 `copy_thread` sets the TLS through `ARCH_SET_FS`, which refuses this.
    if flags & CLONE_SETTLS != 0 && ctx.mm.arch() == ArchKind::X86_64 && !is_guest_user_addr(a.tls)
    {
        return Err(Errno::EPERM);
    }
    let tasks = ctx.tasks;
    let thread: &RegisteredThread = ctx.thread;
    let parent_task = ctx.owner.handle();

    if let Some(vcpu) = kernel.vcpus().vcpu_of(parent_task) {
        let _ = sync_fp_from_platform(kernel.platform().as_ref(), vcpu, tasks, ctx.owner);
    }

    let child_as = if flags & CLONE_VM != 0 {
        ctx.mm
            .get_address_space(ctx.address_space)
            .map_err(|e| e.to_errno())?;
        ctx.address_space
    } else {
        let (regs, _) = tasks.load_regs(ctx.owner);
        let child_sp = if a.stack != 0 { a.stack } else { regs.pt.sp };
        ctx.mm
            .fork_address_space_with_hints(
                thread,
                ctx.address_space,
                rvisor_kernel_mm::ForkHints {
                    ip: regs.pt.pc,
                    sp: child_sp,
                    prefault_child: true,
                },
            )
            .map_err(|e| e.to_errno())?
    };
    let mm = ctx.mm;
    let undo_as = |thread: &RegisteredThread| {
        let _ = mm.put_address_space(thread, child_as);
    };

    let files = match (ctx.fd_table, kernel.vfs()) {
        (Some(ft), _) if flags & CLONE_FILES != 0 => Some(Arc::clone(ft)),
        (Some(ft), Some(vfs)) => match vfs.clone_fd_table(thread, ft) {
            Ok(t) => Some(t),
            Err(e) => {
                undo_as(thread);
                return Err(e);
            }
        },
        _ => None,
    };
    let fs_ctx = match (ctx.fs_ctx, kernel.vfs()) {
        (Some(fc), Some(vfs)) => {
            let r = if flags & CLONE_FS != 0 {
                vfs.fs_contexts().share(thread, fc)
            } else {
                vfs.fs_contexts().clone_context(thread, vfs.mounts(), fc)
            };
            match r {
                Ok(c) => Some(c),
                Err(e) => {
                    if flags & CLONE_FILES == 0
                        && let Some(t) = &files
                    {
                        vfs.close_all_fds(thread, t);
                    }
                    undo_as(thread);
                    return Err(e);
                }
            }
        }
        _ => None,
    };

    let mut handles = tasks.task_handles(thread, parent_task).unwrap_or_default();
    handles.address_space = child_as;
    handles.fs_context = fs_ctx.unwrap_or(Handle::INVALID);
    let ctid = if flags & (CLONE_CHILD_CLEARTID | CLONE_CHILD_SETTID) != 0 {
        a.child_tid
    } else {
        0
    };
    let spawned = if flags & CLONE_THREAD != 0 {
        tasks.clone_thread_with_options(
            ctx.owner,
            ThreadCloneOptions {
                tls: if flags & CLONE_SETTLS != 0 {
                    a.tls
                } else {
                    tasks.tls(ctx.owner)
                },
                stack_sp: (a.stack != 0).then_some(a.stack),
                clear_child_tid: if flags & CLONE_CHILD_CLEARTID != 0 {
                    ctid
                } else {
                    0
                },
                set_child_tid: if flags & CLONE_CHILD_SETTID != 0 {
                    ctid
                } else {
                    0
                },
                handles: Some(handles),
                ..ThreadCloneOptions::default()
            },
            thread,
        )
    } else {
        tasks.fork_process(
            ctx.owner,
            ForkOptions {
                share_sighand: flags & CLONE_SIGHAND != 0,
                clear_sighand: flags & CLONE_CLEAR_SIGHAND != 0,
                clone_parent: flags & CLONE_PARENT != 0,
                exit_signal: a.exit_signal as i32,
                tls: (flags & CLONE_SETTLS != 0).then_some(a.tls),
                child_sp: (a.stack != 0).then_some(a.stack),
                clear_child_tid: if flags & CLONE_CHILD_CLEARTID != 0 {
                    ctid
                } else {
                    0
                },
                set_child_tid: if flags & CLONE_CHILD_SETTID != 0 {
                    ctid
                } else {
                    0
                },
                handles,
                ..ForkOptions::default()
            },
            thread,
        )
    };
    let spawned = match spawned {
        Ok(s) => s,
        Err(_) => {
            if let Some(vfs) = kernel.vfs() {
                if flags & CLONE_FILES == 0
                    && let Some(t) = &files
                {
                    vfs.close_all_fds(thread, t);
                }
                if let Some(fc) = fs_ctx {
                    vfs.unpin_fs_context(thread, fc);
                }
            }
            undo_as(thread);
            return Err(Errno::EAGAIN);
        }
    };
    let tid = spawned.tid;
    if flags & CLONE_THREAD == 0
        && let Some(vfs) = kernel.vfs()
    {
        if let Some(parent) = tasks.task_meta(thread, parent_task)
            && let Some(mut info) = vfs.proc_processes().process_info(parent.tgid)
        {
            info.fd_table = None;
            vfs.proc_processes().upsert(spawned.tgid, info);
        }
        if let Some(files) = &files {
            vfs.register_proc_files(spawned.tgid, files);
        }
    }

    if flags & CLONE_PARENT_SETTID != 0 {
        let _ = ctx.write_u32(a.parent_tid, tid);
    }
    if flags & CLONE_CHILD_SETTID != 0 {
        let _ = ctx.mm.copy_out(child_as, ctid, &tid.to_le_bytes());
    }
    if flags & CLONE_VFORK != 0 {
        kernel.record_vfork(parent_task, spawned.task);
    }

    let new_task = NewTask {
        owner: spawned.owner,
        thread_group: spawned.thread_group,
        address_space: child_as,
        files,
        fs_ctx,
    };
    let spawn = if flags & CLONE_THREAD == 0
        && !kernel.supervise_fork(ctx.thread_group, new_task.thread_group)
    {
        Err(new_task)
    } else {
        kernel.spawn(new_task)
    };
    if let Err(back) = spawn {
        kernel.cancel_vfork(parent_task);
        kernel.discard_task(back, thread);
        return Err(Errno::EAGAIN);
    }
    Ok(tid)
}
