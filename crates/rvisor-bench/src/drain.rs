//! Spot worker drain scoreboard (`spot.md`).
//!
//! Tracks the primary invariant — **completeness first, speed second**:
//! every active job on a draining reclaimable host must reach a terminal
//! disposition (`moved`, `stopped`, `terminated`, or `hard_killed`) with
//! `unaccounted_jobs == 0`, while reporting latency percentiles (`p50`/`p95`/`p99`/`max`)
//! against the configured notice window.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::Child;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use rvisor_protocol::{
    Attempt, BlobClass, BlobId, BlobTag, DrainRequest, ExitReason, FrameHeader, HashAlgorithm,
    JobId, JobLimits, JoinResponse, LeaderTerm, LeaseTerm, PROTOCOL_VERSION, PlacementEpoch,
    PreemptionOutcome, SpawnBatch, SpawnItem, SpawnMode, SpawnSource, TerminateRequest,
    WorkerMessage,
};

use crate::null_worker::{NullWorkerConfig, NullWorkerState, OutboundFrame};

/// RAII child process guard that kills and reaps its child on drop so panics
/// or early returns never leak background processes on shared machines.
pub(crate) struct ChildGuard {
    child: Option<Child>,
}

impl ChildGuard {
    pub(crate) fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    pub(crate) fn inner_mut(&mut self) -> &mut Child {
        self.child.as_mut().expect("child already taken")
    }

    pub(crate) fn kill_and_wait(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    pub(crate) fn mark_reaped(&mut self) {
        self.child = None;
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.kill_and_wait();
    }
}

/// Default reclaim notice window (e.g. cloud spot preemption notice).
pub const DEFAULT_NOTICE_WINDOW_MS: u64 = 30_000;

/// Configuration for a drain scoreboard run.
#[derive(Clone, Debug)]
pub struct DrainConfig {
    /// Run a local deterministic protocol simulation using `NullWorkerState`.
    pub sim: bool,
    /// Number of active jobs on the draining worker during `--sim`.
    pub jobs: usize,
    /// Simulated notice window in milliseconds.
    pub notice_window_ms: u64,
    /// Grace window sent on `TerminateRequest` in milliseconds.
    pub grace_ms: u32,
}

impl Default for DrainConfig {
    fn default() -> Self {
        Self {
            sim: false,
            jobs: 100,
            notice_window_ms: DEFAULT_NOTICE_WINDOW_MS,
            grace_ms: 5_000,
        }
    }
}

/// Complete spot drain scoreboard report.
#[derive(Clone, Debug, PartialEq)]
pub struct DrainReport {
    pub mode: String,
    pub host_os: &'static str,
    pub host_arch: &'static str,
    pub host_cpus: usize,
    pub notice_window_ms: u64,
    pub total_jobs: usize,
    pub graceful_moves: usize,
    pub graceful_stops: usize,
    pub graceful_terminates: usize,
    pub hard_kills: usize,
    pub unaccounted_jobs: usize,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub max_ms: f64,
    pub total_drain_ms: f64,
    pub pending_reason: Option<String>,
}

impl DrainReport {
    /// Skeleton report when real M5 C6 drain RPCs are not targeted.
    pub fn unimplemented_skeleton(notice_window_ms: u64) -> Self {
        Self {
            mode: "live".to_owned(),
            host_os: std::env::consts::OS,
            host_arch: std::env::consts::ARCH,
            host_cpus: std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1),
            notice_window_ms,
            total_jobs: 0,
            graceful_moves: 0,
            graceful_stops: 0,
            graceful_terminates: 0,
            hard_kills: 0,
            unaccounted_jobs: 0,
            p50_ms: 0.0,
            p95_ms: 0.0,
            p99_ms: 0.0,
            max_ms: 0.0,
            total_drain_ms: 0.0,
            pending_reason: Some(
                "requires M5 C6 spot drain controller (pass `--sim` for local protocol-level drain simulation)"
                    .to_owned(),
            ),
        }
    }

