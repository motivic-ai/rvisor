//! TCP congestion control algorithms: RFC 8312 CUBIC (default) and RFC 5681 NewReno,
//! selectable per-connection via `TCP_CONGESTION`.

use crate::tcp::columns::{
    CongestionAlgo, SackCubicRackRow, TcpHotRow, WARM_FLAG_FAST_CONV, seq_ge, seq_le,
};

/// RFC 8312 CUBIC multiplicative decrease factor `beta_cubic = 0.7` (7/10).
const CUBIC_BETA_NUM: f64 = 0.7;
/// RFC 8312 CUBIC scaling constant `C = 0.4`.
const CUBIC_C: f64 = 0.4;
/// Initial congestion window in segments (RFC 6928 IW10).
pub const INITIAL_CWND_SEGS: u32 = 10;

/// RFC 9406 HyStart++ standard minimum RTT-increase threshold (4 ms).
pub const HYSTART_MIN_RTT_THRESH_US: u32 = 4_000;
/// RFC 9406 HyStart++ maximum RTT-increase threshold (16 ms).
pub const HYSTART_MAX_RTT_THRESH_US: u32 = 16_000;
/// RFC 9406 HyStart++ minimum RTT samples per round before detecting delay increase.
pub const HYSTART_N_RTT_SAMPLE: u8 = 8;
/// RFC 9406 HyStart++ Conservative Slow Start (CSS) growth divisor.
pub const HYSTART_CSS_GROWTH_DIVISOR: u32 = 4;
/// RFC 9406 HyStart++ maximum rounds spent in Conservative Slow Start before entering CA.
pub const HYSTART_CSS_ROUNDS: u8 = 5;
/// Number of slow-start RTT probes tracked per connection.
const HYSTART_PROBE_RING: usize = 16;

/// RFC 9406 HyStart++ per-connection slow-start state.
///
/// Held inside `Option<Box<HyStartState>>` on `AuxConnState` so steady-state and idle
/// connections pay zero extra heap memory and zero hot-path overhead once slow start exits.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct HyStartState {
    /// Whether a round is currently being tracked (`window_end` is valid).
    pub round_active: bool,
    /// Sequence number (`snd_nxt`) marking the end of the current RTT round.
    pub window_end: u32,
    /// Minimum RTT observed in the previous round (microseconds; 0 = unset).
    pub last_round_min_rtt_us: u32,
    /// Minimum RTT observed in the current round (microseconds; 0 = unset).
    pub current_round_min_rtt_us: u32,
    /// Number of RTT samples collected in the current round.
    pub rtt_sample_count: u8,
    /// Whether the connection is currently in Conservative Slow Start (CSS).
    pub in_css: bool,
    /// Baseline min RTT recorded when entering CSS (microseconds).
    pub css_baseline_min_rtt_us: u32,
    /// Number of rounds completed in CSS.
    pub css_rounds: u8,
    /// Circular buffer of `(seq_end, xmit_ts_us)` probes for microsecond RTT sampling
    /// when `flight > SentSegTracker::MAX_SENT_RECORDS`.
    probes: [(u32, u64); HYSTART_PROBE_RING],
    probe_head: u8,
    probe_len: u8,
    next_probe_seq: u32,
}

impl HyStartState {
    /// Record an evenly-spaced transmit timestamp probe while in slow start.
    #[inline]
    pub fn record_send(&mut self, seq_end: u32, cwnd: u32, now_us: u64) {
        if (self.probe_len as usize) >= HYSTART_PROBE_RING {
            return;
        }
        if self.probe_len == 0 || seq_ge(seq_end, self.next_probe_seq) {
            let tail = (self.probe_head as usize + self.probe_len as usize) % HYSTART_PROBE_RING;
            self.probes[tail] = (seq_end, now_us);
            self.probe_len += 1;
            let step = (cwnd / HYSTART_PROBE_RING as u32).max(1);
            self.next_probe_seq = seq_end.wrapping_add(step);
        }
    }

