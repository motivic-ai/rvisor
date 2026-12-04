use crate::drain::escape_json;
use crate::drain::write_atomic;
use std::collections::BTreeMap;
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
        let val = JsonParser::new(s).parse_root()?;
        let obj = val.as_object("report")?;
        let binary_version = obj.opt_string("binary_version")?.unwrap_or_default();
        let host_os = obj.req_string("host_os")?;
        let host_arch = obj.req_string("host_arch")?;
        let kernel = obj.req_string("kernel")?;
        let driver_version = obj.opt_string("driver_version")?;
        let runsc_version = obj.opt_string("runsc_version")?;
        let runsc_platform = obj.req_string("runsc_platform")?;
        let rvisor_platform = obj.req_string("rvisor_platform")?;
        let image_source = obj.opt_string("image_source")?;
        let guest_env = obj.opt_string("guest_env")?;
        let timed_intervals = obj.opt_string("timed_intervals")?;
        let runsc_wrapper_ms = match obj.0.get("runsc_wrapper_ms") {
            None | Some(JsonVal::Null) => None,
            Some(v) => Some(latency_summary_from_json(v)?),
        };
        let iters = obj.req_usize("iters")?;
        let warmup = obj.req_usize("warmup")?;
        let column_order = match obj.opt_string("column_order")? {
            Some(s) => ColumnOrder::parse(&s)?,
            None => ColumnOrder::Fixed,
        };
        let all_measured_passed = obj.req_bool("all_measured_passed")?;
        let rows_arr = obj.req_array("rows")?;
        let mut rows = Vec::with_capacity(rows_arr.len());
        for item in rows_arr {
            let row_obj = item.as_object("row")?;
            let workload = GpuWorkload::parse(&row_obj.req_string("workload")?)?;
            let native = column_status_from_json(row_obj.req_value("native")?)?;
            let runsc = column_status_from_json(row_obj.req_value("runsc")?)?;
            let rvisor = column_status_from_json(row_obj.req_value("rvisor")?)?;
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

#[derive(Debug)]
pub(crate) enum JsonVal {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<JsonVal>),
    Obj(JsonObj),
}

#[derive(Debug)]
pub(crate) struct JsonObj(pub(crate) BTreeMap<String, JsonVal>);

impl JsonVal {
    pub(crate) fn as_object(&self, ctx: &str) -> Result<&JsonObj, String> {
        match self {
            Self::Obj(o) => Ok(o),
            _ => Err(format!("expected JSON object for {ctx}")),
        }
    }

    pub(crate) fn as_f64(&self, ctx: &str) -> Result<f64, String> {
        match self {
            Self::Num(n) => Ok(*n),
            _ => Err(format!("expected JSON number for {ctx}")),
        }
    }
}

impl JsonObj {
    pub(crate) fn req_value(&self, key: &str) -> Result<&JsonVal, String> {
        self.0
            .get(key)
            .ok_or_else(|| format!("missing JSON field `{key}`"))
    }

    pub(crate) fn req_string(&self, key: &str) -> Result<String, String> {
        match self.req_value(key)? {
            JsonVal::Str(s) => Ok(s.clone()),
            _ => Err(format!("expected string for JSON field `{key}`")),
        }
    }

    pub(crate) fn opt_string(&self, key: &str) -> Result<Option<String>, String> {
        match self.0.get(key) {
            None | Some(JsonVal::Null) => Ok(None),
            Some(JsonVal::Str(s)) => Ok(Some(s.clone())),
            _ => Err(format!("expected string or null for JSON field `{key}`")),
        }
    }

    pub(crate) fn req_bool(&self, key: &str) -> Result<bool, String> {
        match self.req_value(key)? {
            JsonVal::Bool(b) => Ok(*b),
            _ => Err(format!("expected boolean for JSON field `{key}`")),
        }
    }

    pub(crate) fn opt_bool(&self, key: &str) -> Result<Option<bool>, String> {
        match self.0.get(key) {
            None | Some(JsonVal::Null) => Ok(None),
            Some(JsonVal::Bool(b)) => Ok(Some(*b)),
            _ => Err(format!("expected boolean or null for JSON field `{key}`")),
        }
    }

