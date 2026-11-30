#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_protocol::{JobId, LeaderTerm, LeaseTerm};
use rvisor_worker::live_upgrade::{
    HANDOVER_ACK_MAGIC, HANDOVER_ENVELOPE_MAGIC, HANDOVER_FORMAT_VERSION, HandoverAck,
    HandoverEnvelope, HandoverJobRecord, JobRunLayout, MAX_HANDOVER_FDS, MAX_HANDOVER_JOBS,
    UpgradeError, WardenBinaryResolver, format_job_dir_name, parse_job_dir_name, scan_job_run_dirs,
};

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-worker-{prefix}-{}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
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

#[test]
fn job_run_layout_deterministic_and_scannable() {
    let tmp = TempDirGuard::new("u5-layout");
    let root = tmp.path();

    // Empty root scans cleanly.
    assert!(scan_job_run_dirs(root).expect("scan empty").is_empty());

    let jobs = [
        JobId::new(0x002a, 0x0000_0000_0000_00ff),
        JobId::new(0x0001, 0x0000_0000_0000_0007),
        JobId::new(0xffff, u64::MAX),
    ];

    for job_id in jobs {
        let layout = JobRunLayout::for_job(root, job_id);
        let name = format_job_dir_name(job_id);
        assert_eq!(parse_job_dir_name(&name), Some(job_id));

        layout.ensure_dirs().expect("ensure_dirs");
        assert!(layout.job_dir().is_dir());
        assert!(layout.staging_dir().is_dir());
        assert!(layout.nic_dir().is_dir());
        assert_eq!(layout.warden_sock(), layout.job_dir().join("warden.sock"));
        assert_eq!(
            layout.exit_journal_path(),
            layout.job_dir().join("exit.journal")
        );

        // Touch placeholder files simulating warden.sock and exit.journal.
        fs::write(layout.warden_sock(), b"sock").expect("write warden.sock placeholder");
        fs::write(layout.exit_journal_path(), b"exit").expect("write exit.journal placeholder");
    }

    // Add invalid entries that scan_job_run_dirs must ignore.
    let jobs_dir = root.join("jobs");
    fs::create_dir_all(jobs_dir.join("not-a-job-id")).expect("create bogus dir");
    fs::create_dir_all(jobs_dir.join("0001-000000000000000G")).expect("create upper-hex dir");
    fs::write(jobs_dir.join("0001-0000000000000001"), b"regular file").expect("write bogus file");

    let scanned = scan_job_run_dirs(root).expect("scan_job_run_dirs");
    let mut expected = jobs.to_vec();
    expected.sort();
    let recovered_ids: Vec<JobId> = scanned.iter().map(|(id, _)| *id).collect();
    assert_eq!(recovered_ids, expected);

    for (job_id, layout) in &scanned {
        assert_eq!(layout, &JobRunLayout::for_job(root, *job_id));
        assert!(layout.warden_sock().exists());
        assert!(layout.staging_dir().is_dir());
        assert!(layout.nic_dir().is_dir());
    }

    // Removing one job directory removes it from subsequent scans.
    let removed = JobRunLayout::for_job(root, jobs[0]);
    removed.remove_all().expect("remove_all");
    removed.remove_all().expect("remove_all is idempotent");
    let scanned_after = scan_job_run_dirs(root).expect("scan after remove");
    assert_eq!(scanned_after.len(), 2);
    assert!(scanned_after.iter().all(|(id, _)| *id != jobs[0]));
}

