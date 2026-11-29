#![forbid(unsafe_code)]

use rvisor_kernel_core::kind::{
    AddressSpace, Credentials, Dentry, Extent, FdTable, FileContent, FileDescription, Filesystem,
    FrozenStr, FsContext, Inode, Mapping, Mount, Namespace, ObjectKind, ShmSegment, SignalHandlers,
    Task, ThreadGroup, UnixEndpoint, WaitEntry, WaitQueue,
};
use rvisor_kernel_core::{
    Access, Host, HostError, HostInitError, HostRegion, LockLevel, Prot, RegionId, init_host,
    try_host,
};

struct DummyHost;

impl Host for DummyHost {
    fn page_size(&self) -> usize {
        4096
    }

    fn alloc_region(&self, _len: usize) -> Result<HostRegion, HostError> {
        Err(HostError::Unsupported)
    }

    fn map_readonly_private(
        &self,
        _source_id: u64,
        _offset: u64,
        _len: usize,
    ) -> Result<HostRegion, HostError> {
        Err(HostError::Unsupported)
    }

    fn release_region(&self, _region: RegionId) -> Result<(), HostError> {
        Err(HostError::Unsupported)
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

    fn monotonic_nanos(&self) -> u64 {
        42
    }

    fn realtime_nanos(&self) -> u64 {
        100
    }

    fn write_console(&self, _bytes: &[u8]) {}
}

#[test]
fn host_singleton_sets_once() {
    static HOST: DummyHost = DummyHost;
    assert!(try_host().is_none());
    assert_eq!(init_host(&HOST), Ok(()));
    assert_eq!(init_host(&HOST), Err(HostInitError));
    assert_eq!(rvisor_kernel_core::host().monotonic_nanos(), 42);
    assert_eq!(rvisor_kernel_core::host().page_size(), 4096);
}

#[test]
fn lock_levels_strictly_ascending_and_key_orders_hold() {
    for pair in LockLevel::ALL.windows(2) {
        assert!(pair[1].may_acquire_after(pair[0]));
        assert!(!pair[0].may_acquire_after(pair[1]));
    }
    // Critical ordering invariants from the object model:
    assert!(LockLevel::DentryRow.may_acquire_after(LockLevel::FsRename));
    assert!(LockLevel::FileContent.may_acquire_after(LockLevel::AddressSpaceMapping));
    assert!(LockLevel::AddressSpaceActive.may_acquire_after(LockLevel::FileContent));
    assert!(LockLevel::SignalHandlers.may_acquire_after(LockLevel::ThreadGroupSignal));
    assert!(LockLevel::WaitQueue.may_acquire_after(LockLevel::PipeOrSocket));

    // Only AddressSpaceActive and FutexBucket permit non-faulting guest memory access.
    for &lvl in LockLevel::ALL {
        let expected = matches!(lvl, LockLevel::AddressSpaceActive | LockLevel::FutexBucket);
        assert_eq!(lvl.allows_nonfaulting_guest_access(), expected);
    }
}

#[test]
fn object_kind_ids_are_unique_and_plain_types_work() {
    let ids = [
        Task::KIND_ID,
        ThreadGroup::KIND_ID,
        SignalHandlers::KIND_ID,
        AddressSpace::KIND_ID,
        Mapping::KIND_ID,
        FileContent::KIND_ID,
        Extent::KIND_ID,
        WaitEntry::KIND_ID,
        WaitQueue::KIND_ID,
        FileDescription::KIND_ID,
        FdTable::KIND_ID,
        Dentry::KIND_ID,
        Inode::KIND_ID,
        Mount::KIND_ID,
        Filesystem::KIND_ID,
        FsContext::KIND_ID,
        Namespace::KIND_ID,
        Credentials::KIND_ID,
        ShmSegment::KIND_ID,
        UnixEndpoint::KIND_ID,
        FrozenStr::KIND_ID,
    ];
    let mut sorted = ids;
    sorted.sort_unstable();
    for pair in sorted.windows(2) {
        assert_ne!(pair[0], pair[1], "duplicate ObjectKind KIND_ID");
    }

    const {
        assert!(AddressSpace::IS_COUNTED);
        assert!(FileDescription::IS_COUNTED);
        assert!(Inode::IS_COUNTED);
        assert!(SignalHandlers::IS_COUNTED);
        assert!(!Dentry::IS_COUNTED);
        assert!(!Task::IS_COUNTED);
    }

    let rw = Prot::READ.union(Prot::WRITE);
    assert!(rw.read() && rw.write() && !rw.exec());
    assert!(Access::UNKNOWN.is_imprecise());
    assert!(!Access::WRITE.is_imprecise());
}
