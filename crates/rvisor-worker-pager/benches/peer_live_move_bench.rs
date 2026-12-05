#![forbid(unsafe_code)]

//! Microbenchmark for M11 cross-worker dirty-extent peer streaming
//! (`PeerStreamServer` / `PeerStreamClient`).
//!
//! Run with:
//! ```sh
//! cargo bench -p rvisor-worker-pager --bench peer_live_move_bench
//! ```

use std::net::SocketAddr;
use std::sync::Arc;

use rvisor_protocol::{JobId, ProjectId};
use rvisor_ring::MemfdRegion;
use rvisor_worker_pager::peer::{
    DirtyExtentRange, PeerRegistry, PeerStreamClient, PeerStreamServer, PeerTransferToken,
};

const PAGE_SIZE: usize = 4096;

fn test_token(seed: u8) -> PeerTransferToken {
    let mut bytes = [0u8; 32];
    for (i, b) in bytes.iter_mut().enumerate() {
        *b = seed.wrapping_mul(31).wrapping_add(i as u8) ^ 0x5A;
    }
    PeerTransferToken::new(bytes)
}

fn localhost_ephemeral() -> SocketAddr {
    "127.0.0.1:0".parse().expect("valid loopback addr")
}

fn bench_cross_worker_dirty_extent_stream() {
    const TOTAL_BYTES: usize = 16 * 1024 * 1024; // 16 MiB
    const DELTA_BYTES: usize = 1024 * 1024; // 1 MiB
    const TRIALS: usize = 3;

    let tenant: ProjectId = 999;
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

fn main() {
    bench_cross_worker_dirty_extent_stream();
}
