use std::collections::HashSet;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_protocol::{
    AdmitDecision, Attempt, BlobId, DrainRequest, ExitReason, FrameHeader, JobId, JobLimits,
    JobRuntime, JoinResponse, LeaderTerm, LeaseRenewResponse, LeaseTerm, PlacementEpoch,
    ReadyOutcome, RefusalReason, SpawnBatch, SpawnItem, SpawnMode, SpawnSource, TerminateRequest,
    WorkerMessage, negotiate_protocol_version,
};

use super::DrainConfig;
use super::live::LiveDrainStats;

fn send_worker_frame(
    stream: &mut TcpStream,
    version: u16,
    correlation_id: u64,
    msg: &WorkerMessage,
) -> Result<(), String> {
    let encoded = msg
        .encode_frame_with_version(version, correlation_id)
        .map_err(|e| format!("encode worker frame: {e}"))?;
    stream
        .write_all(&encoded)
        .map_err(|e| format!("write worker frame: {e}"))
}

fn read_exact_until(
    stream: &mut TcpStream,
    buf: &mut [u8],
    deadline: Instant,
    stop: &AtomicBool,
) -> Result<bool, String> {
    let mut filled = 0usize;
    while filled < buf.len() {
        match stream.read(&mut buf[filled..]) {
            Ok(0) => return Err("worker closed control-plane TCP connection".to_owned()),
            Ok(n) => filled += n,
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ) =>
            {
                if stop.load(Ordering::Acquire) {
                    return Err("mock control-plane cancelled while reading".to_owned());
                }
                if Instant::now() >= deadline {
                    if filled == 0 {
                        return Ok(false);
                    }
                    return Err("timed out mid-frame while reading from worker".to_owned());
                }
            }
            Err(e) => return Err(format!("read worker frame failed: {e}")),
        }
    }
    Ok(true)
}

fn read_worker_frame_until(
    stream: &mut TcpStream,
    deadline: Instant,
    stop: &AtomicBool,
) -> Result<Option<(FrameHeader, WorkerMessage)>, String> {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    if !read_exact_until(stream, &mut hdr_buf, deadline, stop)? {
        return Ok(None);
    }
    let hdr = FrameHeader::decode(&hdr_buf).map_err(|e| format!("decode frame header: {e}"))?;
    let mut full = Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
    full.extend_from_slice(&hdr_buf);
    if hdr.payload_len > 0 {
        let mut payload = vec![0u8; hdr.payload_len as usize];
        if !read_exact_until(stream, &mut payload, deadline, stop)? {
            return Err("timed out waiting for frame payload".to_owned());
        }
        full.extend_from_slice(&payload);
    }
    let decoded =
        WorkerMessage::decode_frame(&full).map_err(|e| format!("decode worker frame: {e}"))?;
    Ok(Some(decoded))
}

