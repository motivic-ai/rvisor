#![forbid(unsafe_code)]

//! Custom char-device `FileOps` hooks, guest-memory `ioctl`, `O_PATH`, STW offline bracket,
//! and `mmap` hook integration tests.

mod ipc_devfs_common;

use core::sync::atomic::{AtomicUsize, Ordering};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::{CacheMode, Host, HostError, HostRegion, RegionId, enter_scoped_host};
use rvisor_kernel_fs::{
    CallerFile, CreateInodeSpec, DeviceMapping, FileKind, FileOpContext, FileOps, GuestMemoryIo,
    IoctlFileContext, MAX_FILE_KINDS, MmapRequest, OpenFlags, PollEvents, TIOCGPTN, TIOCSPTLCK,
    makedev,
};
use rvisor_kernel_table::{RegisteredThread, held_lock_count};
use rvisor_kernel_task::StopTheWorldCoordinator;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use ipc_devfs_common::{TestEnv, test_host};

/// Custom char-device kind used by the per-open hook / guest-memory ioctl seam tests.
#[derive(Default)]
struct SeamDevOps {
    opens: AtomicUsize,
    flushes: Mutex<Vec<(u64, u64)>>,
    releases: Mutex<Vec<(u64, u64)>>,
    aborts: Mutex<Vec<(u64, u64)>>,
    /// What `SEAM_PIN_IOCTL` got from `pin_fd`.
    pinned: Mutex<Vec<Result<CallerFile, Errno>>>,
    /// Held by a test to keep `SEAM_PIN_IOCTL` inside the call after it pinned.
    mid_call: Mutex<()>,
}

const SEAM_KIND: FileKind = FileKind(FileKind::CUSTOM_BASE + 7);
const SEAM_NODE_OK: u64 = 5;
const SEAM_NODE_DENIED: u64 = 6;
const SEAM_IOCTL: u64 = 0xC008_4601;
/// Pins the descriptor whose number is the `u32` at `arg`.
const SEAM_PIN_IOCTL: u64 = 0xC004_4602;

impl FileOps for SeamDevOps {
    fn read(&self, _ctx: &FileOpContext<'_>, _buf: &mut [u8]) -> Result<usize, Errno> {
        Err(Errno::EINVAL)
    }

    fn write(&self, _ctx: &FileOpContext<'_>, _data: &[u8]) -> Result<usize, Errno> {
        Err(Errno::EINVAL)
    }

    fn on_open(
        &self,
        _thread: &RegisteredThread,
        inode_backend_id: u64,
        _flags: OpenFlags,
    ) -> Result<(u64, u64), Errno> {
        if inode_backend_id == SEAM_NODE_DENIED {
            return Err(Errno::ENXIO);
        }
        let n = self.opens.fetch_add(1, Ordering::AcqRel) as u64;
        Ok((100 + n, inode_backend_id))
    }

    fn ioctl_with_memory(
        &self,
        ctx: &IoctlFileContext<'_>,
        cmd: u64,
        arg: u64,
        mem: &dyn GuestMemoryIo,
    ) -> Result<u64, Errno> {
        if cmd == SEAM_PIN_IOCTL {
            let mut fd = [0u8; 4];
            mem.copy_in(arg, &mut fd)?;
            let file = mem.pin_fd(u32::from_le_bytes(fd));
            self.pinned.lock().unwrap().push(file);
            drop(self.mid_call.lock().unwrap());
            return file.map(|_| 0);
        }
        if cmd != SEAM_IOCTL {
            return Err(Errno::ENOTTY);
        }
        let mut word = [0u8; 8];
        mem.copy_in(arg, &mut word)?;
        let out = u64::from_le_bytes(word) ^ ctx.backend_id;
        mem.copy_out(arg, &out.to_le_bytes())?;
        Ok(ctx.backend_aux)
    }

    fn abort_open(&self, _thread: &RegisteredThread, backend_id: u64, backend_aux: u64) {
        self.aborts.lock().unwrap().push((backend_id, backend_aux));
    }

