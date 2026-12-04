use super::dirty::{
    PAGEMAP_BATCH_ENTRIES, SCAN_STATE_UNKNOWN, SCAN_STATE_UNSUPPORTED, is_pagemap_entry_dirty,
    read_pagemap_exact, try_pagemap_scan,
};

use super::*;
use std::io::Write;

fn temp_dir(tag: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("rvisor-linuxhost-{tag}-"))
        .tempdir()
        .expect("create isolated temp dir")
}

#[test]
fn pagemap_scan_enotty_caches_unsupported_state() {
    // Calling `try_pagemap_scan` against a non-pagemap fd (a fresh memfd) triggers a
    // real Linux kernel `ENOTTY` error on `ioctl(fd, PAGEMAP_SCAN, ...)`, exercising
    // the exact `< 6.7` / `ENOTTY` caching transition from UNKNOWN -> UNSUPPORTED
    // and verifying `clear_bitmap_range(bitmap_out, 64)` clears only word 0.
    let raw_fd =
        sys::memfd_create(b"rvisor-enotty-probe\0", sys::MFD_CLOEXEC).expect("memfd_create");
    let fd = OwnedFd::new(raw_fd);
    let state = AtomicU8::new(SCAN_STATE_UNKNOWN);
    let mut bitmap = [u64::MAX; 2];

    let res = try_pagemap_scan(fd.as_raw_fd(), 0x1000, 64, &mut bitmap, &state);
    assert_eq!(res, Ok(None), "ENOTTY ioctl must fall back cleanly to None");
    assert_eq!(
        state.load(Ordering::Relaxed),
        SCAN_STATE_UNSUPPORTED,
        "ENOTTY must cache SCAN_STATE_UNSUPPORTED"
    );
    assert_eq!(
        bitmap,
        [0, u64::MAX],
        "ENOTTY path must clear only the queried 64-bit word and leave trailing words intact"
    );
}

