#![forbid(unsafe_code)]

//! Guest backing-extent pinning (`MmManager::pin_backing`) and pinned-extent
//! copy-on-write / fork / mprotect / madvise / munmap safety invariants.

mod common;

use std::sync::Arc;

use rvisor_kernel_abi::mm::{MAP_ANONYMOUS, MAP_FIXED, MAP_PRIVATE, MAP_SHARED};
use rvisor_kernel_core::kind::AddressSpace;
use rvisor_kernel_core::{Access, CacheMode, Prot};
use rvisor_kernel_frames::{ExtentPool, PAGE_SIZE};
use rvisor_kernel_mm::{DeviceMapping, Madvise, MmError, MmManager};
use rvisor_kernel_table::{Handle, RegisteredThread};

use common::{MockPlatform, mock_host};

const PAGE: u64 = PAGE_SIZE as u64;
const BASE: u64 = 0x0000_0000_2000_0000;
const RW: Prot = Prot(Prot::READ.0 | Prot::WRITE.0);

struct Env {
    _guard: std::sync::RwLockReadGuard<'static, ()>,
    platform: Arc<MockPlatform>,
    pool: Arc<ExtentPool>,
    mm: MmManager<MockPlatform>,
    thread: RegisteredThread,
    space: Handle<AddressSpace>,
}

fn env() -> Env {
    let host = mock_host();
    let _guard = host.shared_guard();
    let platform = MockPlatform::new_arm64_ptrace(host);
    let pool = Arc::new(ExtentPool::new());
    let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap();
    let thread = mm.quiescence().register();
    let space = mm.create_address_space(&thread).unwrap();
    Env {
        _guard,
        platform,
        pool,
        mm,
        thread,
        space,
    }
}

impl Env {
    fn map_anon(&self, addr: u64, pages: u64, prot: Prot, flags: u32) -> u64 {
        self.mm
            .mmap_anonymous(
                &self.thread,
                self.space,
                addr,
                pages * PAGE,
                prot,
                flags | MAP_ANONYMOUS | MAP_FIXED,
            )
            .unwrap()
    }

    fn installed_extent(&self, space: Handle<AddressSpace>, page_va: u64) -> (u64, u64) {
        let pspace = self.mm.platform_space(space).unwrap();
        let page = self
            .platform
            .lookup_page(pspace, page_va)
            .expect("page should be installed in platform");
        assert_eq!(page.device, None, "expected extent-backed page");
        (page.region.0, page.offset)
    }
}

#[test]
fn pin_backing_unbacked_materializes_single_contiguous_extent_and_syncs_bytes() {
    let e = env();
    e.map_anon(BASE, 3, RW, MAP_PRIVATE);
    assert_eq!(e.mm.has_pinned_ranges(e.space), Ok(false));

    let pinned = e.mm.pin_backing(e.space, BASE, 3 * PAGE, true).unwrap();
    assert_eq!(e.mm.has_pinned_ranges(e.space), Ok(true));
    assert_eq!(pinned.extent.len, 3 * PAGE);
    assert_eq!(pinned.space_id, e.mm.platform_space(e.space).unwrap().0);

    // Every page of [BASE, BASE + 3*PAGE) is installed and maps contiguously into pinned.extent.
    for i in 0..3 {
        let (rid, off) = e.installed_extent(e.space, BASE + i * PAGE);
        assert_eq!(rid, pinned.extent.region.0);
        assert_eq!(off, pinned.extent.offset + i * PAGE);
    }

    // Guest writes (via copy_out) are visible directly in the backing slice, and vice versa.
    e.mm.copy_out(e.space, BASE + PAGE + 128, b"DMA_VISIBLE_DATA")
        .unwrap();
    let slice =
        e.mm.backing_slice_for_page(e.space, BASE + PAGE)
            .unwrap()
            .unwrap();
    let mut direct = [0u8; 16];
    e.pool
        .copy_from_guest(slice.extent, slice.byte_offset() + 128, &mut direct)
        .unwrap();
    assert_eq!(&direct, b"DMA_VISIBLE_DATA");

    // Host/DMA write directly into the backing extent is visible via guest copy_in.
    e.pool
        .copy_to_guest(slice.extent, slice.byte_offset() + 256, b"FROM_GPU_DMA_OK!")
        .unwrap();
    let mut guest_read = [0u8; 16];
    e.mm.copy_in(e.space, BASE + PAGE + 256, &mut guest_read)
        .unwrap();
    assert_eq!(&guest_read, b"FROM_GPU_DMA_OK!");

    drop(pinned);
    assert_eq!(e.mm.has_pinned_ranges(e.space), Ok(false));
}

