#![forbid(unsafe_code)]
#![cfg(all(target_os = "linux", target_arch = "aarch64"))]

//! Live arm64 vDSO tests: a static musl guest under `RunningSandbox` reads
//! `CLOCK_MONOTONIC` through `AT_SYSINFO_EHDR` without trapping, and its clock stays
//! monotonic (and excludes the time it spent dead) across snapshot, restore and clone.

#[path = "support/guest.rs"]
mod guest;

use std::sync::Arc;
use std::thread;
use std::time::Duration;

use guest::{ConsoleGuard, TempDir, boot, field, vdso_clock_elf};
use rvisor_blob::{BlobStore, LocalDirStore};
use rvisor_kernel_sys::{RunLoopStats, TaskExit};
use rvisor_protocol::{HostArch, JobId};
use rvisor_warden::runtime::RunningSandbox;
use rvisor_warden_snapshot::{CaptureOptions, RestoreOptions};

const WAIT: Duration = Duration::from_secs(30);

fn run_to_exit(guard: &ConsoleGuard, elf: &[u8], args: &[&str]) -> (String, RunLoopStats) {
    guard.console.clear();
    let mut sb = RunningSandbox::launch_native(boot(elf, args)).expect("launch");
    let comp = sb.recv_completion_timeout(WAIT).expect("guest exits");
    let out = guard.console.text();
    assert_eq!(
        comp.result,
        Ok(TaskExit::GroupExited(0)),
        "{args:?}: {out:?}"
    );
    assert_eq!(comp.live_frames_after_teardown, 0, "{args:?} leaked frames");
    (out, comp.stats.expect("run loop stats"))
}

#[test]
fn vdso_static_musl_10k_clock_gettime_calls_make_zero_syscall_exits() {
    let guard = ConsoleGuard::install();
    let elf = vdso_clock_elf();

    let (_, base) = run_to_exit(&guard, &elf, &["libc", "1"]);
    let (out, many) = run_to_exit(&guard, &elf, &["libc", "10001"]);
    assert!(out.starts_with("ok calls=10001 "), "{out:?}");
    assert_eq!(field(&out, "vdso"), 1, "AT_SYSINFO_EHDR missing: {out:?}");
    assert_eq!(
        many.syscalls, base.syscalls,
        "10,000 extra musl clock_gettime calls must add 0 syscall exits"
    );

    // Control: the same 10,000 calls as raw syscalls are all counted.
    let (_, sys_base) = run_to_exit(&guard, &elf, &["syscall", "1"]);
    let (out, sys_many) = run_to_exit(&guard, &elf, &["syscall", "10001"]);
    assert!(out.starts_with("ok calls=10001 "), "{out:?}");
    assert_eq!(sys_many.syscalls - sys_base.syscalls, 10_000);
}

fn wait_ready(guard: &ConsoleGuard, sb: &mut RunningSandbox) {
    if !guard.console.wait_for("ready\n", WAIT) {
        let comp = sb.recv_completion_timeout(Duration::from_millis(500));
        panic!("no ready: {:?} {comp:?}", guard.console.text());
    }
}

/// Far above the 10 ms a vDSO clock may run ahead of or behind the syscall clock
/// before tracking falls back, far below the 1.5 s the snapshot spends dead.
const MAX_SKEW_NS: u64 = 100_000_000;

/// Wait for a `watch` guest to finish and return its result line, asserting it stayed
/// on the vDSO fast path (`reads` far above the syscall count) and that its vDSO clock
/// is its syscall clock.
fn finish_watch(guard: &ConsoleGuard, mut sb: RunningSandbox) -> String {
    let comp = sb.recv_completion_timeout(WAIT).expect("guest exits");
    let out = guard.console.text();
    assert_eq!(comp.result, Ok(TaskExit::GroupExited(0)), "{out:?}");
    assert_eq!(comp.live_frames_after_teardown, 0);
    let line = out
        .lines()
        .find(|l| l.starts_with("ok "))
        .unwrap_or_else(|| panic!("no result line: {out:?}"));
    let syscalls = comp.stats.expect("stats").syscalls;
    assert!(
        field(line, "reads") > 100 * syscalls.max(1),
        "guest is trapping clock reads: {line} with {syscalls} syscalls"
    );
    let (before, fast, after) = (
        field(line, "sys_before"),
        field(line, "fast"),
        field(line, "sys_after"),
    );
    assert!(
        before <= fast + MAX_SKEW_NS && fast <= after + MAX_SKEW_NS,
        "vDSO clock {fast} is not the syscall clock {before}..{after}"
    );
    line.to_owned()
}

