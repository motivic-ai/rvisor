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
    fn pin_backing_runs(
        &self,
        addr: u64,
        len: u64,
        _write: bool,
    ) -> Result<Vec<GuestPin>, PassthroughError> {
        let end = addr
            .checked_add(len)
            .ok_or_else(|| PassthroughError::InvalidArgument("range overflow".into()))?;
        let short = if self.short.load(Ordering::SeqCst) {
            0x1000
        } else {
            0
        };
        let mut out = Vec::new();
        let mut cur = addr;
        while cur < end {
            let Some(&(start, run)) = self
                .runs
                .iter()
                .find(|&&(start, run)| cur >= start && cur < start + run.len)
            else {
                return Err(PassthroughError::InvalidArgument(
                    "guest range not backed by regions".into(),
                ));
            };
            let take = (start + run.len).min(end) - cur;
            let is_last = cur + take == end;
            let adj_len = if is_last && short > 0 && take > short {
                take - short
            } else if is_last && short > 0 {
                // Drop a whole trailing page by returning 0-len or reducing previous; here
                // shorten the first run if `take <= short` so total_extent_len < len.
                0
            } else {
                take
            };
            if adj_len == 0 {
                break;
            }
            let extent = ExtentRun {
                offset: run.offset + (cur - start),
                len: adj_len,
                ..run
            };
            self.pins.fetch_add(1, Ordering::SeqCst);
            let pins = self.pins.clone();
            out.push(GuestPin::new(extent, AddressSpaceId(3), move || {
                pins.fetch_sub(1, Ordering::SeqCst);
            }));
            cur += take;
        }
        if out.is_empty() {
            return Err(PassthroughError::InvalidArgument(
                "no backing extents pinned".into(),
            ));
        }
        Ok(out)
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

    fn maps(&self) -> Vec<(Vec<ExtentRun>, Prot)> {
        let maps = self.rig.driver().maps.lock().unwrap();
        maps.values().map(|(e, p, _)| (e.clone(), *p)).collect()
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
    assert_eq!(os.maps(), [(vec![extent], Prot::READ.union(Prot::WRITE))]);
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
        vec![ExtentRun {
            region: RegionId(8),
            offset: 0,
            len: 0x1000
        }],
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
    // Memory no region backs, or a range that runs off the end of backed regions.
    assert!(os.alloc(0x7101, RUN + 0x7000, 0x1FFF).0.is_err());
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

#[test]
fn multi_extent_os_descriptor_pins_all_runs_maps_contiguously_and_releases_on_free_and_dup() {
    use rvisor_warden_gpu::abi::structs::Nvos55Parameters;

    let os = Os::new();
    // Range `[RUN + 0x3000, RUN + 0x5000)` spans 1 page of region 7 (offset 0x5000)
    // and 1 page of region 8 (offset 0).
    let (ret, out) = os.alloc_on(&os.rig.ctl, 0x7101, RUN + 0x3000, 0x1FFF, 0);
    assert_eq!((ret, out.params.status), (Ok(0), 0));
    assert_eq!((out.params.p_memory.0, out.fd), (RUN + 0x3000, 1234));

    let expected_runs = vec![
        ExtentRun {
            region: RegionId(7),
            offset: 0x5000,
            len: 0x1000,
        },
        ExtentRun {
            region: RegionId(8),
            offset: 0,
            len: 0x1000,
        },
    ];
    assert_eq!(os.maps(), [(expected_runs, Prot::READ.union(Prot::WRITE))]);
    assert_eq!(os.rig.proxy.os_descriptor_mappings(), 1);
    assert_eq!(os.mem.live_pins(), 2);

    // Both extent runs are registered in PinnedExtentTracker with contiguous guest ranges.
    let mut tracked = os
        .rig
        .proxy
        .with_pinned_extents(|t| t.iter().copied().collect::<Vec<_>>());
    tracked.sort_by_key(|p| p.guest_range.start);
    assert_eq!(tracked.len(), 2);
    assert_eq!(
        (tracked[0].guest_range.start, tracked[0].guest_range.len),
        (RUN + 0x3000, 0x1000)
    );
    assert_eq!(tracked[0].extent.region, RegionId(7));
    assert_eq!(tracked[0].rm_owner, Some((os.client, 0x7101)));
    assert_eq!(
        (tracked[1].guest_range.start, tracked[1].guest_range.len),
        (RUN + 0x4000, 0x1000)
    );
    assert_eq!(tracked[1].extent.region, RegionId(8));
    assert_eq!(tracked[1].rm_owner, Some((os.client, 0x7101)));
    assert!(matches!(
        os.kind(0x7101),
        Some(RmObjectKind::HostPinnedMemory { pin_id }) if pin_id == tracked[0].id
    ));

    // Duplicate holds BOTH extent pins and the single contiguous broker mapping until freed.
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
    assert_eq!(
        os.rig
            .proxy
            .ioctl(IoctlCaller::Guest, os.rig.ctl.guest_fd, req, A, n, &os.mem),
        Ok(0)
    );
    assert_eq!(os.rig.free(os.client, 0x7101), (Ok(0), 0));
    assert_eq!((os.maps().len(), os.mem.live_pins()), (1, 2));
    assert_eq!(os.rig.proxy.with_pinned_extents(|t| t.pin_count()), 2);

    assert_eq!(os.rig.free(os.client, 0x7102), (Ok(0), 0));
    assert_eq!((os.maps().len(), os.mem.live_pins()), (0, 0));
    assert_eq!(os.rig.proxy.with_pinned_extents(|t| t.pin_count()), 0);
    assert_eq!(os.rig.proxy.os_descriptor_mappings(), 0);
}

#[test]
fn multi_extent_rollback_on_driver_error_and_short_total_leaves_zero_pins() {
    let os = Os::new();
    // Short second extent run is rejected before dispatch with zero leaked pins.
    os.mem.short.store(true, Ordering::SeqCst);
    let before = os.rig.dispatched();
    assert!(os.alloc(0x7101, RUN + 0x3000, 0x2FFF).0.is_err());
    assert_eq!(os.rig.dispatched(), before);
    assert_eq!((os.maps().len(), os.mem.live_pins()), (0, 0));
    assert_eq!(os.rig.proxy.with_pinned_extents(|t| t.pin_count()), 0);

    // Driver returning a non-zero RM status rolls back BOTH pins and the scatter mapping.
    os.mem.short.store(false, Ordering::SeqCst);
    os.rig.hook(|req, buf| {
        ((req & 0xFF) as u32 == c::NV_ESC_RM_ALLOC_MEMORY).then(|| {
            let status = core::mem::offset_of!(Nvos02Parameters, status);
            buf[status..status + 4].copy_from_slice(&0x1Fu32.to_le_bytes());
            0
        })
    });
    assert_eq!(os.alloc(0x7101, RUN + 0x3000, 0x1FFF), (Ok(0), 0x1F));
    assert_eq!((os.maps().len(), os.mem.live_pins()), (0, 0));
    assert_eq!(os.rig.proxy.with_pinned_extents(|t| t.pin_count()), 0);
    assert_eq!(os.rig.proxy.os_descriptor_mappings(), 0);
}

#[cfg(target_os = "linux")]
mod linux_broker {
    use super::*;
    use std::fs::{File, OpenOptions};
    use std::io::Write;
    use std::os::fd::AsFd;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::AtomicU64;
    use std::thread;

    use rvisor_warden_gpu::abi::structs::{
        Nv0000CtrlGpuGetIdInfoV2Params, Nv0080AllocParameters, Nv2080AllocParameters,
        NvIoctlCardInfo, NvIoctlRegisterFd, Nvos00Parameters, Nvos54Parameters, Nvos64Parameters,
    };
    use rvisor_warden_gpu::abi::{DriverAbi, DriverVersion};
    use rvisor_warden_gpu::broker_transport::GpuioBrokerTransport;
    use rvisor_warden_gpu::nvidia::{GpuUuid, HostGpuConfig, NvidiaProxy, VIRTUAL_GPU_ID_BASE};
    use rvisor_warden_gpu::passthrough::{BrokerTransport, CapabilityMask};
    use rvisor_warden_gpuio::{BrokerClient, BrokerConfig, BrokerServer};

    static DIR_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(prefix: &str) -> Self {
            let n = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir()
                .join(format!("rvisor-osdesc-{prefix}-{}-{n}", std::process::id()));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn join(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct ShmFile(PathBuf);
    impl ShmFile {
        fn create(tag: &str, fill: u8, len: usize) -> (Self, File) {
            let n = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let base = if Path::new("/dev/shm").is_dir() {
                PathBuf::from("/dev/shm")
            } else {
                std::env::temp_dir()
            };
            let path = base.join(format!(
                "rvisor-osdesc-{tag}-{}-{n}.bin",
                std::process::id()
            ));
            let mut f = OpenOptions::new()
                .create_new(true)
                .read(true)
                .write(true)
                .open(&path)
                .unwrap();
            let chunk = vec![fill; 64 * 1024];
            let mut rem = len;
            while rem > 0 {
                let n = rem.min(chunk.len());
                f.write_all(&chunk[..n]).unwrap();
                rem -= n;
            }
            f.sync_data().unwrap();
            (Self(path), f)
        }
    }
    impl Drop for ShmFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    struct TwoRunMem {
        inner: AtomicGuestMemory,
        pin_va: u64,
        runs: Vec<ExtentRun>,
        live_pins: Arc<AtomicI32>,
    }

    impl GuestMemory for TwoRunMem {
        fn read_bytes(&self, addr: u64, buf: &mut [u8]) -> Result<(), PassthroughError> {
            self.inner.read_bytes(addr, buf)
        }
        fn write_bytes(&self, addr: u64, data: &[u8]) -> Result<(), PassthroughError> {
            self.inner.write_bytes(addr, data)
        }
        fn pin_backing_runs(
            &self,
            addr: u64,
            len: u64,
            _write: bool,
        ) -> Result<Vec<GuestPin>, PassthroughError> {
            let total: u64 = self.runs.iter().map(|r| r.len).sum();
            if addr != self.pin_va || len != total {
                return Err(PassthroughError::InvalidArgument(
                    "unexpected multi-extent pin range".into(),
                ));
            }
            let mut out = Vec::with_capacity(self.runs.len());
            for &run in &self.runs {
                self.live_pins.fetch_add(1, Ordering::SeqCst);
                let live = self.live_pins.clone();
                out.push(GuestPin::new(run, AddressSpaceId(9), move || {
                    live.fetch_sub(1, Ordering::SeqCst);
                }));
            }
            Ok(out)
        }
    }

    #[test]
    fn real_broker_multi_extent_scatter_and_live_nvidia_os_descriptor() {
        let dir = TempDir::new("scatter-live");
        let sock = dir.join("broker.sock");
        let mut cfg = BrokerConfig::new(&sock);
        cfg.arena_base = 0x5200_0000_0000;
        cfg.arena_size = 2 * 1024 * 1024;
        cfg.workers = 2;
        cfg.allowed_prefixes = vec![
            "/dev/nvidiactl".into(),
            "/dev/nvidia0".into(),
            "/dev/null".into(),
        ];

        let server = BrokerServer::bind(cfg).unwrap();
        let server_thread = thread::spawn(move || server.run().unwrap());

        let client = BrokerClient::connect(&sock).unwrap();
        let transport = GpuioBrokerTransport::from_client(client);

        let extent_len: usize = 1024 * 1024; // 1 MiB per /dev/shm file => 2 MiB total
        let (_shm1_guard, shm1) = ShmFile::create("run1", 0xA5, extent_len);
        let (_shm2_guard, shm2) = ShmFile::create("run2", 0x5A, extent_len);
        let bfd1 = transport.import_borrowed_fd(shm1.as_fd()).unwrap();
        let bfd2 = transport.import_borrowed_fd(shm2.as_fd()).unwrap();
        transport.register_region_fd(RegionId(101), bfd1);
        transport.register_region_fd(RegionId(102), bfd2);

        let runs = vec![
            ExtentRun {
                region: RegionId(101),
                offset: 0,
                len: extent_len as u64,
            },
            ExtentRun {
                region: RegionId(102),
                offset: 0,
                len: extent_len as u64,
            },
        ];

        // 1. Always verify broker-level scatter map/unmap via GpuioBrokerTransport.
        let mapping = transport
            .map_transient_runs(&runs, Prot::READ.union(Prot::WRITE))
            .unwrap();
        assert_eq!(mapping.len, (2 * extent_len) as u64);
        assert_eq!(transport.get_state().unwrap().transient_mapping_count, 1);
        transport.unmap_transient(mapping.id).unwrap();
        assert_eq!(transport.get_state().unwrap().transient_mapping_count, 0);

        // 2. On hosts with real NVIDIA hardware (or when RVISOR_REQUIRE_NVIDIA=1),
        //    pin BOTH 1 MiB /dev/shm extents into a single 2 MiB live
        //    NV01_MEMORY_SYSTEM_OS_DESCRIPTOR on nvidia.ko and verify clean teardown.
        let require_nvidia = std::env::var("RVISOR_REQUIRE_NVIDIA").as_deref() == Ok("1");
        let has_nvidia = Path::new("/dev/nvidiactl").exists() && Path::new("/dev/nvidia0").exists();
        if require_nvidia {
            assert!(
                has_nvidia,
                "RVISOR_REQUIRE_NVIDIA=1 but /dev/nvidiactl or /dev/nvidia0 is missing"
            );
        }
        if has_nvidia {
            let driver_ver = std::fs::read_to_string("/proc/driver/nvidia/version")
                .ok()
                .and_then(|s| {
                    s.split_whitespace()
                        .find(|tok| tok.chars().filter(|&c| c == '.').count() == 2)
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| "580.196.11".to_owned());
            let host_ver = DriverVersion::parse(&driver_ver).unwrap();
            let abi = DriverAbi::for_version(host_ver, true).unwrap_or_else(|_| {
                let newest = DriverAbi::version_nodes()
                    .iter()
                    .map(|n| n.version)
                    .filter(|n| n.major == host_ver.major)
                    .max()
                    .expect("matching major-branch ABI profile");
                DriverAbi::for_version(newest, true).unwrap()
            });

            // Query host RM gpu_id for minor 0 via NV_ESC_CARD_INFO on /dev/nvidiactl.
            let probe_ctl = transport.open_device("/dev/nvidiactl", 2).unwrap();
            let mut cards_buf = vec![0u8; 32 * NvIoctlCardInfo::SIZE];
            assert_eq!(
                transport
                    .ioctl(
                        probe_ctl,
                        nv_iowr(c::NV_ESC_CARD_INFO, cards_buf.len()),
                        0,
                        &mut cards_buf,
                    )
                    .unwrap(),
                0,
                "NV_ESC_CARD_INFO probe failed"
            );
            transport.close_fd(probe_ctl).unwrap();
            let rm_gpu_id = (0..32)
                .filter_map(|i| {
                    NvIoctlCardInfo::from_bytes(
                        &cards_buf[i * NvIoctlCardInfo::SIZE..(i + 1) * NvIoctlCardInfo::SIZE],
                    )
                    .ok()
                })
                .find(|card| card.valid != 0 && card.minor_number == 0)
                .expect("NV_ESC_CARD_INFO entry matching minor 0")
                .gpu_id;

            let host_cfg = HostGpuConfig {
                host_minor: 0,
                host_gpu_id: rm_gpu_id,
                pci_domain: 0,
                pci_bus: 0,
                pci_slot: 0,
                pci_function: 0,
                pci_vendor_id: 0x10de,
                pci_device_id: 0,
                model_name: "NVIDIA GPU".into(),
                driver_version: driver_ver,
                uuid: GpuUuid([0; 16]),
                total_vram_bytes: 0,
                mig_slice: None,
                guest_uuid: None,
                guest_pci: None,
            };
            let proxy = NvidiaProxy::with_driver_abi(
                transport,
                vec![host_cfg],
                CapabilityMask::DEFAULT_COMPUTE,
                abi,
            );

            let ctl = proxy.open_ctl(2).unwrap();
            let gpu = proxy.open_gpu(0, 2).unwrap();

            let pin_va = MEM_BASE + 0x2_0000;
            let live_pins = Arc::new(AtomicI32::new(0));
            let mem = TwoRunMem {
                inner: AtomicGuestMemory::new(MEM_BASE, MEM_LEN),
                pin_va,
                runs: runs.clone(),
                live_pins: live_pins.clone(),
            };

            // Register ctl_fd on /dev/nvidia0.
            let reg = NvIoctlRegisterFd {
                ctl_fd: ctl.guest_fd.0 as i32,
            };
            mem.write_bytes(A, &reg.to_bytes()).unwrap();
            assert_eq!(
                proxy
                    .ioctl(
                        IoctlCaller::Guest,
                        gpu.guest_fd,
                        nv_iowr(c::NV_ESC_REGISTER_FD, NvIoctlRegisterFd::SIZE),
                        A,
                        NvIoctlRegisterFd::SIZE,
                        &mem,
                    )
                    .unwrap(),
                0
            );

            // Allocate RM root client.
            let root_req = Nvos64Parameters {
                h_class: c::NV01_ROOT_CLIENT.raw(),
                ..Default::default()
            };
            mem.write_bytes(A, &root_req.to_bytes()).unwrap();
            assert_eq!(
                proxy
                    .ioctl(
                        IoctlCaller::Guest,
                        ctl.guest_fd,
                        nv_iowr(c::NV_ESC_RM_ALLOC, Nvos64Parameters::SIZE),
                        A,
                        Nvos64Parameters::SIZE,
                        &mem,
                    )
                    .unwrap(),
                0
            );
            let mut out = vec![0u8; Nvos64Parameters::SIZE];
            mem.read_bytes(A, &mut out).unwrap();
            let root_rep = Nvos64Parameters::from_bytes(&out).unwrap();
            assert_eq!(root_rep.status, 0);
            let h_client = root_rep.h_object_new.0;

            // Populate device_instances via GET_ID_INFO_V2, then allocate Device + SubDevice.
            let b_addr = A + 0x1000;
            let id_req = Nv0000CtrlGpuGetIdInfoV2Params {
                gpu_id: VIRTUAL_GPU_ID_BASE,
                ..Default::default()
            };
            mem.write_bytes(b_addr, &id_req.to_bytes()).unwrap();
            let ctrl_id = Nvos54Parameters {
                h_client: NvHandle(h_client),
                h_object: NvHandle(h_client),
                cmd: c::NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2,
                flags: 0,
                params: NvP64(b_addr),
                params_size: Nv0000CtrlGpuGetIdInfoV2Params::SIZE as u32,
                status: 0,
            };
            mem.write_bytes(A, &ctrl_id.to_bytes()).unwrap();
            assert_eq!(
                proxy
                    .ioctl(
                        IoctlCaller::Guest,
                        ctl.guest_fd,
                        nv_iowr(c::NV_ESC_RM_CONTROL, Nvos54Parameters::SIZE),
                        A,
                        Nvos54Parameters::SIZE,
                        &mem,
                    )
                    .unwrap(),
                0
            );

            const H_DEV: u32 = 0x0001_0001;
            const H_SUBDEV: u32 = 0x0001_0002;
            const H_OSDESC: u32 = 0x0001_0003;

            let dev_p = Nv0080AllocParameters::default();
            mem.write_bytes(b_addr, &dev_p.to_bytes()).unwrap();
            let dev_alloc = Nvos64Parameters {
                h_root: NvHandle(h_client),
                h_object_parent: NvHandle(h_client),
                h_object_new: NvHandle(H_DEV),
                h_class: c::NV01_DEVICE_0.raw(),
                p_alloc_parms: NvP64(b_addr),
                params_size: Nv0080AllocParameters::SIZE as u32,
                ..Default::default()
            };
            mem.write_bytes(A, &dev_alloc.to_bytes()).unwrap();
            assert_eq!(
                proxy
                    .ioctl(
                        IoctlCaller::Guest,
                        ctl.guest_fd,
                        nv_iowr(c::NV_ESC_RM_ALLOC, Nvos64Parameters::SIZE),
                        A,
                        Nvos64Parameters::SIZE,
                        &mem,
                    )
                    .unwrap(),
                0
            );
            mem.read_bytes(A, &mut out).unwrap();
            assert_eq!(Nvos64Parameters::from_bytes(&out).unwrap().status, 0);

            let sub_p = Nv2080AllocParameters { sub_device_id: 0 };
            mem.write_bytes(b_addr, &sub_p.to_bytes()).unwrap();
            let sub_alloc = Nvos64Parameters {
                h_root: NvHandle(h_client),
                h_object_parent: NvHandle(H_DEV),
                h_object_new: NvHandle(H_SUBDEV),
                h_class: c::NV20_SUBDEVICE_0.raw(),
                p_alloc_parms: NvP64(b_addr),
                params_size: Nv2080AllocParameters::SIZE as u32,
                ..Default::default()
            };
            mem.write_bytes(A, &sub_alloc.to_bytes()).unwrap();
            assert_eq!(
                proxy
                    .ioctl(
                        IoctlCaller::Guest,
                        ctl.guest_fd,
                        nv_iowr(c::NV_ESC_RM_ALLOC, Nvos64Parameters::SIZE),
                        A,
                        Nvos64Parameters::SIZE,
                        &mem,
                    )
                    .unwrap(),
                0
            );
            mem.read_bytes(A, &mut out).unwrap();
            assert_eq!(Nvos64Parameters::from_bytes(&out).unwrap().status, 0);

            // Pin BOTH 1 MiB /dev/shm files contiguously into one 2 MiB OS-descriptor on nvidia.ko!
            let os_desc = NvIoctlNvos02ParametersWithFd {
                params: Nvos02Parameters {
                    h_root: NvHandle(h_client),
                    h_object_parent: NvHandle(H_DEV),
                    h_object_new: NvHandle(H_OSDESC),
                    h_class: c::NV01_MEMORY_SYSTEM_OS_DESCRIPTOR,
                    flags: 0x4000_1010,
                    p_memory: NvP64(pin_va),
                    limit: (2 * extent_len as u64) - 1,
                    status: 0,
                },
                fd: -1,
            };
            mem.write_bytes(A, &os_desc.to_bytes()).unwrap();
            assert_eq!(
                proxy
                    .ioctl(
                        IoctlCaller::Guest,
                        gpu.guest_fd,
                        nv_iowr(c::NV_ESC_RM_ALLOC_MEMORY, SIZE),
                        A,
                        SIZE,
                        &mem,
                    )
                    .unwrap(),
                0
            );
            let mut os_out = vec![0u8; SIZE];
            mem.read_bytes(A, &mut os_out).unwrap();
            let os_rep = NvIoctlNvos02ParametersWithFd::from_bytes(&os_out).unwrap();
            assert_eq!(
                os_rep.params.status, 0,
                "live nvidia.ko multi-extent NV01_MEMORY_SYSTEM_OS_DESCRIPTOR failed: 0x{:x}",
                os_rep.params.status
            );
            assert_eq!(os_rep.params.p_memory.0, pin_va);
            assert_eq!(proxy.os_descriptor_mappings(), 1);
            assert_eq!(live_pins.load(Ordering::SeqCst), 2);
            assert_eq!(proxy.with_pinned_extents(|t| t.pin_count()), 2);
            assert_eq!(
                proxy
                    .passthrough()
                    .broker()
                    .get_state()
                    .unwrap()
                    .transient_mapping_count,
                1
            );

            // Free the multi-extent OS-descriptor and verify full unpin + scatter unmap!
            let free_req = Nvos00Parameters {
                h_root: NvHandle(h_client),
                h_object_parent: NvHandle(H_DEV),
                h_object_old: NvHandle(H_OSDESC),
                status: 0,
            };
            mem.write_bytes(A, &free_req.to_bytes()).unwrap();
            assert_eq!(
                proxy
                    .ioctl(
                        IoctlCaller::Guest,
                        ctl.guest_fd,
                        nv_iowr(c::NV_ESC_RM_FREE, Nvos00Parameters::SIZE),
                        A,
                        Nvos00Parameters::SIZE,
                        &mem,
                    )
                    .unwrap(),
                0
            );
            assert_eq!(proxy.os_descriptor_mappings(), 0);
            assert_eq!(live_pins.load(Ordering::SeqCst), 0);
            assert_eq!(proxy.with_pinned_extents(|t| t.pin_count()), 0);
            assert_eq!(
                proxy
                    .passthrough()
                    .broker()
                    .get_state()
                    .unwrap()
                    .transient_mapping_count,
                0
            );

            proxy.close_fd(gpu.guest_fd).unwrap();
            proxy.close_fd(ctl.guest_fd).unwrap();
            eprintln!(
                "live_nvidia_multi_extent_os_desc: PASS (2 x 1 MiB /dev/shm scatter pinned and freed on nvidia.ko)"
            );
            drop(proxy);
        } else {
            drop(transport);
        }

        server_thread.join().unwrap();
    }
}
