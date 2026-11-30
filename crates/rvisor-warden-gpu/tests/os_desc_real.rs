#![forbid(unsafe_code)]

//! `NV_ESC_RM_ALLOC_MEMORY` of `NV01_MEMORY_SYSTEM_OS_DESCRIPTOR` against a driver
//! stand-in: the driver gets the broker's mapping of the region backing the guest range,
//! never the guest address, and the mapping lives exactly as long as the object.

#[path = "support/real_rm.rs"]
mod real_rm;

use real_rm::{A, MAP_BASE, MEM_BASE, MEM_LEN, Rig, nv_iowr};
use rvisor_kernel_core::{ExtentRun, Prot, RegionId};
use rvisor_warden_gpu::abi::constants as c;
use rvisor_warden_gpu::abi::structs::{NvIoctlNvos02ParametersWithFd, Nvos02Parameters};
use rvisor_warden_gpu::abi::{NvHandle, NvP64};
use rvisor_warden_gpu::nvidia::IoctlCaller;
use rvisor_warden_gpu::object_tree::{RmClientHandle, RmObjectHandle, RmObjectKind};
use rvisor_warden_gpu::passthrough::{
    AtomicGuestMemory, GuestMemory, GuestPin, PassthroughError, PassthroughFd,
};
use rvisor_warden_gpu::pinned::AddressSpaceId;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

const DEVICE: u32 = 0xD1;
const SIZE: usize = NvIoctlNvos02ParametersWithFd::SIZE;
/// Guest range backed by two extent runs: `[RUN, RUN + 0x4000)` in region 7 and the next
/// 0x4000 in region 8.
const RUN: u64 = MEM_BASE + 0x1_0000;

/// Guest memory whose pages are backed by region extents, counting live pins.
struct RegionMem {
    inner: AtomicGuestMemory,
    runs: Vec<(u64, ExtentRun)>,
    pins: Arc<AtomicI32>,
    /// Answer every pin one page short, as a broken backing would.
    short: AtomicBool,
}

impl RegionMem {
    fn new() -> Self {
        let run = |region, offset| ExtentRun {
            region: RegionId(region),
            offset,
            len: 0x4000,
        };
        Self {
            inner: AtomicGuestMemory::new(MEM_BASE, MEM_LEN),
            runs: vec![(RUN, run(7, 0x2000)), (RUN + 0x4000, run(8, 0))],
            pins: Arc::new(AtomicI32::new(0)),
            short: AtomicBool::new(false),
        }
    }

    fn live_pins(&self) -> i32 {
        self.pins.load(Ordering::SeqCst)
    }
}

impl GuestMemory for RegionMem {
    fn read_bytes(&self, addr: u64, buf: &mut [u8]) -> Result<(), PassthroughError> {
        self.inner.read_bytes(addr, buf)
    }
    fn write_bytes(&self, addr: u64, data: &[u8]) -> Result<(), PassthroughError> {
        self.inner.write_bytes(addr, data)
    }
    fn pin_backing(&self, addr: u64, len: u64, _write: bool) -> Result<GuestPin, PassthroughError> {
        let (start, run) = self
            .runs
            .iter()
            .find(|(start, run)| addr >= *start && addr + len <= start + run.len)
            .ok_or_else(|| PassthroughError::InvalidArgument("not one extent run".into()))?;
        let short = if self.short.load(Ordering::SeqCst) {
            0x1000
        } else {
            0
        };
        let extent = ExtentRun {
            offset: run.offset + (addr - start),
            len: len - short,
            ..*run
        };
        self.pins.fetch_add(1, Ordering::SeqCst);
        let pins = self.pins.clone();
        Ok(GuestPin::new(extent, AddressSpaceId(3), move || {
            pins.fetch_sub(1, Ordering::SeqCst);
        }))
    }
}

struct Os {
    rig: Rig,
    mem: RegionMem,
    client: u32,
}

impl Os {
    fn new() -> Self {
        let rig = Rig::new();
        let client = rig.client();
        rig.proxy.with_object_tree_mut(|t| {
            t.alloc_object(
                RmClientHandle(client),
                RmObjectHandle(client),
                RmObjectHandle(DEVICE),
                RmObjectKind::Device {
                    virtual_gpu_index: 0,
                },
            )
            .unwrap();
        });
        Self {
            rig,
            mem: RegionMem::new(),
            client,
        }
    }