#[test]
fn vdso_clock_stays_monotonic_across_snapshot_restore_and_clone() {
    let guard = ConsoleGuard::install();
    let elf = vdso_clock_elf();
    let dir = TempDir::new("rvisor-vdso-snap");
    let store: Arc<dyn BlobStore> =
        Arc::new(LocalDirStore::open(dir.0.join("blobs")).expect("blob store"));

    guard.console.clear();
    // The guest reads its clock until it has advanced 1 s (guest time).
    let mut orig = RunningSandbox::launch_native(boot(&elf, &["watch", "1000"])).expect("launch");
    wait_ready(&guard, &mut orig);
    thread::sleep(Duration::from_millis(200));
    let snap = orig
        .snapshot_live(
            &store,
            CaptureOptions::durable_full(JobId::new(7, 1), HostArch::Arm64),
        )
        .expect("snapshot");

    // The source keeps running on the fast path after the snapshot.
    let src = finish_watch(&guard, orig);
    let src_gap = field(&src, "max_gap_ns");
    eprintln!("source: max gap {src_gap} ns");
    assert!(src_gap < 1_000_000_000, "source gap {src_gap} ns");
    let src_epoch = field(&src, "clone_gen");

    // Dead for 1.5 s: guest CLOCK_MONOTONIC must neither go backward (the guest
    // exits 3 if it does) nor include the time it was not running.
    thread::sleep(Duration::from_millis(1500));
    for (opts_name, opts) in [
        ("resume", RestoreOptions::resume(1)),
        (
            "clone",
            RestoreOptions::clone_sandbox(1, JobId::new(7, 2), None),
        ),
    ] {
        guard.console.clear();
        let (restored, info) =
            RunningSandbox::restore_native(&store, &snap.manifest_id, opts).expect("restore");
        let line = finish_watch(&guard, restored);
        let gap = field(&line, "max_gap_ns");
        eprintln!("{opts_name}: max gap {gap} ns");
        assert!(
            gap < 1_000_000_000,
            "restored clock jumped {gap} ns: the vDSO is not following the rebased clock"
        );
        let epoch = field(&line, "clone_gen");
        assert_eq!(epoch, info.sandbox_epoch, "{opts_name}");
        if opts_name == "clone" {
            assert!(epoch > src_epoch, "clone kept epoch {epoch}");
        } else {
            assert_eq!(epoch, src_epoch, "resume changed the epoch");
        }
    }
}

/// Wait for a `nap` guest to finish, assert its 100 ms `ppoll` and `epoll_pwait` took
/// 100 ms on its clock, and return how long its `nanosleep` took.
fn finish_nap(guard: &ConsoleGuard, mut sb: RunningSandbox) -> u64 {
    let comp = sb.recv_completion_timeout(WAIT).expect("guest exits");
    let out = guard.console.text();
    assert_eq!(comp.result, Ok(TaskExit::GroupExited(0)), "{out:?}");
    let line = out
        .lines()
        .find(|l| l.starts_with("ok "))
        .unwrap_or_else(|| panic!("no result line: {out:?}"));
    for wait in ["poll_ns", "epoll_ns"] {
        let ns = field(line, wait);
        assert!(
            (100_000_000..1_100_000_000).contains(&ns),
            "{wait}={ns} for a 100 ms wait: {line}"
        );
    }
    field(line, "slept_ns")
}

#[test]
fn relative_sleep_after_restore_and_clone_excludes_the_time_spent_dead() {
    let guard = ConsoleGuard::install();
    let elf = vdso_clock_elf();
    let dir = TempDir::new("rvisor-vdso-nap");
    let store: Arc<dyn BlobStore> =
        Arc::new(LocalDirStore::open(dir.0.join("blobs")).expect("blob store"));
    let in_bounds = |ns: u64| (100_000_000..1_100_000_000).contains(&ns);

    guard.console.clear();
    // The guest spins for 1 s of guest time, then calls nanosleep(100 ms).
    let mut orig = RunningSandbox::launch_native(boot(&elf, &["nap", "100"])).expect("launch");
    wait_ready(&guard, &mut orig);
    thread::sleep(Duration::from_millis(200));
    let snap = orig
        .snapshot_live(
            &store,
            CaptureOptions::durable_full(JobId::new(9, 1), HostArch::Arm64),
        )
        .expect("snapshot (refused if it landed after the guest opened its epoll fd)");
    let slept = finish_nap(&guard, orig);
    eprintln!("source: nanosleep(100 ms) took {slept} ns");
    assert!(in_bounds(slept), "source slept {slept} ns");

    thread::sleep(Duration::from_millis(1500));
    for (opts_name, opts) in [
        ("resume", RestoreOptions::resume(1)),
        (
            "clone",
            RestoreOptions::clone_sandbox(1, JobId::new(9, 2), None),
        ),
    ] {
        guard.console.clear();
        let (restored, _) =
            RunningSandbox::restore_native(&store, &snap.manifest_id, opts).expect("restore");
        let slept = finish_nap(&guard, restored);
        eprintln!("{opts_name}: nanosleep(100 ms) took {slept} ns");
        assert!(
            in_bounds(slept),
            "{opts_name}: nanosleep(100 ms) took {slept} ns: its deadline is not on the rebased clock"
        );
    }
}
