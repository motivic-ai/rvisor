#![forbid(unsafe_code)]
#![cfg(target_os = "linux")]

//! Adversarial end-to-end integration tests for Wave 3 D9 (`#2586`):
//!
//! 1. **Job dies mid-handover**: control socket & NIC drop between Phase 1 prepare and Phase 2
//!    commit -> handover completes for surviving jobs without wedging, dead job is detected,
//!    detached from `WorkerNet`, and cleaned up cleanly.
//! 2. **Standby finds stale/orphaned tasks**: standby reconciles stale/orphaned job directories
//!    on disk plus dead-PID / exit-journal records in `HandoverEnvelope` alongside healthy live
//!    jobs -> orphans are pruned and dead jobs detached while live jobs are adopted intact.
//! 3. **Failed uplink / thread-start rollback**: Phase 1 `FailUplinkPrepare` and
//!    `FailSwitchThreadSpawn` faults abort with zero SHM writes and send `HandoverAck::Rejected`;
//!    active worker rolls back to `WorkerUpgradeState::Active` leaving `WorkerNet` and live
//!    sandboxes uninterrupted, and a subsequent healthy retry succeeds.
//! 4. **End-to-end `run_upgrade_handover_loop` with `WorkerNet`**: real `rvisor-worker` binary
//!    started with `--net` + `--upgrade-handover-socket` rolls back on standby Phase 1 rejection
//!    and transfers `--listen` FD + live `WorkerNet` on healthy `StandbyHandoverSession` commit.

use std::fs;
use std::net::{Ipv4Addr, SocketAddr, TcpListener, UdpSocket};
use std::os::fd::AsFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{
    JobId, JoinResponse, LeaderTerm, LeaseRenewResponse, LeaseTerm, PROTOCOL_VERSION,
    PlacementEpoch, WorkerMessage,
};
use rvisor_worker::live_upgrade::{
    DeadHandoverJobReason, HandoverAck, HandoverEnvelope, HandoverJobRecord, JobRunLayout,
    StandbyHandoverSession, UpgradeError, WorkerUpgradeCoordinator, WorkerUpgradeState,
};
use rvisor_worker::net::{EgressUplinkMode, NetConfig, StandbyNetPrepareFault, WorkerNet};
use rvisor_worker::wire::{read_worker_frame, write_worker_frame_with_version};
use rvisor_worker_switch::{
    NonceGenerator, TunnelCrypto, TunnelHeader, WardenShmNicHandle, encode_tunnel_datagram,
};

struct ChildGuard(Child);

impl ChildGuard {
    fn id(&self) -> u32 {
        self.0.id()
    }

    fn wait_timeout(&mut self, timeout: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Ok(Some(status)) = self.0.try_wait() {
                return Some(status);
            }
            thread::sleep(Duration::from_millis(10));
        }
        self.0.try_wait().ok().flatten()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        thread::sleep(Duration::from_millis(5));
    }
    pred()
}

fn attach_nic(net: &WorkerNet, tmp: &Path, job_id: JobId, lease: Instant) -> WardenShmNicHandle {
    let sock_path = tmp.join(format!("warden-{}-{}.nic", job_id.shard, job_id.sequence));
    let listener = UnixListener::bind(&sock_path).expect("bind nic listener");
    let me = std::process::id();
    let accept_thread = thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept worker nic connection");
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
    let handle = accept_thread.join().expect("join nic accept thread");
    let _ = fs::remove_file(&sock_path);
    handle
}

fn test_net_config(egress_uplink: EgressUplinkMode) -> NetConfig {
    NetConfig {
        tenant_id: 42,
        egress_blocks: vec![
            (Ipv4Addr::new(198, 51, 100, 10), 10_000, 1024),
            (Ipv4Addr::new(198, 51, 100, 10), 11_024, 1024),
            (Ipv4Addr::new(198, 51, 100, 10), 12_048, 1024),
            (Ipv4Addr::new(198, 51, 100, 10), 13_072, 1024),
        ],
        egress_uplink,
        egress_uplink_allow: Vec::new(),
        egress_uplink_deny: Vec::new(),
        ..NetConfig::default()
    }
}