#[test]
fn handover_envelope_and_ack_roundtrip_and_bounds() {
    let envelope = HandoverEnvelope {
        worker_id: 42,
        lease_term: LeaseTerm(17),
        highest_leader_term: LeaderTerm(99),
        worker_binary_version: 2026_1130,
        listen_fd_count: 2,
        standby_switch_fd_count: 1,
        jobs: vec![
            HandoverJobRecord {
                job_id: JobId::new(3, 1001),
                attempt: 1,
                epoch: 7,
                runtime_is_bare: false,
                warden_pid: 12_345,
                fd_count: 2,
            },
            HandoverJobRecord {
                job_id: JobId::new(9, 2002),
                attempt: 4,
                epoch: 12,
                runtime_is_bare: true,
                warden_pid: 54_321,
                fd_count: 1,
            },
        ],
    };

    assert_eq!(envelope.expected_fd_count().expect("fd count"), 6);
    let encoded = envelope.encode().expect("encode envelope");
    assert_eq!(&encoded[0..4], &HANDOVER_ENVELOPE_MAGIC);
    assert_eq!(
        u16::from_le_bytes([encoded[4], encoded[5]]),
        HANDOVER_FORMAT_VERSION
    );
    let decoded = HandoverEnvelope::decode(&encoded).expect("decode envelope");
    assert_eq!(decoded, envelope);

    // Corrupt magic must fail.
    let mut bad_magic = encoded.clone();
    bad_magic[0] = b'X';
    assert!(matches!(
        HandoverEnvelope::decode(&bad_magic),
        Err(UpgradeError::Protocol(_))
    ));

    // Unsupported version must fail.
    let mut bad_ver = encoded.clone();
    bad_ver[4..6].copy_from_slice(&99u16.to_le_bytes());
    assert!(matches!(
        HandoverEnvelope::decode(&bad_ver),
        Err(UpgradeError::Protocol(_))
    ));

    // Truncated envelope must fail.
    assert!(matches!(
        HandoverEnvelope::decode(&encoded[..encoded.len() - 1]),
        Err(UpgradeError::Protocol(_))
    ));

    // Invalid runtime_is_bare flag byte must fail.
    let mut bad_bool = encoded.clone();
    // Header is 46 bytes; first job has 10 (job_id) + 4 (attempt) + 8 (epoch) = 22 bytes before bool.
    bad_bool[46 + 22] = 2;
    assert!(matches!(
        HandoverEnvelope::decode(&bad_bool),
        Err(UpgradeError::Protocol(_))
    ));

    // Oversized job count in wire header must fail.
    let mut huge_jobs = encoded.clone();
    huge_jobs[42..46].copy_from_slice(&((MAX_HANDOVER_JOBS as u32) + 1).to_le_bytes());
    assert!(matches!(
        HandoverEnvelope::decode(&huge_jobs),
        Err(UpgradeError::Protocol(_))
    ));

    // Oversized FD total must fail on encode.
    let mut too_many_fds = envelope.clone();
    too_many_fds.listen_fd_count = (MAX_HANDOVER_FDS as u16) + 1;
    assert!(matches!(
        too_many_fds.encode(),
        Err(UpgradeError::Protocol(_))
    ));

    // Ack roundtrip for Accepted and Rejected.
    let accepted = HandoverAck::Accepted {
        standby_pid: 88_888,
        standby_version: 2026_1201,
    };
    let acc_bytes = accepted.encode().expect("encode accepted");
    assert_eq!(&acc_bytes[0..4], &HANDOVER_ACK_MAGIC);
    assert_eq!(
        HandoverAck::decode(&acc_bytes).expect("decode accepted"),
        accepted
    );

    let rejected = HandoverAck::Rejected {
        reason: "schema mismatch".to_owned(),
    };
    let rej_bytes = rejected.encode().expect("encode rejected");
    assert_eq!(
        HandoverAck::decode(&rej_bytes).expect("decode rejected"),
        rejected
    );

    // Corrupt ack magic, version, and discriminant.
    let mut bad_ack = acc_bytes.clone();
    bad_ack[0] = b'Z';
    assert!(matches!(
        HandoverAck::decode(&bad_ack),
        Err(UpgradeError::Protocol(_))
    ));
    let mut bad_ack_ver = acc_bytes.clone();
    bad_ack_ver[4..6].copy_from_slice(&2u16.to_le_bytes());
    assert!(matches!(
        HandoverAck::decode(&bad_ack_ver),
        Err(UpgradeError::Protocol(_))
    ));
    let mut bad_ack_tag = acc_bytes;
    bad_ack_tag[6] = 9;
    assert!(matches!(
        HandoverAck::decode(&bad_ack_tag),
        Err(UpgradeError::Protocol(_))
    ));
}