#[test]
fn pin_backing_coalesces_partially_backed_and_fragmented_runs() {
    let e = env();
    e.map_anon(BASE, 4, RW, MAP_PRIVATE);

    // Back only page 0 and page 2 (leaving pages 1 and 3 unbacked, and page 0 / page 2
    // in potentially separate runs).
    e.mm.copy_out(e.space, BASE + 16, b"PAGE_ZERO_BYTES!")
        .unwrap();
    e.mm.copy_out(e.space, BASE + 2 * PAGE + 32, b"PAGE_TWO_BYTES!!")
        .unwrap();

    let pinned = e.mm.pin_backing(e.space, BASE, 4 * PAGE, true).unwrap();
    assert_eq!(pinned.extent.len, 4 * PAGE);

    for i in 0..4 {
        let (rid, off) = e.installed_extent(e.space, BASE + i * PAGE);
        assert_eq!(rid, pinned.extent.region.0);
        assert_eq!(off, pinned.extent.offset + i * PAGE);
    }

    // All previously written bytes were preserved and unbacked pages are zeroed.
    let mut p0 = [0u8; 16];
    let mut p1 = [0u8; 16];
    let mut p2 = [0u8; 16];
    let mut p3 = [0u8; 16];
    e.mm.copy_in(e.space, BASE + 16, &mut p0).unwrap();
    e.mm.copy_in(e.space, BASE + PAGE, &mut p1).unwrap();
    e.mm.copy_in(e.space, BASE + 2 * PAGE + 32, &mut p2)
        .unwrap();
    e.mm.copy_in(e.space, BASE + 3 * PAGE, &mut p3).unwrap();
    assert_eq!(&p0, b"PAGE_ZERO_BYTES!");
    assert_eq!(p1, [0u8; 16]);
    assert_eq!(&p2, b"PAGE_TWO_BYTES!!");
    assert_eq!(p3, [0u8; 16]);
}

#[test]
fn pin_backing_breaks_existing_cow_sharing_before_returning() {
    let e = env();
    e.map_anon(BASE, 2, RW, MAP_PRIVATE);
    e.mm.copy_out(e.space, BASE, b"PRE_FORK_CONTENT").unwrap();

    // Fork puts [BASE, BASE + 2*PAGE) into CoW sharing.
    let child = e.mm.fork_cow(&e.thread, e.space).unwrap();
    let parent_slice_before = e.mm.backing_slice_for_page(e.space, BASE).unwrap().unwrap();
    let child_slice = e.mm.backing_slice_for_page(child, BASE).unwrap().unwrap();
    assert_eq!(parent_slice_before, child_slice);
    assert!(e.pool.is_shared(parent_slice_before));

    // Pinning in parent MUST break CoW immediately before returning!
    let pinned = e.mm.pin_backing(e.space, BASE, 2 * PAGE, true).unwrap();
    let parent_slice_after = e.mm.backing_slice_for_page(e.space, BASE).unwrap().unwrap();
    assert_ne!(parent_slice_after, child_slice);
    assert_eq!(
        e.installed_extent(e.space, BASE),
        (pinned.extent.region.0, pinned.extent.offset)
    );

    // Parent writes stay on the pinned extent and do NOT alias the child.
    e.mm.copy_out(e.space, BASE, b"PARENT_POST_PIN!").unwrap();
    assert_eq!(
        e.installed_extent(e.space, BASE),
        (pinned.extent.region.0, pinned.extent.offset)
    );
    let mut child_bytes = [0u8; 16];
    e.mm.copy_in(child, BASE, &mut child_bytes).unwrap();
    assert_eq!(&child_bytes, b"PRE_FORK_CONTENT");

    drop(pinned);
    e.mm.destroy_address_space(&e.thread, child).unwrap();
}

