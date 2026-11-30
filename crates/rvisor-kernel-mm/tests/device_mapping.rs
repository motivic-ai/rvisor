#![forbid(unsafe_code)]

//! Device mappings (`MmManager::mmap_device`, `MappingKind::Device`): eager platform
//! install, partial `munmap`, `MAP_FIXED` over them, `mprotect`, faults and guest copies,
//! `fork_cow` and teardown, with the hold released only after the platform unmap.

mod common;

use std::sync::{Arc, Mutex, Weak};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::mm::{MAP_ANONYMOUS, MAP_FIXED, MAP_PRIVATE, MAP_SHARED};
use rvisor_kernel_core::kind::AddressSpace;
use rvisor_kernel_core::{Access, CacheMode, Prot};
use rvisor_kernel_frames::{ExtentPool, PAGE_SIZE};
use rvisor_kernel_mm::{
    DeviceIo, DeviceMapping, DeviceRunInfo, FaultError, Madvise, MappingKind, MmError, MmManager,
};
use rvisor_kernel_table::{Handle, RegisteredThread};

use common::{MockPlatform, PlatformOpKind, mock_host};

const PAGE: u64 = PAGE_SIZE as u64;
const BASE: u64 = 0x0000_0000_2000_0000;
const DEVICE_ID: u32 = 7;
const DEVICE_OFFSET: u64 = 0x10_0000;
const RW: Prot = Prot(Prot::READ.0 | Prot::WRITE.0);

struct Env {
    _guard: std::sync::RwLockReadGuard<'static, ()>,
    platform: Arc<MockPlatform>,
    mm: MmManager<MockPlatform>,
    thread: RegisteredThread,
    space: Handle<AddressSpace>,
}

fn env() -> Env {
    let host = mock_host();
    let _guard = host.shared_guard();
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = MmManager::new_standalone(Arc::new(ExtentPool::new()), Arc::clone(&platform)).unwrap();
    let thread = mm.quiescence().register();
    let space = mm.create_address_space(&thread).unwrap();
    Env {
        _guard,
        platform,
        mm,
        thread,
        space,
    }
}

/// A mapping of [`DEVICE_ID`] and a [`Weak`] that dies with its hold.
fn device() -> (DeviceMapping, Weak<dyn Send + Sync>) {
    device_with_io(None)
}

fn device_with_io(io: Option<Arc<dyn DeviceIo>>) -> (DeviceMapping, Weak<dyn Send + Sync>) {
    let hold: Arc<dyn Send + Sync> = Arc::new(());
    let weak = Arc::downgrade(&hold);
    let map = DeviceMapping {
        device_id: DEVICE_ID,
        offset: DEVICE_OFFSET,
        cache_mode: CacheMode::Uncached,
        path: Some(Arc::from("/dev/test0")),
        io,
        hold,
    };
    (map, weak)
}

struct MockDeviceIo {
    data: Mutex<Vec<u8>>,
    fault_at: Option<u64>,
}

impl MockDeviceIo {
    fn new(len: usize) -> Arc<Self> {
        Arc::new(Self {
            data: Mutex::new(vec![0u8; len]),
            fault_at: None,
        })
    }

    fn with_fault_at(len: usize, fault_at: u64) -> Arc<Self> {
        Arc::new(Self {
            data: Mutex::new(vec![0u8; len]),
            fault_at: Some(fault_at),
        })
    }
}

impl DeviceIo for MockDeviceIo {
    fn read(&self, offset: u64, dst: &mut [u8]) -> Result<usize, i32> {
        let data = self.data.lock().unwrap();
        let off = usize::try_from(offset).map_err(|_| 14)?;
        let limit = self
            .fault_at
            .map_or(data.len(), |f| (f as usize).min(data.len()));
        if off >= limit {
            return Err(14);
        }
        let n = dst.len().min(limit - off);
        dst[..n].copy_from_slice(&data[off..off + n]);
        Ok(n)
    }