    /// Consume probes acknowledged by `ack` and return the newest microsecond RTT sample.
    #[inline]
    pub fn sample_probe_rtt(&mut self, ack: u32, now_us: u64) -> Option<u32> {
        let mut rtt: Option<u32> = None;
        while self.probe_len > 0 {
            let head = self.probe_head as usize;
            let (seq_end, xmit_us) = self.probes[head];
            if !seq_le(seq_end, ack) {
                break;
            }
            self.probe_head = ((head + 1) % HYSTART_PROBE_RING) as u8;
            self.probe_len -= 1;
            let sample = now_us.saturating_sub(xmit_us);
            if sample > 0 {
                rtt = Some(sample.min(u32::MAX as u64) as u32);
            }
        }
        rtt
    }

    /// Update RFC 9406 HyStart++ round boundaries, CSS entry/revert, and CSS-to-CA exit.
    ///
    /// Called on new-data ACKs while `hot.cwnd < hot.ssthresh` and not in loss recovery.
    #[inline]
    pub fn on_ack_rtt(&mut self, hot: &mut TcpHotRow, rtt_us: Option<u32>, min_rtt_thresh_us: u32) {
        if min_rtt_thresh_us == 0 || hot.cwnd >= hot.ssthresh {
            return;
        }

        // Round boundary tracking (RFC 9406 §4.2).
        if !self.round_active {
            self.round_active = true;
            self.window_end = hot.snd_nxt;
            self.last_round_min_rtt_us = 0;
            self.current_round_min_rtt_us = 0;
            self.rtt_sample_count = 0;
        } else if seq_ge(hot.snd_una, self.window_end) {
            self.last_round_min_rtt_us = self.current_round_min_rtt_us;
            self.current_round_min_rtt_us = 0;
            self.rtt_sample_count = 0;
            self.window_end = hot.snd_nxt;
            if self.in_css {
                self.css_rounds = self.css_rounds.saturating_add(1);
                if self.css_rounds >= HYSTART_CSS_ROUNDS {
                    // RFC 9406 §4.2: exit CSS into Congestion Avoidance.
                    hot.ssthresh = hot.cwnd;
                    self.in_css = false;
                    self.round_active = false;
                    return;
                }
            }
        }

        // Per-round minimum RTT tracking and delay-increase detection.
        let Some(rtt) = rtt_us.filter(|&r| r > 0) else {
            return;
        };
        if self.current_round_min_rtt_us == 0 || rtt < self.current_round_min_rtt_us {
            self.current_round_min_rtt_us = rtt;
        }
        self.rtt_sample_count = self.rtt_sample_count.saturating_add(1);

        if !self.in_css {
            if self.rtt_sample_count >= HYSTART_N_RTT_SAMPLE && self.last_round_min_rtt_us > 0 {
                let rtt_thresh = (self.last_round_min_rtt_us / 8)
                    .min(HYSTART_MAX_RTT_THRESH_US)
                    .max(min_rtt_thresh_us);
                if self.current_round_min_rtt_us
                    >= self.last_round_min_rtt_us.saturating_add(rtt_thresh)
                {
                    self.in_css = true;
                    self.css_baseline_min_rtt_us = self.current_round_min_rtt_us;
                    self.css_rounds = 0;
                }
            }
        } else if self.rtt_sample_count >= HYSTART_N_RTT_SAMPLE
            && self.current_round_min_rtt_us < self.css_baseline_min_rtt_us
        {
            // RFC 9406 §4.2: delay increase was transient; revert to standard slow start.
            self.in_css = false;
            self.css_baseline_min_rtt_us = 0;
            self.css_rounds = 0;
        }
    }
}

/// Snapshot of pre-recovery congestion state used to undo spurious loss recovery
/// (Eifel / D-SACK undo).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct PriorCongestionState {
    pub valid: bool,
    pub cwnd: u32,
    pub ssthresh: u32,
    pub cubic_w_max: u32,
    pub cubic_w_last_max: u32,
}

/// RFC 6937 proportional rate reduction over one fast recovery.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct Prr {
    /// Flight when the recovery began.
    pub recover_fs: u32,
    pub delivered: u32,
    /// Bytes sent (new or retransmitted) since the recovery began.
    pub out: u32,
}

