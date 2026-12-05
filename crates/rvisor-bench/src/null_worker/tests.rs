use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{
    BlobId, FrameHeader, JobId, JobLimits, JobRuntime, JoinResponse, LeaderTerm,
    LeaseRenewResponse, LeaseTerm, PlacementEpoch, SpawnBatch, SpawnItem, SpawnMode, SpawnSource,
    TerminateRequest, TerminateStatus, WorkerMessage,
};

use super::runner::{log_diagnostics, run_null_worker_with_stderr, stop_outcome, write_frame};
use super::*;

pub(super) fn make_state(cfg: NullWorkerConfig) -> NullWorkerState {
    let join = JoinResponse {
        negotiated_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
        worker_id: 7,
        lease_term: LeaseTerm(3),
        lease_duration_ms: 30_000,
        fence_margin_ms: 5_000,
        tunnel_key: [0; 32],
        telemetry_interval_ms: 500,
    };
    NullWorkerState::new(cfg, "127.0.0.1:9000".to_owned(), &join).unwrap()
}

pub(super) fn sample_item(req_byte: u8, seq: u64, attempt: u32, cpu: u32, mem: u32) -> SpawnItem {
    SpawnItem {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        request_id: [req_byte; 16],
        job_id: JobId::new(0, seq),
        attempt: Attempt(attempt),
        epoch: PlacementEpoch(1),
        source: SpawnSource::Manifest {
            manifest: BlobId::ZERO,
            spec: BlobId::ZERO,
        },
        mode: SpawnMode::Clone,
        runtime: JobRuntime::Warden,
        limits: JobLimits {
            cpu_millis: cpu,
            memory_mib: mem,
        },
        deadline_unix_ms: 4_000_000_000_000,
        tenant_id: 0,
        environment_id: 0,
        mesh_ids: [0; 4],
        sealed_secrets: Vec::new(),
        vivid_cpu_tag: None,
    }
}

pub(super) fn hdr(corr: u64) -> FrameHeader {
    FrameHeader {
        version: 1,
        msg_type: 0,
        payload_len: 0,
        correlation_id: corr,
    }
}

// One admitted job at epoch 1, with a 25,000 ms fenced window.
fn active_job() -> (NullWorkerState, TerminateRequest, Instant) {
    let mut st = make_state(NullWorkerConfig::default());
    let now = st.lease_granted_at();
    let item = sample_item(1, 1, 1, 100, 64);
    let req = TerminateRequest {
        job_id: item.job_id,
        epoch: item.epoch,
        lease_term: LeaseTerm(3),
        leader_term: LeaderTerm(8),
        grace_ms: 0,
    };
    st.handle_spawn_batch(
        1,
        SpawnBatch {
            leader_term: req.leader_term,
            lease_term: req.lease_term,
            items: vec![item],
        },
        now,
        0,
        &mut Vec::new(),
    );
    assert_eq!(st.active_count(), 1);
    (st, req, now)
}

fn check_stale(
    st: &mut NullWorkerState,
    req: TerminateRequest,
    now: Instant,
    reason: StaleReason,
    fields: &str,
) {
    let mut out = Vec::new();
    st.handle_terminate(2, req, now, 0, &mut out);
    assert!(
        matches!(&out[..], [OutboundFrame { message: WorkerMessage::TerminateResponse(r), .. }] if r.status == TerminateStatus::StaleTerm)
    );
    assert_eq!(st.diagnostics.refusals[reason as usize], 1);
    assert_eq!(
        st.diagnostics.lines.pop().unwrap(),
        format!(
            "refused op=terminate reason={reason:?} count=1 {}",
            fields.replace("{job}", &req.job_id.to_string())
        )
    );
}

#[test]
fn records_self_fenced_terminate() {
    let (mut st, req, now) = active_job();
    st.poll_timers(now + Duration::from_millis(25_000), &mut Vec::new());
    check_stale(
        &mut st,
        req,
        now + Duration::from_millis(25_014),
        StaleReason::SelfFenced,
        "request_lease=3 worker_lease=3 request_leader=8 highest_leader=8 job={job} request_epoch=1 job_epoch=- expired=true expired_ms=14 self_fenced=true",
    );
}