#[test]
fn dirty_pages_pread64_fallback_matches_live_pagemap_scan_byte_for_byte() {
    let host_ps = sys::host_page_size();
    let gp_per_hp = host_ps / GUEST_PAGE_SIZE;
    assert!(gp_per_hp >= 1 && host_ps.is_multiple_of(GUEST_PAGE_SIZE));

    // Exceed `PAGEMAP_BATCH_ENTRIES` (1024) by 67 host pages so the batched `pread64`
    // loop executes multiple batches (batch 0: 1024 entries, batch 1: 67 entries) and
    // crosses both 64-bit word boundaries and the 1024-entry batch boundary.
    let n_host_pages = PAGEMAP_BATCH_ENTRIES + 67;
    let n_guest_pages = n_host_pages * gp_per_hp;
    let len = n_host_pages * host_ps;

    let registry = Arc::new(BackingRegistry::new());
    let live_host = LinuxHost::with_registry(Arc::clone(&registry));
    let fallback_host =
        LinuxHost::with_registry(Arc::clone(&registry)).with_pagemap_scan_disabled();

    let expected_for_host_pages =
        |touched_hp: &[bool], start_gp: usize, count_gp: usize| -> (usize, Vec<u64>) {
            let words = count_gp.div_ceil(64);
            let mut bm = vec![0u64; words];
            // Callers initialize `bm_live`/`bm_fb` to `u64::MAX`; `dirty_pages` clears only
            // `[0..count_gp)` and leaves trailing bits `[count_gp % 64 .. 64)` untouched.
            let rem = count_gp % 64;
            if rem != 0 {
                bm[words - 1] = !((1u64 << rem) - 1);
            }
            let mut count = 0usize;
            for idx in 0..count_gp {
                let gp = start_gp + idx;
                let hp = gp / gp_per_hp;
                if touched_hp[hp] {
                    bm[idx / 64] |= 1u64 << (idx % 64);
                    count += 1;
                }
            }
            (count, bm)
        };

    // 1. SharedMemfd (`alloc_backing`) & PrivateAnon (`alloc_region`): clean, sparse,
    //    multi-batch subrange, strided, and dense parity + ground-truth assertions
    //    between live PAGEMAP_SCAN and the forced batched pread64 fallback.
    for is_shared in [true, false] {
        let reg_live = if is_shared {
            live_host.alloc_backing(len).expect("alloc_backing")
        } else {
            live_host.alloc_region(len).expect("alloc_region")
        };
        let reg_fb = if is_shared {
            fallback_host.alloc_backing(len).expect("alloc_backing fb")
        } else {
            fallback_host.alloc_region(len).expect("alloc_region fb")
        };

        let mut touched_hp = vec![false; n_host_pages];
        let touch_host_pages = |touched: &mut [bool], pages: &[usize]| {
            for &hp in pages {
                touched[hp] = true;
                // SAFETY: Both regions have `n_host_pages * host_ps` writable bytes.
                unsafe {
                    core::ptr::write_volatile((reg_live.base + hp * host_ps) as *mut u8, 0xA5);
                    core::ptr::write_volatile((reg_fb.base + hp * host_ps) as *mut u8, 0xA5);
                }
            }
        };

        let assert_parity_and_truth =
            |label: &str, touched: &[bool], start_gp: usize, count_gp: usize| {
                let (exp_count, exp_bm) = expected_for_host_pages(touched, start_gp, count_gp);
                let words = count_gp.div_ceil(64);
                let mut bm_live = vec![u64::MAX; words];
                let mut bm_fb = vec![u64::MAX; words];
                let c_live = live_host
                    .dirty_pages(reg_live.id, start_gp, count_gp, &mut bm_live)
                    .expect("live dirty_pages");
                let c_fb = fallback_host
                    .dirty_pages(reg_fb.id, start_gp, count_gp, &mut bm_fb)
                    .expect("fallback dirty_pages");
                assert_eq!(
                    c_live, exp_count,
                    "{label} (shared={is_shared}) live count != ground truth"
                );
                assert_eq!(
                    c_fb, exp_count,
                    "{label} (shared={is_shared}) fallback count != ground truth"
                );
                assert_eq!(
                    bm_live, exp_bm,
                    "{label} (shared={is_shared}) live bitmap != ground truth"
                );
                assert_eq!(
                    bm_fb, exp_bm,
                    "{label} (shared={is_shared}) fallback bitmap != ground truth"
                );
            };

        // 0% clean across all batches
        assert_parity_and_truth("clean_full", &touched_hp, 0, n_guest_pages);
        // Sparse across word boundaries AND the 1024-entry pread64 batch boundary
        touch_host_pages(
            &mut touched_hp,
            &[0, 1, 63, 64, 65, 127, 128, 1023, 1024, 1025, 1090],
        );
        assert_parity_and_truth("sparse_full", &touched_hp, 0, n_guest_pages);
        // Subrange starting mid-word and spanning across the 1024-entry batch boundary
        let sub_start = 62 * gp_per_hp;
        let sub_count = (n_host_pages - 62) * gp_per_hp;
        assert_parity_and_truth("sparse_subrange", &touched_hp, sub_start, sub_count);
        // Strided every 3rd host page across both batches
        let strided: Vec<usize> = (0..n_host_pages).step_by(3).collect();
        touch_host_pages(&mut touched_hp, &strided);
        assert_parity_and_truth("strided_full", &touched_hp, 0, n_guest_pages);
        // 100% dense across both batches
        let dense: Vec<usize> = (0..n_host_pages).collect();
        touch_host_pages(&mut touched_hp, &dense);
        assert_parity_and_truth("dense_full", &touched_hp, 0, n_guest_pages);

        live_host.release_region(reg_live.id).expect("release live");
        fallback_host.release_region(reg_fb.id).expect("release fb");
    }

    // Confirm fallback_host never flipped to supported!
    assert!(!fallback_host.pagemap_scan_supported());

    // 2. PrivateFile (`map_readonly_private`): verify clean reads report 0 dirty pages
    //    and CoW-dirtied writes (after `mprotect(PROT_READ | PROT_WRITE)`) report exact
    //    ground-truth dirty counts and bitmaps on both live and fallback hosts.
    let tmp = temp_dir("pfile-parity");
    let file_path = tmp.path().join("backing.bin");
    let file_host_pages = 65usize;
    let file_guest_pages = file_host_pages * gp_per_hp;
    let file_len = file_host_pages * host_ps;
    {
        let mut f = File::create(&file_path).expect("create backing file");
        f.write_all(&vec![0x5Au8; file_len]).expect("write backing");
        f.sync_all().expect("sync backing");
    }
    let src_live = live_host
        .register_readonly_file(File::open(&file_path).expect("open live"))
        .expect("register live");
    let src_fb = fallback_host
        .register_readonly_file(File::open(&file_path).expect("open fb"))
        .expect("register fb");
    let r_live = live_host
        .map_readonly_private(src_live, 0, file_len)
        .expect("map_readonly_private live");
    let r_fb = fallback_host
        .map_readonly_private(src_fb, 0, file_len)
        .expect("map_readonly_private fb");

    let file_words = file_guest_pages.div_ceil(64);
    let mut bm_live = vec![u64::MAX; file_words];
    let mut bm_fb = vec![u64::MAX; file_words];
    // Clean read-only pages (read first to fault file pages into PTEs without CoW dirtying)
    for hp in [0usize, 32, 64] {
        // SAFETY: Readable mapping of `file_len` bytes.
        unsafe {
            assert_eq!(
                core::ptr::read_volatile((r_live.base + hp * host_ps) as *const u8),
                0x5A
            );
            assert_eq!(
                core::ptr::read_volatile((r_fb.base + hp * host_ps) as *const u8),
                0x5A
            );
        }
    }
    let c_live = live_host
        .dirty_pages(r_live.id, 0, file_guest_pages, &mut bm_live)
        .expect("live pfile clean dirty_pages");
    let c_fb = fallback_host
        .dirty_pages(r_fb.id, 0, file_guest_pages, &mut bm_fb)
        .expect("fb pfile clean dirty_pages");
    let (exp_clean_count, exp_clean_bm) =
        expected_for_host_pages(&vec![false; file_host_pages], 0, file_guest_pages);
    assert_eq!(exp_clean_count, 0);
    assert_eq!(c_live, 0);
    assert_eq!(c_fb, 0);
    assert_eq!(bm_live, exp_clean_bm);
    assert_eq!(bm_fb, exp_clean_bm);

    // CoW-dirty selected private file pages by upgrading VMA protections to RW and writing.
    // SAFETY: Both regions are private mappings owned exclusively by this test.
    unsafe {
        sys::mprotect(r_live.base, file_len, (PROT_READ | PROT_WRITE) as usize)
            .expect("mprotect live pfile RW");
        sys::mprotect(r_fb.base, file_len, (PROT_READ | PROT_WRITE) as usize)
            .expect("mprotect fb pfile RW");
    }
    let mut cow_hp = vec![false; file_host_pages];
    for &hp in &[0usize, 31, 63, 64] {
        cow_hp[hp] = true;
        // SAFETY: Writable `MAP_PRIVATE` regions of `file_len` bytes.
        unsafe {
            core::ptr::write_volatile((r_live.base + hp * host_ps) as *mut u8, 0xC3);
            core::ptr::write_volatile((r_fb.base + hp * host_ps) as *mut u8, 0xC3);
        }
    }
    let (exp_cow_count, exp_cow_bm) = expected_for_host_pages(&cow_hp, 0, file_guest_pages);
    let c_live_cow = live_host
        .dirty_pages(r_live.id, 0, file_guest_pages, &mut bm_live)
        .expect("live pfile CoW dirty_pages");
    let c_fb_cow = fallback_host
        .dirty_pages(r_fb.id, 0, file_guest_pages, &mut bm_fb)
        .expect("fb pfile CoW dirty_pages");
    assert_eq!(c_live_cow, exp_cow_count);
    assert_eq!(c_fb_cow, exp_cow_count);
    assert_eq!(bm_live, exp_cow_bm);
    assert_eq!(bm_fb, exp_cow_bm);

    live_host
        .release_region(r_live.id)
        .expect("release pfile live");
    fallback_host
        .release_region(r_fb.id)
        .expect("release pfile fb");
    live_host
        .unregister_source(src_live)
        .expect("unregister live");
    fallback_host
        .unregister_source(src_fb)
        .expect("unregister fb");
}

