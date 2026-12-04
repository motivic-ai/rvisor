use std::fs;
use std::os::unix::fs::PermissionsExt;

use rvisor_ring::PeerCred;

use super::validate_peer_cred_same_uid;
use crate::daemon::{WorkerDataConfig, WorkerDataDaemon};

#[test]
fn default_peer_cred_validator_enforces_same_uid() {
    let euid = rustix::process::geteuid().as_raw();
    let matching = PeerCred {
        pid: 1234,
        uid: euid,
        gid: 0,
    };
    assert!(validate_peer_cred_same_uid(matching, euid).is_ok());

    let mismatched = PeerCred {
        pid: 1234,
        uid: euid.wrapping_add(1),
        gid: 0,
    };
    let err = validate_peer_cred_same_uid(mismatched, euid)
        .expect_err("mismatched UID must be rejected by default SO_PEERCRED validator");
    assert!(err.contains("does not match daemon euid"));
}

#[test]
fn start_unix_sets_socket_permissions_to_0600() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let sock_path = dir.path().join("worker-data.sock");
    let daemon = WorkerDataDaemon::new(WorkerDataConfig::default()).expect("daemon");
    let handle = daemon.start_unix(&sock_path).expect("start_unix");

    let mode = fs::metadata(&sock_path)
        .expect("stat bound unix socket")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(
        mode, 0o600,
        "bound Unix socket must have 0600 permissions, got {mode:#o}"
    );

    handle.shutdown();
}
