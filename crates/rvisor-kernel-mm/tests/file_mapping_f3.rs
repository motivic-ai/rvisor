#![forbid(unsafe_code)]

//! Comprehensive tests for Package F3 (`FileContent`, extent-backed page cache,
//! reverse map, `MAP_SHARED` & `MAP_PRIVATE` file `mmap`, `SIGBUS`, Hazard A:F6,
//! imprecise `ptrace` faults, lazy `FileBacking`, `fork_cow`, and multi-threaded
//! lock-order stress).

mod common;

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::mm::{
    MAP_ANONYMOUS, MAP_FIXED, MAP_FIXED_NOREPLACE, MAP_PRIVATE, MAP_SHARED, PROT_READ, PROT_WRITE,
};
use rvisor_kernel_abi::signal::{BUS_ADRERR, SEGV_ACCERR, SIGBUS};
use rvisor_kernel_arch::Regs;
use rvisor_kernel_arch::arm64::ARM64_LAYOUT;
use rvisor_kernel_core::kind::FileContent;
use rvisor_kernel_core::{Access, Exit, Platform, Prot, VcpuConfig, VcpuId};
use rvisor_kernel_frames::{ExtentPool, PAGE_SIZE};
use rvisor_kernel_mm::{
    FaultError, FaultResolution, FileBacking, FileExtentInit, MappingKind, MmError, MmManager,
    PageInExtent,
};
use rvisor_kernel_table::{Handle, held_lock_count};

use common::{GuestOp, MockPlatform, mock_host};

const PAGE_U64: u64 = PAGE_SIZE as u64;

fn vcpu_cfg(id: u32) -> VcpuConfig {
    VcpuConfig {
        id: VcpuId(id),
        cpu_feature_mask: [0; 4],
    }
}