#[test]
fn linux_host_vdso_clocks_match_raw_syscall_epoch_and_fallback() {
    let host = LinuxHost::new();

    // CLOCK_MONOTONIC: host vDSO read must be bracketed by raw syscall reads.
    let raw_before = timespec_to_nanos(
        sys::clock_gettime_raw(CLOCK_MONOTONIC).expect("raw CLOCK_MONOTONIC before"),
    );
    let mut prev = host.monotonic_nanos();
    assert!(prev > 0);
    for _ in 0..1_000 {
        let cur = host.monotonic_nanos();
        assert!(
            cur >= prev,
            "monotonic_nanos went backwards: {cur} < {prev}"
        );
        prev = cur;
    }
    let raw_after = timespec_to_nanos(
        sys::clock_gettime_raw(CLOCK_MONOTONIC).expect("raw CLOCK_MONOTONIC after"),
    );
    assert!(
        raw_before <= prev && prev <= raw_after,
        "CLOCK_MONOTONIC vDSO ({prev}) outside raw syscall bracket [{raw_before}, {raw_after}]"
    );

    // CLOCK_BOOTTIME: same kernel clock epoch, non-decreasing.
    let boot_before = timespec_to_nanos(
        sys::clock_gettime_raw(CLOCK_BOOTTIME).expect("raw CLOCK_BOOTTIME before"),
    );
    let boot_host = host.boottime_nanos();
    let boot_after = timespec_to_nanos(
        sys::clock_gettime_raw(CLOCK_BOOTTIME).expect("raw CLOCK_BOOTTIME after"),
    );
    assert!(boot_host > 0);
    assert!(
        boot_before <= boot_host && boot_host <= boot_after,
        "CLOCK_BOOTTIME vDSO ({boot_host}) outside raw syscall bracket [{boot_before}, {boot_after}]"
    );

    // CLOCK_REALTIME: same Unix epoch (within 1 s in case of NTP step).
    let rt_raw =
        timespec_to_nanos(sys::clock_gettime_raw(CLOCK_REALTIME).expect("raw CLOCK_REALTIME"));
    let rt_host = host.realtime_nanos();
    assert!(rt_host > 0);
    assert!(
        rt_host.abs_diff(rt_raw) < 1_000_000_000,
        "CLOCK_REALTIME vDSO ({rt_host}) diverged from raw syscall ({rt_raw})"
    );

    // Invalid clock id exercises the fallback path and returns EINVAL.
    assert_eq!(sys::clock_gettime(-1), Err(Errno::EINVAL.raw()));
}