fn send_test_tunnel_datagram(dst: SocketAddr, region_id: u16, tunnel_key: [u8; 32]) {
    let crypto = TunnelCrypto {
        inter_region_key: tunnel_key,
        inter_region_key_id: 0,
        intra_region_key: None,
    };
    let nonce_gen = NonceGenerator::new();
    let hdr = TunnelHeader::unknown_sandbox(
        JobId::new(9, 999),
        42,
        PlacementEpoch(1),
        region_id.wrapping_add(1),
        region_id,
    );
    let datagram =
        encode_tunnel_datagram(hdr, &[], &crypto, &nonce_gen).expect("encode tunnel datagram");
    let sender = UdpSocket::bind("127.0.0.1:0").expect("bind test tunnel sender");
    sender
        .send_to(&datagram, dst)
        .expect("send test tunnel datagram");
}

fn spawn_and_reap_exited_pid() -> u32 {
    let mut child = Command::new("/bin/true")
        .spawn()
        .expect("spawn short-lived process");
    let pid = child.id();
    let _ = child.wait();
    pid
}

#[test]
fn job_dies_mid_handover_completes_for_survivors_and_cleans_up_dead_job() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let run_root = tmp.path().join("run");
    let nic_dir = tmp.path().join("nics");
    fs::create_dir_all(&nic_dir).unwrap();

    let cfg = test_net_config(EgressUplinkMode::None);
    let worker_id = 101;
    let region_id = 3;
    let tunnel_key = [0x11; 32];

    let active_net =
        WorkerNet::start(&cfg, worker_id, region_id, tunnel_key).expect("start active WorkerNet");
    let lease = Instant::now() + Duration::from_secs(60);

    let job_live = JobId::new(1, 1001);
    let job_dying = JobId::new(1, 1002);

    JobRunLayout::for_job(&run_root, job_live)
        .ensure_dirs()
        .unwrap();
    JobRunLayout::for_job(&run_root, job_dying)
        .ensure_dirs()
        .unwrap();

    let _live_nic = attach_nic(&active_net, &nic_dir, job_live, lease);
    let dying_nic = attach_nic(&active_net, &nic_dir, job_dying, lease);
    assert_eq!(active_net.attached_sandbox_count(), 2);
    assert_eq!(active_net.free_egress_block_count(), 2);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let (live_ctl, _live_peer) = UnixStream::pair().unwrap();
    let (dying_ctl, dying_peer) = UnixStream::pair().unwrap();
    let my_pid = std::process::id();

    let envelope = HandoverEnvelope {
        worker_id,
        lease_term: LeaseTerm(7),
        highest_leader_term: LeaderTerm(19),
        worker_binary_version: 2,
        listen_fd_count: 1,
        standby_switch_fd_count: 0,
        jobs: vec![
            HandoverJobRecord {
                job_id: job_live,
                attempt: 1,
                epoch: 1,
                runtime_is_bare: false,
                warden_pid: my_pid,
                fd_count: 1,
            },
            HandoverJobRecord {
                job_id: job_dying,
                attempt: 1,
                epoch: 1,
                runtime_is_bare: false,
                warden_pid: my_pid,
                fd_count: 1,
            },
        ],
    };

    let (active_sock, standby_sock) = UnixStream::pair().unwrap();
    let (prepared_tx, prepared_rx) = mpsc::channel::<()>();
    let (killed_tx, killed_rx) = mpsc::channel::<()>();

    // Helper thread kills `job_dying` (closing its control socket peer and SHM NIC)
    // strictly BETWEEN Phase 1 prepare and Phase 2 commit.
    let killer = thread::spawn(move || {
        prepared_rx.recv().expect("wait for Phase 1 prepare");
        drop(dying_peer);
        drop(dying_nic);
        killed_tx.send(()).expect("signal job_dying killed");
    });

    let standby_cfg = cfg.clone();
    let standby_run_root = run_root.clone();
    let standby_thread = thread::spawn(move || {
        let session = StandbyHandoverSession::prepare(
            &standby_sock,
            Some((&standby_cfg, worker_id, region_id, tunnel_key)),
        )
        .expect("standby Phase 1 prepare");
        assert_eq!(session.standby_net().unwrap().sandbox_count(), 2);

        // Trigger mid-handover death of `job_dying` before sending HandoverAck::Accepted.
        prepared_tx.send(()).expect("notify killer");
        killed_rx.recv().expect("wait for killer");

        let committed = session
            .accept_and_commit(&standby_sock, std::process::id(), 3)
            .expect("standby accept_and_commit must not wedge when a job dies mid-handover");
        committed
            .reconcile(Some(&standby_run_root))
            .expect("reconcile committed handover")
    });

    let mut coordinator = WorkerUpgradeCoordinator::new();
    coordinator.begin_upgrade().unwrap();
    let listen_fds = [listener.as_fd()];
    let job_fds = [live_ctl.as_fd(), dying_ctl.as_fd()];

    let outcome = coordinator
        .execute_handover_with_net(
            &active_sock,
            &envelope,
            &listen_fds,
            &job_fds,
            Some(&active_net),
            Duration::from_secs(10),
        )
        .expect("active execute_handover_with_net");
    assert_eq!(coordinator.state(), WorkerUpgradeState::HandedOff);
    assert!(matches!(outcome.ack, HandoverAck::Accepted { .. }));

    killer.join().expect("join killer");
    let reconciled = standby_thread.join().expect("join standby");

    // Surviving job adopted cleanly; dead job detected, detached, and cleaned up.
    assert_eq!(reconciled.adopted_jobs.len(), 1);
    assert_eq!(reconciled.adopted_jobs[0].record.job_id, job_live);
    assert_eq!(reconciled.adopted_jobs[0].fds.len(), 1);

    assert_eq!(reconciled.dead_jobs.len(), 1);
    assert_eq!(reconciled.dead_jobs[0].record.job_id, job_dying);
    assert_eq!(
        reconciled.dead_jobs[0].reason,
        DeadHandoverJobReason::ControlSocketClosed
    );

    let new_net = reconciled.net.expect("standby WorkerNet");
    assert_eq!(new_net.attached_sandbox_count(), 1);
    assert_eq!(
        new_net.free_egress_block_count(),
        3,
        "dead job's egress block must be returned on detach"
    );
    assert!(
        JobRunLayout::for_job(&run_root, job_live)
            .job_dir()
            .exists()
    );
    assert!(
        !JobRunLayout::for_job(&run_root, job_dying)
            .job_dir()
            .exists()
    );
    assert!(reconciled.pruned_orphan_dirs.contains(&job_dying));

    new_net.stop();
    active_net.stop();
}

