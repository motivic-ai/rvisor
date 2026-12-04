//! Unified Virtual Filesystem façade ([`Vfs`]) tying together per-filesystem table
//! sets, [`MountTable`], lock-free path walk, [`FileDescriptionTable`], [`FdTable`],
//! [`FsContextTable`], [`FileOpsRegistry`], [`AttrFileStore`], and [`MemFileStore`].

use core::sync::atomic::{AtomicU64, Ordering};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock, Weak};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::SigSet;
use rvisor_kernel_core::kind::{Dentry, FileContent, FileDescription, FsContext, Mount, Task};
use rvisor_kernel_core::{HostError, host};
use rvisor_kernel_mm::VmaOrigin;
use rvisor_kernel_table::{Handle, PrivateOwner, QuiescenceDomain, RegisteredThread, TableSet};
use rvisor_kernel_task::{Deadline, EpollWakeDrainer, TaskTables, WaitTable};

use crate::abi::{
    Dirent, MAXSYMLINKS, MountFlags, O_ACCMODE, O_APPEND, O_DIRECT, O_NONBLOCK, O_RDONLY, O_WRONLY,
    OpenFlags, PollEvents, S_ALLPERMS, S_IFBLK, S_IFCHR, S_IFDIR, S_IFIFO, S_IFLNK, S_IFMT,
    S_IFREG, S_IFSOCK, SeekFrom, Stat, UtimeSpec, is_blk, is_chr, is_dir, is_fifo, is_reg, is_sock,
    is_symlink,
};
use crate::attr::AttrFileStore;
use crate::cgroupfs::{CgroupConfig, CgroupFs};
use crate::devfs::{
    CHAR_DEV_PTMX, CHAR_DEV_TTY, CHAR_DEV_ZERO, CharDevFileOps, DevFs, char_dev_for_rdev,
};
use crate::epoll::{
    EPOLL_CLOEXEC, EpollEvent, EpollRegistry, EpollWaitOutcome, PollFd, PollOutcome, SelectReady,
    poll_fds, select_fds,
};
use crate::eventfd::{EFD_CLOEXEC, EFD_NONBLOCK, EFD_SEMAPHORE, EventFdStore};
use crate::extentfs::{
    ExtentFileStore, ExtentFs, ExtentFsConfig, ExtentImageSource, FileContentHost,
};
use crate::fd_table::FdTable;
use crate::file::{FileDescMeta, FileDescSpec, FileDescriptionTable, FileReleaseHook, PinnedFile};
use crate::fs::{
    BackingSetattr, CreateInodeSpec, DENTRY_FLAG_DEAD, DENTRY_FLAG_UNLINKED, Filesystem, FsBudget,
    MagicLink, TableMemoryTracker,
};
use crate::fs_context::FsContextTable;
use crate::lock::FileLocks;
use crate::memfs::{DirectoryFileOps, MemFileStore, SymlinkFileOps};
use crate::mount::{MountAttempt, MountTable, PathHandle, PinnedPath};
use crate::ops::{
    CallerFile, FileKind, FileOpContext, FileOps, FileOpsRegistry, GuestMemoryIo, IoctlFileContext,
    MmapRequest, ReadinessListener,
};
use crate::perm::{DacCred, MAY_EXEC, MAY_READ, MAY_WRITE, clear_suid_sgid_bits};
use crate::pipe::{PIPE_END_BOTH, PIPE_END_READ, PIPE_END_WRITE, PipeStore};
use crate::procfs::{ProcFs, ProcFsConfig, ProcMemory, ProcProcessRegistry, VfsMountsProvider};
use crate::pty::{
    DevPtsFs, PtyIoctl, PtyIoctlResult, PtyMasterFileOps, PtyRegistry, PtySlaveFileOps,
};
use crate::signalfd::{SFD_CLOEXEC, SFD_NONBLOCK, SignalFdStore};
use crate::sysfs::{SysFs, SysFsConfig};
use crate::tmpfs::{TmpFs, TmpFsConfig};
use crate::walk::{LookupFlags, WalkStats, lookup_parent, lookup_parent_with_flags, lookup_path};
use rvisor_kernel_mm::DeviceMapping;

/// Core sandbox Virtual Filesystem coordinator.
pub struct Vfs {
    quiescence: Arc<QuiescenceDomain>,
    tasks: Arc<TaskTables>,
    core_tables: TableSet,
    mounts: MountTable,
    files: FileDescriptionTable,
    ops: FileOpsRegistry,
    fs_contexts: FsContextTable,
    memory_tracker: Arc<TableMemoryTracker>,
    mem_store: Arc<MemFileStore>,
    extent_store: Arc<ExtentFileStore>,
    attr_store: Arc<AttrFileStore>,
    epoll: Arc<EpollRegistry>,
    pipes: Arc<PipeStore>,
    eventfds: Arc<EventFdStore>,
    signalfds: Arc<SignalFdStore>,
    ptys: Arc<PtyRegistry>,
    locks: Arc<FileLocks>,
    walk_stats: WalkStats,
    proc_memory: RwLock<Option<Arc<dyn ProcMemory>>>,
    proc_processes: Arc<ProcProcessRegistry>,
    proc_files: RwLock<HashMap<u32, Weak<FdTable>>>,
    nr_open: Arc<AtomicU64>,
}

/// What [`Vfs::open_target`] prepared: a path to open (with the description to allocate,
/// the inode number and the partner counter a blocking FIFO open waits on), or a
/// description already made by reopening a pathless file through a magic link.
enum OpenTarget {
    Path(PinnedPath, FileDescSpec, u64, Option<u64>),
    Reopened(PinnedFile),
}

/// `lookup_parent` reports the root itself as `EBUSY`; creating that name is `EEXIST`.
fn root_exists(e: Errno) -> Errno {
    if e == Errno::EBUSY { Errno::EEXIST } else { e }
}

