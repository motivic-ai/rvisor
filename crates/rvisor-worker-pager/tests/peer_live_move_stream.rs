#![forbid(unsafe_code)]

//! Integration tests and microbenchmark for M11 cross-worker dirty-extent peer streaming
//! (`PeerStreamServer` / `PeerStreamClient`).

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{JobId, TenantId};
use rvisor_ring::MemfdRegion;
use rvisor_worker_pager::error::{ErrorCode, PagerError};
use rvisor_worker_pager::peer::{
    DirtyExtentRange, MAX_TRANSFER_KEY_LEN, PEER_STREAM_MAGIC, PEER_STREAM_VERSION, PeerRegistry,
    PeerStreamClient, PeerStreamConfig, PeerStreamServer, PeerTransferToken,
};

const PAGE_SIZE: usize = 4096;

fn test_token(seed: u8) -> PeerTransferToken {
    let mut bytes = [0u8; 32];
    for (i, b) in bytes.iter_mut().enumerate() {
        *b = seed.wrapping_mul(31).wrapping_add(i as u8) ^ 0x5A;
    }
    PeerTransferToken::new(bytes)
}

fn fill_pattern(region: &MemfdRegion, page_indices: &[usize], tag: u8) {
    let mut page = vec![0u8; PAGE_SIZE];
    for &p in page_indices {
        for (i, b) in page.iter_mut().enumerate() {
            *b = ((p as u8).wrapping_mul(17))
                .wrapping_add((i & 0xFF) as u8)
                .wrapping_add(tag);
        }
        region.write_at(p * PAGE_SIZE, &page).expect("write page");
    }
}

fn localhost_ephemeral() -> SocketAddr {
    "127.0.0.1:0".parse().expect("valid loopback addr")
}

#[test]
fn cross_worker_precopy_and_final_dirty_extent_stream() {
    const TOTAL_BYTES: usize = 4 * 1024 * 1024; // 4 MiB (1024 pages)
    let tenant: TenantId = 42;
    let job_a = JobId::new(1, 100);
    let transfer_key = "move-job-100-round";
    let token = test_token(1);

    let src = MemfdRegion::create("peer-src-a", TOTAL_BYTES).expect("create src memfd");
    let dst = MemfdRegion::create("peer-dst-b", TOTAL_BYTES).expect("create dst memfd");

    // Populate 64 dirty 4 KiB pages spread across the 4 MiB region.
    let round1_pages: Vec<usize> = (0..64).map(|i| i * 15).collect();
    fill_pattern(&src, &round1_pages, 0x11);

    let registry = Arc::new(PeerRegistry::new());
    registry
        .serve_remote(
            job_a,
            tenant,
            transfer_key.to_string(),
            token,
            src.try_clone_fd().expect("clone src fd"),
            TOTAL_BYTES as u64,
        )
        .expect("serve_remote");

    // Also register a local-only entry via `serve()` to verify TCP rejects it.
    let local_only_src = MemfdRegion::create("peer-local-only", PAGE_SIZE).expect("local memfd");
    registry
        .serve(
            job_a,
            tenant,
            "local-only-key".to_string(),
            local_only_src.into_fd(),
            PAGE_SIZE as u64,
        )
        .expect("serve local-only");

    let server = PeerStreamServer::bind(localhost_ephemeral(), Arc::clone(&registry))
        .expect("bind PeerStreamServer");
    let client = PeerStreamClient::new(server.local_addr());

    // Round 1: pre-copy 64 dirty 4 KiB extents.
    let round1_ranges: Vec<DirtyExtentRange> = round1_pages
        .iter()
        .map(|&p| DirtyExtentRange::same_offset((p * PAGE_SIZE) as u64, PAGE_SIZE as u64))
        .collect();
    let stats1 = client
        .pull_ranges_into_memfd(tenant, transfer_key, &token, &round1_ranges, &dst)
        .expect("round 1 pre-copy");
    assert_eq!(stats1.ranges_transferred, 64);
    assert_eq!(stats1.bytes_transferred, (64 * PAGE_SIZE) as u64);

    // Worker A mutates 8 pages before stop-and-copy.
    let round2_pages: Vec<usize> = vec![0, 15, 45, 120, 300, 512, 750, 945];
    fill_pattern(&src, &round2_pages, 0x77);

    // Round 2: stream ONLY the 8 delta extents.
    let round2_ranges: Vec<DirtyExtentRange> = round2_pages
        .iter()
        .map(|&p| DirtyExtentRange::same_offset((p * PAGE_SIZE) as u64, PAGE_SIZE as u64))
        .collect();
    let stats2 = client
        .pull_ranges_into_memfd(tenant, transfer_key, &token, &round2_ranges, &dst)
        .expect("round 2 delta");
    assert_eq!(stats2.ranges_transferred, 8);
    assert_eq!(stats2.bytes_transferred, (8 * PAGE_SIZE) as u64);

    // Verify exact byte-for-byte match across the entire 4 MiB region.
    let src_all = src.read_at_private(0, TOTAL_BYTES).expect("read src");
    let dst_all = dst.read_at_private(0, TOTAL_BYTES).expect("read dst");
    assert_eq!(src_all, dst_all);

    // Verify local-only `serve()` entry is rejected over TCP.
    let local_err = client
        .pull_ranges_into_memfd(
            tenant,
            "local-only-key",
            &token,
            &[DirtyExtentRange::same_offset(0, PAGE_SIZE as u64)],
            &dst,
        )
        .expect_err("local-only entry must be rejected over TCP");
    assert!(
        matches!(local_err, PagerError::Unauthorized(_)),
        "expected Unauthorized for local-only entry, got {local_err:?}"
    );

    // Release the remote transfer and verify a follow-up pull fails.
    client
        .release(tenant, transfer_key, &token)
        .expect("release remote transfer");
    let after_release = client
        .pull_ranges_into_memfd(tenant, transfer_key, &token, &round2_ranges, &dst)
        .expect_err("pull after release must fail");
    assert!(
        matches!(after_release, PagerError::Unauthorized(_)),
        "expected Unauthorized after release, got {after_release:?}"
    );
}