    fn flush(&self, ctx: &FileOpContext<'_>) -> Result<(), Errno> {
        self.flushes
            .lock()
            .unwrap()
            .push((ctx.backend_id, ctx.backend_aux));
        Ok(())
    }

    fn release(&self, ctx: &FileOpContext<'_>) {
        self.releases
            .lock()
            .unwrap()
            .push((ctx.backend_id, ctx.backend_aux));
    }
}

/// Thread-scoped host that fails every region allocation, so the first
/// `FileDescription` row (lazily backed) cannot be allocated.
struct NoAllocHost;

impl Host for NoAllocHost {
    fn page_size(&self) -> usize {
        test_host().page_size()
    }

    fn alloc_region(&self, _len: usize) -> Result<HostRegion, HostError> {
        Err(HostError::OutOfMemory)
    }

    fn alloc_backing(&self, _len: usize) -> Result<HostRegion, HostError> {
        Err(HostError::OutOfMemory)
    }

    fn map_readonly_private(
        &self,
        source_id: u64,
        offset: u64,
        len: usize,
    ) -> Result<HostRegion, HostError> {
        test_host().map_readonly_private(source_id, offset, len)
    }

    fn release_region(&self, region: RegionId) -> Result<(), HostError> {
        test_host().release_region(region)
    }

    fn discard_pages(
        &self,
        region: RegionId,
        page_offset: usize,
        page_count: usize,
    ) -> Result<(), HostError> {
        test_host().discard_pages(region, page_offset, page_count)
    }

    fn dirty_pages(
        &self,
        region: RegionId,
        page_offset: usize,
        page_count: usize,
        bitmap_out: &mut [u64],
    ) -> Result<usize, HostError> {
        test_host().dirty_pages(region, page_offset, page_count, bitmap_out)
    }

    fn fill_random(&self, buf: &mut [u8]) -> Result<(), HostError> {
        test_host().fill_random(buf)
    }

    fn monotonic_nanos(&self) -> u64 {
        test_host().monotonic_nanos()
    }

    fn boottime_nanos(&self) -> u64 {
        test_host().boottime_nanos()
    }

    fn realtime_nanos(&self) -> u64 {
        test_host().realtime_nanos()
    }

    fn write_console(&self, bytes: &[u8]) {
        test_host().write_console(bytes)
    }
}

struct FlatGuestMemory {
    base: u64,
    bytes: Mutex<Vec<u8>>,
}

impl GuestMemoryIo for FlatGuestMemory {
    fn copy_in(&self, addr: u64, dst: &mut [u8]) -> Result<(), Errno> {
        let off = addr.checked_sub(self.base).ok_or(Errno::EFAULT)? as usize;
        let bytes = self.bytes.lock().unwrap();
        let src = bytes.get(off..off + dst.len()).ok_or(Errno::EFAULT)?;
        dst.copy_from_slice(src);
        Ok(())
    }

    fn copy_out(&self, addr: u64, src: &[u8]) -> Result<(), Errno> {
        let off = addr.checked_sub(self.base).ok_or(Errno::EFAULT)? as usize;
        let mut bytes = self.bytes.lock().unwrap();
        let dst = bytes.get_mut(off..off + src.len()).ok_or(Errno::EFAULT)?;
        dst.copy_from_slice(src);
        Ok(())
    }
}