    pub(crate) fn req_f64(&self, key: &str) -> Result<f64, String> {
        match self.req_value(key)? {
            JsonVal::Num(n) => Ok(*n),
            _ => Err(format!("expected number for JSON field `{key}`")),
        }
    }

    pub(crate) fn opt_f64(&self, key: &str) -> Result<Option<f64>, String> {
        match self.0.get(key) {
            None | Some(JsonVal::Null) => Ok(None),
            Some(JsonVal::Num(n)) => Ok(Some(*n)),
            _ => Err(format!("expected number or null for JSON field `{key}`")),
        }
    }

    pub(crate) fn req_u64(&self, key: &str) -> Result<u64, String> {
        let n = self.req_f64(key)?;
        if !n.is_finite() || n < 0.0 || n.fract() != 0.0 {
            return Err(format!("expected non-negative integer for `{key}`"));
        }
        Ok(n as u64)
    }

    pub(crate) fn req_usize(&self, key: &str) -> Result<usize, String> {
        let n = self.req_f64(key)?;
        if !n.is_finite() || n < 0.0 || n.fract() != 0.0 {
            return Err(format!("expected non-negative integer for `{key}`"));
        }
        Ok(n as usize)
    }

    pub(crate) fn req_array(&self, key: &str) -> Result<&[JsonVal], String> {
        match self.req_value(key)? {
            JsonVal::Arr(a) => Ok(a),
            _ => Err(format!("expected array for JSON field `{key}`")),
        }
    }
}

pub(super) fn latency_summary_from_json(val: &JsonVal) -> Result<LatencySummary, String> {
    let obj = val.as_object("latency summary")?;
    Ok(LatencySummary {
        median: obj.req_f64("median")?,
        min: obj.req_f64("min")?,
        max: obj.req_f64("max")?,
    })
}

pub(super) fn column_status_from_json(val: &JsonVal) -> Result<ColumnStatus, String> {
    let obj = val.as_object("column status")?;
    match obj.req_string("status")?.as_str() {
        "empty" => Ok(ColumnStatus::Empty {
            reason: obj.req_string("reason")?,
        }),
        "measured" => {
            let wall_ms = match obj.0.get("wall_ms") {
                None | Some(JsonVal::Null) => None,
                Some(v) => Some(latency_summary_from_json(v)?),
            };
            let device_ioctl_ms = match obj.0.get("device_ioctl_ms") {
                None | Some(JsonVal::Null) => None,
                Some(v) => Some(latency_summary_from_json(v)?),
            };
            Ok(ColumnStatus::Measured(ColumnMetrics {
                runs: obj.req_usize("runs")?,
                passed: obj.req_usize("passed")?,
                wall_ms,
                device_ioctl_ms,
                isolation_ok: obj.opt_bool("isolation_ok")?,
                verdict: obj.req_string("verdict")?,
            }))
        }
        other => Err(format!("unknown column status `{other}`")),
    }
}

pub(crate) struct JsonParser<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
    depth: usize,
}

impl<'a> JsonParser<'a> {
    pub(crate) fn new(s: &'a str) -> Self {
        Self {
            src: s,
            bytes: s.as_bytes(),
            pos: 0,
            depth: 0,
        }
    }

    pub(crate) fn parse_root(&mut self) -> Result<JsonVal, String> {
        let v = self.parse_value()?;
        self.skip_ws();
        if self.pos != self.bytes.len() {
            return Err(format!("trailing JSON bytes at offset {}", self.pos));
        }
        Ok(v)
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.bytes.get(self.pos).copied()
    }

