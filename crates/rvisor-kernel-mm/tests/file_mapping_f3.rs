#![forbid(unsafe_code)]

//! Comprehensive tests for Package F3 (`FileContent`, extent-backed page cache,
//! reverse map, `MAP_SHARED` & `MAP_PRIVATE` file `mmap`, `SIGBUS`, Hazard A:F6,
//! imprecise `ptrace` faults, lazy `FileBacking`, `fork_cow`, and multi-threaded
//! lock-order stress).

mod common;

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::Duration;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::mm::{
    MAP_ANONYMOUS, MAP_FIXED, MAP_FIXED_NOREPLACE, MAP_PRIVATE, MAP_SHARED, PROT_READ, PROT_WRITE,
};
use rvisor_kernel_abi::signal::{BUS_ADRERR, SEGV_ACCERR, SIGBUS};
use rvisor_kernel_arch::arm64::ARM64_LAYOUT;
use rvisor_kernel_arch::{ActiveArch, AddressSpaceLayout, Arch, Regs};
use rvisor_kernel_core::kind::FileContent;
use rvisor_kernel_core::{
    Access, DirtyFrames, Exit, GuestRange, MapSource, Platform, PlatformCaps, PlatformError, Prot,
    SpaceId, VcpuConfig, VcpuId,
};
use rvisor_kernel_frames::{ExtentId, ExtentPool, ExtentSlice, PAGE_SIZE};
use rvisor_kernel_mm::{
    FaultError, FaultResolution, FileBacking, FileExtentInit, ForkHints, MappingKind, MmConfig,
    MmError, MmManager, PageInExtent, PageInOutcome,
};
use rvisor_kernel_table::{Handle, QuiescenceDomain, TableSet, held_lock_count};

use common::{GuestOp, MockPlatform, PlatformOpKind, mock_host};

const PAGE_U64: u64 = PAGE_SIZE as u64;

fn vcpu_cfg(id: u32) -> VcpuConfig {
    VcpuConfig {
        id: VcpuId(id),
        cpu_features: Default::default(),
    }
}

/// Helper: run a `MockPlatform` vCPU program to completion, resolving any page faults via `mm.handle_fault`
/// and returning all `FaultResolution`s (or the first `FaultError`).
fn run_vcpu_resolving_faults(
    mm: &MmManager<MockPlatform>,
    platform: &MockPlatform,
    as_h: Handle<rvisor_kernel_core::kind::AddressSpace>,
    vcpu: VcpuId,
    regs: &mut Regs,
) -> Result<Vec<FaultResolution>, FaultError> {
    let pspace = mm.platform_space(as_h).expect("platform_space");
    let mut resolutions = Vec::new();
    loop {
        match platform.run(vcpu, pspace, regs).expect("platform.run") {
            Exit::Syscall => return Ok(resolutions),
            Exit::Fault { addr, access } => {
                let res = mm.handle_fault(as_h, addr, access)?;
                resolutions.push(res);
            }
            other => panic!("unexpected vCPU exit: {other:?}"),
        }
    }
}

/// Pluggable lazy `FileBacking` for tests that asserts `held_lock_count() == 0` on every
/// `page_in`, supports read-ahead extents, sparse holes, and injected I/O errors.
struct TestLazyBacking {
    /// Backing bytes (may be shorter than file size; pages beyond or marked hole return `Ok(None)`).
    data: Vec<u8>,
    /// Number of pages to return per read-ahead call (1 or 2).
    readahead_pages: u32,
    /// Optional page index that returns `Err(MmError::BackingIo)`.
    io_error_page: Option<u64>,
    /// Optional page index that explicitly reports a sparse hole (`Ok(None)`).
    hole_page: Option<u64>,
    /// Whether returned extents are marked `cow_on_write = true`.
    cow_on_write: bool,
    /// Counts how many times `page_in` was called.
    page_in_calls: AtomicUsize,
}

impl FileBacking for TestLazyBacking {
    fn page_in(&self, file_page: u64, pool: &ExtentPool) -> Result<PageInOutcome, MmError> {
        assert_eq!(
            held_lock_count(),
            0,
            "FileBacking::page_in MUST be invoked with zero kernel locks held!"
        );
        self.page_in_calls.fetch_add(1, Ordering::Relaxed);

        if self.io_error_page == Some(file_page) {
            return Err(MmError::BackingIo);
        }
        if self.hole_page == Some(file_page) {
            return Ok(PageInOutcome::ZeroRun {
                file_page_start: file_page,
                page_count: 1,
                direct_private: false,
            });
        }

        let start_byte = (file_page as usize).saturating_mul(PAGE_SIZE);
        if start_byte >= self.data.len() {
            return Ok(PageInOutcome::ZeroRun {
                file_page_start: file_page,
                page_count: 1,
                direct_private: false,
            });
        }

        let total_pages = self.data.len().div_ceil(PAGE_SIZE) as u64;
        let max_ra = (total_pages - file_page).min(self.readahead_pages as u64) as u32;
        // Stop read-ahead before an explicit hole or error page.
        let mut count = 1u32;
        while count < max_ra {
            let p = file_page + (count as u64);
            if self.hole_page == Some(p) || self.io_error_page == Some(p) {
                break;
            }
            count += 1;
        }

        let slice = pool.alloc_extent(count)?;
        let copy_end = (start_byte + (count as usize) * PAGE_SIZE).min(self.data.len());
        let src = &self.data[start_byte..copy_end];
        if !src.is_empty() && pool.copy_to_guest(slice.extent, 0, src).is_err() {
            let _ = pool.release_range(slice);
            return Err(MmError::BackingIo);
        }

        Ok(PageInOutcome::Loaded(PageInExtent {
            file_page_start: file_page,
            slice,
            cow_on_write: self.cow_on_write,
        }))
    }
}

// =============================================================================
// 1. MAP_SHARED coherency between address spaces + read_file / write_file
// =============================================================================

#[test]
fn f3_map_shared_coherency_between_address_spaces_and_read_write_file() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap();
    let thread = mm.quiescence().register();

    let as_a = mm.create_address_space(&thread).unwrap();
    let as_b = mm.create_address_space(&thread).unwrap();

    // Create a 3-page file populated with initial pattern.
    let mut initial = vec![0u8; 3 * PAGE_SIZE];
    for p in 0..3usize {
        initial[p * PAGE_SIZE..p * PAGE_SIZE + 8]
            .copy_from_slice(&(0x1000_0000_0000_0000u64 + p as u64).to_le_bytes());
    }
    let fc = mm
        .create_file_content_from_bytes(&thread, &initial)
        .unwrap();
    assert_eq!(mm.file_content_size(fc).unwrap(), 3 * PAGE_U64);

    // Map full 3 pages in AS A (file offset 0) and pages 1..3 in AS B (file offset PAGE_SIZE).
    let va_a = mm
        .mmap_file(
            &thread,
            as_a,
            0,
            3 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_SHARED,
            fc,
            0,
        )
        .unwrap();
    let va_b = mm
        .mmap_file(
            &thread,
            as_b,
            0,
            2 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_SHARED,
            fc,
            PAGE_U64,
        )
        .unwrap();

    assert_eq!(mm.file_content_rmap_entries(fc).unwrap().len(), 2);
    // Cannot destroy FileContent while mapped!
    assert_eq!(mm.destroy_file_content(&thread, fc), Err(MmError::Busy));

    // Initial read from both AS A and AS B matches file contents.
    assert_eq!(
        mm.read_guest_u64(as_a, va_a + PAGE_U64).unwrap(),
        0x1000_0000_0000_0001
    );
    assert_eq!(
        mm.read_guest_u64(as_b, va_b).unwrap(),
        0x1000_0000_0000_0001
    );

    // Guest store through AS A on page 1 is immediately visible in AS B (at va_b) and read_file!
    let vcpu_a = platform.new_vcpu(&vcpu_cfg(1)).unwrap();
    let mut regs_a = Regs::default();
    platform.push_op(
        vcpu_a,
        GuestOp::WriteU64(va_a + PAGE_U64 + 16, 0xDEAD_BEEF_CAFE_BABE),
    );
    run_vcpu_resolving_faults(&mm, &platform, as_a, vcpu_a, &mut regs_a).unwrap();

    assert_eq!(
        mm.read_guest_u64(as_b, va_b + 16).unwrap(),
        0xDEAD_BEEF_CAFE_BABE
    );
    let mut file_buf = [0u8; 8];
    assert_eq!(mm.read_file(fc, PAGE_U64 + 16, &mut file_buf).unwrap(), 8);
    assert_eq!(u64::from_le_bytes(file_buf), 0xDEAD_BEEF_CAFE_BABE);

    // Warden write_file marks R2 dirty and is immediately visible to both AS A and AS B!
    let _ = pool.drain_dirty();
    let marker = 0x9988_7766_5544_3322u64;
    assert_eq!(
        mm.write_file(fc, 2 * PAGE_U64 + 64, &marker.to_le_bytes())
            .unwrap(),
        8
    );
    let dirty = pool.drain_dirty();
    assert!(
        !dirty.is_empty(),
        "write_file must mark R2 software dirty bits"
    );
    assert_eq!(
        mm.read_guest_u64(as_a, va_a + 2 * PAGE_U64 + 64).unwrap(),
        marker
    );
    assert_eq!(
        mm.read_guest_u64(as_b, va_b + PAGE_U64 + 64).unwrap(),
        marker
    );

    // Clean teardown removes rmap entries and reclaims all frames (only trampoline remains).
    mm.destroy_address_space(&thread, as_a).unwrap();
    assert_eq!(mm.file_content_rmap_entries(fc).unwrap().len(), 1);
    mm.destroy_address_space(&thread, as_b).unwrap();
    assert_eq!(mm.file_content_rmap_entries(fc).unwrap().len(), 0);
    mm.destroy_file_content(&thread, fc).unwrap();
    assert_eq!(
        pool.live_frames(),
        1,
        "only shared trampoline should remain"
    );
}

// =============================================================================
// 2. Hazard A:F6 exact test — write-protect -> copy-up -> sync invalidation -> truncate SIGBUS
// =============================================================================

#[test]
fn f3_hazard_a_f6_shared_write_protect_copy_up_and_truncate_sigbus() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap();
    let thread = mm.quiescence().register();

    let as_a = mm.create_address_space(&thread).unwrap();
    let as_b = mm.create_address_space(&thread).unwrap();

    // 4-page file with distinct u64 magic per page.
    let mut bytes = vec![0u8; 4 * PAGE_SIZE];
    for p in 0..4u64 {
        let off = (p as usize) * PAGE_SIZE;
        bytes[off..off + 8].copy_from_slice(&(0xAAAA_0000_0000_0000u64 + p).to_le_bytes());
    }
    let fc = mm.create_file_content_from_bytes(&thread, &bytes).unwrap();

    // Retain an external snapshot reference on page 0..4 BEFORE write-protect to verify
    // that copy-up NEVER mutates the frozen snapshot backing!
    let (orig_p1_slice, _) = mm.file_content_extent_for_page(fc, 1).unwrap().unwrap();
    let snapshot_p1_ref = pool.share_range(orig_p1_slice).unwrap();
    let (orig_p2_slice, _) = mm.file_content_extent_for_page(fc, 2).unwrap().unwrap();
    let snapshot_p2_ref = pool.share_range(orig_p2_slice).unwrap();

    // Both A and B map all 4 pages MAP_SHARED RW. Also create a self-alias in A!
    let va_a = mm
        .mmap_file(
            &thread,
            as_a,
            0,
            4 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_SHARED,
            fc,
            0,
        )
        .unwrap();
    let va_a_alias = mm
        .mmap_file(
            &thread,
            as_a,
            0,
            4 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_SHARED,
            fc,
            0,
        )
        .unwrap();
    let va_b = mm
        .mmap_file(
            &thread,
            as_b,
            0,
            4 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_SHARED,
            fc,
            0,
        )
        .unwrap();

    // Fault all 4 pages RW into A, A's alias, and B so all hardware PTEs are live.
    for p in 0..4u64 {
        mm.handle_fault(as_a, va_a + p * PAGE_U64, Access::READ)
            .unwrap();
        mm.handle_fault(as_a, va_a_alias + p * PAGE_U64, Access::READ)
            .unwrap();
        mm.handle_fault(as_b, va_b + p * PAGE_U64, Access::READ)
            .unwrap();
    }
    let pspace_a = mm.platform_space(as_a).unwrap();
    let pspace_b = mm.platform_space(as_b).unwrap();
    assert_eq!(
        platform
            .lookup_page(pspace_b, va_b + PAGE_U64)
            .unwrap()
            .prot,
        Prot::READ.union(Prot::WRITE)
    );

    // Phase 1: Write-protect FileContent (modeling snapshot freeze!).
    mm.write_protect_file_content(fc).unwrap();
    for p in 0..4u64 {
        assert_eq!(
            mm.installed_prot(as_a, va_a + p * PAGE_U64).unwrap(),
            Some(Prot::READ)
        );
        assert_eq!(
            mm.installed_prot(as_a, va_a_alias + p * PAGE_U64).unwrap(),
            Some(Prot::READ)
        );
        assert_eq!(
            mm.installed_prot(as_b, va_b + p * PAGE_U64).unwrap(),
            Some(Prot::READ)
        );
        assert_eq!(
            platform
                .lookup_page(pspace_b, va_b + p * PAGE_U64)
                .unwrap()
                .prot,
            Prot::READ
        );
    }

    // Phase 2: Guest A writes to page 1 (via ptrace Access::UNKNOWN fault!) -> triggers copy-up!
    let vcpu_a = platform.new_vcpu(&vcpu_cfg(10)).unwrap();
    let mut regs_a = Regs::default();
    let new_val_p1 = 0xBBBB_1111_2222_3333u64;
    platform.push_op(vcpu_a, GuestOp::WriteU64(va_a + PAGE_U64, new_val_p1));
    let res = run_vcpu_resolving_faults(&mm, &platform, as_a, vcpu_a, &mut regs_a).unwrap();
    assert_eq!(res.len(), 1);
    assert!(
        res[0].cow_broken(),
        "MAP_SHARED write after write-protect must copy-up"
    );

    // CRITICAL Hazard A:F6 check:
    // 1. B's stale hardware PTE AND A's self-alias PTE for page 1 MUST ALREADY be unmapped synchronously!
    assert_eq!(
        platform.lookup_page(pspace_b, va_b + PAGE_U64),
        None,
        "B's stale page-1 PTE MUST be synchronously unmapped before writer continues!"
    );
    assert_eq!(
        platform.lookup_page(pspace_a, va_a_alias + PAGE_U64),
        None,
        "A's self-alias stale page-1 PTE MUST be synchronously unmapped!"
    );
    // 2. Untouched pages (0, 2, 3) in B were NOT invalidated and remain on original extent!
    assert!(platform.lookup_page(pspace_b, va_b).is_some());
    assert!(
        platform
            .lookup_page(pspace_b, va_b + 2 * PAGE_U64)
            .is_some()
    );
    let (new_p1_slice, new_p1_cow) = mm.file_content_extent_for_page(fc, 1).unwrap().unwrap();
    assert_ne!(new_p1_slice.extent, orig_p1_slice.extent);
    assert!(!new_p1_cow);
    let (still_p2_slice, still_p2_cow) = mm.file_content_extent_for_page(fc, 2).unwrap().unwrap();
    assert_eq!(still_p2_slice, orig_p2_slice);
    assert!(still_p2_cow);

    // 3. Frozen snapshot extent still contains the untouched pre-write bytes!
    assert_eq!(
        pool.read_u64(snapshot_p1_ref.extent, snapshot_p1_ref.byte_offset())
            .unwrap(),
        0xAAAA_0000_0000_0001
    );

    // 4. Guest B reads page 1 -> faults in NEW extent and immediately sees A's new bytes!
    let vcpu_b = platform.new_vcpu(&vcpu_cfg(11)).unwrap();
    let mut regs_b = Regs::default();
    platform.push_op(vcpu_b, GuestOp::ReadU64(va_b + PAGE_U64));
    run_vcpu_resolving_faults(&mm, &platform, as_b, vcpu_b, &mut regs_b).unwrap();
    assert_eq!(
        ActiveArch::syscall_ret(&regs_b),
        new_val_p1,
        "B MUST observe A's new bytes after copy-up, NEVER stale bytes!"
    );
    // A's self-alias also sees the new bytes!
    assert_eq!(
        mm.read_guest_u64(as_a, va_a_alias + PAGE_U64).unwrap(),
        new_val_p1
    );

    // Phase 3: Test write_protect_address_space(as_a) + warden copy_out triggering copy-up on page 2!
    mm.write_protect_address_space(as_a).unwrap();
    assert_eq!(
        mm.installed_prot(as_b, va_b + 2 * PAGE_U64).unwrap(),
        Some(Prot::READ)
    );
    let new_val_p2 = 0xCCCC_4444_5555_6666u64;
    mm.write_guest_u64(as_a, va_a + 2 * PAGE_U64, new_val_p2)
        .unwrap();
    assert_eq!(platform.lookup_page(pspace_b, va_b + 2 * PAGE_U64), None);
    assert_eq!(
        mm.read_guest_u64(as_b, va_b + 2 * PAGE_U64).unwrap(),
        new_val_p2
    );
    assert_eq!(
        pool.read_u64(snapshot_p2_ref.extent, snapshot_p2_ref.byte_offset())
            .unwrap(),
        0xAAAA_0000_0000_0002
    );

    // Phase 4: Truncate file shorter (4 pages -> 2 pages) and expect SIGBUS in B (and A)!
    mm.truncate_file(fc, 2 * PAGE_U64).unwrap();
    assert_eq!(mm.file_content_size(fc).unwrap(), 2 * PAGE_U64);

    // Synchronously unmapped from hardware page tables of BOTH A and B!
    assert_eq!(platform.lookup_page(pspace_a, va_a + 2 * PAGE_U64), None);
    assert_eq!(platform.lookup_page(pspace_a, va_a + 3 * PAGE_U64), None);
    assert_eq!(platform.lookup_page(pspace_b, va_b + 2 * PAGE_U64), None);
    assert_eq!(platform.lookup_page(pspace_b, va_b + 3 * PAGE_U64), None);
    // Pages 0 and 1 remain intact!
    assert_eq!(
        mm.read_guest_u64(as_b, va_b + PAGE_U64).unwrap(),
        new_val_p1
    );

    // Guest B reads truncated page 2 -> MUST fail with FaultError::SigBus (BUS_ADRERR)!
    platform.push_op(vcpu_b, GuestOp::ReadU64(va_b + 2 * PAGE_U64 + 32));
    let bus_err = run_vcpu_resolving_faults(&mm, &platform, as_b, vcpu_b, &mut regs_b)
        .expect_err("truncated page MUST fault with SIGBUS");
    assert_eq!(
        bus_err,
        FaultError::SigBus {
            code: BUS_ADRERR,
            addr: va_b + 2 * PAGE_U64 + 32,
        }
    );
    let siginfo = bus_err.to_siginfo().expect("SigBus produces SigInfo");
    assert_eq!(siginfo.signo, SIGBUS);
    assert_eq!(siginfo.code, BUS_ADRERR);
    assert_eq!(siginfo.addr(), va_b + 2 * PAGE_U64 + 32);

    // copy_in / copy_out past EOF returns MmError::BusError (errno = EFAULT).
    let copy_err = mm.read_guest_u64(as_b, va_b + 3 * PAGE_U64).unwrap_err();
    assert!(matches!(copy_err, MmError::BusError { .. }));
    assert_eq!(copy_err.to_errno(), Errno::EFAULT);

    // Cleanup and leak verification.
    pool.release_range(snapshot_p1_ref).unwrap();
    pool.release_range(snapshot_p2_ref).unwrap();
    mm.destroy_address_space(&thread, as_a).unwrap();
    mm.destroy_address_space(&thread, as_b).unwrap();
    mm.destroy_file_content(&thread, fc).unwrap();
    assert_eq!(pool.live_frames(), 1);
}

// =============================================================================
// 3. MAP_PRIVATE CoW isolation, clean page updates, and truncate SIGBUS
// =============================================================================

