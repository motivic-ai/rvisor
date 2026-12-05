use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::{FileDescription, ThreadGroup};
use rvisor_kernel_fs::{
    CgroupConfig, CgroupController, CreateInodeSpec, DevFs, DevPtsFs, FdTable, FileContentHost,
    FileDescSpec, FileKind, MountFlags, OpenFlags, PinnedFile, ProcFsConfig, ProcLimits,
    ProcProcessInfo, RestoredVfsState, SysFsConfig, Vfs, VfsSnapshot, VfsSnapshotError,
};
#[cfg(target_os = "linux")]
use rvisor_kernel_platform::BackingRegistry;
use rvisor_kernel_table::{Handle, RegisteredThread};
use rvisor_kernel_task::TaskTables;
use rvisor_warden_control::{HostCgroupSnapshot, HostMemoryEvents};
use rvisor_warden_data::{
    DATA_FILE_KIND, DATA_FILE_NAME, DATA_FILE_RDEV, DataFile, DataScope, WorkerRelayDataFile,
};
use rvisor_warden_gpu::sandbox::InstalledSandboxGpus;
use rvisor_warden_guestfs::{CustomNodeSpec, GuestFs, GuestFsSnapshotState};
use rvisor_warden_snapshot::SnapshotError;

use crate::bucket::MountedBuckets;
use crate::cgroup::{
    HostCgroupBridge, cgroup_config_from_host_snapshot, sync_host_snapshot_into_controller,
};
use crate::cli::validate_data_namespace;
use crate::error::WardenError;
use crate::tty::TtyConsole;
use crate::volume::MountedVolumes;

use super::console::{ConsoleOps, ConsoleOutputPump, StdinWaker, StdoutWaker};
use super::wire::{ConsoleFdSnapshot, ConsoleTtyState, ProcMetaSnapshot, SavedProcMeta};
use super::{
    BackingDeviceRegistry, CONSOLE_KIND, PreparedImageRoot, SandboxFs, SandboxFsConfig,
    WardenDataFile, build_root_vfs, fs_err, fs_error, mountpoints, show,
};

/// RAII rollback guard for [`RestoredVfsState`] returned by `VfsSnapshot::restore_with_mount_hooks`.
///
/// Closes every restored [`FdTable`] and releases the builder's initial refcount on every
/// restored [`rvisor_kernel_core::kind::FsContext`] if `SandboxFs::restore_with_image_root`
/// returns early on error.
struct RestoredVfsRollback<'a> {
    vfs: Arc<Vfs>,
    thread: &'a RegisteredThread,
    restored: Option<RestoredVfsState>,
}

impl<'a> RestoredVfsRollback<'a> {
    fn new(vfs: Arc<Vfs>, thread: &'a RegisteredThread, restored: RestoredVfsState) -> Self {
        Self {
            vfs,
            thread,
            restored: Some(restored),
        }
    }

    fn state(&self) -> &RestoredVfsState {
        self.restored.as_ref().expect("RestoredVfsRollback armed")
    }

    fn disarm(mut self) -> RestoredVfsState {
        self.restored.take().expect("RestoredVfsRollback armed")
    }
}

impl Drop for RestoredVfsRollback<'_> {
    fn drop(&mut self) {
        if let Some(restored) = self.restored.take() {
            for (_, ft) in restored.fd_tables {
                self.vfs.close_all_fds(self.thread, &ft);
            }
            for (_, ctx_h) in restored.fs_contexts {
                self.vfs.unpin_fs_context(self.thread, ctx_h);
            }
        }
    }
}

