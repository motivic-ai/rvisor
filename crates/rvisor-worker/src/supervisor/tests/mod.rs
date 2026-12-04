mod control_stop;
mod launch_and_monitor;
mod reattach;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_protocol::{Attempt, JobId, JobLimits, JobRuntime, PlacementEpoch};

use crate::journal::ActiveSandboxRecord;

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard(Option<Child>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn sample_active(dir: &Path, seq: u64) -> ActiveSandboxRecord {
    ActiveSandboxRecord {
        job_id: JobId::new(1, seq),
        request_id: [0x5A; 16],
        attempt: Attempt(2),
        epoch: PlacementEpoch(3),
        worker_id: 7,
        limits: JobLimits {
            cpu_millis: 500,
            memory_mib: 128,
        },
        deadline_unix_ms: 4_000_000_000_000,
        control_socket_path: dir.join(format!("s-1-{seq:x}-3.sock")),
        exit_journal_path: dir.join(format!("s-1-{seq:x}-3.exit")),
        runtime: JobRuntime::Rvisor,
        is_image_build: false,
        process_pid: 0,
        process_start_ticks: 0,
    }
}

#[cfg(target_os = "linux")]
#[test]
fn silent_peer_helper_for_2551() {
    use std::os::unix::net::UnixListener;
    use std::thread;
    use std::time::Duration;

    let Ok(sock_path) = std::env::var("RVISOR_TEST_2551_SILENT_SOCK") else {
        return;
    };
    let _ = fs::remove_file(&sock_path);
    let listener = UnixListener::bind(&sock_path).expect("bind silent test socket");
    let _accepted = listener.accept();
    thread::sleep(Duration::from_secs(30));
}