#[test]
fn fork_cow_with_active_pin_copies_pinned_range_eagerly_and_never_relocates_parent() {
    let e = env();
    e.map_anon(BASE, 4, RW, MAP_PRIVATE);
    for i in 0..4u64 {
        let tag = format!("INIT_PAGE_{i:06}");
        e.mm.copy_out(e.space, BASE + i * PAGE, tag.as_bytes())
            .unwrap();
    }

    // Pin only the middle 2 pages [BASE + PAGE, BASE + 3*PAGE).
    let pinned =
        e.mm.pin_backing(e.space, BASE + PAGE, 2 * PAGE, true)
            .unwrap();
    let pinned_ext = pinned.extent;

    // Fork while pinned!
    let child = e.mm.fork_cow(&e.thread, e.space).unwrap();

    // Pinned middle pages: parent kept RW installed (never write-protected!) and child got
    // an eager private copy (different ExtentSlice).
    assert_eq!(e.mm.installed_prot(e.space, BASE + PAGE), Ok(Some(RW)));
    assert_eq!(e.mm.installed_prot(e.space, BASE + 2 * PAGE), Ok(Some(RW)));
    for i in 1..3u64 {
        let p_slice =
            e.mm.backing_slice_for_page(e.space, BASE + i * PAGE)
                .unwrap()
                .unwrap();
        let c_slice =
            e.mm.backing_slice_for_page(child, BASE + i * PAGE)
                .unwrap()
                .unwrap();
        assert_ne!(
            p_slice, c_slice,
            "pinned page {i} must not be shared with child"
        );
    }

    // Unpinned outer pages (0 and 3) still use normal lazy CoW sharing!
    for i in [0u64, 3u64] {
        assert_eq!(
            e.mm.installed_prot(e.space, BASE + i * PAGE),
            Ok(Some(Prot::READ))
        );
        let p_slice =
            e.mm.backing_slice_for_page(e.space, BASE + i * PAGE)
                .unwrap()
                .unwrap();
        let c_slice =
            e.mm.backing_slice_for_page(child, BASE + i * PAGE)
                .unwrap()
                .unwrap();
        assert_eq!(
            p_slice, c_slice,
            "unpinned page {i} should still be lazy CoW"
        );
    }

    // Parent writes to pinned pages after fork MUST stay on the exact same ExtentRun!
    e.mm.copy_out(e.space, BASE + PAGE, b"PARENT_AFTER_FRK")
        .unwrap();
    e.mm.copy_out(e.space, BASE + 2 * PAGE, b"PARENT_PAGE_TWO!")
        .unwrap();
    assert_eq!(
        e.installed_extent(e.space, BASE + PAGE),
        (pinned_ext.region.0, pinned_ext.offset)
    );
    assert_eq!(
        e.installed_extent(e.space, BASE + 2 * PAGE),
        (pinned_ext.region.0, pinned_ext.offset + PAGE)
    );

    // Child does not see parent's post-fork writes; child writes do not affect parent.
    let mut c1 = [0u8; 16];
    e.mm.copy_in(child, BASE + PAGE, &mut c1).unwrap();
    assert_eq!(&c1, b"INIT_PAGE_000001");
    e.mm.copy_out(child, BASE + PAGE, b"CHILD_OWN_WRITE!")
        .unwrap();
    let mut p1 = [0u8; 16];
    e.mm.copy_in(e.space, BASE + PAGE, &mut p1).unwrap();
    assert_eq!(&p1, b"PARENT_AFTER_FRK");

    // Drop pin -> a subsequent fork returns to normal lazy CoW sharing on [BASE+PAGE, BASE+3*PAGE)!
    drop(pinned);
    let child2 = e.mm.fork_cow(&e.thread, e.space).unwrap();
    assert_eq!(
        e.mm.installed_prot(e.space, BASE + PAGE),
        Ok(Some(Prot::READ))
    );
    assert_eq!(
        e.mm.backing_slice_for_page(e.space, BASE + PAGE).unwrap(),
        e.mm.backing_slice_for_page(child2, BASE + PAGE).unwrap()
    );

    e.mm.destroy_address_space(&e.thread, child).unwrap();
    e.mm.destroy_address_space(&e.thread, child2).unwrap();
}