#[test]
fn peer_stream_rejects_bad_auth_cross_tenant_and_oob_ranges() {
    const TOTAL_BYTES: usize = 64 * 1024;
    let tenant_a: TenantId = 100;
    let tenant_b: TenantId = 200;
    let job_a = JobId::new(1, 200);
    let token_good = test_token(9);
    let token_bad = test_token(10);
    let transfer_key = "move-auth-bounds";

    let registry = Arc::new(PeerRegistry::new());

    // Zero auth token must be rejected at `serve_remote`.
    let zero_mem = MemfdRegion::create("peer-zero-tok", PAGE_SIZE).expect("memfd");
    let zero_err = registry
        .serve_remote(
            job_a,
            tenant_a,
            "zero-tok-key".into(),
            PeerTransferToken::new([0u8; 32]),
            zero_mem.into_fd(),
            PAGE_SIZE as u64,
        )
        .expect_err("zero token must be rejected");
    assert!(matches!(zero_err, PagerError::InvalidRequest(_)));

    // Oversized transfer key (> 256 bytes) must be rejected at `serve_remote`.
    let big_key_mem = MemfdRegion::create("peer-big-key", PAGE_SIZE).expect("memfd");
    let big_key_err = registry
        .serve_remote(
            job_a,
            tenant_a,
            "k".repeat(MAX_TRANSFER_KEY_LEN + 1),
            token_good,
            big_key_mem.into_fd(),
            PAGE_SIZE as u64,
        )
        .expect_err("oversized transfer_key must be rejected");
    assert!(matches!(big_key_err, PagerError::InvalidRequest(_)));

    // Register valid source region for tenant A.
    let src = MemfdRegion::create("peer-src-auth", TOTAL_BYTES).expect("src memfd");
    registry
        .serve_remote(
            job_a,
            tenant_a,
            transfer_key.into(),
            token_good,
            src.try_clone_fd().expect("clone fd"),
            TOTAL_BYTES as u64,
        )
        .expect("serve_remote");

    // Cross-tenant overwrite of existing transfer_key must be rejected.
    let src_b = MemfdRegion::create("peer-src-b", TOTAL_BYTES).expect("src_b memfd");
    let overwrite_err = registry
        .serve_remote(
            JobId::new(1, 201),
            tenant_b,
            transfer_key.into(),
            token_bad,
            src_b.into_fd(),
            TOTAL_BYTES as u64,
        )
        .expect_err("cross-tenant overwrite must fail");
    assert!(matches!(overwrite_err, PagerError::Unauthorized(_)));

    let server =
        PeerStreamServer::bind(localhost_ephemeral(), Arc::clone(&registry)).expect("bind server");
    let client = PeerStreamClient::new(server.local_addr());
    let dst = MemfdRegion::create("peer-dst-auth", TOTAL_BYTES).expect("dst memfd");
    let valid_range = [DirtyExtentRange::same_offset(0, PAGE_SIZE as u64)];

    // Wrong auth token.
    let err = client
        .pull_ranges_into_memfd(tenant_a, transfer_key, &token_bad, &valid_range, &dst)
        .expect_err("wrong token must fail");
    assert!(matches!(err, PagerError::Unauthorized(_)));

    // Wrong tenant_id.
    let err = client
        .pull_ranges_into_memfd(tenant_b, transfer_key, &token_good, &valid_range, &dst)
        .expect_err("wrong tenant must fail");
    assert!(matches!(err, PagerError::Unauthorized(_)));

    // Unknown transfer_key.
    let err = client
        .pull_ranges_into_memfd(tenant_a, "does-not-exist", &token_good, &valid_range, &dst)
        .expect_err("unknown transfer_key must fail");
    assert!(matches!(err, PagerError::Unauthorized(_)));

    // Out-of-bounds src_offset + len (within dst bounds, exceeds src total_len).
    let err = client
        .pull_ranges_into_memfd(
            tenant_a,
            transfer_key,
            &token_good,
            &[DirtyExtentRange::new(
                (TOTAL_BYTES - PAGE_SIZE / 2) as u64,
                0,
                PAGE_SIZE as u64,
            )],
            &dst,
        )
        .expect_err("OOB src_offset + len must fail");
    assert!(
        matches!(
            err,
            PagerError::Remote {
                code: ErrorCode::OutOfBounds,
                ..
            }
        ),
        "expected remote OutOfBounds, got {err:?}"
    );

    // u64::MAX overflow on src_offset + len.
    let err = client
        .pull_ranges_into_memfd(
            tenant_a,
            transfer_key,
            &token_good,
            &[DirtyExtentRange::new(u64::MAX - 16, 0, 64)],
            &dst,
        )
        .expect_err("u64::MAX src_offset overflow must fail");
    assert!(
        matches!(
            err,
            PagerError::Remote {
                code: ErrorCode::OutOfBounds,
                ..
            }
        ),
        "expected remote OutOfBounds on overflow, got {err:?}"
    );

    // Out-of-bounds dst_offset + len (caught client-side upfront).
    let err = client
        .pull_ranges_into_memfd(
            tenant_a,
            transfer_key,
            &token_good,
            &[DirtyExtentRange::new(
                0,
                (TOTAL_BYTES - 16) as u64,
                PAGE_SIZE as u64,
            )],
            &dst,
        )
        .expect_err("OOB dst_offset + len must fail");
    assert!(
        matches!(err, PagerError::OutOfBounds { .. }),
        "expected client-side OutOfBounds, got {err:?}"
    );
}

