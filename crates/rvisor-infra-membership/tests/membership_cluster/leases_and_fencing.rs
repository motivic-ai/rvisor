use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_log::raft::WalDurability;
use rvisor_infra_membership::{
    DepartureReason, Locality, MembershipClient, MembershipConfig, MembershipError,
    MembershipEvent, RpcErrorCode, WorkerStatus,
};
use rvisor_protocol::{LeaseTerm, WorkerId};

use crate::harness::{MembershipCluster, make_join_request};

// --- Test 3: Monotonic lease expiration vs active renewal vs fast-path cloud termination ---

#[test]
fn monotonic_lease_expiry_and_cloud_termination_emit_worker_departed() {
    // Part A: Short monotonic lease (250 ms) verifies lease expiration sweep & renewal liveness.
    {
        let cfg = MembershipConfig {
            lease_duration_ms: 250,
            fence_margin_ms: 50,
            telemetry_interval_ms: 1_000,
            sweep_interval: Duration::from_millis(15),
            default_locality: Locality::new("us-east-1", "us-east-1a", "vpc-1"),
        };
        let cluster = MembershipCluster::start_3node("lease-expiry", WalDurability::WriteOnly, cfg);
        let leader = cluster
            .wait_for_leader(Duration::from_secs(5), None)
            .expect("leader");
        let leader_addr = cluster.rpc_addr(leader.node_id());

        // Wire up both a TCP event subscriber AND a local `on_worker_departed` hook (Issue #12).
        let hook_departures: Arc<Mutex<Vec<(WorkerId, LeaseTerm, DepartureReason)>>> =
            Arc::new(Mutex::new(Vec::new()));
        let hook_clone = Arc::clone(&hook_departures);
        let _hook_id = leader.on_worker_departed(move |wid, lt, reason| {
            hook_clone.lock().unwrap().push((wid, lt, reason));
        });

        let sub_client = MembershipClient::connect(leader_addr).expect("connect sub");
        let mut events = sub_client.subscribe_events(false).expect("subscribe");

        let mut client = MembershipClient::connect(leader_addr).expect("connect rpc");
        let renew_worker = client
            .join(make_join_request("w-renew-live", 12_001, false, 1))
            .expect("join renew worker");
        let before_expire_join = Instant::now();
        let expire_worker = client
            .join(make_join_request("w-silent-expire", 12_002, true, 2))
            .expect("join expiring worker");

        // Drain the two initial WorkerJoined events.
        let ev1 = events
            .recv_timeout(Duration::from_millis(500))
            .expect("ev1");
        let ev2 = events
            .recv_timeout(Duration::from_millis(500))
            .expect("ev2");
        assert!(matches!(ev1, MembershipEvent::WorkerJoined(_)));
        assert!(matches!(ev2, MembershipEvent::WorkerJoined(_)));

        // Background renewer keeps `w-renew-live` alive every 60 ms.
        let stop_renew = Arc::new(AtomicBool::new(false));
        let stop_renew_bg = Arc::clone(&stop_renew);
        let wid_live = renew_worker.response.worker_id;
        let lt_live = renew_worker.response.lease_term;
        let renewer = thread::spawn(move || {
            let mut c = MembershipClient::connect(leader_addr).expect("renewer connect");
            while !stop_renew_bg.load(Ordering::Acquire) {
                let _ = c.renew_lease(wid_live, lt_live, false, 0);
                thread::sleep(Duration::from_millis(60));
            }
        });

        // Wait for `w-silent-expire` to depart via monotonic lease expiration!
        let departed_ev = events
            .recv_timeout(Duration::from_secs(2))
            .expect("WorkerDeparted event on lease expiry");
        let elapsed = before_expire_join.elapsed();

        assert_eq!(
            departed_ev,
            MembershipEvent::WorkerDeparted {
                worker_id: expire_worker.response.worker_id,
                lease_term: expire_worker.response.lease_term,
                reason: DepartureReason::LeaseExpired,
            }
        );
        // Causality guarantee: `apply()` could not precede `before_expire_join`, so
        // the monotonic 250 ms lease MUST NOT expire before 250 ms has elapsed!
        assert!(
            elapsed >= Duration::from_millis(250),
            "lease expired prematurely after {:?}",
            elapsed
        );

        // Verify `on_worker_departed` hook was invoked for switch tunnel cache eviction!
        let recorded = hook_departures.lock().unwrap().clone();
        assert_eq!(
            recorded,
            vec![(
                expire_worker.response.worker_id,
                expire_worker.response.lease_term,
                DepartureReason::LeaseExpired,
            )]
        );

        // Confirm `w-renew-live` stayed Active throughout, while `w-silent-expire` is Departed.
        let live_only = client.list_workers(false).expect("list active");
        assert_eq!(live_only.len(), 1);
        assert_eq!(live_only[0].worker_id, wid_live);
        assert_eq!(live_only[0].status, WorkerStatus::Active);

        // Departed worker cannot silently renew its expired lease.
        let err = client
            .renew_lease(
                expire_worker.response.worker_id,
                expire_worker.response.lease_term,
                false,
                0,
            )
            .expect_err("departed worker renewal must fail");
        assert!(matches!(
            err,
            MembershipError::Remote {
                code: RpcErrorCode::WorkerDeparted,
                ..
            }
        ));

        stop_renew.store(true, Ordering::Release);
        renewer.join().expect("join renewer");
        events.close();
    }

    // Part B: Cloud-confirmed termination bypasses a 60-second lease and fires immediately!
    {
        let cfg = MembershipConfig {
            lease_duration_ms: 60_000,
            fence_margin_ms: 5_000,
            ..MembershipConfig::default()
        };
        let cluster = MembershipCluster::start_3node("cloud-term", WalDurability::WriteOnly, cfg);
        let leader = cluster
            .wait_for_leader(Duration::from_secs(5), None)
            .expect("leader");
        let leader_addr = cluster.rpc_addr(leader.node_id());

        let sub_client = MembershipClient::connect(leader_addr).expect("connect sub");
        let mut events = sub_client.subscribe_events(false).expect("subscribe");

        let mut client = MembershipClient::connect(leader_addr).expect("connect rpc");
        let joined = client
            .join(make_join_request("i-aws-reclaimed", 12_099, true, 9))
            .expect("join spot worker");
        let _ = events
            .recv_timeout(Duration::from_millis(500))
            .expect("join ev");

        let t0 = Instant::now();
        let rec = client
            .mark_cloud_terminated(joined.response.worker_id)
            .expect("mark_cloud_terminated");
        let ev = events
            .recv_timeout(Duration::from_millis(500))
            .expect("immediate cloud termination event");
        let fast_elapsed = t0.elapsed();

        assert!(
            fast_elapsed < Duration::from_millis(200),
            "cloud termination must bypass 60s lease and fire immediately (took {:?})",
            fast_elapsed
        );
        assert_eq!(
            rec.status,
            WorkerStatus::Departed {
                reason: DepartureReason::CloudTerminated
            }
        );
        assert_eq!(
            ev,
            MembershipEvent::WorkerDeparted {
                worker_id: joined.response.worker_id,
                lease_term: joined.response.lease_term,
                reason: DepartureReason::CloudTerminated,
            }
        );

        // Calling mark_cloud_terminated a second time is idempotent and emits no duplicate event.
        let rec2 = client
            .mark_cloud_terminated(joined.response.worker_id)
            .expect("idempotent mark_cloud_terminated");
        assert_eq!(rec2, rec);
        assert!(matches!(
            events.recv_timeout(Duration::from_millis(60)),
            Err(MembershipError::Timeout)
        ));

        events.close();
    }
}

