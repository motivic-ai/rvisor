use std::net::Ipv4Addr;

use rvisor_infra_log::raft::StateMachine;
use rvisor_protocol::{JobId, LeaderTerm};

use super::codec::{SNAP_VERSION, crc32_ieee, decode_apply_reply};
use super::types::{RecentRequest, RecentRequests};
use super::*;

#[test]
fn allocator_quarantine_and_instant_unused_reuse() {
    let mut alloc = PortBlockAllocator::new(PoolConfig {
        port_start: 1024,
        port_end: 1088, // exactly 1 block of 64 ports
        block_size: 64,
        quarantine_ms: 60_000,
    })
    .unwrap();
    let ip = Ipv4Addr::new(198, 51, 100, 1);
    assert_eq!(alloc.register_address(PoolId::Shared, ip, 1).unwrap(), 1);

    // Unused release is immediately reusable at same timestamp.
    let s1 = JobId::new(1, 1);
    let b1 = alloc.allocate_block(PoolId::Shared, s1, 1_000).unwrap();
    assert_eq!(alloc.lookup_owner(ip, 1024), Some(s1));
    assert_eq!(alloc.lookup_owner(ip, 1087), Some(s1));
    alloc.release_sandbox_blocks(s1, false, 1_000);
    assert_eq!(alloc.lookup_owner(ip, 1024), None);

    let s2 = JobId::new(1, 2);
    let b2 = alloc.allocate_block(PoolId::Shared, s2, 1_000).unwrap();
    assert_eq!(b2.block_index, b1.block_index);

    // Used release enters 60s TIME_WAIT quarantine and cannot be double-lent.
    alloc.release_sandbox_blocks(s2, true, 1_000);
    assert_eq!(alloc.lookup_owner(ip, 1024), None);
    assert_eq!(
        alloc.allocate_block(PoolId::Shared, JobId::new(1, 3), 60_999),
        Err(AllocatorError::PoolExhausted(PoolId::Shared))
    );
    // At exactly 61_000 ms (60s later), block becomes reusable.
    let s3 = JobId::new(1, 3);
    let b3 = alloc.allocate_block(PoolId::Shared, s3, 61_000).unwrap();
    assert_eq!(b3.block_index, 0);
    assert_eq!(alloc.lookup_owner(ip, 1050), Some(s3));
}

#[test]
fn placement_u64_roundtrip() {
    let block = EgressBlock {
        public_ip: Ipv4Addr::new(203, 0, 113, 42),
        block_index: 512,
        port_start: 1024 + 512 * 64,
        port_count: 64,
        region_id: 2,
        pool: PoolId::Shared,
    };
    let raw = block.to_placement_u64();
    let (ip, idx, count) = EgressBlock::from_placement_u64(raw);
    assert_eq!(ip, block.public_ip);
    assert_eq!(idx, block.block_index);
    assert_eq!(count, block.port_count);
}

