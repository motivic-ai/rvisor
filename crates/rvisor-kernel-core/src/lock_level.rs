//! Global kernel lock-level order.
//!
//! Every kernel lock sits at a single [`LockLevel`]. Locks must always be
//! acquired in strictly ascending [`LockLevel`] order, with two explicit
//! same-level rules:
//! - Tree-shaped tables (`DentryRow`): parent before child; unrelated rows are
//!   taken in ascending row-index order only while holding [`LockLevel::FsRename`].
//! - Any other same-level pair (e.g. two [`LockLevel::FutexBucket`] locks during
//!   requeue): ascending bucket/row index order.
//!
//! Blocking operations (such as faulting non-resident guest memory from a pager
//! or calling a remote volume service) are forbidden while holding ANY lock.
//! Non-faulting resident guest memory access is permitted ONLY under the named
//! leaf levels where [`LockLevel::allows_nonfaulting_guest_access`] returns `true`.

/// Authoritative total order of kernel lock levels (lower value = acquired earlier).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[repr(u16)]
pub enum LockLevel {
    /// Per-filesystem cross-directory rename lock (prevents directory rename cycles).
    FsRename = 10,
    /// Per-directory / dentry row lock (parent before child).
    DentryRow = 20,
    /// Mount table / mount namespace mutation lock.
    MountTable = 30,
    /// Address-space mapping tree lock (VMA insertions, splits, merges).
    AddressSpaceMapping = 40,
    /// File content / inode metadata and reverse-mapping lock (between mapping and active).
    FileContent = 50,
    /// Process file descriptor table lock.
    FdTable = 60,
    /// Global process-tree / task-set lock.
    ProcessTree = 70,
    /// Per-thread-group signal pending, blocked, and stop-state lock.
    ThreadGroupSignal = 80,
    /// Shared signal-handler set lock (nested inside `ThreadGroupSignal`).
    SignalHandlers = 90,
    /// Address-space active mapping lock (shared during resident guest copy; exclusive on fork/unmap).
    AddressSpaceActive = 100,
    /// Extent allocator and range-refcount lock.
    ExtentMap = 110,
    /// Subsystem I/O locks (pipe, socket, eventfd, pty).
    PipeOrSocket = 120,
    /// Epoll ready-set lock (deferred when notifying from inside another subsystem lock).
    EpollReady = 130,
    /// Futex hash-bucket lock (leaf; permits non-faulting guest atomic word ops).
    FutexBucket = 140,
    /// Wait-queue lock (innermost leaf; task wakes run here, epoll/async wakes defer).
    WaitQueue = 150,
}

impl LockLevel {
    /// All lock levels in ascending acquisition order.
    pub const ALL: &'static [Self] = &[
        Self::FsRename,
        Self::DentryRow,
        Self::MountTable,
        Self::AddressSpaceMapping,
        Self::FileContent,
        Self::FdTable,
        Self::ProcessTree,
        Self::ThreadGroupSignal,
        Self::SignalHandlers,
        Self::AddressSpaceActive,
        Self::ExtentMap,
        Self::PipeOrSocket,
        Self::EpollReady,
        Self::FutexBucket,
        Self::WaitQueue,
    ];

    /// Returns `true` if `self` may be acquired strictly after `held`.
    pub const fn may_acquire_after(self, held: Self) -> bool {
        (self as u16) > (held as u16)
    }

    /// Returns `true` if non-faulting resident guest memory access (load, CAS,
    /// or bulk copy that returns `WouldFault` instead of blocking) is permitted
    /// while holding this lock level.
    pub const fn allows_nonfaulting_guest_access(self) -> bool {
        matches!(self, Self::AddressSpaceActive | Self::FutexBucket)
    }
}
