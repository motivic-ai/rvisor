//! Cross-swath file operations seam (`FileKind`, `FileOps`, `FileOpsRegistry`, and `ReadinessListener`).
//!
//! Per the cross-swath object-model seam and Issue #13
//! (network swath), `FileDescription` rows hold only a compact [`FileKind`] tag
//! and plain handles/IDs — never boxed closures inside table rows. Each owning
//! subsystem (`rvisor-kernel-fs`, `rvisor-kernel-net`, `rvisor-kernel-sys`)
//! registers its [`FileOps`] implementation into [`FileOpsRegistry`] indexed by
//! [`FileKind`].

use core::any::Any;
use core::fmt;
use core::sync::atomic::AtomicU64;
use std::sync::{Arc, RwLock};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::ExtentRun;
use rvisor_kernel_core::kind::{Dentry, FileDescription, Inode, Mount, WaitQueue};
use rvisor_kernel_mm::DeviceMapping;
use rvisor_kernel_table::{Handle, RegisteredThread};

use crate::abi::{Dirent, OpenFlags, PollEvents, SeekFrom, Stat};
use crate::fs::Filesystem;

/// Maximum number of distinct [`FileKind`] tags in [`FileOpsRegistry`].
pub const MAX_FILE_KINDS: usize = 64;

/// Compact `u16` tag identifying the owning subsystem and [`FileOps`] dispatch
/// table slot for an [`Inode`] or [`FileDescription`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
#[repr(transparent)]
pub struct FileKind(pub u16);

impl FileKind {
    pub const UNKNOWN: Self = Self(0);
    pub const REGULAR: Self = Self(1);
    pub const DIRECTORY: Self = Self(2);
    pub const SYMLINK: Self = Self(3);
    pub const ATTR: Self = Self(4);
    pub const PIPE: Self = Self(5);
    pub const EVENTFD: Self = Self(6);
    pub const EPOLL: Self = Self(7);
    pub const PTY_MASTER: Self = Self(8);
    pub const PTY_SLAVE: Self = Self(9);
    pub const CHAR_DEV: Self = Self(10);
    pub const UNIX_SOCKET: Self = Self(11);
    pub const INET_SOCKET: Self = Self(12);
    pub const NETLINK_SOCKET: Self = Self(13);
    pub const MEMFD: Self = Self(14);
    pub const TIMERFD: Self = Self(15);
    pub const SIGNALFD: Self = Self(16);
    pub const EXTENT_FILE: Self = Self(17);
    /// First kind tag reserved for custom / test / future subsystem extensions.
    pub const CUSTOM_BASE: u16 = 32;

    // Product custom kinds — listed in one place so duplicate tags fail at compile time.
    /// Warden stdio/console character device (`rvisor-warden`).
    pub const CONSOLE: Self = Self(Self::CUSTOM_BASE);
    /// NVIDIA GPU character devices (`/dev/nvidiactl`, `/dev/nvidia<N>`, `/dev/nvidia-uvm`).
    pub const GPU_NVIDIA: Self = Self(Self::CUSTOM_BASE + 16);
    /// WSL2 `/dev/dxg` character device.
    pub const GPU_DXG: Self = Self(Self::CUSTOM_BASE + 17);

    /// All built-in and product custom [`FileKind`] constants, checked at compile time
    /// for uniqueness and bounds against [`MAX_FILE_KINDS`].
    pub const ALL_PRODUCT_KINDS: &'static [Self] = &[
        Self::UNKNOWN,
        Self::REGULAR,
        Self::DIRECTORY,
        Self::SYMLINK,
        Self::ATTR,
        Self::PIPE,
        Self::EVENTFD,
        Self::EPOLL,
        Self::PTY_MASTER,
        Self::PTY_SLAVE,
        Self::CHAR_DEV,
        Self::UNIX_SOCKET,
        Self::INET_SOCKET,
        Self::NETLINK_SOCKET,
        Self::MEMFD,
        Self::TIMERFD,
        Self::SIGNALFD,
        Self::EXTENT_FILE,
        Self::CONSOLE,
        Self::GPU_NVIDIA,
        Self::GPU_DXG,
    ];

    #[inline]
    pub const fn raw(self) -> u16 {
        self.0
    }

    #[inline]
    pub const fn from_raw(raw: u16) -> Self {
        Self(raw)
    }
}

