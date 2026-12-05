use std::fs;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Weak};
use std::thread;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::FsContext;
use rvisor_kernel_fs::{
    CgroupConfig, CgroupController, CreateInodeSpec, DevFs, DevPtsFs, ExtentFs, FdTable,
    FileContentHost, MountFlags, OpenFlags, ProcFsConfig, ProcLimits, ProcProcessInfo, SysFsConfig,
    TmpFs, TmpFsConfig, UtimeSpec, Vfs,
};
#[cfg(target_os = "linux")]
use rvisor_kernel_platform::BackingRegistry;
use rvisor_kernel_table::{Handle, RegisteredThread};
use rvisor_kernel_task::TaskTables;
use rvisor_warden_control::{HostCgroupSnapshot, HostMemoryEvents};
use rvisor_warden_data::{
    DATA_FILE_KIND, DATA_FILE_NAME, DATA_FILE_RDEV, DataFile, DataScope, WorkerRelayDataFile,
};
use rvisor_warden_gpu::sandbox::{InstalledSandboxGpus, SandboxGpus};
use rvisor_warden_guestfs::{CustomNodeSpec, GuestFs};

use crate::bucket::MountedBuckets;
use crate::cgroup::{
    HostCgroupBridge, cgroup_config_from_host_snapshot, sync_host_snapshot_into_controller,
};
use crate::cli::validate_data_namespace;
use crate::error::WardenError;
use crate::image::ResolvedColdBoot;
use crate::rootfs::RvimExtentImageSource;
use crate::tty::{TtyConsole, TtyHandle};
use crate::volume::MountedVolumes;

use super::console::{ConsoleOps, ConsoleOutputPump, StdinWaker, StdoutWaker};
use super::snapshot_guard::FsSnapshotGuard;
use super::{
    BackingDeviceRegistry, CONSOLE_KIND, DEFAULT_NIC_RESOLV_CONF, PreparedImageRoot, RootSource,
    STDERR, STDIN, STDOUT, SandboxFs, SandboxFsConfig, WardenDataFile, absolute, build_root_vfs,
    fd_state, file_mode, file_owner, fs_err, fs_error, guest_owner, mountpoints, mtime_ns,
    os_bytes, show, tmpfs_usage,
};

