#![forbid(unsafe_code)]

//! Committed `--release` benchmark for `rvisor-image`'s zero-copy overlay commit engine
//! (`apply_overlay_to_image`) and step-cached multi-stage build executor (`ImageBuildExecutor` +
//! `FamilyArenaStore` copy-out & O(1) purge).
//!
//! Run with:
//! ```sh
//! cargo bench -p rvisor-image --bench overlay_executor_bench
//! ```

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;

use rvisor_blob::{FamilyArenaStore, FamilyId, LocalDirStore};
use rvisor_image::{
    ImageBuildExecutor, ImageBuildSpec, ImageConfig, ImageError, ImageOverlay, ImageReader,
    IngestOptions, OverlayExtentPatch, OverlayNodeMeta, RunStepContext, RunStepOutput, StepRunner,
    apply_overlay_to_image, ingest_build_context, ingest_single_binary,
};

const TRIALS: usize = 3;

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-image-ovbench-{label}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn deterministic_bytes(len: usize, seed: u8) -> Vec<u8> {
    let mut out = vec![0u8; len];
    let mut x = u64::from(seed).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0x517c_c1b7_2722_0a95;
    for chunk in out.chunks_mut(8) {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let bytes = x.to_le_bytes();
        chunk.copy_from_slice(&bytes[..chunk.len()]);
    }
    out
}

fn median_min_max(vals: &[f64]) -> (f64, f64, f64) {
    let mut sorted = vals.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let med = sorted[sorted.len() / 2];
    (med, sorted[0], sorted[sorted.len() - 1])
}

struct BenchBuildRunner {
    invocations: AtomicUsize,
    dead_artifact: Vec<u8>,
    surviving_binary: Vec<u8>,
}

impl BenchBuildRunner {
    fn new(dead_bytes: usize, surviving_bytes: usize) -> Self {
        Self {
            invocations: AtomicUsize::new(0),
            dead_artifact: deterministic_bytes(dead_bytes, 0xA1),
            surviving_binary: deterministic_bytes(surviving_bytes, 0xB2),
        }
    }

    fn count(&self) -> usize {
        self.invocations.load(Ordering::SeqCst)
    }
}

impl StepRunner for BenchBuildRunner {
    fn run_step(&self, ctx: &RunStepContext<'_>) -> Result<RunStepOutput, ImageError> {
        self.invocations.fetch_add(1, Ordering::SeqCst);
        let src_ino = ctx
            .base_reader
            .resolve_path("/src/main.rs")?
            .expect("/src/main.rs present");
        let src = ctx.base_reader.read_file(ctx.store, src_ino)?;

        let mut bin = self.surviving_binary.clone();
        let copy_len = src.len().min(64);
        bin[..copy_len].copy_from_slice(&src[..copy_len]);

        let mut ov = ImageOverlay::new();
        ov.write_file("/tmp/intermediate_objects.a", self.dead_artifact.clone())?;
        ov.write_file_with_meta(
            "/out/service",
            OverlayNodeMeta {
                mode: 0o755,
                ..OverlayNodeMeta::default_file()
            },
            bin,
        )?;
        Ok(RunStepOutput::Overlay(ov))
    }
}

