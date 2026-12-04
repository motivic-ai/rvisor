use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;

use rvisor_kernel_fs::{
    F_OFD_SETLK, F_SETLK, F_UNLCK, F_WRLCK, FD_CLOEXEC, Flock, LOCK_EX, LOCK_NB, LOCK_UN,
    OpenFlags, SEEK_SET, VfsSnapshot,
};
use rvisor_warden_guestfs::{GuestFsOpenFd, GuestFsSnapshotState};
use rvisor_warden_snapshot::{SnapshotError, SnapshotParts};

use super::wire::{MAX_SAVED_STRING_LEN, PROC_META_MAGIC, put_str};
use super::*;

#[test]
fn live_snapshot_of_a_sandbox_with_a_terminal_requires_filesystem_part() {
    let _ = crate::runtime::ensure_host_initialized();
    let quiescence = QuiescenceDomain::new();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).unwrap());
    let thread = quiescence.register();
    let fs = SandboxFs::build(
        &thread,
        &tasks,
        Arc::new(NoopContentHost),
        SandboxFsConfig {
            tty: Some(crate::tty::TtySize::default()),
            ..SandboxFsConfig::default()
        },
    )
    .expect("build SandboxFs with tty");
    let guard = fs.snapshot_guard();

    let err = guard.check().unwrap_err().to_string();
    assert!(err.contains("the sandbox has a terminal"), "{err}");
    let mem_err = guard
        .check_for_parts(SnapshotParts::MEMORY)
        .unwrap_err()
        .to_string();
    assert!(mem_err.contains("the sandbox has a terminal"), "{mem_err}");
    assert!(
        guard.check_for_parts(SnapshotParts::FS_AND_MEMORY).is_ok(),
        "FS_AND_MEMORY should allow a sandbox with a terminal"
    );
    assert!(
        guard.check_for_parts(SnapshotParts::FILESYSTEM).is_ok(),
        "FILESYSTEM should allow a sandbox with a terminal"
    );

    // Also verify `console_fds_v2` rejects the old `RVCD0001` format.
    let mut legacy = b"RVCD0001".to_vec();
    legacy.extend_from_slice(&0u32.to_le_bytes());
    assert!(ConsoleFdSnapshot::decode(&legacy).is_err());

    fs.teardown(&thread);
}

#[test]
fn restore_cross_checks_console_tty_against_vfs_snapshot_masters() {
    let _ = crate::runtime::ensure_host_initialized();
    let quiescence = QuiescenceDomain::new();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).unwrap());
    let thread = quiescence.register();

    // Capture a real `--tty` sandbox snapshot (one live external-master console PTY).
    let fs_tty = SandboxFs::build(
        &thread,
        &tasks,
        Arc::new(NoopContentHost),
        SandboxFsConfig {
            tty: Some(crate::tty::TtySize::default()),
            ..SandboxFsConfig::default()
        },
    )
    .expect("build tty SandboxFs");
    let guard_tty = fs_tty.snapshot_guard();
    let tty_io = guard_tty.quiesce_tty_for_snapshot(&thread);
    let blobs_tty = guard_tty
        .capture_vfs_and_proc_state(&[], &[], &[(1, Handle::INVALID)])
        .expect("capture tty VFS")
        .expect("captured blobs");
    drop(tty_io);
    let live_vfs = VfsSnapshot::decode(&blobs_tty.rvfs_bytes).expect("decode live RVFS");
    let live_console =
        ConsoleFdSnapshot::decode(&blobs_tty.console_fds_bytes).expect("decode live console");
    let ConsoleTtyState::Live(live_pty_id) = live_console.console_tty else {
        panic!(
            "expected Live console_tty, got {:?}",
            live_console.console_tty
        );
    };
    fs_tty.teardown(&thread);

    // Capture a real non-tty sandbox with one guest-owned PTY pair (master + slave in guest FDs).
    let fs_plain = SandboxFs::build(
        &thread,
        &tasks,
        Arc::new(NoopContentHost),
        SandboxFsConfig::default(),
    )
    .expect("build plain SandboxFs");
    let m_fd = fs_plain
        .vfs()
        .open(
            &thread,
            fs_plain.fs_ctx(),
            fs_plain.fd_table(),
            b"/dev/ptmx",
            OpenFlags::RDWR | OpenFlags::NONBLOCK,
            0,
        )
        .expect("open guest /dev/ptmx");
    fs_plain
        .vfs()
        .pty_ioctl(
            &thread,
            fs_plain.fd_table(),
            m_fd,
            rvisor_kernel_fs::PtyIoctl::TiocSPtlck(false),
        )
        .expect("unlock guest pty");
    let _s_fd = fs_plain
        .vfs()
        .open(
            &thread,
            fs_plain.fs_ctx(),
            fs_plain.fd_table(),
            b"/dev/pts/0",
            OpenFlags::RDWR | OpenFlags::NONBLOCK,
            0,
        )
        .expect("open guest /dev/pts/0");
    let guard_plain = fs_plain.snapshot_guard();
    let blobs_plain = guard_plain
        .capture_vfs_and_proc_state(&[], &[], &[(1, Handle::INVALID)])
        .expect("capture plain VFS")
        .expect("captured plain blobs");
    let guest_pty_vfs = VfsSnapshot::decode(&blobs_plain.rvfs_bytes).expect("decode plain RVFS");
    let guest_pty_id = guest_pty_vfs.ptys[0].id;
    let plain_console =
        ConsoleFdSnapshot::decode(&blobs_plain.console_fds_bytes).expect("decode plain console");
    assert_eq!(plain_console.console_tty, ConsoleTtyState::None);
    fs_plain.teardown(&thread);

    // Build a valid closed-master PTY snapshot (master_open == false, slave FDs still open).
    let mut closed_master_vfs = live_vfs.clone();
    closed_master_vfs.ptys[0].master_open = false;
    closed_master_vfs.ptys[0].hung_up = true;
    closed_master_vfs.ptys[0].pts_unpublished = true;

    // Build a snapshot with two open-master external PTYs (one matches Live(id), one orphaned).
    let mut extra_orphan_vfs = live_vfs.clone();
    let mut extra_pty = extra_orphan_vfs.ptys[0].clone();
    extra_pty.id = live_pty_id + 10;
    extra_pty.index = extra_orphan_vfs.ptys[0].index + 1;
    extra_pty.session = 0;
    extra_orphan_vfs.ptys.push(extra_pty);

    let try_restore = |vfs_snap: &VfsSnapshot, console: Option<&ConsoleFdSnapshot>| {
        let q = QuiescenceDomain::new();
        let t = Arc::new(TaskTables::new(Arc::clone(&q)).unwrap());
        let th = q.register();
        SandboxFs::build_from_vfs_snapshot(
            &th,
            &t,
            Arc::new(NoopContentHost),
            SandboxFsConfig::default(),
            vfs_snap,
            1,
            1,
            console,
        )
        .map(|(sb, restored)| {
            let has_tty = sb.tty.is_some();
            for (_, ctx_h) in restored.fs_contexts {
                sb.vfs().unpin_fs_context(&th, ctx_h);
            }
            for (_, ft) in restored.fd_tables {
                sb.vfs().close_all_fds(&th, &ft);
            }
            sb.teardown(&th);
            has_tty
        })
    };

    let make_console = |state| ConsoleFdSnapshot {
        console_tty: state,
        entries: Vec::new(),
    };

    // Refused cases:
    // 1. Live(id) naming a PTY missing from the VFS snapshot.
    assert!(matches!(
        try_restore(
            &live_vfs,
            Some(&make_console(ConsoleTtyState::Live(live_pty_id + 99)))
        ),
        Err(WardenError::Snapshot(SnapshotError::InvalidManifest(_)))
    ));
    // 2. Live(id) naming a PTY whose master_open is false.
    assert!(matches!(
        try_restore(
            &closed_master_vfs,
            Some(&make_console(ConsoleTtyState::Live(live_pty_id)))
        ),
        Err(WardenError::Snapshot(SnapshotError::InvalidManifest(_)))
    ));
    // 3. Live(id) whose PTY also has a guest PtyMaster description.
    assert!(matches!(
        try_restore(
            &guest_pty_vfs,
            Some(&make_console(ConsoleTtyState::Live(guest_pty_id)))
        ),
        Err(WardenError::Snapshot(SnapshotError::InvalidManifest(_)))
    ));
    // 4. Orphaned open master with ConsoleTtyState::None (both explicit and absent console blob).
    assert!(matches!(
        try_restore(&live_vfs, Some(&make_console(ConsoleTtyState::None))),
        Err(WardenError::Snapshot(SnapshotError::InvalidManifest(_)))
    ));
    assert!(matches!(
        try_restore(&live_vfs, None),
        Err(WardenError::Snapshot(SnapshotError::InvalidManifest(_)))
    ));
    // 5. Orphaned open master with ConsoleTtyState::Closed.
    assert!(matches!(
        try_restore(&live_vfs, Some(&make_console(ConsoleTtyState::Closed))),
        Err(WardenError::Snapshot(SnapshotError::InvalidManifest(_)))
    ));
    // 6. Extra orphaned open master alongside a valid Live(id).
    assert!(matches!(
        try_restore(
            &extra_orphan_vfs,
            Some(&make_console(ConsoleTtyState::Live(live_pty_id)))
        ),
        Err(WardenError::Snapshot(SnapshotError::InvalidManifest(_)))
    ));

    // Accepted cases (all three shapes: None, Closed, Live):
    assert!(
        !try_restore(&guest_pty_vfs, Some(&plain_console)).expect("accept None with guest PTY")
    );
    assert!(
        try_restore(
            &closed_master_vfs,
            Some(&make_console(ConsoleTtyState::Closed))
        )
        .expect("accept Closed with hung-up PTY")
    );
    assert!(try_restore(&live_vfs, Some(&live_console)).expect("accept Live console PTY"));
}