#[test]
fn peer_stream_detects_wire_corruption() {
    let listener = TcpListener::bind(localhost_ephemeral()).expect("bind mock tcp");
    let addr = listener.local_addr().expect("mock local_addr");

    let mock_server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        // Drain the incoming request header + key + 1 range (10 + 8 + 32 + 2 + 11 + 4 + 16 = 83 bytes).
        let mut req_buf = [0u8; 83];
        stream.read_exact(&mut req_buf).expect("read request");

        // Send a valid OK header + 4 KiB payload with one flipped byte, paired with an
        // intentionally wrong CRC-32 checksum.
        let mut payload = vec![0xABu8; PAGE_SIZE];
        payload[123] ^= 0x01; // wire bit-flip
        let wrong_crc: u32 = 0xDEAD_BEEF;

        let mut resp = Vec::with_capacity(8 + 8 + PAGE_SIZE + 4);
        resp.extend_from_slice(&PEER_STREAM_MAGIC);
        resp.extend_from_slice(&PEER_STREAM_VERSION.to_le_bytes());
        resp.extend_from_slice(&0u16.to_le_bytes()); // STATUS_OK
        resp.extend_from_slice(&(PAGE_SIZE as u64).to_le_bytes());
        resp.extend_from_slice(&payload);
        resp.extend_from_slice(&wrong_crc.to_le_bytes());
        stream.write_all(&resp).expect("write corrupt response");
        stream.flush().expect("flush");
    });

    let client = PeerStreamClient::new(addr).with_timeout(Duration::from_secs(5));
    let dst = MemfdRegion::create("peer-dst-corrupt", PAGE_SIZE).expect("dst memfd");
    let err = client
        .pull_ranges_into_memfd(
            7,
            "corrupt-key",
            &test_token(3),
            &[DirtyExtentRange::same_offset(0, PAGE_SIZE as u64)],
            &dst,
        )
        .expect_err("wire corruption must be detected");
    assert!(
        matches!(err, PagerError::VerificationFailed(_)),
        "expected VerificationFailed on wire corruption, got {err:?}"
    );

    mock_server.join().expect("join mock server");
}

