#![cfg(target_os = "linux")]

//! Keeps the native NVIDIA confirmation probe runnable from a clean checkout: builds the
//! `native_gpu_probe` example and runs its `--self-test`, which needs no NVIDIA device.

use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Reaped(Child);

impl Drop for Reaped {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn native_gpu_probe_self_test_passes() {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let mut cmd = Command::new(cargo);
    cmd.args(["run", "--quiet", "-p", "rvisor-warden-gpuio"])
        .args(["--example", "native_gpu_probe", "--", "--self-test"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped());
    let mut child = Reaped(cmd.spawn().expect("spawn cargo run native_gpu_probe"));
    let mut stdout = child.0.stdout.take().expect("piped stdout");
    let reader = std::thread::spawn(move || {
        let mut out = String::new();
        let _ = stdout.read_to_string(&mut out);
        out
    });
    let deadline = Instant::now() + Duration::from_secs(300);
    let status = loop {
        if let Some(status) = child.0.try_wait().expect("wait for native_gpu_probe") {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "native_gpu_probe --self-test timed out"
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    let out = reader.join().expect("stdout reader");
    assert!(
        status.success() && out.contains("self-test: PASS"),
        "native_gpu_probe --self-test: {status}\n{out}"
    );
}

#[test]
fn native_gpu_probe_script_parses() {
    for name in [
        "native_gpu_probe.sh",
        "native_gpu_residue.sh",
        "native_gpu_scrub.sh",
    ] {
        let script = format!(
            "{}/../rvisor-warden-gpu/tools/{name}",
            env!("CARGO_MANIFEST_DIR")
        );
        let status = Command::new("bash")
            .args(["-n", &script])
            .status()
            .expect("spawn bash -n");
        assert!(status.success(), "bash -n {script}: {status}");
    }
}