#[test]
fn f3_map_private_cow_isolation_unmodified_sees_updates_and_truncate_sigbus() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap();
    let thread = mm.quiescence().register();

    let as_shared = mm.create_address_space(&thread).unwrap();
    let as_priv = mm.create_address_space(&thread).unwrap();

    let mut data = vec![0u8; 3 * PAGE_SIZE];
    for p in 0..3u64 {
        let off = (p as usize) * PAGE_SIZE;
        data[off..off + 8].copy_from_slice(&(0x100 + p).to_le_bytes());
    }
    let fc = mm.create_file_content_from_bytes(&thread, &data).unwrap();

    let va_s = mm
        .mmap_file(
            &thread,
            as_shared,
            0,
            3 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_SHARED,
            fc,
            0,
        )
        .unwrap();
    let va_p = mm
        .mmap_file(
            &thread,
            as_priv,
            0,
            3 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_PRIVATE,
            fc,
            0,
        )
        .unwrap();

    // Private mapping reads pages 0, 1, 2 -> mapped RO sharing FileContent's extents.
    for p in 0..3u64 {
        assert_eq!(
            mm.read_guest_u64(as_priv, va_p + p * PAGE_U64).unwrap(),
            0x100 + p
        );
        assert_eq!(
            mm.installed_prot(as_priv, va_p + p * PAGE_U64).unwrap(),
            Some(Prot::READ)
        );
    }

    // Shared writer updates page 0 in-place, and write_file updates page 1 after write-protect (copy-up).
    mm.write_guest_u64(as_shared, va_s, 0x200).unwrap();
    mm.write_protect_file_content(fc).unwrap();
    mm.write_file(fc, PAGE_U64, &0x201u64.to_le_bytes())
        .unwrap();

    // Unmodified MAP_PRIVATE pages 0 and 1 see the FileContent updates!
    assert_eq!(mm.read_guest_u64(as_priv, va_p).unwrap(), 0x200);
    assert_eq!(mm.read_guest_u64(as_priv, va_p + PAGE_U64).unwrap(), 0x201);

    // Now MAP_PRIVATE writes to page 0 (via copy_out) and page 1 (via zero_user) -> breaks CoW!
    let _ = pool.drain_dirty();
    mm.write_guest_u64(as_priv, va_p, 0x9999).unwrap();
    mm.zero_user(as_priv, va_p + PAGE_U64, 8).unwrap();
    assert!(!pool.drain_dirty().is_empty());

    // FileContent and MAP_SHARED peer are UNTOUCHED!
    assert_eq!(mm.read_guest_u64(as_shared, va_s).unwrap(), 0x200);
    assert_eq!(
        mm.read_guest_u64(as_shared, va_s + PAGE_U64).unwrap(),
        0x201
    );
    assert_eq!(mm.read_guest_u64(as_priv, va_p).unwrap(), 0x9999);
    assert_eq!(mm.read_guest_u64(as_priv, va_p + PAGE_U64).unwrap(), 0);

    // Subsequent copy-up on FileContent page 0 does NOT touch MAP_PRIVATE's CoW-broken page 0!
    mm.write_protect_file_content(fc).unwrap();
    mm.write_file(fc, 0, &0x300u64.to_le_bytes()).unwrap();
    assert_eq!(mm.read_guest_u64(as_shared, va_s).unwrap(), 0x300);
    assert_eq!(mm.read_guest_u64(as_priv, va_p).unwrap(), 0x9999);
    // Clean page 2 still sees FileContent updates.
    mm.write_file(fc, 2 * PAGE_U64, &0x302u64.to_le_bytes())
        .unwrap();
    assert_eq!(
        mm.read_guest_u64(as_priv, va_p + 2 * PAGE_U64).unwrap(),
        0x302
    );

    // Truncating file to 0 invalidates EVEN CoW-broken MAP_PRIVATE pages -> SIGBUS!
    mm.truncate_file(fc, 0).unwrap();
    assert_eq!(
        mm.handle_fault(as_priv, va_p, Access::READ),
        Err(FaultError::bus_error(va_p))
    );
    assert_eq!(
        mm.handle_fault(as_priv, va_p + PAGE_U64, Access::WRITE),
        Err(FaultError::bus_error(va_p + PAGE_U64))
    );

    mm.destroy_address_space(&thread, as_shared).unwrap();
    mm.destroy_address_space(&thread, as_priv).unwrap();
    mm.destroy_file_content(&thread, fc).unwrap();
    assert_eq!(pool.live_frames(), 1);
}

// =============================================================================
// 4. Imprecise ptrace Access::UNKNOWN sequences on MAP_SHARED and MAP_PRIVATE
// =============================================================================

#[test]
fn f3_imprecise_ptrace_access_unknown_shared_and_private_fault_sequences() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap();
    let thread = mm.quiescence().register();

    let as_h = mm.create_address_space(&thread).unwrap();
    let as_peer = mm.create_address_space(&thread).unwrap();

    // Base read-only extent (`cow_on_write = true`, caller keeps ref!).
    let base_slice = pool.alloc_extent(2).unwrap();
    pool.write_u64(base_slice.extent, 0, 0xAAAA_1111).unwrap();
    pool.write_u64(base_slice.extent, PAGE_U64, 0xBBBB_2222)
        .unwrap();
    let fc = mm
        .create_file_content_from_extents(
            &thread,
            2 * PAGE_U64,
            &[FileExtentInit {
                file_page: 0,
                slice: base_slice,
                share_ref: true,
                cow_on_write: true,
            }],
        )
        .unwrap();

    let va_shared = mm
        .mmap_file(
            &thread,
            as_h,
            0,
            2 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_SHARED,
            fc,
            0,
        )
        .unwrap();
    let va_priv = mm
        .mmap_file(
            &thread,
            as_h,
            0,
            2 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_PRIVATE,
            fc,
            0,
        )
        .unwrap();
    let va_ro = mm
        .mmap_file(&thread, as_h, 0, PAGE_U64, Prot::READ, MAP_SHARED, fc, 0)
        .unwrap();
    let va_peer = mm
        .mmap_file(
            &thread,
            as_peer,
            0,
            2 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_SHARED,
            fc,
            0,
        )
        .unwrap();

    // Peer reads page 0 first -> mapped RO sharing `base_slice`.
    let vcpu_peer = platform.new_vcpu(&vcpu_cfg(20)).unwrap();
    let mut regs_peer = Regs::default();
    platform.push_op(vcpu_peer, GuestOp::ReadU64(va_peer));
    let peer_res =
        run_vcpu_resolving_faults(&mm, &platform, as_peer, vcpu_peer, &mut regs_peer).unwrap();
    assert_eq!(peer_res.len(), 1);
    assert_eq!(peer_res[0].installed_prot(), Prot::READ);
    assert!(!peer_res[0].cow_broken());
    assert_eq!(ActiveArch::syscall_ret(&regs_peer), 0xAAAA_1111);

    // 1. MAP_SHARED on cow_on_write extent: ReadU64 -> 1st UNKNOWN maps RO (NO copy-up!),
    //    then WriteU64 -> 2nd UNKNOWN triggers copy-up + invalidates peer!
    let vcpu = platform.new_vcpu(&vcpu_cfg(21)).unwrap();
    let mut regs = Regs::default();
    platform.push_op(vcpu, GuestOp::ReadU64(va_shared));
    let r1 = run_vcpu_resolving_faults(&mm, &platform, as_h, vcpu, &mut regs).unwrap();
    assert_eq!(r1.len(), 1);
    assert_eq!(r1[0].installed_prot(), Prot::READ);
    assert!(!r1[0].cow_broken());
    assert_eq!(ActiveArch::syscall_ret(&regs), 0xAAAA_1111);

    platform.push_op(vcpu, GuestOp::WriteU64(va_shared, 0xCCCC_3333));
    let r2 = run_vcpu_resolving_faults(&mm, &platform, as_h, vcpu, &mut regs).unwrap();
    assert_eq!(r2.len(), 1);
    assert!(r2[0].cow_broken());
    assert_eq!(r2[0].installed_prot(), Prot::READ.union(Prot::WRITE));
    // Base extent untouched; peer sees new value!
    assert_eq!(pool.read_u64(base_slice.extent, 0).unwrap(), 0xAAAA_1111);
    assert_eq!(mm.read_guest_u64(as_peer, va_peer).unwrap(), 0xCCCC_3333);

    // 2. MAP_PRIVATE: ReadU64 -> 1st UNKNOWN maps RO (no CoW), WriteU64 -> 2nd UNKNOWN breaks CoW!
    platform.push_op(vcpu, GuestOp::ReadU64(va_priv + PAGE_U64));
    let p1 = run_vcpu_resolving_faults(&mm, &platform, as_h, vcpu, &mut regs).unwrap();
    assert_eq!(p1.len(), 1);
    assert_eq!(p1[0].installed_prot(), Prot::READ);
    assert!(!p1[0].cow_broken());
    assert_eq!(ActiveArch::syscall_ret(&regs), 0xBBBB_2222);

    platform.push_op(vcpu, GuestOp::WriteU64(va_priv + PAGE_U64, 0xDDDD_4444));
    let p2 = run_vcpu_resolving_faults(&mm, &platform, as_h, vcpu, &mut regs).unwrap();
    assert_eq!(p2.len(), 1);
    assert!(p2[0].cow_broken());
    assert_eq!(p2[0].installed_prot(), Prot::READ.union(Prot::WRITE));
    assert_eq!(
        mm.read_guest_u64(as_h, va_priv + PAGE_U64).unwrap(),
        0xDDDD_4444
    );
    // FileContent page 1 still has base value!
    assert_eq!(
        mm.read_guest_u64(as_peer, va_peer + PAGE_U64).unwrap(),
        0xBBBB_2222
    );

    // 3. Write to PROT_READ-only file VMA arrives as Access::UNKNOWN -> SEGV_ACCERR!
    platform.push_op(vcpu, GuestOp::ReadU64(va_ro));
    run_vcpu_resolving_faults(&mm, &platform, as_h, vcpu, &mut regs).unwrap();
    platform.push_op(vcpu, GuestOp::WriteU64(va_ro, 1));
    let err = run_vcpu_resolving_faults(&mm, &platform, as_h, vcpu, &mut regs).unwrap_err();
    assert_eq!(
        err,
        FaultError::SigSegv {
            code: SEGV_ACCERR,
            addr: va_ro,
        }
    );

    pool.release_range(base_slice).unwrap();
    mm.destroy_address_space(&thread, as_h).unwrap();
    mm.destroy_address_space(&thread, as_peer).unwrap();
    mm.destroy_file_content(&thread, fc).unwrap();
    assert_eq!(pool.live_frames(), 1);
}

// =============================================================================
// 5. fork_cow with MAP_SHARED, MAP_PRIVATE (clean + CoW-broken + sparse hole), rmap cleanup
// =============================================================================

#[test]
fn f3_fork_cow_preserves_map_shared_and_map_private_and_rmap_cleanup() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap();
    let thread = mm.quiescence().register();

    let parent = mm.create_address_space(&thread).unwrap();

    let fc_shared = mm
        .create_file_content_from_bytes(&thread, &[0x11u8; 2 * PAGE_SIZE])
        .unwrap();
    let fc_priv = mm
        .create_file_content_from_bytes(&thread, &[0x22u8; 2 * PAGE_SIZE])
        .unwrap();
    let fc_sparse = mm
        .create_file_content_with_size(&thread, 2 * PAGE_U64)
        .unwrap();

    let va_s = mm
        .mmap_file(
            &thread,
            parent,
            0,
            2 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_SHARED,
            fc_shared,
            0,
        )
        .unwrap();
    let va_p = mm
        .mmap_file(
            &thread,
            parent,
            0,
            2 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_PRIVATE,
            fc_priv,
            0,
        )
        .unwrap();
    let va_sp = mm
        .mmap_file(
            &thread,
            parent,
            0,
            2 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_PRIVATE,
            fc_sparse,
            0,
        )
        .unwrap();

    // Pre-fork state:
    // - fc_shared: write page 0.
    mm.write_guest_u64(parent, va_s, 0xAAAA_0001).unwrap();
    // - fc_priv: page 0 left CLEAN (read only); page 1 CoW-broken with parent private data!
    assert_eq!(
        mm.read_guest_u64(parent, va_p).unwrap(),
        0x2222_2222_2222_2222
    );
    mm.write_guest_u64(parent, va_p + PAGE_U64, 0x7777_8888_9999_AAAA)
        .unwrap();
    // - fc_sparse: explicit WRITE directly onto sparse hole -> private CoW page, fc_sparse still 0 cached pages!
    mm.handle_fault(parent, va_sp, Access::WRITE).unwrap();
    mm.write_guest_u64(parent, va_sp, 0x5EC0_5EC0_5EC0_5EC0)
        .unwrap();
    assert_eq!(mm.file_content_info(fc_sparse).unwrap().cached_pages, 0);

    // Fork parent -> child!
    let child = mm.fork_cow(&thread, parent).unwrap();

    assert_eq!(mm.file_content_rmap_entries(fc_shared).unwrap().len(), 2);
    assert_eq!(mm.file_content_rmap_entries(fc_priv).unwrap().len(), 2);
    assert_eq!(mm.file_content_rmap_entries(fc_sparse).unwrap().len(), 2);

    // 1. MAP_SHARED stays shared writable between parent and child!
    assert_eq!(mm.read_guest_u64(child, va_s).unwrap(), 0xAAAA_0001);
    mm.write_guest_u64(child, va_s + 8, 0xBBBB_0002).unwrap();
    assert_eq!(mm.read_guest_u64(parent, va_s + 8).unwrap(), 0xBBBB_0002);
    mm.write_guest_u64(parent, va_s + PAGE_U64, 0xCCCC_0003)
        .unwrap();
    assert_eq!(
        mm.read_guest_u64(child, va_s + PAGE_U64).unwrap(),
        0xCCCC_0003
    );

    // 2. MAP_PRIVATE clean page 0: both see FileContent update until one writes!
    mm.write_file(fc_priv, 0, &0x3333_3333_3333_3333u64.to_le_bytes())
        .unwrap();
    assert_eq!(
        mm.read_guest_u64(parent, va_p).unwrap(),
        0x3333_3333_3333_3333
    );
    assert_eq!(
        mm.read_guest_u64(child, va_p).unwrap(),
        0x3333_3333_3333_3333
    );
    mm.write_guest_u64(child, va_p, 0x4444_4444_4444_4444)
        .unwrap();
    assert_eq!(
        mm.read_guest_u64(parent, va_p).unwrap(),
        0x3333_3333_3333_3333
    );

    // 3. MAP_PRIVATE pre-fork CoW-broken page 1: child inherits parent's private bytes,
    //    parent and child are isolated from each other AND from FileContent!
    assert_eq!(
        mm.read_guest_u64(child, va_p + PAGE_U64).unwrap(),
        0x7777_8888_9999_AAAA
    );
    mm.write_guest_u64(parent, va_p + PAGE_U64, 0x1111_2222_3333_4444)
        .unwrap();
    assert_eq!(
        mm.read_guest_u64(child, va_p + PAGE_U64).unwrap(),
        0x7777_8888_9999_AAAA
    );
    mm.write_guest_u64(child, va_p + PAGE_U64, 0x5555_6666_7777_8888)
        .unwrap();
    assert_eq!(
        mm.read_guest_u64(parent, va_p + PAGE_U64).unwrap(),
        0x1111_2222_3333_4444
    );

    // 4. MAP_PRIVATE pre-fork CoW-broken page over a SPARSE HOLE: child reads parent's secret!
    assert_eq!(
        mm.read_guest_u64(child, va_sp).unwrap(),
        0x5EC0_5EC0_5EC0_5EC0
    );
    assert_eq!(mm.file_content_info(fc_sparse).unwrap().cached_pages, 0);
    mm.write_guest_u64(child, va_sp, 0x9999).unwrap();
    assert_eq!(
        mm.read_guest_u64(parent, va_sp).unwrap(),
        0x5EC0_5EC0_5EC0_5EC0
    );

    // 5. Truncate reaches BOTH parent and child (even CoW-broken private pages -> SIGBUS!).
    mm.truncate_file(fc_priv, PAGE_U64).unwrap();
    assert_eq!(
        mm.handle_fault(parent, va_p + PAGE_U64, Access::READ),
        Err(FaultError::bus_error(va_p + PAGE_U64))
    );
    assert_eq!(
        mm.handle_fault(child, va_p + PAGE_U64, Access::READ),
        Err(FaultError::bus_error(va_p + PAGE_U64))
    );

    // 6. Clean rmap & extent teardown.
    mm.munmap(&thread, child, va_s, 2 * PAGE_U64).unwrap();
    assert_eq!(mm.file_content_rmap_entries(fc_shared).unwrap().len(), 1);
    mm.destroy_address_space(&thread, child).unwrap();
    assert_eq!(mm.file_content_rmap_entries(fc_priv).unwrap().len(), 1);
    assert_eq!(mm.file_content_rmap_entries(fc_sparse).unwrap().len(), 1);

    mm.destroy_address_space(&thread, parent).unwrap();
    for fc in [fc_shared, fc_priv, fc_sparse] {
        assert_eq!(mm.file_content_rmap_entries(fc).unwrap().len(), 0);
        mm.destroy_file_content(&thread, fc).unwrap();
    }
    assert_eq!(pool.live_frames(), 1);
}

// =============================================================================
// 6. Extent-level copy-up (only touched subrange copied) + clone_file_content
// =============================================================================

#[test]
fn f3_extent_level_copy_up_only_copies_touched_subrange_and_clone_reflink() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap();
    let thread = mm.quiescence().register();

    let total_pages = 32u32;
    let base_slice = pool.alloc_extent(total_pages).unwrap();
    for p in 0..total_pages {
        pool.write_u64(
            base_slice.extent,
            (p as u64) * PAGE_U64,
            0xB000_0000 + p as u64,
        )
        .unwrap();
    }
    let _ = pool.drain_dirty();

    let fc = mm
        .create_file_content_from_extents(
            &thread,
            (total_pages as u64) * PAGE_U64,
            &[FileExtentInit {
                file_page: 0,
                slice: base_slice,
                share_ref: true,
                cow_on_write: true,
            }],
        )
        .unwrap();

    // Overwrite 4 KiB at page 17 via write_file -> ONLY 1 page copied up!
    let frames_before = pool.live_frames();
    mm.write_file(fc, 17 * PAGE_U64, &0xF00D_0017u64.to_le_bytes())
        .unwrap();
    assert_eq!(
        pool.live_frames(),
        frames_before + 1,
        "extent-level copy-up must allocate ONLY 1 new page, not the whole 32-page file!"
    );
    assert!(
        !pool.drain_dirty().is_empty(),
        "write_file copy-up must mark R2 dirty"
    );

    // Check untouched pages still share original base_slice zero-copy!
    for p in 0..total_pages as u64 {
        let (sl, cow) = mm.file_content_extent_for_page(fc, p).unwrap().unwrap();
        if p == 17 {
            assert_ne!(sl.extent, base_slice.extent);
            assert!(!cow);
        } else {
            assert_eq!(sl.extent, base_slice.extent);
            assert_eq!(sl.start_page, p as u32);
            assert!(cow);
        }
    }
    // Original base_slice is 100% untouched!
    assert_eq!(
        pool.read_u64(base_slice.extent, 17 * PAGE_U64).unwrap(),
        0xB000_0011
    );

    // Reflink clone_file_content shares all extents zero-copy; writing to clone isolates source!
    let fc_clone = mm.clone_file_content(&thread, fc).unwrap();
    let (s17, cow17) = mm.file_content_extent_for_page(fc, 17).unwrap().unwrap();
    let (c17, ccow17) = mm
        .file_content_extent_for_page(fc_clone, 17)
        .unwrap()
        .unwrap();
    assert_eq!(s17, c17);
    assert!(cow17 && ccow17);

    mm.write_file(fc_clone, 17 * PAGE_U64, &0xC10E_0017u64.to_le_bytes())
        .unwrap();
    let mut b_src = [0u8; 8];
    let mut b_cln = [0u8; 8];
    mm.read_file(fc, 17 * PAGE_U64, &mut b_src).unwrap();
    mm.read_file(fc_clone, 17 * PAGE_U64, &mut b_cln).unwrap();
    assert_eq!(u64::from_le_bytes(b_src), 0xF00D_0017);
    assert_eq!(u64::from_le_bytes(b_cln), 0xC10E_0017);

    pool.release_range(base_slice).unwrap();
    mm.destroy_file_content(&thread, fc_clone).unwrap();
    mm.destroy_file_content(&thread, fc).unwrap();
    assert_eq!(pool.live_frames(), 1);
}

// =============================================================================
// 7. Partial-page EOF zeroing (shrink & grow) + pluggable lazy FileBacking
// =============================================================================

