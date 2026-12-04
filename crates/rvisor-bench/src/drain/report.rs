use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

/// Summary of GPU sandbox drain outcomes inside a reclaim notice window (Step 13).
#[derive(Clone, Debug, PartialEq)]
pub struct GpuDrainSummary {
    pub checkpointable_jobs: usize,
    pub checkpointable_moved: usize,
    pub checkpointable_hard_killed: usize,
    pub non_checkpointable_jobs: usize,
    pub non_checkpointable_terminated: usize,
    pub non_checkpointable_hard_killed: usize,
    pub pre_lock_refusals: usize,
    pub gpu_vram_mib_per_job: u64,
    pub checkpointable_p50_ms: f64,
    pub checkpointable_p95_ms: f64,
    pub checkpointable_max_ms: f64,
    pub non_checkpointable_p50_ms: f64,
    pub non_checkpointable_max_ms: f64,
}

/// Complete spot drain scoreboard report.
#[derive(Clone, Debug, PartialEq)]
pub struct DrainReport {
    pub binary_version: String,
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
    pub gpu_drain: Option<GpuDrainSummary>,
}

impl DrainReport {
    /// Skeleton report when real M5 C6 drain RPCs are not targeted.
    pub fn unimplemented_skeleton(notice_window_ms: u64) -> Self {
        Self {
            binary_version: rvisor_protocol::BINARY_VERSION_TAG.to_owned(),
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
            gpu_drain: None,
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
            "mode: {} | host: {}/{} ({} CPUs) | notice_window: {} ms | binary_version: {}\n",
            self.mode,
            self.host_os,
            self.host_arch,
            self.host_cpus,
            self.notice_window_ms,
            self.binary_version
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
        if let Some(ref gpu) = self.gpu_drain {
            out.push_str("\nGPU Sandbox Drain (Step 13):\n");
            out.push_str(&format!(
                "  gpu_checkpointable  : {} jobs (moved={}, hard_killed={}, vram={} MiB/job, p50={:.2} ms, p95={:.2} ms, max={:.2} ms)\n",
                gpu.checkpointable_jobs,
                gpu.checkpointable_moved,
                gpu.checkpointable_hard_killed,
                gpu.gpu_vram_mib_per_job,
                gpu.checkpointable_p50_ms,
                gpu.checkpointable_p95_ms,
                gpu.checkpointable_max_ms,
            ));
            out.push_str(&format!(
                "  gpu_non_ckpt        : {} jobs (terminated={}, hard_killed={}, pre_lock_refusals={}, p50={:.2} ms, max={:.2} ms)\n",
                gpu.non_checkpointable_jobs,
                gpu.non_checkpointable_terminated,
                gpu.non_checkpointable_hard_killed,
                gpu.pre_lock_refusals,
                gpu.non_checkpointable_p50_ms,
                gpu.non_checkpointable_max_ms,
            ));
        }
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
        let gpu_json = match &self.gpu_drain {
            None => String::new(),
            Some(gpu) => format!(
                ",\"gpu_drain\":{{\"checkpointable_jobs\":{},\"checkpointable_moved\":{},\"checkpointable_hard_killed\":{},\"non_checkpointable_jobs\":{},\"non_checkpointable_terminated\":{},\"non_checkpointable_hard_killed\":{},\"pre_lock_refusals\":{},\"gpu_vram_mib_per_job\":{},\"checkpointable_p50_ms\":{:.3},\"checkpointable_p95_ms\":{:.3},\"checkpointable_max_ms\":{:.3},\"non_checkpointable_p50_ms\":{:.3},\"non_checkpointable_max_ms\":{:.3}}}",
                gpu.checkpointable_jobs,
                gpu.checkpointable_moved,
                gpu.checkpointable_hard_killed,
                gpu.non_checkpointable_jobs,
                gpu.non_checkpointable_terminated,
                gpu.non_checkpointable_hard_killed,
                gpu.pre_lock_refusals,
                gpu.gpu_vram_mib_per_job,
                gpu.checkpointable_p50_ms,
                gpu.checkpointable_p95_ms,
                gpu.checkpointable_max_ms,
                gpu.non_checkpointable_p50_ms,
                gpu.non_checkpointable_max_ms,
            ),
        };
        format!(
            "{{\"scoreboard\":\"drain\",\"binary_version\":\"{}\",\"mode\":\"{}\",\"host_os\":\"{}\",\"host_arch\":\"{}\",\"host_cpus\":{},{},\"notice_window_ms\":{},\"completeness\":{{\"total_jobs\":{},\"unaccounted_jobs\":{},\"graceful_moves\":{},\"graceful_stops\":{},\"graceful_terminates\":{},\"hard_kills\":{}}},\"latency_ms\":{{\"p50\":{:.3},\"p95\":{:.3},\"p99\":{:.3},\"max\":{:.3},\"total_drain\":{:.3}}}{gpu_json}}}",
            escape_json(&self.binary_version),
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