const _: () = {
    let kinds = FileKind::ALL_PRODUCT_KINDS;
    let mut i = 0;
    while i < kinds.len() {
        assert!(
            (kinds[i].raw() as usize) < MAX_FILE_KINDS,
            "product FileKind exceeds MAX_FILE_KINDS"
        );
        let mut j = i + 1;
        while j < kinds.len() {
            assert!(
                kinds[i].raw() != kinds[j].raw(),
                "duplicate product FileKind number"
            );
            j += 1;
        }
        i += 1;
    }
    assert!(FileKind::CONSOLE.raw() >= FileKind::CUSTOM_BASE);
    assert!(FileKind::GPU_NVIDIA.raw() >= FileKind::CUSTOM_BASE);
    assert!(FileKind::GPU_DXG.raw() >= FileKind::CUSTOM_BASE);
};

/// Callback interface for wait-queue / epoll readiness notifications.
///
/// Implementations MUST be safe to invoke strictly outside subsystem locks
/// (Hazard O:D6.2).
pub trait ReadinessListener: Send + Sync {
    fn on_ready(&self, events: PollEvents);
}

/// Calling task's guest memory, handed to [`FileOps::ioctl_with_memory`] so a
/// device can copy its parameter block in and out, pin caller descriptors, and
/// bracket blocking host round trips offline.
pub trait GuestMemoryIo: Send + Sync {
    fn copy_in(&self, addr: u64, dst: &mut [u8]) -> Result<(), Errno>;
    fn copy_out(&self, addr: u64, src: &[u8]) -> Result<(), Errno>;

    /// The open file description behind descriptor `fd` of the calling task, for
    /// parameter blocks that name other descriptors. It stays pinned (a concurrent
    /// `close` or `dup2` cannot release it) until the ioctl returns. An `O_PATH`
    /// description is `EBADF`. Check `kind` before trusting `backend_id`: any kind of
    /// file can be named.
    ///
    /// Must be called while online (outside [`Self::run_offline`]).
    fn pin_fd(&self, _fd: u32) -> Result<CallerFile, Errno> {
        Err(Errno::EBADF)
    }

    /// Materialize and pin `[addr, addr + len)` as a single contiguous backing extent so
    /// a device/broker can map it transiently without guest `fork` or CoW relocating it.
    fn pin_backing(&self, _addr: u64, _len: u64, _write: bool) -> Result<PinnedBacking, Errno> {
        Err(Errno::EOPNOTSUPP)
    }

    /// Run `f` while the calling thread is marked offline for quiescence
    /// (asserting `held_lock_count() == 0`), so a long host device round trip
    /// does not stall stop-the-world or epoch reclamation.
    ///
    /// Must not call [`Self::pin_fd`] from inside `f`. Default implementation
    /// runs `f` directly for standalone memory accessors without a quiescence
    /// thread.
    fn run_offline(&self, f: &mut dyn FnMut()) {
        f();
    }
}

/// A pinned, contiguous guest backing extent returned by [`GuestMemoryIo::pin_backing`].
///
/// Dropping `hold` releases the pin and its backing-extent reference with zero MM locks held.
pub struct PinnedBacking {
    pub extent: ExtentRun,
    pub space_id: u64,
    pub hold: Box<dyn Any + Send + Sync>,
}

impl fmt::Debug for PinnedBacking {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PinnedBacking")
            .field("extent", &self.extent)
            .field("space_id", &self.space_id)
            .finish_non_exhaustive()
    }
}

impl dyn GuestMemoryIo + '_ {
    /// Bracket a blocking host round trip so the calling thread goes offline for
    /// quiescence (asserting `held_lock_count() == 0`), returning `f`'s result
    /// and coming back online even if `f` panics.
    pub fn while_offline<R>(&self, f: impl FnOnce() -> R) -> R {
        let mut f = Some(f);
        let mut out = None;
        self.run_offline(&mut || {
            out = Some((f.take().unwrap())());
        });
        out.unwrap()
    }
}

/// What [`GuestMemoryIo::pin_fd`] reports about an open file description.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct CallerFile {
    pub kind: FileKind,
    pub flags: OpenFlags,
    pub backend_id: u64,
    pub backend_aux: u64,
}

