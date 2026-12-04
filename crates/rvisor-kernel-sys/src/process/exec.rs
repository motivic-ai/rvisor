//! `execve` / `execveat` implementation, `#!` script resolution, and VFS executable loading.

use std::sync::Arc;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::fcntl::{AT_EMPTY_PATH, AT_FDCWD, AT_SYMLINK_NOFOLLOW};
use rvisor_kernel_abi::signal::{SIGKILL, SIGSEGV};
use rvisor_kernel_core::kind::{AddressSpace, FileContent, FsContext};
use rvisor_kernel_fs::abi::{FD_CLOEXEC, is_reg, is_symlink};
use rvisor_kernel_fs::{
    FdTable, LookupFlags, MountFlags, OpenFlags, PathHandle, PinnedFile, PinnedPath, Vfs,
};
use rvisor_kernel_mm::VmaOrigin;
use rvisor_kernel_table::{Handle, RegisteredThread};

use crate::elf::{ElfImage, ElfLoadSpec, ElfMm, InterpResolver, LoadedElf, load_elf64};
use crate::script::{self, BINPRM_BUF_SIZE, Shebang};
use crate::sys::_fs::with_at;
use crate::{SyscallCtx, SyscallOutcome};

/// Upper bound on the bytes of `argv` + `envp` strings (Linux `ARG_MAX` default).
const ARG_MAX: usize = 2 * 1024 * 1024;
/// Longest single `argv` / `envp` string with its NUL (Linux `MAX_ARG_STRLEN`).
const MAX_ARG_STRLEN: usize = 32 * 4096;
/// Upper bound on an executable image read into memory.
const MAX_EXEC_IMAGE: usize = 256 * 1024 * 1024;
const PATH_MAX: usize = 4096;
/// `#!` scripts one `execve` may chain through (Linux `exec_binprm` allows five rewrites).
const MAX_SCRIPT_DEPTH: usize = 5;

fn read_string_array(
    ctx: &SyscallCtx<'_>,
    ptr: u64,
    total: &mut usize,
) -> Result<Vec<Vec<u8>>, Errno> {
    let mut out = Vec::new();
    if ptr == 0 {
        return Ok(out);
    }
    for i in 0u64.. {
        let mut b = [0u8; 8];
        ctx.copy_in(ptr.checked_add(i * 8).ok_or(Errno::EFAULT)?, &mut b)?;
        let p = u64::from_le_bytes(b);
        if p == 0 {
            break;
        }
        let s = ctx
            .read_c_string(p, MAX_ARG_STRLEN - 1)
            .map_err(|e| match e {
                Errno::ENAMETOOLONG => Errno::E2BIG,
                e => e,
            })?;
        *total = total.saturating_add(s.len() + 1 + 8);
        if *total > ARG_MAX {
            return Err(Errno::E2BIG);
        }
        out.push(s);
    }
    Ok(out)
}

/// An executable (or interpreter) opened for loading: a `#!` script keeps only
/// its first line; an ELF image is mapped from its `FileContent` when the
/// filesystem has one, else read whole through the VFS.
struct ExecFile {
    scratch: Arc<FdTable>,
    head: [u8; BINPRM_BUF_SIZE],
    content: Option<Handle<FileContent>>,
    bytes: Vec<u8>,
}

impl ExecFile {
    fn open(
        vfs: &Vfs,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
        nofollow: bool,
    ) -> Result<Self, Errno> {
        let flags = if nofollow {
            LookupFlags::EMPTY
        } else {
            LookupFlags::FOLLOW_LAST_SYMLINK
        };
        let target = vfs.lookup_path(thread, fs_ctx, path, flags)?;
        Self::from_path(vfs, thread, fs_ctx, target)
    }

