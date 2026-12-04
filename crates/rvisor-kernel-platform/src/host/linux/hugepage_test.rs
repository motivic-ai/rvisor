use std::sync::Arc;

use rvisor_kernel_core::{Host, HostError, RegionId};

use super::super::super::{BackingRegistry, RegionKind};
use super::super::{GUEST_PAGE_SIZE, LinuxHost};
use super::{HUGE_PAGE_SIZE, HugepageAdvice};
use crate::sys;

fn read_vma_flags(addr: usize) -> Option<String> {
    let smaps = std::fs::read_to_string("/proc/self/smaps").ok()?;
    let mut inside = false;
    for line in smaps.lines() {
        if let Some(rest) = line.strip_prefix("VmFlags:") {
            if inside {
                return Some(rest.trim().to_string());
            }
        } else if let Some((start, end)) = line
            .split_whitespace()
            .next()
            .and_then(|range| range.split_once('-'))
            && let (Ok(start), Ok(end)) = (
                usize::from_str_radix(start, 16),
                usize::from_str_radix(end, 16),
            )
        {
            inside = (start..end).contains(&addr);
        }
    }
    None
}

#[test]
fn alloc_dense_region_alignment_rw_dirty_discard_release() {
    let host = LinuxHost::with_registry(Arc::new(BackingRegistry::new()));
    let len = 2 * HUGE_PAGE_SIZE;
    let region = host
        .alloc_dense_region(len)
        .expect("alloc_dense_region 4 MiB");

    assert_eq!(region.len, len);
    assert_eq!(
        region.base % HUGE_PAGE_SIZE,
        0,
        "dense region base must be 2 MiB-aligned"
    );
    assert!(
        host.registry().get(region.id).is_none(),
        "PrivateAnon dense region must not be registered in BackingRegistry"
    );

    let total_pages = len / GUEST_PAGE_SIZE;
    let mut bitmap = vec![0u64; total_pages.div_ceil(64)];

    // Untouched dense region reports zero dirty pages.
    let clean = host
        .dirty_pages(region.id, 0, total_pages, &mut bitmap)
        .expect("dirty_pages clean");
    assert_eq!(clean, 0);

    // Fill the entire 4 MiB region and verify readback + exact dirty count.
    for p in 0..total_pages {
        // SAFETY: `p * GUEST_PAGE_SIZE < region.len`.
        unsafe {
            core::ptr::write_volatile(
                (region.base + p * GUEST_PAGE_SIZE) as *mut u8,
                (p & 0xff) as u8,
            );
        }
    }
    for p in 0..total_pages {
        // SAFETY: `p * GUEST_PAGE_SIZE < region.len`.
        let b =
            unsafe { core::ptr::read_volatile((region.base + p * GUEST_PAGE_SIZE) as *const u8) };
        assert_eq!(b, (p & 0xff) as u8, "byte mismatch at page {p}");
    }

    let dirty = host
        .dirty_pages(region.id, 0, total_pages, &mut bitmap)
        .expect("dirty_pages dense");
    assert_eq!(dirty, total_pages);

    // Discard the first 2 MiB and verify dirty_pages sees only the second 2 MiB.
    let half_pages = HUGE_PAGE_SIZE / GUEST_PAGE_SIZE;
    host.discard_pages(region.id, 0, half_pages)
        .expect("discard_pages first 2 MiB");

    let dirty_after = host
        .dirty_pages(region.id, 0, total_pages, &mut bitmap)
        .expect("dirty_pages after discard");
    assert_eq!(dirty_after, half_pages);
    for p in 0..half_pages {
        assert_eq!(
            (bitmap[p / 64] >> (p % 64)) & 1,
            0,
            "discarded page {p} should be clean"
        );
    }
    for p in half_pages..total_pages {
        assert_eq!(
            (bitmap[p / 64] >> (p % 64)) & 1,
            1,
            "retained page {p} should be dirty"
        );
    }

    host.release_region(region.id).expect("release_region");
}

