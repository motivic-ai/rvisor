#![forbid(unsafe_code)]

//! Overlay small-write patch scaling benchmark (`rvisor-image`).
//!
//! Run with:
//! `cargo bench -p rvisor-image --bench overlay_patch_scaling`
//!
//! Measures 3 trials each (reporting per-trial times and median `[min .. max]`) for:
//! 1. `buffered_64mib_1000_seq_4k`: 64 MiB `write_file` + 1,000 sequential 4 KiB patches.
//! 2. `buffered_64mib_4000_rand_4k`: 64 MiB `write_file` + 4,000 random 4 KiB patches.
//! 3. `base_64mib_1000_seq_4k`: 64 MiB base-extent file + 1,000 sequential 4 KiB patches.
//! 4. `base_64mib_4000_rand_4k`: 64 MiB base-extent file + 4,000 random 4 KiB patches.

use std::time::Instant;

use rvisor_blob::MemoryStore;
use rvisor_image::{ImageOverlay, IngestOptions, OverlayExtentPatch, apply_overlay_to_image};

const FILE_LEN: usize = 64 * 1024 * 1024;
const PATCH_LEN: usize = 4096;
const TRIALS: usize = 3;

fn deterministic_bytes(len: usize, seed: u64) -> Vec<u8> {
    let mut out = vec![0u8; len];
    let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0x517c_c1b7_2722_0a95;
    for chunk in out.chunks_mut(8) {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let bytes = x.to_le_bytes();
        chunk.copy_from_slice(&bytes[..chunk.len()]);
    }
    out
}

fn sequential_offsets(count: usize) -> Vec<u64> {
    (0..count).map(|i| (i * PATCH_LEN) as u64).collect()
}

fn random_offsets(count: usize, seed: u64) -> Vec<u64> {
    let slots = (FILE_LEN / PATCH_LEN) as u64;
    let mut x = seed ^ 0xd1b5_4a32_d192_ed03;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        out.push((x % slots) * PATCH_LEN as u64);
    }
    out
}

fn build_patch_payloads(count: usize) -> Vec<Vec<u8>> {
    (0..count)
        .map(|i| deterministic_bytes(PATCH_LEN, (i as u64).wrapping_add(1) ^ 0x5A5A))
        .collect()
}

fn median_min_max(mut samples: Vec<f64>) -> (f64, f64, f64) {
    samples.sort_by(|a, b| a.total_cmp(b));
    let min = samples[0];
    let max = samples[samples.len() - 1];
    let med = samples[samples.len() / 2];
    (med, min, max)
}

fn bench_buffered(
    label: &str,
    base_bytes: &[u8],
    offsets: &[u64],
    payloads: &[Vec<u8>],
    opts: &IngestOptions,
) {
    let mut ov = ImageOverlay::new();
    ov.write_file("/big.bin", base_bytes.to_vec())
        .expect("write_file");
    for (&off, payload) in offsets.iter().zip(payloads) {
        ov.patch_file_extents(
            "/big.bin",
            FILE_LEN as u64,
            vec![OverlayExtentPatch::bytes(off, payload.clone())],
        )
        .expect("patch_file_extents");
    }

    let mut samples_ms = Vec::with_capacity(TRIALS);
    let mut last_blobs = 0usize;
    let mut last_bytes = 0u64;
    let mut last_exts = 0usize;
    for trial in 1..=TRIALS {
        let store = MemoryStore::new();
        let t0 = Instant::now();
        let res = apply_overlay_to_image(&store, None, &ov, opts).expect("commit buffered");
        let ms = t0.elapsed().as_secs_f64() * 1_000.0;
        let ino = res.reader.resolve_path("/big.bin").unwrap().unwrap();
        assert_eq!(res.reader.getattr(ino).unwrap().size, FILE_LEN as u64);
        last_exts = res.reader.file_extents(ino).unwrap().len();
        last_blobs = res.data_blobs_written;
        last_bytes = res.data_bytes_written;
        samples_ms.push(ms);
        println!(
            "  [{label} trial {trial}/{TRIALS}] commit_ms={ms:.3} data_blobs={last_blobs} data_bytes={last_bytes} extents={last_exts}"
        );
    }
    let (med, min, max) = median_min_max(samples_ms);
    println!(
        "SUMMARY {label}: median={med:.3} ms [{min:.3} .. {max:.3}] | data_blobs={last_blobs} data_bytes={last_bytes} extents={last_exts}"
    );
}

