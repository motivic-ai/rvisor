use std::fmt::Write as _;
use std::path::PathBuf;

/// Default FD counts measured by `rvisor-bench cutover`.
pub const DEFAULT_FD_COUNTS: &[usize] = &[1, 16, 64, 256];

/// Default measured iterations per FD count.
pub const DEFAULT_ITERS: usize = 10;

/// Default unmeasured warm-up iterations per FD count.
pub const DEFAULT_WARMUP: usize = 1;

/// Configuration for [`run_cutover_benchmark`](super::run_cutover_benchmark).
#[derive(Clone, Debug)]
pub struct CutoverBenchConfig {
    /// Active sandbox control-socket FD counts to benchmark.
    pub fd_counts: Vec<usize>,
    /// Measured iterations per FD count and mechanism.
    pub iters: usize,
    /// Unmeasured warm-up iterations per FD count and mechanism.
    pub warmup: usize,
    /// Path to the `rvisor-bench` binary for spawning internal helper modes.
    /// Defaults to [`std::env::current_exe()`].
    pub helper_bin: Option<PathBuf>,
}

impl Default for CutoverBenchConfig {
    fn default() -> Self {
        Self {
            fd_counts: DEFAULT_FD_COUNTS.to_vec(),
            iters: DEFAULT_ITERS,
            warmup: DEFAULT_WARMUP,
            helper_bin: None,
        }
    }
}

/// Summary statistics over a set of latency samples.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LatencyStats {
    pub min: f64,
    pub p50: f64,
    pub p95: f64,
    pub max: f64,
}

impl LatencyStats {
    /// Computes min / p50 / p95 / max from a non-empty slice of samples.
    pub fn from_samples(samples: &[f64]) -> Result<Self, String> {
        if samples.is_empty() {
            return Err("cannot compute latency stats from empty sample set".into());
        }
        let mut sorted = samples.to_vec();
        sorted.sort_by(|a, b| a.total_cmp(b));
        let n = sorted.len();
        let min = sorted[0];
        let max = sorted[n - 1];
        let p50 = if n % 2 == 1 {
            sorted[n / 2]
        } else {
            0.5 * (sorted[n / 2 - 1] + sorted[n / 2])
        };
        let p95_idx = ((n as f64 * 0.95).ceil() as usize)
            .saturating_sub(1)
            .min(n - 1);
        let p95 = sorted[p95_idx];
        Ok(Self { min, p50, p95, max })
    }
}

/// Single-iteration measurement returned by [`run_single_scm_cutover`](super::run_single_scm_cutover) or [`run_single_exec_cutover`](super::run_single_exec_cutover).
#[derive(Clone, Copy, Debug)]
pub struct SingleCutoverSample {
    /// End-to-end cutover wall time in milliseconds.
    pub total_cutover_ms: f64,
    /// Exact blackout pause (Blue freeze -> Green first live ping received on all `N` FDs) in microseconds.
    pub quiesce_pause_us: f64,
    /// Serialized worker state envelope size in bytes.
    pub state_bytes: usize,
    /// Number of `SCM_RIGHTS` batches required (for SCM_RIGHTS path; 0 for execve).
    pub scm_batches: usize,
    /// Whether Blue stays alive until Green ACKs (enabling instant lossless rollback).
    pub rollback_ready: bool,
}

/// Aggregated comparison row for one FD count `N`.
#[derive(Clone, Debug)]
pub struct CutoverRow {
    pub fds: usize,
    pub scm_batches: usize,
    pub state_bytes: usize,
    pub scm_total_ms: LatencyStats,
    pub scm_quiesce_us: LatencyStats,
    pub scm_rollback_ready: bool,
    pub exec_total_ms: LatencyStats,
    pub exec_quiesce_us: LatencyStats,
    pub exec_rollback_ready: bool,
}

/// Full benchmark report for `rvisor-bench cutover`.
#[derive(Clone, Debug)]
pub struct CutoverReport {
    pub binary_version: String,
    pub host: String,
    pub iters: usize,
    pub warmup: usize,
    pub max_fds_per_scm_msg: usize,
    pub rows: Vec<CutoverRow>,
}

