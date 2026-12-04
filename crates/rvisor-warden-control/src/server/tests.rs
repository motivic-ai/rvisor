use std::fs;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use super::{WardenControlConfig, WardenControlServer};

static NEXT_TMP_ID: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let id = NEXT_TMP_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("{prefix}-{}-{id}", std::process::id()));
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn accepted_sndbuf(send_buffer_size: Option<usize>) -> usize {
    let tmp = TempDir::new("rvisor-wc-sndbuf");
    let sock_path = tmp.0.join("warden.sock");
    let cfg = WardenControlConfig {
        send_buffer_size,
        ..WardenControlConfig::default()
    };
    let server = WardenControlServer::bind_with_config(&sock_path, cfg).unwrap();
    let _client = UnixStream::connect(&sock_path).unwrap();

    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let state = server
            .shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = state.clients.values().next() {
            return rustix::net::sockopt::socket_send_buffer_size(&entry.conn.stream)
                .expect("read accepted socket SO_SNDBUF");
        }
        drop(state);
        assert!(Instant::now() < deadline, "client was never accepted");
        thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn send_buffer_size_configures_accepted_socket_sndbuf() {
    let small_req = 16 * 1024;
    let large_req = 64 * 1024;

    let small_eff = accepted_sndbuf(Some(small_req));
    let large_eff = accepted_sndbuf(Some(large_req));
    let default_eff = accepted_sndbuf(None);

    let (probe_a, _probe_b) = UnixStream::pair().unwrap();
    let host_default = rustix::net::sockopt::socket_send_buffer_size(&probe_a)
        .expect("read default socket SO_SNDBUF");

    // Linux doubles the requested SO_SNDBUF for kernel bookkeeping overhead.
    assert!(
        small_eff >= small_req && small_eff <= small_req * 2 + 4096,
        "small effective SO_SNDBUF {small_eff} out of expected range for request {small_req}"
    );
    assert!(
        large_eff > small_eff,
        "expected larger request ({large_req} -> {large_eff}) to exceed smaller ({small_req} -> {small_eff})"
    );
    assert_eq!(
        default_eff, host_default,
        "send_buffer_size: None should preserve the host default SO_SNDBUF"
    );
}