#[test]
fn alloc_dense_backing_alignment_registry_rw_dirty_discard_release() {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let len = 2 * HUGE_PAGE_SIZE;
    let region = host
        .alloc_dense_backing(len)
        .expect("alloc_dense_backing 4 MiB");

    assert_eq!(region.len, len);
    assert_eq!(
        region.base % HUGE_PAGE_SIZE,
        0,
        "dense backing base must be 2 MiB-aligned"
    );

    let entry = registry
        .get(region.id)
        .expect("dense backing registered in BackingRegistry");
    assert_eq!(entry.kind, RegionKind::SharedMemfd);
    assert_eq!(entry.base, region.base);
    assert_eq!(entry.len, len);
    assert_eq!(entry.fd_offset, 0);
    assert!(entry.fd >= 0);

    let total_pages = len / GUEST_PAGE_SIZE;
    let mut bitmap = vec![0u64; total_pages.div_ceil(64)];

    let clean = host
        .dirty_pages(region.id, 0, total_pages, &mut bitmap)
        .expect("dirty_pages clean");
    assert_eq!(clean, 0);

    // Fill the entire 4 MiB backing.
    for p in 0..total_pages {
        // SAFETY: `p * GUEST_PAGE_SIZE < region.len`.
        unsafe {
            core::ptr::write_volatile(
                (region.base + p * GUEST_PAGE_SIZE) as *mut u8,
                (p.wrapping_mul(3) & 0xff) as u8,
            );
        }
    }
    for p in 0..total_pages {
        // SAFETY: `p * GUEST_PAGE_SIZE < region.len`.
        let b =
            unsafe { core::ptr::read_volatile((region.base + p * GUEST_PAGE_SIZE) as *const u8) };
        assert_eq!(b, (p.wrapping_mul(3) & 0xff) as u8);
    }

    let dirty = host
        .dirty_pages(region.id, 0, total_pages, &mut bitmap)
        .expect("dirty_pages dense backing");
    assert_eq!(dirty, total_pages);

    // Discard the second 2 MiB and verify dirty_pages reflects the hole punch.
    let half_pages = HUGE_PAGE_SIZE / GUEST_PAGE_SIZE;
    host.discard_pages(region.id, half_pages, half_pages)
        .expect("discard_pages second 2 MiB");

    let dirty_after = host
        .dirty_pages(region.id, 0, total_pages, &mut bitmap)
        .expect("dirty_pages after discard");
    assert_eq!(dirty_after, half_pages);
    for p in 0..half_pages {
        assert_eq!((bitmap[p / 64] >> (p % 64)) & 1, 1);
    }
    for p in half_pages..total_pages {
        assert_eq!((bitmap[p / 64] >> (p % 64)) & 1, 0);
    }

    host.release_region(region.id).expect("release_region");
    assert!(registry.get(region.id).is_none());
}

#[test]
fn alloc_dense_rejects_zero_and_small_region_keeps_nohugepage() {
    let host = LinuxHost::with_registry(Arc::new(BackingRegistry::new()));
    assert_eq!(host.alloc_dense_region(0), Err(HostError::InvalidArgument));
    assert_eq!(host.alloc_dense_backing(0), Err(HostError::InvalidArgument));

    let ps = sys::host_page_size();
    let small = host
        .alloc_dense_region(4 * ps)
        .expect("small alloc_dense_region");
    assert_eq!(small.len, 4 * ps);
    if std::path::Path::new("/sys/kernel/mm/transparent_hugepage/enabled").exists()
        && let Some(flags) = read_vma_flags(small.base)
    {
        assert!(
            flags.split_whitespace().any(|f| f == "nh"),
            "sub-2MiB dense region should keep MADV_NOHUGEPAGE, VmFlags: {flags}"
        );
    }
    host.release_region(small.id).expect("release small");

    let small_backing = host
        .alloc_dense_backing(4 * ps)
        .expect("small alloc_dense_backing");
    assert_eq!(small_backing.len, 4 * ps);
    host.release_region(small_backing.id)
        .expect("release small backing");
}