#[test]
fn copy_out_and_mprotect_ro_to_rw_never_relocate_pinned_extent() {
    let e = env();
    e.map_anon(BASE, 2, RW, MAP_PRIVATE);
    let pinned = e.mm.pin_backing(e.space, BASE, 2 * PAGE, true).unwrap();
    let want0 = (pinned.extent.region.0, pinned.extent.offset);
    let want1 = (pinned.extent.region.0, pinned.extent.offset + PAGE);

    // copy_out on pinned range must write in-place without relocating.
    e.mm.copy_out(e.space, BASE, b"IN_PLACE_WRITE_1").unwrap();
    assert_eq!(e.installed_extent(e.space, BASE), want0);

    // mprotect RO -> RW must restore Prot::WRITE in-place without relocating.
    e.mm.mprotect(&e.thread, e.space, BASE, 2 * PAGE, Prot::READ)
        .unwrap();
    assert_eq!(e.mm.installed_prot(e.space, BASE), Ok(Some(Prot::READ)));
    e.mm.mprotect(&e.thread, e.space, BASE, 2 * PAGE, RW)
        .unwrap();
    assert_eq!(e.mm.installed_prot(e.space, BASE), Ok(Some(RW)));
    assert_eq!(e.installed_extent(e.space, BASE), want0);
    assert_eq!(e.installed_extent(e.space, BASE + PAGE), want1);

    // Even if a page is downgraded to PROT_NONE and faulted back for WRITE, it upgrades in-place!
    e.mm.mprotect(&e.thread, e.space, BASE, PAGE, Prot::NONE)
        .unwrap();
    e.mm.mprotect(&e.thread, e.space, BASE, PAGE, RW).unwrap();
    e.mm.copy_out(e.space, BASE, b"IN_PLACE_WRITE_2").unwrap();
    assert_eq!(e.installed_extent(e.space, BASE), want0);

    // Also test explicit handle_fault(Access::WRITE) on a pinned page after PROT_NONE -> READ -> fault.
    e.mm.mprotect(&e.thread, e.space, BASE + PAGE, PAGE, Prot::NONE)
        .unwrap();
    e.mm.mprotect(&e.thread, e.space, BASE + PAGE, PAGE, RW)
        .unwrap();
    let res =
        e.mm.handle_fault(e.space, BASE + PAGE, Access::WRITE)
            .unwrap();
    assert!(
        !res.cow_broken(),
        "pinned page must never CoW-relocate: {res:?}"
    );
    assert_eq!(e.installed_extent(e.space, BASE + PAGE), want1);
}

#[test]
fn madvise_dontneed_and_free_preserve_pinned_extent() {
    let e = env();
    e.map_anon(BASE, 2, RW, MAP_PRIVATE);
    e.mm.copy_out(e.space, BASE, b"KEEP_OR_ZERO_ME!").unwrap();
    let pinned = e.mm.pin_backing(e.space, BASE, 2 * PAGE, true).unwrap();
    let want0 = (pinned.extent.region.0, pinned.extent.offset);

    // MADV_FREE leaves pinned pages intact on the same extent.
    e.mm.madvise(&e.thread, e.space, BASE, 2 * PAGE, Madvise::Free)
        .unwrap();
    assert_eq!(e.installed_extent(e.space, BASE), want0);
    let mut buf = [0u8; 16];
    e.mm.copy_in(e.space, BASE, &mut buf).unwrap();
    assert_eq!(&buf, b"KEEP_OR_ZERO_ME!");

    // MADV_DONTNEED zeroes pinned pages in place without discarding/relocating the extent.
    e.mm.madvise(&e.thread, e.space, BASE, 2 * PAGE, Madvise::DontNeed)
        .unwrap();
    assert_eq!(e.installed_extent(e.space, BASE), want0);
    e.mm.copy_in(e.space, BASE, &mut buf).unwrap();
    assert_eq!(buf, [0u8; 16]);
}