#[test]
fn f3_partial_page_eof_zeroing_and_lazy_file_backing_lock_free() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap();
    let thread = mm.quiescence().register();

    let as_h = mm.create_address_space(&thread).unwrap();

    // Part A: Partial-page EOF zeroing on shrink (6000 -> 5000) both writable and cow_on_write!
    let fc = mm
        .create_file_content_from_bytes(&thread, &[0xAAu8; 6000])
        .unwrap();
    let va = mm
        .mmap_file(
            &thread,
            as_h,
            0,
            2 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_SHARED,
            fc,
            0,
        )
        .unwrap();
    // Fault page 1, write-protect fc, then shrink 6000 -> 5000 (triggers copy-up + tail zeroing!).
    let mut probe = [0u8; 16];
    mm.copy_in(as_h, va + 5000, &mut probe).unwrap();
    assert_eq!(probe, [0xAA; 16]);
    mm.write_protect_file_content(fc).unwrap();
    mm.truncate_file(fc, 5000).unwrap();

    // Bytes 4096..5000 preserved (0xAA), bytes 5000..8192 zeroed!
    let mut page1 = vec![0xFFu8; PAGE_SIZE];
    mm.copy_in(as_h, va + PAGE_U64, &mut page1).unwrap();
    assert!(page1[..904].iter().all(|&b| b == 0xAA));
    assert!(page1[904..].iter().all(|&b| b == 0x00));

    // Guest scribbles 0xEE past EOF at offset 5500 via MAP_SHARED, then file grows to 8192:
    // newly extended bytes 5000..8192 MUST be zeroed, never exposing stale 0xEE!
    mm.copy_out(as_h, va + 5500, &[0xEEu8; 64]).unwrap();
    mm.truncate_file(fc, 8192).unwrap();
    let mut extended = [0xFFu8; 64];
    assert_eq!(mm.read_file(fc, 5500, &mut extended).unwrap(), 64);
    assert!(extended.iter().all(|&b| b == 0));

    mm.munmap(&thread, as_h, va, 2 * PAGE_U64).unwrap();
    mm.destroy_file_content(&thread, fc).unwrap();

    // Part B: Pluggable lazy FileBacking (verifies held_lock_count() == 0, read-ahead, holes,
    // I/O errors, partial overwrite page-in, and truncate+regrow non-resurrection!).
    let mut backing_bytes = vec![0u8; 5 * PAGE_SIZE];
    for p in 0..5usize {
        backing_bytes[p * PAGE_SIZE..(p + 1) * PAGE_SIZE].fill(0x30 + p as u8);
    }
    let backing = Arc::new(TestLazyBacking {
        data: backing_bytes,
        readahead_pages: 2,
        io_error_page: Some(4),
        hole_page: Some(2),
        cow_on_write: true,
        page_in_calls: AtomicUsize::new(0),
    });
    let fc_lazy = mm
        .create_file_content_with_backing(
            &thread,
            5 * PAGE_U64,
            Arc::clone(&backing) as Arc<dyn FileBacking>,
        )
        .unwrap();
    assert_eq!(mm.file_content_info(fc_lazy).unwrap().cached_pages, 0);
    assert!(mm.file_content_info(fc_lazy).unwrap().has_backing);

    let va_lazy = mm
        .mmap_file(
            &thread,
            as_h,
            0,
            5 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_SHARED,
            fc_lazy,
            0,
        )
        .unwrap();

    // Reading page 0 faults lazily via backing (2-page read-ahead populates pages 0 and 1!).
    let mut b0 = [0u8; 8];
    mm.copy_in(as_h, va_lazy, &mut b0).unwrap();
    assert_eq!(b0, [0x30; 8]);
    assert_eq!(backing.page_in_calls.load(Ordering::Relaxed), 1);
    assert_eq!(mm.file_content_info(fc_lazy).unwrap().cached_pages, 2);

    // Page 2 is an explicit hole from backing -> faults to zeros!
    let mut b2 = [0xFFu8; 8];
    mm.copy_in(as_h, va_lazy + 2 * PAGE_U64, &mut b2).unwrap();
    assert_eq!(b2, [0x00; 8]);

    // Partial write_file on uncached backing page 3 pages-in page 3 first (preserving untouched bytes!).
    mm.write_file(fc_lazy, 3 * PAGE_U64 + 10, &[0x77; 4])
        .unwrap();
    let mut b3 = [0u8; 20];
    mm.read_file(fc_lazy, 3 * PAGE_U64, &mut b3).unwrap();
    assert_eq!(&b3[0..10], &[0x33; 10]);
    assert_eq!(&b3[10..14], &[0x77; 4]);
    assert_eq!(&b3[14..20], &[0x33; 6]);

    // Page 4 returns BackingIo -> handle_fault delivers SIGBUS!
    assert_eq!(
        mm.handle_fault(as_h, va_lazy + 4 * PAGE_U64, Access::READ),
        Err(FaultError::bus_error(va_lazy + 4 * PAGE_U64))
    );

    // Truncate a fresh lazy file from 3 pages -> 5000 bytes -> regrow to 3 pages:
    // untouched page 1 tail (5000..8192) and page 2 (8192..12288) MUST NOT resurrect old backing bytes!
    let backing2 = Arc::new(TestLazyBacking {
        data: vec![0x55u8; 3 * PAGE_SIZE],
        readahead_pages: 2,
        io_error_page: None,
        hole_page: None,
        cow_on_write: true,
        page_in_calls: AtomicUsize::new(0),
    });
    let fc_lazy2 = mm
        .create_file_content_with_backing(&thread, 3 * PAGE_U64, backing2 as Arc<dyn FileBacking>)
        .unwrap();
    mm.truncate_file(fc_lazy2, 5000).unwrap();
    mm.truncate_file(fc_lazy2, 3 * PAGE_U64).unwrap();
    let mut check = vec![0xFFu8; 3 * PAGE_SIZE];
    assert_eq!(
        mm.read_file(fc_lazy2, 0, &mut check).unwrap(),
        3 * PAGE_SIZE
    );
    assert!(check[..5000].iter().all(|&b| b == 0x55));
    assert!(check[5000..].iter().all(|&b| b == 0x00));

    mm.destroy_address_space(&thread, as_h).unwrap();
    mm.destroy_file_content(&thread, fc_lazy).unwrap();
    mm.destroy_file_content(&thread, fc_lazy2).unwrap();
    assert_eq!(pool.live_frames(), 1);
}

// =============================================================================
// 8. Validation, Rule H2, MAP_FIXED replacement, munmap/mprotect splits & trims
// =============================================================================

#[test]
fn f3_mmap_file_validation_splits_trims_mprotect_and_rule_h2() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap();
    let thread = mm.quiescence().register();

    let as_h = mm.create_address_space(&thread).unwrap();

    // 6-page file where each page carries its page index in bytes 0..8.
    let mut data = vec![0u8; 6 * PAGE_SIZE];
    for p in 0..6u64 {
        let off = (p as usize) * PAGE_SIZE;
        data[off..off + 8].copy_from_slice(&(0x5000 + p).to_le_bytes());
    }
    let fc1 = mm.create_file_content_from_bytes(&thread, &data).unwrap();
    let fc2 = mm
        .create_file_content_from_bytes(&thread, &[0x99u8; 2 * PAGE_SIZE])
        .unwrap();

    // Argument validation checks:
    // - Unaligned file_offset
    assert_eq!(
        mm.mmap_file(&thread, as_h, 0, PAGE_U64, Prot::READ, MAP_SHARED, fc1, 123),
        Err(MmError::InvalidArgument)
    );
    // - Offset overflow
    assert_eq!(
        mm.mmap_file(
            &thread,
            as_h,
            0,
            2 * PAGE_U64,
            Prot::READ,
            MAP_SHARED,
            fc1,
            u64::MAX - PAGE_U64 + 1
        ),
        Err(MmError::InvalidArgument)
    );
    // - MAP_ANONYMOUS rejected in mmap_file
    assert_eq!(
        mm.mmap_file(
            &thread,
            as_h,
            0,
            PAGE_U64,
            Prot::READ,
            MAP_SHARED | MAP_ANONYMOUS,
            fc1,
            0
        ),
        Err(MmError::InvalidArgument)
    );
    // - Both or neither MAP_PRIVATE / MAP_SHARED
    assert_eq!(
        mm.mmap_file(
            &thread,
            as_h,
            0,
            PAGE_U64,
            Prot::READ,
            MAP_PRIVATE | MAP_SHARED,
            fc1,
            0
        ),
        Err(MmError::InvalidArgument)
    );
    assert_eq!(
        mm.mmap_file(&thread, as_h, 0, PAGE_U64, Prot::READ, 0, fc1, 0),
        Err(MmError::InvalidArgument)
    );
    // - Invalid FileContent handle
    assert_eq!(
        mm.mmap_file(
            &thread,
            as_h,
            0,
            PAGE_U64,
            Prot::READ,
            MAP_SHARED,
            Handle::<FileContent>::INVALID,
            0
        ),
        Err(MmError::InvalidFileContent)
    );
    // - Rule H2 reserved holes & trampoline rejected
    assert_eq!(
        mm.mmap_file(
            &thread,
            as_h,
            ARM64_LAYOUT.sigreturn_trampoline_page,
            PAGE_U64,
            Prot::READ,
            MAP_SHARED | MAP_FIXED,
            fc1,
            0
        ),
        Err(MmError::RuleH2Violation)
    );
    assert_eq!(
        mm.mmap_file(
            &thread,
            as_h,
            0,
            PAGE_U64,
            Prot::READ,
            MAP_SHARED | MAP_FIXED,
            fc1,
            0
        ),
        Err(MmError::RuleH2Violation)
    );

    // Map all 6 pages of fc1 at a fixed user address.
    let base = 0x0000_0000_3000_0000u64;
    assert_eq!(
        mm.mmap_file_abi(
            &thread,
            as_h,
            base,
            6 * PAGE_U64,
            PROT_READ | PROT_WRITE,
            MAP_SHARED | MAP_FIXED_NOREPLACE,
            fc1,
            0,
        )
        .unwrap(),
        base
    );
    let info = mm.lookup_vma(as_h, base).unwrap().unwrap();
    assert_eq!(info.kind, MappingKind::File);
    assert_eq!(info.file_content, fc1);
    assert_eq!(info.file_offset, 0);

    // MAP_FIXED_NOREPLACE onto existing VMA fails with Exists.
    assert_eq!(
        mm.mmap_file(
            &thread,
            as_h,
            base,
            PAGE_U64,
            Prot::READ,
            MAP_SHARED | MAP_FIXED_NOREPLACE,
            fc2,
            0
        ),
        Err(MmError::Exists)
    );

    // 1. munmap middle split: unmap [page 2, page 4) -> leaves [0..2) and [4..6) with file_offset = 4*4096!
    mm.munmap(&thread, as_h, base + 2 * PAGE_U64, 2 * PAGE_U64)
        .unwrap();
    let rmap = mm.file_content_rmap_entries(fc1).unwrap();
    assert_eq!(rmap.len(), 2);
    assert_eq!((rmap[0].file_page_start, rmap[0].file_page_end), (0, 2));
    assert_eq!((rmap[1].file_page_start, rmap[1].file_page_end), (4, 6));
    assert_eq!(
        mm.read_guest_u64(as_h, base + 4 * PAGE_U64).unwrap(),
        0x5004
    );
    assert_eq!(
        mm.read_guest_u64(as_h, base + 5 * PAGE_U64).unwrap(),
        0x5005
    );

    // 2. munmap left trim: unmap [page 0, page 1) -> left VMA becomes [page 1, page 2) with file_offset = 4096!
    mm.munmap(&thread, as_h, base, PAGE_U64).unwrap();
    let vma1 = mm.lookup_vma(as_h, base + PAGE_U64).unwrap().unwrap();
    assert_eq!(vma1.file_offset, PAGE_U64);
    assert_eq!(mm.read_guest_u64(as_h, base + PAGE_U64).unwrap(), 0x5001);

    // 3. mprotect boundary split on [page 4, page 6) at page 5 -> rmap splits into 3 entries!
    mm.mprotect(&thread, as_h, base + 5 * PAGE_U64, PAGE_U64, Prot::READ)
        .unwrap();
    assert_eq!(mm.file_content_rmap_entries(fc1).unwrap().len(), 3);
    assert_eq!(
        mm.lookup_vma(as_h, base + 5 * PAGE_U64)
            .unwrap()
            .unwrap()
            .file_offset,
        5 * PAGE_U64
    );
    // Write-protect fc1, then mprotect page 5 back to RW: installed_prot MUST stay RO until fault!
    mm.write_protect_file_content(fc1).unwrap();
    mm.mprotect(
        &thread,
        as_h,
        base + 5 * PAGE_U64,
        PAGE_U64,
        Prot::READ.union(Prot::WRITE),
    )
    .unwrap();
    assert_eq!(
        mm.installed_prot(as_h, base + 5 * PAGE_U64).unwrap(),
        Some(Prot::READ),
        "mprotect must not directly grant WRITE onto a cow_on_write MAP_SHARED file page"
    );

    // 4. MAP_FIXED replacing [page 4, page 6) with fc2 cleanly removes fc1's 2 rmap entries!
    mm.mmap_file(
        &thread,
        as_h,
        base + 4 * PAGE_U64,
        2 * PAGE_U64,
        Prot::READ.union(Prot::WRITE),
        MAP_SHARED | MAP_FIXED,
        fc2,
        0,
    )
    .unwrap();
    assert_eq!(mm.file_content_rmap_entries(fc1).unwrap().len(), 1);
    assert_eq!(mm.file_content_rmap_entries(fc2).unwrap().len(), 1);
    assert_eq!(
        mm.read_guest_u64(as_h, base + 4 * PAGE_U64).unwrap(),
        0x9999_9999_9999_9999
    );

    mm.destroy_address_space(&thread, as_h).unwrap();
    assert_eq!(mm.file_content_rmap_entries(fc1).unwrap().len(), 0);
    assert_eq!(mm.file_content_rmap_entries(fc2).unwrap().len(), 0);
    mm.destroy_file_content(&thread, fc1).unwrap();
    mm.destroy_file_content(&thread, fc2).unwrap();
    assert_eq!(pool.live_frames(), 1);
}

// =============================================================================
// 9. Multi-threaded concurrency stress test (LockLevel 40 -> 50 -> 100 -> 110)
// =============================================================================

#[test]
fn f3_concurrent_stress_mmap_munmap_fork_fault_write_and_truncate() {
    let host = mock_host();
    let _guard = host.exclusive_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = Arc::new(MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap());
    let main_thread = mm.quiescence().register();

    // Shared FileContents exercised concurrently by all worker threads.
    let fc_a = mm
        .create_file_content_from_bytes(&main_thread, &[0x11u8; 8 * PAGE_SIZE])
        .unwrap();
    let fc_b = mm
        .create_file_content_from_bytes(&main_thread, &[0x22u8; 8 * PAGE_SIZE])
        .unwrap();

    // Shared long-lived address spaces mapped to fc_a & fc_b.
    let as_shared_1 = mm.create_address_space(&main_thread).unwrap();
    let as_shared_2 = mm.create_address_space(&main_thread).unwrap();
    let fixed_va_a = 0x0000_0000_4000_0000u64;
    let fixed_va_b = 0x0000_0000_4100_0000u64;

    mm.mmap_file(
        &main_thread,
        as_shared_1,
        fixed_va_a,
        8 * PAGE_U64,
        Prot::READ.union(Prot::WRITE),
        MAP_SHARED | MAP_FIXED,
        fc_a,
        0,
    )
    .unwrap();
    mm.mmap_file(
        &main_thread,
        as_shared_2,
        fixed_va_a,
        8 * PAGE_U64,
        Prot::READ.union(Prot::WRITE),
        MAP_SHARED | MAP_FIXED,
        fc_a,
        0,
    )
    .unwrap();
    mm.mmap_file(
        &main_thread,
        as_shared_2,
        fixed_va_b,
        8 * PAGE_U64,
        Prot::READ.union(Prot::WRITE),
        MAP_PRIVATE | MAP_FIXED,
        fc_b,
        0,
    )
    .unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let barrier = Arc::new(Barrier::new(6));
    let mut handles = Vec::new();

    // Worker 1 & 2: Concurrent mmap_file / mprotect / partial munmap / fault / destroy_address_space.
    for tid in 0..2u64 {
        let mm = Arc::clone(&mm);
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            let t = mm.quiescence().register();
            barrier.wait();
            for iter in 0..120u64 {
                let as_local = mm.create_address_space(&t).unwrap();
                let fc = if (iter + tid).is_multiple_of(2) {
                    fc_a
                } else {
                    fc_b
                };
                let flags = if iter.is_multiple_of(3) {
                    MAP_PRIVATE
                } else {
                    MAP_SHARED
                };
                let va = mm
                    .mmap_file(
                        &t,
                        as_local,
                        0,
                        4 * PAGE_U64,
                        Prot::READ.union(Prot::WRITE),
                        flags,
                        fc,
                        (iter % 4) * PAGE_U64,
                    )
                    .unwrap();
                // Fault, read, write (may hit SIGBUS when concurrent truncator shrinks file!).
                let _ = mm.handle_fault(as_local, va, Access::UNKNOWN);
                let _ = mm.handle_fault(as_local, va, Access::UNKNOWN);
                let _ = mm.write_guest_u64(as_local, va + PAGE_U64, iter);
                let _ = mm.mprotect(&t, as_local, va + PAGE_U64, PAGE_U64, Prot::READ);
                let _ = mm.munmap(&t, as_local, va + PAGE_U64, PAGE_U64);
                // MAP_FIXED overwrite on remaining range.
                let _ = mm.mmap_file(
                    &t,
                    as_local,
                    va,
                    2 * PAGE_U64,
                    Prot::READ.union(Prot::WRITE),
                    MAP_SHARED | MAP_FIXED,
                    fc_b,
                    0,
                );
                let _ = mm.read_guest_u64(as_local, va);
                mm.destroy_address_space(&t, as_local).unwrap();
            }
        }));
    }

    // Worker 3: Concurrent fault + copy_in + copy_out on shared address spaces.
    {
        let mm = Arc::clone(&mm);
        let barrier = Arc::clone(&barrier);
        let stop = Arc::clone(&stop);
        handles.push(thread::spawn(move || {
            let _t = mm.quiescence().register();
            barrier.wait();
            let mut i = 0u64;
            while !stop.load(Ordering::Relaxed) {
                let page = (i % 8) * PAGE_U64;
                let access = match i % 3 {
                    0 => Access::READ,
                    1 => Access::WRITE,
                    _ => Access::UNKNOWN,
                };
                let _ = mm.handle_fault(as_shared_1, fixed_va_a + page, access);
                let _ = mm.handle_fault(as_shared_2, fixed_va_a + page, access);
                let _ = mm.handle_fault(as_shared_2, fixed_va_b + page, access);
                let _ = mm.write_guest_u64(as_shared_1, fixed_va_a + page, i);
                let _ = mm.read_guest_u64(as_shared_2, fixed_va_a + page);
                let _ = mm.write_guest_u64(as_shared_2, fixed_va_b + page, i ^ 0xFF);
                i += 1;
            }
        }));
    }

    // Worker 4: Concurrent fork_cow on live address space + child faults + teardown.
    {
        let mm = Arc::clone(&mm);
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            let t = mm.quiescence().register();
            barrier.wait();
            for iter in 0..80u64 {
                let child = mm.fork_cow(&t, as_shared_2).unwrap();
                let p = (iter % 8) * PAGE_U64;
                let _ = mm.handle_fault(child, fixed_va_a + p, Access::UNKNOWN);
                let _ = mm.write_guest_u64(child, fixed_va_b + p, iter + 1);
                let _ = mm.read_guest_u64(child, fixed_va_a + p);
                mm.destroy_address_space(&t, child).unwrap();
            }
        }));
    }

    // Worker 5: Concurrent write_file + write_protect_file_content + write_protect_address_space.
    {
        let mm = Arc::clone(&mm);
        let barrier = Arc::clone(&barrier);
        let stop = Arc::clone(&stop);
        handles.push(thread::spawn(move || {
            let _t = mm.quiescence().register();
            barrier.wait();
            let mut i = 0u64;
            while !stop.load(Ordering::Relaxed) {
                let off = (i % 7) * PAGE_U64 + (i % 64) * 8;
                let _ = mm.write_file(fc_a, off, &i.to_le_bytes());
                let _ = mm.write_file(fc_b, off, &(i.wrapping_mul(3)).to_le_bytes());
                if i.is_multiple_of(5) {
                    let _ = mm.write_protect_file_content(fc_a);
                }
                if i.is_multiple_of(7) {
                    let _ = mm.write_protect_address_space(as_shared_2);
                }
                i += 1;
            }
        }));
    }

    // Worker 6: Concurrent truncate_file (shrinking mid-page, to 0, and regrowing!).
    {
        let mm = Arc::clone(&mm);
        let barrier = Arc::clone(&barrier);
        let stop = Arc::clone(&stop);
        handles.push(thread::spawn(move || {
            let _t = mm.quiescence().register();
            barrier.wait();
            let sizes = [
                8 * PAGE_U64,
                5 * PAGE_U64 + 777,
                2 * PAGE_U64,
                0,
                3 * PAGE_U64 + 123,
                8 * PAGE_U64,
            ];
            let mut idx = 0usize;
            while !stop.load(Ordering::Relaxed) {
                let sz = sizes[idx % sizes.len()];
                mm.truncate_file(fc_a, sz).unwrap();
                mm.truncate_file(fc_b, sizes[(idx + 2) % sizes.len()])
                    .unwrap();
                idx += 1;
            }
        }));
    }

    // Wait for bounded workers (0, 1, and 3 = fork worker), then stop continuous workers.
    let h_w0 = handles.remove(0);
    let h_w1 = handles.remove(0);
    let h_w2 = handles.remove(0);
    let h_fork = handles.remove(0);
    let h_wp = handles.remove(0);
    let h_trunc = handles.remove(0);

    h_w0.join().expect("mmap/munmap worker 0 panicked");
    h_w1.join().expect("mmap/munmap worker 1 panicked");
    h_fork.join().expect("fork worker panicked");
    stop.store(true, Ordering::Relaxed);
    h_w2.join().expect("fault/copy worker panicked");
    h_wp.join().expect("write_protect worker panicked");
    h_trunc.join().expect("truncate worker panicked");

    // Verify clean teardown with zero leaked rmap entries, zero leaked frames, zero leaked host regions!
    mm.destroy_address_space(&main_thread, as_shared_1).unwrap();
    mm.destroy_address_space(&main_thread, as_shared_2).unwrap();
    assert_eq!(mm.file_content_rmap_entries(fc_a).unwrap().len(), 0);
    assert_eq!(mm.file_content_rmap_entries(fc_b).unwrap().len(), 0);
    mm.destroy_file_content(&main_thread, fc_a).unwrap();
    mm.destroy_file_content(&main_thread, fc_b).unwrap();
    assert_eq!(
        pool.live_frames(),
        1,
        "zero leaked ExtentPool frames after concurrent stress!"
    );

    drop(main_thread);
    drop(mm);
    drop(pool);
    // Note: quiescence/table regions from other threads may be held only by MmManager which is now dropped.
    assert_eq!(
        host.live_region_count(),
        0,
        "zero leaked MockHost regions after full teardown!"
    );
}

#[test]
fn f3_concurrent_lazy_backing_page_in_vs_truncate_and_write() {
    let host = mock_host();
    let _guard = host.exclusive_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = Arc::new(MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap());
    let main_thread = mm.quiescence().register();

    let mut data = vec![0u8; 8 * PAGE_SIZE];
    for p in 0..8usize {
        data[p * PAGE_SIZE..(p + 1) * PAGE_SIZE].fill(0x40 + p as u8);
    }
    let backing = Arc::new(TestLazyBacking {
        data,
        readahead_pages: 2,
        io_error_page: None,
        hole_page: Some(3),
        cow_on_write: true,
        page_in_calls: AtomicUsize::new(0),
    });
    let fc = mm
        .create_file_content_with_backing(
            &main_thread,
            8 * PAGE_U64,
            Arc::clone(&backing) as Arc<dyn FileBacking>,
        )
        .unwrap();

    let as_h = mm.create_address_space(&main_thread).unwrap();
    let va = mm
        .mmap_file(
            &main_thread,
            as_h,
            0,
            8 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_SHARED,
            fc,
            0,
        )
        .unwrap();

    let barrier = Arc::new(Barrier::new(4));
    let mut handles = Vec::new();

    for tid in 0..3u64 {
        let mm = Arc::clone(&mm);
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            let _t = mm.quiescence().register();
            barrier.wait();
            let mut buf = [0u8; 64];
            for iter in 0..100u64 {
                let p = (iter + tid) % 8;
                let _ = mm.handle_fault(as_h, va + p * PAGE_U64, Access::UNKNOWN);
                let _ = mm.read_file(fc, p * PAGE_U64, &mut buf);
                if iter.is_multiple_of(4) {
                    let _ = mm.write_file(fc, p * PAGE_U64 + 16, &iter.to_le_bytes());
                }
            }
        }));
    }

    {
        let mm = Arc::clone(&mm);
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            let _t = mm.quiescence().register();
            barrier.wait();
            let sizes = [8 * PAGE_U64, 5 * PAGE_U64 + 512, 2 * PAGE_U64, 8 * PAGE_U64];
            for iter in 0..60usize {
                mm.truncate_file(fc, sizes[iter % sizes.len()]).unwrap();
            }
        }));
    }

    for h in handles {
        h.join().expect("lazy backing worker panicked");
    }
    assert!(backing.page_in_calls.load(Ordering::Relaxed) > 0);

    mm.destroy_address_space(&main_thread, as_h).unwrap();
    mm.destroy_file_content(&main_thread, fc).unwrap();
    assert_eq!(pool.live_frames(), 1);
    drop(main_thread);
    drop(mm);
    drop(pool);
    assert_eq!(host.live_region_count(), 0);
}

