use crate::drain::escape_json;
use crate::drain::write_atomic;
use rvisor_common::json::{self, Map, Value};
use std::path::Path;

use super::runner::format_runsc_header;
use super::*;

impl GpuScoreboardReport {
    /// Recompute `all_measured_passed` from `self.rows`.
    pub fn compute_all_measured_passed(rows: &[WorkloadRow]) -> bool {
        rows.iter().all(|row| {
            [&row.native, &row.runsc, &row.rvisor]
                .into_iter()
                .all(|col| col.is_measured_pass().unwrap_or(true))
        })
    }

    /// Render a GitHub-style Markdown 3-column scoreboard table.
    pub fn render_table(&self) -> String {
        let driver = self.driver_version.as_deref().unwrap_or("none");
        let runsc_hdr = format_runsc_header(
            self.runsc_version.as_deref(),
            &self.runsc_platform,
            &self.rows,
        );
        let mut out = String::new();
        out.push_str(
            "=== rvisor 3-column GPU scoreboard (native | runsc --nvproxy | rvisor-warden) ===\n",
        );
        out.push_str(&format!(
            "host: {}/{} (kernel {}) | binary_version: {} | nvidia driver: {} | iters={} warmup={} order={}\n",
            self.host_os,
            self.host_arch,
            self.kernel,
            self.binary_version,
            driver,
            self.iters,
            self.warmup,
            self.column_order.as_str()
        ));
        out.push_str(&format!(
            "runsc: {runsc_hdr} | rvisor-warden: --platform={}\n",
            self.rvisor_platform
        ));
        if let Some(ref src) = self.image_source {
            out.push_str(&format!("guest image: {src}\n"));
        }
        if let Some(ref env_desc) = self.guest_env {
            out.push_str(&format!("guest env: {env_desc}\n"));
        }
        if let Some(ref intervals) = self.timed_intervals {
            out.push_str(&format!("timed intervals: {intervals}\n"));
        }
        if let Some(w) = self.runsc_wrapper_ms {
            out.push_str(&format!(
                "runsc wrapper (sudo -n -- timeout -k 5 {} true): {:.2} ms [{:.2}–{:.2}] (not subtracted)\n",
                WORKLOAD_TIMEOUT.as_secs(),
                w.median,
                w.min,
                w.max
            ));
        }
        out.push('\n');
        out.push_str(&format!(
            "| Workload | Native Linux | runsc --nvproxy ({}) | rvisor-warden ({}) |\n",
            self.runsc_platform, self.rvisor_platform
        ));
        out.push_str("|---|---|---|---|\n");
        for row in &self.rows {
            out.push_str(&format!(
                "| `{}` | {} | {} | {} |\n",
                row.workload.as_str(),
                row.native.render_cell(),
                row.runsc.render_cell(),
                row.rvisor.render_cell(),
            ));
        }
        out.push_str(&format!(
            "\nall_measured_passed: {}\n",
            self.all_measured_passed
        ));
        out
    }

    /// Alias for [`Self::render_table`] matching sibling `rvisor-bench` modules.
    pub fn format_table(&self) -> String {
        self.render_table()
    }

    /// Serialize the report to compact JSON without external dependencies.
    pub fn to_json(&self) -> String {
        let driver = json_opt_str(self.driver_version.as_deref());
        let runsc_ver = json_opt_str(self.runsc_version.as_deref());
        let image_src = json_opt_str(self.image_source.as_deref());
        let guest_env = json_opt_str(self.guest_env.as_deref());
        let timed_intervals = json_opt_str(self.timed_intervals.as_deref());
        let runsc_wrapper = match &self.runsc_wrapper_ms {
            Some(l) => latency_summary_to_json(l),
            None => "null".to_owned(),
        };
        let rows: Vec<String> = self
            .rows
            .iter()
            .map(|r| {
                format!(
                    "{{\"workload\":\"{}\",\"native\":{},\"runsc\":{},\"rvisor\":{}}}",
                    escape_json(r.workload.as_str()),
                    column_status_to_json(&r.native),
                    column_status_to_json(&r.runsc),
                    column_status_to_json(&r.rvisor),
                )
            })
            .collect();
        format!(
            "{{\"scoreboard\":\"gpu\",\"binary_version\":\"{}\",\"host_os\":\"{}\",\"host_arch\":\"{}\",\"kernel\":\"{}\",\"driver_version\":{driver},\"runsc_version\":{runsc_ver},\"runsc_platform\":\"{}\",\"rvisor_platform\":\"{}\",\"image_source\":{image_src},\"guest_env\":{guest_env},\"timed_intervals\":{timed_intervals},\"runsc_wrapper_ms\":{runsc_wrapper},\"iters\":{},\"warmup\":{},\"column_order\":\"{}\",\"all_measured_passed\":{},\"rows\":[{}]}}",
            escape_json(&self.binary_version),
            escape_json(&self.host_os),
            escape_json(&self.host_arch),
            escape_json(&self.kernel),
            escape_json(&self.runsc_platform),
            escape_json(&self.rvisor_platform),
            self.iters,
            self.warmup,
            self.column_order.as_str(),
            self.all_measured_passed,
            rows.join(",")
        )
    }

