#![forbid(unsafe_code)]
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

//! Live x86-64 vDSO tests on every native backend (`SeccompTrapPlatform`,
//! `PtracePlatform`, and `KvmPlatform` when `/dev/kvm` is accessible): a static musl
//! guest reads `CLOCK_MONOTONIC` 100,000 times through `AT_SYSINFO_EHDR` without one
//! trap, inside the host's clock window, and stays on the fast path, monotonic and
//! dead-time-free across a live snapshot and a start from its manifest (resume and
//! clone, the `RunningSandbox::restore_*` entry that `StartFromManifest` uses), where
//! the fresh `vvar` page follows the rebased clocks and carries the new sandbox epoch.
//! A relative `nanosleep` after a resume or clone does not include the time spent dead.

#[path = "support/guest.rs"]
mod guest;

use std::fs;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use guest::{ConsoleGuard, TempDir, boot, field, vdso_clock_elf};
use rvisor_blob::{BlobStore, LocalDirStore};
use rvisor_kernel_sys::{RunLoopStats, TaskExit};
use rvisor_protocol::{HostArch, JobId};
use rvisor_warden::runtime::{PlatformBackend, RunningSandbox, monotonic_nanos};
use rvisor_warden_snapshot::{CaptureOptions, RestoreOptions};

const WAIT: Duration = Duration::from_secs(60);

fn backends() -> Vec<PlatformBackend> {
    let mut all = vec![PlatformBackend::SeccompTrap, PlatformBackend::Ptrace];
    let kvm = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm");
    match kvm {
        Ok(_) => all.push(PlatformBackend::Kvm),
        Err(e) => eprintln!("skipping KvmPlatform: /dev/kvm: {e}"),
    }
    all
}

fn run_to_exit(
    guard: &ConsoleGuard,
    backend: PlatformBackend,
    elf: &[u8],
    args: &[&str],
) -> (String, RunLoopStats) {
    guard.console.clear();
    let mut sb = RunningSandbox::launch_on_backend(backend, boot(elf, args)).expect("launch");
    let comp = sb.recv_completion_timeout(WAIT).expect("guest exits");
    let out = guard.console.text();
    assert_eq!(
        comp.result,
        Ok(TaskExit::GroupExited(0)),
        "{backend:?} {args:?}: {out:?}"
    );
    assert_eq!(
        comp.live_frames_after_teardown, 0,
        "{backend:?} leaked frames"
    );
    (out, comp.stats.expect("run loop stats"))
}

#[test]
fn vdso_x86_64_100k_clock_gettime_calls_never_trap_on_any_backend() {
    let guard = ConsoleGuard::install();
    let elf = vdso_clock_elf();
    for backend in backends() {
        let (_, base) = run_to_exit(&guard, backend, &elf, &["libc", "1"]);
        let start = monotonic_nanos();
        let (out, many) = run_to_exit(&guard, backend, &elf, &["libc", "100001"]);
        let end = monotonic_nanos();
        assert!(out.starts_with("ok calls=100001 "), "{backend:?}: {out:?}");
        assert_eq!(
            field(&out, "vdso"),
            1,
            "{backend:?}: no AT_SYSINFO_EHDR: {out:?}"
        );
        assert_eq!(
            many.syscalls, base.syscalls,
            "{backend:?}: 100,000 extra musl clock_gettime calls must add 0 syscall exits"
        );
        // A launched sandbox's clocks are the host's (no rebase yet).
        let (first, last) = (field(&out, "first_ns"), field(&out, "last_ns"));
        assert!(
            start <= first && first <= last && last <= end,
            "{backend:?}: guest readings {first}..{last} outside host window {start}..{end}"
        );

        // Control: the same calls as raw syscalls are all counted.
        let (_, sys_base) = run_to_exit(&guard, backend, &elf, &["syscall", "1"]);
        let (_, sys_many) = run_to_exit(&guard, backend, &elf, &["syscall", "10001"]);
        assert_eq!(sys_many.syscalls - sys_base.syscalls, 10_000, "{backend:?}");
    }
}