struct NoopContentHost;

impl FileContentHost for NoopContentHost {
    fn create_file_content(
        &self,
        _thread: &RegisteredThread,
        _size: u64,
        _backing: Option<Arc<dyn FileBacking>>,
    ) -> Result<Handle<FileContent>, Errno> {
        Err(Errno::ENOSYS)
    }
    fn read_file(
        &self,
        _fc: Handle<FileContent>,
        _offset: u64,
        _dst: &mut [u8],
    ) -> Result<usize, Errno> {
        Err(Errno::ENOSYS)
    }
    fn write_file(
        &self,
        _fc: Handle<FileContent>,
        _offset: u64,
        _src: &[u8],
    ) -> Result<usize, Errno> {
        Err(Errno::ENOSYS)
    }
    fn truncate_file(&self, _fc: Handle<FileContent>, _new_size: u64) -> Result<(), Errno> {
        Err(Errno::ENOSYS)
    }
    fn file_size(&self, _fc: Handle<FileContent>) -> Result<u64, Errno> {
        Err(Errno::ENOSYS)
    }
    fn is_page_dirty_writable(&self, _fc: Handle<FileContent>, _file_page: u64) -> bool {
        false
    }
    fn has_dirty_pages(&self, _fc: Handle<FileContent>) -> bool {
        false
    }
    fn resident_page_runs(&self, _fc: Handle<FileContent>) -> Result<Vec<(u64, u64, bool)>, Errno> {
        Ok(Vec::new())
    }
    fn destroy_file_content(
        &self,
        _thread: &RegisteredThread,
        _fc: Handle<FileContent>,
    ) -> Result<(), Errno> {
        Ok(())
    }
    fn release_file_content(&self, _thread: &RegisteredThread, _fc: Handle<FileContent>) {}
}