#[test]
fn standby_reconciles_stale_orphaned_tasks_and_dead_pids_while_adopting_live_jobs() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let run_root = tmp.path().join("run");
    let nic_dir = tmp.path().join("nics");
    fs::create_dir_all(&nic_dir).unwrap();

    let cfg = test_net_config(EgressUplinkMode::None);
    let worker_id = 102;
    let region_id = 3;
    let tunnel_key = [0x22; 32];

    let active_net =
        WorkerNet::start(&cfg, worker_id, region_id, tunnel_key).expect("start active WorkerNet");
    let lease = Instant::now() + Duration::from_secs(60);

    let job_live = JobId::new(2, 2001);
    let job_dead_pid = JobId::new(2, 2002);
    let job_exit_journal = JobId::new(2, 2003);
    let orphan_a = JobId::new(2, 9001);
    let orphan_b = JobId::new(2, 9002);

    for job in [job_live, job_dead_pid, job_exit_journal, orphan_a, orphan_b] {
        JobRunLayout::for_job(&run_root, job).ensure_dirs().unwrap();
    }
    fs::write(
        JobRunLayout::for_job(&run_root, job_exit_journal).exit_journal_path(),
        b"exited",
    )
    .unwrap();

    let _nic_live = attach_nic(&active_net, &nic_dir, job_live, lease);
    let _nic_dead_pid = attach_nic(&active_net, &nic_dir, job_dead_pid, lease);
    let _nic_exit_j = attach_nic(&active_net, &nic_dir, job_exit_journal, lease);
    assert_eq!(active_net.attached_sandbox_count(), 3);
    assert_eq!(active_net.free_egress_block_count(), 1);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let (live_ctl, _live_peer) = UnixStream::pair().unwrap();
    let (dead_pid_ctl, _dead_pid_peer) = UnixStream::pair().unwrap();
    let (exit_j_ctl, _exit_j_peer) = UnixStream::pair().unwrap();

    let dead_pid = spawn_and_reap_exited_pid();
    let my_pid = std::process::id();

    let envelope = HandoverEnvelope {
        worker_id,
        lease_term: LeaseTerm(8),
        highest_leader_term: LeaderTerm(20),
        worker_binary_version: 2,
        listen_fd_count: 1,
        standby_switch_fd_count: 0,
        jobs: vec![
            HandoverJobRecord {
                job_id: job_live,
                attempt: 1,
                epoch: 1,
                runtime_is_bare: false,
                warden_pid: my_pid,
                fd_count: 1,
            },
            HandoverJobRecord {
                job_id: job_dead_pid,
                attempt: 1,
                epoch: 1,
                runtime_is_bare: false,
                warden_pid: dead_pid,
                fd_count: 1,
            },
            HandoverJobRecord {
                job_id: job_exit_journal,
                attempt: 1,
                epoch: 1,
                runtime_is_bare: false,
                warden_pid: my_pid,
                fd_count: 1,
            },
        ],
    };

    let (active_sock, standby_sock) = UnixStream::pair().unwrap();
    let standby_cfg = cfg.clone();
    let standby_run_root = run_root.clone();
    let standby_thread = thread::spawn(move || {
        let session = StandbyHandoverSession::prepare(
            &standby_sock,
            Some((&standby_cfg, worker_id, region_id, tunnel_key)),
        )
        .expect("standby prepare");
        let committed = session
            .accept_and_commit(&standby_sock, std::process::id(), 3)
            .expect("standby commit");
        committed
            .reconcile(Some(&standby_run_root))
            .expect("reconcile standby handover")
    });

    let mut coordinator = WorkerUpgradeCoordinator::new();
    coordinator.begin_upgrade().unwrap();
    let listen_fds = [listener.as_fd()];
    let job_fds = [live_ctl.as_fd(), dead_pid_ctl.as_fd(), exit_j_ctl.as_fd()];

    coordinator
        .execute_handover_with_net(
            &active_sock,
            &envelope,
            &listen_fds,
            &job_fds,
            Some(&active_net),
            Duration::from_secs(10),
        )
        .expect("execute_handover_with_net");

    let reconciled = standby_thread.join().expect("join standby");

    assert_eq!(reconciled.adopted_jobs.len(), 1);
    assert_eq!(reconciled.adopted_jobs[0].record.job_id, job_live);
    assert_eq!(reconciled.dead_jobs.len(), 2);
    assert_eq!(reconciled.dead_jobs[0].record.job_id, job_dead_pid);
    assert_eq!(
        reconciled.dead_jobs[0].reason,
        DeadHandoverJobReason::ProcessExited
    );
    assert_eq!(reconciled.dead_jobs[1].record.job_id, job_exit_journal);
    assert_eq!(
        reconciled.dead_jobs[1].reason,
        DeadHandoverJobReason::ExitJournalPresent
    );

    let new_net = reconciled.net.expect("standby WorkerNet");
    assert_eq!(new_net.attached_sandbox_count(), 1);
    assert_eq!(new_net.free_egress_block_count(), 3);

    assert!(
        JobRunLayout::for_job(&run_root, job_live)
            .job_dir()
            .exists()
    );
    for stale in [job_dead_pid, job_exit_journal, orphan_a, orphan_b] {
        assert!(
            !JobRunLayout::for_job(&run_root, stale).job_dir().exists(),
            "stale/orphan job dir {stale} must be pruned"
        );
        assert!(reconciled.pruned_orphan_dirs.contains(&stale));
    }

    new_net.stop();
    active_net.stop();
}

