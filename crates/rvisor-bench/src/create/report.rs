//! Scoreboard table formatting and percentile calculations.

use std::fmt::Write as _;

use super::{
    CREATE_STAGES, Column, CreateBenchConfig, CreateSample, SNAP_NAPS, SNAP_PAGES, STAGES,
    Snapshot, Trial,
};

const TARGET_MS: f64 = 200.0;

pub(super) fn format_trial(n: usize, cfg: &CreateBenchConfig, trial: &Trial) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "\n--- trial {n} (realtime-vs-monotonic drift over trial: {:+.1} us) ---",
        trial.clock_drift_us
    );
    let _ = writeln!(
        out,
        "| column | create returned (ready) p50 / p99 ms | first guest output p50 / p99 ms | exit p50 / p99 ms |"
    );
    let _ = writeln!(out, "|---|---|---|---|");
    for (label, col) in &trial.columns {
        match col {
            Column::Proc(Ok(s)) => {
                let first: Vec<f64> = s.iter().map(|x| x.first_output_ms).collect();
                let exit: Vec<f64> = s.iter().map(|x| x.exit_ms).collect();
                let _ = writeln!(
                    out,
                    "| {label} | (no create step) | {} | {} (process exit) |",
                    p50_p99(&first),
                    p50_p99(&exit)
                );
            }
            Column::Plane(Ok(s)) => {
                let create: Vec<f64> = s.iter().map(|x| x.create_ms).collect();
                let first = offsets_ms(s, "first_output");
                let exit = offsets_ms(s, "exit_committed");
                let _ = writeln!(
                    out,
                    "| {label} | {} | {} | {} (exit committed) |",
                    p50_p99(&create),
                    p50_p99(&first),
                    p50_p99(&exit)
                );
            }
            Column::Proc(Err(e)) | Column::Plane(Err(e)) => {
                let _ = writeln!(out, "| {label} | (not measured: {e}) | | |");
            }
        }
    }
    for (label, col) in &trial.columns {
        let Column::Plane(Ok(s)) = col else { continue };
        let create: Vec<f64> = s.iter().map(|x| x.create_ms).collect();
        let p99 = percentile(&create, 99);
        let _ = writeln!(
            out,
            "\n{label}: create p99 {p99:.2} ms vs {TARGET_MS:.0} ms target -> {} (n={}, pool hits {}/{})",
            if p99 <= TARGET_MS { "within" } else { "over" },
            cfg.creates,
            s.iter().filter(|x| x.pool_hit).count(),
            s.len()
        );
        let _ = writeln!(
            out,
            "| stage | from | delta p50 / p99 ms | since post p50 / p99 ms |"
        );
        let _ = writeln!(out, "|---|---|---|---|");
        for (stage, from) in STAGES {
            let deltas: Vec<f64> = s
                .iter()
                .filter_map(|x| {
                    let a = *x.stages_ns.get(stage)?;
                    let b = *x.stages_ns.get(from)?;
                    Some((a as f64 - b as f64) / 1e6)
                })
                .collect();
            let _ = writeln!(
                out,
                "| {stage} | {from} | {} | {} |",
                p50_p99(&deltas),
                p50_p99(&offsets_ms(s, stage))
            );
        }
    }
    out.push_str(&format_snapshot(cfg, &trial.snapshot));
    out
}

fn format_snapshot(cfg: &CreateBenchConfig, snap: &Snapshot) -> String {
    let mut out = String::new();
    if snap.rows.is_empty() {
        return out;
    }
    let _ = writeln!(
        out,
        "\nsnapshot rows: guest `probe snapshot {SNAP_PAGES} {SNAP_NAPS}` ({} KiB touched, then parked); \
         rvisor: one fork snapshot of a template, {n} clones (each terminated once ready), then {n} \
         stop+resume cycles of one job, cold wardens; runsc: {} checkpoint+restore cycles, rootless under unshare -Urm",
        SNAP_PAGES * 4,
        cfg.restores,
        n = cfg.creates,
    );
    let _ = writeln!(out, "| row | p50 / p99 ms | n |");
    let _ = writeln!(out, "|---|---|---|");
    for (label, row) in &snap.rows {
        match row {
            Ok(xs) => {
                let _ = writeln!(out, "| {label} | {} | {} |", p50_p99(xs), xs.len());
            }
            Err(e) => {
                let _ = writeln!(out, "| {label} | (not measured: {e}) | |");
            }
        }
    }
    if !snap.clones.is_empty() {
        let _ = writeln!(
            out,
            "\nclone stages\n| stage | from | delta p50 / p99 ms | since post p50 / p99 ms |"
        );
        let _ = writeln!(out, "|---|---|---|---|");
        for (stage, from) in &STAGES[..CREATE_STAGES] {
            let deltas: Vec<f64> = snap
                .clones
                .iter()
                .filter_map(|x| {
                    let a = *x.stages_ns.get(stage)?;
                    let b = *x.stages_ns.get(from)?;
                    Some((a as f64 - b as f64) / 1e6)
                })
                .collect();
            let _ = writeln!(
                out,
                "| {stage} | {from} | {} | {} |",
                p50_p99(&deltas),
                p50_p99(&offsets_ms(&snap.clones, stage))
            );
        }
    }
    out
}