#[test]
fn devfs_custom_char_dev_open_hook_guest_memory_ioctl_and_release() {
    let mut env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/dev", 0o755)
        .unwrap();
    let (devfs, _devpts) = env
        .vfs
        .mount_devfs(&env.thread, env.fs_ctx, b"/dev")
        .unwrap();
    let ops = Arc::new(SeamDevOps::default());
    env.vfs
        .register_file_ops(SEAM_KIND, Arc::clone(&ops) as Arc<dyn FileOps>);
    let fs = devfs.filesystem();
    for (name, tag) in [
        (&b"seam"[..], SEAM_NODE_OK),
        (b"seam-denied", SEAM_NODE_DENIED),
    ] {
        let spec = CreateInodeSpec::char_dev(0o666, makedev(240, tag as u32), SEAM_KIND, tag);
        fs.create_entry(&env.thread, fs.root_dentry(), name, &spec, false)
            .unwrap();
    }

    let mem = FlatGuestMemory {
        base: 0x1000,
        bytes: Mutex::new(vec![0u8; 64]),
    };

    // A file description that cannot be allocated undoes the hook's open.
    {
        static NO_ALLOC: NoAllocHost = NoAllocHost;
        let _scoped = enter_scoped_host(&NO_ALLOC);
        assert!(
            env.vfs
                .open(
                    &env.thread,
                    env.fs_ctx,
                    &env.fds,
                    b"/dev/seam",
                    OpenFlags::RDWR,
                    0
                )
                .is_err()
        );
    }
    assert_eq!(*ops.aborts.lock().unwrap(), vec![(100, SEAM_NODE_OK)]);
    assert!(ops.releases.lock().unwrap().is_empty());

    // Each open gets its own per-open backend id; the inode tag lands in backend_aux.
    let fd_a = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/seam",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    let fd_b = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/seam",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    assert_eq!(ops.opens.load(Ordering::Acquire), 3);

    mem.copy_out(0x1008, &0xF0u64.to_le_bytes()).unwrap();
    let ret = env
        .vfs
        .ioctl_with_memory(&mut env.thread, &env.fds, fd_b, SEAM_IOCTL, 0x1008, &mem)
        .unwrap();
    assert_eq!(ret, SEAM_NODE_OK);
    let mut word = [0u8; 8];
    mem.copy_in(0x1008, &mut word).unwrap();
    assert_eq!(u64::from_le_bytes(word), 0xF0 ^ 102);
    assert_eq!(
        env.vfs
            .ioctl_with_memory(&mut env.thread, &env.fds, fd_b, SEAM_IOCTL, 0x9000, &mem),
        Err(Errno::EFAULT)
    );

    // Hook errors fail the open; O_PATH opens never reach the hook and cannot ioctl.
    assert_eq!(
        env.vfs.open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/seam-denied",
            OpenFlags::RDWR,
            0,
        ),
        Err(Errno::ENXIO)
    );
    let path_fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/seam",
            OpenFlags::PATH,
            0,
        )
        .unwrap();
    assert_eq!(ops.opens.load(Ordering::Acquire), 3);
    assert_eq!(
        env.vfs
            .ioctl_with_memory(&mut env.thread, &env.fds, path_fd, SEAM_IOCTL, 0x1008, &mem),
        Err(Errno::EBADF)
    );

    // Built-in kinds keep their scalar `ioctl` behaviour through the memory-aware path.
    let null_fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/null",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    assert_eq!(
        env.vfs
            .ioctl_with_memory(&mut env.thread, &env.fds, null_fd, SEAM_IOCTL, 0x1008, &mem),
        Err(Errno::ENOTTY)
    );

    for fd in [fd_a, fd_b, null_fd, path_fd] {
        env.vfs.close(&env.thread, &env.fds, fd).unwrap();
    }
    let mut released = ops.releases.lock().unwrap().clone();
    released.sort_unstable();
    assert_eq!(released, vec![(101, SEAM_NODE_OK), (102, SEAM_NODE_OK)]);
    let mut flushed = ops.flushes.lock().unwrap().clone();
    flushed.sort_unstable();
    assert_eq!(flushed, vec![(101, SEAM_NODE_OK), (102, SEAM_NODE_OK)]);
}