#[cfg(target_os = "linux")]
#[test]
fn scm_rights_live_listener_and_warden_fds_zero_drop() {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::os::fd::{AsFd, BorrowedFd};
    use std::os::unix::net::UnixStream;
    use std::thread;
    use std::time::Duration;

    use rvisor_worker::live_upgrade::{
        MAX_FDS_PER_BATCH, WorkerUpgradeCoordinator, WorkerUpgradeState, recv_handover,
        send_handover_ack,
    };

    const WARDEN_COUNT: usize = 75;
    const {
        assert!(
            WARDEN_COUNT > MAX_FDS_PER_BATCH,
            "test must exercise multi-batch SCM_RIGHTS"
        );
    }

    // 1. Bind a real TCP listener on 127.0.0.1:0 and verify live traffic BEFORE cutover.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind tcp listener");
    let listen_addr = listener.local_addr().expect("local_addr");

    let pre_client = thread::spawn(move || {
        let mut s = TcpStream::connect(listen_addr).expect("connect pre-cutover");
        s.write_all(b"before-cutover").expect("write pre-cutover");
        let mut buf = [0u8; 6];
        s.read_exact(&mut buf).expect("read pre-cutover reply");
        assert_eq!(&buf, b"ok-pre");
    });
    {
        let (mut srv, _) = listener.accept().expect("accept pre-cutover");
        let mut buf = [0u8; 14];
        srv.read_exact(&mut buf).expect("read pre-cutover");
        assert_eq!(&buf, b"before-cutover");
        srv.write_all(b"ok-pre").expect("reply pre-cutover");
    }
    pre_client.join().expect("pre_client join");

    // 2. Create 75 connected UnixStream pairs simulating live warden control channels.
    let mut worker_warden_ends = Vec::with_capacity(WARDEN_COUNT);
    let mut peer_warden_ends = Vec::with_capacity(WARDEN_COUNT);
    let mut job_records = Vec::with_capacity(WARDEN_COUNT);

    for i in 0..WARDEN_COUNT {
        let (worker_end, peer_end) = UnixStream::pair().expect("unix pair");
        worker_warden_ends.push(worker_end);
        peer_warden_ends.push(peer_end);
        job_records.push(HandoverJobRecord {
            job_id: JobId::new(1, (i as u64) + 1),
            attempt: 1,
            epoch: 3,
            runtime_is_bare: false,
            warden_pid: 10_000 + i as u32,
            fd_count: 1,
        });
    }

    let envelope = HandoverEnvelope {
        worker_id: 77,
        lease_term: LeaseTerm(5),
        highest_leader_term: LeaderTerm(12),
        worker_binary_version: 1,
        listen_fd_count: 1,
        standby_switch_fd_count: 0,
        jobs: job_records,
    };

    // 3. Hand over listener + 75 warden FDs over AF_UNIX SCM_RIGHTS.
    let (active_sock, standby_sock) = UnixStream::pair().expect("handover socketpair");
    let standby_handle = thread::spawn(move || {
        let (recv_env, recv_fds) = recv_handover(&standby_sock).expect("standby recv_handover");
        send_handover_ack(
            &standby_sock,
            &HandoverAck::Accepted {
                standby_pid: std::process::id(),
                standby_version: 2,
            },
        )
        .expect("send_handover_ack");
        (recv_env, recv_fds)
    });

    let mut coordinator = WorkerUpgradeCoordinator::new();
    assert_eq!(coordinator.state(), WorkerUpgradeState::Active);
    coordinator.begin_upgrade().expect("begin_upgrade");
    assert_eq!(coordinator.state(), WorkerUpgradeState::Upgrading);
    // Double-upgrade must be rejected.
    assert!(matches!(
        coordinator.begin_upgrade(),
        Err(UpgradeError::InvalidState { .. })
    ));

    let mut borrowed: Vec<BorrowedFd<'_>> = Vec::with_capacity(1 + WARDEN_COUNT);
    borrowed.push(listener.as_fd());
    for s in &worker_warden_ends {
        borrowed.push(s.as_fd());
    }

    let ack = coordinator
        .execute_handover(&active_sock, &envelope, &borrowed, Duration::from_secs(5))
        .expect("execute_handover");
    assert!(matches!(
        ack,
        HandoverAck::Accepted {
            standby_version: 2,
            ..
        }
    ));
    assert_eq!(coordinator.state(), WorkerUpgradeState::HandedOff);

    // Active worker drops its old copies after ACK; standby owns the live FDs.
    drop(listener);
    drop(worker_warden_ends);

    let (recv_env, mut recv_fds) = standby_handle.join().expect("standby thread join");
    assert_eq!(recv_env, envelope);
    assert_eq!(recv_fds.len(), 1 + WARDEN_COUNT);

    // 4. Standby accepts a new TCP connection on the handed-over listener with zero drops.
    let standby_listener = TcpListener::from(recv_fds.remove(0));
    let post_client = thread::spawn(move || {
        let mut s = TcpStream::connect(listen_addr).expect("connect post-cutover");
        s.write_all(b"after-cutover!").expect("write post-cutover");
        let mut buf = [0u8; 7];
        s.read_exact(&mut buf).expect("read post-cutover reply");
        assert_eq!(&buf, b"ok-post");
    });
    {
        let (mut srv, _) = standby_listener.accept().expect("accept post-cutover");
        let mut buf = [0u8; 14];
        srv.read_exact(&mut buf).expect("read post-cutover");
        assert_eq!(&buf, b"after-cutover!");
        srv.write_all(b"ok-post").expect("reply post-cutover");
    }
    post_client.join().expect("post_client join");

    // 5. Standby exchanges live bytes over all 75 handed-over warden UnixStreams.
    for (idx, (standby_fd, peer)) in recv_fds
        .into_iter()
        .zip(peer_warden_ends.iter_mut())
        .enumerate()
    {
        let mut standby_stream = UnixStream::from(standby_fd);
        let ping = format!("ping-{idx:03}");
        let pong = format!("pong-{idx:03}");
        standby_stream
            .write_all(ping.as_bytes())
            .expect("standby write ping");
        let mut buf = vec![0u8; ping.len()];
        peer.read_exact(&mut buf).expect("peer read ping");
        assert_eq!(buf, ping.as_bytes());

        peer.write_all(pong.as_bytes()).expect("peer write pong");
        standby_stream
            .read_exact(&mut buf)
            .expect("standby read pong");
        assert_eq!(buf, pong.as_bytes());
    }
}

