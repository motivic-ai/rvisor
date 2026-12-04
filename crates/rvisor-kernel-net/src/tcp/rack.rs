//! RFC 8985 RACK-TLP (Recent ACKnowledgment & Tail Loss Probe) and
//! RFC 4821 PLPMTUD (Packetization Layer Path MTU Discovery).

use crate::tcp::columns::{
    SackCubicRackRow, TcpHotRow, WARM_FLAG_DSACK_SEEN, WARM_FLAG_REORDERED,
    WARM_FLAG_TLP_IN_FLIGHT, seq_ge, seq_gt, seq_le, seq_lt,
};
use crate::tcp::sack::SackScoreboard;

/// Minimum PTO (Probe Timeout) for Tail Loss Probe in microseconds (10 ms per RFC 8985 §7.2).
pub const TLP_MIN_PTO_US: u64 = 10_000;
/// Worst-case delayed ACK time (`WCDelAckT`, 200 ms per RFC 8985 §7.2).
pub const TLP_WCDELACK_US: u64 = 200_000;
/// Maximum tracked transmitted segment metadata entries per connection.
pub const MAX_SENT_RECORDS: usize = 128;

/// PLPMTUD base/safe MSS floors.
pub const PLPMTUD_BASE_MSS_V4: u16 = 536;
pub const PLPMTUD_BASE_MSS_V6: u16 = 1220;
/// Consecutive RTOs on full-sized segments before PLPMTUD declares a black hole.
pub const PLPMTUD_BLACKHOLE_RTO_THRESH: u8 = 2;
/// PLPMTUD probe states stored in `SackCubicRackRow::plpmtu_state`.
pub const PLPMTUD_STATE_BASE: u8 = 0;
pub const PLPMTUD_STATE_SEARCHING: u8 = 1;
pub const PLPMTUD_STATE_COMPLETE: u8 = 2;

/// Transmission timestamp record for a sent segment `[seq_start, seq_end)`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct SentSegRecord {
    pub seq_start: u32,
    pub seq_end: u32,
    pub xmit_ts_us: u64,
    pub retransmitted: bool,
    pub lost: bool,
    /// Already delivered by a SACK, so a later ACK does not count it again.
    pub sacked: bool,
}

/// Compact per-connection transmitted-segment tracker driving RFC 8985 RACK-TLP.
#[derive(Clone, Debug, Default)]
pub struct SentSegTracker {
    records: Vec<SentSegRecord>,
    /// Sequence number of the active TLP probe (if any).
    pub tlp_probe_seq: Option<u32>,
    /// Highest sequence number ever sent before current reorder event.
    pub fack: u32,
    pub has_fack: bool,
    /// DSACK persistence counter (RFC 8985 §6.2).
    pub reo_wnd_persist: u8,
    pub reo_wnd_incr: u8,
    /// RFC 8985 `RACK.rtt`: RTT of the most recently sent segment delivered so far.
    rack_rtt_us: u64,
    /// Latest transmit timestamp recorded. Callers on different threads can arrive at the
    /// shard lock with clocks read out of order; RACK needs send order to match time order.
    last_xmit_us: u64,
}