    /// Alias for [`Self::to_json`] matching sibling `rvisor-bench` modules.
    pub fn format_json(&self) -> String {
        self.to_json()
    }

    /// Parse a report from JSON produced by [`Self::to_json`].
    pub fn from_json(s: &str) -> Result<Self, String> {
        let val = parse_json_root(s)?;
        let obj = json_as_object(&val, "report")?;
        let binary_version = json_opt_string(obj, "binary_version")?.unwrap_or_default();
        let host_os = json_req_string(obj, "host_os")?;
        let host_arch = json_req_string(obj, "host_arch")?;
        let kernel = json_req_string(obj, "kernel")?;
        let driver_version = json_opt_string(obj, "driver_version")?;
        let runsc_version = json_opt_string(obj, "runsc_version")?;
        let runsc_platform = json_req_string(obj, "runsc_platform")?;
        let rvisor_platform = json_req_string(obj, "rvisor_platform")?;
        let image_source = json_opt_string(obj, "image_source")?;
        let guest_env = json_opt_string(obj, "guest_env")?;
        let timed_intervals = json_opt_string(obj, "timed_intervals")?;
        let runsc_wrapper_ms = match obj.get("runsc_wrapper_ms") {
            None | Some(Value::Null) => None,
            Some(v) => Some(latency_summary_from_json(v)?),
        };
        let iters = json_req_usize(obj, "iters")?;
        let warmup = json_req_usize(obj, "warmup")?;
        let column_order = match json_opt_string(obj, "column_order")? {
            Some(s) => ColumnOrder::parse(&s)?,
            None => ColumnOrder::Fixed,
        };
        let all_measured_passed = json_req_bool(obj, "all_measured_passed")?;
        let rows_arr = json_req_array(obj, "rows")?;
        let mut rows = Vec::with_capacity(rows_arr.len());
        for item in rows_arr {
            let row_obj = json_as_object(item, "row")?;
            let workload = GpuWorkload::parse(&json_req_string(row_obj, "workload")?)?;
            let native = column_status_from_json(json_req_value(row_obj, "native")?)?;
            let runsc = column_status_from_json(json_req_value(row_obj, "runsc")?)?;
            let rvisor = column_status_from_json(json_req_value(row_obj, "rvisor")?)?;
            rows.push(WorkloadRow {
                workload,
                native,
                runsc,
                rvisor,
            });
        }
        Ok(Self {
            binary_version,
            host_os,
            host_arch,
            kernel,
            driver_version,
            runsc_version,
            runsc_platform,
            rvisor_platform,
            image_source,
            guest_env,
            timed_intervals,
            runsc_wrapper_ms,
            iters,
            warmup,
            column_order,
            rows,
            all_measured_passed,
        })
    }

    /// Atomically save this report as JSON to `path`.
    pub fn save_json(&self, path: &Path) -> Result<(), String> {
        write_atomic(path, &(self.to_json() + "\n"))
    }
}

