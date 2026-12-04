#![forbid(unsafe_code)]

//! 3-Node Raft Volume Commit, Failover, and TCP Client Retry Integration Tests.
//!
//! For the `--release` 3-node Raft commit & failover benchmark, run:
//! ```sh
//! cargo bench -p rvisor-infra-volume --bench raft_failover_bench
//! ```

#[allow(dead_code)]
#[path = "support/raft_failover_harness.rs"]
mod harness;

use std::sync::Arc;

use rvisor_infra_log::raft::{ReplicatedLog, WalDurability};
use rvisor_infra_volume::{
    EXTENT_ALIGN, HeldLease, LeaseMode, ManualClock, ROOT_INODE, RaftVolumeLog,
    VOLUME_PROTO_VERSION, VolumeClient, VolumeConfig, VolumeError, VolumeId, VolumeLog,
    VolumeRequest, VolumeResponse,
};
use rvisor_protocol::PlacementEpoch;

use harness::*;

#[test]
fn raft_3node_volume_commit_leader_failover_and_stale_leader_rejection() {
    let mut cluster = RaftVolumeCluster::start_3node("failover-basic", WalDurability::Fdatasync);
    let clock = Arc::new(ManualClock::new(10_000));

    let leader1 = cluster
        .wait_for_leader(ELECTION_TIMEOUT, None)
        .expect("initial leader");
    let leader1_id = leader1.node_id();
    let term1 = leader1.leader_term();

    // Follower must reject writes with VolumeError::NotLeader even before failover.
    let pre_follower = cluster.follower_of(leader1_id);
    let pre_follower_log = RaftVolumeLog::new(Arc::clone(&pre_follower));
    let pre_err = pre_follower_log
        .append(b"unauthorized-follower-write")
        .expect_err("follower must reject append");
    assert!(
        matches!(pre_err, VolumeError::NotLeader { .. }),
        "expected VolumeError::NotLeader on follower, got: {pre_err:?}"
    );

    let svc1 = cluster.open_volume_service(Arc::clone(&leader1), Arc::clone(&clock));
    let vol_id: VolumeId = 42;
    svc1.create_volume(vol_id, VolumeConfig::default())
        .expect("create volume on leader 1");

    let (sess1, opened_term1, _) = svc1
        .open_session(vol_id, 0, job(1), PlacementEpoch(1), vec![])
        .expect("open session on leader 1");
    assert_eq!(opened_term1, term1);

    let mut seq1 = 0u64;
    let docs_dir = mkdir_in(&svc1, sess1, &mut seq1, ROOT_INODE, "docs");
    let nested_dir = mkdir_in(&svc1, sess1, &mut seq1, docs_dir, "nested");

    let alpha_bytes = aligned_payload(0x11, EXTENT_ALIGN as usize);
    let beta_bytes = aligned_payload(0x22, (EXTENT_ALIGN * 2) as usize);
    let gamma_bytes = aligned_payload(0x33, EXTENT_ALIGN as usize);

    let alpha_ino = create_and_write_file(
        &svc1,
        sess1,
        &mut seq1,
        docs_dir,
        "alpha.txt",
        &alpha_bytes,
        10_100,
    );
    let beta_ino = create_and_write_file(
        &svc1,
        sess1,
        &mut seq1,
        nested_dir,
        "beta.bin",
        &beta_bytes,
        10_200,
    );
    let gamma_ino = create_and_write_file(
        &svc1,
        sess1,
        &mut seq1,
        ROOT_INODE,
        "gamma.dat",
        &gamma_bytes,
        10_300,
    );

    // Take an O(1) snapshot before acquiring active leases.
    let (snap1_id, snap1_root, _) = svc1
        .snapshot_volume(vol_id, false)
        .expect("snapshot on leader 1");

    // Acquire and verify an Exclusive lease on alpha_ino and a Shared lease on beta_ino.
    seq1 += 1;
    let alpha_lease_epoch = match call_svc(
        &svc1,
        sess1,
        seq1,
        VolumeRequest::AcquireLease {
            inode: alpha_ino,
            mode: LeaseMode::Exclusive,
        },
    )
    .expect("acquire exclusive lease on alpha")
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected lease response: {other:?}"),
    };
    seq1 += 1;
    let beta_lease_epoch = match call_svc(
        &svc1,
        sess1,
        seq1,
        VolumeRequest::AcquireLease {
            inode: beta_ino,
            mode: LeaseMode::SharedWrite,
        },
    )
    .expect("acquire shared lease on beta")
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected lease response: {other:?}"),
    };
    assert!(alpha_lease_epoch > 0);
    assert!(beta_lease_epoch > 0);

    // Verify writable shared mmap is allowed for the exclusive holder before failover.
    seq1 += 1;
    match call_svc(
        &svc1,
        sess1,
        seq1,
        VolumeRequest::CheckWritableSharedMmap { inode: alpha_ino },
    )
    .expect("check mmap before failover")
    {
        VolumeResponse::WritableSharedMmapAllowed {
            allowed,
            holder_epoch,
        } => {
            assert!(allowed);
            assert_eq!(holder_epoch, Some(alpha_lease_epoch));
        }
        other => panic!("unexpected mmap check response: {other:?}"),
    }

    // Kill leader 1 and wait for the surviving 2-node quorum to elect a new leader.
    drop(svc1);
    drop(leader1);
    cluster.kill_node(leader1_id);

    let leader2 = cluster
        .wait_for_leader(ELECTION_TIMEOUT, Some(leader1_id))
        .expect("surviving 2-node quorum elects new leader");
    let leader2_id = leader2.node_id();
    let term2 = leader2.leader_term();
    assert_ne!(leader2_id, leader1_id);
    assert!(
        term2 > term1,
        "new leader term {} must exceed old term {}",
        term2.0,
        term1.0
    );

    // Complete Raft read_index barrier before opening VolumeService on leader 2.
    wait_read_index(&leader2, ELECTION_TIMEOUT);
    let svc2 = cluster.open_volume_service(Arc::clone(&leader2), Arc::clone(&clock));
    let changed_term = svc2.on_leader_change().expect("on_leader_change");
    assert_eq!(changed_term, term2);

    // Verify volume, directories, files, extent bytes, snapshot, and leases survived intact!
    assert_eq!(
        svc2.read_file_bytes(vol_id, alpha_ino)
            .expect("read alpha after failover"),
        alpha_bytes
    );
    assert_eq!(
        svc2.read_file_bytes(vol_id, beta_ino)
            .expect("read beta after failover"),
        beta_bytes
    );
    assert_eq!(
        svc2.read_file_bytes(vol_id, gamma_ino)
            .expect("read gamma after failover"),
        gamma_bytes
    );
    assert_eq!(
        svc2.snapshot_root(vol_id, snap1_id)
            .expect("snapshot root after failover"),
        snap1_root
    );
    assert_eq!(
        svc2.read_snapshot_file_bytes(snap1_root, alpha_ino)
            .expect("read alpha from snapshot after failover"),
        alpha_bytes
    );
    assert_eq!(
        svc2.read_snapshot_file_bytes(snap1_root, beta_ino)
            .expect("read beta from snapshot after failover"),
        beta_bytes
    );

    // Reopen session on leader 2 with held leases -> verify leases survived failover unrevoked.
    let held = vec![
        HeldLease::File {
            inode: alpha_ino,
            mode: LeaseMode::Exclusive,
            epoch: alpha_lease_epoch,
        },
        HeldLease::File {
            inode: beta_ino,
            mode: LeaseMode::SharedWrite,
            epoch: beta_lease_epoch,
        },
    ];
    let (sess2, opened_term2, revoked) = svc2
        .open_session(vol_id, 0, job(1), PlacementEpoch(2), held)
        .expect("reopen session on leader 2");
    assert_eq!(opened_term2, term2);
    assert!(
        revoked.is_empty(),
        "valid held leases must survive failover without revocation: {revoked:?}"
    );

    // Verify directory tree structure via Lookup + Readdir.
    let mut seq2 = 0u64;
    seq2 += 1;
    match call_svc(
        &svc2,
        sess2,
        seq2,
        VolumeRequest::Lookup {
            parent: ROOT_INODE,
            name: "docs".into(),
        },
    )
    .expect("lookup docs")
    {
        VolumeResponse::Attr { attr } => assert_eq!(attr.inode, docs_dir),
        other => panic!("unexpected Lookup response: {other:?}"),
    }
    seq2 += 1;
    match call_svc(
        &svc2,
        sess2,
        seq2,
        VolumeRequest::Readdir { dir: nested_dir },
    )
    .expect("readdir nested")
    {
        VolumeResponse::Readdir { entries } => {
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].name, "beta.bin");
            assert_eq!(entries[0].inode, beta_ino);
        }
        other => panic!("unexpected Readdir response: {other:?}"),
    }

    // Commit additional writes, creates, and deletes on leader 2.
    let alpha_v2 = aligned_payload(0x77, EXTENT_ALIGN as usize);
    let delta_alpha = put_extent(&*cluster.blob_store, 0, &alpha_v2);
    seq2 += 1;
    call_svc(
        &svc2,
        sess2,
        seq2,
        VolumeRequest::Publish {
            inode: alpha_ino,
            lease_epoch: alpha_lease_epoch,
            deltas: vec![delta_alpha],
            mtime_unix_ms: 11_000,
            expected_base_versions: None,
        },
    )
    .expect("overwrite alpha on new leader");

    let delta_bytes = aligned_payload(0x44, EXTENT_ALIGN as usize);
    let delta_ino = create_and_write_file(
        &svc2,
        sess2,
        &mut seq2,
        docs_dir,
        "delta.txt",
        &delta_bytes,
        11_100,
    );

    seq2 += 1;
    call_svc(
        &svc2,
        sess2,
        seq2,
        VolumeRequest::Unlink {
            parent: ROOT_INODE,
            name: "gamma.dat".into(),
            is_dir: false,
        },
    )
    .expect("unlink gamma on new leader");

    assert_eq!(svc2.read_file_bytes(vol_id, alpha_ino).unwrap(), alpha_v2);
    assert_eq!(
        svc2.read_file_bytes(vol_id, delta_ino).unwrap(),
        delta_bytes
    );
    assert!(matches!(
        svc2.read_file_bytes(vol_id, gamma_ino),
        Err(VolumeError::NotFound(_))
    ));
    // Pre-failover snapshot still sees the original pre-overwrite alpha bytes!
    assert_eq!(
        svc2.read_snapshot_file_bytes(snap1_root, alpha_ino)
            .unwrap(),
        alpha_bytes
    );

    // Surviving non-leader follower must reject mutations with VolumeError::NotLeader.
    let post_follower = cluster.follower_of(leader2_id);
    let follower_svc = cluster.open_volume_service(Arc::clone(&post_follower), Arc::clone(&clock));
    let err = follower_svc
        .create_volume(999, VolumeConfig::default())
        .expect_err("follower VolumeService must reject mutating proposals");
    assert!(
        matches!(err, VolumeError::NotLeader { .. }),
        "expected VolumeError::NotLeader on surviving follower, got: {err:?}"
    );
}

