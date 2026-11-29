#![forbid(unsafe_code)]

//! Acceptance tests for Package R4 (`rvisor-kernel-task` v0).
//!
//! Fill in every test body against your crate API without dropping, renaming,
//! or weakening any required behaviour, then remove `#[ignore]`.

#[test]
#[ignore = "acceptance: G1 R4"]
fn r4_task_ownership_word_mediates_private_row() {
    // Required behaviour:
    // Create a task row with private state and atomic ownership word
    // (running / parked / claimed). Verify:
    // (1) while running (including offline for quiescence), another thread
    //     cannot claim the private row;
    // (2) once parked, another thread can claim, inspect/mutate, and release
    //     the private row;
    // (3) the owning task thread cannot resume private access until it wins
    //     the ownership word back.
    unimplemented!("R4: implement task ownership word protocol (running/parked/claimed)");
}

#[test]
#[ignore = "acceptance: G1 R4"]
fn r4_restart_record_column_stores_pins_progress_and_absolute_expiry() {
    // Required behaviour:
    // Store a fixed-layout, zero-padding restart record (pinned handles, bytes
    // transferred, absolute deadline in the armed clock, phase word) in the
    // task's row and verify round-trip retrieval across simulated unwind/restart.
    unimplemented!("R4: implement fixed-layout task restart-record column");
}

#[test]
#[ignore = "acceptance: G1 R4"]
fn r4_two_wait_kinds_interruptible_vs_short() {
    // Required behaviour:
    // Exercise the wait interface's two kinds of wait:
    // (1) An Interruptible wait returns early when a stop-the-world request or
    //     pending signal arrives, allowing the caller to unwind cleanly.
    // (2) A Short wait (e.g. pager fetch) ignores a stop-the-world request and
    //     waits until the event completes (or the stop side times out).
    unimplemented!("R4: implement Interruptible vs Short wait semantics");
}

#[test]
#[ignore = "acceptance: G1 R4"]
fn r4_wait_table_wakes_tasks_inline_and_defers_epoll_async() {
    // Required behaviour:
    // Attach Task, Epoll, and Async wait entries to one wait queue. Notify the
    // queue while holding a simulated subsystem lock: verify Task entries are
    // woken immediately and Epoll/Async entries are chained onto the caller's
    // per-thread deferred list and executed only when drained with no guard held.
    unimplemented!("R4: implement intrusive wait table and deferred epoll/async wakes");
}

#[test]
#[ignore = "acceptance: G1 R4"]
fn r4_clocks_and_interruptible_sleep_via_host() {
    // Required behaviour:
    // Verify monotonic and realtime clocks read through rvisor_kernel_core::host()
    // (no direct OS clock calls), and verify an interruptible sleep completes
    // normally on deadline or returns early with exact remaining time derived
    // from its stored absolute deadline when interrupted.
    unimplemented!("R4: implement Host-backed clocks and absolute-deadline interruptible sleep");
}