// =============================================================================
// Audit regression tests (#1-#8)
// =============================================================================

type PlatformHookFn = Box<dyn Fn(SpaceId, GuestRange) -> bool + Send + Sync>;
type DestroySpaceHookFn = Box<dyn Fn(SpaceId) -> bool + Send + Sync>;

/// Delegating [`Platform`] wrapper around [`MockPlatform`] supporting deterministic
/// `unmap` / `protect` / `destroy_address_space` hooks and injected `Platform::unmap`
/// failures for audit tests.
struct HookPlatform {
    inner: Arc<MockPlatform>,
    fail_next_maps: AtomicUsize,
    fail_next_unmaps: AtomicUsize,
    fail_protect_at: AtomicUsize,
    on_unmap: Mutex<Option<PlatformHookFn>>,
    on_protect: Mutex<Option<PlatformHookFn>>,
    on_destroy_address_space: Mutex<Option<DestroySpaceHookFn>>,
}

impl HookPlatform {
    fn new(inner: Arc<MockPlatform>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            fail_next_maps: AtomicUsize::new(0),
            fail_next_unmaps: AtomicUsize::new(0),
            fail_protect_at: AtomicUsize::new(0),
            on_unmap: Mutex::new(None),
            on_protect: Mutex::new(None),
            on_destroy_address_space: Mutex::new(None),
        })
    }

    fn set_fail_next_maps(&self, count: usize) {
        self.fail_next_maps.store(count, Ordering::SeqCst);
    }

    fn set_fail_next_unmaps(&self, count: usize) {
        self.fail_next_unmaps.store(count, Ordering::SeqCst);
    }

    /// Refuse the `nth` `protect` call from now (1 is the next one).
    fn set_fail_protect_at(&self, nth: usize) {
        self.fail_protect_at.store(nth, Ordering::SeqCst);
    }

    fn set_on_unmap<F>(&self, f: Option<F>)
    where
        F: Fn(SpaceId, GuestRange) -> bool + Send + Sync + 'static,
    {
        *self.on_unmap.lock().unwrap() = f.map(|cb| Box::new(cb) as PlatformHookFn);
    }

    fn set_on_protect<F>(&self, f: Option<F>)
    where
        F: Fn(SpaceId, GuestRange) -> bool + Send + Sync + 'static,
    {
        *self.on_protect.lock().unwrap() = f.map(|cb| Box::new(cb) as PlatformHookFn);
    }

    fn set_on_destroy_address_space<F>(&self, f: Option<F>)
    where
        F: Fn(SpaceId) -> bool + Send + Sync + 'static,
    {
        *self.on_destroy_address_space.lock().unwrap() =
            f.map(|cb| Box::new(cb) as DestroySpaceHookFn);
    }
}

impl Platform for HookPlatform {
    fn caps(&self) -> PlatformCaps {
        self.inner.caps()
    }
    fn layout(&self) -> AddressSpaceLayout {
        self.inner.layout()
    }
    fn new_address_space(&self) -> Result<SpaceId, PlatformError> {
        self.inner.new_address_space()
    }
    fn destroy_address_space(&self, space: SpaceId) -> Result<(), PlatformError> {
        let cb = self.on_destroy_address_space.lock().unwrap().take();
        if let Some(f) = cb
            && !f(space)
        {
            *self.on_destroy_address_space.lock().unwrap() = Some(f);
        }
        self.inner.destroy_address_space(space)
    }
    fn new_vcpu(&self, cfg: &VcpuConfig) -> Result<VcpuId, PlatformError> {
        self.inner.new_vcpu(cfg)
    }
    fn destroy_vcpu(&self, vcpu: VcpuId) -> Result<(), PlatformError> {
        self.inner.destroy_vcpu(vcpu)
    }
    fn map(
        &self,
        space: SpaceId,
        at: GuestRange,
        src: MapSource,
        prot: Prot,
    ) -> Result<(), PlatformError> {
        let prev = self.fail_next_maps.load(Ordering::SeqCst);
        if prev > 0
            && self
                .fail_next_maps
                .compare_exchange(prev, prev - 1, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
        {
            return Err(PlatformError::InvalidArgument);
        }
        self.inner.map(space, at, src, prot)
    }
    fn protect(&self, space: SpaceId, at: GuestRange, prot: Prot) -> Result<(), PlatformError> {
        let cb = self.on_protect.lock().unwrap().take();
        if let Some(f) = cb
            && !f(space, at)
        {
            *self.on_protect.lock().unwrap() = Some(f);
        }
        let countdown = self.fail_protect_at.load(Ordering::SeqCst);
        if countdown > 0 {
            self.fail_protect_at.store(countdown - 1, Ordering::SeqCst);
            if countdown == 1 {
                return Err(PlatformError::InvalidArgument);
            }
        }
        self.inner.protect(space, at, prot)
    }
    fn unmap(&self, space: SpaceId, at: GuestRange) -> Result<(), PlatformError> {
        let cb = self.on_unmap.lock().unwrap().take();
        if let Some(f) = cb
            && !f(space, at)
        {
            *self.on_unmap.lock().unwrap() = Some(f);
        }
        let prev = self.fail_next_unmaps.load(Ordering::SeqCst);
        if prev > 0
            && self
                .fail_next_unmaps
                .compare_exchange(prev, prev - 1, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
        {
            return Err(PlatformError::InvalidArgument);
        }
        self.inner.unmap(space, at)
    }
    fn run(&self, vcpu: VcpuId, space: SpaceId, regs: &mut Regs) -> Result<Exit, PlatformError> {
        self.inner.run(vcpu, space, regs)
    }
    fn get_fp_state(&self, vcpu: VcpuId, out: &mut [u8]) -> Result<(), PlatformError> {
        self.inner.get_fp_state(vcpu, out)
    }
    fn set_fp_state(&self, vcpu: VcpuId, data: &[u8]) -> Result<(), PlatformError> {
        self.inner.set_fp_state(vcpu, data)
    }
    fn kick(&self, vcpu: VcpuId) -> Result<(), PlatformError> {
        self.inner.kick(vcpu)
    }
    fn set_dirty_tracking(&self, enabled: bool) -> Result<(), PlatformError> {
        self.inner.set_dirty_tracking(enabled)
    }
    fn take_dirty(&self) -> Option<DirtyFrames> {
        self.inner.take_dirty()
    }
}

// Audit #1 [CRITICAL]: fork_cow must preserve coalesced CoW-broken MAP_PRIVATE file runs
// across mprotect-split VMAs (splitting straddling ActiveRuns instead of dropping them).
#[test]
fn f3_audit1_fork_cow_preserves_coalesced_cow_private_across_mprotect_split_vmas() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap();
    let thread = mm.quiescence().register();

    let parent = mm.create_address_space(&thread).unwrap();

    // 3-page file with distinct original page bytes (0x11, 0x22, 0x33).
    let mut orig = vec![0u8; 3 * PAGE_SIZE];
    orig[..PAGE_SIZE].fill(0x11);
    orig[PAGE_SIZE..2 * PAGE_SIZE].fill(0x22);
    orig[2 * PAGE_SIZE..3 * PAGE_SIZE].fill(0x33);
    let fc = mm.create_file_content_from_bytes(&thread, &orig).unwrap();

    // Map 2-page MAP_PRIVATE file VMA (exact reproducer from audit brief) plus a 3-page one.
    let va2 = mm
        .mmap_file(
            &thread,
            parent,
            0,
            2 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_PRIVATE,
            fc,
            0,
        )
        .unwrap();
    let va3 = mm
        .mmap_file(
            &thread,
            parent,
            0,
            3 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_PRIVATE,
            fc,
            0,
        )
        .unwrap();

    // Fault both pages read-only first, then CoW-break BOTH pages in a single copy_out
    // so ActiveState holds one contiguous coalesced 2-page is_cow_private ActiveRun!
    let mut tmp2 = [0u8; 2 * PAGE_SIZE];
    mm.copy_in(parent, va2, &mut tmp2).unwrap();
    let mut mod2 = vec![0u8; 2 * PAGE_SIZE];
    mod2[..PAGE_SIZE].fill(0xAA);
    mod2[PAGE_SIZE..].fill(0xBB);
    mm.copy_out(parent, va2, &mod2).unwrap();

    // Split the 2-page VMA via mprotect(page1, PROT_READ) then mprotect(page1, PROT_READ|PROT_WRITE):
    // VmaIndex now holds 2 separate 1-page VMAs while ActiveState re-coalesces into 1 2-page ActiveRun!
    mm.mprotect(&thread, parent, va2 + PAGE_U64, PAGE_U64, Prot::READ)
        .unwrap();
    mm.mprotect(
        &thread,
        parent,
        va2 + PAGE_U64,
        PAGE_U64,
        Prot::READ.union(Prot::WRITE),
    )
    .unwrap();

    // Also test a 3-page coalesced CoW-broken run split into 3 VMAs via middle-page mprotect.
    let mut tmp3 = [0u8; 3 * PAGE_SIZE];
    mm.copy_in(parent, va3, &mut tmp3).unwrap();
    let mut mod3 = vec![0u8; 3 * PAGE_SIZE];
    mod3[..PAGE_SIZE].fill(0xC1);
    mod3[PAGE_SIZE..2 * PAGE_SIZE].fill(0xC2);
    mod3[2 * PAGE_SIZE..].fill(0xC3);
    mm.copy_out(parent, va3, &mod3).unwrap();
    mm.mprotect(&thread, parent, va3 + PAGE_U64, PAGE_U64, Prot::READ)
        .unwrap();
    mm.mprotect(
        &thread,
        parent,
        va3 + PAGE_U64,
        PAGE_U64,
        Prot::READ.union(Prot::WRITE),
    )
    .unwrap();

    // Confirm VMA splits exist before fork_cow.
    let file_vma_count = mm
        .list_vmas(parent)
        .unwrap()
        .iter()
        .filter(|v| v.kind == MappingKind::File)
        .count();
    assert_eq!(file_vma_count, 5, "expected 2 + 3 split file VMAs");

    let child = mm.fork_cow(&thread, parent).unwrap();

    // Child MUST read BOTH CoW-broken pages of va2 and ALL THREE CoW-broken pages of va3!
    let mut child_buf2 = vec![0u8; 2 * PAGE_SIZE];
    mm.copy_in(child, va2, &mut child_buf2).unwrap();
    assert!(child_buf2[..PAGE_SIZE].iter().all(|&b| b == 0xAA));
    assert!(child_buf2[PAGE_SIZE..].iter().all(|&b| b == 0xBB));

    let mut child_buf3 = vec![0u8; 3 * PAGE_SIZE];
    mm.copy_in(child, va3, &mut child_buf3).unwrap();
    assert!(child_buf3[..PAGE_SIZE].iter().all(|&b| b == 0xC1));
    assert!(
        child_buf3[PAGE_SIZE..2 * PAGE_SIZE]
            .iter()
            .all(|&b| b == 0xC2)
    );
    assert!(child_buf3[2 * PAGE_SIZE..].iter().all(|&b| b == 0xC3));

    // Further writes in child stay isolated from parent and FileContent.
    mm.copy_out(child, va2 + PAGE_U64, &[0xDD; 16]).unwrap();
    let mut parent_check = [0u8; 16];
    mm.copy_in(parent, va2 + PAGE_U64, &mut parent_check)
        .unwrap();
    assert_eq!(parent_check, [0xBB; 16]);
    let mut file_check = [0u8; 16];
    mm.read_file(fc, PAGE_U64, &mut file_check).unwrap();
    assert_eq!(file_check, [0x22; 16]);

    mm.destroy_address_space(&thread, child).unwrap();
    mm.destroy_address_space(&thread, parent).unwrap();
    mm.destroy_file_content(&thread, fc).unwrap();
    assert_eq!(pool.live_frames(), 1);
}

// Audit #2 [CRITICAL]: rmap must remain covered across Platform::unmap during munmap,
// MAP_FIXED, and destroy_address_space so concurrent destroy_file_content / truncate /
// write_protect never miss live hardware PTEs.
#[test]
fn f3_audit2_rmap_stays_covered_across_platform_unmap() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let base_platform = MockPlatform::new_arm64_ptrace(host);
    let platform = HookPlatform::new(Arc::clone(&base_platform));
    let mm = Arc::new(MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap());
    let thread = mm.quiescence().register();

    // Case A: munmap holds a temporary PendingRmapUnpin during Platform::unmap.
    let fc1 = mm
        .create_file_content_from_bytes(&thread, &[0x41u8; 2 * PAGE_SIZE])
        .unwrap();
    let as1 = mm.create_address_space(&thread).unwrap();
    let va1 = mm
        .mmap_file(
            &thread,
            as1,
            0,
            2 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_SHARED,
            fc1,
            0,
        )
        .unwrap();
    // Fault both pages so Platform::unmap is invoked.
    let mut probe = [0u8; 8];
    mm.copy_in(as1, va1, &mut probe).unwrap();
    mm.copy_in(as1, va1 + PAGE_U64, &mut probe).unwrap();

    let enter_unmap = Arc::new(Barrier::new(2));
    let resume_unmap = Arc::new(Barrier::new(2));
    {
        let enter = Arc::clone(&enter_unmap);
        let resume = Arc::clone(&resume_unmap);
        platform.set_on_unmap(Some(move |_space: SpaceId, _range: GuestRange| {
            enter.wait();
            resume.wait();
            true
        }));
    }

    let mm_obs = Arc::clone(&mm);
    let enter_obs = Arc::clone(&enter_unmap);
    let resume_obs = Arc::clone(&resume_unmap);
    let observer = thread::spawn(move || {
        let t_obs = mm_obs.quiescence().register();
        enter_obs.wait();
        // While Platform::unmap is in flight, rmap MUST still cover the unmapped range
        // and destroy_file_content MUST return Busy!
        let rmap = mm_obs.file_content_rmap_entries(fc1).unwrap();
        assert!(
            !rmap.is_empty(),
            "rmap must stay non-empty while Platform::unmap is in flight"
        );
        assert_eq!(
            mm_obs.destroy_file_content(&t_obs, fc1),
            Err(MmError::Busy),
            "destroy_file_content must see PendingRmapUnpin and return Busy during Platform::unmap"
        );
        resume_obs.wait();
    });

    mm.munmap(&thread, as1, va1, 2 * PAGE_U64).unwrap();
    observer.join().unwrap();

    // After munmap returns, the temporary unpin MUST be cleaned up so rmap is empty!
    assert!(mm.file_content_rmap_entries(fc1).unwrap().is_empty());
    mm.destroy_file_content(&thread, fc1).unwrap();

    // Case B: destroy_address_space keeps PendingRmapUnpin alive across
    // Platform::destroy_address_space (until all guest mappings are revoked).
    let fc2 = mm
        .create_file_content_from_bytes(&thread, &[0x42u8; PAGE_SIZE])
        .unwrap();
    let va2 = mm
        .mmap_file(
            &thread,
            as1,
            0,
            PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_SHARED,
            fc2,
            0,
        )
        .unwrap();
    mm.copy_in(as1, va2, &mut probe).unwrap();

    let enter2 = Arc::new(Barrier::new(2));
    let resume2 = Arc::new(Barrier::new(2));
    {
        let enter = Arc::clone(&enter2);
        let resume = Arc::clone(&resume2);
        platform.set_on_destroy_address_space(Some(move |_space: SpaceId| {
            enter.wait();
            resume.wait();
            true
        }));
    }
    let mm_obs2 = Arc::clone(&mm);
    let enter_obs2 = Arc::clone(&enter2);
    let resume_obs2 = Arc::clone(&resume2);
    let observer2 = thread::spawn(move || {
        let t_obs = mm_obs2.quiescence().register();
        enter_obs2.wait();
        assert_eq!(
            mm_obs2.destroy_file_content(&t_obs, fc2),
            Err(MmError::Busy)
        );
        resume_obs2.wait();
    });

    mm.destroy_address_space(&thread, as1).unwrap();
    observer2.join().unwrap();
    assert!(mm.file_content_rmap_entries(fc2).unwrap().is_empty());
    mm.destroy_file_content(&thread, fc2).unwrap();
    assert_eq!(pool.live_frames(), 1);
}

// Audit #3 [HIGH]: destroy_file_content sets tombstone & removes fc_slot under fc_w so
// concurrent writers / readers / mappers / cloners / double-destroys never leak extents.
#[test]
fn f3_audit3_concurrent_destroy_file_content_tombstone_no_extent_leak() {
    let host = mock_host();
    let _guard = host.exclusive_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = Arc::new(MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap());
    let main_thread = mm.quiescence().register();
    let as_h = mm.create_address_space(&main_thread).unwrap();

    for iter in 0..40u64 {
        let fc = if iter.is_multiple_of(2) {
            mm.create_file_content_from_bytes(&main_thread, &[0x55u8; 2 * PAGE_SIZE])
                .unwrap()
        } else {
            let backing = Arc::new(TestLazyBacking {
                data: vec![0x66u8; 2 * PAGE_SIZE],
                readahead_pages: 1,
                io_error_page: None,
                hole_page: Some(1),
                cow_on_write: true,
                page_in_calls: AtomicUsize::new(0),
            });
            mm.create_file_content_with_backing(
                &main_thread,
                2 * PAGE_U64,
                backing as Arc<dyn FileBacking>,
            )
            .unwrap()
        };

        let barrier = Arc::new(Barrier::new(5));
        let mut workers = Vec::new();

        // Worker 0: destroy_file_content (racing with everything else).
        {
            let mm = Arc::clone(&mm);
            let b = Arc::clone(&barrier);
            workers.push(thread::spawn(move || {
                let t = mm.quiescence().register();
                b.wait();
                let _ = mm.destroy_file_content(&t, fc);
            }));
        }
        // Worker 1: duplicate destroy_file_content.
        {
            let mm = Arc::clone(&mm);
            let b = Arc::clone(&barrier);
            workers.push(thread::spawn(move || {
                let t = mm.quiescence().register();
                b.wait();
                let _ = mm.destroy_file_content(&t, fc);
            }));
        }
        // Worker 2: write_file + truncate_file.
        {
            let mm = Arc::clone(&mm);
            let b = Arc::clone(&barrier);
            workers.push(thread::spawn(move || {
                let _t = mm.quiescence().register();
                b.wait();
                let _ = mm.write_file(fc, 0, &[0x99u8; PAGE_SIZE]);
                let _ = mm.write_file(fc, PAGE_U64 + 8, &[0x77u8; 32]);
                let _ = mm.truncate_file(fc, PAGE_U64);
            }));
        }
        // Worker 3: read_file + clone_file_content (cleanly destroying clone if it succeeded).
        {
            let mm = Arc::clone(&mm);
            let b = Arc::clone(&barrier);
            workers.push(thread::spawn(move || {
                let t = mm.quiescence().register();
                b.wait();
                let mut buf = [0u8; 64];
                let _ = mm.read_file(fc, 0, &mut buf);
                if let Ok(cloned) = mm.clone_file_content(&t, fc) {
                    mm.destroy_file_content(&t, cloned).unwrap();
                }
            }));
        }
        // Worker 4: mmap_file + munmap (cleanly unmapping if mmap succeeded).
        {
            let mm = Arc::clone(&mm);
            let b = Arc::clone(&barrier);
            workers.push(thread::spawn(move || {
                let t = mm.quiescence().register();
                b.wait();
                if let Ok(va) = mm.mmap_file(
                    &t,
                    as_h,
                    0,
                    PAGE_U64,
                    Prot::READ.union(Prot::WRITE),
                    MAP_SHARED,
                    fc,
                    0,
                ) {
                    let _ = mm.munmap(&t, as_h, va, PAGE_U64);
                }
            }));
        }

        for w in workers {
            w.join().expect("destroy race worker panicked");
        }

        // If destroy lost to mmap (returned Busy), destroy fc now so every iteration reaches 0.
        match mm.destroy_file_content(&main_thread, fc) {
            Ok(()) | Err(MmError::InvalidFileContent) => {}
            Err(other) => panic!("unexpected cleanup error on iter {iter}: {other:?}"),
        }
        assert_eq!(
            mm.file_content_info(fc),
            Err(MmError::InvalidFileContent),
            "destroyed fc must reject file_content_info"
        );
        assert_eq!(
            mm.write_file(fc, 0, &[1u8; 8]),
            Err(MmError::InvalidFileContent),
            "destroyed fc must reject write_file"
        );
        assert_eq!(
            mm.read_file(fc, 0, &mut [0u8; 8]),
            Err(MmError::InvalidFileContent),
            "destroyed fc must reject read_file"
        );
    }

    mm.destroy_address_space(&main_thread, as_h).unwrap();
    assert_eq!(
        pool.live_frames(),
        1,
        "zero leaked frames after concurrent destroy_file_content stress"
    );
    drop(main_thread);
    drop(mm);
    drop(pool);
    assert_eq!(
        host.live_region_count(),
        0,
        "zero leaked MockHost regions after teardown"
    );
}