#[test]
fn records_mismatched_lease_term() {
    let (mut st, mut req, now) = active_job();
    req.lease_term = LeaseTerm(2);
    req.leader_term = LeaderTerm(9);
    check_stale(
        &mut st,
        req,
        now,
        StaleReason::LeaseTerm,
        "request_lease=2 worker_lease=3 request_leader=9 highest_leader=8 job={job} request_epoch=1 job_epoch=1 expired=false expired_ms=0 self_fenced=false",
    );
}

#[test]
fn records_expired_lease_before_timer_fences() {
    let (mut st, req, now) = active_job();
    check_stale(
        &mut st,
        req,
        now + Duration::from_millis(25_012),
        StaleReason::LeaseExpired,
        "request_lease=3 worker_lease=3 request_leader=8 highest_leader=8 job={job} request_epoch=1 job_epoch=1 expired=true expired_ms=12 self_fenced=false",
    );
}

#[test]
fn records_old_leader_term() {
    let (mut st, mut req, now) = active_job();
    req.leader_term = LeaderTerm(7);
    check_stale(
        &mut st,
        req,
        now,
        StaleReason::LeaderTerm,
        "request_lease=3 worker_lease=3 request_leader=7 highest_leader=8 job={job} request_epoch=1 job_epoch=1 expired=false expired_ms=0 self_fenced=false",
    );
}

#[test]
fn records_active_and_exited_epoch_mismatches() {
    for exited in [false, true] {
        let (mut st, mut req, now) = active_job();
        if exited {
            st.handle_terminate(1, req, now, 0, &mut Vec::new());
        }
        req.epoch = PlacementEpoch(0);
        check_stale(
            &mut st,
            req,
            now,
            StaleReason::PlacementEpoch,
            "request_lease=3 worker_lease=3 request_leader=8 highest_leader=8 job={job} request_epoch=0 job_epoch=1 expired=false expired_ms=0 self_fenced=false",
        );
    }
}

#[test]
fn samples_first_five_per_reason_across_batches_and_terminates() {
    let (mut st, mut req, now) = active_job();
    req.leader_term = LeaderTerm(7);
    for _ in 0..4 {
        st.handle_terminate(1, req, now, 0, &mut Vec::new());
    }
    for _ in 0..10 {
        st.handle_spawn_batch(
            2,
            SpawnBatch {
                leader_term: req.leader_term,
                lease_term: req.lease_term,
                items: vec![sample_item(1, 1, 1, 100, 64), sample_item(2, 2, 1, 100, 64)],
            },
            now,
            0,
            &mut Vec::new(),
        );
    }
    assert_eq!(
        st.diagnostics.refusals[StaleReason::LeaderTerm as usize],
        14
    );
    assert_eq!(st.diagnostics.lines.len(), 5);
    assert_eq!(
        st.diagnostics.lines[4],
        format!(
            "refused op=spawn_batch reason=LeaderTerm count=5 request_lease=3 worker_lease=3 request_leader=7 highest_leader=8 job={} request_epoch=1 job_epoch=1 expired=false expired_ms=0 self_fenced=false",
            req.job_id
        )
    );
    req.lease_term = LeaseTerm(2);
    st.handle_terminate(1, req, now, 0, &mut Vec::new());
    assert_eq!(st.diagnostics.lines.len(), 6);
    assert_eq!(st.diagnostics.refusals[StaleReason::LeaseTerm as usize], 1);
}

#[test]
fn self_fence_records_last_grant_renewals_and_dropped_jobs_once() {
    let (mut st, _, now) = active_job();
    for ms in [12_500, 14_500, 25_012, 26_000] {
        st.poll_timers(now + Duration::from_millis(ms), &mut Vec::new());
    }
    assert_eq!(
        st.diagnostics.lines,
        [
            "self_fence cause=lease_expired grant_age_ms=25012 pending_renewals=2 last_renew_ago_ms=10512 dropped_jobs=1 inbound_wait_ms=0 inbound_backlog=0 sent_frames=0"
        ]
    );
}