    fn write(&self, offset: u64, src: &[u8]) -> Result<usize, i32> {
        let mut data = self.data.lock().unwrap();
        let off = usize::try_from(offset).map_err(|_| 14)?;
        let limit = self
            .fault_at
            .map_or(data.len(), |f| (f as usize).min(data.len()));
        if off >= limit {
            return Err(14);
        }
        let n = src.len().min(limit - off);
        data[off..off + n].copy_from_slice(&src[..n]);
        Ok(n)
    }
}

impl Env {
    fn map(&self, pages: u64, prot: Prot, may_write: bool) -> Result<u64, MmError> {
        let (map, _) = device();
        self.map_with(pages, prot, may_write, map)
    }

    fn map_with(
        &self,
        pages: u64,
        prot: Prot,
        may_write: bool,
        map: DeviceMapping,
    ) -> Result<u64, MmError> {
        let flags = MAP_SHARED | MAP_FIXED;
        let (t, s) = (&self.thread, self.space);
        self.mm
            .mmap_device(t, s, BASE, pages * PAGE, prot, flags, may_write, map)
    }

    /// `(device offset, prot)` the platform maps at `va`, if a device page is there.
    fn device_page(&self, space: Handle<AddressSpace>, va: u64) -> Option<(u64, Prot)> {
        let pspace = self.mm.platform_space(space).unwrap();
        let page = self.platform.lookup_page(pspace, va)?;
        assert_eq!(page.device, Some(DEVICE_ID));
        Some((page.offset, page.prot))
    }

    fn kind_at(&self, space: Handle<AddressSpace>, va: u64) -> Option<MappingKind> {
        let vmas = self.mm.list_vmas(space).unwrap();
        vmas.iter()
            .find(|v| v.start <= va && va < v.end)
            .map(|v| v.kind)
    }

    fn runs(&self, space: Handle<AddressSpace>) -> Result<usize, MmError> {
        self.mm.device_mappings(space).map(|r| r.len())
    }
}

#[test]
fn device_mapping_listing_names_the_device_and_madvise_dontneed_leaves_it() {
    let e = env();
    let (map, hold) = device();
    e.map_with(2, RW, true, map).unwrap();
    let listed = e.mm.device_mappings(e.space).unwrap();
    let want = DeviceRunInfo {
        start: BASE,
        end: BASE + 2 * PAGE,
        device_id: DEVICE_ID,
        offset: DEVICE_OFFSET,
        path: Some(Arc::from("/dev/test0")),
    };
    assert_eq!(listed, vec![want]);
    assert_eq!(e.mm.has_device_mappings(e.space), Ok(true));

    // `MADV_DONTNEED` drops nothing of a device range: it stays mapped, hold and all.
    let (t, s) = (&e.thread, e.space);
    e.mm.madvise(t, s, BASE, 2 * PAGE, Madvise::DontNeed)
        .unwrap();
    assert_eq!(
        e.device_page(s, BASE + PAGE),
        Some((DEVICE_OFFSET + PAGE, RW))
    );
    assert!(hold.upgrade().is_some());
    assert_eq!(e.runs(s), Ok(1));
}

#[test]
fn device_mapping_fault_around_next_to_it_stays_out_of_it() {
    let e = env();
    e.map(2, RW, true).unwrap();
    // Anonymous VMAs right below and right above the device range.
    let anon = MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED;
    let (t, s) = (&e.thread, e.space);
    let below = BASE - 16 * PAGE;
    let above = BASE + 2 * PAGE;
    e.mm.mmap_anonymous(t, s, below, 16 * PAGE, RW, anon)
        .unwrap();
    e.mm.mmap_anonymous(t, s, above, 16 * PAGE, RW, anon)
        .unwrap();
    for va in [BASE - PAGE, above] {
        e.mm.handle_fault(s, va, Access::WRITE).unwrap();
    }
    for i in 0..2 {
        assert_eq!(
            e.device_page(s, BASE + i * PAGE),
            Some((DEVICE_OFFSET + i * PAGE, RW))
        );
    }
    let maps = e.platform.events();
    let device_end = BASE + 2 * PAGE;
    for ev in maps
        .iter()
        .filter(|ev| ev.kind == PlatformOpKind::Map && ev.region.is_some())
    {
        let end = ev.range.start + ev.range.len;
        assert!(
            end <= BASE || ev.range.start >= device_end,
            "fault-around into {ev:?}"
        );
    }
}