impl CutoverReport {
    /// Formats a clean Markdown comparison table.
    pub fn format_table(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "=== rvisor live-worker upgrade cutover benchmark (SCM_RIGHTS vs execve+memfd) ==="
        );
        let _ = writeln!(
            out,
            "host: {} | binary_version: {} | iters={} warmup={} | SCM_RIGHTS batch_limit={} (Linux SCM_MAX_FD=253)",
            self.host, self.binary_version, self.iters, self.warmup, self.max_fds_per_scm_msg
        );
        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "| FDs | SCM batches | State | Mechanism | total_cutover_ms (min / p50 / p95 / max) | quiesce_pause_us (min / p50 / p95 / max) | Rollback |"
        );
        let _ = writeln!(out, "|---:|---:|---:|---|---:|---:|---|");
        for row in &self.rows {
            let _ = writeln!(
                out,
                "| {} | {} | {} B | SCM_RIGHTS (side-by-side) | {:.2} / {:.2} / {:.2} / {:.2} | {:.1} / {:.1} / {:.1} / {:.1} | {} |",
                row.fds,
                row.scm_batches,
                row.state_bytes,
                row.scm_total_ms.min,
                row.scm_total_ms.p50,
                row.scm_total_ms.p95,
                row.scm_total_ms.max,
                row.scm_quiesce_us.min,
                row.scm_quiesce_us.p50,
                row.scm_quiesce_us.p95,
                row.scm_quiesce_us.max,
                if row.scm_rollback_ready {
                    "instant (Blue alive until ACK)"
                } else {
                    "none"
                }
            );
            let _ = writeln!(
                out,
                "| {} | n/a | {} B | execve + memfd (in-place) | {:.2} / {:.2} / {:.2} / {:.2} | {:.1} / {:.1} / {:.1} / {:.1} | {} |",
                row.fds,
                row.state_bytes,
                row.exec_total_ms.min,
                row.exec_total_ms.p50,
                row.exec_total_ms.p95,
                row.exec_total_ms.max,
                row.exec_quiesce_us.min,
                row.exec_quiesce_us.p50,
                row.exec_quiesce_us.p95,
                row.exec_quiesce_us.max,
                if row.exec_rollback_ready {
                    "instant"
                } else {
                    "none (Blue replaced before Green starts)"
                }
            );
        }
        let _ = writeln!(out);
        let _ = writeln!(out, "Quiesce blackout ratio (execve p50 / SCM_RIGHTS p50):");
        for row in &self.rows {
            let ratio = if row.scm_quiesce_us.p50 > 0.0 {
                row.exec_quiesce_us.p50 / row.scm_quiesce_us.p50
            } else {
                0.0
            };
            let _ = writeln!(
                out,
                "  fds={:<4} scm_quiesce_p50={:>7.1} us | execve_quiesce_p50={:>7.1} us | ratio={:.2}x",
                row.fds, row.scm_quiesce_us.p50, row.exec_quiesce_us.p50, ratio
            );
        }
        out
    }

    /// Formats a compact JSON report with min/p50/p95/max for every FD count and mechanism.
    pub fn format_json(&self) -> String {
        let mut out = String::new();
        let _ = write!(
            out,
            "{{\"benchmark\":\"cutover\",\"binary_version\":\"{}\",\"host\":\"{}\",\"iters\":{},\"warmup\":{},\"max_fds_per_scm_msg\":{},\"rows\":[",
            json_escape(&self.binary_version),
            json_escape(&self.host),
            self.iters,
            self.warmup,
            self.max_fds_per_scm_msg
        );
        for (idx, row) in self.rows.iter().enumerate() {
            if idx > 0 {
                out.push(',');
            }
            let _ = write!(
                out,
                "{{\"fds\":{},\"scm_batches\":{},\"state_bytes\":{},\
                 \"scm_rights\":{{\"total_cutover_ms\":{},\"quiesce_pause_us\":{},\"rollback_ready\":{}}},\
                 \"execve_memfd\":{{\"total_cutover_ms\":{},\"quiesce_pause_us\":{},\"rollback_ready\":{}}}}}",
                row.fds,
                row.scm_batches,
                row.state_bytes,
                format_stats_json(row.scm_total_ms),
                format_stats_json(row.scm_quiesce_us),
                row.scm_rollback_ready,
                format_stats_json(row.exec_total_ms),
                format_stats_json(row.exec_quiesce_us),
                row.exec_rollback_ready,
            );
        }
        out.push_str("]}");
        out
    }
}

fn format_stats_json(s: LatencyStats) -> String {
    format!(
        "{{\"min\":{:.3},\"p50\":{:.3},\"p95\":{:.3},\"max\":{:.3}}}",
        s.min, s.p50, s.p95, s.max
    )
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}