    /// Linux `may_open` + `do_open_execat`: only a regular file with an execute
    /// bit (the guest is root) is opened, so a FIFO or device is never opened.
    fn from_path(
        vfs: &Vfs,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        target: PinnedPath,
    ) -> Result<Self, Errno> {
        let mode = vfs
            .mounts()
            .get_fs_for_thread(thread, target.mount)
            .ok_or(Errno::ENOENT)
            .and_then(|fs| fs.stat_inode(target.inode))
            .map(|st| st.mode);
        let noexec = {
            let pin = thread.pin();
            vfs.mounts()
                .meta_lockfree(&pin, target.mount)
                .is_some_and(|m| MountFlags(m.flags).contains(MountFlags::NOEXEC))
        };
        let refused = match mode {
            Err(e) => Some(e),
            Ok(m) if is_symlink(m) => Some(Errno::ELOOP),
            Ok(m) if !is_reg(m) || m & 0o111 == 0 => Some(Errno::EACCES),
            // Linux `path_noexec`.
            Ok(_) if noexec => Some(Errno::EACCES),
            Ok(_) => None,
        };
        if let Some(e) = refused {
            vfs.unpin_path(thread, target);
            return Err(e);
        }
        let file = vfs.open_pinned_path(thread, fs_ctx, target, OpenFlags::RDONLY)?;
        Self::from_file(vfs, thread, file)
    }

    /// Open the file descriptor `fd` refers to afresh (`AT_EMPTY_PATH`), so an
    /// `O_PATH` or write-only descriptor can be executed.
    fn reopen(
        vfs: &Vfs,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        fd_table: &FdTable,
        fd: i32,
    ) -> Result<Self, Errno> {
        let fd = u32::try_from(fd).map_err(|_| Errno::EBADF)?;
        let pinned = fd_table.get_and_pin(thread, vfs.file_table(), fd)?;
        let meta = {
            let pin = thread.pin();
            vfs.file_table().meta_lockfree(&pin, pinned.handle())
        };
        // The file pin keeps the dentry alive until `pin_path` takes its own pins.
        let path = match meta {
            None => Err(Errno::EBADF),
            Some(m) if !m.mount.is_valid() => Err(Errno::EACCES),
            Some(m) => vfs
                .mounts()
                .pin_path(
                    thread,
                    PathHandle {
                        mount: m.mount,
                        dentry: m.dentry,
                        inode: m.inode,
                    },
                )
                .ok_or(Errno::ENOENT),
        };
        vfs.unpin_file(thread, pinned);
        Self::from_path(vfs, thread, fs_ctx, path?)
    }

    fn from_file(vfs: &Vfs, thread: &RegisteredThread, file: PinnedFile) -> Result<Self, Errno> {
        let scratch = FdTable::new(4);
        let fd = match scratch.alloc_fd(file.handle(), false) {
            Ok(fd) => fd,
            Err(e) => {
                vfs.unpin_file(thread, file);
                return Err(e);
            }
        };
        let mut exe = Self {
            scratch,
            head: [0; BINPRM_BUF_SIZE],
            content: None,
            bytes: Vec::new(),
        };
        match exe.load(vfs, thread, fd) {
            Ok(()) => Ok(exe),
            Err(e) => {
                exe.close(vfs, thread);
                Err(e)
            }
        }
    }

    fn load(&mut self, vfs: &Vfs, thread: &RegisteredThread, fd: u32) -> Result<(), Errno> {
        let mut n = 0;
        while n < self.head.len() {
            match vfs.pread(thread, &self.scratch, fd, n as u64, &mut self.head[n..])? {
                0 => break,
                read => n += read,
            }
        }
        if self.script().is_some() {
            return Ok(());
        }
        match vfs.file_content_for_fd(thread, &self.scratch, fd) {
            Ok(Some(fc)) => {
                self.content = Some(fc);
                Ok(())
            }
            _ => self.read_all(vfs, thread, fd),
        }
    }

    fn read_all(&mut self, vfs: &Vfs, thread: &RegisteredThread, fd: u32) -> Result<(), Errno> {
        let mut chunk = vec![0u8; 1 << 20];
        loop {
            match vfs.pread(
                thread,
                &self.scratch,
                fd,
                self.bytes.len() as u64,
                &mut chunk,
            )? {
                0 => return Ok(()),
                n => {
                    self.bytes.extend_from_slice(&chunk[..n]);
                    if self.bytes.len() > MAX_EXEC_IMAGE {
                        return Err(Errno::ENOMEM);
                    }
                }
            }
        }
    }