#[test]
fn failed_uplink_and_thread_prepare_rolls_back_and_retry_succeeds() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let cfg = test_net_config(EgressUplinkMode::Host);
    let worker_id = 103;
    let region_id = 3;
    let tunnel_key = [0x33; 32];

    let active_net =
        WorkerNet::start(&cfg, worker_id, region_id, tunnel_key).expect("start active WorkerNet");
    let tunnel_addr = active_net.tunnel_addr();
    let lease = Instant::now() + Duration::from_secs(60);

    let job_a = JobId::new(3, 3001);
    let job_b = JobId::new(3, 3002);
    let _nic_a = attach_nic(&active_net, tmp.path(), job_a, lease);
    let _nic_b = attach_nic(&active_net, tmp.path(), job_b, lease);
    assert_eq!(active_net.attached_sandbox_count(), 2);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let (ctl_a, _peer_a) = UnixStream::pair().unwrap();
    let (ctl_b, _peer_b) = UnixStream::pair().unwrap();
    let my_pid = std::process::id();

    let envelope = HandoverEnvelope {
        worker_id,
        lease_term: LeaseTerm(9),
        highest_leader_term: LeaderTerm(21),
        worker_binary_version: 2,
        listen_fd_count: 1,
        standby_switch_fd_count: 0,
        jobs: vec![
            HandoverJobRecord {
                job_id: job_a,
                attempt: 1,
                epoch: 1,
                runtime_is_bare: false,
                warden_pid: my_pid,
                fd_count: 1,
            },
            HandoverJobRecord {
                job_id: job_b,
                attempt: 1,
                epoch: 1,
                runtime_is_bare: false,
                warden_pid: my_pid,
                fd_count: 1,
            },
        ],
    };

    let mut coordinator = WorkerUpgradeCoordinator::new();
    let listen_fds = [listener.as_fd()];
    let job_fds = [ctl_a.as_fd(), ctl_b.as_fd()];

    // Inject both Phase 1 faults (uplink prepare failure, switch thread spawn failure)
    // and verify atomic rollback + uninterrupted active WorkerNet each time.
    for (idx, fault) in [
        StandbyNetPrepareFault::FailUplinkPrepare,
        StandbyNetPrepareFault::FailSwitchThreadSpawn,
    ]
    .into_iter()
    .enumerate()
    {
        let (active_sock, standby_sock) = UnixStream::pair().unwrap();
        let standby_cfg = cfg.clone();

        let standby_thread = thread::spawn(move || {
            let err = match StandbyHandoverSession::prepare_or_reject_with_fault(
                &standby_sock,
                Some((&standby_cfg, worker_id, region_id, tunnel_key)),
                fault,
            ) {
                Ok(_) => panic!("injected fault {fault:?} must fail Phase 1 prepare"),
                Err(err) => err,
            };
            assert!(
                matches!(err, UpgradeError::SwitchUpgrade(_)),
                "expected SwitchUpgrade error for {fault:?}, got {err:?}"
            );
        });

        coordinator.begin_upgrade().unwrap();
        let err = coordinator
            .execute_handover_with_net(
                &active_sock,
                &envelope,
                &listen_fds,
                &job_fds,
                Some(&active_net),
                Duration::from_secs(10),
            )
            .expect_err("active handover must roll back on Phase 1 standby failure");
        assert!(
            matches!(err, UpgradeError::Rejected { .. }),
            "expected UpgradeError::Rejected for {fault:?}, got {err:?}"
        );
        standby_thread.join().expect("join standby thread");

        assert_eq!(coordinator.state(), WorkerUpgradeState::Active);
        assert_eq!(active_net.attached_sandbox_count(), 2);
        assert_eq!(active_net.switch().registered_sandbox_count(), 2);
        assert_eq!(active_net.tunnel_addr(), tunnel_addr);

        let expected_rx = (idx as u64) + 1;
        send_test_tunnel_datagram(tunnel_addr, region_id, tunnel_key);
        assert!(
            wait_until(Duration::from_secs(5), || {
                active_net.switch().stats().tunnel_rx_datagrams == expected_rx
            }),
            "active switch stopped receiving tunnel datagrams after rollback #{expected_rx}"
        );
    }

    // Subsequent retry handover with healthy config succeeds cleanly!
    let (active_sock, standby_sock) = UnixStream::pair().unwrap();
    let standby_cfg = cfg.clone();
    let standby_thread = thread::spawn(move || {
        let session = StandbyHandoverSession::prepare_or_reject(
            &standby_sock,
            Some((&standby_cfg, worker_id, region_id, tunnel_key)),
        )
        .expect("healthy retry prepare");
        session
            .accept_and_commit(&standby_sock, std::process::id(), 3)
            .expect("healthy retry commit")
    });

    coordinator.begin_upgrade().unwrap();
    let outcome = coordinator
        .execute_handover_with_net(
            &active_sock,
            &envelope,
            &listen_fds,
            &job_fds,
            Some(&active_net),
            Duration::from_secs(10),
        )
        .expect("healthy retry handover must succeed");
    assert_eq!(coordinator.state(), WorkerUpgradeState::HandedOff);
    assert!(matches!(outcome.ack, HandoverAck::Accepted { .. }));

    let committed = standby_thread.join().expect("join standby retry");
    assert!(committed.left_out.is_empty());
    let new_net = committed.net.expect("standby committed WorkerNet");
    assert_eq!(new_net.tunnel_addr(), tunnel_addr);
    assert_eq!(new_net.attached_sandbox_count(), 2);

    active_net.stop();
    drop(active_net);

    send_test_tunnel_datagram(tunnel_addr, region_id, tunnel_key);
    assert!(
        wait_until(Duration::from_secs(5), || {
            new_net.switch().stats().tunnel_rx_datagrams == 1
        }),
        "standby switch did not receive tunnel datagram after retry commit"
    );
    new_net.stop();
}