/// A guest `mmap(2)` of a file, as [`FileOps::mmap`] sees it: `addr` is the hint, or the
/// exact address under `MAP_FIXED` / `MAP_FIXED_NOREPLACE`. `prot` is the guest's
/// `PROT_*` bits; `flags` are its `MAP_*` bits after `mmap(2)` normalised them (exactly one
/// of `MAP_SHARED` / `MAP_PRIVATE`, `MAP_SHARED_VALIDATE` folded in, ignored hints
/// dropped). `len` is as the guest passed it; `offset` is a multiple of `page_size`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct MmapRequest {
    pub addr: u64,
    pub len: u64,
    pub prot: u32,
    pub flags: u32,
    pub offset: u64,
    pub page_size: u64,
}

/// File metadata passed to [`FileOps::ioctl_with_memory`].
///
/// Unlike [`FileOpContext`], this carries neither `&RegisteredThread` nor an
/// epoch-pinned `&AtomicU64` offset borrow, so `Vfs::ioctl_with_memory` can
/// drop its epoch pin before dispatch and give the calling thread (`&mut
/// RegisteredThread`) to the [`GuestMemoryIo`] context for `pin_fd` and
/// offline host round trips (`while_offline`).
pub struct IoctlFileContext<'a> {
    pub file: Handle<FileDescription>,
    pub kind: FileKind,
    pub flags: OpenFlags,
    pub mount: Handle<Mount>,
    pub dentry: Handle<Dentry>,
    pub inode: Handle<Inode>,
    pub backend_id: u64,
    pub backend_aux: u64,
    pub fs: Option<&'a Arc<Filesystem>>,
}

/// Context passed into every [`FileOps`] dispatch call.
///
/// Gives the file-kind handler direct access to the open file description's
/// metadata, atomic seek offset, open status flags, optional backing
/// filesystem, and the calling thread's quiescence handle.
pub struct FileOpContext<'a> {
    pub thread: &'a RegisteredThread,
    pub file: Handle<FileDescription>,
    pub kind: FileKind,
    pub flags: OpenFlags,
    pub mount: Handle<Mount>,
    pub dentry: Handle<Dentry>,
    pub inode: Handle<Inode>,
    pub backend_id: u64,
    pub backend_aux: u64,
    pub offset: &'a AtomicU64,
    pub fs: Option<&'a Arc<Filesystem>>,
}

