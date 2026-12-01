#![cfg(target_os = "linux")]
#![forbid(unsafe_code)]

//! Keeps the native NVIDIA ioctl trace runnable from a clean checkout: runs
//! `tools/native_gpu_trace.sh --self-test`, which records a stand-in program on
//! `/dev/null`-like nodes with the real recorder and audits the trace, without a GPU.

use std::io::Read;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const SCRIPT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tools/native_gpu_trace.sh");

/// The script in its own process group; dropping it kills the group, so the script's
/// cargo, strace and timeout children go with it.
struct Reaped(Child);

impl Drop for Reaped {
    fn drop(&mut self) {
        let group = format!("-{}", self.0.id());
        let _ = Command::new("kill")
            .args(["-s", "KILL", "--", &group])
            .status();
        let _ = self.0.wait();
    }
}

#[test]
fn native_gpu_trace_self_test_passes() {
    if Command::new("cc").arg("--version").output().is_err() {
        eprintln!("native_gpu_trace_self_test_passes: no C compiler (cc), not run");
        return;
    }
    let mut cmd = Command::new("bash");
    cmd.args([SCRIPT, "--self-test"])
        .env("TRACE_BUDGET_S", "600")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .process_group(0);
    let mut child = Reaped(cmd.spawn().expect("spawn native_gpu_trace.sh"));
    let mut stdout = child.0.stdout.take().expect("piped stdout");
    let reader = std::thread::spawn(move || {
        let mut out = String::new();
        let _ = stdout.read_to_string(&mut out);
        out
    });
    let deadline = Instant::now() + Duration::from_secs(900);
    let status = loop {
        if let Some(status) = child.0.try_wait().expect("wait for native_gpu_trace.sh") {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "native_gpu_trace.sh --self-test timed out"
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    let out = reader.join().expect("stdout reader");
    assert!(
        status.success() && out.contains("native_gpu_trace.sh --self-test: PASS"),
        "native_gpu_trace.sh --self-test: {status}\n{out}"
    );
}

#[test]
fn native_gpu_trace_script_parses() {
    let status = Command::new("bash")
        .args(["-n", SCRIPT])
        .status()
        .expect("spawn bash -n");
    assert!(status.success(), "bash -n {SCRIPT}: {status}");
}

#[test]
fn extract_gvisor_nvproxy_self_test_passes() {
    let script = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tools/native_gpu_trace/extract_gvisor_nvproxy.py"
    );
    let out = Command::new("python3")
        .args([script, "--self-test"])
        .output()
        .expect("spawn extract_gvisor_nvproxy.py --self-test");
    assert!(
        out.status.success(),
        "extract_gvisor_nvproxy.py --self-test failed: {}\nstdout: {}\nstderr: {}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}