// ---------------------------------------------------------------------------
// Test 2: Rejoined node catches up and serves byte-identical state after 2nd failover
// ---------------------------------------------------------------------------

#[test]
fn raft_3node_volume_rejoined_node_catches_up_and_can_serve_after_second_failover() {
    let mut cluster = RaftVolumeCluster::start_3node("failover-rejoin", WalDurability::Fdatasync);
    let clock = Arc::new(ManualClock::new(20_000));

    // --- Phase 1: Initial commits on leader 1 ---
    let leader1 = cluster
        .wait_for_leader(ELECTION_TIMEOUT, None)
        .expect("leader 1");
    let leader1_id = leader1.node_id();
    let term1 = leader1.leader_term();

    let svc1 = cluster.open_volume_service(Arc::clone(&leader1), Arc::clone(&clock));
    let vol_id: VolumeId = 77;
    svc1.create_volume(vol_id, VolumeConfig::default())
        .expect("create volume");
    let (sess1, _, _) = svc1
        .open_session(vol_id, 0, job(10), PlacementEpoch(1), vec![])
        .expect("open session 1");

    let mut seq1 = 0u64;
    let dir_a = mkdir_in(&svc1, sess1, &mut seq1, ROOT_INODE, "phase1");
    let p1_data = aligned_payload(0xA1, EXTENT_ALIGN as usize);
    let p1_ino = create_and_write_file(&svc1, sess1, &mut seq1, dir_a, "p1.bin", &p1_data, 20_100);
    let (snap1_id, snap1_root, _) = svc1.snapshot_volume(vol_id, false).expect("snap 1");

    // --- Phase 2: Kill leader 1; leader 2 commits new data while node 1 is offline ---
    drop(svc1);
    drop(leader1);
    cluster.kill_node(leader1_id);

    let leader2 = cluster
        .wait_for_leader(ELECTION_TIMEOUT, Some(leader1_id))
        .expect("leader 2 elected");
    let leader2_id = leader2.node_id();
    let term2 = leader2.leader_term();
    assert!(term2 > term1);
    wait_read_index(&leader2, ELECTION_TIMEOUT);

    let svc2 = cluster.open_volume_service(Arc::clone(&leader2), Arc::clone(&clock));
    let (sess2, _, _) = svc2
        .open_session(vol_id, 0, job(10), PlacementEpoch(2), vec![])
        .expect("open session 2");

    let mut seq2 = 0u64;
    let dir_b = mkdir_in(&svc2, sess2, &mut seq2, ROOT_INODE, "phase2_offline");
    let p2_data_a = aligned_payload(0xB2, (EXTENT_ALIGN * 2) as usize);
    let p2_data_b = aligned_payload(0xC3, EXTENT_ALIGN as usize);
    let p2_ino_a = create_and_write_file(
        &svc2,
        sess2,
        &mut seq2,
        dir_b,
        "offline_a.bin",
        &p2_data_a,
        20_200,
    );
    let p2_ino_b = create_and_write_file(
        &svc2,
        sess2,
        &mut seq2,
        dir_b,
        "offline_b.bin",
        &p2_data_b,
        20_300,
    );
    let (snap2_id, snap2_root, _) = svc2.snapshot_volume(vol_id, false).expect("snap 2");
    let target_idx = leader2.commit_index();

    // --- Phase 3: Restart & rejoin node 1 from its persisted WAL, wait for full catch-up ---
    let rejoined_node1 = cluster.restart_node(leader1_id);
    cluster.wait_caught_up(leader1_id, target_idx, CATCHUP_TIMEOUT);

    // Verify rejoined node 1's local replayed state already matches leader 2 byte-for-byte.
    {
        let rejoined_preview =
            cluster.open_volume_service(Arc::clone(&rejoined_node1), Arc::clone(&clock));
        assert_eq!(
            rejoined_preview.read_file_bytes(vol_id, p1_ino).unwrap(),
            p1_data
        );
        assert_eq!(
            rejoined_preview.read_file_bytes(vol_id, p2_ino_a).unwrap(),
            p2_data_a
        );
        assert_eq!(
            rejoined_preview.read_file_bytes(vol_id, p2_ino_b).unwrap(),
            p2_data_b
        );
        assert_eq!(
            rejoined_preview.snapshot_root(vol_id, snap1_id).unwrap(),
            snap1_root
        );
        assert_eq!(
            rejoined_preview.snapshot_root(vol_id, snap2_id).unwrap(),
            snap2_root
        );
    }

    // --- Phase 4: Kill leader 2 -> 2nd failover; rejoined node 1 is now essential for quorum! ---
    drop(svc2);
    drop(leader2);
    cluster.kill_node(leader2_id);

    let leader3 = cluster
        .wait_for_leader(ELECTION_TIMEOUT, Some(leader2_id))
        .expect("surviving quorum with rejoined node 1 elects leader 3");
    let term3 = leader3.leader_term();
    assert!(
        term3 > term2,
        "third leader term {} must exceed second term {}",
        term3.0,
        term2.0
    );
    wait_read_index(&leader3, ELECTION_TIMEOUT);

    let svc3 = cluster.open_volume_service(Arc::clone(&leader3), Arc::clone(&clock));
    assert_eq!(svc3.read_file_bytes(vol_id, p1_ino).unwrap(), p1_data);
    assert_eq!(svc3.read_file_bytes(vol_id, p2_ino_a).unwrap(), p2_data_a);
    assert_eq!(svc3.read_file_bytes(vol_id, p2_ino_b).unwrap(), p2_data_b);
    assert_eq!(
        svc3.read_snapshot_file_bytes(snap1_root, p1_ino).unwrap(),
        p1_data
    );
    assert_eq!(
        svc3.read_snapshot_file_bytes(snap2_root, p2_ino_a).unwrap(),
        p2_data_a
    );

    // Commit a phase-3 write through the post-second-failover quorum (which includes rejoined node 1).
    let (sess3, _, _) = svc3
        .open_session(vol_id, 0, job(10), PlacementEpoch(3), vec![])
        .expect("open session 3");
    let mut seq3 = 0u64;
    let p3_data = aligned_payload(0xD4, EXTENT_ALIGN as usize);
    let p3_ino = create_and_write_file(
        &svc3,
        sess3,
        &mut seq3,
        dir_b,
        "phase3_post_rejoin.bin",
        &p3_data,
        20_400,
    );
    assert_eq!(svc3.read_file_bytes(vol_id, p3_ino).unwrap(), p3_data);

    // Confirm rejoined node 1 also applied the phase-3 commit.
    let final_idx = leader3.commit_index();
    cluster.wait_caught_up(leader1_id, final_idx, CATCHUP_TIMEOUT);
    let rejoined_final = cluster.open_volume_service(rejoined_node1, Arc::clone(&clock));
    assert_eq!(
        rejoined_final.read_file_bytes(vol_id, p3_ino).unwrap(),
        p3_data
    );
}

