//! Out-of-order receive reassembly (bounded, coalescing), RFC 2018 receiver SACK
//! blocks, RFC 2883 D-SACK generation, and RFC 6675 sender SACK scoreboard.

use crate::tcp::columns::{seq_ge, seq_gt, seq_le, seq_lt};

/// Maximum distinct out-of-order segments buffered per connection (protects against OOO floods).
pub const MAX_OOO_SEGMENTS: usize = 64;
/// Maximum total out-of-order payload bytes buffered per connection.
pub const MAX_OOO_BYTES: usize = 512 * 1024;
/// Standard RFC 6675 `DupThresh` (3 segments / 3*MSS SACKed above an unsacked byte).
pub const SACK_DUP_THRESH: u32 = 3;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OooSegment {
    pub seq: u32,
    pub data: Vec<u8>,
    pub has_fin: bool,
}

/// Bounded, coalescing out-of-order TCP receive reassembly queue with RFC 2018/2883 SACK blocks.
#[derive(Clone, Debug, Default)]
pub struct OooQueue {
    /// Sorted by `seq`, non-overlapping buffered segments strictly above `rcv_nxt`.
    segments: Vec<OooSegment>,
    total_bytes: usize,
    /// RFC 2018 receiver SACK blocks ordered most-recently-received first (up to 4).
    sack_blocks: [(u32, u32); 4],
    sack_count: usize,
    /// Pending RFC 2883 D-SACK block for the very next ACK when duplicate data arrives.
    pending_dsack: Option<(u32, u32)>,
}