#[test]
fn peer_stream_concurrent_pulls_and_clean_drop() {
    const TOTAL_BYTES: usize = 512 * 1024; // 512 KiB (128 pages)
    let tenant: TenantId = 77;
    let job_id = JobId::new(2, 300);
    let transfer_key = "move-concurrent";
    let token = test_token(5);

    let src = MemfdRegion::create("peer-src-conc", TOTAL_BYTES).expect("src memfd");
    let all_pages: Vec<usize> = (0..(TOTAL_BYTES / PAGE_SIZE)).collect();
    fill_pattern(&src, &all_pages, 0x33);
    let expected_bytes = src.read_at_private(0, TOTAL_BYTES).expect("read expected");

    let registry = Arc::new(PeerRegistry::new());
    registry
        .serve_remote(
            job_id,
            tenant,
            transfer_key.into(),
            token,
            src.into_fd(),
            TOTAL_BYTES as u64,
        )
        .expect("serve_remote");

    let server = PeerStreamServer::bind_with_config(
        localhost_ephemeral(),
        Arc::clone(&registry),
        PeerStreamConfig {
            io_timeout: Duration::from_secs(10),
            max_concurrent_conns: 8,
            ..PeerStreamConfig::default()
        },
    )
    .expect("bind server");
    let addr = server.local_addr();

    let ranges: Arc<Vec<DirtyExtentRange>> = Arc::new(
        (0..16)
            .map(|i| DirtyExtentRange::same_offset((i * 32 * 1024) as u64, (32 * 1024) as u64))
            .collect(),
    );

    let mut workers = Vec::new();
    for worker_idx in 0..4 {
        let ranges = Arc::clone(&ranges);
        let expected = expected_bytes.clone();
        workers.push(thread::spawn(move || {
            let client = PeerStreamClient::new(addr);
            let dst = MemfdRegion::create(&format!("peer-dst-conc-{worker_idx}"), TOTAL_BYTES)
                .expect("dst memfd");
            let stats = client
                .pull_ranges_into_memfd(tenant, transfer_key, &token, &ranges, &dst)
                .expect("concurrent pull");
            assert_eq!(stats.ranges_transferred, 16);
            assert_eq!(stats.bytes_transferred, TOTAL_BYTES as u64);
            let actual = dst.read_at_private(0, TOTAL_BYTES).expect("read dst");
            assert_eq!(actual, expected);
        }));
    }
    for handle in workers {
        handle.join().expect("worker join");
    }

    let drop_start = Instant::now();
    drop(server);
    let drop_elapsed = drop_start.elapsed();
    assert!(
        drop_elapsed < Duration::from_secs(2),
        "PeerStreamServer drop took too long: {drop_elapsed:?}"
    );
}