#[test]
fn munmap_and_space_destroy_while_pinned_keep_frames_alive_until_hold_drops() {
    let e = env();
    let baseline_frames = e.pool.stats().live_frames;
    e.map_anon(BASE, 2, RW, MAP_PRIVATE);

    let pinned = e.mm.pin_backing(e.space, BASE, 2 * PAGE, true).unwrap();
    assert_eq!(e.pool.stats().live_frames, baseline_frames + 2);

    // munmap removes the VMA/ActiveRun, but PinHold keeps the 2 frames alive!
    e.mm.munmap(&e.thread, e.space, BASE, 2 * PAGE).unwrap();
    assert_eq!(e.pool.stats().live_frames, baseline_frames + 2);

    // Dropping the pin releases the 2 frames cleanly with zero leaks.
    drop(pinned);
    assert_eq!(e.pool.stats().live_frames, baseline_frames);

    // Now test destroying the entire AddressSpace while a pin is still held:
    // dropping the pin afterwards must not deadlock or leak!
    let space2 = e.mm.create_address_space(&e.thread).unwrap();
    e.mm.mmap_anonymous(
        &e.thread,
        space2,
        BASE,
        2 * PAGE,
        RW,
        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
    )
    .unwrap();
    let pinned2 = e.mm.pin_backing(space2, BASE, 2 * PAGE, true).unwrap();
    e.mm.destroy_address_space(&e.thread, space2).unwrap();
    assert_eq!(e.pool.stats().live_frames, baseline_frames + 2);
    drop(pinned2);
    assert_eq!(e.pool.stats().live_frames, baseline_frames);
}

#[test]
fn overlapping_and_multiple_pins_stay_balanced_in_any_drop_order() {
    let e = env();
    let baseline = e.pool.stats().live_frames;
    e.map_anon(BASE, 4, RW, MAP_PRIVATE);

    let pin_all = e.mm.pin_backing(e.space, BASE, 4 * PAGE, true).unwrap();
    let pin_mid =
        e.mm.pin_backing(e.space, BASE + PAGE, 2 * PAGE, true)
            .unwrap();
    let pin_p1 = e.mm.pin_backing(e.space, BASE + PAGE, PAGE, false).unwrap();

    // All three pins share the exact same underlying contiguous extent!
    assert_eq!(pin_mid.extent.region, pin_all.extent.region);
    assert_eq!(pin_mid.extent.offset, pin_all.extent.offset + PAGE);
    assert_eq!(pin_p1.extent.region, pin_all.extent.region);
    assert_eq!(pin_p1.extent.offset, pin_all.extent.offset + PAGE);

    // copy_out while 3 overlapping pins exist still writes in-place without relocating!
    e.mm.copy_out(e.space, BASE + PAGE, b"TRIPLE_PIN_WRITE")
        .unwrap();
    assert_eq!(
        e.installed_extent(e.space, BASE + PAGE),
        (pin_p1.extent.region.0, pin_p1.extent.offset)
    );

    // Drop in out-of-order sequence: middle, then outer, then inner.
    drop(pin_mid);
    assert_eq!(e.mm.has_pinned_ranges(e.space), Ok(true));
    e.mm.copy_out(e.space, BASE + PAGE, b"DOUBLE_PIN_WRITE")
        .unwrap();
    assert_eq!(
        e.installed_extent(e.space, BASE + PAGE),
        (pin_p1.extent.region.0, pin_p1.extent.offset)
    );

    drop(pin_all);
    assert_eq!(e.mm.has_pinned_ranges(e.space), Ok(true));
    drop(pin_p1);
    assert_eq!(e.mm.has_pinned_ranges(e.space), Ok(false));

    e.mm.munmap(&e.thread, e.space, BASE, 4 * PAGE).unwrap();
    assert_eq!(e.pool.stats().live_frames, baseline);
}

