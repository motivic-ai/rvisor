//! Unified Virtual Filesystem façade ([`Vfs`]) tying together per-filesystem table
//! sets, [`MountTable`], lock-free path walk, [`FileDescriptionTable`], [`FdTable`],
//! [`FsContextTable`], [`FileOpsRegistry`], [`AttrFileStore`], and [`MemFileStore`].

mod io;
mod ipc;
mod metadata;
mod open;
mod path;

use crate::abi::MountFlags;
use crate::attr::AttrFileStore;
use crate::cgroupfs::{CgroupConfig, CgroupFs};
use crate::devfs::{CharDevFileOps, DevFs};
use crate::epoll::EpollRegistry;
use crate::eventfd::EventFdStore;
use crate::extentfs::{
    ExtentFileStore, ExtentFs, ExtentFsConfig, ExtentImageSource, FileContentHost,
};
use crate::fd_table::FdTable;
use crate::file::{FileDescriptionTable, FileReleaseHook};
use crate::fs::{Filesystem, FsBudget, TableMemoryTracker};
use crate::fs_context::FsContextTable;
use crate::lock::FileLocks;
use crate::memfs::{DirectoryFileOps, MemFileStore, SymlinkFileOps};
use crate::mount::{MountAttempt, MountTable, PathHandle};
use crate::ops::{FileKind, FileOps, FileOpsRegistry};
use crate::perm::{DacCred, MAY_EXEC};
use crate::pipe::PipeStore;
use crate::procfs::{ProcFs, ProcFsConfig, ProcMemory, ProcProcessRegistry, VfsMountsProvider};
use crate::pty::{DevPtsFs, PtyMasterFileOps, PtyRegistry, PtySlaveFileOps};
use crate::signalfd::SignalFdStore;
use crate::sysfs::{SysFs, SysFsConfig};
use crate::tmpfs::{TmpFs, TmpFsConfig};
use crate::walk::{LookupFlags, WalkStats};
use crate::watch::{FsWatchEventKind, FsWatchRegistry, join_watch_path};
use core::sync::atomic::{AtomicU64, Ordering};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::HostError;
use rvisor_kernel_core::kind::{Dentry, FsContext, Mount};
use rvisor_kernel_table::{Handle, QuiescenceDomain, RegisteredThread, TableSet};
use rvisor_kernel_task::{EpollWakeDrainer, TaskTables, WaitTable};
use std::collections::HashMap;
use std::sync::{Arc, RwLock, Weak};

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
    watches: Arc<FsWatchRegistry>,
    walk_stats: WalkStats,
    proc_memory: RwLock<Option<Arc<dyn ProcMemory>>>,
    proc_processes: Arc<ProcProcessRegistry>,
    proc_files: RwLock<HashMap<u32, Weak<FdTable>>>,
    nr_open: Arc<AtomicU64>,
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
        let watches = Arc::new(FsWatchRegistry::new());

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
            watches,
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

    /// Sandbox-wide filesystem mutation watch registry.
    #[inline]
    pub fn watches(&self) -> &Arc<FsWatchRegistry> {
        &self.watches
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
        if let Some(lock_backend) = root_fs.file_lock_backend() {
            lock_backend.bind_waker(self.locks.waker_for_space(root_fs.id().raw()));
        }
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
        // Bind lock waker before publishing the mount so concurrent waiters on
        // the newly visible filesystem can never observe an unbound waker.
        if let Some(lock_backend) = child_fs.file_lock_backend() {
            lock_backend.bind_waker(self.locks.waker_for_space(child_fs.id().raw()));
        }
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
        let target = self.lookup_path_with_cred(
            thread,
            fs_ctx,
            path,
            LookupFlags::FOLLOW_LAST_SYMLINK | LookupFlags::MUST_BE_DIR | cred.lookup_flags(),
            cred,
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

    /// Emit a watch event for an existing `(mount, dentry)` if any watcher is active.
    pub(super) fn emit_watch_dentry(
        &self,
        thread: &RegisteredThread,
        mount: Handle<Mount>,
        dentry: Handle<Dentry>,
        kind: FsWatchEventKind,
        is_dir: bool,
    ) {
        if !self.watches.has_watchers() || !mount.is_valid() || !dentry.is_valid() {
            return;
        }
        if let Some(path) = self.mounts.resolve_dentry_path(thread, mount, dentry) {
            self.watches.emit(kind, path, None, is_dir);
        }
    }

    /// Emit a watch event for `(parent_mount, parent_dentry)/child_name` if any watcher is active.
    pub(super) fn emit_watch_parent_child(
        &self,
        thread: &RegisteredThread,
        parent_mount: Handle<Mount>,
        parent_dentry: Handle<Dentry>,
        child_name: &[u8],
        kind: FsWatchEventKind,
        is_dir: bool,
    ) {
        if !self.watches.has_watchers() || !parent_mount.is_valid() || !parent_dentry.is_valid() {
            return;
        }
        if let Some(parent_path) =
            self.mounts
                .resolve_dentry_path(thread, parent_mount, parent_dentry)
        {
            let full = join_watch_path(&parent_path, child_name);
            self.watches.emit(kind, full, None, is_dir);
        }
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

fn child_uid(
    thread: &RegisteredThread,
    fs: &Filesystem,
    parent: Handle<rvisor_kernel_core::kind::Dentry>,
    name: &[u8],
) -> Result<u32, Errno> {
    let child = fs.lookup_child_pinned(thread, parent, name)?;
    let ino = {
        let pin = thread.pin();
        fs.dentry_cold
            .get(&pin, &fs.dentries, child)
            .map(|c| c.inode.load(Ordering::Acquire))
    };
    let uid = ino
        .ok_or(Errno::ENOENT)
        .and_then(|h| fs.read_inode_meta(h).map(|m| m.uid));
    fs.unpin_dentry(thread, child);
    uid
}
