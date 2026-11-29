//! Cross-swath file operations seam (`FileKind`, `FileOps`, `FileOpsRegistry`, and `ReadinessListener`).
//!
//! Per the cross-swath object-model seam and Issue #13
//! (network swath), `FileDescription` rows hold only a compact [`FileKind`] tag
//! and plain handles/IDs — never boxed closures inside table rows. Each owning
//! subsystem (`rvisor-kernel-fs`, `rvisor-kernel-net`, `rvisor-kernel-sys`)
//! registers its [`FileOps`] implementation into [`FileOpsRegistry`] indexed by
//! [`FileKind`].

use core::sync::atomic::AtomicU64;
use std::sync::{Arc, RwLock};

use rvisor_kernel_abi::errno::Errno;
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

    #[inline]
    pub const fn raw(self) -> u16 {
        self.0
    }

    #[inline]
    pub const fn from_raw(raw: u16) -> Self {
        Self(raw)
    }
}

/// Callback interface for wait-queue / epoll readiness notifications.
///
/// Implementations MUST be safe to invoke strictly outside subsystem locks
/// (Hazard O:D6.2).
pub trait ReadinessListener: Send + Sync {
    fn on_ready(&self, events: PollEvents);
}

/// Calling task's guest memory, handed to [`FileOps::ioctl_with_memory`] so a
/// device can copy its parameter block in and out.
pub trait GuestMemoryIo: Send + Sync {
    fn copy_in(&self, addr: u64, dst: &mut [u8]) -> Result<(), Errno>;
    fn copy_out(&self, addr: u64, src: &[u8]) -> Result<(), Errno>;

    /// The open file description behind descriptor `fd` of the calling task, for
    /// parameter blocks that name other descriptors. It stays pinned (a concurrent
    /// `close` or `dup2` cannot release it) until the ioctl returns. An `O_PATH`
    /// description is `EBADF`. Call it only while the calling thread is online, and check
    /// `kind` before trusting `backend_id`: any kind of file can be named.
    fn pin_fd(&self, _fd: u32) -> Result<CallerFile, Errno> {
        Err(Errno::EBADF)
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
        PollEvents::IN | PollEvents::OUT
    }

    /// Device / socket / file-specific `ioctl`.
    fn ioctl(&self, _ctx: &FileOpContext<'_>, _cmd: u64, _arg: u64) -> Result<u64, Errno> {
        Err(Errno::ENOTTY)
    }

    /// `ioctl` with access to the caller's guest memory (defaults to [`Self::ioctl`]).
    fn ioctl_with_memory(
        &self,
        ctx: &FileOpContext<'_>,
        cmd: u64,
        arg: u64,
        _mem: &dyn GuestMemoryIo,
    ) -> Result<u64, Errno> {
        self.ioctl(ctx, cmd, arg)
    }

    /// Guest `mmap(2)` of a custom kind: what the device grants (a host descriptor the
    /// platform maps `MAP_SHARED`), or the errno. Defaults to `ENODEV` (no `.mmap`).
    fn mmap(&self, _ctx: &FileOpContext<'_>, _req: &MmapRequest) -> Result<DeviceMapping, Errno> {
        Err(Errno::ENODEV)
    }

    /// Path-open hook for custom kinds (`>= FileKind::CUSTOM_BASE`, never `O_PATH`):
    /// maps the inode's `backend_id` to the new file description's `(backend_id, backend_aux)`.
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

    /// Flush on `close(2)`, invoked outside all locks so errors propagate to `close`.
    fn flush(&self, _ctx: &FileOpContext<'_>) -> Result<(), Errno> {
        Ok(())
    }

    /// Final release hook invoked when both `external_pins` and `inflight_count` reach zero.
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

    /// Register or replace the [`FileOps`] handler for `kind`.
    ///
    /// # Panics
    /// Panics if `kind.raw() as usize >= MAX_FILE_KINDS`.
    pub fn register(&self, kind: FileKind, ops: Arc<dyn FileOps>) {
        let idx = kind.raw() as usize;
        assert!(
            idx < MAX_FILE_KINDS,
            "FileKind {} exceeds MAX_FILE_KINDS ({MAX_FILE_KINDS})",
            kind.raw()
        );
        self.slots.write().unwrap()[idx] = Some(ops);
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