    fn parse_value(&mut self) -> Result<JsonVal, String> {
        if self.depth >= MAX_JSON_DEPTH {
            return Err(format!(
                "JSON nesting depth exceeds maximum ({MAX_JSON_DEPTH})"
            ));
        }
        self.depth += 1;
        let res = match self.peek() {
            Some(b'{') => self.parse_object(),
            Some(b'[') => self.parse_array(),
            Some(b'"') => Ok(JsonVal::Str(self.parse_string()?)),
            Some(b't') => {
                self.expect_literal(b"true")?;
                Ok(JsonVal::Bool(true))
            }
            Some(b'f') => {
                self.expect_literal(b"false")?;
                Ok(JsonVal::Bool(false))
            }
            Some(b'n') => {
                self.expect_literal(b"null")?;
                Ok(JsonVal::Null)
            }
            Some(b'-' | b'0'..=b'9') => self.parse_number(),
            Some(c) => Err(format!(
                "unexpected JSON char `{}` at offset {}",
                c as char, self.pos
            )),
            None => Err("unexpected end of JSON input".to_owned()),
        };
        self.depth -= 1;
        res
    }

    fn expect_literal(&mut self, lit: &[u8]) -> Result<(), String> {
        self.skip_ws();
        if self.bytes[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(())
        } else {
            Err(format!("expected literal at offset {}", self.pos))
        }
    }

    fn parse_object(&mut self) -> Result<JsonVal, String> {
        self.pos += 1; // '{'
        let mut map = BTreeMap::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(JsonVal::Obj(JsonObj(map)));
        }
        loop {
            let key = self.parse_string()?;
            if self.peek() != Some(b':') {
                return Err(format!("expected `:` after key `{key}`"));
            }
            self.pos += 1;
            let val = self.parse_value()?;
            map.insert(key, val);
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(JsonVal::Obj(JsonObj(map)));
                }
                _ => return Err(format!("expected `,` or `}}` at offset {}", self.pos)),
            }
        }
    }

    fn parse_array(&mut self) -> Result<JsonVal, String> {
        self.pos += 1; // '['
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(JsonVal::Arr(items));
        }
        loop {
            items.push(self.parse_value()?);
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(JsonVal::Arr(items));
                }
                _ => return Err(format!("expected `,` or `]` at offset {}", self.pos)),
            }
        }
    }

    fn parse_string(&mut self) -> Result<String, String> {
        if self.peek() != Some(b'"') {
            return Err(format!("expected `\"` at offset {}", self.pos));
        }
        self.pos += 1;
        let mut out = String::new();
        let mut chunk_start = self.pos;
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b'"' => {
                    out.push_str(&self.src[chunk_start..self.pos]);
                    self.pos += 1;
                    return Ok(out);
                }
                b'\\' => {
                    out.push_str(&self.src[chunk_start..self.pos]);
                    self.pos += 1;
                    if self.pos >= self.bytes.len() {
                        return Err("unterminated JSON escape".to_owned());
                    }
                    let esc = self.bytes[self.pos];
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000c}'),
                        b'u' => {
                            if self.pos + 4 > self.bytes.len() {
                                return Err("short \\u escape in JSON".to_owned());
                            }
                            let hex = std::str::from_utf8(&self.bytes[self.pos..self.pos + 4])
                                .map_err(|_| "invalid utf8 in \\u escape".to_owned())?;
                            let code = u32::from_str_radix(hex, 16)
                                .map_err(|_| format!("invalid hex `{hex}` in \\u escape"))?;
                            self.pos += 4;
                            let ch = char::from_u32(code)
                                .ok_or_else(|| format!("invalid unicode scalar {code:#x}"))?;
                            out.push(ch);
                        }
                        other => {
                            return Err(format!("unsupported JSON escape `\\{}`", other as char));
                        }
                    }
                    chunk_start = self.pos;
                }
                _ => {
                    self.pos += 1;
                }
            }
        }
        Err("unterminated JSON string".to_owned())
    }

    fn parse_number(&mut self) -> Result<JsonVal, String> {
        self.skip_ws();
        let start = self.pos;
        while self.pos < self.bytes.len()
            && matches!(
                self.bytes[self.pos],
                b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E'
            )
        {
            self.pos += 1;
        }
        let slice = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| "invalid UTF-8 in JSON number".to_owned())?;
        let n = slice
            .parse::<f64>()
            .map_err(|e| format!("invalid JSON number `{slice}`: {e}"))?;
        if !n.is_finite() {
            return Err(format!("non-finite JSON number `{slice}`"));
        }
        Ok(JsonVal::Num(n))
    }
}