    fn script(&self) -> Option<Result<Shebang<'_>, Errno>> {
        script::parse(&self.head)
    }

    /// Name of the opened file's directory entry.
    fn name(&self, vfs: &Vfs, thread: &RegisteredThread) -> Option<Vec<u8>> {
        let path = self.path(vfs, thread)?;
        Some(path.rsplit('/').next()?.as_bytes().to_vec())
    }

    /// Absolute path of the opened file, as `/proc/<pid>/exe` shows it.
    fn path(&self, vfs: &Vfs, thread: &RegisteredThread) -> Option<String> {
        let (_, file) = *self.scratch.list_open_fds().first()?;
        let meta = {
            let pin = thread.pin();
            vfs.file_table().meta_lockfree(&pin, file)?
        };
        vfs.mounts()
            .resolve_dentry_path(thread, meta.mount, meta.dentry)
    }

    fn origin(&self, vfs: &Vfs, thread: &RegisteredThread) -> Option<Arc<VmaOrigin>> {
        let (fd, _) = *self.scratch.list_open_fds().first()?;
        vfs.vma_origin_for_fd(thread, &self.scratch, fd, false, None)
            .ok()?
            .map(Arc::new)
    }

    fn image(&self) -> ElfImage<'_> {
        match self.content {
            Some(fc) => ElfImage::Content(fc),
            None => ElfImage::Bytes(&self.bytes),
        }
    }

    fn close(self, vfs: &Vfs, thread: &RegisteredThread) {
        vfs.close_all_fds(thread, &self.scratch);
    }
}

/// Resolves `PT_INTERP` through the exec'ing task's VFS view.
struct VfsInterp<'a> {
    vfs: &'a Vfs,
    thread: &'a RegisteredThread,
    fs_ctx: Handle<FsContext>,
    file: Option<ExecFile>,
}

impl InterpResolver for VfsInterp<'_> {
    fn open_interp(&mut self, path: &[u8]) -> Result<ElfImage<'_>, Errno> {
        self.open_interp_with_origin(path).map(|(img, _)| img)
    }

    fn open_interp_with_origin(
        &mut self,
        path: &[u8],
    ) -> Result<(ElfImage<'_>, Option<Arc<VmaOrigin>>), Errno> {
        if let Some(old) = self.file.take() {
            old.close(self.vfs, self.thread);
        }
        let file = ExecFile::open(self.vfs, self.thread, self.fs_ctx, path, false)?;
        let origin = file.origin(self.vfs, self.thread);
        Ok((self.file.insert(file).image(), origin))
    }
}

/// What `execveat` was asked to run.
#[derive(Copy, Clone)]
pub struct ExecTarget {
    pub dirfd: i32,
    pub path_ptr: u64,
    pub flags: u32,
}

/// An executable opened through a task's VFS view, ready to load (the warden's
/// cold boot), `#!` scripts resolved as `execve` resolves them.
pub struct Executable<'a> {
    vfs: &'a Vfs,
    thread: &'a RegisteredThread,
    fs_ctx: Handle<FsContext>,
    file: Option<ExecFile>,
}

impl<'a> Executable<'a> {
    pub fn open(
        vfs: &'a Vfs,
        thread: &'a RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
        argv: &mut Vec<Vec<u8>>,
    ) -> Result<Self, Errno> {
        let image = ExecImage {
            exe: ExecFile::open(vfs, thread, fs_ctx, path, false)?,
            filename: path.to_vec(),
            comm: None,
            inaccessible: false,
        };
        if argv.is_empty() {
            argv.push(path.to_vec());
        }
        let file = if image.exe.script().is_some() {
            let mut rewritten = argv.clone();
            let file = resolve_scripts(vfs, thread, fs_ctx, image, &mut rewritten)?;
            *argv = rewritten;
            file
        } else {
            image.exe
        };
        Ok(Self {
            vfs,
            thread,
            fs_ctx,
            file: Some(file),
        })
    }

    /// Load it and its `PT_INTERP` into the empty address space `new_as`.
    pub fn load(
        self,
        elf_mm: &dyn ElfMm,
        new_as: Handle<AddressSpace>,
        spec: &ElfLoadSpec<'_>,
    ) -> Result<LoadedElf, Errno> {
        let mut spec = spec.clone();
        if spec.exe_origin.is_none() {
            spec.exe_origin = self
                .file
                .as_ref()
                .and_then(|f| f.origin(self.vfs, self.thread));
        }
        let mut interp = VfsInterp {
            vfs: self.vfs,
            thread: self.thread,
            fs_ctx: self.fs_ctx,
            file: None,
        };
        let image = self
            .file
            .as_ref()
            .map(ExecFile::image)
            .ok_or(Errno::ENOEXEC)?;
        let res = load_elf64(elf_mm, self.thread, new_as, image, &mut interp, &spec);
        if let Some(f) = interp.file.take() {
            f.close(self.vfs, self.thread);
        }
        res.map_err(|e| e.errno())
    }
}