#[test]
fn device_mapping_map_fixed_race_between_two_device_maps_installs_one() {
    let e = env();
    let (first, first_hold) = device();
    let (mut second, second_hold) = device();
    second.offset = 0x90_0000;
    let (inside, entered) = std::sync::mpsc::channel();
    // While the first mapping is inside `Platform::map`, a second guest thread maps the
    // same range: it must wait for the first install and then replace it whole.
    e.platform.on_next_device_map(move || {
        inside.send(()).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
    });
    std::thread::scope(|scope| {
        let a = scope.spawn(|| e.map_with(2, RW, true, first));
        entered.recv().unwrap();
        let thread = e.mm.quiescence().register();
        let flags = MAP_SHARED | MAP_FIXED;
        let b = e.mm.mmap_device(
            &thread,
            e.space,
            BASE,
            2 * PAGE,
            Prot::READ,
            flags,
            true,
            second,
        );
        assert_eq!(b, Ok(BASE));
        assert_eq!(a.join().unwrap(), Ok(BASE));
    });
    assert_eq!(e.runs(e.space), Ok(1));
    assert!(
        first_hold.upgrade().is_none(),
        "the replaced mapping kept its hold"
    );
    assert!(second_hold.upgrade().is_some());
    assert_eq!(e.device_page(e.space, BASE), Some((0x90_0000, Prot::READ)));
    assert_eq!(
        e.device_page(e.space, BASE + PAGE),
        Some((0x90_0000 + PAGE, Prot::READ))
    );
}

#[test]
fn device_mapping_installs_eagerly_and_partial_munmap_keeps_the_rest() {
    let e = env();
    let (map, hold) = device();
    e.platform.take_events();
    assert_eq!(e.map_with(4, RW, true, map), Ok(BASE));

    // One `Platform::map` of the whole range, before any fault, at the device offset.
    let maps: Vec<_> = e
        .platform
        .take_events()
        .into_iter()
        .filter(|ev| ev.kind == PlatformOpKind::Map)
        .collect();
    assert_eq!(maps.len(), 1);
    assert_eq!((maps[0].range.start, maps[0].range.len), (BASE, 4 * PAGE));
    assert_eq!(maps[0].prot, Some(RW));
    for i in 0..4 {
        let want = (DEVICE_OFFSET + i * PAGE, RW);
        assert_eq!(e.device_page(e.space, BASE + i * PAGE), Some(want));
    }
    assert_eq!(e.kind_at(e.space, BASE), Some(MappingKind::Device));
    assert_eq!(e.runs(e.space), Ok(1));

    // Punch out the middle: the edges stay mapped at their own offsets.
    e.mm.munmap(&e.thread, e.space, BASE + PAGE, 2 * PAGE)
        .unwrap();
    assert_eq!(e.device_page(e.space, BASE + PAGE), None);
    assert_eq!(e.device_page(e.space, BASE + 2 * PAGE), None);
    let last = (DEVICE_OFFSET + 3 * PAGE, RW);
    assert_eq!(e.device_page(e.space, BASE + 3 * PAGE), Some(last));
    assert_eq!(e.runs(e.space), Ok(2));
    assert!(hold.upgrade().is_some(), "hold dropped while still mapped");

    e.mm.munmap(&e.thread, e.space, BASE, 4 * PAGE).unwrap();
    assert_eq!(e.device_page(e.space, BASE), None);
    assert_eq!(e.runs(e.space), Ok(0));
    assert!(hold.upgrade().is_none(), "hold outlived the last unmap");
}