#[test]
fn self_fence_after_grant_reports_age_of_latest_renewal_sent() {
    let mut st = make_state(NullWorkerConfig::default());
    let now = st.lease_granted_at();
    let mut out = Vec::new();
    for ms in [12_500, 14_500] {
        st.poll_timers(now + Duration::from_millis(ms), &mut out);
    }
    assert_eq!(out.len(), 2);
    st.handle_lease_renew_response(
        out[0].correlation_id,
        LeaseRenewResponse {
            worker_id: st.worker_id,
            lease_term: st.lease_term,
            lease_duration_ms: 3_000,
            fence_margin_ms: 500,
            accepted: true,
        },
        now + Duration::from_millis(14_600),
    );
    assert!(!st.is_self_fenced());
    out.clear();
    st.note_inbound(Duration::from_millis(1_234), 7);
    st.sent_frames = 3;
    st.poll_timers(now + Duration::from_millis(15_010), &mut out);
    assert!(out.is_empty());
    assert_eq!(
        st.diagnostics.lines,
        [
            "self_fence cause=lease_expired grant_age_ms=2510 pending_renewals=1 last_renew_ago_ms=510 dropped_jobs=0 inbound_wait_ms=1234 inbound_backlog=7 sent_frames=3"
        ]
    );
}

#[test]
fn exit_totals_count_all_events_beyond_the_renewal_sample_limit() {
    let (mut st, req, now) = active_job();
    let mut resp = LeaseRenewResponse {
        worker_id: st.worker_id,
        lease_term: st.lease_term,
        lease_duration_ms: st.lease_duration_ms,
        fence_margin_ms: st.fence_margin_ms,
        accepted: true,
    };
    let fenced = now + Duration::from_millis(25_000);
    st.poll_timers(fenced, &mut Vec::new());
    st.handle_terminate(1, req, fenced, 0, &mut Vec::new());
    st.note_inbound(Duration::from_millis(13), 5);
    st.sent_frames = 8;
    for id in 0..40 {
        st.handle_lease_renew_response(id, resp, fenced);
    }
    resp.worker_id += 1;
    for id in 0..8 {
        st.handle_lease_renew_response(id, resp, fenced);
    }
    let mut stderr = Vec::new();
    log_diagnostics(&mut stderr, &mut st, Duration::ZERO);
    let samples = String::from_utf8(stderr).unwrap();
    for reason in ["self_fenced", "wrong_worker"] {
        let ids: Vec<_> = samples
            .lines()
            .filter(|line| line.contains(&format!("renewal reason={reason} ")))
            .map(|line| {
                assert!(
                    line.ends_with(" inbound_wait_ms=13 inbound_backlog=5 sent_frames=8"),
                    "{line}"
                );
                line.split_once("correlation_id=")
                    .unwrap()
                    .1
                    .split_whitespace()
                    .next()
                    .unwrap()
            })
            .collect();
        assert_eq!(ids, ["0", "1", "2", "3", "4"]);
    }
    st.handle_lease_renew_response(8, resp, fenced);
    assert!(st.diagnostics.lines.is_empty());
    let mut totals = Vec::new();
    st.diagnostics
        .log_totals(&mut totals, st.worker_id, Duration::ZERO);
    assert_eq!(
        String::from_utf8(totals).unwrap(),
        concat!(
            "null-worker 7: t_ms=0 refusals SelfFenced=1 LeaseTerm=0 LeaseExpired=0 LeaderTerm=0 PlacementEpoch=0\n",
            "null-worker 7: t_ms=0 diagnostics renewal_wrong_worker=9 renewal_self_fenced=40 renewal_unknown_correlation=0 renewal_refused=0 renewal_stale_term=0 renewal_invalid_window=0 dropped_lines=0\n",
        )
    );
}

