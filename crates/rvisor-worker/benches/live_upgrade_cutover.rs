#![forbid(unsafe_code)]

//! Cutover pause benchmark for `rvisor-worker` live self-upgrade (`U5`).
//!
//! Compares three cutover mechanisms at 1, 16, and 64 live file descriptors in the same
//! binary and run:
//! 1. `scm_rights_side_by_side`: `send_handover` / `recv_handover` + `HandoverAck` over
//!    `AF_UNIX` `SCM_RIGHTS`.
//! 2. `fdstore_file_plus_scm`: atomic state file (`fs::write` + `fs::rename`) + `SCM_RIGHTS`
//!    FD transfer + standby state-file read/decode + `HandoverAck`.
//! 3. `state_file_plus_rebind`: cold state-file serialize + listener drop/rebind +
//!    control-channel re-establish (baseline without FD passing).

#[cfg(target_os = "linux")]
mod linux_bench {
    use std::fs;
    use std::net::TcpListener;
    use std::os::fd::{AsFd, BorrowedFd};
    use std::os::unix::net::UnixStream;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;
    use std::time::{Duration, Instant};

    use rvisor_protocol::{JobId, LeaderTerm, LeaseTerm};
    use rvisor_worker::live_upgrade::{
        HandoverAck, HandoverEnvelope, HandoverJobRecord, recv_handover, send_handover,
        send_handover_ack,
    };

