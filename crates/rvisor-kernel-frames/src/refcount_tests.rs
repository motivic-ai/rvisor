use super::*;

fn assert_invariants(rc: &RangeRefCounts, model: &[u32]) {
    assert_eq!(rc.capacity_pages() as usize, model.len());
    let expected_live = model.iter().filter(|&&c| c > 0).count() as u32;
    assert_eq!(rc.live_pages(), expected_live);
    assert_eq!(rc.is_empty(), expected_live == 0);

    let runs = rc.runs();
    for w in runs.windows(2) {
        assert!(w[0].len > 0 && w[1].len > 0);
        assert!(w[0].refs > 0 && w[1].refs > 0);
        assert!(w[0].end() <= w[1].start, "overlapping or unsorted runs");
        if w[0].end() == w[1].start {
            assert_ne!(
                w[0].refs, w[1].refs,
                "adjacent runs with identical refcount were not coalesced"
            );
        }
    }
    if let Some(first) = runs.first() {
        assert!(first.len > 0 && first.refs > 0);
    }

    for (p, &expected) in model.iter().enumerate() {
        assert_eq!(rc.page_refcount(p as u32), expected, "mismatch at page {p}");
    }
}

#[test]
fn differential_model_fuzz_random_splits_merges_and_errors() {
    let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut next_u32 = || -> u32 {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 16) as u32
    };

    for &pages in &[1u32, 2, 7, 16, 64, 128] {
        let mut rc = RangeRefCounts::new(pages);
        let mut model = vec![1u32; pages as usize];
        assert_invariants(&rc, &model);

        for _ in 0..800 {
            let op = next_u32() % 5;
            let start = next_u32() % (pages + 2);
            let len = next_u32() % (pages + 2);
            let end_ok = start.checked_add(len).is_some_and(|e| e <= pages);

            match op {
                0 | 1 => {
                    // inc_range
                    let res = rc.inc_range(start, len);
                    if !end_ok {
                        assert_eq!(res, Err(FrameError::OutOfBounds));
                    } else {
                        let all_live = model[start as usize..(start + len) as usize]
                            .iter()
                            .all(|&c| c > 0);
                        if !all_live {
                            assert_eq!(res, Err(FrameError::NotResident));
                        } else {
                            assert_eq!(res, Ok(()));
                            for c in &mut model[start as usize..(start + len) as usize] {
                                *c += 1;
                            }
                        }
                    }
                }
                2 | 3 => {
                    // dec_range
                    let res = rc.dec_range(start, len);
                    if !end_ok {
                        assert_eq!(res, Err(FrameError::OutOfBounds));
                    } else {
                        let all_live = model[start as usize..(start + len) as usize]
                            .iter()
                            .all(|&c| c > 0);
                        if !all_live {
                            assert_eq!(res, Err(FrameError::NotResident));
                        } else {
                            let outcome = res.unwrap();
                            let mut expected_freed = 0u32;
                            let mut expected_ranges: Vec<PageRange> = Vec::new();
                            for p in start..(start + len) {
                                model[p as usize] -= 1;
                                if model[p as usize] == 0 {
                                    expected_freed += 1;
                                    if let Some(last) = expected_ranges.last_mut()
                                        && last.start + last.len == p
                                    {
                                        last.len += 1;
                                    } else {
                                        expected_ranges.push(PageRange::new(p, 1));
                                    }
                                }
                            }
                            assert_eq!(outcome.freed_pages, expected_freed);
                            assert_eq!(outcome.freed_ranges.as_slice(), expected_ranges.as_slice());
                        }
                    }
                }
                _ => {
                    // query residency and sharing
                    let expected_res = end_ok
                        && model[start as usize..(start + len) as usize]
                            .iter()
                            .all(|&c| c > 0);
                    assert_eq!(rc.is_range_resident(start, len), expected_res);

                    let expected_shared = start.checked_add(len).is_some()
                        && start < pages
                        && model[start as usize..(start + len).min(pages) as usize]
                            .iter()
                            .any(|&c| c > 1);
                    assert_eq!(rc.is_range_shared(start, len), expected_shared);
                }
            }
            assert_invariants(&rc, &model);
        }

        // Release all remaining live references until completely empty.
        for p in 0..pages {
            while model[p as usize] > 0 {
                let outcome = rc.dec_range(p, 1).unwrap();
                model[p as usize] -= 1;
                assert_eq!(outcome.freed_pages, u32::from(model[p as usize] == 0));
            }
        }
        assert!(rc.is_empty());
        assert_eq!(rc.run_count(), 0);
        assert_invariants(&rc, &model);
    }
}

#[test]
fn refcount_overflow_and_atomic_rollback() {
    let mut rc = RangeRefCounts {
        capacity_pages: 4,
        live_pages: 4,
        storage: Storage::Multi(vec![
            RefRun {
                start: 0,
                len: 2,
                refs: 1,
            },
            RefRun {
                start: 2,
                len: 2,
                refs: u32::MAX,
            },
        ]),
    };

    // Must fail atomically without incrementing pages 0..2.
    assert_eq!(rc.inc_range(0, 4), Err(FrameError::RefcountOverflow));
    assert_eq!(rc.page_refcount(0), 1);
    assert_eq!(rc.page_refcount(1), 1);
    assert_eq!(rc.page_refcount(2), u32::MAX);
    assert_eq!(rc.page_refcount(3), u32::MAX);
}

#[test]
fn partial_unmap_16_mib_collapses_back_to_single_inline_run() {
    let mut rc = RangeRefCounts::new(4096);
    rc.inc_range(0, 4096).unwrap();
    assert_eq!(rc.run_count(), 1);

    // Both holders release all pages except page 2048.
    let o1 = rc.dec_range(0, 2048).unwrap();
    let o2 = rc.dec_range(2049, 2047).unwrap();
    assert_eq!(o1.freed_pages, 0);
    assert_eq!(o2.freed_pages, 0);
    assert_eq!(rc.live_pages(), 4096);

    let o3 = rc.dec_range(0, 2048).unwrap();
    let o4 = rc.dec_range(2049, 2047).unwrap();
    assert_eq!(o3.freed_pages, 2048);
    assert_eq!(o3.freed_ranges.as_slice(), &[PageRange::new(0, 2048)]);
    assert_eq!(o4.freed_pages, 2047);
    assert_eq!(o4.freed_ranges.as_slice(), &[PageRange::new(2049, 2047)]);

    assert_eq!(rc.live_pages(), 1);
    assert_eq!(rc.run_count(), 1);
    assert_eq!(rc.memory_bytes(), size_of::<RangeRefCounts>());
    assert_eq!(rc.page_refcount(2048), 2);
    assert_eq!(rc.page_refcount(2047), 0);
    assert_eq!(rc.page_refcount(2049), 0);
}
