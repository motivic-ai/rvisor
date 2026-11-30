#![forbid(unsafe_code)]
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

//! The guest vDSO in a multi-task sandbox: a forked child and a second thread read
//! `CLOCK_MONOTONIC` through `AT_SYSINFO_EHDR` without trapping, on the same clock
//! as their parent.

#[path = "support/guest.rs"]
mod guest;

use std::time::Duration;

use guest::{ConsoleGuard, boot, field, vdso_clock_elf};
use rvisor_kernel_sys::{RunLoopStats, TaskExit};
use rvisor_warden::runtime::{PlatformBackend, RunningSandbox};

const WAIT: Duration = Duration::from_secs(60);
const CALLS: u64 = 100_000;

fn run(
    guard: &ConsoleGuard,
    backend: PlatformBackend,
    elf: &[u8],
    mode: &str,
    calls: u64,
) -> (String, RunLoopStats) {
    guard.console.clear();
    let args = [mode, &calls.to_string()];
    let mut sb = RunningSandbox::launch_on_backend(backend, boot(elf, &args)).expect("launch");
    let comp = sb.recv_completion_timeout(WAIT).expect("guest exits");
    let out = guard.console.text();
    assert_eq!(
        comp.result,
        Ok(TaskExit::GroupExited(0)),
        "{backend:?} {mode}: {out:?}"
    );
    assert_eq!(
        comp.live_frames_after_teardown, 0,
        "{backend:?} {mode}: leaked frames"
    );
    (out, comp.stats.expect("run loop stats"))
}

#[test]
fn vdso_forked_child_and_thread_read_the_parents_clock_without_trapping() {
    let guard = ConsoleGuard::install();
    let elf = vdso_clock_elf();
    for backend in [PlatformBackend::Auto, PlatformBackend::Ptrace] {
        for mode in ["fork", "thread"] {
            let (_, base) = run(&guard, backend, &elf, mode, 1);
            let (out, many) = run(&guard, backend, &elf, mode, 1 + CALLS);
            let line = |prefix: &str| {
                out.lines()
                    .find(|l| l.starts_with(prefix))
                    .unwrap_or_else(|| panic!("{backend:?} {mode}: no {prefix:?} line: {out:?}"))
            };
            let (task, parent) = (line("ok "), line("parent "));
            assert_eq!(field(task, "calls"), 1 + CALLS, "{backend:?} {mode}");
            assert_eq!(
                field(task, "vdso"),
                1,
                "{backend:?} {mode}: no AT_SYSINFO_EHDR in the new task"
            );
            // How often the parent waits for the task is a matter of timing; a trapping
            // clock read would add `CALLS` exits.
            assert!(
                many.syscalls.abs_diff(base.syscalls) <= 16,
                "{backend:?} {mode}: {CALLS} clock reads added {} syscall exits",
                many.syscalls.abs_diff(base.syscalls)
            );
            let readings = [
                field(parent, "before_ns"),
                field(task, "first_ns"),
                field(task, "last_ns"),
                field(parent, "after_ns"),
            ];
            assert!(
                readings.is_sorted(),
                "{backend:?} {mode}: parent and task disagree on the clock: {readings:?}"
            );
        }
    }
}