/// Produce a human-readable delta summary comparing `current` against `baseline`.
pub fn compare_gpu_reports(
    current: &GpuScoreboardReport,
    baseline: &GpuScoreboardReport,
) -> String {
    let mut out = String::from("--- GPU Scoreboard Comparison vs Baseline ---\n");
    if current.column_order != baseline.column_order {
        out.push_str(&format!(
            "  column order differs: current {}, baseline {}\n",
            current.column_order.as_str(),
            baseline.column_order.as_str()
        ));
    }
    let mut compared = 0usize;
    for cur_row in &current.rows {
        let Some(base_row) = baseline
            .rows
            .iter()
            .find(|r| r.workload == cur_row.workload)
        else {
            continue;
        };
        for (col_name, cur_col, base_col) in [
            ("native", &cur_row.native, &base_row.native),
            ("runsc", &cur_row.runsc, &base_row.runsc),
            ("rvisor", &cur_row.rvisor, &base_row.rvisor),
        ] {
            if let (ColumnStatus::Measured(c), ColumnStatus::Measured(b)) = (cur_col, base_col) {
                compared += 1;
                let wall_part = match (c.wall_ms, b.wall_ms) {
                    (Some(cw), Some(bw)) => {
                        let delta = cw.median - bw.median;
                        let pct = if bw.median > 0.0 {
                            (delta / bw.median) * 100.0
                        } else {
                            0.0
                        };
                        format!(
                            "wall {:.2} vs {:.2} ms ({:+.2} ms / {:+.1}%)",
                            cw.median, bw.median, delta, pct
                        )
                    }
                    (Some(cw), None) => format!("wall {:.2} ms vs n/a", cw.median),
                    (None, Some(bw)) => format!("wall n/a vs {:.2} ms", bw.median),
                    (None, None) => "wall n/a vs n/a".to_owned(),
                };
                let ioctl_part = match (c.device_ioctl_ms, b.device_ioctl_ms) {
                    (Some(ci), Some(bi)) => {
                        let di = ci.median - bi.median;
                        format!(
                            " | ioctl {:.2} vs {:.2} ms ({:+.2} ms)",
                            ci.median, bi.median, di
                        )
                    }
                    _ => String::new(),
                };
                let verdict_part = if c.verdict != b.verdict {
                    format!(" | verdict {} -> {}", b.verdict, c.verdict)
                } else {
                    String::new()
                };
                out.push_str(&format!(
                    "  {:11} {:6} : {wall_part}{ioctl_part}{verdict_part}\n",
                    cur_row.workload.as_str(),
                    col_name,
                ));
            }
        }
    }
    if compared == 0 {
        out.push_str("  (no overlapping measured cells between current report and baseline)\n");
    }
    out
}

// ---------------------------------------------------------------------------
// Workload correctness & telemetry parsers (pure, unit-tested)
// ---------------------------------------------------------------------------

pub(crate) fn json_opt_str(s: Option<&str>) -> String {
    match s {
        Some(v) => format!("\"{}\"", escape_json(v)),
        None => "null".to_owned(),
    }
}

pub(super) fn latency_summary_to_json(l: &LatencySummary) -> String {
    format!(
        "{{\"median\":{:.3},\"min\":{:.3},\"max\":{:.3}}}",
        l.median, l.min, l.max
    )
}

pub(super) fn column_status_to_json(status: &ColumnStatus) -> String {
    match status {
        ColumnStatus::Empty { reason } => {
            format!(
                "{{\"status\":\"empty\",\"reason\":\"{}\"}}",
                escape_json(reason)
            )
        }
        ColumnStatus::Measured(m) => {
            let wall = match &m.wall_ms {
                Some(l) => latency_summary_to_json(l),
                None => "null".to_owned(),
            };
            let ioctl = match &m.device_ioctl_ms {
                Some(l) => latency_summary_to_json(l),
                None => "null".to_owned(),
            };
            let iso = match m.isolation_ok {
                Some(b) => b.to_string(),
                None => "null".to_owned(),
            };
            format!(
                "{{\"status\":\"measured\",\"runs\":{},\"passed\":{},\"wall_ms\":{wall},\"device_ioctl_ms\":{ioctl},\"isolation_ok\":{iso},\"verdict\":\"{}\"}}",
                m.runs,
                m.passed,
                escape_json(&m.verdict)
            )
        }
    }
}

const MAX_REPORT_JSON_BYTES: usize = 16 * 1024 * 1024;

pub(crate) fn parse_json_root(s: &str) -> Result<Value, String> {
    json::parse_str(s, MAX_REPORT_JSON_BYTES).map_err(|e| e.to_string())
}

pub(crate) fn json_as_object<'a>(
    val: &'a Value,
    ctx: &str,
) -> Result<&'a Map<String, Value>, String> {
    val.as_object()
        .ok_or_else(|| format!("expected JSON object for {ctx}"))
}