#[test]
fn devfs_custom_char_dev_ioctl_pins_caller_descriptors_until_it_returns() {
    let mut env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/dev", 0o755)
        .unwrap();
    let (devfs, _devpts) = env
        .vfs
        .mount_devfs(&env.thread, env.fs_ctx, b"/dev")
        .unwrap();
    let ops = Arc::new(SeamDevOps::default());
    env.vfs
        .register_file_ops(SEAM_KIND, Arc::clone(&ops) as Arc<dyn FileOps>);
    let fs = devfs.filesystem();
    let spec = CreateInodeSpec::char_dev(0o666, makedev(240, 5), SEAM_KIND, SEAM_NODE_OK);
    fs.create_entry(&env.thread, fs.root_dentry(), b"seam", &spec, false)
        .unwrap();
    let mem = FlatGuestMemory {
        base: 0x1000,
        bytes: Mutex::new(vec![0u8; 16]),
    };

    let dev = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/seam",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    let other = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/seam",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    let path_fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/seam",
            OpenFlags::PATH,
            0,
        )
        .unwrap();
    let null_fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/null",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    // Descriptor numbers are not open order: `other` is reached through a dup.
    let other_dup = env.vfs.dup(&env.thread, &env.fds, other).unwrap();
    env.vfs.close(&env.thread, &env.fds, other).unwrap();

    let seam = |backend_id, flags| CallerFile {
        kind: SEAM_KIND,
        flags,
        backend_id,
        backend_aux: SEAM_NODE_OK,
    };
    let mut pin = |on: u32, named: u32| {
        mem.copy_out(0x1000, &named.to_le_bytes()).unwrap();
        let ret =
            env.vfs
                .ioctl_with_memory(&mut env.thread, &env.fds, on, SEAM_PIN_IOCTL, 0x1000, &mem);
        (ret, ops.pinned.lock().unwrap().pop().unwrap())
    };
    assert_eq!(pin(dev, other_dup), (Ok(0), Ok(seam(101, OpenFlags::RDWR))));
    assert_eq!(pin(dev, dev), (Ok(0), Ok(seam(100, OpenFlags::RDWR))));
    // An `O_PATH` descriptor never went through `on_open`: `pin_fd` refuses it, as `fget`.
    assert_eq!(pin(dev, path_fd), (Err(Errno::EBADF), Err(Errno::EBADF)));
    assert_eq!(pin(dev, null_fd).1.unwrap().kind, FileKind::CHAR_DEV);
    for closed in [other, 9999] {
        assert_eq!(pin(dev, closed), (Err(Errno::EBADF), Err(Errno::EBADF)));
    }
    assert!(ops.releases.lock().unwrap().is_empty());

    // Closing the named descriptor while the ioctl runs does not release its file;
    // the release comes when the ioctl returns.
    let held = ops.mid_call.lock().unwrap();
    mem.copy_out(0x1000, &other_dup.to_le_bytes()).unwrap();
    thread::scope(|s| {
        let call = s.spawn(|| {
            let mut thread = env.domain.register();
            env.vfs
                .ioctl_with_memory(&mut thread, &env.fds, dev, SEAM_PIN_IOCTL, 0x1000, &mem)
        });
        let deadline = Instant::now() + Duration::from_secs(30);
        while ops.pinned.lock().unwrap().is_empty() {
            assert!(Instant::now() < deadline, "ioctl never reached pin_fd");
            thread::sleep(Duration::from_millis(1));
        }
        env.vfs.close(&env.thread, &env.fds, other_dup).unwrap();
        assert!(ops.releases.lock().unwrap().is_empty());
        drop(held);
        assert_eq!(call.join().unwrap(), Ok(0));
    });
    assert_eq!(*ops.releases.lock().unwrap(), vec![(101, SEAM_NODE_OK)]);

    for fd in [dev, path_fd, null_fd] {
        env.vfs.close(&env.thread, &env.fds, fd).unwrap();
    }
}

