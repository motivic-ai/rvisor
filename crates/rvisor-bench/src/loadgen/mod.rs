//! Concurrent control-plane HTTP/1.1 load generator (`rvisor-bench loadgen`, Package N5).
//!
//! Submits distinct sandbox create requests with unique 16-byte `request_id`s
//! across concurrent worker threads, optionally injects deliberate retries
//! reusing prior `request_id`s to verify exact-once idempotency, optionally
//! terminates each created sandbox, and reports throughput, latency percentiles,
//! duplicates, and losses in human-readable and `--json` formats.

mod http;
mod runner;
#[cfg(test)]
mod tests;

use std::time::Duration;

pub use http::parse_job_id;
pub use runner::run_loadgen;

/// Job tier sent in `POST /v1/sandboxes` payloads.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub enum LoadgenTier {
    #[default]
    OnDemand,
    Spot,
}

impl LoadgenTier {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OnDemand => "on-demand",
            Self::Spot => "spot",
        }
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "on-demand" => Ok(Self::OnDemand),
            "spot" => Ok(Self::Spot),
            _ => Err(format!(
                "invalid --tier `{s}`: expected `on-demand` or `spot`"
            )),
        }
    }
}

/// Configuration for [`run_loadgen`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LoadgenConfig {
    /// Target API endpoint URL (e.g. `http://127.0.0.1:8080`).
    pub target: String,
    /// Number of distinct sandbox create requests to issue.
    pub requests: usize,
    /// Number of concurrent HTTP worker threads.
    pub concurrency: usize,
    /// Number of deliberate duplicate retry requests reusing prior `request_id`s.
    pub retries: usize,
    /// Whether to also issue `POST /v1/sandboxes/<id>/terminate` for each created sandbox.
    pub terminate: bool,
    /// Job tier (`on-demand` or `spot`) included in create payloads.
    pub tier: LoadgenTier,
    /// Per-operation TCP read/write timeout.
    pub timeout: Duration,
}

impl Default for LoadgenConfig {
    fn default() -> Self {
        Self {
            target: String::new(),
            requests: 100,
            concurrency: 4,
            retries: 0,
            terminate: false,
            tier: LoadgenTier::OnDemand,
            timeout: Duration::from_secs(10),
        }
    }
}

/// Completed load generator report.
#[derive(Clone, Debug, PartialEq)]
pub struct LoadgenReport {
    pub binary_version: String,
    pub target: String,
    pub tier: LoadgenTier,
    pub requests: usize,
    pub concurrency: usize,
    pub retries_sent: u64,
    pub retries_matched: u64,
    pub terminates_sent: u64,
    pub terminates_ok: u64,
    pub terminate_errors: u64,
    pub elapsed_ms: f64,
    pub creates_per_sec: f64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub max_ms: f64,
    pub duplicates: u64,
    pub losses: u64,
}

impl LoadgenReport {
    /// Format a concise human-readable summary.
    pub fn format_human(&self) -> String {
        let mut out = String::new();
        out.push_str("=== rvisor loadgen ===\n");
        out.push_str(&format!("binary_version   : {}\n", self.binary_version));
        out.push_str(&format!("target           : {}\n", self.target));
        out.push_str(&format!("tier             : {}\n", self.tier.as_str()));
        out.push_str(&format!(
            "requests         : {} (concurrency: {})\n",
            self.requests, self.concurrency
        ));
        out.push_str(&format!(
            "retries          : {} sent, {} matched\n",
            self.retries_sent, self.retries_matched
        ));
        if self.terminates_sent > 0 || self.terminate_errors > 0 {
            out.push_str(&format!(
                "terminates       : {} sent, {} ok, {} errors\n",
                self.terminates_sent, self.terminates_ok, self.terminate_errors
            ));
        }
        out.push_str(&format!("elapsed          : {:.2} ms\n", self.elapsed_ms));
        out.push_str(&format!("creates_per_sec  : {:.2}\n", self.creates_per_sec));
        out.push_str(&format!(
            "latency_ms       : p50={:.3}  p95={:.3}  p99={:.3}  max={:.3}\n",
            self.p50_ms, self.p95_ms, self.p99_ms, self.max_ms
        ));
        out.push_str(&format!("duplicates       : {}\n", self.duplicates));
        out.push_str(&format!("losses           : {}\n", self.losses));
        out
    }

    /// Format compact RFC 8259 JSON without external crates.
    pub fn format_json(&self) -> String {
        format!(
            "{{\"binary_version\":\"{}\",\"target\":\"{}\",\"tier\":\"{}\",\"requests\":{},\"concurrency\":{},\"retries_sent\":{},\"retries_matched\":{},\"terminates_sent\":{},\"terminates_ok\":{},\"terminate_errors\":{},\"elapsed_ms\":{:.3},\"creates_per_sec\":{:.3},\"p50_ms\":{:.3},\"p95_ms\":{:.3},\"p99_ms\":{:.3},\"max_ms\":{:.3},\"duplicates\":{},\"losses\":{}}}",
            escape_json(&self.binary_version),
            escape_json(&self.target),
            self.tier.as_str(),
            self.requests,
            self.concurrency,
            self.retries_sent,
            self.retries_matched,
            self.terminates_sent,
            self.terminates_ok,
            self.terminate_errors,
            sanitize_f64(self.elapsed_ms),
            sanitize_f64(self.creates_per_sec),
            sanitize_f64(self.p50_ms),
            sanitize_f64(self.p95_ms),
            sanitize_f64(self.p99_ms),
            sanitize_f64(self.max_ms),
            self.duplicates,
            self.losses
        )
    }
}

fn sanitize_f64(v: f64) -> f64 {
    if v.is_finite() { v } else { 0.0 }
}

fn escape_json(s: &str) -> String {
    use std::fmt::Write as _;

    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) <= 0x1F => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}
