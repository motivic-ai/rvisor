use std::collections::{BTreeMap, BTreeSet};

use crate::catalog::Tier;
use crate::gtest::SubtestStatus;
use crate::runner::{BinaryRunResult, BinaryStatus};

use super::comparison::{ComparisonMatrix, RunnerColumn};
use super::host::HostMetadata;
use super::pass_matrix::PassMatrix;

impl PassMatrix {
    /// Render a human-readable GitHub-Flavored Markdown pass matrix.
    pub fn to_markdown(&self) -> String {
        let mut md = String::new();
        md.push_str("# Conformance Pass Matrix\n\n");
        md.push_str(&format!("- **Runner:** `{}`", self.host.runner));
        if let Some(plat) = &self.host.runner_platform {
            md.push_str(&format!(" (`platform={plat}`)"));
        }
        if let Some(ver) = &self.host.runner_version {
            md.push_str(&format!(" — `{ver}`"));
        }
        md.push('\n');
        md.push_str(&format!(
            "- **Binary version:** `{}`\n\
             - **Host:** `{}` `{}` (kernel `{}`), {} CPU threads\n\
             - **Wall time:** {:.2}s\n\n",
            self.binary_version,
            self.host.os,
            self.host.arch,
            self.host.kernel,
            self.host.cpu_threads,
            self.wall_elapsed_ms as f64 / 1000.0,
        ));

        let s = &self.summary;
        md.push_str("## Summary\n\n");
        md.push_str(
            "| Metric | Total | Passed | Failed | Skipped | Crashed | Timed Out | Error | Not Run |\n",
        );
        md.push_str("|---|---:|---:|---:|---:|---:|---:|---:|---:|\n");
        md.push_str(&format!(
            "| Binaries | {} | {} | {} | {} | {} | {} | {} | - |\n",
            s.binaries_total,
            s.binaries_passed,
            s.binaries_failed,
            s.binaries_skipped,
            s.binaries_crashed,
            s.binaries_timed_out,
            s.binaries_error
        ));
        md.push_str(&format!(
            "| Subtests | {} | {} | {} | {} | {} | - | - | {} |\n\n",
            s.subtests_total,
            s.subtests_passed,
            s.subtests_failed,
            s.subtests_skipped,
            s.subtests_crashed,
            s.subtests_not_run
        ));

        // Tier breakdown table if tier metadata is present.
        if self.results.iter().any(|r| r.tier.is_some()) {
            md.push_str("## Breakdown by Tier\n\n");
            md.push_str("| Tier | Binaries | Passed | Failed | Skipped | Crashed | Timed Out | Subtests Passed / Total |\n");
            md.push_str("|---|---:|---:|---:|---:|---:|---:|---:|\n");
            for tier in Tier::ALL {
                let slice: Vec<&BinaryRunResult> = self
                    .results
                    .iter()
                    .filter(|r| r.tier == Some(tier))
                    .collect();
                if slice.is_empty() {
                    continue;
                }
                let bp = slice
                    .iter()
                    .filter(|r| r.status == BinaryStatus::Passed)
                    .count();
                let bf = slice
                    .iter()
                    .filter(|r| r.status == BinaryStatus::Failed)
                    .count();
                let bs = slice
                    .iter()
                    .filter(|r| r.status == BinaryStatus::Skipped)
                    .count();
                let bc = slice
                    .iter()
                    .filter(|r| r.status == BinaryStatus::Crashed)
                    .count();
                let bt = slice
                    .iter()
                    .filter(|r| r.status == BinaryStatus::TimedOut)
                    .count();
                let sp: usize = slice.iter().map(|r| r.passed).sum();
                let st: usize = slice.iter().map(|r| r.total_subtests()).sum();
                md.push_str(&format!(
                    "| `{}` | {} | {} | {} | {} | {} | {} | {} / {} |\n",
                    tier.as_str(),
                    slice.len(),
                    bp,
                    bf,
                    bs,
                    bc,
                    bt,
                    sp,
                    st
                ));
            }
            md.push('\n');
        }

        md.push_str("## Per-Binary Results\n\n");
        md.push_str(
            "| Binary | Tier | Status | Pass | Fail | Skip | Crash | Not Run | Duration (ms) | Notes |\n",
        );
        md.push_str("|---|---|---|---:|---:|---:|---:|---:|---:|---|\n");
        for r in &self.results {
            let tier_s = r.tier.map_or("-", Tier::as_str);
            let note = r
                .diagnostics
                .as_deref()
                .unwrap_or("")
                .replace('|', "\\|")
                .replace('\n', " ");
            md.push_str(&format!(
                "| `{}` | `{}` | `{}` | {} | {} | {} | {} | {} | {} | {} |\n",
                r.name,
                tier_s,
                r.status.as_str(),
                r.passed,
                r.failed,
                r.skipped,
                r.crashed,
                r.not_run,
                r.duration_ms,
                note
            ));
        }

        md
    }
}