fn bench_base_extents(
    label: &str,
    base_bytes: &[u8],
    offsets: &[u64],
    payloads: &[Vec<u8>],
    opts: &IngestOptions,
) {
    let mut base_ov = ImageOverlay::new();
    base_ov
        .write_file("/big.bin", base_bytes.to_vec())
        .expect("write base");

    let mut ov = ImageOverlay::new();
    for (&off, payload) in offsets.iter().zip(payloads) {
        ov.patch_file_extents(
            "/big.bin",
            FILE_LEN as u64,
            vec![OverlayExtentPatch::bytes(off, payload.clone())],
        )
        .expect("patch_file_extents");
    }

    let mut samples_ms = Vec::with_capacity(TRIALS);
    let mut last_blobs = 0usize;
    let mut last_bytes = 0u64;
    let mut last_reused = 0usize;
    let mut last_exts = 0usize;
    for trial in 1..=TRIALS {
        let store = MemoryStore::new();
        let base = apply_overlay_to_image(&store, None, &base_ov, opts).expect("commit base");
        let t0 = Instant::now();
        let res =
            apply_overlay_to_image(&store, Some(&base.reader), &ov, opts).expect("commit patch");
        let ms = t0.elapsed().as_secs_f64() * 1_000.0;
        let ino = res.reader.resolve_path("/big.bin").unwrap().unwrap();
        assert_eq!(res.reader.getattr(ino).unwrap().size, FILE_LEN as u64);
        last_exts = res.reader.file_extents(ino).unwrap().len();
        last_blobs = res.data_blobs_written;
        last_bytes = res.data_bytes_written;
        last_reused = res.reused_base_extents;
        samples_ms.push(ms);
        println!(
            "  [{label} trial {trial}/{TRIALS}] commit_ms={ms:.3} data_blobs={last_blobs} data_bytes={last_bytes} reused_base_extents={last_reused} extents={last_exts}"
        );
    }
    let (med, min, max) = median_min_max(samples_ms);
    println!(
        "SUMMARY {label}: median={med:.3} ms [{min:.3} .. {max:.3}] | data_blobs={last_blobs} data_bytes={last_bytes} reused_base_extents={last_reused} extents={last_exts}"
    );
}

fn main() {
    println!(
        "=== rvisor-image Overlay Small-Write Patch Scaling Benchmark (64 MiB file, {TRIALS} trials, MemoryStore) ==="
    );
    let opts = IngestOptions::default();
    let base_bytes = deterministic_bytes(FILE_LEN, 0x23);

    let seq_1000_off = sequential_offsets(1_000);
    let seq_1000_pay = build_patch_payloads(1_000);

    let rand_4000_off = random_offsets(4_000, 0x232);
    let rand_4000_pay = build_patch_payloads(4_000);

    bench_buffered(
        "buffered_64mib_1000_seq_4k",
        &base_bytes,
        &seq_1000_off,
        &seq_1000_pay,
        &opts,
    );
    bench_buffered(
        "buffered_64mib_4000_rand_4k",
        &base_bytes,
        &rand_4000_off,
        &rand_4000_pay,
        &opts,
    );
    bench_base_extents(
        "base_64mib_1000_seq_4k",
        &base_bytes,
        &seq_1000_off,
        &seq_1000_pay,
        &opts,
    );
    bench_base_extents(
        "base_64mib_4000_rand_4k",
        &base_bytes,
        &rand_4000_off,
        &rand_4000_pay,
        &opts,
    );
}