#[test]
fn device_mapping_map_fixed_over_it_releases_and_replaces() {
    let e = env();
    let (map, hold) = device();
    e.map_with(2, RW, true, map).unwrap();
    let anon = MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED;
    e.mm.mmap_anonymous(&e.thread, e.space, BASE, PAGE, RW, anon)
        .unwrap();
    assert_eq!(e.kind_at(e.space, BASE), Some(MappingKind::Anonymous));
    let pspace = e.mm.platform_space(e.space).unwrap();
    assert!(e.platform.lookup_page(pspace, BASE).is_none());
    assert_eq!(
        e.device_page(e.space, BASE + PAGE),
        Some((DEVICE_OFFSET + PAGE, RW))
    );
    assert!(hold.upgrade().is_some());

    // A second device mapping over the rest replaces the first one entirely.
    let (map2, hold2) = device();
    e.map_with(2, Prot::READ, true, map2).unwrap();
    assert!(hold.upgrade().is_none());
    assert_eq!(
        e.device_page(e.space, BASE),
        Some((DEVICE_OFFSET, Prot::READ))
    );
    e.mm.destroy_address_space(&e.thread, e.space).unwrap();
    assert!(hold2.upgrade().is_none(), "teardown kept a hold");
}

#[test]
fn device_mapping_mprotect_never_widens_and_flags_are_checked() {
    let e = env();
    // Read-only descriptor: no `PROT_WRITE`, now or later; never `PROT_EXEC`.
    assert_eq!(e.map(2, RW, false), Err(MmError::PermissionDenied));
    let exec = Prot::READ.union(Prot::EXEC);
    assert_eq!(e.map(2, exec, true), Err(MmError::PermissionDenied));
    let (t, s) = (&e.thread, e.space);
    let (map, _) = device();
    let private = MAP_PRIVATE | MAP_FIXED;
    let res = e.mm.mmap_device(t, s, BASE, PAGE, RW, private, true, map);
    assert_eq!(res, Err(MmError::InvalidArgument));
    assert_eq!(e.kind_at(s, BASE), None, "a refused mmap left a VMA");

    e.map(2, Prot::READ, false).unwrap();
    assert_eq!(
        e.mm.mprotect(t, s, BASE, PAGE, RW),
        Err(MmError::PermissionDenied)
    );
    assert_eq!(
        e.mm.mprotect(t, s, BASE, PAGE, exec),
        Err(MmError::PermissionDenied)
    );
    assert_eq!(e.device_page(s, BASE), Some((DEVICE_OFFSET, Prot::READ)));

    // Narrowing goes to the platform, page-exact.
    e.mm.mprotect(t, s, BASE + PAGE, PAGE, Prot::NONE).unwrap();
    assert_eq!(e.device_page(s, BASE), Some((DEVICE_OFFSET, Prot::READ)));
    assert_eq!(
        e.device_page(s, BASE + PAGE),
        Some((DEVICE_OFFSET + PAGE, Prot::NONE))
    );

    let (map, _) = device();
    e.map_with(1, RW, true, map).unwrap();
    e.mm.mprotect(t, s, BASE, PAGE, Prot::READ).unwrap();
    e.mm.mprotect(t, s, BASE, PAGE, RW).unwrap();
    assert_eq!(e.device_page(s, BASE), Some((DEVICE_OFFSET, RW)));
}