#[test]
fn command_and_reply_binary_codec_roundtrip() {
    let cmds = vec![
        (
            100,
            AllocatorCommand::RegisterAddress {
                pool: PoolId::shared_region(),
                ip: Ipv4Addr::new(198, 51, 100, 10),
                region_id: 1,
            },
        ),
        (
            200,
            AllocatorCommand::RegisterAddresses {
                pool: PoolId::tenant_reserved(7),
                ips: vec![
                    Ipv4Addr::new(198, 51, 100, 77),
                    Ipv4Addr::new(198, 51, 100, 78),
                ],
                region_id: 2,
            },
        ),
        (
            300,
            AllocatorCommand::AllocateInitial {
                pool: PoolId::Shared,
                job_id: JobId::new(1, 10),
            },
        ),
        (
            400,
            AllocatorCommand::AllocateGrowth {
                pool: PoolId::Tenant(7),
                job_id: JobId::new(2, 20),
            },
        ),
        (
            500,
            AllocatorCommand::AllocateChunk {
                worker_id: 101,
                pool: PoolId::Shared,
                chunk_size: 4,
            },
        ),
        (
            600,
            AllocatorCommand::DetachBlock {
                job_id: JobId::new(1, 11),
                ip: Ipv4Addr::new(198, 51, 100, 10),
                block_index: 2,
                worker_id: 101,
            },
        ),
        (
            700,
            AllocatorCommand::ReleaseWorkerChunk {
                worker_id: 101,
                pool: PoolId::Shared,
                chunk_blocks: vec![
                    (Ipv4Addr::new(198, 51, 100, 10), 0),
                    (Ipv4Addr::new(198, 51, 100, 10), 2),
                ],
                was_used: true,
            },
        ),
        (
            800,
            AllocatorCommand::ReleaseSandbox {
                job_id: JobId::new(1, 11),
                was_used: true,
            },
        ),
        (
            900,
            AllocatorCommand::ReleaseBlock {
                ip: Ipv4Addr::new(198, 51, 100, 77),
                block_index: 0,
                was_used: false,
            },
        ),
        (1000, AllocatorCommand::ReapExpiredQuarantine),
    ];

    for (ts, cmd) in cmds {
        let bytes = cmd.encode(ts).expect("encode command");
        let (dec_ts, dec_cmd) = AllocatorCommand::decode(&bytes).expect("decode command");
        assert_eq!(dec_ts, ts);
        assert_eq!(dec_cmd, cmd);
        // Trailing byte must be rejected.
        let mut trailing = bytes.clone();
        trailing.push(0);
        assert!(AllocatorCommand::decode(&trailing).is_err());
    }
}

#[test]
fn snapshot_encode_decode_preserves_chunks_detach_and_quarantines_and_rejects_corruption() {
    let cfg = PoolConfig {
        port_start: 1024,
        port_end: 1536, // 8 blocks per IP
        block_size: 64,
        quarantine_ms: 60_000,
    };
    let mut alloc = PortBlockAllocator::new(cfg).unwrap();
    let shared_ip = Ipv4Addr::new(198, 51, 100, 10);
    let tenant_ip = Ipv4Addr::new(198, 51, 100, 77);
    alloc
        .register_address(PoolId::Shared, shared_ip, 1)
        .unwrap();
    alloc
        .register_address(PoolId::Tenant(7), tenant_ip, 1)
        .unwrap();

    let chunk = alloc.allocate_chunk(101, PoolId::Shared, 4, 1_000).unwrap();
    assert_eq!(chunk.len(), 4);
    let moved_job = JobId::new(1, 55);
    alloc
        .detach_block(
            moved_job,
            chunk[1].public_ip,
            chunk[1].block_index,
            101,
            2_000,
        )
        .unwrap();
    let evicted = alloc
        .release_worker_chunk(
            101,
            PoolId::Shared,
            &chunk
                .iter()
                .map(|b| (b.public_ip, b.block_index))
                .collect::<Vec<_>>(),
            true,
            3_000,
        )
        .unwrap();
    assert_eq!(evicted.len(), 3);

    let t_job = JobId::new(2, 77);
    let _t_b1 = alloc
        .allocate_block(PoolId::Tenant(7), t_job, 4_000)
        .unwrap();
    let _t_chunk = alloc
        .allocate_chunk(202, PoolId::Tenant(7), 2, 4_500)
        .unwrap();

    let snap_bytes = alloc.encode_snapshot().unwrap();
    let restored = PortBlockAllocator::from_snapshot(&snap_bytes).unwrap();
    assert_eq!(restored.snapshot_state(), alloc.snapshot_state());
    // Canonical determinism: re-encoding the restored allocator produces byte-identical bytes.
    assert_eq!(restored.encode_snapshot().unwrap(), snap_bytes);

    // Corrupt a payload byte -> CRC mismatch rejected!
    let mut corrupt = snap_bytes.clone();
    let last = corrupt.len() - 1;
    corrupt[last] ^= 0x01;
    assert!(PortBlockAllocator::from_snapshot(&corrupt).is_err());

    // Corrupt magic -> rejected!
    let mut bad_magic = snap_bytes;
    bad_magic[0] = b'X';
    assert!(PortBlockAllocator::from_snapshot(&bad_magic).is_err());
}