impl OooQueue {
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.segments.is_empty()
    }

    #[inline]
    pub fn segment_count(&self) -> usize {
        self.segments.len()
    }

    #[inline]
    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    pub fn clear(&mut self) {
        self.segments.clear();
        self.total_bytes = 0;
        self.sack_blocks = [(0, 0); 4];
        self.sack_count = 0;
        self.pending_dsack = None;
    }

    /// Record an RFC 2883 D-SACK block for a duplicate range `[left, right)` that was already received.
    pub fn record_dsack(&mut self, left: u32, right: u32) {
        if seq_lt(left, right) {
            self.pending_dsack = Some((left, right));
        }
    }

    /// Take the pending D-SACK block (if any) and assemble up to `max_blocks` SACK blocks
    /// (putting D-SACK first per RFC 2883 §3, followed by up to `max_blocks - 1` OOO blocks).
    pub fn build_sack_option(&mut self, max_blocks: usize) -> ([(u32, u32); 4], u8) {
        let cap = max_blocks.min(4);
        let mut out = [(0u32, 0u32); 4];
        let mut count = 0usize;
        if let Some(dsack) = self.pending_dsack.take()
            && count < cap
        {
            out[count] = dsack;
            count += 1;
        }
        for &(l, r) in self.sack_blocks.iter().take(self.sack_count) {
            if count >= cap {
                break;
            }
            if count > 0 && out[0] == (l, r) {
                continue;
            }
            out[count] = (l, r);
            count += 1;
        }
        (out, count as u8)
    }

    /// Peek current receiver SACK blocks (for columnar persistence in `SackCubicRackRow`).
    pub fn sack_blocks(&self) -> ([(u32, u32); 4], u8) {
        (self.sack_blocks, self.sack_count as u8)
    }

    /// Insert an out-of-order segment `[seq, seq + data.len())` strictly above `rcv_nxt`.
    ///
    /// Coalesces overlapping/adjacent segments, enforces `MAX_OOO_SEGMENTS` and `MAX_OOO_BYTES`,
    /// updates RFC 2018 SACK block order (most recent first), and records D-SACK on overlap.
    pub fn insert(&mut self, rcv_nxt: u32, mut seq: u32, mut data: &[u8], has_fin: bool) -> bool {
        if data.is_empty() && !has_fin {
            return false;
        }
        // Trim any prefix below rcv_nxt.
        if seq_lt(seq, rcv_nxt) {
            let skip = rcv_nxt.wrapping_sub(seq) as usize;
            if skip >= data.len() {
                if !data.is_empty() {
                    self.record_dsack(seq, seq.wrapping_add(data.len() as u32));
                }
                return false;
            }
            self.record_dsack(seq, rcv_nxt);
            data = &data[skip..];
            seq = rcv_nxt;
        }

        let new_end = seq.wrapping_add(data.len() as u32);

        // Check for exact or subset duplication inside existing OOO segments -> D-SACK!
        let dup_match = self.segments.iter().find_map(|seg| {
            let seg_end = seg.seq.wrapping_add(seg.data.len() as u32);
            if seq_ge(seq, seg.seq) && seq_le(new_end, seg_end) && (!has_fin || seg.has_fin) {
                Some((seg.seq, seg_end))
            } else {
                None
            }
        });
        if let Some((seg_seq, seg_end)) = dup_match {
            if !data.is_empty() {
                self.record_dsack(seq, new_end);
            }
            self.promote_sack_block(seg_seq, seg_end);
            return false;
        }

        // Enforce memory & count caps before allocating.
        if self.total_bytes + data.len() > MAX_OOO_BYTES {
            return false;
        }

        // Merge with all overlapping or adjacent existing segments.
        let mut merged_start = seq;
        let mut merged_end = new_end;
        let mut merged_fin = has_fin;
        let mut overlapping = Vec::new();
        let mut i = 0;
        while i < self.segments.len() {
            let s = &self.segments[i];
            let s_end = s.seq.wrapping_add(s.data.len() as u32);
            // Adjacent or overlapping iff s.seq <= merged_end && s_end >= merged_start.
            if seq_le(s.seq, merged_end) && seq_ge(s_end, merged_start) {
                let removed = self.segments.remove(i);
                self.total_bytes = self.total_bytes.saturating_sub(removed.data.len());
                if seq_lt(removed.seq, merged_start) {
                    merged_start = removed.seq;
                }
                if seq_gt(s_end, merged_end) {
                    merged_end = s_end;
                }
                merged_fin |= removed.has_fin;
                overlapping.push(removed);
            } else {
                i += 1;
            }
        }

        if overlapping.is_empty() && self.segments.len() >= MAX_OOO_SEGMENTS {
            // Drop highest-sequence segment if incoming segment is closer to rcv_nxt, else drop incoming.
            if let Some(last) = self.segments.last()
                && seq_lt(seq, last.seq)
            {
                if let Some(evicted) = self.segments.pop() {
                    self.total_bytes = self.total_bytes.saturating_sub(evicted.data.len());
                }
            } else {
                return false;
            }
        }

        let merged_len = merged_end.wrapping_sub(merged_start) as usize;
        if self.total_bytes + merged_len > MAX_OOO_BYTES {
            // Re-insert overlapping segments untouched and drop the incoming segment.
            for seg in overlapping {
                self.total_bytes += seg.data.len();
                let pos = self.segments.partition_point(|x| seq_lt(x.seq, seg.seq));
                self.segments.insert(pos, seg);
            }
            return false;
        }

        let mut merged_data = if overlapping.is_empty() {
            data.to_vec()
        } else {
            let mut buf = vec![0u8; merged_len];
            // Write existing segments first, then overlay incoming segment.
            for seg in &overlapping {
                let off = seg.seq.wrapping_sub(merged_start) as usize;
                buf[off..off + seg.data.len()].copy_from_slice(&seg.data);
            }
            let new_off = seq.wrapping_sub(merged_start) as usize;
            buf[new_off..new_off + data.len()].copy_from_slice(data);
            buf
        };

        // Re-check exact length invariant.
        merged_data.truncate(merged_len);
        self.total_bytes += merged_data.len();
        let pos = self
            .segments
            .partition_point(|x| seq_lt(x.seq, merged_start));
        self.segments.insert(
            pos,
            OooSegment {
                seq: merged_start,
                data: merged_data,
                has_fin: merged_fin,
            },
        );

        if merged_len > 0 {
            self.promote_sack_block(merged_start, merged_end);
        }
        true
    }

    /// Pop any contiguous prefix starting at `<= rcv_nxt` once an in-order gap is filled.
    pub fn pop_contiguous(&mut self, rcv_nxt: u32) -> Vec<OooSegment> {
        let mut ready = Vec::new();
        let mut cursor = rcv_nxt;
        while let Some(front) = self.segments.first() {
            if seq_gt(front.seq, cursor) {
                break;
            }
            let seg = self.segments.remove(0);
            self.total_bytes = self.total_bytes.saturating_sub(seg.data.len());
            let seg_end = seg.seq.wrapping_add(seg.data.len() as u32);
            if seq_gt(seg_end, cursor) {
                cursor = seg_end;
            }
            let had_fin = seg.has_fin;
            ready.push(seg);
            if had_fin {
                break;
            }
        }
        if !ready.is_empty() {
            self.trim_sack_blocks(cursor);
        }
        ready
    }

    /// Update RFC 2018 SACK block list: place `[left, right)` at index 0, merge/drop covered blocks.
    fn promote_sack_block(&mut self, left: u32, right: u32) {
        if !seq_lt(left, right) {
            return;
        }
        let mut next = [(0u32, 0u32); 4];
        next[0] = (left, right);
        let mut n = 1usize;
        for &(bl, br) in self.sack_blocks.iter().take(self.sack_count) {
            // Skip blocks subsumed by or overlapping the newly merged block.
            if seq_le(bl, right) && seq_ge(br, left) {
                continue;
            }
            if n < 4 {
                next[n] = (bl, br);
                n += 1;
            }
        }
        self.sack_blocks = next;
        self.sack_count = n;
    }

    /// Trim SACK blocks covered by advancing cumulative ACK `rcv_nxt`.
    pub fn trim_sack_blocks(&mut self, rcv_nxt: u32) {
        let mut next = [(0u32, 0u32); 4];
        let mut n = 0usize;
        for &(bl, br) in self.sack_blocks.iter().take(self.sack_count) {
            if seq_le(br, rcv_nxt) {
                continue;
            }
            let nl = if seq_lt(bl, rcv_nxt) { rcv_nxt } else { bl };
            if seq_lt(nl, br) && n < 4 {
                next[n] = (nl, br);
                n += 1;
            }
        }
        self.sack_blocks = next;
        self.sack_count = n;
    }
}