fn bench_overlay_commit_and_build_executor() {
    let opts = IngestOptions::default(); // 8 MiB blob_cap, 64 KiB small-file packing

    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    println!(
        "=== rvisor-image Overlay Commit & Build Executor Benchmark ===\n\
         host: {}/{} ({cpus} logical CPUs) | profile: {} | trials: {TRIALS}",
        std::env::consts::OS,
        std::env::consts::ARCH,
        if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        }
    );

    // -----------------------------------------------------------------------
    // Part A: Overlay Commit — 100 MiB multi-extent file + 200 small files
    //         Compare 4 KiB extent splice vs full 100 MiB rewrite vs metadata-only
    // -----------------------------------------------------------------------
    let file_size = 100 * 1024 * 1024usize;
    let patch_off = 50 * 1024 * 1024u64;
    let full_100m_orig = deterministic_bytes(file_size, 0x21);

    let mut splice_4k_ms = Vec::with_capacity(TRIALS);
    let mut rewrite_100m_ms = Vec::with_capacity(TRIALS);
    let mut meta_100_ms = Vec::with_capacity(TRIALS);

    let mut splice_bytes_written = 0u64;
    let mut splice_blobs_written = 0usize;
    let mut splice_reused_extents = 0usize;
    let mut rewrite_bytes_written = 0u64;
    let mut rewrite_blobs_written = 0usize;

    // -----------------------------------------------------------------------
    // Part B: Multi-Stage ImageBuildExecutor + FamilyArenaStore O(1) Purge
    // -----------------------------------------------------------------------
    let dead_artifact_size = 16 * 1024 * 1024usize;
    let surviving_bin_size = 1024 * 1024usize;
    let mut cold_family_ms = Vec::with_capacity(TRIALS);
    let mut purge_o1_ms = Vec::with_capacity(TRIALS);
    let mut cold_shared_ms = Vec::with_capacity(TRIALS);
    let mut warm_hit_ms = Vec::with_capacity(TRIALS);
    let mut partial_inval_ms = Vec::with_capacity(TRIALS);

    let mut last_fam_bytes = 0u64;
    let mut last_copyout_blobs = 0usize;
    let mut last_copyout_bytes = 0u64;
    let mut last_purge_bytes = 0u64;
    let mut last_total_steps = 0usize;
    let mut last_partial_hits = 0usize;
    let mut last_partial_misses = 0usize;

    println!("\n--- Raw Per-Trial Measurements ---");
    for trial in 0..TRIALS {
        // ---- Part A trial ----
        let tmp_a = TempDir::new("part-a");
        let store_a = LocalDirStore::open(tmp_a.path().join("store")).expect("open store_a");

        // Build 100 MiB multi-extent base image + 200 nested small files.
        let mut base_ov = ImageOverlay::new();
        base_ov
            .write_file("/var/lib/data.img", full_100m_orig.clone())
            .unwrap();
        for i in 0..200usize {
            base_ov
                .write_file(
                    format!("/etc/conf/file_{i:03}.cfg"),
                    format!("key_{i}=value_{i}_payload_bytes\n").into_bytes(),
                )
                .unwrap();
        }
        let base_committed =
            apply_overlay_to_image(&store_a, None, &base_ov, &opts).expect("base 100m");

        // A1: 4 KiB extent splice at 50 MiB (unique patch per trial so store does a real write).
        let patch_4k = deterministic_bytes(4096, 0x50 + trial as u8);
        let mut splice_ov = ImageOverlay::new();
        splice_ov
            .patch_file_extents(
                "/var/lib/data.img",
                file_size as u64,
                vec![OverlayExtentPatch::bytes(patch_off, patch_4k.clone())],
            )
            .unwrap();
        let t0 = Instant::now();
        let splice_res =
            apply_overlay_to_image(&store_a, Some(&base_committed.reader), &splice_ov, &opts)
                .expect("splice 4k");
        let t_splice = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(splice_res.data_blobs_written, 1);
        assert_eq!(splice_res.data_bytes_written, 4096);
        splice_bytes_written = splice_res.data_bytes_written;
        splice_blobs_written = splice_res.data_blobs_written;
        splice_reused_extents = splice_res.reused_base_extents;
        splice_4k_ms.push(t_splice);

        // Spot-verify patched range.
        let img_ino = splice_res
            .reader
            .resolve_path("/var/lib/data.img")
            .unwrap()
            .unwrap();
        assert_eq!(
            splice_res
                .reader
                .read_file_range(&store_a, img_ino, patch_off, 4096)
                .unwrap(),
            patch_4k
        );

        // A2: Full 100 MiB file rewrite baseline (same 4 KiB change, rewriting full Bytes).
        let mut full_rewritten = full_100m_orig.clone();
        full_rewritten[patch_off as usize..patch_off as usize + 4096].copy_from_slice(&patch_4k);
        let mut rewrite_ov = ImageOverlay::new();
        rewrite_ov
            .write_file("/var/lib/data.img", full_rewritten)
            .unwrap();
        let t0 = Instant::now();
        let rewrite_res =
            apply_overlay_to_image(&store_a, Some(&base_committed.reader), &rewrite_ov, &opts)
                .expect("full rewrite 100m");
        let t_rewrite = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(rewrite_res.data_bytes_written, file_size as u64);
        rewrite_bytes_written = rewrite_res.data_bytes_written;
        rewrite_blobs_written = rewrite_res.data_blobs_written;
        rewrite_100m_ms.push(t_rewrite);

        // A3: Metadata-only chmod + chown on 100 files (0 data bytes written).
        let mut meta_ov = ImageOverlay::new();
        for i in 0..100usize {
            let p = format!("/etc/conf/file_{i:03}.cfg");
            meta_ov.chmod(&p, 0o600).unwrap();
            meta_ov.chown(&p, 1000, 1000).unwrap();
        }
        let t0 = Instant::now();
        let meta_res =
            apply_overlay_to_image(&store_a, Some(&base_committed.reader), &meta_ov, &opts)
                .expect("meta only");
        let t_meta = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(meta_res.data_blobs_written, 0);
        assert_eq!(meta_res.data_bytes_written, 0);
        meta_100_ms.push(t_meta);

        // ---- Part B trial ----
        let tmp_b = TempDir::new("part-b");
        let arena = FamilyArenaStore::open(tmp_b.path().join("arena")).expect("open arena");
        let shared: Arc<LocalDirStore> = arena.shared_store();
        let base_img = ingest_single_binary(
            shared.as_ref(),
            "/bin/sh",
            b"sh-base",
            ImageConfig::default(),
            &opts,
        )
        .expect("base img");

        let ctx_dir = tmp_b.path().join("ctx");
        fs::create_dir_all(ctx_dir.join("src")).unwrap();
        let dockerfile = r#"
FROM base:1 AS builder
ENV CARGO_PROFILE=release
WORKDIR /src
COPY src/ .
RUN build-service

FROM scratch
COPY --from=builder /out/service /bin/service
COPY config.toml /etc/service.toml
ENV APP_MODE=prod
WORKDIR /run/service
ENTRYPOINT ["/bin/service"]
"#;
        fs::write(ctx_dir.join("Dockerfile"), dockerfile).unwrap();
        fs::write(
            ctx_dir.join("src/main.rs"),
            format!("fn main() {{ /* trial {trial} */ }}"),
        )
        .unwrap();
        for i in 0..50usize {
            fs::write(
                ctx_dir.join(format!("src/mod_{i:02}.rs")),
                format!("pub const ID_{i}: usize = {i};\n"),
            )
            .unwrap();
        }
        fs::write(ctx_dir.join("config.toml"), b"workers = 4\n").unwrap();

        let ctx = ingest_build_context(shared.as_ref(), &ctx_dir, &opts).expect("ctx");
        let spec =
            ImageBuildSpec::new(ctx.image_id).with_stage_base_blob("base:1", base_img.image_id);
        let (spec_id, _) = spec.store(shared.as_ref()).expect("store spec");

        // B1: Cold multi-stage build into isolated FamilyArenaStore + copy-out to shared store.
        let fam_id = FamilyId(0xF000 + trial as u64);
        let step_overlay = arena.overlay_store(fam_id).expect("overlay_store");
        let runner_fam = BenchBuildRunner::new(dead_artifact_size, surviving_bin_size);
        let t0 = Instant::now();
        let fam_res = ImageBuildExecutor::new(shared.as_ref())
            .with_step_store(step_overlay.as_ref())
            .with_step_runner(&runner_fam)
            .with_ingest_options(opts.clone())
            .execute(&spec_id)
            .expect("cold family build");
        let t_cold_fam = t0.elapsed().as_secs_f64() * 1000.0;
        let (_, fam_bytes) = arena.family_usage(fam_id).unwrap();
        assert_eq!(runner_fam.count(), 1);
        assert!(fam_bytes > dead_artifact_size as u64);
        assert!(fam_res.copied_out_bytes < 2 * 1024 * 1024);

        // B2: O(1) family purge + post-purge verification from shared store alone.
        let t0 = Instant::now();
        let purge = arena.delete_family_prefix(fam_id).expect("purge");
        let t_purge = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(purge.metadata_bytes_read, 0);
        let verified_reader = ImageReader::load(shared.as_ref(), &fam_res.final_image_id).unwrap();
        let svc_ino = verified_reader
            .resolve_path("/bin/service")
            .unwrap()
            .unwrap();
        assert_eq!(
            verified_reader
                .read_file(shared.as_ref(), svc_ino)
                .unwrap()
                .len(),
            surviving_bin_size
        );

        // B3: Cold build on shared store (warms BuildIndex in shared store).
        let shared2 = LocalDirStore::open(tmp_b.path().join("shared2")).expect("shared2");
        let base_img2 = ingest_single_binary(
            &shared2,
            "/bin/sh",
            b"sh-base",
            ImageConfig::default(),
            &opts,
        )
        .unwrap();
        let ctx_s2 = ingest_build_context(&shared2, &ctx_dir, &opts).unwrap();
        let spec_s2 =
            ImageBuildSpec::new(ctx_s2.image_id).with_stage_base_blob("base:1", base_img2.image_id);
        let runner_cold = BenchBuildRunner::new(dead_artifact_size, surviving_bin_size);
        let t0 = Instant::now();
        let res_cold = ImageBuildExecutor::new(&shared2)
            .with_step_runner(&runner_cold)
            .with_ingest_options(opts.clone())
            .execute_spec(&spec_s2)
            .expect("cold shared build");
        let t_cold_shared = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(runner_cold.count(), 1);

        // B4: Warm 100% cache-hit rebuild (0 StepRunner invocations!).
        let spec_warm = spec_s2.clone().with_cache_index(res_cold.build_index_id);
        let runner_warm = BenchBuildRunner::new(dead_artifact_size, surviving_bin_size);
        let t0 = Instant::now();
        let res_warm = ImageBuildExecutor::new(&shared2)
            .with_step_runner(&runner_warm)
            .with_ingest_options(opts.clone())
            .execute_spec(&spec_warm)
            .expect("warm build");
        let t_warm = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(runner_warm.count(), 0);
        assert_eq!(res_warm.cache_hits, res_cold.step_records.len());
        assert_eq!(res_warm.cache_misses, 0);
        assert_eq!(res_warm.final_image_id, res_cold.final_image_id);

        // B5: Partial invalidation (modify ONLY downstream config.toml; Stage 0 RUN stays cached!).
        fs::write(ctx_dir.join("config.toml"), b"workers = 16\n").unwrap();
        let ctx_part = ingest_build_context(&shared2, &ctx_dir, &opts).unwrap();
        let spec_part = ImageBuildSpec::new(ctx_part.image_id)
            .with_stage_base_blob("base:1", base_img2.image_id)
            .with_cache_index(res_cold.build_index_id);
        let runner_part = BenchBuildRunner::new(dead_artifact_size, surviving_bin_size);
        let t0 = Instant::now();
        let res_part = ImageBuildExecutor::new(&shared2)
            .with_step_runner(&runner_part)
            .with_ingest_options(opts.clone())
            .execute_spec(&spec_part)
            .expect("partial invalidation build");
        let t_part = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(runner_part.count(), 0);

        cold_family_ms.push(t_cold_fam);
        purge_o1_ms.push(t_purge);
        cold_shared_ms.push(t_cold_shared);
        warm_hit_ms.push(t_warm);
        partial_inval_ms.push(t_part);

        last_fam_bytes = fam_bytes;
        last_copyout_blobs = fam_res.copied_out_blobs;
        last_copyout_bytes = fam_res.copied_out_bytes;
        last_purge_bytes = purge.bytes_removed;
        last_total_steps = res_cold.step_records.len();
        last_partial_hits = res_part.cache_hits;
        last_partial_misses = res_part.cache_misses;

        println!(
            "  [trial {}/{}] overlay(splice_4k={:.3}ms, rewrite_100m={:.3}ms, meta_100={:.3}ms) | \
             build(cold_fam={:.3}ms, purge_o1={:.3}ms, cold_shared={:.3}ms, warm_hit={:.3}ms, partial={:.3}ms)",
            trial + 1,
            TRIALS,
            t_splice,
            t_rewrite,
            t_meta,
            t_cold_fam,
            t_purge,
            t_cold_shared,
            t_warm,
            t_part
        );
    }

    let (sp_med, sp_min, sp_max) = median_min_max(&splice_4k_ms);
    let (rw_med, rw_min, rw_max) = median_min_max(&rewrite_100m_ms);
    let (mt_med, mt_min, mt_max) = median_min_max(&meta_100_ms);
    let (cf_med, cf_min, cf_max) = median_min_max(&cold_family_ms);
    let (pg_med, pg_min, pg_max) = median_min_max(&purge_o1_ms);
    let (cs_med, cs_min, cs_max) = median_min_max(&cold_shared_ms);
    let (wh_med, wh_min, wh_max) = median_min_max(&warm_hit_ms);
    let (pi_med, pi_min, pi_max) = median_min_max(&partial_inval_ms);

    println!("\n--- Summary Table (median [min .. max] across {TRIALS} trials) ---");
    println!("| Benchmark | Median [min .. max] | Key Counters |");
    println!("|---|---|---|");
    println!(
        "| Overlay 4 KiB extent splice (100 MiB file + 200 files) | {sp_med:.3} ms [{sp_min:.3} .. {sp_max:.3}] | {splice_bytes_written} B written ({splice_blobs_written} blob), {splice_reused_extents} base extents reused |"
    );
    println!(
        "| Overlay full 100 MiB rewrite baseline (same 4 KiB edit) | {rw_med:.3} ms [{rw_min:.3} .. {rw_max:.3}] | {rewrite_bytes_written} B written ({rewrite_blobs_written} blobs); {:.1}x slower, {:.0}x more bytes |",
        rw_med / sp_med,
        rewrite_bytes_written as f64 / splice_bytes_written as f64
    );
    println!(
        "| Overlay metadata-only chmod+chown (100 files) | {mt_med:.3} ms [{mt_min:.3} .. {mt_max:.3}] | 0 B written (0 data blobs) |"
    );
    println!(
        "| BuildExecutor cold multi-stage (FamilyArenaStore + copy-out) | {cf_med:.3} ms [{cf_min:.3} .. {cf_max:.3}] | family={last_fam_bytes} B, copied_out={last_copyout_blobs} blobs / {last_copyout_bytes} B |"
    );
    println!(
        "| FamilyArenaStore O(1) dead build family purge | {pg_med:.3} ms [{pg_min:.3} .. {pg_max:.3}] | {last_purge_bytes} B reclaimed, 0 B metadata read |"
    );
    println!(
        "| BuildExecutor cold multi-stage (shared store, {last_total_steps} steps) | {cs_med:.3} ms [{cs_min:.3} .. {cs_max:.3}] | 0 hits / {last_total_steps} misses (1 RUN) |"
    );
    println!(
        "| BuildExecutor warm 100% cache-hit rebuild ({last_total_steps} steps) | {wh_med:.3} ms [{wh_min:.3} .. {wh_max:.3}] | {last_total_steps} hits / 0 misses (0 RUNs); {:.1}x faster than cold |",
        cs_med / wh_med
    );
    println!(
        "| BuildExecutor partial invalidation (1 downstream file changed) | {pi_med:.3} ms [{pi_min:.3} .. {pi_max:.3}] | {last_partial_hits} hits / {last_partial_misses} misses (0 RUNs); {:.1}x faster than cold |",
        cs_med / pi_med
    );
}