impl Prr {
    /// `cwnd` after an ACK that delivered `delivered` bytes: recovery sends `ssthresh /
    /// recover_fs` of what has been delivered, and once `pipe` is at or below `ssthresh` no
    /// more than one segment beyond what this ACK delivered (PRR-SSRB).
    pub fn cwnd(&mut self, delivered: u32, pipe: u32, ssthresh: u32, mss: u32) -> u32 {
        self.delivered = self.delivered.saturating_add(delivered);
        let out = i64::from(self.out);
        let sndcnt = if pipe > ssthresh {
            let target = (u64::from(self.delivered) * u64::from(ssthresh))
                .div_ceil(u64::from(self.recover_fs.max(1)));
            target as i64 - out
        } else {
            let limit =
                (i64::from(self.delivered) - out).max(i64::from(delivered)) + i64::from(mss);
            (i64::from(ssthresh) - i64::from(pipe)).min(limit)
        };
        pipe.saturating_add(sndcnt.clamp(0, i64::from(u32::MAX)) as u32)
    }
}

/// Update congestion window upon receiving new acknowledged bytes (`acked_bytes > 0`).
#[inline]
pub fn on_ack(
    algo: CongestionAlgo,
    hot: &mut TcpHotRow,
    warm: &mut SackCubicRackRow,
    acked_bytes: u32,
    mss: u32,
    now_us: u64,
    in_css: bool,
) {
    let mss = mss.max(1);
    if hot.cwnd < hot.ssthresh {
        // Slow start (RFC 5681 / RFC 8312 §4.1 / RFC 9406 §4.2 CSS):
        // increase cwnd by acked bytes (capped at 2*MSS per ACK for ABC), divided by
        // HYSTART_CSS_GROWTH_DIVISOR while in Conservative Slow Start.
        let mut inc = acked_bytes.min(mss.saturating_mul(2));
        if in_css {
            inc /= HYSTART_CSS_GROWTH_DIVISOR;
        }
        hot.cwnd = hot.cwnd.saturating_add(inc);
        return;
    }

    match algo {
        CongestionAlgo::NewReno => newreno_congestion_avoidance(hot, warm, acked_bytes, mss),
        CongestionAlgo::Cubic => cubic_congestion_avoidance(hot, warm, acked_bytes, mss, now_us),
    }
}

/// Handle packet loss detected via Fast Recovery / SACK / RACK (non-RTO).
pub fn on_loss(
    algo: CongestionAlgo,
    hot: &mut TcpHotRow,
    warm: &mut SackCubicRackRow,
    mss: u32,
    now_us: u64,
    prior: &mut PriorCongestionState,
) {
    let mss = mss.max(1);
    *prior = PriorCongestionState {
        valid: true,
        cwnd: hot.cwnd,
        ssthresh: hot.ssthresh,
        cubic_w_max: warm.cubic_w_max,
        cubic_w_last_max: warm.cubic_w_last_max,
    };

    match algo {
        CongestionAlgo::NewReno => {
            let half = (hot.cwnd / 2).max(mss.saturating_mul(2));
            hot.ssthresh = half;
            hot.cwnd = half;
        }
        CongestionAlgo::Cubic => {
            let cwnd_segs = (hot.cwnd / mss).max(2);
            let fast_conv = (warm.warm_flags & WARM_FLAG_FAST_CONV) != 0;
            // RFC 8312 §4.6 Fast Convergence:
            let w_max = if fast_conv && cwnd_segs < warm.cubic_w_last_max {
                warm.cubic_w_last_max = cwnd_segs;
                ((cwnd_segs as f64) * (1.0 + CUBIC_BETA_NUM) / 2.0) as u32
            } else {
                warm.cubic_w_last_max = cwnd_segs;
                cwnd_segs
            };
            warm.cubic_w_max = w_max.max(2);
            warm.cubic_origin_point = warm.cubic_w_max;
            warm.cubic_epoch_start_us = 0; // Reset epoch; starts on first ACK after recovery
            warm.cubic_ack_cnt = 0;
            // K = cbrt(W_max * (1 - beta) / C) seconds
            let k_sec = ((warm.cubic_w_max as f64) * (1.0 - CUBIC_BETA_NUM) / CUBIC_C).cbrt();
            warm.cubic_k_us = (k_sec * 1_000_000.0) as u32;

            let new_segs = ((cwnd_segs as f64) * CUBIC_BETA_NUM).floor() as u32;
            let new_cwnd = new_segs.max(2).saturating_mul(mss);
            hot.ssthresh = new_cwnd;
            hot.cwnd = new_cwnd;
            let _ = now_us;
        }
    }
}