#[test]
fn o_path_close_skips_flush_and_release_for_custom_chardev_and_devpts() {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/dev", 0o755)
        .unwrap();
    let (devfs, _devpts) = env
        .vfs
        .mount_devfs(&env.thread, env.fs_ctx, b"/dev")
        .unwrap();

    // Part A: custom character device never sees `on_open`, `flush`, or `release` for `O_PATH`.
    let ops = Arc::new(SeamDevOps::default());
    env.vfs
        .register_file_ops(SEAM_KIND, Arc::clone(&ops) as Arc<dyn FileOps>);
    let fs = devfs.filesystem();
    let spec = CreateInodeSpec::char_dev(0o666, makedev(240, 5), SEAM_KIND, SEAM_NODE_OK);
    fs.create_entry(&env.thread, fs.root_dentry(), b"seam", &spec, false)
        .unwrap();

    let path_fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/seam",
            OpenFlags::PATH,
            0,
        )
        .unwrap();
    env.vfs.close(&env.thread, &env.fds, path_fd).unwrap();
    assert_eq!(ops.opens.load(Ordering::Acquire), 0);
    assert!(ops.flushes.lock().unwrap().is_empty());
    assert!(ops.releases.lock().unwrap().is_empty());

    // Part B: `/dev/pts/N` opened & closed with `O_PATH` must NOT make master report `POLLHUP`.
    let master_fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/ptmx",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    env.vfs
        .ioctl(&env.thread, &env.fds, master_fd, TIOCSPTLCK, 0)
        .unwrap();
    let pty_idx = env
        .vfs
        .ioctl(&env.thread, &env.fds, master_fd, TIOCGPTN, 0)
        .unwrap();
    let slave_path = format!("/dev/pts/{pty_idx}");

    // O_PATH open + close before any real slave open must not trigger POLLHUP.
    let slave_path_fd_1 = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            slave_path.as_bytes(),
            OpenFlags::PATH,
            0,
        )
        .unwrap();
    env.vfs
        .close(&env.thread, &env.fds, slave_path_fd_1)
        .unwrap();
    let ev_before = env
        .vfs
        .poll_readiness(&env.thread, &env.fds, master_fd)
        .unwrap();
    assert!(
        !ev_before.contains(PollEvents::HUP),
        "O_PATH open+close on /dev/pts/{pty_idx} triggered POLLHUP on master: {ev_before:?}"
    );

    // O_PATH open + close alongside a live slave open must also not trigger POLLHUP.
    let slave_fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            slave_path.as_bytes(),
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    let slave_path_fd_2 = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            slave_path.as_bytes(),
            OpenFlags::PATH,
            0,
        )
        .unwrap();
    env.vfs
        .close(&env.thread, &env.fds, slave_path_fd_2)
        .unwrap();
    let ev_with_slave = env
        .vfs
        .poll_readiness(&env.thread, &env.fds, master_fd)
        .unwrap();
    assert!(
        !ev_with_slave.contains(PollEvents::HUP),
        "O_PATH close while slave open triggered POLLHUP: {ev_with_slave:?}"
    );

    // Closing the real slave fd now triggers POLLHUP as expected.
    env.vfs.close(&env.thread, &env.fds, slave_fd).unwrap();
    let ev_after = env
        .vfs
        .poll_readiness(&env.thread, &env.fds, master_fd)
        .unwrap();
    assert!(ev_after.contains(PollEvents::HUP));
    env.vfs.close(&env.thread, &env.fds, master_fd).unwrap();
}