// Audit #4 [HIGH]: MAP_FIXED error path after unmap_vmas_locked MUST still unmap active runs,
// unmap hardware PTEs, release extent slices, bump mapping_seq, and clear PendingRmapUnpins.
#[test]
fn f3_audit4_map_fixed_error_after_unmap_leaves_no_orphan_active_or_ptes() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = Arc::new(MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap());
    let main_thread = mm.quiescence().register();

    let as_h = mm.create_address_space(&main_thread).unwrap();
    let pspace = mm.platform_space(as_h).unwrap();
    let old_fc = mm
        .create_file_content_from_bytes(&main_thread, &[0x33u8; PAGE_SIZE])
        .unwrap();
    let fixed_va = 0x2400_0000u64;

    let mut hit_post_unmap_rollback = false;
    for _attempt in 0..20 {
        // Map and fault `old_fc` at `fixed_va` so ActiveRun + hardware PTE are resident.
        let va = mm
            .mmap_file(
                &main_thread,
                as_h,
                fixed_va,
                PAGE_U64,
                Prot::READ.union(Prot::WRITE),
                MAP_SHARED | MAP_FIXED,
                old_fc,
                0,
            )
            .unwrap();
        assert_eq!(va, fixed_va);
        let mut probe = [0u8; 8];
        mm.copy_in(as_h, fixed_va, &mut probe).unwrap();
        assert!(platform.lookup_page(pspace, fixed_va).is_some());

        let new_fc = mm
            .create_file_content_from_bytes(&main_thread, &[0x77u8; PAGE_SIZE])
            .unwrap();

        // Hold `old_fc` write lock on main thread so worker's MAP_FIXED passes `get_fc_slot(new_fc)`
        // and `fc_table.is_live(new_fc)`, enters `unmap_vmas_locked(old_fc)`, and blocks waiting for
        // `old_fc`'s lock. Meanwhile destroyer destroys `new_fc`, then main releases `old_fc` lock!
        let old_fc_w = mm
            .file_content_lock()
            .write(mm.file_content_table(), old_fc)
            .unwrap();

        let started = Arc::new(Barrier::new(2));
        let mm_map = Arc::clone(&mm);
        let started_map = Arc::clone(&started);
        let mapper = thread::spawn(move || {
            let t = mm_map.quiescence().register();
            started_map.wait();
            mm_map.mmap_file(
                &t,
                as_h,
                fixed_va,
                PAGE_U64,
                Prot::READ.union(Prot::WRITE),
                MAP_SHARED | MAP_FIXED,
                new_fc,
                0,
            )
        });

        started.wait();
        // Give mapper time to pass `fc_table.is_live(new_fc)` and park on `old_fc` lock.
        thread::sleep(Duration::from_millis(5));

        // Destroy `new_fc` on a separate lock-free thread (strictly obeys LockLevel!).
        let mm_dest = Arc::clone(&mm);
        let destroyer = thread::spawn(move || {
            let t = mm_dest.quiescence().register();
            mm_dest.destroy_file_content(&t, new_fc).unwrap();
        });
        destroyer.join().unwrap();

        // Unblock mapper -> finishes `unmap_vmas_locked(old_fc)` then fails `rmap_insert(new_fc)`!
        drop(old_fc_w);
        let res = mapper.join().unwrap();
        assert_eq!(res, Err(MmError::InvalidFileContent));

        if mm.lookup_vma(as_h, fixed_va).unwrap().is_none() {
            hit_post_unmap_rollback = true;
            // Verify ZERO orphan ActiveRun, ZERO orphan hardware PTE, ZERO leaked PendingRmapUnpin!
            assert_eq!(
                mm.installed_prot(as_h, fixed_va).unwrap(),
                None,
                "MAP_FIXED error path must not leave an orphan ActiveRun!"
            );
            assert_eq!(
                mm.backing_slice_for_page(as_h, fixed_va).unwrap(),
                None,
                "MAP_FIXED error path must release displaced ExtentSlice!"
            );
            assert_eq!(
                platform.lookup_page(pspace, fixed_va),
                None,
                "MAP_FIXED error path must unmap live hardware PTE!"
            );
            assert!(
                mm.file_content_rmap_entries(old_fc).unwrap().is_empty(),
                "MAP_FIXED error path must clean up PendingRmapUnpin!"
            );
            assert!(
                matches!(
                    mm.copy_in(as_h, fixed_va, &mut probe),
                    Err(MmError::Fault { .. })
                ),
                "unmapped VA must fault cleanly after failed MAP_FIXED"
            );
            break;
        }
    }

    assert!(
        hit_post_unmap_rollback,
        "test must deterministically exercise post-unmap_vmas_locked rollback path"
    );

    mm.destroy_address_space(&main_thread, as_h).unwrap();
    mm.destroy_file_content(&main_thread, old_fc).unwrap();
    assert_eq!(pool.live_frames(), 1);
}

// Audit #5 [HIGH]: populate_backing_page_unlocked must reject file_page_start overflow via
// checked_add and propagate partial-EOF BackingIo/OOM without livelock or slice leaks.
#[test]
fn f3_audit5_populate_backing_overflow_and_partial_eof_error_no_livelock() {
    struct OverflowBacking;
    impl FileBacking for OverflowBacking {
        fn page_in(&self, _file_page: u64, pool: &ExtentPool) -> Result<PageInOutcome, MmError> {
            let slice = pool.alloc_extent(2)?;
            Ok(PageInOutcome::Loaded(PageInExtent {
                file_page_start: u64::MAX - 1,
                slice,
                cow_on_write: false,
            }))
        }
    }

    struct BogusExtentBacking {
        cow_on_write: bool,
        calls: AtomicUsize,
    }
    impl FileBacking for BogusExtentBacking {
        fn page_in(&self, file_page: u64, _pool: &ExtentPool) -> Result<PageInOutcome, MmError> {
            let n = self.calls.fetch_add(1, Ordering::Relaxed);
            assert!(
                n < 4,
                "livelock detected in populate_backing_page_unlocked (calls={n})!"
            );
            Ok(PageInOutcome::Loaded(PageInExtent {
                file_page_start: file_page,
                slice: ExtentSlice::new(ExtentId(999_999), 0, 1),
                cow_on_write: self.cow_on_write,
            }))
        }
    }

    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap();
    let thread = mm.quiescence().register();
    let as_h = mm.create_address_space(&thread).unwrap();

    // Part A: checked_add rejects overflowing `file_page_start + page_count` and releases slice!
    let fc_ov = mm
        .create_file_content_with_backing(
            &thread,
            2 * PAGE_U64,
            Arc::new(OverflowBacking) as Arc<dyn FileBacking>,
        )
        .unwrap();
    let mut buf = [0u8; 8];
    assert_eq!(mm.read_file(fc_ov, 0, &mut buf), Err(MmError::BackingIo));
    let va_ov = mm
        .mmap_file(&thread, as_h, 0, PAGE_U64, Prot::READ, MAP_SHARED, fc_ov, 0)
        .unwrap();
    assert_eq!(
        mm.handle_fault(as_h, va_ov, Access::READ),
        Err(FaultError::bus_error(va_ov))
    );
    mm.munmap(&thread, as_h, va_ov, PAGE_U64).unwrap();
    mm.destroy_file_content(&thread, fc_ov).unwrap();
    assert_eq!(pool.live_frames(), 1, "overflowing slice must be released");

    // Part B: Partial-EOF page where copy_extent (cow=true) or copy_to_guest (cow=false) fails
    // MUST propagate BackingIo / SIGBUS immediately (zero livelock, zero leaked `fresh` page!).
    for cow in [true, false] {
        let backing = Arc::new(BogusExtentBacking {
            cow_on_write: cow,
            calls: AtomicUsize::new(0),
        });
        let fc_bad = mm
            .create_file_content_with_backing(
                &thread,
                2 * PAGE_U64,
                Arc::clone(&backing) as Arc<dyn FileBacking>,
            )
            .unwrap();
        // Set partial backing_valid_bytes = 5000 (mid-page 1), then regrow to 2 pages.
        mm.truncate_file(fc_bad, 5000).unwrap();
        mm.truncate_file(fc_bad, 2 * PAGE_U64).unwrap();

        assert_eq!(
            mm.read_file(fc_bad, PAGE_U64, &mut buf),
            Err(MmError::BackingIo),
            "partial-EOF error must propagate BackingIo without livelock (cow={cow})"
        );
        let va_bad = mm
            .mmap_file(
                &thread,
                as_h,
                0,
                2 * PAGE_U64,
                Prot::READ,
                MAP_SHARED,
                fc_bad,
                0,
            )
            .unwrap();
        assert_eq!(
            mm.handle_fault(as_h, va_bad + PAGE_U64, Access::READ),
            Err(FaultError::bus_error(va_bad + PAGE_U64)),
            "handle_fault on partial-EOF backing failure must return SIGBUS without livelock (cow={cow})"
        );
        assert_eq!(mm.file_content_extent_for_page(fc_bad, 1).unwrap(), None);
        mm.munmap(&thread, as_h, va_bad, 2 * PAGE_U64).unwrap();
        mm.destroy_file_content(&thread, fc_bad).unwrap();
        assert_eq!(
            pool.live_frames(),
            1,
            "fresh partial-EOF page must be released on failure (cow={cow})"
        );
    }

    mm.destroy_address_space(&thread, as_h).unwrap();
    assert_eq!(pool.live_frames(), 1);
}

/// After a refused `Platform::unmap` or `Platform::protect` the space named `refused`
/// answers no fault and is neither forked nor write-protected for a snapshot.
fn assert_space_refuses<P: Platform>(
    mm: &MmManager<P>,
    thread: &rvisor_kernel_table::RegisteredThread,
    refused: Handle<rvisor_kernel_core::kind::AddressSpace>,
    probe_va: u64,
) {
    let err = PlatformError::InvalidArgument;
    assert_eq!(
        mm.handle_fault(refused, probe_va, Access::READ),
        Err(FaultError::Platform(err))
    );
    assert_eq!(
        mm.fork_cow(thread, refused).err(),
        Some(MmError::Platform(err))
    );
    assert_eq!(
        mm.write_protect_address_space(refused),
        Err(MmError::Platform(err))
    );
}

// Audit #6 [MEDIUM]: invalidate_rmap_entries_locked must finish processing remaining entries
// when Platform::unmap returns an error. It releases every displaced slice the platform
// confirmed unmapped; the refused mapper's slices are held until its space is destroyed
// (#1962), and that space is unusable from then on.
#[test]
fn f3_audit6_invalidate_rmap_platform_unmap_error_releases_all_slices() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let base_platform = MockPlatform::new_arm64_ptrace(host);
    let platform = HookPlatform::new(Arc::clone(&base_platform));
    let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap();
    let thread = mm.quiescence().register();

    let as1 = mm.create_address_space(&thread).unwrap();
    let as2 = mm.create_address_space(&thread).unwrap();

    // Case A: truncate_file with Platform::unmap failing on first mapper -> error propagates,
    // second mapper is STILL invalidated, and ZERO extent refcounts leak!
    let fc_trunc = mm
        .create_file_content_from_bytes(&thread, &[0x11u8; 2 * PAGE_SIZE])
        .unwrap();
    let va1 = mm
        .mmap_file(
            &thread,
            as1,
            0,
            2 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_SHARED,
            fc_trunc,
            0,
        )
        .unwrap();
    let va2 = mm
        .mmap_file(
            &thread,
            as2,
            0,
            2 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_SHARED,
            fc_trunc,
            0,
        )
        .unwrap();
    let mut probe = [0u8; 8];
    mm.copy_in(as1, va1, &mut probe).unwrap();
    mm.copy_in(as1, va1 + PAGE_U64, &mut probe).unwrap();
    mm.copy_in(as2, va2, &mut probe).unwrap();
    mm.copy_in(as2, va2 + PAGE_U64, &mut probe).unwrap();

    platform.set_fail_next_unmaps(1);
    assert_eq!(
        mm.truncate_file(fc_trunc, 0),
        Err(MmError::Platform(PlatformError::InvalidArgument))
    );
    // BOTH address spaces had their ActiveState invalidated!
    assert_eq!(mm.backing_slice_for_page(as1, va1).unwrap(), None);
    assert_eq!(mm.backing_slice_for_page(as2, va2).unwrap(), None);
    mm.munmap(&thread, as1, va1, 2 * PAGE_U64).unwrap();
    mm.munmap(&thread, as2, va2, 2 * PAGE_U64).unwrap();
    mm.destroy_file_content(&thread, fc_trunc).unwrap();
    assert_eq!(
        pool.live_frames(),
        1 + 2,
        "the refused mapper's two pages are held while its space exists"
    );
    let (refused, healthy) = if mm.write_protect_address_space(as1).is_err() {
        (as1, as2)
    } else {
        (as2, as1)
    };
    assert_space_refuses(&mm, &thread, refused, va1);
    mm.write_protect_address_space(healthy).unwrap();
    mm.destroy_address_space(&thread, as1).unwrap();
    mm.destroy_address_space(&thread, as2).unwrap();
    assert_eq!(
        pool.live_frames(),
        1,
        "truncate_file Platform::unmap error must leak zero extent refcounts!"
    );
    let as1 = mm.create_address_space(&thread).unwrap();
    let as2 = mm.create_address_space(&thread).unwrap();

    // Case B: write_file copy-up with Platform::unmap failing -> error propagates, zero leaks!
    let fc_wf = mm
        .create_file_content_from_bytes(&thread, &[0x22u8; PAGE_SIZE])
        .unwrap();
    let va_wf1 = mm
        .mmap_file(
            &thread,
            as1,
            0,
            PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_SHARED,
            fc_wf,
            0,
        )
        .unwrap();
    let va_wf2 = mm
        .mmap_file(
            &thread,
            as2,
            0,
            PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_SHARED,
            fc_wf,
            0,
        )
        .unwrap();
    mm.copy_in(as1, va_wf1, &mut probe).unwrap();
    mm.copy_in(as2, va_wf2, &mut probe).unwrap();
    mm.write_protect_file_content(fc_wf).unwrap();

    platform.set_fail_next_unmaps(1);
    assert_eq!(
        mm.write_file(fc_wf, 0, &[0x88u8; 16]),
        Err(MmError::Platform(PlatformError::InvalidArgument))
    );
    assert_eq!(mm.backing_slice_for_page(as1, va_wf1).unwrap(), None);
    assert_eq!(mm.backing_slice_for_page(as2, va_wf2).unwrap(), None);
    mm.munmap(&thread, as1, va_wf1, PAGE_U64).unwrap();
    mm.munmap(&thread, as2, va_wf2, PAGE_U64).unwrap();
    mm.destroy_file_content(&thread, fc_wf).unwrap();
    assert_eq!(
        pool.live_frames(),
        1 + 1,
        "the refused mapper's page is held while its space exists"
    );
    mm.destroy_address_space(&thread, as1).unwrap();
    mm.destroy_address_space(&thread, as2).unwrap();
    assert_eq!(
        pool.live_frames(),
        1,
        "write_file copy-up Platform::unmap error must leak zero extent refcounts!"
    );
    let as1 = mm.create_address_space(&thread).unwrap();
    let as2 = mm.create_address_space(&thread).unwrap();

    // Case C: handle_fault MAP_SHARED copy-up with Platform::unmap failing -> error propagates, zero leaks!
    let fc_flt = mm
        .create_file_content_from_bytes(&thread, &[0x33u8; PAGE_SIZE])
        .unwrap();
    let va_f1 = mm
        .mmap_file(
            &thread,
            as1,
            0,
            PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_SHARED,
            fc_flt,
            0,
        )
        .unwrap();
    let va_f2 = mm
        .mmap_file(
            &thread,
            as2,
            0,
            PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_SHARED,
            fc_flt,
            0,
        )
        .unwrap();
    mm.copy_in(as1, va_f1, &mut probe).unwrap();
    mm.copy_in(as2, va_f2, &mut probe).unwrap();
    mm.write_protect_file_content(fc_flt).unwrap();

    platform.set_fail_next_unmaps(1);
    assert_eq!(
        mm.handle_fault(as1, va_f1, Access::WRITE),
        Err(FaultError::Platform(PlatformError::InvalidArgument))
    );
    mm.munmap(&thread, as1, va_f1, PAGE_U64).unwrap();
    mm.munmap(&thread, as2, va_f2, PAGE_U64).unwrap();
    mm.destroy_file_content(&thread, fc_flt).unwrap();

    mm.destroy_address_space(&thread, as1).unwrap();
    mm.destroy_address_space(&thread, as2).unwrap();
    assert_eq!(
        pool.live_frames(),
        1,
        "handle_fault copy-up Platform::unmap error must leak zero extent refcounts!"
    );
}

/// An `MmManager` whose anonymous faults install one page each, so a test decides
/// which pages are installed.
fn one_page_fault_mm(
    pool: &Arc<ExtentPool>,
    platform: &Arc<HookPlatform>,
) -> MmManager<HookPlatform> {
    MmManager::new(
        &TableSet::new(QuiescenceDomain::new()),
        Arc::clone(pool),
        Arc::clone(platform),
        MmConfig {
            fault_around_pages: 1,
            fault_around_max_pages: 1,
            ..MmConfig::default()
        },
    )
    .unwrap()
}

/// A refused `munmap` returns its error, keeps the frames the platform may still map
/// until the space is destroyed, and leaves the space unusable (#1962).
#[test]
fn refused_munmap_holds_its_frames_until_the_space_is_destroyed() {
    let host = mock_host();
    let _guard = host.shared_guard();
    let pool = Arc::new(ExtentPool::new());
    let platform = HookPlatform::new(MockPlatform::new_arm64_ptrace(host));
    let mm = one_page_fault_mm(&pool, &platform);
    let thread = mm.quiescence().register();
    let rw = Prot::READ.union(Prot::WRITE);

    let as1 = mm.create_address_space(&thread).unwrap();
    let other = mm.create_address_space(&thread).unwrap();
    let va = mm
        .mmap_anonymous(
            &thread,
            as1,
            0,
            4 * PAGE_U64,
            rw,
            MAP_PRIVATE | MAP_ANONYMOUS,
        )
        .unwrap();
    // Pages 0, 1 and 3 are installed (two spans); page 2 is never touched.
    for page in [0, 1, 3] {
        mm.handle_fault(as1, va + page * PAGE_U64, Access::WRITE)
            .unwrap();
    }
    assert_eq!(pool.live_frames(), 1 + 3);

    // The first span (pages 0 and 1) is refused; the second (page 3) is unmapped.
    platform.set_fail_next_unmaps(1);
    assert_eq!(
        mm.munmap(&thread, as1, va, 4 * PAGE_U64),
        Err(MmError::Platform(PlatformError::InvalidArgument))
    );
    assert_eq!(
        pool.live_frames(),
        1 + 2,
        "the confirmed span is released and the refused one is held"
    );
    assert_space_refuses(&mm, &thread, as1, va);
    mm.write_protect_address_space(other).unwrap();

    mm.destroy_address_space(&thread, as1).unwrap();
    assert_eq!(pool.live_frames(), 1);
    mm.destroy_address_space(&thread, other).unwrap();
}

/// A refused `mprotect` records the runs the platform confirmed before the refusal,
/// leaves the rest as they were, and leaves the space unusable (#1962).
#[test]
fn refused_mprotect_commits_the_confirmed_runs_and_fails_the_space() {
    let host = mock_host();
    let _guard = host.shared_guard();
    let pool = Arc::new(ExtentPool::new());
    let platform = HookPlatform::new(MockPlatform::new_arm64_ptrace(host));
    let mm = one_page_fault_mm(&pool, &platform);
    let thread = mm.quiescence().register();
    let rw = Prot::READ.union(Prot::WRITE);

    let as1 = mm.create_address_space(&thread).unwrap();
    let va = mm
        .mmap_anonymous(
            &thread,
            as1,
            0,
            3 * PAGE_U64,
            rw,
            MAP_PRIVATE | MAP_ANONYMOUS,
        )
        .unwrap();
    let (first, second) = (va, va + 2 * PAGE_U64);
    mm.handle_fault(as1, first, Access::WRITE).unwrap();
    mm.handle_fault(as1, second, Access::WRITE).unwrap();
    assert_eq!(mm.installed_prot(as1, first), Ok(Some(rw)));
    assert_eq!(mm.installed_prot(as1, second), Ok(Some(rw)));

    platform.set_fail_protect_at(2);
    assert_eq!(
        mm.mprotect(&thread, as1, va, 3 * PAGE_U64, Prot::READ),
        Err(MmError::Platform(PlatformError::InvalidArgument))
    );
    assert_eq!(mm.installed_prot(as1, first), Ok(Some(Prot::READ)));
    assert_eq!(mm.installed_prot(as1, second), Ok(Some(rw)));
    assert_space_refuses(&mm, &thread, as1, first);

    mm.destroy_address_space(&thread, as1).unwrap();
    assert_eq!(pool.live_frames(), 1);
}

