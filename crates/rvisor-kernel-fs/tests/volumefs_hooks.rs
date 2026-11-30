#![forbid(unsafe_code)]

//! Tests for VolumeFs kernel hooks:
//! - Issue #884: `FileOps::fsync` optional hook and `Vfs::fsync` custom `FileKind` dispatch.
//! - Issue #719: Optional fallible, lock-free `FsBacking` mutation hooks
//!   (`has_backing_mutations`, `create_entry_in_backing`, `remove_entry_in_backing`,
//!   `rename_entry_in_backing`, `setattr_in_backing`).

use core::sync::atomic::{AtomicU64, Ordering};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::FsContext;
use rvisor_kernel_core::{Host, HostError, HostRegion, RegionId, init_host};
use rvisor_kernel_fs::{
    BackingEntry, BackingSetattr, CreateInodeSpec, FdTable, FileKind, FileOpContext, FileOps,
    Filesystem, FilesystemConfig, FsBacking, MountFlags, OpenFlags, RENAME_EXCHANGE,
    RENAME_NOREPLACE, S_ALLPERMS, S_IFCHR, S_IFDIR, S_IFIFO, S_IFLNK, S_IFMT, S_IFREG, Stat, TmpFs,
    TmpFsConfig, UtimeSpec, Vfs,
};
use rvisor_kernel_table::{Handle, QuiescenceDomain, RegisteredThread, held_lock_count};
use rvisor_kernel_task::TaskTables;

// ---------------------------------------------------------------------------
// Minimal 100% safe Rule-H1 TestHost
// ---------------------------------------------------------------------------

#[repr(C, align(4096))]
#[derive(Clone)]
struct AlignedPage([u8; 4096]);

struct HookTestHost {
    next_id: AtomicU64,
    regions: Mutex<HashMap<RegionId, Box<[AlignedPage]>>>,
    start: Instant,
}

impl HookTestHost {
    fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            regions: Mutex::new(HashMap::new()),
            start: Instant::now(),
        }
    }
}

impl Host for HookTestHost {
    fn page_size(&self) -> usize {
        4096
    }

    fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError> {
        if len == 0 {
            return Err(HostError::InvalidArgument);
        }
        let pages = len.div_ceil(4096);
        let actual_len = pages * 4096;
        let backing = vec![AlignedPage([0u8; 4096]); pages].into_boxed_slice();
        let base = backing.as_ptr() as usize;
        let id = RegionId(self.next_id.fetch_add(1, Ordering::Relaxed));
        self.regions.lock().unwrap().insert(id, backing);
        Ok(HostRegion {
            id,
            base,
            len: actual_len,
        })
    }

    fn alloc_backing(&self, len: usize) -> Result<HostRegion, HostError> {
        self.alloc_region(len)
    }

    fn map_readonly_private(
        &self,
        _source_id: u64,
        _offset: u64,
        _len: usize,
    ) -> Result<HostRegion, HostError> {
        Err(HostError::Unsupported)
    }

    fn release_region(&self, region: RegionId) -> Result<(), HostError> {
        self.regions
            .lock()
            .unwrap()
            .remove(&region)
            .ok_or(HostError::NotFound)?;
        Ok(())
    }

    fn discard_pages(
        &self,
        _region: RegionId,
        _page_offset: usize,
        _page_count: usize,
    ) -> Result<(), HostError> {
        Ok(())
    }

    fn dirty_pages(
        &self,
        _region: RegionId,
        _page_offset: usize,
        _page_count: usize,
        _bitmap_out: &mut [u64],
    ) -> Result<usize, HostError> {
        Err(HostError::Unsupported)
    }

    fn fill_random(&self, buf: &mut [u8]) -> Result<(), HostError> {
        for (i, b) in buf.iter_mut().enumerate() {
            *b = ((i.wrapping_mul(31) ^ 0xA5) as u8) | 1;
        }
        Ok(())
    }

    fn monotonic_nanos(&self) -> u64 {
        self.start.elapsed().as_nanos() as u64
    }

    fn boottime_nanos(&self) -> u64 {
        self.monotonic_nanos()
    }

    fn realtime_nanos(&self) -> u64 {
        1_760_000_000_000_000_000u64.saturating_add(self.monotonic_nanos())
    }

    fn write_console(&self, _bytes: &[u8]) {}
}

fn ensure_host() {
    static HOST: OnceLock<HookTestHost> = OnceLock::new();
    let h = HOST.get_or_init(HookTestHost::new);
    let _ = init_host(h);
}

fn new_vfs_with_root_tmpfs() -> (Arc<Vfs>, RegisteredThread, Handle<FsContext>) {
    ensure_host();
    let q = QuiescenceDomain::new();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&q)).unwrap());
    let vfs = Vfs::with_tasks(tasks).unwrap();
    let thread = q.register();
    let root_tmpfs = TmpFs::new(
        Arc::clone(&q),
        &thread,
        TmpFsConfig::default(),
        Arc::clone(vfs.mem_store()),
    )
    .unwrap();
    vfs.mount_root(&thread, root_tmpfs.filesystem(), MountFlags::EMPTY)
        .unwrap();
    let fs_ctx = vfs.create_root_fs_context(&thread, 0o022).unwrap();
    (vfs, thread, fs_ctx)
}

// ---------------------------------------------------------------------------
// Issue #884: FileOps::fsync + Vfs::fsync tests
// ---------------------------------------------------------------------------