fn time_patch_calls(n: u64) -> f64 {
    let store = rvisor_blob::MemoryStore::new();
    let mut ov = ImageOverlay::new();
    for i in 0..n {
        let patch = OverlayExtentPatch::bytes(i * 8192, vec![(i % 251) as u8; 4096]);
        ov.patch_file_extents("/f", n * 8192, vec![patch]).unwrap();
    }
    let start = Instant::now();
    apply_overlay_to_image(&store, None, &ov, &IngestOptions::default()).unwrap();
    start.elapsed().as_secs_f64() * 1e3
}

/// Commit time of n one-patch calls on one file: linear is ~4x per 4x calls.
fn bench_many_patch_calls_scale_linearly() {
    for n in [4_000u64, 16_000, 64_000] {
        let runs: Vec<f64> = (0..TRIALS).map(|_| time_patch_calls(n)).collect();
        let (med, min, max) = median_min_max(&runs);
        println!("{n} patch calls: commit {med:.3} ms [{min:.3} .. {max:.3}]");
    }
}

fn main() {
    let args: Vec<String> = std::env::args()
        .skip(1)
        .filter(|a| a != "--bench")
        .collect();
    let run_all = args.is_empty();
    let run_overlay = run_all || args.iter().any(|a| a.contains("overlay"));
    let run_patches = run_all || args.iter().any(|a| a.contains("patch"));
    if run_overlay {
        bench_overlay_commit_and_build_executor();
    }
    if run_patches {
        bench_many_patch_calls_scale_linearly();
    }
}