impl Drop for Executable<'_> {
    fn drop(&mut self) {
        if let Some(f) = self.file.take() {
            f.close(self.vfs, self.thread);
        }
    }
}

/// `execve(path, argv, envp)`.
pub fn do_execve(
    ctx: &mut SyscallCtx<'_>,
    path_ptr: u64,
    argv_ptr: u64,
    envp_ptr: u64,
) -> SyscallOutcome {
    let target = ExecTarget {
        dirfd: AT_FDCWD,
        path_ptr,
        flags: 0,
    };
    do_execveat(ctx, target, argv_ptr, envp_ptr)
}

/// `execveat(dirfd, path, argv, envp, flags)`.
pub fn do_execveat(
    ctx: &mut SyscallCtx<'_>,
    target: ExecTarget,
    argv_ptr: u64,
    envp_ptr: u64,
) -> SyscallOutcome {
    match execve_inner(ctx, target, argv_ptr, envp_ptr) {
        Ok(()) => {
            ctx.fp_restored = true;
            SyscallOutcome::NoWriteReturn
        }
        Err(e) => SyscallOutcome::Error(e),
    }
}

/// The opened executable and the names Linux keeps in `struct linux_binprm`.
struct ExecImage {
    exe: ExecFile,
    /// `bprm->filename`: `AT_EXECFN`, and what a `#!` interpreter is handed.
    filename: Vec<u8>,
    /// `None`: Linux 6.14+ `comm_from_dentry`, the name of the file finally run.
    comm: Option<Vec<u8>>,
    /// `filename` names a close-on-exec descriptor, which no interpreter could open.
    inaccessible: bool,
}

/// Linux `alloc_bprm` + `do_open_execat`: resolve and open the `execveat` target.
fn open_exec_target(
    ctx: &SyscallCtx<'_>,
    vfs: &Vfs,
    fs_ctx: Handle<FsContext>,
    target: ExecTarget,
) -> Result<ExecImage, Errno> {
    let ExecTarget {
        dirfd,
        path_ptr,
        flags,
    } = target;
    let path = ctx.read_c_string(path_ptr, PATH_MAX)?;
    if path.is_empty() && flags & AT_EMPTY_PATH == 0 {
        return Err(Errno::ENOENT);
    }
    if flags & !(AT_EMPTY_PATH | AT_SYMLINK_NOFOLLOW) != 0 {
        return Err(Errno::EINVAL);
    }
    let thread: &RegisteredThread = ctx.thread;
    let by_fd = dirfd != AT_FDCWD && path.first() != Some(&b'/');
    let exe = match (by_fd, path.is_empty()) {
        (true, true) => {
            let fd_table = ctx.fd_table.ok_or(Errno::EBADF)?;
            ExecFile::reopen(vfs, thread, fs_ctx, fd_table, dirfd)?
        }
        (false, true) => ExecFile::open(vfs, thread, fs_ctx, b".", false)?,
        _ => with_at(ctx, dirfd, &path, |vfs, at| {
            let nofollow = flags & AT_SYMLINK_NOFOLLOW != 0;
            ExecFile::open(vfs, thread, at, &path, nofollow)
        })?,
    };
    if !by_fd {
        return Ok(ExecImage {
            exe,
            comm: Some(path.rsplit(|&b| b == b'/').next().unwrap_or(&path).to_vec()),
            filename: path,
            inaccessible: false,
        });
    }
    let mut filename = format!("/dev/fd/{dirfd}").into_bytes();
    let comm = (!path.is_empty()).then(|| {
        filename.push(b'/');
        filename.extend_from_slice(&path);
        path.rsplit(|&b| b == b'/').next().unwrap_or(&path).to_vec()
    });
    let cloexec = ctx
        .fd_table
        .and_then(|t| t.get_fd_flags(dirfd as u32).ok())
        .is_some_and(|f| f & FD_CLOEXEC != 0);
    Ok(ExecImage {
        exe,
        filename,
        comm,
        inaccessible: cloexec,
    })
}