    fn alloc_on(
        &self,
        fd: &PassthroughFd,
        new: u32,
        addr: u64,
        limit: u64,
        flags: u32,
    ) -> (Result<i32, PassthroughError>, NvIoctlNvos02ParametersWithFd) {
        let p = NvIoctlNvos02ParametersWithFd {
            params: Nvos02Parameters {
                h_root: NvHandle(self.client),
                h_object_parent: NvHandle(DEVICE),
                h_object_new: NvHandle(new),
                h_class: c::NV01_MEMORY_SYSTEM_OS_DESCRIPTOR,
                flags,
                p_memory: NvP64(addr),
                limit,
                status: 0,
            },
            fd: 1234,
        };
        self.mem.write_bytes(A, &p.to_bytes()).unwrap();
        let req = nv_iowr(c::NV_ESC_RM_ALLOC_MEMORY, SIZE);
        let ret = self
            .rig
            .proxy
            .ioctl(IoctlCaller::Guest, fd.guest_fd, req, A, SIZE, &self.mem);
        let mut out = vec![0u8; SIZE];
        self.mem.read_bytes(A, &mut out).unwrap();
        (
            ret,
            NvIoctlNvos02ParametersWithFd::from_bytes(&out).unwrap(),
        )
    }

    fn alloc(&self, new: u32, addr: u64, limit: u64) -> (Result<i32, PassthroughError>, u32) {
        let (ret, out) = self.alloc_on(&self.rig.ctl, new, addr, limit, 0);
        (ret, out.params.status)
    }

    fn maps(&self) -> Vec<(ExtentRun, Prot)> {
        let maps = self.rig.driver().maps.lock().unwrap();
        maps.values().map(|&(e, p, _)| (e, p)).collect()
    }

    fn kind(&self, object: u32) -> Option<RmObjectKind> {
        self.rig.proxy.with_object_tree(|t| {
            t.get(RmClientHandle(self.client), RmObjectHandle(object))
                .map(|n| n.kind)
        })
    }
}

#[test]
fn the_driver_pins_the_brokers_mapping_of_the_backing_extent() {
    let os = Os::new();
    let (ret, out) = os.alloc_on(&os.rig.ctl, 0x7101, RUN + 0x1000, 0x2FFF, 0);
    assert_eq!((ret, out.params.status), (Ok(0), 0));
    // The guest gets its own address and descriptor back.
    assert_eq!((out.params.p_memory.0, out.fd), (RUN + 0x1000, 1234));

    let extent = ExtentRun {
        region: RegionId(7),
        offset: 0x3000,
        len: 0x3000,
    };
    assert_eq!(os.maps(), [(extent, Prot::READ.union(Prot::WRITE))]);
    let seen = NvIoctlNvos02ParametersWithFd::from_bytes(&os.rig.last_seen().block).unwrap();
    assert!(
        seen.params.p_memory.0 >= MAP_BASE,
        "{:#x}",
        seen.params.p_memory.0
    );
    assert_eq!(seen.fd, -1);
    assert!(matches!(
        os.kind(0x7101),
        Some(RmObjectKind::HostPinnedMemory { .. })
    ));
    assert_eq!(os.rig.proxy.os_descriptor_mappings(), 1);

    // A read-only pin is mapped read-only.
    let ro = c::NVOS02_FLAGS_ALLOC_USER_READ_ONLY_YES << c::NVOS02_FLAGS_ALLOC_USER_READ_ONLY_SHIFT;
    let (ret, _) = os.alloc_on(&os.rig.ctl, 0x7102, RUN + 0x4000, 0xFFF, ro);
    assert_eq!(ret, Ok(0));
    assert!(os.maps().contains(&(
        ExtentRun {
            region: RegionId(8),
            offset: 0,
            len: 0x1000
        },
        Prot::READ
    )));
}

