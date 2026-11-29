//! Acceptance tests for Package R1 (`rvisor-kernel-table` v0).
//!
//! Fill in every test body against your crate API without dropping, renaming,
//! or weakening any required behaviour, then remove `#[ignore]`.

#[test]
#[ignore = "acceptance: G1 R1"]
fn r1_generation_parity_and_retirement_at_saturation() {
    // Required behaviour:
    // Allocate and free rows, asserting live slots have odd generations, free
    // slots have even generations, stale handles resolve to None, and driving
    // a slot's generation to saturation retires the slot permanently rather
    // than wrapping so a stale handle can never resolve to a newly allocated row.
    unimplemented!("R1: implement generation-header table with odd-live parity and retirement");
}

#[test]
#[ignore = "acceptance: G1 R1"]
fn r1_four_column_kinds_and_zero_padding_plain_rows() {
    // Required behaviour:
    // Exercise atomic, guarded, private, and frozen columns under their access
    // rules, and verify that Plain row representations contain no uninitialized
    // padding bytes so identical logical rows serialize to identical bytes.
    unimplemented!("R1: implement atomic, guarded, private, and frozen columns with Plain layout");
}

#[test]
#[ignore = "acceptance: G1 R1"]
fn r1_three_guard_forms_downgrade_early_release_and_lock_order() {
    // Required behaviour:
    // Verify:
    // (1) own-row guard exclusive/shared access and exclusive -> shared downgrade,
    // (2) container-owned guard verifying row owner == locked container at runtime
    //     (failing/panicking on mismatched owner),
    // (3) either-or-both guard (read under either lock, write only under both),
    // (4) acquiring outer lock, acquiring inner lock, releasing outer lock while
    //     retaining inner lock,
    // (5) lock-level order enforcement against rvisor_kernel_core::LockLevel
    //     (rejecting out-of-order acquisition in debug/checked mode).
    unimplemented!(
        "R1: implement three guard forms, downgrade, early outer release, and lock order"
    );
}

#[test]
#[ignore = "acceptance: G1 R1"]
fn r1_seqlock_ordering_prevents_torn_reads() {
    // Required behaviour:
    // Stress concurrent writers updating multi-word atomic columns under a
    // seqlock against concurrent lock-free readers across multiple threads
    // (using arm64-safe acquire/release fences) and assert zero torn snapshots.
    unimplemented!("R1: implement arm64-safe seqlock helpers and stress test");
}

#[test]
#[ignore = "acceptance: G1 R1"]
fn r1_quiescence_offline_threads_and_deferred_list() {
    // Required behaviour:
    // Register multiple threads (with RAII deregister drop guard), hold a
    // lock-free read across a slot free, assert the freed slot is NOT reused
    // until all online threads pass a quiescent point, assert an offline thread
    // (guest execution / parked) does NOT block quiescence, and verify the
    // table-backed per-thread deferred list queues work under guards and drains
    // cleanly once no guard is held.
    unimplemented!("R1: implement thread registration, quiescence, parking, and deferred list");
}

#[test]
#[ignore = "acceptance: G1 R1"]
fn r1_chunk_directory_host_backing_and_containers() {
    // Required behaviour:
    // Back tables strictly through rvisor_kernel_core::Host (using a test Host
    // implementation; never direct OS calls). Verify chunk directory tracking,
    // chunk reuse reinitializing all columns cleanly (never exposing stale base
    // bytes), and table-backed list and map container operations.
    unimplemented!(
        "R1: implement Host-backed chunk directory and table-backed list/map containers"
    );
}

#[test]
#[ignore = "acceptance: G1 R1"]
fn r1_multithreaded_disjoint_and_neighbour_smoke() {
    // Required behaviour:
    // Run concurrent threads allocating, mutating, and reading disjoint and
    // neighbouring rows without deadlocks, leaks, or handle corruption.
    // (Full 64-thread spike-1 benchmark runs on Linux hardware via `cargo bench`.)
    unimplemented!("R1: implement multi-threaded table stress smoke test");
}