const CUSTOM_SYNC_KIND: FileKind = FileKind::from_raw(FileKind::CUSTOM_BASE + 5);
const CUSTOM_DEFAULT_KIND: FileKind = FileKind::from_raw(FileKind::CUSTOM_BASE + 6);
const CUSTOM_UNREGISTERED_KIND: FileKind = FileKind::from_raw(FileKind::CUSTOM_BASE + 7);

#[derive(Debug, Clone, PartialEq, Eq)]
struct FsyncCall {
    backend_id: u64,
    backend_aux: u64,
    datasync: bool,
    held_locks: usize,
}

struct RecordingSyncFileOps {
    calls: Mutex<Vec<FsyncCall>>,
    next_err: Mutex<Option<Errno>>,
}

impl RecordingSyncFileOps {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::new(Vec::new()),
            next_err: Mutex::new(None),
        })
    }

    fn set_error(&self, err: Option<Errno>) {
        *self.next_err.lock().unwrap() = err;
    }

    fn take_calls(&self) -> Vec<FsyncCall> {
        core::mem::take(&mut *self.calls.lock().unwrap())
    }
}

impl FileOps for RecordingSyncFileOps {
    fn read(&self, _ctx: &FileOpContext<'_>, _buf: &mut [u8]) -> Result<usize, Errno> {
        Ok(0)
    }

    fn write(&self, _ctx: &FileOpContext<'_>, data: &[u8]) -> Result<usize, Errno> {
        Ok(data.len())
    }

    fn fsync(&self, ctx: &FileOpContext<'_>, datasync: bool) -> Result<(), Errno> {
        assert_eq!(
            held_lock_count(),
            0,
            "FileOps::fsync must be invoked with zero locks held"
        );
        self.calls.lock().unwrap().push(FsyncCall {
            backend_id: ctx.backend_id,
            backend_aux: ctx.backend_aux,
            datasync,
            held_locks: held_lock_count(),
        });
        if let Some(err) = *self.next_err.lock().unwrap() {
            return Err(err);
        }
        Ok(())
    }

    fn stat(&self, ctx: &FileOpContext<'_>) -> Result<Stat, Errno> {
        let fs = ctx.fs.ok_or(Errno::EBADF)?;
        let meta = fs.read_inode_meta(ctx.inode)?;
        Ok(Stat {
            dev: fs.id().0,
            ino: meta.ino,
            mode: meta.mode,
            nlink: meta.nlink,
            uid: meta.uid,
            gid: meta.gid,
            rdev: meta.rdev,
            size: meta.size,
            blksize: 4096,
            blocks: meta.size.div_ceil(512),
            atime_ns: meta.atime_ns,
            mtime_ns: meta.mtime_ns,
            ctime_ns: meta.ctime_ns,
        })
    }
}

struct DefaultSyncFileOps;

impl FileOps for DefaultSyncFileOps {
    fn read(&self, _ctx: &FileOpContext<'_>, _buf: &mut [u8]) -> Result<usize, Errno> {
        Ok(0)
    }

    fn write(&self, _ctx: &FileOpContext<'_>, data: &[u8]) -> Result<usize, Errno> {
        Ok(data.len())
    }
}