#[test]
fn peer_stream_rejects_zero_io_timeout() {
    let registry = Arc::new(PeerRegistry::new());

    // Server rejects io_timeout == Duration::ZERO at bind time.
    let err = match PeerStreamServer::bind_with_config(
        localhost_ephemeral(),
        Arc::clone(&registry),
        PeerStreamConfig {
            io_timeout: Duration::ZERO,
            max_concurrent_conns: 4,
            ..PeerStreamConfig::default()
        },
    ) {
        Ok(_) => panic!("zero io_timeout must be rejected"),
        Err(err) => err,
    };
    assert!(
        matches!(err, PagerError::InvalidRequest(_)),
        "expected InvalidRequest for zero server io_timeout, got {err:?}"
    );

    // Client rejects timeout == Duration::ZERO on both pull and release before connecting.
    let server =
        PeerStreamServer::bind(localhost_ephemeral(), Arc::clone(&registry)).expect("bind server");
    let zero_client = PeerStreamClient::new(server.local_addr()).with_timeout(Duration::ZERO);
    let dst = MemfdRegion::create("peer-dst-zero-timeout", PAGE_SIZE).expect("dst memfd");
    let token = test_token(11);

    let pull_err = zero_client
        .pull_ranges_into_memfd(
            1,
            "any-key",
            &token,
            &[DirtyExtentRange::same_offset(0, PAGE_SIZE as u64)],
            &dst,
        )
        .expect_err("zero client timeout must be rejected on pull");
    assert!(
        matches!(pull_err, PagerError::InvalidRequest(_)),
        "expected InvalidRequest for zero client timeout on pull, got {pull_err:?}"
    );

    let release_err = zero_client
        .release(1, "any-key", &token)
        .expect_err("zero client timeout must be rejected on release");
    assert!(
        matches!(release_err, PagerError::InvalidRequest(_)),
        "expected InvalidRequest for zero client timeout on release, got {release_err:?}"
    );
}

#[test]
fn peer_stream_max_concurrent_conns_saturation_and_recovery() {
    let tenant: TenantId = 55;
    let job_id = JobId::new(1, 550);
    let transfer_key = "move-saturation";
    let token = test_token(12);

    let src = MemfdRegion::create("peer-src-sat", PAGE_SIZE).expect("src memfd");
    fill_pattern(&src, &[0], 0x44);
    let expected = src.read_at_private(0, PAGE_SIZE).expect("read src");

    let registry = Arc::new(PeerRegistry::new());
    registry
        .serve_remote(
            job_id,
            tenant,
            transfer_key.into(),
            token,
            src.into_fd(),
            PAGE_SIZE as u64,
        )
        .expect("serve_remote");

    let server = PeerStreamServer::bind_with_config(
        localhost_ephemeral(),
        Arc::clone(&registry),
        PeerStreamConfig {
            io_timeout: Duration::from_secs(5),
            max_concurrent_conns: 1,
            ..PeerStreamConfig::default()
        },
    )
    .expect("bind server");
    let addr = server.local_addr();
    let client = PeerStreamClient::new(addr).with_timeout(Duration::from_secs(5));
    let dst = MemfdRegion::create("peer-dst-sat", PAGE_SIZE).expect("dst memfd");
    let ranges = [DirtyExtentRange::same_offset(0, PAGE_SIZE as u64)];

    // Hold the single connection permit open with an idle TCP connection.
    let blocker = TcpStream::connect(addr).expect("connect blocker");

    // Second concurrent connection must be rejected cleanly with QuotaExceeded.
    let sat_err = client
        .pull_ranges_into_memfd(tenant, transfer_key, &token, &ranges, &dst)
        .expect_err("excess concurrent connection must be rejected");
    assert!(
        matches!(sat_err, PagerError::QuotaExceeded(_)),
        "expected QuotaExceeded when saturated, got {sat_err:?}"
    );

    // Release the blocking connection and verify the server recovers cleanly.
    drop(blocker);
    let deadline = Instant::now() + Duration::from_secs(2);
    let stats = loop {
        match client.pull_ranges_into_memfd(tenant, transfer_key, &token, &ranges, &dst) {
            Ok(stats) => break stats,
            Err(PagerError::QuotaExceeded(_)) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(err) => panic!("expected server recovery after blocker drop, got {err:?}"),
        }
    };
    assert_eq!(stats.ranges_transferred, 1);
    assert_eq!(stats.bytes_transferred, PAGE_SIZE as u64);
    assert_eq!(
        dst.read_at_private(0, PAGE_SIZE).expect("read dst"),
        expected
    );
}

