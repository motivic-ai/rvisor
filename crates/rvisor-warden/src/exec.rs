//! Launch a separate process in a running sandbox's VFS, task tables, MM and network.
use std::collections::BTreeMap;
use std::sync::{Arc, RwLock, Weak, mpsc};
use std::time::{Duration, Instant};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{SIGKILL, SigInfo};
use rvisor_kernel_core::kind::{FsContext, ThreadGroup};
use rvisor_kernel_fs::{FdTable, OpenFlags, Vfs};
use rvisor_kernel_sys::{ElfLoadSpec, Executable, Kernel, NewTask, TaskExit};
use rvisor_kernel_table::{Handle, QuiescenceDomain, RegisteredThread};
use rvisor_kernel_task::TaskHandleSet;
use rvisor_protocol::{MAX_EXEC_OUTPUT_BYTES, WardenExec, WardenExecResult};

pub(crate) const EXEC_ENV_KIND: &str = "exec_env_v1";
const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
const READ_BATCH: usize = 16 * 1024;

#[derive(Clone)]
pub(crate) struct GuestExecutor {
    kernel: Weak<Kernel>,
    domain: Arc<QuiescenceDomain>,
    teardown: Arc<RwLock<bool>>,
    env: Arc<BTreeMap<String, String>>,
}

impl GuestExecutor {
    pub(crate) fn new(
        kernel: Weak<Kernel>,
        domain: Arc<QuiescenceDomain>,
        teardown: Arc<RwLock<bool>>,
        env: Vec<Vec<u8>>,
    ) -> Self {
        let env = env
            .into_iter()
            .filter_map(|v| {
                let v = String::from_utf8(v).ok()?;
                let (k, v) = v.split_once('=')?;
                Some((k.to_owned(), v.to_owned()))
            })
            .collect();
        Self {
            kernel,
            domain,
            teardown,
            env: Arc::new(env),
        }
    }

    pub(crate) fn exec(&self, req: WardenExec) -> WardenExecResult {
        match self.execute(req) {
            Ok(out) => out,
            Err(errno) => WardenExecResult::Failed {
                code: -errno.raw(),
                message: format!("sandbox exec: {errno:?}"),
            },
        }
    }

    fn execute(&self, req: WardenExec) -> Result<WardenExecResult, Errno> {
        req.validate().map_err(|_| Errno::EINVAL)?;
        // Acquire the teardown gate before registering a thread. Sleeping in a
        // host lock must never strand an online thread across a quiescent barrier.
        let active = self.teardown.read().unwrap_or_else(|e| e.into_inner());
        if !*active {
            return Err(Errno::ESRCH);
        }
        let k = self.kernel.upgrade().ok_or(Errno::ESRCH)?;
        let mut thread = self.domain.register();
        let vfs = k.vfs().ok_or(Errno::ENOSYS)?;
        let tasks = k.tasks();
        let init = tasks.init_thread_group();
        let init_task = tasks
            .thread_group_meta(&thread, init)
            .ok_or(Errno::ESRCH)?
            .leader;
        let handles = tasks.task_handles(&thread, init_task).ok_or(Errno::ESRCH)?;
        let ctx = vfs
            .fs_contexts()
            .clone_context(&thread, vfs.mounts(), handles.fs_context)?;
        let files = FdTable::with_default_limit();
        let readers = FdTable::with_default_limit();
        // Transfer the guest file table and fs context only once a task owns them.
        let mut owned = Some(files);
        let mut ctx_owned = true;
        let running = (|| {
            let files = owned.as_ref().unwrap();
            if let Some(wd) = &req.workdir {
                vfs.chdir(&thread, ctx, wd.as_bytes())?;
            }
            vfs.open(&thread, ctx, files, b"/dev/null", OpenFlags::RDONLY, 0)?;
            for _ in 0..2 {
                let (r, w) = vfs.create_pipe_files(&thread, 0)?;
                // Newly allocated private tables have room for all three stdio FDs.
                if let Err(e) = readers.alloc_fd(r.handle(), false) {
                    vfs.unpin_file(&thread, r);
                    vfs.unpin_file(&thread, w);
                    return Err(e);
                }
                if let Err(e) = files.alloc_fd(w.handle(), false) {
                    vfs.unpin_file(&thread, w);
                    return Err(e);
                }
            }
            let mut env = (*self.env).clone();
            env.extend(req.env);
            let path = env
                .entry("PATH".into())
                .or_insert_with(|| DEFAULT_PATH.into())
                .clone();
            let env: Vec<Vec<u8>> = env
                .into_iter()
                .map(|(k, v)| format!("{k}={v}").into_bytes())
                .collect();
            let mut argv: Vec<Vec<u8>> = req.argv.iter().map(|s| s.as_bytes().to_vec()).collect();
            let (exe, resolved) = resolve(vfs, &thread, ctx, &req.argv[0], &path, &mut argv)?;
            let argv: Vec<_> = argv.iter().map(Vec::as_slice).collect();
            let env: Vec<_> = env.iter().map(Vec::as_slice).collect();
            let mut spec = ElfLoadSpec::new(&argv, &env);
            spec.execfn = Some(resolved.as_bytes());
            spec.vdso_base = k.mm().vdso_base();
            (spec.hwcap, spec.hwcap2) = k.guest_hwcap();
            rvisor_kernel_core::host()
                .fill_random(&mut spec.random)
                .map_err(|_| Errno::EIO)?;
            let elf_mm = k.mm().elf_mm().ok_or(Errno::ENOSYS)?;
            let space = k
                .mm()
                .create_address_space(&thread)
                .map_err(|e| e.to_errno())?;
            let loaded = match exe.load(elf_mm, space, &spec) {
                Ok(l) => l,
                Err(e) => {
                    let _ = k.mm().put_address_space(&thread, space);
                    return Err(e);
                }
            };
            let child = tasks.spawn_exec_process(
                &thread,
                TaskHandleSet {
                    address_space: space,
                    fs_context: ctx,
                    credentials: handles.credentials,
                    namespace: handles.namespace,
                    ..Default::default()
                },
            );
            let mut child = match child {
                Ok(c) => c,
                Err(_) => {
                    let _ = k.mm().put_address_space(&thread, space);
                    return Err(Errno::ESRCH);
                }
            };
            loaded.install_into_task(tasks, &mut child.owner);
            tasks.set_comm_from_exec_path(child.owner.handle(), resolved.as_bytes());
            let registry = vfs.proc_processes();
            registry.set_exe(child.tgid, &resolved);
            registry.set_comm(child.tgid, resolved.rsplit('/').next().unwrap_or(&resolved));
            registry.set_cmdline(child.tgid, req.argv.clone());
            vfs.register_proc_files(child.tgid, files);
            let group = child.thread_group;
            let done = k.watch_supervised_exit(group);
            ctx_owned = false;
            let task = NewTask {
                owner: child.owner,
                thread_group: group,
                address_space: space,
                files: owned.take(),
                fs_ctx: Some(ctx),
            };
            if let Err(task) = k.spawn(task) {
                k.discard_task(task, &thread);
                return Err(Errno::EAGAIN);
            }
            Ok((group, done))
        })();
        if let Some(files) = owned {
            vfs.close_all_fds(&thread, &files);
        }
        if ctx_owned {
            vfs.unpin_fs_context(&thread, ctx);
        }
        let result = running.and_then(|(group, done)| {
            collect(&k, group, done, &readers, req.timeout_ms, &mut thread)
        });
        vfs.close_all_fds(&thread, &readers);
        result
    }
}

