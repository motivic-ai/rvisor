#![forbid(unsafe_code)]

//! Device mappings (`MmManager::mmap_device`, `MappingKind::Device`): eager platform
//! install, partial `munmap`, `MAP_FIXED` over them, `mprotect`, faults and guest copies,
//! `fork_cow` and teardown, with the hold released only after the platform unmap.

mod common;

use std::sync::{Arc, Weak};

use rvisor_kernel_abi::mm::{MAP_ANONYMOUS, MAP_FIXED, MAP_PRIVATE, MAP_SHARED};
use rvisor_kernel_core::kind::AddressSpace;
use rvisor_kernel_core::{Access, CacheMode, Prot};
use rvisor_kernel_frames::{ExtentPool, PAGE_SIZE};
use rvisor_kernel_mm::{
    DeviceMapping, DeviceRunInfo, FaultError, Madvise, MappingKind, MmError, MmManager,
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
    let hold: Arc<dyn Send + Sync> = Arc::new(());
    let weak = Arc::downgrade(&hold);
    let map = DeviceMapping {
        device_id: DEVICE_ID,
        offset: DEVICE_OFFSET,
        cache_mode: CacheMode::Uncached,
        path: Some(Arc::from("/dev/test0")),
        hold,
    };
    (map, weak)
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
fn device_mapping_faults_are_bus_errors_and_guest_copies_are_efault_for_now() {
    let e = env();
    e.map(1, RW, true).unwrap();
    for access in [Access::READ, Access::WRITE, Access::UNKNOWN] {
        assert!(matches!(
            e.mm.handle_fault(e.space, BASE + 8, access),
            Err(FaultError::SigBus { addr, .. }) if addr == BASE + 8
        ));
    }
    let mut buf = [0u8; 16];
    assert!(matches!(
        e.mm.copy_in(e.space, BASE, &mut buf),
        Err(MmError::BusError { addr: BASE, .. })
    ));
    assert!(matches!(
        e.mm.copy_out(e.space, BASE, &buf),
        Err(MmError::BusError { addr: BASE, .. })
    ));
    assert!(
        e.mm.resident_runs_in_range(e.space, BASE, BASE + PAGE)
            .unwrap()
            .is_empty()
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