#[test]
fn peer_stream_unauthorized_release_preserves_entries() {
    let tenant_a: TenantId = 301;
    let tenant_b: TenantId = 302;
    let job_a = JobId::new(1, 301);
    let token_good = test_token(21);
    let token_bad = test_token(22);
    let remote_key = "move-release-auth-remote";
    let local_key = "move-release-auth-local";

    let remote_src = MemfdRegion::create("peer-src-rel-remote", PAGE_SIZE).expect("remote memfd");
    fill_pattern(&remote_src, &[0], 0x2A);
    let remote_expected = remote_src.read_at_private(0, PAGE_SIZE).expect("read");

    let local_src = MemfdRegion::create("peer-src-rel-local", PAGE_SIZE).expect("local memfd");
    fill_pattern(&local_src, &[0], 0x5B);
    let local_expected = local_src.read_at_private(0, PAGE_SIZE).expect("read");

    let registry = Arc::new(PeerRegistry::new());
    registry
        .serve_remote(
            job_a,
            tenant_a,
            remote_key.into(),
            token_good,
            remote_src.into_fd(),
            PAGE_SIZE as u64,
        )
        .expect("serve_remote");
    registry
        .serve(
            job_a,
            tenant_a,
            local_key.into(),
            local_src.into_fd(),
            PAGE_SIZE as u64,
        )
        .expect("serve local-only");
    assert_eq!(registry.len(), 2);

    let server =
        PeerStreamServer::bind(localhost_ephemeral(), Arc::clone(&registry)).expect("bind server");
    let client = PeerStreamClient::new(server.local_addr());

    // Wrong token must fail and keep the remote entry.
    let err = client
        .release(tenant_a, remote_key, &token_bad)
        .expect_err("release with wrong token must fail");
    assert!(matches!(err, PagerError::Unauthorized(_)));

    // Wrong tenant must fail and keep the remote entry.
    let err = client
        .release(tenant_b, remote_key, &token_good)
        .expect_err("release with wrong tenant must fail");
    assert!(matches!(err, PagerError::Unauthorized(_)));

    // Local-only key must fail and remain in the registry.
    let err = client
        .release(tenant_a, local_key, &token_good)
        .expect_err("remote release of local-only key must fail");
    assert!(matches!(err, PagerError::Unauthorized(_)));

    assert_eq!(
        registry.len(),
        2,
        "unauthorized OP_RELEASE calls must not remove any entry"
    );

    // Both entries remain readable via their authorized paths.
    let dst_remote = MemfdRegion::create("peer-dst-rel-remote", PAGE_SIZE).expect("dst remote");
    client
        .pull_ranges_into_memfd(
            tenant_a,
            remote_key,
            &token_good,
            &[DirtyExtentRange::same_offset(0, PAGE_SIZE as u64)],
            &dst_remote,
        )
        .expect("remote entry must still be pullable");
    assert_eq!(
        dst_remote.read_at_private(0, PAGE_SIZE).expect("read"),
        remote_expected
    );

    let dst_local = MemfdRegion::create("peer-dst-rel-local", PAGE_SIZE).expect("dst local");
    registry
        .pull(
            tenant_a,
            local_key,
            0,
            dst_local.try_clone_fd().expect("clone dst fd"),
            0,
            PAGE_SIZE as u64,
        )
        .expect("local entry must still be pullable");
    assert_eq!(
        dst_local.read_at_private(0, PAGE_SIZE).expect("read"),
        local_expected
    );

    // Authorized release removes only the remote entry.
    client
        .release(tenant_a, remote_key, &token_good)
        .expect("authorized release must succeed");
    assert_eq!(registry.len(), 1);
}