// ============================================================================
// RFC 6675 Sender SACK Scoreboard
// ============================================================================

/// Sender-side RFC 6675 SACK scoreboard maintaining sorted non-overlapping SACKed
/// intervals `[start, end)` relative to `snd_una`.
#[derive(Clone, Debug, Default)]
pub struct SackScoreboard {
    /// Sorted, coalesced, non-overlapping SACKed byte ranges `(start, end)`.
    ranges: Vec<(u32, u32)>,
    smss: u32,
    sacked_bytes: u32,
    max_sacked_seq: u32,
    has_sacked: bool,
}

impl SackScoreboard {
    pub fn new(smss: u32) -> Self {
        Self {
            ranges: Vec::new(),
            smss: smss.max(1),
            sacked_bytes: 0,
            max_sacked_seq: 0,
            has_sacked: false,
        }
    }

    pub fn set_smss(&mut self, smss: u32) {
        self.smss = smss.max(1);
    }

    #[inline]
    pub fn smss(&self) -> u32 {
        self.smss
    }

    #[inline]
    pub fn sacked_bytes(&self) -> u32 {
        self.sacked_bytes
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.ranges.is_empty()
    }

    pub fn ranges(&self) -> &[(u32, u32)] {
        &self.ranges
    }

    /// Export top 4 ranges into the fixed-width `SackCubicRackRow` column.
    pub fn export_top4(&self) -> ([(u32, u32); 4], u8) {
        let mut out = [(0u32, 0u32); 4];
        let n = self.ranges.len().min(4);
        out[..n].copy_from_slice(&self.ranges[..n]);
        (out, n as u8)
    }

    /// Restore from the fixed-width `SackCubicRackRow` column after snapshot restore.
    pub fn restore_from_top4(smss: u32, blocks: [(u32, u32); 4], count: u8) -> Self {
        let mut sb = Self::new(smss);
        for &(l, r) in blocks.iter().take((count as usize).min(4)) {
            if seq_lt(l, r) {
                sb.insert_range(l, r);
            }
        }
        sb
    }

    pub fn reset(&mut self) {
        self.ranges.clear();
        self.sacked_bytes = 0;
        self.max_sacked_seq = 0;
        self.has_sacked = false;
    }