fn eight_block_config() -> PoolConfig {
    PoolConfig {
        port_start: 1024,
        port_end: 1536,
        block_size: 64,
        quarantine_ms: 60_000,
    }
}

#[test]
fn retried_request_whose_first_attempt_committed_applies_once() {
    let ip = Ipv4Addr::new(198, 51, 100, 10);
    let mut sm = PortBlockStateMachine::new(eight_block_config()).unwrap();
    let add = AllocatorCommand::RegisterAddresses {
        pool: PoolId::Shared,
        ips: vec![ip],
        region_id: 1,
    };
    let chunk = AllocatorCommand::AllocateChunk {
        worker_id: 101,
        pool: PoolId::Shared,
        chunk_size: 4,
    };

    // A proposal that timed out after committing is proposed again: the same entry
    // commits a second time at a later index.
    let first = sm.apply(1, LeaderTerm(1), &add.encode_request(0, [1; 16]).unwrap());
    let again = sm.apply(2, LeaderTerm(2), &add.encode_request(0, [1; 16]).unwrap());
    assert_eq!(again, first);
    assert!(matches!(
        decode_apply_reply(&again),
        Ok(AllocatorEvent::AddressesRegistered {
            blocks_added: 8,
            ..
        })
    ));

    let first = sm.apply(
        3,
        LeaderTerm(2),
        &chunk.encode_request(1_000, [2; 16]).unwrap(),
    );
    let again = sm.apply(
        4,
        LeaderTerm(3),
        &chunk.encode_request(1_250, [2; 16]).unwrap(),
    );
    assert_eq!(
        again, first,
        "a retry with a fresh now_ms is still the same request"
    );
    let stats = sm
        .shared_handle()
        .read()
        .unwrap()
        .pool_stats(PoolId::Shared)
        .unwrap();
    assert_eq!(stats.leased_chunk_blocks, 4);
    assert_eq!(stats.free_blocks, 4);

    // A new id is a new request; the same id on a different command is refused.
    let other = sm.apply(
        5,
        LeaderTerm(3),
        &chunk.encode_request(1_300, [3; 16]).unwrap(),
    );
    assert_ne!(other, first);
    let reused = AllocatorCommand::AllocateChunk {
        worker_id: 102,
        pool: PoolId::Shared,
        chunk_size: 4,
    };
    assert_eq!(
        decode_apply_reply(&sm.apply(
            6,
            LeaderTerm(3),
            &reused.encode_request(1_400, [2; 16]).unwrap()
        )),
        Err(ReplicatedAllocatorError::Allocator(
            AllocatorError::RequestIdReused
        ))
    );

    // Entries without a request id (the pre-dedupe wire format) still apply every time;
    // this is the double apply the flaky cluster test hit.
    let mut legacy = PortBlockStateMachine::new(eight_block_config()).unwrap();
    let bytes = add.encode(0).unwrap();
    assert!(decode_apply_reply(&legacy.apply(1, LeaderTerm(1), &bytes)).is_ok());
    assert_eq!(
        decode_apply_reply(&legacy.apply(2, LeaderTerm(2), &bytes)),
        Err(ReplicatedAllocatorError::Allocator(
            AllocatorError::AddressAlreadyRegistered(ip)
        ))
    );
}

