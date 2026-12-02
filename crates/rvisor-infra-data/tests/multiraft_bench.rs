#![forbid(unsafe_code)]

//! Smoke test exercising the Multi-Raft benchmark harness in `benches/multiraft.rs`.

#[allow(dead_code)]
#[path = "../benches/multiraft.rs"]
mod multiraft;

use std::sync::{Arc, Barrier};
use std::thread;

use multiraft::{PAYLOAD, Writer, encode_key, start_sharded};
use rvisor_infra_data::{CreateOrOpenReq, ObjectKind};

/// Fast non-ignored smoke test: verifies 1-shard and 4-shard routing, durable writes, and clean
/// RAII teardown in < 2s.
#[test]
fn multiraft_1_vs_4_shards_smoke() {
    const SMOKE_CLIENTS: usize = 4;
    const OPS_PER_CLIENT: u64 = 5;

    for num_shards in [1usize, 4] {
        let cluster = start_sharded(num_shards);
        let start = Arc::new(Barrier::new(SMOKE_CLIENTS + 1));
        let workers: Vec<_> = (0..SMOKE_CLIENTS)
            .map(|client_id| {
                let group = &cluster.groups[client_id % num_shards];
                let mut w = Writer::new(group.addrs.clone(), group.leader.clone());
                let dict_id = w
                    .call(|c| {
                        c.create_or_open(&CreateOrOpenReq::named(
                            ObjectKind::Dict,
                            "smoke",
                            format!("dict-s{num_shards}-c{client_id}"),
                        ))
                    })
                    .expect("create dict")
                    .object_id;
                let counter_id = w
                    .call(|c| {
                        c.create_or_open(&CreateOrOpenReq::named(
                            ObjectKind::Counter,
                            "smoke",
                            format!("ctr-s{num_shards}-c{client_id}"),
                        ))
                    })
                    .expect("create counter")
                    .object_id;
                let start = Arc::clone(&start);
                thread::spawn(move || {
                    start.wait();
                    for seq in 0..OPS_PER_CLIENT {
                        let key = encode_key(client_id, seq);
                        w.call(|c| c.dict_put(dict_id, &[(&key[..], &PAYLOAD[..])], true))
                            .expect("durable dict_put");
                        w.call(|c| c.counter_add(counter_id, 1, true))
                            .expect("durable counter_add");
                    }
                    let val = w
                        .call(|c| c.counter_get(counter_id, false))
                        .expect("counter_get");
                    assert_eq!(
                        val,
                        OPS_PER_CLIENT as i64,
                        "counter mismatch on shard {} client {client_id}",
                        client_id % num_shards
                    );
                    let last_key = encode_key(client_id, OPS_PER_CLIENT - 1);
                    let got = w
                        .call(|c| c.dict_get(dict_id, &[&last_key[..]], false))
                        .expect("dict_get");
                    assert_eq!(got.len(), 1);
                    assert_eq!(
                        got[0].as_ref().map(|item| item.value.as_slice()),
                        Some(&PAYLOAD[..])
                    );
                    assert_eq!(w.errors, 0, "unexpected errors in smoke test");
                })
            })
            .collect();
        start.wait();
        for w in workers {
            w.join().expect("smoke worker");
        }
    }
}
