#![forbid(unsafe_code)]

use rvisor_kernel_arch::{ActiveArch, AddressSpaceLayout, Arch, Regs};
use rvisor_kernel_core::kind::{
    AddressSpace, Credentials, Dentry, Extent, FdTable, FileContent, FileDescription, Filesystem,
    FrozenStr, FsContext, Inode, Mapping, Mount, Namespace, ObjectKind, ShmSegment, SignalHandlers,
    Task, ThreadGroup, UnixEndpoint, WaitEntry, WaitQueue,
};
use rvisor_kernel_core::{
    Access, DirtyFrames, DirtyRange, Exit, ExtentRun, GuestRange, Host, HostError, HostInitError,
    HostRegion, LockLevel, MapSource, Platform, PlatformCaps, PlatformError, Prot, RegionId,
    SpaceId, VcpuConfig, VcpuId, init_host, try_host,
};

struct DummyHost {
    mono: u64,
}

impl Host for DummyHost {
    fn page_size(&self) -> usize {
        4096
    }

    fn alloc_region(&self, _len: usize) -> Result<HostRegion, HostError> {
        Err(HostError::Unsupported)
    }

    fn alloc_backing(&self, _len: usize) -> Result<HostRegion, HostError> {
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

    fn discard_pages(
        &self,
        _region: RegionId,
        _page_offset: usize,
        _page_count: usize,
    ) -> Result<(), HostError> {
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

    fn fill_random(&self, buf: &mut [u8]) -> Result<(), HostError> {
        buf.fill(0x5a);
        Ok(())
    }

    fn monotonic_nanos(&self) -> u64 {
        self.mono
    }

    fn boottime_nanos(&self) -> u64 {
        self.mono + 10
    }

    fn realtime_nanos(&self) -> u64 {
        100
    }

    fn write_console(&self, _bytes: &[u8]) {}
}

struct DummyPlatform;

impl Platform for DummyPlatform {
    fn caps(&self) -> PlatformCaps {
        PlatformCaps {
            arch: ActiveArch::KIND,
            cpu_feature_masking: false,
            native_dirty_tracking: true,
            precise_fault_access: true,
            device_mapping: false,
            vcpu_thread_movable: false,
            fp_state: ActiveArch::DEFAULT_FP_LAYOUT,
        }
    }

    fn layout(&self) -> AddressSpaceLayout {
        ActiveArch::LAYOUT
    }

    fn new_address_space(&self) -> Result<SpaceId, PlatformError> {
        Ok(SpaceId(1))
    }

    fn destroy_address_space(&self, _space: SpaceId) -> Result<(), PlatformError> {
        Ok(())
    }

    fn new_vcpu(&self, cfg: &VcpuConfig) -> Result<VcpuId, PlatformError> {
        Ok(cfg.id)
    }

    fn destroy_vcpu(&self, _vcpu: VcpuId) -> Result<(), PlatformError> {
        Ok(())
    }

    fn map(
        &self,
        _space: SpaceId,
        _at: GuestRange,
        _src: MapSource,
        _prot: Prot,
    ) -> Result<(), PlatformError> {
        Ok(())
    }

    fn protect(&self, _space: SpaceId, _at: GuestRange, _prot: Prot) -> Result<(), PlatformError> {
        Ok(())
    }

    fn unmap(&self, _space: SpaceId, _at: GuestRange) -> Result<(), PlatformError> {
        Ok(())
    }

    fn run(&self, _vcpu: VcpuId, _space: SpaceId, _regs: &mut Regs) -> Result<Exit, PlatformError> {
        Ok(Exit::Syscall)
    }

    fn get_fp_state(&self, _vcpu: VcpuId, out: &mut [u8]) -> Result<(), PlatformError> {
        let sz = self.caps().fp_state.size as usize;
        if out.len() < sz {
            return Err(PlatformError::InvalidArgument);
        }
        out[..sz].fill(0);
        Ok(())
    }

    fn set_fp_state(&self, _vcpu: VcpuId, data: &[u8]) -> Result<(), PlatformError> {
        let sz = self.caps().fp_state.size as usize;
        if data.len() < sz {
            return Err(PlatformError::InvalidArgument);
        }
        Ok(())
    }

    fn kick(&self, _vcpu: VcpuId) -> Result<(), PlatformError> {
        Ok(())
    }

    fn set_dirty_tracking(&self, _enabled: bool) -> Result<(), PlatformError> {
        Ok(())
    }

    fn take_dirty(&self) -> Option<DirtyFrames> {
        Some(DirtyFrames {
            ranges: vec![DirtyRange {
                region: RegionId(7),
                page_offset: 2,
                page_count: 3,
            }],
        })
    }
}

#[test]
fn host_singleton_sets_once() {
    static HOST: DummyHost = DummyHost { mono: 42 };
    assert!(try_host().is_none());
    assert_eq!(init_host(&HOST), Ok(()));
    assert_eq!(init_host(&HOST), Err(HostInitError));
    assert_eq!(rvisor_kernel_core::host().monotonic_nanos(), 42);
    assert_eq!(rvisor_kernel_core::host().boottime_nanos(), 52);
    assert_eq!(rvisor_kernel_core::host().page_size(), 4096);
    let mut rnd = [0u8; 16];
    rvisor_kernel_core::host().fill_random(&mut rnd).unwrap();
    assert_eq!(rnd, [0x5a; 16]);
}

#[test]
fn platform_is_object_safe_and_uses_region_ids() {
    let plat = DummyPlatform;
    let dyn_plat: &dyn Platform = &plat;
    let caps = dyn_plat.caps();
    assert_eq!(caps.arch, ActiveArch::KIND);
    assert_eq!(caps.fp_state, ActiveArch::DEFAULT_FP_LAYOUT);
    assert!(!caps.vcpu_thread_movable);
    assert!(!caps.device_mapping);

    let space = dyn_plat.new_address_space().unwrap();
    let vcpu = dyn_plat
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: Default::default(),
        })
        .unwrap();
    dyn_plat
        .map(
            space,
            GuestRange::new(0x1_0000, 4096),
            MapSource::Extents(ExtentRun {
                region: RegionId(7),
                offset: 0,
                len: 4096,
            }),
            Prot::READ.union(Prot::WRITE),
        )
        .unwrap();

    let mut regs = Regs::default();
    assert_eq!(dyn_plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
    dyn_plat.quiesce(space).unwrap();
    dyn_plat
        .protect_batch(
            space,
            &[
                (GuestRange::new(0x1_0000, 4096), Prot::READ),
                (GuestRange::new(0x2_0000, 4096), Prot::NONE),
            ],
        )
        .unwrap();
    dyn_plat.protect_batch(space, &[]).unwrap();

    let mut fp_buf = vec![0xaa; caps.fp_state.size as usize];
    dyn_plat.get_fp_state(vcpu, &mut fp_buf).unwrap();
    dyn_plat.set_fp_state(vcpu, &fp_buf).unwrap();

    assert_eq!(dyn_plat.reset_vcpu(vcpu), Err(PlatformError::Unsupported));

    dyn_plat.set_dirty_tracking(true).unwrap();
    let dirty = dyn_plat.take_dirty().expect("dirty ranges");
    assert_eq!(
        dirty.ranges,
        vec![DirtyRange {
            region: RegionId(7),
            page_offset: 2,
            page_count: 3,
        }]
    );

    dyn_plat.destroy_vcpu(vcpu).unwrap();
    dyn_plat.destroy_address_space(space).unwrap();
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
