#![cfg(target_os = "linux")]

use std::io::Read;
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
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let child = Command::new(cargo)
        .args(["run", "--quiet", "-p", "rvisor-warden-gpuio"])
        .args(["--example", "commit_bench", "--", "--self-test"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn cargo run commit_bench");
    thread::scope(move |scope| {
        let mut child = Reaped(child);
        let mut stdout = child.0.stdout.take().expect("piped stdout");
        let reader = scope.spawn(move || {
            let mut out = String::new();
            stdout
                .read_to_string(&mut out)
                .expect("read commit_bench output");
            out
        });
        let deadline = Instant::now() + Duration::from_secs(300);
        loop {
            if let Some(status) = child.0.try_wait().expect("wait for commit_bench") {
                let out = reader.join().expect("stdout reader");
                assert!(
                    status.success() && out.lines().any(|line| line == "self-test: PASS"),
                    "commit_bench --self-test: {status}\n{out}"
                );
                break;
            }
            assert!(
                Instant::now() < deadline,
                "commit_bench --self-test timed out"
            );
            thread::sleep(Duration::from_millis(100));
        }
    });
}