#[test]
fn vfs_fsync_dispatches_custom_kind_and_preserves_builtin_semantics() {
    let (vfs, thread, fs_ctx) = new_vfs_with_root_tmpfs();
    let fd_table = FdTable::new(1024);

    let sync_ops = RecordingSyncFileOps::new();
    vfs.register_file_ops(CUSTOM_SYNC_KIND, sync_ops.clone());
    vfs.register_file_ops(CUSTOM_DEFAULT_KIND, Arc::new(DefaultSyncFileOps));

    // 1. Custom FileKind with FileOps::fsync implementation.
    let custom_fd = vfs
        .create_anon_fd(
            &thread,
            &fd_table,
            CUSTOM_SYNC_KIND,
            OpenFlags::RDWR,
            42,
            99,
        )
        .unwrap();
    vfs.fsync(&thread, &fd_table, custom_fd as i32, false)
        .unwrap();
    vfs.fsync(&thread, &fd_table, custom_fd as i32, true)
        .unwrap();
    assert_eq!(
        sync_ops.take_calls(),
        vec![
            FsyncCall {
                backend_id: 42,
                backend_aux: 99,
                datasync: false,
                held_locks: 0,
            },
            FsyncCall {
                backend_id: 42,
                backend_aux: 99,
                datasync: true,
                held_locks: 0,
            },
        ]
    );

    // 2. Custom errno propagation (EIO).
    sync_ops.set_error(Some(Errno::EIO));
    assert_eq!(
        vfs.fsync(&thread, &fd_table, custom_fd as i32, false),
        Err(Errno::EIO)
    );
    assert_eq!(
        vfs.fsync(&thread, &fd_table, custom_fd as i32, true),
        Err(Errno::EIO)
    );
    sync_ops.set_error(None);

    // 3. O_PATH custom fd rejected with EBADF (never invokes FileOps::fsync).
    let _ = sync_ops.take_calls();
    let opath_custom_fd = vfs
        .create_anon_fd(&thread, &fd_table, CUSTOM_SYNC_KIND, OpenFlags::PATH, 7, 8)
        .unwrap();
    assert_eq!(
        vfs.fsync(&thread, &fd_table, opath_custom_fd as i32, false),
        Err(Errno::EBADF)
    );
    assert!(sync_ops.take_calls().is_empty());

    // 4. Default FileOps::fsync returns EINVAL; unregistered custom kind returns EINVAL.
    let default_fd = vfs
        .create_anon_fd(
            &thread,
            &fd_table,
            CUSTOM_DEFAULT_KIND,
            OpenFlags::RDWR,
            1,
            0,
        )
        .unwrap();
    assert_eq!(
        vfs.fsync(&thread, &fd_table, default_fd as i32, false),
        Err(Errno::EINVAL)
    );
    let unreg_fd = vfs
        .create_anon_fd(
            &thread,
            &fd_table,
            CUSTOM_UNREGISTERED_KIND,
            OpenFlags::RDWR,
            1,
            0,
        )
        .unwrap();
    assert_eq!(
        vfs.fsync(&thread, &fd_table, unreg_fd as i32, true),
        Err(Errno::EINVAL)
    );

    // 5. Negative / invalid fd -> EBADF.
    assert_eq!(vfs.fsync(&thread, &fd_table, -1, false), Err(Errno::EBADF));
    assert_eq!(vfs.fsync(&thread, &fd_table, 999, true), Err(Errno::EBADF));

    // 6. Built-in REGULAR, DIRECTORY, MEMFD -> Ok(()); O_PATH regular -> EBADF.
    let reg_fd = vfs
        .open(
            &thread,
            fs_ctx,
            &fd_table,
            b"/reg.txt",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        )
        .unwrap();
    assert_eq!(vfs.fsync(&thread, &fd_table, reg_fd as i32, false), Ok(()));
    assert_eq!(vfs.fsync(&thread, &fd_table, reg_fd as i32, true), Ok(()));

    let dir_fd = vfs
        .open(
            &thread,
            fs_ctx,
            &fd_table,
            b"/",
            OpenFlags::RDONLY | OpenFlags::DIRECTORY,
            0,
        )
        .unwrap();
    assert_eq!(vfs.fsync(&thread, &fd_table, dir_fd as i32, false), Ok(()));
    assert_eq!(vfs.fsync(&thread, &fd_table, dir_fd as i32, true), Ok(()));

    let memfd = vfs
        .create_anon_fd(&thread, &fd_table, FileKind::MEMFD, OpenFlags::RDWR, 1, 0)
        .unwrap();
    assert_eq!(vfs.fsync(&thread, &fd_table, memfd as i32, false), Ok(()));
    assert_eq!(vfs.fsync(&thread, &fd_table, memfd as i32, true), Ok(()));

    let opath_reg = vfs
        .open(&thread, fs_ctx, &fd_table, b"/reg.txt", OpenFlags::PATH, 0)
        .unwrap();
    assert_eq!(
        vfs.fsync(&thread, &fd_table, opath_reg as i32, false),
        Err(Errno::EBADF)
    );

    // 7. Built-in non-syncable kinds: PIPE, UNIX_SOCKET, EVENTFD -> EINVAL.
    let (pipe_r, pipe_w) = vfs.create_pipe(&thread, &fd_table, 0).unwrap();
    assert_eq!(
        vfs.fsync(&thread, &fd_table, pipe_r as i32, false),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        vfs.fsync(&thread, &fd_table, pipe_w as i32, true),
        Err(Errno::EINVAL)
    );

    let sock_fd = vfs
        .create_anon_fd(
            &thread,
            &fd_table,
            FileKind::UNIX_SOCKET,
            OpenFlags::RDWR,
            1,
            0,
        )
        .unwrap();
    assert_eq!(
        vfs.fsync(&thread, &fd_table, sock_fd as i32, false),
        Err(Errno::EINVAL)
    );

    let efd = vfs.create_eventfd(&thread, &fd_table, 0, 0).unwrap();
    assert_eq!(
        vfs.fsync(&thread, &fd_table, efd as i32, false),
        Err(Errno::EINVAL)
    );
    assert_eq!(held_lock_count(), 0);
}

// ---------------------------------------------------------------------------
// Issue #719: Lock-free fallible FsBacking mutation hooks
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum BackingOp {
    Create {
        parent_ino: u64,
        name: Vec<u8>,
        mode: u32,
        rdev: u64,
        symlink_target: Option<Vec<u8>>,
        assigned_ino: u64,
    },
    Remove {
        parent_ino: u64,
        name: Vec<u8>,
        is_dir: bool,
    },
    Rename {
        old_parent_ino: u64,
        old_name: Vec<u8>,
        new_parent_ino: u64,
        new_name: Vec<u8>,
        flags: u32,
    },
    Setattr {
        ino: u64,
        attr: BackingSetattr,
    },
}

struct MockVolumeBacking {
    next_ino: AtomicU64,
    ops: Mutex<Vec<BackingOp>>,
    create_err: Mutex<Option<Errno>>,
    remove_err: Mutex<Option<Errno>>,
    rename_err: Mutex<Option<Errno>>,
    setattr_err: Mutex<Option<Errno>>,
    custom_file_kind: FileKind,
    custom_chr_kind: Option<FileKind>,
    supports_lookup_miss: bool,
    non_empty_remote_dirs: Mutex<Vec<u64>>,
}

impl MockVolumeBacking {
    fn new(custom_file_kind: FileKind) -> Arc<Self> {
        Arc::new(Self {
            next_ino: AtomicU64::new(5000),
            ops: Mutex::new(Vec::new()),
            create_err: Mutex::new(None),
            remove_err: Mutex::new(None),
            rename_err: Mutex::new(None),
            setattr_err: Mutex::new(None),
            custom_file_kind,
            custom_chr_kind: None,
            supports_lookup_miss: false,
            non_empty_remote_dirs: Mutex::new(Vec::new()),
        })
    }