/// Handle Retransmission Timeout (RTO): collapse `cwnd` to 1 MSS and update `ssthresh`.
pub fn on_rto(
    algo: CongestionAlgo,
    hot: &mut TcpHotRow,
    warm: &mut SackCubicRackRow,
    mss: u32,
    prior: &mut PriorCongestionState,
) {
    let mss = mss.max(1);
    if !prior.valid {
        *prior = PriorCongestionState {
            valid: true,
            cwnd: hot.cwnd,
            ssthresh: hot.ssthresh,
            cubic_w_max: warm.cubic_w_max,
            cubic_w_last_max: warm.cubic_w_last_max,
        };
    }

    match algo {
        CongestionAlgo::NewReno => {
            hot.ssthresh = (hot.cwnd / 2).max(mss.saturating_mul(2));
        }
        CongestionAlgo::Cubic => {
            let cwnd_segs = (hot.cwnd / mss).max(2);
            warm.cubic_w_max = cwnd_segs;
            warm.cubic_w_last_max = cwnd_segs;
            warm.cubic_epoch_start_us = 0;
            warm.cubic_ack_cnt = 0;
            hot.ssthresh = (((cwnd_segs as f64) * CUBIC_BETA_NUM) as u32)
                .max(2)
                .saturating_mul(mss);
        }
    }
    hot.cwnd = mss;
}

/// Undo congestion reduction when D-SACK or Eifel timestamps prove recovery was spurious.
pub fn undo_spurious_loss(
    hot: &mut TcpHotRow,
    warm: &mut SackCubicRackRow,
    prior: &mut PriorCongestionState,
) -> bool {
    if !prior.valid {
        return false;
    }
    hot.cwnd = hot.cwnd.max(prior.cwnd);
    hot.ssthresh = hot.ssthresh.max(prior.ssthresh);
    warm.cubic_w_max = warm.cubic_w_max.max(prior.cubic_w_max);
    warm.cubic_w_last_max = warm.cubic_w_last_max.max(prior.cubic_w_last_max);
    prior.valid = false;
    true
}

fn newreno_congestion_avoidance(
    hot: &mut TcpHotRow,
    warm: &mut SackCubicRackRow,
    acked_bytes: u32,
    mss: u32,
) {
    // Accumulate acked bytes in cubic_ack_cnt; increase cwnd by 1 MSS per cwnd bytes ACKed.
    warm.cubic_ack_cnt = warm.cubic_ack_cnt.saturating_add(acked_bytes);
    while warm.cubic_ack_cnt >= hot.cwnd.max(mss) {
        warm.cubic_ack_cnt -= hot.cwnd.max(mss);
        hot.cwnd = hot.cwnd.saturating_add(mss);
    }
}

