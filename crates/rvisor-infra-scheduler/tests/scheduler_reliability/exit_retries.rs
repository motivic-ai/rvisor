use std::io::ErrorKind;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::thread::JoinHandle;
use std::time::Duration;

use rvisor_infra_log::rpc::{ControlMessage, read_control_frame, write_control_frame};
use rvisor_infra_log::{LogServer, ShardLog, SharedShardLog};
use rvisor_infra_scheduler::{LogMode, SchedulerConfig, SchedulerServer};
use rvisor_protocol::{
    AdmitDecision, ExitReason, LeaderTerm, ReadyOutcome, RefusalReason, SpawnAdmitReply,
    SpawnReadyEvent, WorkerMessage,
};

use crate::harness::{
    default_probe, join_worker, make_create, now_unix_ms, read_frame, send_frame, wait_for_exited,
    wait_for_worker_count, wait_for_zero_reservations,
};

/// Deterministic TCP control-RPC proxy that fails the first `fail_exit_count`
/// `AppendExit` frames with a simulated transient I/O error before forwarding normally.
struct FaultyExitLogProxy {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    exit_attempts: Arc<AtomicUsize>,
    accept_thread: Option<JoinHandle<()>>,
}

impl FaultyExitLogProxy {
    fn start(upstream: SocketAddr, fail_exit_count: usize) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind proxy");
        let addr = listener.local_addr().expect("proxy addr");
        listener.set_nonblocking(true).expect("nonblocking");
        let stop = Arc::new(AtomicBool::new(false));
        let exit_attempts = Arc::new(AtomicUsize::new(0));

        let stop_bg = Arc::clone(&stop);
        let attempts_bg = Arc::clone(&exit_attempts);
        let accept_thread = thread::spawn(move || {
            let mut conns = Vec::new();
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut client, _)) => {
                        let _ = client.set_nonblocking(false);
                        let _ = client.set_read_timeout(Some(Duration::from_millis(100)));
                        let _ = client.set_write_timeout(Some(Duration::from_secs(2)));
                        let stop_c = Arc::clone(&stop_bg);
                        let attempts_c = Arc::clone(&attempts_bg);
                        conns.push(thread::spawn(move || {
                            let Ok(mut backend) = TcpStream::connect(upstream) else {
                                return;
                            };
                            let _ = backend.set_read_timeout(Some(Duration::from_secs(5)));
                            let _ = backend.set_write_timeout(Some(Duration::from_secs(5)));
                            while !stop_c.load(Ordering::Acquire) {
                                let (hdr, msg) = match read_control_frame(&mut client) {
                                    Ok(v) => v,
                                    Err(rvisor_infra_log::rpc::RpcError::Io(e))
                                        if matches!(
                                            e.kind(),
                                            ErrorKind::WouldBlock | ErrorKind::TimedOut
                                        ) =>
                                    {
                                        continue;
                                    }
                                    Err(_) => break,
                                };
                                if matches!(msg, ControlMessage::AppendExit { .. }) {
                                    let attempt = attempts_c.fetch_add(1, Ordering::AcqRel) + 1;
                                    if attempt <= fail_exit_count {
                                        let err_reply = ControlMessage::AppendExitReply {
                                            outcome: None,
                                            error: Some(format!(
                                                "simulated transient log error #{attempt}"
                                            )),
                                        };
                                        let _ = write_control_frame(
                                            &mut client,
                                            hdr.correlation_id,
                                            &err_reply,
                                        );
                                        continue;
                                    }
                                }
                                if write_control_frame(&mut backend, hdr.correlation_id, &msg)
                                    .is_err()
                                {
                                    break;
                                }
                                let Ok((rhdr, reply)) = read_control_frame(&mut backend) else {
                                    break;
                                };
                                if write_control_frame(&mut client, rhdr.correlation_id, &reply)
                                    .is_err()
                                {
                                    break;
                                }
                            }
                        }));
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            for h in conns {
                let _ = h.join();
            }
        });

        Self {
            addr,
            stop,
            exit_attempts,
            accept_thread: Some(accept_thread),
        }
    }
}