impl ComparisonMatrix {
    /// Render a concise plain-text scoreboard summary for terminal output.
    pub fn format_text_summary(&self) -> String {
        let cols = self.all_columns();
        let header_labels: Vec<&str> = cols.iter().map(|(l, _)| l.as_str()).collect();
        let mut out = String::new();
        if self.is_multi_platform() {
            out.push_str(&format!(
                "Conformance Multi-Platform Pass Rate ({}) [binary_version={}]:\n",
                header_labels.join(" | "),
                self.binary_version
            ));
        } else {
            out.push_str(&format!(
                "Conformance 3-Column Pass Rate (native | runsc | rvisor) [binary_version={}]:\n",
                self.binary_version
            ));
        }
        let width = header_labels
            .iter()
            .map(|l| l.len())
            .max()
            .unwrap_or(7)
            .max(7);
        for (name, col) in &cols {
            match col {
                RunnerColumn::Measured(m) => {
                    let s = &m.summary;
                    let bin_pct = pct(s.binaries_passed, s.binaries_total);
                    let sub_pct = pct(s.subtests_passed, s.subtests_total);
                    let extra = format_runner_details(&m.host);
                    out.push_str(&format!(
                        "  {name:<width$} binaries={}/{} ({bin_pct}) | subtests={}/{} ({sub_pct}), not_run={} | wall={:.2}s{}\n",
                        s.binaries_passed,
                        s.binaries_total,
                        s.subtests_passed,
                        s.subtests_total,
                        s.subtests_not_run,
                        m.wall_elapsed_ms as f64 / 1000.0,
                        if extra.is_empty() {
                            String::new()
                        } else {
                            format!(" [{extra}]")
                        }
                    ));
                }
                RunnerColumn::Unavailable { reason } => {
                    out.push_str(&format!("  {name:<width$} (empty: {reason})\n"));
                }
            }
        }
        if let Some(native) = self.native.matrix() {
            let base = passed_cases(native);
            for (name, col) in cols.iter().skip(1) {
                if let Some(m) = col.matrix() {
                    let also = passed_cases(m).intersection(&base).count();
                    out.push_str(&format!(
                        "  {name:<width$} passes {also}/{} ({}) of the subtests that pass natively\n",
                        base.len(),
                        pct(also, base.len())
                    ));
                }
            }
        }
        for w in self.host_mismatch_warnings() {
            out.push_str(&format!("  WARNING: {w}\n"));
        }
        out
    }

