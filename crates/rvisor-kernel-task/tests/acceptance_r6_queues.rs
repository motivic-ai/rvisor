#![forbid(unsafe_code)]

//! Acceptance tests for Package R6 (task half: signal queues, masks, and
//! shareable signal-handler sets in `rvisor-kernel-task`).
//!
//! Fill in every test body against your crate API without dropping, renaming,
//! or weakening any required behaviour, then remove `#[ignore]`.

#[test]
#[ignore = "acceptance: G1 R6"]
fn r6_pending_queues_masks_and_uncatchable_signals() {
    // Required behaviour:
    // Queue standard signals (assert coalescing when queued twice) and RT
    // signals (assert FIFO queuing with SigInfo preserved). Mask a signal and
    // assert it stays pending without dequeueing; unmask it and assert it
    // becomes deliverable. Attempt to mask or ignore SIGKILL and SIGSTOP and
    // assert both remain unblockable and unignorable.
    unimplemented!("R6 (task): implement pending signal queues, masks, and SIGKILL/SIGSTOP rules");
}

#[test]
#[ignore = "acceptance: G1 R6"]
fn r6_shared_handler_set_concurrent_sigaction_and_delivery() {
    // Required behaviour:
    // Create two thread groups sharing one SignalHandlers set (CLONE_SIGHAND).
    // Concurrently update handlers via sigaction from one thread group while
    // dequeuing and looking up signal dispositions from the other, respecting
    // LockLevel::ThreadGroupSignal -> LockLevel::SignalHandlers without races
    // or deadlocks; verify swapping one group's handler set on execve isolates it.
    unimplemented!(
        "R6 (task): implement shareable SignalHandlers with concurrent sigaction/delivery"
    );
}
