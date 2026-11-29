#![forbid(unsafe_code)]

//! Start-up cost of a sandbox without GPUs: `rvisor-warden --version` (exec, dynamic
//! loading and relocation, no sandbox) and `rvisor-warden --run <probe> -- none` (the
//! smallest no-GPU sandbox: boots, lists `/dev`, exits). Set `RVISOR_WARDEN_BASELINE=<path>`
//! to a warden built without the GPU code: the binaries then alternate run by run.
//! Each run is timed bare, then repeated under `perf stat` (`$PERF`, default `perf`) for
//! user-space instructions, page faults and task clock; without a working perf only the
//! wall times are printed.
//!
//! `cargo bench -p rvisor-warden --bench gpu_startup [-- <version runs> <sandbox runs> <rounds>]`

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

const TARGET: &str = if cfg!(target_arch = "aarch64") {
    "aarch64-unknown-linux-musl"
} else {
    "x86_64-unknown-linux-musl"
};
const EVENTS: &str = "instructions:u,page-faults:u,task-clock:u";

/// Removes the bench's scratch directory however the bench ends.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn probe_elf(dir: &Path) -> PathBuf {
    let out = dir.join("gpu_probe");
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/guests/gpu_probe.rs");
    let status = Command::new("rustc")
        .args(["--edition=2024", "--target", TARGET])
        .args(["-C", "linker=rust-lld", "-C", "target-feature=+crt-static"])
        .args(["-C", "relocation-model=static", "-O", "-o"])
        .arg(&out)
        .arg(&src)
        .status()
        .expect("spawn rustc for the probe guest");
    assert!(
        status.success(),
        "rustc failed building the probe: {status}"
    );
    out
}

/// One run: wall microseconds, then `[instructions, page faults, task-clock ms]` from perf.
fn run_once(perf: Option<&str>, warden: &Path, args: &[&str]) -> (f64, Option<[f64; 3]>) {
    let quiet = |cmd: &mut Command| {
        cmd.env_remove("RVISOR_PLATFORM")
            .stdin(Stdio::null())
            .stdout(Stdio::null());
    };
    let mut cmd = Command::new(warden);
    cmd.args(args).stderr(Stdio::null());
    quiet(&mut cmd);
    let start = Instant::now();
    let status = cmd.status().expect("spawn rvisor-warden");
    let wall = start.elapsed().as_secs_f64() * 1e6;
    assert!(status.success(), "{} exited {status}", warden.display());

    let counters = perf.and_then(|perf| {
        let mut cmd = Command::new(perf);
        cmd.args(["stat", "-x", ",", "-e", EVENTS, "--"])
            .arg(warden)
            .args(args)
            .stderr(Stdio::piped());
        quiet(&mut cmd);
        let out = cmd.output().ok().filter(|o| o.status.success())?;
        let text = String::from_utf8_lossy(&out.stderr);
        let value = |event: &str| {
            text.lines()
                .find(|l| l.split(',').nth(2).is_some_and(|e| e == event))
                .and_then(|l| l.split(',').next()?.parse::<f64>().ok())
        };
        Some([
            value("instructions:u")?,
            value("page-faults:u")?,
            value("task-clock:u")?,
        ])
    });
    (wall, counters)
}

fn stats(mut v: Vec<f64>) -> String {
    v.sort_by(f64::total_cmp);
    let at = |q: f64| v[((v.len() - 1) as f64 * q) as usize];
    format!(
        "median={:.1} p10={:.1} p90={:.1} min={:.1} max={:.1}",
        at(0.5),
        at(0.1),
        at(0.9),
        v[0],
        v[v.len() - 1]
    )
}

fn main() {
    let args: Vec<usize> = std::env::args()
        .skip(1)
        .filter_map(|a| a.parse().ok())
        .collect();
    let version_runs = args.first().copied().unwrap_or(300);
    let sandbox_runs = args.get(1).copied().unwrap_or(100);
    let rounds = args.get(2).copied().unwrap_or(3);

    let scratch = Scratch(
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("gpu-startup-{}", std::process::id())),
    );
    std::fs::create_dir_all(&scratch.0).unwrap();
    let elf = probe_elf(&scratch.0);
    let elf = elf.to_str().unwrap();

    let mut wardens = vec![(
        "with-gpu-code",
        PathBuf::from(env!("CARGO_BIN_EXE_rvisor-warden")),
    )];
    if let Some(base) = std::env::var_os("RVISOR_WARDEN_BASELINE") {
        wardens.push(("baseline", PathBuf::from(base)));
    }
    for (name, path) in &wardens {
        let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        println!("{name}: {} ({size} bytes)", path.display());
    }
    let perf_bin = std::env::var("PERF").unwrap_or_else(|_| "perf".into());
    let perf = run_once(Some(&perf_bin), &wardens[0].1, &["--version"])
        .1
        .map(|_| perf_bin.as_str());
    println!(
        "perf: {}",
        perf.map_or("unavailable, wall times only".into(), |p| format!(
            "{p} stat -e {EVENTS}"
        ))
    );

    let modes: [(&str, Vec<&str>, usize); 2] = [
        ("--version", vec!["--version"], version_runs),
        ("--run none", vec!["--run", elf, "--", "none"], sandbox_runs),
    ];
    for (mode, argv, runs) in &modes {
        println!("== {mode}: {runs} runs per binary per round, alternating");
        for (_, path) in &wardens {
            run_once(perf, path, argv);
        }
        for round in 1..=rounds {
            let mut wall = vec![Vec::new(); wardens.len()];
            let mut counters = vec![[Vec::new(), Vec::new(), Vec::new()]; wardens.len()];
            for _ in 0..*runs {
                for (i, (_, path)) in wardens.iter().enumerate() {
                    let (w, c) = run_once(perf, path, argv);
                    wall[i].push(w);
                    for (k, v) in c.into_iter().flatten().enumerate() {
                        counters[i][k].push(v);
                    }
                }
            }
            for (i, (name, _)) in wardens.iter().enumerate() {
                println!("round {round} {name} wall_us: {}", stats(wall[i].clone()));
                for (k, unit) in ["instructions", "page_faults", "task_clock_ms"]
                    .iter()
                    .enumerate()
                {
                    if !counters[i][k].is_empty() {
                        println!(
                            "round {round} {name} {unit}: {}",
                            stats(counters[i][k].clone())
                        );
                    }
                }
            }
        }
    }
}
