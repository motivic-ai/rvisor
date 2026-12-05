#![forbid(unsafe_code)]

//! End-to-end two-phase live worker handover latency benchmark (`#2586`).
//!
//! Measures real active <-> standby two-phase handover latency across 0, 4, 16, and 64 live
//! attached sandboxes using `WorkerUpgradeCoordinator::execute_handover_with_net`,
//! `StandbyHandoverSession::{prepare, accept_and_commit}`, `UnixStream::pair()`, and live
//! `WorkerNet` / `StandbyWorkerNet` switches with `SharedMemNicPort` rings.
//!
//! Reports `min`, `p50`, `p95`, `p99`, `max`, and `mean` in microseconds for:
//! - `total`: full end-to-end two-phase active <-> standby handover wall time
//! - `prepare`: Phase 1 standby prepare (envelope + SCM_RIGHTS + read-only switch prepare +
//!   pre-spawned `worker-switch` thread, before `HandoverAck::Accepted`)
//! - `commit`: Phase 2 cutover pause (`HandoverAck::Accepted` + active switch stop/delta +
//!   standby switch commit + unpark)

#[cfg(target_os = "linux")]
mod linux_bench {
    use std::net::TcpListener;
    use std::os::fd::{AsFd, BorrowedFd};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::Path;
    use std::thread;
    use std::time::{Duration, Instant};

    use rvisor_protocol::{JobId, LeaderTerm, LeaseTerm, PlacementEpoch};
    use rvisor_worker::live_upgrade::{
        HandoverAck, HandoverEnvelope, HandoverJobRecord, StandbyHandoverSession,
        WorkerUpgradeCoordinator,
    };
    use rvisor_worker::net::{NetConfig, WorkerNet};
    use rvisor_worker_switch::WardenShmNicHandle;

    const WARMUP: usize = 5;
    const ITERS: usize = 30;
    const JOB_COUNTS: [usize; 4] = [0, 4, 16, 64];

    fn build_envelope(worker_id: u64, job_ids: &[JobId]) -> HandoverEnvelope {
        let my_pid = std::process::id();
        let jobs = job_ids
            .iter()
            .map(|&job_id| HandoverJobRecord {
                job_id,
                attempt: 1,
                epoch: 1,
                runtime_is_bare: false,
                warden_pid: my_pid,
                fd_count: 1,
            })
            .collect();
        HandoverEnvelope {
            worker_id,
            lease_term: LeaseTerm(7),
            highest_leader_term: LeaderTerm(19),
            worker_binary_version: 2,
            listen_fd_count: 1,
            standby_switch_fd_count: 0,
            jobs,
        }
    }