// ---------------------------------------------------------------------------
// Test 3: Real TCP VolumeServers over 3-node RaftVolumeLog + client failover
// ---------------------------------------------------------------------------

#[test]
fn raft_3node_volume_server_tcp_failover_client_retries_to_new_leader() {
    let mut cluster = RaftVolumeCluster::start_3node("tcp-failover", WalDurability::Fdatasync);
    let clock = Arc::new(ManualClock::new(30_000));
    let vol_id: VolumeId = 88;

    let leader1 = cluster
        .wait_for_leader(ELECTION_TIMEOUT, None)
        .expect("leader 1");
    let leader1_id = leader1.node_id();
    let follower1 = cluster.follower_of(leader1_id);
    let follower1_id = follower1.node_id();

    let svc1 = Arc::new(cluster.open_volume_service(Arc::clone(&leader1), Arc::clone(&clock)));
    let (server1, addr1) = spawn_tcp_volume_server(Arc::clone(&svc1));

    // Create volume on leader 1 over TCP.
    {
        let mut admin = VolumeClient::connect_tcp(addr1).expect("connect leader 1");
        assert_eq!(admin.handshake().expect("handshake"), VOLUME_PROTO_VERSION);
        match admin
            .call(
                0,
                0,
                VolumeRequest::CreateVolume {
                    volume_id: vol_id,
                    config: VolumeConfig::default(),
                },
            )
            .expect("create volume over TCP")
        {
            VolumeResponse::VolumeCreated { volume_id, .. } => assert_eq!(volume_id, vol_id),
            other => panic!("unexpected CreateVolume reply: {other:?}"),
        }
    }

    // Wait for follower 1 to replicate CreateVolume so its VolumeService knows about `vol_id`
    // and rejects both CreateVolume and OpenSession with wire NotLeader (code 27).
    cluster.wait_caught_up(follower1_id, leader1.commit_index(), CATCHUP_TIMEOUT);
    let follower_svc =
        Arc::new(cluster.open_volume_service(Arc::clone(&follower1), Arc::clone(&clock)));
    let (follower_server, follower_addr) = spawn_tcp_volume_server(follower_svc);

    // Confirm follower VolumeServer rejects mutating RPCs with VolumeError::NotLeader over wire!
    {
        let mut fc = VolumeClient::connect_tcp(follower_addr).expect("connect follower server");
        assert_eq!(fc.handshake().expect("handshake"), VOLUME_PROTO_VERSION);
        let err = fc
            .call(
                0,
                0,
                VolumeRequest::CreateVolume {
                    volume_id: vol_id + 1,
                    config: VolumeConfig::default(),
                },
            )
            .expect_err("follower TCP server must return NotLeader");
        assert!(
            is_not_leader_err(&err),
            "expected NotLeader (wire code 27) over wire from follower, got: {err:?}"
        );
    }

    // Start client pointing at [follower_addr, addr1] so it proves initial leader discovery too!
    let mut client = FailoverTcpClient::new(vec![follower_addr, addr1], vol_id, job(99));

    let ino1 = match client
        .call_with_retry(VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "wire_before.txt".into(),
            mode: 0o644,
            uid: 1000,
            gid: 1000,
            exclusive: true,
        })
        .expect("create file via TCP client")
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("unexpected Create reply: {other:?}"),
    };

    let ep1 = match client
        .call_with_retry(VolumeRequest::AcquireLease {
            inode: ino1,
            mode: LeaseMode::Exclusive,
        })
        .expect("acquire lease via TCP")
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected AcquireLease reply: {other:?}"),
    };

    let before_bytes = aligned_payload(0x5A, EXTENT_ALIGN as usize);
    let delta1 = put_extent(&*cluster.blob_store, 0, &before_bytes);
    client
        .call_with_retry(VolumeRequest::Publish {
            inode: ino1,
            lease_epoch: ep1,
            deltas: vec![delta1],
            mtime_unix_ms: 30_100,
            expected_base_versions: None,
        })
        .expect("publish via TCP");

    client
        .call_with_retry(VolumeRequest::ReleaseLease {
            inode: ino1,
            epoch: ep1,
        })
        .expect("release lease via TCP");

    // Shut down leader 1's TCP server and the pre-failover follower server, then kill Raft leader 1.
    server1.shutdown();
    follower_server.shutdown();
    drop(svc1);
    drop(leader1);
    cluster.kill_node(leader1_id);

    // Wait for Raft quorum to elect leader 2 and bring up leader 2's TCP VolumeServer
    // plus a post-failover follower TCP VolumeServer.
    let leader2 = cluster
        .wait_for_leader(ELECTION_TIMEOUT, Some(leader1_id))
        .expect("leader 2 elected");
    wait_read_index(&leader2, ELECTION_TIMEOUT);
    let post_follower = cluster.follower_of(leader2.node_id());
    cluster.wait_caught_up(
        post_follower.node_id(),
        leader2.commit_index(),
        CATCHUP_TIMEOUT,
    );

    let svc2 = Arc::new(cluster.open_volume_service(Arc::clone(&leader2), Arc::clone(&clock)));
    let post_follower_svc =
        Arc::new(cluster.open_volume_service(post_follower, Arc::clone(&clock)));
    let (server2, addr2) = spawn_tcp_volume_server(Arc::clone(&svc2));
    let (post_follower_server, post_follower_addr) = spawn_tcp_volume_server(post_follower_svc);

    // Point client at [dead addr1, post_follower_addr, new leader addr2] — client must seamlessly
    // fail over past dead addr1 (Io) and non-leader post_follower_addr (wire NotLeader 27) to addr2!
    client.set_endpoints(vec![addr1, post_follower_addr, addr2]);

    // Verify pre-failover file is intact via TCP Getattr + Readdir.
    match client
        .call_with_retry(VolumeRequest::Getattr { inode: ino1 })
        .expect("getattr after TCP failover")
    {
        VolumeResponse::Getattr { attr, extents, .. } => {
            assert_eq!(attr.size, before_bytes.len() as u64);
            assert_eq!(extents.len(), 1);
            assert_eq!(extents[0].len, before_bytes.len() as u64);
        }
        other => panic!("unexpected Getattr reply: {other:?}"),
    }

    // Write a new file after failover over TCP and verify both files byte-for-byte!
    let ino2 = match client
        .call_with_retry(VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "wire_after.txt".into(),
            mode: 0o644,
            uid: 1000,
            gid: 1000,
            exclusive: true,
        })
        .expect("create post-failover file via TCP")
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("unexpected Create reply: {other:?}"),
    };

    let ep2 = match client
        .call_with_retry(VolumeRequest::AcquireLease {
            inode: ino2,
            mode: LeaseMode::Exclusive,
        })
        .expect("acquire post-failover lease via TCP")
    {
        VolumeResponse::LeaseGranted { epoch, .. } => epoch,
        other => panic!("unexpected AcquireLease reply: {other:?}"),
    };

    let after_bytes = aligned_payload(0xA5, EXTENT_ALIGN as usize);
    let delta2 = put_extent(&*cluster.blob_store, 0, &after_bytes);
    client
        .call_with_retry(VolumeRequest::Publish {
            inode: ino2,
            lease_epoch: ep2,
            deltas: vec![delta2],
            mtime_unix_ms: 30_200,
            expected_base_versions: None,
        })
        .expect("publish post-failover file via TCP");

    assert_eq!(svc2.read_file_bytes(vol_id, ino1).unwrap(), before_bytes);
    assert_eq!(svc2.read_file_bytes(vol_id, ino2).unwrap(), after_bytes);

    // Explicit teardown in reverse order before cluster drop.
    server2.shutdown();
    post_follower_server.shutdown();
}

// ---------------------------------------------------------------------------
// Ignored --release 3-trial benchmark & env-driven multi-VM harness
// ---------------------------------------------------------------------------