/// Linux `binfmt_script`: while `exe` is a `#!` script, open its interpreter in
/// its place and rewrite `argv` to `interp [arg] script argv[1..]`.
fn resolve_scripts(
    vfs: &Vfs,
    thread: &RegisteredThread,
    fs_ctx: Handle<FsContext>,
    image: ExecImage,
    argv: &mut Vec<Vec<u8>>,
) -> Result<ExecFile, Errno> {
    let ExecImage {
        mut exe,
        filename: mut script,
        inaccessible,
        ..
    } = image;
    for depth in 0.. {
        let line = match exe.script() {
            None => break,
            Some(Ok(_)) if inaccessible => Err(Errno::ENOENT),
            Some(line) => line.map(|l| (l.interp.to_vec(), l.arg.map(<[u8]>::to_vec))),
        };
        let next = line.and_then(|(interp, arg)| {
            // Linux opens an empty name as the working directory, which is EACCES.
            let path = if interp.is_empty() { b"." } else { &interp[..] };
            let file = ExecFile::open(vfs, thread, fs_ctx, path, false)?;
            Ok((interp, arg, file))
        });
        exe.close(vfs, thread);
        let (interp, arg, file) = next?;
        if depth == MAX_SCRIPT_DEPTH {
            file.close(vfs, thread);
            return Err(Errno::ELOOP);
        }
        *argv = [interp.clone()]
            .into_iter()
            .chain(arg)
            .chain([std::mem::replace(&mut script, interp)])
            .chain(argv.drain(..).skip(1))
            .collect();
        exe = file;
    }
    Ok(exe)
}