#[test]
fn repeated_term_changes_are_bounded_until_drain() {
    let mut st = make_state(NullWorkerConfig::default());
    let mut out = Vec::new();
    for _ in 0..MAX_DIAGNOSTIC_LINES + 3 {
        let sent = st.lease_granted_at() + Duration::from_millis(12_500);
        st.poll_timers(sent, &mut out);
        st.handle_lease_renew_response(
            out.pop().unwrap().correlation_id,
            LeaseRenewResponse {
                worker_id: st.worker_id,
                lease_term: LeaseTerm(st.lease_term.0 + 1),
                lease_duration_ms: st.lease_duration_ms,
                fence_margin_ms: st.fence_margin_ms,
                accepted: true,
            },
            sent,
        );
    }
    assert_eq!(st.diagnostics.lines.len(), MAX_DIAGNOSTIC_LINES);
    assert_eq!(st.diagnostics.lines[0], "lease_term old=3 new=4");
    log_diagnostics(&mut io::sink(), &mut st, Duration::ZERO);
    let expired = st.lease_granted_at() + Duration::from_millis(25_000);
    st.poll_timers(expired, &mut out);
    assert_eq!(st.diagnostics.lines.len(), 1);
    assert!(st.diagnostics.lines[0].starts_with("self_fence "));
    let mut totals = Vec::new();
    st.diagnostics
        .log_totals(&mut totals, st.worker_id, Duration::ZERO);
    assert!(totals.ends_with(b" dropped_lines=3\n"));
}

fn accept_worker(listener: &TcpListener) -> TcpStream {
    use rustix::event::{PollFd, PollFlags, poll};

    let timeout = Duration::from_secs(5);
    let mut fds = [PollFd::new(listener, PollFlags::IN)];
    assert_eq!(
        poll(&mut fds, Some(&timeout.try_into().unwrap())).unwrap(),
        1,
        "join timed out"
    );
    let (stream, _) = listener.accept().unwrap();
    stream.set_read_timeout(Some(timeout)).unwrap();
    stream.set_write_timeout(Some(timeout)).unwrap();
    stream
}

fn accept_worker_join(cp: &mut TcpStream) {
    let (join, _) = read_frame_or_eof(cp).unwrap().unwrap();
    write_frame(
        cp,
        join.correlation_id,
        &WorkerMessage::JoinResponse(JoinResponse {
            negotiated_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
            worker_id: 7,
            lease_term: LeaseTerm(3),
            lease_duration_ms: 86_400_000,
            fence_margin_ms: 500,
            tunnel_key: [0; 32],
            telemetry_interval_ms: 500,
        }),
    )
    .unwrap();
}