/// `mprotect` stops at the first refused `protect`: a run after it is neither sent to
/// the platform nor recorded, so the record never claims more than the platform did.
#[test]
fn refused_mprotect_stops_at_the_first_refusal() {
    let host = mock_host();
    let _guard = host.shared_guard();
    let pool = Arc::new(ExtentPool::new());
    let platform = HookPlatform::new(MockPlatform::new_arm64_ptrace(host));
    let mm = one_page_fault_mm(&pool, &platform);
    let thread = mm.quiescence().register();
    let rw = Prot::READ.union(Prot::WRITE);

    let as1 = mm.create_address_space(&thread).unwrap();
    let va = mm
        .mmap_anonymous(
            &thread,
            as1,
            0,
            5 * PAGE_U64,
            rw,
            MAP_PRIVATE | MAP_ANONYMOUS,
        )
        .unwrap();
    let pages = [va, va + 2 * PAGE_U64, va + 4 * PAGE_U64];
    for page in pages {
        mm.handle_fault(as1, page, Access::WRITE).unwrap();
    }

    let protects = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&protects);
    platform.set_on_protect(Some(move |_, _| {
        seen.fetch_add(1, Ordering::SeqCst);
        false
    }));
    platform.set_fail_protect_at(1);
    assert_eq!(
        mm.mprotect(&thread, as1, va, 5 * PAGE_U64, Prot::READ),
        Err(MmError::Platform(PlatformError::InvalidArgument))
    );
    assert_eq!(protects.load(Ordering::SeqCst), 1);
    for page in pages {
        assert_eq!(mm.installed_prot(as1, page), Ok(Some(rw)));
    }

    mm.destroy_address_space(&thread, as1).unwrap();
    assert_eq!(pool.live_frames(), 1);
}

/// Dropping the manager releases the frames a refused `munmap` left held.
#[test]
fn dropping_the_manager_releases_the_frames_of_a_refused_munmap() {
    let host = mock_host();
    let _guard = host.shared_guard();
    let pool = Arc::new(ExtentPool::new());
    let platform = HookPlatform::new(MockPlatform::new_arm64_ptrace(host));
    let mm = one_page_fault_mm(&pool, &platform);
    let thread = mm.quiescence().register();
    let rw = Prot::READ.union(Prot::WRITE);

    let as1 = mm.create_address_space(&thread).unwrap();
    let va = mm
        .mmap_anonymous(
            &thread,
            as1,
            0,
            2 * PAGE_U64,
            rw,
            MAP_PRIVATE | MAP_ANONYMOUS,
        )
        .unwrap();
    mm.handle_fault(as1, va, Access::WRITE).unwrap();
    mm.handle_fault(as1, va + PAGE_U64, Access::WRITE).unwrap();

    platform.set_fail_next_unmaps(1);
    assert!(mm.munmap(&thread, as1, va, 2 * PAGE_U64).is_err());
    assert!(pool.live_frames() > 1);

    drop(thread);
    drop(mm);
    assert_eq!(pool.live_frames(), 0);
}

// Audit #7 [MEDIUM]: fork_cow races with (a) truncate(shrink)+truncate(regrow) ABA and
// (b) munmap+destroy_file_content must never install stale CoW-private pages or dangling VMAs.
#[test]
fn f3_audit7_fork_cow_races_with_truncate_regrow_aba_and_munmap_destroy() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let base_platform = MockPlatform::new_arm64_ptrace(host);
    let platform = HookPlatform::new(Arc::clone(&base_platform));
    let mm = Arc::new(MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap());
    let main_thread = mm.quiescence().register();

    let va_gate = 0x2000_0000u64;
    let va_file = 0x2100_0000u64;

    // Part A: 100% deterministic truncate(PAGE_SIZE) + truncate(2 * PAGE_SIZE) ABA during fork_cow!
    // `fc_gate` sits at a lower VA than `fc`, so holding `fc_gate`'s write lock pauses fork_cow
    // in Step 3 AFTER it sampled `sampled_seq = 0` and dropped `parent_active_w`, allowing the
    // racer thread to complete BOTH truncate(PAGE_SIZE) and truncate(2 * PAGE_SIZE) BEFORE
    // fork_cow visits `fc` in Step 3!
    {
        let parent = mm.create_address_space(&main_thread).unwrap();
        let fc_gate = mm
            .create_file_content_from_bytes(&main_thread, &[0x01u8; PAGE_SIZE])
            .unwrap();
        let fc = mm
            .create_file_content_from_bytes(&main_thread, &[0x11u8; 2 * PAGE_SIZE])
            .unwrap();
        mm.mmap_file(
            &main_thread,
            parent,
            va_gate,
            PAGE_U64,
            Prot::READ,
            MAP_PRIVATE | MAP_FIXED,
            fc_gate,
            0,
        )
        .unwrap();
        mm.mmap_file(
            &main_thread,
            parent,
            va_file,
            2 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_PRIVATE | MAP_FIXED,
            fc,
            0,
        )
        .unwrap();

        // Fault and CoW-break BOTH pages (0xAA on page 0, 0xBB on page 1) with writable PTEs
        // so fork_cow Step 2c calls Platform::protect while holding parent_active_w.
        mm.handle_fault(parent, va_file, Access::WRITE).unwrap();
        mm.handle_fault(parent, va_file + PAGE_U64, Access::WRITE)
            .unwrap();
        mm.copy_out(parent, va_file, &[0xAAu8; PAGE_SIZE]).unwrap();
        mm.copy_out(parent, va_file + PAGE_U64, &[0xBBu8; PAGE_SIZE])
            .unwrap();

        let hook_triggered = Arc::new(Barrier::new(2));
        let release_gate = Arc::new(Barrier::new(2));
        {
            let triggered = Arc::clone(&hook_triggered);
            platform.set_on_protect(Some(move |_space: SpaceId, _range: GuestRange| {
                triggered.wait();
                true
            }));
        }

        let gate_locked = Arc::new(Barrier::new(2));
        let gate_holder = {
            let mm_g = Arc::clone(&mm);
            let locked = Arc::clone(&gate_locked);
            let rel = Arc::clone(&release_gate);
            thread::spawn(move || {
                let _t = mm_g.quiescence().register();
                let _guard = mm_g
                    .file_content_lock()
                    .write(mm_g.file_content_table(), fc_gate)
                    .unwrap();
                locked.wait();
                rel.wait();
            })
        };
        gate_locked.wait();

        let racer = {
            let mm_r = Arc::clone(&mm);
            let trig = Arc::clone(&hook_triggered);
            let rel = Arc::clone(&release_gate);
            thread::spawn(move || {
                let _t = mm_r.quiescence().register();
                trig.wait();
                // Runs strictly after fork_cow sampled `sampled_seq` under parent_active_w
                // and strictly BEFORE fork_cow reaches `fc` in Step 3 (paused on `fc_gate`)!
                mm_r.truncate_file(fc, PAGE_U64).unwrap();
                mm_r.truncate_file(fc, 2 * PAGE_U64).unwrap();
                assert_eq!(mm_r.file_content_size(fc).unwrap(), 2 * PAGE_U64);
                rel.wait();
            })
        };

        let child = mm.fork_cow(&main_thread, parent).unwrap();
        racer.join().unwrap();
        gate_holder.join().unwrap();

        // Page 0 survived the partial shrink to 1 page -> child sees 0xAA!
        let mut p0 = [0u8; 16];
        mm.copy_in(child, va_file, &mut p0).unwrap();
        assert_eq!(
            p0, [0xAA; 16],
            "untouched page 0 must survive partial shrink"
        );

        // Page 1 was truncated away (even though file regrew back to 2 pages before Step 3!)
        // -> child MUST NOT see stale pre-truncate 0xBB; it faults zero bytes from regrown file!
        let mut p1 = [0xFFu8; 16];
        mm.copy_in(child, va_file + PAGE_U64, &mut p1).unwrap();
        assert_eq!(
            p1, [0x00; 16],
            "truncate(shrink)+truncate(regrow) ABA must never leak stale CoW-private page 1 into child"
        );

        mm.destroy_address_space(&main_thread, child).unwrap();
        mm.destroy_address_space(&main_thread, parent).unwrap();
        mm.destroy_file_content(&main_thread, fc_gate).unwrap();
        mm.destroy_file_content(&main_thread, fc).unwrap();
        assert_eq!(pool.live_frames(), 1);
    }

    // Part B: 100% deterministic munmap + destroy_file_content beating fork_cow Step 3!
    // Holding `fc_gate` pauses fork_cow in Step 3 after dropping `parent_active_w`, so the
    // racer unmaps `va_file` from `parent` AND destroys `fc` BEFORE fork_cow visits `fc`!
    {
        let parent = mm.create_address_space(&main_thread).unwrap();
        let fc_gate = mm
            .create_file_content_from_bytes(&main_thread, &[0x02u8; PAGE_SIZE])
            .unwrap();
        let fc = mm
            .create_file_content_from_bytes(&main_thread, &[0x99u8; PAGE_SIZE])
            .unwrap();
        mm.mmap_file(
            &main_thread,
            parent,
            va_gate,
            PAGE_U64,
            Prot::READ,
            MAP_PRIVATE | MAP_FIXED,
            fc_gate,
            0,
        )
        .unwrap();
        mm.mmap_file(
            &main_thread,
            parent,
            va_file,
            PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_PRIVATE | MAP_FIXED,
            fc,
            0,
        )
        .unwrap();
        // Fault & CoW-break `va_file` so fork_cow Step 2c triggers `on_protect` AND carries a
        // CoW-broken slice that MUST be discarded cleanly when `fc` is found destroyed in Step 3!
        mm.handle_fault(parent, va_file, Access::WRITE).unwrap();
        mm.copy_out(parent, va_file, &[0xEEu8; PAGE_SIZE]).unwrap();

        let hook_hit = Arc::new(Barrier::new(2));
        let release_gate = Arc::new(Barrier::new(2));
        {
            let hit = Arc::clone(&hook_hit);
            platform.set_on_protect(Some(move |_space: SpaceId, _range: GuestRange| {
                hit.wait();
                true
            }));
        }

        let gate_locked = Arc::new(Barrier::new(2));
        let gate_holder = {
            let mm_g = Arc::clone(&mm);
            let locked = Arc::clone(&gate_locked);
            let rel = Arc::clone(&release_gate);
            thread::spawn(move || {
                let _t = mm_g.quiescence().register();
                let _guard = mm_g
                    .file_content_lock()
                    .write(mm_g.file_content_table(), fc_gate)
                    .unwrap();
                locked.wait();
                rel.wait();
            })
        };
        gate_locked.wait();

        let racer = {
            let mm_r = Arc::clone(&mm);
            let hit = Arc::clone(&hook_hit);
            let rel = Arc::clone(&release_gate);
            thread::spawn(move || {
                let t = mm_r.quiescence().register();
                hit.wait();
                mm_r.munmap(&t, parent, va_file, PAGE_U64).unwrap();
                mm_r.destroy_file_content(&t, fc).unwrap();
                rel.wait();
            })
        };

        let child = mm.fork_cow(&main_thread, parent).unwrap();
        racer.join().unwrap();
        gate_holder.join().unwrap();

        // Because `fc` was destroyed BEFORE Step 3 visited `va_file`, fork_cow MUST have removed
        // the dangling VMA from `child` and released the cloned CoW-broken slice!
        assert_eq!(
            mm.lookup_vma(child, va_file).unwrap(),
            None,
            "fork_cow must remove dangling file VMA when FileContent was destroyed mid-fork!"
        );
        assert_eq!(mm.backing_slice_for_page(child, va_file).unwrap(), None);
        // `va_gate` is still validly mapped in `child`.
        assert!(mm.lookup_vma(child, va_gate).unwrap().is_some());

        mm.destroy_address_space(&main_thread, child).unwrap();
        mm.destroy_address_space(&main_thread, parent).unwrap();
        mm.destroy_file_content(&main_thread, fc_gate).unwrap();
        assert_eq!(pool.live_frames(), 1);
    }
}

// Audit #8 [LOW]: create_file_content_from_extents must reject extents extending past
// valid_file_pages(size) and cleanly release any share_ref slices acquired earlier in the call.
#[test]
fn f3_audit8_create_file_content_from_extents_rejects_past_eof() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap();
    let thread = mm.quiescence().register();

    let s1 = pool.alloc_extent(1).unwrap();
    let s2 = pool.alloc_extent(2).unwrap();
    let frames_with_caller_slices = pool.live_frames();

    // 1. 1-page extent on 0-byte file -> rejected!
    assert_eq!(
        mm.create_file_content_from_extents(
            &thread,
            0,
            &[FileExtentInit {
                file_page: 0,
                slice: s1,
                share_ref: true,
                cow_on_write: true,
            }],
        ),
        Err(MmError::InvalidArgument)
    );
    assert!(
        !pool.is_shared(s1),
        "rejected share_ref must not leak refcount on s1"
    );

    // 2. 2-page extent on 1-page file -> rejected!
    assert_eq!(
        mm.create_file_content_from_extents(
            &thread,
            PAGE_U64,
            &[FileExtentInit {
                file_page: 0,
                slice: s2,
                share_ref: true,
                cow_on_write: true,
            }],
        ),
        Err(MmError::InvalidArgument)
    );
    assert!(!pool.is_shared(s2));

    // 3. Valid page 0 (share_ref=true) + past-EOF page 1 on 1-page file -> rejected AND page 0
    //    share_ref cleanly released!
    assert_eq!(
        mm.create_file_content_from_extents(
            &thread,
            PAGE_U64,
            &[
                FileExtentInit {
                    file_page: 0,
                    slice: s1,
                    share_ref: true,
                    cow_on_write: true,
                },
                FileExtentInit {
                    file_page: 1,
                    slice: s2,
                    share_ref: true,
                    cow_on_write: true,
                },
            ],
        ),
        Err(MmError::InvalidArgument)
    );
    assert!(!pool.is_shared(s1));
    assert!(!pool.is_shared(s2));
    assert_eq!(pool.live_frames(), frames_with_caller_slices);

    // 4. 2-page extent on (PAGE_SIZE + 1)-byte file (valid_file_pages == 2) -> accepted!
    let fc_ok = mm
        .create_file_content_from_extents(
            &thread,
            PAGE_U64 + 1,
            &[FileExtentInit {
                file_page: 0,
                slice: s2,
                share_ref: true,
                cow_on_write: true,
            }],
        )
        .unwrap();
    assert!(pool.is_shared(s2));
    mm.destroy_file_content(&thread, fc_ok).unwrap();
    assert!(!pool.is_shared(s2));

    pool.release_range(s1).unwrap();
    pool.release_range(s2).unwrap();
    assert_eq!(pool.live_frames(), 1);
}

// Regression for ActiveState::insert (false, true) right-coalescing updating `right.file_page`.
#[test]
fn f3_descending_fault_coalesce_preserves_file_page_for_rmap_and_truncate() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap();
    let thread = mm.quiescence().register();

    let as1 = mm.create_address_space(&thread).unwrap();
    let as2 = mm.create_address_space(&thread).unwrap();

    // Contiguous 2-page extent (`file_page 0..2`) shared between as1 and as2.
    let mut initial = vec![0xAAu8; 2 * PAGE_SIZE];
    initial[PAGE_SIZE..].fill(0xBBu8);
    let fc = mm
        .create_file_content_from_bytes(&thread, &initial)
        .unwrap();

    let va1 = mm
        .mmap_file(
            &thread,
            as1,
            0,
            2 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_SHARED,
            fc,
            0,
        )
        .unwrap();
    let va2 = mm
        .mmap_file(
            &thread,
            as2,
            0,
            2 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_SHARED,
            fc,
            0,
        )
        .unwrap();

    // Fault page 1 FIRST, then page 0 SECOND (descending order -> triggers `(false, true)` right-coalesce!).
    mm.handle_fault(as1, va1 + PAGE_U64, Access::READ).unwrap();
    mm.handle_fault(as1, va1, Access::READ).unwrap();
    mm.handle_fault(as2, va2 + PAGE_U64, Access::READ).unwrap();
    mm.handle_fault(as2, va2, Access::READ).unwrap();

    // 1. write_protect_file_content must write-protect BOTH coalesced pages!
    mm.write_protect_file_content(fc).unwrap();
    // Write through as1 page 0 (triggers copy-up + synchronous peer invalidation on as2!).
    mm.handle_fault(as1, va1, Access::WRITE).unwrap();
    mm.copy_out(as1, va1, &[0xCCu8; 16]).unwrap();

    // as2 MUST have been invalidated and observe the updated bytes (Hazard A:F6!).
    let mut seen = [0u8; 16];
    mm.copy_in(as2, va2, &mut seen).unwrap();
    assert_eq!(seen, [0xCCu8; 16]);

    // 2. Truncate to 1 page -> page 1 MUST be unmapped and fault with SIGBUS!
    mm.truncate_file(fc, PAGE_U64).unwrap();
    assert_eq!(
        mm.backing_slice_for_page(as1, va1 + PAGE_U64).unwrap(),
        None
    );
    assert_eq!(
        mm.backing_slice_for_page(as2, va2 + PAGE_U64).unwrap(),
        None
    );
    assert_eq!(
        mm.handle_fault(as2, va2 + PAGE_U64, Access::READ),
        Err(FaultError::bus_error(va2 + PAGE_U64))
    );

    // 3. Truncate to 0 -> page 0 MUST also be unmapped and fault with SIGBUS!
    mm.truncate_file(fc, 0).unwrap();
    assert_eq!(mm.backing_slice_for_page(as1, va1).unwrap(), None);
    assert_eq!(mm.backing_slice_for_page(as2, va2).unwrap(), None);
    assert_eq!(
        mm.handle_fault(as1, va1, Access::READ),
        Err(FaultError::bus_error(va1))
    );

    mm.destroy_address_space(&thread, as1).unwrap();
    mm.destroy_address_space(&thread, as2).unwrap();
    mm.destroy_file_content(&thread, fc).unwrap();
    assert_eq!(pool.live_frames(), 1);
}

#[test]
fn f3_release_file_content_defers_destroy_until_last_mapping_goes() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap();
    let thread = mm.quiescence().register();
    let as_h = mm.create_address_space(&thread).unwrap();
    let base = pool.live_frames();

    let unmapped = mm
        .create_file_content_from_bytes(&thread, &[1u8; PAGE_SIZE])
        .unwrap();
    mm.release_file_content(&thread, unmapped).unwrap();
    assert!(
        mm.file_content_size(unmapped).is_err(),
        "unmapped: destroyed now"
    );
    assert_eq!(pool.live_frames(), base);

    let fc = mm
        .create_file_content_from_bytes(&thread, &[7u8; 2 * PAGE_SIZE])
        .unwrap();
    let va = mm
        .mmap_file(
            &thread,
            as_h,
            0,
            2 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_SHARED,
            fc,
            0,
        )
        .unwrap();
    let child = mm.fork_cow(&thread, as_h).unwrap();
    mm.release_file_content(&thread, fc).unwrap();
    mm.write_guest_u64(as_h, va + PAGE_U64, 0xfeed).unwrap();
    assert_eq!(mm.read_guest_u64(child, va + PAGE_U64).unwrap(), 0xfeed);

    mm.munmap(&thread, as_h, va, PAGE_U64).unwrap();
    mm.destroy_address_space(&thread, child).unwrap();
    assert_eq!(
        mm.file_content_size(fc).unwrap(),
        2 * PAGE_U64,
        "still mapped"
    );
    mm.munmap(&thread, as_h, va + PAGE_U64, PAGE_U64).unwrap();
    assert!(mm.file_content_size(fc).is_err(), "last munmap destroys it");
    assert_eq!(pool.live_frames(), base);
    mm.destroy_address_space(&thread, as_h).unwrap();
}

/// Issue 347: a snapshot reads a clean `MAP_PRIVATE` file page through its frozen extent,
/// so after `write_protect_address_space` a `write_file` must copy up, not write in place.
#[test]
fn f3_write_protect_address_space_freezes_clean_private_file_pages() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap();
    let thread = mm.quiescence().register();
    let as_h = mm.create_address_space(&thread).unwrap();
    let fc = mm
        .create_file_content_from_bytes(&thread, &[0x11u8; PAGE_SIZE])
        .unwrap();
    let va = mm
        .mmap_file(&thread, as_h, 0, PAGE_U64, Prot::READ, MAP_PRIVATE, fc, 0)
        .unwrap();
    assert_eq!(mm.read_guest_u64(as_h, va).unwrap(), 0x1111_1111_1111_1111);
    let clean = mm.backing_slice_for_page(as_h, va).unwrap().unwrap();

    mm.write_protect_address_space(as_h).unwrap();
    let frozen = pool.share_range(clean).unwrap();
    mm.write_file(fc, 0, &0x2222u64.to_le_bytes()).unwrap();

    assert_eq!(
        pool.read_u64(frozen.extent, frozen.byte_offset()).unwrap(),
        0x1111_1111_1111_1111,
        "the frozen page keeps its snapshot-time bytes"
    );
    assert_eq!(
        mm.read_guest_u64(as_h, va).unwrap(),
        0x2222,
        "the clean private page still tracks the file"
    );
    pool.release_range(frozen).unwrap();
    mm.destroy_address_space(&thread, as_h).unwrap();
    mm.destroy_file_content(&thread, fc).unwrap();
}

// =========================================================================
// Resident contiguous file fault-around & destroy_address_space teardown tests
// =========================================================================