    /// Render a GitHub-Flavored Markdown comparison pass-rate table.
    pub fn to_markdown(&self) -> String {
        let cols = self.all_columns();
        let mut md = String::new();
        let title_cols: Vec<String> = cols.iter().map(|(l, _)| format!("`{l}`")).collect();
        md.push_str(&format!(
            "# Conformance Pass Matrix ({})\n\n",
            title_cols.join(" | ")
        ));
        md.push_str(&format!(
            "- **Binary version:** `{}`\n",
            self.binary_version
        ));

        if let Some(host) = cols
            .iter()
            .find_map(|(_, col)| col.matrix())
            .map(|m| &m.host)
        {
            md.push_str(&format!(
                "- **Host:** `{}` `{}` (kernel `{}`), {} CPU threads\n",
                host.os, host.arch, host.kernel, host.cpu_threads
            ));
        }

        let describe_col = |label: &str, col: &RunnerColumn| -> String {
            match col {
                RunnerColumn::Measured(m) => {
                    let details = format_runner_details(&m.host);
                    if details.is_empty() {
                        format!("- **`{label}`:** measured")
                    } else {
                        format!("- **`{label}`:** measured ({details})")
                    }
                }
                RunnerColumn::Unavailable { reason } => {
                    format!("- **`{label}`:** _empty_ — {}", escape_md(reason))
                }
            }
        };
        for (label, col) in &cols {
            md.push_str(&describe_col(label, col));
            md.push('\n');
        }
        md.push('\n');

        for w in self.host_mismatch_warnings() {
            md.push_str(&format!("> **Warning:** {}\n\n", escape_md(&w)));
        }

        let push_row = |md: &mut String, first: &str, cells: Vec<String>| {
            md.push_str("| ");
            md.push_str(first);
            for c in cells {
                md.push_str(" | ");
                md.push_str(&c);
            }
            md.push_str(" |\n");
        };
        let push_sep = |md: &mut String, count: usize| {
            md.push('|');
            for _ in 0..count {
                md.push_str("---|");
            }
            md.push('\n');
        };

        md.push_str("## Summary\n\n");
        push_row(
            &mut md,
            "Metric",
            cols.iter().map(|(l, _)| l.clone()).collect(),
        );
        push_sep(&mut md, 1 + cols.len());

        let cell = |col: &RunnerColumn, f: &dyn Fn(&PassMatrix) -> String| -> String {
            match col {
                RunnerColumn::Measured(m) => f(m),
                RunnerColumn::Unavailable { .. } => String::new(),
            }
        };
        let status_cell = |col: &RunnerColumn| -> String {
            match col {
                RunnerColumn::Measured(m) => {
                    let details = format_runner_details(&m.host);
                    if details.is_empty() {
                        "measured".to_string()
                    } else {
                        escape_md(&details)
                    }
                }
                RunnerColumn::Unavailable { reason } => format!("_({})_", escape_md(reason)),
            }
        };

        push_row(
            &mut md,
            "Runner / Status",
            cols.iter().map(|(_, c)| status_cell(c)).collect(),
        );
        push_row(
            &mut md,
            "Binaries passed",
            cols.iter()
                .map(|(_, c)| {
                    cell(c, &|m| {
                        format!(
                            "{} / {} ({})",
                            m.summary.binaries_passed,
                            m.summary.binaries_total,
                            pct(m.summary.binaries_passed, m.summary.binaries_total)
                        )
                    })
                })
                .collect(),
        );
        push_row(
            &mut md,
            "Binaries failed / crashed / timed out",
            cols.iter()
                .map(|(_, c)| {
                    cell(c, &|m| {
                        format!(
                            "{} / {} / {}",
                            m.summary.binaries_failed,
                            m.summary.binaries_crashed,
                            m.summary.binaries_timed_out
                        )
                    })
                })
                .collect(),
        );
        push_row(
            &mut md,
            "Binaries skipped / error",
            cols.iter()
                .map(|(_, c)| {
                    cell(c, &|m| {
                        format!(
                            "{} / {}",
                            m.summary.binaries_skipped, m.summary.binaries_error
                        )
                    })
                })
                .collect(),
        );
        push_row(
            &mut md,
            "Subtests passed",
            cols.iter()
                .map(|(_, c)| {
                    cell(c, &|m| {
                        format!(
                            "{} / {} ({})",
                            m.summary.subtests_passed,
                            m.summary.subtests_total,
                            pct(m.summary.subtests_passed, m.summary.subtests_total)
                        )
                    })
                })
                .collect(),
        );
        push_row(
            &mut md,
            "Subtests failed / skipped / crashed",
            cols.iter()
                .map(|(_, c)| {
                    cell(c, &|m| {
                        format!(
                            "{} / {} / {}",
                            m.summary.subtests_failed,
                            m.summary.subtests_skipped,
                            m.summary.subtests_crashed
                        )
                    })
                })
                .collect(),
        );
        push_row(
            &mut md,
            "Subtests not run",
            cols.iter()
                .map(|(_, c)| cell(c, &|m| m.summary.subtests_not_run.to_string()))
                .collect(),
        );
        if let Some(native) = self.native.matrix() {
            let base = passed_cases(native);
            let also = |m: &PassMatrix| {
                let n = passed_cases(m).intersection(&base).count();
                format!("{n} / {} ({})", base.len(), pct(n, base.len()))
            };
            let mut row = Vec::with_capacity(cols.len());
            row.push(also(native));
            for (_, c) in cols.iter().skip(1) {
                row.push(cell(c, &also));
            }
            push_row(&mut md, "Of the subtests passing natively", row);
        }
        push_row(
            &mut md,
            "Wall time",
            cols.iter()
                .map(|(_, c)| cell(c, &|m| format!("{:.2}s", m.wall_elapsed_ms as f64 / 1000.0)))
                .collect(),
        );
        md.push('\n');

        // Collect union of all binary names and tier metadata across measured columns.
        let mut all_names = BTreeSet::new();
        let mut tier_by_name: BTreeMap<String, Tier> = BTreeMap::new();
        let mut maps: Vec<BTreeMap<&str, &BinaryRunResult>> =
            (0..cols.len()).map(|_| BTreeMap::new()).collect();
        for (idx, (_, col)) in cols.iter().enumerate() {
            if let Some(m) = col.matrix() {
                for r in &m.results {
                    all_names.insert(r.name.clone());
                    if let Some(t) = r.tier {
                        tier_by_name.entry(r.name.clone()).or_insert(t);
                    }
                    maps[idx].insert(r.name.as_str(), r);
                }
            }
        }

        if !tier_by_name.is_empty() {
            md.push_str("## Breakdown by Tier\n\n");
            push_row(
                &mut md,
                "Tier",
                cols.iter().map(|(l, _)| l.clone()).collect(),
            );
            push_sep(&mut md, 1 + cols.len());
            let tier_cell = |col: &RunnerColumn, tier: Tier| -> String {
                let Some(m) = col.matrix() else {
                    return String::new();
                };
                let slice: Vec<&BinaryRunResult> =
                    m.results.iter().filter(|r| r.tier == Some(tier)).collect();
                if slice.is_empty() {
                    return String::new();
                }
                let bp = slice
                    .iter()
                    .filter(|r| r.status == BinaryStatus::Passed)
                    .count();
                let sp: usize = slice.iter().map(|r| r.passed).sum();
                let st: usize = slice.iter().map(|r| r.total_subtests()).sum();
                format!("{bp}/{} bins ({sp}/{st} sub)", slice.len())
            };
            for tier in Tier::ALL {
                if !tier_by_name.values().any(|&t| t == tier) {
                    continue;
                }
                push_row(
                    &mut md,
                    &format!("`{}`", tier.as_str()),
                    cols.iter().map(|(_, c)| tier_cell(c, tier)).collect(),
                );
            }
            md.push('\n');
        }

        if !all_names.is_empty() {
            md.push_str("## Per-Binary Comparison\n\n");
            let mut hdr = Vec::with_capacity(1 + cols.len());
            hdr.push("Tier".to_string());
            hdr.extend(cols.iter().map(|(l, _)| l.clone()));
            push_row(&mut md, "Binary", hdr);
            push_sep(&mut md, 2 + cols.len());
            for name in &all_names {
                let tier_s = tier_by_name.get(name).copied().map_or("-", Tier::as_str);
                let mut row = Vec::with_capacity(1 + cols.len());
                row.push(format!("`{tier_s}`"));
                for map in &maps {
                    row.push(match map.get(name.as_str()) {
                        Some(r) => format_binary_cell(r),
                        None => String::new(),
                    });
                }
                push_row(&mut md, &format!("`{name}`"), row);
            }
        }

        md
    }
}