#[test]
fn stale_reply_arrives_before_stderr_and_clean_exit_reports_its_total() {
    // The join line passes. The stale refusal line blocks until the peer opens the gate.
    struct GatedStderr {
        bytes: Vec<u8>,
        release: Option<mpsc::Receiver<()>>,
    }

    impl Write for GatedStderr {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.bytes.ends_with(b"\n")
                && let Some(release) = self.release.take()
            {
                let _ = release.recv();
            }
            self.bytes.write(buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (release, gate) = mpsc::channel::<()>();
    let (reader_done, drained) = mpsc::channel();
    const QUEUED: Duration = Duration::from_millis(2);
    let worker = thread::spawn(move || {
        let mut stderr = GatedStderr {
            bytes: Vec::new(),
            release: Some(gate),
        };
        let result = run_null_worker_with_stderr(
            NullWorkerConfig {
                control_plane: addr.to_string(),
                startup_delay: Duration::from_millis(1),
                ..NullWorkerConfig::default()
            },
            &mut stderr,
            || Ok(Arc::default()),
            move || {
                let _ = reader_done.send(());
            },
        );
        (result, String::from_utf8(stderr.bytes).unwrap())
    });
    let peer = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut cp = accept_worker(&listener);
        accept_worker_join(&mut cp);
        let mut received = 0;
        let mut read_post_join = |cp: &mut TcpStream| {
            let frame = read_frame_or_eof(cp).unwrap().unwrap();
            received += 1;
            frame
        };
        write_frame(
            &mut cp,
            41,
            &WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(3),
                items: vec![sample_item(1, 1, 1, 100, 64), sample_item(2, 2, 1, 100, 64)],
            }),
        )
        .unwrap();
        for _ in 0..2 {
            assert!(matches!(
                read_post_join(&mut cp).1,
                WorkerMessage::SpawnAdmitReply(_)
            ));
        }
        for _ in 0..2 {
            assert!(matches!(
                read_post_join(&mut cp).1,
                WorkerMessage::SpawnReadyEvent(_)
            ));
        }
        write_frame(
            &mut cp,
            42,
            &WorkerMessage::TerminateRequest(TerminateRequest {
                job_id: JobId::new(0, 1),
                epoch: PlacementEpoch(1),
                lease_term: LeaseTerm(2),
                leader_term: LeaderTerm(1),
                grace_ms: 0,
            }),
        )
        .unwrap();
        let (header, message) = read_post_join(&mut cp);
        assert_eq!(header.correlation_id, 42);
        assert!(
            matches!(message, WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::StaleTerm)
        );

        // The prior flushes sent two admits, two delayed readies (timer) and the stale
        // terminate. Neither renewal response generates output. Wait for reader EOF while
        // stderr still holds the main loop, so exactly one frame is behind 43 and none
        // behind 44, and hold it a little longer so both have waited a measurable time.
        for id in [43, 44] {
            write_frame(
                &mut cp,
                id,
                &WorkerMessage::LeaseRenewResponse(LeaseRenewResponse {
                    worker_id: 8,
                    lease_term: LeaseTerm(3),
                    lease_duration_ms: 60_000,
                    fence_margin_ms: 500,
                    accepted: true,
                }),
            )
            .unwrap();
        }
        cp.shutdown(Shutdown::Write).unwrap();
        drained.recv_timeout(Duration::from_secs(5)).unwrap();
        thread::sleep(QUEUED);
        (received, cp)
    }));
    // However the peer fared, the gate opens, the connection ends and the worker is joined.
    drop(release);
    drop(listener);
    let (result, stderr) = worker.join().unwrap();
    let (received, _cp) = peer.unwrap_or_else(|panic| std::panic::resume_unwind(panic));
    result.unwrap();
    let first = stderr.lines().next().unwrap();
    assert!(first.contains(" join lease_term=3 "), "{first}");
    assert!(stderr.contains(" refused op=terminate reason=LeaseTerm count=1 "));
    for (id, backlog) in [(43, 1), (44, 0)] {
        let line = stderr
            .lines()
            .find(|line| {
                line.contains(&format!(
                    " renewal reason=wrong_worker correlation_id={id} "
                ))
            })
            .unwrap();
        assert!(
            line.ends_with(&format!(
                " inbound_backlog={backlog} sent_frames={received}"
            )),
            "{line}"
        );
        let waited = line.split(" inbound_wait_ms=").nth(1).unwrap();
        let waited: u128 = waited.split(' ').next().unwrap().parse().unwrap();
        assert!(waited >= QUEUED.as_millis(), "{line}");
    }
    assert_eq!(received, 5);
    assert!(stderr.contains(" exit path=control_closed active_jobs=2 error=- sent_frames=5\n"));
    assert!(stderr.contains(
        " refusals SelfFenced=0 LeaseTerm=1 LeaseExpired=0 LeaderTerm=0 PlacementEpoch=0\n"
    ));
}

