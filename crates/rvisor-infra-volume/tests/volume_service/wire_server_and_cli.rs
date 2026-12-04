use std::fs;
use std::net::SocketAddr;
use std::process::Command;
use std::process::Stdio;
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use rvisor_infra_volume::{
    LeaseMode, ListenEndpoint, ManualClock, OwnershipMap, ROOT_INODE, VOLUME_PROTO_VERSION,
    VolumeClient, VolumeConfig, VolumeError, VolumeRequest, VolumeResponse, VolumeServer,
    VolumeServiceConfig,
};
use rvisor_protocol::PlacementEpoch;

use crate::harness::{ChildGuard, call, job, make_service, put_extent, temp_dir};

#[test]
fn tcp_and_unix_wire_server_roundtrip() {
    let dir = temp_dir("wire-srv");
    let clock = Arc::new(ManualClock::new(100_000));
    let (store, _log, svc) = make_service(&dir, clock, None, VolumeServiceConfig::default());

    // TCP ephemeral port `127.0.0.1:0`
    let tcp_srv = VolumeServer::bind(ListenEndpoint::parse("127.0.0.1:0").unwrap(), svc.clone())
        .expect("bind tcp");
    let tcp_handle = tcp_srv.spawn();

    let mut client = VolumeClient::connect(tcp_handle.bound_addr()).expect("connect tcp");
    assert_eq!(client.handshake().unwrap(), VOLUME_PROTO_VERSION);

    client
        .call(
            0,
            0,
            VolumeRequest::CreateVolume {
                volume_id: 101,
                config: VolumeConfig::default(),
            },
        )
        .unwrap();
    let sess = match client
        .call(
            0,
            0,
            VolumeRequest::OpenSession {
                volume_id: 101,
                tenant_id: 0,
                job_id: job(42),
                placement_epoch: PlacementEpoch(1),
                client_instance: 0,
                held_leases: vec![],
            },
        )
        .unwrap()
    {
        VolumeResponse::SessionOpened { session_id, .. } => session_id,
        other => panic!("unexpected: {other:?}"),
    };
    let ino = match client
        .call(
            sess,
            1,
            VolumeRequest::Create {
                parent: ROOT_INODE,
                name: "wire.bin".into(),
                mode: 0o644,
                uid: 0,
                gid: 0,
                exclusive: true,
            },
        )
        .unwrap()
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("unexpected: {other:?}"),
    };
    let ep = match client
        .call(
            sess,
            2,
            VolumeRequest::AcquireLease {
                inode: ino,
                mode: LeaseMode::Exclusive,
            },
        )
        .unwrap()
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected: {other:?}"),
    };
    let payload = vec![0xCD; 4096];
    client
        .call(
            sess,
            3,
            VolumeRequest::Publish {
                inode: ino,
                lease_epoch: ep,
                deltas: vec![put_extent(&*store, 0, &payload)],
                mtime_unix_ms: 100_100,
                expected_base_versions: None,
            },
        )
        .unwrap();
    assert_eq!(svc.read_file_bytes(101, ino).unwrap(), payload);

    // Structured wire error check (stale lease epoch -> code 11).
    let err = client
        .call(
            sess,
            4,
            VolumeRequest::Publish {
                inode: ino,
                lease_epoch: ep + 99,
                deltas: vec![],
                mtime_unix_ms: 100_200,
                expected_base_versions: None,
            },
        )
        .unwrap_err();
    assert!(matches!(err, VolumeError::Remote { code: 11, .. }));

    drop(client);
    tcp_handle.shutdown();

    // Unix domain socket inside fresh temp dir
    #[cfg(unix)]
    {
        let sock_path = dir.path().join("vol.sock");
        let spec = format!("unix://{}", sock_path.display());
        let unix_srv = VolumeServer::bind(ListenEndpoint::parse(&spec).unwrap(), svc.clone())
            .expect("bind unix");
        let unix_handle = unix_srv.spawn();

        let mut uclient = VolumeClient::connect_unix(&sock_path).expect("connect unix");
        assert_eq!(uclient.handshake().unwrap(), VOLUME_PROTO_VERSION);
        let roots = match uclient
            .call(0, 0, VolumeRequest::QueryGcRoots { volume_id: 101 })
            .unwrap()
        {
            VolumeResponse::GcRoots(r) => r,
            other => panic!("unexpected: {other:?}"),
        };
        assert!(!roots.root_index_blobs.is_empty());

        drop(uclient);
        unix_handle.shutdown();
    }
}