#[test]
fn pin_backing_validation_and_rejection_cases() {
    let e = env();
    e.map_anon(BASE, 2, Prot::READ, MAP_PRIVATE);

    // Zero length, unaligned addr/len, overflow.
    assert_eq!(
        e.mm.pin_backing(e.space, BASE, 0, false).unwrap_err(),
        MmError::InvalidArgument
    );
    assert_eq!(
        e.mm.pin_backing(e.space, BASE + 1, PAGE, false)
            .unwrap_err(),
        MmError::InvalidArgument
    );
    assert_eq!(
        e.mm.pin_backing(e.space, BASE, PAGE + 1, false)
            .unwrap_err(),
        MmError::InvalidArgument
    );
    assert_eq!(
        e.mm.pin_backing(e.space, u64::MAX - PAGE + 1, 2 * PAGE, false)
            .unwrap_err(),
        MmError::InvalidArgument
    );

    // Unmapped range / partially mapped range.
    assert_eq!(
        e.mm.pin_backing(e.space, BASE + 10 * PAGE, PAGE, false)
            .unwrap_err(),
        MmError::NotMapped
    );
    assert_eq!(
        e.mm.pin_backing(e.space, BASE, 3 * PAGE, false)
            .unwrap_err(),
        MmError::NotMapped
    );

    // Read-only VMA refuses write pin, allows read pin.
    assert_eq!(
        e.mm.pin_backing(e.space, BASE, PAGE, true).unwrap_err(),
        MmError::PermissionDenied
    );
    let ro_pin = e.mm.pin_backing(e.space, BASE, PAGE, false).unwrap();
    drop(ro_pin);

    // Trampoline (immutable) is refused.
    let tramp = e.mm.layout().sigreturn_trampoline_page;
    assert_eq!(
        e.mm.pin_backing(e.space, tramp, PAGE, false).unwrap_err(),
        MmError::InvalidArgument
    );

    // Device VMA is refused.
    let dev_va = BASE + 0x10_0000;
    let dev_map = DeviceMapping {
        device_id: 1,
        offset: 0,
        cache_mode: CacheMode::Uncached,
        path: None,
        io: None,
        hold: Arc::new(()),
    };
    e.mm.mmap_device(
        &e.thread,
        e.space,
        dev_va,
        PAGE,
        RW,
        MAP_SHARED | MAP_FIXED,
        true,
        dev_map,
    )
    .unwrap();
    assert_eq!(
        e.mm.pin_backing(e.space, dev_va, PAGE, true).unwrap_err(),
        MmError::InvalidArgument
    );

    // Anonymous MAP_SHARED VMA is allowed.
    let shared_va = BASE + 0x20_0000;
    e.map_anon(shared_va, 2, RW, MAP_SHARED);
    let shared_pin =
        e.mm.pin_backing(e.space, shared_va, 2 * PAGE, true)
            .unwrap();
    assert_eq!(shared_pin.extent.len, 2 * PAGE);
}