#[test]
fn snapshot_guard_refuses_held_file_locks_and_allows_after_unlock() {
    let _ = crate::runtime::ensure_host_initialized();
    let quiescence = QuiescenceDomain::new();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).unwrap());
    let mut thread = quiescence.register();
    let spawned = tasks
        .spawn_init_process(&thread, rvisor_kernel_task::TaskHandleSet::default())
        .unwrap();
    let fs = SandboxFs::build(
        &thread,
        &tasks,
        Arc::new(NoopContentHost),
        SandboxFsConfig::default(),
    )
    .unwrap();
    let guard = fs.snapshot_guard();
    assert!(guard.check().is_ok(), "clean boot state allows snapshot");

    // 1. POSIX record lock on console stdout (fd 1): no fd-table or tmpfs change.
    let mut wr = Flock {
        l_type: F_WRLCK,
        l_whence: SEEK_SET as i16,
        l_start: 0,
        l_len: 0,
        l_pid: 0,
    };
    let mut un = Flock {
        l_type: F_UNLCK,
        ..wr
    };
    fs.vfs()
        .fcntl_lock(
            fs.fd_table(),
            1,
            F_SETLK,
            &mut wr,
            1,
            &spawned.owner,
            &mut thread,
        )
        .unwrap();
    let err = guard.check().unwrap_err().to_string();
    assert!(
        err.contains("advisory file locks"),
        "expected lock refusal, got: {err}"
    );
    fs.vfs()
        .fcntl_lock(
            fs.fd_table(),
            1,
            F_SETLK,
            &mut un,
            1,
            &spawned.owner,
            &mut thread,
        )
        .unwrap();
    assert!(guard.check().is_ok(), "POSIX unlock restores eligibility");

    // 2. OFD record lock on fd 1.
    fs.vfs()
        .fcntl_lock(
            fs.fd_table(),
            1,
            F_OFD_SETLK,
            &mut wr,
            1,
            &spawned.owner,
            &mut thread,
        )
        .unwrap();
    let err = guard.check().unwrap_err().to_string();
    assert!(
        err.contains("advisory file locks"),
        "expected OFD lock refusal, got: {err}"
    );
    fs.vfs()
        .fcntl_lock(
            fs.fd_table(),
            1,
            F_OFD_SETLK,
            &mut un,
            1,
            &spawned.owner,
            &mut thread,
        )
        .unwrap();
    assert!(guard.check().is_ok(), "OFD unlock restores eligibility");

    // 3. flock(2) on fd 1.
    fs.vfs()
        .flock(
            fs.fd_table(),
            1,
            LOCK_EX | LOCK_NB,
            &spawned.owner,
            &mut thread,
        )
        .unwrap();
    let err = guard.check().unwrap_err().to_string();
    assert!(
        err.contains("advisory file locks"),
        "expected flock refusal, got: {err}"
    );
    fs.vfs()
        .flock(fs.fd_table(), 1, LOCK_UN, &spawned.owner, &mut thread)
        .unwrap();
    assert!(guard.check().is_ok(), "flock unlock restores eligibility");
}

#[test]
fn memory_snapshot_checks_init_replacement_fd_table() {
    let _ = crate::runtime::ensure_host_initialized();
    let quiescence = QuiescenceDomain::new();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).unwrap());
    let thread = quiescence.register();
    let init = tasks
        .spawn_init_process(&thread, Default::default())
        .unwrap();
    let fs = SandboxFs::build(
        &thread,
        &tasks,
        Arc::new(NoopContentHost),
        SandboxFsConfig::default(),
    )
    .unwrap();
    let guard = fs.snapshot_guard();
    let active = fs.vfs().clone_fd_table(&thread, fs.fd_table()).unwrap();
    fs.vfs().register_proc_files(init.tgid, &active);
    let fd = active
        .dup_from(&thread, fs.vfs().file_table(), 1, 0, false)
        .unwrap();
    let err = guard.check_for_parts(SnapshotParts::MEMORY).unwrap_err();
    assert!(
        err.to_string().contains("guest changed its open fds"),
        "{err}"
    );
    fs.vfs().close(&thread, &active, fd).unwrap();
    guard.check_for_parts(SnapshotParts::MEMORY).unwrap();

    // The boot table, as a process that still shares it would change it.
    let fd = fs
        .fd_table()
        .dup_from(&thread, fs.vfs().file_table(), 1, 0, false)
        .unwrap();
    let err = guard.check_for_parts(SnapshotParts::MEMORY).unwrap_err();
    assert!(
        err.to_string().contains("guest changed its open fds"),
        "{err}"
    );
    fs.vfs().close(&thread, fs.fd_table(), fd).unwrap();
    guard.check_for_parts(SnapshotParts::MEMORY).unwrap();
    fs.vfs().close_all_fds(&thread, &active);
    fs.teardown(&thread);
}