impl SentSegTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.records.clear();
        self.tlp_probe_seq = None;
        self.has_fack = false;
        self.reo_wnd_persist = 0;
        self.reo_wnd_incr = 1;
    }

    /// Seed the monotonic transmit-timestamp floor (used on cross-host snapshot restore).
    #[inline]
    pub fn set_last_xmit_us(&mut self, ts_us: u64) {
        self.last_xmit_us = ts_us;
    }

    /// Record a freshly transmitted or retransmitted segment `[seq_start, seq_end)`.
    pub fn record_sent(&mut self, seq_start: u32, seq_end: u32, now_us: u64, retransmitted: bool) {
        if !seq_lt(seq_start, seq_end) {
            return;
        }
        // Equal times fall back to sequence order, which only holds for original sends: a
        // retransmission is stamped strictly after everything sent before it.
        let floor = self.last_xmit_us + u64::from(retransmitted);
        let now_us = now_us.max(floor);
        self.last_xmit_us = now_us;
        if retransmitted {
            // Update existing overlapping records' timestamp & mark retransmitted.
            let mut updated = false;
            for rec in &mut self.records {
                if seq_lt(rec.seq_start, seq_end) && seq_gt(rec.seq_end, seq_start) {
                    rec.xmit_ts_us = now_us;
                    rec.retransmitted = true;
                    rec.lost = false;
                    rec.sacked = false;
                    updated = true;
                }
            }
            if updated {
                return;
            }
        }
        if self.records.len() >= MAX_SENT_RECORDS {
            self.records.remove(0);
        }
        self.records.push(SentSegRecord {
            seq_start,
            seq_end,
            xmit_ts_us: now_us,
            retransmitted,
            lost: false,
            sacked: false,
        });
    }

    /// Remove fully acknowledged records below `snd_una`.
    pub fn prune_acked(&mut self, snd_una: u32) {
        self.records.retain(|r| seq_gt(r.seq_end, snd_una));
    }

    /// RFC 8985 §6.2 RACK update upon receiving cumulative ACK `ack` and SACK ranges.
    ///
    /// Returns the most recent RTT sample in microseconds (if a non-ambiguous sample was measured).
    #[allow(clippy::too_many_arguments)]
    pub fn rack_update(
        &mut self,
        warm: &mut SackCubicRackRow,
        hot: &TcpHotRow,
        prev_una: u32,
        new_una: u32,
        sack_blocks: &[(u32, u32)],
        dsack_seen: bool,
        now_us: u64,
    ) -> Option<u32> {
        let mut rtt_sample_us: Option<u32> = None;

        if dsack_seen {
            warm.warm_flags |= WARM_FLAG_DSACK_SEEN | WARM_FLAG_REORDERED;
            self.reo_wnd_incr = self.reo_wnd_incr.saturating_add(1).min(16);
            self.reo_wnd_persist = 16;
        }

        // Check every tracked segment that was newly acknowledged (cumulatively or by SACK).
        for rec in &mut self.records {
            if rec.sacked {
                continue;
            }
            let newly_cum_acked = seq_gt(new_una, prev_una)
                && seq_ge(rec.seq_start, prev_una)
                && seq_le(rec.seq_end, new_una);
            let newly_sacked = sack_blocks
                .iter()
                .any(|&(l, r)| seq_ge(rec.seq_start, l) && seq_le(rec.seq_end, r));

            if !newly_cum_acked && !newly_sacked {
                continue;
            }
            rec.sacked = newly_sacked;

            // RFC 8985 §6.2 Step 2: ignore retransmitted segments whose xmit_ts + min_rtt > now.
            let sample = now_us.saturating_sub(rec.xmit_ts_us);
            if rec.retransmitted
                && warm.rack_min_rtt_us > 0
                && sample < (warm.rack_min_rtt_us as u64)
            {
                continue;
            }

            let sample32 = sample.min(u32::MAX as u64) as u32;
            if sample32 > 0 {
                if warm.rack_min_rtt_us == 0 || sample32 < warm.rack_min_rtt_us {
                    warm.rack_min_rtt_us = sample32;
                }
                rtt_sample_us = Some(sample32);
            }

            // Detect reordering: an original transmission delivered below fack (§6.2 step 3).
            if !rec.retransmitted && self.has_fack && seq_lt(rec.seq_end, self.fack) {
                warm.warm_flags |= WARM_FLAG_REORDERED;
            }
            if !self.has_fack || seq_gt(rec.seq_end, self.fack) {
                self.fack = rec.seq_end;
                self.has_fack = true;
            }

            // Update RACK.xmit_ts and RACK.end_seq if sent later (or equal time with higher seq).
            if rec.xmit_ts_us > warm.rack_xmit_ts_us
                || (rec.xmit_ts_us == warm.rack_xmit_ts_us
                    && seq_gt(rec.seq_end, warm.rack_end_seq))
            {
                warm.rack_xmit_ts_us = rec.xmit_ts_us;
                warm.rack_end_seq = rec.seq_end;
                self.rack_rtt_us = sample;
            }
        }

        // Compute RACK reorder window (RFC 8985 §6.2 Step 4).
        let min_rtt = if warm.rack_min_rtt_us > 0 {
            warm.rack_min_rtt_us
        } else {
            hot.srtt_us.max(1_000)
        };
        let srtt = hot.srtt_us.max(min_rtt);

        let reordered = (warm.warm_flags & WARM_FLAG_REORDERED) != 0;
        let in_loss_or_dupacks = hot.dup_acks >= 3;
        if !reordered && in_loss_or_dupacks {
            warm.rack_reo_wnd_us = 0;
        } else if reordered {
            let mult = (self.reo_wnd_incr as u32).max(1);
            warm.rack_reo_wnd_us = ((min_rtt / 4).saturating_mul(mult)).min(srtt);
        } else {
            warm.rack_reo_wnd_us = min_rtt / 4;
        }

        self.prune_acked(new_una);
        rtt_sample_us
    }

    /// RFC 8985 §6.2 Step 5: Detect lost segments via RACK time threshold.
    ///
    /// Returns `(first_lost_range, next_reorder_timer_deadline_us)`.
    pub fn rack_detect_loss(
        &mut self,
        warm: &SackCubicRackRow,
        scoreboard: &SackScoreboard,
        snd_una: u32,
        now_us: u64,
    ) -> (Option<(u32, u32)>, Option<u64>) {
        if warm.rack_xmit_ts_us == 0 {
            return (None, None);
        }
        let reo_wnd = warm.rack_reo_wnd_us as u64;
        // A restored connection has the warm row but not this tracker's RACK.rtt yet.
        let rack_rtt = if self.rack_rtt_us > 0 {
            self.rack_rtt_us
        } else {
            warm.rack_min_rtt_us as u64
        };
        let mut first_lost: Option<(u32, u32)> = None;
        let mut earliest_wait: Option<u64> = None;

        for rec in &mut self.records {
            if seq_le(rec.seq_end, snd_una) || scoreboard.is_sacked(rec.seq_start, rec.seq_end) {
                continue;
            }
            // Only segments sent strictly before RACK.xmit_ts (or equal with smaller seq) can be lost.
            let sent_before_rack = rec.xmit_ts_us < warm.rack_xmit_ts_us
                || (rec.xmit_ts_us == warm.rack_xmit_ts_us
                    && seq_lt(rec.seq_end, warm.rack_end_seq));
            if !sent_before_rack {
                continue;
            }

            let due = rec.xmit_ts_us + rack_rtt + reo_wnd;
            if due <= now_us {
                rec.lost = true;
                let s = if seq_lt(rec.seq_start, snd_una) {
                    snd_una
                } else {
                    rec.seq_start
                };
                if first_lost.is_none() && seq_lt(s, rec.seq_end) {
                    first_lost = Some((s, rec.seq_end));
                }
            } else {
                earliest_wait = Some(earliest_wait.map_or(due, |prev: u64| prev.min(due)));
            }
        }

        (first_lost, earliest_wait)
    }

    /// Compute RFC 8985 §7.2 Tail Loss Probe (PTO) deadline in microseconds.
    pub fn compute_tlp_deadline(
        hot: &TcpHotRow,
        warm: &SackCubicRackRow,
        flight_size: u32,
        mss: u32,
        rto_deadline_us: u64,
        now_us: u64,
    ) -> u64 {
        if flight_size == 0 || (warm.warm_flags & WARM_FLAG_TLP_IN_FLIGHT) != 0 {
            return 0;
        }
        let srtt = hot.srtt_us as u64;
        let mut pto = if srtt > 0 {
            (srtt.saturating_mul(2)).max(TLP_MIN_PTO_US)
        } else {
            1_000_000 // 1s when no RTT measured yet
        };
        // RFC 8985 §7.2: if FlightSize == 1 segment, add WCDelAckT so we don't race delayed ACK.
        if flight_size <= mss {
            pto = pto.saturating_add(TLP_WCDELACK_US);
        }
        let deadline = now_us.saturating_add(pto);
        // Never fire TLP after RTO!
        if rto_deadline_us > 0 && deadline >= rto_deadline_us {
            0
        } else {
            deadline
        }
    }

    /// Return the last unacknowledged segment `[start, end)` to send as a TLP retransmit probe.
    pub fn last_unacked_range(&self, snd_una: u32, snd_nxt: u32, mss: u32) -> Option<(u32, u32)> {
        for rec in self.records.iter().rev() {
            if seq_gt(rec.seq_end, snd_una) {
                let s = if seq_lt(rec.seq_start, snd_una) {
                    snd_una
                } else {
                    rec.seq_start
                };
                if seq_lt(s, rec.seq_end) {
                    return Some((s, rec.seq_end));
                }
            }
        }
        if seq_gt(snd_nxt, snd_una) {
            let len = snd_nxt.wrapping_sub(snd_una).min(mss);
            let start = snd_nxt.wrapping_sub(len);
            Some((start, snd_nxt))
        } else {
            None
        }
    }
}