#[test]
fn advise_and_collapse_hugepages_bounds_alignment_and_execution() {
    let host = LinuxHost::with_registry(Arc::new(BackingRegistry::new()));
    let ps = sys::host_page_size();

    // Unknown region returns NotFound.
    assert_eq!(
        host.advise_hugepage(RegionId(u64::MAX), 0, HUGE_PAGE_SIZE),
        Err(HostError::NotFound)
    );
    assert_eq!(
        host.collapse_hugepages(RegionId(u64::MAX), 0, HUGE_PAGE_SIZE),
        Err(HostError::NotFound)
    );

    let region = host
        .alloc_dense_region(2 * HUGE_PAGE_SIZE)
        .expect("alloc_dense_region");

    // Out-of-bounds and overflow return InvalidArgument.
    assert_eq!(
        host.advise_hugepage(region.id, HUGE_PAGE_SIZE, 2 * HUGE_PAGE_SIZE),
        Err(HostError::InvalidArgument)
    );
    assert_eq!(
        host.collapse_hugepages(region.id, usize::MAX, HUGE_PAGE_SIZE),
        Err(HostError::InvalidArgument)
    );

    // Zero length or unaligned offset/len return Unaligned.
    assert_eq!(
        host.advise_hugepage(region.id, 0, 0),
        Ok(HugepageAdvice::Unaligned)
    );
    assert_eq!(
        host.collapse_hugepages(region.id, 0, 0),
        Ok(HugepageAdvice::Unaligned)
    );
    assert_eq!(
        host.advise_hugepage(region.id, ps, HUGE_PAGE_SIZE),
        Ok(HugepageAdvice::Unaligned)
    );
    assert_eq!(
        host.collapse_hugepages(region.id, 0, HUGE_PAGE_SIZE + ps),
        Ok(HugepageAdvice::Unaligned)
    );

    // Aligned advise_hugepage succeeds (or returns Unsupported on kernels without THP).
    let advised = host
        .advise_hugepage(region.id, 0, 2 * HUGE_PAGE_SIZE)
        .expect("advise_hugepage");
    assert!(
        matches!(
            advised,
            HugepageAdvice::Advised | HugepageAdvice::Unsupported
        ),
        "unexpected advise result: {advised:?}"
    );

    // Touch pages before attempting MADV_COLLAPSE.
    for off in (0..region.len).step_by(ps) {
        // SAFETY: `off < region.len`.
        unsafe {
            core::ptr::write_volatile((region.base + off) as *mut u8, 0xA5);
        }
    }

    match host.collapse_hugepages(region.id, 0, HUGE_PAGE_SIZE) {
        Ok(HugepageAdvice::Collapsed | HugepageAdvice::Unsupported) => {}
        // `MADV_COLLAPSE` may return `EAGAIN` or `ENOMEM` under memory pressure.
        Err(HostError::OutOfMemory) => {}
        Err(HostError::Io(e)) if e == rvisor_kernel_abi::errno::Errno::EAGAIN.raw() => {}
        other => panic!("unexpected collapse_hugepages result: {other:?}"),
    }

    host.release_region(region.id).expect("release_region");
}

#[test]
fn default_alloc_region_preserves_nohugepage_and_sparse_dirty_granularity() {
    let host = LinuxHost::with_registry(Arc::new(BackingRegistry::new()));
    let ps = sys::host_page_size();
    let len = 2 * HUGE_PAGE_SIZE;
    let region = host.alloc_region(len).expect("default alloc_region");

    if std::path::Path::new("/sys/kernel/mm/transparent_hugepage/enabled").exists()
        && let Some(flags) = read_vma_flags(region.base)
    {
        assert!(
            flags.split_whitespace().any(|f| f == "nh"),
            "default alloc_region must preserve MADV_NOHUGEPAGE, VmFlags: {flags}"
        );
    }

    // Touch a single page and verify dirty_pages does NOT inflate to 2 MiB (512 pages).
    // SAFETY: `0 < region.len`.
    unsafe {
        core::ptr::write_volatile(region.base as *mut u8, 0x42);
    }
    let total_pages = len / GUEST_PAGE_SIZE;
    let mut bitmap = vec![0u64; total_pages.div_ceil(64)];
    let dirty = host
        .dirty_pages(region.id, 0, total_pages, &mut bitmap)
        .expect("dirty_pages sparse");
    assert_eq!(
        dirty,
        ps / GUEST_PAGE_SIZE,
        "sparse default alloc_region must dirty exactly one host page, not a 2 MiB THP"
    );

    host.release_region(region.id).expect("release_region");
}