#[cfg(target_os = "linux")]
#[test]
fn atomic_rollback_on_standby_reject_and_crash() {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::os::fd::AsFd;
    use std::os::unix::net::UnixStream;
    use std::thread;
    use std::time::Duration;

    use rvisor_worker::live_upgrade::{
        WorkerUpgradeCoordinator, WorkerUpgradeState, recv_handover, send_handover_ack,
    };

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind listener");
    let listen_addr = listener.local_addr().expect("local_addr");

    let envelope = HandoverEnvelope {
        worker_id: 99,
        lease_term: LeaseTerm(3),
        highest_leader_term: LeaderTerm(8),
        worker_binary_version: 1,
        listen_fd_count: 1,
        standby_switch_fd_count: 0,
        jobs: Vec::new(),
    };

    let mut coordinator = WorkerUpgradeCoordinator::new();

    // Case A: standby explicitly rejects handover -> rolls back Upgrading -> Active.
    {
        let (active_sock, standby_sock) = UnixStream::pair().expect("pair A");
        let standby = thread::spawn(move || {
            let (_env, _fds) = recv_handover(&standby_sock).expect("recv_handover A");
            send_handover_ack(
                &standby_sock,
                &HandoverAck::Rejected {
                    reason: "incompatible schema".to_owned(),
                },
            )
            .expect("send reject ack");
        });

        coordinator.begin_upgrade().expect("begin_upgrade A");
        let err = coordinator
            .execute_handover(
                &active_sock,
                &envelope,
                &[listener.as_fd()],
                Duration::from_secs(5),
            )
            .expect_err("must fail on Rejected");
        assert!(matches!(
            err,
            UpgradeError::Rejected { ref reason } if reason == "incompatible schema"
        ));
        assert_eq!(coordinator.state(), WorkerUpgradeState::Active);
        standby.join().expect("standby A join");

        // Original listener is still open and serving.
        let client = thread::spawn(move || {
            let mut s = TcpStream::connect(listen_addr).expect("connect after reject");
            s.write_all(b"still-alive-a").expect("write");
        });
        let (mut srv, _) = listener.accept().expect("accept after reject");
        let mut buf = [0u8; 13];
        srv.read_exact(&mut buf).expect("read");
        assert_eq!(&buf, b"still-alive-a");
        client.join().expect("client A join");
    }

    // Case B: standby crashes / closes socket before sending ACK -> rolls back to Active.
    {
        let (active_sock, standby_sock) = UnixStream::pair().expect("pair B");
        let standby = thread::spawn(move || {
            let (_env, _fds) = recv_handover(&standby_sock).expect("recv_handover B");
            // Drop socket without sending HandoverAck.
            drop(standby_sock);
        });

        coordinator.begin_upgrade().expect("begin_upgrade B");
        let err = coordinator
            .execute_handover(
                &active_sock,
                &envelope,
                &[listener.as_fd()],
                Duration::from_secs(5),
            )
            .expect_err("must fail on EOF");
        assert!(matches!(err, UpgradeError::Io(_)));
        assert_eq!(coordinator.state(), WorkerUpgradeState::Active);
        standby.join().expect("standby B join");

        // Original listener is still open and serving after crash rollback.
        let client = thread::spawn(move || {
            let mut s = TcpStream::connect(listen_addr).expect("connect after crash");
            s.write_all(b"still-alive-b").expect("write");
        });
        let (mut srv, _) = listener.accept().expect("accept after crash");
        let mut buf = [0u8; 13];
        srv.read_exact(&mut buf).expect("read");
        assert_eq!(&buf, b"still-alive-b");
        client.join().expect("client B join");
    }
}