    pub fn is_complete(&self) -> bool {
        self.pending_reason.is_none()
            && self.unaccounted_jobs == 0
            && (self.graceful_moves
                + self.graceful_stops
                + self.graceful_terminates
                + self.hard_kills)
                == self.total_jobs
    }

    pub fn within_notice_budget(&self) -> bool {
        self.pending_reason.is_none() && self.total_drain_ms <= self.notice_window_ms as f64
    }

    /// Format a human-readable drain scoreboard table.
    pub fn format_table(&self) -> String {
        let mut out = String::new();
        out.push_str("=== rvisor drain scoreboard (completeness first, speed second) ===\n");
        out.push_str(&format!(
            "mode: {} | host: {}/{} ({} CPUs) | notice_window: {} ms\n",
            self.mode, self.host_os, self.host_arch, self.host_cpus, self.notice_window_ms
        ));
        if let Some(ref reason) = self.pending_reason {
            out.push_str(&format!("\nstatus: pending ({reason})\n"));
            return out;
        }
        out.push_str("\nCompleteness (primary invariant):\n");
        out.push_str(&format!("  total_jobs          : {}\n", self.total_jobs));
        out.push_str(&format!(
            "  unaccounted_jobs    : {}  (target: 0)\n",
            self.unaccounted_jobs
        ));
        out.push_str(&format!(
            "  graceful_moves      : {}\n",
            self.graceful_moves
        ));
        out.push_str(&format!(
            "  graceful_stops      : {}\n",
            self.graceful_stops
        ));
        out.push_str(&format!(
            "  graceful_terminates : {}\n",
            self.graceful_terminates
        ));
        out.push_str(&format!("  hard_kills          : {}\n", self.hard_kills));
        out.push_str(&format!(
            "  completeness        : {}\n",
            if self.is_complete() { "PASS" } else { "FAIL" }
        ));
        out.push_str("\nSpeed (secondary):\n");
        out.push_str(&format!("  drain_p50_ms        : {:.3} ms\n", self.p50_ms));
        out.push_str(&format!("  drain_p95_ms        : {:.3} ms\n", self.p95_ms));
        out.push_str(&format!("  drain_p99_ms        : {:.3} ms\n", self.p99_ms));
        out.push_str(&format!("  drain_max_ms        : {:.3} ms\n", self.max_ms));
        out.push_str(&format!(
            "  total_drain_ms      : {:.3} ms  (within {} ms notice: {})\n",
            self.total_drain_ms,
            self.notice_window_ms,
            self.within_notice_budget()
        ));
        out
    }

    /// Format compact JSON without external dependencies.
    pub fn format_json(&self) -> String {
        let status = match &self.pending_reason {
            Some(reason) => format!(
                "\"status\":\"pending\",\"reason\":\"{}\"",
                escape_json(reason)
            ),
            None => format!(
                "\"status\":\"measured\",\"complete\":{},\"within_notice_budget\":{}",
                self.is_complete(),
                self.within_notice_budget()
            ),
        };
        format!(
            "{{\"scoreboard\":\"drain\",\"mode\":\"{}\",\"host_os\":\"{}\",\"host_arch\":\"{}\",\"host_cpus\":{},{},\"notice_window_ms\":{},\"completeness\":{{\"total_jobs\":{},\"unaccounted_jobs\":{},\"graceful_moves\":{},\"graceful_stops\":{},\"graceful_terminates\":{},\"hard_kills\":{}}},\"latency_ms\":{{\"p50\":{:.3},\"p95\":{:.3},\"p99\":{:.3},\"max\":{:.3},\"total_drain\":{:.3}}}}}",
            escape_json(&self.mode),
            self.host_os,
            self.host_arch,
            self.host_cpus,
            status,
            self.notice_window_ms,
            self.total_jobs,
            self.unaccounted_jobs,
            self.graceful_moves,
            self.graceful_stops,
            self.graceful_terminates,
            self.hard_kills,
            self.p50_ms,
            self.p95_ms,
            self.p99_ms,
            self.max_ms,
            self.total_drain_ms
        )
    }

