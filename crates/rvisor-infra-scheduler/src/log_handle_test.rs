use super::*;

#[test]
fn remote_error_classification_is_strictly_anchored() {
    assert!(matches!(
        classify_remote_placement_error("job job-0000000000000005 is not live".into()),
        PlacementAppendResult::JobNotLive(_)
    ));
    assert!(matches!(
        classify_remote_placement_error("job job-0000000000000005 not found".into()),
        PlacementAppendResult::JobNotLive(_)
    ));
    // Unanchored error mentioning "not found" must NOT be misclassified as JobNotLive.
    assert!(matches!(
        classify_remote_placement_error("io error: file not found".into()),
        PlacementAppendResult::Error(_)
    ));
    assert!(matches!(
        classify_remote_placement_error(
            "stale placement epoch for job-0000000000000001: expected >= 7, got 3".into()
        ),
        PlacementAppendResult::StaleEpoch {
            expected_min: Some(PlacementEpoch(7)),
            ..
        }
    ));
}

/// Each write the handle wraps reaches the timer under its own name. The timer here reports
/// every call that takes any time at all, and a call is repeated until its line shows.
#[test]
fn every_wrapped_write_is_timed_under_its_name() {
    use rvisor_infra_log::ShardLog;
    use rvisor_protocol::{Attempt, ExitReason, HostArch, LeaseTerm, RECORD_VERSION};

    let lines = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink_lines = Arc::clone(&lines);
    let handle =
        LogHandle::embedded_log(SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1))))
            .reporting_every_write_to(Arc::new(move |line: &str| {
                sink_lines.lock().unwrap().push(line.to_owned())
            }));
    let job_id = JobId::new(0, 1);
    let exit = |job_id| ExitRecord {
        record_version: RECORD_VERSION,
        job_id,
        reason: ExitReason::Exited,
        worker_id: 7,
        epoch: PlacementEpoch(1),
        attempt: Attempt(1),
        exit_code: 0,
        exited_at_unix_ms: 1,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    let calls: [(&str, &dyn Fn()); 6] = [
        ("append_placements", &|| {
            let record =
                PlacementRecord::assigned(job_id, 7, Attempt(1), PlacementEpoch(1), 0, 0, 1);
            let _ = handle.append_placements(vec![(LeaderTerm(1), record)]);
        }),
        ("append_exit", &|| {
            let _ = handle.submit_exit(LeaderTerm(1), exit(job_id), None).wait();
        }),
        ("append_exits", &|| {
            let exits = [(); 2].map(|()| handle.submit_exit(LeaderTerm(1), exit(job_id), None));
            let _ = exits.map(ExitWrite::waiter(2));
        }),
        ("report_ready", &|| {
            let report = ReadyReport {
                job_id,
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
                ready: true,
                control_endpoint: String::new(),
                error_code: 0,
                error_message: String::new(),
            };
            handle.report_ready(report).unwrap();
        }),
        ("register_worker", &|| {
            let worker = WorkerSummary {
                worker_id: 7,
                identity: String::new(),
                spiffe_uri: String::new(),
                listen_addr: String::new(),
                tunnel_addr: String::new(),
                arch: HostArch::Arm64,
                lease_term: LeaseTerm(1),
                total_cpu_millis: 0,
                free_cpu_millis: 0,
                total_memory_mib: 0,
                free_memory_mib: 0,
                reclaimable: false,
                draining: false,
                active_jobs: 0,
            };
            handle.register_worker(worker).unwrap();
        }),
        ("unregister_worker", &|| {
            handle.unregister_worker(7).unwrap()
        }),
    ];
    for (name, call) in calls {
        let expected = format!("rvisor-infra-scheduler: slow log write {name}: ");
        let seen = (0..1_000).any(|_| {
            call();
            let lines = lines.lock().unwrap();
            lines.iter().any(|line| line.starts_with(&expected))
        });
        assert!(seen, "no line for {name}: {:?}", lines.lock().unwrap());
    }
}

/// A remote log takes placements one RPC at a time, and each RPC is timed by itself: three
/// records give three lines, none for the batch.
#[test]
fn remote_placements_are_timed_one_rpc_at_a_time() {
    use rvisor_infra_log::{LogServer, ShardLog};
    use rvisor_protocol::Attempt;

    let server = LogServer::bind(
        "127.0.0.1:0",
        SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1))),
    )
    .unwrap();
    let (remote, _) = RemoteLogHandle::connect(&server.local_addr().to_string()).unwrap();
    let lines = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink_lines = Arc::clone(&lines);
    let handle = LogHandle::remote(remote).reporting_every_write_to(Arc::new(move |line: &str| {
        sink_lines.lock().unwrap().push(line.to_owned())
    }));
    let items = (1..=3)
        .map(|seq| {
            let record = PlacementRecord::assigned(
                JobId::new(0, seq),
                7,
                Attempt(1),
                PlacementEpoch(1),
                0,
                0,
                1,
            );
            (LeaderTerm(1), record)
        })
        .collect();
    assert_eq!(handle.append_placements(items).len(), 3);
    let lines = lines.lock().unwrap();
    assert_eq!(lines.len(), 3, "{lines:?}");
    for line in lines.iter() {
        assert!(
            line.starts_with("rvisor-infra-scheduler: slow log write append_placement: "),
            "{line}"
        );
    }
}

#[test]
fn with_diagnostics_installs_sink_on_embedded_shard_log() {
    use rvisor_infra_log::ShardLog;

    let shared = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    assert!(!shared.has_diagnostic_sink());
    let (diagnostics, _rx) = Diagnostics::channel();
    let handle = LogHandle::embedded_log(shared.clone()).with_diagnostics(diagnostics);
    assert!(shared.has_diagnostic_sink());
    assert!(handle.embedded().unwrap().has_diagnostic_sink());
}