#[test]
fn run_upgrade_handover_loop_transfers_listen_fd_and_worker_net_e2e() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let cp_listener = TcpListener::bind("127.0.0.1:0").expect("bind mock control plane");
    let cp_addr = cp_listener.local_addr().unwrap();

    let worker_id = 99u64;
    let region_id = 0u16;
    let tunnel_key = [0xAB; 32];

    let stop_cp = Arc::new(AtomicBool::new(false));
    let cp_thread = {
        let stop = Arc::clone(&stop_cp);
        thread::spawn(move || {
            let Ok((mut stream, _)) = cp_listener.accept() else {
                return;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
            let Ok(Some((hdr, WorkerMessage::JoinRequest(_)))) = read_worker_frame(&mut stream)
            else {
                return;
            };
            let resp = WorkerMessage::JoinResponse(JoinResponse {
                negotiated_protocol_version: PROTOCOL_VERSION,
                worker_id,
                lease_term: LeaseTerm(5),
                lease_duration_ms: 5_000,
                fence_margin_ms: 500,
                telemetry_interval_ms: 1_000,
                tunnel_key,
            });
            if write_worker_frame_with_version(
                &mut stream,
                PROTOCOL_VERSION,
                &resp,
                hdr.correlation_id,
            )
            .is_err()
            {
                return;
            }
            while !stop.load(Ordering::Acquire) {
                match read_worker_frame(&mut stream) {
                    Ok(Some((fhdr, WorkerMessage::LeaseRenewRequest(req)))) => {
                        let reply = WorkerMessage::LeaseRenewResponse(LeaseRenewResponse {
                            worker_id: req.worker_id,
                            lease_term: req.current_lease_term,
                            lease_duration_ms: 5_000,
                            fence_margin_ms: 500,
                            accepted: true,
                        });
                        let _ = write_worker_frame_with_version(
                            &mut stream,
                            PROTOCOL_VERSION,
                            &reply,
                            fhdr.correlation_id,
                        );
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => break,
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) => {}
                    Err(_) => break,
                }
            }
        })
    };

    let handover_sock = tmp.path().join("handover.sock");
    let addr_file = tmp.path().join("worker.addr");
    let blob_dir = tmp.path().join("blobs");
    let journal_dir = tmp.path().join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();

    let worker_bin = PathBuf::from(env!("CARGO_BIN_EXE_rvisor-worker"));
    let mut worker = ChildGuard(
        Command::new(&worker_bin)
            .args([
                "--control-plane",
                &cp_addr.to_string(),
                "--listen",
                "127.0.0.1:0",
                "--addr-file",
                addr_file.to_str().unwrap(),
                "--blob-dir",
                blob_dir.to_str().unwrap(),
                "--journal-dir",
                journal_dir.to_str().unwrap(),
                "--net",
                "--net-tunnel-bind",
                "127.0.0.1:0",
                "--upgrade-handover-socket",
                handover_sock.to_str().unwrap(),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn rvisor-worker with --net and --upgrade-handover-socket"),
    );

    // Wait for worker to finish joining and bind its handover socket.
    assert!(
        wait_until(Duration::from_secs(5), || {
            addr_file.exists() && handover_sock.exists()
        }),
        "worker did not write addr_file and bind handover_sock within 5s"
    );

    let standby_cfg = NetConfig::default();

    // Probe 1: Phase 1 fault injection causes standby rejection; active worker rolls back cleanly.
    {
        let sock1 = UnixStream::connect(&handover_sock).expect("connect handover sock (probe 1)");
        sock1
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        sock1
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let err = match StandbyHandoverSession::prepare_or_reject_with_fault(
            &sock1,
            Some((&standby_cfg, worker_id, region_id, tunnel_key)),
            StandbyNetPrepareFault::FailUplinkPrepare,
        ) {
            Ok(_) => panic!("expected injected uplink fault to fail Phase 1"),
            Err(err) => err,
        };
        assert!(matches!(err, UpgradeError::SwitchUpgrade(_)));
    }

    // Probe 2: Because active worker rolled back to Active, a healthy handover commits cleanly
    // and transfers BOTH the `--listen` FD and the live `WorkerNet` switch!
    let committed = {
        let sock2 = UnixStream::connect(&handover_sock).expect("connect handover sock (probe 2)");
        sock2
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        sock2
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let session = StandbyHandoverSession::prepare_or_reject(
            &sock2,
            Some((&standby_cfg, worker_id, region_id, tunnel_key)),
        )
        .expect("standby prepare with live WorkerNet");
        assert_eq!(session.envelope.worker_id, worker_id);
        assert_eq!(session.envelope.lease_term, LeaseTerm(5));
        assert_eq!(session.envelope.listen_fd_count, 1);
        assert_eq!(session.envelope.standby_switch_fd_count, 1);
        assert!(session.standby_net().is_some());

        session
            .accept_and_commit(&sock2, std::process::id(), 2)
            .expect("standby accept_and_commit")
    };

    assert_eq!(committed.listen_fds.len(), 1);
    assert!(committed.left_out.is_empty());
    let new_net = committed
        .net
        .expect("run_upgrade_handover_loop must transfer live WorkerNet");
    let inherited_tunnel_addr = new_net.tunnel_addr();
    assert_ne!(inherited_tunnel_addr.port(), 0);

    // Send SIGTERM to the old worker; inherited tunnel socket continues receiving datagrams.
    let pid = rustix::process::Pid::from_raw(worker.id() as i32).expect("valid worker pid");
    rustix::process::kill_process(pid, rustix::process::Signal::TERM).expect("send SIGTERM");
    let status = worker
        .wait_timeout(Duration::from_secs(5))
        .expect("worker must exit on SIGTERM");
    assert!(
        status.success(),
        "expected clean exit 0 on SIGTERM, got {status:?}"
    );

    send_test_tunnel_datagram(inherited_tunnel_addr, region_id, tunnel_key);
    assert!(
        wait_until(Duration::from_secs(5), || {
            new_net.switch().stats().tunnel_rx_datagrams == 1
        }),
        "inherited WorkerNet did not receive tunnel datagram after old worker exited"
    );

    new_net.stop();
    stop_cp.store(true, Ordering::Release);
    let _ = cp_thread.join();
}