// ============================================================================
// RFC 4821 PLPMTUD (Black-Hole Detection & Upward Probing)
// ============================================================================

/// Handle ICMP Packet Too Big / Fragmentation Needed (`next_hop_mtu`).
///
/// Updates `warm.pmtu` safely within `[min_mtu, link_mtu]` and returns the new effective MSS.
pub fn on_icmp_ptb(
    warm: &mut SackCubicRackRow,
    ip_version: u8,
    next_hop_mtu: u32,
    link_mtu: u32,
    opt_overhead: u32,
) -> Option<u16> {
    let min_mtu = if ip_version == 4 { 576 } else { 1280 };
    let hdr_len = if ip_version == 4 { 40 } else { 60 };
    let clamped = next_hop_mtu.clamp(min_mtu, link_mtu.max(min_mtu));
    if warm.pmtu == 0 || clamped < warm.pmtu {
        warm.pmtu = clamped;
        warm.plpmtu_state = PLPMTUD_STATE_SEARCHING;
        warm.plpmtu_probe_size = 0;
        warm.plpmtu_probes = 0;
        let mss = clamped
            .saturating_sub(hdr_len + opt_overhead)
            .max(if ip_version == 4 {
                PLPMTUD_BASE_MSS_V4 as u32
            } else {
                PLPMTUD_BASE_MSS_V6 as u32
            });
        return Some(mss as u16);
    }
    None
}