    /// Save this report atomically to `path` as JSON.
    pub fn save_json(&self, path: &Path) -> Result<(), String> {
        write_atomic(path, &(self.format_json() + "\n"))
    }

    /// Compare this report against a saved baseline JSON file.
    pub fn compare_baseline_file(&self, baseline_path: &Path) -> Result<String, String> {
        let raw = fs::read_to_string(baseline_path).map_err(|e| {
            format!(
                "failed to read drain baseline `{}`: {e}",
                baseline_path.display()
            )
        })?;
        if !raw.contains("\"status\":\"measured\"") {
            return Err(format!(
                "drain baseline `{}` is not measured (status is pending); cannot compare",
                baseline_path.display()
            ));
        }
        let completeness_obj = extract_json_object(&raw, "\"completeness\":")
            .ok_or_else(|| "baseline JSON missing `completeness` object".to_owned())?;
        let latency_obj = extract_json_object(&raw, "\"latency_ms\":")
            .ok_or_else(|| "baseline JSON missing `latency_ms` object".to_owned())?;
        let base_p50 = extract_json_f64(latency_obj, "\"p50\":")
            .ok_or_else(|| "baseline JSON missing `latency_ms.p50`".to_owned())?;
        let base_p99 = extract_json_f64(latency_obj, "\"p99\":")
            .ok_or_else(|| "baseline JSON missing `latency_ms.p99`".to_owned())?;
        let base_total = extract_json_f64(latency_obj, "\"total_drain\":")
            .ok_or_else(|| "baseline JSON missing `latency_ms.total_drain`".to_owned())?;
        let base_unacc = extract_json_u64(completeness_obj, "\"unaccounted_jobs\":")
            .ok_or_else(|| "baseline JSON missing `completeness.unaccounted_jobs`".to_owned())?;

        Ok(format!(
            "--- Drain Comparison vs Baseline ({}) ---\n\
             \x20 unaccounted_jobs : {} vs {} (delta {:+})\n\
             \x20 drain_p50_ms     : {:.3} ms vs {:.3} ms ({:+.3} ms)\n\
             \x20 drain_p99_ms     : {:.3} ms vs {:.3} ms ({:+.3} ms)\n\
             \x20 total_drain_ms   : {:.3} ms vs {:.3} ms ({:+.3} ms)\n",
            baseline_path.display(),
            self.unaccounted_jobs,
            base_unacc,
            self.unaccounted_jobs as i64 - base_unacc as i64,
            self.p50_ms,
            base_p50,
            self.p50_ms - base_p50,
            self.p99_ms,
            base_p99,
            self.p99_ms - base_p99,
            self.total_drain_ms,
            base_total,
            self.total_drain_ms - base_total,
        ))
    }
}

/// Run the drain scoreboard according to `cfg`.
pub fn run_drain_scoreboard(cfg: &DrainConfig) -> Result<DrainReport, String> {
    if !cfg.sim {
        return Ok(DrainReport::unimplemented_skeleton(cfg.notice_window_ms));
    }
    if cfg.jobs == 0 {
        return Err("drain --jobs must be at least 1".to_owned());
    }
    run_simulated_drain(cfg)
}

