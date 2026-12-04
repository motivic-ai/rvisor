use super::*;

#[test]
fn ooo_queue_coalesces_generates_sack_and_dsack() {
    let mut q = OooQueue::new();
    // Gap at 1000..1100; receive 1200..1300 then 1100..1200 -> coalesces to 1100..1300.
    assert!(q.insert(1000, 1200, &[2; 100], false));
    assert_eq!(q.sack_blocks(), ([(1200, 1300), (0, 0), (0, 0), (0, 0)], 1));

    assert!(q.insert(1000, 1400, &[4; 100], false));
    assert_eq!(
        q.sack_blocks(),
        ([(1400, 1500), (1200, 1300), (0, 0), (0, 0)], 2)
    );

    assert!(q.insert(1000, 1100, &[1; 100], false));
    assert_eq!(
        q.sack_blocks(),
        ([(1100, 1300), (1400, 1500), (0, 0), (0, 0)], 2)
    );

    // Duplicate segment 1150..1200 triggers D-SACK as first block.
    assert!(!q.insert(1000, 1150, &[9; 50], false));
    let (opt_blocks, opt_cnt) = q.build_sack_option(4);
    assert_eq!(opt_cnt, 3);
    assert_eq!(opt_blocks[0], (1150, 1200));
    assert_eq!(opt_blocks[1], (1100, 1300));
    assert_eq!(opt_blocks[2], (1400, 1500));

    // Fill gap 1000..1100 -> pops 1100..1300, leaves 1400..1500.
    let popped = q.pop_contiguous(1100);
    assert_eq!(popped.len(), 1);
    assert_eq!(popped[0].seq, 1100);
    assert_eq!(popped[0].data.len(), 200);
    assert_eq!(q.sack_blocks(), ([(1400, 1500), (0, 0), (0, 0), (0, 0)], 1));
}

#[test]
fn sack_scoreboard_is_lost_and_delete() {
    let mut sb = SackScoreboard::new(1000);
    sb.insert_range(2000, 3000);
    assert!(sb.is_sacked(2000, 3000));
    assert!(!sb.is_lost(1000));

    sb.insert_range(4000, 5000);
    assert!(!sb.is_lost(1000));

    // 3rd SACK block above 1000 marks 1000..2000 lost!
    sb.insert_range(6000, 7000);
    assert!(sb.is_lost(1000));
    assert!(sb.is_range_lost(1000, 2000));
    assert!(!sb.is_lost(3000)); // only 2 blocks (2000 bytes) above 3000

    // 3*MSS bytes above 3000 marks 3000 lost too.
    sb.insert_range(7000, 8000);
    assert!(sb.is_lost(3000));
    assert_eq!(sb.next_lost_hole(1000, 9000, 1000), Some((1000, 2000)));

    sb.delete_up_to(4500);
    assert_eq!(sb.ranges(), &[(4500, 5000), (6000, 8000)]);
    assert_eq!(sb.sacked_bytes(), 2500);
}

#[test]
fn ooo_queue_reverse_prepend_below_large_block_avoids_copy_and_coalesces_sack() {
    let rcv_nxt = 1_000u32;
    let base = rcv_nxt + 10_000;
    let block_len = MAX_OOO_PREPEND_COPY + 64 * 1024;
    let mut q = OooQueue::new();

    // Build a large block (> MAX_OOO_PREPEND_COPY) above a hole.
    let chunk = vec![0x5Au8; 1448];
    let mut off = 0usize;
    while off < block_len {
        let n = (block_len - off).min(chunk.len());
        assert!(q.insert(rcv_nxt, base + off as u32, &chunk[..n], false));
        off += n;
    }
    assert_eq!(q.segment_count(), 1);
    assert_eq!(q.total_bytes(), block_len);

    // Prepend 200 single-byte segments in descending order right below `base`.
    // They must coalesce into a separate prefix segment ahead of the large block
    // instead of reallocating and copying the large block on every byte.
    for i in 1..=200u32 {
        assert!(q.insert(rcv_nxt, base - i, &[i as u8], false));
    }
    assert_eq!(q.segment_count(), 2);
    assert_eq!(q.total_bytes(), block_len + 200);
    // SACK still advertises one contiguous range covering both segments.
    let (blocks, count) = q.sack_blocks();
    assert_eq!(count, 1);
    assert_eq!(blocks[0], (base - 200, base + block_len as u32));

    // Partial overlap into the large block trims to the non-overlapping prefix and
    // records D-SACK without copying the large block.
    assert!(q.insert(rcv_nxt, base - 210, &[0xCC; 12], false));
    assert_eq!(q.segment_count(), 2);
    assert_eq!(q.total_bytes(), block_len + 210);

    // Bridging a gap right before a large block also keeps the large block separate.
    assert!(q.insert(rcv_nxt, base - 250, &[0xAA; 20], false));
    assert!(q.insert(rcv_nxt, base - 230, &[0xBB; 20], false));
    let (blocks2, count2) = q.sack_blocks();
    assert_eq!(count2, 1);
    assert_eq!(blocks2[0], (base - 250, base + block_len as u32));

    // Draining once the gap is filled delivers all contiguous bytes in exact order.
    let ready = q.pop_contiguous(base - 250);
    let drained: usize = ready.iter().map(|s| s.data.len()).sum();
    assert_eq!(drained, block_len + 250);
    assert_eq!(q.total_bytes(), 0);
    assert!(q.is_empty());
}

#[test]
fn sack_scoreboard_caps_ranges_under_alternating_1_byte_flood() {
    let mut sb = SackScoreboard::new(1460);
    // Feed 1,000 alternating 1-byte discontiguous SACK blocks (CVE-2019-11477 pattern).
    for i in 0..1000u32 {
        let start = 10_000 + i * 2;
        sb.insert_range(start, start + 1);
        assert!(
            sb.ranges().len() <= MAX_SACK_SCOREBOARD_RANGES,
            "ranges exceeded cap at i={i}: {}",
            sb.ranges().len()
        );
    }
    assert_eq!(sb.ranges().len(), MAX_SACK_SCOREBOARD_RANGES);
    // Verify invariants: strictly sorted, non-overlapping, exact sacked_bytes sum.
    let mut sum = 0u32;
    for w in sb.ranges().windows(2) {
        assert!(seq_lt(w[0].1, w[1].0));
    }
    for &(s, e) in sb.ranges() {
        assert!(seq_lt(s, e));
        sum += e.wrapping_sub(s);
    }
    assert_eq!(sb.sacked_bytes(), sum);

    // Also test descending inserts (below existing ranges) evicting from the high end.
    for i in 1..=300u32 {
        let start = 10_000 - i * 2;
        sb.insert_range(start, start + 1);
        assert!(sb.ranges().len() <= MAX_SACK_SCOREBOARD_RANGES);
    }
    assert_eq!(sb.ranges().len(), MAX_SACK_SCOREBOARD_RANGES);
    let sum2: u32 = sb.ranges().iter().map(|&(s, e)| e.wrapping_sub(s)).sum();
    assert_eq!(sb.sacked_bytes(), sum2);
}
