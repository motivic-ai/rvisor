#![forbid(unsafe_code)]

//! Acceptance tests for Package N1 (`rvisor-infra-log` single-node v0).
//!
//! Fill in every test body against your crate API without dropping, renaming,
//! or weakening any required behaviour, then remove `#[ignore]`.

#[test]
#[ignore = "acceptance: G1 N1"]
fn n1_create_assigns_monotonic_sandbox_id_and_deduplicates_retries() {
    // Required behaviour:
    // Append SandboxCreateRequest records (CreateMode::Create) at a valid
    // LeaderTerm. Verify each distinct RequestId receives a strictly increasing
    // shard-local SandboxId { shard, sequence }. Re-submit the same RequestId
    // before its deadline and assert the EXACT same SandboxId is returned
    // without allocating a new sandbox; re-submit after its deadline and assert
    // it is refused.
    unimplemented!("N1: implement create append, shard sequence assignment, and RequestId dedup");
}

#[test]
#[ignore = "acceptance: G1 N1"]
fn n1_resume_prevents_concurrent_duplicate_live_sandbox() {
    // Required behaviour:
    // Append a CreateMode::Resume record naming a SandboxId that is currently
    // live in this shard -> assert it is rejected. Record a valid terminal
    // ExitRecord for that SandboxId, then append CreateMode::Resume again ->
    // assert it succeeds and preserves the same SandboxId.
    unimplemented!("N1: enforce single-live-instance check for CreateMode::Resume");
}

#[test]
#[ignore = "acceptance: G1 N1"]
fn n1_placement_lookup_and_stale_leader_term_fencing() {
    // Required behaviour:
    // Commit a PlacementRecord for an assigned SandboxId and verify placement
    // lookup by SandboxId returns the current (worker_id, attempt, epoch,
    // network_id, egress_block). Advance the shard's LeaderTerm and assert any
    // subsequent append carrying the older LeaderTerm is rejected.
    unimplemented!("N1: implement placement lookup by SandboxId and LeaderTerm fencing");
}

#[test]
#[ignore = "acceptance: G1 N1"]
fn n1_exit_accepted_only_for_current_placement_and_recorded_once() {
    // Required behaviour:
    // (1) Commit an ExitRecord with wrong worker_id or stale PlacementEpoch ->
    //     assert rejected (sandbox remains live).
    // (2) Commit an ExitRecord matching current (worker_id, attempt, epoch) ->
    //     assert accepted and persisted.
    // (3) Commit the same ExitRecord a second time (outbox retry) -> assert
    //     deduplicated cleanly so the exit is recorded exactly once.
    unimplemented!(
        "N1: validate ExitRecord against current placement and deduplicate by SandboxId"
    );
}
