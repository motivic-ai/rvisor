use super::*;
use std::collections::HashSet;

fn make_item(src: u64, dst: u64, deadline_ms: u64, payload: &[u8]) -> HeldItem {
    let src_id = JobId::new(1, src);
    let dst_id = JobId::new(1, dst);
    HeldItem {
        src_id,
        src_gen: 1,
        waiting_on: HoldKey::Location(dst_id),
        deadline_ms,
        frame: NicFrame::new_ip(payload.to_vec()),
        payload: HeldPayload::Data { dst_id },
    }
}

fn assert_invariants(q: &HoldQueue) {
    assert_eq!(q.len() + q.free_list.len(), q.slots.len());
    assert!(q.len() <= q.limits.max_frames_total);
    assert!(q.total_bytes() <= q.limits.max_bytes_total);

    let mut free_set = HashSet::new();
    for &idx in &q.free_list {
        assert!(idx < q.slots.len());
        assert!(q.slots[idx].is_none());
        assert!(free_set.insert(idx), "duplicate free slot {idx}");
    }

    // Verify FIFO list order and non-decreasing deadlines.
    assert_eq!(q.fifo.head.is_some(), q.fifo.tail.is_some());
    let mut fifo_seen = HashSet::new();
    let mut prev = None;
    let mut prev_deadline = 0u64;
    let mut cur = q.fifo.head;
    let mut count_queued = 0usize;
    let mut count_in_flight = 0usize;
    let mut bytes_queued = 0usize;
    let mut bytes_in_flight = 0usize;
    let mut per_src_total: HashMap<JobId, (usize, usize)> = HashMap::new();
    while let Some(idx) = cur {
        assert!(fifo_seen.insert(idx), "cycle in fifo at {idx}");
        let node = q.slots[idx].as_ref().expect("fifo slot occupied");
        assert_eq!(node.fifo_prev, prev);
        assert!(node.deadline_ms < u64::MAX, "sentinel collision");
        assert!(
            node.deadline_ms >= prev_deadline,
            "fifo deadline out of order"
        );
        prev_deadline = node.deadline_ms;
        let entry = per_src_total.entry(node.src_id).or_default();
        entry.0 += 1;
        entry.1 += node.bytes;
        if let Some(item) = &node.item {
            assert_eq!(item.src_id, node.src_id);
            assert_eq!(item.frame.payload.len(), node.bytes);
            count_queued += 1;
            bytes_queued += node.bytes;
        } else {
            count_in_flight += 1;
            bytes_in_flight += node.bytes;
        }
        prev = Some(idx);
        cur = node.fifo_next;
    }
    assert_eq!(prev, q.fifo.tail);
    assert_eq!(fifo_seen.len(), q.len());
    assert_eq!(count_queued, q.queued_frames);
    assert_eq!(bytes_queued, q.queued_bytes);
    assert_eq!(count_in_flight, q.in_flight_frames);
    assert_eq!(bytes_in_flight, q.in_flight_bytes);

    // Verify by_dst lists cover all queued nodes exactly once.
    let mut dst_seen = HashSet::new();
    for (dst_key, ends) in &q.by_dst {
        assert!(ends.head.is_some() && ends.tail.is_some());
        let mut prev = None;
        let mut cur = ends.head;
        while let Some(idx) = cur {
            assert!(dst_seen.insert(idx), "duplicate in by_dst at {idx}");
            let node = q.slots[idx].as_ref().expect("dst slot occupied");
            let item = node.item.as_ref().expect("dst slot must have item");
            assert_eq!(&item.waiting_on, dst_key);
            assert_eq!(node.dst_prev, prev);
            prev = Some(idx);
            cur = node.dst_next;
        }
        assert_eq!(prev, ends.tail);
    }
    assert_eq!(dst_seen.len(), q.queued_frames);

    // Verify by_src lists cover all queued nodes exactly once and budgets cover queued +
    // checked-out items.
    assert_eq!(q.by_src.len(), per_src_total.len());
    let mut src_seen = HashSet::new();
    for (&src_id, bucket) in &q.by_src {
        assert!(bucket.frames > 0);
        assert!(bucket.frames <= q.limits.max_frames_per_sandbox);
        assert!(bucket.bytes <= q.limits.max_bytes_per_sandbox);
        assert_eq!(bucket.list.head.is_some(), bucket.list.tail.is_some());
        let mut prev = None;
        let mut cur = bucket.list.head;
        while let Some(idx) = cur {
            assert!(src_seen.insert(idx), "duplicate in by_src at {idx}");
            let node = q.slots[idx].as_ref().expect("src slot occupied");
            let item = node.item.as_ref().expect("src slot must have item");
            assert_eq!(item.src_id, src_id);
            assert_eq!(node.src_prev, prev);
            prev = Some(idx);
            cur = node.src_next;
        }
        assert_eq!(prev, bucket.list.tail);
        let &(total_frames, total_bytes) = per_src_total.get(&src_id).unwrap();
        assert_eq!(bucket.frames, total_frames);
        assert_eq!(bucket.bytes, total_bytes);
    }
    assert_eq!(src_seen.len(), q.queued_frames);
}