fn handle_housekeeping_frame(
    stream: &mut TcpStream,
    version: u16,
    hdr: FrameHeader,
    msg: &WorkerMessage,
) -> Result<bool, String> {
    match msg {
        WorkerMessage::TelemetryBatch(_) => Ok(true),
        WorkerMessage::LeaseRenewRequest(req) => {
            let reply = WorkerMessage::LeaseRenewResponse(LeaseRenewResponse {
                worker_id: 1,
                lease_term: req.current_lease_term,
                lease_duration_ms: 60_000,
                fence_margin_ms: 10_000,
                accepted: true,
            });
            send_worker_frame(stream, version, hdr.correlation_id, &reply)?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

pub(super) fn run_mock_drain_cp(
    listener: TcpListener,
    cfg: &DrainConfig,
    spec_blob: BlobId,
    stop: &AtomicBool,
) -> Result<LiveDrainStats, String> {
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("set_nonblocking on mock listener failed: {e}"))?;
    let accept_deadline = Instant::now() + Duration::from_secs(10);
    let mut accept_polls = 0u32;
    let mut stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                if stop.load(Ordering::Acquire) {
                    return Err("mock control-plane cancelled before accept".to_owned());
                }
                if Instant::now() >= accept_deadline {
                    return Err("timed out waiting for worker TCP connection".to_owned());
                }
                accept_polls = accept_polls.saturating_add(1);
                if accept_polls <= 20 {
                    thread::yield_now();
                } else if accept_polls <= 60 {
                    thread::sleep(Duration::from_micros(50));
                } else {
                    thread::sleep(Duration::from_millis(1));
                }
            }
            Err(e) => return Err(format!("accept worker failed: {e}")),
        }
    };

    stream
        .set_nonblocking(false)
        .map_err(|e| format!("set_nonblocking(false) failed: {e}"))?;
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    // 1. Handshake: JoinRequest -> JoinResponse.
    let join_deadline = Instant::now() + Duration::from_secs(10);
    let (join_hdr, join_msg) = read_worker_frame_until(&mut stream, join_deadline, stop)?
        .ok_or_else(|| "timed out waiting for JoinRequest".to_owned())?;
    let negotiated = match join_msg {
        WorkerMessage::JoinRequest(req) => {
            negotiate_protocol_version(req.min_protocol_version, req.max_protocol_version)
                .ok_or_else(|| "no compatible protocol version in JoinRequest".to_owned())?
        }
        other => return Err(format!("expected JoinRequest, got {other:?}")),
    };
    let join_resp = WorkerMessage::JoinResponse(JoinResponse {
        negotiated_protocol_version: negotiated,
        worker_id: 1,
        lease_term: LeaseTerm(1),
        lease_duration_ms: 60_000,
        fence_margin_ms: 10_000,
        tunnel_key: [0x11; 32],
        telemetry_interval_ms: 5_000,
    });
    send_worker_frame(&mut stream, negotiated, join_hdr.correlation_id, &join_resp)?;

    // 2. Spawn `cfg.jobs` active jobs and wait for every job to be admitted and ready.
    let spawn_deadline_unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .saturating_add(300_000);
    let mut job_ids = Vec::with_capacity(cfg.jobs);
    let mut batch_items = Vec::with_capacity(cfg.jobs);
    for idx in 0..cfg.jobs {
        let job_id = JobId::new(0, (idx + 1) as u64);
        job_ids.push(job_id);
        let mut req_id = [0u8; 16];
        req_id[..8].copy_from_slice(&(idx as u64 + 1).to_le_bytes());
        batch_items.push(SpawnItem {
            gpu_count: 0,
            gpu_kind: rvisor_protocol::GpuKind::ANY,
            request_id: req_id,
            job_id,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            source: SpawnSource::ColdBoot { spec: spec_blob },
            mode: SpawnMode::Resume,
            runtime: JobRuntime::Warden,
            limits: JobLimits {
                cpu_millis: 100,
                memory_mib: 64,
            },
            deadline_unix_ms: spawn_deadline_unix_ms,
            tenant_id: 0,
            environment_id: 0,
            mesh_ids: [0; 4],
            sealed_secrets: Vec::new(),
            vivid_cpu_tag: None,
        });
    }
    send_worker_frame(
        &mut stream,
        negotiated,
        2,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: batch_items,
        }),
    )?;

    let mut admitted: HashSet<JobId> = HashSet::with_capacity(cfg.jobs);
    let mut ready: HashSet<JobId> = HashSet::with_capacity(cfg.jobs);
    let spawn_deadline = Instant::now() + Duration::from_secs(30);
    while admitted.len() < cfg.jobs || ready.len() < cfg.jobs {
        let Some((hdr, msg)) = read_worker_frame_until(&mut stream, spawn_deadline, stop)? else {
            return Err(format!(
                "timed out waiting for jobs to become ready (admitted={}/{}, ready={}/{})",
                admitted.len(),
                cfg.jobs,
                ready.len(),
                cfg.jobs
            ));
        };
        if handle_housekeeping_frame(&mut stream, negotiated, hdr, &msg)? {
            continue;
        }
        match msg {
            WorkerMessage::SpawnAdmitReply(reply) => match reply.decision {
                AdmitDecision::Admitted => {
                    admitted.insert(reply.job_id);
                }
                AdmitDecision::Refused(reason) => {
                    return Err(format!(
                        "job {:?} refused during setup: {reason:?}",
                        reply.job_id
                    ));
                }
            },
            WorkerMessage::SpawnReadyEvent(ev) => match ev.outcome {
                ReadyOutcome::Ready { .. } => {
                    ready.insert(ev.job_id);
                }
                ReadyOutcome::Failed { code, message } => {
                    return Err(format!(
                        "job {:?} failed to start (code={code}): {message}",
                        ev.job_id
                    ));
                }
            },
            WorkerMessage::ExitReport(report) => {
                return Err(format!(
                    "job {:?} exited prematurely before drain started (reason={:?}, code={})",
                    report.record.job_id, report.record.reason, report.record.exit_code
                ));
            }
            _ => {}
        }
    }

    // 3. Start drain timer: send DrainRequest and verify cordon acceptance.
    let drain_start = Instant::now();
    let drain_deadline = drain_start
        + Duration::from_millis(
            cfg.notice_window_ms
                .saturating_add(u64::from(cfg.grace_ms))
                .saturating_add(10_000)
                .max(20_000),
        );

    send_worker_frame(
        &mut stream,
        negotiated,
        3,
        &WorkerMessage::DrainRequest(DrainRequest {
            lease_term: LeaseTerm(1),
            deadline_ms: cfg.notice_window_ms,
        }),
    )?;
    loop {
        let Some((hdr, msg)) = read_worker_frame_until(&mut stream, drain_deadline, stop)? else {
            return Err("timed out waiting for DrainResponse".to_owned());
        };
        if handle_housekeeping_frame(&mut stream, negotiated, hdr, &msg)? {
            continue;
        }
        if let WorkerMessage::DrainResponse(resp) = msg {
            if !resp.accepted {
                return Err(format!("worker rejected DrainRequest: {resp:?}"));
            }
            break;
        }
    }

    // 4. Post-cordon probe: a new SpawnBatch MUST be refused with RefusalReason::Draining.
    let probe_job_id = JobId::new(0, (cfg.jobs + 1) as u64);
    let mut probe_req_id = [0u8; 16];
    probe_req_id[..8].copy_from_slice(&((cfg.jobs + 1) as u64).to_le_bytes());
    send_worker_frame(
        &mut stream,
        negotiated,
        4,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![SpawnItem {
                gpu_count: 0,
                gpu_kind: rvisor_protocol::GpuKind::ANY,
                request_id: probe_req_id,
                job_id: probe_job_id,
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
                source: SpawnSource::ColdBoot { spec: spec_blob },
                mode: SpawnMode::Resume,
                runtime: JobRuntime::Warden,
                limits: JobLimits {
                    cpu_millis: 100,
                    memory_mib: 64,
                },
                deadline_unix_ms: spawn_deadline_unix_ms,
                tenant_id: 0,
                environment_id: 0,
                mesh_ids: [0; 4],
                sealed_secrets: Vec::new(),
                vivid_cpu_tag: None,
            }],
        }),
    )?;
    loop {
        let Some((hdr, msg)) = read_worker_frame_until(&mut stream, drain_deadline, stop)? else {
            return Err("timed out waiting for post-cordon SpawnAdmitReply".to_owned());
        };
        if handle_housekeeping_frame(&mut stream, negotiated, hdr, &msg)? {
            continue;
        }
        if let WorkerMessage::SpawnAdmitReply(reply) = msg
            && reply.job_id == probe_job_id
        {
            match reply.decision {
                AdmitDecision::Refused(RefusalReason::Draining) => break,
                other => {
                    return Err(format!(
                        "cordon probe expected RefusalReason::Draining, got {other:?}"
                    ));
                }
            }
        }
    }

    // 5. Terminate all active jobs and collect every ExitReport (acking immediately).
    struct DrainCollector {
        remaining: HashSet<JobId>,
        per_job_ms: Vec<f64>,
        graceful_moves: usize,
        graceful_stops: usize,
        graceful_terminates: usize,
        hard_kills: usize,
        drain_start: Instant,
        negotiated: u16,
    }

    impl DrainCollector {
        fn handle_frame(
            &mut self,
            stream: &mut TcpStream,
            hdr: FrameHeader,
            msg: WorkerMessage,
        ) -> Result<(), String> {
            if handle_housekeeping_frame(stream, self.negotiated, hdr, &msg)? {
                return Ok(());
            }
            if let WorkerMessage::ExitReport(report) = msg {
                let ack = WorkerMessage::ExitAck {
                    job_id: report.record.job_id,
                    attempt: report.record.attempt,
                    epoch: report.record.epoch,
                };
                send_worker_frame(stream, self.negotiated, hdr.correlation_id, &ack)?;
                if self.remaining.remove(&report.record.job_id) {
                    self.per_job_ms
                        .push(self.drain_start.elapsed().as_secs_f64() * 1000.0);
                    match report.record.reason {
                        ExitReason::Moved => self.graceful_moves += 1,
                        ExitReason::Exited => self.graceful_terminates += 1,
                        ExitReason::Signaled => {
                            if report.record.exit_code == 9 {
                                self.hard_kills += 1;
                            } else {
                                self.graceful_terminates += 1;
                            }
                        }
                        ExitReason::Killed => self.hard_kills += 1,
                        ExitReason::Failed => {
                            // Left unaccounted so `is_complete()` truthfully flags runtime failures.
                        }
                    }
                }
            }
            Ok(())
        }
    }

    let mut collector = DrainCollector {
        remaining: job_ids.iter().copied().collect(),
        per_job_ms: Vec::with_capacity(cfg.jobs),
        graceful_moves: 0,
        graceful_stops: 0,
        graceful_terminates: 0,
        hard_kills: 0,
        drain_start,
        negotiated,
    };
    let mut next_corr = 100u64;

    // Send TerminateRequests in chunks of 64 to keep socket buffers bounded even for large `--jobs`.
    for chunk in job_ids.chunks(64) {
        let mut buf = Vec::with_capacity(chunk.len() * 64);
        for &job_id in chunk {
            let msg = WorkerMessage::TerminateRequest(TerminateRequest {
                leader_term: LeaderTerm(1),
                lease_term: LeaseTerm(1),
                job_id,
                epoch: PlacementEpoch(1),
                grace_ms: cfg.grace_ms,
            });
            let encoded = msg
                .encode_frame_with_version(negotiated, next_corr)
                .map_err(|e| format!("encode TerminateRequest: {e}"))?;
            next_corr += 1;
            buf.extend_from_slice(&encoded);
        }
        stream
            .write_all(&buf)
            .map_err(|e| format!("write TerminateRequest batch: {e}"))?;

        // Drain any replies already buffered on the socket before writing the next chunk.
        if job_ids.len() > 64 {
            let _ = stream.set_read_timeout(Some(Duration::from_millis(1)));
            let poll_end = Instant::now() + Duration::from_millis(2);
            while !collector.remaining.is_empty()
                && let Some((hdr, msg)) = read_worker_frame_until(&mut stream, poll_end, stop)?
            {
                collector.handle_frame(&mut stream, hdr, msg)?;
            }
            let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
        }
    }

    while !collector.remaining.is_empty() {
        let Some((hdr, msg)) = read_worker_frame_until(&mut stream, drain_deadline, stop)? else {
            break;
        };
        collector.handle_frame(&mut stream, hdr, msg)?;
    }

    let total_drain_ms = drain_start.elapsed().as_secs_f64() * 1000.0;
    let accounted = collector.graceful_moves
        + collector.graceful_stops
        + collector.graceful_terminates
        + collector.hard_kills;
    let unaccounted_jobs = cfg
        .jobs
        .saturating_sub(accounted)
        .max(collector.remaining.len());

    Ok(LiveDrainStats {
        graceful_moves: collector.graceful_moves,
        graceful_stops: collector.graceful_stops,
        graceful_terminates: collector.graceful_terminates,
        hard_kills: collector.hard_kills,
        unaccounted_jobs,
        per_job_ms: collector.per_job_ms,
        total_drain_ms,
    })
}
