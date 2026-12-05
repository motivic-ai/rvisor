//! Launch a separate process in a running sandbox's VFS, task tables, MM and network.
//!
//! Provides both synchronous buffered execution ([`GuestExecutor`]) and managed
//! fire-and-forget / live-streaming execution ([`ExecManager`], [`ExecHandle`]).

mod manager;
mod output_ring;
mod types;

pub use manager::{
    ExecHandle, ExecManager, ExecStreamReceiver, MAX_ACTIVE_EXECS, MAX_RETAINED_COMPLETED,
};
pub use types::{
    ExecError, ExecId, ExecOutputChunk, ExecOutputSlice, ExecOutputStream, ExecStartOptions,
    ExecState, ExecStatus, ExecStreamEvent, MAX_OUTPUT_BUFFER_BYTES, MIN_OUTPUT_BUFFER_BYTES,
};

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock, RwLockReadGuard, Weak, mpsc};
use std::time::{Duration, Instant};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::SigInfo;
use rvisor_kernel_core::kind::{FsContext, ThreadGroup};
use rvisor_kernel_fs::{FdTable, OpenFlags, Vfs};
use rvisor_kernel_sys::{ElfLoadSpec, Executable, Kernel, NewTask, TaskExit};
use rvisor_kernel_table::{Handle, QuiescenceDomain, RegisteredThread};
use rvisor_kernel_task::TaskHandleSet;
use rvisor_protocol::{MAX_EXEC_OUTPUT_BYTES, RuntimeExec, RuntimeExecResult};

pub(crate) const EXEC_ENV_KIND: &str = "exec_env_v1";
const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
pub(crate) const READ_BATCH: usize = 16 * 1024;
pub(crate) const ECANCELED: Errno = Errno(125);
pub(crate) const KILL_REAP_WAIT: Duration = Duration::from_secs(2);

pub(crate) struct ActiveExec<'a>(&'a AtomicUsize);

impl Drop for ActiveExec<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

/// Newly spawned guest exec process with its stdio reader pipe table and exit channel.
pub(crate) struct SpawnedExec {
    pub(crate) group: Handle<ThreadGroup>,
    pub(crate) pid: u32,
    pub(crate) done: mpsc::Receiver<TaskExit>,
    pub(crate) readers: Arc<FdTable>,
}

/// With a watch, `timeout_ms` bounds the time without `progress` changing, and `cancelled`
/// ends the command with `-ECANCELED`. Both run on the executor's registered thread about
/// every 100 ms: they must return at once and not wait on anything that can wait for the guest.
pub(crate) struct ExecWatch<'a> {
    pub progress: &'a dyn Fn() -> u64,
    pub cancelled: &'a dyn Fn() -> bool,
}

#[derive(Clone)]
pub(crate) struct GuestExecutor {
    kernel: Weak<Kernel>,
    domain: Arc<QuiescenceDomain>,
    teardown: Arc<RwLock<bool>>,
    env: Arc<BTreeMap<String, String>>,
    exited: Arc<AtomicBool>,
    active_execs: Arc<AtomicUsize>,
}

impl GuestExecutor {
    pub(crate) fn new(
        kernel: Weak<Kernel>,
        domain: Arc<QuiescenceDomain>,
        teardown: Arc<RwLock<bool>>,
        env: Vec<Vec<u8>>,
        exited: Arc<AtomicBool>,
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
            exited,
            active_execs: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub(crate) fn is_exited(&self) -> bool {
        self.exited.load(Ordering::Acquire)
    }

    pub(crate) fn try_acquire_teardown(&self) -> Result<RwLockReadGuard<'_, bool>, Errno> {
        let active = match self.teardown.try_read() {
            Ok(active) => active,
            Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return Err(Errno::EBUSY),
        };
        if !*active {
            return Err(Errno::ESRCH);
        }
        Ok(active)
    }

