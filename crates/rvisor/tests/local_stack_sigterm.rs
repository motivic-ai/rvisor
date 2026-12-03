#![forbid(unsafe_code)]

//! End-to-end signal-handling tests for `rvisor local up --mode real` (Issue #96).
//!
//! Verifies that sending `SIGTERM` or `SIGINT` to `rvisor local up --mode real`
//! terminates and reaps every tracked child process (`rvisor-infra-scheduler`,
//! `rvisor-infra-api`, and the worker) by PID — never by name — and closes their
//! listening sockets before `rvisor` exits.

#[cfg(unix)]
mod unix_tests {
    use std::env;
    use std::fs;
    use std::io::{BufRead, BufReader};
    use std::net::{SocketAddr, TcpStream};
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;
    use std::time::{Duration, Instant};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let id = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = env::temp_dir().join(format!(
                "rvisor-sigterm-{label}-{}-{id}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct ProcessGuard {
        child: Option<Child>,
        extra_pids: Vec<u32>,
    }

    impl ProcessGuard {
        fn new(child: Child) -> Self {
            Self {
                child: Some(child),
                extra_pids: Vec::new(),
            }
        }

        fn track_pid(&mut self, pid: u32) {
            self.extra_pids.push(pid);
        }

        fn inner_mut(&mut self) -> &mut Child {
            self.child.as_mut().expect("child already taken")
        }

        fn mark_reaped(&mut self) {
            self.child = None;
        }
    }

    impl Drop for ProcessGuard {
        fn drop(&mut self) {
            if let Some(mut c) = self.child.take() {
                let _ = c.kill();
                let _ = c.wait();
            }
            for &pid in &self.extra_pids {
                if pid_is_alive(pid) {
                    let _ = Command::new("kill")
                        .args(["-KILL", &pid.to_string()])
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                }
            }
        }
    }

    fn pid_is_alive(pid: u32) -> bool {
        #[cfg(target_os = "linux")]
        {
            // Treat zombies (`State: Z`) as dead/exiting; live process has non-Z state.
            let status_path = format!("/proc/{pid}/status");
            let Ok(text) = fs::read_to_string(status_path) else {
                return false;
            };
            for line in text.lines() {
                if let Some(rest) = line.strip_prefix("State:") {
                    return !rest.trim_start().starts_with('Z');
                }
            }
            true
        }
        #[cfg(not(target_os = "linux"))]
        {
            Command::new("kill")
                .args(["-0", &pid.to_string()])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        }
    }

    fn send_signal(pid: u32, sig: &str) {
        let status = Command::new("kill")
            .args([sig, &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("invoke kill by exact PID");
        assert!(status.success(), "kill {sig} {pid} failed: {status}");
    }

    /// Written by a child: a file this process wrote can still be open for writing in another
    /// test's forked child when it is executed, which fails with `ETXTBSY`.
    fn write_executable(path: &Path, content: &str) {
        let status = Command::new("sh")
            .args(["-c", r#"printf %s "$1" > "$0" && chmod 755 "$0""#])
            .arg(path)
            .arg(content)
            .status()
            .expect("run sh");
        assert!(status.success(), "write {}", path.display());
    }

    /// Create self-contained Python mock daemons in `bin_dir` that mimic the CLI
    /// surface of `rvisor-infra-scheduler`, `rvisor-infra-api`, and `rvisor-bench`
    /// (`null-worker`), recording their exact PIDs into `pid_dir`.
    fn install_mock_real_stack_bins(bin_dir: &Path, pid_dir: &Path) {
        let pid_dir_str = pid_dir.to_str().expect("utf-8 pid dir");

        let sched_script = format!(
            r#"#!/usr/bin/env python3
import os, socket, sys, time
pid_dir = {pid_dir_str:?}
with open(os.path.join(pid_dir, "scheduler.pid"), "w") as f:
    f.write(str(os.getpid()))
addr_file = None
args = sys.argv[1:]
for idx, a in enumerate(args):
    if a == "--addr-file" and idx + 1 < len(args):
        addr_file = args[idx + 1]
sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.bind(("127.0.0.1", 0))
sock.listen(16)
host, port = sock.getsockname()
if addr_file:
    with open(addr_file, "w") as f:
        f.write(f"{{host}}:{{port}}\n")
print(f"listening={{host}}:{{port}}", flush=True)
while True:
    time.sleep(1)
"#
        );

        let api_script = format!(
            r#"#!/usr/bin/env python3
import http.server, os, sys
pid_dir = {pid_dir_str:?}
with open(os.path.join(pid_dir, "api.pid"), "w") as f:
    f.write(str(os.getpid()))
addr_file = None
args = sys.argv[1:]
for idx, a in enumerate(args):
    if a == "--addr-file" and idx + 1 < len(args):
        addr_file = args[idx + 1]
class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        body = b'{{"status":"ok"}}\n'
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def log_message(self, fmt, *a):
        pass
srv = http.server.HTTPServer(("127.0.0.1", 0), Handler)
host, port = srv.server_address
if addr_file:
    with open(addr_file, "w") as f:
        f.write(f"{{host}}:{{port}}\n")
print(f"listening={{host}}:{{port}}", flush=True)
srv.serve_forever()
"#
        );

        let bench_script = format!(
            r#"#!/usr/bin/env python3
import os, time
pid_dir = {pid_dir_str:?}
with open(os.path.join(pid_dir, "worker.pid"), "w") as f:
    f.write(str(os.getpid()))
while True:
    time.sleep(1)
"#
        );

        write_executable(&bin_dir.join("rvisor-infra-scheduler"), &sched_script);
        write_executable(&bin_dir.join("rvisor-infra-api"), &api_script);
        write_executable(&bin_dir.join("rvisor-bench"), &bench_script);
    }

    fn run_signal_cleanup_case(signal_flag: &str) {
        let tmp = TempDir::new(signal_flag.trim_start_matches('-'));
        let bin_dir = tmp.path().join("bin");
        let pid_dir = tmp.path().join("pids");
        let addr_file = tmp.path().join("stack.addr");
        fs::create_dir_all(&bin_dir).unwrap();
        fs::create_dir_all(&pid_dir).unwrap();
        install_mock_real_stack_bins(&bin_dir, &pid_dir);

        let child = Command::new(env!("CARGO_BIN_EXE_rvisor"))
            .args([
                "local",
                "up",
                "--mode",
                "real",
                "--worker",
                "null",
                "--bin-dir",
                bin_dir.to_str().unwrap(),
                "--addr-file",
                addr_file.to_str().unwrap(),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn rvisor local up --mode real");
        let mut guard = ProcessGuard::new(child);
        let rvisor_pid = guard.inner_mut().id();

        let stdout = guard.inner_mut().stdout.take().unwrap();
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        reader
            .read_line(&mut line)
            .expect("read RVISOR_API_URL banner");
        assert!(
            line.starts_with("RVISOR_API_URL=http://"),
            "unexpected ready line: {line:?}"
        );

        let bound_addr: SocketAddr = fs::read_to_string(&addr_file)
            .expect("read stack addr file")
            .trim()
            .parse()
            .expect("parse bound socket addr");

        // Wait briefly for all three mock children to write their pidfiles.
        let pid_deadline = Instant::now() + Duration::from_secs(5);
        let mut child_pids = Vec::new();
        for name in ["scheduler.pid", "api.pid", "worker.pid"] {
            let p = pid_dir.join(name);
            let pid = loop {
                if let Ok(raw) = fs::read_to_string(&p)
                    && let Ok(parsed) = raw.trim().parse::<u32>()
                {
                    break parsed;
                }
                assert!(
                    Instant::now() < pid_deadline,
                    "timed out waiting for {name} to be written"
                );
                thread::sleep(Duration::from_millis(10));
            };
            guard.track_pid(pid);
            child_pids.push((name, pid));
        }

        // Confirm all 3 children are alive before signaling.
        for &(name, pid) in &child_pids {
            assert!(
                pid_is_alive(pid),
                "expected child {name} (pid={pid}) alive before {signal_flag}"
            );
        }

        // Signal `rvisor local up` directly by PID.
        send_signal(rvisor_pid, signal_flag);

        // Wait for `rvisor local up` to exit cleanly while keeping it under `ProcessGuard`.
        let exit_deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            if let Some(st) = guard.inner_mut().try_wait().expect("try_wait rvisor") {
                guard.mark_reaped();
                break st;
            }
            assert!(
                Instant::now() < exit_deadline,
                "rvisor local up did not exit within 5s after {signal_flag}"
            );
            thread::sleep(Duration::from_millis(15));
        };
        assert!(
            status.success(),
            "rvisor local up should exit cleanly on {signal_flag}, got {status}"
        );

        // Every single child PID must now be dead and the API port must be closed.
        let reap_deadline = Instant::now() + Duration::from_secs(2);
        for &(name, pid) in &child_pids {
            while pid_is_alive(pid) && Instant::now() < reap_deadline {
                thread::sleep(Duration::from_millis(10));
            }
            assert!(
                !pid_is_alive(pid),
                "LEAKED CHILD: {name} (pid={pid}) still running after {signal_flag} to rvisor local up"
            );
        }
        assert!(
            TcpStream::connect_timeout(&bound_addr, Duration::from_millis(200)).is_err(),
            "API port {bound_addr} still accepting connections after {signal_flag}"
        );
    }

    #[test]
    fn sigterm_reaps_all_real_mode_children_and_closes_ports() {
        run_signal_cleanup_case("-TERM");
    }

    #[test]
    fn sigint_reaps_all_real_mode_children_and_closes_ports() {
        run_signal_cleanup_case("-INT");
    }

    #[cfg(target_os = "linux")]
    fn direct_linux_children(parent_pid: u32) -> Vec<u32> {
        let mut out = Vec::new();
        let Ok(entries) = fs::read_dir("/proc") else {
            return out;
        };
        for entry in entries.flatten() {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let Ok(pid) = name.parse::<u32>() else {
                continue;
            };
            let Ok(status) = fs::read_to_string(entry.path().join("status")) else {
                continue;
            };
            for line in status.lines() {
                if let Some(rest) = line.strip_prefix("PPid:")
                    && rest.trim().parse::<u32>().ok() == Some(parent_pid)
                {
                    out.push(pid);
                    break;
                }
            }
        }
        out
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn sigterm_reaps_real_control_plane_daemons_when_built() {
        // Locate sibling target directory containing real built workspace binaries.
        let rvisor_exe = PathBuf::from(env!("CARGO_BIN_EXE_rvisor"));
        let Some(bin_dir) = rvisor_exe.parent() else {
            return;
        };
        let required = ["rvisor-infra-scheduler", "rvisor-infra-api", "rvisor-bench"];
        if !required.iter().all(|name| bin_dir.join(name).is_file()) {
            // Skip when real control-plane binaries are not built alongside `cargo test -p rvisor`.
            return;
        }

        let tmp = TempDir::new("real-cp-sigterm");
        let addr_file = tmp.path().join("real.addr");
        let child = Command::new(&rvisor_exe)
            .args([
                "local",
                "up",
                "--mode",
                "real",
                "--worker",
                "null",
                "--workers",
                "2",
                "--log-dir",
                tmp.path().to_str().unwrap(),
                "--bin-dir",
                bin_dir.to_str().unwrap(),
                "--addr-file",
                addr_file.to_str().unwrap(),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn real rvisor local up");
        let mut guard = ProcessGuard::new(child);
        let rvisor_pid = guard.inner_mut().id();

        let stdout = guard.inner_mut().stdout.take().unwrap();
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        reader.read_line(&mut line).expect("read ready banner");
        assert!(
            line.starts_with("RVISOR_API_URL=http://"),
            "unexpected ready banner: {line:?}"
        );

        let bound_addr: SocketAddr = fs::read_to_string(&addr_file)
            .expect("read addr file")
            .trim()
            .parse()
            .expect("parse bound addr");

        let child_pids = direct_linux_children(rvisor_pid);
        for &pid in &child_pids {
            guard.track_pid(pid);
        }
        assert!(
            matches!(child_pids.len(), 4 | 5),
            "expected 4 or 5 direct children (scheduler, api, two null workers[, rvisor-infra-data]), found {child_pids:?}"
        );

        // A worker installs its handlers before it prints its join line; the supervisor's logs
        // are written by threads that can trail the children.
        let worker_log = |idx: usize, marker: &str, within: Duration| {
            let path = tmp
                .path()
                .join(format!("rvisor-bench-null-worker-{idx}.err"));
            let deadline = Instant::now() + within;
            loop {
                let log = fs::read_to_string(&path).unwrap_or_default();
                if log.contains(marker) {
                    return log;
                }
                assert!(
                    Instant::now() < deadline,
                    "worker {idx} has no {marker:?} within {within:?}: {log}"
                );
                thread::sleep(Duration::from_millis(10));
            }
        };
        for idx in 0..2 {
            worker_log(idx, " join lease_term=", Duration::from_secs(5));
        }

        send_signal(rvisor_pid, "-TERM");
        let exit_deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            if let Some(st) = guard.inner_mut().try_wait().expect("try_wait") {
                guard.mark_reaped();
                break st;
            }
            assert!(
                Instant::now() < exit_deadline,
                "real rvisor local up did not exit within 5s after SIGTERM"
            );
            thread::sleep(Duration::from_millis(15));
        };
        assert!(status.success(), "expected clean exit 0, got {status}");

        let reap_deadline = Instant::now() + Duration::from_secs(2);
        for &pid in &child_pids {
            while pid_is_alive(pid) && Instant::now() < reap_deadline {
                thread::sleep(Duration::from_millis(10));
            }
            assert!(
                !pid_is_alive(pid),
                "LEAKED real daemon pid={pid} after SIGTERM to rvisor local up"
            );
        }
        for idx in 0..2 {
            let log = worker_log(idx, " frames ", Duration::from_secs(2));
            for marker in [" exit path=sigterm ", " frames "] {
                assert_eq!(
                    log.lines().filter(|line| line.contains(marker)).count(),
                    1,
                    "worker {idx} missing or duplicate {marker:?}: {log}"
                );
            }
        }
        assert!(
            TcpStream::connect_timeout(&bound_addr, Duration::from_millis(200)).is_err(),
            "real API port {bound_addr} still listening after SIGTERM"
        );
    }
}
