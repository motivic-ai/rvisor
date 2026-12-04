use std::collections::BTreeMap;
use std::path::Path;

use crate::drain::{escape_json, percentile, write_atomic};
use crate::snapshot::format_byte_size;

use super::METRICS;
use super::warden::UNEXPLAINED;

/// One repeat of one column at one size.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RunRow {
    pub column: String,
    pub vram_bytes: u64,
    pub run: usize,
    pub values: BTreeMap<&'static str, f64>,
    pub unavailable: BTreeMap<&'static str, String>,
    pub error: Option<String>,
}

impl RunRow {
    pub(super) fn new(column: &str, vram_bytes: u64, run: usize) -> Self {
        Self {
            column: column.to_owned(),
            vram_bytes,
            run,
            ..Self::default()
        }
    }

    pub(super) fn set(&mut self, key: &'static str, value: f64) {
        debug_assert!(METRICS.iter().any(|m| m.0 == key));
        self.values.insert(key, value);
    }

    pub(super) fn lacks(&mut self, keys: &[&'static str], reason: &str) {
        for key in keys {
            self.unavailable.insert(key, reason.to_owned());
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct GpuParityReport {
    pub kernel: String,
    pub driver_version: Option<String>,
    pub gpu_name: Option<String>,
    pub probe_sha256: Option<String>,
    pub runsc_version: Option<String>,
    pub clone_live: bool,
    pub restore_fault: Option<String>,
    pub cache: &'static str,
    pub columns: Vec<String>,
    pub column_unavailable: BTreeMap<String, String>,
    pub rows: Vec<RunRow>,
}

impl GpuParityReport {
    /// The report of a host where the probe cannot be built: no column can run.
    pub(super) fn without_probe(mut self, why: &str) -> Self {
        for column in &self.columns {
            self.column_unavailable
                .insert(column.clone(), format!("the probe was not built: {why}"));
        }
        self
    }

    /// True when every requested column produced every repeat without an error, and every
    /// score of every column has a value or a reason.
    pub fn passed(&self) -> bool {
        self.column_unavailable.is_empty()
            && !self.rows.is_empty()
            && self.rows.iter().all(|r| r.error.is_none())
            && self.unexplained_scores().is_empty()
    }

    /// `(column, size, score)` for every score a column ran for and neither measured,
    /// marked unavailable, nor failed.
    pub fn unexplained_scores(&self) -> Vec<(String, u64, &'static str)> {
        let mut ran: Vec<(&str, u64)> = self
            .rows
            .iter()
            .map(|r| (r.column.as_str(), r.vram_bytes))
            .collect();
        ran.sort_unstable();
        ran.dedup();
        let mut out = Vec::new();
        for (column, size) in ran {
            for &(key, score, _) in METRICS {
                if score && self.cell(column, size, key) == UNEXPLAINED {
                    out.push((column.to_owned(), size, key));
                }
            }
        }
        out
    }

    fn samples(&self, column: &str, vram_bytes: u64, key: &str) -> Vec<f64> {
        self.rows
            .iter()
            .filter(|r| r.column == column && r.vram_bytes == vram_bytes && r.error.is_none())
            .filter_map(|r| r.values.get(key).copied())
            .collect()
    }

    pub(super) fn cell(&self, column: &str, vram_bytes: u64, key: &str) -> String {
        if let Some(reason) = self.column_unavailable.get(column) {
            return format!("unavailable: {reason}");
        }
        let mut samples = self.samples(column, vram_bytes, key);
        if samples.is_empty() {
            let rows: Vec<&RunRow> = self
                .rows
                .iter()
                .filter(|r| r.column == column && r.vram_bytes == vram_bytes)
                .collect();
            if let Some(reason) = rows.iter().find_map(|r| r.unavailable.get(key)) {
                return format!("unavailable: {reason}");
            }
            let score = METRICS.iter().any(|m| m.0 == key && m.1);
            return if !score || rows.is_empty() {
                String::new()
            } else if rows.iter().any(|r| r.error.is_some()) {
                "failed (see raw rows)".to_owned()
            } else {
                UNEXPLAINED.to_owned()
            };
        }
        samples.sort_by(f64::total_cmp);
        let unit = |v: f64| {
            if key.ends_with("_bytes") {
                format!("{:.1} MiB", v / (1u64 << 20) as f64)
            } else if key.ends_with("_ms") {
                format!("{v:.1}")
            } else {
                format!("{v:.0}")
            }
        };
        format!(
            "{} [{} .. {}] (n={})",
            unit(percentile(&samples, 50.0)),
            unit(samples[0]),
            unit(samples[samples.len() - 1]),
            samples.len()
        )
    }

    pub fn render_table(&self) -> String {
        let mut out = String::new();
        out.push_str("=== rvisor GPU checkpoint parity scoreboard ===\n");
        out.push_str(&format!(
            "kernel: {} | driver: {} | gpu: {} | snapshot page cache before each restore: {}\n",
            self.kernel,
            self.driver_version.as_deref().unwrap_or("unknown"),
            self.gpu_name.as_deref().unwrap_or("unknown"),
            self.cache
        ));
        out.push_str(&format!(
            "probe sha256: {} | runsc: {}\n",
            self.probe_sha256.as_deref().unwrap_or("unknown"),
            self.runsc_version.as_deref().unwrap_or("not run")
        ));
        if let Some(fault) = &self.restore_fault {
            out.push_str(&format!("restore fault: {fault}\n"));
        }
        if self.clone_live {
            out.push_str("clone: live snapshot on the source GPU\n");
        }
        for (column, reason) in &self.column_unavailable {
            out.push_str(&format!("column {column} unavailable: {reason}\n"));
        }
        out.push_str("cells: median [min .. max] (n) over the repeats that completed\n");
        let mut sizes: Vec<u64> = self.rows.iter().map(|r| r.vram_bytes).collect();
        sizes.sort_unstable();
        sizes.dedup();
        for size in sizes {
            out.push_str(&format!(
                "\n--- device memory {} ---\n",
                format_byte_size(size)
            ));
            out.push_str("| metric |");
            for c in &self.columns {
                out.push_str(&format!(" {c} |"));
            }
            out.push_str("\n|---|");
            out.push_str(&"---|".repeat(self.columns.len()));
            out.push('\n');
            for &(key, score, _) in METRICS {
                let cells: Vec<String> = self
                    .columns
                    .iter()
                    .map(|c| self.cell(c, size, key))
                    .collect();
                let measured_somewhere = cells
                    .iter()
                    .zip(&self.columns)
                    .any(|(cell, c)| !cell.is_empty() && !self.column_unavailable.contains_key(c));
                if !measured_somewhere {
                    continue;
                }
                out.push_str(&format!(
                    "| {}{key} |",
                    if score { "**score** " } else { "" }
                ));
                for cell in cells {
                    out.push_str(&format!(" {cell} |"));
                }
                out.push('\n');
            }
        }
        let failed: Vec<&RunRow> = self.rows.iter().filter(|r| r.error.is_some()).collect();
        if !failed.is_empty() {
            out.push_str("\nfailed repeats:\n");
            for r in failed {
                out.push_str(&format!(
                    "- {} {} run {}: {}\n",
                    r.column,
                    format_byte_size(r.vram_bytes),
                    r.run,
                    r.error.as_deref().unwrap_or_default()
                ));
            }
        }
        out
    }

    pub fn to_json(&self) -> String {
        let opt = |v: &Option<String>| match v {
            Some(s) => format!("\"{}\"", escape_json(s)),
            None => "null".to_owned(),
        };
        let rows: Vec<String> = self
            .rows
            .iter()
            .map(|r| {
                let values: Vec<String> = r
                    .values
                    .iter()
                    .map(|(k, v)| format!("\"{k}\":{v}"))
                    .collect();
                let lacks: Vec<String> = r
                    .unavailable
                    .iter()
                    .map(|(k, v)| format!("\"{k}\":\"{}\"", escape_json(v)))
                    .collect();
                format!(
                    "{{\"column\":\"{}\",\"vram_bytes\":{},\"run\":{},\"values\":{{{}}},\"unavailable\":{{{}}},\"error\":{}}}",
                    r.column,
                    r.vram_bytes,
                    r.run,
                    values.join(","),
                    lacks.join(","),
                    opt(&r.error)
                )
            })
            .collect();
        let column_unavailable: Vec<String> = self
            .column_unavailable
            .iter()
            .map(|(k, v)| format!("\"{k}\":\"{}\"", escape_json(v)))
            .collect();
        let clone = if self.clone_live {
            "\"clone\":true,"
        } else {
            ""
        };
        format!(
            "{{\"scoreboard\":\"gpu-parity\",\"kernel\":\"{}\",\"driver_version\":{},\"gpu_name\":{},\"probe_sha256\":{},\"runsc_version\":{},\"restore_fault\":{},{clone}\"cache\":\"{}\",\"column_unavailable\":{{{}}},\"rows\":[{}]}}",
            escape_json(&self.kernel),
            opt(&self.driver_version),
            opt(&self.gpu_name),
            opt(&self.probe_sha256),
            opt(&self.runsc_version),
            opt(&self.restore_fault),
            self.cache,
            column_unavailable.join(","),
            rows.join(",")
        )
    }

    pub fn save_json(&self, path: &Path) -> Result<(), String> {
        write_atomic(path, &self.to_json())
    }
}