#[test]
fn copy_out_on_coalesced_mixed_pinned_and_cow_run_never_relocates_pinned_page() {
    let e = env();
    e.map_anon(BASE, 2, RW, MAP_PRIVATE);

    // Back [BASE, BASE + 2*PAGE) with a single contiguous 2-page extent so that
    // mprotect(RO) -> mprotect(RW) after fork_cow coalesces page 0 and page 1
    // back into one ActiveRun.
    let init_pin = e.mm.pin_backing(e.space, BASE, 2 * PAGE, true).unwrap();
    drop(init_pin);
    e.mm.copy_out(e.space, BASE, b"ORIG_PAGE_ZERO!!").unwrap();
    e.mm.copy_out(e.space, BASE + PAGE, b"ORIG_PAGE_ONE!!!")
        .unwrap();

    // Pin page 0 only, then fork_cow (page 1 becomes CoW-shared with child).
    let pin0 = e.mm.pin_backing(e.space, BASE, PAGE, true).unwrap();
    let want0 = (pin0.extent.region.0, pin0.extent.offset);
    let p0_slice_before = e.mm.backing_slice_for_page(e.space, BASE).unwrap().unwrap();
    let child = e.mm.fork_cow(&e.thread, e.space).unwrap();

    // Coalesce page 0 (pinned) and page 1 (externally shared) into one ActiveRun.
    e.mm.mprotect(&e.thread, e.space, BASE, 2 * PAGE, Prot::READ)
        .unwrap();
    e.mm.mprotect(&e.thread, e.space, BASE, 2 * PAGE, RW)
        .unwrap();

    // copy_out spanning pages 0..2 must keep page 0 on its exact pinned ExtentRun
    // while breaking CoW cleanly on page 1 without affecting the child.
    let mut payload = vec![0u8; PAGE as usize + 16];
    payload[..16].copy_from_slice(b"NEW_PAGE_ZERO!!!");
    payload[PAGE as usize..PAGE as usize + 16].copy_from_slice(b"NEW_PAGE_ONE!!!!");
    e.mm.copy_out(e.space, BASE, &payload).unwrap();

    assert_eq!(e.installed_extent(e.space, BASE), want0);
    let p0_slice_after = e.mm.backing_slice_for_page(e.space, BASE).unwrap().unwrap();
    assert_eq!(p0_slice_after, p0_slice_before);

    // Writes to page 0 are directly visible through the pinned backing extent.
    let mut dma_p0 = [0u8; 16];
    e.pool
        .copy_from_guest(
            p0_slice_before.extent,
            p0_slice_before.byte_offset(),
            &mut dma_p0,
        )
        .unwrap();
    assert_eq!(&dma_p0, b"NEW_PAGE_ZERO!!!");

    // Page 1 broke CoW cleanly: parent sees new bytes, child still sees original bytes.
    let mut parent_p1 = [0u8; 16];
    e.mm.copy_in(e.space, BASE + PAGE, &mut parent_p1).unwrap();
    assert_eq!(&parent_p1, b"NEW_PAGE_ONE!!!!");

    let mut child_p0 = [0u8; 16];
    let mut child_p1 = [0u8; 16];
    e.mm.copy_in(child, BASE, &mut child_p0).unwrap();
    e.mm.copy_in(child, BASE + PAGE, &mut child_p1).unwrap();
    assert_eq!(&child_p0, b"ORIG_PAGE_ZERO!!");
    assert_eq!(&child_p1, b"ORIG_PAGE_ONE!!!");

    drop(pin0);
    e.mm.destroy_address_space(&e.thread, child).unwrap();
}

#[test]
fn pin_backing_on_coalesced_mixed_pinned_and_cow_run_returns_busy() {
    let e = env();
    e.map_anon(BASE, 2, RW, MAP_PRIVATE);

    // Ensure pages 0..2 share a single contiguous 2-page extent initially.
    let init_pin = e.mm.pin_backing(e.space, BASE, 2 * PAGE, true).unwrap();
    drop(init_pin);
    e.mm.copy_out(e.space, BASE, b"PINNED_PAGE_0!!!").unwrap();
    e.mm.copy_out(e.space, BASE + PAGE, b"SHARED_PAGE_1!!!")
        .unwrap();

    // Pin page 0, fork_cow (sharing page 1), then coalesce [page 0..2] via mprotect.
    let pin0 = e.mm.pin_backing(e.space, BASE, PAGE, true).unwrap();
    let want0 = (pin0.extent.region.0, pin0.extent.offset);
    let p0_slice = e.mm.backing_slice_for_page(e.space, BASE).unwrap().unwrap();
    let child = e.mm.fork_cow(&e.thread, e.space).unwrap();

    e.mm.mprotect(&e.thread, e.space, BASE, 2 * PAGE, Prot::READ)
        .unwrap();
    e.mm.mprotect(&e.thread, e.space, BASE, 2 * PAGE, RW)
        .unwrap();

    // Pinning pages 0..2 enters Case 2 with needs_cow_break == true over an active pin
    // and must return Busy rather than relocating page 0.
    assert_eq!(
        e.mm.pin_backing(e.space, BASE, 2 * PAGE, true).unwrap_err(),
        MmError::Busy
    );

    // Page 0's pin and backing extent remain undisturbed.
    assert_eq!(e.mm.has_pinned_ranges(e.space), Ok(true));
    assert_eq!(e.installed_extent(e.space, BASE), want0);
    assert_eq!(
        e.mm.backing_slice_for_page(e.space, BASE).unwrap().unwrap(),
        p0_slice
    );

    // Child's page 1 data is untouched.
    let mut child_p1 = [0u8; 16];
    e.mm.copy_in(child, BASE + PAGE, &mut child_p1).unwrap();
    assert_eq!(&child_p1, b"SHARED_PAGE_1!!!");

    drop(pin0);
    assert_eq!(e.mm.has_pinned_ranges(e.space), Ok(false));
    e.mm.destroy_address_space(&e.thread, child).unwrap();
}