    const WARMUP: usize = 20;
    const ITERS: usize = 200;
    const FD_COUNTS: [usize; 3] = [1, 16, 64];

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "rvisor-worker-bench-{prefix}-{}-{seq}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create bench temp dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn build_envelope(fd_count: usize) -> HandoverEnvelope {
        let job_count = fd_count.saturating_sub(1);
        let jobs = (0..job_count)
            .map(|i| HandoverJobRecord {
                job_id: JobId::new(1, (i as u64) + 1),
                attempt: 1,
                epoch: 5,
                runtime_is_bare: false,
                warden_pid: 20_000 + i as u32,
                fd_count: 1,
            })
            .collect();
        HandoverEnvelope {
            worker_id: 7,
            lease_term: LeaseTerm(11),
            highest_leader_term: LeaderTerm(42),
            worker_binary_version: 1,
            listen_fd_count: 1,
            standby_switch_fd_count: 0,
            jobs,
        }
    }

    fn percentile_us(sorted: &[Duration], num: usize, den: usize) -> f64 {
        let idx = ((sorted.len().saturating_sub(1)) * num) / den;
        sorted[idx].as_secs_f64() * 1_000_000.0
    }

    fn print_stats(arm: &str, fd_count: usize, samples: &mut [Duration]) {
        samples.sort_unstable();
        let p50 = percentile_us(samples, 50, 100);
        let p95 = percentile_us(samples, 95, 100);
        let p99 = percentile_us(samples, 99, 100);
        let mean = (samples.iter().map(Duration::as_secs_f64).sum::<f64>()
            / (samples.len() as f64))
            * 1_000_000.0;
        println!(
            "{arm:<24} fds={fd_count:>2} (N={}): p50={p50:7.1} us  p95={p95:7.1} us  p99={p99:7.1} us  mean={mean:7.1} us",
            samples.len()
        );
    }

    fn bench_scm_rights_side_by_side(fd_count: usize) -> Vec<Duration> {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind listener");
        let mut warden_socks = Vec::with_capacity(fd_count.saturating_sub(1));
        let mut peer_socks = Vec::with_capacity(fd_count.saturating_sub(1));
        for _ in 0..fd_count.saturating_sub(1) {
            let (a, b) = UnixStream::pair().expect("unix pair");
            warden_socks.push(a);
            peer_socks.push(b);
        }

        let envelope = build_envelope(fd_count);
        let total_runs = WARMUP + ITERS;
        let (active_sock, standby_sock) = UnixStream::pair().expect("handover pair");

        let standby = thread::spawn(move || {
            let ack = HandoverAck::Accepted {
                standby_pid: std::process::id(),
                standby_version: 2,
            };
            for _ in 0..total_runs {
                let (_env, fds) = recv_handover(&standby_sock).expect("recv_handover");
                send_handover_ack(&standby_sock, &ack).expect("send_handover_ack");
                drop(fds);
            }
        });

        let mut borrowed: Vec<BorrowedFd<'_>> = Vec::with_capacity(fd_count);
        borrowed.push(listener.as_fd());
        for s in &warden_socks {
            borrowed.push(s.as_fd());
        }

        let mut samples = Vec::with_capacity(ITERS);
        for i in 0..total_runs {
            let start = Instant::now();
            let ack = send_handover(&active_sock, &envelope, &borrowed).expect("send_handover");
            let elapsed = start.elapsed();
            debug_assert!(matches!(ack, HandoverAck::Accepted { .. }));
            if i >= WARMUP {
                samples.push(elapsed);
            }
        }

        standby.join().expect("standby join");
        drop(peer_socks);
        samples
    }

    fn bench_fdstore_file_plus_scm(fd_count: usize, dir: &Path) -> Vec<Duration> {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind listener");
        let mut warden_socks = Vec::with_capacity(fd_count.saturating_sub(1));
        let mut peer_socks = Vec::with_capacity(fd_count.saturating_sub(1));
        for _ in 0..fd_count.saturating_sub(1) {
            let (a, b) = UnixStream::pair().expect("unix pair");
            warden_socks.push(a);
            peer_socks.push(b);
        }

        let full_envelope = build_envelope(fd_count);
        // Minimal FD-carrier envelope so SCM_RIGHTS transfers the exact same FD count
        // while the full worker state is passed through an atomic state file on disk.
        let fd_only_envelope = HandoverEnvelope {
            worker_id: full_envelope.worker_id,
            lease_term: full_envelope.lease_term,
            highest_leader_term: full_envelope.highest_leader_term,
            worker_binary_version: full_envelope.worker_binary_version,
            listen_fd_count: fd_count as u16,
            standby_switch_fd_count: 0,
            jobs: Vec::new(),
        };

        let tmp_path = dir.join("fdstore-state.tmp");
        let state_path = dir.join("fdstore-state.bin");
        let standby_state_path = state_path.clone();

        let total_runs = WARMUP + ITERS;
        let (active_sock, standby_sock) = UnixStream::pair().expect("handover pair");

        let standby = thread::spawn(move || {
            let ack = HandoverAck::Accepted {
                standby_pid: std::process::id(),
                standby_version: 2,
            };
            for _ in 0..total_runs {
                let (_fd_env, fds) = recv_handover(&standby_sock).expect("recv_handover");
                let bytes = fs::read(&standby_state_path).expect("read state file");
                let decoded = HandoverEnvelope::decode(&bytes).expect("decode state file");
                debug_assert_eq!(decoded.expected_fd_count().expect("fd count"), fds.len());
                send_handover_ack(&standby_sock, &ack).expect("send_handover_ack");
                drop(fds);
            }
        });

        let mut borrowed: Vec<BorrowedFd<'_>> = Vec::with_capacity(fd_count);
        borrowed.push(listener.as_fd());
        for s in &warden_socks {
            borrowed.push(s.as_fd());
        }

        let mut samples = Vec::with_capacity(ITERS);
        for i in 0..total_runs {
            let start = Instant::now();
            let state_bytes = full_envelope.encode().expect("encode full state");
            fs::write(&tmp_path, &state_bytes).expect("write tmp state");
            fs::rename(&tmp_path, &state_path).expect("rename state");
            let ack =
                send_handover(&active_sock, &fd_only_envelope, &borrowed).expect("send_handover");
            let elapsed = start.elapsed();
            debug_assert!(matches!(ack, HandoverAck::Accepted { .. }));
            if i >= WARMUP {
                samples.push(elapsed);
            }
        }

        standby.join().expect("standby join");
        drop(peer_socks);
        samples
    }

    fn bench_state_file_plus_rebind(fd_count: usize, dir: &Path) -> Vec<Duration> {
        let envelope = build_envelope(fd_count);
        let tmp_path = dir.join("rebind-state.tmp");
        let state_path = dir.join("rebind-state.bin");
        let total_runs = WARMUP + ITERS;

        let mut listener = TcpListener::bind("127.0.0.1:0").expect("initial bind");
        let mut channels: Vec<(UnixStream, UnixStream)> = (0..fd_count.saturating_sub(1))
            .map(|_| UnixStream::pair().expect("pair"))
            .collect();

        let mut samples = Vec::with_capacity(ITERS);
        for i in 0..total_runs {
            let start = Instant::now();
            let bytes = envelope.encode().expect("encode");
            fs::write(&tmp_path, &bytes).expect("write tmp");
            fs::rename(&tmp_path, &state_path).expect("rename");
            drop(listener);
            channels.clear();

            let loaded = fs::read(&state_path).expect("read state");
            let decoded = HandoverEnvelope::decode(&loaded).expect("decode state");
            let new_listener = TcpListener::bind("127.0.0.1:0").expect("rebind listener");
            let mut new_channels = Vec::with_capacity(decoded.jobs.len());
            for _ in 0..decoded.jobs.len() {
                new_channels.push(UnixStream::pair().expect("recreate pair"));
            }
            let elapsed = start.elapsed();

            listener = new_listener;
            channels = new_channels;

            if i >= WARMUP {
                samples.push(elapsed);
            }
        }

        drop(listener);
        drop(channels);
        samples
    }

    pub fn run() {
        let tmp = TempDirGuard::new("live-upgrade-cutover");
        println!(
            "=== rvisor-worker Live Upgrade Cutover Pause Benchmark (warmup={WARMUP}, iters={ITERS}) ==="
        );
        for fd_count in FD_COUNTS {
            let mut s1 = bench_scm_rights_side_by_side(fd_count);
            let mut s2 = bench_fdstore_file_plus_scm(fd_count, tmp.path());
            let mut s3 = bench_state_file_plus_rebind(fd_count, tmp.path());
            print_stats("scm_rights_side_by_side", fd_count, &mut s1);
            print_stats("fdstore_file_plus_scm", fd_count, &mut s2);
            print_stats("state_file_plus_rebind", fd_count, &mut s3);
        }
    }
}

fn main() {
    #[cfg(target_os = "linux")]
    linux_bench::run();

    #[cfg(not(target_os = "linux"))]
    eprintln!("live_upgrade_cutover benchmark requires Linux (AF_UNIX SCM_RIGHTS)");
}