pub(super) fn format_spread(trials: &[Trial]) -> String {
    let mut out = String::from("\n--- spread of p50 across trials (min .. max ms) ---\n");
    let Some(first) = trials.first() else {
        return out;
    };
    for (idx, (label, _)) in first.columns.iter().enumerate() {
        let mut vals: Vec<(f64, f64)> = Vec::new();
        for t in trials {
            match &t.columns[idx].1 {
                Column::Proc(Ok(s)) => {
                    let f: Vec<f64> = s.iter().map(|x| x.first_output_ms).collect();
                    let e: Vec<f64> = s.iter().map(|x| x.exit_ms).collect();
                    vals.push((percentile(&f, 50), percentile(&e, 50)));
                }
                Column::Plane(Ok(s)) => {
                    let c: Vec<f64> = s.iter().map(|x| x.create_ms).collect();
                    vals.push((
                        percentile(&c, 50),
                        percentile(&offsets_ms(s, "exit_committed"), 50),
                    ));
                }
                _ => {}
            }
        }
        if vals.is_empty() {
            let _ = writeln!(out, "{label}: not measured");
            continue;
        }
        let range = |f: fn(&(f64, f64)) -> f64| {
            let xs: Vec<f64> = vals.iter().map(f).filter(|x| x.is_finite()).collect();
            if xs.len() < vals.len() {
                return "not measured".to_owned();
            }
            let lo = xs.iter().copied().fold(f64::INFINITY, f64::min);
            let hi = xs.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            format!("{lo:.2} .. {hi:.2}")
        };
        let first_name = if matches!(first.columns[idx].1, Column::Plane(_)) {
            "create returned"
        } else {
            "first output"
        };
        let _ = writeln!(
            out,
            "{label}: {first_name} {} | exit {}",
            range(|v| v.0),
            range(|v| v.1)
        );
    }
    for (idx, (label, _)) in first.snapshot.rows.iter().enumerate() {
        let p50s: Vec<f64> = trials
            .iter()
            .filter_map(|t| t.snapshot.rows.get(idx)?.1.as_ref().ok())
            .map(|xs| percentile(xs, 50))
            .collect();
        if p50s.is_empty() {
            let _ = writeln!(out, "{label}: not measured");
            continue;
        }
        let lo = p50s.iter().copied().fold(f64::INFINITY, f64::min);
        let hi = p50s.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let _ = writeln!(out, "{label}: {lo:.2} .. {hi:.2}");
    }
    out
}

fn offsets_ms(samples: &[CreateSample], stage: &str) -> Vec<f64> {
    samples
        .iter()
        .filter_map(|x| {
            let a = *x.stages_ns.get(stage)?;
            let b = *x.stages_ns.get("post")?;
            Some((a as f64 - b as f64) / 1e6)
        })
        .collect()
}

/// Nearest-rank percentile for an integer percent `p`.
pub(super) fn percentile(xs: &[f64], p: usize) -> f64 {
    if xs.is_empty() {
        return f64::NAN;
    }
    let mut v = xs.to_vec();
    v.sort_by(f64::total_cmp);
    let rank = (p * v.len()).div_ceil(100);
    v[rank.clamp(1, v.len()) - 1]
}

fn p50_p99(xs: &[f64]) -> String {
    if xs.is_empty() {
        return "(no samples)".into();
    }
    format!("{:.2} / {:.2}", percentile(xs, 50), percentile(xs, 99))
}