fn cubic_congestion_avoidance(
    hot: &mut TcpHotRow,
    warm: &mut SackCubicRackRow,
    acked_bytes: u32,
    mss: u32,
    now_us: u64,
) {
    let cwnd_segs = (hot.cwnd / mss).max(1);
    if warm.cubic_epoch_start_us == 0 {
        warm.cubic_epoch_start_us = now_us.max(1);
        warm.cubic_ack_cnt = acked_bytes;
        if warm.cubic_w_max <= cwnd_segs {
            warm.cubic_k_us = 0;
            warm.cubic_origin_point = cwnd_segs;
        } else {
            let delta = (warm.cubic_w_max - cwnd_segs) as f64;
            let k_sec = (delta / CUBIC_C).cbrt();
            warm.cubic_k_us = (k_sec * 1_000_000.0) as u32;
            warm.cubic_origin_point = warm.cubic_w_max;
        }
    } else {
        warm.cubic_ack_cnt = warm.cubic_ack_cnt.saturating_add(acked_bytes);
    }

    let elapsed_us = now_us.saturating_sub(warm.cubic_epoch_start_us);
    let rtt_us = (hot.srtt_us as u64).max(1_000);
    // RFC 8312 §4.7: t = elapsed + RTT (lookahead target)
    let t_sec = (elapsed_us + rtt_us) as f64 / 1_000_000.0;
    let k_sec = warm.cubic_k_us as f64 / 1_000_000.0;
    let diff = t_sec - k_sec;
    let w_cubic = CUBIC_C * diff * diff * diff + (warm.cubic_origin_point as f64);

    // RFC 8312 §4.2 TCP-friendly region:
    // W_est(t) = W_max * beta + [3 * (1 - beta) / (1 + beta)] * (t / RTT)
    let elapsed_sec = elapsed_us as f64 / 1_000_000.0;
    let rtt_sec = rtt_us as f64 / 1_000_000.0;
    let alpha = 3.0 * (1.0 - CUBIC_BETA_NUM) / (1.0 + CUBIC_BETA_NUM);
    let w_est = (warm.cubic_w_max as f64) * CUBIC_BETA_NUM + alpha * (elapsed_sec / rtt_sec);

    let target = w_cubic.max(w_est);
    let cwnd_f = cwnd_segs as f64;
    if target > cwnd_f {
        // Increase cwnd by (target - cwnd) / cwnd per ACKed segment.
        let cnt_segs = (cwnd_f / (target - cwnd_f)).max(1.0);
        let threshold_bytes = ((cnt_segs * (mss as f64)) as u32).max(mss);
        if warm.cubic_ack_cnt >= threshold_bytes {
            let steps = (warm.cubic_ack_cnt / threshold_bytes).min(cwnd_segs);
            warm.cubic_ack_cnt %= threshold_bytes;
            hot.cwnd = hot.cwnd.saturating_add(steps.saturating_mul(mss));
        }
    } else {
        // Convex/steady guard: conservative 1 MSS per 100*cwnd bytes.
        let threshold_bytes = hot.cwnd.saturating_mul(100).max(mss);
        if warm.cubic_ack_cnt >= threshold_bytes {
            warm.cubic_ack_cnt -= threshold_bytes;
            hot.cwnd = hot.cwnd.saturating_add(mss);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cubic_and_newreno_evolution_and_undo() {
        let mss = 1460u32;
        let mut hot = TcpHotRow {
            cwnd: 20 * mss,
            ssthresh: 100 * mss,
            srtt_us: 20_000,
            ..Default::default()
        };
        let mut warm = SackCubicRackRow {
            warm_flags: WARM_FLAG_FAST_CONV,
            ..Default::default()
        };
        let mut prior = PriorCongestionState::default();

        // Slow start grows cwnd.
        on_ack(
            CongestionAlgo::Cubic,
            &mut hot,
            &mut warm,
            mss,
            mss,
            100_000,
            false,
        );
        assert_eq!(hot.cwnd, 21 * mss);

        // Loss reduces cwnd to ~0.7 * cwnd (14 * mss).
        on_loss(
            CongestionAlgo::Cubic,
            &mut hot,
            &mut warm,
            mss,
            200_000,
            &mut prior,
        );
        assert_eq!(hot.cwnd, 14 * mss);
        assert_eq!(hot.ssthresh, 14 * mss);
        assert_eq!(warm.cubic_w_max, 21);

        // Spurious loss undo restores 21 * mss.
        assert!(undo_spurious_loss(&mut hot, &mut warm, &mut prior));
        assert_eq!(hot.cwnd, 21 * mss);

        // NewReno halves cwnd on loss and grows ~1 MSS per RTT in congestion avoidance.
        let mut hot_r = TcpHotRow {
            cwnd: 20 * mss,
            ssthresh: 20 * mss,
            srtt_us: 20_000,
            ..Default::default()
        };
        let mut warm_r = SackCubicRackRow::default();
        on_loss(
            CongestionAlgo::NewReno,
            &mut hot_r,
            &mut warm_r,
            mss,
            200_000,
            &mut prior,
        );
        assert_eq!(hot_r.cwnd, 10 * mss);
        for i in 0..10 {
            on_ack(
                CongestionAlgo::NewReno,
                &mut hot_r,
                &mut warm_r,
                mss,
                mss,
                300_000 + i * 1_000,
                false,
            );
        }
        assert_eq!(hot_r.cwnd, 11 * mss);
    }

    #[test]
    fn hystart_css_entry_growth_revert_and_ca_exit() {
        let mss = 1460u32;
        let mut hot = TcpHotRow {
            cwnd: 20 * mss,
            ssthresh: u32::MAX,
            snd_una: 1000,
            snd_nxt: 2000,
            ..Default::default()
        };
        let mut warm = SackCubicRackRow::default();
        let mut hs = HyStartState::default();

        // Round 1: establish baseline min RTT = 10_000 us (10 ms).
        for i in 0..HYSTART_N_RTT_SAMPLE {
            hot.snd_una = 1000 + u32::from(i) * 100;
            hs.on_ack_rtt(
                &mut hot,
                Some(10_000 + u32::from(i) * 100),
                HYSTART_MIN_RTT_THRESH_US,
            );
        }
        assert!(!hs.in_css);

        // Round 2: advance snd_una past window_end (2000), RTT rises by 5 ms (>= 4 ms floor).
        hot.snd_una = 2000;
        hot.snd_nxt = 4000;
        for i in 0..HYSTART_N_RTT_SAMPLE {
            hot.snd_una = 2000 + u32::from(i) * 100;
            hs.on_ack_rtt(&mut hot, Some(15_000), HYSTART_MIN_RTT_THRESH_US);
        }
        assert!(
            hs.in_css,
            "should enter CSS after N_RTT_SAMPLE elevated RTTs"
        );
        assert_eq!(hs.css_baseline_min_rtt_us, 15_000);

        // In CSS, cwnd grows by acked / CSS_GROWTH_DIVISOR (1/4).
        let before = hot.cwnd;
        on_ack(
            CongestionAlgo::Cubic,
            &mut hot,
            &mut warm,
            mss,
            mss,
            50_000,
            hs.in_css,
        );
        assert_eq!(hot.cwnd, before + mss / HYSTART_CSS_GROWTH_DIVISOR);

        // Round 3: RTT drops back below css_baseline_min_rtt_us -> revert to standard slow start.
        hot.snd_una = 4000;
        hot.snd_nxt = 6000;
        for i in 0..HYSTART_N_RTT_SAMPLE {
            hot.snd_una = 4000 + u32::from(i) * 100;
            hs.on_ack_rtt(&mut hot, Some(12_000), HYSTART_MIN_RTT_THRESH_US);
        }
        assert!(
            !hs.in_css,
            "should revert to standard slow start when RTT drops"
        );

        // Round 4: RTT jumps again (+5 ms over 12 ms -> 17 ms) -> re-enter CSS.
        hot.snd_una = 6000;
        hot.snd_nxt = 8000;
        for i in 0..HYSTART_N_RTT_SAMPLE {
            hot.snd_una = 6000 + u32::from(i) * 100;
            hs.on_ack_rtt(&mut hot, Some(17_000), HYSTART_MIN_RTT_THRESH_US);
        }
        assert!(hs.in_css);

        // Advance through HYSTART_CSS_ROUNDS (5) rounds with elevated RTT -> exit to CA.
        for r in 0..HYSTART_CSS_ROUNDS {
            let base = 8000 + u32::from(r) * 2000;
            hot.snd_una = base;
            hot.snd_nxt = base + 2000;
            hs.on_ack_rtt(&mut hot, Some(18_000), HYSTART_MIN_RTT_THRESH_US);
        }
        assert!(!hs.in_css);
        assert_eq!(
            hot.ssthresh, hot.cwnd,
            "should exit CSS into CA with ssthresh = cwnd"
        );
    }

    #[test]
    fn hystart_probe_ring_samples_microsecond_rtt() {
        let mut hs = HyStartState::default();
        for i in 1..=20u32 {
            hs.record_send(i * 1460, 16 * 1460, u64::from(i) * 100);
        }
        // First 16 probes stored; acknowledging up to 4*1460 yields RTT for probe 4.
        let rtt = hs.sample_probe_rtt(4 * 1460, 4 * 100 + 250);
        assert_eq!(rtt, Some(250));
        // More probes can now be recorded after freeing slots.
        hs.record_send(21 * 1460, 16 * 1460, 2100);
        let rtt2 = hs.sample_probe_rtt(21 * 1460, 2100 + 375);
        assert_eq!(rtt2, Some(375));
    }
}
