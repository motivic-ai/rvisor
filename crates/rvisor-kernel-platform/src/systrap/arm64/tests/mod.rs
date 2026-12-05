//! Unit, stub-pool, live-handover, and slot-reap tests for arm64 systrap.

use core::ffi::c_int;
use std::time::Duration;

use rvisor_kernel_abi::errno::Errno;

use super::platform::SeccompTrapPlatform;
use crate::sys;

mod clean_fp;
mod handover;
mod pool;
mod protect_batch_quiesce;
mod unit;

fn is_our_child(pid: i32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| {
            let rest = stat.rsplit_once(')')?.1.to_owned();
            rest.split_whitespace().nth(1)?.parse::<u32>().ok()
        })
        .is_some_and(|ppid| ppid == std::process::id())
}

// Read-only on purpose: a `wait4` here could reap another test's child if the pid was reused.
fn assert_pid_fully_reaped(pid: i32) {
    assert!(
        !is_our_child(pid),
        "stub pid {pid} still has our pid as ppid in /proc/{pid}/stat"
    );
}

struct TestChildGuard(Option<std::process::Child>);

impl Drop for TestChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn wait_for_pool_ready(plat: &SeccompTrapPlatform, target: usize, timeout: Duration) {
    let start = std::time::Instant::now();
    while plat.debug_pooled_stub_pids().len() < target {
        assert!(
            start.elapsed() < timeout,
            "timed out waiting for pool to reach {target} (got {})",
            plat.debug_pooled_stub_pids().len()
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn max_backoff_attempts(elapsed: Duration) -> u64 {
    const EXPECTED_INITIAL: Duration = Duration::from_millis(50);
    const EXPECTED_MAX: Duration = Duration::from_secs(2);
    let mut remaining = elapsed;
    let mut delay = EXPECTED_INITIAL;
    // +2 slack for an already-waking retry at measurement start plus timer jitter.
    let mut allowed = 2u64;
    while remaining >= delay {
        remaining -= delay;
        allowed += 1;
        delay = (delay * 2).min(EXPECTED_MAX);
    }
    allowed
}

fn wait_child_bounded(guard: &mut TestChildGuard, timeout: Duration) -> std::process::ExitStatus {
    let start = std::time::Instant::now();
    let child = guard.0.as_mut().expect("child present");
    loop {
        match child.try_wait().expect("try_wait") {
            Some(status) => {
                guard.0 = None;
                return status;
            }
            None => {
                assert!(
                    start.elapsed() < timeout,
                    "helper child timed out after {timeout:?}"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

/// `mov x8, #172; svc #0` (arm64 Linux `getpid`).
const ARM64_GETPID_INSNS: [u8; 8] = [0x88, 0x15, 0x80, 0xd2, 0x01, 0x00, 0x00, 0xd4];

fn run_in_subreaper_child(test_path: &str, env_key: &str, timeout: Duration, body: impl FnOnce()) {
    const PR_SET_CHILD_SUBREAPER: c_int = 36;
    unsafe extern "C" {
        fn prctl(option: c_int, arg2: usize, arg3: usize, arg4: usize, arg5: usize) -> c_int;
    }
    if std::env::var_os(env_key).is_none() {
        let exe = std::env::current_exe().expect("current_exe");
        let child = std::process::Command::new(exe)
            .env(env_key, "1")
            .args(["--exact", test_path, "--nocapture"])
            .spawn()
            .expect("spawn subreaper child");
        let mut guard = TestChildGuard(Some(child));
        let status = wait_child_bounded(&mut guard, timeout);
        assert!(
            status.success(),
            "subreaper child for {test_path} failed: {status}"
        );
        return;
    }
    // SAFETY: `prctl(PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0)` takes plain integer arguments.
    assert_eq!(
        unsafe { prctl(PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) },
        0,
        "PR_SET_CHILD_SUBREAPER failed"
    );
    body();
}

fn children_of_pid(parent: i32) -> Vec<i32> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<i32>().ok())
        .filter(|&pid| {
            std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|s| {
                    let rest = s.rsplit_once(')')?.1.to_owned();
                    rest.split_whitespace().nth(1)?.parse::<i32>().ok()
                })
                == Some(parent)
        })
        .collect()
}

fn zombie_children_of_self() -> Vec<i32> {
    let my_pid = sys::getpid();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut zombies = Vec::new();
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<i32>().ok())
        else {
            continue;
        };
        let Ok(st) = std::fs::read_to_string(format!("/proc/{pid}/status")) else {
            continue;
        };
        let mut ppid = None;
        let mut is_zombie = false;
        for line in st.lines() {
            if let Some(v) = line.strip_prefix("PPid:") {
                ppid = v.trim().parse::<i32>().ok();
            } else if let Some(v) = line.strip_prefix("State:") {
                is_zombie = v.trim().starts_with('Z');
            }
        }
        if ppid == Some(my_pid) && is_zombie {
            zombies.push(pid);
        }
    }
    zombies
}

fn waitpid_any_nowait_all() -> (c_int, i32) {
    unsafe extern "C" {
        fn waitpid(pid: c_int, status: *mut c_int, options: c_int) -> c_int;
    }
    let mut status: c_int = 0;
    // SAFETY: `waitpid(-1, &mut status, WNOHANG | __WALL)` polls any exited child without blocking.
    let rc = unsafe { waitpid(-1, &raw mut status, 1 | sys::__WALL as c_int) };
    let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
    (rc, err)
}

fn wait_proc_gone(pid: i32, timeout: Duration) {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let st = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
        if st.is_empty() {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "process {pid} still present after {timeout:?}:\n{st}"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn assert_no_zombies_or_orphans_while_alive(plat: &SeccompTrapPlatform, timeout: Duration) {
    let deadline = std::time::Instant::now() + timeout;
    while plat.dying.len() > 0 {
        drop(plat.dying.sweep(None));
        if plat.dying.len() == 0 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "dying stubs did not finish reaping within {timeout:?}: {} remaining",
            plat.dying.len()
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    let zombies = zombie_children_of_self();
    assert!(
        zombies.is_empty(),
        "zombie children remained while platform is alive: {zombies:?}"
    );
    let (rc, err) = waitpid_any_nowait_all();
    assert!(
        rc == 0 || (rc == -1 && err == Errno::ECHILD.raw()),
        "unexpected exited/reparented child while platform is alive: waitpid(-1)={rc}, errno={err}"
    );
}

fn assert_echild_after_drop() {
    let (rc, err) = waitpid_any_nowait_all();
    assert!(
        rc == -1 && err == Errno::ECHILD.raw(),
        "leaked child/slot/orphan after platform drop: waitpid(-1)={rc}, errno={err}"
    );
}
