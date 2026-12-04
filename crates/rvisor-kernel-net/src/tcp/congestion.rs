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
#[path = "congestion_test.rs"]
mod tests;