fn run_simulated_drain(cfg: &DrainConfig) -> Result<DrainReport, String> {
    let jobs_u32 = u32::try_from(cfg.jobs)
        .map_err(|_| format!("drain --jobs {} exceeds u32::MAX", cfg.jobs))?;
    let worker_cfg = NullWorkerConfig {
        capacity: jobs_u32.max(16),
        reclaimable: true,
        reclaim_notice_ms: cfg.notice_window_ms.min(u32::MAX as u64) as u32,
        ..NullWorkerConfig::default()
    };
    let join_resp = JoinResponse {
        negotiated_protocol_version: PROTOCOL_VERSION,
        worker_id: 1,
        lease_term: LeaseTerm(1),
        lease_duration_ms: 60_000,
        fence_margin_ms: 10_000,
        tunnel_key: [0x11; 32],
        telemetry_interval_ms: 5_000,
    };
    let mut state = NullWorkerState::new(worker_cfg, "127.0.0.1:0".to_owned(), &join_resp)?;

    let dummy_hdr = |corr: u64| FrameHeader {
        version: PROTOCOL_VERSION,
        msg_type: 0,
        payload_len: 0,
        correlation_id: corr,
    };

    // Spawn `cfg.jobs` spot jobs with an even mix of Move / Stop / Terminate outcomes.
    let mut outcomes_by_job: BTreeMap<JobId, PreemptionOutcome> = BTreeMap::new();
    let mut batch_items = Vec::with_capacity(cfg.jobs);
    let spec_blob = BlobId {
        tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        digest: [0x22; 32],
    };
    for idx in 0..cfg.jobs {
        let job_id = JobId::new(0, (idx + 1) as u64);
        let outcome = match idx % 3 {
            0 => PreemptionOutcome::Move,
            1 => PreemptionOutcome::Stop,
            _ => PreemptionOutcome::Terminate,
        };
        outcomes_by_job.insert(job_id, outcome);
        let mut req_id = [0u8; 16];
        req_id[..8].copy_from_slice(&(idx as u64 + 1).to_le_bytes());
        batch_items.push(SpawnItem {
            request_id: req_id,
            job_id,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            source: SpawnSource::ColdBoot { spec: spec_blob },
            mode: SpawnMode::Resume,
            limits: JobLimits {
                cpu_millis: 100,
                memory_mib: 64,
            },
            deadline_unix_ms: 0,
            tenant_id: 1,
        });
    }

    let now = Instant::now();
    let mut out: Vec<OutboundFrame> = Vec::new();
    state.handle_message(
        dummy_hdr(1),
        WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: batch_items,
        }),
        now,
        &mut out,
    );
    state.poll_timers(now, &mut out);
    out.clear();

    // First send DrainRequest so the worker cordons itself and refuses new spawns.
    let drain_start = Instant::now();
    state.handle_message(
        dummy_hdr(2),
        WorkerMessage::DrainRequest(DrainRequest {
            lease_term: LeaseTerm(1),
            deadline_ms: cfg.notice_window_ms,
        }),
        drain_start,
        &mut out,
    );
    out.clear();
    if !state.is_draining() {
        return Err("NullWorkerState did not enter draining state after DrainRequest".to_owned());
    }

    // Execute termination across all active jobs, verifying every job emits an ExitReport
    // and clears its outbox on ExitAck.
    let mut per_job_ms = Vec::with_capacity(cfg.jobs);
    let mut graceful_moves = 0usize;
    let mut graceful_stops = 0usize;
    let mut graceful_terminates = 0usize;
    let mut hard_kills = 0usize;
    let mut accounted = 0usize;

    for (idx, (&job_id, &outcome)) in outcomes_by_job.iter().enumerate() {
        let t0 = Instant::now();
        out.clear();
        state.handle_message(
            dummy_hdr(100 + idx as u64),
            WorkerMessage::TerminateRequest(TerminateRequest {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(1),
                job_id,
                epoch: PlacementEpoch(1),
                grace_ms: cfg.grace_ms,
            }),
            t0,
            &mut out,
        );

        let mut exit_reason: Option<ExitReason> = None;
        let responses = std::mem::take(&mut out);
        for frame in responses {
            if let WorkerMessage::ExitReport(report) = frame.message
                && report.record.job_id == job_id
            {
                exit_reason = Some(report.record.reason);
                let mut ack_out = Vec::new();
                state.handle_message(
                    dummy_hdr(100_000 + idx as u64),
                    WorkerMessage::ExitAck {
                        job_id: report.record.job_id,
                        attempt: report.record.attempt,
                        epoch: report.record.epoch,
                    },
                    Instant::now(),
                    &mut ack_out,
                );
            }
        }
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        per_job_ms.push(elapsed_ms);
        if let Some(reason) = exit_reason {
            accounted += 1;
            if matches!(reason, ExitReason::Killed) {
                hard_kills += 1;
            } else {
                match outcome {
                    PreemptionOutcome::Move => graceful_moves += 1,
                    PreemptionOutcome::Stop => graceful_stops += 1,
                    PreemptionOutcome::Terminate => graceful_terminates += 1,
                }
            }
        }
    }

    let total_drain_ms = drain_start.elapsed().as_secs_f64() * 1000.0;
    per_job_ms.sort_by(|a, b| a.total_cmp(b));

    let pending_or_active = state.active_count() + state.pending_exits_count();
    let unaccounted_jobs = cfg.jobs.saturating_sub(accounted).max(pending_or_active);
    Ok(DrainReport {
        mode: "sim (NullWorkerState protocol drain — NOT live warden migration)".to_owned(),
        host_os: std::env::consts::OS,
        host_arch: std::env::consts::ARCH,
        host_cpus: std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1),
        notice_window_ms: cfg.notice_window_ms,
        total_jobs: cfg.jobs,
        graceful_moves,
        graceful_stops,
        graceful_terminates,
        hard_kills,
        unaccounted_jobs,
        p50_ms: percentile(&per_job_ms, 50.0),
        p95_ms: percentile(&per_job_ms, 95.0),
        p99_ms: percentile(&per_job_ms, 99.0),
        max_ms: per_job_ms.last().copied().unwrap_or(0.0),
        total_drain_ms,
        pending_reason: None,
    })
}