#[test]
fn guestfs_snapshot_dir_opath_and_dup_correlation() {
    let _ = crate::runtime::ensure_host_initialized();
    let quiescence = QuiescenceDomain::new();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).unwrap());
    let thread = quiescence.register();
    let spawned = tasks
        .spawn_init_process(&thread, rvisor_kernel_task::TaskHandleSet::default())
        .unwrap();
    let fs = SandboxFs::build(
        &thread,
        &tasks,
        Arc::new(NoopContentHost),
        SandboxFsConfig::default(),
    )
    .unwrap();
    let guard = fs.snapshot_guard();

    let active = fs.vfs().clone_fd_table(&thread, fs.fd_table()).unwrap();
    fs.vfs().register_proc_files(spawned.tgid, &active);
    let dir_root_fd = fs
        .vfs()
        .open(
            &thread,
            fs.fs_ctx(),
            &active,
            b"/run/rvisor",
            OpenFlags::RDONLY | OpenFlags::DIRECTORY,
            0,
        )
        .unwrap();
    let dir_meta_fd = fs
        .vfs()
        .open(
            &thread,
            fs.fs_ctx(),
            &active,
            b"/run/rvisor/meta",
            OpenFlags::RDONLY | OpenFlags::DIRECTORY | OpenFlags::CLOEXEC,
            0,
        )
        .unwrap();
    let opath_fd = fs
        .vfs()
        .open(
            &thread,
            fs.fs_ctx(),
            &active,
            b"/run/rvisor/events",
            OpenFlags::RDONLY | OpenFlags::PATH,
            0,
        )
        .unwrap();
    let hold_fd = fs
        .vfs()
        .open(
            &thread,
            fs.fs_ctx(),
            &active,
            b"/run/rvisor/hold",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    let hold_dup_fd = active
        .dup_from(&thread, fs.vfs().file_table(), hold_fd, 0, true)
        .unwrap();

    let bytes = guard
        .capture_guestfs_state(&tasks)
        .expect("capture")
        .expect("non-empty guestfs state");
    fs.vfs().close_all_fds(&thread, &active);
    let decoded = GuestFsSnapshotState::decode_bytes(&bytes).expect("decode");
    assert_eq!(decoded.open_fds.len(), 5);

    let by_fd = |fd: u32| {
        decoded
            .open_fds
            .iter()
            .find(|e| e.fd == fd)
            .expect("fd present")
    };
    let e_root = by_fd(dir_root_fd);
    let e_meta = by_fd(dir_meta_fd);
    let e_opath = by_fd(opath_fd);
    let e_hold = by_fd(hold_fd);
    let e_hold_dup = by_fd(hold_dup_fd);

    assert_eq!(e_root.rel_path, "");
    assert_eq!(e_meta.rel_path, "meta");
    assert_eq!(e_opath.rel_path, "events");
    assert_eq!(e_hold.rel_path, "hold");
    assert_eq!(e_hold_dup.rel_path, "hold");

    // Independent DIR and O_PATH opens must have attr_open_id == None and distinct desc_ids.
    assert_eq!(e_root.attr_open_id, None);
    assert_eq!(e_meta.attr_open_id, None);
    assert_eq!(e_opath.attr_open_id, None);
    assert_ne!(e_root.desc_id, e_meta.desc_id);
    assert_ne!(e_root.desc_id, e_opath.desc_id);
    assert_ne!(e_meta.desc_id, e_opath.desc_id);
    assert_ne!(e_root.desc_id, e_hold.desc_id);
    assert_ne!(e_opath.desc_id, e_hold.desc_id);

    // True dup() of ATTR FD shares desc_id and attr_open_id while preserving per-FD cloexec.
    assert!(e_hold.attr_open_id.is_some());
    assert_eq!(e_hold.desc_id, e_hold_dup.desc_id);
    assert_eq!(e_hold.attr_open_id, e_hold_dup.attr_open_id);
    assert!(!e_hold.cloexec);
    assert!(e_hold_dup.cloexec);

    // Restore into a fresh SandboxFs and verify zero false aliasing and true dup() sharing.
    let fs2 = SandboxFs::build(
        &thread,
        &tasks,
        Arc::new(NoopContentHost),
        SandboxFsConfig::default(),
    )
    .unwrap();
    fs2.restore_guestfs_state(&thread, spawned.thread_group, 1, &bytes)
        .expect("restore");

    let open_map: HashMap<u32, Handle<FileDescription>> =
        fs2.fd_table().list_open_fds().into_iter().collect();
    let h_root = open_map[&dir_root_fd];
    let h_meta = open_map[&dir_meta_fd];
    let h_opath = open_map[&opath_fd];
    let h_hold = open_map[&hold_fd];
    let h_hold_dup = open_map[&hold_dup_fd];

    assert_ne!(h_root, h_meta, "independent dir FDs must not alias");
    assert_ne!(h_root, h_opath, "dir and O_PATH FDs must not alias");
    assert_ne!(h_meta, h_opath, "dir and O_PATH FDs must not alias");
    assert_ne!(h_opath, h_hold, "O_PATH and ATTR FDs must not alias");
    assert_eq!(
        h_hold, h_hold_dup,
        "dup()ed ATTR FDs must share one open file description"
    );

    assert_eq!(fs2.fd_table().get_fd_flags(dir_root_fd).unwrap(), 0);
    assert_eq!(
        fs2.fd_table().get_fd_flags(dir_meta_fd).unwrap(),
        FD_CLOEXEC
    );
    assert_eq!(fs2.fd_table().get_fd_flags(hold_fd).unwrap(), 0);
    assert_eq!(
        fs2.fd_table().get_fd_flags(hold_dup_fd).unwrap(),
        FD_CLOEXEC
    );

    let resolve_rel = |h: Handle<FileDescription>| -> String {
        let dentry = {
            let pin = thread.pin();
            fs2.vfs()
                .file_table()
                .meta_lockfree(&pin, h)
                .unwrap()
                .dentry
        };
        let mut comps = fs2
            .guestfs()
            .filesystem()
            .dentry_path_components(&thread, dentry)
            .unwrap();
        comps.reverse();
        comps
            .into_iter()
            .map(|c| String::from_utf8(c).unwrap())
            .collect::<Vec<_>>()
            .join("/")
    };
    assert_eq!(resolve_rel(h_root), "");
    assert_eq!(resolve_rel(h_meta), "meta");
    assert_eq!(resolve_rel(h_opath), "events");
    assert_eq!(resolve_rel(h_hold), "hold");

    let opath_flags = {
        let pin = thread.pin();
        fs2.vfs().file_table().status_flags(&pin, h_opath).unwrap()
    };
    assert!(opath_flags.contains(OpenFlags::PATH));
}

#[test]
fn guestfs_restore_rejects_console_fd_collision_without_clobbering() {
    let _ = crate::runtime::ensure_host_initialized();
    let quiescence = QuiescenceDomain::new();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).unwrap());
    let thread = quiescence.register();
    let spawned = tasks
        .spawn_init_process(&thread, rvisor_kernel_task::TaskHandleSet::default())
        .unwrap();
    let fs = SandboxFs::build(
        &thread,
        &tasks,
        Arc::new(NoopContentHost),
        SandboxFsConfig::default(),
    )
    .unwrap();

    let orig_fd0 = fs
        .fd_table()
        .list_open_fds()
        .into_iter()
        .find(|&(fd, _)| fd == 0)
        .map(|(_, h)| h)
        .expect("console fd 0 open");

    let colliding = GuestFsSnapshotState {
        open_fds: vec![
            GuestFsOpenFd {
                fd: 10,
                rel_path: "meta".into(),
                open_flags: (OpenFlags::RDONLY | OpenFlags::DIRECTORY).bits(),
                cloexec: false,
                offset: 0,
                desc_id: 1,
                attr_open_id: None,
            },
            GuestFsOpenFd {
                fd: 0,
                rel_path: "events".into(),
                open_flags: OpenFlags::RDONLY.bits(),
                cloexec: false,
                offset: 0,
                desc_id: 2,
                attr_open_id: Some(1),
            },
        ],
        ..GuestFsSnapshotState::default()
    };

    let err = fs
        .restore_guestfs_state(&thread, spawned.thread_group, 1, &colliding.encode_bytes())
        .unwrap_err();
    assert!(
        matches!(err, SnapshotError::InvalidManifest(_)),
        "expected InvalidManifest on fd 0 collision, got: {err:?}"
    );

    // Console fd 0 must be untouched and fd 10 must not have been installed.
    let after: HashMap<u32, Handle<FileDescription>> =
        fs.fd_table().list_open_fds().into_iter().collect();
    assert_eq!(after.get(&0).copied(), Some(orig_fd0));
    assert!(!after.contains_key(&10));
}