    fn attach_dummy_nic(
        net: &WorkerNet,
        dir: &Path,
        job_id: JobId,
        lease: Instant,
    ) -> WardenShmNicHandle {
        let sock_path = dir.join(format!("bench-{}-{}.nic", job_id.shard, job_id.sequence));
        let listener = UnixListener::bind(&sock_path).expect("bind bench nic listener");
        let me = std::process::id();
        let accept = thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept nic stream");
            WardenShmNicHandle::attach_from_peer_default(&stream).expect("attach shm nic handle")
        });
        net.attach(
            job_id,
            None,
            0,
            [0; 4],
            PlacementEpoch(1),
            lease,
            &sock_path,
            me,
            None,
        )
        .expect("WorkerNet::attach");
        let handle = accept.join().expect("join nic accept thread");
        let _ = std::fs::remove_file(&sock_path);
        handle
    }

    fn percentile_us(sorted: &[Duration], num: usize, den: usize) -> f64 {
        let idx = ((sorted.len().saturating_sub(1)) * num) / den;
        sorted[idx].as_secs_f64() * 1_000_000.0
    }

    fn print_stats(label: &str, job_count: usize, samples: &mut [Duration]) {
        samples.sort_unstable();
        let min = samples
            .first()
            .map_or(0.0, |d| d.as_secs_f64() * 1_000_000.0);
        let p50 = percentile_us(samples, 50, 100);
        let p95 = percentile_us(samples, 95, 100);
        let p99 = percentile_us(samples, 99, 100);
        let max = samples
            .last()
            .map_or(0.0, |d| d.as_secs_f64() * 1_000_000.0);
        let mean = (samples.iter().map(Duration::as_secs_f64).sum::<f64>()
            / (samples.len() as f64))
            * 1_000_000.0;
        println!(
            "{label:<16} jobs={job_count:>2} (N={:>2}): min={min:7.1} us  p50={p50:7.1} us  p95={p95:7.1} us  p99={p99:7.1} us  max={max:7.1} us  mean={mean:7.1} us",
            samples.len()
        );
    }

    fn bench_job_count(job_count: usize) {
        let tmp = tempfile::TempDir::new().expect("create bench temp dir");
        let cfg = NetConfig::default();
        let worker_id = 77;
        let region_id = 3;
        let tunnel_key = [0x5A; 32];

        let mut active_net =
            WorkerNet::start(&cfg, worker_id, region_id, tunnel_key).expect("start WorkerNet");
        let lease = Instant::now() + Duration::from_secs(3600);

        let mut job_ids = Vec::with_capacity(job_count);
        let mut nic_handles = Vec::with_capacity(job_count);
        let mut job_ctl_socks = Vec::with_capacity(job_count);
        let mut job_peer_socks = Vec::with_capacity(job_count);

        for i in 0..job_count {
            let job_id = JobId::new(1, (i as u64) + 1);
            let handle = attach_dummy_nic(&active_net, tmp.path(), job_id, lease);
            let (ctl, peer) = UnixStream::pair().expect("job ctl unix pair");
            job_ids.push(job_id);
            nic_handles.push(handle);
            job_ctl_socks.push(ctl);
            job_peer_socks.push(peer);
        }

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind bench listen tcp");
        let envelope = build_envelope(worker_id, &job_ids);
        let listen_fds = [listener.as_fd()];
        let job_fds: Vec<BorrowedFd<'_>> = job_ctl_socks.iter().map(AsFd::as_fd).collect();

        let total_runs = WARMUP + ITERS;
        let mut total_samples = Vec::with_capacity(ITERS);
        let mut prepare_samples = Vec::with_capacity(ITERS);
        let mut commit_samples = Vec::with_capacity(ITERS);

        for i in 0..total_runs {
            let (active_sock, standby_sock) = UnixStream::pair().expect("handover unix pair");
            let standby_cfg = cfg.clone();

            let standby_thread = thread::spawn(move || {
                let t0 = Instant::now();
                let session = StandbyHandoverSession::prepare(
                    &standby_sock,
                    Some((&standby_cfg, worker_id, region_id, tunnel_key)),
                )
                .expect("standby prepare");
                let prepare_dur = t0.elapsed();

                let t1 = Instant::now();
                let committed = session
                    .accept_and_commit(&standby_sock, std::process::id(), (i as u64) + 2)
                    .expect("standby accept_and_commit");
                let commit_dur = t1.elapsed();
                (committed, prepare_dur, commit_dur)
            });

            let mut coordinator = WorkerUpgradeCoordinator::new();
            coordinator.begin_upgrade().expect("begin_upgrade");

            let start = Instant::now();
            let outcome = coordinator
                .execute_handover_with_net(
                    &active_sock,
                    &envelope,
                    &listen_fds,
                    &job_fds,
                    Some(&active_net),
                    Duration::from_secs(10),
                )
                .expect("execute_handover_with_net");
            let total_dur = start.elapsed();
            assert!(matches!(outcome.ack, HandoverAck::Accepted { .. }));

            let (committed, prepare_dur, commit_dur) =
                standby_thread.join().expect("join standby thread");
            assert!(committed.left_out.is_empty());

            let next_net = committed.net.expect("standby committed WorkerNet");
            active_net.stop();
            active_net = next_net;

            if i >= WARMUP {
                total_samples.push(total_dur);
                prepare_samples.push(prepare_dur);
                commit_samples.push(commit_dur);
            }
        }

        active_net.stop();
        drop(nic_handles);
        drop(job_peer_socks);

        print_stats("total_handover", job_count, &mut total_samples);
        print_stats("standby_prepare", job_count, &mut prepare_samples);
        print_stats("standby_commit", job_count, &mut commit_samples);
    }

    pub fn run() {
        println!(
            "=== rvisor-worker Two-Phase Live Handover Benchmark (warmup={WARMUP}, iters={ITERS}) ==="
        );
        for job_count in JOB_COUNTS {
            bench_job_count(job_count);
        }
    }
}

fn main() {
    #[cfg(target_os = "linux")]
    linux_bench::run();

    #[cfg(not(target_os = "linux"))]
    eprintln!("live_upgrade_handover benchmark requires Linux (AF_UNIX SCM_RIGHTS)");
}