#[test]
fn hold_queue_preserves_fifo_order_across_rehold_expire_and_source_removal() {
    let mut q = HoldQueue::new(HoldLimits {
        hold_ms: 1000,
        max_frames_per_sandbox: 4,
        max_bytes_per_sandbox: 64,
        max_frames_total: 8,
        max_bytes_total: 128,
    });
    assert_invariants(&q);
    assert_eq!(q.earliest_deadline_ms(), None);

    // Push interleaved items from src 1 and src 2 to dst 10 and dst 20.
    assert!(q.push_new(make_item(1, 10, 1100, b"a1")));
    assert!(q.push_new(make_item(2, 20, 1150, b"b1")));
    assert!(q.push_new(make_item(1, 10, 1200, b"a2")));
    assert!(q.push_new(make_item(1, 20, 1250, b"a3")));
    assert_invariants(&q);
    assert_eq!(q.earliest_deadline_ms(), Some(1100));

    // Re-hold the head item for dst 10 with prepend_dst = true: FIFO deadline order and
    // dst 10 arrival order [a1, a2] must both stay intact!
    let dst10 = HoldKey::Location(JobId::new(1, 10));
    let (idx_a1, item_a1) = q.checkout_next_for_dst(&dst10).unwrap();
    assert_eq!(item_a1.frame.payload, b"a1");
    assert_invariants(&q);
    q.rehold_checked_out(idx_a1, item_a1, true);
    assert_invariants(&q);
    assert_eq!(q.earliest_deadline_ms(), Some(1100));

    // Verify arrival order on dst 10 is still [a1, a2] on next checkout, and finalize a1.
    let (idx1, item1) = q.checkout_next_for_dst(&dst10).unwrap();
    assert_eq!(item1.frame.payload, b"a1");
    q.finish_checked_out(idx1);
    assert_invariants(&q);
    assert_eq!(q.earliest_deadline_ms(), Some(1150));

    // Expire at 1150 pops b1 only.
    let exp = q.pop_expired(1150).unwrap();
    assert_eq!(exp.frame.payload, b"b1");
    assert!(q.pop_expired(1150).is_none());
    assert_invariants(&q);
    assert_eq!(q.earliest_deadline_ms(), Some(1200));

    // Remove all remaining items for src 1 (a2 and a3).
    assert_eq!(q.remove_all_for_source(JobId::new(1, 1)), 2);
    assert_eq!(q.remove_all_for_source(JobId::new(1, 1)), 0);
    assert!(q.is_empty());
    assert_eq!(q.earliest_deadline_ms(), None);
    assert_invariants(&q);
}

