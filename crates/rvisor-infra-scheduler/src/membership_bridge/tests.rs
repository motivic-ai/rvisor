use super::*;
use rvisor_infra_log::raft::{ClusterConfig, RaftConfig, WalDurability};
use rvisor_infra_membership::{DepartureReason, MembershipConfig, MembershipServer};
use rvisor_protocol::{HostArch, HostProbe, JobId, JoinRequest, LeaderTerm, PROTOCOL_VERSION};

fn sample_record(
    worker_id: WorkerId,
    lease_term: u64,
    reclaimable: bool,
    status: WorkerStatus,
    locality: MembershipLocality,
) -> WorkerRecord {
    WorkerRecord {
        worker_id,
        identity: format!("worker-{worker_id}"),
        listen_addr: format!("127.0.0.1:{}", 20_000 + worker_id),
        tunnel_addr: String::new(),
        probe: HostProbe {
            arch: HostArch::X86_64,
            cpu_feature_fingerprint: [0x11; 32],
            total_memory_mib: 16_384,
            total_cpu_millis: 8_000,
            has_kvm: true,
            vivid: false,
            vivid_partial_restore: false,
            reclaimable,
            reclaim_notice_ms: if reclaimable { 120_000 } else { 0 },
            gpu_count: 0,
            kernel_major: 6,
            kernel_minor: 18,
            page_size_bytes: 4096,
            user_va_bits: 47,
            warden_build_digest: [0x22; 32],
            gpu_topology: rvisor_protocol::GpuTopologySummary::default(),
            gpu_classes: Vec::new(),
            vivid_machine_view_digest: [0; 32],
            vivid_cpu_tags: Vec::new(),
        },
        locality,
        lease_term: LeaseTerm(lease_term),
        lease_renewal_seq: 0,
        lease_duration_ms: 30_000,
        fence_margin_ms: 5_000,
        tunnel_key: [0x33; 32],
        telemetry_interval_ms: 5_000,
        status,
    }
}

struct RecordingSink {
    tables: Mutex<(WorkerTable, ReservationTracker)>,
    synced: Mutex<Vec<(WorkerId, LeaseTerm, Instant, bool)>>,
    draining: Mutex<Vec<(WorkerId, LeaseTerm)>>,
    departed: Mutex<Vec<(WorkerId, LeaseTerm)>>,
    notifies: AtomicU64,
}

impl RecordingSink {
    fn new() -> Self {
        Self {
            tables: Mutex::new((WorkerTable::new(), ReservationTracker::new(0))),
            synced: Mutex::new(Vec::new()),
            draining: Mutex::new(Vec::new()),
            departed: Mutex::new(Vec::new()),
            notifies: AtomicU64::new(0),
        }
    }
}

impl MembershipWorkerSink for Arc<RecordingSink> {
    fn with_tables(&self, f: &mut dyn FnMut(&mut WorkerTable, &mut ReservationTracker)) {
        let mut g = self.tables.lock().unwrap();
        let (ref mut t, ref mut r) = *g;
        f(t, r);
    }

    fn on_worker_synced(
        &self,
        record: &WorkerRecord,
        _locality: WorkerLocality,
        lease_expires_at: Instant,
    ) {
        self.synced.lock().unwrap().push((
            record.worker_id,
            record.lease_term,
            lease_expires_at,
            record.status.is_draining(),
        ));
    }

    fn on_worker_draining(&self, worker_id: WorkerId, lease_term: LeaseTerm) {
        self.draining.lock().unwrap().push((worker_id, lease_term));
    }

    fn on_worker_departed(&self, worker_id: WorkerId, lease_term: LeaseTerm) {
        self.departed.lock().unwrap().push((worker_id, lease_term));
    }

    fn notify_change(&self) {
        self.notifies.fetch_add(1, Ordering::Relaxed);
    }
}

