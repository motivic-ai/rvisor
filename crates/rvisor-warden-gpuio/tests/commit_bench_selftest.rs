#![cfg(target_os = "linux")]

use std::fs::{self, File};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

struct Reaped(Child);

impl Drop for Reaped {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn commit_bench_self_test_passes() {
    // Absolute, links unresolved, before anything exists: the child runs in another directory.
    // The example's socket goes here too, so a child killed at the deadline leaves nothing.
    let dir = tempfile::tempdir_in(
        std::path::absolute(std::env::temp_dir()).expect("an absolute temporary root"),
    )
    .expect("create temporary directory");
    // A file, not a pipe: the wait below must not depend on every holder of stdout exiting.
    let out_path = dir.path().join("stdout");
    let out_file = File::create(&out_path).expect("create the output file");
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let child = Command::new(cargo)
        .args(["run", "--quiet", "-p", "rvisor-warden-gpuio"])
        .args(["--example", "commit_bench", "--", "--self-test", "--dir"])
        .arg(dir.path())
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