#[cfg(target_os = "linux")]
#[test]
fn resolve_backing_region_handles_shared_memfd_private_file_and_fails_closed_on_anon() {
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::os::fd::AsRawFd;

    use rvisor_kernel_core::Host;
    use rvisor_kernel_platform::{BackingEntry, LinuxHost, RegionKind};

    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));

    // 1. SharedMemfd from LinuxHost::alloc_backing resolves RW with offset 0.
    let backing = host.alloc_backing(4096).expect("alloc_backing");
    let (owned_fd, offset) =
        resolve_backing_region(&registry, backing.id).expect("resolve SharedMemfd");
    assert_eq!(offset, 0);
    let mut memfd_file = fs::File::from(owned_fd);
    memfd_file.write_all(b"gpu-pin-ok").expect("write memfd");
    memfd_file.seek(SeekFrom::Start(0)).expect("seek memfd");
    let mut buf = [0u8; 10];
    memfd_file.read_exact(&mut buf).expect("read memfd");
    assert_eq!(&buf, b"gpu-pin-ok");
    host.release_region(backing.id).expect("release backing");

    // 2. PrivateFile resolves RO with its exact fd_offset.
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let tmp_dir = std::env::temp_dir().join(format!(
        "rvisor-resolve-backing-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&tmp_dir).expect("create temp dir");
    struct DirGuard(PathBuf);
    impl Drop for DirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _dir_guard = DirGuard(tmp_dir.clone());
    let tmp_path = tmp_dir.join("backing.bin");
    fs::write(&tmp_path, b"0123456789abcdef").expect("write temp file");
    let ro_file = fs::File::open(&tmp_path).expect("open temp file");
    let file_region = RegionId(BackingRegistry::next_id());
    registry.register(
        file_region,
        BackingEntry {
            fd: ro_file.as_raw_fd(),
            fd_offset: 6,
            base: 0,
            len: 10,
            kind: RegionKind::PrivateFile,
        },
    );
    let (resolved_fd, file_offset) =
        resolve_backing_region(&registry, file_region).expect("resolve PrivateFile");
    assert_eq!(file_offset, 6);
    let mut ro_check = fs::File::from(resolved_fd);
    ro_check.seek(SeekFrom::Start(file_offset)).expect("seek");
    let mut tail = [0u8; 4];
    ro_check.read_exact(&mut tail).expect("read PrivateFile");
    assert_eq!(&tail, b"6789");
    registry.unregister(file_region);
    drop(ro_file);

    // 3. PrivateAnon and unknown regions fail closed (None).
    let anon_region = RegionId(BackingRegistry::next_id());
    registry.register(
        anon_region,
        BackingEntry {
            fd: -1,
            fd_offset: 0,
            base: 0x1000,
            len: 4096,
            kind: RegionKind::PrivateAnon,
        },
    );
    assert!(resolve_backing_region(&registry, anon_region).is_none());
    registry.unregister(anon_region);
    assert!(resolve_backing_region(&registry, RegionId(u64::MAX)).is_none());
}

#[test]
fn fs_snapshot_guard_refuses_all_parts_when_volumes_mounted() {
    let mut guard = FsSnapshotGuard::detached();
    guard.has_volumes = true;

    let err = guard.check().expect_err("check() must refuse volumes");
    assert!(
        matches!(err, SnapshotError::InvalidArgument(ref m) if m.contains("mounted shared volumes")),
        "unexpected error: {err:?}"
    );

    let all_combos = [
        SnapshotParts(0),
        SnapshotParts::FILESYSTEM,
        SnapshotParts::MEMORY,
        SnapshotParts::GPU,
        SnapshotParts::FS_AND_MEMORY,
        SnapshotParts(SnapshotParts::FILESYSTEM.0 | SnapshotParts::GPU.0),
        SnapshotParts(SnapshotParts::MEMORY.0 | SnapshotParts::GPU.0),
        SnapshotParts::ALL,
    ];
    for parts in all_combos {
        let err = guard
            .check_for_parts(parts)
            .expect_err("check_for_parts must refuse volumes");
        assert!(
            matches!(err, SnapshotError::InvalidArgument(ref m) if m.contains("mounted shared volumes")),
            "unexpected error for {parts:?}: {err:?}"
        );
    }
}

struct CountingReleaseHook(Arc<std::sync::atomic::AtomicUsize>);

impl rvisor_kernel_fs::FileReleaseHook for CountingReleaseHook {
    fn on_file_release(&self, _thread: &RegisteredThread, _file: Handle<FileDescription>) {
        self.0.fetch_add(1, Ordering::AcqRel);
    }
}

fn build_multi_table_vfs_snapshot(
    thread: &RegisteredThread,
    tasks: &Arc<TaskTables>,
    make_etc_regular_file: bool,
) -> VfsSnapshot {
    let src_fs = SandboxFs::build(
        thread,
        tasks,
        Arc::new(NoopContentHost),
        SandboxFsConfig::default(),
    )
    .expect("build source SandboxFs");
    let vfs = src_fs.vfs();

    if make_etc_regular_file {
        let etc_fd = vfs
            .open(
                thread,
                src_fs.fs_ctx(),
                src_fs.fd_table(),
                b"/etc",
                OpenFlags::RDWR | OpenFlags::CREAT,
                0o644,
            )
            .expect("create regular /etc");
        vfs.close(thread, src_fs.fd_table(), etc_fd).unwrap();
    }

    // Open a regular file in init's FD table (table 1).
    let _init_file = vfs
        .open(
            thread,
            src_fs.fs_ctx(),
            src_fs.fd_table(),
            b"/tmp/init.txt",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        )
        .expect("open /tmp/init.txt");

    // Create a second distinct FsContext (cwd = /tmp) and distinct FdTable (table 2)
    // holding a regular file, a pipe pair, and a PTY master.
    let extra_ctx = vfs
        .fs_contexts()
        .clone_context(thread, vfs.mounts(), src_fs.fs_ctx())
        .expect("clone extra fs context");
    vfs.chdir(thread, extra_ctx, b"/tmp")
        .expect("chdir extra ctx");
    let extra_fds = FdTable::with_default_limit();
    let _extra_file = vfs
        .open(
            thread,
            extra_ctx,
            &extra_fds,
            b"/tmp/extra.txt",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        )
        .expect("open /tmp/extra.txt");
    let (_pipe_r, _pipe_w) = vfs.create_pipe(thread, &extra_fds, 0).expect("pipe");
    let _ptmx = vfs
        .open(
            thread,
            extra_ctx,
            &extra_fds,
            b"/dev/ptmx",
            OpenFlags::RDWR,
            0,
        )
        .expect("open /dev/ptmx");

    let console_handles: HashSet<Handle<FileDescription>> = src_fs
        .fd_table()
        .list_open_fds()
        .into_iter()
        .filter_map(|(fd, h)| (fd <= 2).then_some(h))
        .collect();
    let snap = VfsSnapshot::capture_filtered(
        vfs,
        thread,
        &[(1, src_fs.fs_ctx()), (2, extra_ctx)],
        &[(1, src_fs.fd_table().as_ref()), (2, extra_fds.as_ref())],
        |_, _, h| console_handles.contains(&h),
    )
    .expect("capture VfsSnapshot");

    vfs.close_all_fds(thread, &extra_fds);
    vfs.unpin_fs_context(thread, extra_ctx);
    src_fs.teardown(thread);
    snap
}

#[test]
fn restore_rollback_closes_all_tables_and_contexts_on_console_fd_install_failure() {
    let _ = crate::runtime::ensure_host_initialized();
    let quiescence = QuiescenceDomain::new();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).unwrap());
    let thread = quiescence.register();

    let snap = build_multi_table_vfs_snapshot(&thread, &tasks, false);

    // One valid console FD (actually installed) followed by one at MAX_FD_LIMIT
    // which fails `FdTable::install_at` after RVFS already returned its tables.
    let bad_console = ConsoleFdSnapshot {
        console_tty: ConsoleTtyState::None,
        entries: vec![
            SavedConsoleFd {
                table_id: 1,
                fd: 0,
                desc_id: 1,
                stream: STDIN,
                status_flags: OpenFlags::RDONLY.bits(),
                cloexec: false,
            },
            SavedConsoleFd {
                table_id: 1,
                fd: rvisor_kernel_fs::MAX_FD_LIMIT,
                desc_id: 2,
                stream: STDOUT,
                status_flags: OpenFlags::WRONLY.bits(),
                cloexec: false,
            },
        ],
    };

    let released = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut observed_vfs: Option<Arc<Vfs>> = None;
    let res = SandboxFs::restore_with_image_root(
        &thread,
        &tasks,
        Arc::new(NoopContentHost),
        None,
        SandboxFsConfig::default(),
        &snap,
        1,
        1,
        Some(&bad_console),
        |vfs| {
            vfs.file_table()
                .register_release_hook(Arc::new(CountingReleaseHook(Arc::clone(&released))));
            observed_vfs = Some(Arc::clone(vfs));
        },
    );
    let err = match res {
        Ok(_) => panic!("expected console fd install_at failure"),
        Err(err) => err,
    };
    assert!(
        matches!(err, WardenError::Snapshot(SnapshotError::InvalidManifest(ref m)) if m.contains("install restored console fd")),
        "unexpected error: {err:?}"
    );

    let vfs = observed_vfs.expect("pre_restore_ops must observe restored Vfs");
    assert_eq!(
        vfs.file_table().stats().live_rows,
        0,
        "every restored FileDescription across all tables must be closed on rollback"
    );
    assert_eq!(
        vfs.fs_contexts().stats().live_rows,
        0,
        "every restored FsContext pin must be released on rollback"
    );
    // 1 init file + 1 extra file + 2 pipe ends + 1 ptmx + 1 installed console fd 0 + 1 failed console fd = 7.
    assert!(
        released.load(Ordering::Acquire) >= 6,
        "expected FileReleaseHook to fire for all restored FDs, got {}",
        released.load(Ordering::Acquire)
    );
    assert_eq!(rvisor_kernel_table::held_lock_count(), 0);
}