    fn with_lookup_miss_and_chr(
        custom_file_kind: FileKind,
        custom_chr_kind: FileKind,
    ) -> Arc<Self> {
        Arc::new(Self {
            next_ino: AtomicU64::new(5000),
            ops: Mutex::new(Vec::new()),
            create_err: Mutex::new(None),
            remove_err: Mutex::new(None),
            rename_err: Mutex::new(None),
            setattr_err: Mutex::new(None),
            custom_file_kind,
            custom_chr_kind: Some(custom_chr_kind),
            supports_lookup_miss: true,
            non_empty_remote_dirs: Mutex::new(Vec::new()),
        })
    }

    fn take_ops(&self) -> Vec<BackingOp> {
        core::mem::take(&mut *self.ops.lock().unwrap())
    }
}

impl FsBacking for MockVolumeBacking {
    fn supports_lookup_miss(&self) -> bool {
        self.supports_lookup_miss
    }

    fn dir_has_live_backing_children(&self, dir_ino: u64) -> Result<bool, Errno> {
        Ok(self
            .non_empty_remote_dirs
            .lock()
            .unwrap()
            .contains(&dir_ino))
    }

    fn has_backing_mutations(&self) -> bool {
        true
    }

    fn create_entry_in_backing(
        &self,
        _thread: &RegisteredThread,
        parent_ino: u64,
        name: &[u8],
        spec: &CreateInodeSpec,
    ) -> Result<Option<BackingEntry>, Errno> {
        assert_eq!(
            held_lock_count(),
            0,
            "create_entry_in_backing must run with zero locks held"
        );
        if let Some(err) = *self.create_err.lock().unwrap() {
            return Err(err);
        }
        let ino = self.next_ino.fetch_add(1, Ordering::Relaxed);
        self.ops.lock().unwrap().push(BackingOp::Create {
            parent_ino,
            name: name.to_vec(),
            mode: spec.mode,
            rdev: spec.rdev,
            symlink_target: spec.symlink_target.clone(),
            assigned_ino: ino,
        });
        let is_reg = (spec.mode & S_IFMT) == S_IFREG;
        let is_dir = (spec.mode & S_IFMT) == S_IFDIR;
        let is_chr = (spec.mode & S_IFMT) == S_IFCHR;
        let file_kind = if is_reg {
            self.custom_file_kind
        } else if is_chr && let Some(chr_kind) = self.custom_chr_kind {
            chr_kind
        } else {
            spec.file_kind
        };
        Ok(Some(BackingEntry {
            ino,
            mode: spec.mode,
            uid: 1000,
            gid: 1000,
            nlink: if is_dir { 2 } else { 1 },
            size: spec.size,
            rdev: spec.rdev,
            file_kind,
            backend_id: ino,
            symlink_target: spec.symlink_target.clone(),
        }))
    }

    fn remove_entry_in_backing(
        &self,
        _thread: &RegisteredThread,
        parent_ino: u64,
        name: &[u8],
        is_dir: bool,
    ) -> Result<(), Errno> {
        assert_eq!(
            held_lock_count(),
            0,
            "remove_entry_in_backing must run with zero locks held"
        );
        if let Some(err) = *self.remove_err.lock().unwrap() {
            return Err(err);
        }
        self.ops.lock().unwrap().push(BackingOp::Remove {
            parent_ino,
            name: name.to_vec(),
            is_dir,
        });
        Ok(())
    }

    fn rename_entry_in_backing(
        &self,
        _thread: &RegisteredThread,
        old_parent_ino: u64,
        old_name: &[u8],
        new_parent_ino: u64,
        new_name: &[u8],
        flags: u32,
    ) -> Result<(), Errno> {
        assert_eq!(
            held_lock_count(),
            0,
            "rename_entry_in_backing must run with zero locks held"
        );
        if let Some(err) = *self.rename_err.lock().unwrap() {
            return Err(err);
        }
        self.ops.lock().unwrap().push(BackingOp::Rename {
            old_parent_ino,
            old_name: old_name.to_vec(),
            new_parent_ino,
            new_name: new_name.to_vec(),
            flags,
        });
        Ok(())
    }

    fn setattr_in_backing(
        &self,
        _thread: &RegisteredThread,
        ino: u64,
        attr: &BackingSetattr,
    ) -> Result<(), Errno> {
        assert_eq!(
            held_lock_count(),
            0,
            "setattr_in_backing must run with zero locks held"
        );
        if let Some(err) = *self.setattr_err.lock().unwrap() {
            return Err(err);
        }
        self.ops
            .lock()
            .unwrap()
            .push(BackingOp::Setattr { ino, attr: *attr });
        Ok(())
    }
}

fn mount_mock_volume(
    vfs: &Vfs,
    thread: &RegisteredThread,
    fs_ctx: Handle<FsContext>,
    backing: Arc<MockVolumeBacking>,
) {
    vfs.mkdir(thread, fs_ctx, b"/vol", 0o755).unwrap();
    let vol_fs = Filesystem::new(
        Arc::clone(vfs.quiescence()),
        thread,
        FilesystemConfig {
            fs_type: "volumefs",
            ..FilesystemConfig::default()
        },
        Some(backing),
    )
    .unwrap();
    assert!(vol_fs.has_backing_mutations());
    vfs.mount_at(thread, fs_ctx, b"/vol", vol_fs, MountFlags::EMPTY)
        .unwrap();
}

