use std::fs;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use rvisor_protocol::{
    JoinResponse, LeaseRenewResponse, LeaseTerm, PROTOCOL_VERSION, WorkerMessage,
};
use rvisor_worker::wire::{read_worker_frame, write_worker_frame_with_version};

use crate::harness::{ChildGuard, new_temp_dir, send_signal, wait_for_addr_file, worker_bin};

#[test]
fn upgrade_handover_sock_mode_exchange_and_cleanup() {
    let tmp = new_temp_dir("rvisor-worker-handover-sock");
    let cp_listener = TcpListener::bind("127.0.0.1:0").expect("bind mock control plane");
    let cp_addr = cp_listener.local_addr().unwrap();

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
                worker_id: 99,
                lease_term: LeaseTerm(5),
                lease_duration_ms: 5_000,
                fence_margin_ms: 500,
                telemetry_interval_ms: 1_000,
                tunnel_key: [0u8; 32],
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

    let mut worker = ChildGuard(
        Command::new(worker_bin())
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
                "--upgrade-handover-socket",
                handover_sock.to_str().unwrap(),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn rvisor-worker with --upgrade-handover-sock"),
    );

    let _listen_addr = wait_for_addr_file(&addr_file, Duration::from_secs(5));

    // Confirm handover socket exists with strict 0600 permissions.
    let meta = fs::metadata(&handover_sock).expect("handover socket exists");
    assert_eq!(
        meta.permissions().mode() & 0o777,
        0o600,
        "handover socket must have 0600 permissions"
    );

    // Connect and perform a handover probe exchange on Linux (where SCM_RIGHTS is supported).
    #[cfg(target_os = "linux")]
    {
        use rvisor_worker::live_upgrade::{HandoverAck, recv_handover, send_handover_ack};

        // First probe: receive envelope + 1 listen FD, reply Rejected to exercise atomic rollback.
        let sock1 = UnixStream::connect(&handover_sock).expect("connect handover sock (probe 1)");
        sock1
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let (env1, fds1) = recv_handover(&sock1).expect("recv_handover probe 1");
        assert_eq!(env1.worker_id, 99);
        assert_eq!(env1.lease_term, LeaseTerm(5));
        assert_eq!(env1.listen_fd_count, 1);
        assert_eq!(fds1.len(), 1);
        send_handover_ack(
            &sock1,
            &HandoverAck::Rejected {
                reason: "probe".to_owned(),
            },
        )
        .expect("send Rejected ack");
        drop(sock1);

        // Second exchange: because rollback returned to Active, a second handover succeeds.
        let sock2 = UnixStream::connect(&handover_sock).expect("connect handover sock (probe 2)");
        sock2
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let (env2, fds2) = recv_handover(&sock2).expect("recv_handover probe 2");
        assert_eq!(env2.worker_id, 99);
        assert_eq!(fds2.len(), 1);
        send_handover_ack(
            &sock2,
            &HandoverAck::Accepted {
                standby_pid: std::process::id(),
                standby_version: 2,
            },
        )
        .expect("send Accepted ack");
        drop(sock2);
    }

    #[cfg(not(target_os = "linux"))]
    {
        let _sock = UnixStream::connect(&handover_sock).expect("connect handover sock");
    }

    // Graceful SIGTERM exits 0 and removes the handover socket file.
    send_signal(worker.id(), "TERM");
    let status = worker
        .wait_timeout(Duration::from_secs(5))
        .expect("worker must exit on SIGTERM");
    assert!(
        status.success(),
        "expected clean exit 0 on SIGTERM, got {status:?}"
    );
    assert!(
        !handover_sock.exists(),
        "clean shutdown must remove --upgrade-handover-sock"
    );

    stop_cp.store(true, Ordering::Release);
    let _ = cp_thread.join();
}