fn wait_ready(guard: &ConsoleGuard, backend: PlatformBackend, sb: &mut RunningSandbox) {
    if !guard.console.wait_for("ready\n", WAIT) {
        let comp = sb.recv_completion_timeout(Duration::from_millis(500));
        panic!("{backend:?}: no ready: {:?} {comp:?}", guard.console.text());
    }
}

/// Far above the 10 ms a vDSO clock may run ahead of or behind the syscall clock
/// before tracking falls back, far below the 1.5 s the snapshot spends dead.
const MAX_SKEW_NS: u64 = 100_000_000;

/// Wait for a `watch` guest to finish and return its result line, asserting it stayed
/// on the vDSO fast path (`reads` far above the syscall count) and that its vDSO clock
/// is its syscall clock.
fn finish_watch(guard: &ConsoleGuard, backend: PlatformBackend, mut sb: RunningSandbox) -> String {
    let comp = sb.recv_completion_timeout(WAIT).expect("guest exits");
    let out = guard.console.text();
    assert_eq!(
        comp.result,
        Ok(TaskExit::GroupExited(0)),
        "{backend:?}: {out:?}"
    );
    assert_eq!(
        comp.live_frames_after_teardown, 0,
        "{backend:?} leaked frames"
    );
    let line = out
        .lines()
        .find(|l| l.starts_with("ok "))
        .unwrap_or_else(|| panic!("{backend:?}: no result line: {out:?}"));
    let syscalls = comp.stats.expect("stats").syscalls;
    assert!(
        field(line, "reads") > 100 * syscalls.max(1),
        "{backend:?}: guest is trapping clock reads: {line} with {syscalls} syscalls"
    );
    let (before, fast, after) = (
        field(line, "sys_before"),
        field(line, "fast"),
        field(line, "sys_after"),
    );
    assert!(
        before <= fast + MAX_SKEW_NS && fast <= after + MAX_SKEW_NS,
        "{backend:?}: vDSO clock {fast} is not the syscall clock {before}..{after}"
    );
    line.to_owned()
}

#[test]
fn vdso_x86_64_clock_stays_fast_and_monotonic_across_snapshot_restore_and_clone() {
    let guard = ConsoleGuard::install();
    let elf = vdso_clock_elf();
    for backend in backends() {
        let dir = TempDir::new("rvisor-vdso-x86-snap");
        let store: Arc<dyn BlobStore> =
            Arc::new(LocalDirStore::open(dir.0.join("blobs")).expect("blob store"));

        guard.console.clear();
        // The guest reads its clock until it has advanced 1 s (guest time).
        let mut orig = RunningSandbox::launch_on_backend(backend, boot(&elf, &["watch", "1000"]))
            .expect("launch");
        wait_ready(&guard, backend, &mut orig);
        thread::sleep(Duration::from_millis(200));
        let snap = orig
            .snapshot_live(
                &store,
                CaptureOptions::durable_full(JobId::new(8, 1), HostArch::X86_64),
            )
            .expect("snapshot");
        let src = finish_watch(&guard, backend, orig);
        let src_gap = field(&src, "max_gap_ns");
        assert!(
            src_gap < 1_000_000_000,
            "{backend:?}: source gap {src_gap} ns"
        );
        let src_epoch = field(&src, "clone_gen");

        // Dead for 1.5 s: the restored clock must neither go backward (the guest exits 3)
        // nor include the time it was not running.
        thread::sleep(Duration::from_millis(1500));
        for (name, opts) in [
            ("resume", RestoreOptions::resume(1)),
            (
                "clone",
                RestoreOptions::clone_sandbox(1, JobId::new(8, 2), None),
            ),
        ] {
            guard.console.clear();
            let host_before = monotonic_nanos();
            let (restored, info) =
                RunningSandbox::restore_on_backend(backend, &store, &snap.manifest_id, opts)
                    .expect("restore");
            let line = finish_watch(&guard, backend, restored);
            let host_after = monotonic_nanos();
            let gap = field(&line, "max_gap_ns");
            assert!(
                gap < 1_000_000_000,
                "{backend:?} {name}: restored clock jumped {gap} ns"
            );

            // The guest's clocks are the host's minus the time it was dead.
            let behind_host = info.clock_offsets.monotonic_offset_ns.unsigned_abs();
            assert!(
                info.clock_offsets.monotonic_offset_ns < 0 && behind_host >= 1_500_000_000,
                "{backend:?} {name}: {:?}",
                info.clock_offsets
            );
            let (first, last) = (field(&line, "sys_before"), field(&line, "sys_after"));
            assert!(
                host_before - behind_host <= first && last <= host_after - behind_host,
                "{backend:?} {name}: guest clock {first}..{last} outside the rebased window"
            );

            let epoch = field(&line, "clone_gen");
            assert_eq!(epoch, info.sandbox_epoch, "{backend:?} {name}");
            if name == "clone" {
                assert!(epoch > src_epoch, "{backend:?}: clone kept epoch {epoch}");
            } else {
                assert_eq!(epoch, src_epoch, "{backend:?}: resume changed the epoch");
            }
        }
    }
}