#[test]
fn backing_mutation_hooks_happy_path_end_to_end() {
    let (vfs, thread, fs_ctx) = new_vfs_with_root_tmpfs();
    let fd_table = FdTable::new(1024);

    let sync_ops = RecordingSyncFileOps::new();
    vfs.register_file_ops(CUSTOM_SYNC_KIND, sync_ops.clone());

    let backing = MockVolumeBacking::new(CUSTOM_SYNC_KIND);
    mount_mock_volume(&vfs, &thread, fs_ctx, backing.clone());

    // 1. open(O_CREAT) regular file -> backing assigns ino=5000, uid=1000, gid=1000, custom FileKind.
    let fd = vfs
        .open(
            &thread,
            fs_ctx,
            &fd_table,
            b"/vol/hello.txt",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        )
        .unwrap();
    let st = vfs.stat(&thread, fs_ctx, b"/vol/hello.txt").unwrap();
    assert_eq!(st.ino, 5000);
    assert_eq!(st.uid, 1000);
    assert_eq!(st.gid, 1000);
    assert_eq!(st.mode, S_IFREG | 0o644);
    assert_eq!(vfs.fstat(&thread, &fd_table, fd).unwrap().ino, 5000);

    // fsync on the created custom VolumeFs file dispatches to RecordingSyncFileOps::fsync!
    vfs.fsync(&thread, &fd_table, fd as i32, false).unwrap();
    vfs.fsync(&thread, &fd_table, fd as i32, true).unwrap();
    let sync_calls = sync_ops.take_calls();
    assert_eq!(sync_calls.len(), 2);
    assert_eq!(sync_calls[0].backend_id, 5000);
    assert!(!sync_calls[0].datasync);
    assert!(sync_calls[1].datasync);

    // 2. mkdir -> backing assigns ino=5001.
    vfs.mkdir(&thread, fs_ctx, b"/vol/sub", 0o750).unwrap();
    let sub_st = vfs.stat(&thread, fs_ctx, b"/vol/sub").unwrap();
    assert_eq!(sub_st.ino, 5001);
    assert_eq!(sub_st.mode, S_IFDIR | 0o750);

    // 3. symlink -> backing assigns ino=5002.
    vfs.symlink(&thread, fs_ctx, b"hello.txt", b"/vol/link")
        .unwrap();
    let link_st = vfs.lstat(&thread, fs_ctx, b"/vol/link").unwrap();
    assert_eq!(link_st.ino, 5002);
    assert_eq!(link_st.mode & S_IFMT, S_IFLNK);
    assert_eq!(
        vfs.readlink(&thread, fs_ctx, b"/vol/link").unwrap(),
        b"hello.txt"
    );

    // 4. mknod (FIFO) -> backing assigns ino=5003.
    vfs.mknod(&thread, fs_ctx, b"/vol/fifo", S_IFIFO | 0o600, 0)
        .unwrap();
    let fifo_st = vfs.stat(&thread, fs_ctx, b"/vol/fifo").unwrap();
    assert_eq!(fifo_st.ino, 5003);
    assert_eq!(fifo_st.mode & S_IFMT, S_IFIFO);

    // 5. chmod / fchmod / chown / fchown / utimens / futimens / truncate / ftruncate.
    let _ = backing.take_ops();
    vfs.chmod(&thread, fs_ctx, b"/vol/hello.txt", 0o600)
        .unwrap();
    assert_eq!(
        vfs.stat(&thread, fs_ctx, b"/vol/hello.txt").unwrap().mode & S_ALLPERMS,
        0o600
    );
    vfs.fchmod(&thread, &fd_table, fd, 0o640).unwrap();
    assert_eq!(
        vfs.fstat(&thread, &fd_table, fd).unwrap().mode & S_ALLPERMS,
        0o640
    );

    vfs.chown(
        &thread,
        fs_ctx,
        b"/vol/hello.txt",
        Some(2000),
        Some(2001),
        true,
    )
    .unwrap();
    let st = vfs.stat(&thread, fs_ctx, b"/vol/hello.txt").unwrap();
    assert_eq!((st.uid, st.gid), (2000, 2001));

    vfs.fchown(&thread, &fd_table, fd, Some(3000), None)
        .unwrap();
    assert_eq!(vfs.fstat(&thread, &fd_table, fd).unwrap().uid, 3000);

    vfs.utimens(
        &thread,
        fs_ctx,
        b"/vol/hello.txt",
        UtimeSpec::Set(111),
        UtimeSpec::Set(222),
        true,
    )
    .unwrap();
    let st = vfs.stat(&thread, fs_ctx, b"/vol/hello.txt").unwrap();
    assert_eq!((st.atime_ns, st.mtime_ns), (111, 222));

    vfs.futimens(&thread, &fd_table, fd, UtimeSpec::Omit, UtimeSpec::Set(333))
        .unwrap();
    assert_eq!(vfs.fstat(&thread, &fd_table, fd).unwrap().mtime_ns, 333);

    // truncate & ftruncate on custom FileKind!
    vfs.truncate(&thread, fs_ctx, b"/vol/hello.txt", 4096)
        .unwrap();
    assert_eq!(
        vfs.stat(&thread, fs_ctx, b"/vol/hello.txt").unwrap().size,
        4096
    );
    vfs.ftruncate(&thread, &fd_table, fd, 1024).unwrap();
    assert_eq!(vfs.fstat(&thread, &fd_table, fd).unwrap().size, 1024);

    // open(O_TRUNC) also calls setattr_in_backing(size: Some(0)) and updates size.
    let trunc_fd = vfs
        .open(
            &thread,
            fs_ctx,
            &fd_table,
            b"/vol/hello.txt",
            OpenFlags::WRONLY | OpenFlags::TRUNC,
            0,
        )
        .unwrap();
    assert_eq!(
        vfs.stat(&thread, fs_ctx, b"/vol/hello.txt").unwrap().size,
        0
    );
    vfs.close(&thread, &fd_table, trunc_fd).unwrap();

    let setattr_ops = backing.take_ops();
    assert_eq!(setattr_ops.len(), 9);
    assert_eq!(
        setattr_ops[0],
        BackingOp::Setattr {
            ino: 5000,
            attr: BackingSetattr {
                mode: Some(S_IFREG | 0o600),
                ..BackingSetattr::default()
            }
        }
    );
    assert_eq!(
        setattr_ops[6],
        BackingOp::Setattr {
            ino: 5000,
            attr: BackingSetattr {
                size: Some(4096),
                ..BackingSetattr::default()
            }
        }
    );
    assert_eq!(
        setattr_ops[8],
        BackingOp::Setattr {
            ino: 5000,
            attr: BackingSetattr {
                size: Some(0),
                ..BackingSetattr::default()
            }
        }
    );

    // 6. rename across directories.
    vfs.rename(
        &thread,
        fs_ctx,
        b"/vol/hello.txt",
        b"/vol/sub/moved.txt",
        RENAME_NOREPLACE,
    )
    .unwrap();
    assert_eq!(
        vfs.stat(&thread, fs_ctx, b"/vol/hello.txt").unwrap_err(),
        Errno::ENOENT
    );
    assert_eq!(
        vfs.stat(&thread, fs_ctx, b"/vol/sub/moved.txt")
            .unwrap()
            .ino,
        5000
    );
    assert_eq!(
        backing.take_ops(),
        vec![BackingOp::Rename {
            old_parent_ino: 1,
            old_name: b"hello.txt".to_vec(),
            new_parent_ino: 5001,
            new_name: b"moved.txt".to_vec(),
            flags: RENAME_NOREPLACE,
        }]
    );

    // 7. unlink & rmdir.
    vfs.close(&thread, &fd_table, fd).unwrap();
    vfs.unlink(&thread, fs_ctx, b"/vol/sub/moved.txt").unwrap();
    vfs.rmdir(&thread, fs_ctx, b"/vol/sub").unwrap();
    assert_eq!(
        vfs.stat(&thread, fs_ctx, b"/vol/sub").unwrap_err(),
        Errno::ENOENT
    );
    assert_eq!(
        backing.take_ops(),
        vec![
            BackingOp::Remove {
                parent_ino: 5001,
                name: b"moved.txt".to_vec(),
                is_dir: false,
            },
            BackingOp::Remove {
                parent_ino: 1,
                name: b"sub".to_vec(),
                is_dir: true,
            },
        ]
    );
    assert_eq!(held_lock_count(), 0);
}