#[test]
fn file_ops_registry_refuses_duplicate_registration_and_product_kinds_are_listed() {
    let env = TestEnv::new();
    let ops_a = Arc::new(SeamDevOps::default());
    let ops_b = Arc::new(SeamDevOps::default());

    assert_eq!(
        env.vfs
            .try_register_file_ops(SEAM_KIND, Arc::clone(&ops_a) as Arc<dyn FileOps>),
        Ok(())
    );
    assert_eq!(
        env.vfs
            .try_register_file_ops(SEAM_KIND, Arc::clone(&ops_b) as Arc<dyn FileOps>),
        Err(Errno::EEXIST)
    );
    assert_eq!(
        env.vfs
            .try_register_file_ops(FileKind::REGULAR, Arc::clone(&ops_b) as Arc<dyn FileOps>),
        Err(Errno::EEXIST)
    );
    assert_eq!(
        env.vfs.try_register_file_ops(
            FileKind::from_raw(MAX_FILE_KINDS as u16),
            Arc::clone(&ops_b) as Arc<dyn FileOps>,
        ),
        Err(Errno::EINVAL)
    );

    // Panicking `register_file_ops` also refuses duplicate slots loudly.
    let vfs = Arc::clone(&env.vfs);
    let dup = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        vfs.register_file_ops(SEAM_KIND, ops_b as Arc<dyn FileOps>);
    }));
    assert!(dup.is_err(), "duplicate register_file_ops must panic");

    // Product custom kinds are listed in `FileKind::ALL_PRODUCT_KINDS`.
    assert!(FileKind::ALL_PRODUCT_KINDS.contains(&FileKind::CONSOLE));
    assert!(FileKind::ALL_PRODUCT_KINDS.contains(&FileKind::GPU_NVIDIA));
    assert!(FileKind::ALL_PRODUCT_KINDS.contains(&FileKind::GPU_DXG));
}

#[test]
fn devfs_unregistered_custom_kind_open_returns_enxio_except_o_path() {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/dev", 0o755)
        .unwrap();
    let (devfs, _devpts) = env
        .vfs
        .mount_devfs(&env.thread, env.fs_ctx, b"/dev")
        .unwrap();
    let unreg_kind = FileKind::from_raw(FileKind::CUSTOM_BASE + 9);
    let fs = devfs.filesystem();
    let spec = CreateInodeSpec::char_dev(0o666, makedev(241, 0), unreg_kind, 42);
    fs.create_entry(&env.thread, fs.root_dentry(), b"unreg", &spec, false)
        .unwrap();

    assert_eq!(
        env.vfs.open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/unreg",
            OpenFlags::RDWR,
            0,
        ),
        Err(Errno::ENXIO)
    );
    assert_eq!(
        env.vfs.open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/unreg",
            OpenFlags::RDONLY,
            0,
        ),
        Err(Errno::ENXIO)
    );

    // `O_PATH` open of an unregistered custom kind still succeeds and closes cleanly.
    let path_fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/unreg",
            OpenFlags::PATH,
            0,
        )
        .unwrap();
    env.vfs.close(&env.thread, &env.fds, path_fd).unwrap();
}