/// Per-file-kind operations table registered in [`FileOpsRegistry`].
///
/// Every file kind — regular files, directories, attribute files (`procfs`,
/// `sysfs`, `cgroupfs`, `/proc/net`, `/run/rvisor`), pipes, eventfd, PTYs, and
/// sockets (`AF_UNIX`, `AF_INET`, `AF_NETLINK`) — plugs into `FileDescription`
/// uniformly through this trait.
pub trait FileOps: Send + Sync {
    /// Read bytes starting at the current file offset (advancing offset for seekable files).
    fn read(&self, ctx: &FileOpContext<'_>, buf: &mut [u8]) -> Result<usize, Errno>;

    /// Positional read without changing the file offset (`pread64`).
    fn pread(
        &self,
        _ctx: &FileOpContext<'_>,
        _offset: u64,
        _buf: &mut [u8],
    ) -> Result<usize, Errno> {
        Err(Errno::ESPIPE)
    }

    /// Write bytes starting at the current file offset (advancing offset for seekable files).
    fn write(&self, ctx: &FileOpContext<'_>, data: &[u8]) -> Result<usize, Errno>;

    /// Positional write without changing the file offset (`pwrite64`).
    fn pwrite(&self, _ctx: &FileOpContext<'_>, _offset: u64, _data: &[u8]) -> Result<usize, Errno> {
        Err(Errno::ESPIPE)
    }

    /// Reposition the open file offset (`lseek`).
    fn lseek(&self, _ctx: &FileOpContext<'_>, _whence: SeekFrom) -> Result<u64, Errno> {
        Err(Errno::ESPIPE)
    }

    /// Query current non-blocking `POLL*` readiness events.
    fn poll_readiness(&self, _ctx: &FileOpContext<'_>) -> PollEvents {
        PollEvents::IN | PollEvents::RDNORM | PollEvents::OUT | PollEvents::WRNORM
    }

    /// Device / socket / file-specific `ioctl`.
    fn ioctl(&self, _ctx: &FileOpContext<'_>, _cmd: u64, _arg: u64) -> Result<u64, Errno> {
        Err(Errno::ENOTTY)
    }

    /// `ioctl` with access to the caller's guest memory, caller-fd pinning, and
    /// offline host round-trip bracketing.
    ///
    /// Called for custom kinds (`>= FileKind::CUSTOM_BASE`) with the open file
    /// description pinned and **no** epoch pin held. Built-in kinds dispatch to
    /// [`Self::ioctl`].
    fn ioctl_with_memory(
        &self,
        _ctx: &IoctlFileContext<'_>,
        _cmd: u64,
        _arg: u64,
        _mem: &dyn GuestMemoryIo,
    ) -> Result<u64, Errno> {
        Err(Errno::ENOTTY)
    }

    /// Guest `mmap(2)` of a custom kind: what the device grants (a host descriptor the
    /// platform maps `MAP_SHARED`), or the errno. Defaults to `ENODEV` (no `.mmap`).
    fn mmap(&self, _ctx: &FileOpContext<'_>, _req: &MmapRequest) -> Result<DeviceMapping, Errno> {
        Err(Errno::ENODEV)
    }

    /// Path-open hook for custom kinds (`>= FileKind::CUSTOM_BASE`, never `O_PATH`):
    /// maps the inode's `backend_id` to the new file description's `(backend_id, backend_aux)`.
    /// Invoked with no epoch pin held.
    fn on_open(
        &self,
        _thread: &RegisteredThread,
        inode_backend_id: u64,
        _flags: OpenFlags,
    ) -> Result<(u64, u64), Errno> {
        Ok((inode_backend_id, 0))
    }

    /// Undo a successful [`Self::on_open`] whose file description could not be allocated.
    fn abort_open(&self, _thread: &RegisteredThread, _backend_id: u64, _backend_aux: u64) {}

    /// Flush on `close(2)`, invoked outside all locks (and never for `O_PATH`) so errors
    /// propagate to `close`.
    fn flush(&self, _ctx: &FileOpContext<'_>) -> Result<(), Errno> {
        Ok(())
    }

    /// Synchronize file data (and metadata when `datasync` is `false`) for `fsync(2)` /
    /// `fdatasync(2)`.
    ///
    /// Invoked by [`crate::Vfs::fsync`] for custom kinds (`>= FileKind::CUSTOM_BASE`,
    /// never for `O_PATH`) strictly outside all VFS/table locks (`held_lock_count() == 0`)
    /// and with no quiescence epoch pin held — just like [`Self::flush`] — so RPC-backed
    /// [`FileOps`] implementations (such as `VolumeFs`) can safely perform blocking host I/O.
    ///
    /// Defaults to `Err(Errno::EINVAL)` (Linux behavior for files without `fsync` support).
    fn fsync(&self, _ctx: &FileOpContext<'_>, _datasync: bool) -> Result<(), Errno> {
        Err(Errno::EINVAL)
    }

    /// Final release hook invoked when both `external_pins` and `inflight_count` reach zero
    /// (never for `O_PATH`, and with no epoch pin held).
    fn release(&self, _ctx: &FileOpContext<'_>) {}

    /// Return `Stat` metadata for `fstat`.
    fn stat(&self, _ctx: &FileOpContext<'_>) -> Result<Stat, Errno> {
        Err(Errno::ENOSYS)
    }

    /// Read directory entries starting from the file's directory cursor offset.
    fn readdir(&self, _ctx: &FileOpContext<'_>, _max_entries: usize) -> Result<Vec<Dirent>, Errno> {
        Err(Errno::ENOTDIR)
    }

    /// Register a readiness listener (returns a registration token for [`Self::unregister_waiter`]).
    fn register_waiter(
        &self,
        _ctx: &FileOpContext<'_>,
        _listener: Arc<dyn ReadinessListener>,
    ) -> Result<u64, Errno> {
        Err(Errno::EOPNOTSUPP)
    }

    /// Unregister a previously registered readiness listener.
    fn unregister_waiter(&self, _ctx: &FileOpContext<'_>, _token: u64) {}

    /// Return the underlying [`WaitQueue`] handle(s) for this open file description
    /// so `poll`, `select`, and `epoll` can attach `WakeKind::Task` / `WakeKind::Epoll`
    /// entries directly into `WaitTable` with deferred wakeup safety.
    fn wait_queues(&self, _ctx: &FileOpContext<'_>) -> Vec<Handle<WaitQueue>> {
        Vec::new()
    }

    /// Returns `true` if this open file description can be monitored by `epoll`
    /// (`epoll_ctl(EPOLL_CTL_ADD)` rejects non-pollable files like regular files
    /// and directories with `EPERM`).
    fn supports_epoll(&self, _ctx: &FileOpContext<'_>) -> bool {
        false
    }

    /// If this file is itself an `epoll` instance, returns its `epoll_id` so
    /// `epoll_ctl` can perform cycle and nesting-depth checks.
    fn epoll_instance_id(&self, _ctx: &FileOpContext<'_>) -> Option<u64> {
        None
    }

    /// Capture backend state for `VfsSnapshot` as opaque bytes, or return a
    /// refusal reason. Called with zero kernel locks held.
    fn snapshot_capture(&self, _backend_id: u64, _backend_aux: u64) -> Result<Vec<u8>, String> {
        Err("snapshot not supported".to_owned())
    }

    /// Restore backend state from opaque bytes captured by [`Self::snapshot_capture`],
    /// returning `(backend_id, backend_aux)` for the restored `FileDescription`.
    /// Called with zero kernel locks held.
    fn snapshot_restore(
        &self,
        _thread: &RegisteredThread,
        _bytes: &[u8],
    ) -> Result<(u64, u64), String> {
        Err("snapshot restore not supported".to_owned())
    }

    /// Called once by a restore after it has created `file` for what
    /// [`Self::snapshot_restore`] returned. Called with zero kernel locks held.
    fn snapshot_restored(
        &self,
        _thread: &RegisteredThread,
        _file: Handle<FileDescription>,
        _backend_id: u64,
        _backend_aux: u64,
    ) {
    }
}

/// Fixed-slot dispatch table mapping [`FileKind`] -> `Arc<dyn FileOps>`.
///
/// Uses a `RwLock` over a fixed `[Option<Arc<dyn FileOps>>; MAX_FILE_KINDS]`
/// table; registrations occur at initialization time and lookups are O(1) by
/// array index.
pub struct FileOpsRegistry {
    slots: RwLock<[Option<Arc<dyn FileOps>>; MAX_FILE_KINDS]>,
}

impl FileOpsRegistry {
    pub fn new() -> Self {
        Self {
            slots: RwLock::new(core::array::from_fn(|_| None)),
        }
    }

    /// Try to register the [`FileOps`] handler for `kind`, refusing to overwrite
    /// an already-occupied slot.
    ///
    /// Returns `Err(Errno::EINVAL)` if `kind.raw() as usize >= MAX_FILE_KINDS`, or
    /// `Err(Errno::EEXIST)` if `kind` is already registered.
    pub fn try_register(&self, kind: FileKind, ops: Arc<dyn FileOps>) -> Result<(), Errno> {
        let idx = kind.raw() as usize;
        if idx >= MAX_FILE_KINDS {
            return Err(Errno::EINVAL);
        }
        let mut slots = self.slots.write().unwrap();
        if slots[idx].is_some() {
            return Err(Errno::EEXIST);
        }
        slots[idx] = Some(ops);
        Ok(())
    }

    /// Register the [`FileOps`] handler for `kind`.
    ///
    /// # Panics
    /// Panics if `kind.raw() as usize >= MAX_FILE_KINDS` or if `kind` is already
    /// registered (preventing silent custom-kind collisions).
    pub fn register(&self, kind: FileKind, ops: Arc<dyn FileOps>) {
        match self.try_register(kind, ops) {
            Ok(()) => {}
            Err(Errno::EINVAL) => panic!(
                "FileKind {} exceeds MAX_FILE_KINDS ({MAX_FILE_KINDS})",
                kind.raw()
            ),
            Err(Errno::EEXIST) => panic!(
                "FileKind {} is already registered in FileOpsRegistry",
                kind.raw()
            ),
            Err(e) => panic!("FileKind {} registration failed: {e:?}", kind.raw()),
        }
    }

    /// Look up the registered [`FileOps`] handler for `kind`.
    #[inline]
    pub fn get(&self, kind: FileKind) -> Option<Arc<dyn FileOps>> {
        let idx = kind.raw() as usize;
        if idx >= MAX_FILE_KINDS {
            return None;
        }
        self.slots.read().unwrap()[idx].clone()
    }
}

impl Default for FileOpsRegistry {
    fn default() -> Self {
        Self::new()
    }
}