#[test]
fn shared_memfd_dirty_pages_sees_cross_mapping_writes_and_punch_hole() {
    let host_ps = sys::host_page_size();
    let gp_per_hp = host_ps / GUEST_PAGE_SIZE;
    let n_host_pages = 130usize;
    let n_guest_pages = n_host_pages * gp_per_hp;
    let len = n_host_pages * host_ps;

    for disable_cachestat in [false, true] {
        let registry = Arc::new(BackingRegistry::new());
        let mut host = LinuxHost::with_registry(Arc::clone(&registry));
        if disable_cachestat {
            host = host.with_cachestat_disabled();
        }

        let reg = host.alloc_backing(len).expect("alloc_backing");
        let memfd = registry.get(reg.id).expect("SharedMemfd registered").fd;

        // Map the backing memfd via a second MAP_SHARED mapping (simulating a stub).
        // SAFETY: `memfd` is a live `len`-byte memfd owned by `reg`.
        let peer = unsafe {
            sys::mmap(
                0,
                len,
                (PROT_READ | PROT_WRITE) as usize,
                MAP_SHARED as usize,
                memfd,
                0,
            )
        }
        .expect("peer MAP_SHARED mmap");

        let expected_for =
            |touched_hp: &[bool], start_gp: usize, count_gp: usize| -> (usize, Vec<u64>) {
                let words = count_gp.div_ceil(64);
                let mut bm = vec![0u64; words];
                let rem = count_gp % 64;
                if rem != 0 {
                    bm[words - 1] = !((1u64 << rem) - 1);
                }
                let mut count = 0usize;
                for idx in 0..count_gp {
                    let gp = start_gp + idx;
                    if touched_hp[gp / gp_per_hp] {
                        bm[idx / 64] |= 1u64 << (idx % 64);
                        count += 1;
                    }
                }
                (count, bm)
            };

        let assert_dirty = |label: &str, touched_hp: &[bool], start_gp: usize, count_gp: usize| {
            let (exp_count, exp_bm) = expected_for(touched_hp, start_gp, count_gp);
            let mut bm = vec![u64::MAX; count_gp.div_ceil(64)];
            let got = host
                .dirty_pages(reg.id, start_gp, count_gp, &mut bm)
                .expect("dirty_pages");
            assert_eq!(
                got, exp_count,
                "{label} (disable_cachestat={disable_cachestat}): count mismatch"
            );
            assert_eq!(
                bm, exp_bm,
                "{label} (disable_cachestat={disable_cachestat}): bitmap mismatch"
            );
        };

        let mut touched_hp = vec![false; n_host_pages];
        // Clean before any writes.
        assert_dirty("clean", &touched_hp, 0, n_guest_pages);

        // Write pages ONLY via the peer mapping (never touching `reg.base`).
        for &hp in &[0usize, 1, 63, 64, 65, 100, 129] {
            touched_hp[hp] = true;
            // SAFETY: `peer` is a live `len`-byte writable mapping.
            unsafe {
                core::ptr::write_volatile((peer + hp * host_ps) as *mut u8, 0x7E);
            }
        }

        // Full range (verifies trailing bits outside `0..n_guest_pages` stay set).
        assert_dirty("cross_map_full", &touched_hp, 0, n_guest_pages);
        // Non-zero page_offset subrange crossing a 64-bit word boundary.
        let sub_start = 62 * gp_per_hp;
        let sub_count = (129 - 62) * gp_per_hp;
        assert_dirty("cross_map_subrange", &touched_hp, sub_start, sub_count);

        // Punch a hole over host pages 63..66 via `discard_pages`.
        host.discard_pages(reg.id, 63 * gp_per_hp, 3 * gp_per_hp)
            .expect("discard_pages subset");
        touched_hp[63..66].fill(false);
        assert_dirty("after_subset_punch", &touched_hp, 0, n_guest_pages);
        assert_dirty("after_subset_punch_sub", &touched_hp, sub_start, sub_count);

        // Punch the entire region and verify 0 dirty pages.
        host.discard_pages(reg.id, 0, n_guest_pages)
            .expect("discard_pages all");
        touched_hp.fill(false);
        assert_dirty("after_full_punch", &touched_hp, 0, n_guest_pages);

        // SAFETY: `peer` was mapped above with length `len`.
        unsafe {
            sys::munmap(peer, len).expect("munmap peer");
        }
        host.release_region(reg.id).expect("release_region");
    }
}