/// RFC 4821 black-hole detection on consecutive RTOs: drops effective MSS to base safe floor
/// (`536` for IPv4 / `1220` for IPv6) and enters `PLPMTUD_STATE_SEARCHING`.
pub fn on_rto_blackhole_check(
    warm: &mut SackCubicRackRow,
    ip_version: u8,
    current_mss: u16,
) -> Option<u16> {
    let base_mss = if ip_version == 4 {
        PLPMTUD_BASE_MSS_V4
    } else {
        PLPMTUD_BASE_MSS_V6
    };
    let hdr_len = if ip_version == 4 { 40u32 } else { 60u32 };
    if warm.rto_count >= PLPMTUD_BLACKHOLE_RTO_THRESH && current_mss > base_mss {
        warm.pmtu = (base_mss as u32) + hdr_len;
        warm.plpmtu_state = PLPMTUD_STATE_SEARCHING;
        warm.plpmtu_probe_size = 0;
        warm.plpmtu_probes = 0;
        return Some(base_mss);
    }
    None
}

/// Attempt to select the next upward PLPMTUD probe MSS (binary midpoint toward `max_mss`).
pub fn next_plpmtu_probe_mss(
    warm: &mut SackCubicRackRow,
    current_mss: u16,
    max_mss: u16,
) -> Option<u16> {
    if warm.plpmtu_state != PLPMTUD_STATE_SEARCHING || current_mss >= max_mss {
        return None;
    }
    if warm.plpmtu_probe_size != 0 {
        return Some(warm.plpmtu_probe_size);
    }
    let gap = max_mss.saturating_sub(current_mss);
    if gap < 32 {
        warm.plpmtu_state = PLPMTUD_STATE_COMPLETE;
        return None;
    }
    let probe = current_mss + gap / 2;
    warm.plpmtu_probe_size = probe;
    warm.plpmtu_probes = 1;
    Some(probe)
}

/// Confirm an acknowledged PLPMTUD probe, raising `pmtu` to the probed size.
pub fn on_plpmtu_probe_acked(
    warm: &mut SackCubicRackRow,
    ip_version: u8,
    max_mss: u16,
) -> Option<u16> {
    let probe = warm.plpmtu_probe_size;
    if probe == 0 {
        return None;
    }
    let hdr_len = if ip_version == 4 { 40u32 } else { 60u32 };
    warm.pmtu = (probe as u32) + hdr_len;
    warm.plpmtu_probe_size = 0;
    warm.plpmtu_probes = 0;
    if probe + 32 >= max_mss {
        warm.plpmtu_state = PLPMTUD_STATE_COMPLETE;
    }
    Some(probe)
}

#[cfg(test)]
#[path = "rack_test.rs"]
mod tests;