#[test]
fn membership_snapshots_refresh_both_vivid_capabilities_without_a_lease_renewal() {
    let mut bridge = MembershipWorkerBridge::default();
    let mut table = WorkerTable::new();
    let mut reservations = ReservationTracker::new(0);
    let now = Instant::now();
    let mut rec = sample_record(
        1,
        1,
        false,
        WorkerStatus::Active,
        MembershipLocality::new("us-east-1", "us-east-1a", "vpc-alpha"),
    );
    rec.probe.has_kvm = true;
    for (vivid, partial) in [(false, false), (true, false), (true, true), (false, false)] {
        rec.probe.vivid = vivid;
        rec.probe.vivid_partial_restore = partial;
        bridge.apply_snapshot(
            std::slice::from_ref(&rec),
            &mut table,
            &mut reservations,
            now,
        );
        let meta = table.host_meta[table.index_of(1).unwrap()];
        assert_eq!((meta.vivid, meta.vivid_partial_restore), (vivid, partial));
    }
}

#[test]
fn monotonic_lease_fencing_draining_and_departure_eviction() {
    let mut bridge = MembershipWorkerBridge::default();
    let mut table = WorkerTable::new();
    let mut reservations = ReservationTracker::new(0);
    let now = Instant::now();

    let loc1 = MembershipLocality::new("us-east-1", "us-east-1a", "vpc-alpha");
    let rec1 = sample_record(1, 2, true, WorkerStatus::Active, loc1.clone());
    assert!(bridge.apply_event(
        &MembershipEvent::WorkerJoined(rec1.clone()),
        &mut table,
        &mut reservations,
        now,
    ));
    let row = table.row_by_id(1).expect("worker 1 inserted");
    let expected_loc = membership_locality_to_worker_locality(&loc1);
    assert_eq!(row.locality(), expected_loc);
    assert!(row.is_reclaimable());
    assert!(!row.is_draining());
    assert_eq!(row.lease_term, 2);

    // Stale lower lease_term MUST be ignored completely!
    let stale_rec = sample_record(1, 1, false, WorkerStatus::Active, loc1.clone());
    assert!(!bridge.apply_event(
        &MembershipEvent::WorkerJoined(stale_rec),
        &mut table,
        &mut reservations,
        now,
    ));
    assert!(!bridge.apply_event(
        &MembershipEvent::WorkerDraining {
            worker_id: 1,
            lease_term: LeaseTerm(1),
            drain_until_ms: 5_000,
        },
        &mut table,
        &mut reservations,
        now,
    ));
    assert!(!bridge.apply_event(
        &MembershipEvent::WorkerDeparted {
            worker_id: 1,
            lease_term: LeaseTerm(1),
            reason: DepartureReason::LeaseExpired,
        },
        &mut table,
        &mut reservations,
        now,
    ));
    assert_eq!(bridge.stats().stale_events_ignored, 3);
    assert!(!table.row_by_id(1).unwrap().is_draining());

    // Record a pending reservation on worker 1.
    reservations.record(1, JobId::new(0, 10), 1000, 1024);
    assert_eq!(reservations.total_count(), 1);

    // Current lease_term WorkerDraining immediately cordons without evicting reservations.
    assert!(bridge.apply_event(
        &MembershipEvent::WorkerDraining {
            worker_id: 1,
            lease_term: LeaseTerm(2),
            drain_until_ms: 60_000,
        },
        &mut table,
        &mut reservations,
        now,
    ));
    assert!(table.row_by_id(1).unwrap().is_draining());
    assert_eq!(reservations.total_count(), 1);
    assert_eq!(bridge.stats().workers_draining, 1);

    // Duplicate WorkerDraining at the same lease_term MUST NOT double-count workers_draining.
    assert!(!bridge.apply_event(
        &MembershipEvent::WorkerDraining {
            worker_id: 1,
            lease_term: LeaseTerm(2),
            drain_until_ms: 60_000,
        },
        &mut table,
        &mut reservations,
        now,
    ));
    assert_eq!(bridge.stats().workers_draining, 1);

    // Replay of WorkerJoined(Active) at SAME lease_term=2 MUST NOT un-cordon or mutate state!
    assert!(!bridge.apply_event(
        &MembershipEvent::WorkerJoined(rec1),
        &mut table,
        &mut reservations,
        now,
    ));
    assert!(table.row_by_id(1).unwrap().is_draining());

    // Lease renewal at same lease_term extends deadline and keeps draining monotonic.
    let renew = RenewLeaseOutcome {
        worker_id: 1,
        lease_term: LeaseTerm(2),
        lease_renewal_seq: 1,
        lease_duration_ms: 60_000,
        fence_margin_ms: 5_000,
        status: WorkerStatus::Draining {
            drain_until_ms: 60_000,
        },
        raft_index: 5,
        leader_term: LeaderTerm(1),
    };
    assert!(bridge.apply_renew_outcome(
        &renew,
        &mut table,
        &mut reservations,
        now + Duration::from_secs(5),
    ));
    let deadline_after_renew = table.host_meta[table.index_of(1).unwrap()].lease_expires_at;
    assert!(table.row_by_id(1).unwrap().is_draining());
    assert_eq!(bridge.stats().workers_renewed, 1);

    // Replaying the EXACT same `(lease_term, lease_renewal_seq)` MUST NOT extend the
    // deadline or increment `workers_renewed`.
    assert!(!bridge.apply_renew_outcome(
        &renew,
        &mut table,
        &mut reservations,
        now + Duration::from_secs(20),
    ));
    assert_eq!(
        table.host_meta[table.index_of(1).unwrap()].lease_expires_at,
        deadline_after_renew
    );
    assert_eq!(bridge.stats().workers_renewed, 1);

    // WorkerDeparted immediately evicts worker and clears its pending reservations.
    assert!(bridge.apply_event(
        &MembershipEvent::WorkerDeparted {
            worker_id: 1,
            lease_term: LeaseTerm(2),
            reason: DepartureReason::CloudTerminated,
        },
        &mut table,
        &mut reservations,
        now,
    ));
    assert!(table.row_by_id(1).is_none());
    assert_eq!(reservations.total_count(), 0);

    // Rejoin with strictly higher lease_term=3 brings worker back cleanly and advances tracker.
    let rec_rejoin = sample_record(1, 3, true, WorkerStatus::Active, loc1);
    assert!(bridge.apply_event(
        &MembershipEvent::WorkerJoined(rec_rejoin),
        &mut table,
        &mut reservations,
        now,
    ));
    let row3 = table.row_by_id(1).expect("rejoined worker present");
    assert_eq!(row3.lease_term, 3);
    assert!(!row3.is_draining());
}