#[test]
fn free_of_the_object_or_its_ancestors_or_close_of_the_descriptor_unmaps() {
    let os = Os::new();
    assert_eq!(os.alloc(0x7101, RUN, 0xFFF), (Ok(0), 0));
    assert_eq!(os.maps().len(), 1);
    assert_eq!(os.rig.free(os.client, 0x7101), (Ok(0), 0));
    assert!(os.maps().is_empty());

    // The device's teardown takes the descriptor with it.
    assert_eq!(os.alloc(0x7102, RUN, 0xFFF), (Ok(0), 0));
    assert_eq!(os.rig.free(os.client, DEVICE), (Ok(0), 0));
    assert!(os.maps().is_empty());
    assert_eq!(os.kind(0x7102), None);

    // So does the client's.
    os.rig.proxy.with_object_tree_mut(|t| {
        t.alloc_object(
            RmClientHandle(os.client),
            RmObjectHandle(os.client),
            RmObjectHandle(DEVICE),
            RmObjectKind::Device {
                virtual_gpu_index: 0,
            },
        )
        .unwrap();
    });
    assert_eq!(os.alloc(0x7103, RUN, 0xFFF), (Ok(0), 0));
    assert_eq!(os.rig.free(os.client, os.client), (Ok(0), 0));
    assert!(os.maps().is_empty());

    assert_eq!(os.mem.live_pins(), 0);

    // The driver frees the object when the descriptor owning its client closes, not the
    // one the allocation went through.
    let os = Os::new();
    let ctl2 = os.rig.proxy.open_ctl(2).unwrap();
    assert_eq!(os.alloc_on(&ctl2, 0x7104, RUN, 0xFFF, 0).0, Ok(0));
    assert_eq!((os.maps().len(), os.mem.live_pins()), (1, 1));
    os.rig.proxy.close_fd(ctl2.guest_fd).unwrap();
    assert_eq!((os.maps().len(), os.mem.live_pins()), (1, 1));
    os.rig.proxy.close_fd(os.rig.ctl.guest_fd).unwrap();
    assert_eq!((os.maps().len(), os.mem.live_pins()), (0, 0));
    assert_eq!(os.rig.proxy.os_descriptor_mappings(), 0);
    assert_eq!(os.kind(os.client), None);
    assert_eq!(os.rig.proxy.with_pinned_extents(|t| t.pin_count()), 0);
}

#[test]
fn the_pin_is_tracked_and_held_until_the_last_duplicate_is_freed() {
    use rvisor_warden_gpu::abi::structs::Nvos55Parameters;
    let os = Os::new();
    assert_eq!(os.alloc(0x7101, RUN + 0x1000, 0x1FFF), (Ok(0), 0));
    let pin = os
        .rig
        .proxy
        .with_pinned_extents(|t| t.iter().copied().collect::<Vec<_>>());
    assert_eq!(pin.len(), 1);
    assert_eq!(pin[0].rm_owner, Some((os.client, 0x7101)));
    assert_eq!(pin[0].address_space, AddressSpaceId(3));
    assert_eq!(
        (pin[0].guest_range.start, pin[0].guest_range.len),
        (RUN + 0x1000, 0x2000)
    );
    assert_eq!(pin[0].owner_fd, os.rig.ctl.broker_fd);
    assert!(matches!(
        os.kind(0x7101),
        Some(RmObjectKind::HostPinnedMemory { pin_id }) if pin_id == pin[0].id
    ));

    // A duplicate keeps the driver's memory, so the pin outlives the original.
    let dup = Nvos55Parameters {
        h_client: NvHandle(os.client),
        h_parent: NvHandle(DEVICE),
        h_object: NvHandle(0x7102),
        h_client_src: NvHandle(os.client),
        h_object_src: NvHandle(0x7101),
        ..Default::default()
    };
    os.mem.write_bytes(A, &dup.to_bytes()).unwrap();
    let n = Nvos55Parameters::SIZE;
    let req = nv_iowr(c::NV_ESC_RM_DUP_OBJECT, n);
    let ret = os
        .rig
        .proxy
        .ioctl(IoctlCaller::Guest, os.rig.ctl.guest_fd, req, A, n, &os.mem);
    assert_eq!(ret, Ok(0));
    assert_eq!(os.rig.free(os.client, 0x7101), (Ok(0), 0));
    assert_eq!((os.maps().len(), os.mem.live_pins()), (1, 1));
    assert_eq!(os.rig.proxy.with_pinned_extents(|t| t.pin_count()), 1);
    assert_eq!(os.rig.free(os.client, 0x7102), (Ok(0), 0));
    assert_eq!((os.maps().len(), os.mem.live_pins()), (0, 0));
    assert_eq!(os.rig.proxy.with_pinned_extents(|t| t.pin_count()), 0);
}

#[test]
fn a_pin_that_does_not_cover_the_range_is_refused() {
    let os = Os::new();
    os.mem.short.store(true, Ordering::SeqCst);
    let before = os.rig.dispatched();
    assert!(os.alloc(0x7101, RUN, 0x1FFF).0.is_err());
    assert_eq!(os.rig.dispatched(), before);
    assert_eq!((os.maps().len(), os.mem.live_pins()), (0, 0));
    assert_eq!(os.rig.proxy.with_pinned_extents(|t| t.pin_count()), 0);
}