fn execve_inner(
    ctx: &mut SyscallCtx<'_>,
    target: ExecTarget,
    argv_ptr: u64,
    envp_ptr: u64,
) -> Result<(), Errno> {
    let kernel = ctx.kernel.ok_or(Errno::ENOSYS)?;
    let (vfs, fs_ctx) = match (kernel.vfs(), ctx.fs_ctx) {
        (Some(v), Some(f)) => (v, f),
        _ => return Err(Errno::ENOENT),
    };
    let image = open_exec_target(ctx, vfs, fs_ctx, target)?;
    let mut total = 0usize;
    let strings = read_string_array(ctx, argv_ptr, &mut total)
        .and_then(|argv| Ok((argv, read_string_array(ctx, envp_ptr, &mut total)?)));
    let (mut argv, envp) = match strings {
        Ok(s) => s,
        Err(e) => {
            image.exe.close(vfs, ctx.thread);
            return Err(e);
        }
    };
    if argv.is_empty() {
        argv.push(Vec::new());
    }
    let (path, comm) = (image.filename.clone(), image.comm.clone());
    let exe = resolve_scripts(vfs, ctx.thread, fs_ctx, image, &mut argv)?;
    let exe_path = exe.path(vfs, ctx.thread);
    let comm = comm
        .or_else(|| exe.name(vfs, ctx.thread))
        .unwrap_or_default();
    let Some(elf_mm) = ctx.mm.elf_mm() else {
        exe.close(vfs, ctx.thread);
        return Err(Errno::ENOSYS);
    };
    let new_as = match ctx.mm.create_address_space(ctx.thread) {
        Ok(a) => a,
        Err(e) => {
            exe.close(vfs, ctx.thread);
            return Err(e.to_errno());
        }
    };
    let argv_refs: Vec<&[u8]> = argv.iter().map(Vec::as_slice).collect();
    let envp_refs: Vec<&[u8]> = envp.iter().map(Vec::as_slice).collect();
    let mut spec = ElfLoadSpec::new(&argv_refs, &envp_refs);
    let creds = ctx.tasks.task_credentials(ctx.owner);
    spec.uid = u64::from(creds.ruid);
    spec.euid = u64::from(creds.euid);
    spec.gid = u64::from(creds.rgid);
    spec.egid = u64::from(creds.egid);
    kernel.apply_exec_stack_limit(ctx.thread_group, &mut spec);
    spec.execfn = Some(&path);
    spec.exe_origin = exe.origin(vfs, ctx.thread);
    spec.vdso_base = ctx.mm.vdso_base();
    (spec.hwcap, spec.hwcap2) = kernel.guest_hwcap();
    if let Some(h) = rvisor_kernel_core::try_host() {
        let _ = h.fill_random(&mut spec.random);
    }
    let mut interp = VfsInterp {
        vfs,
        thread: ctx.thread,
        fs_ctx,
        file: None,
    };
    let res = load_elf64(elf_mm, ctx.thread, new_as, exe.image(), &mut interp, &spec);
    if let Some(f) = interp.file.take() {
        f.close(vfs, ctx.thread);
    }
    exe.close(vfs, ctx.thread);
    let loaded = match res {
        Ok(l) => l,
        Err(e) => {
            let _ = ctx.mm.put_address_space(ctx.thread, new_as);
            return Err(e.errno());
        }
    };

    // Kill sibling threads and wait for them to leave. A sibling that is
    // exec'ing too wins or loses here; the loser exits from the run loop.
    let me = ctx.owner.handle();
    let tg = ctx.thread_group;
    let tasks = ctx.tasks;
    // Counted before the claim: every other thread alive now dies by it, zapped or not.
    let alone = tasks.thread_group_live_tasks(tg) == Some(1);
    if !kernel.begin_exec(me, tg) {
        let _ = ctx.mm.put_address_space(ctx.thread, new_as);
        return Err(Errno::EINTR);
    }
    for t in tasks.thread_group_tasks(tg).unwrap_or_default() {
        if t != me {
            kernel.zap(t, ctx.thread);
        }
    }
    let waited = tasks.wait_for_group_threads_exit(ctx.owner, 1, ctx.thread);
    if waited.is_err() || tasks.thread_group_live_tasks(tg).is_some_and(|n| n > 1) {
        // Host failure mid de-thread: siblings still hold their zap `SIGKILL`,
        // so the process cannot continue (Linux's `de_thread` failure is fatal too).
        tasks.initiate_group_exit(tg, crate::signal::encode_signal_exit_status(SIGKILL, false));
        kernel.end_exec(tg);
        let _ = ctx.mm.put_address_space(ctx.thread, new_as);
        return Err(Errno::EAGAIN);
    }
    kernel.end_exec(tg);

    // Unshare after siblings exit so their references and the sharers' last fd changes
    // are accounted for. Do it before the image switch so refusal keeps the old image.
    let new_ft = match ctx.fd_table {
        Some(ft) if kernel.fd_table_users(ft) > 1 => {
            Some(vfs.clone_fd_table(ctx.thread, ft).inspect_err(|_| {
                if !alone {
                    tasks.initiate_group_exit(
                        tg,
                        crate::signal::encode_signal_exit_status(SIGSEGV, false),
                    );
                }
                let _ = ctx.mm.put_address_space(ctx.thread, new_as);
            })?)
        }
        _ => None,
    };

    let old_as = tasks
        .swap_address_space(me, new_as)
        .unwrap_or(ctx.address_space);
    ctx.address_space = new_as;
    let _ = ctx.mm.put_address_space(ctx.thread, old_as);
    kernel.release_vfork(me);

    let _ = tasks.execve_reset_signal_handlers(ctx.thread_group, ctx.thread, ctx.deferred);
    {
        let st = tasks.private_state_mut(ctx.owner);
        st.sigaltstack_sp = 0;
        st.sigaltstack_size = 0;
        st.sigaltstack_flags = rvisor_kernel_abi::signal::SS_DISABLE;
        st.clear_child_tid = 0;
    }
    tasks.clear_robust_list(ctx.owner);
    let files = new_ft.as_ref().or(ctx.fd_table);
    if let Some(files) = files {
        vfs.close_on_exec(ctx.thread, files);
    }
    if let Some(new_ft) = &new_ft {
        kernel.set_task_files(me, Some(new_ft), ctx.thread);
    }
    tasks.mark_did_exec(tg);
    tasks.set_comm(me, &comm);
    tasks.exec_caps(me);
    if let Some(meta) = tasks.task_meta(ctx.thread, me) {
        if let Some(files) = files {
            vfs.register_proc_files(meta.tgid, files);
        }
        let cmdline = argv
            .iter()
            .map(|a| String::from_utf8_lossy(a).into_owned())
            .collect();
        vfs.proc_processes().update(meta.tgid, |e| {
            e.cmdline = cmdline;
            if let Some(p) = exe_path {
                e.exe = Some(p);
            }
        });
    }
    tasks.restart_record_mut(ctx.owner).clear();
    loaded.install_into_task(tasks, ctx.owner);
    Ok(())
}