#[test]
fn snapshot_reconciliation_evicts_departed_and_updates_draining() {
    let mut bridge = MembershipWorkerBridge::default();
    let mut table = WorkerTable::new();
    let mut reservations = ReservationTracker::new(0);
    let now = Instant::now();

    let loc = MembershipLocality::new("1", "10", "100");
    assert_eq!(
        membership_locality_to_worker_locality(&loc),
        WorkerLocality {
            region_id: 1,
            az_id: 10,
            vpc_id: 100,
        }
    );

    let w1 = sample_record(1, 1, false, WorkerStatus::Active, loc.clone());
    let w2 = sample_record(2, 2, true, WorkerStatus::Active, loc.clone());
    bridge.apply_snapshot(&[w1, w2], &mut table, &mut reservations, now);
    assert_eq!(table.len(), 2);
    reservations.record(2, JobId::new(0, 7), 500, 512);

    // Snapshot after reconnect: w1 is now Draining, w2 departed while disconnected, w3 joined.
    let w1_draining = sample_record(
        1,
        1,
        false,
        WorkerStatus::Draining {
            drain_until_ms: 30_000,
        },
        loc.clone(),
    );
    let w3 = sample_record(3, 3, false, WorkerStatus::Active, loc);
    let summary = bridge.apply_snapshot(&[w1_draining, w3], &mut table, &mut reservations, now);
    assert_eq!(summary.upserted, 2);
    assert_eq!(summary.evicted, 1);

    assert!(table.row_by_id(1).unwrap().is_draining());
    assert!(table.row_by_id(2).is_none());
    assert_eq!(reservations.total_count(), 0);
    assert!(!table.row_by_id(3).unwrap().is_draining());
}