/// Helper: run a `MockVcpu` program to completion, resolving any page faults via `mm.handle_fault`
/// and returning all `FaultResolution`s (or the first `FaultError`).
fn run_vcpu_resolving_faults(
    mm: &MmManager<MockPlatform>,
    platform: &MockPlatform,
    as_h: Handle<rvisor_kernel_core::kind::AddressSpace>,
    vcpu: &mut common::MockVcpu,
    regs: &mut Regs,
) -> Result<Vec<FaultResolution>, FaultError> {
    let pspace = mm.platform_space(as_h).expect("platform_space");
    let mut resolutions = Vec::new();
    loop {
        match platform.run(vcpu, &pspace, regs).expect("platform.run") {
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
    fn page_in(&self, file_page: u64, pool: &ExtentPool) -> Result<Option<PageInExtent>, MmError> {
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
            return Ok(None);
        }

        let start_byte = (file_page as usize).saturating_mul(PAGE_SIZE);
        if start_byte >= self.data.len() {
            return Ok(None);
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

        Ok(Some(PageInExtent {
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
    let mut vcpu_a = platform.new_vcpu(&vcpu_cfg(1)).unwrap();
    let mut regs_a = Regs::default();
    vcpu_a.push_op(GuestOp::WriteU64(
        va_a + PAGE_U64 + 16,
        0xDEAD_BEEF_CAFE_BABE,
    ));
    run_vcpu_resolving_faults(&mm, &platform, as_a, &mut vcpu_a, &mut regs_a).unwrap();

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
        pspace_b.lookup_page(va_b + PAGE_U64).unwrap().prot,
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
            pspace_b.lookup_page(va_b + p * PAGE_U64).unwrap().prot,
            Prot::READ
        );
    }

    // Phase 2: Guest A writes to page 1 (via ptrace Access::UNKNOWN fault!) -> triggers copy-up!
    let mut vcpu_a = platform.new_vcpu(&vcpu_cfg(10)).unwrap();
    let mut regs_a = Regs::default();
    let new_val_p1 = 0xBBBB_1111_2222_3333u64;
    vcpu_a.push_op(GuestOp::WriteU64(va_a + PAGE_U64, new_val_p1));
    let res = run_vcpu_resolving_faults(&mm, &platform, as_a, &mut vcpu_a, &mut regs_a).unwrap();
    assert_eq!(res.len(), 1);
    assert!(
        res[0].cow_broken(),
        "MAP_SHARED write after write-protect must copy-up"
    );

    // CRITICAL Hazard A:F6 check:
    // 1. B's stale hardware PTE AND A's self-alias PTE for page 1 MUST ALREADY be unmapped synchronously!
    assert_eq!(
        pspace_b.lookup_page(va_b + PAGE_U64),
        None,
        "B's stale page-1 PTE MUST be synchronously unmapped before writer continues!"
    );
    assert_eq!(
        pspace_a.lookup_page(va_a_alias + PAGE_U64),
        None,
        "A's self-alias stale page-1 PTE MUST be synchronously unmapped!"
    );
    // 2. Untouched pages (0, 2, 3) in B were NOT invalidated and remain on original extent!
    assert!(pspace_b.lookup_page(va_b).is_some());
    assert!(pspace_b.lookup_page(va_b + 2 * PAGE_U64).is_some());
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
    let mut vcpu_b = platform.new_vcpu(&vcpu_cfg(11)).unwrap();
    let mut regs_b = Regs::default();
    vcpu_b.push_op(GuestOp::ReadU64(va_b + PAGE_U64));
    run_vcpu_resolving_faults(&mm, &platform, as_b, &mut vcpu_b, &mut regs_b).unwrap();
    assert_eq!(
        regs_b.general.pt.x[0], new_val_p1,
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
    assert_eq!(pspace_b.lookup_page(va_b + 2 * PAGE_U64), None);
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
    assert_eq!(pspace_a.lookup_page(va_a + 2 * PAGE_U64), None);
    assert_eq!(pspace_a.lookup_page(va_a + 3 * PAGE_U64), None);
    assert_eq!(pspace_b.lookup_page(va_b + 2 * PAGE_U64), None);
    assert_eq!(pspace_b.lookup_page(va_b + 3 * PAGE_U64), None);
    // Pages 0 and 1 remain intact!
    assert_eq!(
        mm.read_guest_u64(as_b, va_b + PAGE_U64).unwrap(),
        new_val_p1
    );

    // Guest B reads truncated page 2 -> MUST fail with FaultError::SigBus (BUS_ADRERR)!
    vcpu_b.push_op(GuestOp::ReadU64(va_b + 2 * PAGE_U64 + 32));
    let bus_err = run_vcpu_resolving_faults(&mm, &platform, as_b, &mut vcpu_b, &mut regs_b)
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
    let mut vcpu_peer = platform.new_vcpu(&vcpu_cfg(20)).unwrap();
    let mut regs_peer = Regs::default();
    vcpu_peer.push_op(GuestOp::ReadU64(va_peer));
    let peer_res =
        run_vcpu_resolving_faults(&mm, &platform, as_peer, &mut vcpu_peer, &mut regs_peer).unwrap();
    assert_eq!(peer_res.len(), 1);
    assert_eq!(peer_res[0].installed_prot(), Prot::READ);
    assert!(!peer_res[0].cow_broken());
    assert_eq!(regs_peer.general.pt.x[0], 0xAAAA_1111);

    // 1. MAP_SHARED on cow_on_write extent: ReadU64 -> 1st UNKNOWN maps RO (NO copy-up!),
    //    then WriteU64 -> 2nd UNKNOWN triggers copy-up + invalidates peer!
    let mut vcpu = platform.new_vcpu(&vcpu_cfg(21)).unwrap();
    let mut regs = Regs::default();
    vcpu.push_op(GuestOp::ReadU64(va_shared));
    let r1 = run_vcpu_resolving_faults(&mm, &platform, as_h, &mut vcpu, &mut regs).unwrap();
    assert_eq!(r1.len(), 1);
    assert_eq!(r1[0].installed_prot(), Prot::READ);
    assert!(!r1[0].cow_broken());
    assert_eq!(regs.general.pt.x[0], 0xAAAA_1111);

    vcpu.push_op(GuestOp::WriteU64(va_shared, 0xCCCC_3333));
    let r2 = run_vcpu_resolving_faults(&mm, &platform, as_h, &mut vcpu, &mut regs).unwrap();
    assert_eq!(r2.len(), 1);
    assert!(r2[0].cow_broken());
    assert_eq!(r2[0].installed_prot(), Prot::READ.union(Prot::WRITE));
    // Base extent untouched; peer sees new value!
    assert_eq!(pool.read_u64(base_slice.extent, 0).unwrap(), 0xAAAA_1111);
    assert_eq!(mm.read_guest_u64(as_peer, va_peer).unwrap(), 0xCCCC_3333);

    // 2. MAP_PRIVATE: ReadU64 -> 1st UNKNOWN maps RO (no CoW), WriteU64 -> 2nd UNKNOWN breaks CoW!
    vcpu.push_op(GuestOp::ReadU64(va_priv + PAGE_U64));
    let p1 = run_vcpu_resolving_faults(&mm, &platform, as_h, &mut vcpu, &mut regs).unwrap();
    assert_eq!(p1.len(), 1);
    assert_eq!(p1[0].installed_prot(), Prot::READ);
    assert!(!p1[0].cow_broken());
    assert_eq!(regs.general.pt.x[0], 0xBBBB_2222);

    vcpu.push_op(GuestOp::WriteU64(va_priv + PAGE_U64, 0xDDDD_4444));
    let p2 = run_vcpu_resolving_faults(&mm, &platform, as_h, &mut vcpu, &mut regs).unwrap();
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
    vcpu.push_op(GuestOp::ReadU64(va_ro));
    run_vcpu_resolving_faults(&mm, &platform, as_h, &mut vcpu, &mut regs).unwrap();
    vcpu.push_op(GuestOp::WriteU64(va_ro, 1));
    let err = run_vcpu_resolving_faults(&mm, &platform, as_h, &mut vcpu, &mut regs).unwrap_err();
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