#[cfg(unix)]
#[test]
fn signal_stop_keeps_malformed_control_frame_error() {
    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let config = NullWorkerConfig {
        control_plane: cp.local_addr().unwrap().to_string(),
        ..NullWorkerConfig::default()
    };
    let peer = thread::spawn(move || {
        let mut conn = accept_worker(&cp);
        accept_worker_join(&mut conn);
        conn.write_all(&[0; FrameHeader::WIRE_LEN]).unwrap();
    });
    let signal = Arc::new(AtomicUsize::new(0));
    let reader_signal = Arc::clone(&signal);
    let mut stderr = Vec::new();
    let result = run_null_worker_with_stderr(
        config,
        &mut stderr,
        || Ok(signal),
        move || {
            reader_signal.store(
                signal_hook::consts::SIGTERM as usize,
                AtomicOrdering::Relaxed,
            );
        },
    );
    peer.join().unwrap();
    assert_eq!(
        result.unwrap_err(),
        "read control-plane frame: invalid frame magic: [0, 0, 0, 0]"
    );
    let log = String::from_utf8(stderr).unwrap();
    assert!(log.contains(" exit path=control_read active_jobs=0 error=invalid frame magic: [0, 0, 0, 0] sent_frames=0"), "{log}");
}

#[cfg(unix)]
#[test]
fn a_stop_flag_relabels_only_what_a_shutdown_can_cause_at_its_full_width() {
    let wide = 1 << (usize::BITS - 1);
    let sigterm = signal_hook::consts::SIGTERM as usize;
    let sigint = signal_hook::consts::SIGINT as usize;
    let from_shutdown = [
        None,
        Some(ErrorKind::UnexpectedEof),
        Some(ErrorKind::ConnectionReset),
        Some(ErrorKind::ConnectionAborted),
        Some(ErrorKind::BrokenPipe),
        Some(ErrorKind::WriteZero),
        Some(ErrorKind::NotConnected),
    ];
    let kept = [ErrorKind::InvalidData, ErrorKind::PermissionDenied];
    let outcome = |kind: Option<ErrorKind>, flag| {
        let (path, result) = stop_outcome(
            "control_read",
            kind.map_or(Ok(()), |kind| Err(io::Error::from(kind))),
            flag,
        );
        (path, result.map_err(|e| e.kind()))
    };
    for (flag, label) in [
        (sigterm, "sigterm"),
        (sigint, "sigint"),
        (1, "signal"),
        (wide, "signal"),
        (wide + sigterm, "signal"),
        (wide + sigint, "signal"),
    ] {
        for kind in from_shutdown {
            assert_eq!(outcome(kind, flag), (label, Ok(())), "{flag} {kind:?}");
        }
        for kind in kept {
            assert_eq!(
                outcome(Some(kind), flag),
                ("control_read", Err(kind)),
                "{flag} {kind:?}"
            );
        }
    }
    for kind in from_shutdown.into_iter().chain(kept.map(Some)) {
        assert_eq!(
            outcome(kind, 0),
            ("control_read", kind.map_or(Ok(()), Err)),
            "{kind:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn a_callers_own_flag_value_ends_a_run_whose_peer_stays_connected() {
    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let config = NullWorkerConfig {
        control_plane: cp.local_addr().unwrap().to_string(),
        ..NullWorkerConfig::default()
    };
    let signal = Arc::new(AtomicUsize::new(0));
    let peer_signal = Arc::clone(&signal);
    let peer = thread::spawn(move || {
        let mut conn = accept_worker(&cp);
        accept_worker_join(&mut conn);
        conn.write_all(&[0]).unwrap();
        peer_signal.store(1, AtomicOrdering::Relaxed);
        // The socket stays open: the worker has to end the read itself.
        conn.read_to_end(&mut Vec::new()).unwrap();
    });
    let mut stderr = Vec::new();
    let result = run_null_worker_with_stderr(config, &mut stderr, || Ok(signal), || {});
    peer.join().unwrap();
    assert_eq!(result, Ok(()));
    let log = String::from_utf8(stderr).unwrap();
    assert!(
        log.contains(" exit path=signal active_jobs=0 error=- sent_frames=0\n"),
        "{log}"
    );
}

#[cfg(unix)]
#[test]
fn signal_stop_counts_exit_resends_until_ack() {
    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let config = NullWorkerConfig {
        control_plane: cp.local_addr().unwrap().to_string(),
        exit_retry_interval: Duration::from_millis(50),
        ..NullWorkerConfig::default()
    };
    let signal = Arc::new(AtomicUsize::new(0));
    let worker_signal = Arc::clone(&signal);
    let (done, finished) = mpsc::channel();
    let worker = thread::spawn(move || {
        let mut stderr = Vec::new();
        run_null_worker_with_stderr(config, &mut stderr, || Ok(worker_signal), || {}).unwrap();
        done.send(()).unwrap();
        stderr
    });

    let mut cp = accept_worker(&cp);
    cp.set_nodelay(true).unwrap();
    accept_worker_join(&mut cp);
    let item = sample_item(1, 1, 1, 100, 64);
    let terminate = WorkerMessage::TerminateRequest(TerminateRequest {
        leader_term: LeaderTerm(1),
        lease_term: LeaseTerm(3),
        job_id: item.job_id,
        epoch: item.epoch,
        grace_ms: 0,
    });
    let ack = WorkerMessage::ExitAck {
        job_id: item.job_id,
        attempt: item.attempt,
        epoch: item.epoch,
    };
    write_frame(
        &mut cp,
        2,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(3),
            items: vec![item],
        }),
    )
    .unwrap();
    let read = |cp: &mut TcpStream| read_frame_or_eof(cp).unwrap().unwrap().1;
    assert!(matches!(read(&mut cp), WorkerMessage::SpawnAdmitReply(_)));
    assert!(matches!(read(&mut cp), WorkerMessage::SpawnReadyEvent(_)));
    write_frame(&mut cp, 3, &terminate).unwrap();
    assert!(
        matches!(read(&mut cp), WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::Delivered)
    );
    let first = read(&mut cp);
    assert!(matches!(first, WorkerMessage::ExitReport(_)));
    assert_eq!(read(&mut cp), first);
    write_frame(&mut cp, 4, &ack).unwrap();
    // This reply proves the ack was handled. Count any retries already in flight.
    write_frame(&mut cp, 5, &terminate).unwrap();
    let mut resent = 1;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        assert!(Instant::now() < deadline, "no reply after the exit ack");
        let msg = read(&mut cp);
        if msg == first {
            resent += 1;
        } else {
            assert!(
                matches!(msg, WorkerMessage::TerminateResponse(r) if r.status == TerminateStatus::AlreadyExited)
            );
            break;
        }
    }
    signal.store(
        signal_hook::consts::SIGINT as usize,
        AtomicOrdering::Relaxed,
    );
    // Keep the connection open: only the flag can wake an otherwise idle worker.
    assert!(read_frame_or_eof(&mut cp).unwrap().is_none());
    finished
        .recv_timeout(Duration::from_secs(3))
        .expect("worker did not finish");
    let stderr = String::from_utf8(worker.join().unwrap()).unwrap();
    let logs: Vec<_> = stderr
        .lines()
        .skip(1)
        .map(|line| {
            line.strip_prefix("null-worker 7: t_ms=")
                .unwrap()
                .split_once(' ')
                .unwrap()
                .1
        })
        .collect();
    assert_eq!(logs, [
        format!("exit path=sigint active_jobs=0 error=- sent_frames={}", 5 + resent),
        "refusals SelfFenced=0 LeaseTerm=0 LeaseExpired=0 LeaderTerm=0 PlacementEpoch=0".into(),
        "diagnostics renewal_wrong_worker=0 renewal_self_fenced=0 renewal_unknown_correlation=0 renewal_refused=0 renewal_stale_term=0 renewal_invalid_window=0 dropped_lines=0".into(),
        format!("frames renewals=0 admits=1 readies=1 exits_first=1 exits_resent={resent} other=2 exit_acks=1"),
    ]);
}
