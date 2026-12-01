#![forbid(unsafe_code)]

use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_bench::chatter::{ChatterBody, crc32_ieee, generate_body};

const BIN: &str = env!("CARGO_BIN_EXE_rvisor-bench");

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("{prefix}-{}-{id}", std::process::id()));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn as_mut(&mut self) -> &mut Child {
        self.0.as_mut().expect("child still owned")
    }

    fn wait_with_output(mut self) -> std::io::Result<std::process::Output> {
        self.0.take().expect("child still owned").wait_with_output()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn assert_valid_stderr_summary(stderr: &str) {
    let lines: Vec<&str> = stderr.lines().collect();
    assert_eq!(lines.len(), 1, "expected 1 JSON line on stderr: {stderr:?}");
    let line = lines[0];
    assert!(
        line.starts_with('{') && line.ends_with('}'),
        "not JSON: {line}"
    );
    for key in [
        "\"lines\":",
        "\"bytes\":",
        "\"seconds\":",
        "\"late_writes\":",
        "\"total_lateness_ms\":",
        "\"max_lateness_ms\":",
    ] {
        assert!(line.contains(key), "missing {key} in {line}");
    }
    assert!(
        !stderr.contains("panicked") && !stderr.contains("stack backtrace"),
        "unexpected panic/backtrace in stderr: {stderr}"
    );
}

#[test]
fn chatter_binary_short_bytes_budget_and_python_checker() {
    let output = Command::new(BIN)
        .args([
            "chatter",
            "--bytes-per-sec",
            "20000000",
            "--bytes",
            "65536",
            "--body",
            "mixed",
            "--seed",
            "17",
        ])
        .output()
        .expect("run rvisor-bench chatter");

    assert!(
        output.status.success(),
        "chatter failed: status={} stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );

    let stderr = String::from_utf8(output.stderr).expect("utf-8 stderr");
    assert_valid_stderr_summary(&stderr);

    let stdout = &output.stdout;
    assert!(stdout.len() >= 65_536);
    assert!(stdout.ends_with(b"\n"));

    let mut running_offset: u64 = 0;
    let mut prev_mono: u128 = 0;
    let mut expected_seq: u64 = 0;
    for raw_line in stdout.split_inclusive(|&b| b == b'\n') {
        assert!(raw_line.ends_with(b"\n"));
        let text = std::str::from_utf8(&raw_line[..raw_line.len() - 1]).expect("ascii line");
        let (payload, crc_hex) = text.rsplit_once(' ').expect("trailing crc");
        assert_eq!(crc_hex.len(), 8);
        assert!(
            crc_hex
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        );
        assert_eq!(crc_hex, format!("{:08x}", crc32_ieee(payload.as_bytes())));
        let mut parts = payload.splitn(5, ' ');
        let seq: u64 = parts.next().unwrap().parse().unwrap();
        let off: u64 = parts.next().unwrap().parse().unwrap();
        let mono_ns: u128 = parts.next().unwrap().parse().unwrap();
        let unix_ms: u128 = parts.next().unwrap().parse().unwrap();
        let body = parts.next().unwrap();

        assert_eq!(seq, expected_seq);
        assert_eq!(off, running_offset);
        assert!(mono_ns >= prev_mono);
        assert!(unix_ms > 0);
        assert_eq!(body, generate_body(17, seq, ChatterBody::Mixed));
        assert!(body.bytes().all(|b| (0x20..=0x7E).contains(&b)));

        prev_mono = mono_ns;
        running_offset += raw_line.len() as u64;
        expected_seq += 1;
    }
    assert_eq!(running_offset as usize, stdout.len());
    assert!(
        stderr.contains(&format!(
            "\"lines\":{expected_seq},\"bytes\":{running_offset},"
        )),
        "stderr counts mismatch: expected lines={expected_seq} bytes={running_offset}, got {stderr}"
    );

    // Cross-language check: feed the captured Rust output into chatter_check.py.
    let tmp = TempDir::new("rvisor-chatter-xlang");
    let captured = tmp.path().join("stream.log");
    fs::write(&captured, stdout).expect("write captured stream");
    let checker_script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("dashboard_load")
        .join("chatter_check.py");
    let py = Command::new("python3")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .arg(&checker_script)
        .arg(&captured)
        .output()
        .expect("run python3 chatter_check.py");
    assert!(
        py.status.success(),
        "chatter_check.py failed: status={} stdout={} stderr={}",
        py.status,
        String::from_utf8_lossy(&py.stdout),
        String::from_utf8_lossy(&py.stderr),
    );
    let py_out = String::from_utf8(py.stdout).expect("utf-8 py stdout");
    assert!(py_out.contains("\"ok\":true"), "py_out={py_out}");
    assert!(
        py_out.contains(&format!(
            "\"bytes\":{running_offset},\"lines\":{expected_seq},"
        )),
        "py_out={py_out}"
    );
}

#[test]
fn chatter_binary_closed_pipe_exits_cleanly() {
    let mut guard = ChildGuard::new(
        Command::new(BIN)
            .args([
                "chatter",
                "--bytes-per-sec",
                "50000000",
                "--bytes",
                "10485760",
                "--seed",
                "9",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn chatter"),
    );

    let mut stdout = guard.as_mut().stdout.take().expect("stdout pipe");
    let mut buf = [0u8; 256];
    let n = stdout.read(&mut buf).expect("read initial chunk");
    assert!(n > 0);
    drop(stdout);

    let output = guard.wait_with_output().expect("wait chatter");
    let stderr = String::from_utf8(output.stderr).expect("utf-8 stderr");
    assert!(
        output.status.success(),
        "expected clean exit on closed pipe: status={} stderr={stderr}",
        output.status
    );
    assert_valid_stderr_summary(&stderr);
}

#[cfg(unix)]
#[test]
fn chatter_binary_sigterm_exits_cleanly() {
    use rustix::process::{Pid, Signal, kill_process};

    let mut guard = ChildGuard::new(
        Command::new(BIN)
            .args(["chatter", "--bytes-per-sec", "10000", "--seed", "3"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn chatter"),
    );

    let stdout = guard.as_mut().stdout.take().expect("stdout pipe");
    let mut reader = BufReader::new(stdout);
    let mut first_line = String::new();
    let n = reader.read_line(&mut first_line).expect("read first line");
    assert!(n > 0 && first_line.starts_with("0 0 "));

    kill_process(Pid::from_child(guard.as_mut()), Signal::TERM).expect("send SIGTERM");

    // Drain remaining stdout so the child never blocks on a full pipe before exiting.
    let mut rest = Vec::new();
    let _ = reader.read_to_end(&mut rest);

    let output = guard.wait_with_output().expect("wait chatter");
    let stderr = String::from_utf8(output.stderr).expect("utf-8 stderr");
    assert!(
        output.status.success(),
        "expected clean exit on SIGTERM: status={} stderr={stderr}",
        output.status
    );
    assert_valid_stderr_summary(&stderr);
}

#[test]
fn chatter_binary_rejects_huge_seconds_with_usage_exit() {
    let output = Command::new(BIN)
        .args(["chatter", "--bytes-per-sec", "1000", "--seconds", "1e20"])
        .output()
        .expect("run rvisor-bench chatter with huge --seconds");
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8(output.stderr).expect("utf-8 stderr");
    assert!(
        !stderr.contains("panicked"),
        "expected usage error, not panic: {stderr}"
    );
}