fn passed_cases(m: &PassMatrix) -> BTreeSet<(&str, &str)> {
    m.results
        .iter()
        .flat_map(|r| {
            r.subtests
                .iter()
                .filter(|s| s.status == SubtestStatus::Passed)
                .map(|s| (r.name.as_str(), s.full_name.as_str()))
        })
        .collect()
}

fn format_runner_details(host: &HostMetadata) -> String {
    let mut parts = Vec::new();
    if let Some(plat) = &host.runner_platform {
        parts.push(format!("platform={plat}"));
    }
    if let Some(ver) = &host.runner_version {
        parts.push(ver.clone());
    }
    parts.join(", ")
}

fn format_binary_cell(r: &BinaryRunResult) -> String {
    let total = r.total_subtests();
    if total == 0 {
        format!("`{}`", r.status.as_str())
    } else if r.failed > 0 || r.crashed > 0 {
        format!(
            "`{}` ({}/{}, {} fail)",
            r.status.as_str(),
            r.passed,
            total,
            r.failed + r.crashed
        )
    } else if r.skipped > 0 {
        format!(
            "`{}` ({}/{}, {} skip)",
            r.status.as_str(),
            r.passed,
            total,
            r.skipped
        )
    } else {
        format!("`{}` ({}/{})", r.status.as_str(), r.passed, total)
    }
}

fn pct(num: usize, den: usize) -> String {
    if den == 0 {
        "n/a".to_string()
    } else {
        format!("{:.1}%", (num as f64 / den as f64) * 100.0)
    }
}

fn escape_md(s: &str) -> String {
    s.replace('|', "\\|").replace('\n', " ")
}
