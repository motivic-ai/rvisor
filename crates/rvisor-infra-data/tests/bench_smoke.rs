#![forbid(unsafe_code)]
// Both `benches/comparator.rs` and `benches/multihost.rs` include `tests/support/nats.rs`.
#![allow(clippy::duplicate_mod)]

//! Smoke and unit tests exercising the benchmark harnesses in `benches/loopback.rs`,
//! `benches/comparator.rs`, `benches/multihost.rs`, and `benches/multiraft.rs`.

#[allow(dead_code)]
#[path = "../benches/loopback.rs"]
mod loopback;

#[allow(dead_code)]
#[path = "../benches/comparator.rs"]
mod comparator;

#[allow(dead_code)]
#[path = "../benches/multihost.rs"]
mod multihost;

#[allow(dead_code)]
#[path = "../benches/multiraft.rs"]
mod multiraft;

mod loopback_bench_smoke {
    use super::loopback;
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
}

mod comparator_bench_smoke {
    use super::comparator::{bench_5_order, nth_order};

    #[test]
    fn bench_order_balances_first_place_over_3_trials_and_every_order_over_6() {
        for start in 0..12 {
            let mut firsts: Vec<usize> = (start..start + 3).map(|k| nth_order(3, k)[0]).collect();
            firsts.sort_unstable();
            assert_eq!(firsts, [0, 1, 2], "trials {start}..{}", start + 3);
            let mut orders: Vec<Vec<usize>> = (start..start + 6).map(|k| nth_order(3, k)).collect();
            orders.sort();
            orders.dedup();
            assert_eq!(orders.len(), 6, "trials {start}..{}", start + 6);
        }
    }

    #[test]
    fn bench_5_order_for_7_servers_varies_first_place_and_adjacency_over_6_trials() {
        for row in 0..20 {
            let orders: Vec<Vec<usize>> = (0..6).map(|k| bench_5_order(7, k, row)).collect();
            for o in &orders {
                let mut sorted = o.clone();
                sorted.sort_unstable();
                assert_eq!(sorted, (0..7).collect::<Vec<_>>(), "row {row}: {o:?}");
            }
            let mut firsts: Vec<usize> = orders.iter().map(|o| o[0]).collect();
            firsts.sort_unstable();
            firsts.dedup();
            assert_eq!(firsts.len(), 6, "row {row}: a server ran first twice");
            let mut pairs: Vec<(usize, usize)> = orders
                .iter()
                .flat_map(|o| o.windows(2).map(|w| (w[0], w[1])))
                .collect();
            pairs.sort_unstable();
            pairs.dedup();
            assert_eq!(pairs.len(), 6 * 6, "row {row}: an adjacency repeated");
        }
    }

    #[test]
    fn bench_5_order_uses_only_full_cycles_when_strides_share_a_factor() {
        for n in [1, 2, 4, 5, 6, 8, 9] {
            for k in 0..12 {
                let mut o = bench_5_order(n, k, k / 3);
                o.sort_unstable();
                assert_eq!(o, (0..n).collect::<Vec<_>>(), "n {n} trial {k}");
            }
        }
    }
}

mod multihost_smoke {
    use super::multihost;

    #[test]
    fn multihost_smoke() {
        multihost::run_smoke();
    }
}

mod multiraft_bench_smoke {
    use std::sync::{Arc, Barrier};
    use std::thread;

    use super::multiraft::{PAYLOAD, Writer, encode_key, start_sharded};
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
}