/// Wait for a `nap` guest to finish and assert that each of its 100 ms waits took
/// 100 ms on its clock: a deadline on the raw host clock instead of the rebased one
/// runs 1.5 s long, or expires at once.
fn finish_nap(guard: &ConsoleGuard, backend: PlatformBackend, name: &str, mut sb: RunningSandbox) {
    let comp = sb.recv_completion_timeout(WAIT).expect("guest exits");
    let out = guard.console.text();
    assert_eq!(
        comp.result,
        Ok(TaskExit::GroupExited(0)),
        "{backend:?} {name}: {out:?}"
    );
    let line = out
        .lines()
        .find(|l| l.starts_with("ok "))
        .unwrap_or_else(|| panic!("{backend:?} {name}: no result line: {out:?}"));
    for wait in ["slept_ns", "poll_ns", "epoll_ns"] {
        let ns = field(line, wait);
        assert!(
            (100_000_000..1_100_000_000).contains(&ns),
            "{backend:?} {name}: {wait}={ns} for a 100 ms wait: {line}"
        );
    }
}

#[test]
fn vdso_x86_64_relative_sleep_after_restore_and_clone_excludes_the_time_spent_dead() {
    let guard = ConsoleGuard::install();
    let elf = vdso_clock_elf();
    for backend in backends() {
        let dir = TempDir::new("rvisor-vdso-x86-nap");
        let store: Arc<dyn BlobStore> =
            Arc::new(LocalDirStore::open(dir.0.join("blobs")).expect("blob store"));

        guard.console.clear();
        // The guest spins for 1 s of guest time, then waits 100 ms in nanosleep,
        // poll and epoll_wait.
        let mut orig = RunningSandbox::launch_on_backend(backend, boot(&elf, &["nap", "100"]))
            .expect("launch");
        wait_ready(&guard, backend, &mut orig);
        thread::sleep(Duration::from_millis(200));
        let snap = orig
            .snapshot_live(
                &store,
                CaptureOptions::durable_full(JobId::new(8, 3), HostArch::X86_64),
            )
            .expect("snapshot (refused if it landed after the guest opened its epoll fd)");
        finish_nap(&guard, backend, "source", orig);

        thread::sleep(Duration::from_millis(1500));
        for (name, opts) in [
            ("resume", RestoreOptions::resume(1)),
            (
                "clone",
                RestoreOptions::clone_sandbox(1, JobId::new(8, 4), None),
            ),
        ] {
            guard.console.clear();
            let (restored, _) =
                RunningSandbox::restore_on_backend(backend, &store, &snap.manifest_id, opts)
                    .expect("restore");
            finish_nap(&guard, backend, name, restored);
        }
    }
}