#[test]
fn subscribe_before_snapshot_departed_worker_never_resurrects() {
    // Reproduces the subscribe-before-snapshot race window:
    // 1. Worker 9 joins at lease_term=5 and immediately departs at lease_term=5
    //    BEFORE the bridge takes its initial `include_departed = true` snapshot.
    // 2. Snapshot contains Worker 9 as Departed(lease_term=5).
    // 3. The queued `WorkerJoined(w=9, lt=5)` and `WorkerDeparted(w=9, lt=5)` arrive
    //    from the event stream.
    // Worker 9 MUST NEVER resurrect into WorkerTable and MUST NOT fire spurious
    // `on_worker_synced` or `on_worker_departed` callbacks.
    let mut bridge = MembershipWorkerBridge::default();
    let sink = Arc::new(RecordingSink::new());
    let stop = AtomicBool::new(false);
    let now = Instant::now();
    let loc = MembershipLocality::new("us-east-1", "us-east-1a", "vpc-1");

    let departed_snap = sample_record(
        9,
        5,
        true,
        WorkerStatus::Departed {
            reason: DepartureReason::CloudTerminated,
        },
        loc.clone(),
    );
    apply_snapshot_to_sink(&mut bridge, &[departed_snap], &sink, now, &stop);
    assert_eq!(bridge.stats().workers_departed, 0);
    assert!(sink.departed.lock().unwrap().is_empty());
    assert!(sink.synced.lock().unwrap().is_empty());
    assert!(sink.tables.lock().unwrap().0.row_by_id(9).is_none());

    // Queued WorkerJoined(lt=5) from before snapshot must be fenced out cleanly.
    let queued_join = sample_record(9, 5, true, WorkerStatus::Active, loc);
    apply_event_to_sink(
        &mut bridge,
        &MembershipEvent::WorkerJoined(queued_join),
        &sink,
        now + Duration::from_millis(5),
        &stop,
    );
    assert!(sink.tables.lock().unwrap().0.row_by_id(9).is_none());
    assert!(sink.synced.lock().unwrap().is_empty());
    assert_eq!(bridge.stats().stale_events_ignored, 1);

    // Queued WorkerDeparted(lt=5) is an idempotent no-op.
    apply_event_to_sink(
        &mut bridge,
        &MembershipEvent::WorkerDeparted {
            worker_id: 9,
            lease_term: LeaseTerm(5),
            reason: DepartureReason::CloudTerminated,
        },
        &sink,
        now + Duration::from_millis(6),
        &stop,
    );
    assert!(sink.tables.lock().unwrap().0.row_by_id(9).is_none());
    assert!(sink.departed.lock().unwrap().is_empty());
    assert_eq!(bridge.stats().workers_departed, 0);
}

#[test]
fn sink_deltas_never_extend_unrenewed_leases_or_emit_stale_callbacks() {
    let mut bridge = MembershipWorkerBridge::default();
    let sink = Arc::new(RecordingSink::new());
    let stop = AtomicBool::new(false);
    let t0 = Instant::now();
    let loc = MembershipLocality::new("us-west-2", "us-west-2a", "vpc-2");

    let mut w1 = sample_record(1, 1, false, WorkerStatus::Active, loc.clone());
    apply_snapshot_to_sink(&mut bridge, &[w1.clone()], &sink, t0, &stop);
    assert_eq!(sink.synced.lock().unwrap().len(), 1);
    let initial_deadline = sink.synced.lock().unwrap()[0].2;

    // Periodic snapshot refresh 10s later with UNCHANGED `(lease_term, lease_renewal_seq)`
    // MUST emit ZERO sink callbacks and NEVER extend `lease_expires_at`!
    apply_snapshot_to_sink(
        &mut bridge,
        &[w1.clone()],
        &sink,
        t0 + Duration::from_secs(10),
        &stop,
    );
    assert_eq!(sink.synced.lock().unwrap().len(), 1);
    {
        let g = sink.tables.lock().unwrap();
        let idx = g.0.index_of(1).unwrap();
        assert_eq!(g.0.host_meta[idx].lease_expires_at, initial_deadline);
    }

    // Metadata-only change without renewal preserves original `lease_expires_at`.
    w1.locality = MembershipLocality::new("us-west-2", "us-west-2b", "vpc-2");
    apply_snapshot_to_sink(
        &mut bridge,
        &[w1.clone()],
        &sink,
        t0 + Duration::from_secs(12),
        &stop,
    );
    assert_eq!(sink.synced.lock().unwrap().len(), 2);
    assert_eq!(sink.synced.lock().unwrap()[1].2, initial_deadline);

    // Actual lease renewal (`lease_renewal_seq` bumped) advances `lease_expires_at`!
    w1.lease_renewal_seq = 1;
    let t_renew = t0 + Duration::from_secs(15);
    apply_snapshot_to_sink(&mut bridge, &[w1.clone()], &sink, t_renew, &stop);
    assert_eq!(sink.synced.lock().unwrap().len(), 3);
    let renewed_deadline = sink.synced.lock().unwrap()[2].2;
    assert!(renewed_deadline > initial_deadline);
    {
        let g = sink.tables.lock().unwrap();
        let idx = g.0.index_of(1).unwrap();
        assert_eq!(g.0.host_meta[idx].lease_expires_at, renewed_deadline);
    }

    // `WorkerJoined` carrying a `Departed` status must route to `on_worker_departed`,
    // NEVER `on_worker_synced`!
    let mut departed_join = w1;
    departed_join.status = WorkerStatus::Departed {
        reason: DepartureReason::LeaseExpired,
    };
    apply_event_to_sink(
        &mut bridge,
        &MembershipEvent::WorkerJoined(departed_join),
        &sink,
        t0 + Duration::from_secs(16),
        &stop,
    );
    assert_eq!(sink.synced.lock().unwrap().len(), 3);
    assert_eq!(sink.departed.lock().unwrap().len(), 1);
    assert_eq!(sink.departed.lock().unwrap()[0], (1, LeaseTerm(1)));
    assert!(sink.tables.lock().unwrap().0.row_by_id(1).is_none());
}