#[test]
fn pin_backing_on_fragmented_shared_anon_vma_across_fork_returns_busy_and_preserves_coherence() {
    let e = env();
    e.map_anon(BASE, 2, RW, MAP_SHARED);
    // Intervening VMA to force non-contiguous backing extents for page 0 and page 1.
    let spacer_va = BASE + 16 * PAGE;
    e.map_anon(spacer_va, 1, RW, MAP_PRIVATE);

    // Back page 0, discard page 1 via MADV_DONTNEED (keeping a single 2-page MAP_SHARED
    // VMA), allocate a spacer extent, then re-back page 1 so page 0 and page 1 occupy
    // two separate, non-contiguous ActiveRuns within the same VMA.
    e.mm.copy_out(e.space, BASE, b"SHARED_P0_INIT!!").unwrap();
    e.mm.madvise(&e.thread, e.space, BASE + PAGE, PAGE, Madvise::DontNeed)
        .unwrap();
    e.mm.copy_out(e.space, spacer_va, b"SPACER_EXTENT!!!")
        .unwrap();
    e.mm.copy_out(e.space, BASE + PAGE, b"SHARED_P1_INIT!!")
        .unwrap();

    let p0_slice = e.mm.backing_slice_for_page(e.space, BASE).unwrap().unwrap();
    let p1_slice =
        e.mm.backing_slice_for_page(e.space, BASE + PAGE)
            .unwrap()
            .unwrap();
    assert!(
        p0_slice.extent != p1_slice.extent || p0_slice.start_page + 1 != p1_slice.start_page,
        "test setup requires fragmented MAP_SHARED runs"
    );

    // Fork shares both separate ActiveRuns with child (refcount == 2 on each).
    let child = e.mm.fork_cow(&e.thread, e.space).unwrap();

    // Case 3 must refuse to coalesce/relocate externally shared MAP_SHARED runs.
    assert_eq!(
        e.mm.pin_backing(e.space, BASE, 2 * PAGE, true).unwrap_err(),
        MmError::Busy
    );
    assert_eq!(e.mm.has_pinned_ranges(e.space), Ok(false));

    // Parent/child MAP_SHARED coherence remains intact on both pages.
    e.mm.copy_out(e.space, BASE, b"PARENT_SHARED_0!").unwrap();
    e.mm.copy_out(child, BASE + PAGE, b"CHILD_SHARED_1!!")
        .unwrap();

    let mut child_p0 = [0u8; 16];
    let mut parent_p1 = [0u8; 16];
    e.mm.copy_in(child, BASE, &mut child_p0).unwrap();
    e.mm.copy_in(e.space, BASE + PAGE, &mut parent_p1).unwrap();
    assert_eq!(&child_p0, b"PARENT_SHARED_0!");
    assert_eq!(&parent_p1, b"CHILD_SHARED_1!!");

    e.mm.destroy_address_space(&e.thread, child).unwrap();
}