#[test]
fn shared_memfd_dirty_pages_survives_madv_pageout_swap() {
    let host_ps = sys::host_page_size();
    let gp_per_hp = host_ps / GUEST_PAGE_SIZE;
    let n_host_pages = 66usize;
    let n_guest_pages = n_host_pages * gp_per_hp;
    let len = n_host_pages * host_ps;

    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let reg = host.alloc_backing(len).expect("alloc_backing");

    let mut touched_hp = vec![false; n_host_pages];
    for &hp in &[0usize, 5, 31, 32, 63, 64, 65] {
        touched_hp[hp] = true;
        // SAFETY: `reg.base` is a live `len`-byte writable mapping.
        unsafe {
            core::ptr::write_volatile((reg.base + hp * host_ps) as *mut u8, 0xB4);
        }
    }

    let expected_for = |touched: &[bool], start_gp: usize, count_gp: usize| -> (usize, Vec<u64>) {
        let words = count_gp.div_ceil(64);
        let mut bm = vec![0u64; words];
        let rem = count_gp % 64;
        if rem != 0 {
            bm[words - 1] = !((1u64 << rem) - 1);
        }
        let mut count = 0usize;
        for idx in 0..count_gp {
            let gp = start_gp + idx;
            if touched[gp / gp_per_hp] {
                bm[idx / 64] |= 1u64 << (idx % 64);
                count += 1;
            }
        }
        (count, bm)
    };

    // Reclaim / swap out the SharedMemfd pages via MADV_PAGEOUT.
    // SAFETY: `[reg.base, reg.base + len)` is a live mapping owned by this test.
    let pageout_res = unsafe { sys::madvise(reg.base, len, sys::MADV_PAGEOUT) };

    // Full range must still report 100% of touched pages (resident or swapped).
    let (exp_full_count, exp_full_bm) = expected_for(&touched_hp, 0, n_guest_pages);
    let mut bm = vec![u64::MAX; n_guest_pages.div_ceil(64)];
    let got_full = host
        .dirty_pages(reg.id, 0, n_guest_pages, &mut bm)
        .expect("dirty_pages after MADV_PAGEOUT");
    assert_eq!(got_full, exp_full_count);
    assert_eq!(bm, exp_full_bm);

    // Non-zero page_offset subrange must also match and preserve trailing bits.
    let sub_start = 30 * gp_per_hp;
    let sub_count = 35 * gp_per_hp;
    let (exp_sub_count, exp_sub_bm) = expected_for(&touched_hp, sub_start, sub_count);
    let mut bm_sub = vec![u64::MAX; sub_count.div_ceil(64)];
    let got_sub = host
        .dirty_pages(reg.id, sub_start, sub_count, &mut bm_sub)
        .expect("dirty_pages subrange after MADV_PAGEOUT");
    assert_eq!(got_sub, exp_sub_count);
    assert_eq!(bm_sub, exp_sub_bm);

    // On swap-enabled hosts where MADV_PAGEOUT succeeded, verify that raw
    // `/proc/self/pagemap` alone would indeed miss swapped-out shmem pages.
    if pageout_res.is_ok() && host_ps == GUEST_PAGE_SIZE {
        let pm_fd = host.get_pagemap_fd().expect("pagemap fd");
        let mut entries = vec![0u64; n_host_pages];
        let pm_offset = ((reg.base / host_ps) as u64) * 8;
        read_pagemap_exact(pm_fd, &mut entries, pm_offset).expect("read pagemap");
        let pm_seen = entries
            .iter()
            .filter(|&&e| is_pagemap_entry_dirty(e, RegionKind::SharedMemfd))
            .count();
        // Only assert `pm_seen < exp_full_count` if swap actually evicted pages
        // (on swapless hosts MADV_PAGEOUT succeeds as a no-op and leaves pages resident).
        let memfd = registry.get(reg.id).expect("memfd").fd;
        let mut cs = sys::Cachestat::default();
        let range = sys::CachestatRange {
            off: 0,
            len: len as u64,
        };
        if sys::cachestat(memfd, &range, &mut cs, 0).is_ok() && cs.nr_evicted > 0 {
            assert!(
                pm_seen < exp_full_count,
                "expected raw pagemap ({pm_seen}) to miss evicted shmem pages ({})",
                cs.nr_evicted
            );
        }
    }

    // `discard_pages` (`FALLOC_FL_PUNCH_HOLE`) must clear swapped-out pages too.
    host.discard_pages(reg.id, 31 * gp_per_hp, 2 * gp_per_hp)
        .expect("discard_pages swapped subset");
    touched_hp[31] = false;
    touched_hp[32] = false;
    let (exp_after_count, exp_after_bm) = expected_for(&touched_hp, 0, n_guest_pages);
    let mut bm_after = vec![u64::MAX; n_guest_pages.div_ceil(64)];
    let got_after = host
        .dirty_pages(reg.id, 0, n_guest_pages, &mut bm_after)
        .expect("dirty_pages after subset punch");
    assert_eq!(got_after, exp_after_count);
    assert_eq!(bm_after, exp_after_bm);

    host.discard_pages(reg.id, 0, n_guest_pages)
        .expect("discard_pages all");
    let mut bm_zero = vec![u64::MAX; n_guest_pages.div_ceil(64)];
    let got_zero = host
        .dirty_pages(reg.id, 0, n_guest_pages, &mut bm_zero)
        .expect("dirty_pages after full punch");
    assert_eq!(got_zero, 0);

    host.release_region(reg.id).expect("release_region");
}