#[test]
fn restore_rollback_closes_all_tables_and_contexts_on_post_sandbox_failure() {
    let _ = crate::runtime::ensure_host_initialized();
    let quiescence = QuiescenceDomain::new();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).unwrap());
    let thread = quiescence.register();

    // Regular file at `/etc` causes `install_resolv_conf` to fail with ENOTDIR
    // AFTER `SandboxFs` is constructed (where `SandboxFs::drop` alone only drains table 1).
    let snap = build_multi_table_vfs_snapshot(&thread, &tasks, true);

    let released = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut observed_vfs: Option<Arc<Vfs>> = None;
    let cfg = SandboxFsConfig {
        nic: Some(NicSource::Connect(PathBuf::from(
            "/nonexistent/rvisor-rollback-nic.sock",
        ))),
        ..SandboxFsConfig::default()
    };
    let res = SandboxFs::restore_with_image_root(
        &thread,
        &tasks,
        Arc::new(NoopContentHost),
        None,
        cfg,
        &snap,
        1,
        1,
        None,
        |vfs| {
            vfs.file_table()
                .register_release_hook(Arc::new(CountingReleaseHook(Arc::clone(&released))));
            observed_vfs = Some(Arc::clone(vfs));
        },
    );
    let err = match res {
        Ok(_) => panic!("expected install_resolv_conf failure"),
        Err(err) => err,
    };
    assert!(
        matches!(err, WardenError::Fs { .. }),
        "unexpected error: {err:?}"
    );

    let vfs = observed_vfs.expect("pre_restore_ops must observe restored Vfs");
    assert_eq!(
        vfs.file_table().stats().live_rows,
        0,
        "every restored FileDescription across all tables must be closed on rollback"
    );
    assert_eq!(
        vfs.fs_contexts().stats().live_rows,
        0,
        "every restored FsContext pin must be released on rollback"
    );
    // 1 init file + 1 extra file + 2 pipe ends + 1 ptmx = 5.
    assert!(
        released.load(Ordering::Acquire) >= 5,
        "expected FileReleaseHook to fire for all restored FDs, got {}",
        released.load(Ordering::Acquire)
    );
    assert_eq!(rvisor_kernel_table::held_lock_count(), 0);
}

