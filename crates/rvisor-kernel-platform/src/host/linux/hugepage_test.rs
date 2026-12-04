use std::io::Write;

use rvisor_kernel_core::{Host, HostError, RegionId};

use super::super::{GUEST_PAGE_SIZE, LinuxHost};
use super::{TWO_MIB, aligned_2m_subrange};
use crate::host::RegionKind;

#[test]
fn aligned_2m_subrange_handles_boundaries_and_memfd_file_offset() {
    // Exact 2 MiB-aligned PrivateAnon region.
    assert_eq!(
        aligned_2m_subrange(TWO_MIB * 4, 0, TWO_MIB * 2, 0, RegionKind::PrivateAnon),
        Some((TWO_MIB * 4, TWO_MIB * 2))
    );
    // Unaligned PrivateAnon clips to interior 2 MiB window.
    assert_eq!(
        aligned_2m_subrange(
            TWO_MIB * 4 + 4096,
            0,
            TWO_MIB * 3,
            0,
            RegionKind::PrivateAnon
        ),
        Some((TWO_MIB * 5, TWO_MIB * 2))
    );
    // Smaller than 2 MiB returns None.
    assert_eq!(
        aligned_2m_subrange(TWO_MIB * 4, 0, TWO_MIB - 4096, 0, RegionKind::PrivateAnon),
        None
    );
    // SharedMemfd with matching 2 MiB alignment succeeds.
    assert_eq!(
        aligned_2m_subrange(
            TWO_MIB * 4,
            0,
            TWO_MIB,
            TWO_MIB as u64,
            RegionKind::SharedMemfd
        ),
        Some((TWO_MIB * 4, TWO_MIB))
    );
    // SharedMemfd with mismatched VA vs file offset returns None.
    assert_eq!(
        aligned_2m_subrange(
            TWO_MIB * 4 + 4096,
            0,
            TWO_MIB * 2,
            0,
            RegionKind::SharedMemfd
        ),
        None
    );
}

#[test]
fn alloc_backing_and_alloc_region_2m_aligned_after_small_guard() {
    let host = LinuxHost::new();
    if host.page_size() != GUEST_PAGE_SIZE {
        return;
    }

    let guard = host.alloc_backing(GUEST_PAGE_SIZE).expect("guard backing");
    let slab = host.alloc_backing(TWO_MIB * 2).expect("4 MiB backing");
    assert_eq!(
        slab.base % TWO_MIB,
        0,
        "4 MiB SharedMemfd slab should be 2 MiB-aligned even after a 4 KiB guard"
    );
    host.release_region(slab.id).expect("release slab");
    host.release_region(guard.id).expect("release guard");

    let anon_guard = host.alloc_region(GUEST_PAGE_SIZE).expect("guard anon");
    let anon_slab = host.alloc_region(TWO_MIB * 2).expect("4 MiB anon");
    assert_eq!(
        anon_slab.base % TWO_MIB,
        0,
        "4 MiB PrivateAnon slab should be 2 MiB-aligned even after a 4 KiB guard"
    );
    host.release_region(anon_slab.id)
        .expect("release anon_slab");
    host.release_region(anon_guard.id)
        .expect("release anon_guard");
}

#[test]
fn hugepage_validation_errors_and_private_file_rejection() {
    let host = LinuxHost::new();

    assert_eq!(
        host.advise_hugepage(RegionId(999_999), 0, TWO_MIB),
        Err(HostError::NotFound)
    );
    assert_eq!(
        host.collapse_hugepage(RegionId(999_999), 0, TWO_MIB),
        Err(HostError::NotFound)
    );

    let reg = host.alloc_backing(TWO_MIB).expect("alloc_backing");
    assert_eq!(
        host.advise_hugepage(reg.id, 1, TWO_MIB - 1),
        Err(HostError::InvalidArgument)
    );
    assert_eq!(
        host.advise_hugepage(reg.id, TWO_MIB, GUEST_PAGE_SIZE),
        Err(HostError::InvalidArgument)
    );
    assert_eq!(host.advise_hugepage(reg.id, 0, 0), Ok(false));
    assert_eq!(host.collapse_hugepage(reg.id, 0, 0), Ok(false));
    assert_eq!(host.advise_hugepage(reg.id, 0, GUEST_PAGE_SIZE), Ok(false));
    assert_eq!(
        host.collapse_hugepage(reg.id, 0, GUEST_PAGE_SIZE),
        Ok(false)
    );
    host.release_region(reg.id).expect("release");

    // PrivateFile CoW mappings must be rejected with Unsupported.
    let mut tmp = tempfile::NamedTempFile::new().expect("tempfile");
    tmp.as_file().set_len(TWO_MIB as u64).expect("set_len");
    tmp.write_all(&[0x3C; GUEST_PAGE_SIZE]).expect("write");
    tmp.flush().expect("flush");
    let src = host
        .register_readonly_path(tmp.path())
        .expect("register_readonly_path");
    let priv_reg = host
        .map_readonly_private(src, 0, TWO_MIB)
        .expect("map_readonly_private");
    assert_eq!(
        host.advise_hugepage(priv_reg.id, 0, TWO_MIB),
        Err(HostError::Unsupported)
    );
    assert_eq!(
        host.collapse_hugepage(priv_reg.id, 0, TWO_MIB),
        Err(HostError::Unsupported)
    );
    host.release_region(priv_reg.id).expect("release priv");
    host.unregister_source(src).expect("unregister");
}

