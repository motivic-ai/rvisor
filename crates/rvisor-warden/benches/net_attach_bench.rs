#![forbid(unsafe_code)]

//! Start-up, memory, and idle wakeups benchmark of the network attach.
//!
//! Run with:
//! `cargo bench -p rvisor-warden --bench net_attach_bench`
//!
//! With `RVISOR_WARDEN_BASELINE_BIN` set (a warden built without networking, e.g. from the
//! commit before #265), runs alternate between it and this build in one invocation.

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod bench {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Output, Stdio};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;
    use std::time::{Duration, Instant};

    const GUEST_TIMEOUT: Duration = Duration::from_secs(30);
    const COMPILE_TIMEOUT: Duration = Duration::from_secs(60);

    const IDLE_GUEST_SRC: &str = r#"
use std::io::Write;
use std::thread;
use std::time::Duration;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let ms: u64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(0);
    let mut out = std::io::stdout();
    out.write_all(b"ready\n").expect("write ready");
    out.flush().expect("flush ready");
    thread::sleep(Duration::from_millis(ms));
}
"#;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(prefix: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct ChildGuard(Option<Child>);

    impl ChildGuard {
        fn wait_output(&mut self, timeout: Duration) -> Output {
            let deadline = Instant::now() + timeout;
            let child = self.0.as_mut().expect("child already waited");
            while child.try_wait().expect("try_wait").is_none() {
                assert!(
                    Instant::now() < deadline,
                    "child timed out after {timeout:?}"
                );
                thread::sleep(Duration::from_millis(10));
            }
            self.0
                .take()
                .expect("child")
                .wait_with_output()
                .expect("wait_with_output")
        }
    }

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(mut c) = self.0.take() {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }

    fn build_idle_guest(dir: &Path) -> PathBuf {
        let src = dir.join("idle_guest.rs");
        let bin = dir.join("idle-guest");
        fs::write(&src, IDLE_GUEST_SRC).expect("write guest source");
        let child = Command::new("rustc")
            .args([
                "--edition=2024",
                "--target",
                "x86_64-unknown-linux-musl",
                "-C",
                "linker=rust-lld",
                "-C",
                "target-feature=+crt-static",
                "-C",
                "relocation-model=static",
                "-O",
                "-o",
            ])
            .arg(&bin)
            .arg(&src)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn rustc");
        let out = ChildGuard(Some(child)).wait_output(COMPILE_TIMEOUT);
        assert!(
            out.status.success(),
            "rustc failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).expect("chmod guest");
        bin
    }

    fn start_idle(warden: &Path, elf: &Path, ms: u32) -> (ChildGuard, Duration) {
        let start = Instant::now();
        let mut child = Command::new(warden)
            .env("RVISOR_PLATFORM", "systrap")
            .arg("--run")
            .arg(elf)
            .arg("--")
            .args(["idle", &ms.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn warden");
        let mut out = std::io::BufReader::new(child.stdout.take().unwrap());
        let guard = ChildGuard(Some(child));
        let mut line = String::new();
        std::io::BufRead::read_line(&mut out, &mut line).expect("read ready");
        assert_eq!(line, "ready\n", "guest did not start");
        (guard, start.elapsed())
    }

    fn timer_thread_switches(pid: u32) -> Option<u64> {
        for task in fs::read_dir(format!("/proc/{pid}/task")).ok()? {
            let dir = task.ok()?.path();
            let comm = fs::read_to_string(dir.join("comm")).unwrap_or_default();
            if comm.trim_end() == "warden-net-time" {
                let status = fs::read_to_string(dir.join("status")).ok()?;
                let line = status
                    .lines()
                    .find(|l| l.starts_with("voluntary_ctxt_switches:"))?;
                return line.split_whitespace().nth(1)?.parse().ok();
            }
        }
        None
    }

    fn vm_rss_kib(pid: u32) -> u64 {
        let status = fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
        status
            .lines()
            .find(|l| l.starts_with("VmRSS:"))
            .and_then(|l| l.split_whitespace().nth(1)?.parse().ok())
            .unwrap_or(0)
    }

    pub fn run() {
        const RUNS: usize = 20;
        let tmp = TempDir::new("rvisor-warden-net-attach-bench");
        let elf = build_idle_guest(&tmp.0);
        let mut bins = vec![(
            "this build",
            PathBuf::from(env!("CARGO_BIN_EXE_rvisor-warden")),
        )];
        if let Some(base) = std::env::var_os("RVISOR_WARDEN_BASELINE_BIN") {
            bins.push(("baseline", PathBuf::from(base)));
        }
        let mut results: Vec<(Vec<Duration>, Vec<u64>, Vec<u64>)> =
            vec![Default::default(); bins.len()];
        for _ in 0..RUNS {
            for (i, (_, bin)) in bins.iter().enumerate() {
                let (mut warden, ready) = start_idle(bin, &elf, 1200);
                let pid = warden.0.as_ref().unwrap().id();
                thread::sleep(Duration::from_millis(100));
                results[i].1.push(vm_rss_kib(pid));
                if let Some(before) = timer_thread_switches(pid) {
                    thread::sleep(Duration::from_secs(1));
                    let after = timer_thread_switches(pid).unwrap_or(before);
                    results[i].2.push(after - before);
                }
                results[i].0.push(ready);
                let _ = warden.wait_output(GUEST_TIMEOUT);
            }
        }
        for ((label, _), (mut ready, mut rss, mut wake)) in bins.iter().zip(results) {
            ready.sort();
            rss.sort_unstable();
            wake.sort_unstable();
            let mid = |n: usize| n / 2;
            println!(
                "{label}: start to ready p50 {:.2} ms [{:.2}-{:.2}], VmRSS p50 {} KiB [{}-{}], net timer wakeups per idle second {} (n={RUNS})",
                ready[mid(ready.len())].as_secs_f64() * 1e3,
                ready[0].as_secs_f64() * 1e3,
                ready[ready.len() - 1].as_secs_f64() * 1e3,
                rss[mid(rss.len())],
                rss[0],
                rss[rss.len() - 1],
                wake.get(mid(wake.len())).map_or(
                    "none (no timer thread)".to_string(),
                    |w| format!("{w} [{}-{}]", wake[0], wake[wake.len() - 1]),
                ),
            );
        }
    }
}

fn main() {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    bench::run();
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    println!("net_attach_bench: Linux x86_64 only; skipped");
}