#[test]
fn backing_mutation_hooks_errors_leave_local_cache_clean() {
    let (vfs, thread, fs_ctx) = new_vfs_with_root_tmpfs();
    let fd_table = FdTable::new(1024);

    let sync_ops = RecordingSyncFileOps::new();
    vfs.register_file_ops(CUSTOM_SYNC_KIND, sync_ops);

    let backing = MockVolumeBacking::new(CUSTOM_SYNC_KIND);
    mount_mock_volume(&vfs, &thread, fs_ctx, backing.clone());

    // Seed one file and one empty directory.
    let fd = vfs
        .open(
            &thread,
            fs_ctx,
            &fd_table,
            b"/vol/keep.txt",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        )
        .unwrap();
    vfs.truncate(&thread, fs_ctx, b"/vol/keep.txt", 512)
        .unwrap();
    vfs.mkdir(&thread, fs_ctx, b"/vol/keepdir", 0o755).unwrap();

    // 1. create_entry_in_backing fails with ENOSPC / EACCES / EIO -> no dirty dentry.
    *backing.create_err.lock().unwrap() = Some(Errno::ENOSPC);
    assert_eq!(
        vfs.open(
            &thread,
            fs_ctx,
            &fd_table,
            b"/vol/nospace.txt",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        ),
        Err(Errno::ENOSPC)
    );
    assert_eq!(
        vfs.stat(&thread, fs_ctx, b"/vol/nospace.txt").unwrap_err(),
        Errno::ENOENT
    );

    *backing.create_err.lock().unwrap() = Some(Errno::EACCES);
    assert_eq!(
        vfs.mkdir(&thread, fs_ctx, b"/vol/denied_dir", 0o755),
        Err(Errno::EACCES)
    );
    assert_eq!(
        vfs.stat(&thread, fs_ctx, b"/vol/denied_dir").unwrap_err(),
        Errno::ENOENT
    );

    *backing.create_err.lock().unwrap() = Some(Errno::EIO);
    assert_eq!(
        vfs.symlink(&thread, fs_ctx, b"keep.txt", b"/vol/bad_link"),
        Err(Errno::EIO)
    );
    assert_eq!(
        vfs.lstat(&thread, fs_ctx, b"/vol/bad_link").unwrap_err(),
        Errno::ENOENT
    );
    *backing.create_err.lock().unwrap() = None;

    // 2. remove_entry_in_backing fails with EIO / ENOTEMPTY -> entry still present in local cache!
    *backing.remove_err.lock().unwrap() = Some(Errno::EIO);
    assert_eq!(
        vfs.unlink(&thread, fs_ctx, b"/vol/keep.txt"),
        Err(Errno::EIO)
    );
    assert_eq!(
        vfs.stat(&thread, fs_ctx, b"/vol/keep.txt").unwrap().ino,
        5000
    );

    *backing.remove_err.lock().unwrap() = Some(Errno::ENOTEMPTY);
    assert_eq!(
        vfs.rmdir(&thread, fs_ctx, b"/vol/keepdir"),
        Err(Errno::ENOTEMPTY)
    );
    assert_eq!(
        vfs.stat(&thread, fs_ctx, b"/vol/keepdir").unwrap().ino,
        5001
    );
    *backing.remove_err.lock().unwrap() = None;

    // 3. rename_entry_in_backing fails with EACCES -> old entry intact, new entry absent!
    *backing.rename_err.lock().unwrap() = Some(Errno::EACCES);
    assert_eq!(
        vfs.rename(&thread, fs_ctx, b"/vol/keep.txt", b"/vol/renamed.txt", 0),
        Err(Errno::EACCES)
    );
    assert_eq!(
        vfs.stat(&thread, fs_ctx, b"/vol/keep.txt").unwrap().ino,
        5000
    );
    assert_eq!(
        vfs.stat(&thread, fs_ctx, b"/vol/renamed.txt").unwrap_err(),
        Errno::ENOENT
    );
    *backing.rename_err.lock().unwrap() = None;

    // 4. setattr_in_backing fails with EIO -> mode, uid, gid, timestamps, and size untouched!
    let before = vfs.stat(&thread, fs_ctx, b"/vol/keep.txt").unwrap();
    *backing.setattr_err.lock().unwrap() = Some(Errno::EIO);

    assert_eq!(
        vfs.chmod(&thread, fs_ctx, b"/vol/keep.txt", 0o777),
        Err(Errno::EIO)
    );
    assert_eq!(vfs.fchmod(&thread, &fd_table, fd, 0o777), Err(Errno::EIO));
    assert_eq!(
        vfs.chown(&thread, fs_ctx, b"/vol/keep.txt", Some(99), Some(99), true),
        Err(Errno::EIO)
    );
    assert_eq!(
        vfs.fchown(&thread, &fd_table, fd, Some(99), Some(99)),
        Err(Errno::EIO)
    );
    assert_eq!(
        vfs.utimens(
            &thread,
            fs_ctx,
            b"/vol/keep.txt",
            UtimeSpec::Set(12345),
            UtimeSpec::Set(67890),
            true
        ),
        Err(Errno::EIO)
    );
    assert_eq!(
        vfs.futimens(
            &thread,
            &fd_table,
            fd,
            UtimeSpec::Set(12345),
            UtimeSpec::Set(67890)
        ),
        Err(Errno::EIO)
    );
    assert_eq!(
        vfs.truncate(&thread, fs_ctx, b"/vol/keep.txt", 0),
        Err(Errno::EIO)
    );
    assert_eq!(vfs.ftruncate(&thread, &fd_table, fd, 0), Err(Errno::EIO));
    assert_eq!(
        vfs.open(
            &thread,
            fs_ctx,
            &fd_table,
            b"/vol/keep.txt",
            OpenFlags::WRONLY | OpenFlags::TRUNC,
            0
        ),
        Err(Errno::EIO)
    );

    let after = vfs.stat(&thread, fs_ctx, b"/vol/keep.txt").unwrap();
    assert_eq!(after.mode, before.mode);
    assert_eq!(after.uid, before.uid);
    assert_eq!(after.gid, before.gid);
    assert_eq!(after.size, before.size);
    assert_eq!(after.atime_ns, before.atime_ns);
    assert_eq!(after.mtime_ns, before.mtime_ns);
    assert_eq!(after.ctime_ns, before.ctime_ns);

    vfs.close(&thread, &fd_table, fd).unwrap();
    assert_eq!(held_lock_count(), 0);
}