#[test]
fn cli_binary_serves_ephemeral_tcp_and_writes_addr_file() {
    let dir = temp_dir("cli-bin");
    let blob_dir = dir.path().join("blobs");
    let state_dir = dir.path().join("state");
    let addr_file = dir.path().join("listen.addr");

    let bin = env!("CARGO_BIN_EXE_rvisor-infra-volume");
    let child = Command::new(bin)
        .args([
            "--listen",
            "127.0.0.1:0",
            "--blob-dir",
            blob_dir.to_str().unwrap(),
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--addr-file",
            addr_file.to_str().unwrap(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn rvisor-infra-volume binary");
    let _guard = ChildGuard(child);

    let deadline = Instant::now() + Duration::from_secs(5);
    let addr_text = loop {
        if let Ok(s) = fs::read_to_string(&addr_file)
            && !s.trim().is_empty()
        {
            break s.trim().to_owned();
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for --addr-file"
        );
        thread::sleep(Duration::from_millis(10));
    };

    let sa: SocketAddr = addr_text.parse().expect("valid bound SocketAddr");
    let mut client = VolumeClient::connect_tcp(sa).expect("connect to spawned binary");
    assert_eq!(client.handshake().unwrap(), VOLUME_PROTO_VERSION);

    let created = client
        .call(
            0,
            0,
            VolumeRequest::CreateVolume {
                volume_id: 777,
                config: VolumeConfig::default(),
            },
        )
        .unwrap();
    assert!(matches!(
        created,
        VolumeResponse::VolumeCreated {
            volume_id: 777,
            root_inode: ROOT_INODE,
            ..
        }
    ));
}

#[test]
fn review_regressions_partial_setattr_offset_stalled_recall_and_idle_server_shutdown() {
    let dir = temp_dir("review-reg");
    let clock = Arc::new(ManualClock::new(200_000));
    let (_store, _log, svc) = make_service(
        &dir,
        clock.clone(),
        None,
        VolumeServiceConfig {
            recall_silence_ms: 5_000,
            ..VolumeServiceConfig::default()
        },
    );

    let vol = 200;
    svc.create_volume(
        vol,
        VolumeConfig {
            tenant_id: 1,
            max_bytes: 0,
            max_inodes: 0,
            ownership: OwnershipMap::Offset {
                uid_offset: 100_000,
                gid_offset: 200_000,
            },
            flush_threshold_ops: 64,
        },
    )
    .unwrap();
    let (s1, _, _) = svc
        .open_session(vol, 1, job(1), PlacementEpoch(1), vec![])
        .unwrap();
    let (s2, _, _) = svc
        .open_session(vol, 1, job(2), PlacementEpoch(1), vec![])
        .unwrap();

    // 1. Partial Setattr(uid=Some, gid=None) must NOT double-offset canonical gid.
    let attr = match call(
        &svc,
        s1,
        1,
        VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "own.bin".into(),
            mode: 0o644,
            uid: 10,
            gid: 20,
            exclusive: true,
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr,
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(attr.uid, 100_010);
    assert_eq!(attr.gid, 200_020);

    let after_uid = match call(
        &svc,
        s1,
        2,
        VolumeRequest::Setattr {
            inode: attr.inode,
            mode: None,
            uid: Some(15),
            gid: None,
            size: None,
            mtime_unix_ms: None,
            atime_unix_ms: None,
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr,
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(after_uid.uid, 100_015);
    assert_eq!(
        after_uid.gid, 200_020,
        "gid must not be double-offset when Setattr only updates uid"
    );

    // 2. Non-decreasing ReportRecallProgress must NOT keep extending recall deadline forever.
    let ep = match call(
        &svc,
        s1,
        3,
        VolumeRequest::AcquireLease {
            inode: attr.inode,
            mode: LeaseMode::Exclusive,
        },
    )
    .unwrap()
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected: {other:?}"),
    };
    // Trigger recall at T=200_000 (initial deadline 205_000).
    assert!(matches!(
        call(
            &svc,
            s2,
            1,
            VolumeRequest::AcquireLease {
                inode: attr.inode,
                mode: LeaseMode::Exclusive,
            }
        )
        .unwrap(),
        VolumeResponse::LeasePendingRecall { .. }
    ));
    // First progress at T=203_000 sets baseline bytes_remaining=1024 and extends deadline to 208_000.
    clock.set_ms(203_000);
    call(
        &svc,
        s1,
        4,
        VolumeRequest::ReportRecallProgress {
            inode: attr.inode,
            epoch: ep,
            bytes_remaining: 1024,
        },
    )
    .unwrap();
    // Stalled progress at T=207_000 (same 1024 bytes remaining) must NOT extend past 208_000!
    clock.set_ms(207_000);
    call(
        &svc,
        s1,
        5,
        VolumeRequest::ReportRecallProgress {
            inode: attr.inode,
            epoch: ep,
            bytes_remaining: 1024,
        },
    )
    .unwrap();
    clock.set_ms(208_000);
    assert!(matches!(
        call(
            &svc,
            s2,
            2,
            VolumeRequest::AcquireLease {
                inode: attr.inode,
                mode: LeaseMode::Exclusive,
            }
        )
        .unwrap(),
        VolumeResponse::LeaseGranted { .. }
    ));

    // 3. VolumeServerHandle::shutdown returns promptly while an idle client holds its socket open.
    let server = VolumeServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
        .expect("bind tcp");
    let addr = server.bound_addr().clone();
    let handle = server.spawn();
    let mut idle_client = VolumeClient::connect(&addr).expect("connect idle client");
    assert_eq!(idle_client.handshake().unwrap(), VOLUME_PROTO_VERSION);
    let t0 = std::time::Instant::now();
    handle.shutdown();
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "VolumeServerHandle::shutdown stalled on idle client"
    );
    drop(idle_client);
}

#[cfg(unix)]
#[test]
fn cli_binary_handles_sigterm_cleanly_and_recovers_wal_state() {
    let dir = temp_dir("cli-sigterm");
    let blob_dir = dir.path().join("blobs");
    let state_dir = dir.path().join("state");
    let addr_file_1 = dir.path().join("listen1.addr");
    let addr_file_2 = dir.path().join("listen2.addr");
    let bin = env!("CARGO_BIN_EXE_rvisor-infra-volume");

    let wait_addr = |path: &std::path::Path| -> SocketAddr {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(text) = fs::read_to_string(path)
                && let Ok(addr) = text.trim().parse::<SocketAddr>()
            {
                return addr;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {}",
                path.display()
            );
            thread::sleep(Duration::from_millis(20));
        }
    };

    // 1. Start server, create a volume and file, then send SIGTERM and verify clean exit 0.
    let mut guard1 = ChildGuard(
        Command::new(bin)
            .args([
                "--listen",
                "127.0.0.1:0",
                "--blob-dir",
                blob_dir.to_str().unwrap(),
                "--state-dir",
                state_dir.to_str().unwrap(),
                "--addr-file",
                addr_file_1.to_str().unwrap(),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn rvisor-infra-volume #1"),
    );

    let addr1 = wait_addr(&addr_file_1);
    let mut client1 = VolumeClient::connect_tcp(addr1).expect("connect #1");
    assert_eq!(client1.handshake().unwrap(), VOLUME_PROTO_VERSION);
    client1
        .call(
            0,
            0,
            VolumeRequest::CreateVolume {
                volume_id: 77,
                config: VolumeConfig::default(),
            },
        )
        .unwrap();
    let VolumeResponse::SessionOpened { session_id: s1, .. } = client1
        .call(
            0,
            0,
            VolumeRequest::OpenSession {
                volume_id: 77,
                tenant_id: 0,
                job_id: job(1),
                placement_epoch: PlacementEpoch(1),
                client_instance: 1,
                held_leases: vec![],
            },
        )
        .unwrap()
    else {
        unreachable!();
    };
    let VolumeResponse::Attr { attr: created } = client1
        .call(
            s1,
            1,
            VolumeRequest::Create {
                parent: ROOT_INODE,
                name: "persisted.txt".into(),
                mode: 0o644,
                uid: 0,
                gid: 0,
                exclusive: true,
            },
        )
        .unwrap()
    else {
        unreachable!();
    };
    drop(client1);

    // Send SIGTERM to the tracked child PID and assert clean exit status 0.
    let pid = guard1.0.id();
    let kill_status = Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status()
        .expect("send SIGTERM to child pid");
    assert!(kill_status.success(), "kill -TERM failed: {kill_status:?}");

    let exit_deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(st) = guard1.0.try_wait().expect("try_wait child #1") {
            break st;
        }
        assert!(
            Instant::now() < exit_deadline,
            "rvisor-infra-volume did not exit cleanly after SIGTERM"
        );
        thread::sleep(Duration::from_millis(20));
    };
    assert!(
        status.success(),
        "expected exit code 0 on SIGTERM, got {status:?}"
    );
    drop(guard1);

    // 2. Restart against the same state/blob dirs and verify WAL state was persisted and recovered.
    let _guard2 = ChildGuard(
        Command::new(bin)
            .args([
                "--listen",
                "127.0.0.1:0",
                "--blob-dir",
                blob_dir.to_str().unwrap(),
                "--state-dir",
                state_dir.to_str().unwrap(),
                "--addr-file",
                addr_file_2.to_str().unwrap(),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn rvisor-infra-volume #2"),
    );

    let addr2 = wait_addr(&addr_file_2);
    let mut client2 = VolumeClient::connect_tcp(addr2).expect("connect #2");
    assert_eq!(client2.handshake().unwrap(), VOLUME_PROTO_VERSION);
    let VolumeResponse::SessionOpened { session_id: s2, .. } = client2
        .call(
            0,
            0,
            VolumeRequest::OpenSession {
                volume_id: 77,
                tenant_id: 0,
                job_id: job(2),
                placement_epoch: PlacementEpoch(1),
                client_instance: 1,
                held_leases: vec![],
            },
        )
        .unwrap()
    else {
        unreachable!();
    };
    let VolumeResponse::Attr { attr: recovered } = client2
        .call(
            s2,
            1,
            VolumeRequest::Lookup {
                parent: ROOT_INODE,
                name: "persisted.txt".into(),
            },
        )
        .unwrap()
    else {
        unreachable!();
    };
    assert_eq!(recovered.inode, created.inode);
}
