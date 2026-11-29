#![forbid(unsafe_code)]

//! Acceptance tests for Package R7d (`write` console sink, `clock_gettime`,
//! `nanosleep` in `rvisor-kernel-sys/src/sys/`).
//!
//! Fill in every test body against your crate API without dropping, renaming,
//! or weakening any required behaviour, then remove `#[ignore]`.

#[test]
#[ignore = "acceptance: G1 R7d"]
fn r7d_write_routes_stdout_stderr_to_host_console_and_rejects_other_fds() {
    // Required behaviour:
    // Dispatch SYS_WRITE (64): writing a guest buffer to fd 1 or fd 2 copies
    // bytes from guest memory via mm and emits them to Host::write_console,
    // returning bytes written. Writing to an unmapped pointer returns -EFAULT,
    // and writing to any fd other than 1/2 returns -EBADF (no FD table in G1).
    unimplemented!("R7d: implement src/sys/write.rs console sink");
}

#[test]
#[ignore = "acceptance: G1 R7d"]
fn r7d_clock_gettime_reads_host_clocks_and_marks_guest_page_dirty() {
    // Required behaviour:
    // Dispatch SYS_CLOCK_GETTIME (113) for CLOCK_MONOTONIC and CLOCK_REALTIME:
    // read time via Host, write Timespec to guest memory through mm (marking
    // R2's software dirty set), and return -EINVAL for unsupported clock IDs.
    unimplemented!("R7d: implement src/sys/clock_gettime.rs");
}

#[test]
#[ignore = "acceptance: G1 R7d"]
fn r7d_nanosleep_uses_interruptible_wait_and_handles_signal_and_stop() {
    // Required behaviour:
    // Dispatch SYS_NANOSLEEP (101): reject negative tv_sec or tv_nsec >= 1e9
    // with -EINVAL; complete a short sleep returning 0; when interrupted by a
    // signal, write remaining Timespec to `rem` (if non-null) and return
    // -EINTR / restart block; when interrupted by a stop-the-world request,
    // unwind and preserve absolute expiry in the task's restart record.
    unimplemented!("R7d: implement src/sys/nanosleep.rs using R4's interruptible wait");
}