    pub(crate) fn track_active_exec(&self) -> ActiveExec<'_> {
        self.active_execs.fetch_add(1, Ordering::AcqRel);
        ActiveExec(&self.active_execs)
    }

    pub(crate) fn active_exec_count(&self) -> usize {
        self.active_execs.load(Ordering::Acquire)
    }

    pub(crate) fn upgrade_kernel(&self) -> Option<Arc<Kernel>> {
        self.kernel.upgrade()
    }

    pub(crate) fn register_thread(&self) -> RegisteredThread {
        self.domain.register()
    }

    pub(crate) fn signal_group(
        &self,
        group: Handle<ThreadGroup>,
        signo: i32,
    ) -> Result<(), ExecError> {
        let _active = match self.try_acquire_teardown() {
            Ok(guard) => guard,
            Err(Errno::ESRCH) => return Ok(()),
            Err(e) => return Err(ExecError::from_errno(e)),
        };
        let Some(k) = self.kernel.upgrade() else {
            return Ok(());
        };
        let thread = self.domain.register();
        match k
            .tasks()
            .queue_group_signal(group, signo, SigInfo::default(), &thread)
        {
            Ok(_) => {
                k.vcpus().kick_thread_group(k.tasks(), group);
                Ok(())
            }
            Err(Errno::ESRCH) => Ok(()),
            Err(e) => Err(ExecError::from_errno(e)),
        }
    }

    pub(crate) fn kill_all(&self) {
        if let Some(kernel) = self.kernel.upgrade() {
            kernel.kill_all(&self.domain.register());
        }
    }

    pub(crate) fn exec(&self, req: RuntimeExec) -> RuntimeExecResult {
        self.exec_at(req, Instant::now(), None)
    }

    pub(crate) fn exec_watched(
        &self,
        req: RuntimeExec,
        watch: &ExecWatch<'_>,
    ) -> RuntimeExecResult {
        self.exec_at(req, Instant::now(), Some(watch))
    }

    pub(crate) fn exec_at(
        &self,
        req: RuntimeExec,
        admitted_at: Instant,
        watch: Option<&ExecWatch<'_>>,
    ) -> RuntimeExecResult {
        match self.execute(req, admitted_at, watch) {
            Ok(out) => out,
            Err(errno) => RuntimeExecResult::Failed {
                code: -errno.raw(),
                message: format!(
                    "sandbox exec: {}",
                    std::io::Error::from_raw_os_error(errno.raw())
                ),
            },
        }
    }

    /// Spawn a guest exec process into `k` on an already-registered `thread` while
    /// the caller holds the teardown gate read lock.
    pub(crate) fn spawn_process(
        &self,
        k: &Arc<Kernel>,
        thread: &RegisteredThread,
        req: RuntimeExec,
    ) -> Result<SpawnedExec, Errno> {
        let vfs = k.vfs().ok_or(Errno::ENOSYS)?;
        let tasks = k.tasks();
        let init = tasks.init_thread_group();
        let init_task = tasks
            .thread_group_meta(thread, init)
            .ok_or(Errno::ESRCH)?
            .leader;
        let handles = tasks.task_handles(thread, init_task).ok_or(Errno::ESRCH)?;
        let nofile = tasks
            .rlimit(init, rvisor_kernel_task::resources::RLIMIT_NOFILE)?
            .cur;
        let ctx = vfs
            .fs_contexts()
            .clone_context(thread, vfs.mounts(), handles.fs_context)?;
        let files = FdTable::new(nofile.min(u32::MAX as u64) as u32);
        let readers = FdTable::with_default_limit();
        // Transfer the guest file table and fs context only once a task owns them.
        let mut owned = Some(files);
        let mut ctx_owned = true;
        let running = (|| {
            let files = owned.as_ref().unwrap();
            if let Some(wd) = &req.workdir {
                vfs.chdir(thread, ctx, wd.as_bytes())?;
            }
            vfs.open(thread, ctx, files, b"/dev/null", OpenFlags::RDONLY, 0)?;
            for _ in 0..2 {
                let (r, w) = vfs.create_pipe_files(thread, 0)?;
                // Newly allocated private tables have room for all three stdio FDs.
                if let Err(e) = readers.alloc_fd(r.handle(), false) {
                    vfs.unpin_file(thread, r);
                    vfs.unpin_file(thread, w);
                    return Err(e);
                }
                if let Err(e) = files.alloc_fd(w.handle(), false) {
                    vfs.unpin_file(thread, w);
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
            let (exe, resolved) = resolve(vfs, thread, ctx, &req.argv[0], &path, &mut argv)?;
            let argv: Vec<_> = argv.iter().map(Vec::as_slice).collect();
            let env: Vec<_> = env.iter().map(Vec::as_slice).collect();
            let mut spec = ElfLoadSpec::new(&argv, &env);
            k.apply_exec_stack_limit(init, &mut spec);
            spec.execfn = Some(resolved.as_bytes());
            spec.vdso_base = k.mm().vdso_base();
            (spec.hwcap, spec.hwcap2) = k.guest_hwcap();
            rvisor_kernel_core::host()
                .fill_random(&mut spec.random)
                .map_err(|_| Errno::EIO)?;
            let elf_mm = k.mm().elf_mm().ok_or(Errno::ENOSYS)?;
            let space = k
                .mm()
                .create_address_space(thread)
                .map_err(|e| e.to_errno())?;
            let loaded = match exe.load(elf_mm, space, &spec) {
                Ok(l) => l,
                Err(e) => {
                    let _ = k.mm().put_address_space(thread, space);
                    return Err(e);
                }
            };
            let child = tasks.spawn_exec_process(
                thread,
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
                    let _ = k.mm().put_address_space(thread, space);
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
            let pid = child.tgid;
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
                k.discard_task(task, thread);
                return Err(Errno::EAGAIN);
            }
            Ok((group, pid, done))
        })();
        if let Some(files) = owned {
            vfs.close_all_fds(thread, &files);
        }
        if ctx_owned {
            vfs.unpin_fs_context(thread, ctx);
        }
        match running {
            Ok((group, pid, done)) => Ok(SpawnedExec {
                group,
                pid,
                done,
                readers,
            }),
            Err(e) => {
                vfs.close_all_fds(thread, &readers);
                Err(e)
            }
        }
    }

    fn execute(
        &self,
        req: RuntimeExec,
        admitted_at: Instant,
        watch: Option<&ExecWatch<'_>>,
    ) -> Result<RuntimeExecResult, Errno> {
        req.validate().map_err(|_| Errno::EINVAL)?;
        let timeout = Duration::from_millis(req.timeout_ms);
        let mut deadline = admitted_at + timeout;
        if Instant::now() >= deadline {
            return Err(Errno::ETIMEDOUT);
        }
        // Acquire the teardown gate before registering a thread. Sleeping in a
        // host lock must never strand an online thread across a quiescent barrier.
        let _active = self.try_acquire_teardown()?;
        let _active_exec = self.track_active_exec();
        let k = self.kernel.upgrade().ok_or(Errno::ESRCH)?;
        let mut thread = self.domain.register();
        if watch.is_some_and(|w| (w.cancelled)()) {
            return Err(ECANCELED);
        }
        let mut sample = watch.map(|w| {
            (
                w,
                (w.progress)(),
                Instant::now() + Duration::from_millis(100),
            )
        });
        let mut check_deadline = || {
            let now = Instant::now();
            if let Some((w, previous, next)) = &mut sample
                && (now >= *next || now >= deadline)
            {
                if (w.cancelled)() {
                    return Err(ECANCELED);
                }
                let progress = (w.progress)();
                if *previous != progress {
                    deadline = now + timeout;
                }
                *previous = progress;
                *next = Instant::now() + Duration::from_millis(100);
            }
            if now >= deadline {
                return Err(Errno::ETIMEDOUT);
            }
            Ok(())
        };
        let vfs = k.vfs().ok_or(Errno::ENOSYS)?;
        let spawned = self.spawn_process(&k, &thread, req)?;
        let result = collect(
            vfs,
            &spawned.done,
            &spawned.readers,
            &mut check_deadline,
            &self.exited,
            &mut thread,
        );
        vfs.close_all_fds(&thread, &spawned.readers);
        k.finish_supervised(spawned.group, result.is_err(), &thread);
        if result.is_err() && !self.exited.load(Ordering::Acquire) {
            let reap_deadline = Instant::now() + KILL_REAP_WAIT;
            thread.while_offline(|| {
                while !self.exited.load(Ordering::Acquire) {
                    let rem = reap_deadline.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        break;
                    }
                    match spawned.done.recv_timeout(rem.min(Duration::from_millis(5))) {
                        Ok(_) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                    }
                }
                // When no other exec is active, wait for killed descendants to clear
                // `has_supervised` so an immediate follow-up snapshot succeeds.
                while self.active_execs.load(Ordering::Acquire) == 1
                    && k.has_supervised_commands()
                    && !self.exited.load(Ordering::Acquire)
                    && Instant::now() < reap_deadline
                {
                    std::thread::sleep(Duration::from_millis(1));
                }
            });
        }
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

enum ReadResult {
    Data,
    Empty,
    Eof,
}

fn drain(
    vfs: &Vfs,
    thread: &RegisteredThread,
    readers: &FdTable,
    fd: u32,
    buf: &mut Vec<u8>,
) -> Result<ReadResult, Errno> {
    let mut tmp = [0u8; READ_BATCH];
    match vfs.read(thread, readers, fd, &mut tmp) {
        Ok(n) if n > 0 => {
            if n > MAX_EXEC_OUTPUT_BYTES.saturating_sub(buf.len()) {
                return Err(Errno::E2BIG);
            }
            buf.extend_from_slice(&tmp[..n]);
            Ok(ReadResult::Data)
        }
        Ok(_) => Ok(ReadResult::Eof),
        Err(Errno::EAGAIN) => Ok(ReadResult::Empty),
        Err(e) => Err(e),
    }
}

fn collect(
    vfs: &Vfs,
    done: &mpsc::Receiver<TaskExit>,
    readers: &FdTable,
    check_deadline: &mut impl FnMut() -> Result<(), Errno>,
    exited: &AtomicBool,
    thread: &mut RegisteredThread,
) -> Result<RuntimeExecResult, Errno> {
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut exit = None;
    loop {
        if exited.load(Ordering::Acquire) {
            return Err(Errno::ESRCH);
        }
        check_deadline()?;
        let out = drain(vfs, thread, readers, 0, &mut stdout)?;
        let err = drain(vfs, thread, readers, 1, &mut stderr)?;
        if matches!(out, ReadResult::Data) || matches!(err, ReadResult::Data) {
            thread.quiesce();
            continue;
        }
        if let Some(exit) = exit {
            if matches!((out, err), (ReadResult::Eof, ReadResult::Eof)) {
                let code = match exit {
                    TaskExit::Exited(c) | TaskExit::GroupExited(c) => c,
                    TaskExit::Signaled { signo, .. } => 128 + signo,
                };
                return Ok(RuntimeExecResult::Exited {
                    exit_code: code,
                    stdout,
                    stderr,
                });
            }
            // A descendant can inherit a pipe after the command leader exits.
            thread.while_offline(|| std::thread::sleep(Duration::from_millis(1)));
        } else {
            match thread.while_offline(|| done.recv_timeout(Duration::from_millis(1))) {
                Ok(v) => exit = Some(v),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err(Errno::EIO),
            }
        }
    }
}

#[cfg(all(
    test,
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#[path = "tests.rs"]
mod tests;