#[test]
fn shared_memfd_dirty_pages_concurrent_calls_exact() {
    let host_ps = sys::host_page_size();
    let gp_per_hp = host_ps / GUEST_PAGE_SIZE;
    let n_host_pages = 130usize;
    let n_guest_pages = n_host_pages * gp_per_hp;
    let len = n_host_pages * host_ps;

    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let reg = host.alloc_backing(len).expect("alloc_backing");
    let memfd = registry.get(reg.id).expect("memfd").fd;

    // Write via a peer MAP_SHARED mapping so all concurrent callers exercise
    // the `lseek(SEEK_DATA / SEEK_HOLE)` path under `OwnedRegion::seek_lock`.
    // SAFETY: `memfd` is a live `len`-byte memfd owned by `reg`.
    let peer = unsafe {
        sys::mmap(
            0,
            len,
            (PROT_READ | PROT_WRITE) as usize,
            MAP_SHARED as usize,
            memfd,
            0,
        )
    }
    .expect("peer mmap");

    let mut expected_bm = vec![0u64; n_guest_pages.div_ceil(64)];
    let mut expected_count = 0usize;
    for hp in (0..n_host_pages).step_by(3) {
        // SAFETY: `peer` is a live `len`-byte writable mapping.
        unsafe {
            core::ptr::write_volatile((peer + hp * host_ps) as *mut u8, 0x3C);
        }
        for g in 0..gp_per_hp {
            let idx = hp * gp_per_hp + g;
            expected_bm[idx / 64] |= 1u64 << (idx % 64);
            expected_count += 1;
        }
    }

    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                let mut bm = vec![0u64; n_guest_pages.div_ceil(64)];
                for _ in 0..50 {
                    bm.fill(u64::MAX);
                    let got = host
                        .dirty_pages(reg.id, 0, n_guest_pages, &mut bm)
                        .expect("concurrent dirty_pages");
                    assert_eq!(got, expected_count);
                    // Mask off trailing bits beyond `n_guest_pages` before comparing.
                    let rem = n_guest_pages % 64;
                    if rem != 0 {
                        let last = bm.len() - 1;
                        assert_eq!(bm[last] >> rem, u64::MAX >> rem);
                        bm[last] &= (1u64 << rem) - 1;
                    }
                    assert_eq!(bm, expected_bm);
                }
            });
        }
    });

    // SAFETY: `peer` was mapped above with length `len`.
    unsafe {
        sys::munmap(peer, len).expect("munmap peer");
    }
    host.release_region(reg.id).expect("release_region");
}