impl SandboxFs {
    /// Build the VFS for one sandbox. `content_host` backs `ExtentFs` file pages
    /// (normally the sandbox's `MmManager`, see [`super::WeakMmHost`]).
    pub fn build(
        thread: &RegisteredThread,
        tasks: &Arc<TaskTables>,
        content_host: Arc<dyn FileContentHost>,
        config: SandboxFsConfig,
    ) -> Result<Self, WardenError> {
        config.validate_export_root()?;
        let image = PreparedImageRoot::new(
            tasks.quiescence(),
            thread,
            Arc::clone(&content_host),
            &config.root,
        )?;
        let (vfs, extent_root) = build_root_vfs(tasks, thread, content_host, image)?;
        let quiescence = Arc::clone(vfs.quiescence());
        let tmpfs_root = if extent_root.is_none() {
            let root = TmpFs::new(
                Arc::clone(&quiescence),
                thread,
                TmpFsConfig {
                    root_mode: 0o755,
                    ..TmpFsConfig::with_limits(None, None)
                },
                Arc::clone(vfs.mem_store()),
            )
            .map_err(fs_err("create tmpfs root"))?;
            vfs.mount_root(thread, root.filesystem(), MountFlags::EMPTY)
                .map_err(fs_err("mount tmpfs root"))?;
            Some(Arc::new(root))
        } else {
            None
        };

        let fs_ctx = vfs
            .create_root_fs_context(thread, 0)
            .map_err(fs_err("create root fs context"))?;
        let processes = Arc::clone(vfs.proc_processes());
        let stdin_queue = tasks.wait_table().create_queue(thread)?;
        let stdout_queue = tasks.wait_table().create_queue(thread)?;
        let stdout_waker = Arc::new(StdoutWaker {
            tasks: Arc::clone(tasks),
            epoll: Arc::clone(vfs.epoll_registry()),
            queue: stdout_queue,
        });
        let console_output = ConsoleOutputPump::new(Arc::downgrade(&stdout_waker));
        let fd_table = FdTable::with_default_limit();
        let guestfs = GuestFs::new(
            Arc::clone(&quiescence),
            thread,
            Arc::clone(vfs.attr_store()),
            config.guest.clone(),
        )
        .map_err(fs_err("create /run/rvisor"))?;
        let mut sandbox = Self {
            vfs,
            fd_table,
            fs_ctx,
            stdin_queue,
            stdout_queue,
            stdout_waker: Some(stdout_waker),
            console_output,
            extent_root,
            rvim: config.root.rvim(),
            export_root_at_exit: config.export_root_at_exit,
            tmpfs: tmpfs_root.into_iter().collect(),
            processes,
            guestfs,
            tty: None,
            guestfs_mount: Handle::INVALID,
            data_file: None,
            installed_gpus: None,
            cgroup_controller: None,
            host_cgroup_bridge: None,
            volumes: None,
            buckets: None,
            live: true,
        };

        if let RootSource::HostDir(dir) = &config.root {
            sandbox.populate_from_host_dir(thread, dir)?;
        }
        if let Some(ref gpus) = config.gpus {
            sandbox.install_nvidia_driver_layer(thread, gpus)?;
        }
        sandbox.mount_standard(
            thread,
            tasks,
            config.gpus.as_ref(),
            config.arm64_hwcap,
            config.arm64_hwcap2,
            config.guest_cgroup_dir.as_deref(),
        )?;
        if config.nic.is_some() {
            sandbox.install_resolv_conf(thread)?;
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
        let shared_pager = config.volume_pager;
        if !config.volume_mounts.is_empty() {
            let pager = shared_pager.clone().ok_or_else(|| {
                WardenError::Volume(
                    "mounting shared volumes requires a connected pager session".into(),
                )
            })?;
            let mounted = MountedVolumes::mount_all(
                &sandbox.vfs,
                thread,
                sandbox.fs_ctx,
                &config.volume_mounts,
                config.guest.job_id,
                config.volume_placement_epoch,
                pager,
            )?;
            sandbox.volumes = Some(mounted);
        }
        if !config.bucket_mounts.is_empty() {
            let pager = shared_pager.ok_or_else(|| {
                WardenError::Volume(
                    "mounting cloud buckets requires a connected pager session".into(),
                )
            })?;
            let mounted = MountedBuckets::mount_all(
                &sandbox.vfs,
                thread,
                sandbox.fs_ctx,
                &config.bucket_mounts,
                &config.volume_mounts,
                pager,
            )?;
            sandbox.buckets = Some(mounted);
        }
        match config.tty {
            Some(size) => sandbox.tty = Some(TtyConsole::install(&sandbox, thread, size)?),
            None => sandbox.install_console(thread, tasks, config.stderr_passthrough)?,
        }
        let _ = sandbox.vfs.fs_contexts().set_umask(sandbox.fs_ctx, 0o022);
        Ok(sandbox)
    }

    fn mount_standard(
        &mut self,
        thread: &RegisteredThread,
        tasks: &Arc<TaskTables>,
        gpus: Option<&SandboxGpus>,
        arm64_hwcap: u64,
        arm64_hwcap2: u64,
        guest_cgroup_dir: Option<&Path>,
    ) -> Result<(), WardenError> {
        let vfs = &self.vfs;
        let ctx = self.fs_ctx;
        let quiescence = Arc::clone(vfs.quiescence());
        for dir in mountpoints(self.export_root_at_exit) {
            match vfs.mkdir(thread, ctx, dir, 0o755) {
                Ok(()) | Err(Errno::EEXIST) => {}
                Err(errno) => return Err(fs_error(format!("mkdir {}", show(dir)), errno)),
            }
        }

        let devfs = DevFs::new(Arc::clone(&quiescence), thread).map_err(fs_err("create devfs"))?;
        let dev = devfs.filesystem();
        dev.create_entry(
            thread,
            dev.root_dentry(),
            b"shm",
            &CreateInodeSpec::directory(0o1777),
            false,
        )
        .map_err(fs_err("create /dev/shm"))?;
        if let Some(gpus) = gpus {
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
                proxy
                    .passthrough()
                    .broker()
                    .set_region_resolver(Arc::new(move |region| {
                        super::resolve_backing_region(&resolver_registry, region)
                    }));
            }
            self.installed_gpus = Some(Arc::new(installed));
        }
        vfs.mount_at(thread, ctx, b"/dev", dev, MountFlags::RDONLY)
            .map_err(fs_err("mount /dev"))?;
        let devpts = DevPtsFs::new(Arc::clone(&quiescence), thread, vfs.pty_registry())
            .map_err(fs_err("create devpts"))?;
        vfs.mount_at(
            thread,
            ctx,
            b"/dev/pts",
            devpts.filesystem(),
            MountFlags::EMPTY,
        )
        .map_err(fs_err("mount /dev/pts"))?;
        let shm = vfs
            .mount_tmpfs(thread, ctx, b"/dev/shm", TmpFsConfig::default())
            .map_err(fs_err("mount /dev/shm"))?;

        let procfs = vfs
            .mount_procfs(
                thread,
                ctx,
                b"/proc",
                ProcFsConfig {
                    arm64_hwcap,
                    arm64_hwcap2,
                    process_provider: Some(Arc::clone(&self.processes) as _),
                    ..ProcFsConfig::default()
                },
            )
            .map_err(fs_err("mount /proc"))?;
        // Mountpoints for the network's `/proc/net` and `/proc/sys/net`; ProcFs refuses mkdir.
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
        vfs.mount_sysfs(thread, ctx, b"/sys", SysFsConfig::default())
            .map_err(fs_err("mount /sys"))?;
        let host_cgroup_seed = match guest_cgroup_dir {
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
            .mount_cgroupfs(thread, ctx, b"/sys/fs/cgroup", cgroup_cfg)
            .map_err(fs_err("mount /sys/fs/cgroup"))?;
        let cgroup_controller = Arc::clone(cgroupfs.controller());
        if let Some((dir, snapshot)) = host_cgroup_seed {
            let mut prev_events = HostMemoryEvents::default();
            sync_host_snapshot_into_controller(&cgroup_controller, &snapshot, &mut prev_events);
            self.host_cgroup_bridge = Some(Arc::new(HostCgroupBridge::new(
                dir,
                Arc::clone(&cgroup_controller),
                prev_events,
            )));
        }
        self.cgroup_controller = Some(cgroup_controller);
        self.tmpfs.push(Arc::new(shm));
        if !self.export_root_at_exit {
            let tmp = vfs
                .mount_tmpfs(thread, ctx, b"/tmp", TmpFsConfig::default())
                .map_err(fs_err("mount /tmp"))?;
            self.tmpfs.push(Arc::new(tmp));
        }
        self.guestfs_mount = vfs
            .mount_at(
                thread,
                ctx,
                b"/run/rvisor",
                self.guestfs.filesystem(),
                MountFlags::NOSUID | MountFlags::NODEV | MountFlags::NOEXEC,
            )
            .map_err(fs_err("mount /run/rvisor"))?;
        Ok(())
    }

    fn install_nvidia_driver_layer(
        &self,
        thread: &RegisteredThread,
        gpus: &SandboxGpus,
    ) -> Result<(), WardenError> {
        let Some(manifest) = gpus.validate_driver_layer().map_err(WardenError::Gpu)? else {
            return Ok(());
        };
        for entry in &manifest.entries {
            let guest_path = os_bytes(entry.guest_path.as_os_str());
            if let Some(slash) = guest_path.iter().rposition(|&b| b == b'/')
                && slash > 0
            {
                self.mkdir_p_checked(thread, &guest_path[..slash])?;
            }
            match self.vfs.unlink(thread, self.fs_ctx, &guest_path) {
                Ok(()) | Err(Errno::ENOENT) => {}
                Err(errno) => {
                    return Err(fs_error(format!("unlink {}", show(&guest_path)), errno));
                }
            }
            let data = fs::read(&entry.host_path).map_err(|source| WardenError::Io {
                context: "failed to read --nvidia-driver-layer file",
                source,
            })?;
            let mode = if entry.executable { 0o555 } else { 0o444 };
            self.write_file(thread, &guest_path, mode | 0o200, &data)
                .map_err(|e| fs_error(format!("write {}", show(&guest_path)), e))?;
            self.vfs
                .chmod(thread, self.fs_ctx, &guest_path, mode)
                .map_err(|e| fs_error(format!("chmod {}", show(&guest_path)), e))?;

            for sym in &entry.symlinks {
                let sym_path = os_bytes(sym.guest_path.as_os_str());
                if let Some(slash) = sym_path.iter().rposition(|&b| b == b'/')
                    && slash > 0
                {
                    self.mkdir_p_checked(thread, &sym_path[..slash])?;
                }
                match self.vfs.unlink(thread, self.fs_ctx, &sym_path) {
                    Ok(()) | Err(Errno::ENOENT) => {}
                    Err(errno) => {
                        return Err(fs_error(format!("unlink {}", show(&sym_path)), errno));
                    }
                }
                self.vfs
                    .symlink(thread, self.fs_ctx, sym.target.as_bytes(), &sym_path)
                    .map_err(|e| fs_error(format!("symlink {}", show(&sym_path)), e))?;
            }
        }
        Ok(())
    }

    pub(super) fn install_resolv_conf(&self, thread: &RegisteredThread) -> Result<(), WardenError> {
        match self.vfs.mkdir(thread, self.fs_ctx, b"/etc", 0o755) {
            Ok(()) | Err(Errno::EEXIST) => {}
            Err(errno) => return Err(fs_error("mkdir /etc".to_owned(), errno)),
        }
        // Unlink any pre-existing regular file or symlink (e.g. a stock Ubuntu
        // dangling symlink to `/run/systemd/resolve/stub-resolv.conf`) so we
        // replace `/etc/resolv.conf` instead of following a symlink target.
        match self.vfs.unlink(thread, self.fs_ctx, b"/etc/resolv.conf") {
            Ok(()) | Err(Errno::ENOENT) => {}
            Err(errno) => return Err(fs_error("unlink /etc/resolv.conf".to_owned(), errno)),
        }
        self.write_file(thread, b"/etc/resolv.conf", 0o644, DEFAULT_NIC_RESOLV_CONF)
            .map_err(fs_err("write /etc/resolv.conf"))?;
        Ok(())
    }

    fn install_console(
        &mut self,
        thread: &RegisteredThread,
        tasks: &Arc<TaskTables>,
        stderr_passthrough: bool,
    ) -> Result<(), WardenError> {
        let waker = Arc::new(StdinWaker {
            tasks: Arc::clone(tasks),
            epoll: Arc::clone(self.vfs.epoll_registry()),
            queue: self.stdin_queue,
            subscribed: AtomicBool::new(false),
        });
        let ops = ConsoleOps {
            waker,
            stdout_queue: self.stdout_queue,
            output: Arc::clone(&self.console_output),
            stderr_passthrough,
        };
        self.vfs.register_file_ops(CONSOLE_KIND, Arc::new(ops));
        for (stream, flags) in [
            (STDIN, OpenFlags::RDONLY),
            (STDOUT, OpenFlags::WRONLY),
            (STDERR, OpenFlags::WRONLY),
        ] {
            let fd = self
                .vfs
                .create_anon_fd(thread, &self.fd_table, CONSOLE_KIND, flags, stream, 0)
                .map_err(fs_err("install console fd"))?;
            debug_assert_eq!(u64::from(fd), stream);
        }
        Ok(())
    }

    fn populate_from_host_dir(
        &mut self,
        thread: &RegisteredThread,
        dir: &Path,
    ) -> Result<(), WardenError> {
        let io_err = |source| WardenError::Io {
            context: "failed to read --rootfs directory",
            source,
        };
        let root_owner = file_owner(&fs::metadata(dir).map_err(io_err)?);
        let mut chmods = Vec::new();
        let mut chowns = Vec::new();
        let mut times = Vec::new();
        let mut skipped = Vec::new();
        let mut stack = vec![(dir.to_path_buf(), b"/".to_vec())];
        while let Some((host_dir, guest_dir)) = stack.pop() {
            for entry in fs::read_dir(&host_dir).map_err(io_err)? {
                let entry = entry.map_err(io_err)?;
                let meta = entry.path().symlink_metadata().map_err(io_err)?;
                let mut guest = guest_dir.clone();
                if guest.len() > 1 {
                    guest.push(b'/');
                }
                guest.extend_from_slice(&os_bytes(&entry.file_name()));
                let mode = file_mode(&meta);
                let kind = meta.file_type();
                if !(kind.is_dir() || kind.is_symlink() || kind.is_file()) {
                    skipped.push(guest);
                    continue;
                }
                times.push((guest.clone(), mtime_ns(&meta)));
                let owner = guest_owner(file_owner(&meta), root_owner);
                if owner != (0, 0) {
                    chowns.push((guest.clone(), owner));
                    if !kind.is_symlink() {
                        chmods.push((guest.clone(), mode));
                    }
                }
                if kind.is_dir() {
                    self.vfs
                        .mkdir(thread, self.fs_ctx, &guest, mode | 0o700)
                        .map_err(|e| fs_error(format!("mkdir {}", show(&guest)), e))?;
                    if mode | 0o700 != mode {
                        chmods.push((guest.clone(), mode));
                    }
                    stack.push((entry.path(), guest));
                } else if kind.is_symlink() {
                    let target = fs::read_link(entry.path()).map_err(io_err)?;
                    self.vfs
                        .symlink(thread, self.fs_ctx, &os_bytes(target.as_os_str()), &guest)
                        .map_err(|e| fs_error(format!("symlink {}", show(&guest)), e))?;
                } else if kind.is_file() {
                    let data = fs::read(entry.path()).map_err(io_err)?;
                    self.write_file(thread, &guest, mode | 0o200, &data)
                        .map_err(|e| fs_error(format!("write {}", show(&guest)), e))?;
                    if mode | 0o200 != mode {
                        chmods.push((guest, mode));
                    }
                }
            }
        }
        if let Some(first) = skipped.first() {
            eprintln!(
                "rvisor-warden: --rootfs: left out {} special file(s) (no mknod in the sandbox), first {}",
                skipped.len(),
                show(first)
            );
        }
        for (guest, (uid, gid)) in &chowns {
            self.vfs
                .chown(thread, self.fs_ctx, guest, Some(*uid), Some(*gid), false)
                .map_err(|e| fs_error(format!("chown {}", show(guest)), e))?;
        }
        for (guest, mode) in chmods.iter().rev() {
            self.vfs
                .chmod(thread, self.fs_ctx, guest, *mode)
                .map_err(|e| fs_error(format!("chmod {}", show(guest)), e))?;
        }
        for (guest, mtime) in times.iter().rev() {
            let at = UtimeSpec::Set(*mtime);
            self.vfs
                .utimens(thread, self.fs_ctx, guest, at, at, false)
                .map_err(|e| fs_error(format!("utimens {}", show(guest)), e))?;
        }
        Ok(())
    }

    fn write_file(
        &self,
        thread: &RegisteredThread,
        path: &[u8],
        mode: u32,
        data: &[u8],
    ) -> Result<(), Errno> {
        let fds = FdTable::new(4);
        let fd = self.vfs.open(
            thread,
            self.fs_ctx,
            &fds,
            path,
            OpenFlags::WRONLY | OpenFlags::CREAT | OpenFlags::TRUNC,
            mode,
        )?;
        let mut written = 0;
        let res = loop {
            if written == data.len() {
                break Ok(());
            }
            match self.vfs.write(thread, &fds, fd, &data[written..]) {
                Ok(0) => break Err(Errno::EIO),
                Ok(n) => written += n,
                Err(e) => break Err(e),
            }
        };
        let _ = self.vfs.close(thread, &fds, fd);
        res
    }

    /// Reconcile the boot image with the root: an empty `boot.elf_bytes` means
    /// "the launcher loads `execfn` from the root"; otherwise the ELF is copied into
    /// the root at `execfn` (best effort, so `/proc/self/exe`-style re-reads find it).
    pub fn prepare_boot(
        &self,
        thread: &RegisteredThread,
        boot: &mut ResolvedColdBoot,
    ) -> Result<(), WardenError> {
        let path = absolute(&boot.execfn);
        if boot.elf_bytes.is_empty() {
            boot.execfn = path;
            return Ok(());
        }
        if let Some(slash) = path.iter().rposition(|&b| b == b'/')
            && slash > 0
        {
            self.mkdir_p(thread, &path[..slash]);
        }
        let _ = self.write_file(thread, &path, 0o755, &boot.elf_bytes);
        Ok(())
    }

    fn mkdir_p(&self, thread: &RegisteredThread, dir: &[u8]) {
        for (i, &b) in dir.iter().enumerate().skip(1) {
            if b == b'/' {
                let _ = self.vfs.mkdir(thread, self.fs_ctx, &dir[..i], 0o755);
            }
        }
        let _ = self.vfs.mkdir(thread, self.fs_ctx, dir, 0o755);
    }

    fn mkdir_p_checked(&self, thread: &RegisteredThread, dir: &[u8]) -> Result<(), WardenError> {
        for (i, &b) in dir.iter().enumerate().skip(1) {
            if b == b'/' {
                match self.vfs.mkdir(thread, self.fs_ctx, &dir[..i], 0o755) {
                    Ok(()) | Err(Errno::EEXIST) => {}
                    Err(errno) => {
                        return Err(fs_error(format!("mkdir {}", show(&dir[..i])), errno));
                    }
                }
            }
        }
        match self.vfs.mkdir(thread, self.fs_ctx, dir, 0o755) {
            Ok(()) | Err(Errno::EEXIST) => Ok(()),
            Err(errno) => Err(fs_error(format!("mkdir {}", show(dir)), errno)),
        }
    }

    /// Publish the init process under `/proc/<tgid>/{comm,cmdline,exe,fd,limits,auxv}`.
    pub fn register_init_process(&self, tgid: u32, boot: Option<&ResolvedColdBoot>, auxv: Vec<u8>) {
        let mut info = ProcProcessInfo {
            fd_table: Some(Arc::clone(&self.fd_table)),
            auxv,
            ..ProcProcessInfo::default()
        };
        if let Some(tg) = self.vfs.tasks().find_thread_group_by_pid(tgid)
            && let Ok(limits) = self.vfs.tasks().all_rlimits(tg)
        {
            info.limits = ProcLimits::from_rlimits(&limits);
        }
        if let Some(boot) = boot {
            let exe = String::from_utf8_lossy(&absolute(&boot.execfn)).into_owned();
            info.comm = exe
                .rsplit('/')
                .next()
                .unwrap_or("")
                .chars()
                .take(15)
                .collect();
            info.cmdline = boot
                .argv
                .iter()
                .map(|a| String::from_utf8_lossy(a).into_owned())
                .collect();
            info.exe = Some(exe);
        }
        self.processes.upsert(tgid, info);
        if let Some(tty) = &self.tty {
            tty.attach_init(&self.vfs, tgid);
        }
    }

    /// Resizes the sandbox's terminal, when it has one.
    pub fn tty_handle(&self) -> Option<TtyHandle> {
        self.tty.as_ref().map(TtyConsole::handle)
    }

    pub(crate) fn console_output(&self) -> Arc<ConsoleOutputPump> {
        Arc::clone(&self.console_output)
    }

    /// The init task's FD table and a pin on the root `FsContext`; the task
    /// releases its own references when it exits.
    pub fn init_task_files(
        &self,
        thread: &RegisteredThread,
    ) -> (Arc<FdTable>, Option<Handle<FsContext>>) {
        let fs_ctx = self.vfs.fs_contexts().share(thread, self.fs_ctx).ok();
        (Arc::clone(&self.fd_table), fs_ctx)
    }

    pub fn vfs(&self) -> &Arc<Vfs> {
        &self.vfs
    }

    pub fn fd_table(&self) -> &Arc<FdTable> {
        &self.fd_table
    }

    pub fn fs_ctx(&self) -> Handle<FsContext> {
        self.fs_ctx
    }

    /// Set the root `FsContext`'s working directory (an image's `working_dir`).
    pub fn chdir(&self, thread: &RegisteredThread, dir: &[u8]) -> Result<(), WardenError> {
        self.vfs
            .chdir(thread, self.fs_ctx, dir)
            .map_err(|e| fs_error(format!("chdir {}", show(dir)), e))
    }

    /// The `ExtentFs` root for [`RootSource::Image`]; its overlay holds the guest's copy-ups.
    pub fn extent_root(&self) -> Option<&ExtentFs> {
        self.extent_root.as_deref()
    }

    pub(crate) fn rvim(&self) -> Option<&RvimExtentImageSource> {
        self.rvim.as_deref()
    }

    pub(crate) fn export_root_at_exit(&self) -> bool {
        self.export_root_at_exit
    }

    /// Snapshot guard + live VFS/guestfs/proc capture handle for this sandbox.
    pub fn snapshot_guard(&self) -> FsSnapshotGuard {
        let base_fds = if self.guestfs_mount.is_valid() {
            let thread = self.vfs.quiescence().register();
            let pin = thread.pin();
            fd_state(&self.fd_table)
                .into_iter()
                .filter(|&(_, file, _)| {
                    self.vfs
                        .file_table()
                        .meta_lockfree(&pin, file)
                        .is_none_or(|m| m.mount != self.guestfs_mount)
                })
                .collect()
        } else {
            fd_state(&self.fd_table)
        };
        FsSnapshotGuard {
            tty: self.tty.is_some(),
            tty_pty_id: self.tty.as_ref().and_then(TtyConsole::pty_id),
            tty_quiesce: self.tty.as_ref().map(TtyConsole::snapshot_quiesce),
            has_volumes: self.volumes.is_some(),
            has_buckets: self.buckets.is_some(),
            volumes: self.volumes.as_ref().map(|v| Arc::downgrade(&v.shared())),
            root_is_tmpfs: self.extent_root.is_none(),
            image: self
                .extent_root
                .as_ref()
                .zip(self.rvim.as_ref())
                .map(|(fs, src)| (Arc::downgrade(fs), Arc::clone(src))),
            vfs: Arc::downgrade(&self.vfs),
            fs_ctx: self.fs_ctx,
            base_ctx: self.vfs.fs_contexts().snapshot(self.fs_ctx).ok(),
            kernel: Weak::new(),
            fds: Arc::downgrade(&self.fd_table),
            base_fds,
            guestfs_mount: self.guestfs_mount,
            guestfs: Arc::downgrade(&self.guestfs),
            tmpfs: self
                .tmpfs
                .iter()
                .map(|t| (Arc::downgrade(t), tmpfs_usage(t)))
                .collect(),
            scaffold: mountpoints(self.export_root_at_exit),
        }
    }

    pub fn guestfs(&self) -> &Arc<GuestFs> {
        &self.guestfs
    }

    /// Live [`CgroupController`] mounted at `/sys/fs/cgroup`.
    pub fn cgroup_controller(&self) -> Option<&Arc<CgroupController>> {
        self.cgroup_controller.as_ref()
    }

    /// Host-to-guest nested cgroup v2 synchronization bridge, if a host `<job_cgroup>/guest`
    /// directory was configured or discovered.
    pub fn host_cgroup_bridge(&self) -> Option<&Arc<HostCgroupBridge>> {
        self.host_cgroup_bridge.as_ref()
    }

    /// Live installed GPU proxy handle, if this sandbox attached GPUs.
    pub fn installed_gpus(&self) -> Option<&Arc<InstalledSandboxGpus>> {
        self.installed_gpus.as_ref()
    }

    /// Tracked GPU bytes (device VRAM + UVM) across attached GPUs, or `0` when none.
    pub fn tracked_gpu_bytes(&self) -> u64 {
        self.installed_gpus
            .as_ref()
            .map_or(0, |g| g.tracked_gpu_bytes())
    }

    /// Guest-visible `/run/rvisor/data` backend, if configured.
    pub fn data_file(&self) -> Option<&WardenDataFile> {
        self.data_file.as_ref()
    }

    /// Detach all open `/run/rvisor/data` host/worker connections and wipe scoped grants for M3
    /// clone hygiene. Returns the number of live connections detached (`0` if unconfigured).
    pub fn detach_data_for_clone(&self) -> usize {
        self.data_file
            .as_ref()
            .map_or(0, WardenDataFile::detach_for_clone)
    }

    /// Close every guest FD, publish and unmount any shared volumes, and release
    /// the root, the stdin wait queue and any `ExtentFs` file contents. Call after
    /// the address space is destroyed and before the `MmManager` is dropped.
    ///
    /// Returns a human-readable summary if a mounted shared volume failed its final
    /// publish (`sync_mount` or final close).
    pub fn teardown(mut self, thread: &RegisteredThread) -> Option<String> {
        let volume_sync_error = self.release(thread);
        // Unmapping the ~150 table regions takes about a millisecond; keep it off the
        // guest-exit path.
        let _ = thread::Builder::new()
            .name("warden-vfs-drop".into())
            .spawn(move || drop(self));
        volume_sync_error
    }

    pub(super) fn release(&mut self, thread: &RegisteredThread) -> Option<String> {
        if !std::mem::take(&mut self.live) {
            return None;
        }
        if let Some(tty) = self.tty.take() {
            tty.shutdown(&self.vfs, thread);
        }
        self.console_output.drain_and_stop();
        self.stdout_waker = None;
        if let Some(volumes) = self.volumes.as_mut() {
            volumes.stop_recalls();
        }
        self.vfs.close_all_fds(thread, &self.fd_table);
        // A GPU file kept open by a socket queue is closed when the VFS is dropped.
        if let Some(gpus) = self.installed_gpus.take() {
            gpus.abandon_broker();
        }
        self.vfs.release_file_contents(thread);
        self.vfs.unpin_fs_context(thread, self.fs_ctx);
        let volume_sync_error = self
            .volumes
            .take()
            .and_then(|volumes| volumes.sync_and_unmount(&self.vfs, thread));
        if let Some(mut buckets) = self.buckets.take() {
            buckets.unmount_all(&self.vfs, thread);
        }
        if let Some(Err(errno)) = self.extent_root.as_ref().map(|efs| efs.unmount(thread)) {
            eprintln!("rvisor-warden: ExtentFs root unmount left mapped file contents: {errno:?}");
        }
        self.vfs
            .tasks()
            .wait_table()
            .destroy_queue(self.stdin_queue, thread);
        self.vfs
            .tasks()
            .wait_table()
            .destroy_queue(self.stdout_queue, thread);
        volume_sync_error
    }
}