#[test]
fn f3_file_fault_around_contiguous_single_map_and_lock_discipline() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let ts = TableSet::new(QuiescenceDomain::new());
    let mm = MmManager::new(
        &ts,
        Arc::clone(&pool),
        Arc::clone(&platform),
        MmConfig {
            file_fault_around_pages: 8,
            ..MmConfig::default()
        },
    )
    .unwrap();
    let thread = mm.quiescence().register();
    let as_h = mm.create_address_space(&thread).unwrap();

    // 16 contiguous pages with distinct u64 per page.
    let mut bytes = vec![0u8; 16 * PAGE_SIZE];
    for p in 0..16u64 {
        let off = (p as usize) * PAGE_SIZE;
        bytes[off..off + 8].copy_from_slice(&(0x1000_0000u64 + p).to_le_bytes());
    }
    let fc = mm.create_file_content_from_bytes(&thread, &bytes).unwrap();

    let base = 0x0000_0000_2000_0000u64; // aligned to 8 * 4 KiB
    let va = mm
        .mmap_file(
            &thread,
            as_h,
            base,
            16 * PAGE_U64,
            Prot::READ.union(Prot::WRITE).union(Prot::EXEC),
            MAP_PRIVATE | MAP_FIXED,
            fc,
            0,
        )
        .unwrap();
    assert_eq!(va, base);
    let _ = platform.take_events();

    // Read fault on page 0 -> maps pages 0..8 in ONE Platform::map with READ|EXEC (no WRITE)
    // and only AddressSpaceActive held (held_locks == 1, FileContent NOT held across map).
    let res = mm.handle_fault(as_h, va, Access::READ).unwrap();
    assert_eq!(
        res,
        FaultResolution::Mapped {
            page_va: va,
            installed_prot: Prot::READ.union(Prot::EXEC),
        }
    );
    let map_events: Vec<_> = platform
        .take_events()
        .into_iter()
        .filter(|e| e.kind == PlatformOpKind::Map)
        .collect();
    assert_eq!(map_events.len(), 1);
    assert_eq!(map_events[0].range, GuestRange::new(va, 8 * PAGE_U64));
    assert_eq!(map_events[0].prot, Some(Prot::READ.union(Prot::EXEC)));
    assert_eq!(map_events[0].held_locks, 1);

    for p in 0..8u64 {
        assert_eq!(
            mm.installed_prot(as_h, va + p * PAGE_U64).unwrap(),
            Some(Prot::READ.union(Prot::EXEC))
        );
        assert_eq!(
            mm.read_guest_u64(as_h, va + p * PAGE_U64).unwrap(),
            0x1000_0000u64 + p
        );
    }
    // Page 8 is in the next aligned window and was NOT mapped yet.
    assert_eq!(mm.installed_prot(as_h, va + 8 * PAGE_U64).unwrap(), None);

    // Subsequent write to a fault-around page (page 5) breaks CoW without mutating FileContent.
    let cow = mm
        .handle_fault(as_h, va + 5 * PAGE_U64, Access::WRITE)
        .unwrap();
    assert_eq!(
        cow,
        FaultResolution::CowBroken {
            page_va: va + 5 * PAGE_U64,
            installed_prot: Prot::READ.union(Prot::WRITE).union(Prot::EXEC),
        }
    );
    mm.write_guest_u64(as_h, va + 5 * PAGE_U64, 0xDEAD_BEEF)
        .unwrap();
    let mut fc_buf = [0u8; 8];
    mm.read_file(fc, 5 * PAGE_U64, &mut fc_buf).unwrap();
    assert_eq!(u64::from_le_bytes(fc_buf), 0x1000_0005u64);

    // file_fault_around_pages = 1 restores strict single-page mapping.
    let ts1 = TableSet::new(QuiescenceDomain::new());
    let mm1 = MmManager::new(
        &ts1,
        Arc::clone(&pool),
        Arc::clone(&platform),
        MmConfig {
            file_fault_around_pages: 1,
            ..MmConfig::default()
        },
    )
    .unwrap();
    let t1 = mm1.quiescence().register();
    let as1 = mm1.create_address_space(&t1).unwrap();
    let fc1 = mm1.create_file_content_from_bytes(&t1, &bytes).unwrap();
    let va1 = mm1
        .mmap_file(
            &t1,
            as1,
            base,
            16 * PAGE_U64,
            Prot::READ,
            MAP_PRIVATE | MAP_FIXED,
            fc1,
            0,
        )
        .unwrap();
    let _ = platform.take_events();
    mm1.handle_fault(as1, va1, Access::READ).unwrap();
    let map1: Vec<_> = platform
        .take_events()
        .into_iter()
        .filter(|e| e.kind == PlatformOpKind::Map)
        .collect();
    assert_eq!(map1.len(), 1);
    assert_eq!(map1[0].range, GuestRange::new(va1, PAGE_U64));
    assert_eq!(mm1.installed_prot(as1, va1 + PAGE_U64).unwrap(), None);

    mm1.destroy_address_space(&t1, as1).unwrap();
    mm1.destroy_file_content(&t1, fc1).unwrap();
    drop(mm1);

    mm.destroy_address_space(&thread, as_h).unwrap();
    mm.destroy_file_content(&thread, fc).unwrap();
    drop(mm);
    assert_eq!(pool.live_frames(), 0);
}

#[test]
fn f3_file_fault_around_does_not_overfetch_lazy_backing() {
    let host = mock_host();
    let _guard = host.shared_guard();

    struct SinglePageCountingBacking {
        calls: AtomicUsize,
    }

    impl FileBacking for SinglePageCountingBacking {
        fn page_in(&self, file_page: u64, pool: &ExtentPool) -> Result<PageInOutcome, MmError> {
            assert_eq!(held_lock_count(), 0);
            self.calls.fetch_add(1, Ordering::SeqCst);
            let slice = pool.alloc_extent(1)?;
            let mut page = [0u8; PAGE_SIZE];
            page[..8].copy_from_slice(&(0x5555_0000u64 + file_page).to_le_bytes());
            pool.copy_to_guest(slice.extent, slice.byte_offset(), &page)
                .map_err(|_| MmError::BackingIo)?;
            Ok(PageInOutcome::Loaded(PageInExtent {
                file_page_start: file_page,
                slice,
                cow_on_write: true,
            }))
        }
    }

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let ts = TableSet::new(QuiescenceDomain::new());
    let mm = MmManager::new(
        &ts,
        Arc::clone(&pool),
        Arc::clone(&platform),
        MmConfig {
            file_fault_around_pages: 16,
            ..MmConfig::default()
        },
    )
    .unwrap();
    let thread = mm.quiescence().register();
    let as_h = mm.create_address_space(&thread).unwrap();

    let backing = Arc::new(SinglePageCountingBacking {
        calls: AtomicUsize::new(0),
    });
    let fc = mm
        .create_file_content_with_backing(
            &thread,
            16 * PAGE_U64,
            Arc::clone(&backing) as Arc<dyn FileBacking>,
        )
        .unwrap();
    let va = mm
        .mmap_file(
            &thread,
            as_h,
            0,
            16 * PAGE_U64,
            Prot::READ,
            MAP_PRIVATE,
            fc,
            0,
        )
        .unwrap();

    mm.handle_fault(as_h, va, Access::READ).unwrap();
    assert_eq!(backing.calls.load(Ordering::SeqCst), 1);
    assert_eq!(mm.installed_prot(as_h, va + PAGE_U64).unwrap(), None);

    mm.handle_fault(as_h, va + 4 * PAGE_U64, Access::READ)
        .unwrap();
    assert_eq!(backing.calls.load(Ordering::SeqCst), 2);
    assert_eq!(mm.read_guest_u64(as_h, va).unwrap(), 0x5555_0000);
    assert_eq!(
        mm.read_guest_u64(as_h, va + 4 * PAGE_U64).unwrap(),
        0x5555_0004
    );

    mm.destroy_address_space(&thread, as_h).unwrap();
    mm.destroy_file_content(&thread, fc).unwrap();
    drop(mm);
    assert_eq!(pool.live_frames(), 0);
}

#[test]
fn f3_file_fault_around_clamps_to_file_size_and_preserves_sigbus() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let ts = TableSet::new(QuiescenceDomain::new());
    let mm = MmManager::new(
        &ts,
        Arc::clone(&pool),
        Arc::clone(&platform),
        MmConfig {
            file_fault_around_pages: 16,
            ..MmConfig::default()
        },
    )
    .unwrap();
    let thread = mm.quiescence().register();
    let as_h = mm.create_address_space(&thread).unwrap();

    // 3 full pages + 17 bytes => 4 valid pages; map a 10-page VMA over it.
    let file_len = 3 * PAGE_SIZE + 17;
    let fc = mm
        .create_file_content_from_bytes(&thread, &vec![0xABu8; file_len])
        .unwrap();
    let base = 0x0000_0000_2000_0000u64;
    let va = mm
        .mmap_file(
            &thread,
            as_h,
            base,
            10 * PAGE_U64,
            Prot::READ,
            MAP_PRIVATE | MAP_FIXED,
            fc,
            0,
        )
        .unwrap();
    let _ = platform.take_events();

    mm.handle_fault(as_h, va, Access::READ).unwrap();
    let map_events: Vec<_> = platform
        .take_events()
        .into_iter()
        .filter(|e| e.kind == PlatformOpKind::Map)
        .collect();
    assert_eq!(map_events.len(), 1);
    assert_eq!(map_events[0].range, GuestRange::new(va, 4 * PAGE_U64));
    for p in 0..4u64 {
        assert_eq!(
            mm.installed_prot(as_h, va + p * PAGE_U64).unwrap(),
            Some(Prot::READ)
        );
    }
    for p in 4..10u64 {
        assert_eq!(mm.installed_prot(as_h, va + p * PAGE_U64).unwrap(), None);
    }

    // Faulting at page 4 (past file_size) MUST deliver SIGBUS / BUS_ADRERR.
    let err = mm
        .handle_fault(as_h, va + 4 * PAGE_U64, Access::READ)
        .unwrap_err();
    let si = err.to_siginfo().unwrap();
    assert_eq!(si.signo, SIGBUS);
    assert_eq!(si.code, BUS_ADRERR);

    mm.destroy_address_space(&thread, as_h).unwrap();
    mm.destroy_file_content(&thread, fc).unwrap();
    drop(mm);
    assert_eq!(pool.live_frames(), 0);
}

#[test]
fn f3_file_fault_around_preserves_existing_cow_private_pages() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let ts = TableSet::new(QuiescenceDomain::new());
    let mm = MmManager::new(
        &ts,
        Arc::clone(&pool),
        Arc::clone(&platform),
        MmConfig {
            file_fault_around_pages: 8,
            ..MmConfig::default()
        },
    )
    .unwrap();
    let thread = mm.quiescence().register();
    let as_h = mm.create_address_space(&thread).unwrap();

    let mut bytes = vec![0u8; 8 * PAGE_SIZE];
    for p in 0..8u64 {
        let off = (p as usize) * PAGE_SIZE;
        bytes[off..off + 8].copy_from_slice(&(0x2222_0000u64 + p).to_le_bytes());
    }
    let fc = mm.create_file_content_from_bytes(&thread, &bytes).unwrap();
    let base = 0x0000_0000_2000_0000u64;
    let va = mm
        .mmap_file(
            &thread,
            as_h,
            base,
            8 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_PRIVATE | MAP_FIXED,
            fc,
            0,
        )
        .unwrap();

    // CoW-break page 1 first with private data.
    mm.handle_fault(as_h, va + PAGE_U64, Access::WRITE).unwrap();
    mm.write_guest_u64(as_h, va + PAGE_U64, 0xCAFE_BABE_0001)
        .unwrap();

    // Fault page 0 -> clamped to [0, 1), never overwriting page 1!
    let _ = platform.take_events();
    mm.handle_fault(as_h, va, Access::READ).unwrap();
    let ev0: Vec<_> = platform
        .take_events()
        .into_iter()
        .filter(|e| e.kind == PlatformOpKind::Map)
        .collect();
    assert_eq!(ev0.len(), 1);
    assert_eq!(ev0[0].range, GuestRange::new(va, PAGE_U64));

    // Fault page 2 -> clamped to [2, 8), never overwriting page 1!
    mm.handle_fault(as_h, va + 2 * PAGE_U64, Access::READ)
        .unwrap();
    let ev2: Vec<_> = platform
        .take_events()
        .into_iter()
        .filter(|e| e.kind == PlatformOpKind::Map)
        .collect();
    assert_eq!(ev2.len(), 1);
    assert_eq!(
        ev2[0].range,
        GuestRange::new(va + 2 * PAGE_U64, 6 * PAGE_U64)
    );

    // Page 1 MUST keep its private CoW data and RW protection.
    assert_eq!(
        mm.installed_prot(as_h, va + PAGE_U64).unwrap(),
        Some(Prot::READ.union(Prot::WRITE))
    );
    assert_eq!(
        mm.read_guest_u64(as_h, va + PAGE_U64).unwrap(),
        0xCAFE_BABE_0001
    );
    assert_eq!(mm.read_guest_u64(as_h, va).unwrap(), 0x2222_0000);
    assert_eq!(
        mm.read_guest_u64(as_h, va + 7 * PAGE_U64).unwrap(),
        0x2222_0007
    );

    mm.destroy_address_space(&thread, as_h).unwrap();
    mm.destroy_file_content(&thread, fc).unwrap();
    drop(mm);
    assert_eq!(pool.live_frames(), 0);
}

#[test]
fn f3_file_fault_around_map_shared_ro_preserves_write_dirty_tracking() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let ts = TableSet::new(QuiescenceDomain::new());
    let mm = MmManager::new(
        &ts,
        Arc::clone(&pool),
        Arc::clone(&platform),
        MmConfig {
            file_fault_around_pages: 8,
            ..MmConfig::default()
        },
    )
    .unwrap();
    let thread = mm.quiescence().register();
    let as_h = mm.create_address_space(&thread).unwrap();

    // Build an 8-page read-only / cow_on_write base extent (as in extentfs/base image).
    let base_slice = pool.alloc_extent(8).unwrap();
    for p in 0..8u64 {
        pool.write_u64(base_slice.extent, p * PAGE_U64, 0x3333_0000u64 + p)
            .unwrap();
    }
    let fc = mm
        .create_file_content_from_extents(
            &thread,
            8 * PAGE_U64,
            &[FileExtentInit {
                file_page: 0,
                slice: base_slice,
                share_ref: true,
                cow_on_write: true,
            }],
        )
        .unwrap();
    assert!(!mm.file_content_is_dirty(fc));

    let base = 0x0000_0000_2000_0000u64;
    let va = mm
        .mmap_file(
            &thread,
            as_h,
            base,
            8 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_SHARED | MAP_FIXED,
            fc,
            0,
        )
        .unwrap();
    let _ = platform.take_events();

    // Read fault on page 0 -> maps all 8 pages READ-ONLY (no WRITE) in ONE Platform::map.
    let res = mm.handle_fault(as_h, va, Access::READ).unwrap();
    assert_eq!(
        res,
        FaultResolution::Mapped {
            page_va: va,
            installed_prot: Prot::READ,
        }
    );
    let map_events: Vec<_> = platform
        .take_events()
        .into_iter()
        .filter(|e| e.kind == PlatformOpKind::Map)
        .collect();
    assert_eq!(map_events.len(), 1);
    assert_eq!(map_events[0].range, GuestRange::new(va, 8 * PAGE_U64));
    assert_eq!(map_events[0].prot, Some(Prot::READ));
    assert!(!mm.file_content_is_dirty(fc));

    // Subsequent write to fault-around page 5 triggers write-fault copy-up & dirty tracking!
    let wres = mm
        .handle_fault(as_h, va + 5 * PAGE_U64, Access::WRITE)
        .unwrap();
    assert_eq!(
        wres,
        FaultResolution::CowBroken {
            page_va: va + 5 * PAGE_U64,
            installed_prot: Prot::READ.union(Prot::WRITE),
        }
    );
    assert!(mm.file_content_is_dirty(fc));
    mm.write_guest_u64(as_h, va + 5 * PAGE_U64, 0x9999_5555)
        .unwrap();
    // Original base extent untouched!
    assert_eq!(
        pool.read_u64(base_slice.extent, 5 * PAGE_U64).unwrap(),
        0x3333_0005
    );
    // FileContent page 5 has the new value!
    let mut buf = [0u8; 8];
    mm.read_file(fc, 5 * PAGE_U64, &mut buf).unwrap();
    assert_eq!(u64::from_le_bytes(buf), 0x9999_5555);

    pool.release_range(base_slice).unwrap();
    mm.destroy_address_space(&thread, as_h).unwrap();
    mm.destroy_file_content(&thread, fc).unwrap();
    drop(mm);
    assert_eq!(pool.live_frames(), 0);
}

#[test]
fn f3_destroy_address_space_skips_per_run_unmap_and_leaks_zero_frames() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let ts = TableSet::new(QuiescenceDomain::new());
    let mm = MmManager::new(
        &ts,
        Arc::clone(&pool),
        Arc::clone(&platform),
        MmConfig {
            file_fault_around_pages: 4,
            ..MmConfig::default()
        },
    )
    .unwrap();
    let thread = mm.quiescence().register();
    let as_h = mm.create_address_space(&thread).unwrap();

    let fc = mm
        .create_file_content_from_bytes(&thread, &[0x77u8; 16 * PAGE_SIZE])
        .unwrap();
    let base = 0x0000_0000_2000_0000u64;
    let va = mm
        .mmap_file(
            &thread,
            as_h,
            base,
            16 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_PRIVATE | MAP_FIXED,
            fc,
            0,
        )
        .unwrap();

    // Fault multiple runs across the VMA.
    mm.handle_fault(as_h, va, Access::READ).unwrap();
    mm.handle_fault(as_h, va + 8 * PAGE_U64, Access::READ)
        .unwrap();
    mm.handle_fault(as_h, va + 12 * PAGE_U64, Access::WRITE)
        .unwrap();
    let _ = platform.take_events();

    // destroy_address_space tears down the platform space in one shot without per-run Platform::unmap!
    mm.destroy_address_space(&thread, as_h).unwrap();
    let unmaps: Vec<_> = platform
        .take_events()
        .into_iter()
        .filter(|e| e.kind == PlatformOpKind::Unmap)
        .collect();
    assert!(
        unmaps.is_empty(),
        "destroy_address_space must not issue per-run Platform::unmap RPCs"
    );
    assert!(mm.file_content_rmap_entries(fc).unwrap().is_empty());

    mm.destroy_file_content(&thread, fc).unwrap();
    drop(mm);
    assert_eq!(pool.live_frames(), 0);
}

#[test]
fn f3_file_fault_around_map_error_releases_shared_slice_with_zero_leaks() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let inner = MockPlatform::new_arm64_ptrace(host);
    let platform = HookPlatform::new(inner);
    let ts = TableSet::new(QuiescenceDomain::new());
    let mm = MmManager::new(
        &ts,
        Arc::clone(&pool),
        Arc::clone(&platform),
        MmConfig {
            file_fault_around_pages: 8,
            ..MmConfig::default()
        },
    )
    .unwrap();
    let thread = mm.quiescence().register();
    let as_h = mm.create_address_space(&thread).unwrap();

    let fc = mm
        .create_file_content_from_bytes(&thread, &[0x44u8; 8 * PAGE_SIZE])
        .unwrap();
    let va = mm
        .mmap_file(
            &thread,
            as_h,
            0x0000_0000_2000_0000,
            8 * PAGE_U64,
            Prot::READ,
            MAP_PRIVATE | MAP_FIXED,
            fc,
            0,
        )
        .unwrap();

    platform.set_fail_next_maps(1);
    assert!(mm.handle_fault(as_h, va, Access::READ).is_err());
    assert_eq!(mm.installed_prot(as_h, va).unwrap(), None);

    // Retry succeeds cleanly and teardown leaks zero frames.
    mm.handle_fault(as_h, va, Access::READ).unwrap();
    mm.destroy_address_space(&thread, as_h).unwrap();
    mm.destroy_file_content(&thread, fc).unwrap();
    drop(mm);
    assert_eq!(pool.live_frames(), 0);
}

#[test]
fn f3_insert_file_content_extent_and_prefault_file_range_cow_and_sparse() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap();
    let thread = mm.quiescence().register();
    let as_h = mm.create_address_space(&thread).unwrap();
    let pspace = mm.platform_space(as_h).unwrap();

    // 8-page lazy file: populate pages [0..3) and [5..7) via insert_file_content_extent,
    // leaving gaps at [3..5) and [7..8) to demand-fault through TestLazyBacking.
    let mut backing_data = vec![0u8; 8 * PAGE_SIZE];
    for p in 0..8usize {
        backing_data[p * PAGE_SIZE..(p + 1) * PAGE_SIZE].fill(0x10 + p as u8);
    }
    let backing = Arc::new(TestLazyBacking {
        data: backing_data,
        readahead_pages: 1,
        io_error_page: None,
        hole_page: None,
        cow_on_write: true,
        page_in_calls: AtomicUsize::new(0),
    });
    let fc = mm
        .create_file_content_with_backing(
            &thread,
            8 * PAGE_U64,
            Arc::clone(&backing) as Arc<dyn FileBacking>,
        )
        .unwrap();

    let run1 = pool.alloc_extent(3).unwrap();
    for p in 0..3u64 {
        pool.copy_to_guest(run1.extent, p * PAGE_U64, &[0x10 + p as u8; PAGE_SIZE])
            .unwrap();
    }
    mm.insert_file_content_extent(fc, 0, run1, true).unwrap();

    let run2 = pool.alloc_extent(2).unwrap();
    for p in 0..2u64 {
        pool.copy_to_guest(run2.extent, p * PAGE_U64, &[0x15 + p as u8; PAGE_SIZE])
            .unwrap();
    }
    mm.insert_file_content_extent(fc, 5, run2, true).unwrap();

    // Map MAP_PRIVATE RW and prefault.
    let va_priv = mm
        .mmap_file(
            &thread,
            as_h,
            0,
            8 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_PRIVATE,
            fc,
            0,
        )
        .unwrap();
    let installed = mm.prefault_file_range(as_h, va_priv, 8 * PAGE_U64).unwrap();
    assert_eq!(installed, 5, "only the 5 resident pages should bulk-map");
    assert_eq!(
        backing.page_in_calls.load(Ordering::Relaxed),
        0,
        "prefault_file_range must never trigger lazy FileBacking::page_in"
    );

    // Resident pages are mapped READ-ONLY (CoW-safe), gaps are unmapped.
    for p in 0..8u64 {
        let va = va_priv + p * PAGE_U64;
        if p < 3 || (5..7).contains(&p) {
            assert_eq!(mm.installed_prot(as_h, va).unwrap(), Some(Prot::READ));
            assert!(platform.lookup_page(pspace, va).is_some());
        } else {
            assert_eq!(mm.installed_prot(as_h, va).unwrap(), None);
            assert!(platform.lookup_page(pspace, va).is_none());
        }
    }

    // Write to bulk-mapped private page 1 -> CoW break without mutating FileContent!
    assert_eq!(
        mm.handle_fault(as_h, va_priv + PAGE_U64, Access::WRITE)
            .unwrap(),
        FaultResolution::CowBroken {
            page_va: va_priv + PAGE_U64,
            installed_prot: Prot::READ.union(Prot::WRITE),
        }
    );
    mm.copy_out(as_h, va_priv + PAGE_U64, &[0xEEu8; 16])
        .unwrap();
    let mut fc_buf = [0u8; 16];
    mm.read_file(fc, PAGE_U64, &mut fc_buf).unwrap();
    assert_eq!(
        fc_buf, [0x11u8; 16],
        "MAP_PRIVATE CoW write must not mutate underlying FileContent"
    );

    // Missing gap page 3 still demand-faults cleanly through lazy backing!
    let mut gap_buf = [0u8; 16];
    mm.copy_in(as_h, va_priv + 3 * PAGE_U64, &mut gap_buf)
        .unwrap();
    assert_eq!(gap_buf, [0x13u8; 16]);
    assert_eq!(backing.page_in_calls.load(Ordering::Relaxed), 1);

    // MAP_SHARED RW with cow_on_write extents also installs READ-ONLY so writes copy-up + dirty!
    let va_shared = mm
        .mmap_file(
            &thread,
            as_h,
            0,
            8 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_SHARED,
            fc,
            0,
        )
        .unwrap();
    let shared_installed = mm
        .prefault_file_range(as_h, va_shared, 8 * PAGE_U64)
        .unwrap();
    assert_eq!(shared_installed, 6, "5 preloaded + 1 demand-faulted page 3");
    assert_eq!(
        mm.installed_prot(as_h, va_shared).unwrap(),
        Some(Prot::READ),
        "cow_on_write MAP_SHARED must install RO so writes trigger copy-up & dirty tracking"
    );
    assert!(!mm.file_content_is_dirty(fc));
    mm.handle_fault(as_h, va_shared, Access::WRITE).unwrap();
    assert!(mm.file_content_is_dirty(fc));

    mm.destroy_address_space(&thread, as_h).unwrap();
    mm.destroy_file_content(&thread, fc).unwrap();
    assert_eq!(pool.live_frames(), 1, "only shared trampoline frame left");
}

