#![forbid(unsafe_code)]

//! Smoke test exercising the loopback benchmark server harness in `benches/loopback.rs`.

#[allow(dead_code)]
#[path = "../benches/loopback.rs"]
mod loopback;

use rvisor_infra_data::{CreateOrOpenReq, DurabilityMode, ObjectKind};

/// Fast deterministic smoke test (no timing assertions) run in default `cargo test --workspace`.
#[test]
fn bench_harness_smoke() {
    let (_mem_srv, mut mem_c) = loopback::spawn_bench_server(DurabilityMode::InMemory, None);
    let ring = mem_c
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Ring, "smoke", "ring"))
        .unwrap();
    let app = mem_c
        .ring_append_batch(ring.object_id, &[b"a", b"b"], false)
        .unwrap();
    assert_eq!(app.tail_seq, 2);
    let fetched = mem_c.ring_fetch(ring.object_id, "r", 0, 10, 0, 0).unwrap();
    assert_eq!(fetched.items.len(), 2);
}
