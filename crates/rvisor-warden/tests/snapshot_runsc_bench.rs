#![forbid(unsafe_code)]
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

//! Unit tests for `snapshot_runsc_bench` session lifecycle helpers.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, Instant};

#[path = "support/snapshot_runsc_bench.rs"]
#[allow(dead_code)]
mod bench;

use bench::{TempDirGuard, UnshareRunscSession, probe_unshare_urm};

const FAKE_RUNSC_SH: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> "$(dirname "$0")/calls.log"
case "$*" in *hang*) exec sleep 60 ;; esac
"#;

#[test]
fn runsc_session_bounds_wedged_command_and_dead_shell_cleanup() {
    if let Err(reason) = probe_unshare_urm() {
        eprintln!("skipping: {reason}");
        return;
    }
    let dir = TempDirGuard::new("rvisor-runsc-session-drop");
    let fake = dir.path().join("fake-runsc");
    fs::write(&fake, FAKE_RUNSC_SH).expect("write fake runsc");
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).expect("chmod fake runsc");
    let root = dir.path().join("root");
    fs::create_dir_all(&root).expect("mkdir root");

    let mut session = UnshareRunscSession::spawn(&fake, &root, dir.path()).expect("spawn session");
    let t0 = Instant::now();
    let (rc, _, _) = session
        .runsc_capture(&["hang"], Duration::from_secs(1))
        .expect("reply after shell-side timeout");
    assert_eq!(rc, 124, "timeout(1) exit code");
    assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());

    session.track_container("cid-orphan");
    session.child.kill().expect("kill session shell");
    session.child.wait().expect("reap session shell");
    assert!(
        session
            .runsc_capture(&["state", "cid-orphan"], Duration::from_secs(1))
            .is_err()
    );
    assert!(session.poisoned);

    let t1 = Instant::now();
    drop(session);
    assert!(t1.elapsed() < Duration::from_secs(10), "{:?}", t1.elapsed());
    let calls = fs::read_to_string(dir.path().join("calls.log")).expect("read calls.log");
    assert!(
        calls
            .lines()
            .any(|l| l.ends_with("delete -force cid-orphan")),
        "fresh fallback delete missing: {calls:?}"
    );
}