#[test]
fn device_mapping_faults_are_bus_errors_and_guest_copies_without_io_are_efault() {
    let e = env();
    e.map(1, RW, true).unwrap();
    for access in [Access::READ, Access::WRITE, Access::UNKNOWN] {
        assert!(matches!(
            e.mm.handle_fault(e.space, BASE + 8, access),
            Err(FaultError::SigBus { addr, .. }) if addr == BASE + 8
        ));
    }
    let mut buf = [0u8; 16];
    let err_in = e.mm.copy_in(e.space, BASE, &mut buf).unwrap_err();
    assert_eq!(
        err_in,
        MmError::Fault {
            addr: BASE,
            copied: 0
        }
    );
    assert_eq!(err_in.to_errno(), Errno::EFAULT);
    let err_out = e.mm.copy_out(e.space, BASE, &buf).unwrap_err();
    assert_eq!(
        err_out,
        MmError::Fault {
            addr: BASE,
            copied: 0
        }
    );
    assert_eq!(err_out.to_errno(), Errno::EFAULT);
    assert!(
        e.mm.resident_runs_in_range(e.space, BASE, BASE + PAGE)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn device_mapping_copy_in_and_copy_out_with_io_and_spanning_anon() {
    let e = env();
    let io = MockDeviceIo::new((3 * PAGE) as usize);
    let (map, _) = device_with_io(Some(Arc::clone(&io) as Arc<dyn DeviceIo>));
    e.map_with(3, RW, true, map).unwrap();

    // Direct copy_out and copy_in inside the device mapping.
    let payload = b"warden copy into device memory";
    e.mm.copy_out(e.space, BASE + PAGE - 10, payload).unwrap();
    {
        let backing = io.data.lock().unwrap();
        let off = (PAGE - 10) as usize;
        assert_eq!(&backing[off..off + payload.len()], payload);
    }
    let mut readback = vec![0u8; payload.len()];
    e.mm.copy_in(e.space, BASE + PAGE - 10, &mut readback)
        .unwrap();
    assert_eq!(readback, payload);

    // Map anonymous pages below and above the device range, then copy across all three.
    let anon = MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED;
    let below = BASE - PAGE;
    let above = BASE + 3 * PAGE;
    e.mm.mmap_anonymous(&e.thread, e.space, below, PAGE, RW, anon)
        .unwrap();
    e.mm.mmap_anonymous(&e.thread, e.space, above, PAGE, RW, anon)
        .unwrap();

    let span_start = BASE - 16;
    let span_len = (16 + 3 * PAGE + 16) as usize;
    let pattern: Vec<u8> = (0..span_len)
        .map(|i| (i.wrapping_mul(31) & 0xFF) as u8)
        .collect();
    e.mm.copy_out(e.space, span_start, &pattern).unwrap();

    let mut span_out = vec![0u8; span_len];
    e.mm.copy_in(e.space, span_start, &mut span_out).unwrap();
    assert_eq!(span_out, pattern);

    // Verify the middle portion landed in the device backing at offset 0..3*PAGE.
    let backing = io.data.lock().unwrap();
    assert_eq!(&backing[..], &pattern[16..16 + (3 * PAGE) as usize]);
}

#[test]
fn device_mapping_partial_munmap_preserves_io_offset() {
    let e = env();
    let io = MockDeviceIo::new((4 * PAGE) as usize);
    let (map, _) = device_with_io(Some(Arc::clone(&io) as Arc<dyn DeviceIo>));
    e.map_with(4, RW, true, map).unwrap();

    // Unmap front page (page 0) and middle page (page 2).
    e.mm.munmap(&e.thread, e.space, BASE, PAGE).unwrap();
    e.mm.munmap(&e.thread, e.space, BASE + 2 * PAGE, PAGE)
        .unwrap();

    let p1_msg = b"page-one-data";
    let p3_msg = b"page-three-data";
    e.mm.copy_out(e.space, BASE + PAGE + 32, p1_msg).unwrap();
    e.mm.copy_out(e.space, BASE + 3 * PAGE + 64, p3_msg)
        .unwrap();

    {
        let backing = io.data.lock().unwrap();
        let o1 = (PAGE + 32) as usize;
        let o3 = (3 * PAGE + 64) as usize;
        assert_eq!(&backing[o1..o1 + p1_msg.len()], p1_msg);
        assert_eq!(&backing[o3..o3 + p3_msg.len()], p3_msg);
    }

    let mut b1 = vec![0u8; p1_msg.len()];
    let mut b3 = vec![0u8; p3_msg.len()];
    e.mm.copy_in(e.space, BASE + PAGE + 32, &mut b1).unwrap();
    e.mm.copy_in(e.space, BASE + 3 * PAGE + 64, &mut b3)
        .unwrap();
    assert_eq!(b1, p1_msg);
    assert_eq!(b3, p3_msg);
}

#[test]
fn device_mapping_mprotect_enforced_by_copy_in_and_copy_out() {
    let e = env();
    let io = MockDeviceIo::new((2 * PAGE) as usize);
    let (map, _) = device_with_io(Some(Arc::clone(&io) as Arc<dyn DeviceIo>));
    e.map_with(2, RW, true, map).unwrap();

    let seed = [0x5Au8; 16];
    e.mm.copy_out(e.space, BASE + PAGE, &seed).unwrap();

    // Narrow page 1 to PROT_READ: copy_in works, copy_out faults.
    e.mm.mprotect(&e.thread, e.space, BASE + PAGE, PAGE, Prot::READ)
        .unwrap();
    let mut buf = [0u8; 16];
    e.mm.copy_in(e.space, BASE + PAGE, &mut buf).unwrap();
    assert_eq!(buf, seed);
    assert_eq!(
        e.mm.copy_out(e.space, BASE + PAGE, &[0xAA; 16]),
        Err(MmError::Fault {
            addr: BASE + PAGE,
            copied: 0,
        })
    );
    // Spanning from writable page 0 into read-only page 1 copies 8 bytes then faults.
    assert_eq!(
        e.mm.copy_out(e.space, BASE + PAGE - 8, &[0xBB; 16]),
        Err(MmError::Fault {
            addr: BASE + PAGE,
            copied: 8,
        })
    );

    // Narrow page 1 to PROT_NONE: both copy_in and copy_out fault.
    e.mm.mprotect(&e.thread, e.space, BASE + PAGE, PAGE, Prot::NONE)
        .unwrap();
    assert_eq!(
        e.mm.copy_in(e.space, BASE + PAGE, &mut buf),
        Err(MmError::Fault {
            addr: BASE + PAGE,
            copied: 0,
        })
    );
    assert_eq!(
        e.mm.copy_out(e.space, BASE + PAGE, &[0xCC; 16]),
        Err(MmError::Fault {
            addr: BASE + PAGE,
            copied: 0,
        })
    );

    // Widen page 1 back to RW: both succeed again.
    e.mm.mprotect(&e.thread, e.space, BASE + PAGE, PAGE, RW)
        .unwrap();
    e.mm.copy_out(e.space, BASE + PAGE, &[0xDD; 16]).unwrap();
    e.mm.copy_in(e.space, BASE + PAGE, &mut buf).unwrap();
    assert_eq!(buf, [0xDD; 16]);
}

#[test]
fn device_mapping_mprotect_middle_split_preserves_prot_and_io_offsets() {
    let e = env();
    let io = MockDeviceIo::new((3 * PAGE) as usize);
    let (map, _) = device_with_io(Some(Arc::clone(&io) as Arc<dyn DeviceIo>));
    e.map_with(3, RW, true, map).unwrap();

    let p0_init = [0x11u8; 16];
    let p1_init = [0x22u8; 16];
    let p2_init = [0x33u8; 16];
    e.mm.copy_out(e.space, BASE + 16, &p0_init).unwrap();
    e.mm.copy_out(e.space, BASE + PAGE + 32, &p1_init).unwrap();
    e.mm.copy_out(e.space, BASE + 2 * PAGE + 48, &p2_init)
        .unwrap();

    // Strict middle split: narrow page 1 to PROT_READ, leaving pages 0 and 2 RW.
    e.mm.mprotect(&e.thread, e.space, BASE + PAGE, PAGE, Prot::READ)
        .unwrap();
    assert_eq!(e.runs(e.space), Ok(3));
    assert_eq!(e.device_page(e.space, BASE), Some((DEVICE_OFFSET, RW)));
    assert_eq!(
        e.device_page(e.space, BASE + PAGE),
        Some((DEVICE_OFFSET + PAGE, Prot::READ))
    );
    assert_eq!(
        e.device_page(e.space, BASE + 2 * PAGE),
        Some((DEVICE_OFFSET + 2 * PAGE, RW))
    );

    // Page 0 and page 2 remain writable and land at their original backing offsets.
    let p0_new = [0x44u8; 16];
    let p2_new = [0x55u8; 16];
    e.mm.copy_out(e.space, BASE + 16, &p0_new).unwrap();
    e.mm.copy_out(e.space, BASE + 2 * PAGE + 48, &p2_new)
        .unwrap();
    {
        let backing = io.data.lock().unwrap();
        assert_eq!(&backing[16..32], &p0_new);
        let o1 = (PAGE + 32) as usize;
        assert_eq!(&backing[o1..o1 + 16], &p1_init);
        let o2 = (2 * PAGE + 48) as usize;
        assert_eq!(&backing[o2..o2 + 16], &p2_new);
    }

    // Middle page allows copy_in at io_offset == PAGE, but rejects copy_out.
    let mut buf = [0u8; 16];
    e.mm.copy_in(e.space, BASE + PAGE + 32, &mut buf).unwrap();
    assert_eq!(buf, p1_init);
    assert_eq!(
        e.mm.copy_out(e.space, BASE + PAGE + 32, &[0x66; 16]),
        Err(MmError::Fault {
            addr: BASE + PAGE + 32,
            copied: 0,
        })
    );

    // Narrow middle page further to PROT_NONE: pages 0 and 2 stay RW, middle rejects both.
    e.mm.mprotect(&e.thread, e.space, BASE + PAGE, PAGE, Prot::NONE)
        .unwrap();
    assert_eq!(
        e.mm.copy_in(e.space, BASE + PAGE + 32, &mut buf),
        Err(MmError::Fault {
            addr: BASE + PAGE + 32,
            copied: 0,
        })
    );
    assert_eq!(
        e.mm.copy_out(e.space, BASE + PAGE + 32, &[0x77; 16]),
        Err(MmError::Fault {
            addr: BASE + PAGE + 32,
            copied: 0,
        })
    );
    e.mm.copy_in(e.space, BASE + 16, &mut buf).unwrap();
    assert_eq!(buf, p0_new);
    e.mm.copy_in(e.space, BASE + 2 * PAGE + 48, &mut buf)
        .unwrap();
    assert_eq!(buf, p2_new);
}

#[test]
fn device_mapping_drops_io_strictly_before_hold_on_unmap_and_destroy() {
    struct DropOrderIo(Arc<Mutex<Vec<&'static str>>>);

    impl DeviceIo for DropOrderIo {
        fn read(&self, _offset: u64, _dst: &mut [u8]) -> Result<usize, i32> {
            Ok(0)
        }

        fn write(&self, _offset: u64, _src: &[u8]) -> Result<usize, i32> {
            Ok(0)
        }
    }

    impl Drop for DropOrderIo {
        fn drop(&mut self) {
            self.0.lock().unwrap().push("io");
        }
    }

    struct DropOrderHold(Arc<Mutex<Vec<&'static str>>>);

    impl Drop for DropOrderHold {
        fn drop(&mut self) {
            self.0.lock().unwrap().push("hold");
        }
    }

    let make_ordered = || {
        let log = Arc::new(Mutex::new(Vec::new()));
        let map = DeviceMapping {
            device_id: DEVICE_ID,
            offset: DEVICE_OFFSET,
            cache_mode: CacheMode::Uncached,
            path: Some(Arc::from("/dev/test0")),
            io: Some(Arc::new(DropOrderIo(Arc::clone(&log)))),
            hold: Arc::new(DropOrderHold(Arc::clone(&log))),
        };
        (map, log)
    };

    // 1. Explicit munmap: partial unmap keeps both alive; final unmap drops `io` before `hold`.
    let e = env();
    let (map, log) = make_ordered();
    e.map_with(2, RW, true, map).unwrap();
    e.mm.munmap(&e.thread, e.space, BASE, PAGE).unwrap();
    assert!(log.lock().unwrap().is_empty());
    e.mm.munmap(&e.thread, e.space, BASE + PAGE, PAGE).unwrap();
    assert_eq!(*log.lock().unwrap(), vec!["io", "hold"]);

    // 2. Address space teardown: destroys mapping and drops `io` before `hold`.
    let (map2, log2) = make_ordered();
    e.map_with(2, RW, true, map2).unwrap();
    e.mm.destroy_address_space(&e.thread, e.space).unwrap();
    assert_eq!(*log2.lock().unwrap(), vec!["io", "hold"]);
}

#[test]
fn device_mapping_io_fault_reports_exact_copied_count() {
    let e = env();
    let io = MockDeviceIo::with_fault_at((2 * PAGE) as usize, PAGE + 12);
    let (map, _) = device_with_io(Some(Arc::clone(&io) as Arc<dyn DeviceIo>));
    e.map_with(2, RW, true, map).unwrap();

    // Partial fault after 8 bytes.
    let mut buf = [0u8; 16];
    assert_eq!(
        e.mm.copy_out(e.space, BASE + PAGE + 4, &[0x33; 16]),
        Err(MmError::Fault {
            addr: BASE + PAGE + 12,
            copied: 8,
        })
    );
    assert_eq!(
        e.mm.copy_in(e.space, BASE + PAGE + 4, &mut buf),
        Err(MmError::Fault {
            addr: BASE + PAGE + 12,
            copied: 8,
        })
    );
    assert_eq!(&buf[..8], &[0x33; 8]);

    // Immediate fault at offset == fault_at.
    assert_eq!(
        e.mm.copy_in(e.space, BASE + PAGE + 12, &mut buf),
        Err(MmError::Fault {
            addr: BASE + PAGE + 12,
            copied: 0,
        })
    );
    assert_eq!(
        e.mm.copy_out(e.space, BASE + PAGE + 12, &buf),
        Err(MmError::Fault {
            addr: BASE + PAGE + 12,
            copied: 0,
        })
    );
}

#[test]
fn device_mapping_is_not_inherited_by_fork_and_teardown_releases_after_unmap() {
    let e = env();
    let (map, hold) = device();
    e.map_with(2, RW, true, map).unwrap();
    let child = e.mm.fork_cow(&e.thread, e.space).unwrap();
    assert_eq!(e.kind_at(child, BASE), None);
    let cspace = e.mm.platform_space(child).unwrap();
    assert!(e.platform.lookup_page(cspace, BASE).is_none());
    assert!(matches!(
        e.mm.handle_fault(child, BASE, Access::READ),
        Err(FaultError::SigSegv { .. })
    ));
    assert_eq!(e.runs(child), Ok(0));
    e.mm.destroy_address_space(&e.thread, child).unwrap();
    assert!(hold.upgrade().is_some());
    assert_eq!(e.device_page(e.space, BASE), Some((DEVICE_OFFSET, RW)));

    e.platform.take_events();
    e.mm.destroy_address_space(&e.thread, e.space).unwrap();
    assert!(hold.upgrade().is_none());
    let unmapped = e
        .platform
        .events()
        .iter()
        .any(|ev| ev.kind == PlatformOpKind::Unmap && ev.range.start == BASE);
    assert!(unmapped, "teardown never unmapped the device range");
}

#[test]
fn device_mapping_refused_install_takes_out_only_its_own_vma() {
    let e = env();
    let (map, hold) = device();
    e.platform
        .fail_next_device_map
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(matches!(
        e.map_with(2, RW, true, map),
        Err(MmError::Platform(_))
    ));
    assert_eq!(
        e.kind_at(e.space, BASE),
        None,
        "a refused install left its VMA"
    );
    assert!(hold.upgrade().is_none());

    // Another guest thread maps the range while the refused install is in the platform:
    // its mapping stays.
    let (map, hold) = device();
    e.platform
        .fail_next_device_map
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let (inside, entered) = std::sync::mpsc::channel();
    e.platform.on_next_device_map(move || {
        inside.send(()).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
    });
    std::thread::scope(|scope| {
        let a = scope.spawn(|| e.map_with(2, RW, true, map));
        entered.recv().unwrap();
        let thread = e.mm.quiescence().register();
        let anon = MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED;
        let b =
            e.mm.mmap_anonymous(&thread, e.space, BASE, 2 * PAGE, RW, anon);
        assert_eq!(b, Ok(BASE));
        assert!(matches!(a.join().unwrap(), Err(MmError::Platform(_))));
    });
    assert_eq!(e.kind_at(e.space, BASE), Some(MappingKind::Anonymous));
    assert_eq!(e.runs(e.space), Ok(0));
    assert!(hold.upgrade().is_none());
}