#[test]
fn hold_queue_enforces_per_sandbox_and_total_budgets() {
    let mut q = HoldQueue::new(HoldLimits {
        hold_ms: 1000,
        max_frames_per_sandbox: 2,
        max_bytes_per_sandbox: 10,
        max_frames_total: 3,
        max_bytes_total: 16,
    });

    // Sandbox 1: 6 + 4 = 10 bytes (2 frames) fits; 3rd frame rejected.
    assert!(q.push_new(make_item(1, 10, 1000, &[0u8; 6])));
    assert!(!q.push_new(make_item(1, 10, 1000, &[0u8; 5]))); // over per-sandbox bytes (11 > 10)
    assert!(q.push_new(make_item(1, 10, 1000, &[0u8; 4])));
    assert!(!q.push_new(make_item(1, 10, 1000, &[0u8; 0]))); // over per-sandbox frames (3 > 2)

    // Sandbox 2 is independent of sandbox 1's per-sandbox cap, up to total caps.
    assert!(!q.push_new(make_item(2, 10, 1000, &[0u8; 7]))); // over total bytes (17 > 16)
    assert!(q.push_new(make_item(2, 10, 1000, &[0u8; 6]))); // total = 3 frames, 16 bytes
    assert!(!q.push_new(make_item(3, 10, 1000, &[0u8; 0]))); // over total frames (4 > 3)
    assert_invariants(&q);

    // Checking out an item keeps its per-sandbox and total frame/byte budget charged until
    // finish_checked_out, so pushing at either cap is still refused and reholding stays within
    // budget by construction.
    let dst10 = HoldKey::Location(JobId::new(1, 10));
    let (idx_co, item_co) = q.checkout_next_for_dst(&dst10).unwrap();
    assert_eq!(item_co.src_id, JobId::new(1, 1));
    assert_invariants(&q);
    assert!(!q.push_new(make_item(1, 10, 1000, &[0u8; 0]))); // still at sb1 frame cap (2/2)
    assert!(!q.push_new(make_item(3, 10, 1000, &[0u8; 0]))); // still at total frame cap (3/3)
    q.rehold_checked_out(idx_co, item_co, true);
    assert_invariants(&q);

    // Checking out an item for sandbox 1 while removing all queued items for sandbox 1 drops
    // only the queued item, keeps the checked-out item's 6 bytes charged until finished, and
    // releases that budget on finish.
    let (idx_co, _item_co) = q.checkout_next_for_dst(&dst10).unwrap();
    assert_eq!(q.remove_all_for_source(JobId::new(1, 1)), 1);
    assert_invariants(&q);
    // Sandbox 1 still has 1 checked-out frame (6 bytes), so a 5-byte push exceeds sb1's 10B cap,
    // while a 4-byte push fits (6 + 4 = 10B; total = 3 frames, 16B).
    assert!(!q.push_new(make_item(1, 20, 1000, &[0u8; 5])));
    assert!(q.push_new(make_item(1, 20, 1000, &[0u8; 4])));
    assert!(!q.push_new(make_item(3, 20, 1000, &[0u8; 0]))); // total frame cap (3/3)
    assert_invariants(&q);

    // Finishing the checked-out item frees its budget immediately.
    q.finish_checked_out(idx_co);
    assert_invariants(&q);
    assert_eq!(q.remove_all_for_source(JobId::new(1, 1)), 1);
    assert!(q.push_new(make_item(3, 10, 1000, &[0u8; 10])));
    assert_invariants(&q);
}

#[test]
fn hold_queue_transitions_alias_to_location_preserving_deadline_and_fifo() {
    let mut q = HoldQueue::new(HoldLimits {
        hold_ms: 1000,
        max_frames_per_sandbox: 4,
        max_bytes_per_sandbox: 64,
        max_frames_total: 8,
        max_bytes_total: 128,
    });
    let alias_key = HoldKey::Alias {
        network_id: 42,
        alias: "db".to_owned(),
    };
    let loc_key = HoldKey::Location(JobId::new(1, 99));

    assert!(q.push_new(HeldItem {
        src_id: JobId::new(1, 1),
        src_gen: 1,
        waiting_on: alias_key.clone(),
        deadline_ms: 1100,
        frame: NicFrame::new_ip(b"q1".to_vec()),
        payload: HeldPayload::Data {
            dst_id: JobId::new(1, 99),
        },
    }));
    assert!(q.push_new(make_item(2, 50, 1200, b"d2")));
    assert_invariants(&q);

    let (idx, mut item) = q.checkout_next_for_dst(&alias_key).unwrap();
    assert_eq!(item.deadline_ms, 1100);
    item.waiting_on = loc_key.clone();
    q.rehold_checked_out(idx, item, false);
    assert_invariants(&q);
    assert_eq!(q.earliest_deadline_ms(), Some(1100));
    assert!(q.checkout_next_for_dst(&alias_key).is_none());

    let (idx2, item2) = q.checkout_next_for_dst(&loc_key).unwrap();
    assert_eq!(item2.frame.payload, b"q1");
    assert_eq!(item2.deadline_ms, 1100);
    q.finish_checked_out(idx2);
    assert_invariants(&q);
    assert_eq!(q.earliest_deadline_ms(), Some(1200));
}