pub(crate) fn json_as_f64(val: &Value, ctx: &str) -> Result<f64, String> {
    val.as_f64()
        .ok_or_else(|| format!("expected JSON number for {ctx}"))
}

pub(crate) fn json_req_value<'a>(
    obj: &'a Map<String, Value>,
    key: &str,
) -> Result<&'a Value, String> {
    obj.get(key)
        .ok_or_else(|| format!("missing JSON field `{key}`"))
}

pub(crate) fn json_req_string(obj: &Map<String, Value>, key: &str) -> Result<String, String> {
    json::req_str(obj, key)
        .map(str::to_owned)
        .map_err(|e| e.to_string())
}

pub(crate) fn json_opt_string(
    obj: &Map<String, Value>,
    key: &str,
) -> Result<Option<String>, String> {
    json::opt_str(obj, key)
        .map(|s| s.map(str::to_owned))
        .map_err(|e| e.to_string())
}

pub(crate) fn json_req_bool(obj: &Map<String, Value>, key: &str) -> Result<bool, String> {
    json::req_bool(obj, key).map_err(|e| e.to_string())
}

pub(crate) fn json_opt_bool(obj: &Map<String, Value>, key: &str) -> Result<Option<bool>, String> {
    json::opt_bool(obj, key).map_err(|e| e.to_string())
}

pub(crate) fn json_req_f64(obj: &Map<String, Value>, key: &str) -> Result<f64, String> {
    match json_req_value(obj, key)? {
        Value::Number(n) => n
            .as_f64()
            .ok_or_else(|| format!("expected finite number for JSON field `{key}`")),
        _ => Err(format!("expected number for JSON field `{key}`")),
    }
}

pub(crate) fn json_opt_f64(obj: &Map<String, Value>, key: &str) -> Result<Option<f64>, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_f64()
            .map(Some)
            .ok_or_else(|| format!("expected finite number for JSON field `{key}`")),
        _ => Err(format!("expected number or null for JSON field `{key}`")),
    }
}

pub(crate) fn json_req_u64(obj: &Map<String, Value>, key: &str) -> Result<u64, String> {
    json::req_u64(obj, key).map_err(|e| e.to_string())
}

pub(crate) fn json_req_usize(obj: &Map<String, Value>, key: &str) -> Result<usize, String> {
    let n = json::req_u64(obj, key).map_err(|e| e.to_string())?;
    usize::try_from(n).map_err(|_| format!("integer out of range for `{key}`"))
}

pub(crate) fn json_req_array<'a>(
    obj: &'a Map<String, Value>,
    key: &str,
) -> Result<&'a [Value], String> {
    json::req_array(obj, key)
        .map(Vec::as_slice)
        .map_err(|e| e.to_string())
}

pub(super) fn latency_summary_from_json(val: &Value) -> Result<LatencySummary, String> {
    let obj = json_as_object(val, "latency summary")?;
    Ok(LatencySummary {
        median: json_req_f64(obj, "median")?,
        min: json_req_f64(obj, "min")?,
        max: json_req_f64(obj, "max")?,
    })
}

pub(super) fn column_status_from_json(val: &Value) -> Result<ColumnStatus, String> {
    let obj = json_as_object(val, "column status")?;
    match json_req_string(obj, "status")?.as_str() {
        "empty" => Ok(ColumnStatus::Empty {
            reason: json_req_string(obj, "reason")?,
        }),
        "measured" => {
            let wall_ms = match obj.get("wall_ms") {
                None | Some(Value::Null) => None,
                Some(v) => Some(latency_summary_from_json(v)?),
            };
            let device_ioctl_ms = match obj.get("device_ioctl_ms") {
                None | Some(Value::Null) => None,
                Some(v) => Some(latency_summary_from_json(v)?),
            };
            Ok(ColumnStatus::Measured(ColumnMetrics {
                runs: json_req_usize(obj, "runs")?,
                passed: json_req_usize(obj, "passed")?,
                wall_ms,
                device_ioctl_ms,
                isolation_ok: json_opt_bool(obj, "isolation_ok")?,
                verdict: json_req_string(obj, "verdict")?,
            }))
        }
        other => Err(format!("unknown column status `{other}`")),
    }
}