    /// Insert a SACKed interval `[start, end)`, coalescing with overlapping/adjacent ranges.
    ///
    /// Returns `true` if any previously un-SACKed bytes were added.
    pub fn insert_range(&mut self, start: u32, end: u32) -> bool {
        if !seq_lt(start, end) {
            return false;
        }
        let prev_sacked = self.sacked_bytes;
        let mut merged_start = start;
        let mut merged_end = end;

        let mut i = 0;
        while i < self.ranges.len() {
            let (rs, re) = self.ranges[i];
            if seq_le(rs, merged_end) && seq_ge(re, merged_start) {
                self.ranges.remove(i);
                self.sacked_bytes = self.sacked_bytes.saturating_sub(re.wrapping_sub(rs));
                if seq_lt(rs, merged_start) {
                    merged_start = rs;
                }
                if seq_gt(re, merged_end) {
                    merged_end = re;
                }
            } else {
                i += 1;
            }
        }

        let pos = self
            .ranges
            .partition_point(|&(rs, _)| seq_lt(rs, merged_start));
        self.ranges.insert(pos, (merged_start, merged_end));
        self.sacked_bytes = self
            .sacked_bytes
            .saturating_add(merged_end.wrapping_sub(merged_start));
        if !self.has_sacked || seq_gt(merged_end, self.max_sacked_seq) {
            self.max_sacked_seq = merged_end;
            self.has_sacked = true;
        }
        self.sacked_bytes > prev_sacked
    }

    /// Remove all SACKed bytes strictly below `seq` (called when `snd_una` advances).
    pub fn delete_up_to(&mut self, seq: u32) {
        let mut i = 0;
        while i < self.ranges.len() {
            let (rs, re) = self.ranges[i];
            if seq_le(re, seq) {
                self.ranges.remove(i);
                self.sacked_bytes = self.sacked_bytes.saturating_sub(re.wrapping_sub(rs));
            } else if seq_lt(rs, seq) {
                let removed = seq.wrapping_sub(rs);
                self.ranges[i].0 = seq;
                self.sacked_bytes = self.sacked_bytes.saturating_sub(removed);
                i += 1;
            } else {
                break;
            }
        }
        if let Some(&(_, last_end)) = self.ranges.last() {
            self.max_sacked_seq = last_end;
            self.has_sacked = true;
        } else {
            self.has_sacked = false;
            self.max_sacked_seq = seq;
        }
    }

    /// Returns `true` if `[start, end)` is completely covered by SACKed intervals.
    pub fn is_sacked(&self, start: u32, end: u32) -> bool {
        if !seq_lt(start, end) {
            return false;
        }
        for &(rs, re) in &self.ranges {
            if seq_le(rs, start) && seq_ge(re, end) {
                return true;
            }
            if seq_gt(rs, start) {
                break;
            }
        }
        false
    }

    /// RFC 6675 `IsLost(SeqNum)`: returns `true` if `seq` is NOT SACKed and either
    /// at least `DupThresh` discontiguous SACKed segments OR at least `DupThresh * SMSS`
    /// SACKed bytes exist strictly above `seq`.
    pub fn is_lost(&self, seq: u32) -> bool {
        if self.ranges.is_empty() {
            return false;
        }
        let mut discontig_blocks = 0u32;
        let mut bytes_above = 0u32;
        for &(rs, re) in &self.ranges {
            if seq_le(rs, seq) && seq_lt(seq, re) {
                return false; // seq itself is SACKed
            }
            if seq_gt(rs, seq) {
                discontig_blocks += 1;
                bytes_above = bytes_above.saturating_add(re.wrapping_sub(rs));
                if discontig_blocks >= SACK_DUP_THRESH
                    || bytes_above >= SACK_DUP_THRESH.saturating_mul(self.smss)
                {
                    return true;
                }
            }
        }
        false
    }

    /// RFC 6675 `IsRangeLost(start, end)`: returns `true` if the unsacked range `[start, end)`
    /// is considered lost.
    pub fn is_range_lost(&self, start: u32, end: u32) -> bool {
        if !seq_lt(start, end) || self.is_sacked(start, end) {
            return false;
        }
        let mut discontig_blocks = 0u32;
        let mut bytes_above = 0u32;
        for &(rs, re) in &self.ranges {
            if seq_ge(rs, end) {
                discontig_blocks += 1;
                bytes_above = bytes_above.saturating_add(re.wrapping_sub(rs));
                if discontig_blocks >= SACK_DUP_THRESH
                    || bytes_above >= SACK_DUP_THRESH.saturating_mul(self.smss)
                {
                    return true;
                }
            }
        }
        false
    }