#[test]
fn checkout_finish_vs_rehold_budget_and_dst_ordering() {
    let mut q = HoldQueue::new(HoldLimits {
        hold_ms: 500,
        max_frames_per_sandbox: 2,
        max_bytes_per_sandbox: 20,
        max_frames_total: 4,
        max_bytes_total: 40,
    });
    let dst_key = HoldKey::Location(JobId::new(1, 20));
    assert!(q.push_new(make_item(1, 20, 100, b"first-10bb")));
    assert!(q.push_new(make_item(1, 20, 200, b"second10bb")));
    // Sandbox 1 is at its 2-frame / 20-byte cap.
    assert!(!q.push_new(make_item(1, 20, 300, b"x")));
    assert_invariants(&q);

    // Check out first item: budget must STILL remain charged while checked out.
    let (idx1, item1) = q.checkout_next_for_dst(&dst_key).unwrap();
    assert_eq!(item1.frame.payload, b"first-10bb");
    assert_eq!(q.len(), 2);
    assert!(!q.push_new(make_item(1, 20, 300, b"x")));
    assert_invariants(&q);

    // Rehold with prepend_dst = true puts item1 back at the head of by_dst.
    q.rehold_checked_out(idx1, item1, true);
    assert_invariants(&q);
    let (idx1_again, item1_again) = q.checkout_next_for_dst(&dst_key).unwrap();
    assert_eq!(item1_again.frame.payload, b"first-10bb");

    // Rehold with prepend_dst = false appends item1 behind item2 in by_dst.
    q.rehold_checked_out(idx1_again, item1_again, false);
    assert_invariants(&q);
    let (idx2, item2) = q.checkout_next_for_dst(&dst_key).unwrap();
    assert_eq!(item2.frame.payload, b"second10bb");
    assert_invariants(&q);

    // Finishing checked-out item2 releases its budget so sandbox 1 can enqueue again.
    q.finish_checked_out(idx2);
    assert_eq!(q.len(), 1);
    assert_invariants(&q);
    assert!(q.push_new(make_item(1, 20, 300, b"third-10bb")));
    assert_invariants(&q);
}

#[test]
fn earliest_deadline_tracks_expiry_removal_and_finish() {
    let mut q = HoldQueue::new(HoldLimits {
        hold_ms: 500,
        max_frames_per_sandbox: 8,
        max_bytes_per_sandbox: 1024,
        max_frames_total: 16,
        max_bytes_total: 2048,
    });
    assert_eq!(q.earliest_deadline_ms(), None);

    assert!(q.push_new(make_item(1, 10, 100, b"a")));
    assert!(q.push_new(make_item(2, 10, 200, b"b")));
    assert!(q.push_new(make_item(1, 10, 300, b"c")));
    assert_eq!(q.earliest_deadline_ms(), Some(100));

    // Expire first item (deadline 100) -> earliest advances to 200.
    let expired = q.pop_expired(100).unwrap();
    assert_eq!(expired.deadline_ms, 100);
    assert_eq!(q.earliest_deadline_ms(), Some(200));
    assert_invariants(&q);

    // Removing source 2 drops deadline 200 -> earliest advances to 300.
    assert_eq!(q.remove_all_for_source(JobId::new(1, 2)), 1);
    assert_eq!(q.earliest_deadline_ms(), Some(300));
    assert_invariants(&q);

    // Checking out and finishing last item leaves queue empty -> None.
    let (idx, _) = q
        .checkout_next_for_dst(&HoldKey::Location(JobId::new(1, 10)))
        .unwrap();
    assert_eq!(q.earliest_deadline_ms(), Some(300));
    q.finish_checked_out(idx);
    assert_eq!(q.earliest_deadline_ms(), None);
    assert!(q.is_empty());
    assert_invariants(&q);
}

#[test]
fn remove_all_for_source_while_item_is_checked_out() {
    let mut q = HoldQueue::new(HoldLimits {
        hold_ms: 500,
        max_frames_per_sandbox: 4,
        max_bytes_per_sandbox: 100,
        max_frames_total: 8,
        max_bytes_total: 200,
    });
    let src1 = JobId::new(1, 1);
    let dst = HoldKey::Location(JobId::new(1, 99));

    assert!(q.push_new(make_item(1, 99, 100, b"checked-out")));
    assert!(q.push_new(make_item(1, 99, 200, b"queued-one")));
    assert!(q.push_new(make_item(2, 99, 250, b"other-src")));

    let (checked_idx, checked_item) = q.checkout_next_for_dst(&dst).unwrap();
    assert_eq!(checked_item.src_id, src1);
    assert_invariants(&q);

    // Removing all queued items for src1 drops only `queued-one`; `checked-out` stays charged.
    assert_eq!(q.remove_all_for_source(src1), 1);
    assert_eq!(q.len(), 2); // checked-out + other-src
    assert!(q.by_src.contains_key(&src1));
    assert_invariants(&q);

    // Finishing the checked-out item releases src1's remaining budget and removes its bucket.
    q.finish_checked_out(checked_idx);
    assert!(!q.by_src.contains_key(&src1));
    assert_eq!(q.len(), 1);
    assert_invariants(&q);
}