#[test]
fn peer_stream_zero_range_and_zero_length_extent_succeed() {
    let tenant: TenantId = 404;
    let job_id = JobId::new(1, 404);
    let transfer_key = "move-zero-len";
    let token = test_token(31);

    let src = MemfdRegion::create("peer-src-zero", PAGE_SIZE).expect("src memfd");
    fill_pattern(&src, &[0], 0x99);

    let registry = Arc::new(PeerRegistry::new());
    registry
        .serve_remote(
            job_id,
            tenant,
            transfer_key.into(),
            token,
            src.into_fd(),
            PAGE_SIZE as u64,
        )
        .expect("serve_remote");

    let server =
        PeerStreamServer::bind(localhost_ephemeral(), Arc::clone(&registry)).expect("bind server");
    let client = PeerStreamClient::new(server.local_addr());
    let dst = MemfdRegion::create("peer-dst-zero", PAGE_SIZE).expect("dst memfd");

    // Empty range list (&[]) succeeds with 0 ranges and 0 bytes transferred.
    let empty_stats = client
        .pull_ranges_into_memfd(tenant, transfer_key, &token, &[], &dst)
        .expect("empty range pull must succeed");
    assert_eq!(empty_stats.ranges_transferred, 0);
    assert_eq!(empty_stats.bytes_transferred, 0);

    // Zero-length extent succeeds with 1 range and 0 bytes transferred.
    let zero_extent_stats = client
        .pull_ranges_into_memfd(
            tenant,
            transfer_key,
            &token,
            &[DirtyExtentRange::same_offset(0, 0)],
            &dst,
        )
        .expect("zero-length extent pull must succeed");
    assert_eq!(zero_extent_stats.ranges_transferred, 1);
    assert_eq!(zero_extent_stats.bytes_transferred, 0);

    // Destination remains untouched (all zeros).
    assert_eq!(
        dst.read_at_private(0, PAGE_SIZE).expect("read dst"),
        vec![0u8; PAGE_SIZE]
    );
}

