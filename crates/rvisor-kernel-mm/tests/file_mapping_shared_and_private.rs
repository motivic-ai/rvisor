#![forbid(unsafe_code)]

//! Package F3 `MAP_SHARED` coherency, `MAP_PRIVATE` CoW isolation, Hazard A:F6 write-protect
//! copy-up, imprecise `ptrace` faults, extent-level copy-up, and `PROT_WRITE`-only file mappings.

mod common;
mod file_mapping_common;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::mm::{MAP_PRIVATE, MAP_SHARED};
use rvisor_kernel_abi::signal::{BUS_ADRERR, SEGV_ACCERR, SIGBUS};
use rvisor_kernel_arch::{ActiveArch, Arch, Regs};
use rvisor_kernel_core::{Access, Platform, Prot};
use rvisor_kernel_frames::{ExtentPool, PAGE_SIZE};
use rvisor_kernel_mm::{FaultError, FaultResolution, FileExtentInit, MmError, MmManager};
use std::sync::Arc;

use common::{GuestOp, MockPlatform, mock_host};
use file_mapping_common::{PAGE_U64, run_vcpu_resolving_faults, vcpu_cfg};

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