    /// Find the first un-SACKed hole `[hole_start, hole_end)` starting at or after `from_seq`
    /// and strictly before `snd_nxt` that qualifies for SACK retransmission (lost per RFC 6675).
    pub fn next_lost_hole(&self, from_seq: u32, snd_nxt: u32, max_len: u32) -> Option<(u32, u32)> {
        if !seq_lt(from_seq, snd_nxt) {
            return None;
        }
        let mut cursor = from_seq;
        for &(rs, re) in &self.ranges {
            if seq_le(re, cursor) {
                continue;
            }
            if seq_gt(rs, cursor) {
                let hole_end = if seq_lt(rs, snd_nxt) { rs } else { snd_nxt };
                let seg_end = if hole_end.wrapping_sub(cursor) > max_len {
                    cursor.wrapping_add(max_len)
                } else {
                    hole_end
                };
                if self.is_range_lost(cursor, seg_end) {
                    return Some((cursor, seg_end));
                }
            }
            cursor = re;
            if seq_ge(cursor, snd_nxt) {
                return None;
            }
        }
        None
    }

    /// Find the first un-SACKed byte range at or after `from_seq` (for rescue retransmit / RTO).
    pub fn first_unsacked(&self, from_seq: u32, snd_nxt: u32, max_len: u32) -> Option<(u32, u32)> {
        if !seq_lt(from_seq, snd_nxt) {
            return None;
        }
        let mut cursor = from_seq;
        for &(rs, re) in &self.ranges {
            if seq_le(re, cursor) {
                continue;
            }
            if seq_gt(rs, cursor) {
                let hole_end = if seq_lt(rs, snd_nxt) { rs } else { snd_nxt };
                let len = hole_end.wrapping_sub(cursor).min(max_len);
                return Some((cursor, cursor.wrapping_add(len)));
            }
            cursor = re;
            if seq_ge(cursor, snd_nxt) {
                return None;
            }
        }
        let len = snd_nxt.wrapping_sub(cursor).min(max_len);
        if len > 0 {
            Some((cursor, cursor.wrapping_add(len)))
        } else {
            None
        }
    }

    /// RFC 6675 `SetPipe()` estimate of bytes currently in flight.
    pub fn pipe(&self, snd_una: u32, snd_nxt: u32, high_rxt: u32) -> u32 {
        let mut pipe = 0u32;
        let mut cursor = snd_una;
        while seq_lt(cursor, snd_nxt) {
            let next = cursor.wrapping_add(self.smss);
            let seg_end = if seq_lt(next, snd_nxt) { next } else { snd_nxt };
            let seg_len = seg_end.wrapping_sub(cursor);
            if !self.is_sacked(cursor, seg_end) {
                if !self.is_range_lost(cursor, seg_end) {
                    pipe = pipe.saturating_add(seg_len);
                }
                if seq_le(cursor, high_rxt) && seq_gt(high_rxt, snd_una) && seq_lt(cursor, high_rxt)
                {
                    pipe = pipe.saturating_add(seg_len);
                }
            }
            cursor = seg_end;
        }
        pipe
    }

    /// Detect RFC 2883 D-SACK in an incoming ACK's SACK block list:
    /// Block 0 is a D-SACK if `block0.left < ack` (acknowledges already-cumulatively-acked data)
    /// OR if `block0` is contained inside `block1`.
    pub fn detect_dsack(ack: u32, blocks: &[(u32, u32)], count: usize) -> Option<(u32, u32)> {
        if count == 0 {
            return None;
        }
        let (l0, r0) = blocks[0];
        if !seq_lt(l0, r0) {
            return None;
        }
        if seq_lt(l0, ack) {
            return Some((l0, r0));
        }
        if count >= 2 {
            let (l1, r1) = blocks[1];
            if seq_ge(l0, l1) && seq_le(r0, r1) {
                return Some((l0, r0));
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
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
}