#[test]
fn recent_requests_survive_snapshot_roundtrip_and_stay_bounded() {
    let mut sm = PortBlockStateMachine::new(eight_block_config()).unwrap();
    let add = AllocatorCommand::RegisterAddress {
        pool: PoolId::Shared,
        ip: Ipv4Addr::new(198, 51, 100, 10),
        region_id: 1,
    };
    let assign = AllocatorCommand::AllocateInitial {
        pool: PoolId::Shared,
        job_id: JobId::new(1, 1),
    };
    let add_reply = sm.apply(1, LeaderTerm(1), &add.encode_request(0, [1; 16]).unwrap());
    let assign_reply = sm.apply(
        2,
        LeaderTerm(1),
        &assign.encode_request(10, [2; 16]).unwrap(),
    );

    let snap = sm.snapshot().unwrap();
    let mut restored = PortBlockStateMachine::new(PoolConfig::default()).unwrap();
    restored.restore(&snap).unwrap();
    assert_eq!(restored.snapshot().unwrap(), snap);
    assert_eq!(
        restored.apply(
            3,
            LeaderTerm(2),
            &assign.encode_request(10, [2; 16]).unwrap()
        ),
        assign_reply
    );
    assert_eq!(
        restored.apply(4, LeaderTerm(2), &add.encode_request(0, [1; 16]).unwrap()),
        add_reply
    );
    let stats = restored
        .shared_handle()
        .read()
        .unwrap()
        .pool_stats(PoolId::Shared)
        .unwrap();
    assert_eq!(stats.assigned_blocks, 1);

    // The window keeps the newest RECENT_REQUEST_WINDOW requests, in a snapshot too.
    let reap = AllocatorCommand::ReapExpiredQuarantine;
    for n in 0..RECENT_REQUEST_WINDOW as u64 {
        let mut id = [0xAA; 16];
        id[..8].copy_from_slice(&n.to_le_bytes());
        restored.apply(5 + n, LeaderTerm(2), &reap.encode_request(20, id).unwrap());
    }
    let restored = PortBlockAllocator::from_snapshot(&restored.snapshot().unwrap()).unwrap();
    assert_eq!(restored.recent_requests.order.len(), RECENT_REQUEST_WINDOW);
    assert_eq!(
        restored.recent_requests.entries.len(),
        RECENT_REQUEST_WINDOW
    );
    assert!(
        restored
            .recent_requests
            .order
            .iter()
            .all(|id| *id != [1; 16] && *id != [2; 16])
    );
}

#[test]
fn reused_request_id_with_crc_colliding_command_is_refused() {
    // Two commands whose dedupe-relevant bytes share a CRC-32 (0xa6994e01).
    let a = AllocatorCommand::AllocateChunk {
        worker_id: 101,
        pool: PoolId::Shared,
        chunk_size: 4,
    };
    let b = AllocatorCommand::AllocateChunk {
        worker_id: 7_976_584_740,
        pool: PoolId::Shared,
        chunk_size: 4,
    };
    let (ea, eb) = (a.encode(0).unwrap(), b.encode(0).unwrap());
    assert_eq!(crc32_ieee(&ea[9..]), crc32_ieee(&eb[9..]));
    assert_eq!(crc32_ieee(&ea[9..]), 0xa699_4e01);

    let mut sm = PortBlockStateMachine::new(eight_block_config()).unwrap();
    let add = AllocatorCommand::RegisterAddress {
        pool: PoolId::Shared,
        ip: Ipv4Addr::new(198, 51, 100, 10),
        region_id: 1,
    };
    sm.apply(1, LeaderTerm(1), &add.encode_request(0, [8; 16]).unwrap());
    assert!(matches!(
        decode_apply_reply(&sm.apply(2, LeaderTerm(1), &a.encode_request(1_000, [9; 16]).unwrap())),
        Ok(AllocatorEvent::ChunkAllocated { worker_id: 101, .. })
    ));
    assert_eq!(
        decode_apply_reply(&sm.apply(3, LeaderTerm(1), &b.encode_request(1_000, [9; 16]).unwrap())),
        Err(ReplicatedAllocatorError::Allocator(
            AllocatorError::RequestIdReused
        ))
    );
    let alloc = sm.shared_handle();
    let alloc = alloc.read().unwrap();
    assert_eq!(alloc.worker_chunk_blocks(101).len(), 4);
    assert!(alloc.worker_chunk_blocks(7_976_584_740).is_empty());
}

