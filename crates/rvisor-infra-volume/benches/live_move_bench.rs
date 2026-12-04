#![forbid(unsafe_code)]

//! Live-Move Volume Session Hand-Off Microbenchmark.
//!
//! Run with:
//! ```sh
//! cargo bench -p rvisor-infra-volume --bench live_move_bench
//! ```

#[allow(dead_code)]
#[path = "../tests/support/live_move_harness.rs"]
mod harness;

use std::sync::Arc;
use std::time::Instant;

use rvisor_infra_volume::{ROOT_INODE, VolumeServiceConfig};
use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_warden_volume::{
    LockKind, LockResult, OpenFlags, SharedVolumeMount, VolumeMountSnapshot,
};

use harness::*;

fn percentile_us(sorted_us: &[f64], pct: f64) -> f64 {
    if sorted_us.is_empty() {
        return 0.0;
    }
    let idx = ((pct / 100.0) * (sorted_us.len() as f64 - 1.0)).round() as usize;
    sorted_us[idx.min(sorted_us.len() - 1)]
}

fn bench_live_move_volume_handoff() {
    const TRIALS: usize = 3;
    const HANDOFFS_PER_TRIAL: usize = 20;
    const DIRTY_BYTES: usize = 64 * 1024;
    const PENDING_DIR_CREATES: usize = 10;

    let payload: Vec<u8> = (0..DIRTY_BYTES)
        .map(|i| ((i * 29 + 11) & 0xff) as u8)
        .collect();

    println!(
        "\n=== bench_live_move_volume_handoff ({TRIALS} trials x {HANDOFFS_PER_TRIAL} handoffs; {} KiB dirty + {PENDING_DIR_CREATES} dir creates + 1 exclusive lock) ===",
        DIRTY_BYTES / 1024
    );

    let mut trial_snap_p50 = Vec::with_capacity(TRIALS);
    let mut trial_resume_p50 = Vec::with_capacity(TRIALS);
    let mut trial_flush_p50 = Vec::with_capacity(TRIALS);

    for trial in 1..=TRIALS {
        let stack =
            TestVolumeStack::new(&format!("bench-t{trial}"), VolumeServiceConfig::default());
        let vol_id = 900 + trial as u64;
        stack.create_volume(vol_id);

        let mut snap_us = Vec::with_capacity(HANDOFFS_PER_TRIAL);
        let mut resume_us = Vec::with_capacity(HANDOFFS_PER_TRIAL);
        let mut flush_us = Vec::with_capacity(HANDOFFS_PER_TRIAL);

        for iter in 0..HANDOFFS_PER_TRIAL {
            let job_id = JobId::new(1, (trial * 1000 + iter + 1) as u64);
            let src = stack.mount(vol_id, job_id, PlacementEpoch(1));

            let f_name = format!("bench_file_{iter}.bin");
            let file_attr = src.create(ROOT_INODE, &f_name, 0o644, 0, 0).unwrap();
            let h = src
                .open(file_attr.inode, OpenFlags::EXCLUSIVE_WRITE)
                .unwrap();
            assert_eq!(
                src.lock(
                    file_attr.inode,
                    1,
                    LockKind::Exclusive,
                    0,
                    DIRTY_BYTES as u64
                )
                .unwrap(),
                LockResult::Acquired
            );
            assert_eq!(src.write(h, 0, &payload).unwrap(), DIRTY_BYTES);

            let d_name = format!("bench_dir_{iter}");
            let dir_attr = src.mkdir(ROOT_INODE, &d_name, 0o755, 0, 0).unwrap();
            src.acquire_dir_lease(dir_attr.inode).unwrap();
            for c in 0..PENDING_DIR_CREATES {
                src.create(dir_attr.inode, &format!("f_{c}.txt"), 0o644, 0, 0)
                    .unwrap();
            }

            // Phase 1: snapshot + encode ("RVVS")
            let t0 = Instant::now();
            let snap = src.export_mount_state();
            let encoded = snap.encode().unwrap();
            snap_us.push(t0.elapsed().as_secs_f64() * 1e6);

            // Pre-connect destination relay so Phase 2 measures decode + restore_resume RPC
            // (including server epoch fence & lease handover) without thread-spawn jitter.
            let dst_transport = stack.connect_relay(vol_id, job_id, PlacementEpoch(2));

            // Phase 2: decode + restore_resume
            let t1 = Instant::now();
            let decoded = VolumeMountSnapshot::decode(&encoded).unwrap();
            let (dst, revoked) = SharedVolumeMount::restore_resume(
                &decoded,
                PlacementEpoch(2),
                dst_transport,
                Arc::clone(&stack.blobs),
                Arc::clone(&stack.blobs),
            )
            .unwrap();
            resume_us.push(t1.elapsed().as_secs_f64() * 1e6);
            assert!(revoked.is_empty());

            // Phase 3: flush_dirty_extents (publish 64 KiB dirty extents + 10 pending dir creates)
            let t2 = Instant::now();
            let pub_bytes = dst.publish_dirty(file_attr.inode).unwrap();
            let dir_applied = dst.flush_dir_batch(dir_attr.inode).unwrap();
            flush_us.push(t2.elapsed().as_secs_f64() * 1e6);
            assert_eq!(pub_bytes, DIRTY_BYTES as u64);
            assert_eq!(dir_applied, PENDING_DIR_CREATES as u32);

            dst.unlock(file_attr.inode, 1, 0, DIRTY_BYTES as u64)
                .unwrap();
            dst.close(h).unwrap();
            drop(src);
        }

        snap_us.sort_by(f64::total_cmp);
        resume_us.sort_by(f64::total_cmp);
        flush_us.sort_by(f64::total_cmp);

        let s_p50 = percentile_us(&snap_us, 50.0);
        let s_p95 = percentile_us(&snap_us, 95.0);
        let r_p50 = percentile_us(&resume_us, 50.0);
        let r_p95 = percentile_us(&resume_us, 95.0);
        let f_p50 = percentile_us(&flush_us, 50.0);
        let f_p95 = percentile_us(&flush_us, 95.0);

        trial_snap_p50.push(s_p50);
        trial_resume_p50.push(r_p50);
        trial_flush_p50.push(f_p50);

        println!(
            "trial {trial}: snapshot+encode p50={s_p50:.1}us p95={s_p95:.1}us | decode+restore_resume p50={r_p50:.1}us p95={r_p95:.1}us | flush_dirty_extents p50={f_p50:.1}us p95={f_p95:.1}us"
        );

        stack.shutdown();
    }

    trial_snap_p50.sort_by(f64::total_cmp);
    trial_resume_p50.sort_by(f64::total_cmp);
    trial_flush_p50.sort_by(f64::total_cmp);

    println!(
        "3-trial median p50: snapshot+encode={:.1}us | decode+restore_resume={:.1}us | flush_dirty_extents={:.1}us",
        percentile_us(&trial_snap_p50, 50.0),
        percentile_us(&trial_resume_p50, 50.0),
        percentile_us(&trial_flush_p50, 50.0),
    );
}

fn main() {
    bench_live_move_volume_handoff();
}