impl Drop for FaultyExitLogProxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.accept_thread.take() {
            let _ = h.join();
        }
    }
}

#[test]
fn issue_523_transiently_failing_append_exit_is_retried_and_cleans_up_state() {
    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let mut log_server = LogServer::bind("127.0.0.1:0", shared_log.clone()).expect("log server");
    let proxy = FaultyExitLogProxy::start(log_server.local_addr(), 2);

    let cfg = SchedulerConfig::remote("127.0.0.1:0", proxy.addr.to_string());
    let mut sched = SchedulerServer::start(cfg).expect("start scheduler");

    let (mut worker, _) = join_worker(
        sched.local_addr(),
        "retry-exit-worker",
        default_probe(4000, 8192),
    );
    wait_for_worker_count(&sched, 1, Duration::from_secs(2));

    let job_id = shared_log
        .append_create(None, make_create([0xA1; 16], 500, 256), now_unix_ms())
        .expect("create")
        .job_id;

    let item = match read_frame(&mut worker) {
        WorkerMessage::SpawnBatch(b) => b.items[0].clone(),
        other => panic!("expected SpawnBatch, got {other:?}"),
    };
    // Single live worker refusing with InvalidSpec triggers scheduler-written `fail_placement`.
    send_frame(
        &mut worker,
        &WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
            request_id: item.request_id,
            job_id,
            attempt: item.attempt,
            decision: AdmitDecision::Refused(RefusalReason::InvalidSpec),
        }),
        2,
    );

    let reason = wait_for_exited(&shared_log, job_id, Duration::from_secs(5));
    assert_eq!(reason, ExitReason::Failed);
    assert!(
        proxy.exit_attempts.load(Ordering::Acquire) >= 3,
        "expected >= 3 append_exit attempts (2 failures + 1 success), got {}",
        proxy.exit_attempts.load(Ordering::Acquire)
    );
    // Wait for the scheduler to finish processing the remote AppendExitReply and free its state.
    wait_for_zero_reservations(&sched, Duration::from_secs(2));
    assert!(
        sched
            .terminate_job(job_id, 100, Duration::from_millis(200))
            .expect("terminate_job")
            .is_none(),
        "tracked job state must be evicted once exit is recorded"
    );

    sched.shutdown();
    log_server.shutdown();
}

#[test]
fn issue_523_stale_leader_term_on_departed_worker_exit_retries_after_term_refresh() {
    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let mut cfg = SchedulerConfig::embedded_in_memory("127.0.0.1:0");
    cfg.log_mode = LogMode::EmbeddedShared(shared_log.clone());
    cfg.lease_duration_ms = 500;
    cfg.fence_margin_ms = 100;
    let sched = SchedulerServer::start(cfg).expect("start scheduler");

    let (mut worker, _) = join_worker(
        sched.local_addr(),
        "term-bump-worker",
        default_probe(4000, 8192),
    );
    wait_for_worker_count(&sched, 1, Duration::from_secs(2));

    let job_id = shared_log
        .append_create(None, make_create([0xA2; 16], 500, 256), now_unix_ms())
        .expect("create")
        .job_id;
    let item = match read_frame(&mut worker) {
        WorkerMessage::SpawnBatch(b) => b.items[0].clone(),
        other => panic!("expected SpawnBatch, got {other:?}"),
    };
    send_frame(
        &mut worker,
        &WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
            request_id: item.request_id,
            job_id,
            attempt: item.attempt,
            epoch: item.epoch,
            outcome: ReadyOutcome::Ready {
                control_endpoint: "unix:///nonexistent/ready.sock".into(),
            },
        }),
        2,
    );
    assert!(shared_log.wait_ready(job_id, 2_000).ready);

    // Advance the log's leader term behind the scheduler's back so the departure sweep's
    // first `append_exit` fails with `StaleLeaderTerm` and must retry via the #523 queue.
    shared_log
        .advance_leader_term(LeaderTerm(2))
        .expect("advance leader term");

    drop(worker);
    let reason = wait_for_exited(&shared_log, job_id, Duration::from_secs(5));
    assert_eq!(reason, ExitReason::Killed);
    wait_for_zero_reservations(&sched, Duration::from_secs(2));
}