#[test]
fn private_anon_pagemap_scan_accurate_across_thp_collapse_and_pageout() {
    let host_ps = sys::host_page_size();
    let gp_per_hp = host_ps / GUEST_PAGE_SIZE;
    // 6 MiB: first 4 MiB is fully touched so a 2 MiB-aligned THP collapse window
    // always falls 100% inside the touched region regardless of mmap alignment,
    // while the trailing 2 MiB has sparse touched pages.
    let two_mib = 2 * 1024 * 1024usize;
    let len = (3 * two_mib).max(768 * host_ps);
    let n_host_pages = len / host_ps;
    let n_guest_pages = len / GUEST_PAGE_SIZE;
    let hp_4m = (2 * two_mib) / host_ps;

    let registry = Arc::new(BackingRegistry::new());
    let live_host = LinuxHost::with_registry(Arc::clone(&registry));
    let fallback_host =
        LinuxHost::with_registry(Arc::clone(&registry)).with_pagemap_scan_disabled();

    let reg_live = live_host.alloc_region(len).expect("alloc_region live");
    let reg_fb = fallback_host.alloc_region(len).expect("alloc_region fb");

    // Touch the entire first 4 MiB + a few sparse pages in the trailing 2 MiB.
    let mut touched_hp = vec![false; n_host_pages];
    for (hp, slot) in touched_hp.iter_mut().enumerate().take(hp_4m) {
        *slot = true;
        // SAFETY: Both regions are `len`-byte writable anonymous mappings.
        unsafe {
            core::ptr::write_volatile((reg_live.base + hp * host_ps) as *mut u8, 0xD1);
            core::ptr::write_volatile((reg_fb.base + hp * host_ps) as *mut u8, 0xD1);
        }
    }
    for &hp in &[hp_4m + 10, hp_4m + 77, n_host_pages - 1] {
        if hp < n_host_pages {
            touched_hp[hp] = true;
            // SAFETY: `hp * host_ps < len`.
            unsafe {
                core::ptr::write_volatile((reg_live.base + hp * host_ps) as *mut u8, 0xD2);
                core::ptr::write_volatile((reg_fb.base + hp * host_ps) as *mut u8, 0xD2);
            }
        }
    }

    let assert_parity = |label: &str, touched: &[bool], start_gp: usize, count_gp: usize| {
        let words = count_gp.div_ceil(64);
        let mut exp_bm = vec![0u64; words];
        let rem = count_gp % 64;
        if rem != 0 {
            exp_bm[words - 1] = !((1u64 << rem) - 1);
        }
        let mut exp_count = 0usize;
        for idx in 0..count_gp {
            let gp = start_gp + idx;
            if touched[gp / gp_per_hp] {
                exp_bm[idx / 64] |= 1u64 << (idx % 64);
                exp_count += 1;
            }
        }

        let mut bm_live = vec![u64::MAX; words];
        let mut bm_fb = vec![u64::MAX; words];
        let c_live = live_host
            .dirty_pages(reg_live.id, start_gp, count_gp, &mut bm_live)
            .expect("live dirty_pages");
        let c_fb = fallback_host
            .dirty_pages(reg_fb.id, start_gp, count_gp, &mut bm_fb)
            .expect("fb dirty_pages");

        assert_eq!(c_live, exp_count, "{label}: live count mismatch");
        assert_eq!(c_fb, exp_count, "{label}: fallback count mismatch");
        assert_eq!(bm_live, exp_bm, "{label}: live bitmap mismatch");
        assert_eq!(bm_fb, exp_bm, "{label}: fallback bitmap mismatch");
    };

    // 1. Synchronous 2 MiB THP collapse inside the touched 4 MiB prefix.
    let collapse_aligned_range = |base: usize| -> (usize, usize) {
        let aligned = base.next_multiple_of(two_mib);
        assert!(aligned + two_mib <= base + 2 * two_mib);
        (aligned, two_mib)
    };
    let (a_live, l_live) = collapse_aligned_range(reg_live.base);
    let (a_fb, l_fb) = collapse_aligned_range(reg_fb.base);
    // SAFETY: Both `[a_*, a_* + 2 MiB)` lie strictly inside the touched 4 MiB prefix.
    let r_live = unsafe { sys::madvise(a_live, l_live, sys::MADV_COLLAPSE) };
    let r_fb = unsafe { sys::madvise(a_fb, l_fb, sys::MADV_COLLAPSE) };
    match (r_live, r_fb) {
        (Ok(()), Ok(())) => {
            assert_parity("thp_collapse_full", &touched_hp, 0, n_guest_pages);
            // Unaligned subrange [17..300] (283 pages) and an unaligned subrange
            // strictly inside `reg_live`'s collapsed 2 MiB THP.
            assert_parity("thp_collapse_sub_17_300", &touched_hp, 17, 300 - 17);
            let thp_gp = (a_live - reg_live.base) / GUEST_PAGE_SIZE;
            assert_parity(
                "thp_collapse_inside_thp",
                &touched_hp,
                thp_gp + 17,
                300 - 17,
            );
        }
        (Err(e), _) | (_, Err(e))
            if e == Errno::EINVAL.raw()
                || e == Errno::ENOMEM.raw()
                || e == Errno::EPERM.raw()
                || e == Errno::EOPNOTSUPP.raw() =>
        {
            // Kernel/host rejected MADV_COLLAPSE; skip only the collapse check.
        }
        (r1, r2) => panic!("unexpected MADV_COLLAPSE result: live={r1:?}, fb={r2:?}"),
    }

    // 2. MADV_PAGEOUT swap parity between live PAGEMAP_SCAN and pread64 fallback.
    // SAFETY: Both regions are live anonymous mappings owned by this test.
    let _ = unsafe { sys::madvise(reg_live.base, len, sys::MADV_PAGEOUT) };
    let _ = unsafe { sys::madvise(reg_fb.base, len, sys::MADV_PAGEOUT) };

    assert_parity("pageout_full", &touched_hp, 0, n_guest_pages);
    assert_parity("pageout_sub_17_300", &touched_hp, 17, 300 - 17);

    live_host.release_region(reg_live.id).expect("release live");
    fallback_host.release_region(reg_fb.id).expect("release fb");
}

