#![forbid(unsafe_code)]

//! Wall time of `rvisor-warden --run <probe> -- none` for a sandbox without GPUs, from
//! spawn to exit. Set `RVISOR_WARDEN_BASELINE=<path>` to a warden built without the GPU
//! code: the two binaries then alternate run by run, in the same rounds.
//!
//! `cargo bench -p rvisor-warden --bench gpu_startup [-- <runs per round> <rounds>]`

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const TARGET: &str = if cfg!(target_arch = "aarch64") {
    "aarch64-unknown-linux-musl"
} else {
    "x86_64-unknown-linux-musl"
};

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

fn run_once(warden: &Path, elf: &Path) -> Duration {
    let start = Instant::now();
    let status = Command::new(warden)
        .arg("--run")
        .arg(elf)
        .args(["--", "none"])
        .env_remove("RVISOR_PLATFORM")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("spawn rvisor-warden");
    let took = start.elapsed();
    assert!(status.success(), "{} exited {status}", warden.display());
    took
}

fn summary(mut v: Vec<Duration>) -> String {
    v.sort();
    let us = |d: Duration| d.as_secs_f64() * 1e6;
    let at = |q: f64| us(v[((v.len() - 1) as f64 * q) as usize]);
    format!(
        "median={:.0} us p10={:.0} us p90={:.0} us (n={})",
        at(0.5),
        at(0.1),
        at(0.9),
        v.len()
    )
}

fn main() {
    let args: Vec<String> = std::env::args()
        .skip(1)
        .filter(|a| a != "--bench")
        .collect();
    let runs: usize = args.first().and_then(|s| s.parse().ok()).unwrap_or(30);
    let rounds: usize = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(3);
    let dir = std::env::temp_dir().join(format!("rvisor-gpu-startup-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let elf = probe_elf(&dir);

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
    for (_, path) in &wardens {
        run_once(path, &elf);
    }
    println!("no-GPU sandbox start-to-exit, {runs} runs per binary per round, alternating");
    for round in 1..=rounds {
        let mut times = vec![Vec::with_capacity(runs); wardens.len()];
        for _ in 0..runs {
            for (i, (_, path)) in wardens.iter().enumerate() {
                times[i].push(run_once(path, &elf));
            }
        }
        for ((name, _), t) in wardens.iter().zip(times) {
            println!("round {round} {name}: {}", summary(t));
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}