#[test]
fn collapse_hugepage_preserves_exact_4k_dirty_and_discard_granularity() {
    let host = LinuxHost::new();
    if host.page_size() != GUEST_PAGE_SIZE {
        return;
    }

    let pages = TWO_MIB / GUEST_PAGE_SIZE; // 512 pages
    let mut bm = vec![0u64; pages.div_ceil(64)];

    // 1. SharedMemfd: populate, collapse, verify dirty_pages == 512, punch 1 page -> 511.
    let memfd_reg = host.alloc_backing(TWO_MIB).expect("alloc_backing");
    for p in 0..pages {
        // SAFETY: `p * GUEST_PAGE_SIZE < TWO_MIB`.
        unsafe { ((memfd_reg.base + p * GUEST_PAGE_SIZE) as *mut u8).write_volatile(0x55) };
    }
    let _collapsed = host
        .collapse_hugepage(memfd_reg.id, 0, TWO_MIB)
        .expect("collapse_hugepage memfd");
    assert_eq!(
        host.dirty_pages(memfd_reg.id, 0, pages, &mut bm)
            .expect("dirty full"),
        pages
    );
    host.discard_pages(memfd_reg.id, 17, 1)
        .expect("discard 1 page inside collapsed memfd");
    assert_eq!(
        host.dirty_pages(memfd_reg.id, 0, pages, &mut bm)
            .expect("dirty after 1-page punch"),
        pages - 1
    );
    assert_eq!((bm[0] >> 17) & 1, 0, "punched page bit 17 must be clear");
    host.release_region(memfd_reg.id).expect("release memfd");

    // 2. PrivateAnon: advise_hugepage, populate, verify dirty_pages == 512, discard 1 page -> 511.
    let anon_reg = host.alloc_region(TWO_MIB).expect("alloc_region");
    let _advised = host
        .advise_hugepage(anon_reg.id, 0, TWO_MIB)
        .expect("advise_hugepage anon");
    for p in 0..pages {
        // SAFETY: `p * GUEST_PAGE_SIZE < TWO_MIB`.
        unsafe { ((anon_reg.base + p * GUEST_PAGE_SIZE) as *mut u8).write_volatile(0x66) };
    }
    assert_eq!(
        host.dirty_pages(anon_reg.id, 0, pages, &mut bm)
            .expect("dirty anon"),
        pages
    );
    host.discard_pages(anon_reg.id, 29, 1)
        .expect("discard 1 page inside THP anon");
    assert_eq!(
        host.dirty_pages(anon_reg.id, 0, pages, &mut bm)
            .expect("dirty anon after 1-page discard"),
        pages - 1
    );
    assert_eq!((bm[0] >> 29) & 1, 0, "discarded page bit 29 must be clear");
    host.release_region(anon_reg.id).expect("release anon");
}

#[test]
fn sparse_default_alloc_region_and_backing_stay_4k_granular() {
    let host = LinuxHost::new();
    if host.page_size() != GUEST_PAGE_SIZE {
        return;
    }

    let len = TWO_MIB * 2;
    let pages = len / GUEST_PAGE_SIZE;
    let mut bm = vec![0u64; pages.div_ceil(64)];

    for reg in [
        host.alloc_region(len).expect("alloc_region"),
        host.alloc_backing(len).expect("alloc_backing"),
    ] {
        // Touch 2 single pages separated by 2 MiB; default policy must NOT inflate to 1024 pages.
        // SAFETY: Both offsets lie strictly within `len`.
        unsafe {
            (reg.base as *mut u8).write_volatile(0x11);
            ((reg.base + TWO_MIB) as *mut u8).write_volatile(0x22);
        }
        let dirty = host
            .dirty_pages(reg.id, 0, pages, &mut bm)
            .expect("dirty_pages sparse");
        assert_eq!(
            dirty, 2,
            "default sparse allocation must stay 4 KiB-granular without opt-in"
        );
        host.release_region(reg.id).expect("release");
    }
}