// --- Test 14: Atomic expected_lease_term fencing on MarkCloudTerminated across rejoins & failover ---

#[test]
fn fenced_cloud_termination_atomic_across_rejoins_and_leader_failover() {
    let cfg = MembershipConfig {
        lease_duration_ms: 60_000,
        fence_margin_ms: 5_000,
        ..MembershipConfig::default()
    };
    let cluster = MembershipCluster::start_3node("fenced-term", WalDurability::WriteOnly, cfg);
    let leader = cluster
        .wait_for_leader(Duration::from_secs(5), None)
        .expect("leader");
    let leader_id = leader.node_id();
    let leader_addr = cluster.rpc_addr(leader_id);

    let hook_departures: Arc<Mutex<Vec<(WorkerId, LeaseTerm, DepartureReason)>>> =
        Arc::new(Mutex::new(Vec::new()));
    let hook_clone = Arc::clone(&hook_departures);
    let _hook_id = leader.on_worker_departed(move |wid, lt, reason| {
        hook_clone.lock().unwrap().push((wid, lt, reason));
    });

    let sub_client = MembershipClient::connect(leader_addr).expect("connect sub");
    let mut events = sub_client.subscribe_events(false).expect("subscribe");

    let mut client = MembershipClient::connect(leader_addr).expect("connect rpc");
    // Join twice with same identity so current lease_term is strictly > 1 (allowing < and > checks).
    let j1 = client
        .join(make_join_request("w-fenced-spot", 22_001, true, 1))
        .expect("join 1");
    let j2 = client
        .join(make_join_request("w-fenced-spot", 22_002, true, 1))
        .expect("rejoin 2");
    let wid = j2.response.worker_id;
    let lt1 = j1.response.lease_term;
    let lt2 = j2.response.lease_term;
    assert_eq!(wid, j1.response.worker_id);
    assert!(lt2 > lt1);

    // Drain the two WorkerJoined events.
    assert!(matches!(
        events.recv_timeout(Duration::from_millis(500)),
        Ok(MembershipEvent::WorkerJoined(_))
    ));
    assert!(matches!(
        events.recv_timeout(Duration::from_millis(500)),
        Ok(MembershipEvent::WorkerJoined(_))
    ));

    // Stale lower terms (< lt2) and bogus higher term (> lt2) MUST be rejected atomically
    // over both TCP RPC and direct MembershipNode API without mutating state or emitting events.
    for bad_lt in [LeaseTerm(0), lt1, LeaseTerm(lt2.0 + 1)] {
        let tcp_err = client
            .mark_cloud_terminated_fenced(wid, bad_lt)
            .expect_err("mismatched term must fail over TCP");
        assert!(
            matches!(
                tcp_err,
                MembershipError::Remote {
                    code: RpcErrorCode::StaleLeaseTerm,
                    ..
                }
            ),
            "expected Remote(StaleLeaseTerm) for {bad_lt:?}, got {tcp_err:?}"
        );

        let local_err = leader
            .mark_cloud_terminated_fenced(wid, bad_lt)
            .expect_err("mismatched term must fail on MembershipNode");
        assert!(
            matches!(
                local_err,
                MembershipError::StaleLeaseTerm {
                    worker_id,
                    expected,
                    actual,
                } if worker_id == wid && expected == lt2 && actual == bad_lt
            ),
            "expected StaleLeaseTerm for {bad_lt:?}, got {local_err:?}"
        );
    }

    // Worker must still be Active and ZERO WorkerDeparted events or hooks may have fired.
    let live = client.list_workers(false).expect("list live");
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].worker_id, wid);
    assert_eq!(live[0].lease_term, lt2);
    assert_eq!(live[0].status, WorkerStatus::Active);
    assert!(hook_departures.lock().unwrap().is_empty());
    assert!(matches!(
        events.recv_timeout(Duration::from_millis(60)),
        Err(MembershipError::Timeout)
    ));

    // Exact matching LeaseTerm succeeds atomically and emits WorkerDeparted immediately!
    let departed_rec = client
        .mark_cloud_terminated_fenced(wid, lt2)
        .expect("matching fenced termination succeeds");
    assert_eq!(
        departed_rec.status,
        WorkerStatus::Departed {
            reason: DepartureReason::CloudTerminated,
        }
    );
    let ev = events
        .recv_timeout(Duration::from_millis(500))
        .expect("WorkerDeparted event");
    assert_eq!(
        ev,
        MembershipEvent::WorkerDeparted {
            worker_id: wid,
            lease_term: lt2,
            reason: DepartureReason::CloudTerminated,
        }
    );
    assert_eq!(
        *hook_departures.lock().unwrap(),
        vec![(wid, lt2, DepartureReason::CloudTerminated)]
    );

    // Idempotent retry on exact departed term succeeds without emitting a duplicate event;
    // mismatched term on already-departed worker is rejected with StaleLeaseTerm.
    let retry_ok = client
        .mark_cloud_terminated_fenced(wid, lt2)
        .expect("idempotent exact retry");
    assert_eq!(retry_ok, departed_rec);
    assert!(matches!(
        events.recv_timeout(Duration::from_millis(60)),
        Err(MembershipError::Timeout)
    ));
    assert!(matches!(
        client.mark_cloud_terminated_fenced(wid, lt1),
        Err(MembershipError::Remote {
            code: RpcErrorCode::StaleLeaseTerm,
            ..
        })
    ));

    // Rejoin bumps LeaseTerm -> lt3, then hard-kill leader and fail over!
    let j3 = client
        .join(make_join_request("w-fenced-spot", 22_003, true, 1))
        .expect("rejoin 3");
    let lt3 = j3.response.lease_term;
    assert_eq!(j3.response.worker_id, wid);
    assert!(lt3 > lt2);
    events.close();

    cluster.servers[&leader_id].shutdown();
    leader.kill();

    let new_leader = cluster
        .wait_for_leader(Duration::from_secs(5), Some(leader_id))
        .expect("new leader after failover");
    let new_addr = cluster.rpc_addr(new_leader.node_id());

    let new_sub_client = MembershipClient::connect(new_addr).expect("connect new sub");
    let mut new_events = new_sub_client
        .subscribe_events(false)
        .expect("subscribe new leader");
    let mut new_client = MembershipClient::connect(new_addr).expect("connect new leader");

    // Replaying old lt2 (or lt1) after rejoin + failover MUST be atomically fenced on the new leader!
    for stale_lt in [lt1, lt2] {
        let err = new_client
            .mark_cloud_terminated_fenced(wid, stale_lt)
            .expect_err("stale replay after rejoin + failover must fail");
        assert!(matches!(
            err,
            MembershipError::Remote {
                code: RpcErrorCode::StaleLeaseTerm,
                ..
            }
        ));
    }
    let still_live = new_client
        .list_workers(false)
        .expect("list live after failover");
    assert_eq!(still_live.len(), 1);
    assert_eq!(still_live[0].worker_id, wid);
    assert_eq!(still_live[0].lease_term, lt3);
    assert_eq!(still_live[0].status, WorkerStatus::Active);
    assert!(matches!(
        new_events.recv_timeout(Duration::from_millis(60)),
        Err(MembershipError::Timeout)
    ));

    // Exact lt3 on the new leader commits CloudTerminated and delivers WorkerDeparted!
    let final_rec = new_client
        .mark_cloud_terminated_fenced(wid, lt3)
        .expect("fenced termination on new leader");
    assert_eq!(
        final_rec.status,
        WorkerStatus::Departed {
            reason: DepartureReason::CloudTerminated,
        }
    );
    assert_eq!(
        new_events
            .recv_timeout(Duration::from_millis(500))
            .expect("new leader WorkerDeparted"),
        MembershipEvent::WorkerDeparted {
            worker_id: wid,
            lease_term: lt3,
            reason: DepartureReason::CloudTerminated,
        }
    );
    assert!(new_client.list_workers(false).unwrap().is_empty());
    new_events.close();
}