#[test]
fn rename_preconditions_and_noop_skip_backing_mutation() {
    let (vfs, thread, fs_ctx) = new_vfs_with_root_tmpfs();
    let fd_table = FdTable::new(1024);

    let sync_ops = RecordingSyncFileOps::new();
    vfs.register_file_ops(CUSTOM_SYNC_KIND, sync_ops);

    let backing = MockVolumeBacking::with_lookup_miss_and_chr(CUSTOM_SYNC_KIND, CUSTOM_SYNC_KIND);
    mount_mock_volume(&vfs, &thread, fs_ctx, backing.clone());

    // Create regular files, directories, and a nested mountpoint inside /vol.
    vfs.mknod(&thread, fs_ctx, b"/vol/a.txt", S_IFREG | 0o644, 0)
        .unwrap();
    vfs.mknod(&thread, fs_ctx, b"/vol/b.txt", S_IFREG | 0o644, 0)
        .unwrap();
    vfs.mkdir(&thread, fs_ctx, b"/vol/mp", 0o755).unwrap();
    vfs.mkdir(&thread, fs_ctx, b"/vol/remotedir", 0o755)
        .unwrap();
    let remote_dir_ino = vfs.stat(&thread, fs_ctx, b"/vol/remotedir").unwrap().ino;
    backing
        .non_empty_remote_dirs
        .lock()
        .unwrap()
        .push(remote_dir_ino);

    // Mount a tmpfs onto /vol/mp so /vol/mp has mount_refcount > 0.
    let sub_tmpfs = TmpFs::new(
        Arc::clone(vfs.quiescence()),
        &thread,
        TmpFsConfig::default(),
        Arc::clone(vfs.mem_store()),
    )
    .unwrap();
    vfs.mount_at(
        &thread,
        fs_ctx,
        b"/vol/mp",
        sub_tmpfs.filesystem(),
        MountFlags::EMPTY,
    )
    .unwrap();

    // Clear setup ops before running precondition tests.
    let _ = backing.take_ops();

    // 1. Trailing slash on a regular file -> ENOTDIR, no backing rename RPC.
    assert_eq!(
        vfs.rename(&thread, fs_ctx, b"/vol/a.txt/", b"/vol/c.txt", 0),
        Err(Errno::ENOTDIR)
    );
    assert_eq!(
        vfs.rename(&thread, fs_ctx, b"/vol/a.txt", b"/vol/c.txt/", 0),
        Err(Errno::ENOTDIR)
    );
    assert!(backing.take_ops().is_empty());

    // 2. Rename on a mountpoint -> EBUSY, no backing rename RPC.
    assert_eq!(
        vfs.rename(&thread, fs_ctx, b"/vol/mp", b"/vol/mp2", 0),
        Err(Errno::EBUSY)
    );
    assert!(backing.take_ops().is_empty());

    // 3. RENAME_NOREPLACE when target exists -> EEXIST, no backing rename RPC.
    assert_eq!(
        vfs.rename(
            &thread,
            fs_ctx,
            b"/vol/a.txt",
            b"/vol/b.txt",
            RENAME_NOREPLACE
        ),
        Err(Errno::EEXIST)
    );
    assert!(backing.take_ops().is_empty());

    // 4. RENAME_EXCHANGE on lookup-miss FS -> EINVAL, no backing rename RPC.
    assert_eq!(
        vfs.rename(
            &thread,
            fs_ctx,
            b"/vol/a.txt",
            b"/vol/missing.txt",
            RENAME_EXCHANGE
        ),
        Err(Errno::EINVAL)
    );
    assert!(backing.take_ops().is_empty());

    // 4b. RENAME_EXCHANGE with missing target on non-lookup-miss backing FS -> ENOENT, no backing rename RPC.
    let backing_no_miss = MockVolumeBacking::new(CUSTOM_SYNC_KIND);
    vfs.mkdir(&thread, fs_ctx, b"/vol2", 0o755).unwrap();
    let vol2_fs = Filesystem::new(
        Arc::clone(vfs.quiescence()),
        &thread,
        FilesystemConfig {
            fs_type: "volumefs",
            ..FilesystemConfig::default()
        },
        Some(backing_no_miss.clone()),
    )
    .unwrap();
    vfs.mount_at(&thread, fs_ctx, b"/vol2", vol2_fs, MountFlags::EMPTY)
        .unwrap();
    vfs.mknod(&thread, fs_ctx, b"/vol2/x.txt", S_IFREG | 0o644, 0)
        .unwrap();
    let _ = backing_no_miss.take_ops();
    assert_eq!(
        vfs.rename(
            &thread,
            fs_ctx,
            b"/vol2/x.txt",
            b"/vol2/missing.txt",
            RENAME_EXCHANGE
        ),
        Err(Errno::ENOENT)
    );
    assert!(backing_no_miss.take_ops().is_empty());

    // 5. POSIX self-rename no-op -> Ok(()), no backing rename RPC.
    assert_eq!(
        vfs.rename(&thread, fs_ctx, b"/vol/a.txt", b"/vol/a.txt", 0),
        Ok(())
    );
    assert!(backing.take_ops().is_empty());

    // 6. rmdir on a remote non-empty directory -> ENOTEMPTY, no backing remove RPC.
    assert_eq!(
        vfs.rmdir(&thread, fs_ctx, b"/vol/remotedir"),
        Err(Errno::ENOTEMPTY)
    );
    assert!(backing.take_ops().is_empty());

    // 7. ftruncate on non-regular files (FIFO and custom S_IFCHR) -> EINVAL, no setattr RPC.
    vfs.mknod(&thread, fs_ctx, b"/vol/fifo", S_IFIFO | 0o666, 0)
        .unwrap();
    vfs.mknod(&thread, fs_ctx, b"/vol/chrdev", S_IFCHR | 0o666, 0)
        .unwrap();
    let fifo_fd = vfs
        .open(
            &thread,
            fs_ctx,
            &fd_table,
            b"/vol/fifo",
            OpenFlags::RDWR | OpenFlags::NONBLOCK,
            0,
        )
        .unwrap();
    let chr_fd = vfs
        .open(
            &thread,
            fs_ctx,
            &fd_table,
            b"/vol/chrdev",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    let _ = backing.take_ops();

    assert_eq!(
        vfs.ftruncate(&thread, &fd_table, fifo_fd, 0),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        vfs.ftruncate(&thread, &fd_table, chr_fd, 0),
        Err(Errno::EINVAL)
    );
    assert!(backing.take_ops().is_empty());

    vfs.close(&thread, &fd_table, fifo_fd).unwrap();
    vfs.close(&thread, &fd_table, chr_fd).unwrap();
    assert_eq!(held_lock_count(), 0);
}