#[test]
fn blocking_device_ioctl_offline_bracket_does_not_stall_stw_or_reclamation() {
    use std::sync::Condvar;

    struct Gate {
        state: Mutex<bool>,
        cv: Condvar,
    }
    impl Gate {
        fn new() -> Self {
            Self {
                state: Mutex::new(false),
                cv: Condvar::new(),
            }
        }
        fn open(&self) {
            *self.state.lock().unwrap() = true;
            self.cv.notify_all();
        }
        fn wait(&self) {
            let mut g = self.state.lock().unwrap();
            while !*g {
                g = self.cv.wait(g).unwrap();
            }
        }
    }
    struct OpenOnDrop<'a>(&'a Gate);
    impl Drop for OpenOnDrop<'_> {
        fn drop(&mut self) {
            self.0.open();
        }
    }

    struct BlockingOfflineDevOps {
        entered: Arc<Gate>,
        release: Arc<Gate>,
        releases: Mutex<Vec<u64>>,
    }

    impl FileOps for BlockingOfflineDevOps {
        fn read(&self, _ctx: &FileOpContext<'_>, _buf: &mut [u8]) -> Result<usize, Errno> {
            Err(Errno::EINVAL)
        }
        fn write(&self, _ctx: &FileOpContext<'_>, _data: &[u8]) -> Result<usize, Errno> {
            Err(Errno::EINVAL)
        }
        fn on_open(
            &self,
            _thread: &RegisteredThread,
            inode_backend_id: u64,
            _flags: OpenFlags,
        ) -> Result<(u64, u64), Errno> {
            Ok((inode_backend_id, 0))
        }
        fn release(&self, ctx: &FileOpContext<'_>) {
            self.releases.lock().unwrap().push(ctx.backend_id);
        }
        fn ioctl_with_memory(
            &self,
            _ctx: &IoctlFileContext<'_>,
            _cmd: u64,
            arg: u64,
            mem: &dyn GuestMemoryIo,
        ) -> Result<u64, Errno> {
            // Pin an embedded caller fd while online before entering the offline wait.
            let mut fd_bytes = [0u8; 4];
            mem.copy_in(arg, &mut fd_bytes)?;
            let pinned = mem.pin_fd(u32::from_le_bytes(fd_bytes))?;
            // Bracket the blocking host round trip offline (asserts held_lock_count() == 0).
            let tag = mem.while_offline(|| {
                assert_eq!(held_lock_count(), 0);
                self.entered.open();
                self.release.wait();
                pinned.backend_id
            });
            mem.copy_out(arg, &(tag as u32).to_le_bytes())?;
            Ok(tag)
        }
    }

    let mut env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/dev", 0o755)
        .unwrap();
    let (devfs, _devpts) = env
        .vfs
        .mount_devfs(&env.thread, env.fs_ctx, b"/dev")
        .unwrap();

    let entered = Arc::new(Gate::new());
    let release = Arc::new(Gate::new());
    let ops = Arc::new(BlockingOfflineDevOps {
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
        releases: Mutex::new(Vec::new()),
    });
    let dev_kind = FileKind::from_raw(FileKind::CUSTOM_BASE + 8);
    env.vfs
        .register_file_ops(dev_kind, Arc::clone(&ops) as Arc<dyn FileOps>);
    let fs = devfs.filesystem();
    fs.create_entry(
        &env.thread,
        fs.root_dentry(),
        b"blkdev0",
        &CreateInodeSpec::char_dev(0o666, makedev(242, 0), dev_kind, 77),
        false,
    )
    .unwrap();
    fs.create_entry(
        &env.thread,
        fs.root_dentry(),
        b"blkdev1",
        &CreateInodeSpec::char_dev(0o666, makedev(242, 1), dev_kind, 88),
        false,
    )
    .unwrap();

    let dev_fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/blkdev0",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    let embedded_fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/blkdev1",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();

    let mem = FlatGuestMemory {
        base: 0x2000,
        bytes: Mutex::new(embedded_fd.to_le_bytes().to_vec()),
    };
    let stw = StopTheWorldCoordinator::new();

    thread::scope(|s| {
        let _unblock_on_panic = OpenOnDrop(&release);
        let worker = s.spawn(|| {
            let mut wt = env.domain.register();
            let res = env
                .vfs
                .ioctl_with_memory(&mut wt, &env.fds, dev_fd, SEAM_IOCTL, 0x2000, &mem);
            assert!(wt.is_online(), "thread must return online after ioctl");
            res
        });

        // Wait until the worker is blocked inside `mem.while_offline(...)`.
        entered.wait();

        // 1. Quiescence sees the ioctl thread as offline immediately.
        assert!(
            env.domain
                .wait_all_parked_or_offline(Some(&env.thread), Duration::from_secs(2)),
            "offline device ioctl must not block wait_all_parked_or_offline"
        );

        // 2. Epoch reclamation advances without stalling on the blocked ioctl thread.
        let retire_epoch = env.domain.capture_retire_epoch();
        env.thread.synchronize(retire_epoch);
        assert!(
            env.domain.safe_epoch() >= retire_epoch,
            "epoch must advance while device ioctl is offline"
        );

        // 3. Concurrent StopTheWorldCoordinator::stop_the_world completes without stalling.
        let guard = stw
            .stop_the_world(&env.tasks, &env.domain, Duration::from_secs(2), |_| {})
            .expect("stop_the_world must not stall on an offline device ioctl");
        assert!(stw.is_world_stopped());
        guard.resume();

        // 4. Closing the embedded fd while the ioctl is offline does not release it early.
        env.vfs.close(&env.thread, &env.fds, embedded_fd).unwrap();
        assert!(ops.releases.lock().unwrap().is_empty());

        // Unblock the ioctl and verify completion + deferred release of embedded_fd.
        release.open();
        assert_eq!(worker.join().unwrap(), Ok(88));
    });

    assert_eq!(*ops.releases.lock().unwrap(), vec![88]);
    let mut out = [0u8; 4];
    mem.copy_in(0x2000, &mut out).unwrap();
    assert_eq!(u32::from_le_bytes(out), 88);

    env.vfs.close(&env.thread, &env.fds, dev_fd).unwrap();
    assert_eq!(*ops.releases.lock().unwrap(), vec![88, 77]);
}

