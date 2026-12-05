use std::io::{ErrorKind, Read};
use std::net::TcpStream;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_scheduler::{SchedulerConfig, SchedulerServer};
use rvisor_protocol::{
    AdmitDecision, ExitReason, FrameHeader, RefusalReason, SpawnAdmitReply, WorkerMessage,
};

use crate::harness::{
    default_probe, join_worker, make_create, now_unix_ms, send_frame, wait_for_exited,
    wait_for_worker_count, wait_for_zero_reservations,
};

fn try_read_frame(stream: &mut TcpStream, timeout: Duration) -> Option<WorkerMessage> {
    stream.set_read_timeout(Some(timeout)).unwrap();
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    match stream.read_exact(&mut hdr_buf) {
        Ok(()) => {
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let hdr = FrameHeader::decode(&hdr_buf).expect("decode header");
            let mut full = Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
            full.extend_from_slice(&hdr_buf);
            let mut payload = vec![0u8; hdr.payload_len as usize];
            stream.read_exact(&mut payload).expect("read payload");
            full.extend_from_slice(&payload);
            let (_, msg) = WorkerMessage::decode_frame(&full).expect("decode msg");
            Some(msg)
        }
        Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => None,
        Err(e) => panic!("unexpected read error: {e}"),
    }
}

fn recv_spawn_from_either(
    w1: &mut TcpStream,
    w2: &mut TcpStream,
    timeout: Duration,
) -> (usize, rvisor_protocol::SpawnItem) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(msg) = try_read_frame(w1, Duration::from_millis(10)) {
            match msg {
                WorkerMessage::SpawnBatch(b) if !b.items.is_empty() => {
                    return (0, b.items[0].clone());
                }
                other => panic!("expected SpawnBatch on w1, got {other:?}"),
            }
        }
        if let Some(msg) = try_read_frame(w2, Duration::from_millis(10)) {
            match msg {
                WorkerMessage::SpawnBatch(b) if !b.items.is_empty() => {
                    return (1, b.items[0].clone());
                }
                other => panic!("expected SpawnBatch on w2, got {other:?}"),
            }
        }
    }
    panic!("neither worker received SpawnBatch within {timeout:?}");
}

/// Issue #522: In a 2-worker cluster, when a worker refuses a spawn with
/// `RefusalReason::Tombstoned` for an unexpired job (e.g. a pre-spawn terminate
/// tombstoned `(job_id, epoch)`), the scheduler must end the job with
/// `ExitReason::Killed`, release capacity, and NOT re-place it on the other worker.
/// When the job's deadline has already expired, `Tombstoned` ends it with `ExitReason::Failed`.
#[test]
fn issue_522_tombstoned_spawn_ends_without_replacing_on_other_worker() {
    let cfg = SchedulerConfig::embedded_in_memory("127.0.0.1:0");
    let sched = SchedulerServer::start(cfg).expect("start scheduler");
    let shared_log = sched.shared_log().expect("embedded log").clone();

    let (mut w1, _join1) = join_worker(
        sched.local_addr(),
        "tombstone-worker-1",
        default_probe(4000, 8192),
    );
    let (mut w2, _join2) = join_worker(
        sched.local_addr(),
        "tombstone-worker-2",
        default_probe(4000, 8192),
    );
    wait_for_worker_count(&sched, 2, Duration::from_secs(2));

    // 1. Unexpired job (deadline 60s in the future): pre-spawn terminate tombstone.
    let live_job = shared_log
        .append_create(None, make_create([0xE1; 16], 500, 256), now_unix_ms())
        .expect("create live_job")
        .job_id;
    let (chosen, item) = recv_spawn_from_either(&mut w1, &mut w2, Duration::from_secs(3));
    assert_eq!(item.job_id, live_job);

    let (chosen_stream, other_stream) = if chosen == 0 {
        (&mut w1, &mut w2)
    } else {
        (&mut w2, &mut w1)
    };
    send_frame(
        chosen_stream,
        &WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
            request_id: item.request_id,
            job_id: item.job_id,
            attempt: item.attempt,
            decision: AdmitDecision::Refused(RefusalReason::Tombstoned),
        }),
        10,
    );

    let reason = wait_for_exited(&shared_log, live_job, Duration::from_secs(3));
    assert_eq!(
        reason,
        ExitReason::Killed,
        "unexpired tombstoned spawn must end as ExitReason::Killed"
    );
    wait_for_zero_reservations(&sched, Duration::from_secs(3));

    // The second worker must NOT receive a re-placement spawn.
    assert!(
        try_read_frame(other_stream, Duration::from_millis(300)).is_none(),
        "scheduler must not re-place a tombstoned job onto another worker"
    );

    // 2. Expired job (deadline elapses before Tombstoned reply): ends as ExitReason::Failed.
    let mut expired_req = make_create([0xE2; 16], 500, 256);
    expired_req.deadline_unix_ms = now_unix_ms() + 150;
    let expired_deadline = expired_req.deadline_unix_ms;
    let expired_job = shared_log
        .append_create(None, expired_req, now_unix_ms())
        .expect("create expired_job")
        .job_id;
    let (chosen2, item2) = recv_spawn_from_either(&mut w1, &mut w2, Duration::from_secs(3));
    assert_eq!(item2.job_id, expired_job);
    while now_unix_ms() <= expired_deadline {
        thread::sleep(Duration::from_millis(10));
    }

    let (chosen_stream2, other_stream2) = if chosen2 == 0 {
        (&mut w1, &mut w2)
    } else {
        (&mut w2, &mut w1)
    };
    send_frame(
        chosen_stream2,
        &WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
            request_id: item2.request_id,
            job_id: item2.job_id,
            attempt: item2.attempt,
            decision: AdmitDecision::Refused(RefusalReason::Tombstoned),
        }),
        11,
    );

    let reason2 = wait_for_exited(&shared_log, expired_job, Duration::from_secs(3));
    assert_eq!(
        reason2,
        ExitReason::Failed,
        "expired tombstoned spawn must end as ExitReason::Failed"
    );
    wait_for_zero_reservations(&sched, Duration::from_secs(3));
    assert!(
        try_read_frame(other_stream2, Duration::from_millis(300)).is_none(),
        "scheduler must not re-place an expired tombstoned job onto another worker"
    );
}