#[test]
fn proc_meta_snapshot_roundtrip_and_rejects_truncated_and_hostile_blobs() {
    let snap = ProcMetaSnapshot {
        entries: vec![SavedProcMeta {
            tgid: 1,
            comm: "app".to_string(),
            cmdline: vec!["/bin/app".to_string(), "--flag".to_string()],
            exe: Some("/bin/app".to_string()),
            auxv: vec![1, 2, 3, 4],
            vmas: vec![SavedVmaOrigin {
                start: 0x0040_0000,
                end: 0x0040_2000,
                file_offset: 0x1000,
                dev: 0x0103,
                ino: 42,
                path: "/bin/app".to_string(),
                deleted: false,
            }],
        }],
    };
    let encoded = snap.encode();
    assert_eq!(ProcMetaSnapshot::decode(&encoded).unwrap(), snap);

    // Every strict prefix must fail with InvalidManifest (truncated).
    for cut in 0..encoded.len() {
        assert!(
            matches!(
                ProcMetaSnapshot::decode(&encoded[..cut]),
                Err(SnapshotError::InvalidManifest(_))
            ),
            "prefix len {cut} should fail decode"
        );
    }

    // Trailing bytes must be rejected.
    let mut with_trailing = encoded.clone();
    with_trailing.push(0);
    assert!(matches!(
        ProcMetaSnapshot::decode(&with_trailing),
        Err(SnapshotError::InvalidManifest(_))
    ));

    // Bad magic (e.g. old RVPM0001) must be rejected.
    let mut bad_magic = encoded.clone();
    bad_magic[7] = b'1';
    assert!(matches!(
        ProcMetaSnapshot::decode(&bad_magic),
        Err(SnapshotError::InvalidManifest(_))
    ));

    // Hostile huge entry count.
    let mut huge_entries = Vec::from(PROC_META_MAGIC);
    huge_entries.extend_from_slice(&u32::MAX.to_le_bytes());
    assert!(matches!(
        ProcMetaSnapshot::decode(&huge_entries),
        Err(SnapshotError::InvalidManifest(_))
    ));

    // Hostile huge string length.
    let mut huge_str = Vec::from(PROC_META_MAGIC);
    huge_str.extend_from_slice(&1u32.to_le_bytes()); // 1 entry
    huge_str.extend_from_slice(&1u32.to_le_bytes()); // tgid = 1
    huge_str.extend_from_slice(&((MAX_SAVED_STRING_LEN as u32) + 1).to_le_bytes());
    assert!(matches!(
        ProcMetaSnapshot::decode(&huge_str),
        Err(SnapshotError::InvalidManifest(_))
    ));

    // Invalid exe tag (2).
    let mut bad_exe_tag = Vec::from(PROC_META_MAGIC);
    bad_exe_tag.extend_from_slice(&1u32.to_le_bytes()); // 1 entry
    bad_exe_tag.extend_from_slice(&1u32.to_le_bytes()); // tgid = 1
    put_str(&mut bad_exe_tag, "app");
    bad_exe_tag.extend_from_slice(&0u32.to_le_bytes()); // argc = 0
    bad_exe_tag.push(2); // invalid exe tag
    assert!(matches!(
        ProcMetaSnapshot::decode(&bad_exe_tag),
        Err(SnapshotError::InvalidManifest(_))
    ));

    // Invalid deleted flag (2) on a VMA entry.
    let mut bad_deleted = Vec::from(PROC_META_MAGIC);
    bad_deleted.extend_from_slice(&1u32.to_le_bytes()); // 1 entry
    bad_deleted.extend_from_slice(&1u32.to_le_bytes()); // tgid = 1
    put_str(&mut bad_deleted, "app");
    bad_deleted.extend_from_slice(&0u32.to_le_bytes()); // argc = 0
    bad_deleted.push(0); // exe = None
    bad_deleted.extend_from_slice(&0u32.to_le_bytes()); // auxv = 0
    bad_deleted.extend_from_slice(&1u32.to_le_bytes()); // vma_count = 1
    bad_deleted.extend_from_slice(&0x1000u64.to_le_bytes()); // start
    bad_deleted.extend_from_slice(&0x2000u64.to_le_bytes()); // end
    bad_deleted.extend_from_slice(&0u64.to_le_bytes()); // file_offset
    bad_deleted.extend_from_slice(&0u64.to_le_bytes()); // dev
    bad_deleted.extend_from_slice(&0u64.to_le_bytes()); // ino
    bad_deleted.push(2); // invalid deleted flag
    put_str(&mut bad_deleted, "/bin/app");
    assert!(matches!(
        ProcMetaSnapshot::decode(&bad_deleted),
        Err(SnapshotError::InvalidManifest(_))
    ));

    // Non-UTF-8 string.
    let mut bad_utf8 = Vec::from(PROC_META_MAGIC);
    bad_utf8.extend_from_slice(&1u32.to_le_bytes());
    bad_utf8.extend_from_slice(&1u32.to_le_bytes());
    bad_utf8.extend_from_slice(&2u32.to_le_bytes());
    bad_utf8.extend_from_slice(&[0xff, 0xfe]);
    assert!(matches!(
        ProcMetaSnapshot::decode(&bad_utf8),
        Err(SnapshotError::InvalidManifest(_))
    ));
}