impl Vfs {
    /// Construct a new [`Vfs`] sharing `quiescence`, with a dedicated [`TaskTables`]
    /// and all built-in [`FileOps`] registered (`REGULAR`, `EXTENT_FILE`, `DIRECTORY`,
    /// `SYMLINK`, `ATTR`, `PIPE`, `EVENTFD`, `EPOLL`, `PTY_MASTER`, `PTY_SLAVE`, `CHAR_DEV`).
    pub fn new(quiescence: Arc<QuiescenceDomain>) -> Result<Arc<Self>, HostError> {
        let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence))?);
        Self::with_tasks(tasks)
    }

    /// Construct a new [`Vfs`] sharing an existing sandbox [`TaskTables`] (so wait queues,
    /// `TaskWaiterTable`, `DeferredPool`, and `sandbox_epoch` are shared with task/syscall layers).
    pub fn with_tasks(tasks: Arc<TaskTables>) -> Result<Arc<Self>, HostError> {
        Self::with_file_stores(tasks, MemFileStore::new(), ExtentFileStore::new())
    }

    /// [`Self::with_tasks`] with `MemFs` / `TmpFs` file bytes in `content` (the sandbox's
    /// `MmManager`), so those files are real `MAP_SHARED` / `MAP_PRIVATE` file mappings.
    pub fn with_content_host(
        tasks: Arc<TaskTables>,
        content: Arc<dyn FileContentHost>,
    ) -> Result<Arc<Self>, HostError> {
        Self::with_file_stores(
            tasks,
            MemFileStore::with_content_host(content),
            ExtentFileStore::new(),
        )
    }

    /// Construct the task-bound VFS using the same extent store as a prepared
    /// image root. Its file descriptions and restored VMAs share a page cache.
    pub fn with_file_stores(
        tasks: Arc<TaskTables>,
        mem_store: Arc<MemFileStore>,
        extent_store: Arc<ExtentFileStore>,
    ) -> Result<Arc<Self>, HostError> {
        let quiescence = Arc::clone(tasks.quiescence());
        let core_tables = TableSet::new(Arc::clone(&quiescence));
        let mounts = MountTable::new(&core_tables)?;
        let files = FileDescriptionTable::new(&core_tables)?;
        let fs_contexts = FsContextTable::new(&core_tables)?;
        let ops = FileOpsRegistry::new();
        let attr_store = AttrFileStore::new();
        let epoll = EpollRegistry::new(Arc::clone(&tasks));
        let pipes = PipeStore::new(Arc::clone(&tasks), Arc::clone(&epoll));
        let eventfds = EventFdStore::new(Arc::clone(&tasks), Arc::clone(&epoll));
        let signalfds = SignalFdStore::new(Arc::clone(&tasks), Arc::clone(&epoll));
        let ptys = PtyRegistry::new(Arc::clone(&tasks), Arc::clone(&epoll));

        tasks.set_epoll_wake_drainer(Arc::downgrade(&epoll) as Weak<dyn EpollWakeDrainer>);

        let locks = FileLocks::new(Arc::clone(&tasks));

        files.register_release_hook(Arc::clone(&epoll) as Arc<dyn FileReleaseHook>);
        files.register_release_hook(Arc::clone(&locks) as Arc<dyn FileReleaseHook>);

        ops.register(
            FileKind::REGULAR,
            Arc::clone(&mem_store) as Arc<dyn FileOps>,
        );
        ops.register(
            FileKind::EXTENT_FILE,
            Arc::clone(&extent_store) as Arc<dyn FileOps>,
        );
        ops.register(FileKind::DIRECTORY, Arc::new(DirectoryFileOps));
        ops.register(FileKind::SYMLINK, Arc::new(SymlinkFileOps));
        ops.register(FileKind::ATTR, Arc::clone(&attr_store) as Arc<dyn FileOps>);
        ops.register(FileKind::PIPE, Arc::clone(&pipes) as Arc<dyn FileOps>);
        ops.register(FileKind::EVENTFD, Arc::clone(&eventfds) as Arc<dyn FileOps>);
        ops.register(
            FileKind::SIGNALFD,
            Arc::clone(&signalfds) as Arc<dyn FileOps>,
        );
        ops.register(FileKind::EPOLL, Arc::clone(&epoll) as Arc<dyn FileOps>);
        ops.register(
            FileKind::PTY_MASTER,
            PtyMasterFileOps::new(Arc::clone(&ptys)),
        );
        ops.register(FileKind::PTY_SLAVE, PtySlaveFileOps::new(Arc::clone(&ptys)));
        ops.register(FileKind::CHAR_DEV, Arc::new(CharDevFileOps));

        Ok(Arc::new(Self {
            quiescence,
            tasks,
            core_tables,
            mounts,
            files,
            ops,
            fs_contexts,
            memory_tracker: TableMemoryTracker::new(FsBudget::default()),
            mem_store,
            extent_store,
            attr_store,
            epoll,
            pipes,
            eventfds,
            signalfds,
            ptys,
            locks,
            walk_stats: WalkStats::default(),
            proc_memory: RwLock::new(None),
            proc_processes: ProcProcessRegistry::new(),
            proc_files: RwLock::new(HashMap::new()),
            nr_open: Arc::new(AtomicU64::new(rvisor_kernel_task::NR_OPEN_MAX)),
        }))
    }

    /// Current `fs.nr_open` sysctl value (`/proc/sys/fs/nr_open`).
    #[inline]
    pub fn nr_open(&self) -> u64 {
        self.nr_open.load(Ordering::Relaxed)
    }

    // -----------------------------------------------------------------------
    // Subsystem accessors & cross-swath hooks
    // -----------------------------------------------------------------------

    #[inline]
    pub fn quiescence(&self) -> &Arc<QuiescenceDomain> {
        &self.quiescence
    }

    #[inline]
    pub fn tasks(&self) -> &Arc<TaskTables> {
        &self.tasks
    }

    #[inline]
    pub fn wait_table(&self) -> &WaitTable {
        self.tasks.wait_table()
    }

    #[inline]
    pub fn epoll_registry(&self) -> &Arc<EpollRegistry> {
        &self.epoll
    }

    #[inline]
    pub fn pipe_store(&self) -> &Arc<PipeStore> {
        &self.pipes
    }

    #[inline]
    pub fn eventfd_store(&self) -> &Arc<EventFdStore> {
        &self.eventfds
    }

    #[inline]
    pub fn signalfd_store(&self) -> &Arc<SignalFdStore> {
        &self.signalfds
    }

    #[inline]
    pub fn pty_registry(&self) -> &Arc<PtyRegistry> {
        &self.ptys
    }

    /// Sandbox-wide advisory file locks (`fcntl` record/OFD locks, `flock`).
    #[inline]
    pub fn locks(&self) -> &Arc<FileLocks> {
        &self.locks
    }

    #[inline]
    pub fn core_tables(&self) -> &TableSet {
        &self.core_tables
    }

    #[inline]
    pub fn mounts(&self) -> &MountTable {
        &self.mounts
    }

    #[inline]
    pub fn file_table(&self) -> &FileDescriptionTable {
        &self.files
    }

    #[inline]
    pub fn ops_registry(&self) -> &FileOpsRegistry {
        &self.ops
    }

    #[inline]
    pub fn fs_contexts(&self) -> &FsContextTable {
        &self.fs_contexts
    }

    #[inline]
    pub fn memory_tracker(&self) -> &Arc<TableMemoryTracker> {
        &self.memory_tracker
    }

    #[inline]
    pub fn mem_store(&self) -> &Arc<MemFileStore> {
        &self.mem_store
    }

    /// Free every `MemFs` / `TmpFs` regular file's `FileContent` now (sandbox teardown,
    /// after the address spaces are gone and before the content host is dropped).
    pub fn release_file_contents(&self, thread: &RegisteredThread) {
        self.mem_store.release_all(thread);
    }

    #[inline]
    pub fn extent_store(&self) -> &Arc<ExtentFileStore> {
        &self.extent_store
    }

    #[inline]
    pub fn attr_store(&self) -> &Arc<AttrFileStore> {
        &self.attr_store
    }

    #[inline]
    pub fn walk_stats(&self) -> &WalkStats {
        &self.walk_stats
    }

    /// Register a [`FileOps`] handler for `kind` (used by `rvisor-kernel-net` for sockets
    /// and `rvisor-kernel-sys` for pipes, eventfd, epoll, PTYs, and devices).
    ///
    /// # Panics
    /// Panics if `kind` is out of range or already registered.
    pub fn register_file_ops(&self, kind: FileKind, ops: Arc<dyn FileOps>) {
        self.ops.register(kind, ops);
    }

    /// Fallible variant of [`Self::register_file_ops`] returning `Err(Errno::EEXIST)` if
    /// `kind` is already occupied or `Err(Errno::EINVAL)` if out of range.
    pub fn try_register_file_ops(
        &self,
        kind: FileKind,
        ops: Arc<dyn FileOps>,
    ) -> Result<(), Errno> {
        self.ops.try_register(kind, ops)
    }

    // -----------------------------------------------------------------------
    // Mounts
    // -----------------------------------------------------------------------

    /// Install `root_fs` as the sandbox's root mount and register it for memory tracking.
    pub fn mount_root(
        &self,
        thread: &RegisteredThread,
        root_fs: Arc<Filesystem>,
        flags: MountFlags,
    ) -> Result<Handle<Mount>, Errno> {
        self.memory_tracker.register(&root_fs);
        self.mounts.mount_root(thread, root_fs, flags)
    }

    /// Mount `child_fs` at directory `mountpoint_path`.
    pub fn mount_at(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        mountpoint_path: &[u8],
        child_fs: Arc<Filesystem>,
        flags: MountFlags,
    ) -> Result<Handle<Mount>, Errno> {
        loop {
            let target = self.lookup_path(
                thread,
                fs_ctx,
                mountpoint_path,
                LookupFlags::FOLLOW_LAST_SYMLINK | LookupFlags::MUST_BE_DIR,
            )?;
            let target_dentry = target.dentry;
            let attempt = self.mounts.try_mount_if_not_pending(
                thread,
                target.mount,
                target_dentry,
                Arc::clone(&child_fs),
                flags,
            );
            self.unpin_path(thread, target);
            match attempt? {
                MountAttempt::Mounted(m) => {
                    self.memory_tracker.register(&child_fs);
                    return Ok(m);
                }
                MountAttempt::PendingDir(parent_fs) => {
                    parent_fs.wait_dir_self_pending(target_dentry);
                }
            }
        }
    }

    /// Unmount the filesystem mounted at `mountpoint_path`.
    ///
    /// Note: drops our lookup pin on the mountpoint before invoking `MountTable::umount`
    /// so our own resolution does not cause a false `EBUSY`.
    pub fn umount_at(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        mountpoint_path: &[u8],
    ) -> Result<(), Errno> {
        let target = self.lookup_path(
            thread,
            fs_ctx,
            mountpoint_path,
            LookupFlags::FOLLOW_LAST_SYMLINK | LookupFlags::MUST_BE_DIR,
        )?;
        let mount_h = target.mount;
        let dentry_h = target.dentry;
        let is_mount_root = {
            let pin = thread.pin();
            self.mounts
                .meta_lockfree(&pin, mount_h)
                .is_some_and(|m| m.root_dentry == dentry_h)
        };
        self.unpin_path(thread, target);
        if !is_mount_root {
            return Err(Errno::EINVAL);
        }
        self.mounts.umount(thread, mount_h)
    }

    // -----------------------------------------------------------------------
    // FsContext helpers
    // -----------------------------------------------------------------------

    /// Create an initial [`FsContext`] rooted at the sandbox's root mount.
    pub fn create_root_fs_context(
        &self,
        thread: &RegisteredThread,
        umask: u32,
    ) -> Result<Handle<FsContext>, Errno> {
        let root_mount = self.mounts.root_mount();
        if !root_mount.is_valid() {
            return Err(Errno::ENOENT);
        }
        let root_fs = self
            .mounts
            .get_fs_for_thread(thread, root_mount)
            .ok_or(Errno::ENOENT)?;
        let ph = PathHandle {
            mount: root_mount,
            dentry: root_fs.root_dentry(),
            inode: root_fs.root_inode(),
        };
        let root = self.mounts.pin_path(thread, ph).ok_or(Errno::ENOENT)?;
        let cwd = match self.mounts.pin_path(thread, ph) {
            Some(c) => c,
            None => {
                self.mounts.unpin_path(thread, root);
                return Err(Errno::ENOENT);
            }
        };
        self.fs_contexts
            .create(thread, &self.mounts, root, cwd, umask)
    }

    /// Change working directory (`chdir`) for `fs_ctx`.
    pub fn chdir(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
    ) -> Result<(), Errno> {
        self.chdir_with_cred(thread, fs_ctx, path, DacCred::ROOT)
    }

    /// Change working directory (`chdir`) enforcing DAC search permissions for `cred`.
    pub fn chdir_with_cred(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
        cred: DacCred,
    ) -> Result<(), Errno> {
        let target = self.lookup_path(
            thread,
            fs_ctx,
            path,
            LookupFlags::FOLLOW_LAST_SYMLINK | LookupFlags::MUST_BE_DIR | cred.lookup_flags(),
        )?;
        if cred.needs_search_check() {
            let ok = self
                .mounts
                .get_fs_for_thread(thread, target.mount)
                .ok_or(Errno::ENOENT)
                .and_then(|fs| fs.read_inode_meta(target.inode))
                .and_then(|m| cred.check_inode(m.mode, m.uid, m.gid, MAY_EXEC));
            if let Err(e) = ok {
                self.unpin_path(thread, target);
                return Err(e);
            }
        }
        self.fs_contexts
            .set_cwd(thread, &self.mounts, fs_ctx, target)
    }

    /// Change root directory (`chroot`) for `fs_ctx`.
    pub fn chroot(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
    ) -> Result<(), Errno> {
        let target = self.lookup_path(
            thread,
            fs_ctx,
            path,
            LookupFlags::FOLLOW_LAST_SYMLINK | LookupFlags::MUST_BE_DIR,
        )?;
        self.fs_contexts
            .set_root(thread, &self.mounts, fs_ctx, target)
    }

    /// Release one reference to `fs_ctx`.
    pub fn unpin_fs_context(&self, thread: &RegisteredThread, fs_ctx: Handle<FsContext>) {
        self.fs_contexts.unpin(thread, &self.mounts, fs_ctx);
    }

    /// Attach or detach the controlling terminal PTY ID for `fs_ctx` (routed via `/dev/tty`).
    pub fn set_controlling_tty(
        &self,
        fs_ctx: Handle<FsContext>,
        pty_id: Option<u64>,
    ) -> Result<(), Errno> {
        self.fs_contexts.set_controlling_tty(fs_ctx, pty_id)
    }

    /// Return the controlling terminal PTY ID attached to `fs_ctx`, if any.
    pub fn controlling_tty(&self, fs_ctx: Handle<FsContext>) -> Result<Option<u64>, Errno> {
        self.fs_contexts.controlling_tty(fs_ctx)
    }

    /// Clear the controlling terminal on every live [`FsContext`] belonging to
    /// session `sid` (Linux `session_clear_tty`). When `pty_id` is `Some(id)`,
    /// only contexts currently attached to `id` are cleared.
    pub fn session_clear_tty(&self, sid: u32, pty_id: Option<u64>, thread: &RegisteredThread) {
        if sid == 0 {
            return;
        }
        for fc in self.tasks.session_fs_contexts(sid, thread) {
            let matches = match pty_id {
                Some(id) => self.fs_contexts.controlling_tty(fc).ok().flatten() == Some(id),
                None => true,
            };
            if matches {
                let _ = self.fs_contexts.set_controlling_tty(fc, None);
            }
        }
    }

    /// Mount a standard `/dev` (`devfs`) at `dev_path` (mounted read-only for directory
    /// mutations while character devices remain openable `O_RDWR`) AND mount a dynamic
    /// `devpts` at `<dev_path>/pts` wired into [`Self::pty_registry`].
    pub fn mount_devfs(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        dev_path: &[u8],
    ) -> Result<(DevFs, DevPtsFs), Errno> {
        let devfs = DevFs::new(Arc::clone(&self.quiescence), thread)?;
        self.mount_at(
            thread,
            fs_ctx,
            dev_path,
            devfs.filesystem(),
            MountFlags::RDONLY,
        )?;
        let devpts = DevPtsFs::new(Arc::clone(&self.quiescence), thread, &self.ptys)?;
        let mut pts_path = dev_path.to_vec();
        if !pts_path.ends_with(b"/") {
            pts_path.push(b'/');
        }
        pts_path.extend_from_slice(b"pts");
        self.mount_at(
            thread,
            fs_ctx,
            &pts_path,
            devpts.filesystem(),
            MountFlags::EMPTY,
        )?;
        Ok((devfs, devpts))
    }

    /// Create and mount a quota-capped [`TmpFs`] at `mountpoint_path`.
    pub fn mount_tmpfs(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        mountpoint_path: &[u8],
        config: TmpFsConfig,
    ) -> Result<TmpFs, Errno> {
        let tmpfs = TmpFs::new(
            Arc::clone(&self.quiescence),
            thread,
            config,
            Arc::clone(&self.mem_store),
        )?;
        self.mount_at(
            thread,
            fs_ctx,
            mountpoint_path,
            tmpfs.filesystem(),
            MountFlags::EMPTY,
        )?;
        Ok(tmpfs)
    }

    /// Construct and mount an [`ExtentFs`] overlay over `image` at `mountpoint_path`.
    pub fn mount_extentfs(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        mountpoint_path: &[u8],
        image: Arc<dyn ExtentImageSource>,
        content_host: Arc<dyn FileContentHost>,
        config: ExtentFsConfig,
    ) -> Result<ExtentFs, Errno> {
        let extentfs = ExtentFs::new(
            Arc::clone(&self.quiescence),
            thread,
            image,
            Arc::clone(&self.extent_store),
            content_host,
            config,
        )?;
        self.mount_at(
            thread,
            fs_ctx,
            mountpoint_path,
            extentfs.filesystem(),
            MountFlags::EMPTY,
        )?;
        Ok(extentfs)
    }

    /// Install the live address-space view `/proc/<pid>/{maps,statm,status}` read.
    pub fn set_proc_memory(&self, memory: Arc<dyn ProcMemory>) {
        *self.proc_memory.write().unwrap() = Some(memory);
    }

    /// The installed [`ProcMemory`], if any.
    pub fn proc_memory(&self) -> Option<Arc<dyn ProcMemory>> {
        self.proc_memory.read().unwrap().clone()
    }

    /// Per-process `/proc` metadata (`exe`, `cmdline`), updated by `execve` and `fork`;
    /// the default provider of [`Self::mount_procfs`].
    pub fn proc_processes(&self) -> &Arc<ProcProcessRegistry> {
        &self.proc_processes
    }

    /// Publish process `tgid`'s file table for `/proc/<tgid>/{fd,fdinfo}` (held weakly).
    pub fn register_proc_files(&self, tgid: u32, files: &Arc<FdTable>) {
        self.proc_files
            .write()
            .unwrap()
            .insert(tgid, Arc::downgrade(files));
    }

    /// Forget process `tgid`'s `/proc` state once its last thread has exited.
    pub fn unregister_proc_process(&self, tgid: u32) {
        self.proc_files.write().unwrap().remove(&tgid);
        self.proc_processes.remove(tgid);
    }

    /// File table published for `tgid`, if it is still alive.
    pub fn proc_files(&self, tgid: u32) -> Option<Arc<FdTable>> {
        self.proc_files.read().unwrap().get(&tgid)?.upgrade()
    }

    /// Construct and mount a [`ProcFs`] (`/proc`) wired to this `Vfs`'s `TaskTables`,
    /// `MountTable`, `TableMemoryTracker`, and `AttrFileStore`.
    pub fn mount_procfs(
        self: &Arc<Self>,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        mountpoint_path: &[u8],
        mut config: ProcFsConfig,
    ) -> Result<ProcFs, Errno> {
        if config.mounts_provider.is_none() {
            config.mounts_provider = Some(VfsMountsProvider::new(self));
        }
        if config.memory_tracker.is_none() {
            config.memory_tracker = Some(Arc::clone(&self.memory_tracker));
        }
        if config.vfs.is_none() {
            config.vfs = Some(Arc::downgrade(self));
        }
        if config.process_registry.is_none() {
            config.process_registry = Some(Arc::clone(&self.proc_processes));
        }
        if config.nr_open.is_none() {
            config.nr_open = Some(Arc::clone(&self.nr_open));
        }
        let procfs = ProcFs::new(
            Arc::clone(&self.quiescence),
            thread,
            Arc::clone(&self.tasks),
            Arc::clone(&self.attr_store),
            config,
        )?;
        self.mount_at(
            thread,
            fs_ctx,
            mountpoint_path,
            procfs.filesystem(),
            MountFlags::NOSUID | MountFlags::NODEV | MountFlags::NOEXEC,
        )?;
        Ok(procfs)
    }

    /// Construct and mount a [`SysFs`] (`/sys`) wired to this `Vfs`'s `AttrFileStore`.
    pub fn mount_sysfs(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        mountpoint_path: &[u8],
        config: SysFsConfig,
    ) -> Result<SysFs, Errno> {
        let sysfs = SysFs::new(
            Arc::clone(&self.quiescence),
            thread,
            Arc::clone(&self.attr_store),
            config,
        )?;
        self.mount_at(
            thread,
            fs_ctx,
            mountpoint_path,
            sysfs.filesystem(),
            MountFlags::RDONLY | MountFlags::NOSUID | MountFlags::NODEV | MountFlags::NOEXEC,
        )?;
        Ok(sysfs)
    }

    /// Construct and mount a [`CgroupFs`] (`/sys/fs/cgroup`) wired to this `Vfs`'s
    /// `TaskTables` (unless overridden in `config.tasks`) and `AttrFileStore`.
    pub fn mount_cgroupfs(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        mountpoint_path: &[u8],
        mut config: CgroupConfig,
    ) -> Result<CgroupFs, Errno> {
        if config.tasks.is_none() {
            config.tasks = Some(Arc::clone(&self.tasks));
        }
        let cgroupfs = CgroupFs::new(
            Arc::clone(&self.quiescence),
            thread,
            Arc::clone(&self.attr_store),
            config,
        )?;
        self.mount_at(
            thread,
            fs_ctx,
            mountpoint_path,
            cgroupfs.filesystem(),
            MountFlags::NOSUID | MountFlags::NODEV | MountFlags::NOEXEC,
        )?;
        Ok(cgroupfs)
    }

    // -----------------------------------------------------------------------
    // Path resolution
    // -----------------------------------------------------------------------

    /// Resolve `path` relative to `fs_ctx` (`root` / `cwd`) via the lock-free fast path
    /// with automatic pinned fallback.
    pub fn lookup_path(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
        flags: LookupFlags,
    ) -> Result<PinnedPath, Errno> {
        let (root, cwd) = self
            .fs_contexts
            .pin_root_and_cwd(thread, &self.mounts, fs_ctx)?;
        let res = lookup_path(
            &self.mounts,
            thread,
            root.as_handle(),
            cwd.as_handle(),
            path,
            flags,
            Some(&self.walk_stats),
        );
        self.mounts.unpin_path(thread, root);
        self.mounts.unpin_path(thread, cwd);
        res
    }

    /// Resolve `path` starting from explicit `root` and `start` handles.
    pub fn lookup_path_from(
        &self,
        thread: &RegisteredThread,
        root: PathHandle,
        start: PathHandle,
        path: &[u8],
        flags: LookupFlags,
    ) -> Result<PinnedPath, Errno> {
        lookup_path(
            &self.mounts,
            thread,
            root,
            start,
            path,
            flags,
            Some(&self.walk_stats),
        )
    }

    /// Release mount and dentry pins held by `pinned`.
    #[inline]
    pub fn unpin_path(&self, thread: &RegisteredThread, pinned: PinnedPath) {
        self.mounts.unpin_path(thread, pinned);
    }

    // -----------------------------------------------------------------------
    // Namespace mutations: mkdir, rmdir, unlink, symlink, readlink, link, rename
    // -----------------------------------------------------------------------

    pub fn mkdir(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
        mode_perms: u32,
    ) -> Result<(), Errno> {
        self.mkdir_with_cred(thread, fs_ctx, path, mode_perms, DacCred::ROOT)
    }

    pub fn mkdir_with_cred(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
        mode_perms: u32,
        cred: DacCred,
    ) -> Result<(), Errno> {
        let umask = self.fs_contexts.umask(fs_ctx)?;
        let (root, cwd) = self
            .fs_contexts
            .pin_root_and_cwd(thread, &self.mounts, fs_ctx)?;
        let rp = lookup_parent_with_flags(
            &self.mounts,
            thread,
            root.as_handle(),
            cwd.as_handle(),
            path,
            cred.lookup_flags(),
            Some(&self.walk_stats),
        );
        self.mounts.unpin_path(thread, root);
        self.mounts.unpin_path(thread, cwd);
        let rp = rp.map_err(root_exists)?;

        let res = (|| {
            let fs = self
                .mounts
                .get_fs_for_thread(thread, rp.parent.mount)
                .ok_or(Errno::ENOENT)?;
            self.check_namespace_mutable(thread, rp.parent.mount, &fs)?;
            // Linux `do_mkdirat`: check EEXIST (after parent MAY_EXEC) before parent MAY_WRITE.
            if !cred.cap_dac_override {
                if child_mode(thread, &fs, rp.parent.dentry, &rp.name).is_ok() {
                    return Err(Errno::EEXIST);
                }
                let pmeta = fs.read_inode_meta(rp.parent.inode)?;
                cred.check_inode(pmeta.mode, pmeta.uid, pmeta.gid, MAY_WRITE | MAY_EXEC)?;
            }
            let mut spec = CreateInodeSpec::directory(mode_perms & !umask);
            spec.uid = cred.fsuid;
            spec.gid = cred.fsgid;
            let _ = fs.create_entry(thread, rp.parent.dentry, &rp.name, &spec, false)?;
            Ok(())
        })();
        self.unpin_path(thread, rp.parent);
        res
    }

    pub fn rmdir(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
    ) -> Result<(), Errno> {
        self.rmdir_with_cred(thread, fs_ctx, path, DacCred::ROOT)
    }

    pub fn rmdir_with_cred(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
        cred: DacCred,
    ) -> Result<(), Errno> {
        let (root, cwd) = self
            .fs_contexts
            .pin_root_and_cwd(thread, &self.mounts, fs_ctx)?;
        let rp = lookup_parent_with_flags(
            &self.mounts,
            thread,
            root.as_handle(),
            cwd.as_handle(),
            path,
            cred.lookup_flags(),
            Some(&self.walk_stats),
        );
        self.mounts.unpin_path(thread, root);
        self.mounts.unpin_path(thread, cwd);
        let rp = rp?;

        let res = (|| {
            let fs = self
                .mounts
                .get_fs_for_thread(thread, rp.parent.mount)
                .ok_or(Errno::ENOENT)?;
            self.check_namespace_mutable(thread, rp.parent.mount, &fs)?;
            if !cred.cap_dac_override {
                let pmeta = fs.read_inode_meta(rp.parent.inode)?;
                cred.check_inode(pmeta.mode, pmeta.uid, pmeta.gid, MAY_WRITE | MAY_EXEC)?;
            }
            fs.rmdir(thread, rp.parent.dentry, &rp.name)
        })();
        self.unpin_path(thread, rp.parent);
        res
    }

    pub fn unlink(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
    ) -> Result<(), Errno> {
        self.unlink_with_cred(thread, fs_ctx, path, DacCred::ROOT)
    }

    pub fn unlink_with_cred(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
        cred: DacCred,
    ) -> Result<(), Errno> {
        let (root, cwd) = self
            .fs_contexts
            .pin_root_and_cwd(thread, &self.mounts, fs_ctx)?;
        let rp = lookup_parent_with_flags(
            &self.mounts,
            thread,
            root.as_handle(),
            cwd.as_handle(),
            path,
            cred.lookup_flags(),
            Some(&self.walk_stats),
        );
        self.mounts.unpin_path(thread, root);
        self.mounts.unpin_path(thread, cwd);
        let rp = match rp {
            Ok(rp) => rp,
            Err(Errno::EBUSY) => return Err(Errno::EISDIR),
            Err(e) => return Err(e),
        };

        let res = (|| {
            if rp.name == b"." || rp.name == b".." {
                return Err(Errno::EISDIR);
            }
            let fs = self
                .mounts
                .get_fs_for_thread(thread, rp.parent.mount)
                .ok_or(Errno::ENOENT)?;
            if rp.trailing_slash {
                let mode = child_mode(thread, &fs, rp.parent.dentry, &rp.name)?;
                return Err(if is_dir(mode) {
                    Errno::EISDIR
                } else {
                    Errno::ENOTDIR
                });
            }
            self.check_namespace_mutable(thread, rp.parent.mount, &fs)?;
            if !cred.cap_dac_override {
                let pmeta = fs.read_inode_meta(rp.parent.inode)?;
                cred.check_inode(pmeta.mode, pmeta.uid, pmeta.gid, MAY_WRITE | MAY_EXEC)?;
            }
            fs.unlink(thread, rp.parent.dentry, &rp.name)
        })();
        self.unpin_path(thread, rp.parent);
        res
    }

    /// `mknod(2)`: create a regular file, FIFO, socket or device node; `mode` carries the
    /// type (`0` means regular) and permissions (masked by the umask).
    pub fn mknod(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
        mode: u32,
        rdev: u64,
    ) -> Result<(), Errno> {
        self.mknod_with_cred(thread, fs_ctx, path, mode, rdev, DacCred::ROOT)
    }

    pub fn mknod_with_cred(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
        mode: u32,
        rdev: u64,
        cred: DacCred,
    ) -> Result<(), Errno> {
        let file_type = match mode & S_IFMT {
            0 => S_IFREG,
            t @ (S_IFREG | S_IFIFO | S_IFSOCK | S_IFCHR | S_IFBLK) => t,
            S_IFDIR => return Err(Errno::EPERM),
            _ => return Err(Errno::EINVAL),
        };
        let perms = mode & 0o7777 & !self.fs_contexts.umask(fs_ctx)?;
        let (root, cwd) = self
            .fs_contexts
            .pin_root_and_cwd(thread, &self.mounts, fs_ctx)?;
        let rp = lookup_parent(
            &self.mounts,
            thread,
            root.as_handle(),
            cwd.as_handle(),
            path,
            Some(&self.walk_stats),
        );
        self.mounts.unpin_path(thread, root);
        self.mounts.unpin_path(thread, cwd);
        let rp = rp.map_err(root_exists)?;

        let res = (|| {
            let fs = self
                .mounts
                .get_fs_for_thread(thread, rp.parent.mount)
                .ok_or(Errno::ENOENT)?;
            if rp.trailing_slash {
                child_mode(thread, &fs, rp.parent.dentry, &rp.name)?;
                return Err(Errno::EEXIST);
            }
            self.check_namespace_mutable(thread, rp.parent.mount, &fs)?;
            let parent = rp.parent.dentry;
            if file_type == S_IFREG {
                if let Some((mut spec, fc)) = fs.prepare_regular_file(thread, perms)? {
                    spec.uid = cred.fsuid;
                    spec.gid = cred.fsgid;
                    if let Err(e) = fs.create_entry(thread, parent, &rp.name, &spec, false) {
                        fs.abort_regular_file(thread, &spec, fc);
                        return Err(e);
                    }
                    return Ok(());
                }
                let backend_id = self.mem_store.alloc_buffer();
                let mut spec = CreateInodeSpec::regular(perms, backend_id);
                spec.uid = cred.fsuid;
                spec.gid = cred.fsgid;
                match fs.create_entry(thread, parent, &rp.name, &spec, true) {
                    Ok((child_dentry, child_inode)) => {
                        if fs.has_backing_mutations()
                            && let Ok(meta) = fs.read_inode_meta(child_inode)
                            && (meta.file_kind != FileKind::REGULAR.raw()
                                || meta.backend_id != backend_id)
                        {
                            self.mem_store.remove_buffer(thread, backend_id);
                        }
                        fs.unpin_dentry(thread, child_dentry);
                    }
                    Err(e) => {
                        self.mem_store.remove_buffer(thread, backend_id);
                        return Err(e);
                    }
                }
                return Ok(());
            }
            let rdev = if matches!(file_type, S_IFCHR | S_IFBLK) {
                rdev
            } else {
                0
            };
            let mut spec = CreateInodeSpec::special(file_type | perms, rdev);
            spec.uid = cred.fsuid;
            spec.gid = cred.fsgid;
            fs.create_entry(thread, parent, &rp.name, &spec, false)
                .map(|_| ())
        })();
        self.unpin_path(thread, rp.parent);
        res
    }

    pub fn symlink(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        target: &[u8],
        linkpath: &[u8],
    ) -> Result<(), Errno> {
        self.symlink_with_cred(thread, fs_ctx, target, linkpath, DacCred::ROOT)
    }

    pub fn symlink_with_cred(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        target: &[u8],
        linkpath: &[u8],
        cred: DacCred,
    ) -> Result<(), Errno> {
        if target.is_empty() {
            return Err(Errno::ENOENT);
        }
        let (root, cwd) = self
            .fs_contexts
            .pin_root_and_cwd(thread, &self.mounts, fs_ctx)?;
        let rp = lookup_parent(
            &self.mounts,
            thread,
            root.as_handle(),
            cwd.as_handle(),
            linkpath,
            Some(&self.walk_stats),
        );
        self.mounts.unpin_path(thread, root);
        self.mounts.unpin_path(thread, cwd);
        let rp = rp.map_err(root_exists)?;

        let res = (|| {
            if rp.trailing_slash {
                return Err(Errno::EEXIST);
            }
            let fs = self
                .mounts
                .get_fs_for_thread(thread, rp.parent.mount)
                .ok_or(Errno::ENOENT)?;
            self.check_namespace_mutable(thread, rp.parent.mount, &fs)?;
            let mut spec = CreateInodeSpec::symlink(target.to_vec());
            spec.uid = cred.fsuid;
            spec.gid = cred.fsgid;
            let _ = fs.create_entry(thread, rp.parent.dentry, &rp.name, &spec, false)?;
            Ok(())
        })();
        self.unpin_path(thread, rp.parent);
        res
    }

    pub fn readlink(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
    ) -> Result<Vec<u8>, Errno> {
        let pinned = self.lookup_path(thread, fs_ctx, path, LookupFlags::EMPTY)?;
        let res = (|| {
            let fs = self
                .mounts
                .get_fs_for_thread(thread, pinned.mount)
                .ok_or(Errno::ENOENT)?;
            let is_sym = {
                let pin = thread.pin();
                fs.inode_mode_lockfree(&pin, pinned.inode)
                    .ok_or(Errno::ENOENT)
                    .map(is_symlink)?
            };
            if !is_sym {
                return Err(Errno::EINVAL);
            }
            fs.readlink_inode(thread, pinned.inode)
        })();
        self.unpin_path(thread, pinned);
        res
    }

    pub fn link(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        oldpath: &[u8],
        newpath: &[u8],
    ) -> Result<(), Errno> {
        self.link_at(thread, fs_ctx, None, oldpath, None, newpath, false)
    }

    /// `linkat(2)`: `old_dir` / `new_dir` (caller-pinned) replace `cwd` as the start of
    /// relative paths; `follow` resolves a trailing symlink in `oldpath` (`AT_SYMLINK_FOLLOW`).
    #[allow(clippy::too_many_arguments)]
    pub fn link_at(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        old_dir: Option<PathHandle>,
        oldpath: &[u8],
        new_dir: Option<PathHandle>,
        newpath: &[u8],
        follow: bool,
    ) -> Result<(), Errno> {
        let (root, cwd) = self
            .fs_contexts
            .pin_root_and_cwd(thread, &self.mounts, fs_ctx)?;
        let lookup_flags = if follow {
            LookupFlags::FOLLOW_LAST_SYMLINK
        } else {
            LookupFlags::EMPTY
        };
        let target = self.lookup_path_from(
            thread,
            root.as_handle(),
            old_dir.unwrap_or(cwd.as_handle()),
            oldpath,
            lookup_flags,
        );
        let rp = match &target {
            Ok(_) => lookup_parent(
                &self.mounts,
                thread,
                root.as_handle(),
                new_dir.unwrap_or(cwd.as_handle()),
                newpath,
                Some(&self.walk_stats),
            ),
            Err(e) => Err(*e),
        };
        self.mounts.unpin_path(thread, root);
        self.mounts.unpin_path(thread, cwd);
        let target = target?;
        let rp = match rp {
            Ok(r) => r,
            Err(e) => {
                self.unpin_path(thread, target);
                return Err(root_exists(e));
            }
        };

        let res = (|| {
            if rp.trailing_slash {
                return Err(Errno::ENOTDIR);
            }
            if target.mount != rp.parent.mount {
                return Err(Errno::EXDEV);
            }
            let fs = self
                .mounts
                .get_fs_for_thread(thread, rp.parent.mount)
                .ok_or(Errno::ENOENT)?;
            self.check_namespace_mutable(thread, rp.parent.mount, &fs)?;
            let _ = fs.link_inode(thread, rp.parent.dentry, &rp.name, target.inode, false)?;
            Ok(())
        })();
        self.unpin_path(thread, rp.parent);
        self.unpin_path(thread, target);
        res
    }

    /// Rename `oldpath` to `newpath` (rejecting cross-mount renames with `EXDEV`).
    pub fn rename(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        oldpath: &[u8],
        newpath: &[u8],
        flags: u32,
    ) -> Result<(), Errno> {
        self.rename_at(thread, fs_ctx, None, oldpath, None, newpath, flags)
    }

    /// `renameat2(2)`: `old_dir` / `new_dir` (caller-pinned) replace `cwd` as the start
    /// of relative paths.
    #[allow(clippy::too_many_arguments)]
    pub fn rename_at(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        old_dir: Option<PathHandle>,
        oldpath: &[u8],
        new_dir: Option<PathHandle>,
        newpath: &[u8],
        flags: u32,
    ) -> Result<(), Errno> {
        self.rename_at_with_cred(
            thread,
            fs_ctx,
            old_dir,
            oldpath,
            new_dir,
            newpath,
            flags,
            DacCred::ROOT,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn rename_at_with_cred(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        old_dir: Option<PathHandle>,
        oldpath: &[u8],
        new_dir: Option<PathHandle>,
        newpath: &[u8],
        flags: u32,
        cred: DacCred,
    ) -> Result<(), Errno> {
        let (root, cwd) = self
            .fs_contexts
            .pin_root_and_cwd(thread, &self.mounts, fs_ctx)?;
        let extra = cred.lookup_flags();
        let old_rp = lookup_parent_with_flags(
            &self.mounts,
            thread,
            root.as_handle(),
            old_dir.unwrap_or(cwd.as_handle()),
            oldpath,
            extra,
            Some(&self.walk_stats),
        );
        let new_rp = match &old_rp {
            Ok(_) => lookup_parent_with_flags(
                &self.mounts,
                thread,
                root.as_handle(),
                new_dir.unwrap_or(cwd.as_handle()),
                newpath,
                extra,
                Some(&self.walk_stats),
            ),
            Err(e) => Err(*e),
        };
        self.mounts.unpin_path(thread, root);
        self.mounts.unpin_path(thread, cwd);

        let old_rp = old_rp?;
        let new_rp = match new_rp {
            Ok(r) => r,
            Err(e) => {
                self.unpin_path(thread, old_rp.parent);
                return Err(if flags & crate::abi::RENAME_NOREPLACE != 0 {
                    root_exists(e)
                } else {
                    e
                });
            }
        };

        let res = (|| {
            // Linux `do_renameat2`: `.` and `..` final components fail before mount
            // writability / `EXDEV` checks (`EEXIST` for `newpath` with `RENAME_NOREPLACE`,
            // `EBUSY` otherwise).
            if old_rp.name == b"." || old_rp.name == b".." {
                return Err(Errno::EBUSY);
            }
            if new_rp.name == b"." || new_rp.name == b".." {
                return Err(if flags & crate::abi::RENAME_NOREPLACE != 0 {
                    Errno::EEXIST
                } else {
                    Errno::EBUSY
                });
            }
            if old_rp.parent.mount != new_rp.parent.mount {
                return Err(Errno::EXDEV);
            }
            let fs = self
                .mounts
                .get_fs_for_thread(thread, old_rp.parent.mount)
                .ok_or(Errno::ENOENT)?;
            if !cred.cap_dac_override {
                let old_meta = fs.read_inode_meta(old_rp.parent.inode)?;
                cred.check_inode(
                    old_meta.mode,
                    old_meta.uid,
                    old_meta.gid,
                    MAY_WRITE | MAY_EXEC,
                )?;
                if new_rp.parent.inode != old_rp.parent.inode {
                    let new_meta = fs.read_inode_meta(new_rp.parent.inode)?;
                    cred.check_inode(
                        new_meta.mode,
                        new_meta.uid,
                        new_meta.gid,
                        MAY_WRITE | MAY_EXEC,
                    )?;
                }
            }
            // Same-dentry no-op rename succeeds before read-only / non-mutable FS checks
            // (matches Linux `/sys` where `rename(p, p)` returns 0).
            if flags == 0
                && old_rp.parent.dentry == new_rp.parent.dentry
                && old_rp.name == new_rp.name
            {
                let mode = child_mode(thread, &fs, old_rp.parent.dentry, &old_rp.name)?;
                if (old_rp.trailing_slash || new_rp.trailing_slash) && !is_dir(mode) {
                    return Err(Errno::ENOTDIR);
                }
                return Ok(());
            }
            self.check_namespace_mutable(thread, old_rp.parent.mount, &fs)?;
            fs.rename_with_slash(
                thread,
                old_rp.parent.dentry,
                &old_rp.name,
                new_rp.parent.dentry,
                &new_rp.name,
                flags,
                old_rp.trailing_slash,
                new_rp.trailing_slash,
            )
        })();
        self.unpin_path(thread, new_rp.parent);
        self.unpin_path(thread, old_rp.parent);
        res
    }

    pub fn stat(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
    ) -> Result<Stat, Errno> {
        self.stat_with_flags(thread, fs_ctx, path, LookupFlags::FOLLOW_LAST_SYMLINK)
    }

    pub fn lstat(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
    ) -> Result<Stat, Errno> {
        self.stat_with_flags(thread, fs_ctx, path, LookupFlags::EMPTY)
    }

    fn stat_with_flags(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
        flags: LookupFlags,
    ) -> Result<Stat, Errno> {
        let pinned = self.lookup_path(thread, fs_ctx, path, flags)?;
        let res = self
            .mounts
            .get_fs_for_thread(thread, pinned.mount)
            .ok_or(Errno::ENOENT)
            .and_then(|fs| fs.stat_inode(pinned.inode));
        self.unpin_path(thread, pinned);
        res
    }

    /// `stat` plus `statx` mount attributes ([`Self::mount_attrs`]) of `path`.
    pub fn stat_with_mount(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
        follow: bool,
    ) -> Result<(Stat, Option<(u64, bool)>), Errno> {
        self.stat_with_mount_cred(thread, fs_ctx, path, follow, DacCred::ROOT)
    }

    /// `stat` plus `statx` mount attributes enforcing DAC directory search for `cred`.
    pub fn stat_with_mount_cred(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
        follow: bool,
        cred: DacCred,
    ) -> Result<(Stat, Option<(u64, bool)>), Errno> {
        let flags = if follow {
            LookupFlags::FOLLOW_LAST_SYMLINK
        } else {
            LookupFlags::EMPTY
        } | cred.lookup_flags();
        let pinned = self.lookup_path(thread, fs_ctx, path, flags)?;
        let res = self
            .mounts
            .get_fs_for_thread(thread, pinned.mount)
            .ok_or(Errno::ENOENT)
            .and_then(|fs| fs.stat_inode(pinned.inode))
            .map(|st| (st, self.mount_attrs(thread, pinned.mount, pinned.dentry)));
        self.unpin_path(thread, pinned);
        res
    }

    /// `fstat` plus `statx` mount attributes ([`Self::mount_attrs`]) of `fd`.
    pub fn fstat_with_mount(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
    ) -> Result<(Stat, Option<(u64, bool)>), Errno> {
        self.with_file_ops(thread, fd_table, fd, |ops, ctx| {
            let st = ops.stat(ctx)?;
            let attrs = ctx
                .mount
                .is_valid()
                .then(|| self.mount_attrs(thread, ctx.mount, ctx.dentry))
                .flatten();
            Ok((st, attrs))
        })
    }

    /// `(stx_mnt_id, STATX_ATTR_MOUNT_ROOT)` for `dentry` reached through `mount`.
    pub fn mount_attrs(
        &self,
        thread: &RegisteredThread,
        mount: Handle<Mount>,
        dentry: Handle<rvisor_kernel_core::kind::Dentry>,
    ) -> Option<(u64, bool)> {
        let pin = thread.pin();
        let meta = self.mounts.meta_lockfree(&pin, mount)?;
        Some((u64::from(mount.index) + 1, meta.root_dentry == dentry))
    }

    // -----------------------------------------------------------------------
    // Opening files & anonymous FileDescriptions (sockets / pipes / eventfd)
    // -----------------------------------------------------------------------

    /// Open `path` and install the new [`FileDescription`] into `fd_table`.
    pub fn open(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        fd_table: &FdTable,
        path: &[u8],
        flags: OpenFlags,
        mode_perms: u32,
    ) -> Result<u32, Errno> {
        let file = self.open_file_description(thread, fs_ctx, path, flags, mode_perms)?;
        let cloexec = flags.contains(OpenFlags::CLOEXEC);
        match fd_table.alloc_fd(file.handle(), cloexec) {
            Ok(fd) => Ok(fd),
            Err(e) => {
                self.unpin_file(thread, file);
                Err(e)
            }
        }
    }

    /// `open` of a magic link to a file without a path (`/proc/self/fd/<n>` of a pipe,
    /// socket or anonymous inode). Sockets and anonymous inodes cannot be reopened (`ENXIO`).
    /// A pipe gets a new description of the end the access mode asks for; a custom kind
    /// (the warden console) goes through its [`FileOps::on_open`].
    fn reopen_pathless(
        &self,
        thread: &RegisteredThread,
        file: Handle<FileDescription>,
        flags: OpenFlags,
    ) -> Result<PinnedFile, Errno> {
        let meta = {
            let pin = thread.pin();
            self.files.meta_lockfree(&pin, file).ok_or(Errno::ENOENT)?
        };
        let kind = FileKind(meta.kind);
        let status = OpenFlags::from_bits(flags.bits() & (O_ACCMODE | O_NONBLOCK | O_APPEND));
        if kind == FileKind::PIPE {
            let end = match flags.bits() & O_ACCMODE {
                O_RDONLY => PIPE_END_READ,
                O_WRONLY => PIPE_END_WRITE,
                _ => PIPE_END_BOTH,
            };
            self.pipes.open_end(meta.backend_id, end, thread)?;
            return self
                .create_anon_file(thread, kind, status, meta.backend_id, end)
                .inspect_err(|_| self.pipes.release_end(meta.backend_id, end, thread));
        }
        if kind.raw() >= FileKind::CUSTOM_BASE
            && let Some(ops) = self.ops.get(kind)
        {
            let (id, aux) = ops.on_open(thread, meta.backend_id, status)?;
            return self
                .create_anon_file(thread, kind, status, id, aux)
                .inspect_err(|_| ops.abort_open(thread, id, aux));
        }
        Err(Errno::ENXIO)
    }

    /// `open(2)` for a task: like [`Self::open`], but a blocking FIFO open waits for the
    /// other end (`EINTR` on a signal, `ERESTARTNOINTR` on stop-the-world, either way with
    /// nothing left to undo).
    #[allow(clippy::too_many_arguments)]
    pub fn open_waiting(
        &self,
        thread: &mut RegisteredThread,
        owner: &PrivateOwner<Task>,
        fs_ctx: Handle<FsContext>,
        fd_table: &FdTable,
        path: &[u8],
        flags: OpenFlags,
        mode_perms: u32,
    ) -> Result<u32, Errno> {
        self.open_waiting_with_cred(
            thread,
            owner,
            fs_ctx,
            fd_table,
            path,
            flags,
            mode_perms,
            DacCred::ROOT,
        )
    }

    /// `open(2)` for a task enforcing DAC permissions for `cred`.
    #[allow(clippy::too_many_arguments)]
    pub fn open_waiting_with_cred(
        &self,
        thread: &mut RegisteredThread,
        owner: &PrivateOwner<Task>,
        fs_ctx: Handle<FsContext>,
        fd_table: &FdTable,
        path: &[u8],
        flags: OpenFlags,
        mode_perms: u32,
        cred: DacCred,
    ) -> Result<u32, Errno> {
        let (target, spec, ino, fifo_wait) =
            match self.open_target(thread, fs_ctx, path, flags, mode_perms, cred)? {
                OpenTarget::Path(target, spec, ino, fifo_wait) => (target, spec, ino, fifo_wait),
                OpenTarget::Reopened(file) => {
                    return self.install_opened(thread, fd_table, file, flags);
                }
            };
        if let Some(seen) = fifo_wait
            && let Err(e) =
                self.pipes
                    .wait_fifo_partner(spec.backend_id, spec.backend_aux, seen, owner, thread)
        {
            self.unpin_path(thread, target);
            return Err(e);
        }
        let file = self.alloc_opened(thread, target, spec, ino)?;
        self.install_opened(thread, fd_table, file, flags)
    }

    fn install_opened(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        file: PinnedFile,
        flags: OpenFlags,
    ) -> Result<u32, Errno> {
        match fd_table.alloc_fd(file.handle(), flags.contains(OpenFlags::CLOEXEC)) {
            Ok(fd) => Ok(fd),
            Err(e) => {
                self.unpin_file(thread, file);
                Err(e)
            }
        }
    }

    /// Open `path` and return a [`PinnedFile`] (not yet installed in any `FdTable`).
    /// A blocking FIFO open does not wait for its partner here; see [`Self::open_waiting`].
    pub fn open_file_description(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
        flags: OpenFlags,
        mode_perms: u32,
    ) -> Result<PinnedFile, Errno> {
        match self.open_target(thread, fs_ctx, path, flags, mode_perms, DacCred::ROOT)? {
            OpenTarget::Path(target, spec, ino, _) => self.alloc_opened(thread, target, spec, ino),
            OpenTarget::Reopened(file) => Ok(file),
        }
    }

    /// Resolve, check and prepare an open: the pinned target, the description to allocate,
    /// the inode number, and the partner counter a blocking FIFO open must wait on.
    fn open_target(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
        flags: OpenFlags,
        mode_perms: u32,
        cred: DacCred,
    ) -> Result<OpenTarget, Errno> {
        let nofollow = flags.contains(OpenFlags::NOFOLLOW);
        let follow_flags = if nofollow {
            LookupFlags::EMPTY
        } else {
            LookupFlags::FOLLOW_LAST_SYMLINK
        } | cred.lookup_flags();

        let mut newly_created = false;
        let target = if flags.contains(OpenFlags::CREAT) && !flags.contains(OpenFlags::PATH) {
            let excl = flags.contains(OpenFlags::EXCL);
            if excl {
                newly_created = true;
                self.create_for_open(thread, fs_ctx, path, mode_perms, true, nofollow, cred)?
            } else {
                const MAX_CREAT_RETRIES: usize = 64;
                let mut resolved = None;
                for _ in 0..MAX_CREAT_RETRIES {
                    match self.lookup_path(thread, fs_ctx, path, follow_flags) {
                        Ok(existing) => {
                            resolved = Some(existing);
                            break;
                        }
                        Err(Errno::ENOENT) => {
                            match self.create_for_open(
                                thread, fs_ctx, path, mode_perms, false, nofollow, cred,
                            ) {
                                Ok(created) => {
                                    newly_created = true;
                                    resolved = Some(created);
                                    break;
                                }
                                Err(Errno::EEXIST) => {
                                    // Concurrent creator won (or dangling-symlink target appeared):
                                    // retry lookup/open cleanly.
                                    continue;
                                }
                                Err(e) => return Err(e),
                            }
                        }
                        Err(e) => return Err(e),
                    }
                }
                match resolved {
                    Some(p) => p,
                    None => self.lookup_path(thread, fs_ctx, path, follow_flags)?,
                }
            }
        } else {
            self.lookup_path(thread, fs_ctx, path, follow_flags)?
        };
        self.open_target_pinned(thread, fs_ctx, target, flags, cred, newly_created)
    }

    /// Open the file at an already resolved `target`, whose pins move into the new
    /// [`FileDescription`] (`execveat` of an `O_PATH` descriptor). Like
    /// [`Self::open_file_description`], a blocking FIFO open does not wait.
    pub fn open_pinned_path(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        target: PinnedPath,
        flags: OpenFlags,
    ) -> Result<PinnedFile, Errno> {
        match self.open_target_pinned(thread, fs_ctx, target, flags, DacCred::ROOT, false)? {
            OpenTarget::Path(target, spec, ino, _) => self.alloc_opened(thread, target, spec, ino),
            OpenTarget::Reopened(file) => Ok(file),
        }
    }

    fn open_target_pinned(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        target: PinnedPath,
        flags: OpenFlags,
        cred: DacCred,
        newly_created: bool,
    ) -> Result<OpenTarget, Errno> {
        let fs = match self.mounts.get_fs_for_thread(thread, target.mount) {
            Some(f) => f,
            None => {
                self.unpin_path(thread, target);
                return Err(Errno::ENOENT);
            }
        };
        let meta = match fs.read_inode_meta(target.inode) {
            Ok(m) => m,
            Err(e) => {
                self.unpin_path(thread, target);
                return Err(e);
            }
        };

        let is_path = flags.contains(OpenFlags::PATH);
        let truncates = flags.contains(OpenFlags::TRUNC) && !is_path;
        let check = if is_dir(meta.mode) && flags.contains(OpenFlags::CREAT) && !is_path {
            Err(Errno::EISDIR)
        } else if flags.contains(OpenFlags::DIRECTORY) && !is_dir(meta.mode) {
            Err(Errno::ENOTDIR)
        } else if flags.contains(OpenFlags::NOFOLLOW) && is_symlink(meta.mode) && !is_path {
            Err(Errno::ELOOP)
        } else if is_dir(meta.mode) && (flags.is_writable() || truncates) {
            Err(Errno::EISDIR)
        } else if is_dir(meta.mode) && flags.contains(OpenFlags::DIRECT) && !is_path {
            Err(Errno::EINVAL)
        } else if is_path {
            Ok(())
        } else if is_blk(meta.mode) || is_sock(meta.mode) {
            Err(Errno::ENXIO)
        } else {
            Ok(())
        };
        if let Err(e) = check {
            self.unpin_path(thread, target);
            return Err(e);
        }
        if !is_path && !newly_created {
            let mut perm_mask = match flags.bits() & O_ACCMODE {
                O_RDONLY => MAY_READ,
                O_WRONLY => MAY_WRITE,
                2 => MAY_READ | MAY_WRITE, // O_RDWR
                _ => 0,                    // O_WRONLY | O_RDWR: neither read nor write
            };
            if truncates {
                perm_mask |= MAY_WRITE;
            }
            if let Err(e) = cred.check_inode(meta.mode, meta.uid, meta.gid, perm_mask) {
                self.unpin_path(thread, target);
                return Err(e);
            }
        }
        if is_symlink(meta.mode)
            && !is_path
            && let Some(MagicLink::File(file)) = fs.magic_link(thread, target.inode)
        {
            self.unpin_path(thread, target);
            return self
                .reopen_pathless(thread, file, flags)
                .map(OpenTarget::Reopened);
        }
        if (flags.is_writable() || (truncates && is_reg(meta.mode)))
            && !is_chr(meta.mode)
            && !is_fifo(meta.mode)
            && !is_sock(meta.mode)
            && let Err(e) = self.check_mount_writable(thread, target.mount)
        {
            self.unpin_path(thread, target);
            return Err(e);
        }

        let mut kind = FileKind::from_raw(meta.file_kind);
        let mut meta = meta;
        if kind == FileKind::CHAR_DEV && is_chr(meta.mode) && meta.backend_id == 0 && !is_path {
            meta.backend_id = char_dev_for_rdev(meta.rdev);
            if meta.backend_id == 0 {
                self.unpin_path(thread, target);
                return Err(Errno::ENXIO);
            }
        }
        if truncates && is_reg(meta.mode) {
            if fs.has_backing_mutations()
                && let Err(e) = fs.setattr_in_backing(
                    thread,
                    target.inode,
                    &BackingSetattr {
                        size: Some(0),
                        ..BackingSetattr::default()
                    },
                )
            {
                self.unpin_path(thread, target);
                return Err(e);
            }
            match fs.truncate_inode(thread, target.inode, 0) {
                Ok(true) => {
                    fs.set_dentry_evictable(thread, target.dentry, false);
                }
                Ok(false) => {
                    if kind == FileKind::REGULAR {
                        let _ = self
                            .mem_store
                            .truncate_with_fs(meta.backend_id, 0, Some(&fs));
                        let now = host().realtime_nanos();
                        let _ = fs.update_inode_meta(target.inode, |m| {
                            m.size = self.mem_store.file_size(meta.backend_id).unwrap_or(0);
                            m.mtime_ns = now;
                            m.ctime_ns = now;
                        });
                    } else if fs.has_backing_mutations() && kind.raw() >= FileKind::CUSTOM_BASE {
                        let now = host().realtime_nanos();
                        let _ = fs.update_inode_meta(target.inode, |m| {
                            m.size = 0;
                            m.mtime_ns = now;
                            m.ctime_ns = now;
                        });
                    }
                }
                Err(e) => {
                    self.unpin_path(thread, target);
                    return Err(e);
                }
            }
        }

        let mut fifo_wait = None;
        let (backend_id, backend_aux) = if flags.contains(OpenFlags::PATH) {
            (meta.backend_id, 0)
        } else if is_fifo(meta.mode) {
            let end = match flags.access_mode() {
                O_RDONLY => PIPE_END_READ,
                O_WRONLY => PIPE_END_WRITE,
                _ => PIPE_END_BOTH,
            };
            let nonblock = flags.contains(OpenFlags::NONBLOCK);
            match self
                .pipes
                .fifo_open(thread, (fs.id().0, meta.ino), end, nonblock)
            {
                Ok(open) => {
                    kind = FileKind::PIPE;
                    fifo_wait = open.wait_for_partner;
                    (open.pipe_id, open.backend_aux)
                }
                Err(e) => {
                    self.unpin_path(thread, target);
                    return Err(e);
                }
            }
        } else if kind == FileKind::ATTR {
            let open_id = self.attr_store.alloc_open();
            (open_id, meta.backend_id)
        } else if kind == FileKind::CHAR_DEV && meta.backend_id == CHAR_DEV_PTMX {
            match self.ptys.open_ptmx(thread) {
                Ok((pty_id, pty_idx)) => {
                    kind = FileKind::PTY_MASTER;
                    (pty_id, pty_idx as u64)
                }
                Err(e) => {
                    self.unpin_path(thread, target);
                    return Err(e);
                }
            }
        } else if kind == FileKind::CHAR_DEV && meta.backend_id == CHAR_DEV_TTY {
            let ctty = match self.fs_contexts.controlling_tty(fs_ctx) {
                Ok(Some(id)) => id,
                Ok(None) => {
                    self.unpin_path(thread, target);
                    return Err(Errno::ENXIO);
                }
                Err(e) => {
                    self.unpin_path(thread, target);
                    return Err(e);
                }
            };
            match self.ptys.open_slave(ctty, true) {
                Ok(pty_idx) => {
                    kind = FileKind::PTY_SLAVE;
                    (ctty, pty_idx as u64)
                }
                Err(e) => {
                    self.unpin_path(thread, target);
                    return Err(e);
                }
            }
        } else if kind == FileKind::PTY_SLAVE {
            match self.ptys.open_slave(meta.backend_id, false) {
                Ok(pty_idx) => (meta.backend_id, pty_idx as u64),
                Err(e) => {
                    self.unpin_path(thread, target);
                    return Err(e);
                }
            }
        } else if kind.raw() >= FileKind::CUSTOM_BASE {
            let Some(ops) = self.ops.get(kind) else {
                self.unpin_path(thread, target);
                return Err(Errno::ENXIO);
            };
            match ops.on_open(thread, meta.backend_id, flags) {
                Ok(ids) => ids,
                Err(e) => {
                    self.unpin_path(thread, target);
                    return Err(e);
                }
            }
        } else {
            (meta.backend_id, 0)
        };

        let spec = FileDescSpec {
            kind,
            flags,
            mount: target.mount,
            dentry: target.dentry,
            inode: target.inode,
            backend_id,
            backend_aux,
        };
        Ok(OpenTarget::Path(target, spec, meta.ino, fifo_wait))
    }

    /// Allocate the description prepared by [`Self::open_target`], transferring
    /// `target`'s mount + dentry pins into it.
    fn alloc_opened(
        &self,
        thread: &RegisteredThread,
        target: PinnedPath,
        spec: FileDescSpec,
        ino: u64,
    ) -> Result<PinnedFile, Errno> {
        let FileDescSpec {
            kind,
            flags,
            backend_id,
            backend_aux,
            ..
        } = spec;
        match self.files.alloc(thread, spec) {
            Ok(file_h) => {
                if kind == FileKind::ATTR
                    && !flags.contains(OpenFlags::PATH)
                    && let Err(e) = self.attr_store.notify_open(
                        file_h,
                        target.inode,
                        ino,
                        flags,
                        backend_id,
                        backend_aux,
                    )
                {
                    self.unpin_file(thread, PinnedFile(file_h));
                    return Err(e);
                }
                Ok(PinnedFile(file_h))
            }
            Err(e) => {
                if !flags.contains(OpenFlags::PATH) {
                    if kind == FileKind::ATTR {
                        self.attr_store.release_open(backend_id);
                    } else if kind == FileKind::PTY_MASTER {
                        self.ptys.release_master(backend_id, thread);
                    } else if kind == FileKind::PTY_SLAVE {
                        self.ptys.release_slave(backend_id, thread);
                    } else if kind == FileKind::PIPE {
                        self.pipes.release_end(backend_id, backend_aux, thread);
                    } else if kind.raw() >= FileKind::CUSTOM_BASE
                        && let Some(ops) = self.ops.get(kind)
                    {
                        ops.abort_open(thread, backend_id, backend_aux);
                    }
                }
                self.unpin_path(thread, target);
                Err(e)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn create_for_open(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
        mode_perms: u32,
        excl: bool,
        nofollow: bool,
        cred: DacCred,
    ) -> Result<PinnedPath, Errno> {
        let umask = self.fs_contexts.umask(fs_ctx)?;
        let (root, mut cur_start) =
            self.fs_contexts
                .pin_root_and_cwd(thread, &self.mounts, fs_ctx)?;
        let mut cur_path = path.to_vec();
        let mut symlink_depth = 0usize;

        let res = loop {
            let rp = match lookup_parent_with_flags(
                &self.mounts,
                thread,
                root.as_handle(),
                cur_start.as_handle(),
                &cur_path,
                cred.lookup_flags(),
                Some(&self.walk_stats),
            ) {
                Ok(r) => r,
                Err(e) => break Err(root_exists(e)),
            };

            if rp.trailing_slash {
                self.unpin_path(thread, rp.parent);
                break Err(Errno::EISDIR);
            }

            let Some(fs) = self.mounts.get_fs_for_thread(thread, rp.parent.mount) else {
                self.unpin_path(thread, rp.parent);
                break Err(Errno::ENOENT);
            };

            // For `O_CREAT` without `O_EXCL` and without `O_NOFOLLOW`, follow a dangling
            // symlink chain and create the final target instead of returning `EEXIST`.
            if !excl && !nofollow {
                match fs.lookup_child_pinned(thread, rp.parent.dentry, &rp.name) {
                    Ok(existing_dentry) => {
                        let (inode_h, is_sym) = {
                            let pin = thread.pin();
                            let inode_h = fs
                                .dentry_cold
                                .get(&pin, &fs.dentries, existing_dentry)
                                .map_or(Handle::INVALID, |c| c.inode.load(Ordering::Acquire));
                            let sym = fs
                                .inode_mode_lockfree(&pin, inode_h)
                                .is_some_and(is_symlink);
                            (inode_h, sym)
                        };
                        let sym_target = if is_sym {
                            fs.readlink_inode(thread, inode_h).ok()
                        } else {
                            None
                        };
                        fs.unpin_dentry(thread, existing_dentry);
                        if is_sym {
                            symlink_depth += 1;
                            if symlink_depth > MAXSYMLINKS {
                                self.unpin_path(thread, rp.parent);
                                break Err(Errno::ELOOP);
                            }
                            let Some(target) = sym_target else {
                                self.unpin_path(thread, rp.parent);
                                break Err(Errno::ENOENT);
                            };
                            if target.is_empty() {
                                self.unpin_path(thread, rp.parent);
                                break Err(Errno::ENOENT);
                            }
                            if target[0] == b'/' {
                                self.unpin_path(thread, rp.parent);
                            } else {
                                let old_start = core::mem::replace(&mut cur_start, rp.parent);
                                self.unpin_path(thread, old_start);
                            }
                            cur_path = target;
                            continue;
                        }
                        // Target now exists as a non-symlink (concurrent creator won): signal
                        // `EEXIST` so the outer `O_CREAT` loop retries `lookup_path`.
                        self.unpin_path(thread, rp.parent);
                        break Err(Errno::EEXIST);
                    }
                    Err(Errno::ENOENT) => {}
                    Err(e) => {
                        self.unpin_path(thread, rp.parent);
                        break Err(e);
                    }
                }
            }

            let create_res = (|| {
                self.check_namespace_mutable(thread, rp.parent.mount, &fs)?;
                if !cred.cap_dac_override {
                    if excl && child_mode(thread, &fs, rp.parent.dentry, &rp.name).is_ok() {
                        return Err(Errno::EEXIST);
                    }
                    let pmeta = fs.read_inode_meta(rp.parent.inode)?;
                    cred.check_inode(pmeta.mode, pmeta.uid, pmeta.gid, MAY_WRITE | MAY_EXEC)?;
                }
                let (child_dentry, child_inode) = if let Some((mut spec, fc)) =
                    fs.prepare_regular_file(thread, mode_perms & !umask)?
                {
                    spec.uid = cred.fsuid;
                    spec.gid = cred.fsgid;
                    match fs.create_entry(thread, rp.parent.dentry, &rp.name, &spec, true) {
                        Ok(pair) => pair,
                        Err(e) => {
                            fs.abort_regular_file(thread, &spec, fc);
                            return Err(e);
                        }
                    }
                } else {
                    let backend_id = self.mem_store.alloc_buffer();
                    let mut spec = CreateInodeSpec::regular(mode_perms & !umask, backend_id);
                    spec.uid = cred.fsuid;
                    spec.gid = cred.fsgid;
                    match fs.create_entry(thread, rp.parent.dentry, &rp.name, &spec, true) {
                        Ok((child_dentry, child_inode)) => {
                            if fs.has_backing_mutations()
                                && let Ok(meta) = fs.read_inode_meta(child_inode)
                                && (meta.file_kind != FileKind::REGULAR.raw()
                                    || meta.backend_id != backend_id)
                            {
                                self.mem_store.remove_buffer(thread, backend_id);
                            }
                            (child_dentry, child_inode)
                        }
                        Err(e) => {
                            self.mem_store.remove_buffer(thread, backend_id);
                            return Err(e);
                        }
                    }
                };
                let pin_ok = {
                    let pin = thread.pin();
                    self.mounts.try_pin_mount(&pin, rp.parent.mount)
                };
                if !pin_ok {
                    fs.unpin_dentry(thread, child_dentry);
                    return Err(Errno::ENOENT);
                }
                Ok(PinnedPath {
                    mount: rp.parent.mount,
                    dentry: child_dentry,
                    inode: child_inode,
                })
            })();
            self.unpin_path(thread, rp.parent);
            break create_res;
        };

        self.mounts.unpin_path(thread, cur_start);
        self.mounts.unpin_path(thread, root);
        res
    }

    /// Create an anonymous (mountless) [`FileDescription`] for sockets (`AF_UNIX`, `AF_INET`,
    /// `AF_NETLINK`), pipes, eventfd, epoll, or PTYs (Issue #13 seam).
    pub fn create_anon_file(
        &self,
        thread: &RegisteredThread,
        kind: FileKind,
        flags: OpenFlags,
        backend_id: u64,
        backend_aux: u64,
    ) -> Result<PinnedFile, Errno> {
        let spec = FileDescSpec {
            kind,
            flags,
            mount: Handle::INVALID,
            dentry: Handle::INVALID,
            inode: Handle::INVALID,
            backend_id,
            backend_aux,
        };
        self.files.alloc(thread, spec).map(PinnedFile)
    }

    /// Create an anonymous [`FileDescription`] and install it into `fd_table`.
    pub fn create_anon_fd(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        kind: FileKind,
        flags: OpenFlags,
        backend_id: u64,
        backend_aux: u64,
    ) -> Result<u32, Errno> {
        let file = self.create_anon_file(thread, kind, flags, backend_id, backend_aux)?;
        let cloexec = flags.contains(OpenFlags::CLOEXEC);
        match fd_table.alloc_fd(file.handle(), cloexec) {
            Ok(fd) => Ok(fd),
            Err(e) => {
                self.unpin_file(thread, file);
                Err(e)
            }
        }
    }

    /// Unpin a [`PinnedFile`] and run final teardown if total refs drop to zero.
    pub fn unpin_file(&self, thread: &RegisteredThread, file: PinnedFile) {
        let _ = self
            .files
            .unpin_and_release(thread, &self.mounts, &self.ops, file.handle());
    }

    /// Drop a poll pin taken with [`FileDescriptionTable::try_pin_poll`] and run final
    /// teardown if it was the last reference.
    pub fn unpin_file_poll(&self, thread: &RegisteredThread, file: Handle<FileDescription>) {
        self.files
            .unpin_poll_and_release(thread, &self.mounts, &self.ops, file);
    }

    // -----------------------------------------------------------------------
    // Metadata mutations: truncate / ftruncate, chmod / fchmod, utimens / futimens
    // -----------------------------------------------------------------------

    /// Truncate or extend the regular file at `path` to `new_len` bytes.
    pub fn truncate(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
        new_len: u64,
    ) -> Result<(), Errno> {
        self.truncate_with_cred(thread, fs_ctx, path, new_len, DacCred::ROOT)
    }

    /// Truncate or extend `path` enforcing DAC permissions and `CAP_FSETID` setuid clearing.
    pub fn truncate_with_cred(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
        new_len: u64,
        cred: DacCred,
    ) -> Result<(), Errno> {
        let target = self.lookup_path(
            thread,
            fs_ctx,
            path,
            LookupFlags::FOLLOW_LAST_SYMLINK | cred.lookup_flags(),
        )?;
        let res = (|| {
            let fs = self
                .mounts
                .get_fs_for_thread(thread, target.mount)
                .ok_or(Errno::ENOENT)?;
            let meta = fs.read_inode_meta(target.inode)?;
            if is_dir(meta.mode) {
                return Err(Errno::EISDIR);
            }
            if !is_reg(meta.mode) {
                return Err(Errno::EINVAL);
            }
            self.check_mount_writable(thread, target.mount)?;
            cred.check_inode(meta.mode, meta.uid, meta.gid, MAY_WRITE)?;
            let kill_suid = !cred.cap_fsetid;
            let kind = FileKind::from_raw(meta.file_kind);
            if fs.has_backing_mutations() {
                let truncatable_kind = kind == FileKind::REGULAR
                    || kind == FileKind::EXTENT_FILE
                    || kind.raw() >= FileKind::CUSTOM_BASE;
                if !truncatable_kind {
                    return Err(Errno::EINVAL);
                }
                fs.setattr_in_backing(
                    thread,
                    target.inode,
                    &BackingSetattr {
                        size: Some(new_len),
                        ..BackingSetattr::default()
                    },
                )?;
            }
            if fs.truncate_inode(thread, target.inode, new_len)? {
                if kill_suid {
                    let _ = fs.update_inode_meta(target.inode, |m| {
                        m.mode = clear_suid_sgid_bits(m.mode);
                    });
                }
                fs.set_dentry_evictable(thread, target.dentry, false);
                return Ok(());
            }
            if kind == FileKind::REGULAR {
                self.mem_store
                    .truncate_with_fs(meta.backend_id, new_len, Some(&fs))?;
                let now = host().realtime_nanos();
                return fs.update_inode_meta(target.inode, |m| {
                    m.size = self.mem_store.file_size(meta.backend_id).unwrap_or(new_len);
                    if kill_suid {
                        m.mode = clear_suid_sgid_bits(m.mode);
                    }
                    m.mtime_ns = now;
                    m.ctime_ns = now;
                });
            }
            if fs.has_backing_mutations() && kind.raw() >= FileKind::CUSTOM_BASE {
                let now = host().realtime_nanos();
                return fs.update_inode_meta(target.inode, |m| {
                    m.size = new_len;
                    if kill_suid {
                        m.mode = clear_suid_sgid_bits(m.mode);
                    }
                    m.mtime_ns = now;
                    m.ctime_ns = now;
                });
            }
            Err(Errno::EINVAL)
        })();
        self.unpin_path(thread, target);
        res
    }

    /// Truncate or extend the open regular file `fd` to `new_len` bytes (`ftruncate`).
    pub fn ftruncate(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        new_len: u64,
    ) -> Result<(), Errno> {
        self.ftruncate_with_cred(thread, fd_table, fd, new_len, DacCred::ROOT)
    }

    /// Truncate or extend open regular file `fd`, clearing setuid/setgid unless `CAP_FSETID`.
    pub fn ftruncate_with_cred(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        new_len: u64,
        cred: DacCred,
    ) -> Result<(), Errno> {
        let kill_suid = !cred.cap_fsetid;
        self.with_pinned_fd_meta(thread, fd_table, fd, |_handle, meta, flags, _off, fs| {
            if !flags.is_writable() {
                return Err(Errno::EINVAL);
            }
            let fs = fs.ok_or(Errno::EINVAL)?;
            let kind = FileKind::from_raw(meta.kind);
            if !is_reg(fs.read_inode_meta(meta.inode)?.mode) {
                return Err(Errno::EINVAL);
            }
            if meta.mount.is_valid() {
                self.check_mount_writable(thread, meta.mount)?;
            }
            if fs.has_backing_mutations() {
                let truncatable_kind = kind == FileKind::REGULAR
                    || kind == FileKind::EXTENT_FILE
                    || kind.raw() >= FileKind::CUSTOM_BASE;
                if !truncatable_kind {
                    return Err(Errno::EINVAL);
                }
                fs.setattr_in_backing(
                    thread,
                    meta.inode,
                    &BackingSetattr {
                        size: Some(new_len),
                        ..BackingSetattr::default()
                    },
                )?;
            }
            if fs.truncate_inode(thread, meta.inode, new_len)? {
                if kill_suid {
                    let _ = fs.update_inode_meta(meta.inode, |m| {
                        m.mode = clear_suid_sgid_bits(m.mode);
                    });
                }
                if meta.dentry.is_valid() {
                    fs.set_dentry_evictable(thread, meta.dentry, false);
                }
                return Ok(());
            }
            if kind == FileKind::REGULAR {
                self.mem_store
                    .truncate_with_fs(meta.backend_id, new_len, Some(fs))?;
                let now = host().realtime_nanos();
                return fs.update_inode_meta(meta.inode, |m| {
                    m.size = self.mem_store.file_size(meta.backend_id).unwrap_or(new_len);
                    if kill_suid {
                        m.mode = clear_suid_sgid_bits(m.mode);
                    }
                    m.mtime_ns = now;
                    m.ctime_ns = now;
                });
            }
            if fs.has_backing_mutations() && kind.raw() >= FileKind::CUSTOM_BASE {
                let now = host().realtime_nanos();
                return fs.update_inode_meta(meta.inode, |m| {
                    m.size = new_len;
                    if kill_suid {
                        m.mode = clear_suid_sgid_bits(m.mode);
                    }
                    m.mtime_ns = now;
                    m.ctime_ns = now;
                });
            }
            Err(Errno::EINVAL)
        })
    }

    /// Update permission mode bits on `path` (`chmod`, preserving `S_IFMT`).
    pub fn chmod(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
        mode_perms: u32,
    ) -> Result<(), Errno> {
        let target = self.lookup_path(thread, fs_ctx, path, LookupFlags::FOLLOW_LAST_SYMLINK)?;
        let res = (|| {
            self.check_mount_writable(thread, target.mount)?;
            let fs = self
                .mounts
                .get_fs_for_thread(thread, target.mount)
                .ok_or(Errno::ENOENT)?;
            if fs.has_backing_mutations() {
                let cur_mode = fs.read_inode_meta(target.inode)?.mode;
                let new_mode = (cur_mode & S_IFMT) | (mode_perms & S_ALLPERMS);
                fs.setattr_in_backing(
                    thread,
                    target.inode,
                    &BackingSetattr {
                        mode: Some(new_mode),
                        ..BackingSetattr::default()
                    },
                )?;
            }
            let now = host().realtime_nanos();
            let updated_pts = fs.update_inode_meta(target.inode, |m| {
                m.mode = (m.mode & S_IFMT) | (mode_perms & S_ALLPERMS);
                m.ctime_ns = now;
                (m.file_kind == FileKind::PTY_SLAVE.raw()).then_some((
                    m.backend_id,
                    m.mode & S_ALLPERMS,
                    m.uid,
                    m.gid,
                ))
            })?;
            if let Some((pty_id, mode, uid, gid)) = updated_pts {
                self.ptys.set_pts_metadata(pty_id, mode, uid, gid);
            }
            fs.notify_metadata_changed(thread, Some(target.dentry), target.inode);
            Ok(())
        })();
        self.unpin_path(thread, target);
        res
    }

    /// Update permission mode bits on open descriptor `fd` (`fchmod`).
    pub fn fchmod(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        mode_perms: u32,
    ) -> Result<(), Errno> {
        self.with_pinned_fd_meta(thread, fd_table, fd, |_handle, meta, flags, _off, fs| {
            if flags.contains(OpenFlags::PATH) {
                return Err(Errno::EBADF);
            }
            if meta.mount.is_valid() {
                self.check_mount_writable(thread, meta.mount)?;
            }
            let fs = fs.ok_or(Errno::EINVAL)?;
            if fs.has_backing_mutations() {
                let cur_mode = fs.read_inode_meta(meta.inode)?.mode;
                let new_mode = (cur_mode & S_IFMT) | (mode_perms & S_ALLPERMS);
                fs.setattr_in_backing(
                    thread,
                    meta.inode,
                    &BackingSetattr {
                        mode: Some(new_mode),
                        ..BackingSetattr::default()
                    },
                )?;
            }
            let now = host().realtime_nanos();
            let updated_pts = fs.update_inode_meta(meta.inode, |m| {
                m.mode = (m.mode & S_IFMT) | (mode_perms & S_ALLPERMS);
                m.ctime_ns = now;
                (m.file_kind == FileKind::PTY_SLAVE.raw()).then_some((
                    m.backend_id,
                    m.mode & S_ALLPERMS,
                    m.uid,
                    m.gid,
                ))
            })?;
            if let Some((pty_id, mode, uid, gid)) = updated_pts {
                self.ptys.set_pts_metadata(pty_id, mode, uid, gid);
            }
            fs.notify_metadata_changed(
                thread,
                meta.dentry.is_valid().then_some(meta.dentry),
                meta.inode,
            );
            Ok(())
        })
    }

    /// Update owner `uid` and/or `gid` on `path` (`chown` / `lchown`).
    pub fn chown(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
        uid: Option<u32>,
        gid: Option<u32>,
        follow_symlink: bool,
    ) -> Result<(), Errno> {
        let flags = if follow_symlink {
            LookupFlags::FOLLOW_LAST_SYMLINK
        } else {
            LookupFlags::EMPTY
        };
        let target = self.lookup_path(thread, fs_ctx, path, flags)?;
        let res = (|| {
            self.check_mount_writable(thread, target.mount)?;
            let fs = self
                .mounts
                .get_fs_for_thread(thread, target.mount)
                .ok_or(Errno::ENOENT)?;
            if fs.has_backing_mutations() {
                fs.setattr_in_backing(
                    thread,
                    target.inode,
                    &BackingSetattr {
                        uid,
                        gid,
                        ..BackingSetattr::default()
                    },
                )?;
            }
            let now = host().realtime_nanos();
            let updated_pts = fs.update_inode_meta(target.inode, |m| {
                if let Some(u) = uid {
                    m.uid = u;
                }
                if let Some(g) = gid {
                    m.gid = g;
                }
                if uid.is_some() || gid.is_some() {
                    m.mode = clear_suid_sgid_bits(m.mode);
                    m.ctime_ns = now;
                }
                (m.file_kind == FileKind::PTY_SLAVE.raw()).then_some((
                    m.backend_id,
                    m.mode & S_ALLPERMS,
                    m.uid,
                    m.gid,
                ))
            })?;
            if let Some((pty_id, mode, uid, gid)) = updated_pts {
                self.ptys.set_pts_metadata(pty_id, mode, uid, gid);
            }
            fs.notify_metadata_changed(thread, Some(target.dentry), target.inode);
            Ok(())
        })();
        self.unpin_path(thread, target);
        res
    }

    /// Update owner `uid` and/or `gid` on open descriptor `fd` (`fchown`).
    pub fn fchown(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        uid: Option<u32>,
        gid: Option<u32>,
    ) -> Result<(), Errno> {
        self.with_pinned_fd_meta(thread, fd_table, fd, |_handle, meta, flags, _off, fs| {
            if flags.contains(OpenFlags::PATH) {
                return Err(Errno::EBADF);
            }
            if meta.mount.is_valid() {
                self.check_mount_writable(thread, meta.mount)?;
            }
            let fs = fs.ok_or(Errno::EINVAL)?;
            if fs.has_backing_mutations() {
                fs.setattr_in_backing(
                    thread,
                    meta.inode,
                    &BackingSetattr {
                        uid,
                        gid,
                        ..BackingSetattr::default()
                    },
                )?;
            }
            let now = host().realtime_nanos();
            let updated_pts = fs.update_inode_meta(meta.inode, |m| {
                if let Some(u) = uid {
                    m.uid = u;
                }
                if let Some(g) = gid {
                    m.gid = g;
                }
                if uid.is_some() || gid.is_some() {
                    m.mode = clear_suid_sgid_bits(m.mode);
                    m.ctime_ns = now;
                }
                (m.file_kind == FileKind::PTY_SLAVE.raw()).then_some((
                    m.backend_id,
                    m.mode & S_ALLPERMS,
                    m.uid,
                    m.gid,
                ))
            })?;
            if let Some((pty_id, mode, uid, gid)) = updated_pts {
                self.ptys.set_pts_metadata(pty_id, mode, uid, gid);
            }
            fs.notify_metadata_changed(
                thread,
                meta.dentry.is_valid().then_some(meta.dentry),
                meta.inode,
            );
            Ok(())
        })
    }

    /// Update `atime` and/or `mtime` on `path` (`utimensat`).
    pub fn utimens(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
        atime: UtimeSpec,
        mtime: UtimeSpec,
        follow_symlink: bool,
    ) -> Result<(), Errno> {
        let flags = if follow_symlink {
            LookupFlags::FOLLOW_LAST_SYMLINK
        } else {
            LookupFlags::EMPTY
        };
        let target = self.lookup_path(thread, fs_ctx, path, flags)?;
        let res = (|| {
            self.check_mount_writable(thread, target.mount)?;
            let fs = self
                .mounts
                .get_fs_for_thread(thread, target.mount)
                .ok_or(Errno::ENOENT)?;
            if fs.has_backing_mutations() {
                fs.setattr_in_backing(
                    thread,
                    target.inode,
                    &BackingSetattr {
                        atime,
                        mtime,
                        ..BackingSetattr::default()
                    },
                )?;
            }
            apply_utimens(&fs, target.inode, atime, mtime)?;
            fs.notify_metadata_changed(thread, Some(target.dentry), target.inode);
            Ok(())
        })();
        self.unpin_path(thread, target);
        res
    }

    /// Update `atime` and/or `mtime` on open descriptor `fd` (`futimens`).
    pub fn futimens(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        atime: UtimeSpec,
        mtime: UtimeSpec,
    ) -> Result<(), Errno> {
        self.with_pinned_fd_meta(thread, fd_table, fd, |_handle, meta, flags, _off, fs| {
            if flags.contains(OpenFlags::PATH) {
                return Err(Errno::EBADF);
            }
            if meta.mount.is_valid() {
                self.check_mount_writable(thread, meta.mount)?;
            }
            let fs = fs.ok_or(Errno::EINVAL)?;
            if fs.has_backing_mutations() {
                fs.setattr_in_backing(
                    thread,
                    meta.inode,
                    &BackingSetattr {
                        atime,
                        mtime,
                        ..BackingSetattr::default()
                    },
                )?;
            }
            apply_utimens(fs, meta.inode, atime, mtime)?;
            fs.notify_metadata_changed(
                thread,
                meta.dentry.is_valid().then_some(meta.dentry),
                meta.inode,
            );
            Ok(())
        })
    }

    /// Return the `rvisor-kernel-mm` `Handle<FileContent>` attached to the open descriptor `fd`
    /// (for `mmap(2)`). A `MemFs` / `TmpFs` file moves into the content host here, on its
    /// first `mmap`, if the VFS has one ([`Self::with_content_host`]).
    pub fn file_content_for_fd(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
    ) -> Result<Option<Handle<FileContent>>, Errno> {
        self.with_file_ops(thread, fd_table, fd, |_ops, ctx| {
            if ctx.flags.contains(OpenFlags::PATH) {
                return Err(Errno::EBADF);
            }
            let Some(fs) = ctx.fs else {
                return Ok(None);
            };
            let fc = fs.file_content_of(&thread.pin(), ctx.inode);
            if fc.is_none() && ctx.kind == FileKind::REGULAR {
                return self
                    .mem_store
                    .file_content(thread, ctx.backend_id, fs, ctx.inode);
            }
            Ok(fc)
        })
    }

    /// Build [`VmaOrigin`] metadata for an open descriptor being mapped via `mmap(2)`
    /// or `execve(2)`.
    pub fn vma_origin_for_fd(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        shared: bool,
        override_path: Option<&str>,
    ) -> Result<Option<VmaOrigin>, Errno> {
        self.with_file_ops(thread, fd_table, fd, |ops, ctx| {
            if ctx.flags.contains(OpenFlags::PATH) {
                return Err(Errno::EBADF);
            }
            let st = ops.stat(ctx).ok().or_else(|| {
                let fs = ctx.fs?;
                ctx.inode
                    .is_valid()
                    .then(|| fs.stat_inode(ctx.inode).ok())?
            });
            let (dev, ino) = st.map_or((0, 0), |s| (s.dev, s.ino));
            let has_dentry = ctx.mount.is_valid() && ctx.dentry.is_valid();
            let resolved_path = override_path.map(str::to_string).or_else(|| {
                has_dentry
                    .then(|| {
                        self.mounts
                            .resolve_dentry_path(thread, ctx.mount, ctx.dentry)
                    })
                    .flatten()
            });

            if ctx.kind == FileKind::MEMFD {
                let path =
                    resolved_path.unwrap_or_else(|| format!("/memfd:anon-{}", ctx.backend_id));
                return Ok(Some(VmaOrigin::new(
                    path,
                    dev,
                    ino,
                    Handle::INVALID,
                    Handle::INVALID,
                    true,
                )));
            }

            let is_dev_zero = ctx.kind == FileKind::CHAR_DEV && ctx.backend_id == CHAR_DEV_ZERO;
            if is_dev_zero && shared {
                let path = resolved_path.unwrap_or_else(|| "/dev/zero".to_string());
                return Ok(Some(VmaOrigin::new(
                    path,
                    dev,
                    ino,
                    Handle::INVALID,
                    Handle::INVALID,
                    true,
                )));
            }

            let path = if is_dev_zero {
                resolved_path.unwrap_or_else(|| "/dev/zero".to_string())
            } else {
                let Some(path) = resolved_path else {
                    return Ok(None);
                };
                path
            };

            // Only track live `(mount, dentry)` when `override_path` was not used, so
            // live path reconstruction on rename never clobbers an explicit `DeviceMapping::path`.
            let track_dentry = has_dentry && override_path.is_none();
            let deleted = track_dentry
                && ctx.fs.is_some_and(|fs| {
                    let pin = thread.pin();
                    fs.dentry_pin_word(&pin, ctx.dentry)
                        .is_none_or(|w| (w & (DENTRY_FLAG_UNLINKED | DENTRY_FLAG_DEAD)) != 0)
                });
            Ok(Some(VmaOrigin::new(
                path,
                dev,
                ino,
                if track_dentry {
                    ctx.mount
                } else {
                    Handle::INVALID
                },
                if track_dentry {
                    ctx.dentry
                } else {
                    Handle::INVALID
                },
                deleted,
            )))
        })
    }

    /// Build [`VmaOrigin`] metadata by resolving `path` through `fs_ctx` (used for
    /// cold-booted in-memory ELF images mirrored into the rootfs).
    pub fn vma_origin_for_path(
        &self,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
    ) -> Option<VmaOrigin> {
        let pinned = self
            .lookup_path(thread, fs_ctx, path, LookupFlags::FOLLOW_LAST_SYMLINK)
            .ok()?;
        let res = (|| {
            let fs = self.mounts.get_fs_for_thread(thread, pinned.mount)?;
            let st = fs.stat_inode(pinned.inode).ok()?;
            let resolved = self
                .mounts
                .resolve_dentry_path(thread, pinned.mount, pinned.dentry)?;
            let deleted = {
                let pin = thread.pin();
                fs.dentry_pin_word(&pin, pinned.dentry)
                    .is_none_or(|w| (w & (DENTRY_FLAG_UNLINKED | DENTRY_FLAG_DEAD)) != 0)
            };
            Some(VmaOrigin::new(
                resolved,
                st.dev,
                st.ino,
                pinned.mount,
                pinned.dentry,
                deleted,
            ))
        })();
        self.unpin_path(thread, pinned);
        res
    }

    /// Return `true` if `dentry` on `mount` has been unlinked since it was recorded.
    pub fn is_dentry_unlinked(
        &self,
        thread: &RegisteredThread,
        mount: Handle<Mount>,
        dentry: Handle<Dentry>,
        path: &str,
        dev: u64,
        ino: u64,
    ) -> bool {
        if !mount.is_valid() || !dentry.is_valid() {
            return false;
        }
        let Some(fs) = self.mounts.get_fs_for_thread(thread, mount) else {
            return true;
        };
        {
            let pin = thread.pin();
            if let Some(word) = fs.dentry_pin_word(&pin, dentry) {
                return (word & (DENTRY_FLAG_UNLINKED | DENTRY_FLAG_DEAD)) != 0;
            }
        }
        // Dentry slot was freed (either unlinked + closed, or evicted from a read-through
        // cache): re-check `path` from root without following the final symlink.
        let root_mount = self.mounts.root_mount();
        if !root_mount.is_valid() {
            return true;
        }
        let Some(root_fs) = self.mounts.get_fs_for_thread(thread, root_mount) else {
            return true;
        };
        let root = PathHandle {
            mount: root_mount,
            dentry: root_fs.root_dentry(),
            inode: root_fs.root_inode(),
        };
        let Ok(pinned) =
            self.lookup_path_from(thread, root, root, path.as_bytes(), LookupFlags::EMPTY)
        else {
            return true;
        };
        let same = self
            .mounts
            .get_fs_for_thread(thread, pinned.mount)
            .and_then(|f| f.stat_inode(pinned.inode).ok())
            .is_some_and(|st| st.dev == dev && st.ino == ino);
        self.unpin_path(thread, pinned);
        !same
    }

    // -----------------------------------------------------------------------
    // M2 IPC: Pipes, EventFd, Epoll, Poll/Select, PTY ioctls & Blocking I/O
    // -----------------------------------------------------------------------

    /// Create an anonymous POSIX pipe pair `(read_file, write_file)` (`flags: O_NONBLOCK | O_CLOEXEC`).
    pub fn create_pipe_files(
        &self,
        thread: &RegisteredThread,
        flags: u32,
    ) -> Result<(PinnedFile, PinnedFile), Errno> {
        let parsed = PipeStore::validate_pipe_flags(flags)?;
        let pipe_flags = OpenFlags::from_bits(parsed.bits() & (O_NONBLOCK | O_DIRECT));
        let pipe_id = self.pipes.create_pipe(thread)?;

        let read_file = match self.create_anon_file(
            thread,
            FileKind::PIPE,
            OpenFlags::RDONLY | pipe_flags,
            pipe_id,
            PIPE_END_READ,
        ) {
            Ok(f) => f,
            Err(e) => {
                self.pipes.destroy_pipe(pipe_id, thread);
                return Err(e);
            }
        };
        let write_file = match self.create_anon_file(
            thread,
            FileKind::PIPE,
            OpenFlags::WRONLY | pipe_flags,
            pipe_id,
            PIPE_END_WRITE,
        ) {
            Ok(f) => f,
            Err(e) => {
                // Destroy read end + decrement writers cleanly so pipe does not leak.
                self.unpin_file(thread, read_file);
                self.pipes.destroy_pipe(pipe_id, thread);
                return Err(e);
            }
        };
        Ok((read_file, write_file))
    }

    /// Create a POSIX pipe pair and install `(read_fd, write_fd)` into `fd_table` (`pipe2`).
    pub fn create_pipe(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        flags: u32,
    ) -> Result<(u32, u32), Errno> {
        let parsed = PipeStore::validate_pipe_flags(flags)?;
        let cloexec = parsed.contains(OpenFlags::CLOEXEC);
        let (read_file, write_file) = self.create_pipe_files(thread, flags)?;

        let rfd = match fd_table.alloc_fd(read_file.handle(), cloexec) {
            Ok(fd) => fd,
            Err(e) => {
                self.unpin_file(thread, read_file);
                self.unpin_file(thread, write_file);
                return Err(e);
            }
        };
        match fd_table.alloc_fd(write_file.handle(), cloexec) {
            Ok(wfd) => Ok((rfd, wfd)),
            Err(e) => {
                let _ = self.close(thread, fd_table, rfd);
                self.unpin_file(thread, write_file);
                Err(e)
            }
        }
    }

    /// Query pipe buffer capacity (`fcntl(F_GETPIPE_SZ)`).
    pub fn pipe_get_size(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
    ) -> Result<usize, Errno> {
        self.with_file_ops(thread, fd_table, fd, |_ops, ctx| {
            if ctx.flags.contains(OpenFlags::PATH) {
                return Err(Errno::EBADF);
            }
            if ctx.kind != FileKind::PIPE {
                return Err(Errno::EINVAL);
            }
            self.pipes.get_size(ctx.backend_id)
        })
    }

    /// Resize pipe buffer capacity (`fcntl(F_SETPIPE_SZ)`).
    pub fn pipe_set_size(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        requested: usize,
    ) -> Result<usize, Errno> {
        self.with_file_ops(thread, fd_table, fd, |_ops, ctx| {
            if ctx.flags.contains(OpenFlags::PATH) {
                return Err(Errno::EBADF);
            }
            if ctx.kind != FileKind::PIPE {
                return Err(Errno::EINVAL);
            }
            self.pipes.set_size(ctx.backend_id, requested, thread)
        })
    }

    /// Create an `eventfd2` descriptor and install it into `fd_table`.
    pub fn create_eventfd(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        initval: u32,
        flags: u32,
    ) -> Result<u32, Errno> {
        EventFdStore::validate_flags(flags)?;
        let semaphore = (flags & EFD_SEMAPHORE) != 0;
        let id = self.eventfds.create(thread, initval, semaphore)?;
        let mut open_flags = OpenFlags::RDWR;
        if (flags & EFD_NONBLOCK) != 0 {
            open_flags |= OpenFlags::NONBLOCK;
        }
        if (flags & EFD_CLOEXEC) != 0 {
            open_flags |= OpenFlags::CLOEXEC;
        }
        match self.create_anon_fd(thread, fd_table, FileKind::EVENTFD, open_flags, id, 0) {
            Ok(fd) => Ok(fd),
            Err(e) => {
                self.eventfds.destroy(id, thread);
                Err(e)
            }
        }
    }

    /// Create (`fd == -1`) or update (`fd >= 0`) a Linux `signalfd4(2)` file descriptor.
    pub fn signalfd4(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        owner: &PrivateOwner<Task>,
        fd: i32,
        mask: SigSet,
        flags: u32,
    ) -> Result<u32, Errno> {
        SignalFdStore::validate_flags(flags)?;
        if fd == -1 {
            let task = owner.handle();
            let tg = self
                .tasks
                .task_meta(thread, task)
                .ok_or(Errno::ESRCH)?
                .thread_group;
            let id = self.signalfds.create(task, tg, mask);
            let mut open_flags = OpenFlags::RDWR;
            if (flags & SFD_NONBLOCK) != 0 {
                open_flags |= OpenFlags::NONBLOCK;
            }
            if (flags & SFD_CLOEXEC) != 0 {
                open_flags |= OpenFlags::CLOEXEC;
            }
            match self.create_anon_fd(thread, fd_table, FileKind::SIGNALFD, open_flags, id, 0) {
                Ok(new_fd) => Ok(new_fd),
                Err(e) => {
                    self.signalfds.destroy(id);
                    Err(e)
                }
            }
        } else {
            let fd_u32 = u32::try_from(fd).map_err(|_| Errno::EBADF)?;
            let task = owner.handle();
            let caller = self
                .tasks
                .task_meta(thread, task)
                .map(|m| (task, m.thread_group));
            let pinned = fd_table.get_and_pin(thread, &self.files, fd_u32)?;
            let meta = {
                let pin = thread.pin();
                self.files.meta_lockfree(&pin, pinned.handle())
            };
            let res = match meta {
                Some(m) if FileKind::from_raw(m.kind) == FileKind::SIGNALFD => self
                    .signalfds
                    .update_mask(m.backend_id, mask, caller, thread)
                    .map(|()| fd_u32),
                Some(_) => Err(Errno::EINVAL),
                None => Err(Errno::EBADF),
            };
            self.unpin_file(thread, pinned);
            res
        }
    }

    /// Create an `epoll_create1` descriptor and install it into `fd_table`.
    pub fn epoll_create1(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        flags: u32,
    ) -> Result<u32, Errno> {
        EpollRegistry::validate_create_flags(flags)?;
        let ep_id = self.epoll.create(thread)?;
        let mut open_flags = OpenFlags::RDWR;
        if (flags & EPOLL_CLOEXEC) != 0 {
            open_flags |= OpenFlags::CLOEXEC;
        }
        match self.create_anon_fd(thread, fd_table, FileKind::EPOLL, open_flags, ep_id, 0) {
            Ok(fd) => Ok(fd),
            Err(e) => {
                self.epoll.release_instance(ep_id, thread);
                Err(e)
            }
        }
    }

    /// Execute `epoll_ctl(epfd, op, fd, event)`.
    #[allow(clippy::too_many_arguments)]
    pub fn epoll_ctl(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        epfd: u32,
        op: i32,
        fd: u32,
        event: Option<EpollEvent>,
    ) -> Result<(), Errno> {
        self.epoll
            .epoll_ctl(self, thread, fd_table, epfd, op, fd, event)
    }

    /// Execute `epoll_ctl(epfd, op, fd, event)` in the calling task's context so
    /// task-relative descriptors (such as `signalfd`) evaluate initial readiness
    /// against the caller rather than their creator.
    #[allow(clippy::too_many_arguments)]
    pub fn epoll_ctl_for_task(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        owner: &PrivateOwner<Task>,
        epfd: u32,
        op: i32,
        fd: u32,
        event: Option<EpollEvent>,
    ) -> Result<(), Errno> {
        let task = owner.handle();
        let caller = self
            .tasks
            .task_meta(thread, task)
            .map(|m| (task, m.thread_group));
        self.epoll
            .epoll_ctl_with_caller(self, thread, fd_table, epfd, op, fd, event, caller)
    }

    /// Execute `epoll_wait(epfd, out, deadline)` using [`rvisor_kernel_task::WaitKind::Interruptible`].
    #[allow(clippy::too_many_arguments)]
    pub fn epoll_wait(
        &self,
        fd_table: &FdTable,
        epfd: u32,
        out: &mut [EpollEvent],
        deadline: Option<Deadline>,
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
    ) -> Result<EpollWaitOutcome, Errno> {
        self.epoll
            .epoll_wait(self, fd_table, epfd, out, deadline, owner, thread)
    }

    /// Execute `poll(2)` across `entries` using [`rvisor_kernel_task::WaitKind::Interruptible`].
    pub fn poll_fds(
        &self,
        fd_table: &FdTable,
        entries: &mut [PollFd],
        deadline: Option<Deadline>,
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
    ) -> Result<PollOutcome, Errno> {
        poll_fds(self, fd_table, entries, deadline, owner, thread)
    }

    /// Execute `select(2)` / `pselect6(2)` across read/write/except FD sets.
    #[allow(clippy::too_many_arguments)]
    pub fn select_fds(
        &self,
        fd_table: &FdTable,
        read_fds: &[u32],
        write_fds: &[u32],
        except_fds: &[u32],
        deadline: Option<Deadline>,
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
    ) -> Result<SelectReady, Errno> {
        select_fds(
            self, fd_table, read_fds, write_fds, except_fds, deadline, owner, thread,
        )
    }

    /// Execute a typed PTY `ioctl` (`TCGETS`, `TCSETS*`, `TIOCGWINSZ`, `TIOCSWINSZ`,
    /// `TIOCGPTN`, `TIOCSPTLCK`, `TIOCGPGRP`, `TIOCSPGRP`, `FIONREAD`).
    pub fn pty_ioctl(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        req: PtyIoctl,
    ) -> Result<PtyIoctlResult, Errno> {
        self.with_file_ops(thread, fd_table, fd, |_ops, ctx| {
            if ctx.flags.contains(OpenFlags::PATH) {
                return Err(Errno::EBADF);
            }
            match ctx.kind {
                FileKind::PTY_MASTER => self.ptys.ioctl_typed(ctx.backend_id, true, req, thread),
                FileKind::PTY_SLAVE => self.ptys.ioctl_typed(ctx.backend_id, false, req, thread),
                _ => Err(Errno::ENOTTY),
            }
        })
    }

    /// The PTY behind `fd` as `(pty_id, is_master)`; `ENOTTY` for any other file.
    pub fn pty_of_fd(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
    ) -> Result<(u64, bool), Errno> {
        self.with_file_ops(thread, fd_table, fd, |_ops, ctx| match ctx.kind {
            _ if ctx.flags.contains(OpenFlags::PATH) => Err(Errno::EBADF),
            FileKind::PTY_MASTER => Ok((ctx.backend_id, true)),
            FileKind::PTY_SLAVE => Ok((ctx.backend_id, false)),
            _ => Err(Errno::ENOTTY),
        })
    }

    /// `TIOCGPTPEER`: open the slave end of the PTY master `master_fd` directly
    /// without traversing `/dev/pts/<n>`, installing a new descriptor in `fd_table`
    /// with `flags` (`O_RDWR`/`O_RDONLY`/`O_WRONLY`, `O_NONBLOCK`, `O_CLOEXEC`).
    ///
    /// Returns `(new_fd, pty_id)`.
    pub fn open_pty_peer(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        master_fd: u32,
        flags: OpenFlags,
    ) -> Result<(u32, u64), Errno> {
        let (pty_id, is_master) = self.pty_of_fd(thread, fd_table, master_fd)?;
        if !is_master {
            return Err(Errno::ENOTTY);
        }
        let pty_idx = self.ptys.open_slave(pty_id, false)?;
        let cloexec = flags.contains(OpenFlags::CLOEXEC);
        let status_flags = OpenFlags::from_bits(flags.status_bits() & !OpenFlags::PATH.bits());
        let spec = FileDescSpec {
            kind: FileKind::PTY_SLAVE,
            flags: status_flags,
            mount: Handle::INVALID,
            dentry: Handle::INVALID,
            inode: Handle::INVALID,
            backend_id: pty_id,
            backend_aux: pty_idx as u64,
        };
        let file_h = match self.files.alloc(thread, spec) {
            Ok(h) => h,
            Err(e) => {
                self.ptys.release_slave(pty_id, thread);
                return Err(e);
            }
        };
        match fd_table.alloc_fd_from(0, file_h, cloexec) {
            Ok(new_fd) => Ok((new_fd, pty_id)),
            Err(e) => {
                self.unpin_file(thread, PinnedFile(file_h));
                Err(e)
            }
        }
    }

    /// Re-attach a master descriptor to an already-restored live PTY (used by
    /// the warden to rebuild `TtyConsole` over a restored console PTY without
    /// allocating a new PTY).
    pub fn open_restored_pty_master(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        pty_id: u64,
        flags: OpenFlags,
    ) -> Result<u32, Errno> {
        let (pty_idx, master_open) = self.ptys.pty_console_state(pty_id).ok_or(Errno::ENOENT)?;
        if !master_open {
            return Err(Errno::EIO);
        }
        let cloexec = flags.contains(OpenFlags::CLOEXEC);
        let status_flags = OpenFlags::from_bits(flags.status_bits() & !OpenFlags::PATH.bits());
        let pinned_ptmx = self.try_pin_ptmx(thread);
        let (mount, dentry, inode) = match pinned_ptmx {
            Some(ref p) => (p.mount, p.dentry, p.inode),
            None => (Handle::INVALID, Handle::INVALID, Handle::INVALID),
        };
        let spec = FileDescSpec {
            kind: FileKind::PTY_MASTER,
            flags: status_flags,
            mount,
            dentry,
            inode,
            backend_id: pty_id,
            backend_aux: pty_idx as u64,
        };
        let file_h = match self.files.alloc(thread, spec) {
            Ok(h) => h,
            Err(e) => {
                if let Some(p) = pinned_ptmx {
                    self.unpin_path(thread, p);
                }
                return Err(e);
            }
        };
        match fd_table.alloc_fd_from(0, file_h, cloexec) {
            Ok(new_fd) => Ok(new_fd),
            Err(e) => {
                self.unpin_file(thread, PinnedFile(file_h));
                Err(e)
            }
        }
    }

    pub(crate) fn try_pin_ptmx(&self, thread: &RegisteredThread) -> Option<PinnedPath> {
        if !self.mounts().root_mount().is_valid() {
            return None;
        }
        let ctx = self.create_root_fs_context(thread, 0).ok()?;
        let p = self
            .lookup_path(thread, ctx, b"/dev/ptmx", LookupFlags::FOLLOW_LAST_SYMLINK)
            .ok();
        self.unpin_fs_context(thread, ctx);
        let p = p?;
        let matches = self
            .mounts()
            .get_fs_for_thread(thread, p.mount)
            .and_then(|fs| fs.read_inode_meta(p.inode).ok())
            .is_some_and(|m| {
                m.file_kind == FileKind::CHAR_DEV.raw() && m.backend_id == CHAR_DEV_PTMX
            });
        if matches {
            Some(p)
        } else {
            self.unpin_path(thread, p);
            None
        }
    }

    /// Task-aware blocking read across all file kinds (blocks in `WaitKind::Interruptible`
    /// for pipes, PTYs, and eventfds when `O_NONBLOCK` is not set; falls back to `FileOps::read`
    /// for immediately-ready file kinds).
    pub fn read_blocking(
        &self,
        fd_table: &FdTable,
        fd: u32,
        buf: &mut [u8],
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
    ) -> Result<usize, Errno> {
        let pinned = fd_table.get_and_pin(thread, &self.files, fd)?;
        let (meta, flags) = {
            let pin = thread.pin();
            let m = self.files.meta_lockfree(&pin, pinned.handle());
            let f = self.files.status_flags(&pin, pinned.handle());
            match (m, f) {
                (Some(m), Some(f)) => (m, f),
                _ => {
                    self.unpin_file(thread, pinned);
                    return Err(Errno::EBADF);
                }
            }
        };
        let res = if flags.contains(OpenFlags::PATH) {
            Err(Errno::EBADF)
        } else {
            match FileKind::from_raw(meta.kind) {
                FileKind::PIPE => self.pipes.read_blocking(
                    meta.backend_id,
                    meta.backend_aux,
                    flags,
                    buf,
                    owner,
                    thread,
                ),
                FileKind::EVENTFD => {
                    self.eventfds
                        .read_blocking(meta.backend_id, flags, buf, owner, thread)
                }
                FileKind::SIGNALFD => {
                    self.signalfds
                        .read_blocking(meta.backend_id, flags, buf, owner, thread)
                }
                FileKind::PTY_MASTER => {
                    self.ptys
                        .read_blocking(meta.backend_id, true, flags, buf, owner, thread)
                }
                FileKind::PTY_SLAVE => {
                    self.ptys
                        .read_blocking(meta.backend_id, false, flags, buf, owner, thread)
                }
                _ => self
                    .with_pinned_file_ops(thread, pinned.handle(), |ops, ctx| ops.read(ctx, buf)),
            }
        };
        self.unpin_file(thread, pinned);
        res
    }

    /// Task-aware blocking write across all file kinds (blocks in `WaitKind::Interruptible`
    /// for pipes, PTYs, and eventfds when `O_NONBLOCK` is not set; falls back to `FileOps::write`
    /// for immediately-ready file kinds).
    pub fn write_blocking(
        &self,
        fd_table: &FdTable,
        fd: u32,
        data: &[u8],
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
    ) -> Result<usize, Errno> {
        let pinned = fd_table.get_and_pin(thread, &self.files, fd)?;
        let (meta, flags) = {
            let pin = thread.pin();
            let m = self.files.meta_lockfree(&pin, pinned.handle());
            let f = self.files.status_flags(&pin, pinned.handle());
            match (m, f) {
                (Some(m), Some(f)) => (m, f),
                _ => {
                    self.unpin_file(thread, pinned);
                    return Err(Errno::EBADF);
                }
            }
        };
        let res = if flags.contains(OpenFlags::PATH) {
            Err(Errno::EBADF)
        } else {
            match FileKind::from_raw(meta.kind) {
                FileKind::PIPE => self.pipes.write_blocking(
                    meta.backend_id,
                    meta.backend_aux,
                    flags,
                    data,
                    owner,
                    thread,
                ),
                FileKind::EVENTFD => {
                    self.eventfds
                        .write_blocking(meta.backend_id, flags, data, owner, thread)
                }
                FileKind::PTY_MASTER => {
                    self.ptys
                        .write_blocking(meta.backend_id, true, flags, data, owner, thread)
                }
                FileKind::PTY_SLAVE => {
                    self.ptys
                        .write_blocking(meta.backend_id, false, flags, data, owner, thread)
                }
                _ => self
                    .with_pinned_file_ops(thread, pinned.handle(), |ops, ctx| ops.write(ctx, data)),
            }
        };
        self.unpin_file(thread, pinned);
        res
    }

    // -----------------------------------------------------------------------
    // File I/O dispatch through `FdTable` (lock-free `get_and_pin` -> `FileOps`)
    // -----------------------------------------------------------------------

    fn with_file_ops<R>(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        f: impl FnOnce(&dyn FileOps, &FileOpContext<'_>) -> Result<R, Errno>,
    ) -> Result<R, Errno> {
        struct UnpinGuard<'a> {
            vfs: &'a Vfs,
            thread: &'a RegisteredThread,
            pinned: Option<PinnedFile>,
        }
        impl Drop for UnpinGuard<'_> {
            fn drop(&mut self) {
                if let Some(pinned) = self.pinned.take() {
                    self.vfs.unpin_file(self.thread, pinned);
                }
            }
        }

        let pinned = fd_table.get_and_pin(thread, &self.files, fd)?;
        let handle = pinned.handle();
        let _unpin = UnpinGuard {
            vfs: self,
            thread,
            pinned: Some(pinned),
        };
        self.with_pinned_file_ops(thread, handle, f)
    }

    /// Dispatch a [`FileOps`] call directly on an already-pinned `Handle<FileDescription>`.
    pub fn with_pinned_file_ops<R>(
        &self,
        thread: &RegisteredThread,
        file: Handle<FileDescription>,
        f: impl FnOnce(&dyn FileOps, &FileOpContext<'_>) -> Result<R, Errno>,
    ) -> Result<R, Errno> {
        let (meta, flags, fs) = {
            let pin = thread.pin();
            let meta = self.files.meta_lockfree(&pin, file).ok_or(Errno::EBADF)?;
            let flags = self.files.status_flags(&pin, file).ok_or(Errno::EBADF)?;
            let fs = if meta.mount.is_valid() {
                self.mounts.get_fs_for_thread(thread, meta.mount)
            } else {
                None
            };
            (meta, flags, fs)
        };
        let kind = FileKind::from_raw(meta.kind);
        let ops_arc;
        let ops: &dyn FileOps = if flags.contains(OpenFlags::PATH) {
            // `O_PATH` descriptors never open the underlying device/FIFO/socket;
            // they only support path-level metadata (`fstat`) and reject I/O with `EBADF`.
            &SymlinkFileOps
        } else {
            ops_arc = self.ops.get(kind).ok_or(Errno::ENOSYS)?;
            ops_arc.as_ref()
        };
        let pin = thread.pin();
        let offset = self.files.offset_atomic(&pin, file).ok_or(Errno::EBADF)?;
        let ctx = FileOpContext {
            thread,
            file,
            kind,
            flags,
            mount: meta.mount,
            dentry: meta.dentry,
            inode: meta.inode,
            backend_id: meta.backend_id,
            backend_aux: meta.backend_aux,
            offset,
            fs: fs.as_ref(),
        };
        f(ops, &ctx)
    }

    pub fn read(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        buf: &mut [u8],
    ) -> Result<usize, Errno> {
        self.with_file_ops(thread, fd_table, fd, |ops, ctx| {
            if ctx.flags.contains(OpenFlags::PATH) {
                return Err(Errno::EBADF);
            }
            ops.read(ctx, buf)
        })
    }

    pub fn pread(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<usize, Errno> {
        self.with_file_ops(thread, fd_table, fd, |ops, ctx| {
            if ctx.flags.contains(OpenFlags::PATH) {
                return Err(Errno::EBADF);
            }
            ops.pread(ctx, offset, buf)
        })
    }

    pub fn write(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        data: &[u8],
    ) -> Result<usize, Errno> {
        self.with_file_ops(thread, fd_table, fd, |ops, ctx| {
            if ctx.flags.contains(OpenFlags::PATH) {
                return Err(Errno::EBADF);
            }
            ops.write(ctx, data)
        })
    }

    pub fn pwrite(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        offset: u64,
        data: &[u8],
    ) -> Result<usize, Errno> {
        self.with_file_ops(thread, fd_table, fd, |ops, ctx| {
            if ctx.flags.contains(OpenFlags::PATH) {
                return Err(Errno::EBADF);
            }
            ops.pwrite(ctx, offset, data)
        })
    }

    pub fn lseek(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        whence: SeekFrom,
    ) -> Result<u64, Errno> {
        self.with_file_ops(thread, fd_table, fd, |ops, ctx| {
            if ctx.flags.contains(OpenFlags::PATH) {
                return Err(Errno::EBADF);
            }
            ops.lseek(ctx, whence)
        })
    }

    pub fn fstat(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
    ) -> Result<Stat, Errno> {
        self.with_file_ops(thread, fd_table, fd, |ops, ctx| ops.stat(ctx))
    }

    pub fn readdir(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        max_entries: usize,
    ) -> Result<Vec<Dirent>, Errno> {
        self.with_file_ops(thread, fd_table, fd, |ops, ctx| {
            if ctx.flags.contains(OpenFlags::PATH) {
                return Err(Errno::EBADF);
            }
            ops.readdir(ctx, max_entries)
        })
    }

    pub fn poll_readiness(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
    ) -> Result<PollEvents, Errno> {
        let pinned = fd_table.get_and_pin(thread, &self.files, fd)?;
        let ev = self
            .epoll
            .poll_file_readiness_raw(self, thread, pinned.handle(), 0, None);
        self.unpin_file(thread, pinned);
        Ok(ev)
    }

    /// Pin `fd`, extract its metadata/flags/offset/filesystem under a short epoch pin,
    /// then drop the epoch pin before invoking `f` with zero VFS/table locks held.
    fn with_pinned_fd_meta<R>(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        f: impl FnOnce(
            Handle<FileDescription>,
            FileDescMeta,
            OpenFlags,
            u64,
            Option<&Arc<Filesystem>>,
        ) -> Result<R, Errno>,
    ) -> Result<R, Errno> {
        struct UnpinGuard<'a> {
            vfs: &'a Vfs,
            thread: &'a RegisteredThread,
            pinned: Option<PinnedFile>,
        }
        impl Drop for UnpinGuard<'_> {
            fn drop(&mut self) {
                if let Some(pinned) = self.pinned.take() {
                    self.vfs.unpin_file(self.thread, pinned);
                }
            }
        }

        let pinned = fd_table.get_and_pin(thread, &self.files, fd)?;
        let handle = pinned.handle();
        let _unpin = UnpinGuard {
            vfs: self,
            thread,
            pinned: Some(pinned),
        };
        let (meta, flags, offset_val, fs) = {
            let pin = thread.pin();
            let meta = self.files.meta_lockfree(&pin, handle).ok_or(Errno::EBADF)?;
            let flags = self.files.status_flags(&pin, handle).ok_or(Errno::EBADF)?;
            let offset_val = self
                .files
                .offset_atomic(&pin, handle)
                .map_or(0, |a| a.load(Ordering::Acquire));
            let fs = if meta.mount.is_valid() {
                self.mounts.get_fs_for_thread(thread, meta.mount)
            } else {
                None
            };
            (meta, flags, offset_val, fs)
        };
        f(handle, meta, flags, offset_val, fs.as_ref())
    }

    /// Synchronize an open file descriptor (`fsync(2)` when `datasync == false`,
    /// `fdatasync(2)` when `datasync == true`).
    ///
    /// - Rejects invalid or `O_PATH` descriptors with `EBADF`.
    /// - Built-in `REGULAR`, `DIRECTORY`, `EXTENT_FILE`, and `MEMFD` return `Ok(())`
    ///   immediately on the lock-free fast path.
    /// - Custom kinds (`>= FileKind::CUSTOM_BASE`) dispatch to [`FileOps::fsync`]
    ///   strictly outside all VFS/table locks and with no quiescence epoch pin held
    ///   (returning `EINVAL` if no [`FileOps`] is registered or via the default).
    /// - Built-in non-syncable kinds (pipes, sockets, eventfd, epoll, procfs,
    ///   built-in devices) return `EINVAL`.
    pub fn fsync(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: i32,
        datasync: bool,
    ) -> Result<(), Errno> {
        let fd = u32::try_from(fd).map_err(|_| Errno::EBADF)?;
        self.with_pinned_fd_meta(
            thread,
            fd_table,
            fd,
            |handle, meta, flags, offset_val, fs| {
                if flags.contains(OpenFlags::PATH) {
                    return Err(Errno::EBADF);
                }
                match FileKind::from_raw(meta.kind) {
                    FileKind::REGULAR
                    | FileKind::DIRECTORY
                    | FileKind::EXTENT_FILE
                    | FileKind::MEMFD => Ok(()),
                    kind if kind.raw() >= FileKind::CUSTOM_BASE => {
                        let Some(ops) = self.ops.get(kind) else {
                            return Err(Errno::EINVAL);
                        };
                        let offset = AtomicU64::new(offset_val);
                        let op_ctx = FileOpContext {
                            thread,
                            file: handle,
                            kind,
                            flags,
                            mount: meta.mount,
                            dentry: meta.dentry,
                            inode: meta.inode,
                            backend_id: meta.backend_id,
                            backend_aux: meta.backend_aux,
                            offset: &offset,
                            fs,
                        };
                        ops.fsync(&op_ctx, datasync)
                    }
                    _ => Err(Errno::EINVAL),
                }
            },
        )
    }

    pub fn ioctl(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        cmd: u64,
        arg: u64,
    ) -> Result<u64, Errno> {
        self.with_file_ops(thread, fd_table, fd, |ops, ctx| {
            if ctx.flags.contains(OpenFlags::PATH) {
                return Err(Errno::EBADF);
            }
            ops.ioctl(ctx, cmd, arg)
        })
    }

    /// [`Self::ioctl`] with the caller's guest memory, descriptor table, and offline
    /// round-trip bracket, for devices that copy a parameter block (which may name
    /// other descriptors of the caller) and wait on a host backend.
    ///
    /// Keeps the target open file description pinned, drops the epoch pin before
    /// invoking [`FileOps::ioctl_with_memory`], and hands `&mut RegisteredThread` to
    /// the [`GuestMemoryIo`] context so the device can call `mem.pin_fd(..)` while
    /// online and bracket blocking host round trips with `mem.while_offline(..)`.
    pub fn ioctl_with_memory(
        &self,
        thread: &mut RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        cmd: u64,
        arg: u64,
        mem: &dyn GuestMemoryIo,
    ) -> Result<u64, Errno> {
        let pinned = fd_table.get_and_pin(thread, &self.files, fd)?;
        let handle = pinned.handle();
        let meta_res = {
            let pin = thread.pin();
            let meta = self.files.meta_lockfree(&pin, handle);
            let flags = self.files.status_flags(&pin, handle);
            match (meta, flags) {
                (Some(meta), Some(flags)) => {
                    let fs = if meta.mount.is_valid() {
                        self.mounts.get_fs_for_thread(thread, meta.mount)
                    } else {
                        None
                    };
                    Ok((meta, flags, fs))
                }
                _ => Err(Errno::EBADF),
            }
        };
        let (meta, flags, fs) = match meta_res {
            Ok(v) => v,
            Err(e) => {
                self.unpin_file(thread, pinned);
                return Err(e);
            }
        };
        if flags.contains(OpenFlags::PATH) {
            self.unpin_file(thread, pinned);
            return Err(Errno::EBADF);
        }
        let kind = FileKind::from_raw(meta.kind);
        let Some(ops) = self.ops.get(kind) else {
            self.unpin_file(thread, pinned);
            return Err(Errno::ENOSYS);
        };
        if kind.raw() < FileKind::CUSTOM_BASE {
            let res =
                self.with_pinned_file_ops(thread, handle, |ops, ctx| ops.ioctl(ctx, cmd, arg));
            self.unpin_file(thread, pinned);
            return res;
        }

        struct Caller<'a> {
            vfs: &'a Vfs,
            thread: Mutex<&'a mut RegisteredThread>,
            fd_table: &'a FdTable,
            mem: &'a dyn GuestMemoryIo,
            pins: Mutex<Vec<PinnedFile>>,
            target: Option<PinnedFile>,
        }
        impl GuestMemoryIo for Caller<'_> {
            fn copy_in(&self, addr: u64, dst: &mut [u8]) -> Result<(), Errno> {
                self.mem.copy_in(addr, dst)
            }
            fn copy_out(&self, addr: u64, src: &[u8]) -> Result<(), Errno> {
                self.mem.copy_out(addr, src)
            }
            fn pin_backing(
                &self,
                addr: u64,
                len: u64,
                write: bool,
            ) -> Result<crate::ops::PinnedBacking, Errno> {
                self.mem.pin_backing(addr, len, write)
            }
            fn pin_fd(&self, fd: u32) -> Result<CallerFile, Errno> {
                let thread = self
                    .thread
                    .try_lock()
                    .expect("GuestMemoryIo::pin_fd must be called online (outside while_offline)");
                let files = &self.vfs.files;
                let pinned = self.fd_table.get_and_pin(&thread, files, fd)?;
                let file = pinned.handle();
                self.pins.lock().unwrap().push(pinned);
                let pin = thread.pin();
                let meta = files.meta_lockfree(&pin, file).ok_or(Errno::EBADF)?;
                let flags = files.status_flags(&pin, file).ok_or(Errno::EBADF)?;
                // As `fget`: an `O_PATH` description names no open device.
                if flags.contains(OpenFlags::PATH) {
                    return Err(Errno::EBADF);
                }
                Ok(CallerFile {
                    kind: FileKind::from_raw(meta.kind),
                    flags,
                    backend_id: meta.backend_id,
                    backend_aux: meta.backend_aux,
                })
            }
            fn run_offline(&self, f: &mut dyn FnMut()) {
                let mut thread = self
                    .thread
                    .try_lock()
                    .expect("nested GuestMemoryIo::while_offline is not supported");
                thread.while_offline(f);
            }
        }
        // Dropped after `ops.ioctl_with_memory` returns, so any last unpin runs outside the call.
        impl Drop for Caller<'_> {
            fn drop(&mut self) {
                let thread = self.thread.get_mut().unwrap_or_else(|e| e.into_inner());
                for pinned in self
                    .pins
                    .get_mut()
                    .unwrap_or_else(|e| e.into_inner())
                    .drain(..)
                {
                    self.vfs.unpin_file(thread, pinned);
                }
                if let Some(target) = self.target.take() {
                    self.vfs.unpin_file(thread, target);
                }
            }
        }

        let caller = Caller {
            vfs: self,
            thread: Mutex::new(thread),
            fd_table,
            mem,
            pins: Mutex::new(Vec::new()),
            target: Some(pinned),
        };
        let ioctl_ctx = IoctlFileContext {
            file: handle,
            kind,
            flags,
            mount: meta.mount,
            dentry: meta.dentry,
            inode: meta.inode,
            backend_id: meta.backend_id,
            backend_aux: meta.backend_aux,
            fs: fs.as_ref(),
        };
        ops.ioctl_with_memory(&ioctl_ctx, cmd, arg, &caller)
    }

    /// [`FileOps::mmap`] of descriptor `fd`: the device mapping its file grants `req`,
    /// named by the file's path unless the device named it.
    pub fn mmap_device(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        req: &MmapRequest,
    ) -> Result<DeviceMapping, Errno> {
        self.with_file_ops(thread, fd_table, fd, |ops, ctx| {
            if ctx.flags.contains(OpenFlags::PATH) {
                return Err(Errno::EBADF);
            }
            let mut map = ops.mmap(ctx, req)?;
            if map.path.is_none() {
                let path = self
                    .mounts
                    .resolve_dentry_path(thread, ctx.mount, ctx.dentry);
                map.path = path.map(Arc::from);
            }
            Ok(map)
        })
    }

    pub fn register_waiter(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        listener: Arc<dyn ReadinessListener>,
    ) -> Result<u64, Errno> {
        self.with_file_ops(thread, fd_table, fd, |ops, ctx| {
            ops.register_waiter(ctx, listener)
        })
    }

    pub fn unregister_waiter(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        token: u64,
    ) -> Result<(), Errno> {
        self.with_file_ops(thread, fd_table, fd, |ops, ctx| {
            ops.unregister_waiter(ctx, token);
            Ok(())
        })
    }

    // -----------------------------------------------------------------------
    // FD table lifecycle helpers (flush & release strictly outside FdTable lock)
    // -----------------------------------------------------------------------

    pub fn dup(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        old_fd: u32,
    ) -> Result<u32, Errno> {
        fd_table.dup_from(thread, &self.files, old_fd, 0, false)
    }

    pub fn dup2(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        old_fd: u32,
        new_fd: u32,
    ) -> Result<u32, Errno> {
        let (fd, replaced) = fd_table.dup2(thread, &self.files, old_fd, new_fd)?;
        if let Some(old_file) = replaced {
            let _ = self.close_file(thread, fd_table, old_file);
        }
        Ok(fd)
    }

    pub fn dup3(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        old_fd: u32,
        new_fd: u32,
        flags: u32,
    ) -> Result<u32, Errno> {
        let (fd, replaced) = fd_table.dup3(thread, &self.files, old_fd, new_fd, flags)?;
        if let Some(old_file) = replaced {
            let _ = self.close_file(thread, fd_table, old_file);
        }
        Ok(fd)
    }

    /// Close `fd`: removes it from `fd_table`, drops `LockLevel::FdTable`, runs
    /// `FileOps::flush` (propagating flush error to caller), then unpins/releases.
    pub fn close(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
    ) -> Result<(), Errno> {
        let file = fd_table.remove_fd(fd)?;
        self.close_file(thread, fd_table, file)
    }

    /// Release what one fd held on `file`: the table's POSIX locks on it, then flush and unpin.
    fn close_file(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        file: Handle<FileDescription>,
    ) -> Result<(), Errno> {
        self.release_posix_locks(thread, fd_table, file);
        let res = self.files.flush(thread, &self.mounts, &self.ops, file);
        let _ = self
            .files
            .unpin_and_release(thread, &self.mounts, &self.ops, file);
        res
    }

    /// Close all `FD_CLOEXEC` descriptors in `fd_table` (on `execve`).
    pub fn close_on_exec(&self, thread: &RegisteredThread, fd_table: &FdTable) -> usize {
        let files = fd_table.take_close_on_exec();
        let count = files.len();
        for f in files {
            let _ = self.close_file(thread, fd_table, f);
        }
        count
    }

    /// Close all descriptors in `fd_table` (on process exit).
    pub fn close_all_fds(&self, thread: &RegisteredThread, fd_table: &FdTable) {
        for f in fd_table.drain_all() {
            let _ = self.close_file(thread, fd_table, f);
        }
    }

    /// Clone `fd_table` for `fork(2)`.
    pub fn clone_fd_table(
        &self,
        thread: &RegisteredThread,
        fd_table: &FdTable,
    ) -> Result<Arc<FdTable>, Errno> {
        fd_table.clone_table(thread, &self.files)
    }

    fn check_mount_writable(
        &self,
        thread: &RegisteredThread,
        mount: Handle<Mount>,
    ) -> Result<(), Errno> {
        let pin = thread.pin();
        let meta = self
            .mounts
            .meta_lockfree(&pin, mount)
            .ok_or(Errno::ENOENT)?;
        if MountFlags(meta.flags).contains(MountFlags::RDONLY) {
            return Err(Errno::EROFS);
        }
        Ok(())
    }

    fn check_namespace_mutable(
        &self,
        thread: &RegisteredThread,
        mount: Handle<Mount>,
        fs: &Filesystem,
    ) -> Result<(), Errno> {
        self.check_mount_writable(thread, mount)?;
        if !fs.allows_namespace_mutations() {
            return Err(Errno::EACCES);
        }
        Ok(())
    }
}