#[test]
fn warden_binary_resolver_instant_cd_pickup() {
    let tmp = TempDirGuard::new("u6-resolver");
    let bin_dir = tmp.path();
    let resolver = WardenBinaryResolver::new(bin_dir);

    // Empty directory fails closed.
    assert!(matches!(
        resolver.resolve_current(),
        Err(UpgradeError::WardenBinaryNotFound(_))
    ));

    // Missing directory fails closed.
    let missing = WardenBinaryResolver::new(bin_dir.join("does-not-exist"));
    assert!(matches!(
        missing.resolve_current(),
        Err(UpgradeError::WardenBinaryNotFound(_))
    ));

    // Stage v1 binary.
    let v1_path = bin_dir.join("rvisor-warden-v1");
    fs::write(&v1_path, b"warden-v1-binary").expect("write v1");
    let (ver1, path1) = resolver.resolve_current().expect("resolve v1");
    assert_eq!(ver1, 1);
    assert_eq!(path1, v1_path);

    // Stage v2 binary alongside v1 -> immediately resolves v2 while v1 path stays intact.
    let v2_path = bin_dir.join("rvisor-warden-v2");
    fs::write(&v2_path, b"warden-v2-binary").expect("write v2");
    let (ver2, path2) = resolver.resolve_current().expect("resolve v2");
    assert_eq!(ver2, 2);
    assert_eq!(path2, v2_path);
    assert!(path1.is_file());

    // Ignore non-file entries named like a higher version.
    fs::create_dir_all(bin_dir.join("rvisor-warden-v99")).expect("create dir v99");
    let (ver_still_2, _) = resolver.resolve_current().expect("ignore dir v99");
    assert_eq!(ver_still_2, 2);

    // Atomic symlink swap takes precedence (supports controlled rollout & rollback).
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let link = bin_dir.join("rvisor-warden");
        let tmp_link = bin_dir.join(".rvisor-warden.tmp");

        symlink(&v1_path, &link).expect("symlink v1");
        let (ver_link_1, resolved_1) = resolver.resolve_current().expect("resolve symlink v1");
        assert_eq!(ver_link_1, 1);
        assert_eq!(resolved_1, fs::canonicalize(&v1_path).expect("canon v1"));

        // Atomic swap to v2 via rename over symlink.
        symlink(&v2_path, &tmp_link).expect("symlink tmp v2");
        fs::rename(&tmp_link, &link).expect("atomic swap to v2");
        let (ver_link_2, resolved_2) = resolver.resolve_current().expect("resolve symlink v2");
        assert_eq!(ver_link_2, 2);
        assert_eq!(resolved_2, fs::canonicalize(&v2_path).expect("canon v2"));
        // Previously resolved v1 path is unaffected.
        assert_eq!(fs::read(&resolved_1).expect("read v1"), b"warden-v1-binary");

        // Dangling symlink fails closed (does not silently fall back to directory scan).
        symlink(bin_dir.join("rvisor-warden-v404"), &tmp_link).expect("dangling tmp");
        fs::rename(&tmp_link, &link).expect("swap dangling");
        assert!(matches!(
            resolver.resolve_current(),
            Err(UpgradeError::WardenBinaryNotFound(_))
        ));

        // Symlink to a directory fails closed.
        symlink(bin_dir.join("rvisor-warden-v99"), &tmp_link).expect("dir tmp");
        fs::rename(&tmp_link, &link).expect("swap dir link");
        assert!(matches!(
            resolver.resolve_current(),
            Err(UpgradeError::WardenBinaryNotFound(_))
        ));
    }
}