#[test]
fn prot_write_only_readable_file_private_and_shared() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap();
    let thread = mm.quiescence().register();

    let mut data = vec![0u8; 2 * PAGE_SIZE];
    data[..PAGE_SIZE].fill(0x5A);
    data[PAGE_SIZE..].fill(0xA5);
    let fc = mm.create_file_content_from_bytes(&thread, &data).unwrap();
    let as_h = mm.create_address_space(&thread).unwrap();

    // 1. MAP_PRIVATE PROT_WRITE-only file mapping: READ fault breaks CoW to Prot::WRITE
    // (never installs Prot::NONE), preserves Prot::WRITE in VmaEntry, and reads file bytes.
    let va_priv = mm
        .mmap_file(
            &thread,
            as_h,
            0,
            2 * PAGE_U64,
            Prot::WRITE,
            MAP_PRIVATE,
            fc,
            0,
        )
        .unwrap();
    assert_eq!(
        mm.lookup_vma(as_h, va_priv).unwrap().unwrap().prot,
        Prot::WRITE
    );
    assert_eq!(
        mm.handle_fault(as_h, va_priv, Access::READ).unwrap(),
        FaultResolution::CowBroken {
            page_va: va_priv,
            installed_prot: Prot::WRITE,
        }
    );
    assert_eq!(
        mm.handle_fault(as_h, va_priv, Access::READ).unwrap(),
        FaultResolution::AlreadyMapped {
            page_va: va_priv,
            installed_prot: Prot::WRITE,
        }
    );
    let mut got = [0u8; 16];
    mm.copy_in(as_h, va_priv, &mut got).unwrap();
    assert_eq!(got, [0x5Au8; 16]);

    // 2. MAP_SHARED PROT_WRITE-only file mapping, including after write_protect_file_content
    // (cow_on_write copy-up): READ fault must upgrade to Prot::WRITE without faulting forever.
    let va_shared = mm
        .mmap_file(
            &thread,
            as_h,
            0,
            2 * PAGE_U64,
            Prot::WRITE,
            MAP_SHARED,
            fc,
            0,
        )
        .unwrap();
    mm.write_protect_file_content(fc).unwrap();
    assert_eq!(
        mm.handle_fault(as_h, va_shared + PAGE_U64, Access::READ)
            .unwrap(),
        FaultResolution::CowBroken {
            page_va: va_shared + PAGE_U64,
            installed_prot: Prot::WRITE,
        }
    );
    mm.copy_in(as_h, va_shared + PAGE_U64, &mut got).unwrap();
    assert_eq!(got, [0xA5u8; 16]);

    // 3. mprotect(PROT_READ -> PROT_WRITE) on a resident MAP_PRIVATE file page drops
    // installed_prot to Prot::NONE; subsequent READ fault must CoW-break to Prot::WRITE.
    let va_ro = mm
        .mmap_file(&thread, as_h, 0, PAGE_U64, Prot::READ, MAP_PRIVATE, fc, 0)
        .unwrap();
    mm.handle_fault(as_h, va_ro, Access::READ).unwrap();
    assert_eq!(mm.installed_prot(as_h, va_ro).unwrap(), Some(Prot::READ));
    mm.mprotect(&thread, as_h, va_ro, PAGE_U64, Prot::WRITE)
        .unwrap();
    assert_eq!(mm.installed_prot(as_h, va_ro).unwrap(), Some(Prot::NONE));
    assert_eq!(
        mm.handle_fault(as_h, va_ro, Access::READ).unwrap(),
        FaultResolution::CowBroken {
            page_va: va_ro,
            installed_prot: Prot::WRITE,
        }
    );
    mm.copy_in(as_h, va_ro, &mut got).unwrap();
    assert_eq!(got, [0x5Au8; 16]);

    mm.destroy_address_space(&thread, as_h).unwrap();
    mm.destroy_file_content(&thread, fc).unwrap();
    assert_eq!(pool.live_frames(), 1, "only shared trampoline frame left");
}

#[test]
fn f3_direct_private_zero_run_skips_file_content_and_supports_fork_cow() {
    struct DirectPrivateZeroBacking {
        total_pages: u64,
        calls: AtomicUsize,
    }
    impl FileBacking for DirectPrivateZeroBacking {
        fn page_in(&self, file_page: u64, _pool: &ExtentPool) -> Result<PageInOutcome, MmError> {
            assert_eq!(held_lock_count(), 0);
            self.calls.fetch_add(1, Ordering::Relaxed);
            let rem = self.total_pages.saturating_sub(file_page).clamp(1, 512) as u32;
            Ok(PageInOutcome::ZeroRun {
                file_page_start: file_page,
                page_count: rem,
                direct_private: true,
            })
        }
    }

    let host = mock_host();
    let _guard = host.shared_guard();
    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap();
    let thread = mm.quiescence().register();
    let parent = mm.create_address_space(&thread).unwrap();

    const PAGES: u64 = 1024;
    let backing = Arc::new(DirectPrivateZeroBacking {
        total_pages: PAGES,
        calls: AtomicUsize::new(0),
    });
    let fc = mm
        .create_file_content_with_backing(
            &thread,
            PAGES * PAGE_U64,
            Arc::clone(&backing) as Arc<dyn FileBacking>,
        )
        .unwrap();
    let va = mm
        .mmap_file(
            &thread,
            parent,
            0,
            PAGES * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_PRIVATE,
            fc,
            0,
        )
        .unwrap();

    // Sequential read + write across all 1024 pages should coalesce via fault_around_window
    // and never populate FileContent.
    let mut word = [0u8; 8];
    for p in 0..PAGES {
        let pva = va + p * PAGE_U64;
        mm.copy_in(parent, pva, &mut word).unwrap();
        assert_eq!(word, [0u8; 8]);
    }
    assert!(
        backing.calls.load(Ordering::Relaxed) < 20,
        "expected < 20 page_in calls for {PAGES} pages, got {}",
        backing.calls.load(Ordering::Relaxed)
    );
    assert_eq!(
        mm.file_content_info(fc).unwrap().cached_pages,
        0,
        "direct_private zero runs must not populate FileContent"
    );

    // Write parent page 10, fork child, diverge both parent and child on page 10!
    mm.copy_out(parent, va + 10 * PAGE_U64, b"parent_v1")
        .unwrap();
    let child = mm.fork_cow(&thread, parent).unwrap();

    let mut check = [0u8; 9];
    mm.copy_in(child, va + 10 * PAGE_U64, &mut check).unwrap();
    assert_eq!(&check, b"parent_v1");

    mm.copy_out(child, va + 10 * PAGE_U64, b"child_v2!")
        .unwrap();
    mm.copy_out(parent, va + 10 * PAGE_U64, b"parent_v2")
        .unwrap();

    mm.copy_in(child, va + 10 * PAGE_U64, &mut check).unwrap();
    assert_eq!(&check, b"child_v2!");
    mm.copy_in(parent, va + 10 * PAGE_U64, &mut check).unwrap();
    assert_eq!(&check, b"parent_v2");

    mm.destroy_address_space(&thread, child).unwrap();
    mm.destroy_address_space(&thread, parent).unwrap();
    mm.destroy_file_content(&thread, fc).unwrap();
    assert_eq!(pool.live_frames(), 1, "only shared trampoline frame left");
}

#[test]
fn f3_fork_cow_with_hints_eager_stack_and_bounded_prefault_on_native_dirty_tracking() {
    let host = mock_host();
    let _guard = host.shared_guard();
    let pool = Arc::new(ExtentPool::new());
    let caps = PlatformCaps {
        arch: rvisor_kernel_arch::ArchKind::Arm64,
        cpu_feature_masking: false,
        native_dirty_tracking: true,
        precise_fault_access: true,
        device_mapping: false,
        vcpu_thread_movable: true,
        fp_state: rvisor_kernel_arch::arm64::Arm64::DEFAULT_FP_LAYOUT,
    };
    let platform = MockPlatform::new_custom(host, caps, ARM64_LAYOUT);
    let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap();
    let thread = mm.quiescence().register();
    let parent = mm.create_address_space(&thread).unwrap();
    let parent_space = mm.platform_space(parent).unwrap();

    // 1. Anonymous stack (4 pages) and anonymous heap (4 pages), both backed and installed RW.
    let stack_base = mm
        .mmap_anonymous(
            &thread,
            parent,
            0,
            4 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_PRIVATE | MAP_ANONYMOUS,
        )
        .unwrap();
    let heap_base = mm
        .mmap_anonymous(
            &thread,
            parent,
            0,
            4 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_PRIVATE | MAP_ANONYMOUS,
        )
        .unwrap();
    for i in 0..4u64 {
        mm.copy_out(parent, stack_base + i * PAGE_U64, &[0xA0 + i as u8; 8])
            .unwrap();
        mm.handle_fault(parent, stack_base + i * PAGE_U64, Access::WRITE)
            .unwrap();
        mm.copy_out(parent, heap_base + i * PAGE_U64, &[0xB0 + i as u8; 8])
            .unwrap();
        mm.handle_fault(parent, heap_base + i * PAGE_U64, Access::WRITE)
            .unwrap();
    }

    // 2. File-backed RX code VMA (2 pages) and MAP_PRIVATE RW data VMA (2 pages) with resident FileContent.
    let mut fc_bytes = vec![0u8; 4 * PAGE_SIZE];
    fc_bytes[0..8].copy_from_slice(b"CODEPG0!");
    fc_bytes[PAGE_SIZE..PAGE_SIZE + 8].copy_from_slice(b"CODEPG1!");
    fc_bytes[2 * PAGE_SIZE..2 * PAGE_SIZE + 8].copy_from_slice(b"DATAPG0!");
    fc_bytes[3 * PAGE_SIZE..3 * PAGE_SIZE + 8].copy_from_slice(b"DATAPG1!");
    let fc = mm.create_file_content(&thread).unwrap();
    mm.write_file(fc, 0, &fc_bytes).unwrap();
    let code_va = mm
        .mmap_file(
            &thread,
            parent,
            0,
            2 * PAGE_U64,
            Prot::READ.union(Prot::EXEC),
            MAP_PRIVATE,
            fc,
            0,
        )
        .unwrap();
    let data_va = mm
        .mmap_file(
            &thread,
            parent,
            0,
            2 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_PRIVATE,
            fc,
            2 * PAGE_U64,
        )
        .unwrap();

    // Fork with hints pointing at code_va and top of stack (page 3: stack_base + 3*PAGE_U64).
    let sp = stack_base + 4 * PAGE_U64;
    let sp_page = stack_base + 3 * PAGE_U64;
    let child = mm
        .fork_cow_with_hints(
            &thread,
            parent,
            ForkHints {
                ip: code_va + 16,
                sp,
                prefault_child: true,
            },
        )
        .unwrap();
    assert_eq!(held_lock_count(), 0);
    let child_space = mm.platform_space(child).unwrap();

    // Parent's active stack page stayed RW (zero write-protect, zero post-fork CoW fault),
    // while other stack pages and heap pages were downgraded to RO.
    assert_eq!(
        platform.lookup_page(parent_space, sp_page).unwrap().prot,
        Prot::READ.union(Prot::WRITE)
    );
    assert_eq!(
        platform.lookup_page(parent_space, stack_base).unwrap().prot,
        Prot::READ
    );
    assert_eq!(
        platform.lookup_page(parent_space, heap_base).unwrap().prot,
        Prot::READ
    );

    // Child's active stack page is ALREADY mapped RW (eagerly duplicated) with identical content;
    // child's other stack & heap pages are ALREADY mapped RO;
    // child's resident file-backed RX code and MAP_PRIVATE RW data are ALREADY mapped RX / RO!
    assert_eq!(
        platform.lookup_page(child_space, sp_page).unwrap().prot,
        Prot::READ.union(Prot::WRITE)
    );
    assert_eq!(
        platform.lookup_page(child_space, stack_base).unwrap().prot,
        Prot::READ
    );
    assert_eq!(
        platform.lookup_page(child_space, heap_base).unwrap().prot,
        Prot::READ
    );
    assert_eq!(
        platform.lookup_page(child_space, code_va).unwrap().prot,
        Prot::READ.union(Prot::EXEC)
    );
    assert_eq!(
        platform.lookup_page(child_space, data_va).unwrap().prot,
        Prot::READ,
        "MAP_PRIVATE writable file VMA must be prefaulted RO to preserve CoW"
    );

    // Run a child vCPU that reads code, reads data, reads heap, and writes sp_page with ZERO faults!
    let vcpu = platform.new_vcpu(&vcpu_cfg(1)).unwrap();
    let mut regs = Regs::default();
    platform.push_op(
        vcpu,
        GuestOp::ExecFetch {
            addr: code_va,
            len: 8,
        },
    );
    platform.push_op(vcpu, GuestOp::ReadU64(data_va));
    platform.push_op(vcpu, GuestOp::ReadU64(heap_base));
    platform.push_op(vcpu, GuestOp::WriteU64(sp_page, 0xCAFE_BABE_1234_5678));
    let faults = run_vcpu_resolving_faults(&mm, &platform, child, vcpu, &mut regs)
        .unwrap()
        .len();
    assert_eq!(
        faults, 0,
        "prefaulted child code/data/heap read + eager stack write must incur zero faults"
    );

    // Verify CoW isolation on eager stack page: parent still sees original bytes, child sees new bytes.
    let mut parent_sp_bytes = [0u8; 8];
    let mut child_sp_bytes = [0u8; 8];
    mm.copy_in(parent, sp_page, &mut parent_sp_bytes).unwrap();
    mm.copy_in(child, sp_page, &mut child_sp_bytes).unwrap();
    assert_eq!(parent_sp_bytes, [0xA3u8; 8]);
    assert_eq!(child_sp_bytes, 0xCAFE_BABE_1234_5678u64.to_le_bytes());

    // Verify CoW isolation on prefaulted MAP_PRIVATE writable file VMA: child write triggers 1 CoW fault
    // and does NOT modify parent or FileContent.
    platform.push_op(vcpu, GuestOp::WriteU64(data_va, 0xDEAD_BEEF_0000_0001));
    let data_faults = run_vcpu_resolving_faults(&mm, &platform, child, vcpu, &mut regs)
        .unwrap()
        .len();
    assert_eq!(data_faults, 1);
    let mut parent_data = [0u8; 8];
    let mut child_data = [0u8; 8];
    mm.copy_in(parent, data_va, &mut parent_data).unwrap();
    mm.copy_in(child, data_va, &mut child_data).unwrap();
    assert_eq!(&parent_data, b"DATAPG0!");
    assert_eq!(child_data, 0xDEAD_BEEF_0000_0001u64.to_le_bytes());

    platform.destroy_vcpu(vcpu).unwrap();
    mm.destroy_address_space(&thread, child).unwrap();
    mm.destroy_address_space(&thread, parent).unwrap();
    mm.destroy_file_content(&thread, fc).unwrap();
    assert_eq!(held_lock_count(), 0);
    assert_eq!(pool.live_frames(), 1, "only shared trampoline frame left");
}

#[test]
fn f3_fork_cow_with_hints_respects_stub_backend_and_large_process_cap() {
    let host = mock_host();
    let _guard = host.shared_guard();

    // Case A: Stub backend (`native_dirty_tracking == false`) performs zero eager prefaulting.
    {
        let pool = Arc::new(ExtentPool::new());
        let platform = MockPlatform::new_arm64_ptrace(host);
        let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap();
        let thread = mm.quiescence().register();
        let parent = mm.create_address_space(&thread).unwrap();
        let parent_space = mm.platform_space(parent).unwrap();

        let stack_base = mm
            .mmap_anonymous(
                &thread,
                parent,
                0,
                2 * PAGE_U64,
                Prot::READ.union(Prot::WRITE),
                MAP_PRIVATE | MAP_ANONYMOUS,
            )
            .unwrap();
        mm.copy_out(parent, stack_base + PAGE_U64, b"STACKPG1")
            .unwrap();
        mm.handle_fault(parent, stack_base + PAGE_U64, Access::WRITE)
            .unwrap();

        let child = mm
            .fork_cow_with_hints(
                &thread,
                parent,
                ForkHints {
                    ip: 0,
                    sp: stack_base + 2 * PAGE_U64,
                    prefault_child: true,
                },
            )
            .unwrap();
        let child_space = mm.platform_space(child).unwrap();
        assert_eq!(
            platform
                .lookup_page(parent_space, stack_base + PAGE_U64)
                .unwrap()
                .prot,
            Prot::READ,
            "stub backend must keep normal CoW downgrade on parent stack"
        );
        assert!(
            platform
                .lookup_page(child_space, stack_base + PAGE_U64)
                .is_none(),
            "stub backend must not eagerly map child pages on fork"
        );

        mm.destroy_address_space(&thread, child).unwrap();
        mm.destroy_address_space(&thread, parent).unwrap();
        assert_eq!(held_lock_count(), 0);
        assert_eq!(pool.live_frames(), 1);
    }

    // Case B: Large process (> 512 anonymous pages) on `native_dirty_tracking == true`
    // caps child anon prefaulting to ONLY the active stack page.
    {
        let pool = Arc::new(ExtentPool::new());
        let caps = PlatformCaps {
            arch: rvisor_kernel_arch::ArchKind::Arm64,
            cpu_feature_masking: false,
            native_dirty_tracking: true,
            precise_fault_access: true,
            device_mapping: false,
            vcpu_thread_movable: true,
            fp_state: rvisor_kernel_arch::arm64::Arm64::DEFAULT_FP_LAYOUT,
        };
        let platform = MockPlatform::new_custom(host, caps, ARM64_LAYOUT);
        let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap();
        let thread = mm.quiescence().register();
        let parent = mm.create_address_space(&thread).unwrap();

        let big_pages = 600u64;
        let big_va = mm
            .mmap_anonymous(
                &thread,
                parent,
                0,
                big_pages * PAGE_U64,
                Prot::READ.union(Prot::WRITE),
                MAP_PRIVATE | MAP_ANONYMOUS,
            )
            .unwrap();
        for p in 0..big_pages {
            mm.copy_out(parent, big_va + p * PAGE_U64, &[1u8; 8])
                .unwrap();
        }
        let stack_va = mm
            .mmap_anonymous(
                &thread,
                parent,
                0,
                2 * PAGE_U64,
                Prot::READ.union(Prot::WRITE),
                MAP_PRIVATE | MAP_ANONYMOUS,
            )
            .unwrap();
        let sp_page = stack_va + PAGE_U64;
        mm.copy_out(parent, sp_page, b"BIGSTACK").unwrap();
        mm.handle_fault(parent, sp_page, Access::WRITE).unwrap();

        let child = mm
            .fork_cow_with_hints(
                &thread,
                parent,
                ForkHints {
                    ip: 0,
                    sp: stack_va + 2 * PAGE_U64,
                    prefault_child: true,
                },
            )
            .unwrap();
        let child_space = mm.platform_space(child).unwrap();
        assert_eq!(
            platform.lookup_page(child_space, sp_page).unwrap().prot,
            Prot::READ.union(Prot::WRITE),
            "large process must still prefault active stack page RW"
        );
        assert!(
            platform.lookup_page(child_space, big_va).is_none(),
            "large process (>512 anon pages) must NOT eagerly map bulk anon pages"
        );
        // Trampoline (1 page) + sp_page (1 page) = 2 mapped pages total.
        assert_eq!(platform.mapped_page_count(child_space), 2);

        mm.destroy_address_space(&thread, child).unwrap();
        mm.destroy_address_space(&thread, parent).unwrap();
        assert_eq!(held_lock_count(), 0);
        assert_eq!(pool.live_frames(), 1);
    }
}