pub(crate) fn percentile(sorted: &[f64], pct: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((pct / 100.0) * (sorted.len() - 1) as f64).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

pub(crate) fn write_atomic(path: &Path, content: &str) -> Result<(), String> {
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create `{}`: {e}", parent.display()))?;
    }
    let file_name = path.file_name().and_then(|s| s.to_str()).unwrap_or("bench");
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_file_name(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));
    fs::write(&tmp, content).map_err(|e| format!("failed to write `{}`: {e}", tmp.display()))?;
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("failed to rename `{}`: {e}", path.display()));
    }
    Ok(())
}

/// Extract the brace-balanced JSON object `{...}` immediately following `key`
/// (e.g. `"\"native\":"`), respecting JSON string literals and backslash escapes.
/// Ensures baseline comparisons stay strictly scoped within the target object and
/// never bleed into sibling columns or fields.
pub(crate) fn extract_json_object<'a>(raw: &'a str, key: &str) -> Option<&'a str> {
    let idx = raw.find(key)?;
    let after_key = &raw[idx + key.len()..];
    let trimmed = after_key.trim_start();
    if !trimmed.starts_with('{') {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let mut depth: usize = 0;
    let mut in_string = false;
    let mut escape = false;
    for (pos, &b) in bytes.iter().enumerate() {
        if in_string {
            if escape {
                escape = false;
            } else if b == b'\\' {
                escape = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(&trimmed[..=pos]);
                }
            }
            _ => {}
        }
    }
    None
}

pub(crate) fn extract_json_f64(raw: &str, key: &str) -> Option<f64> {
    let idx = raw.find(key)?;
    let rest = raw[idx + key.len()..].trim_start();
    let end = rest
        .find(|c: char| !matches!(c, '0'..='9' | '.' | '-' | '+' | 'e' | 'E'))
        .unwrap_or(rest.len());
    rest[..end].parse::<f64>().ok()
}

pub(crate) fn extract_json_u64(raw: &str, key: &str) -> Option<u64> {
    let idx = raw.find(key)?;
    let rest = raw[idx + key.len()..].trim_start();
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    rest[..end].parse::<u64>().ok()
}

pub(crate) fn escape_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}