fn resolve<'a>(
    vfs: &'a Vfs,
    thread: &'a RegisteredThread,
    ctx: Handle<FsContext>,
    program: &str,
    path: &str,
    argv: &mut Vec<Vec<u8>>,
) -> Result<(Executable<'a>, String), Errno> {
    if program.contains('/') {
        return Executable::open(vfs, thread, ctx, program.as_bytes(), argv)
            .map(|exe| (exe, program.to_owned()));
    }
    let mut denied = false;
    for dir in path.split(':') {
        let file = if dir.is_empty() {
            program.to_owned()
        } else {
            format!("{dir}/{program}")
        };
        match Executable::open(vfs, thread, ctx, file.as_bytes(), argv) {
            Ok(exe) => return Ok((exe, file)),
            Err(Errno::EACCES) => denied = true,
            Err(Errno::ENOENT | Errno::ENOTDIR) => {}
            Err(e) => return Err(e),
        }
    }
    Err(if denied { Errno::EACCES } else { Errno::ENOENT })
}

fn kill_tree(k: &Kernel, root: Handle<ThreadGroup>, thread: &RegisteredThread) {
    let mut groups = vec![root];
    let mut i = 0;
    while i < groups.len() {
        let tg = groups[i];
        // Queue the fatal signal before inspecting the group's children.
        let _ = k
            .tasks()
            .queue_group_signal(tg, SIGKILL, SigInfo::default(), thread);
        if let Some(children) = k.tasks().thread_group_children(tg) {
            groups.extend(children);
        }
        k.vcpus().kick_thread_group(k.tasks(), tg);
        i += 1;
    }
}

fn drain(
    vfs: &Vfs,
    thread: &RegisteredThread,
    readers: &FdTable,
    fd: u32,
    buf: &mut Vec<u8>,
) -> Result<bool, Errno> {
    let mut tmp = [0u8; READ_BATCH];
    match vfs.read(thread, readers, fd, &mut tmp) {
        Ok(n) if n > 0 => {
            if n > MAX_EXEC_OUTPUT_BYTES.saturating_sub(buf.len()) {
                return Err(Errno::E2BIG);
            }
            buf.extend_from_slice(&tmp[..n]);
            Ok(true)
        }
        Ok(_) | Err(Errno::EAGAIN) => Ok(false),
        Err(e) => Err(e),
    }
}

fn collect(
    k: &Kernel,
    group: Handle<ThreadGroup>,
    done: mpsc::Receiver<TaskExit>,
    readers: &FdTable,
    timeout: Option<u64>,
    thread: &mut RegisteredThread,
) -> Result<WardenExecResult, Errno> {
    let start = Instant::now();
    let timeout = timeout.map(Duration::from_millis);
    let vfs = k.vfs().ok_or(Errno::ENOSYS)?;
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut exit = None;
    loop {
        let result = (|| {
            if timeout.is_some_and(|limit| start.elapsed() >= limit) {
                return Err(Errno(110));
            }
            let a = drain(vfs, thread, readers, 0, &mut stdout)?;
            let b = drain(vfs, thread, readers, 1, &mut stderr)?;
            Ok(a || b)
        })();
        match result {
            Err(e) => {
                kill_tree(k, group, thread);
                return Err(e);
            }
            Ok(true) => {
                thread.quiesce();
                continue;
            }
            Ok(false) => {}
        }
        if let Some(exit) = exit {
            let code = match exit {
                TaskExit::Exited(c) | TaskExit::GroupExited(c) => c,
                TaskExit::Signaled { signo, .. } => 128 + signo,
            };
            return Ok(WardenExecResult::Exited {
                exit_code: code,
                stdout,
                stderr,
            });
        }
        match thread.while_offline(|| done.recv_timeout(Duration::from_millis(1))) {
            Ok(v) => exit = Some(v),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err(Errno::EIO),
        }
    }
}
