#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::net::SocketAddr;
#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;
#[cfg(unix)]
use std::process::Child;
use std::process::{Command, ExitStatus, Stdio};
#[cfg(unix)]
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_svid::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS, LeafSvid, SvidId,
    SvidRole, TwoLoopAuthority,
};
#[cfg(unix)]
use rvisor_infra_svid::{
    MtlsTcpConnector, ParsedCert, PeerPolicy, RotatingSvidStore, SvidRoleKind, TrustBundleStore,
    build_mtls_client_config,
};

pub(crate) const TRUST_DOMAIN: &str = "rvisor.internal";
pub(crate) const REGION: &str = "us-west";

pub(crate) fn new_temp_dir(prefix: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("{prefix}-"))
        .tempdir()
        .expect("create temp dir")
}

#[cfg(unix)]
pub(crate) struct ChildGuard(pub(crate) Child);

#[cfg(unix)]
impl ChildGuard {
    pub(crate) fn id(&self) -> u32 {
        self.0.id()
    }

    pub(crate) fn wait_timeout(&mut self, timeout: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(status) = self.0.try_wait().expect("try_wait child") {
                return Some(status);
            }
            thread::sleep(Duration::from_millis(15));
        }
        None
    }
}

#[cfg(unix)]
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub(crate) fn worker_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_rvisor-worker"))
}

pub(crate) fn bootstrap_authority(now: i64) -> TwoLoopAuthority {
    TwoLoopAuthority::new(
        TRUST_DOMAIN,
        now - 60,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("bootstrap TwoLoopAuthority")
}

pub(crate) fn issue_leaf(auth: &TwoLoopAuthority, role: &SvidRole, now: i64) -> LeafSvid {
    let id = SvidId::from_role(TRUST_DOMAIN, role).expect("valid SvidId");
    auth.issue_leaf(&id, now - 60, DEFAULT_LEAF_TTL_SECS)
        .expect("issue leaf SVID")
}

#[cfg(unix)]
pub(crate) fn leaf_serial(leaf: &LeafSvid) -> Vec<u8> {
    ParsedCert::from_der(leaf.cert_chain_der[0].as_ref())
        .expect("parse leaf cert DER")
        .serial
}

#[cfg(unix)]
pub(crate) fn wait_for_addr_file(path: &Path, timeout: Duration) -> SocketAddr {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(contents) = fs::read_to_string(path) {
            let trimmed = contents.trim();
            if let Ok(addr) = trimmed.parse::<SocketAddr>() {
                return addr;
            }
        }
        thread::sleep(Duration::from_millis(15));
    }
    panic!(
        "timed out waiting for addr file {} to contain a SocketAddr",
        path.display()
    );
}

#[cfg(unix)]
pub(crate) fn send_signal(pid: u32, sig: &str) {
    let status = Command::new("kill")
        .arg(format!("-{sig}"))
        .arg(pid.to_string())
        .status()
        .expect("invoke kill");
    assert!(status.success(), "kill -{sig} {pid} failed: {status:?}");
}

#[cfg(unix)]
pub(crate) fn build_client_connector(
    leaf: &LeafSvid,
    bundle_store: &TrustBundleStore,
    expected_server_role: SvidRoleKind,
) -> MtlsTcpConnector {
    let resolver = Arc::new(RotatingSvidStore::new(leaf).expect("client resolver"));
    let policy = PeerPolicy::roles_in_region(
        TRUST_DOMAIN.to_owned(),
        REGION.to_owned(),
        [expected_server_role],
    );
    let cfg = build_mtls_client_config(resolver, bundle_store.clone(), policy)
        .expect("build client TLS config");
    MtlsTcpConnector::new(cfg)
        .with_connect_timeout(Duration::from_secs(3))
        .with_handshake_timeout(Duration::from_secs(3))
}

pub(crate) fn run_expect_failure(args: &[&str], timeout: Duration) -> (ExitStatus, String) {
    let mut child = Command::new(worker_bin())
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn rvisor-worker");

    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(st) = child.try_wait().expect("try_wait") {
            break st;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("rvisor-worker did not exit within {timeout:?} for negative args: {args:?}");
        }
        thread::sleep(Duration::from_millis(15));
    };

    let output = child.wait_with_output().expect("collect output");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        !status.success(),
        "expected non-zero exit for args={args:?}, got {status:?} stderr={stderr}"
    );
    (status, stderr)
}