#[test]
fn ranges_the_driver_or_the_proxy_refuses_leave_nothing_mapped() {
    let os = Os::new();
    let before = os.rig.dispatched();
    // As the driver answers them (gVisor `pinOSDescriptor`).
    assert_eq!(
        os.alloc(0, RUN, 0xFFF),
        (Ok(0), c::NV_ERR_INVALID_OBJECT_HANDLE)
    );
    assert_eq!(
        os.alloc(0x7101, RUN + 8, 0xFFF),
        (Ok(0), c::NV_ERR_NOT_SUPPORTED)
    );
    assert_eq!(
        os.alloc(0x7101, RUN, u64::MAX),
        (Ok(0), c::NV_ERR_INVALID_LIMIT)
    );
    assert_eq!(
        os.alloc(0x7101, RUN, u64::MAX - 1),
        (Ok(0), c::NV_ERR_INVALID_ADDRESS)
    );
    // Two extent runs, or memory no region backs.
    assert!(os.alloc(0x7101, RUN + 0x3000, 0x1FFF).0.is_err());
    assert!(os.alloc(0x7101, MEM_BASE, 0xFFF).0.is_err());
    assert_eq!(os.rig.dispatched(), before);
    assert!(os.maps().is_empty());

    // A driver status or an ioctl error unmaps too.
    os.rig.hook(|req, buf| {
        ((req & 0xFF) as u32 == c::NV_ESC_RM_ALLOC_MEMORY).then(|| {
            let status = core::mem::offset_of!(Nvos02Parameters, status);
            buf[status..status + 4].copy_from_slice(&0x1Fu32.to_le_bytes());
            0
        })
    });
    assert_eq!(os.alloc(0x7101, RUN, 0xFFF), (Ok(0), 0x1F));
    os.rig.hook(|_, _| Some(-14));
    assert_eq!(os.alloc(0x7101, RUN, 0xFFF).0, Ok(-14));
    assert!(os.maps().is_empty());
    assert_eq!(os.kind(0x7101), None);
    assert_eq!(os.mem.live_pins(), 0);
    assert_eq!(os.rig.proxy.with_pinned_extents(|t| t.pin_count()), 0);
}

/// A duplicate in a client another descriptor owns keeps the driver's memory, and so the
/// pin, after the descriptor of the allocating client closes.
#[test]
fn a_duplicate_under_another_descriptor_keeps_the_pin_when_the_first_closes() {
    use rvisor_warden_gpu::abi::structs::{Nvos55Parameters, Nvos64Parameters};
    let os = Os::new();
    let rig = &os.rig;
    assert_eq!(os.alloc(0x7101, RUN, 0xFFF), (Ok(0), 0));

    // Client C2 on a second control descriptor.
    let ctl2 = rig.proxy.open_ctl(2).unwrap();
    rig.put(A, &Nvos64Parameters::default().to_bytes());
    let req = nv_iowr(c::NV_ESC_RM_ALLOC, 48);
    let ret = rig
        .proxy
        .ioctl(IoctlCaller::Guest, ctl2.guest_fd, req, A, 48, &rig.mem);
    assert_eq!(ret, Ok(0));
    let c2 = Nvos64Parameters::from_bytes(&rig.get(A, 48))
        .unwrap()
        .h_object_new
        .0;

    let dup = Nvos55Parameters {
        h_client: NvHandle(c2),
        h_parent: NvHandle(c2),
        h_object: NvHandle(0x7202),
        h_client_src: NvHandle(os.client),
        h_object_src: NvHandle(0x7101),
        ..Default::default()
    };
    rig.put(A, &dup.to_bytes());
    let n = Nvos55Parameters::SIZE;
    let req = nv_iowr(c::NV_ESC_RM_DUP_OBJECT, n);
    assert_eq!(
        rig.proxy
            .ioctl(IoctlCaller::Guest, ctl2.guest_fd, req, A, n, &rig.mem),
        Ok(0)
    );

    rig.proxy.close_fd(rig.ctl.guest_fd).unwrap();
    assert_eq!(os.kind(0x7101), None);
    let dup_kind = rig.proxy.with_object_tree(|t| {
        t.get(RmClientHandle(c2), RmObjectHandle(0x7202))
            .map(|n| n.kind)
    });
    assert!(matches!(
        dup_kind,
        Some(RmObjectKind::HostPinnedMemory { .. })
    ));
    assert_eq!((os.maps().len(), os.mem.live_pins()), (1, 1));
    assert_eq!(rig.proxy.with_pinned_extents(|t| t.pin_count()), 1);

    // The last handle goes with C2's descriptor.
    rig.proxy.close_fd(ctl2.guest_fd).unwrap();
    assert_eq!((os.maps().len(), os.mem.live_pins()), (0, 0));
    assert_eq!(rig.proxy.with_pinned_extents(|t| t.pin_count()), 0);
}
