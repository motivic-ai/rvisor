#![forbid(unsafe_code)]
#![cfg_attr(
    not(all(target_os = "linux", target_arch = "x86_64")),
    allow(dead_code, unused_imports)
)]

//! Signal delivery + `rt_sigreturn` round trip with the widest vector registers live
//! (`fixtures/xsave_signals.rs bench <n>`, x86-64): native, then this tree's warden on
//! systrap and ptrace in process, then any `--warden <label>=<rvisor-warden binary>` given
//! (to compare builds back to back). Runs are interleaved; the summary is median and
//! min–max of the guest-measured mean per signal.
//!
//! `cargo bench -p rvisor-warden --bench signal_cost [-- --signals N --runs R --warden L=PATH]`

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn main() {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    use rvisor_warden::image::ResolvedColdBoot;
    use rvisor_warden::runtime::{PlatformBackend, RunningSandbox, set_console_sink};

    let mut signals = 20_000u64;
    let mut runs = 5usize;
    let mut wardens: Vec<(String, PathBuf)> = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--signals" => signals = args.next().unwrap().parse().unwrap(),
            "--runs" => runs = args.next().unwrap().parse().unwrap(),
            "--warden" => {
                let v = args.next().unwrap();
                let (label, path) = v.split_once('=').expect("--warden <label>=<path>");
                wardens.push((label.to_string(), PathBuf::from(path)));
            }
            _ => {}
        }
    }

    let dir = std::env::temp_dir().join(format!("rvisor-signal-cost-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let elf = build_fixture(&dir);
    let n = signals.to_string();

    let mut cells: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    for run in 0..runs {
        let mut row = vec![(
            "native".to_string(),
            run_child(Command::new(&elf).args(["bench", &n])),
        )];
        for (label, backend) in [
            ("in-process systrap", PlatformBackend::SeccompTrap),
            ("in-process ptrace", PlatformBackend::Ptrace),
        ] {
            let buf = Arc::new(Mutex::new(Vec::new()));
            let sink = Arc::clone(&buf);
            set_console_sink(Some(Arc::new(move |b: &[u8]| {
                sink.lock().unwrap().extend_from_slice(b)
            })));
            let boot = ResolvedColdBoot {
                elf_bytes: std::fs::read(&elf).unwrap(),
                argv: vec![
                    b"/bin/xsave-signals".to_vec(),
                    b"bench".to_vec(),
                    n.clone().into_bytes(),
                ],
                envp: Vec::new(),
                execfn: b"/bin/xsave-signals".to_vec(),
                rootfs: None,
                tty: false,
            };
            let mut sb = RunningSandbox::launch_on_backend(backend, boot).expect("launch");
            sb.recv_completion_timeout(Duration::from_secs(600))
                .expect("guest finished");
            set_console_sink(None);
            let out = String::from_utf8_lossy(&buf.lock().unwrap()).into_owned();
            row.push((label.to_string(), parse(&out)));
        }
        for (label, warden) in &wardens {
            for p in ["systrap", "ptrace"] {
                let mut cmd = Command::new(warden);
                cmd.env("RVISOR_PLATFORM", p)
                    .arg("--run")
                    .arg(&elf)
                    .args(["--", "bench", &n]);
                row.push((format!("{label} {p}"), run_child(&mut cmd)));
            }
        }
        let line: Vec<String> = row.iter().map(|(l, v)| format!("{l} {v:.0}")).collect();
        println!("run {run}: {}", line.join(" | "));
        for (l, v) in row {
            cells.entry(l).or_default().push(v);
        }
    }
    println!(
        "\nsignal round trip, ns per signal ({signals} signals, {runs} runs): median (min-max)"
    );
    for (label, mut v) in cells {
        v.sort_by(f64::total_cmp);
        println!(
            "{label:>28}: {:>10.0} ({:.0}-{:.0})",
            v[v.len() / 2],
            v[0],
            v[v.len() - 1]
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn main() {
    println!("signal_cost: x86-64 Linux only");
}

struct Reaped(Child);

impl Drop for Reaped {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn build_fixture(dir: &Path) -> PathBuf {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let out = dir.join("xsave-signals");
    let status = Command::new("rustc")
        .current_dir(&root)
        .args(["--edition=2024", "--target", "x86_64-unknown-linux-musl"])
        .args(["-C", "linker=rust-lld", "-C", "target-feature=+crt-static"])
        .args(["-C", "relocation-model=static", "-O", "-o"])
        .arg(&out)
        .arg(root.join("fixtures/xsave_signals.rs"))
        .status()
        .expect("rustc");
    assert!(status.success(), "building xsave-signals: {status}");
    out
}

fn run_child(cmd: &mut Command) -> f64 {
    let mut child = Reaped(cmd.stdout(Stdio::piped()).spawn().expect("spawn"));
    let deadline = Instant::now() + Duration::from_secs(600);
    while child.0.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "bench child hung");
        std::thread::sleep(Duration::from_millis(5));
    }
    let mut out = String::new();
    std::io::Read::read_to_string(child.0.stdout.as_mut().unwrap(), &mut out).unwrap();
    parse(&out)
}

fn parse(out: &str) -> f64 {
    out.lines()
        .find_map(|l| l.strip_prefix("signal_round_trip_ns: "))
        .unwrap_or_else(|| panic!("no result in:\n{out}"))
        .parse()
        .unwrap()
}