#[test]
fn rvcd0002_negative_decode_table() {
    let valid = ConsoleFdSnapshot {
        console_tty: ConsoleTtyState::Live(7),
        entries: vec![SavedConsoleFd {
            table_id: 1,
            fd: 2,
            desc_id: 3,
            stream: 1,
            status_flags: 0,
            cloexec: true,
        }],
    }
    .encode();
    assert!(ConsoleFdSnapshot::decode(&valid).is_ok());

    let mut wrong_magic = valid.clone();
    wrong_magic[..8].copy_from_slice(b"BADMAGIC");

    let mut trailing = valid.clone();
    trailing.push(0xAA);

    let mut bad_tty_tag = Vec::from(*b"RVCD0002");
    bad_tty_tag.push(3);
    bad_tty_tag.extend_from_slice(&0u32.to_le_bytes());

    let mut live_pty_zero = Vec::from(*b"RVCD0002");
    live_pty_zero.push(1);
    live_pty_zero.extend_from_slice(&0u64.to_le_bytes());
    live_pty_zero.extend_from_slice(&0u32.to_le_bytes());

    let mut live_pty_max = Vec::from(*b"RVCD0002");
    live_pty_max.push(1);
    live_pty_max.extend_from_slice(&u64::MAX.to_le_bytes());
    live_pty_max.extend_from_slice(&0u32.to_le_bytes());

    let mut oversized_count = Vec::from(*b"RVCD0002");
    oversized_count.push(0);
    oversized_count.extend_from_slice(&65_537u32.to_le_bytes());

    let mut count_exceeds_bytes = Vec::from(*b"RVCD0002");
    count_exceeds_bytes.push(0);
    count_exceeds_bytes.extend_from_slice(&2u32.to_le_bytes());
    count_exceeds_bytes.extend_from_slice(&[0u8; 25]); // only 1 entry present

    let mut bad_cloexec = valid.clone();
    *bad_cloexec.last_mut().unwrap() = 2;

    let cases: &[(&str, &[u8])] = &[
        ("empty", &[]),
        ("truncated_magic", &valid[..4]),
        ("truncated_tty_tag", &valid[..8]),
        ("truncated_live_pty_id", &valid[..13]),
        ("truncated_entry", &valid[..valid.len() - 1]),
        ("wrong_magic", &wrong_magic),
        ("trailing_bytes", &trailing),
        ("invalid_tty_tag", &bad_tty_tag),
        ("live_pty_zero", &live_pty_zero),
        ("live_pty_max", &live_pty_max),
        ("oversized_count", &oversized_count),
        ("count_exceeds_bytes", &count_exceeds_bytes),
        ("invalid_cloexec_flag", &bad_cloexec),
    ];

    for &(name, bytes) in cases {
        let res = ConsoleFdSnapshot::decode(bytes);
        assert!(
            matches!(res, Err(SnapshotError::InvalidManifest(_))),
            "RVCD0002 case {name} should fail with InvalidManifest, got {res:?}"
        );
    }
}

#[test]
fn rvpm0002_negative_decode_table() {
    let valid = ProcMetaSnapshot {
        entries: vec![SavedProcMeta {
            tgid: 1,
            comm: "init".into(),
            cmdline: vec!["/init".into()],
            exe: Some("/init".into()),
            auxv: vec![1, 2, 3, 4],
            vmas: vec![SavedVmaOrigin {
                start: 0x1000,
                end: 0x2000,
                file_offset: 0,
                dev: 1,
                ino: 2,
                path: "/init".into(),
                deleted: false,
            }],
        }],
    }
    .encode();
    assert!(ProcMetaSnapshot::decode(&valid).is_ok());

    let mut wrong_magic = valid.clone();
    wrong_magic[..8].copy_from_slice(b"RVPM9999");

    let mut trailing = valid.clone();
    trailing.push(0xFF);

    let mut oversized_entries = Vec::from(PROC_META_MAGIC);
    oversized_entries.extend_from_slice(&65_537u32.to_le_bytes());

    let mut oversized_argc = Vec::from(PROC_META_MAGIC);
    oversized_argc.extend_from_slice(&1u32.to_le_bytes()); // 1 entry
    oversized_argc.extend_from_slice(&1u32.to_le_bytes()); // tgid
    put_str(&mut oversized_argc, "app");
    oversized_argc.extend_from_slice(&65_537u32.to_le_bytes()); // argc > MAX_SAVED_CMDLINE_ARGS

    let mut oversized_auxv = Vec::from(PROC_META_MAGIC);
    oversized_auxv.extend_from_slice(&1u32.to_le_bytes());
    oversized_auxv.extend_from_slice(&1u32.to_le_bytes());
    put_str(&mut oversized_auxv, "app");
    oversized_auxv.extend_from_slice(&0u32.to_le_bytes()); // argc = 0
    oversized_auxv.push(0); // exe = None
    oversized_auxv.extend_from_slice(&((MAX_SAVED_STRING_LEN as u32) + 1).to_le_bytes());

    let mut oversized_vmas = Vec::from(PROC_META_MAGIC);
    oversized_vmas.extend_from_slice(&1u32.to_le_bytes());
    oversized_vmas.extend_from_slice(&1u32.to_le_bytes());
    put_str(&mut oversized_vmas, "app");
    oversized_vmas.extend_from_slice(&0u32.to_le_bytes());
    oversized_vmas.push(0);
    oversized_vmas.extend_from_slice(&0u32.to_le_bytes()); // auxv = 0
    oversized_vmas.extend_from_slice(&131_073u32.to_le_bytes()); // vma_count > MAX_SAVED_VMA_ORIGINS

    let cases: &[(&str, &[u8])] = &[
        ("empty", &[]),
        ("truncated_magic", &valid[..5]),
        ("truncated_count", &valid[..11]),
        ("truncated_body", &valid[..valid.len() - 1]),
        ("wrong_magic", &wrong_magic),
        ("trailing_bytes", &trailing),
        ("oversized_entries", &oversized_entries),
        ("oversized_argc", &oversized_argc),
        ("oversized_auxv", &oversized_auxv),
        ("oversized_vmas", &oversized_vmas),
    ];

    for &(name, bytes) in cases {
        let res = ProcMetaSnapshot::decode(bytes);
        assert!(
            matches!(res, Err(SnapshotError::InvalidManifest(_))),
            "RVPM0002 case {name} should fail with InvalidManifest, got {res:?}"
        );
    }
}