impl SandboxFs {
    /// Build a sandbox VFS from a captured `RVFS0001` [`VfsSnapshot`] (plus optional
    /// `console_fds_v2` console state), mounting virtual filesystems
    /// (`/dev`, `/dev/pts`, `/proc`, `/sys`, `/sys/fs/cgroup`, `/run/rvisor`) right
    /// after `/` is mounted and before `/dev/shm`, `/tmp`, `CharDev`, and `FsContext`s
    /// are restored.
    #[allow(clippy::too_many_arguments)]
    pub fn build_from_vfs_snapshot(
        thread: &RegisteredThread,
        tasks: &Arc<TaskTables>,
        content_host: Arc<dyn FileContentHost>,
        config: SandboxFsConfig,
        vfs_snapshot: &VfsSnapshot,
        init_fs_ctx_id: u32,
        init_fd_table_id: u32,
        console_fds: Option<&ConsoleFdSnapshot>,
    ) -> Result<(Self, RestoredVfsState), WardenError> {
        let image = PreparedImageRoot::new(
            tasks.quiescence(),
            thread,
            Arc::clone(&content_host),
            &config.root,
        )?;
        Self::restore_with_image_root(
            thread,
            tasks,
            content_host,
            image,
            config,
            vfs_snapshot,
            init_fs_ctx_id,
            init_fd_table_id,
            console_fds,
            |_| {},
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn restore_with_image_root(
        thread: &RegisteredThread,
        tasks: &Arc<TaskTables>,
        content_host: Arc<dyn FileContentHost>,
        image: Option<PreparedImageRoot>,
        config: SandboxFsConfig,
        vfs_snapshot: &VfsSnapshot,
        init_fs_ctx_id: u32,
        init_fd_table_id: u32,
        console_fds: Option<&ConsoleFdSnapshot>,
        pre_restore_ops: impl FnOnce(&Arc<Vfs>),
    ) -> Result<(Self, RestoredVfsState), WardenError> {
        config.validate_export_root()?;
        if !config.volume_mounts.is_empty() && config.volume_pager.is_none() {
            return Err(WardenError::Volume(
                "--volume requires --pager-socket".into(),
            ));
        }
        if !config.bucket_mounts.is_empty() && config.volume_pager.is_none() {
            return Err(WardenError::Volume(
                "--bucket requires --pager-socket".into(),
            ));
        }
        if config.data_socket.is_some() && config.data_worker_socket.is_some() {
            return Err(WardenError::Cli(
                "`--data-socket` and `--data-worker-socket` are mutually exclusive".into(),
            ));
        }
        let validated_namespace = config
            .data_namespace
            .clone()
            .map(|ns| validate_data_namespace(ns).map_err(WardenError::Cli))
            .transpose()?;
        if validated_namespace.is_some()
            && config.data_socket.is_none()
            && config.data_worker_socket.is_none()
        {
            return Err(WardenError::Cli(
                "`--data-namespace` requires `--data-socket` or `--data-worker-socket`".into(),
            ));
        }

        let console_tty = console_fds
            .map(|c| c.console_tty)
            .unwrap_or(ConsoleTtyState::None);
        let external_masters: &[u64] = match &console_tty {
            ConsoleTtyState::Live(pty_id) => core::slice::from_ref(pty_id),
            ConsoleTtyState::None | ConsoleTtyState::Closed => &[],
        };
        vfs_snapshot
            .validate_external_master_ptys(external_masters)
            .map_err(|err| {
                WardenError::Snapshot(SnapshotError::InvalidManifest(format!(
                    "console/VFS PTY master mismatch: {err}"
                )))
            })?;

        let (vfs, extent_root) = build_root_vfs(tasks, thread, content_host, image)?;
        let quiescence = Arc::clone(vfs.quiescence());
        let processes = Arc::clone(vfs.proc_processes());
        let stdin_queue = tasks.wait_table().create_queue(thread)?;
        let stdout_queue = tasks.wait_table().create_queue(thread)?;
        let stdout_waker = Arc::new(StdoutWaker {
            tasks: Arc::clone(tasks),
            epoll: Arc::clone(vfs.epoll_registry()),
            queue: stdout_queue,
        });
        let console_output = ConsoleOutputPump::new(Arc::downgrade(&stdout_waker));
        let guestfs = GuestFs::new(
            Arc::clone(&quiescence),
            thread,
            Arc::clone(vfs.attr_store()),
            config.guest.clone(),
        )
        .map_err(fs_err("create /run/rvisor"))?;

        // Register console ops before restoring FDs.
        let waker = Arc::new(StdinWaker {
            tasks: Arc::clone(tasks),
            epoll: Arc::clone(vfs.epoll_registry()),
            queue: stdin_queue,
            subscribed: AtomicBool::new(false),
        });
        vfs.register_file_ops(
            CONSOLE_KIND,
            Arc::new(ConsoleOps {
                waker,
                stdout_queue,
                output: Arc::clone(&console_output),
                stderr_passthrough: config.stderr_passthrough,
            }),
        );
        pre_restore_ops(&vfs);

        let mut guestfs_mount = Handle::INVALID;
        let mut mount_err: Option<WardenError> = None;
        let mut vol_mount_err: Option<WardenError> = None;
        let mut installed_gpus_out: Option<Arc<InstalledSandboxGpus>> = None;
        let mut cgroup_controller_out: Option<Arc<CgroupController>> = None;
        let mut host_cgroup_bridge_out: Option<Arc<HostCgroupBridge>> = None;
        let mut volumes_out: Option<MountedVolumes> = None;
        let mut buckets_out: Option<MountedBuckets> = None;

        let restored = match vfs_snapshot.restore_with_mount_hooks(
            &vfs,
            thread,
            |vfs, thread| {
                let root_ctx = vfs.create_root_fs_context(thread, 0)?;
                let res = (|| -> Result<(), WardenError> {
                    for dir in mountpoints(config.export_root_at_exit) {
                        match vfs.mkdir(thread, root_ctx, dir, 0o755) {
                            Ok(()) | Err(Errno::EEXIST) => {}
                            Err(errno) => {
                                return Err(fs_error(format!("mkdir {}", show(dir)), errno));
                            }
                        }
                    }
                    let devfs = DevFs::new(Arc::clone(&quiescence), thread)
                        .map_err(fs_err("create devfs"))?;
                    let dev = devfs.filesystem();
                    dev.create_entry(
                        thread,
                        dev.root_dentry(),
                        b"shm",
                        &CreateInodeSpec::directory(0o1777),
                        false,
                    )
                    .map_err(fs_err("create /dev/shm"))?;
                    if let Some(ref gpus) = config.gpus {
                        #[cfg(target_os = "linux")]
                        let registry = BackingRegistry::global();
                        let device_registry = Arc::new(BackingDeviceRegistry {
                            #[cfg(target_os = "linux")]
                            registry: Arc::clone(&registry),
                        });
                        let installed = gpus
                            .install_mappable(vfs, thread, &dev, device_registry)
                            .map_err(WardenError::Gpu)?;
                        #[cfg(target_os = "linux")]
                        if let Some(proxy) = installed.nvidia_proxy() {
                            let resolver_registry = Arc::clone(&registry);
                            proxy.passthrough().broker().set_region_resolver(Arc::new(
                                move |region| {
                                    super::resolve_backing_region(&resolver_registry, region)
                                },
                            ));
                        }
                        installed_gpus_out = Some(Arc::new(installed));
                    }
                    vfs.mount_at(thread, root_ctx, b"/dev", dev, MountFlags::RDONLY)
                        .map_err(fs_err("mount /dev"))?;
                    let devpts = DevPtsFs::new(Arc::clone(&quiescence), thread, vfs.pty_registry())
                        .map_err(fs_err("create devpts"))?;
                    vfs.mount_at(
                        thread,
                        root_ctx,
                        b"/dev/pts",
                        devpts.filesystem(),
                        MountFlags::EMPTY,
                    )
                    .map_err(fs_err("mount /dev/pts"))?;
                    let procfs = vfs
                        .mount_procfs(
                            thread,
                            root_ctx,
                            b"/proc",
                            ProcFsConfig {
                                arm64_hwcap: config.arm64_hwcap,
                                arm64_hwcap2: config.arm64_hwcap2,
                                process_provider: Some(Arc::clone(&processes) as _),
                                ..ProcFsConfig::default()
                            },
                        )
                        .map_err(fs_err("mount /proc"))?;
                    // Mountpoints for the network's `/proc/net` and `/proc/sys/net`; ProcFs
                    // refuses mkdir, and `/proc/sys` may already exist for `/proc/sys/fs/nr_open`.
                    let proc = procfs.filesystem();
                    let dir = CreateInodeSpec::directory(0o555);
                    let (sys, pinned_sys) =
                        match proc.create_entry(thread, proc.root_dentry(), b"sys", &dir, false) {
                            Ok((d, _)) => (d, false),
                            Err(Errno::EEXIST) => (
                                proc.lookup_child_pinned(thread, proc.root_dentry(), b"sys")
                                    .map_err(fs_err("lookup /proc/sys"))?,
                                true,
                            ),
                            Err(e) => return Err(fs_err("create /proc/sys")(e)),
                        };
                    let net_res = proc
                        .create_entry(thread, proc.root_dentry(), b"net", &dir, false)
                        .and_then(|_| proc.create_entry(thread, sys, b"net", &dir, false));
                    if pinned_sys {
                        proc.unpin_dentry(thread, sys);
                    }
                    net_res.map_err(fs_err("create /proc/net"))?;
                    vfs.mount_sysfs(thread, root_ctx, b"/sys", SysFsConfig::default())
                        .map_err(fs_err("mount /sys"))?;
                    let host_cgroup_seed = match config.guest_cgroup_dir.as_deref() {
                        Some(dir) => Some((dir.to_path_buf(), HostCgroupSnapshot::read_from(dir)?)),
                        None => None,
                    };
                    let cgroup_cfg = match &host_cgroup_seed {
                        Some((_, snapshot)) => {
                            cgroup_config_from_host_snapshot(snapshot, Some(Arc::clone(tasks)))
                        }
                        None => CgroupConfig {
                            tasks: Some(Arc::clone(tasks)),
                            ..CgroupConfig::default()
                        },
                    };
                    let cgroupfs = vfs
                        .mount_cgroupfs(thread, root_ctx, b"/sys/fs/cgroup", cgroup_cfg)
                        .map_err(fs_err("mount /sys/fs/cgroup"))?;
                    let cgroup_controller = Arc::clone(cgroupfs.controller());
                    if let Some((dir, snapshot)) = host_cgroup_seed {
                        let mut prev_events = HostMemoryEvents::default();
                        sync_host_snapshot_into_controller(
                            &cgroup_controller,
                            &snapshot,
                            &mut prev_events,
                        );
                        host_cgroup_bridge_out = Some(Arc::new(HostCgroupBridge::new(
                            dir,
                            Arc::clone(&cgroup_controller),
                            prev_events,
                        )));
                    }
                    cgroup_controller_out = Some(cgroup_controller);
                    guestfs_mount = vfs
                        .mount_at(
                            thread,
                            root_ctx,
                            b"/run/rvisor",
                            guestfs.filesystem(),
                            MountFlags::NOSUID | MountFlags::NODEV | MountFlags::NOEXEC,
                        )
                        .map_err(fs_err("mount /run/rvisor"))?;
                    Ok(())
                })();
                vfs.unpin_fs_context(thread, root_ctx);
                if let Err(err) = res {
                    mount_err = Some(err);
                    return Err(VfsSnapshotError::Errno(Errno::EIO));
                }
                Ok(())
            },
            |vfs, thread, root_ctx| {
                if !config.volume_mounts.is_empty() {
                    let Some(pager) = config.volume_pager.clone() else {
                        vol_mount_err = Some(WardenError::Volume(
                            "--volume requires --pager-socket".into(),
                        ));
                        return Err(VfsSnapshotError::Errno(Errno::EINVAL));
                    };
                    match MountedVolumes::mount_all(
                        vfs,
                        thread,
                        root_ctx,
                        &config.volume_mounts,
                        config.guest.job_id,
                        config.volume_placement_epoch,
                        pager,
                    ) {
                        Ok(mounted) => volumes_out = Some(mounted),
                        Err(err) => {
                            vol_mount_err = Some(err);
                            return Err(VfsSnapshotError::Errno(Errno::EIO));
                        }
                    }
                }
                if !config.bucket_mounts.is_empty() {
                    let Some(pager) = config.volume_pager.clone() else {
                        vol_mount_err = Some(WardenError::Volume(
                            "--bucket requires --pager-socket".into(),
                        ));
                        return Err(VfsSnapshotError::Errno(Errno::EINVAL));
                    };
                    match MountedBuckets::mount_all(
                        vfs,
                        thread,
                        root_ctx,
                        &config.bucket_mounts,
                        &config.volume_mounts,
                        pager,
                    ) {
                        Ok(mounted) => buckets_out = Some(mounted),
                        Err(err) => {
                            vol_mount_err = Some(err);
                            return Err(VfsSnapshotError::Errno(Errno::EIO));
                        }
                    }
                }
                Ok(())
            },
        ) {
            Ok(restored) => restored,
            Err(err) => {
                if let Some(mut buckets) = buckets_out.take() {
                    buckets.unmount_all(&vfs, thread);
                }
                if let Some(vols) = volumes_out.take() {
                    vols.unmount_only(&vfs, thread);
                }
                return Err(mount_err.or(vol_mount_err).unwrap_or_else(|| {
                    WardenError::Snapshot(SnapshotError::InvalidManifest(format!(
                        "RVFS0001 restore failed: {err}"
                    )))
                }));
            }
        };

        let restored = RestoredVfsRollback::new(Arc::clone(&vfs), thread, restored);

        let init_fd_table = restored
            .state()
            .fd_tables
            .get(&init_fd_table_id)
            .cloned()
            .unwrap_or_else(FdTable::with_default_limit);
        let init_fs_ctx = match restored.state().fs_contexts.get(&init_fs_ctx_id).copied() {
            Some(ctx) => vfs
                .fs_contexts()
                .share(thread, ctx)
                .map_err(fs_err("share restored root fs context"))?,
            None => vfs
                .create_root_fs_context(thread, 0)
                .map_err(fs_err("create fallback root fs context"))?,
        };

        let mut sandbox = Self {
            vfs,
            fd_table: init_fd_table,
            fs_ctx: init_fs_ctx,
            stdin_queue,
            stdout_queue,
            stdout_waker: Some(stdout_waker),
            console_output,
            extent_root,
            rvim: config.root.rvim(),
            export_root_at_exit: config.export_root_at_exit,
            tmpfs: Vec::new(),
            processes,
            guestfs,
            tty: None,
            guestfs_mount,
            data_file: None,
            installed_gpus: installed_gpus_out,
            cgroup_controller: cgroup_controller_out,
            host_cgroup_bridge: host_cgroup_bridge_out,
            volumes: volumes_out,
            buckets: buckets_out,
            live: true,
        };
        // Rebind after `sandbox` so any early error drops `restored` first (closing
        // all restored FdTables and releasing builder FsContext pins) before
        // `SandboxFs::drop` tears down mounts, volumes, and `extent_root`.
        let restored = restored;

        // Re-install saved console FDs into the restored FdTables at their exact original numbers,
        // preserving `dup()` sharing via `desc_id`.
        if let Some(cfds) = console_fds {
            let mut created_descs: HashMap<u32, Handle<FileDescription>> = HashMap::new();
            for entry in &cfds.entries {
                let Some(ft) = restored.state().fd_tables.get(&entry.table_id) else {
                    continue;
                };
                let saved_limit = ft.nofile_limit();
                let _ = ft.set_nofile_limit(rvisor_kernel_fs::MAX_FD_LIMIT);
                let fh = if let Some(&existing) = created_descs.get(&entry.desc_id) {
                    let ok = {
                        let pin = thread.pin();
                        sandbox.vfs.file_table().try_pin_external(&pin, existing)
                    };
                    if !ok {
                        let _ = ft.set_nofile_limit(saved_limit);
                        return Err(WardenError::Snapshot(SnapshotError::InvalidManifest(
                            format!("failed to pin duplicated console fd {}", entry.fd),
                        )));
                    }
                    existing
                } else {
                    let spec = FileDescSpec {
                        kind: CONSOLE_KIND,
                        flags: OpenFlags::from_bits(entry.status_flags),
                        mount: Handle::INVALID,
                        dentry: Handle::INVALID,
                        inode: Handle::INVALID,
                        backend_id: entry.stream,
                        backend_aux: 0,
                    };
                    let h = sandbox
                        .vfs
                        .file_table()
                        .alloc(thread, spec)
                        .map_err(fs_err("restore console fd"))?;
                    created_descs.insert(entry.desc_id, h);
                    h
                };
                match ft.install_at(entry.fd, fh, entry.cloexec) {
                    Ok(replaced) => {
                        if let Some(prev) = replaced {
                            sandbox.vfs.unpin_file(thread, PinnedFile(prev));
                        }
                    }
                    Err(errno) => {
                        sandbox.vfs.unpin_file(thread, PinnedFile(fh));
                        let _ = ft.set_nofile_limit(saved_limit);
                        return Err(WardenError::Snapshot(SnapshotError::InvalidManifest(
                            format!(
                                "failed to install restored console fd {}: {errno:?}",
                                entry.fd
                            ),
                        )));
                    }
                }
                let _ = ft.set_nofile_limit(saved_limit);
            }
        }

        // Rebuild `TtyConsole` solely from the manifest's console state (ignoring
        // any disagreeing `config.tty` on the restore request).
        let restored_tty = match console_tty {
            ConsoleTtyState::None => None,
            ConsoleTtyState::Live(pty_id) => {
                Some(TtyConsole::restore(&sandbox.vfs, thread, pty_id)?)
            }
            ConsoleTtyState::Closed => Some(TtyConsole::restore_closed()),
        };
        sandbox.tty = restored_tty;

        let data_file = if let Some(ref sock) = config.data_socket {
            let file = match validated_namespace {
                Some(ns) => {
                    let mut scope = DataScope::new(ns);
                    if let Some(guardian) = config.data_lease_guardian.clone() {
                        scope = scope.with_guardian(guardian);
                    }
                    if let Some(margin) = config.data_lease_safety_margin {
                        scope = scope.with_guardian_safety_margin(margin);
                    }
                    DataFile::new_scoped(&sandbox.vfs, sock.clone(), scope)
                }
                None => DataFile::new(&sandbox.vfs, sock.clone()),
            }
            .map_err(|source| WardenError::Io {
                context: "create /run/rvisor/data",
                source,
            })?;
            Some(WardenDataFile::Direct(file))
        } else if let Some(ref worker_sock) = config.data_worker_socket {
            let file = WorkerRelayDataFile::new(
                &sandbox.vfs,
                worker_sock.clone(),
                config.guest.job_id,
                validated_namespace,
            );
            Some(WardenDataFile::WorkerRelay(file))
        } else {
            None
        };
        if let Some(data_file) = data_file {
            sandbox
                .guestfs
                .add_custom_node(
                    &sandbox.vfs,
                    thread,
                    DATA_FILE_NAME,
                    CustomNodeSpec {
                        mode: 0o666,
                        rdev: DATA_FILE_RDEV,
                        kind: DATA_FILE_KIND,
                    },
                    data_file.as_file_ops(),
                )
                .map_err(fs_err("install /run/rvisor/data"))?;
            sandbox.data_file = Some(data_file);
        }

        if config.nic.is_some() {
            sandbox.install_resolv_conf(thread)?;
        }

        Ok((sandbox, restored.disarm()))
    }

    /// Publish restored process metadata under `/proc/<tgid>/{comm,cmdline,exe,fd,limits,auxv}`
    /// for every live thread group restored from a snapshot manifest.
    pub fn register_restored_processes(
        &self,
        init_tgid: u32,
        live_tgs: &[(u32, Handle<ThreadGroup>)],
        proc_meta: Option<&ProcMetaSnapshot>,
    ) {
        let meta_map: HashMap<u32, &SavedProcMeta> = proc_meta
            .map(|pm| pm.entries.iter().map(|e| (e.tgid, e)).collect())
            .unwrap_or_default();
        let tasks = self.vfs.tasks();
        for &(tgid, tg) in live_tgs {
            let mut info = ProcProcessInfo {
                fd_table: (tgid == init_tgid).then(|| Arc::clone(&self.fd_table)),
                ..ProcProcessInfo::default()
            };
            if let Ok(limits) = tasks.all_rlimits(tg) {
                info.limits = ProcLimits::from_rlimits(&limits);
            }
            if let Some(saved) = meta_map.get(&tgid) {
                info.comm = saved.comm.clone();
                info.cmdline = saved.cmdline.clone();
                info.exe = saved.exe.clone();
                info.auxv = saved.auxv.clone();
            }
            if let Some(leader) = tasks.find_task_by_tid(tgid) {
                let raw = tasks.comm(leader);
                let len = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
                if len > 0 {
                    info.comm = String::from_utf8_lossy(&raw[..len]).into_owned();
                }
            }
            self.processes.upsert(tgid, info);
        }
        if let Some(tty) = &self.tty {
            tty.attach_restored();
        }
    }

    /// Restore serialized `/run/rvisor` state (`GuestFsSnapshotState` bytes) into this
    /// fresh [`SandboxFs`] before firing `record_resume` / `on_clone_restore` (Issue #659):
    /// - Re-opens every saved `/run/rvisor/*` FD at its exact original FD number
    ///   (preserving `open_flags`, `O_CLOEXEC`, seek offset, and `dup()` sharing).
    /// - Restores `/run/rvisor/events` counters + per-open `seen_generation`,
    ///   `/run/rvisor/lifetime`, `/run/rvisor/signal` registrations, active
    ///   `/run/rvisor/hold` records, and `/run/rvisor/{snapshot,fork}` transaction state
    ///   (marking restored transaction FDs as already transacted in `AttrFileStore`).
    pub fn restore_guestfs_state(
        &self,
        thread: &RegisteredThread,
        thread_group: Handle<ThreadGroup>,
        tgid: u32,
        bytes: &[u8],
    ) -> Result<(), SnapshotError> {
        let state = GuestFsSnapshotState::decode_bytes(bytes).map_err(|e| {
            SnapshotError::InvalidManifest(format!("invalid guestfs snapshot state: {e}"))
        })?;

        // Reject any collision with already-open descriptors (such as console 0/1/2
        // or already-restored VFS FDs) before opening or installing anything.
        for saved_fd in &state.open_fds {
            if self.fd_table.get_fd_flags(saved_fd.fd).is_ok() {
                return Err(SnapshotError::InvalidManifest(format!(
                    "guestfs snapshot fd {} collides with an already-open descriptor",
                    saved_fd.fd
                )));
            }
        }

        let mut open_id_map: HashMap<u64, u64> = HashMap::new();
        let mut opened_files: HashMap<u64, Handle<FileDescription>> = HashMap::new();

        for saved_fd in &state.open_fds {
            if let Some(&existing_file) = opened_files.get(&saved_fd.desc_id) {
                let pinned_ok = {
                    let pin = thread.pin();
                    self.vfs.file_table().try_pin_external(&pin, existing_file)
                };
                if !pinned_ok {
                    return Err(SnapshotError::InvalidManifest(format!(
                        "failed to pin duplicated restored guestfs fd {}",
                        saved_fd.fd
                    )));
                }
                match self
                    .fd_table
                    .install_at(saved_fd.fd, existing_file, saved_fd.cloexec)
                {
                    Ok(replaced) => {
                        if let Some(prev) = replaced {
                            self.vfs.unpin_file(thread, PinnedFile(prev));
                        }
                    }
                    Err(errno) => {
                        self.vfs.unpin_file(thread, PinnedFile(existing_file));
                        return Err(SnapshotError::InvalidManifest(format!(
                            "failed to install duplicated guestfs fd {}: {errno:?}",
                            saved_fd.fd
                        )));
                    }
                }
                continue;
            }

            let full_path = if saved_fd.rel_path.is_empty() {
                b"/run/rvisor".to_vec()
            } else {
                format!("/run/rvisor/{}", saved_fd.rel_path).into_bytes()
            };
            let raw_flags = OpenFlags::from_bits(
                saved_fd.open_flags
                    & !(OpenFlags::CREAT.bits() | OpenFlags::EXCL.bits() | OpenFlags::TRUNC.bits()),
            );
            let pinned = self
                .vfs
                .open_file_description(thread, self.fs_ctx, &full_path, raw_flags, 0)
                .map_err(|errno| {
                    SnapshotError::InvalidManifest(format!(
                        "failed to reopen /run/rvisor/{} for fd {}: {errno:?}",
                        saved_fd.rel_path, saved_fd.fd
                    ))
                })?;

            let file_handle = pinned.handle();
            let maybe_new_attr_open_id = {
                let pin = thread.pin();
                self.vfs
                    .file_table()
                    .meta_lockfree(&pin, file_handle)
                    .map(|meta| {
                        if let Some(off) = self.vfs.file_table().offset_atomic(&pin, file_handle) {
                            off.store(saved_fd.offset, Ordering::Release);
                        }
                        let is_opath = raw_flags.contains(OpenFlags::PATH);
                        (meta.kind == FileKind::ATTR.0 && !is_opath).then_some(meta.backend_id)
                    })
            };
            let Some(new_attr_open_id) = maybe_new_attr_open_id else {
                self.vfs.unpin_file(thread, pinned);
                return Err(SnapshotError::InvalidManifest(format!(
                    "reopened guestfs fd {} missing FileDescMeta",
                    saved_fd.fd
                )));
            };

            if let Some(old_open_id) = saved_fd.attr_open_id {
                let Some(new_open_id) = new_attr_open_id else {
                    self.vfs.unpin_file(thread, pinned);
                    return Err(SnapshotError::InvalidManifest(format!(
                        "guestfs fd {} ({:?}) carries attr_open_id {} but did not reopen as non-O_PATH ATTR",
                        saved_fd.fd, saved_fd.rel_path, old_open_id
                    )));
                };
                open_id_map.insert(old_open_id, new_open_id);
            }

            match self
                .fd_table
                .install_at(saved_fd.fd, file_handle, saved_fd.cloexec)
            {
                Ok(replaced) => {
                    if let Some(prev) = replaced {
                        self.vfs.unpin_file(thread, PinnedFile(prev));
                    }
                }
                Err(errno) => {
                    self.vfs.unpin_file(thread, pinned);
                    return Err(SnapshotError::InvalidManifest(format!(
                        "failed to install restored guestfs fd {}: {errno:?}",
                        saved_fd.fd
                    )));
                }
            }

            opened_files.insert(saved_fd.desc_id, file_handle);
        }

        let restored_tx_open_ids = self
            .guestfs
            .restore_snapshot_state(&state, &open_id_map, |saved_tgid| {
                (saved_tgid == tgid).then_some(thread_group)
            })
            .map_err(|errno| {
                SnapshotError::InvalidManifest(format!(
                    "failed to restore guestfs state: {errno:?}"
                ))
            })?;
        for new_open_id in restored_tx_open_ids {
            self.vfs.attr_store().mark_transaction_done(new_open_id);
        }

        Ok(())
    }
}
