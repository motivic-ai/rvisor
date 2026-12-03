#![cfg(target_os = "linux")]

use std::fs::{self, File};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

struct Reaped(Child);

impl Drop for Reaped {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        // Absolute, links unresolved, before anything exists: the child runs in another directory.
        let root = std::path::absolute(std::env::temp_dir()).expect("an absolute temporary root");
        loop {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = root.join(format!("gpuio-commit-selftest-{}-{n}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => panic!("create {}: {e}", path.display()),
            }
        }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn commit_bench_self_test_passes() {
    // The example's socket goes here too, so a child killed at the deadline leaves nothing.
    let dir = TempDir::new();
    // A file, not a pipe: the wait below must not depend on every holder of stdout exiting.
    let out_path = dir.0.join("stdout");
    let out_file = File::create(&out_path).expect("create the output file");
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let child = Command::new(cargo)
        .args(["run", "--quiet", "-p", "rvisor-warden-gpuio"])
        .args(["--example", "commit_bench", "--", "--self-test", "--dir"])
        .arg(&dir.0)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .stdin(Stdio::null())
        .stdout(Stdio::from(out_file))
        .spawn()
        .expect("spawn cargo run commit_bench");
    let mut child = Reaped(child);
    let deadline = Instant::now() + Duration::from_secs(300);
    let status = loop {
        if let Some(status) = child.0.try_wait().expect("wait for commit_bench") {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "commit_bench --self-test timed out"
        );
        thread::sleep(Duration::from_millis(100));
    };
    let out = fs::read_to_string(&out_path).expect("read commit_bench output");
    assert!(
        status.success() && out.lines().any(|line| line == "self-test: PASS"),
        "commit_bench --self-test: {status}\n{out}"
    );
}