const MAP_KIND: FileKind = FileKind(FileKind::CUSTOM_BASE + 8);

/// Grants every `mmap` of its file the device named by the open's `backend_id`.
struct MapDevOps;

impl FileOps for MapDevOps {
    fn read(&self, _ctx: &FileOpContext<'_>, _buf: &mut [u8]) -> Result<usize, Errno> {
        Err(Errno::EINVAL)
    }

    fn write(&self, _ctx: &FileOpContext<'_>, _data: &[u8]) -> Result<usize, Errno> {
        Err(Errno::EINVAL)
    }

    fn mmap(&self, ctx: &FileOpContext<'_>, req: &MmapRequest) -> Result<DeviceMapping, Errno> {
        Ok(DeviceMapping {
            device_id: ctx.backend_id as u32,
            offset: req.offset,
            cache_mode: CacheMode::Uncached,
            path: None,
            io: None,
            hold: Arc::new(()),
        })
    }
}

#[test]
fn devfs_custom_char_dev_mmap_hook_defaults_to_enodev() {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/dev", 0o755)
        .unwrap();
    let (devfs, _devpts) = env
        .vfs
        .mount_devfs(&env.thread, env.fs_ctx, b"/dev")
        .unwrap();
    env.vfs
        .register_file_ops(SEAM_KIND, Arc::new(SeamDevOps::default()));
    env.vfs.register_file_ops(MAP_KIND, Arc::new(MapDevOps));
    let fs = devfs.filesystem();
    for (name, kind) in [(&b"seam"[..], SEAM_KIND), (b"mapdev", MAP_KIND)] {
        let spec = CreateInodeSpec::char_dev(0o666, makedev(241, 9), kind, SEAM_NODE_OK);
        fs.create_entry(&env.thread, fs.root_dentry(), name, &spec, false)
            .unwrap();
    }
    let open = |path: &[u8], flags| {
        env.vfs
            .open(&env.thread, env.fs_ctx, &env.fds, path, flags, 0)
            .unwrap()
    };
    let req = MmapRequest {
        addr: 0,
        len: 8192,
        prot: 3,
        flags: 1,
        offset: 4096,
        page_size: 4096,
    };
    let mmap = |fd| env.vfs.mmap_device(&env.thread, &env.fds, fd, &req);

    let mapdev = open(b"/dev/mapdev", OpenFlags::RDWR);
    let map = mmap(mapdev).unwrap();
    assert_eq!((map.device_id, map.offset), (SEAM_NODE_OK as u32, 4096));
    // A device that does not name itself is named by its file's path.
    assert_eq!(map.path.as_deref(), Some("/dev/mapdev"));
    let seam = open(b"/dev/seam", OpenFlags::RDWR);
    assert_eq!(mmap(seam).unwrap_err(), Errno::ENODEV);
    let null_fd = open(b"/dev/null", OpenFlags::RDWR);
    assert_eq!(mmap(null_fd).unwrap_err(), Errno::ENODEV);
    let path_fd = open(b"/dev/mapdev", OpenFlags::PATH);
    assert_eq!(mmap(path_fd).unwrap_err(), Errno::EBADF);
    assert_eq!(mmap(999).unwrap_err(), Errno::EBADF);
    for fd in [mapdev, seam, null_fd, path_fd] {
        env.vfs.close(&env.thread, &env.fds, fd).unwrap();
    }
}