#[test]
fn live_bridge_observes_renewals_and_expires_unrenewed_short_leases() {
    let bound = MembershipNode::bind_ephemeral().expect("bind raft");
    let cluster_cfg = ClusterConfig::voters_only(vec![(1, bound.addr)]);
    let raft_cfg = RaftConfig::new(1, cluster_cfg, WalDurability::InMemory, None);
    let mb_cfg = MembershipConfig {
        lease_duration_ms: 400,
        fence_margin_ms: 50,
        sweep_interval: Duration::from_millis(25),
        ..MembershipConfig::default()
    };
    let node = Arc::new(MembershipNode::spawn(mb_cfg, raft_cfg, Some(bound)).expect("spawn C0"));
    let dl = Instant::now() + Duration::from_secs(5);
    while !node.is_leader() && Instant::now() < dl {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(node.is_leader());

    let server = MembershipServer::bind_ephemeral(Arc::clone(&node)).expect("bind server");
    let table = Arc::new(Mutex::new(WorkerTable::new()));
    let reservations = Arc::new(Mutex::new(ReservationTracker::new(0)));

    let handle = MembershipWorkerBridge::spawn_for_tables(
        MembershipBridgeConfig::tcp(vec![server.local_addr()]),
        Arc::clone(&table),
        Arc::clone(&reservations),
    )
    .expect("spawn bridge");

    let wait_dl = Instant::now() + Duration::from_secs(5);
    while !handle.is_connected() && Instant::now() < wait_dl {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(handle.is_connected());

    let mk_join = |id: &str, port: u16| JoinRequest {
        min_protocol_version: PROTOCOL_VERSION,
        max_protocol_version: PROTOCOL_VERSION,
        identity: id.into(),
        listen_addr: format!("127.0.0.1:{port}"),
        tunnel_addr: String::new(),
        probe: HostProbe {
            arch: HostArch::X86_64,
            cpu_feature_fingerprint: [0x11; 32],
            total_memory_mib: 8_192,
            total_cpu_millis: 4_000,
            has_kvm: true,
            vivid: false,
            vivid_partial_restore: false,
            reclaimable: false,
            reclaim_notice_ms: 0,
            gpu_count: 0,
            kernel_major: 6,
            kernel_minor: 18,
            page_size_bytes: 4096,
            user_va_bits: 47,
            warden_build_digest: [0x22; 32],
            gpu_topology: rvisor_protocol::GpuTopologySummary::default(),
            gpu_classes: Vec::new(),
            vivid_machine_view_digest: [0; 32],
            vivid_cpu_tags: Vec::new(),
        },
    };
    let loc = MembershipLocality::new("us-east-1", "us-east-1a", "vpc-renew");
    let w_renew = node
        .join_with_locality(mk_join("renewing-w", 49_001), loc.clone())
        .expect("join renewing");
    let w_expire = node
        .join_with_locality(mk_join("expiring-w", 49_002), loc)
        .expect("join expiring");

    let wid_renew = w_renew.record.worker_id;
    let lt_renew = w_renew.record.lease_term;
    let wid_expire = w_expire.record.worker_id;

    let wait_both = Instant::now() + Duration::from_secs(5);
    while Instant::now() < wait_both {
        let t = table.lock().unwrap();
        if t.row_by_id(wid_renew).is_some() && t.row_by_id(wid_expire).is_some() {
            break;
        }
        drop(t);
        thread::sleep(Duration::from_millis(5));
    }
    assert!(table.lock().unwrap().row_by_id(wid_renew).is_some());
    assert!(table.lock().unwrap().row_by_id(wid_expire).is_some());

    // Renew `wid_renew` continuously for > 950ms (> 2.3x its 400ms lease TTL) while
    // letting `wid_expire` lapse unrenewed!
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(950) {
        node.renew_lease(wid_renew, lt_renew, false, 0)
            .expect("renew healthy worker");
        {
            let t = table.lock().unwrap();
            let idx = t
                .index_of(wid_renew)
                .expect("renewing worker must remain in WorkerTable throughout");
            assert!(
                t.host_meta[idx].lease_expires_at > Instant::now(),
                "renewing worker lease_expires_at must stay live across >2x TTL"
            );
        }
        thread::sleep(Duration::from_millis(100));
    }

    // Wait briefly for `wid_expire` to be evicted by C0 sweep.
    let exp_dl = Instant::now() + Duration::from_secs(3);
    while table.lock().unwrap().row_by_id(wid_expire).is_some() && Instant::now() < exp_dl {
        let _ = node.renew_lease(wid_renew, lt_renew, false, 0);
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        table.lock().unwrap().row_by_id(wid_expire).is_none(),
        "non-renewing worker must expire and be evicted"
    );
    {
        let t = table.lock().unwrap();
        let idx = t
            .index_of(wid_renew)
            .expect("renewing worker must remain present");
        assert!(t.host_meta[idx].lease_expires_at > Instant::now());
    }
    assert!(
        handle.stats().workers_renewed >= 2,
        "bridge must observe periodic C0 renewals: {:?}",
        handle.stats()
    );

    let shutdown_start = Instant::now();
    handle.shutdown();
    assert!(
        shutdown_start.elapsed() < Duration::from_secs(1),
        "bridge shutdown must return promptly"
    );
    server.shutdown();
    node.shutdown();
}

#[test]
fn cordoned_worker_stops_new_placements_and_uncordon_readmits_without_eviction() {
    let mut bridge = MembershipWorkerBridge::default();
    let sink = Arc::new(RecordingSink::new());
    let stop = AtomicBool::new(false);
    let now = Instant::now();
    let loc = MembershipLocality::new("us-east-1", "us-east-1a", "vpc-1");

    // 1. Join worker -> Active and eligible for placement.
    let rec = sample_record(10, 2, false, WorkerStatus::Active, loc.clone());
    apply_event_to_sink(
        &mut bridge,
        &MembershipEvent::WorkerJoined(rec.clone()),
        &sink,
        now,
        &stop,
    );
    {
        let g = sink.tables.lock().unwrap();
        let row = g.0.row_by_id(10).expect("worker present");
        assert!(!row.is_draining());
        assert!(
            g.0.host_meta[g.0.index_of(10).unwrap()]
                .passes_host_liveness_and_guardrails(row.is_draining(), now)
        );
    }

    // 2. WorkerCordoned -> stops new placements WITHOUT removing worker or firing draining hook.
    apply_event_to_sink(
        &mut bridge,
        &MembershipEvent::WorkerCordoned {
            worker_id: 10,
            lease_term: LeaseTerm(2),
        },
        &sink,
        now + Duration::from_millis(5),
        &stop,
    );
    {
        let g = sink.tables.lock().unwrap();
        let row =
            g.0.row_by_id(10)
                .expect("cordoned worker must remain in table");
        assert!(
            row.is_draining(),
            "cordoned worker must block new placements"
        );
        assert!(
            !g.0.host_meta[g.0.index_of(10).unwrap()]
                .passes_host_liveness_and_guardrails(row.is_draining(), now)
        );
    }
    assert_eq!(bridge.stats().workers_draining, 0);
    assert_eq!(bridge.stats().workers_departed, 0);
    assert!(sink.draining.lock().unwrap().is_empty());
    assert!(sink.departed.lock().unwrap().is_empty());

    // Queued pre-cordon WorkerJoined(Active) for the same lease_term must NOT uncordon it.
    apply_event_to_sink(
        &mut bridge,
        &MembershipEvent::WorkerJoined(rec.clone()),
        &sink,
        now + Duration::from_millis(6),
        &stop,
    );
    assert!(
        sink.tables
            .lock()
            .unwrap()
            .0
            .row_by_id(10)
            .unwrap()
            .is_draining()
    );

    // 3. WorkerUncordoned -> restores Active so worker immediately accepts new placements.
    apply_event_to_sink(
        &mut bridge,
        &MembershipEvent::WorkerUncordoned {
            worker_id: 10,
            lease_term: LeaseTerm(2),
        },
        &sink,
        now + Duration::from_millis(10),
        &stop,
    );
    {
        let g = sink.tables.lock().unwrap();
        let row = g.0.row_by_id(10).expect("uncordoned worker present");
        assert!(
            !row.is_draining(),
            "uncordoned worker must accept new placements again"
        );
        assert!(
            g.0.host_meta[g.0.index_of(10).unwrap()]
                .passes_host_liveness_and_guardrails(row.is_draining(), now)
        );
    }

    // 4. Authoritative snapshot can transition Active -> Cordoned -> Active.
    let mut snap_rec = rec.clone();
    snap_rec.status = WorkerStatus::Cordoned;
    apply_snapshot_to_sink(
        &mut bridge,
        &[snap_rec],
        &sink,
        now + Duration::from_millis(15),
        &stop,
    );
    assert!(
        sink.tables
            .lock()
            .unwrap()
            .0
            .row_by_id(10)
            .unwrap()
            .is_draining()
    );
    assert_eq!(bridge.stats().workers_draining, 0);

    apply_snapshot_to_sink(
        &mut bridge,
        &[rec],
        &sink,
        now + Duration::from_millis(20),
        &stop,
    );
    assert!(
        !sink
            .tables
            .lock()
            .unwrap()
            .0
            .row_by_id(10)
            .unwrap()
            .is_draining()
    );

    // 5. Cordoned -> Draining fires draining hook, and subsequent Uncordoned is rejected as stale.
    apply_event_to_sink(
        &mut bridge,
        &MembershipEvent::WorkerCordoned {
            worker_id: 10,
            lease_term: LeaseTerm(2),
        },
        &sink,
        now + Duration::from_millis(25),
        &stop,
    );
    apply_event_to_sink(
        &mut bridge,
        &MembershipEvent::WorkerDraining {
            worker_id: 10,
            lease_term: LeaseTerm(2),
            drain_until_ms: 60_000,
        },
        &sink,
        now + Duration::from_millis(30),
        &stop,
    );
    assert_eq!(bridge.stats().workers_draining, 1);
    assert_eq!(sink.draining.lock().unwrap().len(), 1);

    let stale_before = bridge.stats().stale_events_ignored;
    apply_event_to_sink(
        &mut bridge,
        &MembershipEvent::WorkerUncordoned {
            worker_id: 10,
            lease_term: LeaseTerm(2),
        },
        &sink,
        now + Duration::from_millis(35),
        &stop,
    );
    assert_eq!(bridge.stats().stale_events_ignored, stale_before + 1);
    assert!(
        sink.tables
            .lock()
            .unwrap()
            .0
            .row_by_id(10)
            .unwrap()
            .is_draining(),
        "draining worker must never be uncordoned back to Active"
    );
}