#[test]
fn recent_requests_are_bounded_by_bytes_and_keep_the_newest() {
    let mut sm = PortBlockStateMachine::new(PoolConfig {
        port_start: 1024,
        port_end: 65_536,
        block_size: 1,
        quarantine_ms: 0,
    })
    .unwrap();
    let ip = Ipv4Addr::new(198, 51, 100, 10);
    let add = AllocatorCommand::RegisterAddress {
        pool: PoolId::Shared,
        ip,
        region_id: 1,
    };
    sm.apply(1, LeaderTerm(1), &add.encode_request(0, [0; 16]).unwrap());

    // Each 4,000-block chunk reply is about 52 KB; lease and release 40 of them.
    let mut index = 2;
    let mut last = Vec::new();
    for n in 0..40u8 {
        let lease = AllocatorCommand::AllocateChunk {
            worker_id: 1,
            pool: PoolId::Shared,
            chunk_size: 4_000,
        };
        let release = AllocatorCommand::ReleaseWorkerChunk {
            worker_id: 1,
            pool: PoolId::Shared,
            chunk_blocks: Vec::new(),
            was_used: false,
        };
        last = sm.apply(
            index,
            LeaderTerm(1),
            &lease.encode_request(1, [n + 1; 16]).unwrap(),
        );
        assert!(decode_apply_reply(&last).is_ok());
        sm.apply(
            index + 1,
            LeaderTerm(1),
            &release.encode_request(1, [n + 101; 16]).unwrap(),
        );
        index += 2;
    }
    let snap = sm.snapshot().unwrap();
    let alloc = PortBlockAllocator::from_snapshot(&snap).unwrap();
    let recent = &alloc.recent_requests;
    let held: usize = recent.entries.values().map(RecentRequest::bytes).sum();
    assert_eq!(held, recent.bytes);
    assert!(held <= RECENT_REQUEST_BYTES, "window holds {held} bytes");
    assert!(recent.order.len() < 80, "oldest requests were not dropped");
    assert!(recent.get(&[1; 16]).is_none());
    assert_eq!(recent.get(&[40; 16]).unwrap().reply, last);

    // A single request above the byte cap is still remembered.
    let mut window = RecentRequests::default();
    let big = || RecentRequest {
        command: Vec::new(),
        reply: vec![0; RECENT_REQUEST_BYTES + 1],
    };
    window.insert([1; 16], big());
    window.insert([2; 16], big());
    assert_eq!(window.order, [[2; 16]]);
    assert_eq!(window.bytes, RECENT_REQUEST_BYTES + 1);
}

#[test]
fn rvpb_rejects_non_v3_snapshots() {
    let mut alloc = PortBlockAllocator::new(PoolConfig::default()).unwrap();
    alloc
        .register_address(PoolId::Shared, Ipv4Addr::new(198, 51, 100, 10), 1)
        .unwrap();
    let snap = alloc.encode_snapshot().unwrap();
    assert_eq!(u16::from_le_bytes([snap[4], snap[5]]), SNAP_VERSION);
    assert!(PortBlockAllocator::from_snapshot(&snap).is_ok());

    for old_ver in [0u16, 1, 2, 4] {
        let mut bad = snap.clone();
        bad[4..6].copy_from_slice(&old_ver.to_le_bytes());
        let Err(err) = PortBlockAllocator::from_snapshot(&bad) else {
            panic!("version {old_ver} snapshot must be rejected");
        };
        assert!(
            err.contains("unsupported port-block snapshot version"),
            "ver {old_ver}: {err}"
        );
    }
}
