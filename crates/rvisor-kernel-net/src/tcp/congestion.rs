//! TCP congestion control algorithms: RFC 8312 CUBIC (default) and RFC 5681 NewReno,
//! selectable per-connection via `TCP_CONGESTION`.

use crate::tcp::columns::{CongestionAlgo, SackCubicRackRow, TcpHotRow, WARM_FLAG_FAST_CONV};

/// RFC 8312 CUBIC multiplicative decrease factor `beta_cubic = 0.7` (7/10).
const CUBIC_BETA_NUM: f64 = 0.7;
/// RFC 8312 CUBIC scaling constant `C = 0.4`.
const CUBIC_C: f64 = 0.4;
/// Initial congestion window in segments (RFC 6928 IW10).
pub const INITIAL_CWND_SEGS: u32 = 10;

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
) {
    let mss = mss.max(1);
    if hot.cwnd < hot.ssthresh {
        // Slow start (RFC 5681 / RFC 8312 §4.1): increase cwnd by acked bytes (capped at 2*MSS per ACK for ABC).
        let inc = acked_bytes.min(mss.saturating_mul(2));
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
            );
        }
        assert_eq!(hot_r.cwnd, 11 * mss);
    }
}