#[test]
fn alloc_backing_hugepage_aligns_2m_and_preserves_sparse_alloc_backing() {
    let host = LinuxHost::new();
    let two_mib = 2 * 1024 * 1024;
    let four_mib = 2 * two_mib;

    let huge = host
        .alloc_backing_hugepage(four_mib)
        .expect("alloc_backing_hugepage 4 MiB");
    assert_eq!(huge.len, four_mib);
    assert_eq!(
        huge.base % two_mib,
        0,
        "hugepage backing base must be 2 MiB-aligned (got {:#x})",
        huge.base
    );
    // Write first and last page to verify mapping is fully backed and writable.
    // SAFETY: `huge` is a live 4 MiB writable mapping owned by this test.
    unsafe {
        *(huge.base as *mut u8) = 0xA5;
        *((huge.base + four_mib - 1) as *mut u8) = 0x5A;
        assert_eq!(*(huge.base as *const u8), 0xA5);
        assert_eq!(*((huge.base + four_mib - 1) as *const u8), 0x5A);
    }

    // Sub-2 MiB request falls back cleanly to standard page-aligned backing.
    let small_hp = host
        .alloc_backing_hugepage(GUEST_PAGE_SIZE)
        .expect("alloc_backing_hugepage 4 KiB");
    assert_eq!(small_hp.len, host.page_size());

    // Standard `alloc_backing` stays 4 KiB-granular in `dirty_pages`.
    let sparse = host
        .alloc_backing(four_mib)
        .expect("alloc_backing 4 MiB sparse");
    let page_idx = 37usize;
    // SAFETY: `sparse` is a live 4 MiB writable mapping owned by this test.
    unsafe {
        *((sparse.base + page_idx * GUEST_PAGE_SIZE) as *mut u8) = 0x77;
    }
    let total_pages = four_mib / GUEST_PAGE_SIZE;
    let mut bitmap = vec![0u64; total_pages.div_ceil(64)];
    let dirty = host
        .dirty_pages(sparse.id, 0, total_pages, &mut bitmap)
        .expect("dirty_pages on sparse alloc_backing");
    let expected_host_pages = host.page_size() / GUEST_PAGE_SIZE;
    assert_eq!(
        dirty, expected_host_pages,
        "sparse alloc_backing must keep base page granularity"
    );

    host.release_region(huge.id).expect("release huge");
    host.release_region(small_hp.id).expect("release small_hp");
    host.release_region(sparse.id).expect("release sparse");
}