#[test]
#[ignore = "microbenchmark: run with `cargo test --release -p rvisor-worker-pager --test peer_live_move_stream -- --ignored --nocapture --test-threads=1`"]
fn bench_cross_worker_dirty_extent_stream() {
    const TOTAL_BYTES: usize = 16 * 1024 * 1024; // 16 MiB
    const DELTA_BYTES: usize = 1024 * 1024; // 1 MiB
    const TRIALS: usize = 3;

    let tenant: TenantId = 999;
    let job_id = JobId::new(1, 999);
    let transfer_key = "bench-live-move-16m";
    let token = test_token(42);

    let src = MemfdRegion::create("bench-peer-src", TOTAL_BYTES).expect("src memfd");
    let dst = MemfdRegion::create("bench-peer-dst", TOTAL_BYTES).expect("dst memfd");

    // Fill 16 MiB source with deterministic non-zero bytes.
    let mut chunk = vec![0u8; 256 * 1024];
    for c in 0..(TOTAL_BYTES / chunk.len()) {
        for (i, b) in chunk.iter_mut().enumerate() {
            *b = ((c as u8).wrapping_mul(37)).wrapping_add((i & 0xFF) as u8);
        }
        src.write_at(c * chunk.len(), &chunk).expect("init src");
    }

    let registry = Arc::new(PeerRegistry::new());
    registry
        .serve_remote(
            job_id,
            tenant,
            transfer_key.into(),
            token,
            src.try_clone_fd().expect("clone src fd"),
            TOTAL_BYTES as u64,
        )
        .expect("serve_remote");

    let server = PeerStreamServer::bind(localhost_ephemeral(), Arc::clone(&registry))
        .expect("bind bench server");
    let client = PeerStreamClient::new(server.local_addr());

    let precopy_4k: Vec<DirtyExtentRange> = (0..(TOTAL_BYTES / PAGE_SIZE))
        .map(|p| DirtyExtentRange::same_offset((p * PAGE_SIZE) as u64, PAGE_SIZE as u64))
        .collect();
    let precopy_256k: Vec<DirtyExtentRange> = (0..(TOTAL_BYTES / (256 * 1024)))
        .map(|c| DirtyExtentRange::same_offset((c * 256 * 1024) as u64, (256 * 1024) as u64))
        .collect();
    let delta_4k: Vec<DirtyExtentRange> = (0..(DELTA_BYTES / PAGE_SIZE))
        .map(|p| DirtyExtentRange::same_offset((p * PAGE_SIZE * 16) as u64, PAGE_SIZE as u64))
        .collect();

    let mut precopy_4k_mibs = Vec::with_capacity(TRIALS);
    let mut precopy_256k_mibs = Vec::with_capacity(TRIALS);
    let mut delta_ms = Vec::with_capacity(TRIALS);

    for trial in 0..TRIALS {
        let s1 = client
            .pull_ranges_into_memfd(tenant, transfer_key, &token, &precopy_4k, &dst)
            .expect("precopy 4k");
        assert_eq!(s1.bytes_transferred, TOTAL_BYTES as u64);
        let mibs_4k = (TOTAL_BYTES as f64 / (1024.0 * 1024.0)) / s1.elapsed.as_secs_f64();
        precopy_4k_mibs.push(mibs_4k);

        let s2 = client
            .pull_ranges_into_memfd(tenant, transfer_key, &token, &precopy_256k, &dst)
            .expect("precopy 256k");
        assert_eq!(s2.bytes_transferred, TOTAL_BYTES as u64);
        let mibs_256k = (TOTAL_BYTES as f64 / (1024.0 * 1024.0)) / s2.elapsed.as_secs_f64();
        precopy_256k_mibs.push(mibs_256k);

        let s3 = client
            .pull_ranges_into_memfd(tenant, transfer_key, &token, &delta_4k, &dst)
            .expect("delta 4k");
        assert_eq!(s3.bytes_transferred, DELTA_BYTES as u64);
        let ms = s3.elapsed.as_secs_f64() * 1000.0;
        delta_ms.push(ms);

        println!(
            "trial {}: precopy_4k(4096x4KiB)={:.1} MiB/s ({:.2} ms) | precopy_256k(64x256KiB)={:.1} MiB/s ({:.2} ms) | stop_and_copy_1m(256x4KiB)={:.2} ms ({:.1} MiB/s)",
            trial + 1,
            mibs_4k,
            s1.elapsed.as_secs_f64() * 1000.0,
            mibs_256k,
            s2.elapsed.as_secs_f64() * 1000.0,
            ms,
            (DELTA_BYTES as f64 / (1024.0 * 1024.0)) / s3.elapsed.as_secs_f64(),
        );
    }

    precopy_4k_mibs.sort_by(|a, b| a.total_cmp(b));
    precopy_256k_mibs.sort_by(|a, b| a.total_cmp(b));
    delta_ms.sort_by(|a, b| a.total_cmp(b));

    println!(
        "summary (3 trials): precopy_4k p50={:.1} MiB/s (spread {:.1}..{:.1}) | precopy_256k p50={:.1} MiB/s (spread {:.1}..{:.1}) | stop_and_copy_1m p50={:.2} ms (spread {:.2}..{:.2} ms)",
        precopy_4k_mibs[1],
        precopy_4k_mibs[0],
        precopy_4k_mibs[2],
        precopy_256k_mibs[1],
        precopy_256k_mibs[0],
        precopy_256k_mibs[2],
        delta_ms[1],
        delta_ms[0],
        delta_ms[2],
    );
}