/// The mode of the existing child `name` of `parent` (`ENOENT` if there is none).
fn child_mode(
    thread: &RegisteredThread,
    fs: &Filesystem,
    parent: Handle<rvisor_kernel_core::kind::Dentry>,
    name: &[u8],
) -> Result<u32, Errno> {
    let child = fs.lookup_child_pinned(thread, parent, name)?;
    let mode = {
        let pin = thread.pin();
        fs.dentry_cold
            .get(&pin, &fs.dentries, child)
            .and_then(|c| fs.inode_mode_lockfree(&pin, c.inode.load(Ordering::Acquire)))
    };
    fs.unpin_dentry(thread, child);
    mode.ok_or(Errno::ENOENT)
}

fn apply_utimens(
    fs: &Filesystem,
    inode: Handle<rvisor_kernel_core::kind::Inode>,
    atime: UtimeSpec,
    mtime: UtimeSpec,
) -> Result<(), Errno> {
    let now = host().realtime_nanos();
    fs.update_inode_meta(inode, |m| {
        match atime {
            UtimeSpec::Omit => {}
            UtimeSpec::Now => m.atime_ns = now,
            UtimeSpec::Set(ts) => m.atime_ns = ts,
        }
        match mtime {
            UtimeSpec::Omit => {}
            UtimeSpec::Now => m.mtime_ns = now,
            UtimeSpec::Set(ts) => m.mtime_ns = ts,
        }
        if !matches!((atime, mtime), (UtimeSpec::Omit, UtimeSpec::Omit)) {
            m.ctime_ns = now;
        }
    })
}

// Keep `S_IFDIR`, `S_IFLNK`, `S_IFREG` and `Ordering` clearly used / re-exported cleanly.
#[allow(dead_code)]
const _MODE_SANITY: (u32, u32, u32) = (S_IFREG, S_IFDIR, S_IFLNK);
#[allow(dead_code)]
const _ORDERING_SANITY: Ordering = Ordering::Acquire;
